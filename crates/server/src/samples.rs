//! Dimension samples: the values a dimension holds, read from its
//! warehouse by this server and kept in its result cache.
//!
//! A sample is a result like any other, found by the key any run of its
//! statement is found by (`zsql_core::sample` builds the statement,
//! `zsql_exec` runs and keeps it). What is here is the API over that:
//! asking for samples, and what a server is told about how it samples.
//! See `docs/sampling.md`.

use crate::error::{ApiError, Input, Org, Params};
use crate::exec::{internal, settled};
use crate::{blocking, Shared};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use zsql_core::{LoadedSample, Model, SampleStatement};
use zsql_exec::{How, Kind, Record, SampleAsk, Status, Submit};
use zsql_semantic::SampleExpiry;

/// What a server is told about sampling.
#[derive(Debug, Clone)]
pub struct SampleSettings {
    /// Whether a modeller's `sample_sql` is run here (`ZSQL_SAMPLE_SQL`).
    pub own_sql: bool,
}

impl Default for SampleSettings {
    fn default() -> Self {
        SampleSettings { own_sql: true }
    }
}

/// The samples of a server.
pub(crate) struct Samples {
    pub(crate) settings: SampleSettings,
}

impl Samples {
    pub(crate) fn new(settings: SampleSettings) -> Samples {
        Samples { settings }
    }
}

fn invalid(message: impl Into<String>) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, "Invalid", message.into())
}

/// The most fields one request may ask to sample.
const FIELDS_MAX: usize = 200;

/// The longest a request for samples waits for them.
const LONGEST_WAIT: Duration = Duration::from_secs(60);

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct SampleRequest {
    /// Dimensions, each by its uid or its exact name.
    fields: Vec<String>,
    /// In place of each field's own; not remembered.
    #[serde(default)]
    sample_size: Option<i64>,
    /// A stored sample older than this does not answer.
    #[serde(default)]
    expiry: Option<String>,
    /// Run even though a sample would answer.
    #[serde(default)]
    fresh: bool,
    /// Seconds to wait for the samples before answering with their jobs.
    #[serde(default)]
    wait: Option<f64>,
    /// As on `/run`: what the datasource is opened with, over what was
    /// deployed.
    #[serde(default)]
    connection: Map<String, Value>,
    #[serde(default)]
    connections: Map<String, Value>,
}

/// The connection is never printed: it holds a secret.
impl std::fmt::Debug for SampleRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SampleRequest(…)")
    }
}

/// One field of a request for samples, as it was met.
enum Entry {
    Refused { field: String, why: String },
    Asked { field: String, statement: Arc<SampleStatement>, key: String, record: Box<Record>, how: How },
}

/// A sample's rows, read from its result into the form a page is cut
/// from.
pub(crate) fn load(runs: &zsql_exec::Runs, record: &Record, shape: zsql_core::Shape) -> Result<LoadedSample, ApiError> {
    let dir = runs.rows(record).map_err(internal)?;
    let lines = zsql_exec::Lines::open(&dir).map_err(internal)?;
    let mut text = Vec::new();
    lines
        .each_plain(|member| {
            text.extend_from_slice(&member);
            Ok(())
        })
        .map_err(internal)?;
    LoadedSample::build(text.split(|b| *b == b'\n'), shape).map_err(|why| {
        ApiError(StatusCode::INTERNAL_SERVER_ERROR, "Internal", format!("the sample {} could not be read: {why}", record.id))
    })
}

/// What a statement on `datasource` is opened with, over what was
/// deployed: the request's `connections` entry for it, or else its
/// `connection`.
fn sent_for(req: &SampleRequest, datasource: &str) -> Result<Map<String, Value>, ApiError> {
    match req.connections.get(datasource) {
        Some(Value::Object(m)) => Ok(m.clone()),
        Some(_) => Err(invalid(format!("connections.{datasource} is an object: the keys a probe takes"))),
        None => Ok(req.connection.clone()),
    }
}

/// How one sample job is asked for.
pub(crate) struct Ask<'a> {
    pub(crate) origin: &'static str,
    pub(crate) expiry: SampleExpiry,
    pub(crate) stale_ok: bool,
    pub(crate) fresh: bool,
    pub(crate) priority: u8,
    /// What the datasource is opened with, over what was deployed.
    pub(crate) sent: &'a Map<String, Value>,
}

