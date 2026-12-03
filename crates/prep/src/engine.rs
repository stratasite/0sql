//! The engine: DuckDB, in memory, with no access to anything outside
//! itself.
//!
//! A session is opened for one job and dropped with it. It is opened
//! with no extension installed or loaded but the Parquet reader built
//! into it, a memory limit, a
//! thread count and a directory to spill to; external access is then
//! turned off and its configuration locked, so nothing run in it can
//! change any of that, before it is handed out. Past that it reads no
//! file and writes none: what it makes is handed back as Arrow batches.
//! A step or a formula therefore cannot reach a file, a URL or another
//! dataset, whatever it compiles to.
//!
//! The one thing read from a file is a job's inputs, and only before the
//! session is sealed: [`Engine::session_loading`] runs one statement of
//! this module's own per input, `INSERT INTO <table> SELECT * FROM
//! read_parquet(?, ...)`, the path bound as a parameter, never spliced
//! in, and read as the one file it is: no column made of a directory
//! named `key=value` on the way to it, nor of its name.
//! DuckDB's allowed paths are not used for this: a path allowed is a path
//! that can be written, and they cannot be taken back once external
//! access is off.

use crate::error::{Error, Result};
use crate::schema::{ident, ColumnType};
use arrow_array::RecordBatch;
use arrow_schema::SchemaRef;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use zsql_datasource::Batches;

/// What bounds a session.
#[derive(Clone, Debug)]
pub struct EngineLimits {
    /// DuckDB's memory limit, as it writes one: `512MB`, `2GB`.
    pub memory: String,
    pub threads: usize,
    /// Where sessions spill what does not fit in memory: each in a
    /// directory of its own under this one, removed when it closes.
    pub spill: PathBuf,
    /// How long one session may work, all its queries together: a job,
    /// whatever its steps, is stopped past this.
    pub job: Duration,
}

/// How long a job may run, by default.
pub const JOB_LIMIT: Duration = Duration::from_secs(300);

/// The most a query's answer may be when it is handed back: rows, and
/// bytes of Arrow. The engine's memory limit does not count what has
/// left it, so the answer is counted as it comes.
#[derive(Clone, Copy, Debug)]
pub struct Bound {
    pub rows: usize,
    pub bytes: u64,
}

pub struct Engine {
    limits: EngineLimits,
    bound: Bound,
    /// Set when the server stops: every session's watch interrupts what
    /// it runs, and nothing more runs in it.
    stopping: Arc<AtomicBool>,
}

/// An input a session reads from its file before it is sealed.
pub struct Preload<'a> {
    pub table: String,
    pub columns: Vec<(String, ColumnType)>,
    pub path: &'a Path,
    /// Only its first rows, for a sample.
    pub limit: Option<usize>,
}

/// Why a session's watch stopped it.
const BY_DEADLINE: u8 = 1;
const BY_STOP: u8 = 2;

/// One job's engine. The connection closes before its spill directory
/// goes: fields drop in the order they are declared.
pub struct Session {
    watch: Watch,
    conn: duckdb::Connection,
    bound: Bound,
    deadline: Instant,
    /// The tables read from their files before it was sealed, and how
    /// long each took.
    preloaded: HashMap<String, Duration>,
    /// The input that failed to load as it opened, and why.
    failed: std::sync::Mutex<Option<(String, Error)>>,
    /// Kept in a file, for a job that may be taken up again.
    file: bool,
    _spill: Spill,
}

/// A session's deadline, kept by a thread of its own: at the deadline it
/// interrupts what is running, and marks the session so nothing after
/// runs either.
struct Watch {
    /// 0 while it runs; else [`BY_DEADLINE`] or [`BY_STOP`].
    expired: Arc<std::sync::atomic::AtomicU8>,
    limit: Duration,
    done: Option<std::sync::mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.done.take();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// A session's own spill directory. DuckDB names its spill files alike
/// in every instance, and removes them all when one closes, so two
/// sessions sharing a directory would read and delete each other's.
struct Spill(PathBuf);

impl Drop for Spill {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Engine {
    pub fn new(limits: EngineLimits, bound: Bound) -> Engine {
        Engine { limits, bound, stopping: Arc::new(AtomicBool::new(false)) }
    }

