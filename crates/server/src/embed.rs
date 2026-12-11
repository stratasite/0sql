//! In-process handle to a running `zsql-server`: lets an embedding
//! binary (such as an enterprise SQL gateway) inspect deployed models,
//! plan and run specs through the same cache/pools/jobs store, and
//! cancel in-flight runs without going over HTTP.

use crate::error::ApiError;
use crate::names::check_uid;
use crate::{blocking, Shared};
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use zsql_core::Model;
use zsql_dialect::Dialects;
use zsql_exec::Status;
use zsql_spec::SecurityContext;

/// An error returned by [`ServerHandle`] operations.
#[derive(Debug, Clone)]
pub struct EmbedError {
    pub class: &'static str,
    pub message: String,
}

impl std::fmt::Display for EmbedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

impl std::error::Error for EmbedError {}

impl From<ApiError> for EmbedError {
    fn from(e: ApiError) -> Self {
        EmbedError { class: e.1, message: e.2 }
    }
}

/// Request to plan and execute a semantic spec through the server's
/// normal execution, cache, and admission pipeline.
pub struct SpecRun {
    pub org: String,
    pub project: String,
    pub branch: String,
    pub spec: Value,
    pub context: Option<SecurityContext>,
    pub wait: Duration,
    /// Maximum rows to read back from the stored result.
    pub max_rows: u64,
    /// Optional callback invoked with the job id as soon as the job is
    /// submitted, so a caller can wire cancellation (e.g. pgwire CancelRequest).
    pub on_job_id: Option<Box<dyn FnOnce(String) + Send>>,
}

/// Column metadata returned alongside a [`SpecResult`].
#[derive(Debug, Clone)]
pub struct SpecColumn {
    pub name: String,
    pub data_type: String,
    pub arrow_type: Option<String>,
}

/// Planned warehouse SQL returned by [`ServerHandle::plan_spec`] without
/// executing anything against the warehouse.
#[derive(Debug, Clone)]
pub struct PlannedSql {
    pub sql: String,
    pub datasource: String,
    pub datasource_uid: String,
    pub adapter: String,
}

/// Executed rows and column metadata from [`ServerHandle::run_spec`].
#[derive(Debug, Clone)]
pub struct SpecResult {
    pub job_id: String,
    pub columns: Vec<SpecColumn>,
    pub rows: Vec<Vec<Value>>,
    pub row_count: u64,
    pub complete: bool,
}

/// Shutdown signal passed to embedded listeners (becomes `true` when
/// the server begins graceful shutdown).
pub type Shutdown = tokio::sync::watch::Receiver<bool>;

/// Cloneable in-process handle to a running `zsql-server`.
#[derive(Clone)]
pub struct ServerHandle(pub(crate) Shared);

impl ServerHandle {
    pub fn data_dir(&self) -> &Path {
        &self.0.data_dir
    }

