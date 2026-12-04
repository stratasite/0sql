//! Running statements for a server: a job first, then a seat, then the
//! statement, its rows written to disk as they arrive.
//!
//! A job is recorded queued in the server's jobs file (`jobs`), and a
//! worker of this process claims it from there: the queue is the table,
//! so what was waiting when the server stopped is still waiting when it
//! starts. So many run at once, and a datasource's own cap says how many
//! of its statements may. A job's deadline counts its time queued as
//! well as its time running; a job still queued at its deadline ends
//! there, and one that is taken is given only what is left. Nothing here
//! knows HTTP or a model: what arrives is a statement, where it came
//! from, and how to open the datasource it runs on.

use crate::engine::{rfc3339, unix_now};
use crate::error::{Error, Result};
use crate::jobs::{heard, now_ms, said, Jobs, NewJob, STATEMENTS};
use crate::lines::{layout_file, rows_file, ROWS_FILE};
use crate::objects::Objects;
use crate::record::{reason, Kind, Record, Status};
use crate::store::Store;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use zsql_datasource::{CacheTtl, Sink, Source};

/// What ended a run nobody is running any more.
pub const RESTARTED: &str = "the server restarted, which killed queries in progress";

/// How much runs at once.
#[derive(Debug, Clone)]
pub struct Limits {
    /// Statements running at once, across every datasource.
    pub concurrent: usize,
    /// This node's name, kept with every run it takes.
    pub hostname: String,
    /// How often deadlines are checked and idle connections closed.
    pub beat: Duration,
    /// The share of the disk, in percent, this node's results may take.
    pub local_max_percent: u8,
    /// How often expired and dirty results are cleared away.
    pub sweep: Duration,
    /// How long a job that has ended is kept, its result permitting.
    pub retention: Duration,
    /// The share as a number of bytes, in place of a share of the disk:
    /// for a test, which cannot fill a disk to see what happens.
    #[doc(hidden)]
    pub local_max_bytes: Option<u64>,
    /// Connections kept for reuse, across every datasource: one more
    /// and the one unused longest is closed.
    pub pool_max: usize,
    /// How long a connection nothing uses is kept.
    pub pool_idle: Duration,
    /// How long a job may be recorded running on this node with nothing
    /// here running it before the beat ends it.
    pub left_after: Duration,
}

impl Limits {
    /// A hundred at once, a beat every second.
    pub fn of(hostname: &str) -> Limits {
        Limits {
            concurrent: 100,
            hostname: hostname.to_string(),
            beat: Duration::from_secs(1),
            local_max_percent: 60,
            sweep: Duration::from_secs(300),
            retention: Duration::from_secs(30 * 86_400),
            local_max_bytes: None,
            pool_max: 200,
            pool_idle: Duration::from_secs(60),
            left_after: Duration::from_secs(60),
        }
    }
}

/// Opens the datasource a run reads, on the thread that runs it, with
/// what is left of the run's deadline as its timeout: a connection
/// never crosses threads, and a credential lives no longer than the
/// closure that carries it.
pub type Opener = Box<dyn FnOnce(Duration) -> zsql_datasource::Result<Box<dyn Source>> + Send>;

/// How to open a job's datasource: the opener, what a connection it
/// opens may be kept under, and what to close first.
pub struct Opened {
    pub open: Opener,
    pub pool_key: Option<String>,
    pub close_first: Option<String>,
}

/// Makes the opener of a job this process did not take the request
/// for: one queued before a restart. Handed the job and the credential
/// its request sent, when it sent one.
pub type Resolver = Arc<dyn Fn(&Record, Option<Vec<u8>>) -> std::result::Result<Opened, String> + Send + Sync>;

/// A statement to run and where it came from.
pub struct Submit {
    pub kind: Kind,
    pub org_uid: String,
    pub project_uid: String,
    pub branch: String,
    pub datasource_uid: String,
    pub sql: String,
    pub spec: Option<serde_json::Value>,
    pub expr: Option<String>,
    /// The plan's columns and how each is shown; see [`Record`].
    pub presentation: Option<serde_json::Value>,
    pub row_limit: Option<u64>,
    pub tables: Vec<String>,
    /// What an identical question finds the result by; `None` for a run
    /// that is neither looked up nor found again.
    pub cache_key: Option<String>,
    /// How long the result answers; a stored result older than this
    /// does not answer this request either.
    pub cache_ttl: CacheTtl,
    /// Run even though a stored result would answer.
    pub fresh: bool,
    /// How long it may take, queued and running together: the
    /// datasource's `query_timeout`.
    pub timeout: Duration,
    /// Statements of its datasource that may run at once.
    pub max_concurrent: Option<u32>,
    /// 0 for a caller waiting on it, 1 for work in the background.
    pub priority: u8,
    /// The prep job it was made for.
    pub parent_id: Option<String>,
    /// The credential the request sent, kept sealed while the job
    /// lives so it can still run after a restart.
    pub secret: Option<Vec<u8>>,
    /// Connections kept under a key that starts with this are closed
    /// before this run opens its own: for an engine that cannot be
    /// open two ways at once in one process.
    pub close_first: Option<String>,
    /// What a connection this run opens may be reused under: the
    /// datasource, where it points, how far it is trusted and whose
    /// credential opened it, as a digest. `None` and it is closed
    /// when the run ends.
    pub pool_key: Option<String>,
    pub open: Opener,
    /// For a [`Kind::Sample`]: what started it, and which stored
    /// sample answers it.
    pub sample: Option<SampleAsk>,
}

/// What a sample job is asked under.
#[derive(Debug, Clone)]
pub struct SampleAsk {
    /// `request`, `read`, `refresh` or `presample`.
    pub origin: &'static str,
    /// A stored sample older than this, from when its rows were read,
    /// does not answer.
    pub expiry: zsql_semantic::SampleExpiry,
    /// Any stored sample answers, expired or invalidated as it may be:
    /// what a read asks, which serves a stale one and waits for none.
    pub stale_ok: bool,
}

/// Told of each job with a cache key as it ends, by its record, and
/// with `None` when results were invalidated by table: what holds
/// samples in memory looks again at that key, or at every key.
pub type Watcher = Arc<dyn Fn(Option<&Record>) + Send + Sync>;

/// How a request was met.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum How {
    /// A stored result answers; nothing ran.
    Hit,
    /// An identical run was already in flight; this is that run.
    Attached,
    /// A run of its own, queued.
    Started,
}

