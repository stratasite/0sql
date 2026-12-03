//! The jobs of an org, for the application in front to show and act
//! on: a page of them, counts, one with its detail, and a cancel; and
//! the log of every request, which says what made no job too. Every
//! kind of job is here: a semantic query, a caller's own SQL, a data
//! prep run (`docs/run-lifecycle.md`).
//!
//! ```text
//! GET  /jobs                ?type=&status=&reason=&project=&branch=&datasource=&dataset=&since=&until=&limit=&cursor=
//! GET  /jobs/summary        ?since=&project=&datasource=
//! GET  /jobs/{id}
//! POST /jobs/{id}/cancel
//! GET  /requests            ?kind=&outcome=&project=&job_id=&since=&until=&limit=&cursor=
//! GET  /status              the server's own: seats, connections, disk, the queue
//! ```
//!
//! A page is newest first, keyed on the order jobs were made, so a page
//! neither skips nor repeats while new jobs arrive: `next_cursor` asks
//! for the one after. `since` and `until` are RFC 3339 times, or a span
//! back from now (`30m`, `24h`, `7d`).

use crate::error::{ApiError, Org, Params, Search};
use crate::{blocking, Shared};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Instant;
use zsql_exec::{JobFilter, RequestFilter, RequestRow};

/// Jobs on a page when the request does not say, and the most it may.
const PAGE: usize = 50;
const PAGE_MAX: usize = 500;

fn invalid(m: impl Into<String>) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, "Invalid", m.into())
}

fn internal(e: zsql_exec::Error) -> ApiError {
    crate::exec::internal(e)
}

/// A time as a filter takes it: RFC 3339, or a span back from now.
fn when(text: Option<&str>, name: &str) -> Result<Option<i64>, ApiError> {
    let Some(text) = text.map(str::trim).filter(|t| !t.is_empty()) else { return Ok(None) };
    if let Some(secs) = zsql_exec::parse_rfc3339(text) {
        return Ok(Some(secs as i64 * 1000));
    }
    let refused = || invalid(format!("{name} is an RFC 3339 time or a span back from now: 30m, 24h, 7d"));
    let Some((at, unit)) = text.char_indices().last() else { return Err(refused()) };
    let n: i64 = text[..at].parse().map_err(|_| refused())?;
    let per = match unit {
        's' => 1,
        'm' => 60,
        'h' => 3600,
        'd' => 86_400,
        _ => return Err(refused()),
    };
    let ms = n.checked_mul(per).and_then(|s| s.checked_mul(1000)).ok_or_else(refused)?;
    Ok(Some(zsql_exec::now_ms().saturating_sub(ms)))
}

