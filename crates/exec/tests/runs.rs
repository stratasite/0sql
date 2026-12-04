//! Runs, end to end on SQLite: a statement is recorded as a job before
//! it runs, takes a seat or waits for one, writes its rows as they
//! arrive, and is found again by an identical question; and what
//! happens when it is cancelled, when it fails, when its deadline
//! passes, when its datasource is at its cap, and when the server it
//! was running on stops.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use zsql_datasource::CacheTtl;
use zsql_exec::{reason, run_cache_key, How, Jobs, Kind, Limits, Opened, Record, Runs, SampleAsk, SecretKey, Status, Submit, DEFAULT_ORG};

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("zsql-runs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = rusqlite::Connection::open(dir.join("w.db")).unwrap();
        db.execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT);").unwrap();
        let mut insert = db.prepare("INSERT INTO t VALUES (?1, ?2)").unwrap();
        for i in 0..5_000 {
            insert.execute((i, if i % 7 == 0 { None } else { Some(format!("row {i}")) })).unwrap();
        }
        Scratch(dir)
    }

    fn key() -> SecretKey {
        SecretKey::parse(&"ab".repeat(32)).unwrap()
    }

    fn jobs(&self) -> Arc<Jobs> {
        Arc::new(Jobs::open(&self.0.join("jobs.db"), Scratch::key()).unwrap())
    }

    fn runs(&self, concurrent: usize) -> Runs {
        self.runs_with(Limits { concurrent, ..Limits::of("node-a") })
    }

    fn runs_with(&self, limits: Limits) -> Runs {
        Runs::open(&self.0.join("cache"), self.jobs(), None, limits).unwrap()
    }

    /// What a server says to open a job it did not take the request for.
    fn resolver(&self) -> zsql_exec::Resolver {
        let file = self.0.join("w.db");
        Arc::new(move |_: &Record, _: Option<Vec<u8>>| {
            let file = file.clone();
            Ok(Opened { open: open_sqlite(file), pool_key: None, close_first: None })
        })
    }

    fn submit(&self, sql: &str) -> Submit {
        let file = self.0.join("w.db");
        Submit {
            kind: Kind::Semantic,
            org_uid: DEFAULT_ORG.into(),
            project_uid: "shop".into(),
            branch: "main".into(),
            datasource_uid: "wh".into(),
            sql: sql.into(),
            spec: None,
            expr: Some("id, name".into()),
            presentation: None,
            row_limit: None,
            tables: vec!["t".into()],
            cache_key: Some(run_cache_key(DEFAULT_ORG, "shop", sql)),
            cache_ttl: zsql_datasource::CacheTtl::For(Duration::from_secs(3600)),
            fresh: false,
            timeout: Duration::from_secs(600),
            max_concurrent: None,
            priority: 0,
            parent_id: None,
            secret: None,
            pool_key: None,
            close_first: None,
            sample: None,
            open: open_sqlite(file),
        }
    }
}

fn open_sqlite(file: PathBuf) -> zsql_exec::Opener {
    Box::new(move |budget: Duration| {
        let conn = zsql_datasource::Connection {
            uid: "wh".into(),
            adapter: "sqlite".into(),
            file: Some(file),
            query_timeout: Some(zsql_datasource::timeout_secs(budget)),
            ..Default::default()
        };
        zsql_datasource::open(&conn, zsql_datasource::Secrets::default())
    })
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A statement that hands over rows for a good while.
const LONG: &str = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 4000000) SELECT x FROM c";

