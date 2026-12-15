//! Running what was planned: a statement goes to its warehouse and its
//! rows come back, now or by its id.
//!
//! `run` plans a request exactly as `sql` does, then hands the
//! statement to the runs: a stored result that answers is returned, an
//! identical run in flight is joined, and otherwise a run of its own is
//! recorded and queued. The request waits a while for the rows. With
//! them, it answers 200 and a page; without, 202 and the id, which
//! `GET /results/{id}` asks about and `POST /jobs/{id}/cancel` cancels.
//!
//! A run that failed is not a failed request: the answer is 200 and a
//! record whose `status` is `failed` and whose `error` says why, the
//! same from `run` as from `results`, so a caller reads one shape.
//!
//! The credential a run connects with is the request's when it sends
//! one, and otherwise the one the datasource was deployed with.
//! Nothing here decides who may ask: the service in front does.

use crate::error::{ApiError, Input, Org, Params, Search};
use crate::probe::connection_of;
use crate::reads::{check_expr, shape_check_for};
use crate::{blocking, Shared};
use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::time::{Duration, Instant};
use zsql_core::{SqlRequest, Warning};
use zsql_exec::{How, Kind, Record, Status, Submit};
use zsql_spec::SecurityContext;

/// The longest a request waits for rows: short of the request's own
/// deadline, so the answer is this server's and not a proxy's.
pub(crate) const LONGEST_WAIT: Duration = Duration::from_secs(80);

/// Rows in a page of JSON when the request does not say, and the most
/// it may ask for.
const PAGE: u64 = 10_000;
const PAGE_MAX: u64 = 100_000;

/// What CSV is asked for as.
const CSV: &str = "text/csv";
/// What Arrow was asked for as, before it stopped being served.
const ARROW: &str = "application/vnd.apache.arrow.stream";

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct RunRequest {
    #[serde(default)]
    pub(crate) spec: Option<Value>,
    #[serde(default)]
    pub(crate) expr: Option<String>,
    #[serde(default)]
    pub(crate) context: Option<SecurityContext>,
    /// Where the datasource is and the secret that opens it, over what
    /// was deployed: the keys a probe takes.
    #[serde(default)]
    pub(crate) connection: Map<String, Value>,
    /// The same, for each datasource by its uid, over `connection`: what
    /// a statement that runs there is opened with. A client that cannot
    /// know where the planner sends a statement, a total's above all,
    /// sends one for each datasource it has a credential of its own for;
    /// an entry for a datasource nothing runs on is not used.
    #[serde(default)]
    pub(crate) connections: Map<String, Value>,
    /// Seconds to wait for the rows before answering with the id.
    #[serde(default)]
    pub(crate) wait: Option<f64>,
    /// Run even though a stored result would answer.
    #[serde(default)]
    pub(crate) fresh: bool,
    /// How long this result answers, over the datasource's `cache_ttl`:
    /// seconds, or `10s`, `30m`, `1h`, `10d`; `0` keeps nothing and `-1`
    /// never expires. A stored result older than it does not answer.
    #[serde(default)]
    pub(crate) cache_ttl: Option<Value>,
    #[serde(default)]
    pub(crate) offset: Option<u64>,
    #[serde(default)]
    pub(crate) limit: Option<u64>,
}

/// The connection is never printed: it holds a secret.
impl std::fmt::Debug for RunRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RunRequest(…)")
    }
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct PageQuery {
    #[serde(default)]
    offset: Option<u64>,
    #[serde(default)]
    limit: Option<u64>,
    #[serde(default)]
    wait: Option<f64>,
}

fn invalid(message: impl Into<String>) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, "Invalid", message.into())
}

pub(crate) fn internal(e: zsql_exec::Error) -> ApiError {
    match e {
        zsql_exec::Error::Busy(_) => ApiError(StatusCode::SERVICE_UNAVAILABLE, "Busy", format!("{e}; try again shortly")),
        zsql_exec::Error::NotFound(why) => ApiError(StatusCode::NOT_FOUND, "NotFound", why),
        zsql_exec::Error::DiskFull(why) => ApiError(StatusCode::INSUFFICIENT_STORAGE, "DiskFull", why),
        other => ApiError(StatusCode::INTERNAL_SERVER_ERROR, "Internal", other.to_string()),
    }
}

/// A wait in seconds as a request may give it: none is the default,
/// and more than the longest is the longest.
fn wait_of(asked: Option<f64>, default: Duration) -> Result<Duration, ApiError> {
    match asked {
        None => Ok(default.min(LONGEST_WAIT)),
        // Clamped as a number first: a duration cannot hold every f64.
        Some(s) if s.is_finite() && s >= 0.0 => Ok(Duration::from_secs_f64(s.min(LONGEST_WAIT.as_secs_f64()))),
        Some(_) => Err(invalid("wait is a number of seconds, zero or more")),
    }
}

pub(crate) fn page_of(offset: Option<u64>, limit: Option<u64>) -> Result<(u64, u64), ApiError> {
    let limit = limit.unwrap_or(PAGE);
    if limit == 0 || limit > PAGE_MAX {
        return Err(invalid(format!("limit is between 1 and {PAGE_MAX} rows a page")));
    }
    Ok((offset.unwrap_or(0), limit))
}

/// Plans the request and hands its statement to the runs. What comes
/// back is the record, how the request was met, and how long to wait.
/// A request planned: its statement, where it runs, and its limit.
struct Planned {
    model: std::sync::Arc<zsql_core::Model>,
    spec: Option<Value>,
    sql: String,
    datasource: String,
    row_limit: Option<u64>,
    /// The statement's columns and how each is shown.
    columns: Value,
    /// Each total level asked for, with the detail's row limit.
    levels: Vec<PlannedLevel>,
    /// What the planner did in place of what was asked: the request's,
    /// not its result's, so never kept with a job.
    warnings: Vec<Warning>,
}

/// A total level planned: its statement, where it runs, and what it
/// leaves out of the detail.
struct PlannedLevel {
    level: Vec<String>,
    sql: String,
    datasource: String,
    columns: Value,
    absent: Vec<String>,
    dropped_filters: Vec<Value>,
}

fn to_json(v: impl serde::Serialize) -> Result<Value, ApiError> {
    serde_json::to_value(v).map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, "Internal", e.to_string()))
}

