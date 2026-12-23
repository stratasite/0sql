//! The tests a project carries under tests/: in folders, with filters
//! or a whole spec, planned for a security context of the test's own
//! or its file's.

use std::path::{Path, PathBuf};

use serde_json::Value;
use zsql_core::{Model, Trust};
use zsql_dialect::Dialects;

fn dialects() -> &'static Dialects {
    Box::leak(Box::new(Dialects::builtin()))
}

fn project(name: &str, tests: &[(&str, &str)]) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("zsql-project-tests-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("models")).unwrap();
    std::fs::write(dir.join("project.yml"), "name: P\nuid: p\n").unwrap();
    std::fs::write(dir.join("datasources.yml"), "wh:\n  adapter: postgres\n").unwrap();
    std::fs::write(
        dir.join("models/tbl.orders.yml"),
        "name: Orders\nphysical_name: orders\ndatasource: wh\ncost: 1\nfields:\n\
         \x20 - type: dimension\n    name: Region\n    data_type: string\n    expression: region\n\
         \x20 - type: dimension\n    name: Status\n    data_type: string\n    expression: status\n\
         \x20 - type: measure\n    name: Revenue\n    data_type: decimal\n    expression: sum(amount)\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("security.yml"),
        "policies:\n\
         \x20 - name: regions\n    mode: filter_data\n    context_dimension: Region\n    triggers:\n      field_names: [Revenue]\n\
         \x20   permission_resolution:\n      source: groups\n      value_from: name\n      unresolved: deny\n",
    )
    .unwrap();
    for (path, body) in tests {
        let file = dir.join("tests").join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, body).unwrap();
    }
    dir
}

fn run(dir: &Path) -> (Model, Value) {
    let m = Model::from_dir(dir, Trust::Owned, dialects()).unwrap();
    let r = m.run_tests().unwrap();
    (m, r)
}

fn result<'a>(r: &'a Value, name: &str) -> &'a Value {
    r["results"].as_array().unwrap().iter().find(|t| t["name"] == name).unwrap_or_else(|| panic!("no result {name}: {r}"))
}

#[test]
fn tests_in_folders_run_sorted_by_path_and_name_their_file_by_it() {
    let dir = project(
        "folders",
        &[
            ("top.yml", "name: top\nprojections: [Status]\nassert_regex: status\n"),
            ("sales/margin.yml", "name: sales margin\nprojections: [Status]\nassert_regex: status\n"),
            ("ops/deep/margin.yml", "name: ops margin\nprojections: [Status]\nassert_regex: status\n"),
        ],
    );
    let (_, r) = run(&dir);
    let files: Vec<&str> = r["results"].as_array().unwrap().iter().map(|t| t["file"].as_str().unwrap()).collect();
    assert_eq!(files, ["ops/deep/margin.yml", "sales/margin.yml", "top.yml"]);
    assert_eq!(r["passed"], 3);
    // A passing test says what it planned.
    assert!(result(&r, "top")["generated_sql"].as_str().unwrap().contains("status"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn filters_and_a_whole_spec_are_planned() {
    let dir = project(
        "filters",
        &[
            (
                "filtered.yml",
                "name: filtered\nprojections: [Status]\nfilters:\n  - field: Region\n    predicate: equals\n    value: EMEA\nassert_regex: EMEA\n",
            ),
            ("spec.yml", "name: spec\nspec:\n  projections:\n    - field: Status\n  filters:\n    - field: Region\n      predicate: equals\n      value: APAC\nassert_regex: APAC\n"),
        ],
    );
    let (_, r) = run(&dir);
    assert_eq!(r["failed"], 0, "{r}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_security_context_is_the_tests_own_else_its_files() {
    let dir = project(
        "context",
        &[
            ("none.yml", "name: none\nprojections: [Region, Revenue]\nassert_regex: .\n"),
            (
                "shared.yml",
                "security_context:\n  groups:\n    - name: EMEA\ntests:\n\
                 \x20 - name: from the file\n    projections: [Region, Revenue]\n    assert_regex: EMEA\n\
                 \x20 - name: its own\n    projections: [Region, Revenue]\n    security_context: { groups: [{ name: APAC }] }\n    assert_regex: APAC\n",
            ),
        ],
    );
    let (m, r) = run(&dir);
    assert_eq!(r["failed"], 0, "{r}");
    let own = result(&r, "its own")["generated_sql"].as_str().unwrap();
    assert!(!own.contains("EMEA"), "a test's own context replaces its file's whole: {own}");
    assert_eq!(result(&r, "from the file")["file"], "shared.yml");
    assert_eq!(m.tests.len(), 3);

    // What a deploy keeps, it brings back the same.
    let kept = dir.join("kept");
    m.write(&kept).unwrap();
    let back = Model::from_stored(&kept, "p", "main", dialects()).unwrap();
    assert_eq!(back.run_tests().unwrap(), r);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_test_stored_before_specs_were_kept_still_runs() {
    let dir = project("stored", &[("a.yml", "name: a\nprojections: [Status]\nassert_regex: status\n")]);
    let m = Model::from_dir(&dir, Trust::Owned, dialects()).unwrap();
    let kept = dir.join("kept");
    m.write(&kept).unwrap();
    std::fs::write(
        kept.join(zsql_core::TESTS_FILE),
        r#"[{"file":"a.yml","name":"a","projections":["Status"],"assert_sql":null,"assert_regex":"status"}]"#,
    )
    .unwrap();
    let back = Model::from_stored(&kept, "p", "main", dialects()).unwrap();
    assert_eq!(back.run_tests().unwrap()["passed"], 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_unknown_key_warns_and_a_bad_shape_is_refused() {
    let dir = project("keys", &[("a.yml", "name: a\nprojections: [Status]\nfilter: [x]\nassert_regex: status\n")]);
    let m = Model::from_dir(&dir, Trust::Owned, dialects()).unwrap();
    assert!(m.warnings.iter().any(|w| w.contains("tests/a.yml") && w.contains("unknown key 'filter'")), "{:?}", m.warnings);

    for (body, said) in [
        ("name: a\nprojections: [Status]\nspec: { projections: [{ field: Status }] }\nassert_regex: x\n", "not both"),
        ("name: a\nspec: { projections: [{ field: Status }], bogus: 1 }\nassert_regex: x\n", "spec:"),
        ("name: a\nprojections: [Status]\nsecurity_context: { role: x }\nassert_regex: x\n", "security_context:"),
        (
            "tests:\n  - { name: a, projections: [Status], assert_regex: x }\n  - { name: a, projections: [Status], assert_regex: x }\n",
            "two tests in this file are named 'a'",
        ),
    ] {
        std::fs::write(dir.join("tests/a.yml"), body).unwrap();
        let err = Model::from_dir(&dir, Trust::Owned, dialects()).err().expect(body).to_string();
        assert!(err.contains(said), "{body} → {err}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Every project under fixtures/projects passes the tests it carries.
#[test]
fn the_fixture_projects_pass_their_own_tests() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/projects");
    for name in ["grocery-store", "tpcds"] {
        let (_, r) = run(&root.join(name));
        assert_eq!(r["failed"], 0, "{name}: {r:#}");
        assert!(r["passed"].as_u64().unwrap() >= 1, "{name}: {r:#}");
    }
}
