//! `zsql sample` and `zsql values` against a server run from the same
//! binary: the CLI samples nothing itself. It asks a server to, lists
//! how the samples stand, and reads a page of values; with no server
//! it says so.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

fn zsql() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_zsql"));
    for (k, _) in std::env::vars() {
        if k.starts_with("ZSQL_") {
            cmd.env_remove(k);
        }
    }
    cmd
}

/// A running `zsql serve`, stopped when the test ends however it ends.
struct Server {
    child: Child,
    addr: String,
}

impl Server {
    fn start(project: &Path, home: &Path, data: &Path) -> Server {
        let mut child = zsql()
            .args(["serve", "--bind", "127.0.0.1:0", "--data-dir", data.to_str().unwrap()])
            .current_dir(project)
            .env("ZSQL_HOME", home)
            // What the test asks for is all that is sampled.
            .env("ZSQL_IDLE_WORK", "off")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("zsql starts");
        let mut reader = BufReader::new(child.stderr.take().unwrap());
        let mut seen = String::new();
        let addr = loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap() == 0 {
                panic!("the server ended before listening; it said:\n{seen}");
            }
            seen.push_str(&line);
            if let Some(rest) = line.trim().strip_prefix("zsqld: listening on http://") {
                break rest.to_string();
            }
        };
        // Drained, so a chatty server never fills the pipe and stalls.
        std::thread::spawn(move || {
            let mut rest = String::new();
            let _ = reader.read_to_string(&mut rest);
        });
        Server { child, addr }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn project(root: &Path) -> PathBuf {
    let project = root.join("shop");
    std::fs::create_dir_all(project.join("models")).unwrap();
    std::fs::write(project.join("project.yml"), "name: Shop\nuid: shop\nproduction_branch: main\n").unwrap();
    let db = project.join("shop.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, status TEXT, region TEXT, total NUMERIC);\
         INSERT INTO orders VALUES (1, 'paid', 'east', 10.5), (2, 'paid', 'east', 4.25), (3, 'paid', 'west', 7), (4, 'open', 'east', 1), \
         (5, 'parked', 'north', 2), (6, NULL, 'north', 2), (7, 'open', 'east', 3);",
    )
    .unwrap();
    std::fs::write(project.join("datasources.yml"), format!("local:\n  adapter: sqlite\n  tier: hot\n  file: {}\n", db.display())).unwrap();
    std::fs::write(
        project.join("models/tbl.orders.yml"),
        "name: Orders\nphysical_name: orders\ndatasource: local\ncost: 1\nfields:\n\
         - type: dimension\n  name: Status\n  data_type: string\n  enable_sampling: true\n  expression:\n    sql: status\n\
         - type: dimension\n  name: Region\n  data_type: string\n  enable_sampling: true\n  expression:\n    sql: region\n\
         - type: dimension\n  name: Note\n  data_type: string\n  expression:\n    sql: status\n\
         - type: measure\n  name: Total\n  data_type: decimal\n  expression:\n    sql: sum(total)\n",
    )
    .unwrap();
    project
}

#[test]
fn the_cli_asks_a_server_to_sample_and_reads_pages_of_values() {
    let root = std::env::temp_dir().join(format!("zsql-sample-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (home, data) = (root.join("home"), root.join("data"));
    std::fs::create_dir_all(&home).unwrap();
    let project = project(&root);
    let s = Server::start(&project, &home, &data);
    let run = |args: &[&str]| {
        let out = zsql()
            .args(args)
            .args(["-r", "--branch", "main"])
            .current_dir(&project)
            .env("ZSQL_HOME", &home)
            .env("ZSQL_SERVER", format!("http://{}", s.addr))
            .output()
            .unwrap();
        let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout).to_string(), String::from_utf8_lossy(&out.stderr).to_string());
        eprintln!("$ zsql {args:?}\n{stdout}{stderr}");
        (out.status.success(), stdout, stderr)
    };
    // The project is deployed once the server has read it.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !run(&["status"]).0 {
        assert!(std::time::Instant::now() < deadline, "the project was never deployed");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    // Nothing sampled yet: the list says so for each marked dimension.
    let (ok, out, err) = run(&["sample", "--status"]);
    assert!(ok, "{err}");
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 2, "Status and Region; Note is not marked: {out}");
    assert!(lines.iter().all(|l| l.contains("missing")), "{out}");

    // Sampled on request, a line a field; one the model does not mark
    // is refused and the other goes ahead.
    let (ok, out, err) = run(&["sample", "Status", "Note", "--wait", "20"]);
    assert!(ok, "{err}");
    assert!(
        out.lines().any(|l| l.starts_with("status") && l.contains("succeeded") && l.contains("started") && l.contains("3 values")),
        "{out}"
    );
    assert!(out.lines().any(|l| l.to_lowercase().starts_with("note") && l.contains("refused") && l.contains("enable_sampling")), "{out}");
    let (ok, out, _) = run(&["sample", "Status"]);
    assert!(ok && out.contains("hit"), "found again: {out}");
    let (ok, out, _) = run(&["sample", "--status"]);
    assert!(ok && out.lines().any(|l| l.starts_with("status") && l.contains("fresh")), "{out}");
    let (ok, _, err) = run(&["sample", "Note"]);
    assert!(!ok && err.contains("NotSampled"), "{err}");
    let (ok, _, err) = run(&["sample"]);
    assert!(!ok && err.contains("--status"), "{err}");

    // A page of values: most frequent first, searched, paged.
    let (ok, out, err) = run(&["values", "Status"]);
    assert!(ok, "{err}");
    let listed: Vec<&str> = out.lines().skip(1).map(|l| l.split_whitespace().next().unwrap()).collect();
    assert_eq!(listed, ["paid", "open", "parked"], "{out}");
    assert!(out.lines().next().unwrap().contains("1-3 of 3") && out.contains("every value"), "{out}");
    let (ok, out, _) = run(&["values", "Status", "p", "--prefix", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert!(ok);
    assert_eq!(v["values"], serde_json::json!([["paid", 3], ["parked", 1]]), "{v}");
    let (_, out, _) = run(&["values", "Status", "p", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["matched"], 3, "open holds a p too: {v}");
    let (_, out, _) = run(&["values", "Status", "--limit", "1", "--offset", "1", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!((&v["values"], &v["next_offset"]), (&serde_json::json!([["open", 2]]), &serde_json::json!(2)), "{v}");
    let (_, out, _) = run(&["values", "Status", "--limit", "1"]);
    assert!(out.contains("--offset 1"), "where the next page starts: {out}");

    // A dimension nobody sampled is sampled by the read.
    let (ok, out, err) = run(&["values", "Region"]);
    assert!(ok, "{err}");
    assert!(out.contains("east") && out.contains("north") && out.contains("west"), "{out}");
    let (ok, _, err) = run(&["values", "Note"]);
    assert!(!ok && err.contains("NotSampled"), "{err}");

    // Without a server there is nothing to read values from, or to
    // sample with.
    let here = |args: &[&str]| {
        let out = zsql().args(args).current_dir(&project).env("ZSQL_HOME", &home).output().unwrap();
        (out.status.success(), String::from_utf8_lossy(&out.stderr).to_string())
    };
    let (ok, err) = here(&["values", "Status"]);
    assert!(!ok && err.contains("a server samples"), "{err}");
    drop(s);
    let _ = std::fs::remove_dir_all(&root);
}
