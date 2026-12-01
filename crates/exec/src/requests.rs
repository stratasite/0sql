//! The request log: every request that runs, plans or asks for a run,
//! including those that made no job, in a SQLite file of its own beside
//! the jobs (`requests.db`). Kept apart so that writing it never waits
//! on, nor holds up, a claim or a finish; so its rows age out on their
//! own; and so it may be deleted without touching a job.
//!
//! Rows are written a batch at a time, behind the requests, by
//! [`crate::Runs`]; past what may wait, a row is dropped and counted.

use crate::error::{Error, Result};
use crate::jobs::{heard, now_ms, said};
use rusqlite::{params, Connection, TransactionBehavior};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

/// One request, as the request log keeps it.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct RequestRow {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seq: Option<i64>,
    pub id: String,
    pub received_at: String,
    pub org_uid: String,
    pub project_uid: Option<String>,
    pub branch: Option<String>,
    /// `run`, `sql_exec`, `prep_run`, `plan`, `blend`, `mcp:<tool>`.
    pub kind: String,
    /// `hit`, `attached`, `started`, `queued`, `answered`, `planned`,
    /// `refused_busy`, `refused_invalid`, `plan_failed`, `error`.
    pub outcome: String,
    pub job_id: Option<String>,
    pub total_ms: i64,
    pub http_status: u16,
    pub error: Option<String>,
    /// What was asked, kept only for a request refused as invalid or
    /// that did not plan, its connection and secrets left out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
}

/// What a list of requests is narrowed to.
#[derive(Debug, Clone, Default)]
pub struct RequestFilter {
    pub kind: Option<String>,
    pub outcome: Option<String>,
    pub project_uid: Option<String>,
    pub job_id: Option<String>,
    pub since: Option<i64>,
    pub until: Option<i64>,
}

/// The most rows written in one transaction.
const BATCH: usize = 500;

const SCHEMA: &str = "PRAGMA auto_vacuum = INCREMENTAL;
    CREATE TABLE IF NOT EXISTS requests (
        seq INTEGER PRIMARY KEY AUTOINCREMENT,
        id TEXT NOT NULL,
        received_at INTEGER NOT NULL,
        org_uid TEXT NOT NULL,
        project_uid TEXT,
        branch TEXT,
        kind TEXT NOT NULL,
        outcome TEXT NOT NULL,
        job_id TEXT,
        total_ms INTEGER NOT NULL,
        http_status INTEGER NOT NULL,
        error TEXT,
        body TEXT
    );
    CREATE INDEX IF NOT EXISTS requests_paging ON requests (org_uid, seq);
    CREATE INDEX IF NOT EXISTS requests_job ON requests (job_id) WHERE job_id IS NOT NULL;
    CREATE INDEX IF NOT EXISTS requests_received ON requests (received_at);";

fn db(e: rusqlite::Error) -> Error {
    Error::Registry(format!("requests: {e}"))
}

/// The request log of one server.
pub struct Requests {
    path: PathBuf,
    conn: Mutex<Connection>,
}

impl std::fmt::Debug for Requests {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Requests({})", self.path.display())
    }
}

impl Requests {
    pub fn open(path: &Path) -> Result<Requests> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| Error::Io(dir.display().to_string(), e))?;
        }
        let conn = Connection::open(path).map_err(db)?;
        conn.busy_timeout(Duration::from_secs(10)).map_err(db)?;
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;").map_err(db)?;
        conn.execute_batch(SCHEMA).map_err(db)?;
        Ok(Requests { path: path.to_path_buf(), conn: Mutex::new(conn) })
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Requests, a few hundred to a transaction.
    pub fn log(&self, rows: &[RequestRow]) -> Result<()> {
        for chunk in rows.chunks(BATCH) {
            let mut conn = self.lock();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db)?;
            {
                let mut st = tx
                    .prepare_cached(
                        "INSERT INTO requests (id, received_at, org_uid, project_uid, branch, kind, outcome, job_id, total_ms, http_status, error, body) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                    )
                    .map_err(db)?;
                for r in chunk {
                    st.execute(params![
                        r.id,
                        heard(&r.received_at).unwrap_or_else(now_ms),
                        r.org_uid,
                        r.project_uid,
                        r.branch,
                        r.kind,
                        r.outcome,
                        r.job_id,
                        r.total_ms,
                        r.http_status,
                        r.error,
                        r.body
                    ])
                    .map_err(db)?;
                }
            }
            tx.commit().map_err(db)?;
        }
        Ok(())
    }

    /// One page of requests in `org_uid`, newest first.
    pub fn list(&self, org_uid: &str, filter: &RequestFilter, cursor: Option<i64>, limit: usize) -> Result<Vec<RequestRow>> {
        let conn = self.lock();
        let mut st = conn
            .prepare_cached(
                "SELECT seq, id, received_at, org_uid, project_uid, branch, kind, outcome, job_id, total_ms, http_status, error, body \
                 FROM requests WHERE org_uid = ?1 AND (?2 IS NULL OR seq < ?2) AND (?3 IS NULL OR kind = ?3) AND (?4 IS NULL OR outcome = ?4) \
                 AND (?5 IS NULL OR project_uid = ?5) AND (?6 IS NULL OR job_id = ?6) AND (?7 IS NULL OR received_at >= ?7) \
                 AND (?8 IS NULL OR received_at < ?8) ORDER BY seq DESC LIMIT ?9",
            )
            .map_err(db)?;
        let rows = st
            .query_map(
                params![
                    org_uid,
                    cursor,
                    filter.kind,
                    filter.outcome,
                    filter.project_uid,
                    filter.job_id,
                    filter.since,
                    filter.until,
                    limit as i64
                ],
                |r| {
                    Ok(RequestRow {
                        seq: Some(r.get(0)?),
                        id: r.get(1)?,
                        received_at: said(r.get(2)?),
                        org_uid: r.get(3)?,
                        project_uid: r.get(4)?,
                        branch: r.get(5)?,
                        kind: r.get(6)?,
                        outcome: r.get(7)?,
                        job_id: r.get(8)?,
                        total_ms: r.get(9)?,
                        http_status: r.get::<_, i64>(10)? as u16,
                        error: r.get(11)?,
                        body: r.get(12)?,
                    })
                },
            )
            .map_err(db)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)
    }

    /// How requests in `org_uid` since `since` were met, by outcome.
    pub fn outcomes(&self, org_uid: &str, project_uid: Option<&str>, since: i64) -> Result<serde_json::Map<String, serde_json::Value>> {
        let conn = self.lock();
        let mut st = conn
            .prepare("SELECT outcome, count(*) FROM requests WHERE org_uid = ?1 AND (?2 IS NULL OR project_uid = ?2) AND received_at >= ?3 GROUP BY outcome")
            .map_err(db)?;
        let rows = st.query_map(params![org_uid, project_uid, since], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))).map_err(db)?;
        let mut out = serde_json::Map::new();
        for row in rows {
            let (outcome, n) = row.map_err(db)?;
            out.insert(outcome, serde_json::json!(n));
        }
        Ok(out)
    }

    /// Forgets requests older than `keep`, and gives the file back the
    /// room they took. How many.
    pub fn prune(&self, keep: Duration) -> Result<usize> {
        let before = now_ms() - keep.as_millis() as i64;
        let conn = self.lock();
        let n = conn.execute("DELETE FROM requests WHERE received_at < ?1", [before]).map_err(db)?;
        conn.execute_batch("PRAGMA incremental_vacuum").map_err(db)?;
        Ok(n)
    }
}
