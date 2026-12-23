//! Dimension samples: the values a dimension holds, read from its
//! warehouse by this server and kept in its result cache.
//!
//! A sample is a result like any other, found by the key any run of its
//! statement is found by (`zsql_core::sample` builds the statement,
//! `zsql_exec` runs and keeps it). What is here is the API over that:
//! asking for samples, and what a server is told about how it samples.
//! See `docs/sampling.md`.

use crate::error::{ApiError, Input, Org, Params, Search};
use crate::exec::{internal, settled};
use crate::{blocking, Shared};
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use zsql_core::{LoadedSample, Match, Model, SampleStatement, Shape};
use zsql_exec::{How, Kind, Record, SampleAsk, Status, Submit};
use zsql_semantic::SampleExpiry;

/// What a server is told about sampling.
#[derive(Debug, Clone)]
pub struct SampleSettings {
    /// Whether a modeller's `sample_sql` is run here (`ZSQL_SAMPLE_SQL`).
    pub own_sql: bool,
    /// The most memory the rows of samples may take, in bytes
    /// (`ZSQL_SAMPLE_MEMORY`): past it, the one read longest ago is let
    /// go, and read from its result when it is next asked for.
    pub memory: u64,
    /// How long rows nothing reads stay in memory (`ZSQL_SAMPLE_IDLE`).
    pub idle: Duration,
    /// Whether a read of a dimension that has no sample starts one
    /// (`ZSQL_AUTOSAMPLE`).
    pub autosample: bool,
    /// How long a sample nothing reads is kept (`ZSQL_SAMPLE_KEEP`):
    /// past it the sample loses its mark, and its result goes as any
    /// other does.
    pub keep: Duration,
    /// The most values a sample may hold (`ZSQL_SAMPLE_SIZE_MAX`): a
    /// field that says more is sampled at this many, with a warning,
    /// and a read that asks for more is refused.
    pub size_max: i64,
}

impl Default for SampleSettings {
    fn default() -> Self {
        SampleSettings {
            own_sql: true,
            memory: default_memory(),
            idle: Duration::from_secs(3600),
            autosample: true,
            keep: Duration::from_secs(30 * 86_400),
            size_max: zsql_semantic::DEFAULT_SAMPLE_SIZE_MAX,
        }
    }
}

/// A tenth of the memory this machine has free as the server starts,
/// or of all it has where that cannot be told.
pub fn default_memory() -> u64 {
    available_memory().map_or(256 << 20, |bytes| bytes / 10)
}

fn available_memory() -> Option<u64> {
    // What a cgroup allows this process, when that is less.
    let allowed = std::fs::read_to_string("/sys/fs/cgroup/memory.max").ok().and_then(|text| text.trim().parse::<u64>().ok());
    if let Ok(text) = std::fs::read_to_string("/proc/meminfo") {
        let kb = text
            .lines()
            .find_map(|line| line.strip_prefix("MemAvailable:"))
            .and_then(|rest| rest.trim().trim_end_matches("kB").trim().parse::<u64>().ok());
        if let Some(kb) = kb {
            return Some(allowed.map_or(kb * 1024, |max| max.min(kb * 1024)));
        }
    }
    // SAFETY: sysconf reads two constants of the system and touches no
    // memory of ours.
    let (pages, size) = unsafe { (libc::sysconf(libc::_SC_PHYS_PAGES), libc::sysconf(libc::_SC_PAGESIZE)) };
    (pages > 0 && size > 0).then(|| pages as u64 * size as u64)
}