fn until(runs: &Runs, id: &str, status: Status) -> Record {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let record = runs.get(id).unwrap().unwrap();
        if record.status == status {
            return record;
        }
        assert!(std::time::Instant::now() < deadline, "{id} never became {status:?}: {record:?}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_run_is_recorded_first_then_runs_and_its_rows_are_paged() {
    let scratch = Scratch::new("basic");
    let runs = scratch.runs(4);
    let (queued, how) = runs.submit(scratch.submit("SELECT id, name FROM t ORDER BY id")).unwrap();
    assert_eq!(how, How::Started);
    assert!(queued.id.starts_with("r-") && queued.started_at.is_none(), "{queued:?}");
    assert_eq!((queued.org_uid.as_str(), queued.project_uid.as_str(), queued.branch.as_str()), ("default", "shop", "main"));
    assert_eq!((queued.hostname.as_str(), queued.tables.clone()), ("node-a", vec!["t".to_string()]));

    let done = runs.wait(&queued.id, Duration::from_secs(20)).unwrap().unwrap();
    assert_eq!(done.status, Status::Succeeded, "{done:?}");
    assert_eq!(done.row_count, Some(5_000));
    assert!(done.started_at.is_some() && done.finished_at.is_some() && done.expires_at > done.finished_at, "{done:?}");
    assert_eq!(runs.get(&queued.id).unwrap().unwrap(), done, "what is kept is what was returned");

    // A page from the middle, read without the rest.
    let page = zsql_exec::page(&runs.rows(&done).unwrap(), 4_998, 10).unwrap();
    assert_eq!(page.num_rows(), 2, "the last two rows, however many were asked for");
    assert_eq!(zsql_exec::json::rows(&page).unwrap(), vec![serde_json::json!(["4998", null]), serde_json::json!(["4999", "row 4999"])]);
    assert_eq!(zsql_exec::json::columns(&page.schema)[0], serde_json::json!({"name": "id", "type": "string", "arrow_type": "Utf8"}));
    assert_eq!(zsql_exec::page(&runs.rows(&done).unwrap(), 9_000, 10).unwrap().num_rows(), 0, "past the end is no rows");
    let kept = zsql_exec::Lines::open(&runs.rows(&done).unwrap()).unwrap();
    assert_eq!((kept.rows(), kept.batches().unwrap().num_rows()), (5_000, 5_000));
    assert_eq!(kept.layout().members.len(), 5, "in members of a thousand rows");

    // A wait that runs out says how things stand, and an id nobody has
    // is nobody's.
    assert!(runs.wait("r-none", Duration::from_millis(1)).unwrap().is_none());
}

#[test]
fn an_identical_question_attaches_then_hits_and_fresh_runs_again() {
    let scratch = Scratch::new("cache");
    let runs = scratch.runs(4);
    let (first, how) = runs.submit(scratch.submit(LONG)).unwrap();
    assert_eq!(how, How::Started);
    let (second, how) = runs.submit(scratch.submit(LONG)).unwrap();
    assert_eq!((how, second.id.as_str()), (How::Attached, first.id.as_str()), "in flight, it is the same run");
    let (other, how) = runs.submit(scratch.submit("SELECT count(*) FROM t")).unwrap();
    assert_eq!(how, How::Started, "another statement is another run");
    assert_ne!(other.id, first.id);

    let done = runs.wait(&first.id, Duration::from_secs(60)).unwrap().unwrap();
    assert_eq!(done.status, Status::Succeeded, "{done:?}");
    let (hit, how) = runs.submit(scratch.submit(LONG)).unwrap();
    assert_eq!((how, hit.id.as_str()), (How::Hit, first.id.as_str()), "finished, it answers from what is stored");

    // Fresh runs even so, and what it returns answers from then on.
    let (again, how) = runs.submit(Submit { fresh: true, ..scratch.submit("SELECT count(*) FROM t") }).unwrap();
    assert_eq!(how, How::Started);
    assert_ne!(again.id, other.id);
    runs.wait(&other.id, Duration::from_secs(20)).unwrap();
    let again = runs.wait(&again.id, Duration::from_secs(20)).unwrap().unwrap();
    assert_eq!(again.status, Status::Succeeded);
    std::thread::sleep(Duration::from_millis(1100));
    let (third, _) = runs.submit(Submit { fresh: true, ..scratch.submit("SELECT count(*) FROM t") }).unwrap();
    let third = runs.wait(&third.id, Duration::from_secs(20)).unwrap().unwrap();
    let (hit, how) = runs.submit(scratch.submit("SELECT count(*) FROM t")).unwrap();
    assert_eq!((how, hit.id), (How::Hit, third.id), "the newest result is the one that answers");

    // A run that is not cached is neither found nor attached to: a `sql`
    // run, or a datasource that keeps nothing.
    let uncached = || Submit { kind: Kind::Sql, cache_key: None, ..scratch.submit("SELECT count(*) FROM t") };
    let (a, how_a) = runs.submit(uncached()).unwrap();
    let (b, how_b) = runs.submit(uncached()).unwrap();
    assert_eq!((how_a, how_b), (How::Started, How::Started));
    assert_ne!(a.id, b.id, "two identical statements are two runs");
    assert!(a.cache_key.is_none());
}

/// A result keeps the plan's columns beside it, through the store, so
/// a client fetching it later is told how to show them.
#[test]
fn a_result_keeps_its_plans_columns() {
    let scratch = Scratch::new("presentation");
    let runs = scratch.runs(2);
    let columns = serde_json::json!([{ "name": "id", "format": { "type": "number", "precision": 0 }, "format_source": "default" }]);
    let (r, _) = runs.submit(Submit { presentation: Some(columns.clone()), ..scratch.submit("SELECT id FROM t") }).unwrap();
    let done = runs.wait(&r.id, Duration::from_secs(20)).unwrap().unwrap();
    assert_eq!((done.status, done.presentation.as_ref()), (Status::Succeeded, Some(&columns)), "{done:?}");
    let (plain, _) = runs.submit(Submit { kind: Kind::Sql, cache_key: None, ..scratch.submit("SELECT name FROM t") }).unwrap();
    assert!(runs.wait(&plain.id, Duration::from_secs(20)).unwrap().unwrap().presentation.is_none());
}

/// A request's `cache_ttl` sets when its result stops answering, `-1`
/// never, and a stored result older than a request's TTL does not
/// answer that request, though it still answers one that keeps longer.
#[test]
fn a_request_sets_its_own_ttl_and_finds_only_what_is_young_enough() {
    let scratch = Scratch::new("ttl");
    let runs = scratch.runs(4);
    let secs = |s: u64| CacheTtl::For(Duration::from_secs(s));
    let finished = |r: &Record| r.finished_at.clone().unwrap();

    // Kept for half an hour: it expires 1800 s after it finished.
    let (r, _) = runs.submit(Submit { cache_ttl: secs(1800), ..scratch.submit("SELECT 1") }).unwrap();
    let r = runs.wait(&r.id, Duration::from_secs(20)).unwrap().unwrap();
    let gap = |r: &Record| {
        let at = |s: &str| chrono_secs(s);
        at(r.expires_at.as_deref().unwrap()) - at(&finished(r))
    };
    assert_eq!(gap(&r), 1800, "{r:?}");

    // Never expires.
    let (n, _) = runs.submit(Submit { cache_ttl: CacheTtl::Never, ..scratch.submit("SELECT 2") }).unwrap();
    let n = runs.wait(&n.id, Duration::from_secs(20)).unwrap().unwrap();
    assert_eq!(n.expires_at.as_deref(), Some(zsql_exec::NEVER_EXPIRES));
    let (hit, how) = runs.submit(Submit { cache_ttl: CacheTtl::Never, ..scratch.submit("SELECT 2") }).unwrap();
    assert_eq!((how, hit.id.as_str()), (How::Hit, n.id.as_str()));

    // Two seconds on, a request that keeps one second is too strict
    // for it and runs again; one that keeps an hour is answered.
    std::thread::sleep(Duration::from_millis(2100));
    let (strict, how) = runs.submit(Submit { cache_ttl: secs(1), ..scratch.submit("SELECT 1") }).unwrap();
    assert_eq!(how, How::Started, "a result two seconds old does not answer a one-second TTL");
    let strict = runs.wait(&strict.id, Duration::from_secs(20)).unwrap().unwrap();
    assert_eq!(gap(&strict), 1);
    let (hit, how) = runs.submit(Submit { cache_ttl: secs(3600), ..scratch.submit("SELECT 2") }).unwrap();
    assert_eq!((how, hit.id), (How::Hit, n.id.clone()), "a never-expiring result answers any TTL that keeps");

    // Run again fresh, never expiring too: the one it replaces ends now.
    let (again, _) = runs.submit(Submit { fresh: true, cache_ttl: CacheTtl::Never, ..scratch.submit("SELECT 2") }).unwrap();
    let again = runs.wait(&again.id, Duration::from_secs(20)).unwrap().unwrap();
    let old = runs.get(&n.id).unwrap().unwrap();
    assert!(old.dirty, "{old:?}");
    assert!(chrono_secs(old.expires_at.as_deref().unwrap()) <= chrono_secs(&finished(&again)) + 1, "{old:?}");
    let (hit, how) = runs.submit(Submit { cache_ttl: CacheTtl::Never, ..scratch.submit("SELECT 2") }).unwrap();
    assert_eq!((how, hit.id.as_str()), (How::Hit, again.id.as_str()), "the rerun is what answers");

    // A result with an ordinary TTL replaced by a shorter one is not
    // dirty: it ends when its replacement does, read by its id till then.
    let (long, _) = runs.submit(Submit { cache_ttl: secs(86_400), ..scratch.submit("SELECT 3") }).unwrap();
    let long = runs.wait(&long.id, Duration::from_secs(20)).unwrap().unwrap();
    let (short, _) = runs.submit(Submit { fresh: true, cache_ttl: secs(3600), ..scratch.submit("SELECT 3") }).unwrap();
    let short = runs.wait(&short.id, Duration::from_secs(20)).unwrap().unwrap();
    let long = runs.get(&long.id).unwrap().unwrap();
    assert_eq!((long.expires_at, long.dirty), (short.expires_at, false));
}

/// Seconds since the epoch of an RFC 3339 UTC timestamp, for the test.
fn chrono_secs(s: &str) -> i64 {
    let (date, time) = s.trim_end_matches('Z').split_once('T').unwrap();
    let d: Vec<i64> = date.split('-').map(|p| p.parse().unwrap()).collect();
    let t: Vec<i64> = time.split(':').map(|p| p.parse().unwrap()).collect();
    let (y, m) = if d[1] <= 2 { (d[0] - 1, d[1] + 9) } else { (d[0], d[1] - 3) };
    let (era, yoe) = (y.div_euclid(400), y.rem_euclid(400));
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + (153 * m + 2) / 5 + d[2] - 1;
    (era * 146_097 + doe - 719_468) * 86_400 + t[0] * 3600 + t[1] * 60 + t[2]
}

/// One seat: a second run waits for it, however many wait, and a cancel
/// stops a waiting run before it starts and a running one when it next
/// hands over rows; either way for everyone who asked.
#[test]
fn seats_and_cancelling() {
    let scratch = Scratch::new("limits");
    let runs = scratch.runs(1);
    let (running, _) = runs.submit(scratch.submit(LONG)).unwrap();
    until(&runs, &running.id, Status::Running);
    let (waiting, _) = runs.submit(scratch.submit("SELECT id FROM t")).unwrap();
    assert_eq!(runs.get(&waiting.id).unwrap().unwrap().status, Status::Queued, "one seat, and it is taken");
    // The queue has no end of its own: the deadline is its bound.
    let more: Vec<String> = (0..50).map(|n| runs.submit(scratch.submit(&format!("SELECT {n}"))).unwrap().0.id).collect();
    assert_eq!(runs.jobs().queued(&["semantic"]).unwrap(), 51);

    // A run still waiting never starts.
    let cancelled = runs.cancel(&waiting.id).unwrap().unwrap();
    assert_eq!((cancelled.status, cancelled.reason.as_deref()), (Status::Cancelled, Some(reason::CANCELLED)));
    assert!(cancelled.cancelled_at.is_some() && cancelled.started_at.is_none(), "{cancelled:?}");
    for id in &more {
        runs.cancel(id).unwrap();
    }

    // A running one stops when it next hands over rows, and says so; a
    // request that had joined it sees the same.
    let (joined, how) = runs.submit(scratch.submit(LONG)).unwrap();
    assert_eq!((how, joined.id.as_str()), (How::Attached, running.id.as_str()));
    let asked = runs.cancel(&running.id).unwrap().unwrap();
    assert!(asked.cancelled_at.is_some(), "the job says it was asked: {asked:?}");
    let stopped = runs.wait(&joined.id, Duration::from_secs(20)).unwrap().unwrap();
    assert_eq!(stopped.status, Status::Cancelled, "{stopped:?}");
    assert!(stopped.cancelled_at.is_some() && stopped.error.is_none());
    assert!(runs.rows(&stopped).is_err(), "what it had written is gone");
    assert!(runs.cancel("r-none").unwrap().is_none());

    // The seat is free again, and a cancelled run is not an answer.
    let (next, how) = runs.submit(scratch.submit(LONG)).unwrap();
    assert_eq!(how, How::Started, "a cancelled result does not answer");
    until(&runs, &next.id, Status::Running);
    runs.cancel(&next.id).unwrap();
}

/// A statement that hands over nothing until it is done is stopped in
/// the warehouse by a cancel, and does not run to its end.
#[test]
fn a_cancel_reaches_a_statement_that_has_returned_nothing_yet() {
    let scratch = Scratch::new("interrupt");
    let runs = scratch.runs(2);
    let quiet = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 1000000000) SELECT count(*) FROM c";
    let (r, _) = runs.submit(Submit { cache_key: None, ..scratch.submit(quiet) }).unwrap();
    until(&runs, &r.id, Status::Running);
    std::thread::sleep(Duration::from_millis(200));
    let asked = std::time::Instant::now();
    runs.cancel(&r.id).unwrap();
    let stopped = runs.wait(&r.id, Duration::from_secs(20)).unwrap().unwrap();
    assert_eq!(stopped.status, Status::Cancelled, "{stopped:?}");
    assert!(asked.elapsed() < Duration::from_secs(3), "the warehouse was told at once: {:?}", asked.elapsed());
}

