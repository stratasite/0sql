//! Printing what a query answered, whether it was planned here or on a
//! server: both produce the same JSON shapes, so one set of printers
//! serves both.

use anyhow::Result;
use serde_json::Value;

pub fn print_json(v: &Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(v)?);
    Ok(())
}

/// The line above every statement: which datasource runs it. A SQL
/// comment, so the output stays pasteable into a client.
pub fn datasource_line(v: &Value) -> String {
    // The key, as datasources.yml and -d spell it; the display name after.
    match (v["datasource_uid"].as_str(), v["datasource"].as_str()) {
        (Some(uid), Some(name)) if name != uid => format!("-- datasource: {uid} ({name}, {})", v["adapter"].as_str().unwrap_or("?")),
        (Some(uid), _) => format!("-- datasource: {uid} ({})", v["adapter"].as_str().unwrap_or("?")),
        (None, name) => format!("-- datasource: {}", name.unwrap_or("?")),
    }
}

/// A total level after its detail: what it keeps, where it runs, what
/// it leaves out, and its statement.
pub fn print_level(level: &Value) {
    let names: Vec<&str> = level["level"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    println!();
    if names.is_empty() {
        println!("-- total: grand total");
    } else {
        println!("-- total by: {}", names.join(", "));
    }
    println!("{}", datasource_line(level));
    let absent: Vec<&str> = level["absent"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    if !absent.is_empty() {
        println!("-- absent: {}", absent.join(", "));
    }
    for f in level["dropped_filters"].as_array().into_iter().flatten() {
        println!("-- filter not applied: {f}");
    }
    println!("{}", level["sql"].as_str().unwrap_or(""));
}

/// How each item of an expression line was read, when the query came from one.
pub fn items(v: &Value) -> Vec<String> {
    v["items"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()
}

/// One line per reference that resolved by near match.
pub fn corrections(v: &Value) -> Vec<String> {
    v["corrections"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| format!("{} → {} (~{})", c["term"].as_str().unwrap_or(""), c["field_name"].as_str().unwrap_or(""), c["score"]))
        .collect()
}

/// One line per warning: what the plan did not apply as written.
pub fn warnings(v: &Value) -> Vec<String> {
    v["warnings"].as_array().into_iter().flatten().map(|w| format!("warning: {}", w["message"].as_str().unwrap_or(""))).collect()
}

/// The SQL answer as text: how the items were read, the corrections,
/// the datasource line, the statement.
pub fn print_sql(v: &Value, style: &dyn Fn(&str) -> String, emphasis: &dyn Fn(&str) -> String) {
    for i in items(v) {
        println!("{}", style(&i));
    }
    for c in corrections(v) {
        println!("{}", style(&c));
    }
    for w in warnings(v) {
        eprintln!("{w}");
    }
    println!("{}", style(&datasource_line(v)));
    println!("{}", emphasis(v["sql"].as_str().unwrap_or("")));
}

/// The explain answer as text: the SQL, the node graph from the root down,
/// and what each phase cost. `origin` says who planned it: `server` or
/// `local`.
pub fn print_explain(v: &Value, style: &dyn Fn(&str) -> String, origin: &str) {
    for i in items(v) {
        println!("{}", style(&i));
    }
    for c in corrections(v) {
        println!("{}", style(&c));
    }
    for w in warnings(v) {
        eprintln!("{w}");
    }
    println!("{}", style(&datasource_line(v)));
    println!("{}", v["sql"].as_str().unwrap_or(""));
    let nodes = v["nodes"].as_array().cloned().unwrap_or_default();
    if nodes.is_empty() {
        return;
    }
    println!();
    println!("{}", style(&format!("-- {} nodes", nodes.len())));
    fn walk(n: &Value, depth: usize, via: &str, nodes: &[Value], style: &dyn Fn(&str) -> String) {
        let by_id = |id: u64| nodes.iter().find(|n| n["id"].as_u64() == Some(id));
        let pad = "  ".repeat(depth);
        let mut head = format!("{pad}{via}{} {}", n["kind"].as_str().unwrap_or("?"), n["alias"].as_str().unwrap_or(""));
        if let Some(t) = n["table"].as_str() {
            head.push_str(&format!(" on {t}"));
            if let Some(d) = n["datasource"].as_str() {
                head.push_str(&format!(" ({d})"));
            }
        }
        if let Some(j) = n["join_type"].as_str() {
            head.push_str(&format!(" {j} join"));
        }
        if n["group_by"].as_bool() == Some(true) {
            head.push_str(" group by");
        }
        if n["segment"].as_bool() == Some(true) {
            head.push_str(" [segment]");
        }
        if let Some(t) = n["transform"].as_str() {
            head.push_str(&format!(" [{t}]"));
        }
        if let Some(p) = n["purpose"].as_str() {
            head.push_str(&format!(" [{p}]"));
        }
        println!("{head}");
        let list = |label: &str, key: &str| {
            let items: Vec<&str> = n[key].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            if !items.is_empty() {
                println!("{pad}    {}", style(&format!("{label}: {}", items.join(", "))));
            }
        };
        list("paths", "paths");
        list("projections", "projections");
        list("filters", "filters");
        list("security", "security_filters");
        list("masks", "security_masks");
        for s in n["strategies"].as_array().into_iter().flatten() {
            if let Some(c) = s["node"].as_u64().and_then(by_id) {
                walk(c, depth + 1, &format!("{} <- ", s["kind"].as_str().unwrap_or("strategy")), nodes, style);
            }
        }
        for c in n["inputs"].as_array().into_iter().flatten().filter_map(Value::as_u64).filter_map(by_id) {
            walk(c, depth + 1, "", nodes, style);
        }
    }
    if let Some(root) = nodes.iter().find(|n| n["root"].as_bool() == Some(true)) {
        walk(root, 0, "", &nodes, style);
    }
    let phases: Vec<String> =
        v["phases"].as_array().into_iter().flatten().map(|p| format!("{} {}", p["name"].as_str().unwrap_or(""), p["us"])).collect();
    println!();
    println!(
        "{}",
        style(&format!(
            "-- {origin} {} us: parser {} us, plan {} us",
            v["timings"]["total_us"], v["timings"]["parser_us"], v["timings"]["plan_us"]
        ))
    );
    println!("{}", style(&format!("-- phases (us): {}", phases.join(", "))));
}

pub fn print_explore(v: &Value, style: &dyn Fn(&str) -> String, origin: &str) {
    let mut counts = Vec::new();
    for (key, label) in [("dimensions", "dim"), ("measures", "msr")] {
        let fields = v[key].as_array().cloned().unwrap_or_default();
        for f in &fields {
            let tables: Vec<&str> = f["tables"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            let near = match f["score"].as_f64() {
                Some(s) if s < 1.0 => format!(" ~{s:.2}"),
                _ => String::new(),
            };
            println!(
                "{:<40} {} {:<32} {}{near}",
                f["uid"].as_str().unwrap_or(""),
                label,
                f["name"].as_str().unwrap_or(""),
                style(&tables.join(", "))
            );
        }
        counts.push(format!("{} {key}", fields.len()));
    }
    println!("{}", style(&format!("-- can add {} · {origin} {} us", counts.join(", "), v["total_us"])));
}

pub fn print_fields(v: &Value) {
    for f in v["fields"].as_array().into_iter().flatten() {
        let kind = match f["kind"].as_str() {
            Some("dimension") => "dim",
            Some("measure") => "msr",
            _ => "?",
        };
        let near = match f["score"].as_f64() {
            Some(s) if s < 1.0 => format!(" ~{s:.2}"),
            _ => String::new(),
        };
        println!(
            "{:<40} {} {}{}{near}",
            f["uid"].as_str().unwrap_or(""),
            kind,
            f["name"].as_str().unwrap_or(""),
            if f["hidden"].as_bool().unwrap_or(false) { " (hidden)" } else { "" }
        );
    }
}

pub fn print_tables(v: &Value) {
    for t in v["tables"].as_array().into_iter().flatten() {
        println!(
            "{:<32} {:<32} {} cost {}",
            t["uid"].as_str().unwrap_or(""),
            t["physical_name"].as_str().unwrap_or(""),
            t["datasource"].as_str().unwrap_or("?"),
            t["cost"]
        );
    }
}

pub fn print_values(v: &Value) {
    let name = v["name"].as_str().or(v["field"].as_str()).unwrap_or("");
    // A read that started the sample and did not wait it out.
    if v["status"] == "sampling" {
        println!(
            "{name:<40} is being sampled (job {}): ask again in a moment",
            v["job"]["id"].as_str().or(v["job"].as_str()).unwrap_or("")
        );
        return;
    }
    let values = v["values"].as_array().cloned().unwrap_or_default();
    let (offset, matched) = (v["offset"].as_u64().unwrap_or(0), v["matched"].as_u64().unwrap_or(values.len() as u64));
    let range = if values.is_empty() { "none".to_string() } else { format!("{}-{}", offset + 1, offset + values.len() as u64) };
    let whole = if v["complete"] == true { "every value" } else { "the most frequent" };
    let stale = if v["status"] == "stale" { ", stale" } else { "" };
    println!("{name:<40} {range} of {matched} ({whole}; sampled {}{stale})", v["sampled_at"].as_str().unwrap_or("?"));
    for x in &values {
        let value = x[0].as_str().map_or_else(|| x[0].to_string(), str::to_string);
        match x[1].as_i64() {
            Some(n) => println!("    {value:<60} {n}"),
            None => println!("    {value}"),
        }
    }
    if let Some(next) = v["next_offset"].as_u64() {
        println!("    ... more: --offset {next}");
    }
}

/// The samples of a request or of a branch, a line for each field.
pub fn print_samples(v: &Value) {
    for s in v["samples"].as_array().into_iter().flatten() {
        let field = s["field"].as_str().unwrap_or("");
        let status = s["status"].as_str().unwrap_or("");
        let mut said = Vec::new();
        if let Some(how) = s["how"].as_str() {
            said.push(how.to_string());
        }
        if let Some(n) = s["values"].as_u64() {
            said.push(format!("{n} values{}", if s["complete"] == false { ", the most frequent" } else { "" }));
        }
        if let Some(at) = s["sampled_at"].as_str() {
            said.push(format!("sampled {at}"));
        }
        if let Some(why) = s["stale_because"].as_str() {
            said.push(why.to_string());
        }
        if let Some(job) = s["pending_job"].as_str().or(s["job"].as_str()).filter(|_| !matches!(status, "fresh" | "stale" | "succeeded")) {
            said.push(format!("job {job}"));
        }
        if let Some(why) = s["why"].as_str().or(s["error"].as_str()).or(s["last_error"].as_str()) {
            said.push(why.to_string());
        }
        println!("{field:<40} {status:<10} {}", said.join(", "));
    }
    if let Some(id) = v["id"].as_str().filter(|_| v["status"] == "running") {
        println!("still sampling: `zsql sample --status` shows how each stands (jobs {id})");
    }
}

/// The deploy, validate or check answer: counts, warnings, test results.
pub fn print_deploy(v: &Value) -> bool {
    let validated = v["validated_only"].as_bool().unwrap_or(false);
    println!(
        "{} {}/{}: {} tables, {} fields, {} joins, {} paths, {} policies, {} sampled dimensions",
        if validated { "validated" } else { "deployed" },
        v["project"].as_str().unwrap_or(""),
        v["branch"].as_str().unwrap_or(""),
        v["tables"],
        v["fields"],
        v["joins"],
        v["paths"],
        v["policies"],
        v["sampled"]
    );
    for w in v["warnings"].as_array().into_iter().flatten() {
        println!("warning: {}", w.as_str().unwrap_or(""));
    }
    // What became of each datasource's credential on the server.
    for (datasource, became) in v["credentials"].as_object().into_iter().flatten() {
        let said = match became.as_str().unwrap_or("") {
            "set" => "its credential is the one this deploy carried",
            "kept" => "the credential the server had is kept",
            "dropped" => {
                "the credential the server had is gone: this deploy carried none, and it was cleared or the datasource points elsewhere"
            }
            _ => "no credential held: a run sends one in its request where the warehouse asks for one",
        };
        println!("{datasource}: {said}");
    }
    let catalog_ok = if v["catalog"].is_object() { crate::commands::catalog_check::print(&v["catalog"]) } else { true };
    print_tests(&v["test_results"]) && catalog_ok
}

/// Whether a check passed, for the callers that print the JSON instead
/// of the lines. The same judgment as [`print_deploy`], without the
/// printing.
pub fn deploy_ok(v: &Value) -> bool {
    tests_passed(&v["test_results"]) && !v["catalog"]["fails"].as_bool().unwrap_or(false)
}

/// The same for test results alone: no test failed, and a shape with no
/// results at all has nothing that could have.
pub fn tests_passed(t: &Value) -> bool {
    t["results"].as_array().is_none_or(|r| r.is_empty()) || t["failed"].as_u64().unwrap_or(0) == 0
}

/// Prints test results; true when none failed.
pub fn print_tests(t: &Value) -> bool {
    let results = t["results"].as_array().cloned().unwrap_or_default();
    if results.is_empty() {
        if t.is_object() {
            println!("no tests (tests/**/*.yml)");
        }
        return true;
    }
    for r in &results {
        let status = r["status"].as_str().unwrap_or("?");
        println!("{:<6} {}", status.to_uppercase(), r["name"].as_str().unwrap_or(""));
        if status != "passed" {
            if let Some(m) = r["message"].as_str() {
                println!("       {m}");
            }
            if let Some(sql) = r["generated_sql"].as_str() {
                println!("       --- generated\n{}", indent(sql));
            }
            if let Some(sql) = r["expected_sql"].as_str() {
                println!("       --- expected\n{}", indent(sql));
            }
        }
    }
    println!("tests: {} passed, {} failed", t["passed"], t["failed"]);
    tests_passed(t)
}

fn indent(s: &str) -> String {
    s.lines().map(|l| format!("       {l}")).collect::<Vec<_>>().join("\n")
}