/// A size as `ZSQL_SAMPLE_MEMORY` gives one: bytes, or a number with
/// `k`, `m` or `g`, or a share of the memory free at start as `10%`.
pub fn memory_of(text: &str) -> Result<u64, String> {
    let text = text.trim().to_lowercase();
    let wrong = || format!("a size is bytes, or a number with k, m or g (512m, 2g), or a share of free memory (10%); it is {text}");
    if let Some(share) = text.strip_suffix('%') {
        let share: u64 = share.trim().parse().map_err(|_| wrong())?;
        if !(1..=100).contains(&share) {
            return Err(wrong());
        }
        return Ok(available_memory().map_or(256 << 20, |bytes| bytes / 100 * share));
    }
    // `b` may close any of them: 512mb, and a plain count of bytes too.
    let bare = text.strip_suffix('b').unwrap_or(&text);
    let (digits, unit) = match bare.char_indices().last() {
        Some((at, 'k')) => (&bare[..at], 1u64 << 10),
        Some((at, 'm')) => (&bare[..at], 1 << 20),
        Some((at, 'g')) => (&bare[..at], 1 << 30),
        _ => (bare, 1),
    };
    digits.trim().parse::<u64>().ok().and_then(|n| n.checked_mul(unit)).ok_or_else(wrong)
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
    // No more of the result than a sample is read from: the members
    // past those rows stay packed.
    lines
        .first_plain(shape.rows_read() as u64, |member| {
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
    /// The most the job may take, its time queued included, when that
    /// is less than the datasource's own timeout.
    pub(crate) within: Option<Duration>,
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
            row_limit: Some(statement.rows_read()),
            cache_key: Some(zsql_exec::run_cache_key(org, uid, &statement.sql)),
            cache_ttl: ttl,
            fresh: ask.fresh,
            timeout: ask.within.map_or(conn.timeout(), |within| conn.timeout().min(within)),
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
    let most = app.samples.settings.size_max;
    if let Some(size) = req.sample_size.filter(|n| !(1..=most).contains(n)) {
        return Err(invalid(format!("sample_size {size} is not between 1 and {most}, this server's most (ZSQL_SAMPLE_SIZE_MAX)")));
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
            model.sampling_of(field, app.samples.settings.own_sql).and_then(|()| model.sample_statement(field, req.sample_size, most));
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
                    within: None,
                };
                let (record, how, _) = submit(app, scope, &model, &statement, ask)?;
                app.samples.expect(&app.runs, &key, &record);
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
                if record.status.is_final() {
                    // The runs tell the samples of every job that ends,
                    // but after they wake whoever waited on it: said
                    // here too, so what this request is told is what
                    // its next read finds.
                    let (app, ended) = (app.clone(), record.clone());
                    blocking(move || {
                        app.samples.changed(&app.runs, Some(&ended));
                        Ok(())
                    })
                    .await?;
                }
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
                if let Some(warnings) = warnings_of(&statement) {
                    body["warnings"] = warnings;
                }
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

// ------------------------------------------------------------ in memory

/// A sample's rows as they are served, with the first page as gzip.
pub(crate) struct Body {
    pub(crate) loaded: LoadedSample,
    shape: Shape,
    /// The first page at the default size, gzipped: a member of a
    /// response that is sent as gzip.
    first_gzip: Vec<u8>,
    bytes: u64,
}

/// What is known of the sample under one key: the result it is read
/// from, and its rows while they are in memory.
pub(crate) struct Head {
    /// The key it is found by.
    key: String,
    pub(crate) record: Record,
    /// When its rows were read, in seconds.
    pub(crate) sampled_at: i64,
    /// Bytes its result takes on disk.
    result_bytes: Option<u64>,
    body: Mutex<Option<Arc<Body>>>,
    /// Held while its rows are read from their result.
    loading: Mutex<()>,
    /// When it was last read, in milliseconds.
    used: AtomicI64,
    /// Reads not yet written to the `samples` table.
    reads: AtomicU64,
    /// Set when its result may have changed underneath: looked up
    /// again before it is next served.
    verify: AtomicBool,
    /// When a result not yet marked as a sample stops answering, in
    /// milliseconds: past it the sweep may clear its rows away, so it
    /// is looked up again. 0 for one that is kept.
    lapses: AtomicI64,
    /// When a read was first answered from it stale, in milliseconds;
    /// 0 until one is. Idle work refreshes these first.
    pub(crate) flagged: AtomicI64,
}

impl Head {
    /// Whether it is a result nothing keeps that has stopped answering.
    fn lapsed(&self) -> bool {
        let at = self.lapses.load(Ordering::Relaxed);
        at != 0 && now_ms() >= at
    }
}

/// Why the last sample job for a key failed, and how often in a row.
#[derive(Debug, Clone)]
pub(crate) struct Failure {
    /// The job that failed last.
    pub(crate) job: String,
    pub(crate) error: String,
    /// When, in milliseconds since the epoch.
    pub(crate) at: i64,
    pub(crate) count: u32,
}

/// The samples of a server: which key has one, and the rows of those
/// read lately, within a cap on the memory they take.
pub(crate) struct Samples {
    pub(crate) settings: SampleSettings,
    /// By cache key: the sample there is, or that there is none.
    heads: RwLock<HashMap<String, Option<Arc<Head>>>>,
    /// Counts every change the runs report, so a lookup that raced one
    /// is not kept.
    epoch: AtomicU64,
    /// Bytes of rows held in memory.
    held: AtomicU64,
    evictions: AtomicU64,
    cold_loads: AtomicU64,
    /// The job reading each key now, as far as this server started or
    /// joined it.
    pending: Mutex<HashMap<String, String>>,
    failures: Mutex<HashMap<String, Failure>>,
}

fn now_ms() -> i64 {
    zsql_exec::now_ms()
}

impl Samples {
    pub(crate) fn new(settings: SampleSettings) -> Samples {
        Samples {
            settings,
            heads: RwLock::new(HashMap::new()),
            epoch: AtomicU64::new(0),
            held: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            cold_loads: AtomicU64::new(0),
            pending: Mutex::new(HashMap::new()),
            failures: Mutex::new(HashMap::new()),
        }
    }

    /// What is known of `key` without looking anything up: the sample,
    /// that there is none, or (the outer `None`) nothing yet.
    fn known(&self, key: &str) -> Option<Option<Arc<Head>>> {
        match crate::read(&self.heads).get(key) {
            Some(Some(head)) if head.verify.load(Ordering::Relaxed) || head.lapsed() => None,
            Some(found) => Some(found.clone()),
            None => None,
        }
    }

    /// The sample under `key`, looked up in the jobs when memory does
    /// not say.
    pub(crate) fn head(&self, runs: &zsql_exec::Runs, key: &str) -> Result<Option<Arc<Head>>, ApiError> {
        if let Some(known) = self.known(key) {
            return Ok(known);
        }
        let epoch = self.epoch.load(Ordering::SeqCst);
        let found = self.look_up(runs, key)?;
        // Kept only if nothing changed while it was read.
        let mut heads = crate::write(&self.heads);
        if self.epoch.load(Ordering::SeqCst) != epoch {
            return Ok(found);
        }
        Ok(self.put(&mut heads, key, found))
    }

    fn look_up(&self, runs: &zsql_exec::Runs, key: &str) -> Result<Option<Arc<Head>>, ApiError> {
        let Some(record) = runs.sample(key).map_err(internal)? else { return Ok(None) };
        let result_bytes = runs.jobs().row(&record.id).map_err(internal)?.and_then(|row| row.result_bytes);
        let sampled_at = record.finished_at.as_deref().and_then(zsql_exec::parse_rfc3339).unwrap_or(0) as i64;
        // A run's result that no sample has read yet goes at its
        // `cache_ttl`, like any other.
        let lapses = match record.expires_at.as_deref() {
            _ if record.sample => 0,
            Some(zsql_exec::NEVER_EXPIRES) => 0,
            Some(at) => zsql_exec::parse_rfc3339(at).map_or(1, |secs| (secs as i64).saturating_mul(1000).max(1)),
            None => 1,
        };
        Ok(Some(Arc::new(Head {
            key: key.to_string(),
            record,
            sampled_at,
            result_bytes,
            body: Mutex::new(None),
            loading: Mutex::new(()),
            used: AtomicI64::new(now_ms()),
            reads: AtomicU64::new(0),
            verify: AtomicBool::new(false),
            lapses: AtomicI64::new(lapses),
            flagged: AtomicI64::new(0),
        })))
    }

    /// Puts what was found for `key` in place of what was known. Rows
    /// in memory are kept when they are still that result's.
    fn put(&self, heads: &mut HashMap<String, Option<Arc<Head>>>, key: &str, found: Option<Arc<Head>>) -> Option<Arc<Head>> {
        let old = heads.remove(key).flatten();
        if let Some(old) = old {
            let body = crate::lock(&old.body).take();
            if let Some(new) = &found {
                new.used.store(old.used.load(Ordering::Relaxed), Ordering::Relaxed);
                new.reads.store(old.reads.swap(0, Ordering::Relaxed), Ordering::Relaxed);
            }
            match (&found, body) {
                (Some(new), Some(body)) if new.record.id == old.record.id => {
                    *crate::lock(&new.body) = Some(body);
                }
                (_, Some(body)) => {
                    self.held.fetch_sub(body.bytes, Ordering::Relaxed);
                }
                _ => {}
            }
        }
        heads.insert(key.to_string(), found.clone());
        found
    }

    /// The rows of a sample, read from its result when they are not in
    /// memory. With `cold` false, only what is in memory already.
    pub(crate) fn body(&self, runs: &zsql_exec::Runs, head: &Arc<Head>, shape: Shape, cold: bool) -> Result<Option<Arc<Body>>, ApiError> {
        let held = |head: &Head| crate::lock(&head.body).as_ref().filter(|b| b.shape == shape).cloned();
        if let Some(body) = held(head) {
            return Ok(Some(body));
        }
        if !cold {
            return Ok(None);
        }
        // Read under the sample's own lock: a hundred readers of a
        // sample not yet in memory read it once.
        let _loading = crate::lock(&head.loading);
        if let Some(body) = held(head) {
            return Ok(Some(body));
        }
        let loaded = load(runs, &head.record, shape)?;
        // A result a run made, first read as a sample here, is kept as
        // one from now on. Once its rows were read: one whose rows are
        // gone is not marked.
        if !head.record.sample {
            runs.jobs().mark_sample(&head.record.id).map_err(internal)?;
            head.lapses.store(0, Ordering::Relaxed);
        }
        let first_gzip = crate::exec::gzipped(loaded.first_page()).map_err(internal)?;
        let bytes = (loaded.bytes() + first_gzip.len()) as u64;
        let body = Arc::new(Body { loaded, shape, first_gzip, bytes });
        self.cold_loads.fetch_add(1, Ordering::Relaxed);
        {
            // Held, and counted, only by the head the map has: one that
            // was replaced while its rows were read is nobody's to let
            // go of, so what it held would be counted for good. The map
            // is locked before the rows are, as `put` locks them.
            let heads = crate::read(&self.heads);
            let current = heads.get(&head.key).and_then(Option::as_ref).is_some_and(|h| Arc::ptr_eq(h, head));
            if !current {
                return Ok(Some(body));
            }
            let mut slot = crate::lock(&head.body);
            // One sample larger than everything samples may take is
            // answered from its file each time, and never held.
            let old = if bytes > self.settings.memory {
                slot.take()
            } else {
                self.held.fetch_add(bytes, Ordering::Relaxed);
                slot.replace(body.clone())
            };
            if let Some(old) = old {
                self.held.fetch_sub(old.bytes, Ordering::Relaxed);
            }
        }
        self.make_room(head);
        Ok(Some(body))
    }

    /// Lets go of the rows read longest ago until what is held is
    /// within the cap; never those of `keep`, which is being served.
    fn make_room(&self, keep: &Arc<Head>) {
        while self.held.load(Ordering::Relaxed) > self.settings.memory {
            let oldest = crate::read(&self.heads)
                .values()
                .flatten()
                .filter(|h| !Arc::ptr_eq(h, keep) && crate::lock(&h.body).is_some())
                .min_by_key(|h| h.used.load(Ordering::Relaxed))
                .cloned();
            let Some(oldest) = oldest else { return };
            self.let_go(&oldest);
        }
    }

    /// Drops a sample's rows from memory. Whoever is being answered
    /// from them keeps them until the answer is written.
    fn let_go(&self, head: &Head) {
        if let Some(body) = crate::lock(&head.body).take() {
            self.held.fetch_sub(body.bytes, Ordering::Relaxed);
            self.evictions.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Told by the runs that a job with a cache key ended, or with
    /// `None` that results were invalidated: what is known of that
    /// key, or of every key, is looked up again.
    pub(crate) fn changed(&self, runs: &zsql_exec::Runs, ended: Option<&Record>) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
        let Some(ended) = ended else {
            for head in crate::read(&self.heads).values().flatten() {
                head.verify.store(true, Ordering::Relaxed);
            }
            return;
        };
        let Some(key) = ended.cache_key.as_deref() else { return };
        // Only the job this server waits on: another that ends under
        // the key (a run of the same statement, an older sample job)
        // leaves that one pending.
        {
            let mut pending = crate::lock(&self.pending);
            if pending.get(key).is_some_and(|job| *job == ended.id) {
                pending.remove(key);
            }
        }
        // How its last job ended, for whoever asks why there is no
        // sample, and so a read does not start another at once.
        match ended.status {
            Status::Succeeded => {
                crate::lock(&self.failures).remove(key);
            }
            Status::Failed if ended.kind == Kind::Sample => {
                // Told twice of one job, by the runs and by a request
                // that waited on it, it is one failure.
                let mut failures = crate::lock(&self.failures);
                if failures.get(key).is_none_or(|f| f.job != ended.id) {
                    let count = failures.get(key).map_or(0, |f| f.count) + 1;
                    let error = ended.error.as_deref().and_then(|e| e.lines().next()).unwrap_or("it failed").to_string();
                    failures.insert(key.to_string(), Failure { job: ended.id.clone(), error, at: now_ms(), count });
                }
            }
            _ => {}
        }
        // Only a key somebody has asked about is kept track of.
        if !crate::read(&self.heads).contains_key(key) {
            return;
        }
        if let Ok(found) = self.look_up(runs, key) {
            self.put(&mut crate::write(&self.heads), key, found);
        }
    }

    /// Notes that this server has a job reading `key`. The job may
    /// have ended, and the samples been told, between its being handed
    /// over and this: it is looked at once more, so nothing is left
    /// waiting on a job that is over.
    pub(crate) fn expect(&self, runs: &zsql_exec::Runs, key: &str, record: &Record) {
        if record.status.is_final() {
            return;
        }
        crate::lock(&self.pending).insert(key.to_string(), record.id.clone());
        if let Ok(Some(now)) = runs.get(&record.id) {
            if now.status.is_final() {
                self.changed(runs, Some(&now));
            }
        }
    }

    pub(crate) fn pending_of(&self, key: &str) -> Option<String> {
        crate::lock(&self.pending).get(key).cloned()
    }

    pub(crate) fn failure_of(&self, key: &str) -> Option<Failure> {
        crate::lock(&self.failures).get(key).cloned()
    }

    /// The failure that keeps a read of `key` from starting a job now:
    /// a minute after one, doubling with each in a row, to an hour.
    pub(crate) fn held_back(&self, key: &str) -> Option<Failure> {
        let failure = self.failure_of(key)?;
        let doubled = 1u64 << failure.count.saturating_sub(1).min(16);
        let window = BACK_OFF.as_millis() as u64 * doubled;
        let window = window.min(BACK_OFF_MAX.as_millis() as u64) as i64;
        (now_ms() - failure.at < window).then_some(failure)
    }

    /// Looks `key` up again, whatever is known of it.
    pub(crate) fn refresh(&self, runs: &zsql_exec::Runs, key: &str) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
        if let Ok(found) = self.look_up(runs, key) {
            self.put(&mut crate::write(&self.heads), key, found);
        }
    }

    /// Writes down the reads since the last time, and lets go of rows
    /// nothing has read for a while.
    pub(crate) fn tend(&self, runs: &zsql_exec::Runs) {
        let now = now_ms();
        let idle = self.settings.idle.as_millis().min(i64::MAX as u128) as i64;
        let mut reads = Vec::new();
        let mut quiet = Vec::new();
        for (key, head) in crate::read(&self.heads).iter() {
            let Some(head) = head else { continue };
            let n = head.reads.swap(0, Ordering::Relaxed);
            if n > 0 {
                reads.push((key.clone(), head.used.load(Ordering::Relaxed), n));
            }
            if now - head.used.load(Ordering::Relaxed) >= idle && crate::lock(&head.body).is_some() {
                quiet.push(head.clone());
            }
        }
        for head in quiet {
            self.let_go(&head);
        }
        // A job that ended without running (cancelled or timed out in
        // the queue) is nobody's to wait for.
        let waiting: Vec<(String, String)> = crate::lock(&self.pending).iter().map(|(k, j)| (k.clone(), j.clone())).collect();
        for (key, job) in waiting {
            if runs.get(&job).ok().flatten().is_none_or(|r| r.status.is_final()) {
                crate::lock(&self.pending).remove(&key);
            }
        }
        if let Err(e) = runs.jobs().note_reads(&reads) {
            tracing::warn!("the reads of samples could not be written down: {e}");
        }
        // A sample nothing has read for long enough is one no longer.
        let keep = self.settings.keep.as_millis().min(i64::MAX as u128) as i64;
        match runs.jobs().drop_unread(now.saturating_sub(keep)) {
            Ok(dropped) => {
                for key in dropped {
                    if crate::read(&self.heads).contains_key(&key) {
                        self.refresh(runs, &key);
                    }
                }
            }
            Err(e) => tracing::warn!("samples nothing reads could not be dropped: {e}"),
        }
    }

    /// What `/status` says of samples.
    pub(crate) fn status(&self) -> Value {
        let heads = crate::read(&self.heads);
        let known = heads.values().flatten().count();
        let loaded = heads.values().flatten().filter(|h| crate::lock(&h.body).is_some()).count();
        json!({
            "known": known,
            "loaded": loaded,
            "bytes": self.held.load(Ordering::Relaxed),
            "max_bytes": self.settings.memory,
            "evictions": self.evictions.load(Ordering::Relaxed),
            "cold_loads": self.cold_loads.load(Ordering::Relaxed),
        })
    }
}

/// Has the runs tell the samples of every result that changes, and
/// tends them once a minute. Called once the app is whole.
pub(crate) fn start(app: &Shared) {
    let weak = Arc::downgrade(app);
    app.runs.watch_results(Arc::new(move |ended: Option<&Record>| {
        if let Some(app) = weak.upgrade() {
            app.samples.changed(&app.runs, ended);
        }
    }));
    let weak = Arc::downgrade(app);
    let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
    runtime.spawn(async move {
        loop {
            tokio::time::sleep(TEND_EVERY).await;
            let Some(app) = weak.upgrade() else { return };
            let _ = tokio::task::spawn_blocking(move || app.samples.tend(&app.runs)).await;
        }
    });
}

/// How long after a sample job fails a read starts no other, at first
/// and at most.
const BACK_OFF: Duration = Duration::from_secs(60);
const BACK_OFF_MAX: Duration = Duration::from_secs(3600);

/// The longest a read waits on the job it started.
const READ_WAIT_MAX: Duration = Duration::from_secs(20);

/// How often reads are written down and idle rows let go.
const TEND_EVERY: Duration = Duration::from_secs(60);

// --------------------------------------------------------------- reads

/// Values on a page when a read does not say, and the most it may ask.
const PAGE: usize = zsql_core::sample::PAGE;
const PAGE_MAX: usize = zsql_core::sample::PAGE_MAX;

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct ValuesQuery {
    #[serde(default)]
    q: String,
    /// `contains` (the default) or `prefix`.
    #[serde(default, rename = "match")]
    how: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    sample_size: Option<i64>,
    #[serde(default)]
    expiry: Option<String>,
    /// Seconds to wait on a job this read started or joined.
    #[serde(default)]
    wait: Option<f64>,
    /// `false`: a dimension with no sample is not sampled by this read.
    #[serde(default)]
    autosample: Option<bool>,
}

/// What a read asks, checked.
#[derive(Debug, Clone)]
pub(crate) struct Read {
    q: String,
    how: Match,
    limit: usize,
    offset: usize,
    sample_size: Option<i64>,
    expiry: Option<SampleExpiry>,
    /// How long to wait on a job; the datasource's wait when not said.
    wait: Option<Duration>,
    /// Whether this read may start a job.
    autosample: bool,
}

impl Read {
    /// A read of a page of `limit` values, or of the default, at most
    /// `most`.
    pub(crate) fn page(q: &str, limit: Option<usize>, offset: Option<usize>, (default, most): (usize, usize)) -> Result<Read, ApiError> {
        crate::reads::check_term(q)?;
        let limit = limit.unwrap_or(default);
        if limit == 0 || limit > most {
            return Err(invalid(format!("limit is between 1 and {most} values a page")));
        }
        Ok(Read {
            q: q.to_string(),
            how: Match::Contains,
            limit,
            offset: offset.unwrap_or(0),
            sample_size: None,
            expiry: None,
            wait: None,
            autosample: true,
        })
    }

    fn of(query: &ValuesQuery) -> Result<Read, ApiError> {
        let mut read = Read::page(&query.q, query.limit, query.offset, (PAGE, PAGE_MAX))?;
        read.how = match query.how.as_deref() {
            None | Some("contains") => Match::Contains,
            Some("prefix") => Match::Prefix,
            Some(other) => return Err(invalid(format!("match is contains or prefix; it is {other}"))),
        };
        // The most is this server's, said when the dimension is found.
        if let Some(size) = query.sample_size.filter(|n| *n < 1) {
            return Err(invalid(format!("sample_size {size} is not 1 or more")));
        }
        read.sample_size = query.sample_size;
        read.expiry = query.expiry.as_deref().map(SampleExpiry::parse).transpose().map_err(|e| invalid(format!("expiry: {e}")))?;
        read.wait = match query.wait {
            None => None,
            Some(secs) if secs.is_finite() && secs >= 0.0 => Some(Duration::from_secs_f64(secs).min(READ_WAIT_MAX)),
            Some(secs) => return Err(invalid(format!("wait is seconds, zero or more; it is {secs}"))),
        };
        read.autosample = query.autosample.unwrap_or(true);
        Ok(read)
    }
}

/// What a sample's answer warns of: a field's own size above this
/// server's most, which it was sampled at instead.
fn warnings_of(statement: &SampleStatement) -> Option<Value> {
    let from = statement.capped_from?;
    let message = format!(
        "{} asks for sample_size {from}, above this server's most of {} (ZSQL_SAMPLE_SIZE_MAX), so its sample holds at most {} values",
        statement.field_name, statement.sample_size, statement.sample_size
    );
    Some(json!([{ "code": "sample_size_capped", "message": message, "field": statement.field_uid }]))
}

/// A dimension resolved to its sample: the statement, the key its
/// result is found by, and the expiry this reader judges it by.
pub(crate) struct Target {
    pub(crate) model: Arc<Model>,
    pub(crate) field_uid: String,
    pub(crate) field_name: String,
    pub(crate) statement: Arc<SampleStatement>,
    pub(crate) key: String,
    pub(crate) expiry: SampleExpiry,
}

pub(crate) fn target(
    app: &Shared,
    (org, uid, branch): (&str, &str, &str),
    dim: &str,
    sample_size: Option<i64>,
    expiry: Option<SampleExpiry>,
) -> Result<Target, ApiError> {
    let model = app.model(org, uid, branch)?;
    let field = model.dimension(dim)?;
    // Off in the model, nothing is read or started, whatever exists.
    model.sampling_of(field, app.samples.settings.own_sql)?;
    let statement = model.sample_statement(field, sample_size, app.samples.settings.size_max)?;
    let key = key_of(org, uid, &statement).to_string();
    let expiry = expiry.unwrap_or_else(|| model.sample_expiry_of(field, &statement.datasource_uid).0);
    let (field_uid, field_name) = (field.uid.clone(), field.name.clone());
    Ok(Target { model, field_uid, field_name, statement, key, expiry })
}

/// Why a sample is stale for a reader, when it is.
pub(crate) fn stale_because(head: &Head, expiry: SampleExpiry, now_secs: i64) -> Option<&'static str> {
    if head.record.dirty {
        Some("invalidated")
    } else if expiry.expired(head.sampled_at, now_secs) {
        Some("expired")
    } else {
        None
    }
}

fn time_of(secs: i64) -> String {
    zsql_exec::rfc3339(secs.max(0) as u64)
}

/// What a page says of its sample, ahead of the values.
#[derive(serde::Serialize)]
struct Meta<'a> {
    field: &'a str,
    name: &'a str,
    sample: String,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    stale_because: Option<&'static str>,
    sampled_at: Option<&'a str>,
    expires_at: Option<String>,
    datasource: &'a str,
    tables: &'a [String],
    sample_size: i64,
    own_sql: bool,
    complete: bool,
    distinct: Option<u64>,
    nulls: Option<i64>,
    rows: Option<i64>,
    total: usize,
    matched: usize,
    offset: usize,
    limit: usize,
    next_offset: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    warnings: Option<Value>,
}

/// A page of a sample, ready to send.
pub(crate) struct Page {
    /// Everything up to and including `"values":[`.
    prefix: Vec<u8>,
    /// The rows, joined with commas; empty when they are the first
    /// page's, which `body` holds made already.
    rows: Vec<u8>,
    body: Arc<Body>,
    first: bool,
    etag: String,
}

impl Page {
    /// The whole answer as JSON.
    pub(crate) fn json(&self) -> Vec<u8> {
        let rows: &[u8] = if self.first { self.body.loaded.first_page() } else { &self.rows };
        let mut out = Vec::with_capacity(self.prefix.len() + rows.len() + 2);
        out.extend_from_slice(&self.prefix);
        out.extend_from_slice(rows);
        out.extend_from_slice(b"]}");
        out
    }
}

/// What a read of a dimension's values found.
pub(crate) enum Found {
    Page(Box<Page>),
    /// No sample yet.
    Missing(Box<Target>),
}

/// The page a read asks for, from the sample there is. With `cold`
/// false, only from memory: `None` when answering would mean reading
/// a file or the jobs.
pub(crate) fn find(app: &Shared, scope: (&str, &str, &str), dim: &str, read: &Read, cold: bool) -> Result<Option<Found>, ApiError> {
    let target = target(app, scope, dim, read.sample_size, read.expiry)?;
    let samples = &app.samples;
    let head = match samples.known(&target.key) {
        Some(known) => known,
        None if cold => samples.head(&app.runs, &target.key)?,
        None => return Ok(None),
    };
    let Some(mut head) = head else { return Ok(Some(Found::Missing(Box::new(target)))) };
    let body = match samples.body(&app.runs, &head, target.statement.shape(), cold) {
        Ok(Some(body)) => body,
        Ok(None) => return Ok(None),
        // Its rows could not be read. What was remembered may be of a
        // result that is gone: looked up again, and the read is of what
        // is there now, a newer sample or none, which a read may then
        // make. Only rows that are there and cannot be read are an error.
        Err(unread) => {
            samples.refresh(&app.runs, &target.key);
            match samples.head(&app.runs, &target.key)? {
                None => return Ok(Some(Found::Missing(Box::new(target)))),
                Some(now) if now.record.id == head.record.id => return Err(unread),
                Some(now) => {
                    head = now;
                    match samples.body(&app.runs, &head, target.statement.shape(), cold)? {
                        Some(body) => body,
                        None => return Ok(None),
                    }
                }
            }
        }
    };
    let now = now_ms();
    head.used.store(now, Ordering::Relaxed);
    head.reads.fetch_add(1, Ordering::Relaxed);
    Ok(Some(Found::Page(Box::new(page_of(&target, &head, body, read, now / 1000)))))
}

fn page_of(target: &Target, head: &Head, body: Arc<Body>, read: &Read, now_secs: i64) -> Page {
    let loaded = &body.loaded;
    let stats = loaded.stats();
    let searching = !read.q.trim().is_empty();
    let (matched, rows, count) = if searching {
        let hits = loaded.search(&read.q, read.how);
        let from = read.offset.min(hits.len());
        let to = from.saturating_add(read.limit).min(hits.len());
        (hits.len(), loaded.rows_of(&hits[from..to]), to - from)
    } else if read.offset == 0 && read.limit == PAGE {
        (loaded.len(), Vec::new(), loaded.len().min(PAGE))
    } else {
        let (rows, count) = loaded.page(read.offset, read.limit);
        (loaded.len(), rows, count)
    };
    let first = !searching && read.offset == 0 && read.limit == PAGE;
    let end = read.offset.min(matched) + count;
    let stale = stale_because(head, target.expiry, now_secs);
    if stale.is_some() {
        // Somebody is looking at an old list: first in the idle line.
        let _ = head.flagged.compare_exchange(0, now_ms(), Ordering::Relaxed, Ordering::Relaxed);
    }
    let meta = Meta {
        field: &target.field_uid,
        name: &target.field_name,
        sample: zsql_exec::sample_id(&target.key),
        status: if stale.is_some() { "stale" } else { "fresh" },
        stale_because: stale,
        sampled_at: head.record.finished_at.as_deref(),
        expires_at: target.expiry.expires_at(head.sampled_at).map(time_of),
        datasource: &head.record.datasource_uid,
        tables: &head.record.tables,
        sample_size: target.statement.sample_size,
        own_sql: target.statement.own_sql,
        complete: stats.complete,
        distinct: stats.distinct,
        nulls: stats.nulls,
        rows: stats.rows,
        total: loaded.len(),
        matched,
        offset: read.offset,
        limit: read.limit,
        next_offset: (end < matched).then_some(end),
        warnings: warnings_of(&target.statement),
    };
    let mut prefix = serde_json::to_vec(&meta).unwrap_or_else(|_| b"{}".to_vec());
    prefix.pop();
    prefix.extend_from_slice(b",\"values\":[");
    // What the page is, to a reader that has it already: the result it
    // came from and everything said above.
    let etag = format!("\"{}\"", &zsql_exec::sha256(&format!("{}\n{}", head.record.id, String::from_utf8_lossy(&prefix)))[..20]);
    Page { prefix, rows, body, first, etag }
}

/// The page as a response: `ETag` always, 304 to a reader that has it,
/// and gzip, with the first page's made already, to one that takes it.
fn respond(page: &Page, headers: &HeaderMap) -> Response {
    let etag = header::HeaderValue::from_str(&page.etag).unwrap_or_else(|_| header::HeaderValue::from_static("\"\""));
    let has_it = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|sent| sent.split(',').any(|tag| tag.trim().trim_start_matches("W/") == page.etag || tag.trim() == "*"));
    if has_it {
        let mut response = StatusCode::NOT_MODIFIED.into_response();
        response.headers_mut().insert(header::ETAG, etag);
        return response;
    }
    let json = header::HeaderValue::from_static("application/json");
    let zipped = (page.first && crate::exec::takes_gzip(headers)).then(|| crate::exec::gzipped(&page.prefix).ok()).flatten();
    let mut response = match zipped {
        // Three gzip members are one gzip body: what is said of the
        // sample, the page as it was packed when it was read, the end.
        Some(mut body) => {
            body.extend_from_slice(&page.body.first_gzip);
            body.extend_from_slice(end_gzip());
            let mut response = body.into_response();
            response.headers_mut().insert(header::CONTENT_ENCODING, header::HeaderValue::from_static("gzip"));
            response
        }
        None => page.json().into_response(),
    };
    response.headers_mut().insert(header::CONTENT_TYPE, json);
    response.headers_mut().insert(header::ETAG, etag);
    response.headers_mut().insert(header::VARY, header::HeaderValue::from_static("accept-encoding"));
    response
}

