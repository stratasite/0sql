//! Dimension samples through their routes: asked for by field, kept in
//! the result cache, and found again by the statement they were read
//! with.

use super::*;

/// A warehouse of orders: seven statuses, some rows with none.
pub(super) fn orders(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("zsqld-samples-{name}-{}-{}", std::process::id(), nanos()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("dw.duckdb");
    let db = ::duckdb::Connection::open(&path).unwrap();
    db.execute_batch(
        "CREATE TABLE orders (status VARCHAR, region VARCHAR, note VARCHAR, amount DECIMAL(12, 2));\
         INSERT INTO orders SELECT s, r, 'a note', 1.00 FROM (VALUES ('open', 4), ('paid', 3), ('shipped', 2), ('held', 1)) v(s, n), \
         range(n) t(i), (VALUES ('North'), ('South')) w(r);\
         INSERT INTO orders VALUES (NULL, 'North', 'no status', 2.00), (NULL, 'North', 'no status', 2.00), ('New York', 'East', 'x', 1.00);",
    )
    .unwrap();
    path
}

/// A project over [`orders`], its datasource deployed with the file:
/// `Status` and `Region` are sampled, `Note` is not. `keys` go on
/// `Status`, and `datasource` on the datasource's entry.
pub(super) fn project(uid: &str, file: &std::path::Path, keys: &str, datasource: &str) -> Vec<u8> {
    archive_of(&[
        ("project.yml".into(), format!("name: Orders\nuid: {uid}\nproduction_branch: main\n")),
        ("datasources.yml".into(), format!("dw:\n  name: Warehouse\n  adapter: duckdb\n  tier: hot\n  file: {}\n{datasource}", file.display())),
        (
            "models/tbl.orders.yml".into(),
            format!(
                "name: Orders\nphysical_name: orders\ndatasource: dw\ncost: 10\nfields:\n\
                 \x20 - type: dimension\n    name: Status\n    data_type: string\n    enable_sampling: true\n{keys}    expression:\n      sql: status\n\
                 \x20 - type: dimension\n    name: Region\n    data_type: string\n    enable_sampling: true\n    expression:\n      sql: region\n\
                 \x20 - type: dimension\n    name: Note\n    data_type: string\n    expression:\n      sql: note\n\
                 \x20 - type: measure\n    name: Amount\n    data_type: decimal\n    expression:\n      sql: sum(amount)\n"
            ),
        ),
    ])
}

const SHOP: &str = "shop";

/// A request names dimensions; each is answered by the sample there is
/// or a job that reads one, a field the model does not mark is refused
/// and the rest go ahead, and a second request finds what the first
/// made, as old as its rows.
#[tokio::test]
async fn samples_are_asked_for_by_field_and_found_again() {
    let s = server();
    let file = orders("ask");
    assert_eq!(s.deploy(SHOP, "main", project(SHOP, &file, "", "")).await.status, StatusCode::OK);
    let ask = format!("/projects/{SHOP}/branches/main/sample");

    let a = s.post(&ask, json!({ "fields": ["Status", "note"], "wait": 20 })).await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(a.body["status"], "succeeded", "{}", a.body);
    assert!(a.body["id"].as_str().unwrap().starts_with("g-"), "{}", a.body);
    let made = &a.body["samples"][0];
    assert_eq!((&made["field"], &made["how"], &made["status"]), (&json!("status"), &json!("started"), &json!("succeeded")), "{made}");
    assert_eq!(
        (&made["values"], &made["complete"]),
        (&json!(5), &json!(true)),
        "five statuses; the rows with none are not a value: {made}"
    );
    assert_eq!((&made["datasource"], &made["tables"]), (&json!("dw"), &json!(["orders"])), "{made}");
    assert!(made["sample"].as_str().unwrap().starts_with("s-") && made["sampled_at"].is_string(), "{made}");
    assert!(made.get("values_list").is_none() && made.get("rows").is_none(), "values are never in this answer: {made}");
    let refused = &a.body["samples"][1];
    assert_eq!((&refused["field"], &refused["status"]), (&json!("note"), &json!("refused")), "{refused}");
    assert_eq!(refused["why"], "sampling is not enabled for Note: set enable_sampling: true in the model");

    // The rows are a result like any other: the values and their
    // counts, most frequent first, as a hand-written query gives them.
    let job = made["job"].as_str().unwrap();
    let rows = s.get(&format!("/results/{job}")).await;
    assert_eq!(rows.body["type"], "sample", "{}", rows.body);
    let by_hand: Vec<(Option<String>, i64)> =
        [(None, 2), (Some("New York"), 1), (Some("held"), 2), (Some("open"), 8), (Some("paid"), 6), (Some("shipped"), 4)]
            .into_iter()
            .map(|(v, n)| (v.map(str::to_string), n))
            .collect();
    let mut ours: Vec<(Option<String>, i64)> =
        rows.body["rows"].as_array().unwrap().iter().map(|r| (r[0].as_str().map(str::to_string), r[1].as_i64().unwrap())).collect();
    let counts: Vec<i64> = ours.iter().map(|r| r.1).collect();
    assert!(counts.windows(2).all(|w| w[0] >= w[1]), "most frequent first: {counts:?}");
    let mut theirs = by_hand;
    ours.sort();
    theirs.sort();
    assert_eq!(ours, theirs);

    // Asked again: the stored one, its job and its time.
    let again = s.post(&ask, json!({ "fields": ["status"] })).await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    let hit = &again.body["samples"][0];
    assert_eq!(
        (&hit["how"], &hit["job"], &hit["sampled_at"], &hit["sample"]),
        (&json!("hit"), &made["job"], &made["sampled_at"], &made["sample"])
    );

    // A run that plans the same statement is answered by the sample.
    let run = s
        .post(
            &format!("/projects/{SHOP}/branches/main/run"),
            json!({ "expr": "\"Status\", calc(count(*), integer) as n desc, limit 1001" }),
        )
        .await;
    assert_eq!((run.status, &run.body["cache"], &run.body["id"]), (StatusCode::OK, &json!("hit"), &made["job"]), "{}", run.body);

    // Another size is another sample, and one too small to hold every
    // value says so.
    let small = s.post(&ask, json!({ "fields": ["Status"], "sample_size": 2, "wait": 20 })).await;
    let cut = &small.body["samples"][0];
    assert_eq!((&cut["how"], &cut["values"], &cut["complete"]), (&json!("started"), &json!(2), &json!(false)), "{cut}");
    assert_ne!(cut["sample"], made["sample"]);
    let own = s.post(&ask, json!({ "fields": ["Status"] })).await;
    assert_eq!(own.body["samples"][0]["sample"], made["sample"], "the override is not remembered");

    // Fresh reads again; two names for one field are one sample.
    let fresh = s.post(&ask, json!({ "fields": ["Status", "status"], "fresh": true, "wait": 20 })).await;
    let (one, two) = (&fresh.body["samples"][0], &fresh.body["samples"][1]);
    assert_eq!((&one["how"], &one["status"]), (&json!("started"), &json!("succeeded")), "{}", fresh.body);
    assert_ne!(one["job"], made["job"]);
    assert_eq!((&one["job"], &one["sample"]), (&two["job"], &two["sample"]));

    // What cannot be asked.
    let none = s.post(&ask, json!({ "fields": ["Note"] })).await;
    assert_eq!((none.status, none.class()), (StatusCode::BAD_REQUEST, "NotSampled"), "{}", none.body);
    assert_eq!(none.body["samples"][0]["status"], "refused", "{}", none.body);
    for (bad, why) in [
        (json!({ "fields": [] }), "between 1 and 200"),
        (json!({ "fields": ["Statu"] }), "no dimension is called"),
        (json!({ "fields": ["Amount"] }), "no dimension is called"),
        (json!({ "fields": ["Status"], "sample_size": 0 }), "sample_size"),
        (json!({ "fields": ["Status"], "expiry": "30m" }), "30mo"),
        (json!({ "fields": ["Status"], "wait": -1 }), "wait"),
    ] {
        let r = s.post(&ask, bad.clone()).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{bad}: {}", r.body);
        assert!(r.error().contains(why), "{bad}: {}", r.error());
    }
    assert_eq!(
        s.post(&format!("/projects/{SHOP}/branches/nope/sample"), json!({ "fields": ["Status"] })).await.status,
        StatusCode::NOT_FOUND
    );

    // An expiry on the request judges the stored sample: one made a
    // moment ago answers under any.
    let hourly = s.post(&ask, json!({ "fields": ["Status"], "expiry": "hourly" })).await;
    assert_eq!(hourly.body["samples"][0]["how"], "hit", "{}", hourly.body);

    // The jobs are jobs: listed by type and by what started them.
    let jobs = s.get("/jobs?type=sample").await;
    let listed = jobs.body["jobs"].as_array().unwrap();
    assert_eq!(listed.len(), 3, "the first, the small one and the fresh one: {}", jobs.body);
    assert!(listed.iter().all(|j| j["origin"] == "request" && j["sample"].as_str().unwrap().starts_with("s-")), "{}", jobs.body);
    assert_eq!(s.get("/jobs?type=sample&origin=read").await.body["jobs"], json!([]));
    assert_eq!(s.get("/jobs?origin=sometimes").await.status, StatusCode::BAD_REQUEST);
    assert_eq!(s.get("/jobs/summary?since=1h").await.body["sample"]["succeeded"], 3);
    let cancelled = s.post(&format!("/jobs/{}/cancel", a.body["id"].as_str().unwrap()), json!({})).await;
    assert!(cancelled.status.is_success(), "{}", cancelled.body);

    // And the request is in the log, under its own kind.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let r = s.get("/requests?limit=100").await;
        let kinds: Vec<&str> = r.body["requests"].as_array().unwrap().iter().filter_map(|r| r["kind"].as_str()).collect();
        if kinds.iter().filter(|k| **k == "sample").count() >= 5 {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "the sample requests were never logged: {}", r.body);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// A sample is its project's: every branch that plans the same
/// statement shares it, and another project, or another org, does not.
#[tokio::test]
async fn a_sample_is_shared_by_the_branches_of_one_project() {
    let s = server();
    let file = orders("shared");
    for (uid, branch) in [(SHOP, "main"), (SHOP, "dev"), ("other", "main")] {
        assert_eq!(s.deploy(uid, branch, project(uid, &file, "", "")).await.status, StatusCode::OK);
    }
    let made = s.post(&format!("/projects/{SHOP}/branches/main/sample"), json!({ "fields": ["Status"], "wait": 20 })).await;
    assert_eq!(made.body["samples"][0]["how"], "started", "{}", made.body);
    let dev = s.post(&format!("/projects/{SHOP}/branches/dev/sample"), json!({ "fields": ["Status"] })).await;
    assert_eq!(
        (&dev.body["samples"][0]["how"], &dev.body["samples"][0]["job"]),
        (&json!("hit"), &made.body["samples"][0]["job"]),
        "{}",
        dev.body
    );
    let other = s.post("/projects/other/branches/main/sample", json!({ "fields": ["Status"], "wait": 20 })).await;
    assert_eq!(other.body["samples"][0]["how"], "started", "another project does not share: {}", other.body);
    assert_ne!(other.body["samples"][0]["sample"], made.body["samples"][0]["sample"]);
}

/// A `sample_sql` is the statement, sent exactly as it was written:
/// its first column is the value, a second that is a number its count.
/// It is opened to read, so a statement that writes is refused; and a
/// server told not to run one says so.
#[tokio::test]
async fn a_sample_sql_is_run_exactly_as_written() {
    let s = server();
    let file = orders("own");
    let own = "    sample_sql: |\n      SELECT  upper(status) AS s,\n        count(*)  -- as written\n      FROM orders WHERE status <> 'held' GROUP BY 1 ORDER BY 1\n";
    assert_eq!(s.deploy(SHOP, "main", project(SHOP, &file, own, "")).await.status, StatusCode::OK);
    let ask = format!("/projects/{SHOP}/branches/main/sample");
    let a = s.post(&ask, json!({ "fields": ["Status"], "sample_size": 2, "wait": 20 })).await;
    let made = &a.body["samples"][0];
    assert_eq!(
        (&made["status"], &made["values"], &made["complete"]),
        (&json!("succeeded"), &json!(4), &json!(true)),
        "a size does not apply: {}",
        a.body
    );
    let job = s.get(&format!("/results/{}", made["job"].as_str().unwrap())).await;
    assert_eq!(
        job.body["sql"], "SELECT  upper(status) AS s,\n  count(*)  -- as written\nFROM orders WHERE status <> 'held' GROUP BY 1 ORDER BY 1",
        "as written, but for the space at its ends"
    );
    assert_eq!(job.body["rows"][0], json!(["NEW YORK", 1]), "in the statement's own order: {}", job.body);

    let writes = "    sample_sql: DELETE FROM orders\n";
    assert_eq!(s.deploy(SHOP, "main", project(SHOP, &file, writes, "")).await.status, StatusCode::OK);
    let refused = s.post(&ask, json!({ "fields": ["Status"], "wait": 20 })).await;
    let entry = &refused.body["samples"][0];
    assert_eq!(entry["status"], "failed", "{}", refused.body);
    let left = s
        .post(&format!("/projects/{SHOP}/branches/main/sql-exec"), json!({ "datasource": "dw", "sql": "SELECT count(*) FROM orders" }))
        .await;
    assert_eq!(left.body["rows"], json!([[23]]), "nothing was deleted: {}", left.body);
}