fn plan(app: &Shared, (org, uid, branch): (&str, &str, &str), req: &RunRequest) -> Result<Planned, ApiError> {
    let model = app.model(org, uid, branch)?;
    check_expr(req.expr.as_deref())?;
    let planned = model.plan_request(
        SqlRequest { spec: req.spec.clone(), expr: req.expr.clone(), context: req.context.clone() },
        false,
        &shape_check_for(app.shape),
    )?;
    let dialect = app.dialects.get(&planned.plan.adapter).map_err(zsql_core::Error::from)?;
    // The caller's limit, or the server's default when it was given one.
    // With neither, the statement has no limit and returns every row:
    // a sensible bound is the caller's to set.
    let row_limit = planned.limit.or(app.default_sql_limit);
    let sql = planned.plan.sql_with_limit(row_limit, &dialect).map_err(zsql_core::Error::from)?;
    let datasource = planned.plan.datasource_uid.clone();
    let columns = to_json(&planned.plan.columns)?;
    let warnings = planned.plan.warnings;
    // A level takes the detail's row limit, so a query of its own with
    // that limit plans to the same statement and shares its result.
    let levels = planned
        .plan
        .totals
        .into_iter()
        .map(|l| {
            let dialect = app.dialects.get(&l.adapter).map_err(zsql_core::Error::from)?;
            let l = l.with_limit(row_limit, &dialect).map_err(zsql_core::Error::from)?;
            Ok(PlannedLevel {
                columns: to_json(&l.columns)?,
                level: l.level,
                sql: l.sql,
                datasource: l.datasource_uid,
                absent: l.absent,
                dropped_filters: l.dropped_filters,
            })
        })
        .collect::<Result<Vec<_>, ApiError>>()?;
    Ok(Planned { model, spec: planned.spec, sql, datasource, row_limit, columns, levels, warnings })
}

/// What runs one statement and cannot run a request's totals with it:
/// a data prep query, a blend, a tool.
fn one_statement(p: &Planned) -> Result<(), ApiError> {
    if p.levels.is_empty() {
        Ok(())
    } else {
        Err(invalid(
            "totals are run by POST .../run; here a query is one statement: ask for each total as a query of its own (docs/totals.md)",
        ))
    }
}

/// A spec planned under a context, and not run: the statement it would
/// run and the datasource it would run on. What a data prep run keys a
/// query source's snapshots by.
pub(crate) fn plan_spec(
    app: &Shared,
    (org, uid, branch): (&str, &str, &str),
    (spec, expr): (Option<Value>, Option<String>),
    context: Option<SecurityContext>,
) -> Result<(String, String), ApiError> {
    let req = RunRequest { spec, expr, context, ..RunRequest::default() };
    let p = plan(app, (org, uid, branch), &req)?;
    one_statement(&p)?;
    Ok((p.datasource, p.sql))
}

/// How a job of `kind` opens `datasource`, with what its request sent
/// over what was deployed: the connection it will open, and the opener,
/// which sets the statement's timeout to what is left of the job's
/// deadline when it is called. What a request does once, and what a
/// restart does again for a job queued before it.
pub(crate) fn opened(
    app: &Shared,
    (org, uid, branch): (&str, &str, &str),
    kind: Kind,
    datasource: &str,
    sent: &Map<String, Value>,
) -> Result<(zsql_datasource::Connection, zsql_exec::Opened), ApiError> {
    let (mut conn, secrets) = connection_of(app, (org, uid, branch), datasource, None, sent, None)?;
    let (pool_key, close_first) = match kind {
        // What a statement may do is the database's to say, through the
        // credential it is run with: nothing here checks it.
        Kind::Semantic => {
            conn.access = zsql_datasource::Access::Unchecked;
            (Some(pool_key(org, uid, &conn, &secrets)), None)
        }
        // A sample only reads, and its statement may be one a modeller
        // wrote: the connection is opened to read and nothing more.
        Kind::Sample => {
            conn.access = zsql_datasource::Access::ReadOnly;
            (Some(pool_key(org, uid, &conn, &secrets)), None)
        }
        // DuckDB cannot be open for reading and for writing at once in
        // one process, and a writable connection has its file to itself.
        // So the connections kept for reading are closed first, and this
        // one is not kept: the next run opens for reading again.
        Kind::Sql => {
            conn.access = zsql_datasource::Access::Writable;
            let in_process = conn.adapter == "duckdb";
            ((!in_process).then(|| pool_key(org, uid, &conn, &secrets)), in_process.then(|| pool_scope(org, uid, &conn.uid)))
        }
    };
    let opening = conn.clone();
    let open: zsql_exec::Opener = Box::new(move |budget| {
        let mut conn = opening;
        conn.query_timeout = Some(zsql_datasource::timeout_secs(budget));
        zsql_datasource::open(&conn, secrets)
    });
    Ok((conn, zsql_exec::Opened { open, pool_key, close_first }))
}

/// What opens the datasource of a job queued before a restart: the
/// model as it is deployed now, with the connection its request sent,
/// kept sealed until then.
pub(crate) fn resolver(app: &Shared) -> zsql_exec::Resolver {
    let app = std::sync::Arc::downgrade(app);
    std::sync::Arc::new(move |record: &Record, sent: Option<Vec<u8>>| {
        let app = app.upgrade().ok_or("the server is stopping")?;
        let sent: Map<String, Value> = match sent {
            Some(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("its request's connection could not be read: {e}"))?,
            None => Map::new(),
        };
        let scope = (record.org_uid.as_str(), record.project_uid.as_str(), record.branch.as_str());
        opened(&app, scope, record.kind, &record.datasource_uid, &sent).map(|(_, opened)| opened).map_err(|e| e.2)
    })
}

/// The connection a request sent, to keep sealed with its job: `None`
/// when it sent none and the deployed one is what opens it.
pub(crate) fn kept(sent: &Map<String, Value>) -> Option<Vec<u8>> {
    (!sent.is_empty()).then(|| serde_json::to_vec(sent).unwrap_or_default())
}