fn page(limit: Option<usize>) -> Result<usize, ApiError> {
    match limit {
        None => Ok(PAGE),
        Some(n) if (1..=PAGE_MAX).contains(&n) => Ok(n),
        Some(_) => Err(invalid(format!("limit is between 1 and {PAGE_MAX}"))),
    }
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListQuery {
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    datasource: Option<String>,
    #[serde(default)]
    dataset: Option<String>,
    /// What started a sample job: request, read, refresh or presample.
    #[serde(default)]
    origin: Option<String>,
    #[serde(default)]
    since: Option<String>,
    #[serde(default)]
    until: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    cursor: Option<i64>,
}

pub(crate) async fn list(State(app): State<Shared>, Org(org): Org, Search(q): Search<ListQuery>) -> Result<Json<Value>, ApiError> {
    if let Some(kind) = q.kind.as_deref().filter(|k| !["semantic", "sql", "sample", "prep"].contains(k)) {
        return Err(invalid(format!("type is semantic, sql, sample or prep; it is {kind}")));
    }
    if let Some(origin) = q.origin.as_deref().filter(|o| !["request", "read", "refresh", "presample"].contains(o)) {
        return Err(invalid(format!("origin is request, read, refresh or presample; it is {origin}")));
    }
    if let Some(status) = q.status.as_deref().filter(|s| !["queued", "running", "succeeded", "failed", "cancelled"].contains(s)) {
        return Err(invalid(format!("status is queued, running, succeeded, failed or cancelled; it is {status}")));
    }
    let filter = JobFilter {
        kind: q.kind,
        status: q.status,
        reason: q.reason,
        project_uid: q.project,
        branch: q.branch,
        datasource_uid: q.datasource,
        dataset: q.dataset,
        origin: q.origin,
        since: when(q.since.as_deref(), "since")?,
        until: when(q.until.as_deref(), "until")?,
    };
    let limit = page(q.limit)?;
    let jobs = app.runs.jobs().clone();
    let rows = blocking(move || jobs.list(&org, &filter, q.cursor, limit).map_err(internal)).await?;
    let next = (rows.len() == limit).then(|| rows.last().map(|r| r.seq)).flatten();
    Ok(Json(json!({ "jobs": rows, "next_cursor": next })))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct SummaryQuery {
    #[serde(default)]
    since: Option<String>,
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    datasource: Option<String>,
}

pub(crate) async fn summary(State(app): State<Shared>, Org(org): Org, Search(q): Search<SummaryQuery>) -> Result<Json<Value>, ApiError> {
    let since = when(Some(q.since.as_deref().unwrap_or("24h")), "since")?.unwrap_or(0);
    let filter = JobFilter { project_uid: q.project.clone(), datasource_uid: q.datasource, since: Some(since), ..JobFilter::default() };
    let (jobs, requests) = (app.runs.jobs().clone(), app.runs.requests().clone());
    blocking(move || {
        let mut out = jobs.summary(&org, &filter).map_err(internal)?;
        let outcomes = requests.outcomes(&org, q.project.as_deref(), since).map_err(internal)?;
        let n = |k: &str| outcomes.get(k).and_then(Value::as_i64).unwrap_or(0);
        let looked = n("hit") + n("attached") + n("started");
        out["requests"] = json!({
            "by_outcome": outcomes,
            "cache_hit_ratio": (looked > 0).then(|| n("hit") as f64 / looked as f64),
        });
        out["since"] = json!(said(since));
        Ok(Json(out))
    })
    .await
}

fn said(ms: i64) -> String {
    let secs = (ms.max(0) / 1000) as u64;
    // The same arithmetic the records use.
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, (rem % 3600) / 60, rem % 60)
}

/// A job of the org asking: its row, and its detail: the record of a
/// statement, or the record of a prep run. A job of another org is not
/// there, in the same words as one nobody ever had.
async fn of_org(app: &Shared, org: &str, id: &str) -> Result<zsql_exec::JobRow, ApiError> {
    let (jobs, asked) = (app.runs.jobs().clone(), id.to_string());
    let row = blocking(move || jobs.row(&asked).map_err(internal)).await?;
    row.filter(|r| r.org_uid == org).ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "NotFound", format!("no job {id}")))
}

pub(crate) async fn get(State(app): State<Shared>, Org(org): Org, Params((id,)): Params<(String,)>) -> Result<Json<Value>, ApiError> {
    let row = of_org(&app, &org, &id).await?;
    let (runs, kind) = (app.runs.clone(), row.kind.clone());
    let detail = blocking(move || {
        Ok(match kind.as_str() {
            "prep" => runs.jobs().prep(&id).map_err(internal)?.and_then(|p| serde_json::from_str::<Value>(&p.record).ok()),
            _ => runs.get(&id).map_err(internal)?.and_then(|r| serde_json::to_value(r).ok()),
        })
    })
    .await?;
    let mut out = serde_json::to_value(&row).unwrap_or(Value::Null);
    out["detail"] = detail.unwrap_or(Value::Null);
    Ok(Json(out))
}