#[derive(Default)]
struct State {
    /// Workers waiting for a job.
    idle: usize,
    workers: usize,
    /// The flag of each run that is running here, for a cancel to raise.
    cancels: HashMap<String, Arc<AtomicBool>>,
    /// What stops each statement running here in its warehouse, where
    /// its transport has a way.
    cancellers: HashMap<String, Arc<zsql_datasource::Canceller>>,
    /// How to open the datasource of each job this process took the
    /// request for and has not yet run.
    openers: HashMap<String, Opened>,
    /// Idle workers woken for a job and not yet up.
    promised: usize,
    /// When each job running here must be over: what the beat holds it to.
    deadlines: HashMap<String, i64>,
    /// Set once the server is stopping: nothing more is claimed.
    stopping: bool,
}

/// The request log's writer: rows handed over on a bounded channel and
/// written a batch at a time, about once a second, by a thread of its
/// own, so a request never waits on the file. Past the bound a row is
/// dropped and counted, never waited for.
struct RequestLog {
    store: Arc<crate::requests::Requests>,
    tx: std::sync::mpsc::SyncSender<crate::requests::RequestRow>,
    dropped: AtomicU64,
}

/// How many request rows may wait to be written.
const REQUESTS_WAITING: usize = 10_000;

struct Inner {
    jobs: Arc<Jobs>,
    requests: RequestLog,
    store: Store,
    /// Where results are kept for every node, when there is such a
    /// place; without one, a result is only on this node's disk.
    objects: Option<Arc<Objects>>,
    /// Connections that are open and not in use, oldest first.
    pool: Mutex<Vec<Idle>>,
    limits: Limits,
    resolver: Mutex<Option<Resolver>>,
    watcher: Mutex<Option<Watcher>>,
    state: Mutex<State>,
    /// A job was queued, or a seat freed.
    queued: Condvar,
    /// A record changed status.
    changed: Condvar,
    /// Bytes this node's results take on its disk, as last walked and
    /// added to since: what [`Inner::make_room`] checks before a run,
    /// without walking every result each time.
    used: AtomicU64,
}

/// The runs of one server.
#[derive(Clone)]
pub struct Runs {
    inner: Arc<Inner>,
}

/// How soon a kept connection that has gone stale says so. A failure
/// that takes longer than this was the statement's, not the connection's.
const STALE_WITHIN: Duration = Duration::from_secs(2);

/// How long a worker with nothing to do stays before its thread ends.
const IDLE: Duration = Duration::from_secs(30);

/// How often a worker that found nothing it may take looks again: a
/// cap may have freed or a deadline passed with nobody saying so.
const LOOK_AGAIN: Duration = Duration::from_millis(500);

impl Runs {
    /// The object store results are kept in, when there is one.
    pub fn objects(&self) -> Option<&Arc<Objects>> {
        self.inner.objects.as_ref()
    }

    /// The jobs file the runs are kept in.
    pub fn jobs(&self) -> &Arc<Jobs> {
        &self.inner.jobs
    }

    /// Opens the runs whose results live under `dir` and whose jobs are
    /// in `jobs`. What the last process left running is queued again
    /// when it may run once more, and ended as lost when it may not;
    /// what it left queued is still queued, and runs once a resolver
    /// says how to open it ([`Runs::resolve_with`]).
    pub fn open(dir: &Path, jobs: Arc<Jobs>, objects: Option<Arc<Objects>>, limits: Limits) -> Result<Runs> {
        let store = Store::open(dir)?;
        let (requeued, ended) = jobs.recover_statements(RESTARTED)?;
        if requeued + ended > 0 {
            tracing::warn!(
                requeued = requeued as u64,
                ended = ended as u64,
                "statements in progress when the server stopped were queued again, or ended when they may not run again"
            );
        }
        let (tx, rx) = std::sync::mpsc::sync_channel::<crate::requests::RequestRow>(REQUESTS_WAITING);
        let requests = Arc::new(crate::requests::Requests::open(&jobs.path().with_file_name("requests.db"))?);
        let writer = requests.clone();
        std::thread::Builder::new()
            .name("zsql-requests".into())
            .spawn(move || {
                // Ends when the runs do: the last sender goes with them.
                while let Ok(first) = rx.recv() {
                    std::thread::sleep(Duration::from_millis(250));
                    let mut batch = vec![first];
                    batch.extend(rx.try_iter().take(REQUESTS_WAITING));
                    if let Err(e) = writer.log(&batch) {
                        tracing::warn!(rows = batch.len() as u64, "requests could not be logged: {e}");
                    }
                }
            })
            .map_err(|e| Error::Io("a thread for the request log".into(), e))?;
        let inner = Arc::new(Inner {
            jobs,
            requests: RequestLog { store: requests, tx, dropped: AtomicU64::new(0) },
            store,
            objects,
            pool: Mutex::default(),
            limits,
            resolver: Mutex::new(None),
            watcher: Mutex::new(None),
            state: Mutex::default(),
            queued: Condvar::new(),
            changed: Condvar::new(),
            used: AtomicU64::new(0),
        });
        inner.used.store(inner.on_disk().iter().map(|f| f.2).sum(), Ordering::Relaxed);
        // The beat: queued jobs past their deadline are ended, idle
        // connections closed, and now and then what no longer answers
        // is cleared away. It stops with the runs.
        let alive = Arc::downgrade(&inner);
        let beat = inner.limits.beat.max(Duration::from_millis(10));
        let mut swept = Instant::now();
        let mut reaped = Instant::now();
        let sweeping = Arc::new(AtomicBool::new(false));
        std::thread::Builder::new()
            .name("zsql-beat".into())
            .spawn(move || loop {
                std::thread::sleep(beat);
                let Some(inner) = alive.upgrade() else { return };
                inner.hold_to_deadlines();
                if reaped.elapsed() >= inner.limits.left_after / 2 {
                    reaped = Instant::now();
                    inner.reap();
                }
                match inner.jobs.expire() {
                    Ok(ended) if !ended.is_empty() => {
                        tracing::warn!(runs = ended.len() as u64, "queued runs whose deadline passed were ended");
                        {
                            let mut state = inner.lock();
                            for id in &ended {
                                state.openers.remove(id);
                            }
                        }
                        for id in &ended {
                            inner.signal(id);
                        }
                        let _held = inner.lock();
                        inner.changed.notify_all();
                    }
                    Ok(_) => {}
                    Err(e) => tracing::warn!("queued runs could not be checked against their deadlines: {e}"),
                }
                inner.close_idle();
                // Cleanup can take a while, and the beat must not wait on it.
                if swept.elapsed() >= inner.limits.sweep && !sweeping.swap(true, Ordering::SeqCst) {
                    swept = Instant::now();
                    let (sweeper, done) = (inner.clone(), sweeping.clone());
                    let spawned = std::thread::Builder::new().name("zsql-sweep".into()).spawn(move || {
                        if let Err(e) = sweeper.sweep() {
                            tracing::warn!("expired results could not all be cleared away: {e}");
                        }
                        done.store(false, Ordering::SeqCst);
                    });
                    if spawned.is_err() {
                        sweeping.store(false, Ordering::SeqCst);
                    }
                }
            })
            .map_err(|e| Error::Io("a thread for the beat".into(), e))?;
        Ok(Runs { inner })
    }