    /// Stops every session, now and from now on: what runs is
    /// interrupted, and a query after fails, saying the server stops.
    pub fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
    }

    /// Where sessions spill, and where a run's kept session goes.
    pub fn spill_root(&self) -> &Path {
        &self.limits.spill
    }

    /// How long a job may run.
    pub fn job_limit(&self) -> Duration {
        self.limits.job
    }

    pub fn session(&self) -> Result<Session> {
        self.session_until(Instant::now() + self.limits.job)
    }

    /// A session that stops at `deadline`: one opened for a part of a
    /// job, which has no more time than the job.
    pub fn session_until(&self, deadline: Instant) -> Result<Session> {
        let mut s = self.open(deadline, None)?;
        s.seal()?;
        Ok(s)
    }

    /// A session with these inputs read from their files into tables of
    /// their own, then sealed as every session is. An input whose path
    /// the engine would read as a pattern is left for its job to load
    /// from batches: [`Session::preloaded`] says which were read.
    ///
    /// An input that fails to load ends the loading: the session is
    /// sealed and handed out all the same, and the failure is the job's to
    /// meet when it reaches that input ([`Session::take_failed`]), as it
    /// would have met it loading the input itself.
    pub fn session_loading(&self, deadline: Instant, inputs: &[Preload<'_>]) -> Result<Session> {
        self.loading(self.open(deadline, None)?, inputs)
    }

    /// A session kept in `file`, not in memory, so what its job made is
    /// still there if the job is taken up again: a run that resumes
    /// opens the file its last attempt left. An input already in it is
    /// not read again; every other table but `keep` is dropped, being
    /// what a step that did not finish began. Every view goes: a view is
    /// a step's own intermediate, and the step that made one is either
    /// done, its table kept, or made again. Names are bare, as the
    /// engine lists them.
    pub fn session_in_file(&self, file: &Path, deadline: Instant, inputs: &[Preload<'_>], keep: &[String]) -> Result<Session> {
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
        }
        let mut s = self.open(deadline, Some(file))?;
        let views: Vec<String> = {
            let mut st = s.conn.prepare("SELECT view_name FROM duckdb_views() WHERE NOT internal")?;
            let names = st.query_map([], |r| r.get::<_, String>(0))?.collect::<std::result::Result<Vec<_>, _>>()?;
            names
        };
        for v in &views {
            s.conn.execute_batch(&format!("DROP VIEW IF EXISTS {}", ident(v)))?;
        }
        let tables = s.tables()?;
        for t in &tables {
            if !keep.contains(t) && !inputs.iter().any(|i| crate::schema::bare(&i.table) == *t) {
                s.conn.execute_batch(&format!("DROP TABLE IF EXISTS {}", ident(t)))?;
            }
        }
        for i in inputs {
            if tables.contains(&crate::schema::bare(&i.table)) {
                s.preloaded.insert(i.table.clone(), Duration::ZERO);
            }
        }
        self.loading(s, inputs)
    }

    fn loading(&self, mut s: Session, inputs: &[Preload<'_>]) -> Result<Session> {
        for i in inputs {
            if s.preloaded.contains_key(&i.table) && s.file {
                continue;
            }
            if s.preloaded.contains_key(&i.table) {
                return Err(Error::Internal(format!("the input table {} was given twice", i.table)));
            }
            let path = match in_place(i.path) {
                Ok(Some(p)) => p,
                Ok(None) => continue,
                Err(e) => {
                    s.failed = std::sync::Mutex::new(Some((i.table.clone(), e)));
                    break;
                }
            };
            let t0 = Instant::now();
            let defs: Vec<String> = i.columns.iter().map(|(n, t)| format!("{} {}", ident(n), t.sql())).collect();
            let limit = i.limit.map(|n| format!(" LIMIT {n}")).unwrap_or_default();
            // In one transaction: a table in a kept file is there whole
            // or not at all.
            let loaded = s.ran(|| {
                s.conn.execute_batch("BEGIN")?;
                let made = (|| {
                    s.conn.execute_batch(&format!("CREATE TABLE {} ({})", ident(&i.table), defs.join(", ")))?;
                    s.conn.prepare(&format!("INSERT INTO {} SELECT * FROM read_parquet(?, hive_partitioning = false, union_by_name = false, filename = false){limit}", ident(&i.table)))?.execute([path])?;
                    Ok(())
                })();
                match made {
                    Ok(()) => s.conn.execute_batch("COMMIT"),
                    Err(e) => {
                        let _ = s.conn.execute_batch("ROLLBACK");
                        Err(e)
                    }
                }
            });
            if let Err(e) = loaded {
                s.failed = std::sync::Mutex::new(Some((i.table.clone(), e)));
                break;
            }
            s.preloaded.insert(i.table.clone(), t0.elapsed());
        }
        s.seal()?;
        Ok(s)
    }

    /// A session not yet sealed: external access is on. Never handed out
    /// as it is.
    fn open(&self, deadline: Instant, file: Option<&Path>) -> Result<Session> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = self.limits.spill.join(format!("s{}-{n}-{}", std::process::id(), crate::time::nanos()));
        std::fs::create_dir_all(&dir).map_err(|e| Error::io(&dir, e))?;
        let spill = Spill(dir);
        let config = duckdb::Config::default()
            .enable_autoload_extension(false)?
            .max_memory(&self.limits.memory)?
            .threads(self.limits.threads.max(1) as i64)?
            .with("temp_directory", spill.0.to_string_lossy())?
            .with("autoinstall_known_extensions", "false")?;
        let conn = match file {
            Some(file) => duckdb::Connection::open_with_flags(file, config)?,
            None => duckdb::Connection::open_in_memory_with_flags(config)?,
        };
        let expired = Arc::new(std::sync::atomic::AtomicU8::new(0));
        let (done, waiting) = std::sync::mpsc::channel::<()>();
        let (handle, flag, stopping) = (conn.interrupt_handle(), expired.clone(), self.stopping.clone());
        // It wakes every tenth of a second to see whether the server stops.
        let thread = std::thread::spawn(move || loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let why = match waiting.recv_timeout(left.min(Duration::from_millis(100))) {
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) if stopping.load(Ordering::SeqCst) => BY_STOP,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) if left <= Duration::from_millis(100) => BY_DEADLINE,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                _ => return,
            };
            flag.store(why, Ordering::SeqCst);
            handle.interrupt();
            return;
        });
        if self.stopping.load(Ordering::SeqCst) {
            expired.store(BY_STOP, Ordering::SeqCst);
        }
        let watch = Watch { expired, limit: self.limits.job, done: Some(done), thread: Some(thread) };
        Ok(Session {
            watch,
            conn,
            bound: self.bound,
            deadline,
            preloaded: HashMap::new(),
            failed: std::sync::Mutex::new(None),
            file: file.is_some(),
            _spill: spill,
        })
    }

    /// The engine's own version, for lineage.
    pub fn version(&self) -> Result<String> {
        let s = self.session()?;
        Ok(s.conn.query_row("SELECT version()", [], |r| r.get::<_, String>(0))?)
    }
}