/// Cancels a job for everyone waiting on it: 202, the job as it now
/// stands. One queued is cancelled now; one running is asked to stop,
/// and its warehouse told where its transport can be, and says
/// `cancelled` once it has. A prep run's pulls are cancelled with it,
/// and a group's (`g-`) parts with it.
pub(crate) async fn cancel(State(app): State<Shared>, Org(org): Org, Params((id,)): Params<(String,)>) -> Result<Response, ApiError> {
    // A group's id cancels every part of it still running.
    if id.starts_with(crate::exec::GROUP_PREFIX) {
        let group = crate::exec::cancel_group(&app, &org, &id).await?;
        return Ok((StatusCode::ACCEPTED, Json(group)).into_response());
    }
    of_org(&app, &org, &id).await?;
    let (runs, asked) = (app.runs.clone(), id.clone());
    blocking(move || runs.cancel(&asked).map(|_| ()).map_err(internal)).await?;
    let row = of_org(&app, &org, &id).await?;
    Ok((StatusCode::ACCEPTED, Json(row)).into_response())
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct RequestsQuery {
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    outcome: Option<String>,
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    job_id: Option<String>,
    #[serde(default)]
    since: Option<String>,
    #[serde(default)]
    until: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    cursor: Option<i64>,
}

pub(crate) async fn requests(State(app): State<Shared>, Org(org): Org, Search(q): Search<RequestsQuery>) -> Result<Json<Value>, ApiError> {
    let filter = RequestFilter {
        kind: q.kind,
        outcome: q.outcome,
        project_uid: q.project,
        job_id: q.job_id,
        since: when(q.since.as_deref(), "since")?,
        until: when(q.until.as_deref(), "until")?,
    };
    let limit = page(q.limit)?;
    let requests = app.runs.requests().clone();
    let rows = blocking(move || requests.list(&org, &filter, q.cursor, limit).map_err(internal)).await?;
    let next = (rows.len() == limit).then(|| rows.last().and_then(|r| r.seq)).flatten();
    Ok(Json(json!({ "requests": rows, "next_cursor": next })))
}

/// The server's own state, across every org: its worker threads and
/// those running a statement, warehouse connections kept, the disk its
/// results take, what is queued and running, and request rows dropped.
pub(crate) async fn status(State(app): State<Shared>) -> Result<Json<Value>, ApiError> {
    let runs = app.runs.clone();
    let app = app.clone();
    blocking(move || {
        let (workers, running) = runs.workers();
        let prep = app
            .prep
            .as_ref()
            .map(|p| json!({ "at_once": p.settings().at_once, "running_here": p.running_here(), "session_bytes": p.session_bytes() }));
        Ok(Json(json!({
            "prep": prep,
            "version": env!("CARGO_PKG_VERSION"),
            "workers": workers,
            "running_here": running,
            "idle_connections": runs.idle_connections(),
            "result_bytes": runs.disk_bytes(),
            "jobs": runs.jobs().totals().map_err(internal)?,
            "requests_dropped": runs.requests_dropped(),
            "samples": app.samples.status(),
            "idle": app.idle.status(),
        })))
    })
    .await
}

/// How a request was met, for the request log: what its handler says,
/// when it knows more than the status does.
#[derive(Clone, Debug)]
pub(crate) struct Outcome {
    pub(crate) outcome: &'static str,
    pub(crate) job: Option<String>,
}

/// The most of a failed request's body the log keeps.
const BODY_KEPT: usize = 4096;

/// The id a request is logged under, returned in this header.
pub(crate) const REQUEST_ID: &str = "zsql-request-id";

/// The kind of a read of values in the request log.
const VALUES: &str = "values";

/// The requests the log keeps: what runs, plans, or asks for a run; by
/// kind, with the org, project and branch the path names.
fn kind_of(method: &axum::http::Method, path: &str) -> Option<(&'static str, String, Option<String>, Option<String>)> {
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    let (org, rest) = match parts.as_slice() {
        ["orgs", org, rest @ ..] => (org.to_string(), rest),
        rest => (crate::names::DEFAULT_ORG.to_string(), rest),
    };
    // A read of values is logged only when it waited on a job, which
    // the layer finds out from its answer.
    if let (&axum::http::Method::GET, ["projects", p, "branches", b, "values", _]) = (method, rest) {
        return Some((VALUES, org, Some(p.to_string()), Some(b.to_string())));
    }
    if method != axum::http::Method::POST {
        return None;
    }
    let (kind, project, branch) = match rest {
        ["projects", p, "branches", b, "run"] => ("run", Some(p), Some(b)),
        ["projects", p, "branches", b, "sql-exec"] => ("sql_exec", Some(p), Some(b)),
        ["projects", p, "branches", b, "sample"] => ("sample", Some(p), Some(b)),
        ["projects", p, "branches", b, "sql"] => ("plan", Some(p), Some(b)),
        ["projects", p, "branches", b, "blend"] => ("blend", Some(p), Some(b)),
        ["projects", p, "runs"] => ("prep_run", Some(p), None),
        ["mcp"] => ("mcp", None, None),
        _ => return None,
    };
    Some((kind, org, project.map(|p| p.to_string()), branch.map(|b| b.to_string())))
}

/// The request log's layer: each request that runs, plans or asks for a
/// run is given an id, returned in [`REQUEST_ID`], and logged with how
/// it was met, how long it took and its status; with its body and the
/// first line of its error when it failed. The log is written behind the
/// request, never in its way.
pub(crate) async fn logged(State(app): State<Shared>, req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let Some((kind, org, project, branch)) = kind_of(req.method(), req.uri().path()) else { return next.run(req).await };
    // A body past what these routes take is left whole for the route's
    // own limit to refuse.
    let length = req.headers().get(axum::http::header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()?.parse::<usize>().ok());
    if length.is_some_and(|n| n > crate::run::JSON_LIMIT) {
        return next.run(req).await;
    }
    let received = Instant::now();
    let at = zsql_exec::now_ms();
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let id = format!("q-{}", &zsql_exec::sha256(&format!("{at}\n{n}\n{}", std::process::id()))[..20]);
    // The body is small JSON on every route logged here; it is kept only
    // if the request fails, and for MCP read for the tool it calls.
    let (parts, body) = req.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, crate::run::JSON_LIMIT).await else {
        return ApiError(
            StatusCode::PAYLOAD_TOO_LARGE,
            "TooLarge",
            format!("a request body here is at most {} bytes", crate::run::JSON_LIMIT),
        )
        .into_response();
    };
    let kind = if kind == "mcp" {
        let call: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        match (call["method"].as_str(), call["params"]["name"].as_str()) {
            (Some("tools/call"), Some(tool)) => format!("mcp:{tool}"),
            _ => return next.run(axum::extract::Request::from_parts(parts, axum::body::Body::from(bytes))).await,
        }
    } else {
        kind.to_string()
    };
    let mut response = next.run(axum::extract::Request::from_parts(parts, axum::body::Body::from(bytes.clone()))).await;
    let status = response.status();
    let told = response.extensions().get::<Outcome>().cloned();
    // A read answered from the sample there is leaves no row: a
    // dropdown must not push everything else out of the log.
    if kind == VALUES && told.is_none() {
        return response;
    }
    let (outcome, job) = match told {
        Some(o) => (o.outcome, o.job),
        None => (
            match status.as_u16() {
                200..=299 => {
                    if kind == "plan" {
                        "planned"
                    } else {
                        "answered"
                    }
                }
                503 => "refused_busy",
                422 => "plan_failed",
                400..=499 => "refused_invalid",
                _ => "error",
            },
            None,
        ),
    };
    let failed = status.is_client_error() || status.is_server_error();
    // What was asked is kept only where it says why it failed: refused as
    // invalid, or not planned.
    let kept = matches!(status.as_u16(), 400 | 422);
    let error = if failed {
        let (parts, body) = response.into_parts();
        let text = axum::body::to_bytes(body, 1 << 20).await.unwrap_or_default();
        let said: Value = serde_json::from_slice(&text).unwrap_or(Value::Null);
        let first = said["error"]["message"].as_str().map(|m| m.lines().next().unwrap_or_default().to_string());
        response = Response::from_parts(parts, axum::body::Body::from(text));
        first
    } else {
        None
    };
    if let Ok(v) = axum::http::HeaderValue::from_str(&id) {
        response.headers_mut().insert(REQUEST_ID, v);
    }
    let total_ms = received.elapsed().as_millis() as i64;
    tracing::info!(
        target: "zsql::request",
        request = %id,
        org = %org,
        project = project.as_deref().unwrap_or(""),
        kind = %kind,
        outcome,
        job = job.as_deref().unwrap_or(""),
        status = status.as_u16(),
        ms = total_ms as u64,
        "request"
    );
    app.runs.log_request(RequestRow {
        seq: None,
        id,
        received_at: said(at),
        org_uid: org,
        project_uid: project,
        branch,
        kind,
        outcome: outcome.to_string(),
        job_id: job,
        total_ms,
        http_status: status.as_u16(),
        error,
        body: kept.then(|| redacted(&bytes)),
    });
    response
}