    /// Says how to open a job this process did not take the request for,
    /// and starts on whatever is waiting.
    pub fn resolve_with(&self, resolver: Resolver) -> Result<()> {
        *self.inner.resolver.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(resolver);
        let waiting = self.inner.jobs.queued(&STATEMENTS)?;
        let mut state = self.inner.lock();
        for _ in 0..waiting.min(self.inner.limits.concurrent.max(1)) {
            self.inner.spawn_worker(&mut state)?;
        }
        Ok(())
    }

    /// Takes a statement: answers from a stored result, attaches to an
    /// identical run in flight, or records a run of its own and queues
    /// it. The record is written before anything runs.
    pub fn submit(&self, submit: Submit) -> Result<(Record, How)> {
        let inner = &self.inner;
        let now = now_ms();
        let deadline = now.saturating_add(submit.timeout.as_millis().min(i64::MAX as u128) as i64);
        let record = Record {
            id: new_id(&inner.limits.hostname),
            kind: submit.kind,
            status: Status::Queued,
            reason: None,
            error: None,
            attempts: 0,
            parent_id: submit.parent_id,
            row_count: None,
            cache_key: submit.cache_key,
            dirty: false,
            sample: false,
            origin: submit.sample.as_ref().map(|s| s.origin.to_string()),
            tables: submit.tables,
            org_uid: submit.org_uid,
            project_uid: submit.project_uid,
            branch: submit.branch,
            datasource_uid: submit.datasource_uid,
            sql: submit.sql,
            spec: submit.spec,
            expr: submit.expr,
            presentation: submit.presentation,
            row_limit: submit.row_limit,
            hostname: inner.limits.hostname.clone(),
            object_store_path: None,
            created_at: said(now),
            queued_at: said(now),
            started_at: None,
            finished_at: None,
            updated_at: said(now),
            cancelled_at: None,
            deadline_at: Some(said(deadline)),
            expires_at: None,
        };
        let sealed = submit.secret.as_deref().map(|s| inner.jobs.key().seal(&record.id, s)).transpose()?;
        let cache = submit.cache_ttl;
        let fresh = submit.fresh;
        let (ask, priority) = (submit.sample, submit.priority);
        // The opener is here before the job is in the table: a worker may
        // claim it the moment it is.
        inner
            .lock()
            .openers
            .insert(record.id.clone(), Opened { open: submit.open, pool_key: submit.pool_key, close_first: submit.close_first });
        let written = inner.jobs.write(|tx| {
            // A sample is found by the key any run of its statement is,
            // and by its own rule: the newest result there is, a marked
            // one though dirty or past its `cache_ttl`, judged by the
            // expiry this request was asked under.
            if let (Some(key), Kind::Sample) = (record.cache_key.as_deref(), record.kind) {
                if !fresh {
                    let stale_ok = ask.as_ref().is_some_and(|a| a.stale_ok);
                    let expiry = ask.as_ref().map_or(zsql_semantic::SampleExpiry::DEFAULT, |a| a.expiry);
                    let good = |hit: &Record| {
                        let sampled = hit.finished_at.as_deref().and_then(crate::engine::parse_rfc3339).unwrap_or(0) as i64;
                        stale_ok || (!hit.dirty && !expiry.expired(sampled, unix_now() as i64))
                    };
                    // Only the newest is the sample: an older one that
                    // would pass is not served in its place.
                    if let Some(hit) = Jobs::samples_in(tx, key)?.into_iter().find(|hit| inner.readable(hit)).filter(good) {
                        Jobs::mark_sample_in(tx, &hit.id)?;
                        return Ok((Record { sample: true, ..hit }, How::Hit));
                    }
                }
                if let Some(live) = Jobs::in_flight_in(tx, key)?.filter(|live| live.status == Status::Queued || inner.readable_later(live))
                {
                    Jobs::hurry_in(tx, &live.id, priority)?;
                    // A run of the same statement that a sample joins
                    // is making a sample: marked now, so its result is
                    // kept as one from the moment it lands, and not
                    // cleared away at the run's `cache_ttl`.
                    if live.kind != Kind::Sample {
                        Jobs::mark_sample_in(tx, &live.id)?;
                    }
                    return Ok((live, How::Attached));
                }
            }
            if let Some(key) = record.cache_key.as_deref().filter(|_| record.kind == Kind::Semantic) {
                if !fresh {
                    // A result answers only when it is young enough for
                    // this request, and where its rows can be read.
                    let young = |hit: &Record| {
                        let finished = hit.finished_at.as_deref().and_then(crate::engine::parse_rfc3339).unwrap_or(0);
                        cache.answers(Duration::from_secs(unix_now().saturating_sub(finished)))
                    };
                    if let Some(hit) = Jobs::cached_in(tx, key)?.into_iter().find(|hit| young(hit) && inner.readable(hit)) {
                        return Ok((hit, How::Hit));
                    }
                }
                // A fresh request too: that run is reading the warehouse now.
                if let Some(live) = Jobs::in_flight_in(tx, key)?.filter(|live| live.status == Status::Queued || inner.readable_later(live))
                {
                    // Someone waits on it now: it goes no later than
                    // their own run would have.
                    Jobs::hurry_in(tx, &live.id, priority)?;
                    return Ok((live, How::Attached));
                }
            }
            Jobs::insert(
                tx,
                &NewJob {
                    record: &record,
                    queued_ms: now,
                    deadline_ms: Some(deadline),
                    cap: submit.max_concurrent,
                    priority,
                    dataset: None,
                    ttl: Some(cache),
                    sealed,
                },
            )?;
            Ok((record.clone(), How::Started))
        });
        let mut state = inner.lock();
        let (found, how) = match written {
            Ok((found, How::Started)) => (found, How::Started),
            other => {
                state.openers.remove(&record.id);
                return other;
            }
        };
        // A worker for this job unless an idle one is free to take it:
        // an idle worker already promised to an earlier job is not, so a
        // burst gets a seat each rather than one between them.
        if state.idle > state.promised {
            state.promised += 1;
            inner.queued.notify_one();
        } else {
            inner.spawn_worker(&mut state)?;
        }
        Ok((found, how))
    }

    pub fn get(&self, id: &str) -> Result<Option<Record>> {
        self.inner.jobs.get(id)
    }