    pub fn dialects(&self) -> &'static Dialects {
        self.0.dialects
    }

    pub fn orgs(&self) -> Vec<String> {
        self.0.orgs()
    }

    pub fn has_org(&self, org: &str) -> bool {
        self.0.has_org(org)
    }

    /// Every deployed branch of one org, sorted by `(project, branch)`.
    pub fn deployments(&self, org: &str) -> Vec<Arc<Model>> {
        self.0.of_org(org)
    }

    /// One deployed model by `(org, project, branch)`.
    pub fn model(&self, org: &str, uid: &str, branch: &str) -> Result<Arc<Model>, EmbedError> {
        self.0.model(org, uid, branch).map_err(Into::into)
    }

    /// Resolves the default branch for a project in `org`: the single
    /// deployed branch when only one exists, else the project's
    /// `production_branch`.
    pub fn default_branch(&self, org: &str, uid: &str) -> Result<String, EmbedError> {
        check_uid(uid)?;
        let models = self.0.of_org(org);
        let of_project: Vec<&Arc<Model>> = models.iter().filter(|d| d.uid == uid).collect();
        match of_project.as_slice() {
            [] => Err(EmbedError { class: "NotFound", message: format!("no project {uid}") }),
            [one] => Ok(one.branch.clone()),
            several => several.iter().find(|d| d.semantic().snapshot().branch.uid == d.branch).map(|d| d.branch.clone()).ok_or_else(|| {
                EmbedError {
                    class: "Invalid",
                    message: format!("{uid} has several branches deployed and its production branch is not one of them; name one"),
                }
            }),
        }
    }

    /// Plans a semantic spec into warehouse SQL without executing it.
    pub async fn plan_spec(
        &self,
        org: String,
        project: String,
        branch: String,
        spec: Value,
        context: Option<SecurityContext>,
    ) -> Result<PlannedSql, EmbedError> {
        let app = self.0.clone();
        let req = zsql_core::SqlRequest { spec: Some(spec), expr: None, context };
        let resp = blocking(move || crate::reads::sql_of(&app, &org, &project, &branch, req)).await?;
        Ok(PlannedSql {
            sql: resp.sql,
            datasource: resp.datasource,
            datasource_uid: resp.datasource_uid,
            adapter: resp.adapter,
        })
    }

    /// Plans, runs (or reads from cache), waits up to `req.wait`, and
    /// returns the typed columns and rows.
    pub async fn run_spec(&self, req: SpecRun) -> Result<SpecResult, EmbedError> {
        let SpecRun { org, project, branch, spec, context, wait, max_rows, on_job_id } = req;
        let run_req =
            crate::exec::RunRequest { spec: Some(spec), context, wait: Some(wait.as_secs_f64()), ..crate::exec::RunRequest::default() };
        let planning = self.0.clone();
        let (record, _how, wait) = blocking(move || crate::exec::submit(&planning, &org, &project, &branch, run_req)).await?;
        let job_id = record.id.clone();
        if let Some(cb) = on_job_id {
            cb(job_id.clone());
        }
        let record = crate::exec::settled(&self.0, record, wait).await?;
        match record.status {
            Status::Succeeded => {}
            Status::Failed => {
                return Err(EmbedError { class: "QueryFailed", message: record.error.unwrap_or_else(|| "query failed".into()) });
            }
            Status::Cancelled => {
                return Err(EmbedError { class: "Cancelled", message: "query cancelled".into() });
            }
            Status::Queued | Status::Running => {
                return Err(EmbedError { class: "Timeout", message: format!("query {job_id} did not finish within {}s", wait.as_secs()) });
            }
        }
        let runs = self.0.runs.clone();
        let row_count = record.row_count.unwrap_or(0);
        blocking(move || {
            let lines = runs.rows(&record).and_then(|dir| zsql_exec::Lines::open(&dir)).map_err(crate::exec::internal)?;
            let col_values = crate::exec::columns(&record, &lines);
            let columns: Vec<SpecColumn> = col_values
                .into_iter()
                .map(|v| SpecColumn {
                    name: v.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
                    data_type: v.get("type").and_then(Value::as_str).unwrap_or("string").to_string(),
                    arrow_type: v.get("arrow_type").and_then(Value::as_str).map(str::to_string),
                })
                .collect();
            let (text, returned) = lines.page(0, max_rows).map_err(crate::exec::internal)?;
            let mut rows = Vec::with_capacity(returned as usize);
            for line in text.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
                let row: Vec<Value> = serde_json::from_slice(line)
                    .map_err(|e| ApiError(axum::http::StatusCode::INTERNAL_SERVER_ERROR, "Internal", e.to_string()))?;
                rows.push(row);
            }
            let complete = returned < max_rows || returned >= row_count;
            Ok(SpecResult { job_id, columns, rows, row_count, complete })
        })
        .await
        .map_err(Into::into)
    }

    /// Cancels an in-flight job belonging to `org`.
    pub async fn cancel_job(&self, org: &str, id: &str) -> Result<(), EmbedError> {
        let jobs = self.0.runs.jobs().clone();
        let org_owned = org.to_string();
        let id_check = id.to_string();
        let row = blocking(move || jobs.row(&id_check).map_err(crate::exec::internal)).await?;
        if !row.is_some_and(|r| r.org_uid == org_owned) {
            return Err(EmbedError { class: "NotFound", message: format!("no job {id}") });
        }
        let runs = self.0.runs.clone();
        let id_cancel = id.to_string();
        blocking(move || runs.cancel(&id_cancel).map(|_| ()).map_err(crate::exec::internal)).await?;
        Ok(())
    }
}