/// The path the engine reads a rows file in place by, when it can: its
/// whole path with no link in it, which the engine reads as that one
/// file and not as a pattern of many.
fn in_place(path: &Path) -> Result<Option<String>> {
    let real = std::fs::canonicalize(path).map_err(|e| Error::io(path, e))?;
    let Some(text) = real.to_str() else { return Ok(None) };
    let pattern = text.contains(['*', '?', '[', ']', '{', '}', '~']) || text.contains("://");
    Ok((!pattern && real.is_absolute()).then(|| text.to_string()))
}

impl Session {
    /// Turns external access off, once the spill directory is set, which
    /// it would refuse after; then locks the configuration, so nothing
    /// run from here on can turn any of it back.
    ///
    /// The deadline's watch interrupts once: a seal it cut short is run
    /// again, and the session comes back sealed, with nothing more to run.
    fn seal(&mut self) -> Result<()> {
        const SEAL: &str = "SET enable_external_access = false; SET lock_configuration = true";
        let sealed = match self.conn.execute_batch(SEAL) {
            Err(_) if self.expired() => self.conn.execute_batch(SEAL),
            r => r,
        };
        sealed.map_err(|e| if self.expired() { self.stopped() } else { e.into() })
    }

    /// Why `table` failed to load as the session opened, once: the job
    /// meets the failure where it would have loaded the table.
    pub fn take_failed(&self, table: &str) -> Option<Error> {
        let mut failed = self.failed.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if failed.as_ref().is_some_and(|(t, _)| t == table) {
            return failed.take().map(|(_, e)| e);
        }
        None
    }