/// `]}` as a gzip member: how every gzipped page ends.
fn end_gzip() -> &'static [u8] {
    static END: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    END.get_or_init(|| crate::exec::gzipped(b"]}").unwrap_or_default())
}

/// No sample, and nothing here makes one.
fn no_sample(target: &Target, (org, uid, branch): (&str, &str, &str)) -> ApiError {
    let within = if org == crate::names::DEFAULT_ORG { String::new() } else { format!("/orgs/{org}") };
    ApiError(
        StatusCode::NOT_FOUND,
        "NoSample",
        format!(
            "{} has not been sampled: POST {within}/projects/{uid}/branches/{branch}/sample with {{\"fields\": [\"{}\"]}} samples it",
            target.field_name, target.field_uid
        ),
    )
}

/// The page a read asks for: from memory on this thread when it is
/// there, and otherwise read on a blocking one.
pub(crate) async fn found(app: &Shared, (org, uid, branch): (&str, &str, &str), dim: &str, read: &Read) -> Result<Found, ApiError> {
    if let Some(found) = find(app, (org, uid, branch), dim, read, false)? {
        return Ok(found);
    }
    let (app, org, uid, branch, dim, read) =
        (app.clone(), org.to_string(), uid.to_string(), branch.to_string(), dim.to_string(), read.clone());
    blocking(move || {
        find(&app, (&org, &uid, &branch), &dim, &read, true)?
            .ok_or_else(|| ApiError(StatusCode::INTERNAL_SERVER_ERROR, "Internal", "the sample could not be read".into()))
    })
    .await
}

