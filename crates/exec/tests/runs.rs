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
use zsql_exec::{reason, run_cache_key, How, Jobs, Kind, Limits, Opened, Record, Runs, SecretKey, Status, Submit, DEFAULT_ORG};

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