/// A run's deadline counts its time queued: one that waits past it
/// ends there without running, and one that starts late is given only
/// what is left.
#[test]
fn the_deadline_counts_time_queued() {
    let scratch = Scratch::new("deadline");
    let runs = scratch.runs_with(Limits { concurrent: 1, beat: Duration::from_millis(50), ..Limits::of("node-a") });
    let (running, _) = runs.submit(scratch.submit(LONG)).unwrap();
    until(&runs, &running.id, Status::Running);
    let (short, _) = runs.submit(Submit { timeout: Duration::from_millis(300), ..scratch.submit("SELECT id FROM t") }).unwrap();
    assert!(short.deadline_at.is_some(), "{short:?}");
    let expired = runs.wait(&short.id, Duration::from_secs(10)).unwrap().unwrap();
    assert_eq!((expired.status, expired.reason.as_deref()), (Status::Failed, Some(reason::TIMEOUT)), "{expired:?}");
    assert!(expired.started_at.is_none(), "it never ran: {expired:?}");
    assert!(expired.error.unwrap().contains("waited in the queue"));
    runs.cancel(&running.id).unwrap();
    runs.wait(&running.id, Duration::from_secs(20)).unwrap();

    // Running past it, rows still arriving, it stops and says why.
    let (slow, _) = runs.submit(Submit { timeout: Duration::from_millis(400), ..scratch.submit(LONG) }).unwrap();
    let slow = runs.wait(&slow.id, Duration::from_secs(20)).unwrap().unwrap();
    assert_eq!((slow.status, slow.reason.as_deref()), (Status::Failed, Some(reason::TIMEOUT)), "{slow:?}");
    assert!(slow.error.unwrap().contains("time queued"));
}

/// A datasource's cap on statements at once: past it a run waits, while
/// another datasource's runs go ahead.
#[test]
fn a_datasource_runs_no_more_than_its_cap() {
    let scratch = Scratch::new("cap");
    let runs = scratch.runs(4);
    let capped = |sql: &str| Submit { max_concurrent: Some(1), ..scratch.submit(sql) };
    let (first, _) = runs.submit(capped(LONG)).unwrap();
    until(&runs, &first.id, Status::Running);
    let (second, _) = runs.submit(capped("SELECT id FROM t")).unwrap();
    let (elsewhere, _) = runs.submit(Submit { datasource_uid: "other".into(), ..capped("SELECT name FROM t") }).unwrap();
    let elsewhere = runs.wait(&elsewhere.id, Duration::from_secs(20)).unwrap().unwrap();
    assert_eq!(elsewhere.status, Status::Succeeded, "another datasource is under its own cap");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(runs.get(&second.id).unwrap().unwrap().status, Status::Queued, "one at a time on this one");
    runs.cancel(&first.id).unwrap();
    let second = runs.wait(&second.id, Duration::from_secs(20)).unwrap().unwrap();
    assert_eq!(second.status, Status::Succeeded, "it runs once the seat is free: {second:?}");
}

/// An invalidation while a run is in flight: the run's result will not
/// answer, and a request that arrives after it does not join it but
/// runs again.
#[test]
fn a_request_after_an_invalidation_does_not_join_the_run_it_made_dirty() {
    let scratch = Scratch::new("dirty");
    let runs = scratch.runs(4);
    let (before, _) = runs.submit(scratch.submit(LONG)).unwrap();
    until(&runs, &before.id, Status::Running);
    assert_eq!(runs.invalidate(DEFAULT_ORG, None, "wh", &["t".into()]).unwrap(), 1);
    let (after, how) = runs.submit(scratch.submit(LONG)).unwrap();
    assert_eq!(how, How::Started, "it does not join a run that reads what was there before");
    assert_ne!(after.id, before.id);
    runs.cancel(&before.id).unwrap();
    runs.cancel(&after.id).unwrap();
}

