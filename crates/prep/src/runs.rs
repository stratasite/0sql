//! Runs: a graph the application sends, checked whole, its query
//! sources pulled as its inputs say under the context it was sent with,
//! run node by node, and its output kept as the dataset's next version.
//! Also the dry run, which checks and says what a run would do, and the
//! preview, which runs part of a graph over a sample and keeps nothing.

use crate::error::{Error, Result};
use crate::graph::{Code, Graph, Node, Problem, Read};
use crate::record::{self, InputPlan, NodeRecord, ReadRef, RunRecord, RunState, Will};
use crate::source::{Kind, Query};
use crate::store::{self, Dataset, Materialization, Snapshot, Source};
use crate::{lineage, lock, pipeline, schema, sha256, source_read, time, Arrived, Column, ColumnType, Lineage, Prep, Scope, State};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use zsql_datasource::Batches;

/// How many rows of each input a preview reads, unless asked for all.
const PREVIEW_SAMPLE: usize = 1000;

/// A run, as the application asks for it.
#[derive(Clone, Debug, serde::Deserialize)]
pub struct RunRequest {
    /// The application's id for it: sent again, it answers what the
    /// first did.
    pub id: String,
    /// The dataset whose output it makes.
    pub dataset: String,
    pub graph: Graph,
}

/// A query source a run or a preview pulls before it reads.
#[derive(Clone, Debug, serde::Serialize)]
pub struct Pull {
    pub source: String,
    pub name: String,
    pub query: Query,
    /// The nodes that read it.
    pub nodes: Vec<String>,
}

/// What each query source of a graph is read and pulled as.
///
/// A query snapshot is kept under the key of the statement its spec
/// planned to: the SQL, the context folded into it, and the datasource
/// it runs on. A run reads a snapshot only if it was taken by the same
/// statement its own spec plans to now, as the query cache answers only
/// the same SQL; a new deploy or another context that changes the SQL
/// pulls again. The server plans each query source before a run is
/// checked, so a spec that does not plan is refused before anything is
/// pulled.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct Keys {
    /// The hash of the context a run was sent with, for its record.
    pub context: String,
    /// Each query source, to the key of what it plans to, or why it does
    /// not plan.
    pub sources: BTreeMap<String, std::result::Result<String, String>>,
}

impl Keys {
    pub fn new(context: impl Into<String>) -> Keys {
        Keys { context: context.into(), sources: BTreeMap::new() }
    }

    /// A source's key, as planned.
    pub fn with(mut self, source: impl Into<String>, key: std::result::Result<String, String>) -> Keys {
        self.sources.insert(source.into(), key);
        self
    }
}

/// The key a query snapshot is kept under: of the statement and where it runs.
pub fn query_key(datasource: &str, sql: &str) -> String {
    sha256(format!("{datasource}\n{sql}").as_bytes())
}

/// A run under way: what it pulls, then what it runs. Handed to the
/// server, which pulls, and back to [`Prep::execute`].
pub struct Ticket {
    pub scope: Scope,
    pub id: String,
    /// Its job, and the attempt it was taken up as.
    pub job: String,
    pub attempt: u32,
    /// Where its session is kept, so a resume finds what it made.
    session: PathBuf,
    /// The nodes an earlier attempt finished.
    done: HashMap<String, NodeRecord>,
    dir: PathBuf,
    graph: Graph,
    keys: Keys,
    started: String,
    request: String,
    /// The pulls it waits on.
    pub pulls: Vec<Pull>,
    /// What each pull made, by source.
    pulled: HashMap<String, Took>,
}

impl Ticket {
    /// The nodes an earlier attempt finished, which this one does not
    /// run again.
    pub fn resumed(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.done.keys().cloned().collect();
        ids.sort();
        ids
    }
}

/// What a pull made, for the run or preview that reads it: a snapshot
/// kept, or for a preview one held only while it runs.
#[derive(Clone)]
pub(crate) struct Took {
    snap: Snapshot,
    rows: PathBuf,
    kept: bool,
}

/// A directory a preview's pulls are held in while it runs, removed
/// when it is done.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// What asking for a run came to.
pub enum Begun {
    /// It is queued, to be taken up in its turn ([`Prep::start`]): a new
    /// run, or a failed one sent again, which resumes where it stopped.
    Queued(Box<RunRecord>),
    /// This run id was asked for already: its record, as it stands.
    Answered(Box<RunRecord>),
}

/// What a run was asked as, kept with its job for a worker to take it
/// up from, after a restart too.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Asked {
    pub dataset: String,
    pub graph: Graph,
    /// What the server carries with it: the context it runs under.
    #[serde(default)]
    pub carried: serde_json::Value,
}

/// A dry run's answer: what a run would read and pull, each node's
/// columns, and what is wrong.
#[derive(Clone, Debug, serde::Serialize)]
pub struct Checked {
    pub ok: bool,
    pub reads: Vec<ReadRef>,
    pub inputs: Vec<InputPlan>,
    pub nodes: Vec<NodeColumns>,
    pub problems: Vec<Problem>,
    /// What a run would do, in words.
    pub said: String,
}

/// A node's columns, as compiled.
#[derive(Clone, Debug, serde::Serialize)]
pub struct NodeColumns {
    pub id: String,
    pub kind: String,
    pub columns: Vec<Column>,
}

/// A preview, as asked for.
#[derive(Clone, Debug, serde::Deserialize)]
pub struct PreviewRequest {
    pub graph: Graph,
    /// The node to stop at; the output when none.
    #[serde(default)]
    pub node: Option<String>,
    /// Every row of each input, not a sample.
    #[serde(default)]
    pub whole: bool,
    #[serde(default)]
    pub limit: Option<u64>,
}

/// A preview's answer, kept nowhere.
pub struct Previewed {
    pub node: String,
    pub columns: Vec<Column>,
    pub rows: Batches,
    pub nodes: Vec<NodeRecord>,
    pub problems: Vec<Problem>,
    pub reads: Vec<ReadRef>,
    pub inputs: Vec<InputPlan>,
    /// How many rows of each input it read, at most, when it sampled.
    pub sample: Option<usize>,
}

/// Whether inputs are resolved for a run or a preview.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Run,
    Preview,
}

/// A graph's inputs, resolved: what each node reads, what must be
/// pulled first, and what is wrong.
struct Resolved {
    loaded: HashMap<usize, pipeline::Loaded>,
    inputs: Vec<InputPlan>,
    pulls: Vec<Pull>,
    problems: Vec<Problem>,
    /// What each source node read, for the lineage.
    sources: HashMap<usize, (Source, Snapshot)>,
    /// What each dataset node read.
    datasets: HashMap<usize, (Dataset, u32)>,
    /// Whether the columns of some input are only a guess until it is
    /// pulled.
    provisional: bool,
}

fn empty_rows() -> Batches {
    Batches { schema: std::sync::Arc::new(arrow_schema::Schema::empty()), batches: Vec::new() }
}

fn reads_of(graph: &Graph) -> Vec<ReadRef> {
    graph.reads().into_iter().map(|(kind, id)| ReadRef { kind: kind.to_string(), id }).collect()
}