/// How a read of values ended.
pub(crate) enum Answer {
    /// The page, and the job this read waited on when it did.
    Page(Box<Page>, Option<String>),
    /// A job is reading the sample and was not done in time.
    Sampling { target: Box<Target>, job: Box<Record> },
    /// No seat among the runs: come back in this many seconds.
    Busy(u64),
}

/// The last job for a key failed, and reads start no other for now.
fn sample_failed(target: &Target, job: &str, error: &str) -> ApiError {
    ApiError(StatusCode::CONFLICT, "SampleFailed", format!("{} could not be sampled (job {job}): {error}", target.field_name))
}

/// A read of a dimension's values: the page, from the sample there is;
/// or, when there is none and reads may start one, from the sample a
/// job reads while this waits.
pub(crate) async fn read(app: &Shared, (org, uid, branch): (&str, &str, &str), dim: &str, read: &Read) -> Result<Answer, ApiError> {
    let target = match found(app, (org, uid, branch), dim, read).await? {
        Found::Page(page) => return Ok(Answer::Page(page, None)),
        Found::Missing(target) => target,
    };
    let samples = &app.samples;
    let allowed = samples.settings.autosample && read.autosample && target.model.autosample_of(&target.statement.datasource_uid);
    if !allowed {
        return Err(no_sample(&target, (org, uid, branch)));
    }
    if let Some(failure) = samples.held_back(&target.key) {
        return Err(sample_failed(&target, &failure.job, &failure.error));
    }
    // From here the request waits on a warehouse: on a seat among the
    // runs, and off the one it was admitted on, which is for plans.
    let _seat = match app.admission.admit(crate::admission::Class::Run).await {
        Ok(seat) => {
            crate::guard::release_seat();
            seat
        }
        Err(secs) => return Ok(Answer::Busy(secs)),
    };
    let (record, wait) = {
        let (app, org, uid, branch) = (app.clone(), org.to_string(), uid.to_string(), branch.to_string());
        let (model, statement, expiry, key) = (target.model.clone(), target.statement.clone(), target.expiry, target.key.clone());
        blocking(move || {
            // A read has no body, so no credential of its own: the one
            // the datasource was deployed with.
            let ask = Ask { origin: "read", expiry, stale_ok: true, fresh: false, priority: 0, sent: &Map::new(), within: None };
            let (record, _, conn) = submit(&app, (&org, &uid, &branch), &model, &statement, ask)?;
            app.samples.expect(&app.runs, &key, &record);
            Ok((record, conn.wait().min(READ_WAIT_MAX)))
        })
        .await?
    };
    let record = settled(app, record, read.wait.unwrap_or(wait)).await?;
    if record.status.is_final() {
        // Said here as well as by the runs, which wake a waiter before
        // they tell the samples: the page is read from what this found.
        let (app, ended) = (app.clone(), record.clone());
        blocking(move || {
            app.samples.changed(&app.runs, Some(&ended));
            Ok(())
        })
        .await?;
    }
    match record.status {
        Status::Succeeded => match found(app, (org, uid, branch), dim, read).await? {
            Found::Page(page) => Ok(Answer::Page(page, Some(record.id))),
            Found::Missing(target) => Err(no_sample(&target, (org, uid, branch))),
        },
        status if status.is_final() => {
            let error = record.error.as_deref().and_then(|e| e.lines().next()).unwrap_or("it did not finish");
            Err(sample_failed(&target, &record.id, error))
        }
        _ => Ok(Answer::Sampling { target, job: Box::new(record) }),
    }
}