/// Hands one sample's statement to the runs: answered by the sample
/// there is, joined to a job already reading it, or a job of its own.
pub(crate) fn submit(
    app: &Shared,
    (org, uid, branch): (&str, &str, &str),
    model: &Model,
    statement: &SampleStatement,
    ask: Ask<'_>,
) -> Result<(Record, How, zsql_datasource::Connection), ApiError> {
    let (conn, opened) = crate::exec::opened(app, (org, uid, branch), Kind::Sample, &statement.datasource_uid, ask.sent)?;
    // How long a run of the same statement may be answered by it: the
    // datasource's own `cache_ttl`. As a sample it is kept past that.
    let ttl = zsql_datasource::CacheTtl::resolve(None, &conn.uid, conn.cache_ttl).map_err(invalid)?;
    let (record, how) = app
        .runs
        .submit(Submit {
            kind: Kind::Sample,
            org_uid: org.into(),
            project_uid: uid.into(),
            branch: branch.into(),
            datasource_uid: statement.datasource_uid.clone(),
            tables: model.tables_read(&statement.datasource_uid, &statement.sql),
            sql: statement.sql.clone(),
            spec: None,
            expr: None,
            presentation: None,
            row_limit: statement.sample_size.map(|n| n as u64 + 1),
            cache_key: Some(zsql_exec::run_cache_key(org, uid, &statement.sql)),
            cache_ttl: ttl,
            fresh: ask.fresh,
            timeout: conn.timeout(),
            max_concurrent: Some(crate::exec::cap_of(app, &conn)),
            priority: ask.priority,
            parent_id: None,
            secret: crate::exec::kept(ask.sent),
            pool_key: opened.pool_key,
            close_first: opened.close_first,
            open: opened.open,
            sample: Some(SampleAsk { origin: ask.origin, expiry: ask.expiry, stale_ok: ask.stale_ok }),
        })
        .map_err(internal)?;
    Ok((record, how, conn))
}

fn asked(app: &Shared, scope: (&str, &str, &str), req: &SampleRequest) -> Result<(Vec<Entry>, Option<String>), ApiError> {
    let (org, uid, branch) = scope;
    let model = app.model(org, uid, branch)?;
    if req.fields.is_empty() || req.fields.len() > FIELDS_MAX {
        return Err(invalid(format!("fields names between 1 and {FIELDS_MAX} dimensions; this names {}", req.fields.len())));
    }
    if let Some(size) = req.sample_size.filter(|n| !(1..=zsql_semantic::MAX_SAMPLE_SIZE).contains(n)) {
        return Err(invalid(format!("sample_size {size} is not between 1 and {}", zsql_semantic::MAX_SAMPLE_SIZE)));
    }
    let expiry = req.expiry.as_deref().map(SampleExpiry::parse).transpose().map_err(|e| invalid(format!("expiry: {e}")))?;
    // Every name first: one that is no dimension refuses the request
    // before anything runs for the others.
    let mut fields = Vec::with_capacity(req.fields.len());
    for name in &req.fields {
        crate::reads::check_term(name)?;
        fields.push(model.dimension_exactly(name)?);
    }
    // What can be sampled, each resolved to its statement.
    let mut planned = Vec::with_capacity(fields.len());
    for field in fields {
        let statement =
            model.sampling_of(field, app.samples.settings.own_sql).and_then(|()| model.sample_statement(field, req.sample_size));
        planned.push((field, statement));
    }
    // One `connection` cannot be meant for two warehouses.
    let mut datasources: Vec<&str> = planned.iter().filter_map(|(_, s)| s.as_ref().ok().map(|s| s.datasource_uid.as_str())).collect();
    datasources.sort_unstable();
    datasources.dedup();
    if !req.connection.is_empty() && datasources.iter().filter(|d| !req.connections.contains_key(**d)).count() > 1 {
        return Err(invalid(format!(
            "these fields are sampled on several datasources ({}), and one connection cannot open them all: send connections, with an entry for each",
            datasources.join(", ")
        )));
    }
    let mut entries = Vec::with_capacity(planned.len());
    let mut met: HashMap<String, (Record, How)> = HashMap::new();
    for (field, statement) in planned {
        let statement = match statement {
            Ok(s) => s,
            Err(e) => {
                entries.push(Entry::Refused { field: field.uid.clone(), why: e.message });
                continue;
            }
        };
        let key = zsql_exec::run_cache_key(org, uid, &statement.sql);
        // Two fields that plan the same statement are one sample.
        let (record, how) = match met.get(&key) {
            Some(found) => found.clone(),
            None => {
                let sent = sent_for(req, &statement.datasource_uid)?;
                let ask = Ask {
                    origin: "request",
                    expiry: expiry.unwrap_or_else(|| model.sample_expiry_of(field, &statement.datasource_uid).0),
                    stale_ok: false,
                    fresh: req.fresh,
                    priority: 0,
                    sent: &sent,
                };
                let (record, how, _) = submit(app, scope, &model, &statement, ask)?;
                met.insert(key.clone(), (record.clone(), how));
                (record, how)
            }
        };
        entries.push(Entry::Asked { field: field.uid.clone(), statement, key, record: Box::new(record), how });
    }
    // The jobs are a group, so one cancel reaches whatever still runs.
    let mut jobs: Vec<&str> = entries
        .iter()
        .filter_map(|e| match e {
            Entry::Asked { record, .. } => Some(record.id.as_str()),
            Entry::Refused { .. } => None,
        })
        .collect();
    jobs.sort_unstable();
    jobs.dedup();
    if jobs.is_empty() {
        return Ok((entries, None));
    }
    let kept = serde_json::to_string(&jobs.iter().map(|id| json!({ "id": id, "columns": null })).collect::<Vec<_>>())
        .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, "Internal", e.to_string()))?;
    let id = format!("{}{}", crate::exec::GROUP_PREFIX, &zsql_exec::sha256(&format!("{org}\n{uid}\n{branch}\nsample\n{kept}"))[..20]);
    app.runs
        .jobs()
        .put_group(&zsql_exec::Group { id: id.clone(), org_uid: org.into(), project_uid: uid.into(), branch: branch.into(), parts: kept })
        .map_err(internal)?;
    Ok((entries, Some(id)))
}