    /// Whether `table` was read from its file as the session opened, and
    /// how long that took.
    /// The tables the session holds.
    pub fn tables(&self) -> Result<Vec<String>> {
        let mut st = self.conn.prepare("SELECT table_name FROM duckdb_tables()")?;
        let names = st.query_map([], |r| r.get::<_, String>(0))?.collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(names)
    }

    pub fn preloaded(&self, table: &str) -> Option<Duration> {
        self.preloaded.get(table).copied()
    }

    /// When this session stops.
    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    fn expired(&self) -> bool {
        self.watch.expired.load(Ordering::SeqCst) != 0
    }

    fn stopped(&self) -> Error {
        match self.watch.expired.load(Ordering::SeqCst) {
            BY_STOP => Error::Stopping("the server is stopping, and this job was stopped with it; try again in a moment".into()),
            _ => Error::Unprocessable(format!("this job ran for more than {} seconds and was stopped", self.watch.limit.as_secs())),
        }
    }

    /// An engine result, as this crate's: an error after the deadline is
    /// the deadline's.
    fn ran<T>(&self, work: impl FnOnce() -> duckdb::Result<T>) -> Result<T> {
        if self.expired() {
            return Err(self.stopped());
        }
        work().map_err(|e| if self.expired() { self.stopped() } else { e.into() })
    }

    /// A table of the given columns, filled with these batches. The
    /// batches' columns are cast to the table's on the way in.
    pub fn load(&self, table: &str, columns: &[(String, ColumnType)], batches: &[RecordBatch]) -> Result<()> {
        let defs: Vec<String> = columns.iter().map(|(n, t)| format!("{} {}", ident(n), t.sql())).collect();
        self.ran(|| {
            self.conn.execute_batch(&format!("CREATE TABLE {} ({})", ident(table), defs.join(", ")))?;
            let mut appender = self.conn.appender(table)?;
            for b in batches {
                if b.num_rows() > 0 {
                    appender.append_record_batch(b.clone())?;
                }
            }
            appender.flush()
        })
    }

    pub fn execute(&self, sql: &str) -> Result<()> {
        self.ran(|| self.conn.execute_batch(sql))
    }

    /// A query's rows, as Arrow, refused past the session's [`Bound`].
    pub fn query(&self, sql: &str) -> Result<Batches> {
        self.ran(|| self.collect(sql))?.map_err(Error::Unprocessable)
    }

    /// A query's rows, counted as they come and given up past the bound.
    fn collect(&self, sql: &str) -> std::result::Result<std::result::Result<Batches, String>, duckdb::Error> {
        let mut stmt = self.conn.prepare(sql)?;
        let arrow = stmt.query_arrow([])?;
        let schema: SchemaRef = arrow.get_schema();
        let (mut rows, mut bytes, mut batches) = (0usize, 0u64, Vec::new());
        for b in arrow {
            rows += b.num_rows();
            bytes += b.get_array_memory_size() as u64;
            if rows > self.bound.rows {
                return Ok(Err(format!("it makes more than the {} rows a dataset holds", self.bound.rows)));
            }
            if bytes > self.bound.bytes {
                return Ok(Err(format!("it makes more than the {} bytes a dataset holds", self.bound.bytes)));
            }
            batches.push(b);
        }
        Ok(Ok(Batches { schema, batches }))
    }

    /// A query's rows, interrupted if it runs past `limit`. An engine
    /// error comes back as its own words, for a step to name.
    pub fn query_within(&self, sql: &str, limit: Duration) -> std::result::Result<Batches, String> {
        if self.expired() {
            return Err(self.stopped().to_string());
        }
        let handle = self.conn.interrupt_handle();
        let (done, waiting) = std::sync::mpsc::channel::<()>();
        let watch = std::thread::spawn(move || {
            if waiting.recv_timeout(limit).is_err() {
                handle.interrupt();
                return true;
            }
            false
        });
        let result = self.collect(sql);
        let _ = done.send(());
        let interrupted = watch.join().unwrap_or(false);
        match result {
            Ok(b) => b,
            Err(_) if self.expired() => Err(self.stopped().to_string()),
            Err(_) if interrupted => Err(format!("it ran for more than {} seconds and was stopped", limit.as_secs())),
            Err(e) => Err(e.to_string()),
        }
    }