#[test]
fn a_failure_is_recorded_with_its_reason() {
    let scratch = Scratch::new("fail");
    let runs = scratch.runs(2);
    let (bad, _) = runs.submit(scratch.submit("SELECT nope FROM t")).unwrap();
    let bad = runs.wait(&bad.id, Duration::from_secs(20)).unwrap().unwrap();
    assert_eq!((bad.status, bad.reason.as_deref(), bad.attempts), (Status::Failed, Some(reason::SOURCE_ERROR), 1));
    assert!(bad.error.as_deref().unwrap_or_default().contains("nope"), "{bad:?}");
    assert!(bad.expires_at.is_none() && bad.row_count.is_none());
    let (unopened, _) = runs
        .submit(Submit {
            open: Box::new(|_| Err(zsql_datasource::Error::Connect("wh".into(), "no route to host".into()))),
            ..scratch.submit("SELECT 1")
        })
        .unwrap();
    let unopened = runs.wait(&unopened.id, Duration::from_secs(20)).unwrap().unwrap();
    assert!(unopened.error.as_deref().unwrap_or_default().contains("no route to host"), "{unopened:?}");
    let (failed_again, how) = runs.submit(scratch.submit("SELECT nope FROM t")).unwrap();
    assert_eq!(how, How::Started, "a failure does not answer the next question");
    runs.wait(&failed_again.id, Duration::from_secs(20)).unwrap();
}

/// The server stops with runs in flight and comes back. A semantic run
/// inside its deadline runs once more, under a second attempt, and the
/// first attempt's last word does not count; a `sql` run, which may
/// have written, is ended as lost; what had finished still answers; and
/// what was queued is still queued.
#[test]
fn a_restart_runs_a_semantic_run_once_more_and_no_more() {
    let scratch = Scratch::new("restart");
    let runs = scratch.runs(4);
    let (good, _) = runs.submit(scratch.submit("SELECT id FROM t WHERE id < 3")).unwrap();
    let good = runs.wait(&good.id, Duration::from_secs(20)).unwrap().unwrap();
    let (long, _) = runs.submit(scratch.submit(LONG)).unwrap();
    let (written, _) = runs.submit(Submit { kind: Kind::Sql, cache_key: None, ..scratch.submit(LONG) }).unwrap();
    until(&runs, &long.id, Status::Running);
    until(&runs, &written.id, Status::Running);

    // (The first server's threads are still reading; a real restart has
    // none, and its last word is the fenced one that must not count.)
    let reopened = scratch.runs(4);
    let lost = reopened.get(&written.id).unwrap().unwrap();
    assert_eq!((lost.status, lost.reason.as_deref()), (Status::Failed, Some(reason::NODE_LOST)), "{lost:?}");
    assert_eq!(reopened.get(&long.id).unwrap().unwrap().status, Status::Queued, "it may run once more");
    let (hit, how) = reopened.submit(scratch.submit("SELECT id FROM t WHERE id < 3")).unwrap();
    assert_eq!((how, hit.id.as_str()), (How::Hit, good.id.as_str()));
    assert_eq!(zsql_exec::page(&reopened.rows(&hit).unwrap(), 0, 10).unwrap().num_rows(), 3);

    reopened.resolve_with(scratch.resolver()).unwrap();
    let again = until(&reopened, &long.id, Status::Running);
    assert_eq!(again.attempts, 2);
    // The first attempt ends now, and its word is not the job's.
    runs.cancel(&long.id).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let now = reopened.get(&long.id).unwrap().unwrap();
    assert_eq!(now.attempts, 2, "{now:?}");

    // A second restart with it running: twice is the most.
    let third = scratch.runs(4);
    let gone = third.get(&long.id).unwrap().unwrap();
    assert!(gone.status == Status::Failed || gone.status == Status::Cancelled, "{gone:?}");
    reopened.cancel(&long.id).unwrap();
}

/// A stop hands what is running here to the next start: a semantic
/// run is queued again and a `sql` run, which may have written, ends as
/// lost. A job whose request sent its own credential is opened with that
/// credential after the restart, sealed in between and gone once the job
/// ends.
#[test]
fn a_stop_hands_running_work_to_the_next_start_with_its_credential() {
    let scratch = Scratch::new("stop");
    let runs = scratch.runs(2);
    let (long, _) = runs.submit(Submit { secret: Some(b"{\"password\":\"s3cret\"}".to_vec()), ..scratch.submit(LONG) }).unwrap();
    let (written, _) = runs.submit(Submit { kind: Kind::Sql, cache_key: None, ..scratch.submit(LONG) }).unwrap();
    until(&runs, &long.id, Status::Running);
    until(&runs, &written.id, Status::Running);
    let raw = std::fs::read(scratch.0.join("jobs.db")).unwrap();
    assert!(!raw.windows(6).any(|w| w == b"s3cret"), "the credential is not in the file in the clear");
    runs.shutdown(Duration::from_secs(10));
    assert_eq!(runs.get(&long.id).unwrap().unwrap().status, Status::Queued, "it waits for the next start");
    let lost = runs.get(&written.id).unwrap().unwrap();
    assert_eq!((lost.status, lost.reason.as_deref()), (Status::Failed, Some(reason::NODE_LOST)), "{lost:?}");

    let reopened = scratch.runs(2);
    let seen = Arc::new(std::sync::Mutex::new(None));
    let (file, saw) = (scratch.0.join("w.db"), seen.clone());
    reopened
        .resolve_with(Arc::new(move |_: &Record, secret: Option<Vec<u8>>| {
            *saw.lock().unwrap() = secret;
            Ok(Opened { open: open_sqlite(file.clone()), pool_key: None, close_first: None })
        }))
        .unwrap();
    let done = reopened.wait(&long.id, Duration::from_secs(60)).unwrap().unwrap();
    assert_eq!((done.status, done.attempts), (Status::Succeeded, 2), "{done:?}");
    assert_eq!(seen.lock().unwrap().as_deref(), Some(&b"{\"password\":\"s3cret\"}"[..]), "opened with its own credential");
    assert!(reopened.jobs().secret(&long.id).unwrap().is_none(), "a credential is kept no longer than its job");

    // Sealed under one key, it does not open under another.
    let other = Arc::new(Jobs::open(&scratch.0.join("jobs.db"), SecretKey::parse(&"cd".repeat(32)).unwrap()).unwrap());
    let sealed = Scratch::key().seal("r-x", b"tok").unwrap();
    assert!(other.key().open("r-x", &sealed).is_none());
    assert!(Scratch::key().open("r-y", &sealed).is_none(), "nor for another job");
    assert_eq!(Scratch::key().open("r-x", &sealed).as_deref(), Some(&b"tok"[..]));
}

/// A connection that counts how often one was opened, and can be told
/// to fail the next statement on whichever of them is asked.
struct Counted {
    fail_next: Arc<std::sync::atomic::AtomicBool>,
    /// Fail only after a while, as a statement that ran and failed does.
    slowly: Arc<std::sync::atomic::AtomicBool>,
}