/// A request run as `/run` runs it, with the warnings its plan carried.
pub(crate) fn submit(
    app: &Shared,
    org: &str,
    uid: &str,
    branch: &str,
    req: RunRequest,
) -> Result<(Record, How, Duration, Vec<Warning>), ApiError> {
    submit_warned(app, (org, uid, branch), req, None)
}

/// A prep job a pull is made for, and what is left of its deadline.
pub(crate) struct Parent {
    pub(crate) job: String,
    pub(crate) left: Duration,
}

fn submit_for(
    app: &Shared,
    scope: (&str, &str, &str),
    req: RunRequest,
    parent: Option<Parent>,
) -> Result<(Record, How, Duration), ApiError> {
    submit_warned(app, scope, req, parent).map(|(record, how, wait, _)| (record, how, wait))
}

fn submit_warned(
    app: &Shared,
    scope: (&str, &str, &str),
    req: RunRequest,
    parent: Option<Parent>,
) -> Result<(Record, How, Duration, Vec<Warning>), ApiError> {
    let planned = plan(app, scope, &req)?;
    one_statement(&planned)?;
    let Planned { model, spec, sql, datasource, row_limit, columns, warnings, .. } = planned;
    let sent = sent_for(&req, &datasource, &datasource)?;
    let statement = Statement { sql, datasource, columns, spec: spec.or(req.spec.clone()), expr: req.expr.clone(), row_limit, sent };
    let (record, how, wait) = submit_statement(app, scope, &model, statement, &req, parent)?;
    Ok((record, how, wait, warnings))
}

/// One statement of a request, to hand to the runs.
struct Statement {
    sql: String,
    datasource: String,
    columns: Value,
    spec: Option<Value>,
    expr: Option<String>,
    row_limit: Option<u64>,
    /// The connection it is opened with, over what was deployed.
    sent: Map<String, Value>,
}

/// What a statement on `datasource` is opened with, over what was
/// deployed: the request's `connections` entry for it, or else, on the
/// detail's datasource, its `connection`. With neither, the deployed
/// credential opens it.
fn sent_for(req: &RunRequest, datasource: &str, detail: &str) -> Result<Map<String, Value>, ApiError> {
    match req.connections.get(datasource) {
        Some(Value::Object(m)) => Ok(m.clone()),
        Some(_) => Err(invalid(format!("connections.{datasource} is an object: the keys a probe takes"))),
        None if datasource == detail => Ok(req.connection.clone()),
        None => Ok(Map::new()),
    }
}

/// Hands one statement to the runs under what the request asked: its
/// connection, its wait, its TTL and whether it is fresh. Cached by its
/// SQL like any other, whichever request it is part of.
fn submit_statement(
    app: &Shared,
    (org, uid, branch): (&str, &str, &str),
    model: &zsql_core::Model,
    statement: Statement,
    req: &RunRequest,
    parent: Option<Parent>,
) -> Result<(Record, How, Duration), ApiError> {
    let Statement { sql, datasource, columns, spec, expr, row_limit, sent } = statement;
    let (conn, opened) = opened(app, (org, uid, branch), Kind::Semantic, &datasource, &sent)?;
    let wait = wait_of(req.wait, conn.wait())?;
    // The request's TTL over the datasource's. One that keeps nothing
    // is neither looked up nor found.
    let asked = req.cache_ttl.as_ref().map(zsql_datasource::CacheTtl::from_json).transpose().map_err(invalid)?;
    let ttl = zsql_datasource::CacheTtl::resolve(asked, &conn.uid, conn.cache_ttl).map_err(invalid)?;
    let cache_key = ttl.keeps().then(|| zsql_exec::run_cache_key(org, uid, &sql));

    let (mut record, how) = app
        .runs
        .submit(Submit {
            kind: Kind::Semantic,
            org_uid: org.into(),
            project_uid: uid.into(),
            branch: branch.into(),
            datasource_uid: datasource.clone(),
            tables: model.tables_read(&datasource, &sql),
            sql,
            spec,
            expr,
            presentation: Some(columns.clone()),
            row_limit,
            cache_key,
            cache_ttl: ttl,
            fresh: req.fresh,
            // A pull is under its prep run's deadline too, and waits
            // behind what a caller is waiting on.
            timeout: parent.as_ref().map_or(conn.timeout(), |p| conn.timeout().min(p.left)),
            max_concurrent: Some(cap_of(app, &conn)),
            priority: u8::from(parent.is_some()),
            parent_id: parent.map(|p| p.job),
            secret: kept(&sent),
            pool_key: opened.pool_key,
            close_first: opened.close_first,
            open: opened.open,
            sample: None,
        })
        .map_err(internal)?;
    // A stored result answers the statement; how its columns are shown
    // is this request's to say, since two specs may plan the same SQL.
    record.presentation = Some(columns);
    Ok((record, how, wait))
}

/// What a request to run was answered by: one statement, or a group of
/// them when it asked for totals.
enum Submitted {
    One(Box<Record>, How, Duration, Vec<Warning>),
    Group(Group, Duration, Vec<Warning>),
}

/// The statements one request with totals is answered by, the detail
/// first, each a job of its own and cached by its own SQL: a level may
/// be answered by another request's result, or by a query of its own
/// that planned the same statement. Its id starts `g-`.
pub(crate) struct Group {
    pub(crate) id: String,
    pub(crate) parts: Vec<Part>,
}