/// What a read says while a job reads the sample: no values yet.
fn sampling(target: &Target, job: &Record) -> Value {
    let mut body = json!({
        "field": target.field_uid,
        "name": target.field_name,
        "sample": zsql_exec::sample_id(&target.key),
        "status": "sampling",
        "job": { "id": job.id, "status": job.status },
        "datasource": target.statement.datasource_uid,
        "sample_size": target.statement.sample_size,
        "own_sql": target.statement.own_sql,
    });
    if let Some(warnings) = warnings_of(&target.statement) {
        body["warnings"] = warnings;
    }
    body
}

/// `GET /projects/{uid}/branches/{branch}/values/{dim}`: a page of a
/// dimension's sampled values. A dimension with no sample is sampled
/// by the read, which waits for it: 202 when it was not done in time.
pub(crate) async fn values(
    State(app): State<Shared>,
    Org(org): Org,
    Params((uid, branch, dim)): Params<(String, String, String)>,
    Search(query): Search<ValuesQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let asked = Read::of(&query)?;
    match read(&app, (&org, &uid, &branch), &dim, &asked).await? {
        Answer::Page(page, waited_on) => {
            let mut response = respond(&page, &headers);
            // Only a read that waited on a job is in the request log.
            if let Some(job) = waited_on {
                response.extensions_mut().insert(crate::jobs::Outcome { outcome: "sampled", job: Some(job) });
            }
            Ok(response)
        }
        Answer::Busy(secs) => Ok(crate::guard::busy(secs, crate::admission::Class::Run)),
        Answer::Sampling { target, job } => {
            let mut response = (StatusCode::ACCEPTED, Json(sampling(&target, &job))).into_response();
            response.headers_mut().insert(header::RETRY_AFTER, header::HeaderValue::from_static("2"));
            response.extensions_mut().insert(crate::jobs::Outcome { outcome: "sampling", job: Some(job.id) });
            Ok(response)
        }
    }
}

