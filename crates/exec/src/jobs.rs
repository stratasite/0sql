//! The jobs of a server, in one SQLite file beside its results.
//!
//! Every piece of work a server does for a caller is a job: a semantic
//! query, a caller's own SQL, a data prep run. A job has one lifecycle,
//! the same for every kind, kept in `jobs`; what only one kind has is in
//! a table of its own, `results` for a statement and `prep_runs` and
//! `prep_steps` for a prep run.
//!
//! ```text
//!             claim (attempts + 1)            finish (fenced)
//!   queued ─────────────────────────► running ───────────────► succeeded
//!     │                                  │                      failed
//!     ├─ cancel ───► cancelled           ├─ deadline ─► failed/timeout
//!     └─ deadline ─► failed/timeout      └─ restart ──► queued, once, or
//!                                                       failed/node_lost
//! ```
//!
//! Each move is one guarded statement that says whether it won. A
//! worker's last word on a job counts only while the job is still
//! `running` under the attempt it took it as, so a job that something
//! else already ended stays as that left it. The queue is the table:
//! nothing waits in memory, and what was queued when the server stopped
//! is still queued when it starts.
//!
//! Times are milliseconds since the epoch. The file is the server's own:
//! it is made and migrated here, and started empty.

use crate::engine::{parse_rfc3339, rfc3339, NEVER_EXPIRES};
use crate::error::{Error, Result};
use crate::record::{reason, Kind, Record, Status};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

/// The migrations, in order; the file's `user_version` says how many
/// have been applied.
const MIGRATIONS: &[&str] = &[
    // 1: jobs, the results of statements, and sealed request credentials.
    "CREATE TABLE jobs (
        seq INTEGER PRIMARY KEY AUTOINCREMENT,
        id TEXT NOT NULL UNIQUE,
        type TEXT NOT NULL,
        status TEXT NOT NULL,
        reason TEXT,
        error TEXT,
        attempts INTEGER NOT NULL DEFAULT 0,
        priority INTEGER NOT NULL DEFAULT 0,
        parent_id TEXT,
        org_uid TEXT NOT NULL,
        project_uid TEXT NOT NULL,
        branch TEXT NOT NULL,
        datasource_uid TEXT,
        dataset TEXT,
        cap INTEGER,
        hostname TEXT NOT NULL,
        queued_at INTEGER NOT NULL,
        started_at INTEGER,
        finished_at INTEGER,
        deadline_at INTEGER,
        cancelled_at INTEGER,
        updated_at INTEGER NOT NULL
    );
    CREATE INDEX jobs_claim ON jobs (priority, seq) WHERE status = 'queued';
    CREATE INDEX jobs_running ON jobs (org_uid, project_uid, datasource_uid) WHERE status = 'running';
    CREATE INDEX jobs_dataset ON jobs (org_uid, project_uid, dataset) WHERE status IN ('queued', 'running');
    CREATE INDEX jobs_paging ON jobs (org_uid, seq);
    CREATE INDEX jobs_parent ON jobs (parent_id) WHERE parent_id IS NOT NULL;
    CREATE INDEX jobs_finished ON jobs (finished_at);
    CREATE TABLE results (
        job_id TEXT PRIMARY KEY REFERENCES jobs(id) ON DELETE CASCADE,
        cache_key TEXT,
        dirty INTEGER NOT NULL DEFAULT 0,
        expires_at INTEGER,
        tables TEXT NOT NULL DEFAULT '[]',
        sql TEXT NOT NULL,
        spec TEXT,
        expr TEXT,
        row_limit INTEGER,
        row_count INTEGER,
        object_store_path TEXT,
        ttl INTEGER,
        result_bytes INTEGER
    );
    CREATE INDEX results_key ON results (cache_key) WHERE cache_key IS NOT NULL;
    CREATE TABLE job_secrets (
        job_id TEXT PRIMARY KEY REFERENCES jobs(id) ON DELETE CASCADE,
        sealed BLOB NOT NULL
    );",
    // 2: data prep runs, and the steps each has done.
    "CREATE TABLE prep_runs (
        job_id TEXT PRIMARY KEY REFERENCES jobs(id) ON DELETE CASCADE,
        run_id TEXT NOT NULL,
        request TEXT NOT NULL,
        request_hash TEXT NOT NULL,
        inputs_hash TEXT,
        record TEXT NOT NULL
    );
    CREATE INDEX prep_runs_run ON prep_runs (run_id);
    CREATE TABLE prep_steps (
        job_id TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
        step TEXT NOT NULL,
        finished_at INTEGER NOT NULL,
        detail TEXT,
        PRIMARY KEY (job_id, step)
    );",
    // 3: a result's columns as the plan shows them.
    "ALTER TABLE results ADD COLUMN presentation TEXT;",
    // 4: groups: the statements one request with totals was answered
    // by, the detail first, each a job of its own.
    "CREATE TABLE job_groups (
        id TEXT PRIMARY KEY,
        org_uid TEXT NOT NULL,
        project_uid TEXT NOT NULL,
        branch TEXT NOT NULL,
        parts TEXT NOT NULL,
        created_at INTEGER NOT NULL
    );",
    // 5: samples. A result kept as a dimension's sample is marked, and
    // a sample job says what started it. `samples` is what is known of
    // each sample beyond its result: when it was last read and how
    // often, and when it was dropped for not being read; its row
    // outlives the result, so a key that once had a sample is known.
    "ALTER TABLE results ADD COLUMN sample INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE results ADD COLUMN origin TEXT;
    CREATE INDEX results_sample ON results (cache_key) WHERE sample = 1;
    CREATE TABLE samples (
        cache_key TEXT PRIMARY KEY,
        org_uid TEXT NOT NULL,
        project_uid TEXT NOT NULL,
        last_read_at INTEGER NOT NULL,
        reads INTEGER NOT NULL DEFAULT 0,
        dropped_at INTEGER
    );",
];

/// The job types a statement is.
pub(crate) const STATEMENTS: [&str; 3] = ["semantic", "sql", "sample"];

/// How many times a job may be taken in all: once, and once more after
/// a restart. A job that takes the server down twice is not taken again.
pub const MAX_ATTEMPTS: u32 = 2;

/// Milliseconds since the epoch, now.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// A time as a record says it: RFC 3339 to the second.
pub(crate) fn said(ms: i64) -> String {
    rfc3339((ms.max(0) / 1000) as u64)
}

/// A time a record says, back in milliseconds.
pub(crate) fn heard(s: &str) -> Option<i64> {
    parse_rfc3339(s).map(|secs| secs as i64 * 1000)
}

fn never_ms() -> i64 {
    heard(NEVER_EXPIRES).unwrap_or(i64::MAX)
}

/// The key request credentials are sealed with: 32 bytes. Never shown.
#[derive(Clone)]
pub struct SecretKey([u8; 32]);

impl std::fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretKey(…)")
    }
}

impl SecretKey {
    /// A key from its text: 64 hex digits.
    pub fn parse(text: &str) -> std::result::Result<SecretKey, String> {
        let text = text.trim();
        if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("ZSQL_SECRET_KEY is 64 hex digits (32 bytes); `openssl rand -hex 32` makes one".into());
        }
        let mut key = [0u8; 32];
        for (i, byte) in key.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).map_err(|e| e.to_string())?;
        }
        Ok(SecretKey(key))
    }

    /// The key in `file`, made there first when there is none: a file
    /// only the server's user reads, as deployed credentials are kept.
    pub fn in_file(file: &Path) -> Result<SecretKey> {
        let io = |e| Error::Io(file.display().to_string(), e);
        // Made only when there is none: a key that cannot be read is an
        // error, never a reason to make another and orphan what it sealed.
        match std::fs::read_to_string(file) {
            Ok(text) => return SecretKey::parse(&text).map_err(|why| Error::Registry(format!("{}: {why}", file.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io(e)),
        }
        let mut key = [0u8; 32];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut key)
            .map_err(|_| Error::Registry("no randomness for a secret key".into()))?;
        let text: String = key.iter().map(|b| format!("{b:02x}")).collect();
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir).map_err(io)?;
        }
        let tmp = file.with_extension("tmp");
        {
            use std::io::Write;
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            let mut f = options.open(&tmp).map_err(io)?;
            f.write_all(text.as_bytes()).map_err(io)?;
            f.sync_all().map_err(io)?;
        }
        std::fs::rename(&tmp, file).map_err(io)?;
        if let Some(dir) = file.parent().and_then(|d| std::fs::File::open(d).ok()) {
            let _ = dir.sync_all();
        }
        Ok(SecretKey(key))
    }

    fn aead(&self) -> ring::aead::LessSafeKey {
        ring::aead::LessSafeKey::new(ring::aead::UnboundKey::new(&ring::aead::CHACHA20_POLY1305, &self.0).expect("a 32-byte key"))
    }

    /// `plain` sealed for job `id`: a nonce, then the ciphertext and its
    /// tag. Bound to the id, so a sealed value moved to another job does
    /// not open.
    pub fn seal(&self, id: &str, plain: &[u8]) -> Result<Vec<u8>> {
        let mut nonce = [0u8; 12];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut nonce)
            .map_err(|_| Error::Registry("no randomness for a nonce".into()))?;
        let mut sealed = plain.to_vec();
        self.aead()
            .seal_in_place_append_tag(ring::aead::Nonce::assume_unique_for_key(nonce), ring::aead::Aad::from(id.as_bytes()), &mut sealed)
            .map_err(|_| Error::Registry("a secret could not be sealed".into()))?;
        let mut out = nonce.to_vec();
        out.extend(sealed);
        Ok(out)
    }

    /// What [`seal`](Self::seal) sealed for `id`; `None` when this key
    /// does not open it.
    pub fn open(&self, id: &str, sealed: &[u8]) -> Option<Vec<u8>> {
        if sealed.len() < 12 {
            return None;
        }
        let (nonce, rest) = sealed.split_at(12);
        let mut rest = rest.to_vec();
        let nonce = ring::aead::Nonce::try_assume_unique_for_key(nonce).ok()?;
        let plain = self.aead().open_in_place(nonce, ring::aead::Aad::from(id.as_bytes()), &mut rest).ok()?;
        Some(plain.to_vec())
    }
}

/// The jobs one request with totals was answered by: see
/// [`Jobs::put_group`].
#[derive(Debug, Clone)]
pub struct Group {
    pub id: String,
    pub org_uid: String,
    pub project_uid: String,
    pub branch: String,
    /// JSON: an array of objects, each with the `id` of its job.
    pub parts: String,
}

/// A job to record as queued.
pub(crate) struct NewJob<'a> {
    pub record: &'a Record,
    /// When it was queued and when it must be over, to the millisecond:
    /// the record says them only to the second.
    pub queued_ms: i64,
    pub deadline_ms: Option<i64>,
    /// Running statements its datasource may have at once.
    pub cap: Option<u32>,
    pub priority: u8,
    pub dataset: Option<&'a str>,
    /// How long its result answers.
    pub ttl: Option<zsql_datasource::CacheTtl>,
    pub sealed: Option<Vec<u8>>,
}

