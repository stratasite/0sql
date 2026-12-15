//! `zsql run` and `zsql results`, end to end on SQLite: a planned query
//! runs on the datasource the planner chose, its rows are kept under the
//! home directory, a second run is a hit and says so, --fresh runs again,
//! the cap cuts and says so, every format is explicit, and the stored
//! result is listed, shown, exported and removed.

use std::path::Path;
use std::process::Command;

fn zsql(home: &Path, project: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_zsql"));
    cmd.env("ZSQL_HOME", home).env_remove("ZSQL_SERVER").env_remove("ZSQL_RESULTS").env_remove("ZSQL_RESULTS_DIR");
    cmd.current_dir(project);
    cmd
}

fn run(cmd: &mut Command) -> (bool, String, String) {
    let out = cmd.output().unwrap();
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout).to_string(), String::from_utf8_lossy(&out.stderr).to_string());
    eprintln!("$ {:?}\n{stdout}{stderr}", cmd.get_args().collect::<Vec<_>>());
    (out.status.success(), stdout, stderr)
}

#[test]
fn a_query_runs_is_kept_and_answers_again_from_the_store() {
    let root = std::env::temp_dir().join(format!("zsql-run-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (home, project) = (root.join("home"), root.join("shop"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    assert!(run(zsql(&home, &project).args(["init", "--name", "Shop", "--uid", "shop"])).0);
    std::fs::write(project.join("datasources.yml"), "local:\n  adapter: sqlite\n  tier: hot\n  file: ./shop.db\n").unwrap();
    let db = rusqlite::Connection::open(project.join("shop.db")).unwrap();
    db.execute_batch(
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, status TEXT, region TEXT, total NUMERIC);\
         INSERT INTO orders VALUES (1, 'paid', 'east', 10.5), (2, 'paid', 'east', 4.25), (3, 'paid', 'west', 7), (4, 'open', 'east', 1), (5, NULL, 'north', 2);",
    )
    .unwrap();
    std::fs::create_dir_all(project.join("models/core")).unwrap();
    std::fs::write(
        project.join("models/core/tbl.orders.yml"),
        "name: Orders\nphysical_name: orders\ndatasource: local\ncost: 1\nfields:\n\
         - type: dimension\n  name: Status\n  data_type: string\n  expression:\n    sql: status\n\
         - type: dimension\n  name: Region\n  data_type: string\n  expression:\n    sql: region\n\
         - type: measure\n  name: Total\n  data_type: decimal\n  expression:\n    sql: sum(total)\n",
    )
    .unwrap();
    assert!(run(zsql(&home, &project).arg("check")).0, "the fixture model loads");

    // A first run goes to the warehouse and is kept.
    let (ok, out, err) = run(zsql(&home, &project).args(["run", "--expr", "status, total"]));
    assert!(ok, "{out}{err}");
    assert!(out.contains("Status") && out.contains("Total"), "a header: {out}");
    assert!(out.contains("paid") && out.contains("21.75"), "rows: {out}");
    assert!(out.contains('∅'), "a null status is shown as such: {out}");
    assert!(err.contains("3 rows (complete)") && err.contains("local (sqlite)"), "the footer: {err}");

    // What the plan warned of is said on stderr, a hit as well as a miss.
    for _ in 0..2 {
        let (ok, out, err) = run(zsql(&home, &project).args(["run", "--expr", "status, yoy(total)"]));
        assert!(ok, "{out}{err}");
        assert!(err.contains("warning: ") && err.contains("is NULL"), "{err}");
    }

    // The log is not the output. Unasked, a command logs nothing; asked,
    // it says what happened on stderr and prints exactly what it printed.
    assert!(!err.contains("zsql: "), "nothing was logged: {err}");
    let (ok, loud, log) = run(zsql(&home, &project).args(["-vv", "run", "--expr", "status, total"]));
    assert!(ok, "{loud}{log}");
    assert_eq!(loud, out, "the rows are the rows, logged or not");
    assert!(log.contains("zsql: debug: zsql_exec") && log.contains("answered from a stored result"), "{log}");
    assert!(log.contains("datasource=local"), "an event carries its fields: {log}");
    let (ok, _, log) = run(zsql(&home, &project).env("ZSQL_LOG", "zsql=debug").args(["run", "--expr", "status, total", "--fresh"]));
    assert!(ok, "{log}");
    assert!(log.contains("a datasource was opened") && log.contains("adapter=sqlite"), "{log}");
    assert!(log.contains("a statement ran") && log.contains("transport=native") && log.contains("rows=3"), "{log}");
    let (ok, _, log) =
        run(zsql(&home, &project).env("ZSQL_LOG", "zsql=debug").env("ZSQL_LOG_FORMAT", "json").args(["run", "--expr", "status, total"]));
    assert!(ok, "{log}");
    let event: serde_json::Value = log
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .find(|v: &serde_json::Value| v["target"].as_str().is_some_and(|t| t.starts_with("zsql_exec")))
        .expect("a JSON line from zsql_exec");
    assert_eq!((event["level"].as_str(), event["datasource"].as_str()), (Some("debug"), Some("local")), "{event}");
    // A level nobody could mean is refused, not read as silence.
    let refused = zsql(&home, &project).args(["--log", "inf", "check"]).output().unwrap();
    assert_eq!(refused.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("is not a log filter"), "{}", String::from_utf8_lossy(&refused.stderr));
    assert!(!err.contains("cached"), "{err}");
    let id = err.split(" · ").find(|p| p.trim().starts_with("r-")).map(|p| p.trim().to_string()).expect("an id in the footer");
    let results = home.join("results").join("shop");
    assert!(results.is_dir(), "kept under the home directory, outside the project");
    assert!(!project.join("results").exists());

    // The same question again is a hit, and says so.
    let (ok, out2, err) = run(zsql(&home, &project).args(["run", "--expr", "status, total"]));
    assert!(ok && out2 == out, "{out2}{err}");
    assert!(err.contains("cached") && err.contains("--fresh to run again") && err.contains(&id), "{err}");

    // --fresh runs again and replaces the result; the id stays, being the key's.
    let (ok, _, err) = run(zsql(&home, &project).args(["run", "--expr", "status, total", "--fresh"]));
    assert!(ok && err.contains("ran fresh") && !err.contains("cached"), "{err}");

    // --ttl is kept on the result, and a result older than a request's
    // TTL does not answer it; -1 never expires; a bad one is refused.
    let (ok, out, err) = run(zsql(&home, &project).args(["run", "--expr", "status, total", "--ttl", "30m", "--format", "json"]));
    assert!(ok, "{out}{err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["cache"]["hit"], true, "young enough for half an hour: {v}");
    let (ok, out, _) = run(zsql(&home, &project).args(["run", "--expr", "status, total", "--ttl", "-1", "--fresh", "--format", "json"]));
    assert!(ok);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["manifest"]["cache_ttl_secs"], -1, "{v}");
    std::thread::sleep(std::time::Duration::from_millis(2100));
    let (ok, _, err) = run(zsql(&home, &project).args(["run", "--expr", "status, total", "--ttl", "1s"]));
    assert!(ok && !err.contains("cached"), "two seconds old is too old for one: {err}");
    let (ok, _, err) = run(zsql(&home, &project).args(["run", "--expr", "status, total", "--ttl", "1.5h"]));
    assert!(!ok && err.contains("not a duration"), "{err}");
    // Back to the datasource's day, so what follows finds it stored.
    assert!(run(zsql(&home, &project).args(["run", "--expr", "status, total", "--fresh"])).0);

    // Another question is another result; a context is another key.
    let (ok, out, err) = run(zsql(&home, &project).args(["run", "--expr", "region, total"]));
    assert!(ok && out.contains("north") && !err.contains("cached"), "{out}{err}");

    // The cap cuts and says so; the user's own limit is the question's.
    let (ok, out, err) = run(zsql(&home, &project).env("ZSQL_RUN_CAP", "2").args(["run", "--expr", "region, total, status"]));
    assert!(ok, "{out}{err}");
    assert_eq!(out.lines().count(), 4, "header, rule, two rows: {out}");
    assert!(err.contains("2 of more") && err.contains("--all"), "{err}");
    assert!(err.contains("warning: cut at 2 rows"), "{err}");
    let (ok, out, err) = run(zsql(&home, &project).args(["run", "--expr", "region, total, limit 1"]));
    assert!(ok && out.lines().count() == 3 && err.contains("1 rows (your limit 1)"), "{out}{err}");
    let (ok, out, _) = run(zsql(&home, &project).args(["run", "--expr", "region, total", "--limit", "2", "--fresh"]));
    assert!(ok && out.lines().count() == 4, "{out}");

    // Every machine format is explicit.
    let (ok, out, _) = run(zsql(&home, &project).args(["run", "--expr", "status, total", "--format", "json"]));
    assert!(ok, "{out}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["cache"]["hit"], true);
    assert_eq!(v["manifest"]["rows"], 3);
    assert_eq!(v["manifest"]["complete"], true);
    assert_eq!(v["manifest"]["columns"][0]["data_type"], "string", "typed by the model");
    assert_eq!(v["manifest"]["columns"][1]["data_type"], "decimal");
    assert_eq!(v["manifest"]["lineage"]["tables"][0], "orders");
    assert_eq!(v["rows"].as_array().unwrap().len(), 3);
    let (ok, out, _) = run(zsql(&home, &project).args(["run", "--expr", "status, total", "--format", "jsonl"]));
    assert!(ok && out.lines().count() == 3 && out.lines().all(|l| l.starts_with('{')), "{out}");
    assert!(out.contains("\"Status\":null"), "null is null: {out}");
    let (ok, out, _) = run(zsql(&home, &project).args(["run", "--expr", "status, total", "--format", "csv"]));
    assert!(ok && out.starts_with("Status,Total\n") && out.lines().count() == 4, "{out}");
    assert!(out.contains("\n,2"), "null is empty: {out}");
    let csv = root.join("out.csv");
    let (ok, _, err) = run(zsql(&home, &project).args(["run", "--expr", "status, total", "--out", csv.to_str().unwrap()]));
    assert!(ok && err.contains("-> ") && std::fs::read_to_string(&csv).unwrap().starts_with("Status,Total"), "{err}");

    // What was kept: listed, shown, exported, the SQL, removed, purged.
    let (ok, out, err) = run(zsql(&home, &project).arg("results"));
    assert!(ok, "{out}{err}");
    assert!(out.contains(&id) && out.contains("status, total") && out.contains("region, total"), "{out}");
    assert!(err.contains("results under"), "{err}");
    let (ok, out, err) = run(zsql(&home, &project).args(["results", "show", &id, "--head", "1"]));
    assert!(ok && out.lines().count() == 3 && err.contains("1 shown"), "{out}{err}");
    let (ok, out, _) = run(zsql(&home, &project).args(["results", "show", &id[..15], "--format", "jsonl", "--offset", "2"]));
    assert!(ok && out.lines().count() == 1, "a prefix finds it, the offset skips: {out}");
    let (ok, out, _) = run(zsql(&home, &project).args(["results", "sql", &id]));
    assert!(ok && out.to_uppercase().contains("SELECT") && out.contains("LIMIT 10001"), "the cap went into the statement: {out}");
    let exported = root.join("exported.json");
    let (ok, _, err) = run(zsql(&home, &project).args(["results", "export", &id, "--out", exported.to_str().unwrap()]));
    assert!(ok && err.contains("3 rows ->"), "{err}");
    let (ok, _, err) = run(zsql(&home, &project).args(["results", "rm", &id]));
    assert!(ok && err.contains("removed"), "{err}");
    let (ok, _, err) = run(zsql(&home, &project).args(["results", "show", &id]));
    assert!(!ok && err.contains("no result"), "{err}");
    let (ok, _, err) = run(zsql(&home, &project).args(["results", "purge", "--yes"]));
    assert!(ok && err.contains("purged"), "{err}");
    let (ok, out, _) = run(zsql(&home, &project).arg("results"));
    assert!(ok && out.contains("no results"), "{out}");

    // Nothing kept when told so; a datasource with cache_ttl 0 keeps nothing either.
    let (ok, _, err) = run(zsql(&home, &project).env("ZSQL_RESULTS", "off").args(["run", "--expr", "status, total"]));
    assert!(ok && err.contains("not kept"), "{err}");
    assert!(run(zsql(&home, &project).env("ZSQL_RESULTS", "off").arg("results")).2.contains("ZSQL_RESULTS=off"));
    std::fs::write(project.join("datasources.yml"), "local:\n  adapter: sqlite\n  tier: hot\n  file: ./shop.db\n  cache_ttl: 0\n").unwrap();
    assert!(run(zsql(&home, &project).args(["run", "--expr", "status, total"])).0);
    let (ok, _, err) = run(zsql(&home, &project).args(["run", "--expr", "status, total"]));
    assert!(ok && !err.contains("cached"), "a zero TTL is never a hit: {err}");

    // The repl runs the same way, with .run and .results, and .run! runs fresh.
    std::fs::write(project.join("datasources.yml"), "local:\n  adapter: sqlite\n  tier: hot\n  file: ./shop.db\n").unwrap();
    let mut repl = zsql(&home, &project);
    repl.arg("repl");
    repl.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let mut child = repl.spawn().unwrap();
    use std::io::Write as _;
    child.stdin.take().unwrap().write_all(b".run status, total\n.run status, total\n.run! status, total\n.results\n.run\n.quit\n").unwrap();
    let out = child.wait_with_output().unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    eprintln!("{text}");
    assert!(out.status.success(), "{text}");
    assert!(text.contains("21.75"), "rows in the repl: {text}");
    assert!(text.matches("rows (complete)").count() >= 3, "{text}");
    assert!(text.contains("cached") && text.contains("ran fresh"), "a hit, then fresh: {text}");
    assert!(text.contains("status, total") && text.contains("results under"), ".results lists: {text}");
    assert!(text.contains("usage: .run"), "{text}");

    // Remote is refused: the credentials are here.
    let (ok, _, err) = run(zsql(&home, &project).args(["run", "-r", "--expr", "status, total"]));
    assert!(!ok && err.contains("unexpected argument '-r'"), "no such flag on run: {err}");
    // The line is positional; --expr is the same thing.
    let (ok, out, _) = run(zsql(&home, &project).args(["run", "status,", "total", "--format", "csv"]));
    assert!(ok && out.starts_with("Status,Total\n"), "{out}");
    let (ok, _, err) = run(zsql(&home, &project).args(["run", "--expr", "status, total", "--out", "x.parquet"]));
    assert!(!ok && err.contains("say --format for this extension"), "{err}");

    // A datasource that keeps nothing refuses --ttl that would keep,
    // runs with --ttl 0, and a datasources.yml that does not read says so.
    std::fs::write(project.join("datasources.yml"), "local:\n  adapter: sqlite\n  tier: hot\n  file: ./shop.db\n  cache_ttl: 0\n").unwrap();
    let (ok, _, err) = run(zsql(&home, &project).args(["run", "--expr", "status, total", "--ttl", "1h"]));
    assert!(!ok && err.contains("datasource local keeps no results"), "{err}");
    let (ok, _, err) = run(zsql(&home, &project).args(["run", "--expr", "status, total", "--ttl", "0"]));
    assert!(ok && !err.contains("cached"), "{err}");
    std::fs::write(project.join("datasources.yml"), "local:\n  adapter: sqlite\n  tier: hot\n  file: ./shop.db\n  cache_ttl: soon\n")
        .unwrap();
    let (ok, _, err) = run(zsql(&home, &project).args(["run", "--expr", "status, total"]));
    assert!(!ok && err.contains("not a duration"), "{err}");
}

/// A cached result must belong to the database it came from. The key once
/// took the first of five fields for a connection's identity, and a file
/// datasource has none of them, so two SQLite files behind one datasource
/// key contributed nothing to tell them apart: the second project was
/// answered with the first one's rows. Same project uid, same datasource
/// key, same relative path, same query, different data.
#[test]
fn two_databases_at_one_path_do_not_share_a_cached_result() {
    let root = std::env::temp_dir().join(format!("zsql-run-identity-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();

    // Two projects, identical in every way the key used to look at, each
    // with its own database reached by the same relative path.
    let make = |name: &str, rows: &str| {
        let project = root.join(name);
        std::fs::create_dir_all(&project).unwrap();
        assert!(run(zsql(&home, &project).args(["init", "--name", "Shop", "--uid", "shop"])).0);
        std::fs::write(project.join("datasources.yml"), "local:\n  adapter: sqlite\n  tier: hot\n  file: ./shop.db\n").unwrap();
        let db = rusqlite::Connection::open(project.join("shop.db")).unwrap();
        db.execute_batch(&format!("CREATE TABLE sales (region TEXT, amount NUMERIC); INSERT INTO sales VALUES {rows};")).unwrap();
        drop(db);
        assert!(run(zsql(&home, &project).args(["catalog", "read", "--all"])).0);
        assert!(run(zsql(&home, &project).args(["generate", "sales"])).0);
        project
    };
    let one = make("one", "('north', 10.5)");
    let two = make("two", "('north', 10.5), ('north', 2)");

    // The first answers for itself, and is kept.
    let (ok, out, _) = run(zsql(&home, &one).args(["run", "region, amount", "--format", "csv"]));
    assert!(ok, "{out}");
    assert!(out.contains("north,10.5"), "the first database's total:\n{out}");

    // The second must not be answered with the first's rows.
    let (ok, out, _) = run(zsql(&home, &two).args(["run", "region, amount", "--format", "csv"]));
    assert!(ok, "{out}");
    assert!(out.contains("north,12.5"), "the second database's own total, not the first's:\n{out}");
    assert!(!out.contains("north,10.5"), "{out}");

    // And each still answers from the store on a second run: the fix
    // tells the two apart, it does not stop either being cached. The
    // footer that says so rides with the default format.
    let (ok, out, err) = run(zsql(&home, &two).args(["run", "region, amount"]));
    assert!(ok && out.contains("12.5"), "{out}{err}");
    assert!(err.contains("cached"), "a second run is a hit: {err}");
    let _ = std::fs::remove_dir_all(&root);
}