impl zsql_datasource::Source for Counted {
    fn query(&mut self, _sql: &str, _max_rows: usize) -> zsql_datasource::Result<zsql_datasource::Rows> {
        if self.fail_next.swap(false, std::sync::atomic::Ordering::SeqCst) {
            if self.slowly.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(2_300));
            }
            return Err(zsql_datasource::Error::Query("wh".into(), "the connection was closed by the server".into()));
        }
        Ok(zsql_datasource::Rows { columns: vec!["n".into()], rows: vec![vec![Some("1".into())]] })
    }

    fn adapter(&self) -> &str {
        "counted"
    }
}

#[test]
fn a_connection_is_kept_for_the_next_run_under_its_key() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let scratch = Scratch::new("pool");
    let limits = Limits { beat: Duration::from_millis(20), pool_idle: Duration::from_millis(1500), pool_max: 2, ..Limits::of("node-a") };
    let runs = scratch.runs_with(limits);
    let (opened, fail_next, slowly) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
    let submit = |kind: Kind, key: Option<&str>, n: usize| {
        let (opened, fail_next, slowly) = (opened.clone(), fail_next.clone(), slowly.clone());
        Submit {
            kind,
            cache_key: None,
            pool_key: key.map(str::to_string),
            close_first: None,
            sample: None,
            open: Box::new(move |_| {
                opened.fetch_add(1, Ordering::SeqCst);
                Ok(Box::new(Counted { fail_next, slowly }) as Box<dyn zsql_datasource::Source>)
            }),
            ..scratch.submit(&format!("SELECT {n}"))
        }
    };
    let run = |kind: Kind, key: Option<&str>, n: usize| {
        let (record, _) = runs.submit(submit(kind, key, n)).unwrap();
        runs.wait(&record.id, Duration::from_secs(20)).unwrap().unwrap()
    };

    // Three runs under one key open one connection.
    for n in 0..3 {
        assert_eq!(run(Kind::Semantic, Some("wh/ada"), n).status, Status::Succeeded);
    }
    assert_eq!((opened.load(Ordering::SeqCst), runs.idle_connections()), (1, 1));
    // Another credential is another connection, and a run with no key
    // keeps none.
    run(Kind::Semantic, Some("wh/bo"), 3);
    run(Kind::Semantic, None, 4);
    assert_eq!((opened.load(Ordering::SeqCst), runs.idle_connections()), (3, 2));
    // One more than the pool holds, and the one unused longest is closed.
    run(Kind::Semantic, Some("wh/cy"), 5);
    assert_eq!(runs.idle_connections(), 2);
    run(Kind::Semantic, Some("wh/ada"), 6);
    assert_eq!(opened.load(Ordering::SeqCst), 5, "ada's had been closed to make room, so a new one was opened");

    // A kept connection that has gone stale: a read is asked again on a
    // new one, and nobody is told.
    fail_next.store(true, Ordering::SeqCst);
    let retried = run(Kind::Semantic, Some("wh/ada"), 7);
    assert_eq!((retried.status, opened.load(Ordering::SeqCst)), (Status::Succeeded, 6), "{retried:?}");
    // Nor is a read that failed after running a while: that was the
    // statement, a timeout or an error of its own, and running it again
    // would only wait and bill twice.
    slowly.store(true, Ordering::SeqCst);
    fail_next.store(true, Ordering::SeqCst);
    let ran_and_failed = run(Kind::Semantic, Some("wh/ada"), 70);
    assert_eq!((ran_and_failed.status, opened.load(Ordering::SeqCst)), (Status::Failed, 6), "{ran_and_failed:?}");
    slowly.store(false, Ordering::SeqCst);
    run(Kind::Semantic, Some("wh/ada"), 71);
    let opened_before = opened.load(Ordering::SeqCst);
    // A statement that may write is not: it may already have.
    fail_next.store(true, Ordering::SeqCst);
    let not_retried = run(Kind::Sql, Some("wh/ada"), 8);
    assert_eq!((not_retried.status, opened.load(Ordering::SeqCst)), (Status::Failed, opened_before), "{not_retried:?}");
    assert!(not_retried.error.unwrap().contains("closed by the server"));
    // A connection whose statement failed is not kept.
    let before = runs.idle_connections();
    fail_next.store(true, Ordering::SeqCst);
    assert_eq!(run(Kind::Sql, Some("wh/new"), 9).status, Status::Failed);
    assert_eq!(runs.idle_connections(), before);

    // Left unused, a connection is closed.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while runs.idle_connections() > 0 {
        assert!(std::time::Instant::now() < deadline, "idle connections were never closed");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A burst after a quiet moment: each run gets a seat of its own while
/// there are seats, and does not wait behind the one worker that
/// happened to be idle.
#[test]
fn a_burst_of_runs_each_takes_a_seat() {
    let scratch = Scratch::new("burst");
    let runs = scratch.runs(4);
    let (first, _) = runs.submit(scratch.submit("SELECT id FROM t WHERE id < 5")).unwrap();
    runs.wait(&first.id, Duration::from_secs(20)).unwrap();
    // One worker is now idle. Three long statements arrive together.
    let long = |n: u32| format!("WITH RECURSIVE c(x) AS (SELECT {n} UNION ALL SELECT x + 1 FROM c WHERE x < 4000000) SELECT x FROM c");
    let ids: Vec<String> = (1..=3).map(|n| runs.submit(scratch.submit(&long(n))).unwrap().0.id).collect();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        let running = ids.iter().filter(|id| runs.get(id).unwrap().unwrap().status == Status::Running).count();
        if running == 3 {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "only {running} of 3 were running at once, with four seats");
        std::thread::sleep(Duration::from_millis(10));
    }
    for id in &ids {
        runs.cancel(id).unwrap();
    }
}

/// Rows an earlier build kept, in a format this one does not read, are
/// no result: the record's rows are not found, the same question runs
/// again, and the directory is cleared away by the sweep.
#[test]
fn rows_an_earlier_build_kept_are_no_result() {
    let scratch = Scratch::new("earlier");
    let runs = scratch.runs(4);
    let sql = "SELECT id, name FROM t ORDER BY id";
    let (queued, _) = runs.submit(scratch.submit(sql)).unwrap();
    let done = runs.wait(&queued.id, Duration::from_secs(20)).unwrap().unwrap();
    assert_eq!(done.status, Status::Succeeded, "{done:?}");
    let dir = runs.rows(&done).unwrap();
    // What 0.7 left: an Arrow file, and nothing this build writes.
    for name in [zsql_exec::ROWS_FILE, zsql_exec::LAYOUT_FILE] {
        std::fs::remove_file(dir.join(name)).unwrap();
    }
    std::fs::write(dir.join("rows.arrow"), vec![0u8; 4096]).unwrap();

    let said = runs.rows(&done).unwrap_err().to_string();
    assert!(said.contains("an earlier build"), "{said}");
    let (again, how) = runs.submit(scratch.submit(sql)).unwrap();
    assert_eq!(how, How::Started, "the question runs again");
    assert_ne!(again.id, done.id);
    runs.wait(&again.id, Duration::from_secs(20)).unwrap().unwrap();
    runs.sweep().unwrap();
    assert!(!dir.exists(), "the earlier build's rows were cleared away");
    assert!(runs.rows(&runs.get(&again.id).unwrap().unwrap()).is_ok(), "and this build's are left");
}

/// A source that takes its time and pays no heed to a timeout.
struct Deaf(Duration);

