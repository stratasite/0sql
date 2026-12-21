use std::path::{Path, PathBuf};

use zsql_dialect::Dialects;
use zsql_semantic::Snapshot;

use crate::builder::Builder;
use crate::error::Result;

/// A loaded project: the snapshot, with paths formed, and what the loader
/// noticed but did not refuse.
#[derive(Debug)]
pub struct Loaded {
    pub snapshot: Snapshot,
    pub warnings: Vec<String>,
    pub tests: Vec<ProjectTest>,
    /// Everything the load depends on, each once, in the order it was
    /// met: every file read, imports included; the directories walked
    /// for model and test files, whose modification time moves when a
    /// file is added or removed; and the optional files (project.yml,
    /// security.yml) whether or not they exist, since
    /// their appearing is a change too. What a watcher stats to know
    /// the model moved, and what a cache would key on.
    pub sources: Vec<PathBuf>,
    /// What each step of the load cost, in microseconds, in order.
    pub phases: Vec<(&'static str, u128)>,
}

/// One test from `tests/**/*.yml`: a spec to plan, who to plan it for,
/// and what the SQL must equal or match. A file holds one test, or a
/// `tests:` list of them under a `security_context` they share.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ProjectTest {
    /// The file's path under `tests/`, `/`-separated: `sales/margin.yml`.
    /// Nothing of the directory the project was loaded from.
    pub file: String,
    pub name: String,
    /// What to plan: the test's `spec`, or its `projections` (by name)
    /// and `filters` made into one. Absent in a test stored before
    /// specs were kept, which has only `projections`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec: Option<zsql_spec::Spec>,
    /// Field names; read by a test stored without a `spec`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub projections: Vec<String>,
    /// Who the test plans for: the test's own, else its file's, else
    /// nobody.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub security_context: Option<zsql_spec::SecurityContext>,
    pub assert_sql: Option<String>,
    pub assert_regex: Option<String>,
}

impl ProjectTest {
    /// The spec this test plans.
    pub fn planned_spec(&self) -> zsql_spec::Spec {
        self.spec.clone().unwrap_or_else(|| zsql_spec::Spec {
            projections: self
                .projections
                .iter()
                .map(|f| zsql_spec::spec::ProjectionSpec { field: Some(serde_json::Value::String(f.clone())), ..Default::default() })
                .collect(),
            ..Default::default()
        })
    }
}

/// Loads the project at `dir`. `dialects` supplies each datasource's
/// reserved keywords, aggregate functions and identifier quote, which the
/// expression parser needs to find the columns an expression reads.
pub fn load(dir: &Path, dialects: &Dialects) -> Result<Loaded> {
    load_with(dir, dialects, false)
}

/// [`load`] for a directory the loader must not read outside of: the
/// server's unpacked archive. An `imports` entry that resolves beyond
/// the directory, or a link out of it, is an error rather than a read
/// of whatever is there on the host. Locally the CLI reads the
/// developer's own machine and keeps the freedom.
pub fn load_confined(dir: &Path, dialects: &Dialects) -> Result<Loaded> {
    load_with(dir, dialects, true)
}

fn load_with(dir: &Path, dialects: &Dialects, confined: bool) -> Result<Loaded> {
    let mut b = Builder::new(dir, dialects);
    b.confined = confined;
    macro_rules! step {
        ($name:literal, $e:expr) => {{
            let t = std::time::Instant::now();
            let out = $e;
            b.phases.push(($name, t.elapsed().as_micros()));
            out
        }};
    }
    step!("project", b.project()?);
    step!("datasources", b.datasources()?);
    step!("tables", b.tables()?);
    step!("relationships", b.relationships()?);
    step!("form", b.form()?);
    step!("post_universe", b.post_universe()?);
    step!("security", b.security()?);
    step!("tests", b.tests()?);
    Ok(b.finish())
}