    /// The record once the run is over, or as it stands after `wait`.
    pub fn wait(&self, id: &str, wait: Duration) -> Result<Option<Record>> {
        let inner = &self.inner;
        let deadline = Instant::now() + wait;
        // Read under the lock a status change is announced under, so a
        // change between the read and the wait cannot be missed.
        let mut state = inner.lock();
        loop {
            let Some(record) = inner.jobs.get(id)? else { return Ok(None) };
            let left = deadline.saturating_duration_since(Instant::now());
            if record.status.is_final() || left.is_zero() {
                return Ok(Some(record));
            }
            state =
                inner.changed.wait_timeout(state, left.min(Duration::from_secs(1))).unwrap_or_else(std::sync::PoisonError::into_inner).0;
        }
    }

    /// Cancels a job, for everyone waiting on it. One still queued never
    /// starts. One that is running is told to stop, and stops when its
    /// read next hands over rows or gives up: the record says
    /// `cancelled` once it has.
    pub fn cancel(&self, id: &str) -> Result<Option<Record>> {
        let inner = &self.inner;
        let Some((before, children)) = inner.jobs.cancel_with(id)? else { return Ok(None) };
        let mut state = inner.lock();
        if before == Status::Queued {
            state.openers.remove(id);
        }
        // A pull cancelled while queued never runs: its opener goes.
        for child in &children {
            state.openers.remove(child);
        }
        // This job, and a prep run's pulls, which were asked too.
        let mut stop = Vec::new();
        for (job, flag) in &state.cancels {
            if job == id || inner.jobs.cancel_asked(job).unwrap_or(false) {
                flag.store(true, Ordering::SeqCst);
                stop.extend(state.cancellers.get(job).cloned());
            }
        }
        inner.changed.notify_all();
        let asked: Vec<String> = state.cancels.keys().cloned().collect();
        drop(state);
        inner.signal(id);
        for job in asked {
            inner.signal(&job);
        }
        // Sent to the warehouse outside the lock: it may take a moment.
        for c in stop {
            send(c);
        }
        inner.jobs.get(id)
    }

    /// Stops taking jobs and stops the ones running here: each is told
    /// to stop, and ends as lost, so a start queues it again when it may
    /// run once more. Waits up to `grace` for them.
    pub fn shutdown(&self, grace: Duration) {
        let inner = &self.inner;
        let mut state = inner.lock();
        state.stopping = true;
        for flag in state.cancels.values() {
            flag.store(true, Ordering::SeqCst);
        }
        let stop: Vec<_> = state.cancellers.values().cloned().collect();
        inner.queued.notify_all();
        drop(state);
        for c in stop {
            send(c);
        }
        let mut state = inner.lock();
        let until = Instant::now() + grace;
        while !state.cancels.is_empty() && Instant::now() < until {
            state = inner.changed.wait_timeout(state, Duration::from_millis(50)).unwrap_or_else(std::sync::PoisonError::into_inner).0;
        }
    }

    /// The directory a finished run's rows are in on this node's disk,
    /// once they are: a result another node made is fetched from the object store
    /// first, and later readers find it here.
    pub fn rows(&self, record: &Record) -> Result<PathBuf> {
        self.inner.rows(record)
    }

    /// Marks as dirty every result of a datasource that read any of
    /// `tables`, in a project or in all of them: it no longer answers,
    /// and the next request runs. How many were marked.
    pub fn invalidate(&self, org_uid: &str, project_uid: Option<&str>, datasource_uid: &str, tables: &[String]) -> Result<usize> {
        let n = self.inner.jobs.mark_dirty(org_uid, project_uid, datasource_uid, tables)?;
        self.inner.watched(None);
        Ok(n)
    }

    /// Says who is told when a job with a cache key ends, or results
    /// are invalidated.
    pub fn watch_results(&self, watcher: Watcher) {
        *self.inner.watcher.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(watcher);
    }

    /// The newest result a sample of `cache_key` may be read from, when
    /// its rows can be read from here.
    pub fn sample(&self, cache_key: &str) -> Result<Option<Record>> {
        Ok(self.inner.jobs.samples(cache_key)?.into_iter().find(|hit| self.inner.readable(hit)))
    }

    /// How many statements may run at once on this server.
    pub fn concurrent(&self) -> usize {
        self.inner.limits.concurrent.max(1)
    }

    /// Clears away what no longer answers, now rather than at the next
    /// sweep.
    pub fn sweep(&self) -> Result<()> {
        self.inner.sweep()
    }

    /// How many connections are open and not in use.
    pub fn idle_connections(&self) -> usize {
        self.inner.pool.lock().unwrap_or_else(std::sync::PoisonError::into_inner).len()
    }

    /// Openers kept for jobs not yet taken.
    #[doc(hidden)]
    pub fn openers(&self) -> usize {
        self.inner.lock().openers.len()
    }

    /// How many connections are open: in use and not.
    pub fn workers(&self) -> (usize, usize) {
        let state = self.inner.lock();
        (state.workers, state.cancels.len())
    }