/// What is known of a sample beyond its result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SampleRow {
    pub cache_key: String,
    pub org_uid: String,
    pub project_uid: String,
    /// Milliseconds since the epoch.
    pub last_read_at: i64,
    pub reads: u64,
    pub dropped_at: Option<i64>,
}

/// A sample as a list shows it: its result, and how it has been read.
#[derive(Debug, Clone)]
pub struct SampleEntry {
    pub record: Record,
    pub result_bytes: Option<u64>,
    pub last_read_at: Option<i64>,
    pub reads: u64,
}

/// A data prep run to record as queued.
pub struct NewPrep<'a> {
    pub id: &'a str,
    pub org_uid: &'a str,
    pub project_uid: &'a str,
    pub dataset: &'a str,
    pub run_id: &'a str,
    /// What was asked, as JSON: what a worker runs it from.
    pub request: &'a str,
    pub request_hash: &'a str,
    /// Its record, as JSON.
    pub record: &'a str,
    pub hostname: &'a str,
    pub deadline_ms: i64,
    pub sealed: Option<Vec<u8>>,
}

/// A data prep run as kept: its lifecycle and what only it has.
#[derive(Debug, Clone)]
pub struct PrepRow {
    pub job_id: String,
    pub org_uid: String,
    pub project_uid: String,
    pub run_id: String,
    pub status: Status,
    pub reason: Option<String>,
    pub error: Option<String>,
    pub attempts: u32,
    pub queued_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub deadline_at: Option<i64>,
    pub cancelled_at: Option<i64>,
    pub dataset: String,
    pub request: String,
    pub request_hash: String,
    pub inputs_hash: Option<String>,
    pub record: String,
}

/// One row of `jobs`, for a list: what every kind of job has.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct JobRow {
    pub seq: i64,
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub status: String,
    pub reason: Option<String>,
    pub error: Option<String>,
    pub attempts: u32,
    pub parent_id: Option<String>,
    pub org_uid: String,
    pub project_uid: String,
    pub branch: String,
    pub datasource_uid: Option<String>,
    pub dataset: Option<String>,
    pub queued_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub deadline_at: Option<String>,
    pub cancelled_at: Option<String>,
    /// Milliseconds from queued to started, or to now while queued.
    pub queue_ms: Option<i64>,
    /// Milliseconds from started to finished.
    pub run_ms: Option<i64>,
    pub row_count: Option<u64>,
    /// Bytes its result takes on this server's disk.
    pub result_bytes: Option<u64>,
    /// Whether a cancel would do anything: it is queued, or running and
    /// not yet asked to stop.
    pub cancellable: bool,
    /// The sample a `sample` job reads, as its id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample: Option<String>,
    /// What started a `sample` job.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
}

/// What a list of jobs is narrowed to.
#[derive(Debug, Clone, Default)]
pub struct JobFilter {
    pub kind: Option<String>,
    pub status: Option<String>,
    pub reason: Option<String>,
    pub project_uid: Option<String>,
    pub branch: Option<String>,
    pub datasource_uid: Option<String>,
    pub dataset: Option<String>,
    /// What started a sample job.
    pub origin: Option<String>,
    /// Queued at or after, in milliseconds.
    pub since: Option<i64>,
    /// Queued before, in milliseconds.
    pub until: Option<i64>,
}

/// The jobs of one server.
pub struct Jobs {
    path: PathBuf,
    conn: Mutex<Connection>,
    /// A connection of its own for what only reads: a page of jobs or a
    /// summary never waits behind a claim, nor a claim behind it.
    reader: Mutex<Connection>,
    /// What each job's async waiters wait on, while anyone waits.
    watchers: Mutex<std::collections::HashMap<String, std::sync::Weak<tokio::sync::Notify>>>,
    key: SecretKey,
    /// Records read by id, counted: what a test of waiting measures.
    reads: std::sync::atomic::AtomicU64,
}

impl std::fmt::Debug for Jobs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Jobs({})", self.path.display())
    }
}

fn db(e: rusqlite::Error) -> Error {
    Error::Registry(format!("jobs: {e}"))
}

const RECORD_COLUMNS: &str = "j.id, j.type, j.status, j.reason, j.error, j.attempts, j.parent_id, j.org_uid, j.project_uid, j.branch, \
     j.datasource_uid, j.hostname, j.queued_at, j.started_at, j.finished_at, j.deadline_at, j.cancelled_at, j.updated_at, \
     r.cache_key, r.dirty, r.expires_at, r.tables, r.sql, r.spec, r.expr, r.row_limit, r.row_count, r.object_store_path, r.presentation, \
     r.sample, r.origin";

fn record_of(row: &rusqlite::Row<'_>) -> rusqlite::Result<Record> {
    let kind: String = row.get(1)?;
    let status: String = row.get(2)?;
    let text = |e: String| rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, e.into());
    let tables: String = row.get(21)?;
    let spec: Option<String> = row.get(23)?;
    Ok(Record {
        id: row.get(0)?,
        kind: match kind.as_str() {
            "semantic" => Kind::Semantic,
            "sql" => Kind::Sql,
            "sample" => Kind::Sample,
            other => return Err(text(format!("jobs.type is {other:?}, not a statement"))),
        },
        status: status_of(&status).ok_or_else(|| text(format!("jobs.status is {status:?}")))?,
        reason: row.get(3)?,
        error: row.get(4)?,
        attempts: row.get::<_, i64>(5)? as u32,
        parent_id: row.get(6)?,
        org_uid: row.get(7)?,
        project_uid: row.get(8)?,
        branch: row.get(9)?,
        datasource_uid: row.get::<_, Option<String>>(10)?.unwrap_or_default(),
        hostname: row.get(11)?,
        created_at: said(row.get(12)?),
        queued_at: said(row.get(12)?),
        started_at: row.get::<_, Option<i64>>(13)?.map(said),
        finished_at: row.get::<_, Option<i64>>(14)?.map(said),
        deadline_at: row.get::<_, Option<i64>>(15)?.map(said),
        cancelled_at: row.get::<_, Option<i64>>(16)?.map(said),
        updated_at: said(row.get(17)?),
        cache_key: row.get(18)?,
        dirty: row.get::<_, i64>(19)? != 0,
        sample: row.get::<_, i64>(29)? != 0,
        origin: row.get(30)?,
        expires_at: row.get::<_, Option<i64>>(20)?.map(|ms| if ms >= never_ms() { NEVER_EXPIRES.to_string() } else { said(ms) }),
        tables: serde_json::from_str(&tables).map_err(|e| text(e.to_string()))?,
        sql: row.get(22)?,
        spec: spec.map(|s| serde_json::from_str(&s)).transpose().map_err(|e| text(e.to_string()))?,
        expr: row.get(24)?,
        row_limit: row.get::<_, Option<i64>>(25)?.map(|n| n as u64),
        row_count: row.get::<_, Option<i64>>(26)?.map(|n| n as u64),
        object_store_path: row.get(27)?,
        presentation: row.get::<_, Option<String>>(28)?.map(|s| serde_json::from_str(&s)).transpose().map_err(|e| text(e.to_string()))?,
    })
}

pub(crate) fn status_of(s: &str) -> Option<Status> {
    Some(match s {
        "queued" => Status::Queued,
        "running" => Status::Running,
        "succeeded" => Status::Succeeded,
        "failed" => Status::Failed,
        "cancelled" => Status::Cancelled,
        _ => return None,
    })
}

const ROW_COLUMNS: &str = "j.seq, j.id, j.type, j.status, j.reason, j.error, j.attempts, j.parent_id, j.org_uid, j.project_uid, j.branch, \
     j.datasource_uid, j.dataset, j.queued_at, j.started_at, j.finished_at, j.deadline_at, j.cancelled_at, r.row_count, r.result_bytes, \
     r.cache_key, r.origin";

fn row_of(row: &rusqlite::Row<'_>, now: i64) -> rusqlite::Result<JobRow> {
    let status: String = row.get(3)?;
    let queued: i64 = row.get(13)?;
    let started: Option<i64> = row.get(14)?;
    let finished: Option<i64> = row.get(15)?;
    let cancelled: Option<i64> = row.get(17)?;
    let kind: String = row.get(2)?;
    let sample = kind == "sample";
    Ok(JobRow {
        seq: row.get(0)?,
        id: row.get(1)?,
        sample: row.get::<_, Option<String>>(20)?.filter(|_| sample).map(|key| crate::record::sample_id(&key)),
        origin: row.get::<_, Option<String>>(21)?.filter(|_| sample),
        kind,
        cancellable: status == "queued" || (status == "running" && cancelled.is_none()),
        queue_ms: match (started, status.as_str()) {
            (Some(s), _) => Some(s - queued),
            (None, "queued") => Some(now - queued),
            (None, _) => finished.map(|f| f - queued),
        },
        run_ms: started.and_then(|s| finished.map(|f| f - s)),
        status,
        reason: row.get(4)?,
        error: row.get::<_, Option<String>>(5)?.map(|e| e.lines().next().unwrap_or_default().to_string()),
        attempts: row.get::<_, i64>(6)? as u32,
        parent_id: row.get(7)?,
        org_uid: row.get(8)?,
        project_uid: row.get(9)?,
        branch: row.get(10)?,
        datasource_uid: row.get(11)?,
        dataset: row.get(12)?,
        queued_at: said(queued),
        started_at: started.map(said),
        finished_at: finished.map(said),
        deadline_at: row.get::<_, Option<i64>>(16)?.map(said),
        cancelled_at: cancelled.map(said),
        row_count: row.get::<_, Option<i64>>(18)?.map(|n| n as u64),
        result_bytes: row.get::<_, Option<i64>>(19)?.map(|n| n as u64),
    })
}

