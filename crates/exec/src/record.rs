//! The record of a run: one per statement a server was asked to run,
//! written before the statement starts and kept after it ends. It is
//! what a caller polls, what a cache lookup finds, and what an operator
//! reads to see what the server has been doing.
//!
//! The same fields are a row of the results table when the records are
//! kept in Postgres, so a name here is a column there. A credential is
//! never among them.

use serde::{Deserialize, Serialize};

/// What kind of run it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// Planned here from a spec or an expression: cached, and shared
    /// with an identical run in flight.
    Semantic,
    /// The caller's own statement: never cached, never shared.
    Sql,
    /// A dimension's values, read for a sample: found by the same key
    /// as a semantic run of the same statement, kept past its
    /// `cache_ttl`, and opened read-only.
    Sample,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Semantic => "semantic",
            Kind::Sql => "sql",
            Kind::Sample => "sample",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Queued => "queued",
            Status::Running => "running",
            Status::Succeeded => "succeeded",
            Status::Failed => "failed",
            Status::Cancelled => "cancelled",
        }
    }

    /// Whether the run is over, one way or another.
    pub fn is_final(self) -> bool {
        matches!(self, Status::Succeeded | Status::Failed | Status::Cancelled)
    }
}

/// One run. Times are RFC 3339, UTC.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: Kind,
    pub status: Status,
    /// Why it ended as it did, as a word a client can match on: one of
    /// [`reason`]'s. `error` says the same in prose.
    #[serde(default)]
    pub reason: Option<String>,
    pub error: Option<String>,
    /// How many times a worker has taken it: one for a run that ran
    /// once. A worker's last word on a run counts only while this is
    /// still the number it took it under.
    #[serde(default)]
    pub attempts: u32,
    /// The prep job a pull was made for.
    #[serde(default)]
    pub parent_id: Option<String>,
    /// Rows returned; rows affected, for a statement that wrote.
    pub row_count: Option<u64>,
    /// What an identical question finds this by. `None` for a run that
    /// is not cached: a `sql` run, or a datasource whose `cache_ttl` is 0.
    pub cache_key: Option<String>,
    /// Set by invalidation: the result no longer answers.
    pub dirty: bool,
    /// Kept as a dimension's sample: it stays in the store past its
    /// `expires_at`, and is served to a sample read though dirty.
    #[serde(default)]
    pub sample: bool,
    /// What started a sample job: `request`, `read`, `refresh` or
    /// `presample`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// The physical tables the statement reads, as the model names
    /// them. Empty for a `sql` run.
    pub tables: Vec<String>,
    pub org_uid: String,
    pub project_uid: String,
    /// Where it came from, for whoever reads the record. Not part of
    /// the cache key.
    pub branch: String,
    pub datasource_uid: String,
    pub sql: String,
    pub spec: Option<serde_json::Value>,
    pub expr: Option<String>,
    /// The plan's columns, in SELECT order, with how each is shown: what
    /// a client is sent beside the rows. Not part of the cache key, and
    /// absent for a `sql` run.
    #[serde(skip)]
    pub presentation: Option<serde_json::Value>,
    /// The row limit in the statement, when it has one.
    pub row_limit: Option<u64>,
    /// The node running it.
    pub hostname: String,
    /// Where the result is in the object store. `None` when it is only
    /// on the node's own disk.
    pub object_store_path: Option<String>,
    pub created_at: String,
    pub queued_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    /// Refreshed while the run is alive, so a run nobody is running any
    /// more can be told from one that is merely long.
    pub updated_at: String,
    pub cancelled_at: Option<String>,
    /// When the run must be over, its time queued included: `queued_at`
    /// plus the datasource's `query_timeout`.
    #[serde(default)]
    pub deadline_at: Option<String>,
    /// When the result stops answering: `finished_at` plus the
    /// datasource's `cache_ttl`.
    pub expires_at: Option<String>,
}

/// Why a run ended as it did: the words a record's `reason` holds.
pub mod reason {
    /// The warehouse refused the statement or failed while running it.
    pub const SOURCE_ERROR: &str = "source_error";
    /// Its deadline passed, in the queue or while it ran.
    pub const TIMEOUT: &str = "timeout";
    /// The server stopped or restarted while it was in progress.
    pub const NODE_LOST: &str = "node_lost";
    /// A prep run whose output check held: nothing new was kept.
    pub const HELD: &str = "held";
    /// What was asked could not be run as asked.
    pub const INVALID: &str = "invalid";
    /// Its result could not be kept.
    pub const STORE_ERROR: &str = "store_error";
    /// The disk has no room for its result.
    pub const DISK_FULL: &str = "disk_full";
    /// Something in this server went wrong.
    pub const INTERNAL: &str = "internal";
    /// Somebody cancelled it.
    pub const CANCELLED: &str = "cancelled";
}

/// What a sample is shown as: `s-` and the start of the key its
/// result is found by.
pub fn sample_id(cache_key: &str) -> String {
    format!("s-{}", &cache_key[..cache_key.len().min(20)])
}

/// The org every record belongs to until there are orgs.
pub const DEFAULT_ORG: &str = "default";

/// What an identical question in the same org and project is found by:
/// the planned SQL, which already carries the row policies. Not the
/// user, the credential, the datasource or the branch.
pub fn run_cache_key(org_uid: &str, project_uid: &str, sql: &str) -> String {
    crate::engine::sha256(&format!("{org_uid}\n{project_uid}\n{sql}"))
}