/// A statement of a group: its job, how this request met it, and, for a
/// level, what it is.
pub(crate) struct Part {
    pub(crate) record: Record,
    pub(crate) how: Option<How>,
    /// How this request's plan shows its columns.
    columns: Value,
    /// `None` for the detail.
    level: Option<LevelOf>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct LevelOf {
    level: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    absent: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    dropped_filters: Vec<Value>,
}

/// A part as a group's row keeps it.
#[derive(serde::Serialize, serde::Deserialize)]
struct KeptPart {
    id: String,
    columns: Value,
    #[serde(flatten)]
    level: Option<LevelOf>,
}

/// What a group id starts with: what tells a poll it asks for the set.
pub(crate) const GROUP_PREFIX: &str = "g-";

fn submit_run(app: &Shared, (org, uid, branch): (&str, &str, &str), req: RunRequest) -> Result<Submitted, ApiError> {
    let scope = (org, uid, branch);
    let planned = plan(app, scope, &req)?;
    if planned.levels.is_empty() {
        let Planned { model, spec, sql, datasource, row_limit, columns, warnings, .. } = planned;
        let sent = sent_for(&req, &datasource, &datasource)?;
        let statement = Statement { sql, datasource, columns, spec: spec.or(req.spec.clone()), expr: req.expr.clone(), row_limit, sent };
        let (record, how, wait) = submit_statement(app, scope, &model, statement, &req, None)?;
        return Ok(Submitted::One(Box::new(record), how, wait, warnings));
    }
    let Planned { model, spec, sql, datasource, row_limit, columns, levels, warnings } = planned;
    let at = datasource.clone();
    let sent = sent_for(&req, &at, &at)?;
    let detail =
        Statement { sql, datasource, columns: columns.clone(), spec: spec.or(req.spec.clone()), expr: req.expr.clone(), row_limit, sent };
    let (record, how, wait) = submit_statement(app, scope, &model, detail, &req, None)?;
    let mut parts = vec![Part { record, how: Some(how), columns, level: None }];
    for l in levels {
        let sent = sent_for(&req, &l.datasource, &at)?;
        let statement =
            Statement { sql: l.sql, datasource: l.datasource, columns: l.columns.clone(), spec: None, expr: None, row_limit, sent };
        let (record, how, _) = submit_statement(app, scope, &model, statement, &req, None)?;
        let level = LevelOf { level: l.level, absent: l.absent, dropped_filters: l.dropped_filters };
        parts.push(Part { record, how: Some(how), columns: l.columns, level: Some(level) });
    }
    let kept: Vec<KeptPart> =
        parts.iter().map(|p| KeptPart { id: p.record.id.clone(), columns: p.columns.clone(), level: p.level.clone() }).collect();
    let kept = serde_json::to_string(&kept).map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, "Internal", e.to_string()))?;
    // Named by what it holds: the same request answered by the same
    // results is the same group.
    let id = format!("{GROUP_PREFIX}{}", &zsql_exec::sha256(&format!("{org}\n{uid}\n{branch}\n{kept}"))[..20]);
    app.runs
        .jobs()
        .put_group(&zsql_exec::Group { id: id.clone(), org_uid: org.into(), project_uid: uid.into(), branch: branch.into(), parts: kept })
        .map_err(internal)?;
    Ok(Submitted::Group(Group { id, parts }, wait, warnings))
}

/// A group of the org asking, with each of its jobs as it stands now.
pub(crate) async fn group_of(app: &Shared, org: &str, id: &str) -> Result<Group, ApiError> {
    let (runs, asked) = (app.runs.clone(), id.to_string());
    let found = blocking(move || {
        let Some(group) = runs.jobs().group(&asked).map_err(internal)? else { return Ok(None) };
        let kept: Vec<KeptPart> =
            serde_json::from_str(&group.parts).map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, "Internal", e.to_string()))?;
        let mut parts = Vec::with_capacity(kept.len());
        for k in kept {
            // A job forgotten since makes the group no longer answer.
            let Some(record) = runs.get(&k.id).map_err(internal)? else { return Ok(None) };
            parts.push(Part { record, how: None, columns: k.columns, level: k.level });
        }
        Ok(Some((group.org_uid, Group { id: group.id, parts })))
    })
    .await?;
    found.filter(|(o, _)| o == org).map(|(_, g)| g).ok_or_else(|| gone(id))
}

/// Every job of the group once each is over, or as each stands when
/// `wait` is up: one wait for them all.
async fn settled_group(app: &Shared, mut group: Group, wait: Duration) -> Result<Group, ApiError> {
    let deadline = Instant::now() + wait;
    for part in &mut group.parts {
        let left = deadline.saturating_duration_since(Instant::now());
        part.record = settled(app, part.record.clone(), left).await?;
    }
    Ok(group)
}

/// Whether a part's rows were cut by its row limit.
fn limit_applied(record: &Record) -> Option<bool> {
    (record.status == Status::Succeeded).then(|| record.row_limit.is_some_and(|l| record.row_count.is_some_and(|n| n >= l)))
}

/// A group as JSON: its id, its status, the detail with a page of its
/// rows, and each level with its first page. 202 while any part has not
/// ended. A part that failed says so in its own entry; the group's
/// status is the detail's.
async fn group_body(app: &Shared, group: Group, page: (u64, u64), warnings: Option<&[Warning]>) -> Result<(StatusCode, Value), ApiError> {
    let running = group.parts.iter().any(|p| !p.record.status.is_final());
    let mut detail = Value::Null;
    let mut totals = Vec::new();
    for Part { mut record, how, columns, level } in group.parts {
        record.presentation = Some(columns);
        let applied = limit_applied(&record);
        let mut body = described(app, record, how, if level.is_none() { page } else { (0, PAGE) }, None).await?;
        if let Some(applied) = applied {
            body["limit_applied"] = json!(applied);
        }
        match level {
            None => detail = body,
            Some(l) => {
                let mut entry = to_json(&l)?;
                if let (Some(entry), Value::Object(body)) = (entry.as_object_mut(), body) {
                    entry.extend(body);
                }
                totals.push(entry);
            }
        }
    }
    let status = if running { json!("running") } else { detail["status"].clone() };
    let code = if running { StatusCode::ACCEPTED } else { StatusCode::OK };
    let mut body = json!({ "id": group.id, "status": status, "detail": detail, "totals": totals });
    if let Some(warnings) = warnings {
        body["warnings"] = to_json(warnings)?;
    }
    Ok((code, body))
}

/// A group as an answer: JSON is the whole set; CSV and NDJSON stream
/// the detail, with the group's id in a header.
async fn group_answer(
    app: &Shared,
    group: Group,
    page: (u64, u64),
    headers: &HeaderMap,
    warnings: Option<Vec<Warning>>,
) -> Result<Response, ApiError> {
    if shape_of(headers)? == Shape::Json {
        let (code, body) = group_body(app, group, page, warnings.as_deref()).await?;
        let mut response = (code, Json(body)).into_response();
        response.headers_mut().insert(header::VARY, header::HeaderValue::from_static("accept"));
        return Ok(response);
    }
    let id = group.id.clone();
    let detail = group.parts.into_iter().next().ok_or_else(|| gone(&id))?;
    let mut record = detail.record;
    record.presentation = Some(detail.columns);
    let mut response = answer(app, record, detail.how, page, headers, warnings).await?;
    if let Ok(v) = header::HeaderValue::from_str(&id) {
        response.headers_mut().insert(GROUP_HEADER, v);
    }
    Ok(response)
}

