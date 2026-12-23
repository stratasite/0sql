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
         INSERT INTO orders VALUES (NULL, 'North', 'no status', 2.00), (NULL, 'North', 'no status', 2.00), ('New York', 'East', 'x', 1.00);\
         CREATE TABLE stores (city VARCHAR); INSERT INTO stores VALUES ('Lyon'), ('Lyon'), ('Turin');",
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
            json!({ "expr": "\"Status\", calc(count(*), integer) as n desc, limit 1002" }),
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

/// A `sample_sql` is the statement, under the sample's own row limit
/// in place of any it wrote: its first column is the value, a second
/// that is a number its count, and it is cut at its size like any
/// sample. It is opened to read, so a statement that writes is
/// refused; and a server told not to run one says so.
#[tokio::test]
async fn a_sample_sql_is_limited_to_the_sample_size() {
    let s = server();
    let file = orders("own");
    let own = "    sample_size: 3\n    sample_sql: |\n      SELECT  upper(status) AS s,\n        count(*)  -- theirs\n      FROM orders WHERE status <> 'held' GROUP BY 1 ORDER BY 1 LIMIT 50000;\n";
    assert_eq!(s.deploy(SHOP, "main", project(SHOP, &file, own, "")).await.status, StatusCode::OK);
    let ask = format!("/projects/{SHOP}/branches/main/sample");
    let theirs = "SELECT  upper(status) AS s,\n  count(*)  -- theirs\nFROM orders WHERE status <> 'held' GROUP BY 1 ORDER BY 1 LIMIT";

    // Four values at the field's size of three: cut, and it says so.
    let a = s.post(&ask, json!({ "fields": ["Status"], "wait": 20 })).await;
    let made = &a.body["samples"][0];
    assert_eq!((&made["status"], &made["values"], &made["complete"]), (&json!("succeeded"), &json!(3), &json!(false)), "{}", a.body);
    let job = s.get(&format!("/results/{}", made["job"].as_str().unwrap())).await;
    assert_eq!(job.body["sql"], json!(format!("{theirs} 5")), "its limit is the sample's, a row for the cut and one for a null group");
    assert_eq!(job.body["rows"].as_array().unwrap().len(), 4, "{}", job.body);
    assert_eq!(job.body["rows"][0], json!(["NEW YORK", 1]), "in the statement's own order: {}", job.body);
    let page = s.get(&format!("/projects/{SHOP}/branches/main/values/Status")).await;
    assert_eq!(names(&page), ["NEW YORK", "OPEN", "PAID"], "{}", page.body);
    assert_eq!(
        (&page.body["sample_size"], &page.body["own_sql"], &page.body["complete"], &page.body["distinct"]),
        (&json!(3), &json!(true), &json!(false), &Value::Null),
        "{}",
        page.body
    );

    // A request's size is another statement, larger than theirs or
    // smaller; at four it holds every value and knows it.
    let whole = s.post(&ask, json!({ "fields": ["Status"], "sample_size": 4, "wait": 20 })).await;
    let made = &whole.body["samples"][0];
    assert_eq!((&made["values"], &made["complete"], &made["how"]), (&json!(4), &json!(true), &json!("started")), "{}", whole.body);
    assert_eq!(s.get(&format!("/results/{}", made["job"].as_str().unwrap())).await.body["sql"], json!(format!("{theirs} 6")));
    let one = s.post(&ask, json!({ "fields": ["Status"], "sample_size": 1, "wait": 20 })).await;
    assert_eq!((&one.body["samples"][0]["values"], &one.body["samples"][0]["complete"]), (&json!(1), &json!(false)), "{}", one.body);
    let over = s.post(&ask, json!({ "fields": ["Status"], "sample_size": 20_001 })).await;
    assert_eq!(over.status, StatusCode::BAD_REQUEST, "never more than 20,000 unless the server says: {}", over.body);
    assert!(over.body.to_string().contains("ZSQL_SAMPLE_SIZE_MAX"), "{}", over.body);

    // One with no limit of its own is given the sample's.
    let bare = "    sample_size: 2\n    sample_sql: SELECT DISTINCT region FROM orders ORDER BY 1\n";
    assert_eq!(s.deploy(SHOP, "main", project(SHOP, &file, bare, "")).await.status, StatusCode::OK);
    let a = s.post(&ask, json!({ "fields": ["Status"], "wait": 20 })).await;
    let made = &a.body["samples"][0];
    assert_eq!((&made["values"], &made["complete"]), (&json!(2), &json!(false)), "{}", a.body);
    let job = s.get(&format!("/results/{}", made["job"].as_str().unwrap())).await;
    assert_eq!(job.body["sql"], "SELECT DISTINCT region FROM orders ORDER BY 1\nLIMIT 4");
    assert_eq!(job.body["rows"], json!([["East"], ["North"], ["South"]]), "{}", job.body);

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

/// A server whose samples are held under `settings`.
fn server_sampling(settings: crate::samples::SampleSettings) -> Server {
    let data_dir = std::env::temp_dir().join(format!("zsqld-tests-{}-{}", std::process::id(), nanos()));
    std::fs::create_dir_all(&data_dir).unwrap();
    let app = app_sampling(&data_dir, &crate::RunLimits::default(), settings);
    Server { router: router(app.clone()), app, data_dir }
}

async fn sampled(s: &Server, body: Value) -> Answer {
    let a = s.post(&format!("/projects/{SHOP}/branches/main/sample"), body).await;
    assert_eq!((a.status, &a.body["status"]), (StatusCode::OK, &json!("succeeded")), "{}", a.body);
    a
}

/// A server's ceiling on a sample's size is its own to set: a field
/// above it deploys, with a warning, and is sampled at the ceiling, its
/// answers saying so; a request above it is refused, by the sample and
/// by a read of values alike.
#[tokio::test]
async fn a_server_sets_the_most_a_sample_holds() {
    let s = server_sampling(crate::samples::SampleSettings { size_max: 2, ..Default::default() });
    let file = orders("ceiling");
    let deployed = s.deploy(SHOP, "main", project(SHOP, &file, "    sample_size: 3\n", "")).await;
    assert_eq!(deployed.status, StatusCode::OK, "{}", deployed.body);
    let said = deployed.body["warnings"].to_string();
    assert!(said.contains("sample_size 3") && said.contains("ZSQL_SAMPLE_SIZE_MAX"), "the deploy warns: {}", deployed.body);

    let a = sampled(&s, json!({ "fields": ["Status"], "wait": 20 })).await;
    let made = &a.body["samples"][0];
    assert_eq!((&made["values"], &made["warnings"][0]["code"]), (&json!(2), &json!("sample_size_capped")), "{}", a.body);
    let page = s.get(&format!("/projects/{SHOP}/branches/main/values/Status")).await;
    assert_eq!((page.status, &page.body["sample_size"]), (StatusCode::OK, &json!(2)), "{}", page.body);
    assert_eq!(page.body["warnings"][0]["code"], "sample_size_capped", "{}", page.body);
    assert_eq!(names(&page).len(), 2, "{}", page.body);

    // Asked for: at the ceiling is no warning, past it a refusal.
    let at = sampled(&s, json!({ "fields": ["Status"], "sample_size": 2, "wait": 20 })).await;
    assert!(at.body["samples"][0].get("warnings").is_none(), "{}", at.body);
    for (path, body) in [
        (format!("/projects/{SHOP}/branches/main/sample"), Some(json!({ "fields": ["Status"], "sample_size": 3 }))),
        (format!("/projects/{SHOP}/branches/main/values/Status?sample_size=3"), None),
    ] {
        let over = match body {
            Some(body) => s.post(&path, body).await,
            None => s.get(&path).await,
        };
        assert_eq!(over.status, StatusCode::BAD_REQUEST, "{path}: {}", over.body);
        assert!(over.body.to_string().contains("between 1 and 2"), "{path}: {}", over.body);
    }
}

/// What `values` holds, as the names in order.
fn names(a: &Answer) -> Vec<String> {
    a.body["values"]
        .as_array()
        .unwrap_or_else(|| panic!("no values: {}", a.body))
        .iter()
        .map(|v| v[0].as_str().unwrap().to_string())
        .collect()
}

/// A read is always a page: of the sample in its own order, or of what
/// a term keeps, best match first; with what the rows say of the
/// column, an `ETag`, and gzip to a reader that takes it.
#[tokio::test]
async fn values_are_read_a_page_at_a_time() {
    let s = server();
    let file = orders("read");
    assert_eq!(s.deploy(SHOP, "main", project(SHOP, &file, "", "")).await.status, StatusCode::OK);
    let base = format!("/projects/{SHOP}/branches/main/values");
    sampled(&s, json!({ "fields": ["Status"], "wait": 20 })).await;

    let a = s.get(&format!("{base}/Status")).await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(a.body["values"], json!([["open", 8], ["paid", 6], ["shipped", 4], ["held", 2], ["New York", 1]]), "{}", a.body);
    assert_eq!((&a.body["field"], &a.body["name"], &a.body["status"]), (&json!("status"), &json!("Status"), &json!("fresh")));
    assert_eq!(
        (&a.body["complete"], &a.body["distinct"], &a.body["nulls"], &a.body["rows"]),
        (&json!(true), &json!(5), &json!(2), &json!(21))
    );
    assert_eq!(
        (&a.body["total"], &a.body["matched"], &a.body["offset"], &a.body["limit"], &a.body["next_offset"]),
        (&json!(5), &json!(5), &json!(0), &json!(100), &Value::Null)
    );
    assert_eq!(
        (&a.body["datasource"], &a.body["tables"], &a.body["sample_size"], &a.body["own_sql"]),
        (&json!("dw"), &json!(["orders"]), &json!(1000), &json!(false))
    );
    assert!(a.body["sample"].as_str().unwrap().starts_with("s-") && a.body.get("stale_because").is_none(), "{}", a.body);
    let (sampled_at, expires_at) = (a.body["sampled_at"].as_str().unwrap(), a.body["expires_at"].as_str().unwrap());
    let secs = |t: &str| zsql_exec::parse_rfc3339(t).unwrap();
    assert_eq!(secs(expires_at) - secs(sampled_at), 7 * 86_400, "a week from when the rows were read, unless said");

    // By uid, by name in any case, by a part of either that is one
    // dimension's alone.
    for dim in ["status", "STATUS", "stat"] {
        assert_eq!(s.get(&format!("{base}/{dim}")).await.body["values"], a.body["values"], "{dim}");
    }

    // Pages cover the sample once, in its order.
    let mut seen = Vec::new();
    let mut offset = Some(0);
    while let Some(at) = offset {
        let page = s.get(&format!("{base}/Status?limit=2&offset={at}")).await;
        assert_eq!((page.status, &page.body["limit"], &page.body["total"]), (StatusCode::OK, &json!(2), &json!(5)), "{}", page.body);
        seen.extend(names(&page));
        offset = page.body["next_offset"].as_u64();
    }
    assert_eq!(seen, ["open", "paid", "shipped", "held", "New York"]);
    let past = s.get(&format!("{base}/Status?offset=99")).await;
    assert_eq!((&past.body["values"], &past.body["next_offset"]), (&json!([]), &Value::Null), "{}", past.body);

    // A term keeps what holds it, the best match first.
    let o = s.get(&format!("{base}/Status?q=O")).await;
    assert_eq!((names(&o), &o.body["matched"], &o.body["total"]), (vec!["open".to_string(), "New York".to_string()], &json!(2), &json!(5)));
    assert_eq!(names(&s.get(&format!("{base}/Status?q=york")).await), ["New York"], "a word that starts with it");
    assert_eq!(names(&s.get(&format!("{base}/Status?q=s&match=prefix")).await), ["shipped"]);
    assert_eq!(names(&s.get(&format!("{base}/Status?q=p&limit=1")).await), ["paid"]);
    assert_eq!(s.get(&format!("{base}/Status?q=p&limit=1")).await.body["next_offset"], 1, "open and shipped hold a p too");
    assert_eq!(s.get(&format!("{base}/Status?q=zzz")).await.body["values"], json!([]));

    // An ETag on every answer, and nothing sent to a reader that has it.
    let etag = a.headers["etag"].to_str().unwrap().to_string();
    let same = s.send(Method::GET, &format!("{base}/Status"), &[("if-none-match", &etag)], None).await;
    assert_eq!((same.status, same.raw.len()), (StatusCode::NOT_MODIFIED, 0));
    assert_ne!(s.get(&format!("{base}/Status?limit=2")).await.headers["etag"], a.headers["etag"], "another page is another thing");

    // Gzip to a reader that takes it: the same body.
    let zipped = s.send(Method::GET, &format!("{base}/Status"), &[("accept-encoding", "gzip")], None).await;
    assert_eq!(zipped.headers["content-encoding"], "gzip");
    let mut plain = Vec::new();
    std::io::Read::read_to_end(&mut flate2::read::MultiGzDecoder::new(&zipped.raw[..]), &mut plain).unwrap();
    assert_eq!(plain, a.raw);

    // What is not a read of a sample.
    for (path, status, class) in [
        ("Note", StatusCode::NOT_FOUND, "NotSampled"),
        ("nothing-like-it", StatusCode::NOT_FOUND, "NotFound"),
        ("t", StatusCode::BAD_REQUEST, "Ambiguous"),
        ("Status?limit=0", StatusCode::BAD_REQUEST, "Invalid"),
        ("Status?limit=10001", StatusCode::BAD_REQUEST, "Invalid"),
        ("Status?match=fuzzy", StatusCode::BAD_REQUEST, "Invalid"),
        ("Status?expiry=30m", StatusCode::BAD_REQUEST, "Invalid"),
        ("Status?sample_size=0", StatusCode::BAD_REQUEST, "Invalid"),
    ] {
        let r = s.get(&format!("{base}/{path}")).await;
        assert_eq!((r.status, r.class()), (status, class), "{path}: {}", r.body);
    }
    assert_eq!(s.get(&format!("{base}/Note")).await.error(), "sampling is not enabled for Note: set enable_sampling: true in the model");

    // The expiry a reader asks under is the one it is judged by.
    assert_eq!(s.get(&format!("{base}/Status?expiry=never")).await.body["expires_at"], Value::Null);

    // The sample at another size is another sample.
    sampled(&s, json!({ "fields": ["Status"], "sample_size": 2, "wait": 20 })).await;
    let small = s.get(&format!("{base}/Status?sample_size=2")).await;
    assert_eq!(
        (names(&small), &small.body["complete"], &small.body["distinct"]),
        (vec!["open".to_string(), "paid".to_string()], &json!(false), &Value::Null),
        "{}",
        small.body
    );
    // The fourth row read is a tie at two between the null group and
    // `held`, and ties are the warehouse's to break: the null group is
    // either seen, and counted, or not seen, and unknown.
    assert!(small.body["nulls"].is_null() || small.body["nulls"] == 2, "{}", small.body);
    assert_eq!(small.body["rows"], 14, "the rows its two values account for");
    assert_ne!(small.body["sample"], a.body["sample"]);

    // The MCP tool reads the same sample.
    let tool = s.tool(&[], "values", json!({ "project": SHOP, "dimension": "Status", "q": "pai" })).await;
    assert_eq!(tool.body["result"]["structuredContent"]["values"], json!([["paid", 6]]), "{}", tool.body);
}

/// Samples in memory stay under their cap: the one read longest ago is
/// let go, read again from its result when it is next asked for, and
/// an answer being written when its rows are let go is still whole.
#[tokio::test]
async fn samples_in_memory_stay_under_a_cap() {
    let base = format!("/projects/{SHOP}/branches/main/values");
    let loaded = |s: &Server| crate::samples::Samples::status(&s.app.samples);
    // What each takes, from a server with room for both.
    let roomy = server();
    let file = orders("sizes");
    assert_eq!(roomy.deploy(SHOP, "main", project(SHOP, &file, "", "")).await.status, StatusCode::OK);
    sampled(&roomy, json!({ "fields": ["Status", "Region"], "wait": 20 })).await;
    assert_eq!(roomy.get(&format!("{base}/Status")).await.status, StatusCode::OK);
    let status_bytes = loaded(&roomy)["bytes"].as_u64().unwrap();
    assert_eq!(roomy.get(&format!("{base}/Region")).await.status, StatusCode::OK);
    let both = loaded(&roomy)["bytes"].as_u64().unwrap();
    assert_eq!((&loaded(&roomy)["loaded"], &loaded(&roomy)["evictions"]), (&json!(2), &json!(0)), "{}", loaded(&roomy));
    assert!(status_bytes > 0 && both > status_bytes);

    // Room for either, not for both.
    let cap = status_bytes.max(both - status_bytes);
    let s = server_sampling(crate::samples::SampleSettings { memory: cap, ..Default::default() });
    let file = orders("cap");
    assert_eq!(s.deploy(SHOP, "main", project(SHOP, &file, "", "")).await.status, StatusCode::OK);
    sampled(&s, json!({ "fields": ["Status", "Region"], "wait": 20 })).await;

    let status = s.get(&format!("{base}/Status")).await;
    assert_eq!(status.status, StatusCode::OK, "{}", status.body);
    assert_eq!((&loaded(&s)["loaded"], &loaded(&s)["cold_loads"], &loaded(&s)["evictions"]), (&json!(1), &json!(1), &json!(0)));

    // A page of Status in hand, as a response being written is.
    let read = crate::samples::Read::page("", None, None, (100, 10_000)).ok().unwrap();
    let crate::samples::Found::Page(held) = crate::samples::found(&s.app, ("default", SHOP, "main"), "Status", &read).await.ok().unwrap()
    else {
        panic!("Status has a sample")
    };

    let region = s.get(&format!("{base}/Region")).await;
    assert_eq!(names(&region), ["North", "South", "East"], "{}", region.body);
    assert_eq!((&loaded(&s)["loaded"], &loaded(&s)["evictions"]), (&json!(1), &json!(1)), "Status was let go for Region: {}", loaded(&s));
    assert!(loaded(&s)["bytes"].as_u64().unwrap() <= cap && loaded(&s)["max_bytes"] == cap, "{}", loaded(&s));
    assert_eq!(held.json(), status.raw, "the page in hand is whole though its rows were let go");

    // Read again from its result, the same.
    let again = s.get(&format!("{base}/Status")).await;
    assert_eq!(again.raw, status.raw);
    assert_eq!((&loaded(&s)["cold_loads"], &loaded(&s)["evictions"]), (&json!(3), &json!(2)), "{}", loaded(&s));
    assert_eq!(s.get("/status").await.body["samples"]["loaded"], 1);

    // A sample larger than the whole cap is answered from its file
    // each time, and never held.
    let tiny = server_sampling(crate::samples::SampleSettings { memory: 1, ..Default::default() });
    let file = orders("tiny");
    assert_eq!(tiny.deploy(SHOP, "main", project(SHOP, &file, "", "")).await.status, StatusCode::OK);
    sampled(&tiny, json!({ "fields": ["Status"], "wait": 20 })).await;
    for _ in 0..2 {
        assert_eq!(names(&tiny.get(&format!("{base}/Status")).await), names(&status));
    }
    assert_eq!(
        (&loaded(&tiny)["loaded"], &loaded(&tiny)["bytes"], &loaded(&tiny)["cold_loads"]),
        (&json!(0), &json!(0), &json!(2)),
        "{}",
        loaded(&tiny)
    );

    // Rows nothing reads for a while are let go too, and the reads are
    // written down.
    let quiet = server_sampling(crate::samples::SampleSettings { idle: std::time::Duration::ZERO, ..Default::default() });
    let file = orders("quiet");
    assert_eq!(quiet.deploy(SHOP, "main", project(SHOP, &file, "", "")).await.status, StatusCode::OK);
    let made = sampled(&quiet, json!({ "fields": ["Status"], "wait": 20 })).await;
    for _ in 0..3 {
        assert_eq!(quiet.get(&format!("{base}/Status")).await.status, StatusCode::OK);
    }
    assert_eq!(loaded(&quiet)["loaded"], 1);
    quiet.app.samples.tend(&quiet.app.runs);
    assert_eq!(loaded(&quiet)["loaded"], 0);
    let listed = quiet.get("/samples").await;
    assert_eq!(
        (&listed.body["samples"][0]["reads"], &listed.body["samples"][0]["sample"]),
        (&json!(3), &made.body["samples"][0]["sample"]),
        "{}",
        listed.body
    );
    assert_eq!(names(&quiet.get(&format!("{base}/Status")).await).len(), 5);
}

/// The samples of a branch, one for each dimension the model marks,
/// and the samples of an org by the tables they read.
#[tokio::test]
async fn samples_are_listed_by_branch_and_by_table() {
    let s = server();
    let file = orders("list");
    assert_eq!(
        s.deploy(SHOP, "main", project(SHOP, &file, "    sample_expiry: daily\n", "  sample_expiry: monthly\n")).await.status,
        StatusCode::OK
    );
    let list = format!("/projects/{SHOP}/branches/main/samples");

    let none = s.get(&list).await;
    assert_eq!(none.status, StatusCode::OK, "{}", none.body);
    let entries = none.body["samples"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "Status and Region; Note is not marked: {}", none.body);
    assert!(entries.iter().all(|e| e["status"] == "missing" && e["own_sql"] == false && e["pending_job"].is_null()), "{}", none.body);
    assert_eq!(s.get("/samples").await.body["samples"], json!([]));

    let made = sampled(&s, json!({ "fields": ["Status"], "wait": 20 })).await;
    let some = s.get(&list).await;
    let status = some.body["samples"].as_array().unwrap().iter().find(|e| e["field"] == "status").unwrap();
    assert_eq!(
        (&status["status"], &status["expiry"], &status["expiry_from"]),
        (&json!("fresh"), &json!("daily"), &json!("field")),
        "{status}"
    );
    assert_eq!((&status["sample"], &status["job"]), (&made.body["samples"][0]["sample"], &made.body["samples"][0]["job"]), "{status}");
    assert_eq!((&status["datasource"], &status["tables"], &status["values"]), (&json!("dw"), &json!(["orders"]), &Value::Null), "{status}");
    assert!(status["bytes"].as_u64().unwrap() > 0 && status["sampled_at"].is_string() && status["expires_at"].is_string(), "{status}");
    let region = some.body["samples"].as_array().unwrap().iter().find(|e| e["field"] == "region").unwrap();
    assert_eq!(
        (&region["status"], &region["expiry"], &region["expiry_from"]),
        (&json!("missing"), &json!("monthly"), &json!("datasource")),
        "{region}"
    );
    // Once its rows have been read, the list says what they hold.
    assert_eq!(s.get(&format!("/projects/{SHOP}/branches/main/values/Status")).await.status, StatusCode::OK);
    let read = s.get(&format!("{list}?status=fresh")).await;
    assert_eq!(read.body["samples"].as_array().unwrap().len(), 1, "{}", read.body);
    assert_eq!((&read.body["samples"][0]["values"], &read.body["samples"][0]["complete"]), (&json!(5), &json!(true)), "{}", read.body);
    assert_eq!(s.get(&format!("{list}?status=missing&q=REG")).await.body["samples"][0]["field"], "region");
    assert_eq!(s.get(&format!("{list}?status=stale")).await.body["samples"], json!([]));
    assert_eq!(s.get(&format!("{list}?status=gone")).await.status, StatusCode::BAD_REQUEST);

    // The org's samples: what a table feeds.
    let org = s.get("/samples?table=ORDERS&datasource=dw").await;
    assert_eq!(org.status, StatusCode::OK, "{}", org.body);
    let one = &org.body["samples"][0];
    assert_eq!(
        (&one["sample"], &one["project"], &one["tables"]),
        (&made.body["samples"][0]["sample"], &json!(SHOP), &json!(["orders"])),
        "{one}"
    );
    assert_eq!(one["fields"], json!([{ "project": SHOP, "branch": "main", "field": "status" }]), "{one}");
    assert!(one["bytes"].as_u64().unwrap() > 0 && one["invalidated"] == false, "{one}");
    assert_eq!(s.get("/samples?table=customers").await.body["samples"], json!([]));
    assert_eq!(s.get(&format!("/samples?project={SHOP}")).await.body["samples"].as_array().unwrap().len(), 1);
    assert_eq!(s.get("/samples?project=other").await.body["samples"], json!([]));
    // Another org sees none of it.
    assert_eq!(s.post("/orgs", json!({ "org": "acme" })).await.status, StatusCode::CREATED);
    assert_eq!(s.get("/orgs/acme/samples").await.body["samples"], json!([]));
}

/// The list of a branch's samples is answered from what is known
/// already: for a model of two thousand sampled dimensions the second
/// call plans nothing and looks nothing up. The time is printed; the
/// bound here is loose because a test build is not what a server runs.
#[tokio::test]
async fn the_samples_of_a_wide_branch_are_listed_from_memory() {
    let s = server();
    let file = orders("wide");
    let mut fields = String::new();
    for i in 0..2000 {
        fields.push_str(&format!(
            "  - type: dimension\n    name: Status {i}\n    data_type: string\n    enable_sampling: true\n    expression:\n      sql: status || '{i}'\n"
        ));
    }
    let archive = archive_of(&[
        ("project.yml".into(), "name: Wide\nuid: wide\nproduction_branch: main\n".into()),
        ("datasources.yml".into(), format!("dw:\n  name: Warehouse\n  adapter: duckdb\n  tier: hot\n  file: {}\n", file.display())),
        ("models/tbl.orders.yml".into(), format!("name: Orders\nphysical_name: orders\ndatasource: dw\ncost: 10\nfields:\n{fields}")),
    ]);
    assert_eq!(s.deploy("wide", "main", archive).await.status, StatusCode::OK);
    let first = std::time::Instant::now();
    let a = s.get("/projects/wide/branches/main/samples").await;
    let first = first.elapsed();
    assert_eq!((a.status, a.body["total"].as_u64()), (StatusCode::OK, Some(2000)), "{}", a.error());
    // The server's part alone: the answer's bytes, not their parsing.
    let mut best = std::time::Duration::MAX;
    for _ in 0..9 {
        let request = Request::builder().uri("/projects/wide/branches/main/samples").body(Body::empty()).unwrap();
        let at = std::time::Instant::now();
        let response = s.router.clone().oneshot(request).await.unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), 16 << 20).await.unwrap();
        best = best.min(at.elapsed());
        assert!(bytes.len() > 2000 * 100);
    }
    println!("samples of 2,000 dimensions: first {first:?}, then {best:?}");
    assert!(best < std::time::Duration::from_millis(250), "listing 2,000 samples took {best:?}");

    // And a read of one of them, through the router, once it is in
    // memory: the whole of what a dropdown's request costs here.
    let made = s.post("/projects/wide/branches/main/sample", json!({ "fields": ["Status 7"], "wait": 20 })).await;
    assert_eq!(made.body["status"], "succeeded", "{}", made.body);
    let mut times = Vec::new();
    for _ in 0..201 {
        let at = std::time::Instant::now();
        let page = s.get("/projects/wide/branches/main/values/status-7").await;
        times.push(at.elapsed());
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    }
    times.sort();
    println!("a first page through the router: {:?}", times[times.len() / 2]);
}

