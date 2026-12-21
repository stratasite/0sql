//! The server: deploy a project directory (as a tar.gz), then
//! plan specs against it. Deployed models live in memory and under a data
//! directory so a restart reloads them.
//!
//! The server answers whoever can reach it, the way a database on a
//! private network does. It is meant to sit behind the developer's own
//! service, which decides who may ask, sends the security context each
//! plan runs under, and paces its callers. It keeps of a
//! datasource what its entry was deployed with, every key, and a probe
//! or a run connects with that and whatever the request sends over it;
//! what a request sends is dropped with the answer. A deploy carries a
//! datasource's secrets, and they are its credential on that branch:
//! kept apart from the compiled model, never served, and set aside
//! whole by a request that sends a secret of its own (see
//! `credentials`). The server has no
//! credential of its own to check: a deploy, a validate, a test run
//! and a removal, of a branch or a whole project, are as open as a read, and whoever may do any of them
//! is decided by the service in front.
//!
//! A project belongs to an org, and an org is a directory of the data
//! directory and nothing more: `<org>/<project>/<branch>`. Every route
//! below, down to `/mcp`, is also served under `/orgs/{org}` for that
//! org's projects, results and MCP endpoint; without the prefix a
//! request is for the org `default`. `default` is made at startup if it
//! is not there; any other org is made by `POST /orgs` (or by its
//! folder, made by hand), never by a deploy, so a deploy, or anything
//! else under `/orgs/{org}`, for an org with no directory is a 404.
//! Who may ask for which org is, like everything else, decided in front.
//!
//! ```text
//! POST /projects/{uid}/branches/{branch}/deploy       body: tar.gz of the project; tests run, results in the answer
//! POST /projects/{uid}/branches/{branch}/validate      the same, keeping nothing
//! POST /projects/{uid}/branches/{branch}/sql           {"spec": {...}, "context": {...}} or {"expr": "..."}
//! POST /projects/{uid}/branches/{branch}/explain       the same, with the node graph and timings
//! POST /projects/{uid}/branches/{branch}/explore       what the query can add
//! POST /projects/{uid}/branches/{branch}/test          run the deployed tests/**/*.yml again
//! GET  /projects/{uid}/branches/{branch}               summary and warnings
//! GET  /projects/{uid}/branches/{branch}/fields        ?q=text&hidden=true
//! GET  /projects/{uid}/branches/{branch}/tables        ?q=text
//! GET  /projects/{uid}/branches/{branch}/values/{dim}  ?q=text&match=&limit=&offset=&sample_size=&expiry=&wait=&autosample=: a page of a dimension's sampled values; a dimension with no sample is sampled by the read, 202 when that is not done in time
//! GET  /projects/{uid}/branches/{branch}/samples       ?status=&q=: each dimension the model marks, and how its sample stands
//! GET  /samples                                        ?table=&datasource=&project=: the org's samples, and the fields each feeds
//! GET  /projects/{uid}/branches/{branch}/datasources   ?q=text
//! POST /projects/{uid}/branches/{branch}/datasources/{ds}/tables          {"connection": {...}}  ?q=&schema=&catalog=&limit=&offset=
//! POST /projects/{uid}/branches/{branch}/datasources/{ds}/tables/{table}  {"connection": {...}}  ?schema=&catalog=
//! DELETE /projects/{uid}/branches/{branch}
//! DELETE /projects/{uid}                              the whole project: every branch of it
//! GET  /projects                                       every deployed branch, ?q=text
//! POST /projects/{uid}/branches/{branch}/run           {"spec": {...}} or {"expr": "..."}: planned, run, and the rows
//! POST /projects/{uid}/branches/{branch}/sql-exec      {"datasource": "...", "sql": "..."}: one statement, run as written
//! POST /projects/{uid}/branches/{branch}/sample        {"fields": [...]}: sample dimensions' values, or find the samples there are
//! GET  /results/{id}                                   a run: its record and a page of rows
//! GET  /jobs, /jobs/summary, /jobs/{id}                every job of the org: a page, counts, one (see jobs.rs)
//! POST /jobs/{id}/cancel                               cancel a job for everyone waiting on it: 202
//! GET  /requests                                       the request log: every request that runs, plans or asks for a run
//! GET  /status                                         the server's own: seats, connections, disk, the queue
//! POST /cache/invalidate                               {"datasource": "...", "tables": [...]}: results that read them stop answering
//! /projects/{uid}/sources|datasets|runs|preview    data prep, beside the model: sources, datasets, runs of graphs (see datasets.rs)
//! POST /mcp                                            the same reads, as MCP tools (see mcp.rs)
//! ANY  /orgs/{org}/...                                 any route above, for one org
//! GET  /orgs                                           every org, with how many branches each has
//! POST /orgs                                           {"org": "acme"}: make an org; a deploy never makes one
//! DELETE /orgs/{org}                                   remove an org, only when it is empty; never default
//! GET  /healthz
//! ```
//!
//! The crate is one module per concern:
//!
//! - `guard`: the admission cap and the deadline
//!   every request meets
//! - `admission`: how much of each kind of work runs at once
//! - `names`: the org, project and branch names that become directories
//! - `deploy`: an archive in, a model out
//! - `archive`: a deploy kept in the object store, without its secrets
//! - `credentials`: the secrets a datasource is deployed with, and what
//!   a later deploy keeps of them
//! - `reads`: sql, explain, explore and the catalog
//! - `probe`: a datasource's own tables, read from the warehouse with
//!   the connection the request sends
//! - `error`: the one error the API answers with
//! - `mcp`: the same reads as MCP tools
//! - `samples`: dimension samples, kept in the result cache
//! - `datasets`: the routes of data prep, which is `zsql-prep`'s
//! - `run`: configuration, the router and the server's life