/// A page of a dimension's values as an MCP tool gives it; `Err` of the
/// outer result is seconds to come back in, with no seat to wait on.
pub(crate) async fn values_for_tool(
    app: &Shared,
    scope: (&str, &str, &str),
    dim: &str,
    asked: &Read,
) -> Result<Result<Value, ApiError>, u64> {
    Ok(match read(app, scope, dim, asked).await {
        Ok(Answer::Page(page, _)) => {
            serde_json::from_slice(&page.json()).map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, "Internal", e.to_string()))
        }
        Ok(Answer::Sampling { target, job }) => {
            Ok(json!({ "field": target.field_uid, "status": "sampling", "job": job.id, "retry_in": 2 }))
        }
        Ok(Answer::Busy(secs)) => return Err(secs),
        Err(e) => Err(e),
    })
}

// --------------------------------------------------------------- lists

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct BranchQuery {
    /// `fresh`, `stale`, `sampling`, `missing` or `failed`.
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    q: String,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    offset: Option<usize>,
}

/// The most samples one list answers with.
const LIST_MAX: usize = 10_000;

/// `GET /projects/{uid}/branches/{branch}/samples`: every dimension the
/// model marks for sampling, at its own size, and how its sample
/// stands.
pub(crate) async fn of_branch(
    State(app): State<Shared>,
    Org(org): Org,
    Params((uid, branch)): Params<(String, String)>,
    Search(query): Search<BranchQuery>,
) -> Result<Response, ApiError> {
    crate::reads::check_term(&query.q)?;
    if let Some(status) = query.status.as_deref().filter(|s| !["fresh", "stale", "sampling", "missing", "failed"].contains(s)) {
        return Err(invalid(format!("status is fresh, stale, sampling, missing or failed; it is {status}")));
    }
    let limit = query.limit.unwrap_or(LIST_MAX);
    if limit == 0 || limit > LIST_MAX {
        return Err(invalid(format!("limit is between 1 and {LIST_MAX}")));
    }
    blocking(move || {
        let model = app.model(&org, &uid, &branch)?;
        let needle = query.q.trim().to_lowercase();
        let now = now_ms() / 1000;
        let mut out = Vec::new();
        for field in model.sampled_dimensions() {
            if !needle.is_empty() && !field.uid.to_lowercase().contains(&needle) && !field.name.to_lowercase().contains(&needle) {
                continue;
            }
            let entry = entry_of(&app, (&org, &uid), &model, field, now)?;
            if query.status.as_deref().is_none_or(|s| entry.status == s) {
                out.push(entry);
            }
        }
        let total = out.len();
        let page: Vec<Listed<'_>> = out.into_iter().skip(query.offset.unwrap_or(0)).take(limit).collect();
        // Written once, straight to the bytes sent: a wide model has
        // thousands of these.
        let body = serde_json::to_vec(&ListedPage { samples: &page, total })
            .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, "Internal", e.to_string()))?;
        Ok(([(header::CONTENT_TYPE, "application/json")], body).into_response())
    })
    .await
}