/// Waits for a read of `path` to answer 200.
async fn read_until_ready(s: &Server, path: &str) -> Answer {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let a = s.get(path).await;
        if a.status == StatusCode::OK {
            return a;
        }
        assert_eq!(a.status, StatusCode::ACCEPTED, "{}", a.body);
        assert!(std::time::Instant::now() < deadline, "the sample was never read: {}", a.body);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// A read of a dimension that has no sample starts one and waits for
/// it; one that will not wait is told the job, and finds the values
/// when it comes back. Each way of turning that off leaves the read a
/// 404 that names the request that samples.
#[tokio::test]
async fn a_read_samples_a_dimension_that_has_no_sample() {
    let s = server();
    let file = orders("auto");
    assert_eq!(s.deploy(SHOP, "main", project(SHOP, &file, "", "")).await.status, StatusCode::OK);
    let base = format!("/projects/{SHOP}/branches/main/values");

    // Told not to: nothing is started.
    let off = s.get(&format!("{base}/Status?autosample=false")).await;
    assert_eq!((off.status, off.class()), (StatusCode::NOT_FOUND, "NoSample"), "{}", off.body);
    assert!(off.error().contains(&format!("POST /projects/{SHOP}/branches/main/sample")), "{}", off.error());
    assert_eq!(s.get("/jobs?type=sample").await.body["jobs"], json!([]));

    // Asked plainly: sampled, and answered.
    let a = s.get(&format!("{base}/Status")).await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!((names(&a).len(), &a.body["status"]), (5, &json!("fresh")), "{}", a.body);
    let jobs = s.get("/jobs?type=sample&origin=read").await;
    assert_eq!(jobs.body["jobs"].as_array().unwrap().len(), 1, "{}", jobs.body);

    // Not waited for: the job, and the values a moment later.
    let b = s.get(&format!("{base}/Region?wait=0")).await;
    assert_eq!((b.status, &b.body["status"], &b.body["field"]), (StatusCode::ACCEPTED, &json!("sampling"), &json!("region")), "{}", b.body);
    assert_eq!(b.headers["retry-after"], "2");
    assert!(b.body["job"]["id"].as_str().unwrap().starts_with("r-") && b.body.get("values").is_none(), "{}", b.body);
    let ready = read_until_ready(&s, &format!("{base}/Region?wait=0")).await;
    assert_eq!(names(&ready), ["North", "South", "East"]);
    assert_eq!(s.get("/jobs?type=sample").await.body["jobs"].as_array().unwrap().len(), 2, "coming back started nothing more");
    assert_eq!(s.get(&format!("{base}/Status?wait=-1")).await.status, StatusCode::BAD_REQUEST);

    // The tool samples as the route does.
    let small = s.tool(&[], "values", json!({ "project": SHOP, "dimension": "Region" })).await;
    assert_eq!(small.body["result"]["structuredContent"]["total"], 3, "{}", small.body);

    // Only the reads that waited on a job are in the request log: the
    // one that sampled Status, and those told Region was on its way.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let r = s.get("/requests?limit=100").await;
        let reads: Vec<&Value> = r.body["requests"].as_array().unwrap().iter().filter(|r| r["kind"] == "values").collect();
        if reads.iter().any(|r| r["http_status"] == 200) && reads.iter().any(|r| r["http_status"] == 202) {
            assert!(reads.iter().all(|r| r["job_id"].is_string()), "{}", r.body);
            assert_eq!(
                reads.iter().filter(|r| r["http_status"] == 200).count(),
                1,
                "no read answered from the sample there was: {}",
                r.body
            );
            assert_eq!(reads.iter().find(|r| r["http_status"] == 200).unwrap()["outcome"], "sampled");
            break;
        }
        assert!(std::time::Instant::now() < deadline, "the reads were never logged: {}", r.body);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    // Off on the datasource, and off for the server.
    let quiet = server();
    assert_eq!(quiet.deploy(SHOP, "main", project(SHOP, &file, "", "  autosample: false\n")).await.status, StatusCode::OK);
    let off = quiet.get(&format!("{base}/Status")).await;
    assert_eq!((off.status, off.class()), (StatusCode::NOT_FOUND, "NoSample"), "{}", off.body);
    let none = server_sampling(crate::samples::SampleSettings { autosample: false, ..Default::default() });
    assert_eq!(none.deploy(SHOP, "main", project(SHOP, &file, "", "")).await.status, StatusCode::OK);
    assert_eq!(none.get(&format!("{base}/Status")).await.class(), "NoSample");
    // What a request asked for is read all the same.
    sampled(&none, json!({ "fields": ["Status"], "wait": 20 })).await;
    assert_eq!(names(&none.get(&format!("{base}/Status")).await).len(), 5);
}

/// A sample that could not be read is not tried again by every read:
/// they are told the job that failed and why, and start nothing.
#[tokio::test]
async fn a_failed_sample_is_not_retried_by_every_read() {
    let s = server();
    let file = orders("failed");
    let broken = "    sample_sql: SELECT nothing FROM no_such_table\n";
    assert_eq!(s.deploy(SHOP, "main", project(SHOP, &file, broken, "")).await.status, StatusCode::OK);
    let path = format!("/projects/{SHOP}/branches/main/values/Status");
    let first = s.get(&path).await;
    assert_eq!((first.status, first.class()), (StatusCode::CONFLICT, "SampleFailed"), "{}", first.body);
    assert!(first.error().contains("no_such_table"), "{}", first.error());
    let again = s.get(&path).await;
    assert_eq!((again.status, again.error()), (StatusCode::CONFLICT, first.error()), "the same job, said again");
    assert_eq!(s.get("/jobs?type=sample").await.body["jobs"].as_array().unwrap().len(), 1, "one job, however many reads");
    let listed = s.get(&format!("/projects/{SHOP}/branches/main/samples?status=failed")).await;
    assert_eq!(listed.body["samples"][0]["field"], "status", "{}", listed.body);
    assert!(listed.body["samples"][0]["last_error"].as_str().unwrap().contains("no_such_table"), "{}", listed.body);

    // A model that is put right is sampled by the next read: its
    // statement is another, so its key is.
    assert_eq!(s.deploy(SHOP, "main", project(SHOP, &file, "", "")).await.status, StatusCode::OK);
    assert_eq!(s.get(&path).await.status, StatusCode::OK);
}

/// Invalidating a table reaches the samples that read it: they are
/// served still, as stale, and a request for the sample reads again.
#[tokio::test]
async fn an_invalidated_sample_is_served_stale_until_it_is_read_again() {
    let s = server();
    let file = orders("dirty");
    assert_eq!(s.deploy(SHOP, "main", project(SHOP, &file, "", "")).await.status, StatusCode::OK);
    let path = format!("/projects/{SHOP}/branches/main/values/Status");
    let made = sampled(&s, json!({ "fields": ["Status", "Region"], "wait": 20 })).await;
    let fresh = s.get(&path).await;
    assert_eq!(fresh.body["status"], "fresh");

    let marked = s.post("/cache/invalidate", json!({ "datasource": "dw", "tables": ["orders"] })).await;
    assert_eq!(marked.status, StatusCode::OK, "{}", marked.body);
    let stale = s.get(&path).await;
    assert_eq!(
        (stale.status, &stale.body["status"], &stale.body["stale_because"]),
        (StatusCode::OK, &json!("stale"), &json!("invalidated")),
        "{}",
        stale.body
    );
    assert_eq!(stale.body["values"], fresh.body["values"], "the values it had are still served");
    assert_ne!(stale.headers["etag"], fresh.headers["etag"], "a reader that has the fresh page is told it is stale");
    let listed = s.get(&format!("/projects/{SHOP}/branches/main/samples?status=stale")).await;
    assert_eq!(listed.body["samples"].as_array().unwrap().len(), 2, "{}", listed.body);
    assert_eq!(s.get("/samples").await.body["samples"][0]["invalidated"], true);

    // A request for the sample is not answered by an invalidated one.
    let again = sampled(&s, json!({ "fields": ["Status"], "wait": 20 })).await;
    assert_eq!(again.body["samples"][0]["how"], "started", "{}", again.body);
    assert_ne!(again.body["samples"][0]["job"], made.body["samples"][0]["job"]);
    let after = s.get(&path).await;
    assert_eq!((&after.body["status"], after.body.get("stale_because")), (&json!("fresh"), None), "{}", after.body);
}

/// A sample nothing reads for long enough is a sample no longer.
#[tokio::test]
async fn a_sample_nothing_reads_is_dropped() {
    let s = server_sampling(crate::samples::SampleSettings { keep: std::time::Duration::ZERO, ..Default::default() });
    let file = orders("unread");
    assert_eq!(s.deploy(SHOP, "main", project(SHOP, &file, "", "")).await.status, StatusCode::OK);
    sampled(&s, json!({ "fields": ["Status"], "wait": 20 })).await;
    assert_eq!(s.get("/samples").await.body["samples"].as_array().unwrap().len(), 1);
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    s.app.samples.tend(&s.app.runs);
    assert_eq!(s.get("/samples").await.body["samples"], json!([]), "its mark is gone");
}

/// Waits for a job to end.
async fn ended(s: &Server, job: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let row = s.get(&format!("/jobs/{job}")).await;
        if ["succeeded", "failed", "cancelled"].contains(&row.body["status"].as_str().unwrap_or("")) {
            return;
        }
        assert!(std::time::Instant::now() < deadline, "the job never ended: {}", row.body);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// One tick of idle work, and the jobs it started once they have ended.
async fn tick(s: &Server) -> Vec<String> {
    let app = s.app.clone();
    let started = tokio::task::spawn_blocking(move || app.idle.tick(&app)).await.unwrap();
    for job in &started {
        ended(s, job).await;
    }
    started
}

/// With nobody asking, the dimensions a deploy marks are sampled one
/// at a time at first, more at once as the warehouse keeps up; then
/// there is nothing left to do. A stale sample is read again, and what
/// nobody reads is not brought back.
#[tokio::test]
async fn idle_work_samples_ahead_and_refreshes_what_is_stale() {
    let s = server();
    let file = orders("idle");
    assert_eq!(s.deploy(SHOP, "main", project(SHOP, &file, "", "")).await.status, StatusCode::OK);

    let first = tick(&s).await;
    assert_eq!(first.len(), 1, "the window starts at one");
    let second = tick(&s).await;
    assert_eq!(second.len(), 1, "the other dimension");
    assert_eq!(tick(&s).await, Vec::<String>::new(), "every marked dimension has its sample");
    let jobs = s.get("/jobs?type=sample&origin=presample").await;
    let listed = jobs.body["jobs"].as_array().unwrap();
    assert_eq!(listed.len(), 2, "{}", jobs.body);
    let detail = s.get(&format!("/jobs/{}", first[0])).await;
    assert_eq!((&detail.body["origin"], &detail.body["status"]), (&json!("presample"), &json!("succeeded")), "{}", detail.body);
    // A read finds them there, and starts nothing.
    let read = s.get(&format!("/projects/{SHOP}/branches/main/values/Status?autosample=false")).await;
    assert_eq!((read.status, names(&read).len()), (StatusCode::OK, 5), "{}", read.body);

    // The same model as another branch costs nothing: the samples are
    // the project's.
    assert_eq!(s.deploy(SHOP, "dev", project(SHOP, &file, "", "")).await.status, StatusCode::OK);
    assert_eq!(tick(&s).await, Vec::<String>::new());

    // Invalidated, both are stale: read again, two at once now that the
    // window has grown, the one being read first.
    assert_eq!(s.post("/cache/invalidate", json!({ "datasource": "dw", "tables": ["orders"] })).await.status, StatusCode::OK);
    let region = s.get(&format!("/projects/{SHOP}/branches/main/values/Region")).await;
    assert_eq!(region.body["status"], "stale", "{}", region.body);
    let refreshed = tick(&s).await;
    assert_eq!(refreshed.len(), 2, "{:?}", s.get("/status").await.body["idle"]);
    let detail = s.get(&format!("/jobs/{}", refreshed[0])).await;
    assert_eq!(detail.body["origin"], "refresh", "{}", detail.body);
    let which = s.get(&format!("/results/{}", refreshed[0])).await;
    assert!(which.body["sql"].as_str().unwrap().contains("region"), "the flagged one went first: {}", which.body["sql"]);
    assert_eq!(s.get(&format!("/projects/{SHOP}/branches/main/values/Region")).await.body["status"], "fresh");
    assert_eq!(tick(&s).await, Vec::<String>::new());

    let status = s.get("/status").await;
    let idle = &status.body["idle"];
    assert_eq!((&idle["on"], &idle["presampling"], &idle["started"]), (&json!(true), &json!(true), &json!(4)), "{idle}");
    let dw = &idle["datasources"][0];
    assert_eq!(
        (&dw["datasource"], &dw["project"], &dw["stale"], &dw["missing"], &dw["resting_until"]),
        (&json!("dw"), &json!(SHOP), &json!(0), &json!(0), &Value::Null),
        "{dw}"
    );
    assert_eq!((&dw["limit"], &dw["limited_by"]), (&json!(4), &json!("max_window")), "{dw}");
    assert_eq!(dw["window"], 4, "it has climbed to the most it may be: {dw}");

    // The same model deployed again samples nothing; one dimension
    // changed samples that one.
    assert_eq!(s.deploy(SHOP, "main", project(SHOP, &file, "", "")).await.status, StatusCode::OK);
    assert_eq!(tick(&s).await, Vec::<String>::new());
    assert_eq!(s.deploy(SHOP, "main", project(SHOP, &file, "    sample_size: 3\n", "")).await.status, StatusCode::OK);
    let changed = tick(&s).await;
    assert_eq!(changed.len(), 1, "Status at its new size");
    assert!(s.get(&format!("/results/{}", changed[0])).await.body["sql"].as_str().unwrap().contains("status"));
    assert_eq!(tick(&s).await, Vec::<String>::new());
}

/// Pre-sampling can be turned off and refreshes go on; the whole task
/// can be turned off; and a sample dropped for want of readers is not
/// sampled again until somebody reads.
#[tokio::test]
async fn idle_work_does_only_what_it_is_told_to() {
    let file = orders("idle-off");
    let quiet = |presampling: bool, on: bool| {
        let data_dir = std::env::temp_dir().join(format!("zsqld-tests-{}-{}", std::process::id(), nanos()));
        std::fs::create_dir_all(&data_dir).unwrap();
        let idle = crate::idle::IdleSettings { presampling, on, wait_threshold: std::time::Duration::from_secs(30), ..Default::default() };
        let samples = crate::samples::SampleSettings { keep: std::time::Duration::ZERO, ..Default::default() };
        let app = app_idle(&data_dir, &crate::RunLimits::default(), samples, idle);
        Server { router: router(app.clone()), app, data_dir }
    };
    let s = quiet(false, true);
    assert_eq!(s.deploy(SHOP, "main", project(SHOP, &file, "", "")).await.status, StatusCode::OK);
    assert_eq!(tick(&s).await, Vec::<String>::new(), "nothing is sampled ahead");
    assert_eq!(s.get("/status").await.body["idle"]["datasources"][0]["missing"], 0, "and nothing counted as waiting to be");
    sampled(&s, json!({ "fields": ["Status"], "wait": 20 })).await;
    assert_eq!(s.post("/cache/invalidate", json!({ "datasource": "dw", "tables": ["orders"] })).await.status, StatusCode::OK);
    assert_eq!(tick(&s).await.len(), 1, "a stale sample is still refreshed");

    let off = quiet(true, false);
    assert_eq!(off.deploy(SHOP, "main", project(SHOP, &file, "", "")).await.status, StatusCode::OK);
    assert_eq!(tick(&off).await, Vec::<String>::new());
    assert_eq!(off.get("/status").await.body["idle"]["on"], false);

    // Sampled, never read, dropped: not sampled ahead again.
    let s = quiet(true, true);
    assert_eq!(s.deploy(SHOP, "main", project(SHOP, &file, "", "  cache_ttl: 0\n")).await.status, StatusCode::OK);
    assert_eq!(tick(&s).await.len(), 1);
    assert_eq!(tick(&s).await.len(), 1);
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    s.app.samples.tend(&s.app.runs);
    assert_eq!(s.get("/samples").await.body["samples"], json!([]), "both dropped");
    assert_eq!(tick(&s).await, Vec::<String>::new(), "and not brought back by idle work");
    // A read brings one back.
    assert_eq!(s.get(&format!("/projects/{SHOP}/branches/main/values/Status")).await.status, StatusCode::OK);
}

/// Idle work stays out of the way: with a caller's statement waiting
/// on the datasource nothing starts, and a key whose job failed is left
/// alone for a while.
#[tokio::test]
async fn idle_work_stays_out_of_the_way() {
    let s = server();
    let file = orders("idle-busy");
    // One statement at a time on this datasource: never the last seat.
    assert_eq!(s.deploy(SHOP, "main", project(SHOP, &file, "", "  max_concurrent_queries: 1\n")).await.status, StatusCode::OK);
    assert_eq!(tick(&s).await, Vec::<String>::new());
    let dw = s.get("/status").await.body["idle"]["datasources"][0].clone();
    assert_eq!((&dw["limit"], &dw["limited_by"], &dw["missing"]), (&json!(0), &json!("idle_share"), &json!(2)), "{dw}");

    // A sample that cannot be read: tried once, and the warehouse
    // having refused it, the datasource rests before anything else is.
    let broken = "    sample_sql: SELECT nothing FROM no_such_table\n";
    let s = server();
    assert_eq!(s.deploy(SHOP, "main", project(SHOP, &file, broken, "")).await.status, StatusCode::OK);
    let mut started = tick(&s).await;
    started.extend(tick(&s).await);
    started.extend(tick(&s).await);
    assert_eq!(started.len(), 1, "Status once, which fails: {started:?}");
    let idle = s.get("/status").await.body["idle"].clone();
    assert_eq!(idle["backing_off"], 1, "{idle}");
    assert!(idle["datasources"][0]["resting_until"].is_string(), "{idle}");
    assert_eq!(s.get("/jobs?type=sample&status=failed").await.body["jobs"].as_array().unwrap().len(), 1);
}

/// The MCP tool reads a page as the route does, smaller by default, and
/// says in its description what an agent has to know of sampling, in
/// fewer characters than a client cuts a description at.
#[tokio::test]
async fn the_values_tool_pages_and_says_how_sampling_works() {
    let s = server();
    let file = orders("tool");
    assert_eq!(s.deploy(SHOP, "main", project(SHOP, &file, "", "")).await.status, StatusCode::OK);
    // No sample yet: the tool's own read makes it.
    let all = s.tool(&[], "values", json!({ "project": SHOP, "dimension": "Status" })).await;
    let page = &all.body["result"]["structuredContent"];
    assert_eq!((&page["total"], &page["limit"], &page["complete"]), (&json!(5), &json!(50), &json!(true)), "{}", all.body);
    let second = s.tool(&[], "values", json!({ "project": SHOP, "dimension": "Status", "limit": 2, "offset": 2 })).await;
    let page = &second.body["result"]["structuredContent"];
    assert_eq!((&page["values"], &page["next_offset"]), (&json!([["shipped", 4], ["held", 2]]), &json!(4)), "{}", second.body);
    let narrowed = s.tool(&[], "values", json!({ "project": SHOP, "dimension": "Status", "q": "o", "limit": 1 })).await;
    let page = &narrowed.body["result"]["structuredContent"];
    assert_eq!((&page["values"], &page["matched"]), (&json!([["open", 8]]), &json!(2)), "{}", narrowed.body);
    for bad in [json!({ "limit": 1001 }), json!({ "limit": 0 })] {
        let mut args = json!({ "project": SHOP, "dimension": "Status" });
        args["limit"] = bad["limit"].clone();
        let refused = s.tool(&[], "values", args).await;
        assert_eq!(refused.body["result"]["isError"], true, "{}", refused.body);
    }
    let unmarked = s.tool(&[], "values", json!({ "project": SHOP, "dimension": "Note" })).await;
    assert!(unmarked.body["result"]["content"][0]["text"].as_str().unwrap().contains("NotSampled"), "{}", unmarked.body);

    let listed = s.mcp(&[], json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).await;
    let tool = listed.body["result"]["tools"].as_array().unwrap().iter().find(|t| t["name"] == "values").unwrap().clone();
    let said = tool["description"].as_str().unwrap();
    assert!(said.chars().count() < 2000, "{} characters", said.chars().count());
    for word in ["sampling", "NotSampled", "complete", "matched", "offset"] {
        assert!(said.contains(word), "the description says nothing of {word}: {said}");
    }
    let props = &tool["inputSchema"]["properties"];
    assert!(props["limit"].is_object() && props["offset"].is_object() && props["q"].is_object(), "{tool}");
}

/// A thousand readers arriving at once for a dimension nobody has
/// sampled, across two branches of the project, make one job.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_thousand_reads_at_once_make_one_job() {
    let s = server();
    let file = orders("crowd");
    for branch in ["main", "dev"] {
        assert_eq!(s.deploy(SHOP, branch, project(SHOP, &file, "", "")).await.status, StatusCode::OK);
    }
    let mut reads = Vec::new();
    for i in 0..1000 {
        let router = s.router.clone();
        let branch = if i % 2 == 0 { "main" } else { "dev" };
        reads.push(tokio::spawn(async move {
            let request = Request::builder().uri(format!("/projects/{SHOP}/branches/{branch}/values/Status")).body(Body::empty()).unwrap();
            router.oneshot(request).await.unwrap().status()
        }));
    }
    let mut answered = HashMap::new();
    for read in reads {
        *answered.entry(read.await.unwrap().as_u16()).or_insert(0usize) += 1;
    }
    // Answered with the page, told to come back, or turned away for
    // want of a seat: never anything else, and some were answered.
    assert!(answered.keys().all(|status| [200, 202, 503].contains(status)), "{answered:?}");
    assert!(answered.get(&200).copied().unwrap_or(0) > 0, "{answered:?}");
    let jobs = s.get("/jobs?type=sample").await;
    assert_eq!(jobs.body["jobs"].as_array().unwrap().len(), 1, "{answered:?}: {}", jobs.body);
    assert_eq!(s.get(&format!("/projects/{SHOP}/branches/dev/values/Status")).await.status, StatusCode::OK);
}

/// Invalidating a table makes stale exactly the samples that read it.
#[tokio::test]
async fn invalidating_a_table_reaches_only_the_samples_that_read_it() {
    let s = server();
    let file = orders("tables");
    let dimension = |name: &str, column: &str| {
        format!("  - type: dimension\n    name: {name}\n    data_type: string\n    enable_sampling: true\n    expression:\n      sql: {column}\n")
    };
    let table = |name: &str, physical: &str, field: String| {
        (
            format!("models/tbl.{physical}.yml"),
            format!("name: {name}\nphysical_name: {physical}\ndatasource: dw\ncost: 10\nfields:\n{field}"),
        )
    };
    let archive = archive_of(&[
        ("project.yml".into(), format!("name: Orders\nuid: {SHOP}\nproduction_branch: main\n")),
        ("datasources.yml".into(), format!("dw:\n  name: Warehouse\n  adapter: duckdb\n  tier: hot\n  file: {}\n", file.display())),
        table("Orders", "orders", dimension("Status", "status")),
        table("Stores", "stores", dimension("City", "city")),
    ]);
    assert_eq!(s.deploy(SHOP, "main", archive).await.status, StatusCode::OK);
    sampled(&s, json!({ "fields": ["Status", "City"], "wait": 20 })).await;
    let base = format!("/projects/{SHOP}/branches/main/values");
    assert_eq!(names(&s.get(&format!("{base}/City")).await), ["Lyon", "Turin"]);

    let marked = s.post("/cache/invalidate", json!({ "datasource": "dw", "tables": ["stores"] })).await;
    assert_eq!(marked.status, StatusCode::OK, "{}", marked.body);
    let city = s.get(&format!("{base}/City")).await;
    assert_eq!(
        (&city.body["status"], &city.body["stale_because"], &city.body["tables"]),
        (&json!("stale"), &json!("invalidated"), &json!(["stores"])),
        "{}",
        city.body
    );
    assert_eq!(s.get(&format!("{base}/Status")).await.body["status"], "fresh");
    let fed = s.get("/samples?table=stores").await;
    assert_eq!(fed.body["samples"].as_array().unwrap().len(), 1, "{}", fed.body);
    assert_eq!(fed.body["samples"][0]["fields"][0]["field"], "city", "{}", fed.body);
}

/// A size is bytes or a number with a unit, and `b` may close either.
#[test]
fn a_size_of_memory_is_read_with_or_without_its_b() {
    let of = crate::samples::memory_of;
    assert_eq!(of("104857600"), Ok(104_857_600));
    assert_eq!(of("104857600b"), Ok(104_857_600), "a plain count of bytes that says so");
    assert_eq!(of(" 512M "), Ok(512 << 20));
    assert_eq!(of("512mb"), Ok(512 << 20));
    assert_eq!(of("1kb"), Ok(1 << 10));
    assert_eq!(of("2g"), Ok(2 << 30));
    for wrong in ["", "b", "mb", "10x", "1.5g", "-1", "12bb"] {
        assert!(of(wrong).is_err(), "{wrong}");
    }
}

/// Rows read for a head that was replaced while they were read are
/// handed to the reader and not held: nothing could let them go, so
/// they would count against the cap for good.
#[tokio::test]
async fn rows_read_for_a_replaced_head_are_not_counted() {
    let s = server();
    let file = orders("replaced");
    assert_eq!(s.deploy(SHOP, "main", project(SHOP, &file, "", "")).await.status, StatusCode::OK);
    sampled(&s, json!({ "fields": ["Status"], "wait": 20 })).await;
    let samples = &s.app.samples;
    let target = crate::samples::target(&s.app, ("default", SHOP, "main"), "Status", None, None).ok().unwrap();
    let old = samples.head(&s.app.runs, &target.key).ok().unwrap().expect("a sample");
    // Looked up again, as a job that ends under the key has it: the
    // map holds another head now.
    samples.refresh(&s.app.runs, &target.key);
    let body = samples.body(&s.app.runs, &old, target.statement.shape(), true).ok().unwrap().expect("its rows");
    assert_eq!(body.loaded.len(), 5);
    let status = samples.status();
    assert_eq!((&status["bytes"], &status["loaded"]), (&json!(0), &json!(0)), "{status}");
    // Asked again of the old head, they are read again and still not held.
    samples.body(&s.app.runs, &old, target.statement.shape(), true).ok().unwrap().expect("its rows");
    assert_eq!(samples.status()["bytes"], 0);
    // The head the map has holds its rows, and they are counted once.
    let now = samples.head(&s.app.runs, &target.key).ok().unwrap().expect("a sample");
    for _ in 0..2 {
        samples.body(&s.app.runs, &now, target.statement.shape(), true).ok().unwrap().expect("its rows");
    }
    let status = samples.status();
    assert_eq!((&status["bytes"], &status["loaded"]), (&json!(body.loaded.bytes() as u64 + gzip_len(&body)), &json!(1)), "{status}");
}

fn gzip_len(body: &crate::samples::Body) -> u64 {
    crate::exec::gzipped(body.loaded.first_page()).unwrap().len() as u64
}

/// A job that ends under a key is not the one this server waits on
/// for it unless it is that job.
#[tokio::test]
async fn only_the_pending_job_ending_clears_it() {
    let s = server();
    let file = orders("pending");
    assert_eq!(s.deploy(SHOP, "main", project(SHOP, &file, "", "")).await.status, StatusCode::OK);
    let made = sampled(&s, json!({ "fields": ["Status"], "wait": 20 })).await;
    let samples = &s.app.samples;
    let target = crate::samples::target(&s.app, ("default", SHOP, "main"), "Status", None, None).ok().unwrap();
    let ended = s.app.runs.get(made.body["samples"][0]["job"].as_str().unwrap()).unwrap().expect("its job");
    // Another job reads the key now.
    let waiting = zsql_exec::Record { id: "r-20261203-waiting".into(), status: zsql_exec::Status::Queued, ..ended.clone() };
    samples.expect(&s.app.runs, &target.key, &waiting);
    assert_eq!(samples.pending_of(&target.key).as_deref(), Some("r-20261203-waiting"));
    // The older one is heard of again, as a request that waited on it tells it.
    samples.changed(&s.app.runs, Some(&ended));
    assert_eq!(samples.pending_of(&target.key).as_deref(), Some("r-20261203-waiting"), "another job's end is not this one's");
    let over = zsql_exec::Record { status: zsql_exec::Status::Cancelled, ..waiting };
    samples.changed(&s.app.runs, Some(&over));
    assert_eq!(samples.pending_of(&target.key), None);
}

/// What is remembered of a sample may be of a result that is gone: a
/// run's result nothing marked, cleared away at its `cache_ttl`, or
/// rows no longer on the disk. A read then samples again, and is
/// never an error for it.
#[tokio::test]
async fn a_remembered_sample_whose_result_is_gone_is_sampled_again() {
    // Nothing is held in memory: every read is of the rows on the disk.
    let s = server_sampling(crate::samples::SampleSettings { memory: 1, ..Default::default() });
    let file = orders("gone");
    assert_eq!(s.deploy(SHOP, "main", project(SHOP, &file, "", "")).await.status, StatusCode::OK);
    let values = format!("/projects/{SHOP}/branches/main/values/Status");
    let target = crate::samples::target(&s.app, ("default", SHOP, "main"), "Status", None, None).ok().unwrap();

    // A run of the statement the sample is read by, kept a second.
    let run = s
        .post(
            &format!("/projects/{SHOP}/branches/main/run"),
            json!({ "expr": "\"Status\", calc(count(*), integer) as n desc, limit 1002", "cache_ttl": "1s" }),
        )
        .await;
    assert_eq!(run.status, StatusCode::OK, "{}", run.body);
    assert_eq!(run.body["sql"], json!(target.statement.sql), "the run is of the sample's statement");
    // Seen as the sample by a list, which reads no rows and marks nothing.
    let listed = s.get(&format!("/projects/{SHOP}/branches/main/samples?q=status")).await;
    assert_eq!((&listed.body["samples"][0]["status"], &listed.body["samples"][0]["job"]), (&json!("fresh"), &run.body["id"]));
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
    s.app.runs.sweep().unwrap();
    let read = s.get(&values).await;
    assert_eq!(read.status, StatusCode::OK, "sampled again, not an error: {}", read.body);
    assert_eq!(names(&read).len(), 5);
    let listed = s.get(&format!("/projects/{SHOP}/branches/main/samples?q=status")).await;
    let job = listed.body["samples"][0]["job"].as_str().unwrap().to_string();
    assert_ne!(json!(job), run.body["id"], "{}", listed.body);

    // The rows of the sample itself, gone from under a server that
    // remembers it.
    let record = s.app.runs.get(&job).unwrap().expect("the sample's job");
    std::fs::remove_dir_all(s.app.runs.rows(&record).unwrap()).unwrap();
    let read = s.get(&values).await;
    assert_eq!(read.status, StatusCode::OK, "sampled again, not an error: {}", read.body);
    assert_eq!(names(&read).len(), 5);
    let listed = s.get(&format!("/projects/{SHOP}/branches/main/samples?q=status")).await;
    assert_ne!(listed.body["samples"][0]["job"], json!(job), "{}", listed.body);
    // With reads told not to sample, it is missing, and says so.
    let record = s.app.runs.get(listed.body["samples"][0]["job"].as_str().unwrap()).unwrap().unwrap();
    std::fs::remove_dir_all(s.app.runs.rows(&record).unwrap()).unwrap();
    let read = s.get(&format!("{values}?autosample=false")).await;
    assert_eq!((read.status, &read.body["error"]["class"]), (StatusCode::NOT_FOUND, &json!("NoSample")), "{}", read.body);
}

/// The rows with no status are a group of their own in what the
/// warehouse returns, and not a value: at a size the values just fit,
/// the list is whole and every value is in it.
#[tokio::test]
async fn the_null_group_takes_no_values_place() {
    let s = server();
    let file = orders("nulls");
    assert_eq!(s.deploy(SHOP, "main", project(SHOP, &file, "", "")).await.status, StatusCode::OK);
    let ask = format!("/projects/{SHOP}/branches/main/sample");
    // Five statuses and the rows with none.
    let fits = s.post(&ask, json!({ "fields": ["Status"], "sample_size": 5, "wait": 20 })).await;
    let made = &fits.body["samples"][0];
    assert_eq!((&made["values"], &made["complete"]), (&json!(5), &json!(true)), "{}", fits.body);
    let page = s.get(&format!("/projects/{SHOP}/branches/main/values/Status?sample_size=5")).await;
    assert_eq!(
        (&page.body["complete"], &page.body["distinct"], &page.body["nulls"], &page.body["total"]),
        (&json!(true), &json!(5), &json!(2), &json!(5)),
        "{}",
        page.body
    );
    let mut all = names(&page);
    all.sort();
    assert_eq!(all, ["New York", "held", "open", "paid", "shipped"]);
    // One fewer and it is cut, at four values.
    let cut = s.post(&ask, json!({ "fields": ["Status"], "sample_size": 4, "wait": 20 })).await;
    let made = &cut.body["samples"][0];
    assert_eq!((&made["values"], &made["complete"]), (&json!(4), &json!(false)), "{}", cut.body);
}