/// The header a streamed detail carries its group's id in.
const GROUP_HEADER: &str = "zsql-group-id";

/// Cancels every part of a group still queued or running: for everyone
/// waiting on it, as a cancel of any run is.
pub(crate) async fn cancel_group(app: &Shared, org: &str, id: &str) -> Result<Value, ApiError> {
    let group = group_of(app, org, id).await?;
    let active: Vec<String> = group.parts.iter().filter(|p| !p.record.status.is_final()).map(|p| p.record.id.clone()).collect();
    let runs = app.runs.clone();
    blocking(move || {
        for job in active {
            runs.cancel(&job).map_err(internal)?;
        }
        Ok(())
    })
    .await?;
    let group = group_of(app, org, id).await?;
    let running = group.parts.iter().any(|p| !p.record.status.is_final());
    let parts: Vec<Value> = group
        .parts
        .iter()
        .map(|p| json!({ "id": p.record.id, "status": p.record.status, "level": p.level.as_ref().map(|l| &l.level) }))
        .collect();
    Ok(json!({ "id": group.id, "status": if running { json!("running") } else { json!(group.parts[0].record.status) }, "parts": parts }))
}

/// How many of a datasource's statements run at once: its own
/// `max_concurrent_queries`, or the server's default.
pub(crate) fn cap_of(app: &Shared, conn: &zsql_datasource::Connection) -> u32 {
    conn.max_concurrent_queries.filter(|n| *n > 0).map_or(app.max_concurrent_queries, |n| n.min(u32::MAX as i64) as u32)
}

/// What a connection may be reused under: everything about where it
/// points and how far it is trusted, and whose credential opened it. A
/// connection is never handed to a run that would have opened another.
///
/// The key starts with [`pool_scope`], the org, the project and the
/// datasource, so every connection to one datasource can be found
/// together, and none is ever shared between two orgs.
pub(crate) fn pool_key(org: &str, project: &str, conn: &zsql_datasource::Connection, secrets: &zsql_datasource::Secrets) -> String {
    format!("{}{}", pool_scope(org, project, &conn.uid), zsql_exec::sha256(&format!("{conn:?}\n{}", secrets.fingerprint())))
}

/// What every pool key of one project's datasource starts with.
fn pool_scope(org: &str, project: &str, datasource: &str) -> String {
    format!("{}#", &zsql_exec::sha256(&format!("{org}\n{project}\n{datasource}"))[..16])
}

/// One statement, the caller's own, for a datasource of a branch.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SqlExecRequest {
    /// The datasource to run it on, by its uid.
    datasource: String,
    sql: String,
    #[serde(default)]
    connection: Map<String, Value>,
    #[serde(default)]
    wait: Option<f64>,
    #[serde(default)]
    offset: Option<u64>,
    #[serde(default)]
    limit: Option<u64>,
}

impl std::fmt::Debug for SqlExecRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SqlExecRequest(…)")
    }
}

/// Hands the caller's statement to the runs, as it was written. It is
/// never looked up and never found again; two of the same are two
/// runs, since a statement may write. Nothing here reads it beyond
/// counting that it is one: what it may do is the database's to say.
fn submit_sql(app: &Shared, org: &str, uid: &str, branch: &str, req: SqlExecRequest) -> Result<(Record, Duration), ApiError> {
    if !zsql_datasource::single_statement(&req.sql) {
        return Err(invalid("sql is one statement: send each of several in a request of its own"));
    }
    let (conn, opened) = opened(app, (org, uid, branch), Kind::Sql, req.datasource.trim(), &req.connection)?;
    let wait = wait_of(req.wait, conn.wait())?;
    let (record, _) = app
        .runs
        .submit(Submit {
            kind: Kind::Sql,
            org_uid: org.into(),
            project_uid: uid.into(),
            branch: branch.into(),
            datasource_uid: conn.uid.clone(),
            tables: Vec::new(),
            sql: req.sql,
            spec: None,
            expr: None,
            presentation: None,
            row_limit: None,
            cache_key: None,
            cache_ttl: zsql_exec::DEFAULT_TTL,
            fresh: true,
            timeout: conn.timeout(),
            max_concurrent: Some(cap_of(app, &conn)),
            priority: 0,
            parent_id: None,
            secret: kept(&req.connection),
            pool_key: opened.pool_key,
            close_first: opened.close_first,
            open: opened.open,
            sample: None,
        })
        .map_err(internal)?;
    Ok((record, wait))
}

pub(crate) async fn sql_exec(
    State(app): State<Shared>,
    Org(org): Org,
    Params((uid, branch)): Params<(String, String)>,
    headers: HeaderMap,
    Input(req): Input<SqlExecRequest>,
) -> Result<Response, ApiError> {
    let page = page_of(req.offset, req.limit)?;
    let running = app.clone();
    let (record, wait) = blocking(move || submit_sql(&running, &org, &uid, &branch, req)).await?;
    let job = record.id.clone();
    let record = settled(&app, record, wait).await?;
    met(answer(&app, record, None, page, &headers, None).await, "started", job)
}

/// A response with how its request was met, for the request log.
fn met(response: Result<Response, ApiError>, outcome: &'static str, job: String) -> Result<Response, ApiError> {
    let mut response = response?;
    response.extensions_mut().insert(crate::jobs::Outcome { outcome, job: Some(job) });
    Ok(response)
}

/// A spec run as `/run` runs it: answered from a kept result unless
/// `fresh`. What a blend's model part is run by, and a query source's
/// pull: fresh for a run, joined to a kept run for a preview.
#[allow(clippy::too_many_arguments)]
pub(crate) fn submit_spec(
    app: &Shared,
    (org, uid, branch): (&str, &str, &str),
    (spec, expr): (Option<Value>, Option<String>),
    context: Option<SecurityContext>,
    connection: Map<String, Value>,
    wait: Option<f64>,
    (fresh, cache_ttl): (bool, Option<Value>),
    parent: Option<Parent>,
) -> Result<(Record, How, Duration), ApiError> {
    let req = RunRequest { spec, expr, context, connection, wait, fresh, cache_ttl, ..RunRequest::default() };
    submit_for(app, (org, uid, branch), req, parent)
}