/// How a request's wait is read: none is not waiting at all.
fn wait_of(asked: Option<f64>) -> Result<Duration, ApiError> {
    match asked {
        None => Ok(Duration::ZERO),
        Some(s) if s.is_finite() && s >= 0.0 => Ok(Duration::from_secs_f64(s.min(LONGEST_WAIT.as_secs_f64()))),
        Some(_) => Err(invalid("wait is a number of seconds, zero or more")),
    }
}

fn how_of(how: How) -> &'static str {
    match how {
        How::Hit => "hit",
        How::Attached => "attached",
        How::Started => "started",
    }
}

/// `POST /projects/{uid}/branches/{branch}/sample`: samples the named
/// dimensions, or finds the samples there are. 202 with the jobs, or
/// 200 once every one has ended within `wait`. Values are never in the
/// answer: `GET .../values/{dim}` reads them.
pub(crate) async fn sample(
    State(app): State<Shared>,
    Org(org): Org,
    Params((uid, branch)): Params<(String, String)>,
    Input(req): Input<SampleRequest>,
) -> Result<Response, ApiError> {
    let wait = wait_of(req.wait)?;
    let (entries, group) = {
        let (app, org, uid, branch) = (app.clone(), org.clone(), uid.clone(), branch.clone());
        blocking(move || asked(&app, (&org, &uid, &branch), &req)).await?
    };
    let deadline = std::time::Instant::now() + wait;
    let mut samples = Vec::with_capacity(entries.len());
    let (mut running, mut failed) = (false, false);
    let mut first_job = None;
    for entry in entries {
        match entry {
            Entry::Refused { field, why } => samples.push(json!({ "field": field, "status": "refused", "why": why })),
            Entry::Asked { field, statement, key, record, how } => {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                let record = settled(&app, *record, left).await?;
                first_job.get_or_insert_with(|| record.id.clone());
                running |= !record.status.is_final();
                failed |= record.status.is_final() && record.status != Status::Succeeded;
                let mut body = json!({
                    "field": field,
                    "sample": zsql_exec::sample_id(&key),
                    "how": how_of(how),
                    "status": record.status,
                    "job": record.id,
                    "datasource": record.datasource_uid,
                    "tables": record.tables,
                });
                if record.status == Status::Succeeded {
                    body["sampled_at"] = json!(record.finished_at);
                    let (runs, read, statement) = (app.runs.clone(), record.clone(), statement.clone());
                    let loaded = blocking(move || load(&runs, &read, statement.shape())).await?;
                    body["values"] = json!(loaded.len());
                    body["complete"] = json!(loaded.stats().complete);
                } else if record.status.is_final() {
                    body["reason"] = json!(record.reason);
                    body["error"] = json!(record.error.as_deref().and_then(|e| e.lines().next()));
                }
                samples.push(body);
            }
        }
    }
    let Some(group) = group else {
        // Nothing could be sampled: the refusal, with why for each.
        let message = "none of these fields can be sampled: see samples for why each was refused";
        let body = json!({ "error": { "class": "NotSampled", "message": message }, "samples": samples });
        return Ok((StatusCode::BAD_REQUEST, Json(body)).into_response());
    };
    let status = if running {
        "running"
    } else if failed {
        "failed"
    } else {
        "succeeded"
    };
    let code = if running { StatusCode::ACCEPTED } else { StatusCode::OK };
    let mut response = (code, Json(json!({ "id": group, "status": status, "samples": samples }))).into_response();
    response.extensions_mut().insert(crate::jobs::Outcome { outcome: "sample", job: first_job });
    Ok(response)
}