/// A request's body as the log may keep it: its connection, and any
/// secret anywhere in it, left out.
fn redacted(bytes: &[u8]) -> String {
    fn strip(v: &mut Value) {
        match v {
            Value::Object(map) => {
                map.retain(|k, _| k != "connection" && k != "connections" && !zsql_datasource::SECRET_FIELDS.contains(&k.as_str()));
                map.values_mut().for_each(strip);
            }
            Value::Array(items) => items.iter_mut().for_each(strip),
            _ => {}
        }
    }
    let mut text = match serde_json::from_slice::<Value>(bytes) {
        Ok(mut v) => {
            strip(&mut v);
            v.to_string()
        }
        Err(_) => "(not JSON; not kept)".into(),
    };
    if text.len() > BODY_KEPT {
        let mut end = BODY_KEPT;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str("…(cut)");
    }
    text
}

#[cfg(test)]
mod tests {
    /// What the log keeps of a failed request has no credential in it,
    /// sent for one datasource or for each.
    #[test]
    fn a_kept_body_has_no_connection() {
        let body = serde_json::json!({
            "spec": { "projections": [] },
            "connection": { "password": "p1" },
            "connections": { "dw": { "password": "p2" } },
        });
        let kept = super::redacted(body.to_string().as_bytes());
        assert!(!kept.contains("p1") && !kept.contains("p2") && kept.contains("projections"), "{kept}");
    }
}