/// The record once the run is over, or as it stands when `wait` is up.
/// Read again when the run says it changed, and once a second besides,
/// on no thread of its own: a thousand waiters on one run read it when
/// it moves, not a thousand times a tick.
pub(crate) async fn settled(app: &Shared, record: Record, wait: Duration) -> Result<Record, ApiError> {
    let deadline = Instant::now() + wait;
    let mut record = record;
    let watch = app.runs.watch(&record.id);
    while !record.status.is_final() && Instant::now() < deadline {
        // Listening before the read, so a change between the two wakes it.
        let changed = watch.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        let (runs, id) = (app.runs.clone(), record.id.clone());
        record = blocking(move || runs.get(&id).map_err(internal)).await?.ok_or_else(|| gone(&record.id))?;
        if record.status.is_final() {
            break;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        tokio::select! {
            () = &mut changed => {}
            () = tokio::time::sleep(left.min(Duration::from_secs(1))) => {}
        }
    }
    Ok(record)
}

fn gone(id: &str) -> ApiError {
    ApiError(StatusCode::NOT_FOUND, "NotFound", format!("no result {id}"))
}

/// The record of a run, for the org asking. A result is its org's
/// alone: asked for from any other org it is not there, in the same
/// words as an id nothing ever had, so an id tells one org nothing
/// about another.
async fn of_org(app: &Shared, org: &str, id: &str) -> Result<Record, ApiError> {
    let (runs, asked) = (app.runs.clone(), id.to_string());
    let record = blocking(move || runs.get(&asked).map_err(internal)).await?;
    record.filter(|r| r.org_uid == org).ok_or_else(|| gone(id))
}

/// What a finished run's rows are asked for as.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Shape {
    /// The record and a page of its rows, one JSON object.
    Json,
    /// The record on the first line, then every row, one a line.
    Ndjson,
    /// A header line, then every row.
    Csv,
}

/// A header's entries, each with its quality: `q=0` refuses it, and
/// one without a `q` is `q=1`.
fn weighted(headers: &HeaderMap, name: header::HeaderName) -> Vec<(String, f32)> {
    headers
        .get_all(name)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|entry| {
            let mut parts = entry.split(';');
            let value = parts.next()?.trim().to_ascii_lowercase();
            let q = parts
                .filter_map(|p| p.split_once('='))
                .find(|(k, _)| k.trim().eq_ignore_ascii_case("q"))
                .map_or(Some(1.0), |(_, v)| v.trim().parse::<f32>().ok())?;
            (!value.is_empty()).then_some((value, q))
        })
        .collect()
}

/// The shape the request accepts best, the first of equals: CSV, NDJSON
/// or JSON, and JSON when it names none of them. Asking only for Arrow,
/// which is no longer served, is refused, so that a client that read a
/// whole result as Arrow is not handed one page of JSON instead.
fn shape_of(headers: &HeaderMap) -> Result<Shape, ApiError> {
    let accepted = weighted(headers, header::ACCEPT);
    let mut best: Option<(Shape, f32)> = None;
    let mut arrow = false;
    for (t, q) in &accepted {
        let shape = match t.as_str() {
            CSV => Shape::Csv,
            crate::deploy::NDJSON => Shape::Ndjson,
            "application/json" | "application/*" | "*/*" => Shape::Json,
            ARROW => {
                arrow |= *q > 0.0;
                continue;
            }
            _ => continue,
        };
        if *q > 0.0 && best.is_none_or(|(_, b)| *q > b) {
            best = Some((shape, *q));
        }
    }
    match best {
        Some((shape, _)) => Ok(shape),
        None if arrow => Err(ApiError(
            StatusCode::NOT_ACCEPTABLE,
            "NotAcceptable",
            "Arrow is no longer served: ask for application/json (a page), application/x-ndjson or text/csv (the whole result)".into(),
        )),
        None => Ok(Shape::Json),
    }
}

/// Whether the request takes a gzipped body: `gzip` or `*` with a
/// quality above zero.
pub(crate) fn takes_gzip(headers: &HeaderMap) -> bool {
    let codings = weighted(headers, header::ACCEPT_ENCODING);
    match codings.iter().find(|(c, _)| c == "gzip").or_else(|| codings.iter().find(|(c, _)| c == "*")) {
        Some((_, q)) => *q > 0.0,
        None => false,
    }
}

/// The record as an answer: with its rows when it has them, 202 while
/// it has not ended. As JSON, a page of the rows; as NDJSON or CSV, all
/// of them, sent as they are kept or made from them a member at a time.
/// `warnings` are the plan's, when this request planned it: a result
/// asked after by its id carries none, since another spec may have
/// planned the same statement.
async fn answer(
    app: &Shared,
    record: Record,
    how: Option<How>,
    page: (u64, u64),
    headers: &HeaderMap,
    warnings: Option<Vec<Warning>>,
) -> Result<Response, ApiError> {
    // What the request accepts is settled first: one that takes only
    // Arrow is refused before anything is fetched, and whether the run
    // has ended yet or not.
    let shape = shape_of(headers)?;
    let status = if record.status.is_final() { StatusCode::OK } else { StatusCode::ACCEPTED };
    if record.status != Status::Succeeded {
        return Ok((status, Json(head(&record, how, warnings.as_deref())?)).into_response());
    }
    let (runs, read) = (app.runs.clone(), record.clone());
    // Fetched from the object store first, when another node made it.
    let lines = blocking(move || runs.rows(&read).and_then(|dir| zsql_exec::Lines::open(&dir)).map_err(internal)).await?;
    let gzip = takes_gzip(headers);
    match shape {
        Shape::Csv => Ok(streamed(&record, CSV, gzip, move |emit| lines.csv(gzip, emit))),
        Shape::Ndjson => {
            let mut first = head(&record, how, warnings.as_deref())?;
            first["columns"] = Value::Array(columns(&record, &lines));
            let mut first =
                serde_json::to_vec(&first).map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, "Internal", e.to_string()))?;
            first.push(b'\n');
            Ok(streamed(&record, crate::deploy::NDJSON, gzip, move |emit| {
                if gzip {
                    emit(gzipped(&first)?)?;
                    lines.each_gzip(emit)
                } else {
                    emit(first)?;
                    lines.each_plain(emit)
                }
            }))
        }
        Shape::Json => {
            let (body, text) = blocking(move || paged(&record, how, &lines, page, warnings.as_deref())).await?;
            // The rows are spliced in as the lines they are kept as: each
            // is a JSON array already, and none is parsed to be written
            // out again.
            let mut bytes =
                serde_json::to_vec(&body).map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, "Internal", e.to_string()))?;
            bytes.pop();
            bytes.extend_from_slice(b",\"rows\":[");
            for (i, line) in text.split(|&b| b == b'\n').filter(|l| !l.is_empty()).enumerate() {
                if i > 0 {
                    bytes.push(b',');
                }
                bytes.extend_from_slice(line);
            }
            bytes.extend_from_slice(b"]}");
            let mut response = (status, bytes).into_response();
            response.headers_mut().insert(header::CONTENT_TYPE, header::HeaderValue::from_static("application/json"));
            response.headers_mut().insert(header::VARY, header::HeaderValue::from_static("accept"));
            Ok(response)
        }
    }
}