    /// Logs a request, without waiting: dropped and counted when the log
    /// is too far behind.
    pub fn log_request(&self, row: crate::requests::RequestRow) {
        if self.inner.requests.tx.try_send(row).is_err() {
            self.inner.requests.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// The request log.
    pub fn requests(&self) -> &Arc<crate::requests::Requests> {
        &self.inner.requests.store
    }

    /// Request rows dropped since the server started.
    pub fn requests_dropped(&self) -> u64 {
        self.inner.requests.dropped.load(Ordering::Relaxed)
    }

    /// Bytes this node's results take on its disk, as counted.
    pub fn disk_bytes(&self) -> u64 {
        self.inner.used.load(Ordering::Relaxed)
    }

    /// What wakes an async waiter on job `id` when its status changes.
    pub fn watch(&self, id: &str) -> Arc<tokio::sync::Notify> {
        self.inner.jobs.watch(id)
    }
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Tells the async waiters on job `id` that it changed.
    fn signal(&self, id: &str) {
        self.jobs.signal(id);
    }

    /// Tells the watcher a job with a cache key ended, or with `None`
    /// that results were invalidated.
    fn watched(&self, ended: Option<&Record>) {
        let watcher = self.watcher.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        if let Some(watcher) = watcher {
            watcher(ended);
        }
    }

    /// Holds each job running here to its deadline: one past it is told to
    /// stop, its warehouse with it where the transport can be, whatever
    /// its transport's own timeout did. The run then ends `failed/timeout`.
    fn hold_to_deadlines(&self) {
        let now = now_ms();
        let stop: Vec<Arc<zsql_datasource::Canceller>> = {
            let state = self.lock();
            state
                .deadlines
                .iter()
                .filter(|(_, d)| now >= **d)
                .filter_map(|(id, _)| {
                    let flag = state.cancels.get(id)?;
                    (!flag.swap(true, Ordering::SeqCst)).then(|| state.cancellers.get(id).cloned()).flatten()
                })
                .collect()
        };
        for c in stop {
            send(c);
        }
    }

    /// Ends jobs recorded running on this node that no worker here holds:
    /// left by a run whose last word could not be written. They would
    /// otherwise hold a seat of their datasource until the next start.
    fn reap(&self) {
        let Ok(running) = self.jobs.running(&STATEMENTS, &self.limits.hostname) else { return };
        let left_before = now_ms() - self.limits.left_after.as_millis() as i64;
        for (id, attempt, started) in running {
            if started > left_before || self.lock().cancels.contains_key(&id) {
                continue;
            }
            let why = "nothing on this server was running it any more: its last word could not be kept";
            if let Ok(true) = self.jobs.end(&id, attempt, Status::Failed, Some(reason::INTERNAL), Some(why)) {
                tracing::warn!(run = %id, "a run left running with nothing running it was ended");
            }
        }
    }

    fn spawn_worker(self: &Arc<Self>, state: &mut State) -> Result<()> {
        if state.workers >= self.limits.concurrent.max(1) {
            return Ok(());
        }
        state.workers += 1;
        let worker = self.clone();
        if let Err(e) = std::thread::Builder::new().name("zsql-run".into()).spawn(move || worker.work()) {
            state.workers -= 1;
            return Err(Error::Io("a thread for the run".into(), e));
        }
        Ok(())
    }

    /// A worker: claims jobs until there has been none for a while.
    fn work(self: Arc<Self>) {
        let mut quiet = Instant::now();
        loop {
            if self.lock().stopping {
                self.lock().workers -= 1;
                return;
            }
            let any = self.resolver.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_some();
            let claimed = match self.jobs.claim(&STATEMENTS, &self.limits.hostname, any) {
                Ok(claimed) => claimed,
                Err(e) => {
                    tracing::warn!("the queue could not be read: {e}");
                    None
                }
            };
            let Some((id, attempt)) = claimed else {
                let mut state = self.lock();
                if quiet.elapsed() >= IDLE || state.stopping {
                    state.workers -= 1;
                    return;
                }
                state.idle += 1;
                let (mut back, _) = self.queued.wait_timeout(state, LOOK_AGAIN).unwrap_or_else(std::sync::PoisonError::into_inner);
                back.idle -= 1;
                back.promised = back.promised.saturating_sub(1).min(back.idle);
                continue;
            };
            quiet = Instant::now();
            let cancel = Arc::new(AtomicBool::new(false));
            let opened = {
                let mut state = self.lock();
                state.cancels.insert(id.clone(), cancel.clone());
                state.openers.remove(&id)
            };
            // A panic in a transport ends its run, not the server's
            // ability to run: the record is closed and the seat freed.
            let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.run(&id, attempt, opened, &cancel)));
            if !matches!(ran, Ok(Ok(()))) {
                let why = match ran {
                    Ok(Err(e)) => format!("the run's record could not be kept: {e}"),
                    _ => "the run stopped on an internal error".to_string(),
                };
                tracing::error!(run = %id, "{why}");
                if let Ok(Some(mut record)) = self.jobs.get(&id) {
                    record.status = Status::Failed;
                    record.reason = Some(reason::INTERNAL.into());
                    record.error = Some(why);
                    record.finished_at = Some(rfc3339(unix_now()));
                    let _ = self.jobs.finish(&record, attempt);
                }
            }
            let mut state = self.lock();
            state.cancels.remove(&id);
            state.cancellers.remove(&id);
            state.deadlines.remove(&id);
            // A seat is free, and the record says how the run ended.
            self.queued.notify_all();
            self.changed.notify_all();
            drop(state);
            self.signal(&id);
        }
    }

    /// A kept connection under `key`, the one most recently used.
    fn take(&self, key: &str) -> Option<Box<dyn Source>> {
        let mut pool = self.pool.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let at = pool.iter().rposition(|idle| idle.key == key && idle.since.elapsed() < self.limits.pool_idle)?;
        Some(pool.remove(at).source)
    }

    /// Keeps a connection for the next run under `key`. One more than
    /// the pool holds, and the one unused longest is closed.
    fn keep(&self, key: &str, source: Box<dyn Source>) {
        if self.limits.pool_max == 0 {
            return;
        }
        let mut pool = self.pool.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        pool.push(Idle { key: key.to_string(), source, since: Instant::now() });
        while pool.len() > self.limits.pool_max {
            pool.remove(0);
        }
    }

    /// Closes every kept connection whose key starts with `prefix`.
    fn close_under(&self, prefix: &str) {
        let closed: Vec<Idle> = {
            let mut pool = self.pool.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let (closed, kept) = std::mem::take(&mut *pool).into_iter().partition(|idle| idle.key.starts_with(prefix));
            *pool = kept;
            closed
        };
        drop(closed);
    }

    /// Closes connections nothing has used for a while.
    fn close_idle(&self) {
        let stale: Vec<Idle> = {
            let mut pool = self.pool.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let (stale, fresh) = std::mem::take(&mut *pool).into_iter().partition(|idle| idle.since.elapsed() >= self.limits.pool_idle);
            *pool = fresh;
            stale
        };
        // Closed outside the lock: a connection may take a moment to go.
        drop(stale);
    }

    /// Whether a stored result can be read from here: its rows are on
    /// this disk, or in a store this node can fetch them from.
    fn readable(&self, record: &Record) -> bool {
        layout_file(&self.store.dir_of(&record.id)).exists()
            || (self.objects.is_some() && record.object_store_path.as_deref().is_some_and(|key| key.ends_with(ROWS_FILE)))
    }

    /// Whether a run's result will be readable from here once it ends:
    /// this node runs it, or it goes to a store this node reads.
    fn readable_later(&self, record: &Record) -> bool {
        record.hostname == self.limits.hostname || self.objects.is_some()
    }

    fn rows(&self, record: &Record) -> Result<PathBuf> {
        let dir = self.store.dir_of(&record.id);
        let path = rows_file(&dir);
        if !layout_file(&dir).exists() {
            // Rows an earlier build kept in another format are no rows here:
            // the question runs again.
            let earlier = Error::NotFound(format!(
                "{}: its rows were kept by an earlier build in a format this one does not read; ask the question again",
                record.id
            ));
            if record.object_store_path.as_deref().is_some_and(|key| Objects::layout_key(key).is_none()) || foreign(&dir) {
                return Err(earlier);
            }
            let (Some(objects), Some(key)) = (&self.objects, &record.object_store_path) else {
                return Err(Error::NotFound(format!(
                    "{}: its rows are on another node ({}) and there is no object store to read them from",
                    record.id, record.hostname
                )));
            };
            self.make_room()?;
            objects.download(key, &dir)?;
            self.used.fetch_add(dir_bytes(&dir), Ordering::Relaxed);
        }
        // Read now: the last to be read is the last to be evicted.
        if let Ok(file) = std::fs::File::open(&path) {
            let _ = file.set_modified(std::time::SystemTime::now());
        }
        Ok(dir)
    }