pub mod admission;
mod archive;
mod credentials;
mod datasets;
mod deploy;
pub mod embed;
mod error;
mod exec;
mod guard;
mod idle;
mod jobs;
mod mcp;
mod names;
mod probe;
mod reads;
mod run;
mod samples;

pub use admission::AdmissionCounts;
pub use embed::{EmbedError, PlannedSql, ServerHandle, Shutdown, SpecColumn, SpecResult, SpecRun};
pub use idle::IdleSettings;
pub use mcp::Settings as McpSettings;
pub use reads::ShapeLimits;
pub use run::{run, run_blocking, run_blocking_with, serve, serve_with, Config, RunLimits};
pub use samples::{memory_of as sample_memory, SampleSettings};
pub use zsql_prep::Settings as PrepSettings;

use crate::admission::Admission;
use crate::error::{not_found, ApiError};
use axum::http::StatusCode;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use zsql_core::Model;
use zsql_dialect::Dialects;

// A lock is never poisoned here on purpose: a panic in one request
// must not take the lock, and with it every later request, down with
// it. The data behind these locks is a connection, a cache or a map
// that a half-finished request leaves consistent.
pub(crate) fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) fn read<T>(l: &std::sync::RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    l.read().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) fn write<T>(l: &std::sync::RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    l.write().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) struct App {
    /// Shared by every deployment for the life of the process, so each
    /// planner can borrow it for as long as its universe.
    dialects: &'static Dialects,
    data_dir: PathBuf,
    /// Deployments by `org/project/branch`.
    models: RwLock<HashMap<String, Arc<Model>>>,
    /// How much of each kind of work may be in the server at once.
    admission: Admission,
    /// What MCP clients are told, and which tools they may call.
    mcp: mcp::Settings,
    /// One deploy writes at a time: two for the same branch would race
    /// each other's renames while swapping in.
    deploying: std::sync::Mutex<()>,
    /// The statements this server runs and their results.
    runs: zsql_exec::Runs,
    /// The row limit a run is given when its request has none. `None`
    /// leaves it without one: a bound is the caller's to set.
    default_sql_limit: Option<u64>,
    /// How many of one datasource's statements run at once when it does
    /// not say.
    max_concurrent_queries: u32,
    /// Data prep, unless it is turned off.
    prep: Option<Arc<zsql_prep::Prep>>,
    /// Dimension samples: how they are made and served.
    samples: samples::Samples,
    /// The sampling nobody is waiting for.
    idle: idle::Idle,
    /// Per-request spec shape limits.
    shape: reads::ShapeLimits,
}

/// A deployment's key in the models map. None of the three names can
/// hold a `/`, so the keys of one org are the ones that start with it
/// and a `/`.
pub(crate) fn key(org: &str, uid: &str, branch: &str) -> String {
    format!("{org}/{uid}/{branch}")
}

impl App {
    /// Where a deployed branch lives on disk.
    pub(crate) fn dir(&self, org: &str, uid: &str, branch: &str) -> PathBuf {
        self.data_dir.join(org).join(uid).join(branch)
    }