pub(crate) fn gzipped(bytes: &[u8]) -> zsql_exec::Result<Vec<u8>> {
    use std::io::Write;
    let io = |e| zsql_exec::Error::Io("the response".into(), e);
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    e.write_all(bytes).map_err(io)?;
    e.finish().map_err(io)
}

/// The result's columns as stored, each with what the plan said of the
/// column at its place when the names agree: its field, its type in the
/// model, and how it is shown.
pub(crate) fn columns(record: &Record, lines: &zsql_exec::Lines) -> Vec<Value> {
    let planned = record.presentation.as_ref().and_then(Value::as_array);
    zsql_exec::json::columns(&lines.schema())
        .into_iter()
        .enumerate()
        .map(|(i, mut column)| {
            let plan = planned.and_then(|p| p.get(i)).and_then(Value::as_object);
            if let (Some(plan), Some(stored)) = (plan, column.as_object_mut()) {
                let same = plan.get("name").and_then(Value::as_str).zip(stored.get("name").and_then(Value::as_str));
                if same.is_some_and(|(a, b)| a.eq_ignore_ascii_case(b)) {
                    for (k, v) in plan {
                        if k != "name" {
                            stored.insert(k.clone(), v.clone());
                        }
                    }
                }
            }
            column
        })
        .collect()
}

/// The record without its rows: how the request was met and how long
/// the result answers.
fn head(record: &Record, how: Option<How>, warnings: Option<&[Warning]>) -> Result<Value, ApiError> {
    let mut body = serde_json::to_value(record).map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, "Internal", e.to_string()))?;
    if let Some(warnings) = warnings {
        body["warnings"] = to_json(warnings)?;
    }
    if let Some(how) = how {
        body["cache"] = json!(match how {
            How::Hit => "hit",
            How::Attached => "attached",
            How::Started => "miss",
        });
    }
    // How long it answers, from when it finished to when it stops:
    // seconds, or "never".
    if let (Some(finished), Some(expires)) = (record.finished_at.as_deref(), record.expires_at.as_deref()) {
        if record.cache_key.is_some() {
            body["cache_ttl"] = if expires == zsql_exec::NEVER_EXPIRES {
                json!("never")
            } else {
                match (zsql_exec::parse_rfc3339(finished), zsql_exec::parse_rfc3339(expires)) {
                    (Some(f), Some(e)) => json!(e.saturating_sub(f)),
                    _ => Value::Null,
                }
            };
            // How old it is now: what a client shows as "as of".
            if let Some(f) = zsql_exec::parse_rfc3339(finished) {
                body["cache_age_secs"] = json!(((zsql_exec::now_ms() / 1000) as u64).saturating_sub(f));
            }
        }
    }
    Ok(body)
}

/// The record with a page's place and columns, and the page's rows as
/// the lines they are kept as.
fn paged(
    record: &Record,
    how: Option<How>,
    lines: &zsql_exec::Lines,
    (offset, limit): (u64, u64),
    warnings: Option<&[Warning]>,
) -> Result<(Value, Vec<u8>), ApiError> {
    let mut body = head(record, how, warnings)?;
    let (text, returned) = lines.page(offset, limit).map_err(internal)?;
    let total = record.row_count.unwrap_or(0);
    body["offset"] = json!(offset);
    body["limit"] = json!(limit);
    // Whether this page reaches the end of the result: it came back
    // short, or it ends where the rows do. A statement that changed
    // rows and returned none is complete, whatever it changed.
    body["complete"] = json!(returned < limit || offset + returned >= total);
    body["columns"] = Value::Array(columns(record, lines));
    Ok((body, text))
}

/// The record as JSON, with how the request was met and, when the run
/// succeeded, a page of its rows: for a tool, which is handed a value.
pub(crate) async fn described(
    app: &Shared,
    record: Record,
    how: Option<How>,
    page: (u64, u64),
    warnings: Option<Vec<Warning>>,
) -> Result<Value, ApiError> {
    if record.status != Status::Succeeded {
        return head(&record, how, warnings.as_deref());
    }
    let runs = app.runs.clone();
    blocking(move || {
        let lines = runs.rows(&record).and_then(|dir| zsql_exec::Lines::open(&dir)).map_err(internal)?;
        let (mut body, text) = paged(&record, how, &lines, page, warnings.as_deref())?;
        let rows = text
            .split(|&b| b == b'\n')
            .filter(|l| !l.is_empty())
            .map(serde_json::from_slice)
            .collect::<Result<Vec<Value>, _>>()
            .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, "Internal", e.to_string()))?;
        body["rows"] = Value::Array(rows);
        Ok(body)
    })
    .await
}