    /// The one text a query answers with, given one text parameter.
    pub fn text_of(&self, sql: &str, param: &str) -> Result<String> {
        self.ran(|| self.conn.query_row(sql, [param], |r| r.get::<_, String>(0)))
    }

    /// One number a query answers with.
    pub fn count(&self, sql: &str) -> Result<u64> {
        Ok(self.ran(|| self.conn.query_row(sql, [], |r| r.get::<_, i64>(0)))?.max(0) as u64)
    }

    /// The first column of a query, as text.
    pub fn texts(&self, sql: &str) -> Result<Vec<String>> {
        self.ran(|| {
            let mut stmt = self.conn.prepare(sql)?;
            let rows = stmt.query_map([], |r| r.get::<_, Option<String>>(0))?;
            Ok(rows.filter_map(|r| r.ok().flatten()).collect())
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn engine() -> Engine {
        let spill = std::env::temp_dir().join(format!("zsql-prep-engine-{}", std::process::id()));
        Engine::new(EngineLimits { memory: "256MB".into(), threads: 1, spill, job: JOB_LIMIT }, Bound { rows: 100_000, bytes: 64 << 20 })
    }

    #[test]
    fn a_job_past_its_deadline_is_stopped_and_runs_nothing_after() {
        let e = engine();
        let s = e.session_until(Instant::now() + Duration::from_millis(300)).unwrap();
        let started = Instant::now();
        let err = s.count("SELECT count(*) FROM range(100000000000) a, range(1000) b").err().unwrap();
        assert!(err.to_string().contains("was stopped"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(s.execute("SELECT 1").err().unwrap().to_string().contains("was stopped"));
    }

    #[test]
    fn a_stop_interrupts_every_session_and_any_opened_after() {
        let e = engine();
        let s = e.session().unwrap();
        let started = Instant::now();
        std::thread::scope(|t| {
            t.spawn(|| {
                std::thread::sleep(Duration::from_millis(200));
                e.stop();
            });
            let err = s.count("SELECT count(*) FROM range(100000000000) a, range(1000) b").err().unwrap();
            assert!(matches!(err, Error::Stopping(_)), "{err}");
        });
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(matches!(e.session().unwrap().execute("SELECT 1"), Err(Error::Stopping(_))));
    }

    #[test]
    fn each_session_spills_to_its_own_directory_and_removes_it() {
        let e = engine();
        let (a, b) = (e.session().unwrap(), e.session().unwrap());
        assert_ne!(a._spill.0, b._spill.0);
        assert!(a._spill.0.is_dir());
        let gone = a._spill.0.clone();
        drop(a);
        assert!(!gone.exists());
        drop(b);
    }

    #[test]
    fn an_answer_past_the_bound_is_refused_as_it_comes() {
        let s = engine().session().unwrap();
        let e = s.query("SELECT * FROM range(200000)").err().unwrap();
        assert!(e.to_string().contains("more than the 100000 rows"), "{e}");
        let e = s.query("SELECT repeat('x', 1000000) AS s FROM range(100)").err().unwrap();
        assert!(e.to_string().contains("bytes"), "{e}");
        let e = s.query_within("SELECT * FROM range(200000)", std::time::Duration::from_secs(5)).err().unwrap();
        assert!(e.contains("more than the 100000 rows"), "{e}");
    }

    #[test]
    fn a_session_reads_no_file_and_cannot_be_reopened_to_one() {
        let s = engine().session().unwrap();
        for sql in [
            "SELECT * FROM read_csv('/etc/passwd')",
            "COPY (SELECT 1) TO '/tmp/zsql-prep-escape.csv'",
            "ATTACH '/tmp/zsql-prep-escape.duckdb'",
            "INSTALL httpfs",
            "SET enable_external_access = true",
            "SET memory_limit = '64GB'",
        ] {
            assert!(s.execute(sql).is_err(), "{sql} ran");
        }
        assert!(!std::path::Path::new("/tmp/zsql-prep-escape.csv").exists());
    }

    #[test]
    fn a_session_reads_its_inputs_in_place_and_no_file_after() {
        let dir = std::env::temp_dir().join(format!("zsql-prep-preload-{}-{}", std::process::id(), crate::time::nanos()));
        let e = engine();
        let rows = e.session().unwrap().query("SELECT range AS a, 'v' || range AS b FROM range(5000)").unwrap();
        // A directory named as a Hive partition makes no column of it.
        let (file, odd) = (dir.join("env=prod").join("rows.parquet"), dir.join("r[1].parquet"));
        crate::store::write_rows(&file, &rows).unwrap();
        crate::store::write_rows(&odd, &rows).unwrap();
        let columns = vec![("a".to_string(), ColumnType::Integer), ("b".to_string(), ColumnType::Text)];
        let input = |table: &str, path, limit| Preload { table: table.into(), columns: columns.clone(), path, limit };
        let inputs = [input("whole", &file, None), input("sample", &file, Some(10)), input("pattern", &odd, None)];
        let s = e.session_loading(Instant::now() + JOB_LIMIT, &inputs).unwrap();
        assert_eq!(s.count("SELECT count(*) FROM whole").unwrap(), 5000);
        assert_eq!(s.count("SELECT count(*) FROM sample WHERE a < 10").unwrap(), 10, "a sample is the first rows");
        assert_eq!(s.count("SELECT count(*) FROM pattern").err().map(|_| ()), Some(()), "a pattern is not read in place");
        assert!(s.preloaded("whole").is_some() && s.preloaded("pattern").is_none());
        // Sealed: the file it read is out of reach, to read or to write.
        let path = file.display();
        for sql in [
            format!("SELECT * FROM read_parquet('{path}')"),
            format!("SELECT * FROM '{path}'"),
            format!("COPY (SELECT 1) TO '{path}' (FORMAT csv, USE_TMP_FILE false)"),
            format!("ATTACH '{path}' AS x"),
            "SET enable_external_access = true".to_string(),
        ] {
            assert!(s.execute(&sql).is_err(), "{sql} ran");
        }
        assert_eq!(crate::store::read_rows(&file).unwrap().num_rows(), 5000, "the file is as it was");
        // An input that does not load is the job's to meet there, once;
        // the session comes back sealed all the same.
        let wrong = vec![("a".to_string(), ColumnType::Integer)];
        let bad = [Preload { table: "bad".into(), columns: wrong, path: &file, limit: None }, input("after", &file, None)];
        let s = e.session_loading(Instant::now() + JOB_LIMIT, &bad).unwrap();
        assert!(s.preloaded("bad").is_none() && s.preloaded("after").is_none(), "loading stops at the failure");
        assert!(s.take_failed("bad").is_some() && s.take_failed("bad").is_none());
        assert!(s.execute(&format!("SELECT * FROM read_parquet('{path}')")).is_err(), "sealed");
        let twice = [input("t", &file, None), input("t", &file, Some(1))];
        assert!(matches!(e.session_loading(Instant::now() + JOB_LIMIT, &twice), Err(Error::Internal(_))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_query_past_its_time_is_stopped() {
        let s = engine().session().unwrap();
        let started = std::time::Instant::now();
        let e = s
            .query_within("SELECT count(*) FROM range(100000000000) a, range(1000) b", std::time::Duration::from_millis(300))
            .err()
            .unwrap();
        assert!(e.contains("was stopped"), "{e}");
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        assert_eq!(s.query_within("SELECT 1 AS one", std::time::Duration::from_secs(5)).unwrap().num_rows(), 1);
    }

    #[test]
    fn rows_go_in_and_come_out_as_arrow() {
        let s = engine().session().unwrap();
        s.execute("CREATE TABLE t AS SELECT 1::BIGINT AS a, 'x' AS b").unwrap();
        let rows = s.query("SELECT * FROM t").unwrap();
        assert_eq!(rows.num_rows(), 1);
        s.load("u", &[("a".into(), ColumnType::Integer), ("b".into(), ColumnType::Text)], &rows.batches).unwrap();
        assert_eq!(s.count("SELECT count(*) FROM u").unwrap(), 1);
        assert!(engine().version().unwrap().starts_with('v'));
    }
}