impl zsql_datasource::Source for Deaf {
    fn query(&mut self, _sql: &str, _max_rows: usize) -> zsql_datasource::Result<zsql_datasource::Rows> {
        std::thread::sleep(self.0);
        Ok(zsql_datasource::Rows { columns: vec!["n".into()], rows: vec![vec![Some("1".into())]] })
    }

    fn adapter(&self) -> &str {
        "deaf"
    }
}

/// A run past its deadline ends there, as a timeout, even on a transport
/// that does not keep the timeout it was given: what it returns after is
/// not its answer.
#[test]
fn a_running_job_is_held_to_its_deadline_whatever_its_transport_does() {
    let scratch = Scratch::new("deaf");
    let runs = scratch.runs_with(Limits { concurrent: 2, beat: Duration::from_millis(50), ..Limits::of("node-a") });
    let (r, _) = runs
        .submit(Submit {
            timeout: Duration::from_millis(300),
            open: Box::new(|_| Ok(Box::new(Deaf(Duration::from_millis(1500))) as Box<dyn zsql_datasource::Source>)),
            ..scratch.submit("SELECT 1")
        })
        .unwrap();
    let done = runs.wait(&r.id, Duration::from_secs(10)).unwrap().unwrap();
    assert_eq!((done.status, done.reason.as_deref()), (Status::Failed, Some(reason::TIMEOUT)), "{done:?}");
    assert!(done.expires_at.is_none() && runs.rows(&done).is_err(), "nothing kept");
}

/// A job that ends while queued, by its deadline or a cancel, lets go of
/// what would have opened its datasource.
#[test]
fn a_job_that_ends_queued_lets_go_of_its_opener() {
    let scratch = Scratch::new("openers");
    let runs = scratch.runs_with(Limits { concurrent: 1, beat: Duration::from_millis(50), ..Limits::of("node-a") });
    let (long, _) = runs.submit(scratch.submit(LONG)).unwrap();
    until(&runs, &long.id, Status::Running);
    let (short, _) = runs.submit(Submit { timeout: Duration::from_millis(200), ..scratch.submit("SELECT 2") }).unwrap();
    let (waiting, _) = runs.submit(scratch.submit("SELECT 3")).unwrap();
    assert_eq!(runs.openers(), 2);
    assert_eq!(runs.wait(&short.id, Duration::from_secs(10)).unwrap().unwrap().reason.as_deref(), Some(reason::TIMEOUT));
    runs.cancel(&waiting.id).unwrap();
    assert_eq!(runs.openers(), 0, "neither keeps a credential in memory");
    runs.cancel(&long.id).unwrap();
}

/// A job recorded running here that no worker here runs (its last word
/// lost) is ended by the beat, and its datasource's seat freed.
#[test]
fn a_job_left_running_with_nothing_running_it_is_ended() {
    let scratch = Scratch::new("reap");
    let runs = scratch.runs_with(Limits {
        concurrent: 1,
        beat: Duration::from_millis(20),
        left_after: Duration::from_millis(200),
        ..Limits::of("node-a")
    });
    let (long, _) = runs.submit(scratch.submit(LONG)).unwrap();
    until(&runs, &long.id, Status::Running);
    let (orphan, _) = runs.submit(scratch.submit("SELECT 4")).unwrap();
    // Taken from under the worker, as a run whose worker is gone.
    assert_eq!(runs.jobs().claim(&["semantic"], "node-a", true).unwrap().map(|(id, _)| id), Some(orphan.id.clone()));
    let ended = runs.wait(&orphan.id, Duration::from_secs(10)).unwrap().unwrap();
    assert_eq!((ended.status, ended.reason.as_deref()), (Status::Failed, Some(reason::INTERNAL)), "{ended:?}");
    assert_eq!(runs.get(&long.id).unwrap().unwrap().status, Status::Running, "a job a worker holds is left alone");
    runs.cancel(&long.id).unwrap();
}

// --- samples ------------------------------------------------------

const VALUES: &str = "SELECT name, count(*) AS n FROM t GROUP BY name ORDER BY n DESC LIMIT 11";

fn sample_of(scratch: &Scratch, sql: &str, stale_ok: bool) -> Submit {
    Submit {
        kind: Kind::Sample,
        sample: Some(SampleAsk { origin: "request", expiry: zsql_semantic::SampleExpiry::DEFAULT, stale_ok }),
        ..scratch.submit(sql)
    }
}