    /// Each result on this disk: its id, the size of all its files and
    /// when it was last read.
    fn on_disk(&self) -> Vec<(String, PathBuf, u64, std::time::SystemTime)> {
        let mut found = Vec::new();
        let Ok(shards) = std::fs::read_dir(self.store.root()) else { return found };
        for shard in shards.flatten().filter(|e| e.path().is_dir()) {
            let Ok(results) = std::fs::read_dir(shard.path()) else { continue };
            for dir in results.flatten().filter(|e| e.path().is_dir()) {
                let id = dir.file_name().to_string_lossy().to_string();
                // A result still being written is its writer's.
                if id.contains(".tmp-") {
                    continue;
                }
                // Every file of it counts, whatever build wrote it.
                let size = std::fs::read_dir(dir.path())
                    .map(|files| files.flatten().filter_map(|f| f.metadata().ok()).filter(|m| m.is_file()).map(|m| m.len()).sum())
                    .unwrap_or(0);
                let read = std::fs::metadata(rows_file(&dir.path()))
                    .or_else(|_| std::fs::metadata(dir.path()))
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                found.push((id, dir.path(), size, read));
            }
        }
        found
    }

    /// Makes sure this node's results are within their share of the
    /// disk before another is written. With an object store the least
    /// recently read copies go, since they are only copies; without
    /// one, what no longer answers is cleared away and, if that is not
    /// enough, the run is refused.
    fn make_room(&self) -> Result<()> {
        let share = disk_bytes(self.store.root()).map(|total| total / 100 * u64::from(self.limits.local_max_percent.min(100)));
        let Some(allowed) = self.limits.local_max_bytes.or(share) else { return Ok(()) };
        let used = |found: &[(String, PathBuf, u64, std::time::SystemTime)]| found.iter().map(|f| f.2).sum::<u64>();
        // The count first: the walk only when it says the share is full.
        if self.used.load(Ordering::Relaxed) < allowed {
            return Ok(());
        }
        let mut found = self.on_disk();
        self.used.store(used(&found), Ordering::Relaxed);
        if used(&found) < allowed {
            return Ok(());
        }
        if self.objects.is_none() {
            self.sweep()?;
            found = self.on_disk();
            self.used.store(used(&found), Ordering::Relaxed);
            if used(&found) < allowed {
                return Ok(());
            }
            return Err(self.disk_full());
        }
        found.sort_by_key(|f| f.3);
        let mut over = used(&found).saturating_sub(allowed);
        for (id, dir, size, _) in found {
            if over == 0 {
                break;
            }
            // Only what the store also holds is only a copy.
            // Nor is the result of a run that has not ended, whose record
            // does not yet say where it went.
            let copied =
                self.jobs.get(&id)?.is_none_or(|r| r.status.is_final() && (r.object_store_path.is_some() || r.status != Status::Succeeded));
            if copied && std::fs::remove_dir_all(&dir).is_ok() {
                over = over.saturating_sub(size.max(1));
                let _ = self.used.try_update(Ordering::Relaxed, Ordering::Relaxed, |u| Some(u.saturating_sub(size)));
            }
        }
        Ok(())
    }

    fn disk_full(&self) -> Error {
        Error::DiskFull(format!(
            "this server's disk is full of results: they may take {}% of it (ZSQL_LOCAL_CACHE_MAX_PERCENT) and every one still answers. \
             Raise that share, give the data directory more disk, or keep results for less time (cache_ttl)",
            self.limits.local_max_percent
        ))
    }

    /// A failed write that was the disk running out says so, and what
    /// to do about it.
    fn or_disk_full(&self, why: Error) -> Error {
        let text = why.to_string().to_lowercase();
        if text.contains("no space left") || text.contains("storage full") {
            return self.disk_full();
        }
        why
    }

    /// Clears away what no longer answers: an expired or dirty result
    /// is deleted from the object store and from this disk, and jobs
    /// past their keeping are forgotten.
    fn sweep(&self) -> Result<()> {
        if let Some(objects) = &self.objects {
            for record in self.jobs.stale_objects(500)? {
                if let Some(key) = &record.object_store_path {
                    objects.delete(key)?;
                    self.jobs.forget_object(&record.id)?;
                }
            }
        }
        let mut cleared = 0u64;
        for (id, dir, _, _) in self.on_disk() {
            // A run that has not ended is still writing its result, or
            // has just landed it and not yet said so: it is left alone.
            let answers = self.jobs.answers(&id)?;
            // Rows an earlier build kept in another format never answer.
            if (!answers || foreign(&dir)) && std::fs::remove_dir_all(&dir).is_ok() {
                cleared += 1;
            }
        }
        self.used.store(self.on_disk().iter().map(|f| f.2).sum(), Ordering::Relaxed);
        let forgotten = self.jobs.prune(self.limits.retention)?;
        self.requests.store.prune(self.limits.retention)?;
        if cleared > 0 || forgotten > 0 {
            tracing::info!(results = cleared, jobs = forgotten as u64, "results that no longer answer were cleared away");
        }
        Ok(())
    }

    /// How to open a job's datasource: what its request left here, or
    /// what the resolver makes of it.
    fn opener(&self, record: &Record, opened: Option<Opened>) -> std::result::Result<Opened, String> {
        if let Some(opened) = opened {
            return Ok(opened);
        }
        let resolver = self.resolver.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        let Some(resolver) = resolver else {
            return Err("nothing here can open its datasource again: its request was taken by a server that has since stopped".into());
        };
        let secret = match self.jobs.secret(&record.id).map_err(|e| e.to_string())? {
            Some(Ok(plain)) => Some(plain),
            Some(Err(why)) => return Err(why),
            None => None,
        };
        resolver(record, secret)
    }

