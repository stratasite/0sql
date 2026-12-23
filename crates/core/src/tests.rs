use crate::{unlimited, Kind, Model, SqlRequest};
use serde_json::{json, Value};
use zsql_dialect::Dialects;
use zsql_golden::{Fixtures, PathSource};

/// A model is shared across threads by the server; nothing added to
/// it may take that away.
#[test]
fn a_model_is_send_and_sync() {
    fn assert<T: Send + Sync>() {}
    assert::<Model>();
}

fn dialects() -> &'static Dialects {
    Box::leak(Box::new(Dialects::builtin()))
}

/// Every golden case planned over its universe's stored paths, as a
/// model does: the SQL for each, or the error, in case order.
fn plan_all(fixtures: &Fixtures, dialects: &'static Dialects) -> Vec<String> {
    let mut out = Vec::new();
    let mut models: std::collections::HashMap<String, Model> = Default::default();
    for cases in fixtures.cases().expect("golden cases").into_values() {
        for case in cases {
            let model = models.entry(case.universe.clone()).or_insert_with(|| {
                Model::build("g", &case.universe, fixtures.snapshot(&case.universe).expect("snapshot"), dialects).expect("universe")
            });
            let req = SqlRequest { spec: Some(case.spec.clone()), expr: None, context: case.context.clone() };
            out.push(match model.sql(req, &unlimited) {
                Ok(r) => format!("{}: {}", case.id, r.sql),
                Err(e) => format!("{}: ERROR {e}", case.id),
            });
        }
    }
    out
}

/// The planner numbers projections from a thread-local counter.
/// Whatever thread plans, and however many plans came before it on
/// that thread, the SQL must come out the same; otherwise the
/// server, which plans on a pool, and the CLI, which plans on its
/// main thread, would disagree.
#[test]
fn sql_is_the_same_on_every_thread() {
    let fx = Fixtures::open(Fixtures::default_root());
    let d = dialects();
    let here = plan_all(&fx, d);
    let there = std::thread::spawn(move || {
        // Advance the counter first, so the ids this thread hands
        // out do not line up with the main thread's by accident.
        let fx = Fixtures::open(Fixtures::default_root());
        let _ = plan_all(&fx, d);
        plan_all(&fx, d)
    })
    .join()
    .expect("planning thread");
    assert!(!here.is_empty(), "no golden cases found");
    assert_eq!(here, there);
    let _ = PathSource::Formed;
}