    /// The deployed model of a branch. The names are checked first, so
    /// a name that could not have been deployed is told so rather than
    /// reported as merely missing.
    pub(crate) fn model(&self, org: &str, uid: &str, branch: &str) -> Result<Arc<Model>, ApiError> {
        names::check_org(org)?;
        names::check_uid(uid)?;
        names::check_branch(branch)?;
        read(&self.models).get(&key(org, uid, branch)).cloned().ok_or_else(|| not_found(org, uid, branch))
    }

    /// Every deployment of one org, by project and branch. Nothing of
    /// another org is in it: a listing, a catalog and a default branch
    /// are always one org's.
    pub(crate) fn of_org(&self, org: &str) -> Vec<Arc<Model>> {
        let prefix = format!("{org}/");
        let mut out: Vec<Arc<Model>> = read(&self.models).iter().filter(|(k, _)| k.starts_with(&prefix)).map(|(_, m)| m.clone()).collect();
        out.sort_by(|a, b| (&a.uid, &a.branch).cmp(&(&b.uid, &b.branch)));
        out
    }

    /// Whether an org exists: the default one always does, and any
    /// other once `POST /orgs` has made its directory. A deploy never
    /// makes one, so a mistyped or renamed `org:` in project.yml is
    /// refused rather than becoming an org of its own. The name is
    /// checked already.
    pub(crate) fn has_org(&self, org: &str) -> bool {
        org == names::DEFAULT_ORG || self.data_dir.join(org).is_dir()
    }

    /// Every org: the default one, and each directory of the data
    /// directory an org could be called.
    pub(crate) fn orgs(&self) -> Vec<String> {
        let mut out: Vec<String> = std::fs::read_dir(&self.data_dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|name| names::check_org(name).is_ok())
            .collect();
        out.push(names::DEFAULT_ORG.to_string());
        out.sort();
        out.dedup();
        out
    }
}

pub(crate) type Shared = Arc<App>;

/// Where results and their records live under a data directory. A dot
/// in front, because every other directory there is an org, and an
/// org may well be called `cache`; an org never starts with a dot.
pub(crate) const CACHE_DIR: &str = ".cache";

/// The runs of a server whose data is under `data_dir`, their jobs in
/// `jobs.db` beside their results.
pub(crate) fn open_runs(data_dir: &std::path::Path, limits: &RunLimits) -> anyhow::Result<zsql_exec::Runs> {
    let cache = data_dir.join(CACHE_DIR);
    let key = match &limits.secret_key {
        Some(text) => zsql_exec::SecretKey::parse(text).map_err(anyhow::Error::msg)?,
        None => zsql_exec::SecretKey::in_file(&cache.join("secret.key"))?,
    };
    let jobs = Arc::new(zsql_exec::Jobs::open(&cache.join("jobs.db"), key)?);
    let objects = match &limits.object_store {
        Some((url, options)) => {
            let objects = zsql_exec::Objects::open(url, options)?;
            tracing::info!("results are kept in the object store {url}, under {}/", zsql_exec::PREFIX);
            Some(Arc::new(objects))
        }
        None => None,
    };
    let limits = zsql_exec::Limits {
        concurrent: limits.concurrent,
        retention: limits.retention,
        local_max_percent: limits.local_cache_max_percent,
        sweep: limits.cache_sweep,
        pool_max: limits.pool_max,
        pool_idle: limits.pool_idle,
        ..zsql_exec::Limits::of(&zsql_exec::hostname())
    };
    Ok(zsql_exec::Runs::open(&cache.join("results"), jobs, objects, limits)?)
}

/// Runs work that would hold a runtime thread for seconds on a blocking
/// thread instead, so a deploy never stalls the planning the rest of
/// the server is doing.
///
/// The work holds the request's admission seat until it ends. A request
/// that passes its deadline is answered, but its work goes on, and the
/// seat must stay taken while it does, or work past its deadline would
/// pile up past the cap.
pub(crate) async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T, ApiError> + Send + 'static) -> Result<T, ApiError> {
    let seat = guard::seat();
    match tokio::task::spawn_blocking(move || {
        let held = seat;
        let result = work();
        drop(held);
        result
    })
    .await
    {
        Ok(result) => result,
        Err(e) => Err(ApiError(StatusCode::INTERNAL_SERVER_ERROR, "Internal", format!("this request did not finish: {e}"))),
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod parity_tests;