    /// One run, start to finish, under the attempt it was claimed as.
    /// Its last word is kept only if the job is still that attempt's.
    fn run(&self, id: &str, attempt: u32, opened: Option<Opened>, cancel: &AtomicBool) -> Result<()> {
        let Some(mut record) = self.jobs.get(id)? else { return Ok(()) };
        {
            let _held = self.lock();
            self.changed.notify_all();
        }
        self.signal(id);
        let t0 = Instant::now();
        let deadline = self.jobs.deadline(id)?;
        if let Some(d) = deadline {
            self.lock().deadlines.insert(id.to_string(), d);
        }
        let left = || deadline.map(|d| Duration::from_millis((d - now_ms()).max(0) as u64));
        // A cancel asked between the claim and now: nothing is sent.
        if self.jobs.cancel_asked(id)? {
            cancel.store(true, Ordering::SeqCst);
        }
        let stopping = || cancel.load(Ordering::SeqCst);
        let mut bytes = 0u64;
        let outcome: Result<u64> = (|| {
            if stopping() {
                return Err(Error::Refused("cancelled before it was sent".into()));
            }
            if left().is_some_and(|l| l.is_zero()) {
                return Err(Error::Refused("its deadline passed before a seat was free".into()));
            }
            let Opened { open, pool_key, close_first } = self.opener(&record, opened).map_err(Error::Refused)?;
            self.make_room()?;
            if let Some(prefix) = &close_first {
                self.close_under(prefix);
            }
            let budget = left().unwrap_or(Duration::from_secs(zsql_datasource::DEFAULT_TIMEOUT as u64)).max(Duration::from_millis(1));
            // A connection kept from an earlier run under the same key,
            // given this run's time, or a new one.
            let kept = pool_key.as_deref().and_then(|key| self.take(key)).and_then(|mut src| src.set_timeout(budget).ok().map(|()| src));
            let (mut src, mut open) = match kept {
                Some(src) => (src, Some(open)),
                None => (open(budget)?, None),
            };
            self.cancellable(id, src.as_ref(), cancel);
            if stopping() {
                self.lock().cancellers.remove(id);
                return Err(Error::Refused("cancelled before it was sent".into()));
            }
            let mut writing = self.store.begin(&record.id)?;
            let asked = Instant::now();
            // A sample is read no further than the rows it was asked
            // for, whatever its statement returns: a `sample_sql` that
            // could not be limited in its text is cut here.
            let most = record.row_limit.filter(|_| record.kind == Kind::Sample);
            let capped = |src: &mut Box<dyn zsql_datasource::Source>, writing: &mut crate::store::Writing| {
                let mut sink = Stoppable { sink: writing, cancel, deadline, most, taken: 0, full: false };
                let streamed = src.stream(&record.sql, &mut sink);
                if sink.full {
                    (Ok(()), true)
                } else {
                    (streamed, false)
                }
            };
            let (mut streamed, mut cut) = capped(&mut src, &mut writing);
            // A kept connection may have gone stale while it waited. A
            // read that failed on one before it handed anything over is
            // asked again on a new connection. Never a statement that
            // might write: it may already have.
            // And only a failure that came back at once, which is how a
            // dead connection fails: a statement that ran to its timeout
            // is not run a second time.
            let nothing_yet = writing.result_schema().is_none() && writing.rows() == 0 && asked.elapsed() < STALE_WITHIN;
            if let (Err(_), Some(reopen), true, Kind::Semantic | Kind::Sample) = (&streamed, open.take(), nothing_yet, record.kind) {
                if !stopping() {
                    drop(src);
                    src = reopen(left().unwrap_or(budget).max(Duration::from_millis(1)))?;
                    self.cancellable(id, src.as_ref(), cancel);
                    writing = self.store.begin(&record.id)?;
                    (streamed, cut) = capped(&mut src, &mut writing);
                }
            }
            self.lock().cancellers.remove(id);
            // A connection whose statement ran clean is good for another;
            // not one a cancel was sent on, which may land on the next.
            // Nor one whose read was cut short: the rest of its rows
            // are still on their way.
            if let (Ok(()), Some(key), false) = (&streamed, &pool_key, cut || cancel.load(Ordering::SeqCst)) {
                self.keep(key, src);
            }
            match (streamed, writing.failure()) {
                (_, Some(why)) => Err(self.or_disk_full(why)),
                (Err(e), None) => Err(Error::Source(e)),
                (Ok(()), None) => {
                    // Rows returned; for a statement that returned none,
                    // the rows it changed, when its transport said.
                    let rows = if writing.rows() == 0 { writing.affected().unwrap_or(0) } else { writing.rows() };
                    let dir = writing.finish().map_err(|e| self.or_disk_full(e))?;
                    bytes = dir_bytes(&dir);
                    self.used.fetch_add(bytes, Ordering::Relaxed);
                    // With a store configured the result is not one
                    // until it is there: other nodes read it from there.
                    if let Some(objects) = &self.objects {
                        match objects.upload(&record.id, &dir) {
                            Ok(key) => record.object_store_path = Some(key),
                            Err(e) => {
                                let _ = std::fs::remove_dir_all(&dir);
                                return Err(Error::Objects(format!(
                                    "the statement ran and returned {rows} rows, but the result could not be written to the object store {} at {}: {e}. \
                                     ZSQL_OBJECT_STORE is set, so a result must be stored there; nothing was kept",
                                    objects.named(),
                                    objects.key_of(&record.id)
                                )));
                            }
                        }
                    }
                    Ok(rows)
                }
            }
        })();
        // Told to stop, by a cancel or its deadline, it does not succeed
        // late: rows that came after are not its answer.
        let outcome = match outcome {
            Ok(_) if cancel.load(Ordering::SeqCst) => Err(Error::Refused("stopped as its rows came in".into())),
            other => other,
        };
        let ended = unix_now();
        record.finished_at = Some(rfc3339(ended));
        record.status = Status::Failed;
        let timed_out = deadline.is_some_and(|d| now_ms() >= d);
        match outcome {
            Ok(rows) => {
                record.status = Status::Succeeded;
                record.row_count = Some(rows);
                record.expires_at = Some(match self.cache_ttl_of(&record) {
                    CacheTtl::Never => crate::engine::NEVER_EXPIRES.to_string(),
                    CacheTtl::For(d) => rfc3339(ended.saturating_add(d.as_secs())),
                });
            }
            Err(_) if self.lock().stopping && cancel.load(Ordering::SeqCst) && !self.jobs.cancel_asked(id)? => {
                // The server is stopping, nobody asked: a semantic run
                // that may run once more waits for the next start.
                if record.kind != Kind::Sql && attempt < crate::jobs::MAX_ATTEMPTS && !timed_out && self.jobs.requeue(id, attempt)? {
                    let _ = std::fs::remove_dir_all(self.store.dir_of(&record.id));
                    tracing::info!(run = %record.id, "a run in progress was queued again for the next start");
                    return Ok(());
                }
                record.reason = Some(reason::NODE_LOST.into());
                record.error = Some("the server stopped while it ran".into());
            }
            // A cancel somebody asked for is a cancel, even past the
            // deadline; one the beat raised at the deadline is a timeout.
            Err(_) if cancel.load(Ordering::SeqCst) && self.jobs.cancel_asked(id).unwrap_or(false) => {
                record.status = Status::Cancelled;
                record.reason = Some(reason::CANCELLED.into());
                record.cancelled_at = Some(rfc3339(ended));
            }
            Err(e) if timed_out => {
                record.reason = Some(reason::TIMEOUT.into());
                record.error = Some(format!("{e} (its deadline counts time queued as well as time running)"));
            }
            Err(_) if cancel.load(Ordering::SeqCst) => {
                record.status = Status::Cancelled;
                record.reason = Some(reason::CANCELLED.into());
                record.cancelled_at = Some(rfc3339(ended));
            }
            Err(e) => {
                record.reason = Some(
                    match &e {
                        Error::Source(_) => reason::SOURCE_ERROR,
                        Error::DiskFull(_) => reason::DISK_FULL,
                        Error::Objects(_) | Error::Io(..) => reason::STORE_ERROR,
                        Error::Refused(_) => reason::NODE_LOST,
                        _ => reason::INTERNAL,
                    }
                    .into(),
                );
                record.error = Some(e.to_string());
            }
        }
        tracing::info!(
            run = %record.id,
            kind = record.kind.as_str(),
            status = record.status.as_str(),
            reason = record.reason.as_deref().unwrap_or(""),
            org = %record.org_uid,
            project = %record.project_uid,
            datasource = %record.datasource_uid,
            attempt,
            rows = record.row_count.unwrap_or(0),
            queue_ms = record.started_at.as_deref().and_then(heard).zip(heard(&record.queued_at)).map(|(s, q)| s - q).unwrap_or(0),
            ms = t0.elapsed().as_millis() as u64,
            "a run ended"
        );
        if !self.jobs.finish_with(&record, attempt, (record.status == Status::Succeeded).then_some(bytes))? {
            // Something else ended it first: what this run made is not
            // the job's, and goes.
            tracing::warn!(run = %record.id, attempt, "a run ended after its job had been ended otherwise; its result was discarded");
            let _ = std::fs::remove_dir_all(self.store.dir_of(&record.id));
            return Ok(());
        }
        if record.status == Status::Succeeded && record.cache_key.is_some() {
            self.jobs.supersede(&record)?;
        }
        if record.cache_key.is_some() {
            self.watched(Some(&record));
        }
        Ok(())
    }