impl Prep {
    /// What each input node of `order` reads, as `read` says, for a run
    /// with the query keys `keys` holds. `pulled` is what a run's
    /// pulls made, source to snapshot.
    fn resolve(&self, scope: &Scope, graph: &Graph, order: &[usize], keys: &Keys, mode: Mode, pulled: &HashMap<String, Took>) -> Resolved {
        let mut r = Resolved {
            loaded: HashMap::new(),
            inputs: Vec::new(),
            pulls: Vec::new(),
            problems: Vec::new(),
            sources: HashMap::new(),
            datasets: HashMap::new(),
            provisional: false,
        };
        for &k in order {
            match &graph.nodes[k] {
                Node::Source { id, source, read, types, .. } => {
                    self.resolve_source(scope, &mut r, k, (id, source, *read, types), (keys, mode), pulled)
                }
                Node::Dataset { id, dataset, read, .. } => self.resolve_dataset(scope, &mut r, k, (id, dataset, *read)),
                _ => {}
            }
        }
        r
    }

    fn resolve_dataset(&self, scope: &Scope, r: &mut Resolved, k: usize, (id, dataset, read): (&str, &str, Read)) {
        let (dir, d) = match self.find(scope, dataset) {
            Ok(x) => x,
            Err(_) => {
                r.problems.push(Problem::new(
                    Some(id),
                    Code::NotFound,
                    format!("it reads dataset {dataset}, which is not in this project"),
                ));
                return;
            }
        };
        let v = match read {
            Read::Latest => match d.live {
                Some(v) => v,
                None => {
                    r.problems.push(Problem::new(Some(id), Code::NotFound, format!("dataset {} ({dataset}) has no output yet", d.name)));
                    return;
                }
            },
            Read::Version(v) => v,
            Read::Pull | Read::MaxAge(_) => {
                r.problems.push(Problem::new(
                    Some(id),
                    Code::Read,
                    "a dataset is read as it is, at its latest or a version; it is not pulled",
                ));
                return;
            }
            Read::Snapshot(_) => {
                r.problems.push(Problem::new(Some(id), Code::Read, "a dataset has versions, not snapshots: read {\"version\": k}"));
                return;
            }
        };
        let Ok(m) = store::read_json::<Materialization>(&store::version_dir(&dir, v).join("manifest.json")) else {
            r.problems.push(Problem::new(Some(id), Code::NotFound, format!("dataset {} has no version {v}", d.name)));
            return;
        };
        let rows = match &m.pointer {
            Some(p) => store::snapshot_dir(&store::source_dir(&self.root(scope), &p.source), p.snapshot).join(store::ROWS),
            None => store::version_dir(&dir, v).join(store::ROWS),
        };
        r.inputs.push(InputPlan {
            node: id.to_string(),
            kind: "dataset".into(),
            id: dataset.to_string(),
            name: d.name.clone(),
            will: Will::Read,
            number: Some(v),
            taken: Some(m.made.clone()),
            age_secs: time::age_secs(&m.made),
            why: if matches!(read, Read::Latest) {
                format!("version {v}, its live one")
            } else {
                format!("version {v}, as the graph says")
            },
        });
        r.loaded.insert(
            k,
            pipeline::Loaded {
                rows,
                columns: m.columns.clone(),
                origin: format!("dataset:{dataset}"),
                types: BTreeMap::new(),
                said: format!("dataset {}, version {v}", d.name),
                previous: None,
            },
        );
        r.datasets.insert(k, (d, v));
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_source(
        &self,
        scope: &Scope,
        r: &mut Resolved,
        k: usize,
        (id, source, read, types): (&str, &str, Read, &BTreeMap<String, ColumnType>),
        (keys, mode): (&Keys, Mode),
        pulled: &HashMap<String, Took>,
    ) {
        let bad = |code: Code, m: String| Problem::new(Some(id), code, m);
        let (dir, s) = match self.find_source(scope, source) {
            Ok(x) => x,
            Err(_) => {
                r.problems.push(bad(Code::NotFound, format!("it reads source {source}, which is not in this project")));
                return;
            }
        };
        let manifest = |n: u32| store::read_json::<Snapshot>(&store::snapshot_dir(&dir, n).join("manifest.json")).ok();
        // A query source's snapshot is its own only when taken by the
        // statement its spec plans to now.
        let key = match (s.kind, keys.sources.get(source)) {
            (Kind::Query, Some(Ok(key))) => Some(key.as_str()),
            (Kind::Query, Some(Err(why))) => {
                r.problems.push(bad(Code::Plan, format!("source {} does not plan: {why}", s.name)));
                return;
            }
            (Kind::Query, None) => {
                r.problems.push(bad(Code::Plan, format!("source {} was not planned before the run", s.name)));
                return;
            }
            _ => None,
        };
        let mine = |snap: &Snapshot| snap.semantic.as_ref().is_some_and(|x| Some(x.context.as_str()) == key);
        let newest_mine = || (1..=s.snapshot).rev().filter_map(manifest).find(mine);
        // What it reads, or none when it is pulled first; and why.
        let pulled_here = pulled.get(source).filter(|_| !matches!(read, Read::Snapshot(_)));
        let (chosen, will, why): (Option<Snapshot>, Will, String) = if let Some(t) = pulled_here {
            let why = if t.kept { "pulled for this run" } else { "pulled for this preview, and kept nowhere" };
            (Some(t.snap.clone()), Will::Pull, why.into())
        } else {
            match (s.kind, read) {
                (_, Read::Version(_)) => {
                    r.problems.push(bad(Code::Read, "a source has snapshots, not versions: read {\"snapshot\": n}".into()));
                    return;
                }
                (_, Read::Snapshot(n)) => match manifest(n) {
                    Some(snap) if s.kind == Kind::Query && !mine(&snap) => {
                        r.problems.push(bad(
                            Code::Context,
                            format!(
                                "snapshot {n} of {} was taken by another statement than its spec plans to now (another context or deploy); a run reads only its own",
                                s.name
                            ),
                        ));
                        return;
                    }
                    Some(snap) => (Some(snap), Will::Read, format!("snapshot {n}, as the graph says")),
                    None => {
                        r.problems.push(bad(Code::NotFound, format!("source {} has no snapshot {n} kept", s.name)));
                        return;
                    }
                },
                (Kind::Query, read) => match (read, newest_mine(), mode) {
                    (Read::Pull, _, Mode::Run) => (None, Will::Pull, "the graph says to pull it first".into()),
                    (Read::MaxAge(max), Some(snap), Mode::Run) => {
                        let a = time::age_secs(&snap.taken).unwrap_or(u64::MAX);
                        if a > max {
                            (
                                None,
                                Will::Pull,
                                format!("its newest snapshot of this statement is {} old, more than {}", record::age(a), record::age(max)),
                            )
                        } else {
                            let n = snap.number;
                            (Some(snap), Will::Read, format!("snapshot {n}, taken by this statement {} ago", record::age(a)))
                        }
                    }
                    (_, Some(snap), _) => {
                        let n = snap.number;
                        (Some(snap), Will::Read, format!("snapshot {n}, the newest taken by this statement"))
                    }
                    (_, None, _) if s.snapshot == 0 => (None, Will::Pull, "it has never been pulled".into()),
                    (_, None, _) => {
                        let last = manifest(s.snapshot).and_then(|m| time::age_secs(&m.taken));
                        let ago = last.map(|a| format!(", last pulled {} ago", record::age(a))).unwrap_or_default();
                        (None, Will::Pull, format!("its snapshots were taken by other statements (another context or deploy){ago}"))
                    }
                },
                (_, Read::Pull) => {
                    let how = if s.kind == Kind::Upload { "send it a new file" } else { "post it new rows" };
                    r.problems.push(bad(Code::Read, format!("{} is not pulled: {how}", s.name)));
                    return;
                }
                (_, read) => {
                    let Some(snap) = (s.snapshot > 0).then(|| manifest(s.snapshot)).flatten() else {
                        r.problems.push(bad(Code::NotFound, format!("source {} has no snapshot yet", s.name)));
                        return;
                    };
                    let a = time::age_secs(&snap.taken).unwrap_or(0);
                    let why = match read {
                        Read::MaxAge(max) if a > max => format!(
                            "its newest snapshot, {} old, more than {}; it is not pulled, so it is read as it is",
                            record::age(a),
                            record::age(max)
                        ),
                        _ => format!("snapshot {}, its newest", snap.number),
                    };
                    (Some(snap), Will::Read, why)
                }
            }
        };
        if will == Will::Pull && chosen.is_none() {
            let Some(query) = s.query.clone() else {
                r.problems.push(bad(Code::Read, format!("{} has no query to pull", s.name)));
                return;
            };
            match r.pulls.iter_mut().find(|p| p.source == s.id) {
                Some(p) => p.nodes.push(id.to_string()),
                None => r.pulls.push(Pull { source: s.id.clone(), name: s.name.clone(), query, nodes: vec![id.to_string()] }),
            }
        }
        r.inputs.push(InputPlan {
            node: id.to_string(),
            kind: "source".into(),
            id: s.id.clone(),
            name: s.name.clone(),
            will,
            number: chosen.as_ref().map(|c| c.number),
            taken: chosen.as_ref().map(|c| c.taken.clone()),
            age_secs: chosen.as_ref().and_then(|c| time::age_secs(&c.taken)),
            why,
        });
        // Until a pull is made, the newest snapshot of any context says
        // what its columns likely are, for checking what reads them.
        let provisional = chosen.is_none();
        let snap = chosen.or_else(|| (s.snapshot > 0).then(|| manifest(s.snapshot)).flatten());
        let Some(snap) = snap else {
            r.provisional = true;
            return;
        };
        r.provisional |= provisional;
        let mut all_types = s.types.clone();
        all_types.extend(types.iter().map(|(c, t)| (c.clone(), *t)));
        let previous = (snap.number > 1)
            .then(|| manifest(snap.number - 1))
            .flatten()
            .map(|p| (store::snapshot_dir(&dir, p.number).join(store::ROWS), p.columns, p.number));
        let age = time::age_secs(&snap.taken).map(|a| format!(", taken {} ago", record::age(a))).unwrap_or_default();
        let said = match &snap.file_name {
            Some(f) => format!("{f} (source {}, snapshot {}{age})", s.name, snap.number),
            None => format!("source {} (snapshot {}{age})", s.name, snap.number),
        };
        let rows = match pulled_here {
            Some(t) => t.rows.clone(),
            None => store::snapshot_dir(&dir, snap.number).join(store::ROWS),
        };
        r.loaded
            .insert(k, pipeline::Loaded { rows, columns: snap.columns.clone(), origin: s.id.clone(), types: all_types, said, previous });
        if !provisional && pulled_here.is_none_or(|t| t.kept) {
            r.sources.insert(k, (s, snap));
        }
    }

    fn compile(
        &self,
        graph: &Graph,
        order: &[usize],
        loaded: &HashMap<usize, pipeline::Loaded>,
        pinned_at: &str,
    ) -> Result<std::result::Result<Vec<pipeline::Planned>, Vec<Problem>>> {
        let describe = |inputs: &[(String, Vec<(String, ColumnType)>)], q: &str| crate::sql::describe(&self.engine, inputs, q);
        match pipeline::compile(graph, order, loaded, pinned_at, &describe) {
            Ok(p) => Ok(Ok(p)),
            Err(mut p) => {
                // A suggestion is a help: failing to make one, as with a
                // snapshot before pruned meanwhile, refuses nothing more.
                if let Err(e) = pipeline::overlaps(&self.engine, &mut p, loaded) {
                    tracing::warn!("no suggestion for the columns gone: {e}");
                }
                Ok(Err(p))
            }
        }
    }

    /// Every query source a graph's nodes read, with its query: what the
    /// server plans, under the run's context, into [`Keys`] before the
    /// graph is checked. A source not found is left for the check to say.
    pub fn query_sources(&self, scope: &Scope, graph: &Graph) -> Vec<(String, Query)> {
        let mut out: Vec<(String, Query)> = Vec::new();
        for n in &graph.nodes {
            if let Node::Source { source, .. } = n {
                if out.iter().any(|(s, _)| s == source) {
                    continue;
                }
                if let Ok((_, s)) = self.find_source(scope, source) {
                    if let (Kind::Query, Some(q)) = (s.kind, s.query) {
                        out.push((s.id, q));
                    }
                }
            }
        }
        out
    }

    /// A dry run: what a run of `graph` would read and pull under the
    /// query keys `keys` holds, each node's columns, and every
    /// problem, with no pull and nothing written.
    pub fn check(&self, scope: &Scope, graph: &Graph, keys: &Keys) -> Result<Checked> {
        let order = match graph.order(None) {
            Ok(o) => o,
            Err(problems) => return Ok(checked_with(graph, Vec::new(), Vec::new(), Vec::new(), problems)),
        };
        let r = self.resolve(scope, graph, &order, keys, Mode::Run, &HashMap::new());
        let mut problems = r.problems;
        let nodes = match self.compile(graph, &order, &r.loaded, &time::now())? {
            Ok(planned) => planned
                .iter()
                .map(|p| NodeColumns {
                    id: graph.nodes[p.node].id().into(),
                    kind: graph.nodes[p.node].kind().into(),
                    columns: p.out.columns.clone(),
                })
                .collect(),
            Err(p) => {
                problems.extend(p);
                Vec::new()
            }
        };
        Ok(checked_with(graph, r.inputs, r.pulls, nodes, problems))
    }

    /// The pulls a preview waits on: its query sources with no snapshot
    /// taken by the statement `keys` holds for each.
    pub fn preview_pulls(&self, scope: &Scope, request: &PreviewRequest, keys: &Keys) -> Result<Vec<Pull>> {
        let order = request.graph.order(request.node.as_deref()).map_err(Error::Problems)?;
        Ok(self.resolve(scope, &request.graph, &order, keys, Mode::Preview, &HashMap::new()).pulls)
    }

    /// A graph run up to a node, over a sample of each input unless
    /// asked for all, kept nowhere: what the application shows while a
    /// pipeline is being built. `pulled` is the rows the pulls it waited
    /// on returned, by source: read while it runs, and kept nowhere.
    pub fn preview(&self, scope: &Scope, request: &PreviewRequest, keys: &Keys, pulled: Vec<(String, Arrived)>) -> Result<Previewed> {
        let graph = &request.graph;
        let order = graph.order(request.node.as_deref()).map_err(Error::Problems)?;
        let scratch = Scratch(self.store.data_dir().join(".previews").join(format!("{}", time::nanos())));
        let mut took = HashMap::new();
        for (source, arrived) in pulled {
            let (_, s) = self.find_source(scope, &source)?;
            let session = self.engine.session()?;
            let taken = crate::snapshot::from_rows(&session, &arrived.rows, &arrived.roles, &s.columns, self.settings.max_rows)?;
            let rows = scratch.0.join(format!("{source}.parquet"));
            let bytes = store::write_rows(&rows, &taken.rows)?;
            let snap = Snapshot {
                source: s.id.clone(),
                number: s.snapshot + 1,
                kind: s.kind,
                taken: time::now(),
                file_name: None,
                sha256: String::new(),
                bytes,
                parse: taken.parse,
                semantic: Some(arrived.read),
                origin: None,
                columns: taken.columns,
                rows: taken.rows.num_rows() as u64,
                changes: taken.changes,
            };
            took.insert(source, Took { snap, rows, kept: false });
        }
        let r = self.resolve(scope, graph, &order, keys, Mode::Preview, &took);
        let reads = reads_of(graph);
        let node = request.node.clone().or_else(|| graph.output().map(|n| n.id().to_string())).unwrap_or_default();
        let empty = |problems: Vec<Problem>, nodes: Vec<NodeRecord>| Previewed {
            node: node.clone(),
            columns: Vec::new(),
            rows: empty_rows(),
            nodes,
            problems,
            reads: reads.clone(),
            inputs: r.inputs.clone(),
            sample: None,
        };
        if !r.problems.is_empty() {
            return Ok(empty(r.problems, Vec::new()));
        }
        if let Some(p) = r.pulls.first() {
            let m = format!("{} is to be pulled first", p.name);
            return Ok(empty(vec![Problem::new(Some(&p.nodes[0]), Code::Read, m)], Vec::new()));
        }
        let planned = match self.compile(graph, &order, &r.loaded, &time::now())? {
            Ok(p) => p,
            Err(p) => return Ok(empty(p, Vec::new())),
        };
        let sample = (!request.whole).then_some(PREVIEW_SAMPLE);
        let session = self
            .engine
            .session_loading(std::time::Instant::now() + self.engine.job_limit(), &pipeline::preloads(&planned, &r.loaded, sample))?;
        let done = pipeline::execute(&self.engine, &session, graph, &planned, &r.loaded, &pipeline::Options { sample, profile: true })?;
        if !done.problems.is_empty() {
            return Ok(empty(done.problems, done.records));
        }
        let limit = request.limit.unwrap_or(100).min(10_000);
        let rel = done.last.ok_or_else(|| Error::Internal("a preview made nothing".into()))?;
        let list: Vec<String> = rel.columns.iter().map(|c| schema::ident(&c.name)).collect();
        let rows = session.query(&format!("SELECT {} FROM {} LIMIT {limit}", list.join(", "), rel.name))?;
        Ok(Previewed { node, columns: rel.columns, rows, nodes: done.records, problems: Vec::new(), reads, inputs: r.inputs, sample })
    }

    /// Asks for a run: checks the request whole and records it queued,
    /// to be taken up in its turn: one run of a dataset at a time. A run
    /// id sent again answers the first's record, and another request
    /// under it is refused; one that failed or was cancelled is queued
    /// again, to resume from the steps it had done. It may take the
    /// settings' `run_timeout`, queued and running. `carried` is the
    /// server's, kept with it; `secret`, the connection its request sent,
    /// is kept sealed while its job lives.
    pub fn begin(
        &self,
        scope: &Scope,
        request: RunRequest,
        keys: &Keys,
        carried: serde_json::Value,
        secret: Option<Vec<u8>>,
    ) -> Result<Begun> {
        let timeout = self.settings.run_timeout;
        let seal = |job: &str| -> Result<Option<Vec<u8>>> {
            secret.as_deref().map(|s| self.jobs.key().seal(job, s)).transpose().map_err(|e| Error::Internal(e.to_string()))
        };
        if !crate::is_run_id(&request.id) {
            return Err(Error::Invalid(format!("'{}' is not a run id: 1 to 128 letters, digits, '_', '-', '.' or ':'", request.id)));
        }
        let asked = sha256(&serde_json::to_vec(&(&request.dataset, &request.graph, keys))?);
        let deadline = zsql_exec::now_ms().saturating_add(timeout.as_millis().min(i64::MAX as u128) as i64);
        let jobs = |e: zsql_exec::Error| Error::Internal(format!("jobs: {e}"));
        if let Some(row) = self.jobs.prep_by_run(&scope.org, &scope.project, &request.id).map_err(jobs)? {
            if row.request_hash != asked {
                return Err(Error::Conflict(format!(
                    "run {} was asked for already, with another graph, dataset or context; a new run takes a new id",
                    request.id
                )));
            }
            let mut r = self.record_in(&row);
            if matches!(row.status, zsql_exec::Status::Failed | zsql_exec::Status::Cancelled) && !self.is_stopping() {
                if self.jobs.resend(&row.job_id, deadline, seal(&row.job_id)?).map_err(jobs)? {
                    r.state = RunState::Queued;
                    r.reason = None;
                    r.error = None;
                    r.ended = None;
                    r.summary = "Queued again, to resume where it stopped.".into();
                    self.save(&row.job_id, &r);
                    return Ok(Begun::Queued(Box::new(r)));
                }
                r = self.record_in(&self.jobs.prep(&row.job_id).map_err(jobs)?.unwrap_or(row));
            }
            return Ok(Begun::Answered(Box::new(r)));
        }
        if self.is_stopping() {
            return Err(Error::Stopping("the server is stopping; try again in a moment".into()));
        }
        self.find(scope, &request.dataset)?;
        let order = request.graph.order(None).map_err(Error::Problems)?;
        let r = self.resolve(scope, &request.graph, &order, keys, Mode::Run, &HashMap::new());
        if !r.problems.is_empty() {
            return Err(Error::Problems(r.problems));
        }
        // What reads a source not pulled yet is checked again after the pull.
        if let Err(p) = self.compile(&request.graph, &order, &r.loaded, &time::now())? {
            if !r.provisional {
                return Err(Error::Problems(p));
            }
        }
        let job = format!("p-{}", &sha256(format!("{}\n{}\n{}\n{}", scope.org, scope.project, request.id, time::nanos()).as_bytes())[..24]);
        let record = RunRecord {
            id: request.id.clone(),
            dataset: request.dataset.clone(),
            state: RunState::Queued,
            reason: None,
            attempts: 0,
            job: job.clone(),
            started: time::now(),
            ended: None,
            request: asked.clone(),
            context: keys.context.clone(),
            reads: reads_of(&request.graph),
            inputs: r.inputs,
            version: None,
            nodes: Vec::new(),
            problems: Vec::new(),
            error: None,
            summary: "Queued.".into(),
        };
        let kept = Asked { dataset: request.dataset.clone(), graph: request.graph, carried };
        let (request_json, record_json) = (serde_json::to_string(&kept)?, serde_json::to_string(&record)?);
        let inserted = self
            .jobs
            .insert_prep(&zsql_exec::NewPrep {
                id: &job,
                org_uid: &scope.org,
                project_uid: &scope.project,
                dataset: &request.dataset,
                run_id: &request.id,
                request: &request_json,
                request_hash: &asked,
                record: &record_json,
                hostname: &self.hostname,
                deadline_ms: deadline,
                sealed: seal(&job)?,
            })
            .map_err(jobs)?;
        match inserted {
            Ok(()) => Ok(Begun::Queued(Box::new(record))),
            // Another request took the id between the look and the insert.
            Err(taken) => Ok(Begun::Answered(Box::new(self.record_in(&taken)))),
        }
    }

    /// Takes up one queued run now, when its dataset is free: claimed and
    /// started under `keys`. `None` while it must wait its turn.
    pub fn take(&self, job: &str, keys: &Keys) -> Result<Option<Ticket>> {
        let jobs = |e: zsql_exec::Error| Error::Internal(format!("jobs: {e}"));
        let Some(attempt) = self.jobs.claim_id(job, &self.hostname).map_err(jobs)? else { return Ok(None) };
        let (scope, _) = self.asked(job)?.ok_or_else(|| Error::NotFound(format!("no run job {job}")))?;
        self.start(&scope, job, attempt, keys).map(Some)
    }

    /// Ends a job its worker could not carry out, under the attempt it
    /// was taken as, and says why in its record: what every way a take-up
    /// can fail comes to, so none is left running.
    pub fn end_job(&self, job: &str, attempt: u32, reason: &str, why: &str) {
        match self.jobs.end(job, attempt, zsql_exec::Status::Failed, Some(reason), Some(why)) {
            Ok(true) => {
                if let Ok(Some(row)) = self.jobs.prep(job) {
                    let mut r = self.record_in(&row);
                    r.state = RunState::Failed;
                    r.reason = Some(reason.to_string());
                    r.error = Some(why.to_string());
                    r.summary = format!("Failed: {why}");
                    r.ended = Some(time::now());
                    self.save(job, &r);
                }
                tracing::warn!("prep job {job} was ended: {why}");
            }
            Ok(false) => {}
            Err(e) => tracing::warn!("prep job {job} could not be ended: {e}"),
        }
        lock(&self.taken).remove(job);
    }

    /// What a run was asked as, for a worker taking up its job.
    pub fn asked(&self, job: &str) -> Result<Option<(Scope, Asked)>> {
        let Some(row) = self.jobs.prep(job).map_err(|e| Error::Internal(format!("jobs: {e}")))? else { return Ok(None) };
        let asked: Asked = serde_json::from_str(&row.request)?;
        Ok(Some((Scope { org: row.org_uid, project: row.project_uid }, asked)))
    }

    /// Takes up a run its worker has claimed, as attempt `attempt`, with
    /// what its query sources plan to now. Its record says running; its
    /// dataset and the snapshots it reads are held until it ends. When
    /// it resumes, and what it reads is what its last attempt read, the
    /// pulls and nodes that attempt finished are not done again;
    /// otherwise it starts over. What it must still pull is on the
    /// ticket, for the server to pull and hand back to [`Prep::execute`].
    pub fn start(&self, scope: &Scope, job: &str, attempt: u32, keys: &Keys) -> Result<Ticket> {
        let jobs = |e: zsql_exec::Error| Error::Internal(format!("jobs: {e}"));
        let row = self.jobs.prep(job).map_err(jobs)?.ok_or_else(|| Error::NotFound(format!("no run job {job}")))?;
        let asked: Asked = serde_json::from_str(&row.request)?;
        let mut r = self.record_in(&row);
        let session = self.session_file(job);
        let started = time::now();
        let fail = |r: &mut RunRecord, e: Error| -> Error {
            r.state = RunState::Failed;
            r.reason = Some(zsql_exec::reason::INVALID.into());
            r.summary = format!("Failed: {e}");
            r.ended = Some(time::now());
            if let Error::Problems(p) = &e {
                r.problems = p.clone();
            }
            self.save(job, r);
            let _ = self.jobs.end(job, attempt, zsql_exec::Status::Failed, Some(zsql_exec::reason::INVALID), Some(&r.summary));
            e
        };
        let (dir, _) = match self.find(scope, &asked.dataset) {
            Ok(found) => found,
            Err(e) => return Err(fail(&mut r, e)),
        };
        let order = match asked.graph.order(None) {
            Ok(order) => order,
            Err(p) => return Err(fail(&mut r, Error::Problems(p))),
        };
        // What an earlier attempt finished, if this one reads the same.
        let mut res = self.resolve(scope, &asked.graph, &order, keys, Mode::Run, &HashMap::new());
        if !res.problems.is_empty() {
            return Err(fail(&mut r, Error::Problems(res.problems)));
        }
        let reads = sha256(&serde_json::to_vec(&(&keys.sources, res.inputs.iter().map(|i| (&i.id, i.number)).collect::<Vec<_>>()))?);
        let mut steps = self.jobs.steps(job).map_err(jobs)?;
        let mut resumes = row.inputs_hash.as_deref() == Some(reads.as_str()) && !steps.is_empty();
        let mut pulled = HashMap::new();
        let mut done = HashMap::new();
        if resumes {
            for (step, detail) in &steps {
                if let Some(source) = step.strip_prefix("pull:") {
                    match detail.parse::<u32>().ok().and_then(|n| self.took_again(scope, source, n)) {
                        Some(took) => {
                            pulled.insert(source.to_string(), took);
                        }
                        // A snapshot it read is gone: what was made from
                        // it is not to be trusted, so it starts over.
                        None => resumes = false,
                    }
                } else if let Some(node) = step.strip_prefix("node:") {
                    if let Ok(rec) = serde_json::from_str::<NodeRecord>(detail) {
                        done.insert(node.to_string(), rec);
                    }
                }
            }
            if resumes {
                res = self.resolve(scope, &asked.graph, &order, keys, Mode::Run, &pulled);
                // A source still to pull, with nodes already made, would
                // be read again under them: it starts over instead.
                if !res.pulls.is_empty() && !done.is_empty() {
                    resumes = false;
                }
            }
        }
        if !resumes {
            self.forget_steps(job, &session)?;
            self.jobs.set_inputs_hash(job, &reads).map_err(jobs)?;
            steps.clear();
            pulled.clear();
            done.clear();
            res = self.resolve(scope, &asked.graph, &order, keys, Mode::Run, &HashMap::new());
        }
        {
            let mut running = lock(&self.running);
            let mut holds = lock(&self.holds);
            let deleting = lock(&self.deleting);
            let root = self.root(scope);
            if let Some((s, _)) = res.sources.values().find(|(s, _)| deleting.contains(&store::source_dir(&root, &s.id))) {
                let e = Error::Conflict(format!("source {} is being deleted", s.id));
                drop((running, holds, deleting));
                return Err(fail(&mut r, e));
            }
            let reads: Vec<(PathBuf, u32)> = res.sources.values().map(|(s, snap)| (store::source_dir(&root, &s.id), snap.number)).collect();
            running.insert(dir.clone(), (scope.clone(), row.run_id.clone()));
            holds.insert(dir.clone(), reads);
        }
        let pulling: Vec<String> = res.pulls.iter().map(|p| p.name.clone()).collect();
        r.state = RunState::Running;
        r.attempts = attempt;
        r.started = started.clone();
        r.inputs = res.inputs;
        r.summary = match (resumes, pulling.is_empty()) {
            (true, true) => format!("Resumed: {} step(s) already done.", steps.len()),
            (true, false) => format!("Resumed: {} step(s) already done; pulling {}.", steps.len(), record::listed(&pulling)),
            (false, true) => "Running.".into(),
            (false, false) => format!("Pulling {}.", record::listed(&pulling)),
        };
        self.save(job, &r);
        lock(&self.taken).insert(job.to_string());
        Ok(Ticket {
            scope: scope.clone(),
            id: row.run_id,
            job: job.to_string(),
            attempt,
            session,
            done,
            dir,
            graph: asked.graph,
            keys: keys.clone(),
            started,
            request: row.request_hash,
            pulls: res.pulls,
            pulled,
        })
    }

    /// Forgets what a run's earlier attempts did: their steps and session.
    fn forget_steps(&self, job: &str, session: &std::path::Path) -> Result<()> {
        self.jobs.clear_steps(job).map_err(|e| Error::Internal(format!("jobs: {e}")))?;
        let _ = std::fs::remove_file(session);
        let _ = std::fs::remove_file(session.with_extension("duckdb.wal"));
        Ok(())
    }

    /// A pull an earlier attempt made, if its snapshot is still there.
    fn took_again(&self, scope: &Scope, source: &str, n: u32) -> Option<Took> {
        let (dir, _) = self.find_source(scope, source).ok()?;
        let at = store::snapshot_dir(&dir, n);
        let snap: Snapshot = store::read_json(&at.join("manifest.json")).ok()?;
        let rows = at.join(store::ROWS);
        rows.exists().then_some(Took { snap, rows, kept: true })
    }

    /// The rows a ticket's pull returned, kept as a snapshot of its
    /// source, for the run to read; recorded as a step done.
    pub fn pulled_for(&self, ticket: &mut Ticket, source: &str, arrived: Arrived) -> Result<()> {
        let (_, snap) = self.pulled(&ticket.scope, source, arrived)?;
        let (dir, _) = self.find_source(&ticket.scope, source)?;
        self.hold(&ticket.dir, dir.clone(), snap.number);
        let rows = store::snapshot_dir(&dir, snap.number).join(store::ROWS);
        if let Err(e) = self.jobs.step_done(&ticket.job, &format!("pull:{source}"), &snap.number.to_string()) {
            tracing::warn!("run {}: a pull's step could not be recorded: {e}", ticket.id);
        }
        ticket.pulled.insert(source.to_string(), Took { snap, rows, kept: true });
        Ok(())
    }

    /// Whether its job has been asked to stop.
    pub fn cancel_asked(&self, ticket: &Ticket) -> bool {
        self.jobs.cancel_asked(&ticket.job).unwrap_or(false)
    }

    /// Ends a run that failed before it ran, such as a pull that did
    /// not succeed.
    pub fn fail(&self, ticket: Ticket, why: &str) -> RunRecord {
        let mut r = self.record_of(&ticket);
        if let Some(r) = self.stopped_or_cancelled(&ticket, &r) {
            return r;
        }
        r.state = RunState::Failed;
        r.reason = Some(zsql_exec::reason::SOURCE_ERROR.into());
        r.error = Some(why.to_string());
        r.summary = format!("Failed: {why}");
        self.finish(&ticket, r)
    }

    /// A run the server's stop or a cancel cut short: one the stop cut,
    /// with an attempt left, is queued again to resume at the next
    /// start; one cancelled ends `cancelled`.
    fn stopped_or_cancelled(&self, ticket: &Ticket, r: &RunRecord) -> Option<RunRecord> {
        let mut r = r.clone();
        if self.cancel_asked(ticket) {
            r.state = RunState::Cancelled;
            r.reason = Some(zsql_exec::reason::CANCELLED.into());
            r.summary = "Cancelled.".into();
            return Some(self.finish(ticket, r));
        }
        if self.is_stopped() {
            if ticket.attempt < zsql_exec::MAX_ATTEMPTS && self.jobs.requeue(&ticket.job, ticket.attempt).unwrap_or(false) {
                r.state = RunState::Queued;
                r.summary = "Queued again, to resume where it stopped when the server starts.".into();
                self.save(&ticket.job, &r);
                self.release(&ticket.dir);
                lock(&self.taken).remove(&ticket.job);
                return Some(r);
            }
            r.state = RunState::Failed;
            r.reason = Some(zsql_exec::reason::NODE_LOST.into());
            r.summary = "Failed: the server stopped while it ran.".into();
            return Some(self.finish(ticket, r));
        }
        None
    }

    fn record_of(&self, ticket: &Ticket) -> RunRecord {
        match self.jobs.prep(&ticket.job) {
            Ok(Some(row)) => self.record_in(&row),
            _ => RunRecord {
                id: ticket.id.clone(),
                dataset: ticket.dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
                state: RunState::Running,
                reason: None,
                attempts: ticket.attempt,
                job: ticket.job.clone(),
                started: ticket.started.clone(),
                ended: None,
                request: ticket.request.clone(),
                context: ticket.keys.context.clone(),
                reads: reads_of(&ticket.graph),
                inputs: Vec::new(),
                version: None,
                nodes: Vec::new(),
                problems: Vec::new(),
                error: None,
                summary: String::new(),
            },
        }
    }

    /// A run's record as kept, its state and reason its job's.
    pub(crate) fn record_in(&self, row: &zsql_exec::PrepRow) -> RunRecord {
        let mut r: RunRecord = serde_json::from_str(&row.record).unwrap_or_else(|_| RunRecord {
            id: row.run_id.clone(),
            dataset: row.dataset.clone(),
            state: RunState::Failed,
            reason: None,
            attempts: 0,
            job: row.job_id.clone(),
            started: time::now(),
            ended: None,
            request: row.request_hash.clone(),
            context: String::new(),
            reads: Vec::new(),
            inputs: Vec::new(),
            version: None,
            nodes: Vec::new(),
            problems: Vec::new(),
            error: None,
            summary: String::new(),
        });
        r.job = row.job_id.clone();
        r.attempts = row.attempts;
        r.state = match row.status {
            zsql_exec::Status::Queued => RunState::Queued,
            zsql_exec::Status::Running => RunState::Running,
            zsql_exec::Status::Succeeded => RunState::Succeeded,
            zsql_exec::Status::Failed => RunState::Failed,
            zsql_exec::Status::Cancelled => RunState::Cancelled,
        };
        if row.status.is_final() {
            r.reason = row.reason.clone().or(r.reason);
            if r.state == RunState::Cancelled && !r.summary.starts_with("Cancelled") {
                r.summary = "Cancelled.".into();
            }
            if r.state == RunState::Failed && row.reason.as_deref() == Some(zsql_exec::reason::TIMEOUT) && r.error.is_none() {
                r.error = row.error.clone();
                r.summary = format!("Failed: {}", row.error.clone().unwrap_or_default());
            }
        }
        r
    }

    /// Keeps a run's record.
    fn save(&self, job: &str, r: &RunRecord) {
        match serde_json::to_string(r) {
            Ok(text) => {
                if let Err(e) = self.jobs.set_prep_record(job, &text) {
                    tracing::warn!("run {} could not be recorded: {e}", r.id);
                }
                // Its record is whole now: a waiter reads it again.
                self.jobs.signal(job);
            }
            Err(e) => tracing::warn!("run {} could not be recorded: {e}", r.id),
        }
    }

    /// Writes how a run ended, ends its job under the attempt the ticket
    /// holds, and lets its dataset go. Its session goes with a success,
    /// and stays a while after anything else, for a resend to resume.
    fn finish(&self, ticket: &Ticket, mut r: RunRecord) -> RunRecord {
        r.ended = Some(time::now());
        let status = match r.state {
            RunState::Succeeded => zsql_exec::Status::Succeeded,
            RunState::Cancelled => zsql_exec::Status::Cancelled,
            _ => zsql_exec::Status::Failed,
        };
        // The record first, whole, then the job: a waiter woken by the job
        // ending reads the record as it ended.
        self.save(&ticket.job, &r);
        let ended =
            self.jobs.end(&ticket.job, ticket.attempt, status, r.reason.as_deref(), r.error.as_deref().or(Some(r.summary.as_str())));
        match ended {
            Ok(true) => {}
            // Ended otherwise first (cancelled, or past its deadline): the
            // job says how, and the record follows it.
            Ok(false) => {
                if let Ok(Some(row)) = self.jobs.prep(&ticket.job) {
                    let mut kept = self.record_in(&row);
                    kept.nodes = r.nodes.clone();
                    kept.ended = r.ended.clone();
                    if kept.state == RunState::Running {
                        kept.state = r.state;
                    }
                    self.save(&ticket.job, &kept);
                    r = kept;
                }
            }
            Err(e) => tracing::warn!("run {} could not be ended: {e}", ticket.id),
        }
        if r.state == RunState::Succeeded {
            let _ = std::fs::remove_file(&ticket.session);
            let _ = std::fs::remove_file(ticket.session.with_extension("duckdb.wal"));
        }
        self.last_run(&ticket.dir, &r);
        self.release(&ticket.dir);
        lock(&self.taken).remove(&ticket.job);
        tracing::info!("run {} of {} in {}/{}: {:?}", r.id, r.dataset, ticket.scope.org, ticket.scope.project, r.state);
        r
    }

    /// Runs a started run, its pulls made: the graph checked again over
    /// what they made, run node by node in a session kept in a file, and
    /// its output kept as the dataset's next version, whole or not at
    /// all. How it ended is its record; a run a stop cut short waits to
    /// resume, and one cancelled ends cancelled.
    pub fn execute(&self, ticket: Ticket) -> RunRecord {
        let mut r = self.record_of(&ticket);
        match self.run_ticket(&ticket, &mut r) {
            Ok(()) => {}
            Err(e) => {
                if let Some(r) = self.stopped_or_cancelled(&ticket, &r) {
                    return r;
                }
                // A resumed attempt that failed may have failed on what
                // its last attempt left: the next starts over.
                if !ticket.done.is_empty() {
                    let _ = self.forget_steps(&ticket.job, &ticket.session);
                }
                r.state = RunState::Failed;
                match e {
                    Error::Problems(p) => {
                        r.reason = Some(zsql_exec::reason::INVALID.into());
                        r.summary = format!("Failed: {}", p.iter().map(Problem::said).collect::<Vec<_>>().join("; "));
                        r.problems = p;
                    }
                    e => {
                        r.reason =
                            Some(if self.past_deadline(&ticket) { zsql_exec::reason::TIMEOUT } else { zsql_exec::reason::INTERNAL }.into());
                        r.summary = format!("Failed: {e}");
                        r.error = Some(e.to_string());
                    }
                }
            }
        }
        self.finish(&ticket, r)
    }

    /// Whether a run's deadline has passed.
    fn past_deadline(&self, ticket: &Ticket) -> bool {
        self.jobs.prep(&ticket.job).ok().flatten().and_then(|row| row.deadline_at).is_some_and(|d| zsql_exec::now_ms() >= d)
    }

    /// How long a run has left, by its deadline: what its pulls get.
    pub fn left_of(&self, ticket: &Ticket) -> std::time::Duration {
        match self.jobs.prep(&ticket.job).ok().flatten().and_then(|row| row.deadline_at) {
            Some(d) => std::time::Duration::from_millis((d - zsql_exec::now_ms()).max(0) as u64),
            None => self.settings.run_timeout,
        }
    }

    /// How long a run has left, by its deadline, within the engine's
    /// own limit on a job.
    fn left(&self, ticket: &Ticket) -> std::time::Duration {
        let limit = self.engine.job_limit();
        match self.jobs.prep(&ticket.job).ok().flatten().and_then(|row| row.deadline_at) {
            Some(d) => std::time::Duration::from_millis((d - zsql_exec::now_ms()).max(0) as u64).min(limit),
            None => limit,
        }
    }

    fn run_ticket(&self, ticket: &Ticket, r: &mut RunRecord) -> Result<()> {
        let graph = &ticket.graph;
        let order = graph.order(None).map_err(Error::Problems)?;
        let res = self.resolve(&ticket.scope, graph, &order, &ticket.keys, Mode::Run, &ticket.pulled);
        r.inputs = res.inputs.clone();
        if !res.problems.is_empty() {
            return Err(Error::Problems(res.problems));
        }
        if let Some(p) = res.pulls.first() {
            let m = format!("{} was to be pulled first, and was not", p.name);
            return Err(Error::Problems(vec![Problem::new(Some(&p.nodes[0]), Code::Read, m)]));
        }
        let pinned_at = time::now();
        let planned = self.compile(graph, &order, &res.loaded, &pinned_at)?.map_err(Error::Problems)?;
        let keep: Vec<String> =
            planned.iter().filter(|p| ticket.done.contains_key(graph.nodes[p.node].id())).map(|p| schema::bare(&p.out.name)).collect();
        let session = self.engine.session_in_file(
            &ticket.session,
            std::time::Instant::now() + self.left(ticket),
            &pipeline::preloads(&planned, &res.loaded, None),
            &keep,
        )?;
        let mut steps = RunSteps { prep: self, ticket };
        let done = pipeline::execute_steps(
            &self.engine,
            &session,
            graph,
            &planned,
            &res.loaded,
            &pipeline::Options { sample: None, profile: true },
            Some(&mut steps),
        )?;
        r.nodes = done.records;
        if !done.problems.is_empty() {
            return Err(Error::Problems(done.problems));
        }
        let (_, dataset) = self.find(&ticket.scope, &r.dataset)?;
        if done.held {
            // Nothing new was kept: a failure, reason `held`.
            r.state = RunState::Failed;
            r.reason = Some(zsql_exec::reason::HELD.into());
            let failed: Vec<String> = r
                .nodes
                .last()
                .map(|n| {
                    n.checks.iter().filter(|c| !c.passed).map(|c| format!("{} {}", c.columns.join(", "), check_name(c.check))).collect()
                })
                .unwrap_or_default();
            r.summary = match dataset.live {
                Some(v) => format!("Held: {} failed; version {v} is still live.", failed.join(", ")),
                None => format!("Held: {} failed; the dataset has no output yet.", failed.join(", ")),
            };
            return Ok(());
        }
        let out = done.last.ok_or_else(|| Error::Internal("a run made no output".into()))?;
        let list: Vec<String> = out.columns.iter().map(|c| schema::ident(&c.name)).collect();
        let rows = session.query(&format!("SELECT {} FROM {}", list.join(", "), out.name))?;
        let n = rows.num_rows();
        if n > self.settings.max_rows {
            return Err(Error::Unprocessable(format!(
                "the graph makes {n} rows, more than the {} a dataset holds",
                self.settings.max_rows
            )));
        }
        // A source read as it is, to an output: the snapshot is the output.
        let pointer = match (graph.nodes.len(), res.sources.values().next(), res.loaded.values().next()) {
            (2, Some((s, snap)), Some(l)) if l.types.is_empty() && res.sources.len() == 1 => {
                Some(store::Pointer { source: s.id.clone(), snapshot: snap.number })
            }
            _ => None,
        };
        let k = dataset.made + 1;
        let mut notes = done.warnings;
        for node in &r.nodes {
            for (state, what) in [
                (State::Orphaned, "found no row"),
                (State::Ambiguous, "found several rows"),
                (State::Flagged, "were changed upstream since"),
            ] {
                let ids: Vec<&str> = node.edits.iter().filter(|o| o.state == state).map(|o| o.id.as_str()).collect();
                if !ids.is_empty() {
                    notes.push(format!("{} edit(s) of node {} {what}: {}", ids.len(), node.id, ids.join(", ")));
                }
            }
        }
        let mut sources: Vec<(&usize, &(Source, Snapshot))> = res.sources.iter().collect();
        sources.sort_by_key(|(k, _)| **k);
        let mut datasets: Vec<(&usize, &(Dataset, u32))> = res.datasets.iter().collect();
        datasets.sort_by_key(|(k, _)| **k);
        let lineage = Lineage {
            dataset: r.dataset.clone(),
            version: k,
            run: r.id.clone(),
            graph: sha256(&serde_json::to_vec(graph)?),
            sources: sources.iter().map(|(k, (s, snap))| source_read(graph.nodes[**k].id(), s, snap)).collect(),
            datasets: datasets
                .iter()
                .map(|(k, (d, v))| lineage::DatasetRead { id: d.id.clone(), version: *v, node: Some(graph.nodes[**k].id().to_string()) })
                .collect(),
            roles: out.columns.iter().map(|c| (c.name.clone(), c.role)).collect(),
            made_by: self.made_by(),
            pinned_at: pinned_at.clone(),
            notes: notes.clone(),
            columns: out
                .columns
                .iter()
                .zip(&out.ancestry)
                .map(|(c, from)| lineage::Ancestry { column: c.name.clone(), from: from.clone() })
                .collect(),
        };
        r.state = RunState::Succeeded;
        r.version = Some(k);
        r.ended = Some(time::now());
        let mut names: Vec<String> = Vec::new();
        for i in &r.inputs {
            if !names.contains(&i.name) {
                names.push(i.name.clone());
            }
        }
        r.summary = format!(
            "Made version {k}: {}, {} columns, from {}{}.",
            record::rows(n as u64),
            out.columns.len(),
            record::listed(&names),
            if notes.is_empty() { String::new() } else { format!("; {}", notes.join("; ")) }
        );
        // Kept whole or not at all, the manifest pointing at it last.
        let target = store::version_dir(&ticket.dir, k);
        let staging = ticket.dir.join(format!(".v{k}.staging-{}", time::nanos()));
        if target.exists() {
            // Left by a run that did not finish: no manifest pointed at it.
            std::fs::remove_dir_all(&target).map_err(|e| Error::io(&target, e))?;
        }
        let kept = (|| -> Result<()> {
            let bytes = match &pointer {
                Some(_) => 0,
                None => store::write_rows(&staging.join(store::ROWS), &rows)?,
            };
            if bytes > self.settings.max_bytes {
                return Err(Error::Unprocessable(format!(
                    "the graph makes {bytes} bytes of rows, more than the {} a dataset holds",
                    self.settings.max_bytes
                )));
            }
            let m = Materialization {
                version: k,
                made: pinned_at.clone(),
                columns: out.columns.clone(),
                rows: n as u64,
                bytes,
                pointer: pointer.clone(),
                run: Some(r.id.clone()),
            };
            store::write_json(&staging.join("manifest.json"), &m)?;
            store::write_json(&staging.join("lineage.json"), &lineage)?;
            store::write_json(&staging.join("graph.json"), graph)?;
            store::write_json(&staging.join("run.json"), &*r)?;
            std::fs::rename(&staging, &target).map_err(|e| Error::io(&target, e))?;
            store::sync_dir(Some(&ticket.dir))
        })();
        if let Err(e) = kept {
            let _ = std::fs::remove_dir_all(&staging);
            r.version = None;
            return Err(e);
        }
        let path = ticket.dir.join(store::MANIFEST);
        let mut d: Dataset = store::read_json(&path)?;
        d.made = k;
        d.live = Some(k);
        d.columns = out.columns;
        d.rows = n as u64;
        d.notes = notes;
        d.updated = time::now();
        store::write_json(&path, &d)?;
        self.forget_blends(&ticket.scope.org, &ticket.scope.project, &r.dataset);
        self.backed_up(&ticket.dir);
        Ok(())
    }

    /// A run's record, in flight or done.
    pub fn run(&self, scope: &Scope, id: &str) -> Result<RunRecord> {
        if !crate::is_run_id(id) {
            return Err(Error::NotFound(format!("no run {id}")));
        }
        match self.jobs.prep_by_run(&scope.org, &scope.project, id) {
            Ok(Some(row)) => Ok(self.record_in(&row)),
            Ok(None) => Err(Error::NotFound(format!("no run {id} in project {}", scope.project))),
            Err(e) => Err(Error::Internal(format!("jobs: {e}"))),
        }
    }
}

/// A run's steps, as the pipeline meets them: a node an earlier attempt
/// finished, a cancel looked for before each node, and each node kept as
/// it finishes.
struct RunSteps<'a> {
    prep: &'a Prep,
    ticket: &'a Ticket,
}