#[derive(serde::Serialize)]
struct ListedPage<'a> {
    samples: &'a [Listed<'a>],
    total: usize,
}

/// One dimension of a branch as the list of its samples shows it.
#[derive(serde::Serialize)]
struct Listed<'a> {
    field: &'a str,
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    sample: Option<String>,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    stale_because: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sampled_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expiry: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expiry_from: Option<&'static str>,
    /// How many values it holds and whether that is all of them: known
    /// once its rows have been read into memory. The stored row count
    /// is not used in their place, since it has the null group and the
    /// row past the cut in it.
    #[serde(skip_serializing_if = "Option::is_none")]
    values: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    complete: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    datasource: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tables: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    job: Option<String>,
    pending_job: Option<String>,
    last_error: Option<String>,
    own_sql: bool,
}

fn entry_of<'a>(
    app: &Shared,
    (org, uid): (&str, &str),
    model: &'a Model,
    field: &'a zsql_semantic::Field,
    now: i64,
) -> Result<Listed<'a>, ApiError> {
    let mut entry = Listed {
        field: &field.uid,
        name: &field.name,
        sample: None,
        status: "missing",
        stale_because: None,
        sampled_at: None,
        expires_at: None,
        expiry: None,
        expiry_from: None,
        values: None,
        complete: None,
        bytes: None,
        datasource: None,
        tables: None,
        job: None,
        pending_job: None,
        last_error: None,
        own_sql: field.sample_sql.is_some(),
    };
    let statement = model
        .sampling_of(field, app.samples.settings.own_sql)
        .and_then(|()| model.sample_statement(field, None, app.samples.settings.size_max));
    let statement = match statement {
        Ok(statement) => statement,
        // What cannot be planned, or is not run here, has no sample
        // and says why.
        Err(e) => {
            entry.last_error = Some(e.message);
            return Ok(entry);
        }
    };
    let key = key_of(org, uid, &statement);
    let (expiry, from) = model.sample_expiry_of(field, &statement.datasource_uid);
    let samples = &app.samples;
    entry.sample = Some(zsql_exec::sample_id(key));
    entry.expiry = Some(expiry.to_string());
    entry.expiry_from = Some(from);
    entry.datasource = Some(statement.datasource_uid.clone());
    entry.pending_job = samples.pending_of(key);
    entry.last_error = samples.failure_of(key).map(|f| f.error);
    let Some(head) = samples.head(&app.runs, key)? else {
        entry.status = if entry.pending_job.is_some() {
            "sampling"
        } else if entry.last_error.is_some() {
            "failed"
        } else {
            "missing"
        };
        return Ok(entry);
    };
    entry.stale_because = stale_because(&head, expiry, now);
    entry.status = if entry.stale_because.is_some() { "stale" } else { "fresh" };
    entry.sampled_at = head.record.finished_at.clone();
    entry.expires_at = expiry.expires_at(head.sampled_at).map(time_of);
    entry.tables = Some(head.record.tables.clone());
    entry.job = Some(head.record.id.clone());
    entry.bytes = head.result_bytes;
    if let Some(body) = crate::lock(&head.body).as_ref() {
        entry.values = Some(body.loaded.len());
        entry.complete = Some(body.loaded.stats().complete);
    }
    Ok(entry)
}