    /// Keeps what stops the statement `src` is about to run, for a cancel
    /// or a stop to send; sent at once if one came first.
    fn cancellable(&self, id: &str, src: &dyn Source, cancel: &AtomicBool) {
        let Some(c) = src.canceller() else { return };
        let c = Arc::new(c);
        self.lock().cancellers.insert(id.to_string(), c.clone());
        if cancel.load(Ordering::SeqCst) {
            send(c);
        }
    }

    /// How long a job's result answers: what its request asked.
    fn cache_ttl_of(&self, record: &Record) -> CacheTtl {
        self.jobs.ttl(&record.id).ok().flatten().unwrap_or(crate::engine::DEFAULT_TTL)
    }
}

/// A connection that is open and not in use.
struct Idle {
    key: String,
    source: Box<dyn Source>,
    since: Instant,
}

/// A sink that stops taking rows once its run is cancelled or its
/// deadline has passed.
struct Stoppable<'a> {
    sink: &'a mut dyn Sink,
    cancel: &'a AtomicBool,
    deadline: Option<i64>,
    /// The most rows it takes, for a job that is capped: a sample.
    most: Option<u64>,
    taken: u64,
    /// Set when it stopped the read at its cap: that read did not fail.
    full: bool,
}

/// What a capped sink ends a read with once it has its rows.
const ENOUGH: &str = "it has the rows it was to read";

impl Stoppable<'_> {
    fn check(&self) -> zsql_datasource::Result<()> {
        if self.cancel.load(Ordering::SeqCst) {
            return Err(zsql_datasource::Error::Query("run".into(), "cancelled".into()));
        }
        if self.deadline.is_some_and(|d| now_ms() >= d) {
            return Err(zsql_datasource::Error::Query("run".into(), "its deadline passed with rows still arriving".into()));
        }
        Ok(())
    }
}

impl Sink for Stoppable<'_> {
    fn schema(&mut self, schema: &arrow_schema::SchemaRef) -> zsql_datasource::Result<()> {
        self.check()?;
        self.sink.schema(schema)
    }

    fn batch(&mut self, batch: arrow_array::RecordBatch) -> zsql_datasource::Result<()> {
        self.check()?;
        let Some(most) = self.most else { return self.sink.batch(batch) };
        let left = most.saturating_sub(self.taken);
        let rows = batch.num_rows() as u64;
        if rows < left {
            self.taken += rows;
            return self.sink.batch(batch);
        }
        // The cap is reached: the rows up to it are kept, and the read
        // is told to stop where its transport can stop.
        if left > 0 {
            self.sink.batch(batch.slice(0, left as usize))?;
            self.taken = most;
        }
        if rows == left {
            // Exactly its rows: more may follow, or none.
            return Ok(());
        }
        self.full = true;
        Err(zsql_datasource::Error::Query("run".into(), ENOUGH.into()))
    }

    fn affected(&mut self, rows: u64) -> zsql_datasource::Result<()> {
        self.sink.affected(rows)
    }
}

/// An id no other run has: the day, then a digest of this node, this
/// process, the clock and a count.
fn new_id(hostname: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let digest = crate::engine::sha256(&format!("{hostname}\n{}\n{nanos}\n{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    format!("r-{}-{}", rfc3339(unix_now())[..10].replace('-', ""), &digest[..20])
}

/// Sends a cancel on a thread of its own: a warehouse slow to answer
/// one, or not there, holds up neither the request that asked nor a stop.
fn send(c: Arc<zsql_datasource::Canceller>) {
    let _ = std::thread::Builder::new().name("zsql-cancel".into()).spawn(move || c());
}

/// The bytes of the files in a result's directory.
fn dir_bytes(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .map(|files| files.flatten().filter_map(|f| f.metadata().ok()).filter(|m| m.is_file()).map(|m| m.len()).sum())
        .unwrap_or(0)
}

/// The size of the filesystem a directory is on, in bytes.
#[cfg(unix)]
fn disk_bytes(dir: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: the path is a NUL-terminated string that lives through the
    // call, and the struct is this function's own.
    if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    Some(stat.f_blocks as u64 * stat.f_frsize as u64)
}

#[cfg(not(unix))]
fn disk_bytes(_dir: &Path) -> Option<u64> {
    None
}

/// Whether a result's directory holds rows an earlier build kept: the
/// Arrow file 0.7 wrote, and no layout of this build's beside it. Only
/// that: a directory a fetch has just made is empty for a moment.
fn foreign(dir: &std::path::Path) -> bool {
    dir.join("rows.arrow").exists() && !layout_file(dir).exists()
}