/// The same, across processes: a child of this test binary plans
/// everything and reports a digest, which must match this process's.
#[test]
fn sql_is_the_same_in_another_process() {
    const CHILD: &str = "ZSQL_SERVICE_DETERMINISM_CHILD";
    let fx = Fixtures::open(Fixtures::default_root());
    let here = digest(&plan_all(&fx, dialects()));
    if std::env::var_os(CHILD).is_some() {
        println!("DIGEST {here}");
        return;
    }
    let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args(["tests::sql_is_the_same_in_another_process", "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .output()
        .expect("child test process");
    let text = String::from_utf8_lossy(&out.stdout);
    // With --nocapture the harness has already printed `test name ...` on the line.
    let there = text
        .lines()
        .find_map(|l| l.find("DIGEST ").map(|i| l[i + 7..].trim()))
        .unwrap_or_else(|| panic!("no digest from the child:\n{text}\n{}", String::from_utf8_lossy(&out.stderr)));
    assert_eq!(here, there);
}

fn digest(lines: &[String]) -> String {
    // FNV-1a over the whole text: no dependency, and a mismatch is
    // all the test needs to detect.
    let mut h: u64 = 0xcbf29ce484222325;
    for b in lines.join("\n").bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

/// A model written to disk and read back answers the same.
#[test]
fn a_stored_model_comes_back_whole() {
    let fx = Fixtures::open(Fixtures::default_root());
    let d = dialects();
    let hash = fx.snapshot_hashes().expect("hashes").into_iter().next().expect("a universe");
    let model = Model::build("p", "b", fx.snapshot(&hash).expect("snapshot"), d).expect("universe");
    let dir = std::env::temp_dir().join(format!("zsql-core-stored-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    model.write(&dir).expect("write");
    let back = Model::from_stored(&dir, "p", "b", d).expect("read back");
    assert_eq!(back.summary()["fields"], model.summary()["fields"]);
    assert_eq!(back.tables(""), model.tables(""));
    assert_eq!(back.fields("", true), model.fields("", true));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Each list keeps what holds its `q`, in any case, and is whole
/// without one.
#[test]
fn a_list_keeps_what_holds_its_q() {
    let fx = Fixtures::open(Fixtures::default_root());
    let hash = fx.snapshot_hashes().expect("hashes").into_iter().next().expect("a universe");
    let model = Model::build("p", "b", fx.snapshot(&hash).expect("snapshot"), dialects()).expect("universe");
    let names = |v: &Value, list: &str, key: &str| -> Vec<String> {
        v[list].as_array().expect("a list").iter().map(|x| x[key].as_str().unwrap_or_default().to_string()).collect()
    };

    let all = names(&model.tables(""), "tables", "name");
    assert_eq!(names(&model.tables("   "), "tables", "name"), all, "a blank q filters nothing");
    let asked = format!("  {}  ", all[0].to_uppercase());
    let hit = model.tables(&asked);
    assert!(names(&hit, "tables", "name").contains(&all[0]), "found in any case, untrimmed");
    for t in hit["tables"].as_array().unwrap() {
        let holds = |k: &str| t[k].as_str().unwrap_or_default().to_lowercase().contains(&all[0].to_lowercase());
        assert!(holds("uid") || holds("name") || holds("physical_name"), "{t}");
    }
    assert!(names(&model.tables("no table is called this"), "tables", "name").is_empty());

    let sources = model.datasources("");
    let first = &sources["datasources"][0];
    let (uid, adapter) = (first["uid"].as_str().unwrap(), first["adapter"].as_str().unwrap());
    assert_eq!(model.datasource(&uid.to_uppercase()).map(|d| d.adapter.as_str()), Some(adapter));
    assert!(model.datasource("no-such-datasource").is_none());
    assert!(names(&model.datasources(adapter), "datasources", "uid").contains(&uid.to_string()));
    assert!(names(&model.datasources("no datasource is called this"), "datasources", "uid").is_empty());
}

/// A refusal names its class and kind the way the API always has.
#[test]
fn refusals_carry_their_class() {
    let fx = Fixtures::open(Fixtures::default_root());
    let d = dialects();
    // A universe with policies would refuse everything below for
    // the want of a context, which is its own test.
    let (open, guarded) = fx
        .snapshot_hashes()
        .expect("hashes")
        .into_iter()
        .map(|h| fx.snapshot(&h).expect("snapshot"))
        .fold((None, None), |(o, g), s| if s.security_policies.is_empty() { (o.or(Some(s)), g) } else { (o, g.or(Some(s))) });
    let model = Model::build("p", "b", open.expect("a universe without policies"), d).expect("universe");
    let e = model.sql(SqlRequest::default(), &unlimited).unwrap_err();
    assert_eq!((e.kind, e.class), (Kind::Invalid, "Invalid"));
    let secured = Model::build("p", "b", guarded.expect("a universe with policies"), d).expect("universe");
    let e = secured.sql(SqlRequest { spec: None, expr: Some("anything".into()), context: None }, &unlimited).unwrap_err();
    assert_eq!((e.kind, e.class), (Kind::Invalid, "ContextRequired"));
    let e = model.dimension("no-such-dimension").unwrap_err();
    assert_eq!(e.kind, Kind::NotFound);
    let e = model.sql(SqlRequest { spec: None, expr: Some("no such field at all".into()), context: None }, &unlimited).unwrap_err();
    assert_eq!(e.kind, Kind::Unprocessable, "{e}");
}

/// A project whose fields say how they are shown: a format, a display
/// type, both, or neither.
fn presented(root: &std::path::Path, fields: &str) -> Result<Model, crate::LoadError> {
    let _ = std::fs::remove_dir_all(root);
    std::fs::create_dir_all(root.join("models")).unwrap();
    std::fs::write(root.join("project.yml"), "name: P\nuid: p\n").unwrap();
    std::fs::write(root.join("datasources.yml"), "wh:\n  adapter: postgres\n").unwrap();
    std::fs::write(
        root.join("models/tbl.accounts.yml"),
        format!("name: Accounts\nphysical_name: accounts\ndatasource: wh\ncost: 1\nfields:\n{fields}"),
    )
    .unwrap();
    Model::from_dir(root, crate::Trust::Owned, dialects())
}

const PRESENTED: &str = "  - type: dimension
    name: Account Id
    data_type: integer
    hidden: true
    expression: id
  - type: dimension
    name: Account Name
    data_type: string
    display_type: { type: link, href: 'https://crm.example.com/{{value}}' }
    expression: name
  - type: dimension
    name: Signed Up
    data_type: date
    format: date:short
    expression: signed_up
  - type: measure
    name: Revenue
    data_type: decimal
    format: currency:2
    expression: sum(revenue)
  - type: measure
    name: Accounts
    data_type: integer
    expression: count(*)
";

fn columns_of(model: &Model, spec: Value) -> Vec<Value> {
    let r = model.sql(SqlRequest { spec: Some(spec), expr: None, context: None }, &unlimited).expect("plans");
    serde_json::to_value(&r).unwrap()["columns"].as_array().cloned().unwrap()
}

#[test]
fn columns_carry_the_fields_format_and_display_type() {
    let root = std::env::temp_dir().join(format!("zsql-presented-{}", std::process::id()));
    let model = presented(&root, PRESENTED).expect("loads");
    let cols = columns_of(&model, json!({ "projections": [{ "field": "Account Name" }, { "field": "Revenue" }, { "field": "Accounts" }] }));
    assert_eq!(cols.len(), 3);
    assert_eq!(cols[0]["name"], "Account Name");
    assert_eq!(cols[0]["kind"], "dimension");
    assert_eq!(cols[0]["data_type"], "string");
    assert_eq!(cols[0]["display_type"], json!({ "type": "link", "href": "https://crm.example.com/{{value}}" }));
    assert_eq!(cols[1]["format"], json!({ "type": "currency", "precision": 2 }));
    assert_eq!(cols[1]["format_source"], "field");
    // A count with no format of its own is given a whole number's.
    assert_eq!((&cols[2]["format"], &cols[2]["format_source"]), (&json!({ "type": "number", "precision": 0 }), &json!("default")));
    assert!(cols[2].get("display_type").is_none(), "{}", cols[2]);
    // Text has none to guess.
    assert!(cols[0].get("format").is_none() && cols[0].get("format_source").is_none(), "{}", cols[0]);

    // fields() says the same of the field.
    let f = model.fields("Revenue", false);
    assert_eq!(f["fields"][0]["format"], json!({ "type": "currency", "precision": 2 }));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_projection_overrides_and_reads_other_columns() {
    let root = std::env::temp_dir().join(format!("zsql-presented-over-{}", std::process::id()));
    let model = presented(&root, PRESENTED).expect("loads");
    let cols = columns_of(
        &model,
        json!({ "projections": [
            { "field": "Account Id", "hidden": true },
            { "field": "Account Name", "display_type": { "type": "link", "href": "https://crm.example.com/accounts/{{account id}}" } },
            { "field": "Revenue", "format": "raw" },
            { "field": "Accounts", "format": "number:0", "display_type": "default" },
        ] }),
    );
    assert_eq!(cols[0]["hidden"], true);
    // The slot is spelled as the column it reads.
    assert_eq!(cols[1]["display_type"]["href"], "https://crm.example.com/accounts/{{Account Id}}");
    assert!(cols[2].get("format").is_none() && cols[2].get("format_source").is_none(), "raw clears the field's: {}", cols[2]);
    assert_eq!((&cols[3]["format"], &cols[3]["format_source"]), (&json!({ "type": "number", "precision": 0 }), &json!("projection")));

    // `none` clears a field's display type.
    let cols = columns_of(&model, json!({ "projections": [{ "field": "Account Name", "display_type": "none" }] }));
    assert!(cols[0].get("display_type").is_none(), "{}", cols[0]);

    // A slot naming a column the query does not carry is refused.
    let e = model
        .sql(
            SqlRequest {
                spec: Some(json!({ "projections": [{ "field": "Account Name", "display_type": { "type": "link", "href": "/a/{{Account Id}}" } }] })),
                expr: None,
                context: None,
            },
            &unlimited,
        )
        .unwrap_err()
        .to_string();
    assert!(e.contains("not a column of this query"), "{e}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_decorator_that_changes_the_value_changes_how_it_shows() {
    let root = std::env::temp_dir().join(format!("zsql-presented-dec-{}", std::process::id()));
    let model = presented(&root, PRESENTED).expect("loads");
    let cols = columns_of(
        &model,
        json!({ "projections": [
            { "field": "Signed Up", "decorators": [{ "type": "truncate", "grain": "month" }] },
            { "field": "Signed Up", "alias": "Weekday", "decorators": [{ "type": "extract", "extract": "day_name" }] },
            { "field": "Revenue" },
            { "field": "Revenue", "decorators": [{ "type": "contribute" }] },
        ] }),
    );
    // A month keeps the date's format and says its grain.
    assert_eq!(cols[0]["grain"], "month");
    assert_eq!(cols[0]["format"]["type"], "date");
    // A weekday is not a date.
    assert_eq!(cols[1]["extract"], "day_name");
    assert!(cols[1].get("format").is_none() && cols[1].get("data_type").is_none(), "{}", cols[1]);
    // A share of the total is a percent, not money: the decorator's
    // format over the field's.
    assert_eq!((&cols[3]["format"], &cols[3]["format_source"]), (&json!({ "type": "percent", "precision": 1 }), &json!("decorator")));
    assert_eq!((cols[3]["field_uid"].as_str(), cols[3].get("hidden")), (Some("revenue"), None), "{}", cols[3]);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_column_nothing_formats_is_given_one_from_its_type() {
    let root = std::env::temp_dir().join(format!("zsql-presented-guess-{}", std::process::id()));
    let fields = "  - type: dimension
    name: Account Id
    data_type: integer
    expression: id
  - type: dimension
    name: Signed Up
    data_type: date
    expression: signed_up
  - type: dimension
    name: Last Seen
    data_type: date_time
    expression: last_seen
  - type: dimension
    name: Active
    data_type: boolean
    expression: active
  - type: measure
    name: Revenue
    data_type: decimal
    expression: sum(revenue)
  - type: measure
    name: Accounts
    data_type: integer
    expression: count(*)
";
    let model = presented(&root, fields).expect("loads");
    let cols = columns_of(
        &model,
        json!({ "projections": [
            { "field": "Account Id" },
            { "field": "Signed Up" },
            { "field": "Signed Up", "alias": "Month", "decorators": [{ "type": "truncate", "grain": "month" }] },
            { "field": "Signed Up", "alias": "Quarter", "decorators": [{ "type": "truncate", "grain": "quarter" }] },
            { "field": "Signed Up", "alias": "Year", "decorators": [{ "type": "truncate", "grain": "year" }] },
            { "field": "Last Seen" },
            { "field": "Active" },
            { "field": "Revenue" },
            { "field": "Accounts" },
            { "field": "Revenue", "alias": "Place", "decorators": [{ "type": "window", "function": "rank", "mode": "running" }] },
            { "field": "Revenue", "alias": "Share", "format": "percent:3", "decorators": [{ "type": "contribute" }] },
        ] }),
    );
    let format = |i: usize| cols[i].get("format").cloned();
    // An integer dimension is likely an id or a year: left alone.
    assert_eq!(format(0), None, "{}", cols[0]);
    assert_eq!(format(1), Some(json!({ "type": "date", "pattern": "%b %d, %Y" })));
    assert_eq!(format(2), Some(json!({ "type": "date", "pattern": "%b %Y" })));
    assert_eq!(format(3), Some(json!({ "type": "date", "pattern": "%Y Q%{quarter}" })));
    assert_eq!(format(4), Some(json!({ "type": "date", "pattern": "%Y" })));
    assert_eq!(format(5), Some(json!({ "type": "datetime", "pattern": "%b %d, %Y %I:%M %p" })));
    assert_eq!(format(6), None, "{}", cols[6]);
    assert_eq!(format(7), Some(json!({ "type": "number", "precision": 2 })));
    assert_eq!(format(8), Some(json!({ "type": "number", "precision": 0 })));
    for i in [1, 2, 5, 7, 8] {
        assert_eq!(cols[i]["format_source"], "default", "{}", cols[i]);
    }
    // A rank counts rows: a whole number, said by the decorator.
    assert_eq!((format(9), &cols[9]["format_source"]), (Some(json!({ "type": "number", "precision": 0 })), &json!("decorator")));
    // The projection's own over the decorator's.
    assert_eq!((format(10), &cols[10]["format_source"]), (Some(json!({ "type": "percent", "precision": 3 })), &json!("projection")));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_loader_refuses_what_a_client_could_not_show() {
    let root = std::env::temp_dir().join(format!("zsql-presented-bad-{}", std::process::id()));
    let field = |extra: &str| format!("  - type: dimension\n    name: Name\n    data_type: string\n{extra}    expression: name\n");
    for (extra, says) in [
        ("    format: nope\n", "not a format"),
        ("    format: 'html:<b>{{value}}</b>'\n", "display_type: html"),
        ("    format: { type: javascript, function: 'x => x' }\n", "not supported"),
        ("    format: { type: template, template: '/a/{{Other}}' }\n", "reads only {{value}}"),
        ("    display_type: sparkle\n", "x-"),
    ] {
        let e = presented(&root, &field(extra)).err().map(|e| e.to_string()).unwrap_or_default();
        assert!(e.contains(says), "{extra}: {e}");
    }
    let e = presented(
        &root,
        "  - type: measure\n    name: N\n    data_type: integer\n    display_type: transcript\n    expression: count(*)\n",
    )
    .err()
    .map(|e| e.to_string())
    .unwrap_or_default();
    assert!(e.contains("renders text"), "{e}");
    let _ = std::fs::remove_dir_all(&root);
}

/// Across every golden case, the columns a plan reports are the ones its
/// final SELECT names, each once and in order.
#[test]
fn every_planned_column_is_one_the_statement_selects() {
    let fx = Fixtures::open(Fixtures::default_root());
    let d = dialects();
    let mut models: std::collections::HashMap<String, Model> = Default::default();
    let mut checked = 0;
    for cases in fx.cases().expect("golden cases").into_values() {
        for case in cases {
            let model = models
                .entry(case.universe.clone())
                .or_insert_with(|| Model::build("g", &case.universe, fx.snapshot(&case.universe).expect("snapshot"), d).expect("universe"));
            let req = SqlRequest { spec: Some(case.spec.clone()), expr: None, context: case.context.clone() };
            let Ok(p) = model.plan_request(req, false, &unlimited) else { continue };
            let root = &p.plan.sql[p.plan.root_at..];
            let mut from = 0;
            for c in &p.plan.columns {
                let at = root[from..].find(&format!(" AS {}", quoted(&c.name))).map(|i| i + from);
                assert!(at.is_some(), "{}: column {:?} is not selected, in order, by\n{root}", case.id, c.name);
                from = at.unwrap() + 1;
            }
            checked += 1;
        }
    }
    assert!(checked > 100, "only {checked} cases planned");
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// A period comparison plans its comparison rows under the same date
/// filters a period earlier, each keeping its predicate: so a range
/// written as `>=` and `<=`, or a relative one, compares every period,
/// not the first alone.
#[test]
fn a_comparison_shifts_each_date_filter_and_keeps_its_predicate() {
    let root = std::env::temp_dir().join(format!("zsql-compare-{}", std::process::id()));
    let fields = "  - type: dimension
    name: Signed Up
    data_type: date
    expression: signed_up
  - type: measure
    name: Revenue
    data_type: decimal
    expression: sum(revenue)
";
    let model = presented(&root, fields).expect("loads");
    let plan = |filters: Value| {
        let spec = json!({
            "projections": [
                { "field": "Signed Up", "decorators": [{ "type": "truncate", "grain": "month" }] },
                { "field": "Revenue" },
                { "field": "Revenue", "decorators": [{ "type": "temporalize", "transform": "year_over_year" }] },
            ],
            "filters": filters,
        });
        model
            .sql(SqlRequest { spec: Some(spec), expr: None, context: None }, &unlimited)
            .map(|r| serde_json::to_value(&r).unwrap()["sql"].as_str().unwrap().to_string())
    };
    let date = |predicate: &str, value: &str| json!({ "field": "Signed Up", "predicate": predicate, "value": value });

    // A range written as two bounds: each bound moves back a year.
    let sql = plan(json!([date("greater_than_or_equal_to", "2024-01-01"), date("less_than_or_equal_to", "2024-12-31")])).unwrap();
    for held in [">= '2024-01-01'", "<= '2024-12-31'", ">= '2023-01-01'", "<= '2023-12-31'"] {
        assert!(sql.contains(held), "{held} in:\n{sql}");
    }
    assert!(!sql.contains("BETWEEN"), "no bound becomes a one-period window:\n{sql}");

    // Nothing widens to the month the rows are grouped by: a bound cut
    // short stays cut short a year back, so the months compare like for
    // like.
    let sql = plan(json!([date("greater_than", "2024-03-15"), date("less_than", "2024-09-15")])).unwrap();
    assert!(sql.contains("> '2024-03-15'") && sql.contains("< '2024-09-15'"), "{sql}");
    assert!(sql.contains("> '2023-03-15'") && sql.contains("< '2023-09-15'"), "{sql}");
    // An exact date keeps its predicate.
    let sql = plan(json!([date("equals", "2024-02-29")])).unwrap();
    assert!(sql.contains("= '2023-02-28'"), "the last day of a shorter month:\n{sql}");

    // between moves both ends, as it did.
    let sql = plan(json!([{ "field": "Signed Up", "predicate": "between", "value": "2024-01-01", "value_end": "2024-06-30" }])).unwrap();
    assert!(sql.contains("'2023-01-01'") && sql.contains("'2023-06-30'"), "{sql}");

    // A relative bound is a date by now, and moves the same way.
    let sql = plan(json!([date("greater_than_or_equal_to", "5q")])).unwrap();
    let ours = shifted_quarters();
    assert!(sql.contains(&format!(">= '{}'", ours.0)) && sql.contains(&format!(">= '{}'", ours.1)), "{ours:?}\n{sql}");

    // A test of null is the same a year earlier.
    let sql = plan(json!([{ "field": "Signed Up", "predicate": "is_not_null" }])).unwrap();
    assert_eq!(sql.matches("IS NOT NULL").count(), 2, "{sql}");

    let _ = std::fs::remove_dir_all(&root);
}

/// Where `5q` starts now, and a year before: what the planner's relative
/// dates make of it.
fn shifted_quarters() -> (String, String) {
    // A quarter's first day, so a year earlier is the year less one.
    use zsql_planner::sql::dates::{period, WeekStart};
    let a = period("5q", WeekStart::Monday).unwrap().start.format("%Y-%m-%d").to_string();
    let year: i32 = a[..4].parse().unwrap();
    (a.clone(), format!("{}{}", year - 1, &a[4..]))
}

#[test]
fn a_decorated_measure_keeps_its_sort() {
    let root = std::env::temp_dir().join(format!("zsql-decorated-sort-{}", std::process::id()));
    let model = presented(&root, PRESENTED).expect("loads");
    let sql = |p: Value| {
        let r = model.sql(SqlRequest { spec: Some(json!({ "projections": p })), expr: None, context: None }, &unlimited).expect("plans");
        serde_json::to_value(&r).unwrap()["sql"].as_str().unwrap().to_string()
    };
    for (what, p) in [
        (
            "share",
            json!([{ "field": "Account Name" }, { "field": "Revenue", "decorators": [{ "type": "contribute" }], "order_by": "desc" }]),
        ),
        (
            "calc share",
            json!([{ "field": "Account Name" }, { "calculation": true, "sql": "[Revenue] / [Accounts]", "alias": "Per", "decorators": [{ "type": "contribute" }], "order_by": "desc" }]),
        ),
        (
            "prior year",
            json!([
                { "field": "Signed Up", "decorators": [{ "type": "truncate", "grain": "month" }] },
                { "field": "Revenue" },
                { "field": "Revenue", "alias": "Last Year", "decorators": [{ "type": "temporalize", "transform": "year_over_year" }], "order_by": "desc" },
            ]),
        ),
    ] {
        let s = sql(p);
        assert!(s.contains("ORDER BY") && s.trim_end().ends_with(" desc"), "{what}: {s}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// A datasource's `week_start_day` decides where relative weeks start and
/// how week truncation is written; a query's `db_settings` still wins.
#[test]
fn a_datasource_names_where_its_weeks_start() {
    let root = std::env::temp_dir().join(format!("zsql-week-start-{}", std::process::id()));
    let fields = "  - type: dimension\n    name: Signed Up\n    data_type: date\n    expression: signed_up\n  - type: measure\n    name: Revenue\n    data_type: decimal\n    expression: sum(revenue)\n";
    let model = presented(&root, fields).expect("loads");
    let plan = |model: &Model, extra: Value| {
        let mut spec = json!({
            "projections": [{ "field": "Signed Up", "decorators": [{ "type": "truncate", "grain": "week" }] }, { "field": "Revenue" }],
            "filters": [{ "field": "Signed Up", "predicate": "equals", "value": "1w" }],
        });
        spec.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        // A Wednesday, so the two weeks start a day apart.
        let wednesday = zsql_planner::sql::dates::parse_fixed("2026-12-02 14:30:00").unwrap();
        let r = zsql_planner::sql::dates::with_now(wednesday, || {
            model.sql(SqlRequest { spec: Some(spec), expr: None, context: None }, &unlimited).expect("plans")
        });
        serde_json::to_value(&r).unwrap()["sql"].as_str().unwrap().to_string()
    };
    let monday = plan(&model, json!({}));
    assert!(monday.contains("BETWEEN '2026-11-23'::DATE AND '2026-11-29'::DATE"), "{monday}");
    assert!(!monday.contains("+ INTERVAL '1 DAY'"), "Postgres weeks start Monday as they are:\n{monday}");

    std::fs::write(root.join("datasources.yml"), "wh:\n  adapter: postgres\n  week_start_day: sunday\n").unwrap();
    let model = Model::from_dir(&root, crate::Trust::Owned, dialects()).expect("loads");
    let sunday = plan(&model, json!({}));
    assert!(sunday.contains("DATE_TRUNC('WEEK', T0.\"signed_up\" + INTERVAL '1 DAY') - INTERVAL '1 DAY'"), "{sunday}");
    // Last week moves with it: it starts the day before.
    let first = |sql: &str| sql.split("BETWEEN '").nth(1).unwrap()[..10].to_string();
    let (m, s) = (first(&monday), first(&sunday));
    let day = |d: &str| zsql_planner::sql::dates::parse_fixed(d).unwrap();
    assert_eq!((day(&m) - day(&s)).num_days(), 1, "{monday}\n{sunday}");

    let back = plan(&model, json!({ "db_settings": { "week_start_day": "monday" } }));
    assert_eq!(first(&back), m, "the query's setting wins:\n{back}");

    std::fs::write(root.join("datasources.yml"), "wh:\n  adapter: postgres\n  week_start_day: friday\n").unwrap();
    let err = Model::from_dir(&root, crate::Trust::Owned, dialects()).err().expect("refused").to_string();
    assert!(err.contains("week_start_day 'friday' should be sunday or monday"), "{err}");
    let _ = std::fs::remove_dir_all(&root);
}

/// Every dimension on a table plans a sample: the count names no
/// field, so it is hinted to the dimension's own tables, and one that
/// several facts reach is not refused as ambiguous (0.7.10 refused it).
#[test]
fn every_dimension_on_a_table_plans_a_sample() {
    let fx = Fixtures::open(Fixtures::default_root());
    let hash = fx.snapshot_hashes().expect("hashes").into_iter().next().expect("a universe");
    let mut snapshot = fx.snapshot(&hash).expect("snapshot");
    snapshot.security_policies.clear();
    let model = Model::build("p", "b", snapshot, dialects()).expect("universe");
    let s = model.semantic().snapshot();
    let mut failed = Vec::new();
    let mut planned = 0;
    for f in model.semantic().fields().iter().filter(|f| f.is_dimension() && f.sample_sql.is_none()) {
        if !s.expressions.iter().any(|e| e.field_id == f.id) {
            continue;
        }
        match model.sample_statement(f, Some(10), zsql_semantic::DEFAULT_SAMPLE_SIZE_MAX) {
            Ok(_) => planned += 1,
            Err(e) if e.message.contains("no field references") => failed.push(format!("{}: {}", f.name, e.message)),
            Err(_) => {}
        }
    }
    assert!(planned > 0, "no dimension planned a sample");
    assert!(failed.is_empty(), "refused as ambiguous:\n{}", failed.join("\n"));
}

/// A dimension's sample statement is the planner's: grouped, with a
/// count, two rows more than the size (one says the list was cut, one
/// is the null group's), planned once for each size. A `sample_sql` is
/// the statement, under that same limit.
#[test]
fn a_sample_statement_is_planned_once_and_asks_for_two_rows_more() {
    const MOST: i64 = zsql_semantic::DEFAULT_SAMPLE_SIZE_MAX;
    let fx = Fixtures::open(Fixtures::default_root());
    let hash = fx.snapshot_hashes().expect("hashes").into_iter().next().expect("a universe");
    let mut snapshot = fx.snapshot(&hash).expect("snapshot");
    snapshot.security_policies.clear();
    let own = "select  x,\n count(*) from t -- as written\n";
    let (planned_id, own_id) = {
        let on_a_table = |f: &&zsql_semantic::Field| f.is_dimension() && snapshot.expressions.iter().any(|e| e.field_id == f.id);
        let mut dims = snapshot.fields.iter().filter(on_a_table).map(|f| f.id);
        (dims.next().expect("a dimension"), dims.next().expect("a second"))
    };
    for f in &mut snapshot.fields {
        if f.id == own_id {
            f.sample_sql = Some(own.into());
        }
    }
    let model = Model::build("p", "b", snapshot, dialects()).expect("universe");
    let field = |id| model.semantic().fields().iter().find(|f| f.id == id).expect("the field");

    let planned = field(planned_id);
    // Off until the model says, and the refusal says what to set.
    let e = model.sampling_of(planned, true).unwrap_err();
    assert_eq!((e.class, e.kind), ("NotSampled", Kind::NotFound));
    assert!(e.message.contains("enable_sampling: true"), "{}", e.message);

    let s = model.sample_statement(planned, Some(25), MOST).expect("it plans");
    let sql = s.sql.to_lowercase();
    assert!(sql.contains("group by") && sql.contains("count(") && sql.contains("27"), "{}", s.sql);
    assert_eq!((s.own_sql, s.sample_size), (false, 25));
    assert_eq!(s.shape(), crate::Shape::Planned { size: 25 });
    assert!(std::sync::Arc::ptr_eq(&s, &model.sample_statement(planned, Some(25), MOST).unwrap()), "planned once");
    // Another size is another statement; no size is the field's own.
    assert_ne!(model.sample_statement(planned, Some(26), MOST).unwrap().sql, s.sql);
    assert_eq!(model.sample_statement(planned, None, MOST).unwrap().sample_size, planned.sample_size);
    assert!(model.sample_statement(planned, Some(0), MOST).is_err() && model.sample_statement(planned, Some(20_001), MOST).is_err());

    let theirs = model.sample_statement(field(own_id), Some(25), MOST).expect("it resolves");
    assert!(
        theirs.sql.contains("select  x,\n count(*) from t") && theirs.sql.contains("27") && !theirs.sql.contains("as written"),
        "theirs, with the limit and without the comment it ended in: {}",
        theirs.sql
    );
    assert_eq!((theirs.own_sql, theirs.sample_size, theirs.shape()), (true, 25, crate::Shape::Own { size: 25 }));
    assert_eq!(theirs.rows_read(), 27);
    // A size is a statement of its own for a sample_sql too, and the
    // field's own when none is said.
    let own_field = field(own_id);
    assert!(model.sample_statement(own_field, Some(40), MOST).unwrap().sql.contains("42"));
    assert_eq!(model.sample_statement(own_field, None, MOST).unwrap().sample_size, own_field.sample_size);
    assert!(model.sample_statement(own_field, Some(20_001), MOST).is_err());
    // A field's own size above a server's ceiling is lowered to it, and
    // says so; a size asked for above it is refused. A server may set
    // the ceiling higher or lower.
    let capped = model.sample_statement(planned, None, 3).expect("it plans");
    assert_eq!((capped.sample_size, capped.capped_from), (3, Some(planned.sample_size)));
    assert_eq!(model.sample_statement(planned, None, MOST).unwrap().capped_from, None);
    assert!(model.sample_statement(planned, Some(4), 3).unwrap_err().message.contains("between 1 and 3"));
    assert_eq!(model.sample_statement(planned, Some(3), 3).unwrap().capped_from, None, "asked for, not lowered");
    assert!(model.sample_statement(planned, Some(30_000), 50_000).is_ok(), "a server may raise it");
    // A server that does not run a sample_sql says so.
    let mut marked = field(own_id).clone();
    marked.enable_sampling = true;
    assert!(model.sampling_of(&marked, true).is_ok());
    assert!(model.sampling_of(&marked, false).unwrap_err().message.contains("ZSQL_SAMPLE_SQL"));

    assert_eq!(model.sample_expiry_of(planned, &s.datasource_uid), (zsql_semantic::SampleExpiry::DEFAULT, "default"));
    assert!(model.autosample_of(&s.datasource_uid));
}

/// A measure no table holding it can take beside the query's
/// dimensions is refused naming those dimensions, each with the tables
/// that hold it: a truncated one as much as a plain one. The tables are
/// picked by the measures alone, and the refusal once named the
/// dimensions that picking used, which are none: "()".
#[test]
fn a_measure_that_reaches_no_dimension_names_the_dimensions_and_their_tables() {
    let root = std::env::temp_dir().join(format!("zsql-unreached-{}", std::process::id()));
    presented(&root, PRESENTED).expect("loads");
    std::fs::write(
        root.join("models/tbl.chats.yml"),
        "name: Chats\nphysical_name: chats\ndatasource: wh\ncost: 1\nfields:\n  - type: dimension\n    name: Chat Date\n    data_type: date\n    expression: started_at\n",
    )
    .unwrap();
    let model = Model::from_dir(&root, crate::Trust::Owned, dialects()).expect("loads");
    for date in [json!({ "field": "Chat Date" }), json!({ "field": "Chat Date", "decorators": [{ "type": "truncate", "grain": "month" }] })]
    {
        let e = model
            .sql(SqlRequest { spec: Some(json!({ "projections": [date, { "field": "Revenue" }] })), expr: None, context: None }, &unlimited)
            .unwrap_err()
            .to_string();
        assert!(e.contains("reaches every dimension of the query (Chat Date (Chats))"), "{e}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

const PLACES: &str = "  - type: dimension
    name: Country
    data_type: string
    geo: country
    expression: country
  - type: dimension
    name: State
    data_type: string
    geo: { level: state, coding: code, country: us }
    expression: state
  - type: dimension
    name: Region
    data_type: string
    geo:
      level: state
      coding: code
      country: US
      members:
        Northeast: [MD, VA, NY]
        EMEA: { level: country, coding: iso2, members: [GB, FR, ES] }
    expression: region
  - type: dimension
    name: Ordered
    data_type: date
    geo: city
    expression: ordered
  - type: measure
    name: Revenue
    data_type: decimal
    expression: sum(revenue)
";

#[test]
fn a_fields_geo_goes_out_with_its_columns_and_in_fields() {
    let root = std::env::temp_dir().join(format!("zsql-places-{}", std::process::id()));
    let model = presented(&root, PLACES).expect("loads");
    let cols = columns_of(
        &model,
        json!({ "projections": [
            { "field": "Country" }, { "field": "State" }, { "field": "Region" }, { "field": "Revenue" },
            { "field": "Ordered", "decorators": [{ "type": "extract", "extract": "month_name" }] }
        ] }),
    );
    assert_eq!(cols[0]["geo"], json!({ "level": "country", "coding": "name" }));
    assert_eq!(cols[1]["geo"], json!({ "level": "state", "coding": "code", "country": "US" }));
    let region = json!({ "level": "state", "coding": "code", "country": "US", "members": {
        "Northeast": { "level": "state", "coding": "code", "country": "US", "members": ["MD", "VA", "NY"] },
        "EMEA": { "level": "country", "coding": "iso2", "members": ["GB", "FR", "ES"] } } });
    assert_eq!(cols[2]["geo"], region);
    assert!(cols[3].get("geo").is_none(), "{}", cols[3]);
    // An extract makes the value something else: no longer a place.
    assert!(cols[4].get("geo").is_none(), "{}", cols[4]);

    let f = model.fields("Region", false);
    assert_eq!(f["fields"][0]["geo"], region);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_loader_refuses_a_geo_a_client_could_not_draw() {
    let root = std::env::temp_dir().join(format!("zsql-places-bad-{}", std::process::id()));
    let field = |extra: &str| format!("  - type: dimension\n    name: Name\n    data_type: string\n{extra}    expression: name\n");
    for (extra, says) in [
        ("    geo: planet\n", "is not one of"),
        ("    geo: { level: state, coding: code }\n", "need their country"),
        ("    geo: { level: continent, country: US }\n", "state, county, city or postal_code"),
        ("    geo: latitude\n", "is a number"),
        ("    geo: [state]\n", "geo must be"),
    ] {
        let e = presented(&root, &field(extra)).err().map(|e| e.to_string()).unwrap_or_default();
        assert!(e.contains(says), "{extra}: {e}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

const PARENTED: &str = "  - type: dimension
    name: Country
    data_type: string
    geo: { level: country, coding: iso2 }
    expression: country
  - type: dimension
    name: Province
    data_type: string
    geo: { level: state, coding: code, country_field: Country }
    expression: province
  - type: dimension
    name: State Name
    data_type: string
    expression: state_name
  - type: dimension
    name: City
    data_type: string
    geo: { level: city, state_field: State Name, country_field: Country }
    expression: city
  - type: dimension
    name: Pickup
    data_type: string
    geo: { level: point, coding: wkt }
    expression: pickup
  - type: measure
    name: Revenue
    data_type: decimal
    expression: sum(revenue)
";

#[test]
fn a_geo_names_its_parent_by_a_dimension_and_a_result_by_its_column() {
    let root = std::env::temp_dir().join(format!("zsql-geo-parents-{}", std::process::id()));
    let model = presented(&root, PARENTED).expect("loads");
    // In fields: the dimension it names, and how its values are spelled.
    let f = model.fields("Province", false);
    let uid = model.fields("Country", false)["fields"][0]["uid"].clone();
    assert_eq!(
        f["fields"][0]["geo"],
        json!({ "level": "state", "coding": "code", "country_field": { "name": "Country", "uid": uid, "coding": "iso2" } })
    );
    let plan = |spec: Value| {
        let r = model.sql(SqlRequest { spec: Some(spec), expr: None, context: None }, &unlimited).expect("plans");
        serde_json::to_value(&r).unwrap()
    };

    // Projected, even hidden: the column that holds each row's country.
    let r = plan(json!({ "projections": [{ "field": "Province" }, { "field": "Country", "hidden": true }, { "field": "Revenue" }] }));
    assert_eq!(r["columns"][0]["geo"], json!({ "level": "state", "coding": "code", "country": { "column": "Country", "coding": "iso2" } }));
    assert!(r.get("warnings").is_none_or(|w| w.as_array().is_some_and(|w| w.is_empty())), "{r}");

    // Not projected: planned all the same, and the warning says what to add.
    let r = plan(json!({ "projections": [{ "field": "City" }, { "field": "Revenue" }] }));
    assert_eq!(r["columns"][0]["geo"], json!({ "level": "city" }));
    let codes: Vec<&str> = r["warnings"].as_array().unwrap().iter().map(|w| w["code"].as_str().unwrap()).collect();
    assert_eq!(codes, ["geo_country_not_projected", "geo_state_not_projected"], "{r}");
    assert!(r["warnings"][0]["message"].as_str().unwrap().contains("add Country"), "{r}");
    assert_eq!(r["warnings"][0]["projection"], "City");

    // A parent with no geo of its own is spelled by name.
    let r = plan(json!({ "projections": [{ "field": "City" }, { "field": "State Name" }, { "field": "Country" }] }));
    assert_eq!(
        r["columns"][0]["geo"],
        json!({ "level": "city", "country": { "column": "Country", "coding": "iso2" }, "state": { "column": "State Name", "coding": "name" } })
    );

    // A point is one value holding both coordinates.
    let r = plan(json!({ "projections": [{ "field": "Pickup" }] }));
    assert_eq!(r["columns"][0]["geo"], json!({ "level": "point", "coding": "wkt" }));
    let _ = std::fs::remove_dir_all(&root);
}

/// A county names its state by a dimension in any coding, as a city
/// does; by name alone it loads with a warning that carries its code,
/// and by FIPS code it is exact alone.
#[test]
fn a_county_names_its_state_and_a_bare_name_is_warned_of() {
    let root = std::env::temp_dir().join(format!("zsql-geo-county-{}", std::process::id()));
    let counties = format!(
        "{PARENTED}  - type: dimension\n    name: County\n    data_type: string\n    geo: {{ level: county, state_field: Province }}\n    expression: county\n\
         \x20 - type: dimension\n    name: County FIPS\n    data_type: integer\n    geo: {{ level: county, coding: fips }}\n    expression: county_fips\n\
         \x20 - type: dimension\n    name: County Name\n    data_type: string\n    geo: county\n    expression: county_name\n"
    );
    let model = presented(&root, &counties).expect("loads");
    let bare: Vec<&String> = model.warnings.iter().filter(|w| w.contains("geo_county_without_state")).collect();
    assert_eq!(bare.len(), 1, "only the county with neither: {:?}", model.warnings);
    assert!(bare[0].contains("Field County Name"), "{bare:?}");

    let province = model.fields("Province", false)["fields"][0]["uid"].clone();
    assert_eq!(
        model.fields("County", false)["fields"][0]["geo"],
        json!({ "level": "county", "coding": "name", "state_field": { "name": "Province", "uid": province, "coding": "code" } })
    );
    assert_eq!(model.fields("County FIPS", false)["fields"][0]["geo"], json!({ "level": "county", "coding": "fips", "country": "US" }));
    let plan = |spec: Value| {
        let r = model.sql(SqlRequest { spec: Some(spec), expr: None, context: None }, &unlimited).expect("plans");
        serde_json::to_value(&r).unwrap()
    };
    let r = plan(json!({ "projections": [{ "field": "County" }, { "field": "Province" }, { "field": "Revenue" }] }));
    assert_eq!(r["columns"][0]["geo"], json!({ "level": "county", "coding": "name", "state": { "column": "Province", "coding": "code" } }));
    let r = plan(json!({ "projections": [{ "field": "County" }, { "field": "Revenue" }] }));
    assert_eq!(r["warnings"][0]["code"], "geo_state_not_projected", "{r}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_loader_refuses_a_parent_a_client_could_not_read() {
    let root = std::env::temp_dir().join(format!("zsql-geo-parents-bad-{}", std::process::id()));
    let with = |geo: &str| {
        format!("{PARENTED}  - type: dimension\n    name: Place\n    data_type: string\n    geo: {geo}\n    expression: place\n")
    };
    for (geo, says) in [
        ("{ level: state, country_field: Nowhere }", "there is no dimension named Nowhere"),
        ("{ level: state, country_field: Province }", "Province is a state place, not a country"),
        ("{ level: country, country_field: Country }", "goes on a state, county, city, postal_code level"),
        ("{ level: state, state_field: State Name }", "goes on a county, city, postal_code level"),
        ("{ level: state, country: US, country_field: Country }", "country or country_field, not both"),
        ("{ level: state, country_field: Country, members: { East: [MD] } }", "not one with members"),
        ("{ level: city, country_field: Place }", "cannot be its own country"),
        ("{ level: point, members: { A: [x] } }", "takes no members"),
        ("{ level: point, coding: latlon }", "coded as latlng, wkt, geojson"),
    ] {
        let err = presented(&root, &with(geo)).err().unwrap_or_else(|| panic!("{geo} loads")).to_string();
        assert!(err.contains(says), "{geo}: {err}");
    }
    let err = presented(
        &root,
        &format!("{PARENTED}  - type: dimension\n    name: Spot\n    data_type: decimal\n    geo: point\n    expression: spot\n"),
    )
    .err()
    .expect("a number is not a point")
    .to_string();
    assert!(err.contains("use latitude and longitude"), "{err}");

    // A parent on a table nothing joins is never projected beside it.
    let _ = presented(&root, &with("{ level: state, country_field: Market }"));
    std::fs::write(
        root.join("models/tbl.markets.yml"),
        "name: Markets\nphysical_name: markets\ndatasource: wh\ncost: 1\nfields:\n  - type: dimension\n    name: Market\n    data_type: string\n    geo: country\n    expression: market\n",
    )
    .unwrap();
    let err = Model::from_dir(&root, crate::Trust::Owned, dialects()).err().expect("unjoined").to_string();
    assert!(err.contains("no table reaches both Place and Market"), "{err}");
    let _ = std::fs::remove_dir_all(&root);
}