impl pipeline::Steps for RunSteps<'_> {
    fn done(&self, node: &str) -> Option<NodeRecord> {
        self.ticket.done.get(node).cloned()
    }

    fn before(&mut self, node: &str) -> Result<()> {
        if self.prep.cancel_asked(self.ticket) {
            return Err(Error::Stopping(format!("cancelled before node {node}")));
        }
        Ok(())
    }

    fn after(&mut self, record: &NodeRecord) -> Result<()> {
        let detail = serde_json::to_string(record)?;
        if let Err(e) = self.prep.jobs.step_done(&self.ticket.job, &format!("node:{}", record.id), &detail) {
            tracing::warn!("run {}: a node's step could not be recorded: {e}", self.ticket.id);
        }
        Ok(())
    }
}

fn check_name(c: crate::graph::CheckKind) -> &'static str {
    match c {
        crate::graph::CheckKind::Unique => "unique",
        crate::graph::CheckKind::NotNull => "never empty",
    }
}

fn checked_with(graph: &Graph, inputs: Vec<InputPlan>, pulls: Vec<Pull>, nodes: Vec<NodeColumns>, problems: Vec<Problem>) -> Checked {
    if !problems.is_empty() {
        let said = format!("It would not run: {}.", problems.iter().map(Problem::said).collect::<Vec<_>>().join("; "));
        return Checked { ok: false, reads: reads_of(graph), inputs, nodes, problems, said };
    }
    let mut parts = Vec::new();
    for p in &pulls {
        let why = inputs.iter().find(|i| i.id == p.source).map(|i| i.why.clone()).unwrap_or_default();
        parts.push(format!("pulls {} ({why})", p.name));
    }
    for i in inputs.iter().filter(|i| i.will == Will::Read) {
        parts.push(format!("reads {} ({})", i.name, i.why));
    }
    let k = graph.nodes.len();
    parts.push(format!("runs {k} node{}", if k == 1 { "" } else { "s" }));
    let said = parts.join(", ");
    let said = format!("{}{}.", said[..1].to_uppercase(), &said[1..]);
    Checked { ok: true, reads: reads_of(graph), inputs, nodes, problems, said }
}