impl Jobs {
    /// Opens the file at `path`, made and brought up to date first.
    pub fn open(path: &Path, key: SecretKey) -> Result<Jobs> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| Error::Io(dir.display().to_string(), e))?;
        }
        let conn = Connection::open(path).map_err(db)?;
        conn.busy_timeout(Duration::from_secs(10)).map_err(db)?;
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON;").map_err(db)?;
        // Migrated before the reader opens, so it reads the tables made.
        let migrating = Mutex::new(conn);
        Jobs::migrate_on(&migrating, path)?;
        let reader =
            Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX)
                .map_err(db)?;
        reader.busy_timeout(Duration::from_secs(10)).map_err(db)?;
        Ok(Jobs {
            path: path.to_path_buf(),
            conn: migrating,
            reader: Mutex::new(reader),
            watchers: Mutex::default(),
            key,
            reads: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// The migrations not yet applied, each in a transaction of its own.
    fn migrate_on(conn: &Mutex<Connection>, path: &Path) -> Result<()> {
        let mut conn = conn.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let applied: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).map_err(db)?;
        if applied as usize > MIGRATIONS.len() {
            return Err(Error::Registry(format!(
                "{} was made by a newer build (schema {applied}; this build knows {}): run that build, or move the file aside to start empty",
                path.display(),
                MIGRATIONS.len()
            )));
        }
        for (n, sql) in MIGRATIONS.iter().enumerate().skip(applied as usize) {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db)?;
            tx.execute_batch(sql).map_err(db)?;
            tx.execute_batch(&format!("PRAGMA user_version = {}", n + 1)).map_err(db)?;
            tx.commit().map_err(db)?;
        }
        Ok(())
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn read(&self) -> MutexGuard<'_, Connection> {
        self.reader.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// What wakes an async waiter on job `id` when its status changes: a
    /// waiter reads the job when told, and not between.
    pub fn watch(&self, id: &str) -> std::sync::Arc<tokio::sync::Notify> {
        let mut watchers = self.watchers.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(n) = watchers.get(id).and_then(std::sync::Weak::upgrade) {
            return n;
        }
        watchers.retain(|_, w| w.strong_count() > 0);
        let n = std::sync::Arc::new(tokio::sync::Notify::new());
        watchers.insert(id.to_string(), std::sync::Arc::downgrade(&n));
        n
    }

    /// Tells the async waiters on job `id` that it changed.
    pub fn signal(&self, id: &str) {
        let watchers = self.watchers.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(n) = watchers.get(id).and_then(std::sync::Weak::upgrade) {
            n.notify_waiters();
        }
    }

    /// `f` in one write transaction, taken at once: what it reads is
    /// still so when it writes.
    pub(crate) fn write<T>(&self, f: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T>) -> Result<T> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db)?;
        let out = f(&tx)?;
        tx.commit().map_err(db)?;
        Ok(out)
    }

    pub fn key(&self) -> &SecretKey {
        &self.key
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    // --- statements -------------------------------------------------

    /// A statement's job, recorded as queued.
    pub(crate) fn insert(tx: &rusqlite::Transaction<'_>, new: &NewJob<'_>) -> Result<()> {
        let r = new.record;
        let queued = new.queued_ms;
        tx.execute(
            "INSERT INTO jobs (id, type, status, attempts, priority, parent_id, org_uid, project_uid, branch, datasource_uid, dataset, \
             cap, hostname, queued_at, deadline_at, updated_at) \
             VALUES (?1, ?2, 'queued', 0, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?12)",
            params![
                r.id,
                r.kind.as_str(),
                new.priority,
                r.parent_id,
                r.org_uid,
                r.project_uid,
                r.branch,
                r.datasource_uid,
                new.dataset,
                new.cap,
                r.hostname,
                queued,
                new.deadline_ms,
            ],
        )
        .map_err(|e| match e {
            rusqlite::Error::SqliteFailure(f, _) if f.code == rusqlite::ErrorCode::ConstraintViolation => Error::Duplicate(r.id.clone()),
            e => db(e),
        })?;
        tx.execute(
            "INSERT INTO results (job_id, cache_key, tables, sql, spec, expr, row_limit, ttl, presentation, origin) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                r.id,
                r.cache_key,
                serde_json::to_string(&r.tables)?,
                r.sql,
                r.spec.as_ref().map(serde_json::to_string).transpose()?,
                r.expr,
                r.row_limit.map(|n| n as i64),
                new.ttl.map(|t| match t {
                    zsql_datasource::CacheTtl::Never => -1,
                    zsql_datasource::CacheTtl::For(d) => d.as_secs() as i64,
                }),
                r.presentation.as_ref().map(serde_json::to_string).transpose()?,
                r.origin,
            ],
        )
        .map_err(db)?;
        if let Some(sealed) = &new.sealed {
            tx.execute("INSERT INTO job_secrets (job_id, sealed) VALUES (?1, ?2)", params![r.id, sealed]).map_err(db)?;
        }
        Ok(())
    }

    pub(crate) fn record_in(conn: &Connection, id: &str) -> Result<Option<Record>> {
        conn.query_row(&format!("SELECT {RECORD_COLUMNS} FROM jobs j JOIN results r ON r.job_id = j.id WHERE j.id = ?1"), [id], record_of)
            .optional()
            .map_err(db)
    }

    /// The record of a statement's job.
    pub fn get(&self, id: &str) -> Result<Option<Record>> {
        self.reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Jobs::record_in(&self.read(), id)
    }

    /// How many records have been read by id.
    #[doc(hidden)]
    pub fn reads(&self) -> u64 {
        self.reads.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Results that answer `cache_key` now, newest first: succeeded, not
    /// dirty, not expired.
    pub(crate) fn cached_in(conn: &Connection, cache_key: &str) -> Result<Vec<Record>> {
        let mut st = conn
            .prepare_cached(&format!(
                "SELECT {RECORD_COLUMNS} FROM jobs j JOIN results r ON r.job_id = j.id \
                 WHERE r.cache_key = ?1 AND j.status = 'succeeded' AND r.dirty = 0 AND r.expires_at > ?2 \
                 ORDER BY j.finished_at DESC, j.seq DESC LIMIT 8"
            ))
            .map_err(db)?;
        let rows = st.query_map(params![cache_key, now_ms()], record_of).map_err(db)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)
    }

    pub fn cached(&self, cache_key: &str) -> Result<Option<Record>> {
        Ok(Jobs::cached_in(&self.read(), cache_key)?.into_iter().next())
    }

    /// A run of `cache_key` that has not ended and whose result will
    /// answer, for an identical request to join. One made dirty while
    /// it ran reads what was there before the change, and is not joined.
    pub(crate) fn in_flight_in(conn: &Connection, cache_key: &str) -> Result<Option<Record>> {
        conn.query_row(
            &format!(
                "SELECT {RECORD_COLUMNS} FROM jobs j JOIN results r ON r.job_id = j.id \
                 WHERE r.cache_key = ?1 AND j.status IN ('queued', 'running') AND r.dirty = 0 ORDER BY j.seq LIMIT 1"
            ),
            [cache_key],
            record_of,
        )
        .optional()
        .map_err(db)
    }

    pub fn in_flight(&self, cache_key: &str) -> Result<Option<Record>> {
        Jobs::in_flight_in(&self.read(), cache_key)
    }

    // --- samples ----------------------------------------------------

    /// The results a sample of `cache_key` may be read from, newest
    /// first: one marked as a sample, dirty or expired as it may be,
    /// or one any run made that still answers.
    pub(crate) fn samples_in(conn: &Connection, cache_key: &str) -> Result<Vec<Record>> {
        let mut st = conn
            .prepare_cached(&format!(
                "SELECT {RECORD_COLUMNS} FROM jobs j JOIN results r ON r.job_id = j.id \
                 WHERE r.cache_key = ?1 AND j.status = 'succeeded' AND (r.sample = 1 OR (r.dirty = 0 AND r.expires_at > ?2)) \
                 ORDER BY j.finished_at DESC, j.seq DESC LIMIT 8"
            ))
            .map_err(db)?;
        let rows = st.query_map(params![cache_key, now_ms()], record_of).map_err(db)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)
    }

    /// `samples_in`, read on the reader.
    pub fn samples(&self, cache_key: &str) -> Result<Vec<Record>> {
        Jobs::samples_in(&self.read(), cache_key)
    }

    /// Marks a result as a sample, so it is kept as one, and notes the
    /// sample as read now: a sample is known from the moment it is one.
    pub(crate) fn mark_sample_in(tx: &rusqlite::Transaction<'_>, id: &str) -> Result<()> {
        tx.execute("UPDATE results SET sample = 1 WHERE job_id = ?1 AND sample = 0", [id]).map_err(db)?;
        tx.execute(
            "INSERT INTO samples (cache_key, org_uid, project_uid, last_read_at, reads) \
             SELECT r.cache_key, j.org_uid, j.project_uid, ?2, 0 FROM jobs j JOIN results r ON r.job_id = j.id \
             WHERE j.id = ?1 AND r.cache_key IS NOT NULL \
             ON CONFLICT (cache_key) DO UPDATE SET dropped_at = NULL, \
             last_read_at = CASE WHEN samples.dropped_at IS NULL THEN samples.last_read_at ELSE excluded.last_read_at END",
            params![id, now_ms()],
        )
        .map_err(db)?;
        Ok(())
    }

    pub fn mark_sample(&self, id: &str) -> Result<()> {
        self.write(|tx| Jobs::mark_sample_in(tx, id))
    }

    /// Lets a queued job go no later than `priority` would: what a
    /// caller who joins a job waiting behind others' does to it.
    pub(crate) fn hurry_in(tx: &rusqlite::Transaction<'_>, id: &str, priority: u8) -> Result<()> {
        tx.execute("UPDATE jobs SET priority = ?2 WHERE id = ?1 AND status = 'queued' AND priority > ?2", params![id, priority])
            .map_err(db)?;
        Ok(())
    }

    /// The newest job under `cache_key`, however it ended: what says
    /// why a sample that is not there is not.
    pub fn latest(&self, cache_key: &str) -> Result<Option<Record>> {
        self.read()
            .query_row(
                &format!(
                    "SELECT {RECORD_COLUMNS} FROM jobs j JOIN results r ON r.job_id = j.id WHERE r.cache_key = ?1 ORDER BY j.seq DESC LIMIT 1"
                ),
                [cache_key],
                record_of,
            )
            .optional()
            .map_err(db)
    }

    /// What is known of the sample under `cache_key`.
    pub fn sample_row(&self, cache_key: &str) -> Result<Option<SampleRow>> {
        self.read()
            .query_row(
                "SELECT cache_key, org_uid, project_uid, last_read_at, reads, dropped_at FROM samples WHERE cache_key = ?1",
                [cache_key],
                |r| {
                    Ok(SampleRow {
                        cache_key: r.get(0)?,
                        org_uid: r.get(1)?,
                        project_uid: r.get(2)?,
                        last_read_at: r.get(3)?,
                        reads: r.get::<_, i64>(4)? as u64,
                        dropped_at: r.get(5)?,
                    })
                },
            )
            .optional()
            .map_err(db)
    }

    /// Every key that has, or once had, a sample: with when each was
    /// last read, and whether it has been dropped.
    pub fn sample_rows(&self) -> Result<Vec<SampleRow>> {
        let conn = self.read();
        let mut st =
            conn.prepare_cached("SELECT cache_key, org_uid, project_uid, last_read_at, reads, dropped_at FROM samples").map_err(db)?;
        let rows = st
            .query_map([], |r| {
                Ok(SampleRow {
                    cache_key: r.get(0)?,
                    org_uid: r.get(1)?,
                    project_uid: r.get(2)?,
                    last_read_at: r.get(3)?,
                    reads: r.get::<_, i64>(4)? as u64,
                    dropped_at: r.get(5)?,
                })
            })
            .map_err(db)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)
    }

    /// Notes reads of samples: for each key, when it was last read and
    /// how many reads to add. A key with no row is not given one: only
    /// marking a result makes a sample.
    pub fn note_reads(&self, reads: &[(String, i64, u64)]) -> Result<()> {
        if reads.is_empty() {
            return Ok(());
        }
        self.write(|tx| {
            let mut st = tx
                .prepare_cached("UPDATE samples SET last_read_at = max(last_read_at, ?2), reads = reads + ?3 WHERE cache_key = ?1")
                .map_err(db)?;
            for (key, at, n) in reads {
                st.execute(params![key, at, *n as i64]).map_err(db)?;
            }
            Ok(())
        })
    }

    /// Drops the samples nobody has read since `before`: each loses its
    /// mark, so its result leaves the store as any other does, and its
    /// row says when. The keys dropped.
    pub fn drop_unread(&self, before: i64) -> Result<Vec<String>> {
        let now = now_ms();
        self.write(|tx| {
            let keys = {
                let mut st = tx.prepare("SELECT cache_key FROM samples WHERE dropped_at IS NULL AND last_read_at < ?1").map_err(db)?;
                let rows = st.query_map([before], |r| r.get::<_, String>(0)).map_err(db)?;
                rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)?
            };
            for key in &keys {
                tx.execute("UPDATE results SET sample = 0 WHERE cache_key = ?1 AND sample = 1", [key]).map_err(db)?;
                tx.execute("UPDATE samples SET dropped_at = ?2 WHERE cache_key = ?1", params![key, now]).map_err(db)?;
            }
            Ok(keys)
        })
    }

    /// The samples of `org_uid`, newest first: every result marked as
    /// one, narrowed to a project, a datasource or a table it read.
    pub fn sample_list(
        &self,
        org_uid: &str,
        project_uid: Option<&str>,
        datasource_uid: Option<&str>,
        table: Option<&str>,
        cursor: Option<i64>,
        limit: usize,
    ) -> Result<Vec<(i64, SampleEntry)>> {
        let conn = self.read();
        let mut st = conn
            .prepare_cached(&format!(
                "SELECT {RECORD_COLUMNS}, j.seq, r.result_bytes, s.last_read_at, s.reads FROM jobs j JOIN results r ON r.job_id = j.id \
                 LEFT JOIN samples s ON s.cache_key = r.cache_key \
                 WHERE r.sample = 1 AND j.status = 'succeeded' AND j.org_uid = ?1 AND (?2 IS NULL OR j.project_uid = ?2) \
                 AND (?3 IS NULL OR j.datasource_uid = ?3) \
                 AND (?4 IS NULL OR EXISTS (SELECT 1 FROM json_each(r.tables) t WHERE lower(t.value) = lower(?4))) \
                 AND (?5 IS NULL OR j.seq < ?5) ORDER BY j.seq DESC LIMIT ?6"
            ))
            .map_err(db)?;
        let rows = st
            .query_map(params![org_uid, project_uid, datasource_uid, table, cursor, limit as i64], |r| {
                Ok((
                    r.get::<_, i64>(31)?,
                    SampleEntry {
                        record: record_of(r)?,
                        result_bytes: r.get::<_, Option<i64>>(32)?.map(|n| n as u64),
                        last_read_at: r.get(33)?,
                        reads: r.get::<_, Option<i64>>(34)?.unwrap_or(0) as u64,
                    },
                ))
            })
            .map_err(db)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)
    }

    /// The cache keys of the samples a change to `tables` made stale.
    pub fn dirty_samples(&self, org_uid: &str, datasource_uid: &str, tables: &[String]) -> Result<Vec<String>> {
        let tables = serde_json::to_string(tables)?;
        let conn = self.read();
        let mut st = conn
            .prepare_cached(
                "SELECT DISTINCT r.cache_key FROM results r JOIN jobs j ON j.id = r.job_id WHERE r.sample = 1 AND r.dirty = 1 \
                 AND j.org_uid = ?1 AND j.datasource_uid = ?2 \
                 AND EXISTS (SELECT 1 FROM json_each(r.tables) t WHERE t.value IN (SELECT value FROM json_each(?3)))",
            )
            .map_err(db)?;
        let rows = st.query_map(params![org_uid, datasource_uid, tables], |r| r.get::<_, String>(0)).map_err(db)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)
    }

    /// Statements queued or running, by priority: what idle work reads
    /// to stay out of the way. `(priority, queued, running)`; and for
    /// `datasource`, when one is named, only its own.
    pub fn load(&self, scope: Option<(&str, &str, &str)>) -> Result<Vec<(u8, usize, usize)>> {
        let conn = self.read();
        let (org, project, datasource) = match scope {
            Some((o, p, d)) => (Some(o), Some(p), Some(d)),
            None => (None, None, None),
        };
        let mut st = conn
            .prepare_cached(
                "SELECT priority, sum(status = 'queued'), sum(status = 'running') FROM jobs \
                 WHERE status IN ('queued', 'running') AND type <> 'prep' \
                 AND (?1 IS NULL OR (org_uid = ?1 AND project_uid = ?2 AND datasource_uid = ?3)) GROUP BY priority",
            )
            .map_err(db)?;
        let rows = st
            .query_map(params![org, project, datasource], |r| {
                Ok((r.get::<_, i64>(0)? as u8, r.get::<_, i64>(1)? as usize, r.get::<_, i64>(2)? as usize))
            })
            .map_err(db)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)
    }

    /// The longest a job of `priority` or more urgent that started
    /// since `since` waited in the queue, in milliseconds; and that of
    /// one still waiting.
    pub fn longest_wait(&self, priority: u8, since: i64) -> Result<i64> {
        let now = now_ms();
        let conn = self.read();
        let started: Option<i64> = conn
            .query_row(
                "SELECT max(started_at - queued_at) FROM jobs WHERE type <> 'prep' AND priority <= ?1 AND started_at >= ?2",
                params![priority, since],
                |r| r.get(0),
            )
            .map_err(db)?;
        let waiting: Option<i64> = conn
            .query_row(
                "SELECT max(?2 - queued_at) FROM jobs WHERE type <> 'prep' AND priority <= ?1 AND status = 'queued'",
                params![priority, now],
                |r| r.get(0),
            )
            .map_err(db)?;
        Ok(started.unwrap_or(0).max(waiting.unwrap_or(0)))
    }

    /// When a job must be over, to the millisecond.
    pub fn deadline(&self, id: &str) -> Result<Option<i64>> {
        let at: Option<Option<i64>> =
            self.read().query_row("SELECT deadline_at FROM jobs WHERE id = ?1", [id], |r| r.get(0)).optional().map_err(db)?;
        Ok(at.flatten())
    }

    /// How long a statement's result answers, as its request asked.
    pub fn ttl(&self, id: &str) -> Result<Option<zsql_datasource::CacheTtl>> {
        let secs: Option<Option<i64>> =
            self.read().query_row("SELECT ttl FROM results WHERE job_id = ?1", [id], |r| r.get(0)).optional().map_err(db)?;
        Ok(secs.flatten().map(|s| {
            if s < 0 {
                zsql_datasource::CacheTtl::Never
            } else {
                zsql_datasource::CacheTtl::For(Duration::from_secs(s as u64))
            }
        }))
    }

    /// The sealed credential a job's request sent, opened.
    pub fn secret(&self, id: &str) -> Result<Option<std::result::Result<Vec<u8>, String>>> {
        let sealed: Option<Vec<u8>> =
            self.read().query_row("SELECT sealed FROM job_secrets WHERE job_id = ?1", [id], |r| r.get(0)).optional().map_err(db)?;
        Ok(sealed.map(|s| {
            self.key
                .open(id, &s)
                .ok_or_else(|| "its request's credential could not be read: the secret key is not the one it was sealed with".into())
        }))
    }

    /// Takes the next queued job of one of `types` this server can run:
    /// in order of priority, then of arrival, past none whose deadline
    /// is up, and only while its datasource is under its cap of running
    /// statements and no other prep run of its dataset is running.
    /// It is `running` under one more attempt when this returns its id.
    /// With `any` false, only a job this host took the request for: a
    /// server that cannot open another's jobs leaves them be.
    pub fn claim(&self, types: &[&str], hostname: &str, any: bool) -> Result<Option<(String, u32)>> {
        self.claim_where(types, hostname, any, None)
    }

    /// [`claim`](Self::claim), of one job only: its attempt, when it
    /// could be taken now.
    pub fn claim_id(&self, id: &str, hostname: &str) -> Result<Option<u32>> {
        Ok(self.claim_where(&STATEMENTS.iter().copied().chain(["prep"]).collect::<Vec<_>>(), hostname, true, Some(id))?.map(|(_, a)| a))
    }

    fn claim_where(&self, types: &[&str], hostname: &str, any: bool, only: Option<&str>) -> Result<Option<(String, u32)>> {
        let now = now_ms();
        let types = types.iter().map(|t| format!("'{}'", t.replace('\'', ""))).collect::<Vec<_>>().join(", ");
        self.write(|tx| {
            let found = tx
                .query_row(
                    &format!(
                        "SELECT j.id, j.attempts FROM jobs j WHERE j.status = 'queued' AND j.type IN ({types}) \
                         AND (j.deadline_at IS NULL OR j.deadline_at > ?1) AND (?2 OR j.hostname = ?3) AND (?4 IS NULL OR j.id = ?4) \
                         AND (j.type = 'prep' OR j.cap IS NULL OR (SELECT count(*) FROM jobs o WHERE o.status = 'running' \
                              AND o.type <> 'prep' AND o.org_uid = j.org_uid AND o.project_uid = j.project_uid \
                              AND o.datasource_uid = j.datasource_uid) < j.cap) \
                         AND (j.type <> 'prep' OR NOT EXISTS (SELECT 1 FROM jobs o WHERE o.status = 'running' AND o.type = 'prep' \
                              AND o.org_uid = j.org_uid AND o.project_uid = j.project_uid AND o.dataset = j.dataset)) \
                         ORDER BY j.priority, j.seq LIMIT 1"
                    ),
                    params![now, any, hostname, only],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u32)),
                )
                .optional()
                .map_err(db)?;
            let Some((id, attempts)) = found else { return Ok(None) };
            tx.execute(
                "UPDATE jobs SET status = 'running', attempts = attempts + 1, started_at = ?2, updated_at = ?2, hostname = ?3 \
                 WHERE id = ?1 AND status = 'queued'",
                params![id, now, hostname],
            )
            .map_err(db)?;
            Ok(Some((id, attempts + 1)))
        })
        .inspect(|claimed| {
            if let Some((id, _)) = claimed {
                self.signal(id);
            }
        })
    }

    /// Ends every queued job whose deadline has passed, as
    /// `failed/timeout`. Their ids.
    pub fn expire(&self) -> Result<Vec<String>> {
        let now = now_ms();
        self.write(|tx| {
            let ids = {
                let mut st = tx.prepare("SELECT id FROM jobs WHERE status = 'queued' AND deadline_at IS NOT NULL AND deadline_at <= ?1").map_err(db)?;
                let rows = st.query_map([now], |r| r.get::<_, String>(0)).map_err(db)?;
                rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)?
            };
            for id in &ids {
                tx.execute(
                    "UPDATE jobs SET status = 'failed', reason = ?2, error = ?3, finished_at = ?4, updated_at = ?4 WHERE id = ?1 AND status = 'queued'",
                    params![
                        id,
                        reason::TIMEOUT,
                        "its deadline passed while it waited in the queue: the timeout counts time queued as well as time running",
                        now
                    ],
                )
                .map_err(db)?;
                tx.execute("DELETE FROM job_secrets WHERE job_id = ?1", [id]).map_err(db)?;
            }
            Ok(ids)
        })
        .inspect(|ids| ids.iter().for_each(|id| self.signal(id)))
    }

    /// A worker's last word on a statement's job: counts only while the
    /// job is `running` under `attempt`. Whether it did.
    pub fn finish(&self, record: &Record, attempt: u32) -> Result<bool> {
        self.finish_with(record, attempt, None)
    }

    /// [`finish`](Self::finish), with the bytes its result takes on disk.
    pub fn finish_with(&self, record: &Record, attempt: u32, result_bytes: Option<u64>) -> Result<bool> {
        let ended = record.finished_at.as_deref().and_then(heard).unwrap_or_else(now_ms);
        self.write(|tx| {
            let n = tx
                .execute(
                    "UPDATE jobs SET status = ?3, reason = ?4, error = ?5, finished_at = ?6, updated_at = ?6, \
                     cancelled_at = COALESCE(cancelled_at, ?7) WHERE id = ?1 AND status = 'running' AND attempts = ?2",
                    params![
                        record.id,
                        attempt,
                        record.status.as_str(),
                        record.reason,
                        record.error,
                        ended,
                        record.cancelled_at.as_deref().and_then(heard),
                    ],
                )
                .map_err(db)?;
            if n == 0 {
                return Ok(false);
            }
            let expires = record.expires_at.as_deref().map(|e| if e == NEVER_EXPIRES { never_ms() } else { heard(e).unwrap_or(ended) });
            tx.execute(
                "UPDATE results SET row_count = ?2, expires_at = ?3, object_store_path = ?4, result_bytes = ?5 WHERE job_id = ?1",
                params![record.id, record.row_count.map(|n| n as i64), expires, record.object_store_path, result_bytes.map(|n| n as i64)],
            )
            .map_err(db)?;
            tx.execute("DELETE FROM job_secrets WHERE job_id = ?1", [&record.id]).map_err(db)?;
            // What a sample job made is a sample from the moment it is
            // there: nobody who waited on it finds it unmarked.
            if record.kind == Kind::Sample && record.status == Status::Succeeded {
                Jobs::mark_sample_in(tx, &record.id)?;
            }
            Ok(true)
        })
        .inspect(|_| self.signal(&record.id))
    }

    /// Puts a running job back in the queue, from the worker that holds
    /// it under `attempt`: what a stopping server does with a run that
    /// may run once more. Whether it did.
    pub fn requeue(&self, id: &str, attempt: u32) -> Result<bool> {
        let now = now_ms();
        let n = self
            .lock()
            .execute(
                "UPDATE jobs SET status = 'queued', started_at = NULL, updated_at = ?3 WHERE id = ?1 AND status = 'running' \
                 AND attempts = ?2 AND cancelled_at IS NULL",
                params![id, attempt, now],
            )
            .map_err(db)?;
        self.signal(id);
        Ok(n == 1)
    }

    /// Asks a job to stop. A queued one is cancelled now; a running one
    /// is marked, and ends `cancelled` when its worker sees the mark. A
    /// prep run's pulls are asked too. The job's status before, or
    /// `None` when there is no such job.
    pub fn cancel(&self, id: &str) -> Result<Option<Status>> {
        Ok(self.cancel_with(id)?.map(|(status, _)| status))
    }

    /// [`cancel`](Self::cancel), and the ids of the pulls it asked too.
    pub fn cancel_with(&self, id: &str) -> Result<Option<(Status, Vec<String>)>> {
        let now = now_ms();
        let out = self.write(|tx| {
            let status: Option<String> =
                tx.query_row("SELECT status FROM jobs WHERE id = ?1", [id], |r| r.get(0)).optional().map_err(db)?;
            let Some(status) = status.as_deref().and_then(status_of) else { return Ok(None) };
            Jobs::cancel_in(tx, id, now)?;
            let children = {
                let mut st = tx.prepare("SELECT id FROM jobs WHERE parent_id = ?1 AND status IN ('queued', 'running')").map_err(db)?;
                let rows = st.query_map([id], |r| r.get::<_, String>(0)).map_err(db)?;
                rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)?
            };
            for child in &children {
                Jobs::cancel_in(tx, child, now)?;
            }
            Ok(Some((status, children)))
        })?;
        if let Some((_, children)) = &out {
            self.signal(id);
            children.iter().for_each(|c| self.signal(c));
        }
        Ok(out)
    }

    /// The jobs of `types` running now, with the attempt each runs under
    /// and when it started: what a reaper compares with what it holds.
    pub fn running(&self, types: &[&str], hostname: &str) -> Result<Vec<(String, u32, i64)>> {
        let types = types.iter().map(|t| format!("'{}'", t.replace('\'', ""))).collect::<Vec<_>>().join(", ");
        let conn = self.read();
        let mut st = conn
            .prepare(&format!(
                "SELECT id, attempts, coalesce(started_at, queued_at) FROM jobs WHERE status = 'running' AND type IN ({types}) AND hostname = ?1"
            ))
            .map_err(db)?;
        let rows =
            st.query_map([hostname], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u32, r.get::<_, i64>(2)?))).map_err(db)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)
    }

    fn cancel_in(tx: &rusqlite::Transaction<'_>, id: &str, now: i64) -> Result<()> {
        tx.execute(
            "UPDATE jobs SET status = 'cancelled', reason = ?2, cancelled_at = ?3, finished_at = ?3, updated_at = ?3 \
             WHERE id = ?1 AND status = 'queued'",
            params![id, reason::CANCELLED, now],
        )
        .map_err(db)?;
        tx.execute(
            "UPDATE jobs SET cancelled_at = ?2, updated_at = ?2 WHERE id = ?1 AND status = 'running' AND cancelled_at IS NULL",
            params![id, now],
        )
        .map_err(db)?;
        tx.execute("DELETE FROM job_secrets WHERE job_id = ?1 AND (SELECT status FROM jobs WHERE id = ?1) = 'cancelled'", [id])
            .map_err(db)?;
        Ok(())
    }

    /// Whether a job has been asked to stop.
    pub fn cancel_asked(&self, id: &str) -> Result<bool> {
        let at: Option<Option<i64>> =
            self.read().query_row("SELECT cancelled_at FROM jobs WHERE id = ?1", [id], |r| r.get(0)).optional().map_err(db)?;
        Ok(at.flatten().is_some())
    }

    /// What a start does with the statements the last process left
    /// running: a semantic one still inside its deadline and its
    /// attempts is queued again, to run once more; any other ends as
    /// `failed/node_lost`. Requeued and ended, by count.
    pub fn recover_statements(&self, why: &str) -> Result<(usize, usize)> {
        let now = now_ms();
        self.write(|tx| {
            let requeued = tx
                .execute(
                    "UPDATE jobs SET status = 'queued', started_at = NULL, cancelled_at = NULL, updated_at = ?1 \
                     WHERE status = 'running' AND type IN ('semantic', 'sample') AND attempts < ?2 AND cancelled_at IS NULL \
                     AND (deadline_at IS NULL OR deadline_at > ?1)",
                    params![now, MAX_ATTEMPTS],
                )
                .map_err(db)?;
            let ended = tx
                .execute(
                    "UPDATE jobs SET status = CASE WHEN cancelled_at IS NULL THEN 'failed' ELSE 'cancelled' END, \
                     reason = CASE WHEN cancelled_at IS NULL THEN ?2 ELSE ?3 END, error = CASE WHEN cancelled_at IS NULL THEN ?4 END, \
                     finished_at = ?1, updated_at = ?1 WHERE status = 'running' AND type IN ('semantic', 'sql', 'sample')",
                    params![now, reason::NODE_LOST, reason::CANCELLED, why],
                )
                .map_err(db)?;
            tx.execute(
                "DELETE FROM job_secrets WHERE job_id IN (SELECT id FROM jobs WHERE status IN ('succeeded', 'failed', 'cancelled'))",
                [],
            )
            .map_err(db)?;
            Ok((requeued, ended))
        })
    }

    /// Whether anything of `types` is waiting.
    pub fn queued(&self, types: &[&str]) -> Result<usize> {
        let types = types.iter().map(|t| format!("'{}'", t.replace('\'', ""))).collect::<Vec<_>>().join(", ");
        let n: i64 = self
            .lock()
            .query_row(&format!("SELECT count(*) FROM jobs WHERE status = 'queued' AND type IN ({types})"), [], |r| r.get(0))
            .map_err(db)?;
        Ok(n as usize)
    }

    /// Marks dirty every result of `datasource_uid` in `org_uid` that
    /// read any of `tables`, in one project or every one, running ones
    /// included. How many.
    pub fn mark_dirty(&self, org_uid: &str, project_uid: Option<&str>, datasource_uid: &str, tables: &[String]) -> Result<usize> {
        let tables = serde_json::to_string(tables)?;
        self.write(|tx| {
            let n = tx
                .execute(
                    "UPDATE results SET dirty = 1 WHERE dirty = 0 AND job_id IN (SELECT j.id FROM jobs j WHERE j.org_uid = ?1 \
                     AND j.datasource_uid = ?2 AND (?3 IS NULL OR j.project_uid = ?3)) \
                     AND EXISTS (SELECT 1 FROM json_each(results.tables) t WHERE t.value IN (SELECT value FROM json_each(?4)))",
                    params![org_uid, datasource_uid, project_uid, tables],
                )
                .map_err(db)?;
            Ok(n)
        })
    }

    /// What a result made again does to the ones it replaced under its
    /// cache key: one that never expired ends now, any other expires no
    /// later than the new one. How many changed.
    pub fn supersede(&self, newer: &Record) -> Result<usize> {
        let (Some(key), Some(until)) = (newer.cache_key.as_deref(), newer.expires_at.as_deref()) else { return Ok(0) };
        let until = if until == NEVER_EXPIRES { never_ms() } else { heard(until).unwrap_or_else(now_ms) };
        let (now, never) = (now_ms(), never_ms());
        self.write(|tx| {
            let mine = "job_id <> ?2 AND cache_key = ?1 AND job_id IN (SELECT id FROM jobs WHERE status = 'succeeded')";
            let ended = tx
                .execute(
                    &format!("UPDATE results SET dirty = 1, expires_at = ?3 WHERE {mine} AND expires_at >= ?4"),
                    params![key, newer.id, now, never],
                )
                .map_err(db)?;
            let capped = tx
                .execute(&format!("UPDATE results SET expires_at = ?3 WHERE {mine} AND expires_at > ?3"), params![key, newer.id, until])
                .map_err(db)?;
            // The mark of a sample goes to whatever replaced it, whoever
            // made that: the key has one sample, and it is the newest.
            let marked =
                tx.execute(&format!("UPDATE results SET sample = 0 WHERE {mine} AND sample = 1"), params![key, newer.id]).map_err(db)?;
            if marked > 0 || newer.kind == Kind::Sample {
                Jobs::mark_sample_in(tx, &newer.id)?;
            }
            Ok(ended + capped)
        })
    }

    /// Results that no longer answer and are still in the object store.
    pub fn stale_objects(&self, limit: usize) -> Result<Vec<Record>> {
        let conn = self.read();
        let mut st = conn
            .prepare(&format!(
                "SELECT {RECORD_COLUMNS} FROM jobs j JOIN results r ON r.job_id = j.id WHERE j.status = 'succeeded' \
                 AND r.object_store_path IS NOT NULL AND r.sample = 0 AND (r.dirty = 1 OR r.expires_at IS NULL OR r.expires_at <= ?1) LIMIT ?2"
            ))
            .map_err(db)?;
        let rows = st.query_map(params![now_ms(), limit as i64], record_of).map_err(db)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)
    }

    /// Forgets where a result was in the object store, once it is gone.
    pub fn forget_object(&self, id: &str) -> Result<()> {
        self.lock().execute("UPDATE results SET object_store_path = NULL WHERE job_id = ?1", [id]).map_err(db)?;
        Ok(())
    }

    /// Whether a stored result still answers: its job has not ended, or
    /// it succeeded and is neither dirty nor expired, or it is kept as
    /// a sample. What the sweep asks of each result on the disk.
    pub fn answers(&self, id: &str) -> Result<bool> {
        let now = now_ms();
        let found: Option<(String, i64, Option<i64>, i64)> = self
            .lock()
            .query_row(
                "SELECT j.status, r.dirty, r.expires_at, r.sample FROM jobs j JOIN results r ON r.job_id = j.id WHERE j.id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(db)?;
        Ok(match found {
            None => false,
            Some((status, dirty, expires, sample)) => {
                matches!(status.as_str(), "queued" | "running")
                    || (status == "succeeded" && (sample != 0 || (dirty == 0 && expires.is_some_and(|e| e > now))))
            }
        })
    }

    /// Forgets jobs that ended more than `keep` ago and whose result, if
    /// they had one, no longer answers. How many.
    pub fn prune(&self, keep: Duration) -> Result<usize> {
        let now = now_ms();
        let before = now - keep.as_millis() as i64;
        self.write(|tx| {
            tx.execute(
                "DELETE FROM jobs WHERE status IN ('succeeded', 'failed', 'cancelled') AND finished_at < ?1 \
                 AND NOT EXISTS (SELECT 1 FROM results r WHERE r.job_id = jobs.id AND jobs.status = 'succeeded' \
                     AND (r.sample = 1 OR (r.dirty = 0 AND r.expires_at > ?2))) \
                 AND NOT EXISTS (SELECT 1 FROM jobs c WHERE c.parent_id = jobs.id AND c.status IN ('queued', 'running'))",
                params![before, now],
            )
            .map_err(db)
            .and_then(|n| {
                // A group answers only while every job it names is kept.
                tx.execute(
                    "DELETE FROM job_groups WHERE EXISTS (SELECT 1 FROM json_each(job_groups.parts) p \
                     WHERE NOT EXISTS (SELECT 1 FROM jobs j WHERE j.id = json_extract(p.value, '$.id')))",
                    [],
                )
                .map_err(db)?;
                Ok(n)
            })
        })
    }

    // --- groups -------------------------------------------------------

    /// Records a group: the jobs that answer one request with totals, in
    /// order, the detail first, and what each part is (`parts`, JSON, an
    /// array of objects with an `id`). Written once and never changed; a
    /// group with this id already there is left as it is.
    pub fn put_group(&self, group: &Group) -> Result<()> {
        self.lock()
            .execute(
                "INSERT OR IGNORE INTO job_groups (id, org_uid, project_uid, branch, parts, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![group.id, group.org_uid, group.project_uid, group.branch, group.parts, now_ms()],
            )
            .map_err(db)?;
        Ok(())
    }

    /// A group, while every job it names is still kept.
    pub fn group(&self, id: &str) -> Result<Option<Group>> {
        self.read()
            .query_row(
                "SELECT g.id, g.org_uid, g.project_uid, g.branch, g.parts FROM job_groups g WHERE g.id = ?1 \
                 AND NOT EXISTS (SELECT 1 FROM json_each(g.parts) p WHERE NOT EXISTS (SELECT 1 FROM jobs j WHERE j.id = json_extract(p.value, '$.id')))",
                [id],
                |r| Ok(Group { id: r.get(0)?, org_uid: r.get(1)?, project_uid: r.get(2)?, branch: r.get(3)?, parts: r.get(4)? }),
            )
            .optional()
            .map_err(db)
    }

    // --- data prep runs ---------------------------------------------

    const PREP_COLUMNS: &'static str =
        "j.id, p.run_id, j.status, j.reason, j.error, j.attempts, j.queued_at, j.started_at, j.finished_at, \
         j.deadline_at, j.cancelled_at, j.dataset, p.request, p.request_hash, p.inputs_hash, p.record, j.org_uid, j.project_uid";

    fn prep_of(row: &rusqlite::Row<'_>) -> rusqlite::Result<PrepRow> {
        let status: String = row.get(2)?;
        Ok(PrepRow {
            job_id: row.get(0)?,
            org_uid: row.get(16)?,
            project_uid: row.get(17)?,
            run_id: row.get(1)?,
            status: status_of(&status).unwrap_or(Status::Failed),
            reason: row.get(3)?,
            error: row.get(4)?,
            attempts: row.get::<_, i64>(5)? as u32,
            queued_at: row.get(6)?,
            started_at: row.get(7)?,
            finished_at: row.get(8)?,
            deadline_at: row.get(9)?,
            cancelled_at: row.get(10)?,
            dataset: row.get::<_, Option<String>>(11)?.unwrap_or_default(),
            request: row.get(12)?,
            request_hash: row.get(13)?,
            inputs_hash: row.get(14)?,
            record: row.get(15)?,
        })
    }

    /// A prep run by the id its application gave it, in a project.
    pub fn prep_by_run(&self, org_uid: &str, project_uid: &str, run_id: &str) -> Result<Option<PrepRow>> {
        self.read()
            .query_row(
                &format!(
                    "SELECT {} FROM jobs j JOIN prep_runs p ON p.job_id = j.id WHERE j.org_uid = ?1 AND j.project_uid = ?2 AND p.run_id = ?3 \
                     ORDER BY j.seq DESC LIMIT 1",
                    Jobs::PREP_COLUMNS
                ),
                params![org_uid, project_uid, run_id],
                Jobs::prep_of,
            )
            .optional()
            .map_err(db)
    }

    /// A prep run by its job's id.
    pub fn prep(&self, job_id: &str) -> Result<Option<PrepRow>> {
        self.read()
            .query_row(
                &format!("SELECT {} FROM jobs j JOIN prep_runs p ON p.job_id = j.id WHERE j.id = ?1", Jobs::PREP_COLUMNS),
                [job_id],
                Jobs::prep_of,
            )
            .optional()
            .map_err(db)
    }

    /// Records a prep run as queued, unless its run id is already taken
    /// in the project: then that run, whatever it came to.
    pub fn insert_prep(&self, new: &NewPrep<'_>) -> Result<std::result::Result<(), PrepRow>> {
        let now = now_ms();
        self.write(|tx| {
            let taken = tx
                .query_row(
                    &format!(
                        "SELECT {} FROM jobs j JOIN prep_runs p ON p.job_id = j.id WHERE j.org_uid = ?1 AND j.project_uid = ?2 AND p.run_id = ?3 \
                         ORDER BY j.seq DESC LIMIT 1",
                        Jobs::PREP_COLUMNS
                    ),
                    params![new.org_uid, new.project_uid, new.run_id],
                    Jobs::prep_of,
                )
                .optional()
                .map_err(db)?;
            if let Some(taken) = taken {
                return Ok(Err(taken));
            }
            tx.execute(
                "INSERT INTO jobs (id, type, status, attempts, priority, org_uid, project_uid, branch, dataset, hostname, queued_at, \
                 deadline_at, updated_at) VALUES (?1, 'prep', 'queued', 0, 0, ?2, ?3, '', ?4, ?5, ?6, ?7, ?6)",
                params![new.id, new.org_uid, new.project_uid, new.dataset, new.hostname, now, new.deadline_ms],
            )
            .map_err(db)?;
            tx.execute(
                "INSERT INTO prep_runs (job_id, run_id, request, request_hash, record) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![new.id, new.run_id, new.request, new.request_hash, new.record],
            )
            .map_err(db)?;
            if let Some(sealed) = &new.sealed {
                tx.execute("INSERT INTO job_secrets (job_id, sealed) VALUES (?1, ?2)", params![new.id, sealed]).map_err(db)?;
            }
            Ok(Ok(()))
        })
    }

    /// Keeps a prep run's record as it now stands.
    pub fn set_prep_record(&self, job_id: &str, record: &str) -> Result<()> {
        self.lock().execute("UPDATE prep_runs SET record = ?2 WHERE job_id = ?1", params![job_id, record]).map_err(db)?;
        Ok(())
    }

    /// Says what a prep run's inputs resolved to, for a resume to compare.
    pub fn set_inputs_hash(&self, job_id: &str, hash: &str) -> Result<()> {
        self.lock().execute("UPDATE prep_runs SET inputs_hash = ?2 WHERE job_id = ?1", params![job_id, hash]).map_err(db)?;
        Ok(())
    }

    /// A step a prep run has done, with what a resume needs of it.
    pub fn step_done(&self, job_id: &str, step: &str, detail: &str) -> Result<()> {
        self.lock()
            .execute(
                "INSERT INTO prep_steps (job_id, step, finished_at, detail) VALUES (?1, ?2, ?3, ?4) \
                 ON CONFLICT (job_id, step) DO UPDATE SET finished_at = excluded.finished_at, detail = excluded.detail",
                params![job_id, step, now_ms(), detail],
            )
            .map_err(db)?;
        Ok(())
    }

    /// The steps a prep run has done, in the order it did them.
    pub fn steps(&self, job_id: &str) -> Result<Vec<(String, String)>> {
        let conn = self.read();
        let mut st =
            conn.prepare("SELECT step, coalesce(detail, '') FROM prep_steps WHERE job_id = ?1 ORDER BY finished_at, rowid").map_err(db)?;
        let rows = st.query_map([job_id], |r| Ok((r.get(0)?, r.get(1)?))).map_err(db)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)
    }

    /// Forgets every step a prep run did: it starts over.
    pub fn clear_steps(&self, job_id: &str) -> Result<()> {
        self.lock().execute("DELETE FROM prep_steps WHERE job_id = ?1", [job_id]).map_err(db)?;
        Ok(())
    }

    /// A worker's last word on a job of any kind, as [`finish`](Self::finish)
    /// keeps it for a statement: counts only under `attempt`.
    pub fn end(&self, id: &str, attempt: u32, status: Status, reason: Option<&str>, error: Option<&str>) -> Result<bool> {
        let now = now_ms();
        self.write(|tx| {
            let n = tx
                .execute(
                    "UPDATE jobs SET status = ?3, reason = ?4, error = ?5, finished_at = ?6, updated_at = ?6, \
                     cancelled_at = CASE WHEN ?3 = 'cancelled' THEN COALESCE(cancelled_at, ?6) ELSE cancelled_at END \
                     WHERE id = ?1 AND status = 'running' AND attempts = ?2",
                    params![id, attempt, status.as_str(), reason, error, now],
                )
                .map_err(db)?;
            if n == 1 {
                tx.execute("DELETE FROM job_secrets WHERE job_id = ?1", [id]).map_err(db)?;
            }
            Ok(n == 1)
        })
        .inspect(|_| self.signal(id))
    }

    /// A failed or cancelled prep run sent again under its run id: queued
    /// once more with a deadline of its own and its attempts counted
    /// afresh, to resume from the steps it had done. Whether it was.
    pub fn resend(&self, id: &str, deadline_ms: i64, sealed: Option<Vec<u8>>) -> Result<bool> {
        let now = now_ms();
        self.write(|tx| {
            let n = tx
                .execute(
                    "UPDATE jobs SET status = 'queued', reason = NULL, error = NULL, attempts = 0, started_at = NULL, finished_at = NULL, \
                     cancelled_at = NULL, queued_at = ?2, deadline_at = ?3, updated_at = ?2 WHERE id = ?1 AND status IN ('failed', 'cancelled')",
                    params![id, now, deadline_ms],
                )
                .map_err(db)?;
            if n == 1 {
                if let Some(sealed) = sealed {
                    tx.execute("INSERT OR REPLACE INTO job_secrets (job_id, sealed) VALUES (?1, ?2)", params![id, sealed]).map_err(db)?;
                }
            }
            Ok(n == 1)
        })
    }

    /// What a start does with the prep runs the last process left
    /// running: one inside its deadline and its attempts is queued
    /// again, to resume; any other ends as `failed/node_lost`. Their ids,
    /// requeued and ended.
    pub fn recover_prep(&self, why: &str) -> Result<(Vec<String>, Vec<String>)> {
        let now = now_ms();
        self.write(|tx| {
            let running = {
                let mut st = tx
                    .prepare("SELECT id, attempts < ?2 AND cancelled_at IS NULL AND (deadline_at IS NULL OR deadline_at > ?1) FROM jobs WHERE status = 'running' AND type = 'prep'")
                    .map_err(db)?;
                let rows = st.query_map(params![now, MAX_ATTEMPTS], |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?))).map_err(db)?;
                rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)?
            };
            let (mut requeued, mut ended) = (Vec::new(), Vec::new());
            for (id, again) in running {
                if again {
                    tx.execute("UPDATE jobs SET status = 'queued', started_at = NULL, updated_at = ?2 WHERE id = ?1", params![id, now]).map_err(db)?;
                    requeued.push(id);
                } else {
                    tx.execute(
                        "UPDATE jobs SET status = CASE WHEN cancelled_at IS NULL THEN 'failed' ELSE 'cancelled' END, \
                         reason = CASE WHEN cancelled_at IS NULL THEN ?2 ELSE ?3 END, error = CASE WHEN cancelled_at IS NULL THEN ?4 END, \
                         finished_at = ?5, updated_at = ?5 WHERE id = ?1",
                        params![id, reason::NODE_LOST, reason::CANCELLED, why, now],
                    )
                    .map_err(db)?;
                    tx.execute("DELETE FROM job_secrets WHERE job_id = ?1", [&id]).map_err(db)?;
                    ended.push(id);
                }
            }
            Ok((requeued, ended))
        })
    }

    /// The prep runs of a dataset, for when it goes.
    pub fn forget_prep(&self, org_uid: &str, project_uid: &str, dataset: &str) -> Result<usize> {
        self.write(|tx| {
            tx.execute(
                "DELETE FROM jobs WHERE type = 'prep' AND org_uid = ?1 AND project_uid = ?2 AND dataset = ?3 AND status NOT IN ('queued', 'running')",
                params![org_uid, project_uid, dataset],
            )
            .map_err(db)
        })
    }

    // --- every kind -------------------------------------------------

    /// One page of jobs in `org_uid`, newest first: those before `cursor`
    /// (a `seq`) when one is given.
    pub fn list(&self, org_uid: &str, filter: &JobFilter, cursor: Option<i64>, limit: usize) -> Result<Vec<JobRow>> {
        let now = now_ms();
        let conn = self.read();
        let mut st = conn
            .prepare_cached(&format!(
                "SELECT {ROW_COLUMNS} FROM jobs j LEFT JOIN results r ON r.job_id = j.id WHERE j.org_uid = ?1 \
                 AND (?2 IS NULL OR j.seq < ?2) AND (?3 IS NULL OR j.type = ?3) AND (?4 IS NULL OR j.status = ?4) \
                 AND (?5 IS NULL OR j.reason = ?5) AND (?6 IS NULL OR j.project_uid = ?6) AND (?7 IS NULL OR j.branch = ?7) \
                 AND (?8 IS NULL OR j.datasource_uid = ?8) AND (?9 IS NULL OR j.dataset = ?9) \
                 AND (?10 IS NULL OR j.queued_at >= ?10) AND (?11 IS NULL OR j.queued_at < ?11) \
                 AND (?13 IS NULL OR r.origin = ?13) \
                 ORDER BY j.seq DESC LIMIT ?12"
            ))
            .map_err(db)?;
        let rows = st
            .query_map(
                params![
                    org_uid,
                    cursor,
                    filter.kind,
                    filter.status,
                    filter.reason,
                    filter.project_uid,
                    filter.branch,
                    filter.datasource_uid,
                    filter.dataset,
                    filter.since,
                    filter.until,
                    limit as i64,
                    filter.origin
                ],
                |r| row_of(r, now),
            )
            .map_err(db)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)
    }

    /// One job of any kind, as a list shows it.
    pub fn row(&self, id: &str) -> Result<Option<JobRow>> {
        let now = now_ms();
        self.read()
            .query_row(&format!("SELECT {ROW_COLUMNS} FROM jobs j LEFT JOIN results r ON r.job_id = j.id WHERE j.id = ?1"), [id], |r| {
                row_of(r, now)
            })
            .optional()
            .map_err(db)
    }

    /// Counts in `org_uid` by type and status: queued and running as
    /// they stand, the rest over jobs queued since `since`; failures by
    /// reason; and the 50th and 95th percentiles of time queued and time
    /// running, in milliseconds.
    pub fn summary(&self, org_uid: &str, filter: &JobFilter) -> Result<serde_json::Value> {
        use serde_json::{json, Map, Value};
        let since = filter.since.unwrap_or(0);
        let conn = self.read();
        let scope = "j.org_uid = ?1 AND (?2 IS NULL OR j.project_uid = ?2) AND (?3 IS NULL OR j.datasource_uid = ?3)";
        let mut out = Map::new();
        for kind in ["semantic", "sql", "sample", "prep"] {
            let mut counts = Map::new();
            for status in ["queued", "running", "succeeded", "failed", "cancelled"] {
                let window = if matches!(status, "queued" | "running") { "" } else { " AND j.queued_at >= ?5" };
                let n: i64 = conn
                    .query_row(
                        &format!("SELECT count(*) FROM jobs j WHERE {scope} AND j.type = ?4 AND j.status = ?6{window}"),
                        params![org_uid, filter.project_uid, filter.datasource_uid, kind, since, status],
                        |r| r.get(0),
                    )
                    .map_err(db)?;
                counts.insert(status.into(), json!(n));
            }
            let mut by_reason = Map::new();
            {
                let mut st = conn
                    .prepare(&format!(
                        "SELECT j.reason, count(*) FROM jobs j WHERE {scope} AND j.type = ?4 AND j.status = 'failed' AND j.queued_at >= ?5 \
                         GROUP BY j.reason ORDER BY count(*) DESC"
                    ))
                    .map_err(db)?;
                let rows = st
                    .query_map(params![org_uid, filter.project_uid, filter.datasource_uid, kind, since], |r| {
                        Ok((r.get::<_, Option<String>>(0)?, r.get::<_, i64>(1)?))
                    })
                    .map_err(db)?;
                for row in rows {
                    let (why, n) = row.map_err(db)?;
                    by_reason.insert(why.unwrap_or_else(|| "unknown".into()), json!(n));
                }
            }
            counts.insert("failed_by_reason".into(), Value::Object(by_reason));
            for (name, expr) in [("queue_ms", "j.started_at - j.queued_at"), ("run_ms", "j.finished_at - j.started_at")] {
                let mut st = conn
                    .prepare(&format!(
                        "SELECT {expr} FROM jobs j WHERE {scope} AND j.type = ?4 AND j.queued_at >= ?5 AND j.started_at IS NOT NULL \
                         AND ({expr}) IS NOT NULL ORDER BY 1"
                    ))
                    .map_err(db)?;
                let values = st
                    .query_map(params![org_uid, filter.project_uid, filter.datasource_uid, kind, since], |r| r.get::<_, i64>(0))
                    .map_err(db)?
                    .collect::<rusqlite::Result<Vec<i64>>>()
                    .map_err(db)?;
                let at = |p: f64| values.get(((values.len() as f64 - 1.0) * p).round() as usize).copied();
                counts.insert(name.into(), json!({ "p50": at(0.5), "p95": at(0.95) }));
            }
            out.insert(kind.into(), Value::Object(counts));
        }
        Ok(Value::Object(out))
    }

    /// Queued and running jobs across every org, by type.
    pub fn totals(&self) -> Result<serde_json::Value> {
        let conn = self.read();
        let mut st = conn
            .prepare("SELECT type, status, count(*) FROM jobs WHERE status IN ('queued', 'running') GROUP BY type, status")
            .map_err(db)?;
        let mut out = serde_json::Map::new();
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))).map_err(db)?;
        for row in rows {
            let (kind, status, n) = row.map_err(db)?;
            out.entry(kind).or_insert_with(|| serde_json::json!({ "queued": 0, "running": 0 }))[status] = serde_json::json!(n);
        }
        Ok(serde_json::Value::Object(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> (PathBuf, Jobs) {
        let dir = std::env::temp_dir().join(format!("zsql-jobs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let jobs = Jobs::open(&dir.join("jobs.db"), SecretKey::parse(&"0f".repeat(32)).unwrap()).unwrap();
        (dir, jobs)
    }

    fn record(id: &str, kind: Kind, key: Option<&str>, deadline: Option<i64>) -> Record {
        let r = record_at(id, kind, key);
        Record { deadline_at: deadline.map(said), ..r }
    }

    fn record_at(id: &str, kind: Kind, key: Option<&str>) -> Record {
        let now = now_ms();
        Record {
            id: id.into(),
            kind,
            status: Status::Queued,
            reason: None,
            error: None,
            attempts: 0,
            parent_id: None,
            row_count: None,
            cache_key: key.map(str::to_string),
            dirty: false,
            sample: false,
            origin: None,
            tables: vec!["t".into()],
            org_uid: "default".into(),
            project_uid: "p".into(),
            branch: "main".into(),
            datasource_uid: "wh".into(),
            sql: "SELECT 1".into(),
            spec: None,
            expr: None,
            presentation: None,
            row_limit: None,
            hostname: "node-a".into(),
            object_store_path: None,
            created_at: said(now),
            queued_at: said(now),
            started_at: None,
            finished_at: None,
            updated_at: said(now),
            cancelled_at: None,
            deadline_at: None,
            expires_at: None,
        }
    }

    fn add_until(jobs: &Jobs, r: &Record, deadline: i64) {
        jobs.write(|tx| {
            Jobs::insert(
                tx,
                &NewJob {
                    record: r,
                    queued_ms: now_ms(),
                    deadline_ms: Some(deadline),
                    cap: None,
                    priority: 0,
                    dataset: None,
                    ttl: None,
                    sealed: None,
                },
            )
        })
        .unwrap();
    }

    fn add(jobs: &Jobs, r: &Record) {
        jobs.write(|tx| {
            Jobs::insert(
                tx,
                &NewJob {
                    record: r,
                    queued_ms: heard(&r.queued_at).unwrap(),
                    deadline_ms: r.deadline_at.as_deref().and_then(heard),
                    cap: None,
                    priority: 0,
                    dataset: None,
                    ttl: None,
                    sealed: None,
                },
            )
        })
        .unwrap();
    }

    fn ended(r: &Record, status: Status) -> Record {
        Record { status, finished_at: Some(said(now_ms())), expires_at: Some(said(now_ms() + 3_600_000)), row_count: Some(1), ..r.clone() }
    }

    /// The contract every move keeps: a worker's last word counts only
    /// under the attempt it holds, and only while the job is running.
    #[test]
    fn a_stale_worker_cannot_end_a_job_twice() {
        let (dir, jobs) = scratch("fence");
        let r = record("r-1", Kind::Semantic, Some("k"), None);
        add(&jobs, &r);
        assert!(matches!(
            jobs.write(|tx| Jobs::insert(
                tx,
                &NewJob { record: &r, queued_ms: 0, deadline_ms: None, cap: None, priority: 0, dataset: None, ttl: None, sealed: None }
            )),
            Err(Error::Duplicate(_))
        ));
        assert_eq!(jobs.claim(&STATEMENTS, "node-a", true).unwrap(), Some(("r-1".into(), 1)));
        assert_eq!(jobs.claim(&STATEMENTS, "node-a", true).unwrap(), None, "taken once");
        // The server restarts: the job runs once more, under attempt 2.
        assert_eq!(jobs.recover_statements("restarted").unwrap(), (1, 0));
        assert_eq!(jobs.claim(&STATEMENTS, "node-a", true).unwrap(), Some(("r-1".into(), 2)));
        assert!(!jobs.finish(&ended(&r, Status::Succeeded), 1).unwrap(), "the first attempt's word does not count");
        assert_eq!(jobs.get("r-1").unwrap().unwrap().status, Status::Running);
        assert!(jobs.finish(&ended(&r, Status::Succeeded), 2).unwrap());
        assert!(!jobs.finish(&ended(&r, Status::Failed), 2).unwrap(), "an ended job stays ended");
        assert_eq!(jobs.get("r-1").unwrap().unwrap().status, Status::Succeeded);
        // A third start finds it ended and leaves it.
        assert_eq!(jobs.recover_statements("restarted").unwrap(), (0, 0));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_cancel_asked_while_running_is_kept_by_the_worker_that_ends_it() {
        let (dir, jobs) = scratch("cancel");
        let r = record("r-1", Kind::Semantic, None, None);
        add(&jobs, &r);
        jobs.claim(&STATEMENTS, "node-a", true).unwrap();
        assert_eq!(jobs.cancel("r-1").unwrap(), Some(Status::Running));
        assert!(jobs.cancel_asked("r-1").unwrap());
        // A worker that missed it and says it failed keeps the mark.
        assert!(jobs.finish(&ended(&r, Status::Failed), 1).unwrap());
        assert!(jobs.get("r-1").unwrap().unwrap().cancelled_at.is_some());
        // A queued one is cancelled at once and never taken.
        add(&jobs, &record("r-2", Kind::Semantic, None, None));
        assert_eq!(jobs.cancel("r-2").unwrap(), Some(Status::Queued));
        let two = jobs.get("r-2").unwrap().unwrap();
        assert_eq!((two.status, two.reason.as_deref()), (Status::Cancelled, Some(reason::CANCELLED)));
        assert_eq!(jobs.claim(&STATEMENTS, "node-a", true).unwrap(), None);
        assert_eq!(jobs.cancel("r-none").unwrap(), None);
        // A run asked to stop is not queued again by a restart.
        add(&jobs, &record("r-3", Kind::Semantic, None, None));
        jobs.claim(&STATEMENTS, "node-a", true).unwrap();
        jobs.cancel("r-3").unwrap();
        assert_eq!(jobs.recover_statements("restarted").unwrap(), (0, 1));
        assert_eq!(jobs.get("r-3").unwrap().unwrap().status, Status::Cancelled);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_group_answers_while_every_job_it_names_is_kept() {
        let (dir, jobs) = scratch("group");
        add(&jobs, &record("r-d", Kind::Semantic, None, None));
        add(&jobs, &record("r-l", Kind::Semantic, None, None));
        let group = |parts: &str| Group {
            id: "g-1".into(),
            org_uid: "acme".into(),
            project_uid: "p".into(),
            branch: "main".into(),
            parts: parts.into(),
        };
        jobs.put_group(&group(r#"[{"id":"r-d"},{"id":"r-l","level":[]}]"#)).unwrap();
        // Written once: the same id again leaves the first as it was.
        jobs.put_group(&group(r#"[{"id":"r-other"}]"#)).unwrap();
        let found = jobs.group("g-1").unwrap().unwrap();
        assert_eq!((found.org_uid.as_str(), found.parts.as_str()), ("acme", r#"[{"id":"r-d"},{"id":"r-l","level":[]}]"#));
        assert!(jobs.group("g-none").unwrap().is_none());
        // One of its jobs forgotten, the group no longer answers, and the
        // prune that forgot it forgets the group too.
        jobs.claim(&STATEMENTS, "node-a", true).unwrap();
        let r = record("r-d", Kind::Semantic, None, None);
        assert!(jobs.finish(&ended(&r, Status::Failed), 1).unwrap());
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(jobs.prune(Duration::ZERO).unwrap(), 1);
        assert!(jobs.group("g-1").unwrap().is_none());
        let left: i64 = jobs.lock().query_row("SELECT count(*) FROM job_groups", [], |r| r.get(0)).unwrap();
        assert_eq!(left, 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn deadlines_and_a_restart_decide_what_runs_again() {
        let (dir, jobs) = scratch("deadline");
        add_until(&jobs, &record("r-past", Kind::Semantic, None, None), now_ms() - 1);
        assert_eq!(jobs.claim(&STATEMENTS, "node-a", true).unwrap(), None, "past its deadline, it is not taken");
        assert_eq!(jobs.expire().unwrap(), vec!["r-past".to_string()]);
        let past = jobs.get("r-past").unwrap().unwrap();
        assert_eq!((past.status, past.reason.as_deref()), (Status::Failed, Some(reason::TIMEOUT)));
        // Running at a restart: a sql run is lost; a semantic one whose
        // deadline has passed is lost too.
        add(&jobs, &record("r-sql", Kind::Sql, None, None));
        add_until(&jobs, &record("r-late", Kind::Semantic, None, None), now_ms() + 150);
        jobs.claim(&STATEMENTS, "node-a", true).unwrap();
        jobs.claim(&STATEMENTS, "node-a", true).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(jobs.recover_statements("restarted").unwrap(), (0, 2));
        for id in ["r-sql", "r-late"] {
            let r = jobs.get(id).unwrap().unwrap();
            assert_eq!((r.status, r.reason.as_deref(), r.error.as_deref()), (Status::Failed, Some(reason::NODE_LOST), Some("restarted")));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn invalidation_supersession_and_keeping() {
        let (dir, jobs) = scratch("cache");
        let a = record("r-a", Kind::Semantic, Some("k"), None);
        add(&jobs, &a);
        jobs.claim(&STATEMENTS, "node-a", true).unwrap();
        assert_eq!(jobs.in_flight("k").unwrap().map(|r| r.id), Some("r-a".into()));
        assert_eq!(jobs.mark_dirty("default", Some("p"), "wh", &["nothing".into()]).unwrap(), 0);
        assert_eq!(jobs.mark_dirty("default", Some("p"), "wh", &["t".into()]).unwrap(), 1);
        assert!(jobs.in_flight("k").unwrap().is_none(), "a dirty run is not joined");
        jobs.finish(&ended(&a, Status::Succeeded), 1).unwrap();
        assert!(jobs.cached("k").unwrap().is_none(), "nor does it answer");
        let b = record("r-b", Kind::Semantic, Some("k"), None);
        add(&jobs, &b);
        jobs.claim(&STATEMENTS, "node-a", true).unwrap();
        jobs.finish(&ended(&b, Status::Succeeded), 1).unwrap();
        assert_eq!(jobs.cached("k").unwrap().map(|r| r.id), Some("r-b".into()));
        assert!(jobs.answers("r-b").unwrap() && !jobs.answers("r-a").unwrap());
        // Kept no time at all: the dirty one goes, the answering one stays.
        assert_eq!(jobs.prune(Duration::ZERO).unwrap(), 1);
        assert!(jobs.get("r-a").unwrap().is_none() && jobs.get("r-b").unwrap().is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_list_pages_newest_first_and_a_summary_counts() {
        let (dir, jobs) = scratch("list");
        for n in 0..5 {
            add(&jobs, &record(&format!("r-{n}"), if n % 2 == 0 { Kind::Semantic } else { Kind::Sql }, None, None));
        }
        let first = jobs.list("default", &JobFilter::default(), None, 2).unwrap();
        assert_eq!(first.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["r-4", "r-3"]);
        let next = jobs.list("default", &JobFilter::default(), Some(first[1].seq), 2).unwrap();
        assert_eq!(next.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["r-2", "r-1"]);
        let sql = jobs.list("default", &JobFilter { kind: Some("sql".into()), ..JobFilter::default() }, None, 10).unwrap();
        assert_eq!(sql.len(), 2);
        assert!(sql.iter().all(|r| r.cancellable && r.queue_ms.is_some()));
        assert!(jobs.list("elsewhere", &JobFilter::default(), None, 10).unwrap().is_empty(), "an org sees its own");
        let summary = jobs.summary("default", &JobFilter::default()).unwrap();
        assert_eq!((summary["semantic"]["queued"].as_i64(), summary["sql"]["queued"].as_i64()), (Some(3), Some(2)));
        assert_eq!(jobs.totals().unwrap()["semantic"]["queued"], 3);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_file_from_a_newer_build_is_refused_and_a_key_file_is_made_once() {
        let (dir, jobs) = scratch("newer");
        jobs.lock().execute_batch("PRAGMA user_version = 99").unwrap();
        drop(jobs);
        let refused = Jobs::open(&dir.join("jobs.db"), SecretKey::parse(&"0f".repeat(32)).unwrap()).unwrap_err().to_string();
        assert!(refused.contains("newer build"), "{refused}");
        let file = dir.join("keys/secret.key");
        let made = SecretKey::in_file(&file).unwrap();
        let again = SecretKey::in_file(&file).unwrap();
        assert_eq!(again.open("j", &made.seal("j", b"x").unwrap()).as_deref(), Some(&b"x"[..]));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert!(SecretKey::parse("short").is_err());
        let _ = std::fs::remove_dir_all(dir);
    }
}