/// The key a statement's result is found by, worked out once for each
/// statement of a model.
pub(crate) fn key_of<'a>(org: &str, uid: &str, statement: &'a SampleStatement) -> &'a str {
    statement.key(|| zsql_exec::run_cache_key(org, uid, &statement.sql))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct OrgQuery {
    /// A physical table, as the model names it.
    #[serde(default)]
    table: Option<String>,
    #[serde(default)]
    datasource: Option<String>,
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    cursor: Option<i64>,
}

/// `GET /samples`: the org's samples, each with the tables it read and
/// the fields of deployed models that resolve to it: what a table
/// feeds, for whoever decides what to invalidate.
pub(crate) async fn of_org(State(app): State<Shared>, Org(org): Org, Search(query): Search<OrgQuery>) -> Result<Json<Value>, ApiError> {
    if let Some(project) = &query.project {
        crate::names::check_uid(project)?;
    }
    let limit = query.limit.unwrap_or(1000);
    if limit == 0 || limit > LIST_MAX {
        return Err(invalid(format!("limit is between 1 and {LIST_MAX}")));
    }
    blocking(move || {
        let listed = app
            .runs
            .jobs()
            .sample_list(&org, query.project.as_deref(), query.datasource.as_deref(), query.table.as_deref(), query.cursor, limit)
            .map_err(internal)?;
        // Which fields of which deployed branches read each sample.
        let mut readers: HashMap<String, Vec<Value>> = HashMap::new();
        for model in app.of_org(&org) {
            for field in model.sampled_dimensions() {
                let planned = model
                    .sampling_of(field, app.samples.settings.own_sql)
                    .and_then(|()| model.sample_statement(field, None, app.samples.settings.size_max));
                if let Ok(statement) = planned {
                    readers
                        .entry(zsql_exec::run_cache_key(&org, &model.uid, &statement.sql))
                        .or_default()
                        .push(json!({ "project": model.uid, "branch": model.branch, "field": field.uid }));
                }
            }
        }
        let next = (listed.len() == limit).then(|| listed.last().map(|(seq, _)| *seq)).flatten();
        let samples: Vec<Value> = listed
            .into_iter()
            .map(|(_, entry)| {
                let key = entry.record.cache_key.clone().unwrap_or_default();
                json!({
                    "sample": zsql_exec::sample_id(&key),
                    "project": entry.record.project_uid,
                    "datasource": entry.record.datasource_uid,
                    "tables": entry.record.tables,
                    "sampled_at": entry.record.finished_at,
                    "invalidated": entry.record.dirty,
                    "job": entry.record.id,
                    "bytes": entry.result_bytes,
                    "last_read_at": entry.last_read_at.map(|ms| time_of(ms / 1000)),
                    "reads": entry.reads,
                    "fields": readers.get(&key).cloned().unwrap_or_default(),
                })
            })
            .collect();
        Ok(Json(json!({ "samples": samples, "next_cursor": next })))
    })
    .await
}