/// A sample is a result under the key any run of its statement has: a
/// second request is answered by the first's rows and carries when
/// they were read, a run of the same text is answered by the sample,
/// and a fresh one reads again and takes the mark over.
#[test]
fn a_sample_is_a_result_found_by_the_key_of_its_statement() {
    let scratch = Scratch::new("sample");
    let runs = scratch.runs(4);
    let (first, how) = runs.submit(sample_of(&scratch, VALUES, false)).unwrap();
    assert_eq!((how, first.kind, first.origin.as_deref()), (How::Started, Kind::Sample, Some("request")));
    let done = runs.wait(&first.id, Duration::from_secs(20)).unwrap().unwrap();
    assert_eq!(done.status, Status::Succeeded, "{done:?}");
    assert!(done.sample, "what a sample job made is marked as it ends");

    let (hit, how) = runs.submit(sample_of(&scratch, VALUES, false)).unwrap();
    assert_eq!((how, &hit.id, &hit.finished_at), (How::Hit, &done.id, &done.finished_at), "the stored one, as old as its rows");
    let (run, how) = runs.submit(scratch.submit(VALUES)).unwrap();
    assert_eq!((how, &run.id), (How::Hit, &done.id), "a run of the same text is answered by the sample");

    let row = runs.jobs().row(&done.id).unwrap().unwrap();
    let key = done.cache_key.clone().unwrap();
    assert_eq!(
        (row.kind.as_str(), row.sample.as_deref(), row.origin.as_deref()),
        ("sample", Some(&*zsql_exec::sample_id(&key)), Some("request"))
    );
    assert!(zsql_exec::sample_id(&key).starts_with("s-") && zsql_exec::sample_id(&key).len() == 22);
    let filter = zsql_exec::JobFilter { kind: Some("sample".into()), origin: Some("request".into()), ..Default::default() };
    assert_eq!(runs.jobs().list(DEFAULT_ORG, &filter, None, 10).unwrap().len(), 1);
    let none = zsql_exec::JobFilter { origin: Some("presample".into()), ..Default::default() };
    assert!(runs.jobs().list(DEFAULT_ORG, &none, None, 10).unwrap().is_empty());

    let (fresh, how) = runs.submit(Submit { fresh: true, ..sample_of(&scratch, VALUES, false) }).unwrap();
    assert_eq!(how, How::Started, "fresh reads again whatever is there");
    let fresh = runs.wait(&fresh.id, Duration::from_secs(20)).unwrap().unwrap();
    assert!(fresh.sample && fresh.id != done.id);
    let found = runs.sample(&key).unwrap().unwrap();
    assert_eq!(found.id, fresh.id, "the newest is the sample");
    // The one it replaced gives the mark up, once the new one has landed.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while runs.get(&done.id).unwrap().unwrap().sample {
        assert!(std::time::Instant::now() < deadline, "the old sample kept its mark");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// And the other way: a result a run made answers a request for the
/// sample of the same statement, and is kept as one from then on.
#[test]
fn a_runs_result_answers_a_sample_and_becomes_one() {
    let scratch = Scratch::new("sample-from-run");
    let runs = scratch.runs(4);
    let (run, _) = runs.submit(scratch.submit(VALUES)).unwrap();
    let run = runs.wait(&run.id, Duration::from_secs(20)).unwrap().unwrap();
    assert!(!run.sample, "a run's result is not a sample until one reads it");
    let (hit, how) = runs.submit(sample_of(&scratch, VALUES, false)).unwrap();
    assert_eq!((how, &hit.id, &hit.finished_at, hit.sample), (How::Hit, &run.id, &run.finished_at, true));
    assert!(runs.get(&run.id).unwrap().unwrap().sample);
    let known = runs.jobs().sample_row(run.cache_key.as_deref().unwrap()).unwrap().unwrap();
    assert_eq!((known.project_uid.as_str(), known.reads, known.dropped_at), ("shop", 0, None));
    // A run made again takes the mark with it: the key has one sample.
    let (again, _) = runs.submit(Submit { fresh: true, ..scratch.submit(VALUES) }).unwrap();
    let again = runs.wait(&again.id, Duration::from_secs(20)).unwrap().unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while runs.sample(again.cache_key.as_deref().unwrap()).unwrap().is_none_or(|s| !(s.id == again.id && s.sample)) {
        assert!(std::time::Instant::now() < deadline, "the mark did not move to the newer result");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A request for a sample whose statement is already being read joins
/// that job, whatever kind of job it is, fresh or not.
#[test]
fn a_sample_joins_a_job_in_flight_for_its_statement() {
    let scratch = Scratch::new("sample-join");
    let runs = scratch.runs(4);
    let (first, how) = runs.submit(sample_of(&scratch, LONG, false)).unwrap();
    assert_eq!(how, How::Started);
    let (second, how) = runs.submit(sample_of(&scratch, LONG, false)).unwrap();
    assert_eq!((how, &second.id), (How::Attached, &first.id));
    let (fresh, how) = runs.submit(Submit { fresh: true, ..sample_of(&scratch, LONG, false) }).unwrap();
    assert_eq!((how, &fresh.id), (How::Attached, &first.id), "a fresh one joins too: that job is reading now");
    let (run, how) = runs.submit(scratch.submit(LONG)).unwrap();
    assert_eq!((how, &run.id), (How::Attached, &first.id), "and so does a run of the same text");
    assert_eq!(runs.jobs().list(DEFAULT_ORG, &zsql_exec::JobFilter::default(), None, 10).unwrap().len(), 1, "one job for all four");
    runs.cancel(&first.id).unwrap();
    until(&runs, &first.id, Status::Cancelled);
}

/// A sample that joins a run of its statement makes that run's result
/// the sample: kept past the run's `cache_ttl`, where the sweep would
/// have cleared it away from under whoever reads the sample next.
#[test]
fn a_run_a_sample_joined_makes_a_sample() {
    let scratch = Scratch::new("sample-joins-run");
    let runs = scratch.runs(1);
    let short = |s: Submit| Submit { cache_ttl: CacheTtl::For(Duration::from_secs(1)), ..s };
    let (long, _) = runs.submit(scratch.submit(LONG)).unwrap();
    until(&runs, &long.id, Status::Running);
    let (run, how) = runs.submit(short(scratch.submit(VALUES))).unwrap();
    assert_eq!((how, run.kind), (How::Started, Kind::Semantic));
    let (joined, how) = runs.submit(short(sample_of(&scratch, VALUES, false))).unwrap();
    assert_eq!((how, &joined.id), (How::Attached, &run.id));
    runs.cancel(&long.id).unwrap();
    let done = runs.wait(&run.id, Duration::from_secs(20)).unwrap().unwrap();
    assert_eq!((done.status, done.kind), (Status::Succeeded, Kind::Semantic), "{done:?}");
    assert!(done.sample, "the run's result is the sample the request asked for");
    let key = done.cache_key.clone().unwrap();
    assert!(runs.jobs().sample_row(&key).unwrap().is_some());
    std::thread::sleep(Duration::from_millis(2100));
    runs.sweep().unwrap();
    assert!(runs.rows(&done).is_ok(), "its rows outlive the run's cache_ttl");
    assert_eq!(runs.sample(&key).unwrap().map(|s| s.id), Some(done.id.clone()));
    // A run that nothing joined still goes at its cache_ttl.
    let (plain, _) = runs.submit(short(scratch.submit("SELECT id FROM t WHERE id < 5"))).unwrap();
    let plain = runs.wait(&plain.id, Duration::from_secs(20)).unwrap().unwrap();
    assert!(!plain.sample);
}

/// A sample job is read no further than the rows it was asked for,
/// whatever its statement returns; a run's row limit is its
/// statement's to keep, and cuts nothing here.
#[test]
fn a_sample_job_stops_at_its_row_limit() {
    let scratch = Scratch::new("sample-cap");
    let runs = scratch.runs(4);
    let all = "SELECT id, name FROM t ORDER BY id";
    let (cut, _) = runs.submit(Submit { row_limit: Some(12), ..sample_of(&scratch, all, false) }).unwrap();
    let cut = runs.wait(&cut.id, Duration::from_secs(20)).unwrap().unwrap();
    assert_eq!((cut.status, cut.row_count), (Status::Succeeded, Some(12)), "{cut:?}");
    let lines = zsql_exec::Lines::open(&runs.rows(&cut).unwrap()).unwrap();
    assert_eq!(lines.rows(), 12);
    // One that returns no more than its limit is whole.
    let few = "SELECT id FROM t WHERE id < 12 ORDER BY id";
    let (whole, _) = runs.submit(Submit { row_limit: Some(12), ..sample_of(&scratch, few, false) }).unwrap();
    assert_eq!(runs.wait(&whole.id, Duration::from_secs(20)).unwrap().unwrap().row_count, Some(12));
    let (run, _) = runs.submit(Submit { row_limit: Some(12), ..scratch.submit("SELECT id FROM t") }).unwrap();
    assert_eq!(runs.wait(&run.id, Duration::from_secs(20)).unwrap().unwrap().row_count, Some(5_000));
    // The connection a cut read was on still works for the next.
    let (next, _) = runs.submit(Submit { row_limit: Some(3), ..sample_of(&scratch, "SELECT name FROM t", false) }).unwrap();
    assert_eq!(runs.wait(&next.id, Duration::from_secs(20)).unwrap().unwrap().row_count, Some(3));
}

/// A job waiting behind others' goes no later than the most urgent
/// request that has joined it.
#[test]
fn joining_a_queued_job_hurries_it() {
    let scratch = Scratch::new("sample-hurry");
    let runs = scratch.runs(1);
    let (long, _) = runs.submit(scratch.submit(LONG)).unwrap();
    until(&runs, &long.id, Status::Running);
    let (queued, how) = runs.submit(Submit { priority: 2, ..sample_of(&scratch, VALUES, false) }).unwrap();
    assert_eq!(how, How::Started);
    // Background work that would go first, and takes a while.
    let other = format!("{LONG} LIMIT 3999999");
    let (other, _) = runs.submit(Submit { priority: 1, ..scratch.submit(&other) }).unwrap();
    // A reader joins the idle job: it now goes before the background one.
    let (joined, how) = runs.submit(sample_of(&scratch, VALUES, true)).unwrap();
    assert_eq!((how, &joined.id), (How::Attached, &queued.id));
    runs.cancel(&long.id).unwrap();
    let first = runs.wait(&queued.id, Duration::from_secs(20)).unwrap().unwrap();
    assert_eq!(first.status, Status::Succeeded, "{first:?}");
    assert_ne!(runs.get(&other.id).unwrap().unwrap().status, Status::Succeeded, "the joined job ran before the background one");
    runs.cancel(&other.id).unwrap();
}

/// A marked result outlives its `cache_ttl`: a run no longer finds it,
/// the sweep leaves its rows, and a sample read still does. An
/// unmarked one of the same age is cleared away.
#[test]
fn a_sample_outlives_its_cache_ttl() {
    let scratch = Scratch::new("sample-ttl");
    let runs = scratch.runs(4);
    let short = |s: Submit| Submit { cache_ttl: CacheTtl::For(Duration::from_secs(1)), ..s };
    let (kept, _) = runs.submit(short(sample_of(&scratch, VALUES, false))).unwrap();
    let kept = runs.wait(&kept.id, Duration::from_secs(20)).unwrap().unwrap();
    let (plain, _) = runs.submit(short(scratch.submit("SELECT id FROM t WHERE id < 9"))).unwrap();
    let plain = runs.wait(&plain.id, Duration::from_secs(20)).unwrap().unwrap();
    std::thread::sleep(Duration::from_millis(2100));
    runs.sweep().unwrap();
    assert!(runs.rows(&kept).is_ok(), "the sample's rows are still there");
    assert!(runs.rows(&plain).is_err(), "a run's rows of the same age are not");
    assert!(runs.jobs().cached(kept.cache_key.as_deref().unwrap()).unwrap().is_none(), "past its cache_ttl it answers no run");
    let (hit, how) = runs.submit(short(sample_of(&scratch, VALUES, false))).unwrap();
    assert_eq!((how, &hit.id), (How::Hit, &kept.id), "and still answers a sample");
    // Forgetting old jobs leaves a sample's job.
    assert_eq!(runs.jobs().prune(Duration::ZERO).unwrap(), 1);
    assert!(runs.get(&kept.id).unwrap().is_some() && runs.get(&plain.id).unwrap().is_none());
}

/// A sample a table change made dirty is stale, not gone: a run skips
/// it, a read that takes a stale one is answered by it, and a request
/// that wants a good one reads again.
#[test]
fn a_dirty_sample_is_still_found() {
    let scratch = Scratch::new("sample-dirty");
    let runs = scratch.runs(4);
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let told = seen.clone();
    runs.watch_results(Arc::new(move |ended: Option<&Record>| told.lock().unwrap().push(ended.and_then(|r| r.cache_key.clone()))));
    let (made, _) = runs.submit(sample_of(&scratch, VALUES, false)).unwrap();
    let made = runs.wait(&made.id, Duration::from_secs(20)).unwrap().unwrap();
    let key = made.cache_key.clone().unwrap();
    assert_eq!(runs.invalidate(DEFAULT_ORG, None, "wh", &["t".to_string()]).unwrap(), 1);
    runs.sweep().unwrap();
    let stale = runs.sample(&key).unwrap().expect("a dirty sample is still the sample");
    assert!(stale.dirty && stale.sample && runs.rows(&stale).is_ok());
    assert_eq!(runs.jobs().dirty_samples(DEFAULT_ORG, "wh", &["t".to_string()]).unwrap(), vec![key.clone()]);
    assert!(runs.jobs().cached(&key).unwrap().is_none(), "it answers no run");
    let (hit, how) = runs.submit(sample_of(&scratch, VALUES, true)).unwrap();
    assert_eq!((how, &hit.id), (How::Hit, &made.id));
    let (again, how) = runs.submit(sample_of(&scratch, VALUES, false)).unwrap();
    assert_eq!(how, How::Started, "a request that wants a good one reads again");
    runs.wait(&again.id, Duration::from_secs(20)).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let told = seen.lock().unwrap().clone();
        if told.iter().filter(|k| k.as_deref() == Some(key.as_str())).count() == 2 && told.contains(&None) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "the watcher was told of {told:?}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A sample is judged by the expiry it is asked under, from when its
/// rows were read; and one nobody reads is dropped: it loses its mark,
/// and its row remembers that the key once had a sample.
#[test]
fn a_sample_expires_by_who_asks_and_is_dropped_when_unread() {
    let scratch = Scratch::new("sample-expiry");
    let runs = scratch.runs(4);
    let (made, _) = runs.submit(sample_of(&scratch, VALUES, false)).unwrap();
    let made = runs.wait(&made.id, Duration::from_secs(20)).unwrap().unwrap();
    let key = made.cache_key.clone().unwrap();
    // Two hours old, as the file says.
    let db = rusqlite::Connection::open(scratch.0.join("jobs.db")).unwrap();
    db.busy_timeout(Duration::from_secs(10)).unwrap();
    db.execute("UPDATE jobs SET finished_at = finished_at - 7200000 WHERE id = ?1", [&made.id]).unwrap();
    let under = |expiry: &str| Submit {
        sample: Some(SampleAsk { origin: "request", expiry: zsql_semantic::SampleExpiry::parse(expiry).unwrap(), stale_ok: false }),
        ..sample_of(&scratch, VALUES, false)
    };
    let (hit, how) = runs.submit(under("3h")).unwrap();
    assert_eq!((how, &hit.id), (How::Hit, &made.id));
    let (hit, how) = runs.submit(under("never")).unwrap();
    assert_eq!((how, &hit.id), (How::Hit, &made.id));
    let (newer, how) = runs.submit(under("hourly")).unwrap();
    assert_eq!(how, How::Started, "older than an hour, it does not answer one who asks hourly");
    let newer = runs.wait(&newer.id, Duration::from_secs(20)).unwrap().unwrap();

    runs.jobs().note_reads(&[(key.clone(), zsql_exec::now_ms(), 3)]).unwrap();
    assert_eq!(runs.jobs().sample_row(&key).unwrap().unwrap().reads, 3);
    assert!(runs.jobs().drop_unread(zsql_exec::now_ms() - 60_000).unwrap().is_empty(), "read a moment ago");
    assert_eq!(runs.jobs().drop_unread(zsql_exec::now_ms() + 60_000).unwrap(), vec![key.clone()]);
    assert!(!runs.get(&newer.id).unwrap().unwrap().sample);
    let row = runs.jobs().sample_row(&key).unwrap().unwrap();
    assert!(row.dropped_at.is_some(), "{row:?}");
    assert!(runs.jobs().drop_unread(zsql_exec::now_ms() + 60_000).unwrap().is_empty(), "dropped once");
    // Sampled again, it is a sample again.
    let (back, how) = runs.submit(sample_of(&scratch, VALUES, false)).unwrap();
    assert_eq!((how, &back.id), (How::Hit, &newer.id), "its result still answers, and is marked again");
    assert_eq!(runs.jobs().sample_row(&key).unwrap().unwrap().dropped_at, None);
}