/// A run asked for by a tool: a spec under the context the connection
/// carries, with the credential the datasource was deployed with, since
/// a model has none to send. What comes back is the record and a page, as `described`
/// gives them.
pub(crate) async fn run_for_tool(app: &Shared, asked: ToolRun, wait: Duration, page: (u64, u64)) -> Result<Value, ApiError> {
    let ToolRun { org, uid, branch, spec, context, fresh, cache_ttl } = asked;
    let req = RunRequest { spec: Some(spec), context, fresh, cache_ttl, wait: Some(wait.as_secs_f64()), ..RunRequest::default() };
    let planning = app.clone();
    let (record, how, wait, warnings) = blocking(move || submit(&planning, &org, &uid, &branch, req)).await?;
    let record = settled(app, record, wait).await?;
    described(app, record, Some(how), page, Some(warnings)).await
}

/// What a tool asks to be run.
pub(crate) struct ToolRun {
    pub(crate) org: String,
    pub(crate) uid: String,
    pub(crate) branch: String,
    pub(crate) spec: Value,
    pub(crate) context: Option<SecurityContext>,
    pub(crate) fresh: bool,
    pub(crate) cache_ttl: Option<Value>,
}

/// A result asked after by a tool, by its id.
pub(crate) async fn result_for_tool(app: &Shared, org: &str, id: String, wait: Duration, page: (u64, u64)) -> Result<Value, ApiError> {
    let record = of_org(app, org, &id).await?;
    let record = settled(app, record, wait).await?;
    described(app, record, None, page, None).await
}

/// A whole result made on a blocking thread and sent as it is made:
/// neither end holds more than a few pieces of it.
fn streamed(
    record: &Record,
    content_type: &'static str,
    gzip: bool,
    make: impl FnOnce(&mut dyn FnMut(Vec<u8>) -> zsql_exec::Result<()>) -> zsql_exec::Result<()> + Send + 'static,
) -> Response {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(8);
    tokio::task::spawn_blocking(move || {
        let mut emit = |bytes: Vec<u8>| {
            tx.blocking_send(Ok(bytes))
                .map_err(|_| zsql_exec::Error::Io("the response".into(), std::io::Error::other("the reader went away")))
        };
        if let Err(e) = make(&mut emit) {
            let _ = tx.blocking_send(Err(std::io::Error::other(e.to_string())));
        }
    });
    let mut response = Response::new(Body::from_stream(Chunks(rx)));
    response.headers_mut().insert(header::CONTENT_TYPE, header::HeaderValue::from_static(content_type));
    if gzip {
        response.headers_mut().insert(header::CONTENT_ENCODING, header::HeaderValue::from_static("gzip"));
    }
    // A shared cache keeps one answer per shape and per encoding.
    response.headers_mut().insert(header::VARY, header::HeaderValue::from_static("accept, accept-encoding"));
    if let Ok(id) = header::HeaderValue::from_str(&record.id) {
        response.headers_mut().insert("zsql-result-id", id);
    }
    response
}

/// The channel a blocking reader fills, as the stream a body is.
pub(crate) struct Chunks(pub(crate) tokio::sync::mpsc::Receiver<Result<Vec<u8>, std::io::Error>>);

impl futures_core::Stream for Chunks {
    type Item = Result<Vec<u8>, std::io::Error>;

    fn poll_next(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<Self::Item>> {
        self.0.poll_recv(cx)
    }
}

pub(crate) async fn run(
    State(app): State<Shared>,
    Org(org): Org,
    Params((uid, branch)): Params<(String, String)>,
    headers: HeaderMap,
    Input(req): Input<RunRequest>,
) -> Result<Response, ApiError> {
    let page = page_of(req.offset, req.limit)?;
    let planning = app.clone();
    let outcome = |how: How| match how {
        How::Hit => "hit",
        How::Attached => "attached",
        How::Started => "started",
    };
    match blocking(move || submit_run(&planning, (&org, &uid, &branch), req)).await? {
        Submitted::One(record, how, wait, warnings) => {
            let job = record.id.clone();
            let record = settled(&app, *record, wait).await?;
            met(answer(&app, record, Some(how), page, &headers, Some(warnings)).await, outcome(how), job)
        }
        Submitted::Group(group, wait, warnings) => {
            // Met by what ran: started if any part did, attached if any
            // joined a run, and a hit when every part was kept.
            let hows: Vec<How> = group.parts.iter().filter_map(|p| p.how).collect();
            let how = [How::Started, How::Attached].into_iter().find(|h| hows.contains(h)).unwrap_or(How::Hit);
            let id = group.id.clone();
            let group = settled_group(&app, group, wait).await?;
            met(group_answer(&app, group, page, &headers, Some(warnings)).await, outcome(how), id)
        }
    }
}

pub(crate) async fn result(
    State(app): State<Shared>,
    Org(org): Org,
    Params((id,)): Params<(String,)>,
    Search(q): Search<PageQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let page = page_of(q.offset, q.limit)?;
    let wait = wait_of(q.wait, Duration::ZERO)?;
    if id.starts_with(GROUP_PREFIX) {
        let group = group_of(&app, &org, &id).await?;
        let group = settled_group(&app, group, wait).await?;
        return group_answer(&app, group, page, &headers, None).await;
    }
    let record = of_org(&app, &org, &id).await?;
    let record = settled(&app, record, wait).await?;
    answer(&app, record, None, page, &headers, None).await
}

/// What changed, for results that read it to stop answering.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Invalidate {
    /// The datasource the tables are on.
    datasource: String,
    /// Physical names, as the model's `physical_name` has them.
    tables: Vec<String>,
    /// One project's results, or every project's when not said.
    #[serde(default)]
    project: Option<String>,
}

/// Marks as dirty every result that read one of the tables: it stops
/// answering, the next request runs again, and cleanup removes it.
pub(crate) async fn invalidate(State(app): State<Shared>, Org(org): Org, Input(req): Input<Invalidate>) -> Result<Json<Value>, ApiError> {
    if req.datasource.trim().is_empty() || req.tables.is_empty() || req.tables.iter().any(|t| t.trim().is_empty()) {
        return Err(invalid("an invalidation names a datasource and at least one table"));
    }
    if let Some(project) = &req.project {
        crate::names::check_uid(project)?;
    }
    let runs = app.runs.clone();
    let marked =
        blocking(move || runs.invalidate(&org, req.project.as_deref(), req.datasource.trim(), &req.tables).map_err(internal)).await?;
    Ok(Json(json!({ "invalidated": marked })))
}
