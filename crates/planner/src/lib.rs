//! The planner: a semantic model, a query definition and an optional principal in,
//! SQL for the datasource the query resolves to out.
//!
//! The pipeline: resolve a universe, build the DAG, run the visitors in
//! order, then assemble the final statement. A shape the planner does not
//! plan is refused with [`Error::Unimplemented`] rather than planned
//! wrong, so the golden scoreboard stays honest.

pub mod columns;
pub mod dag;
pub mod decompose;
pub mod profile;
pub mod pruner;
pub mod resolved;
pub mod resolver;
pub mod sql;
pub mod totals;
pub mod universe;
pub mod visitors;

use zsql_dialect::Dialects;
use zsql_semantic::SemanticModel;
use zsql_spec::SecurityContext;

#[derive(Debug, Clone)]
pub struct Plan {
    pub sql: String,
    /// Where in `sql` the statement a row limit applies to begins: zero, or
    /// past the common table expressions that precede it.
    pub root_at: usize,
    /// The datasource the plan executes in: its name, its uid and its adapter.
    pub datasource: String,
    pub datasource_uid: String,
    pub adapter: String,
    /// The statement's result columns in SELECT order, with how a client
    /// shows each one.
    pub columns: Vec<columns::Column>,
    /// The plan explained: phase timings and the node graph. Asked for
    /// with [`Planner::plan_query_explained`].
    pub explain: Option<Explain>,
    /// One plan per total level the query asked for; see docs/totals.md.
    pub totals: Vec<LevelPlan>,
    /// What the plan did not apply as written.
    pub warnings: Vec<Warning>,
}

pub use dag::Warning;

/// A total level planned: a statement of its own. Like the detail's, its
/// `sql` carries no limit; the detail's row limit is added to it with
/// [`LevelPlan::with_limit`], capping how many level rows come back, never
/// which rows a total covers.
#[derive(Debug, Clone, serde::Serialize)]
pub struct LevelPlan {
    /// The dimensions the level keeps, as the spec names them.
    pub level: Vec<String>,
    pub sql: String,
    #[serde(skip)]
    pub root_at: usize,
    /// A level may resolve somewhere other than its detail: with fewer
    /// dimensions, a smaller table can answer it.
    pub datasource: String,
    pub datasource_uid: String,
    pub adapter: String,
    pub columns: Vec<columns::Column>,
    /// The detail's columns the level leaves out, because they cannot be
    /// computed without a dimension it drops.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub absent: Vec<String>,
    /// The detail's filters the level does not apply: those that involve
    /// a measure, which are tested at the grain the level changes.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dropped_filters: Vec<serde_json::Value>,
}

/// What a query can take on: see [`Planner::explore`].
#[derive(Debug, Clone)]
pub struct Exploration<'a> {
    pub dimensions: Vec<&'a zsql_semantic::Field>,
    pub measures: Vec<&'a zsql_semantic::Field>,
}

/// How a plan came to be: what each planning phase cost and the DAG the
/// visitors shaped, node by node.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Explain {
    pub phases: Vec<Phase>,
    /// Live nodes in build (post) order; the last one is the root.
    pub nodes: Vec<ExplainNode>,
    /// Inferred default grain for decomposed aggregate calculations (e.g.
    /// `"row"` or `{"include": ["Customer ID"]}`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub inferred_lods: Vec<InferredLod>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct InferredLod {
    pub calculation: String,
    pub inferred_lod: serde_json::Value,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Phase {
    pub name: &'static str,
    pub us: u128,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ExplainNode {
    pub id: usize,
    /// The CTE name in the SQL.
    pub alias: String,
    /// `query`, `aggregation` or `merge`.
    pub kind: &'static str,
    pub root: bool,
    /// The table the node reads, for query and aggregation nodes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub table: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub datasource: Option<String>,
    /// Join paths the node walks from its table.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub purpose: Option<&'static str>,
    /// The temporal transform a comparison node serves.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transform: Option<String>,
    /// Imported from a segment's plan.
    pub segment: bool,
    pub projections: Vec<String>,
    pub filters: Vec<String>,
    /// Inputs read through the FROM clause.
    pub inputs: Vec<usize>,
    /// Inputs attached by a strategy (segments, exclusions, expansions).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub strategies: Vec<ExplainStrategy>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub join_type: String,
    pub group_by: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub security_filters: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub security_masks: Vec<String>,
    /// The string the alias hashes from.
    pub identity: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ExplainStrategy {
    pub node: usize,
    pub kind: String,
}

impl LevelPlan {
    /// The level with the detail's row limit in its statement.
    pub fn with_limit(mut self, limit: Option<u64>, dialect: &zsql_dialect::Dialect) -> Result<Self> {
        if let Some(n) = limit {
            self.sql = dialect.apply_limit(&self.sql, self.root_at, &n.to_string())?;
        }
        Ok(self)
    }
}

impl Plan {
    /// The statement with the caller's row limit in it, or untouched when
    /// they did not ask for one. `sql` itself never carries it: a plan is the
    /// shape of the question, and how many rows you want back is yours.
    ///
    /// Where the limit goes is the dialect's business, not a suffix: SQL
    /// Server has no `LIMIT` and takes `TOP (n)` in the SELECT instead.
    pub fn sql_with_limit(&self, limit: Option<u64>, dialect: &zsql_dialect::Dialect) -> Result<String> {
        match limit {
            Some(n) => Ok(dialect.apply_limit(&self.sql, self.root_at, &n.to_string())?),
            None => Ok(self.sql.clone()),
        }
    }
}

/// Planning errors. The classes they answer with are 0sql's own; the
/// goldens hold the Rails names they were captured under, which
/// `zsql_golden` translates when it compares.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("not implemented: {0}")]
    Unimplemented(&'static str),
    #[error("{0}")]
    Resolution(String),
    #[error("{0}")]
    SecurityPolicy(String),
    /// A segment key reachable only in another datasource; resolution retries there.
    #[error("{0}")]
    SegmentDatasource(String),
    #[error("{0}")]
    Dialect(#[from] zsql_dialect::Error),
    /// The planned SQL still names a model field (`[Date]@d`): a planner
    /// bug, refused here rather than sent for the warehouse to reject.
    #[error("{0}")]
    Untranslated(String),
}

impl Error {
    /// The Rails exception class this error corresponds to.
    /// The `class` an API error carries; see `zsql_spec::Error::error_class`.
    pub fn error_class(&self) -> &'static str {
        match self {
            Error::Resolution(_) => "Unresolvable",
            Error::SegmentDatasource(_) => "SegmentDatasource",
            Error::SecurityPolicy(_) => "SecurityPolicy",
            Error::Unimplemented(_) => "Unimplemented",
            Error::Dialect(_) => "Dialect",
            Error::Untranslated(_) => "PlannerBug",
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Plans a typed query, as spec lowering or a stored model produces it.
pub fn plan_query_with<'a>(
    semantic: &'a SemanticModel,
    paths: Option<&'a [zsql_semantic::Path]>,
    dialects: &Dialects,
    query: zsql_spec::Query,
    principal: Option<&SecurityContext>,
) -> Result<Plan> {
    Planner::new(semantic, dialects, paths).plan_query(query, principal)
}

/// A planner over one semantic model: the per-root universes are built once
/// and every plan reuses them. A server keeps one per loaded branch.
pub struct Planner<'a> {
    semantic: &'a SemanticModel,
    dialects: &'a Dialects,
    universes: universe::Universes<'a>,
}

impl<'a> Planner<'a> {
    /// Over the given join paths, or the snapshot's stored ones when `None`.
    pub fn new(semantic: &'a SemanticModel, dialects: &'a Dialects, paths: Option<&'a [zsql_semantic::Path]>) -> Self {
        let universes = match paths {
            Some(p) => universe::Universes::build_from(semantic, p),
            None => universe::Universes::build(semantic),
        };
        Planner { semantic, dialects, universes }
    }

    pub fn semantic(&self) -> &'a SemanticModel {
        self.semantic
    }

    /// The per-root path indexes this planner resolves over.
    pub fn universes(&self) -> &universe::Universes<'a> {
        &self.universes
    }

    pub fn plan_query(&self, query: zsql_spec::Query, principal: Option<&SecurityContext>) -> Result<Plan> {
        self.plan_query_explained(query, principal, false)
    }

    /// What the query can take on without losing a universe, from a walk
    /// of the formed universes rather than a plan per candidate. The
    /// resolver's rule is that every measure needs a universe, in a
    /// datasource whose root tables hold all the measures, that reaches
    /// every dimension of the query. A dimension can be added when that
    /// still holds; so can a measure, counting itself among the measures.
    /// Without measures, one universe must reach every dimension.
    ///
    /// A calculation that is a measure on dimensions is explored as the
    /// planner plans it: lifted, so it counts as a measure and what it
    /// aggregates is not a dimension every other measure must reach.
    pub fn explore(&self, query: zsql_spec::Query) -> Result<Exploration<'a>> {
        if let Some(dec) = self.decompose(&query)? {
            let semantic = self.semantic.layered(dec.fields, dec.expressions);
            let universes = self.universes.layered(&semantic, &dec.paths);
            return self.explore_over(&semantic, &universes, dec.query);
        }
        self.explore_over(self.semantic, &self.universes, query)
    }

    /// Decomposes `CalcKind::Aggregate` calculations and validates `PostAgg`
    /// projected-dimension guards. Returns `None` when no rewrite was needed.
    fn decompose(&self, query: &zsql_spec::Query) -> Result<Option<decompose::Decomposed>> {
        if !query.projections.iter().any(|p| p.is_calculation() || p.has_lod()) {
            return Ok(None);
        }
        decompose::decompose(self.semantic, &self.universes, self.dialects, query)
    }

    /// The walk, over the model and universes the query resolves in. What
    /// it offers is always the planner's own model's fields: a layer is
    /// never listed, so a synthetic measure is never offered.
    fn explore_over<'l>(
        &self,
        semantic: &'l SemanticModel,
        universes: &universe::Universes<'l>,
        query: zsql_spec::Query,
    ) -> Result<Exploration<'a>> {
        use zsql_semantic::Id;
        let rquery = resolved::ResolvedQuery::resolve(semantic, query)?;
        let measures = resolver::measures(semantic, &rquery);
        let dimensions = resolver::dimensions(semantic, &rquery);
        let dim_ids: Vec<Id> = dimensions.iter().map(|f| f.id).collect();
        let msr_ids: Vec<Id> = measures.iter().map(|f| f.id).collect();
        let bases: Vec<&universe::Base<'l>> = universes.bases.iter().map(|b| b.as_ref()).collect();
        let mut ds_ids: Vec<Id> = Vec::new();
        for b in &bases {
            if !ds_ids.contains(&b.datasource.id) {
                ds_ids.push(b.datasource.id);
            }
        }
        // A datasource holds a measure when one of its root tables does.
        let holds = |ds: Id, m: Id| bases.iter().any(|b| b.datasource.id == ds && semantic.expression_for(b.root.id, m).is_some());
        // Every measure resolves in a datasource when a base there reaching
        // the query's dimensions carries it.
        let resolves = |ds: Id, m: Id| bases.iter().any(|b| b.datasource.id == ds && b.all_dimensions(&dim_ids) && b.has_measure(m));
        let ds_with_all: Vec<Id> = ds_ids.iter().copied().filter(|ds| msr_ids.iter().all(|m| holds(*ds, *m))).collect();

        let dimensions = self
            .semantic
            .fields()
            .iter()
            .filter(|f| f.is_dimension() && !dim_ids.contains(&f.id))
            .filter(|f| {
                if measures.is_empty() {
                    bases.iter().any(|u| u.all_dimensions(&dim_ids) && u.has_field(f.id))
                } else {
                    ds_with_all.iter().any(|ds| {
                        msr_ids.iter().all(|m| {
                            bases
                                .iter()
                                .any(|u| u.datasource.id == *ds && u.all_dimensions(&dim_ids) && u.has_measure(*m) && u.has_field(f.id))
                        })
                    })
                }
            })
            .collect();
        let measures = self
            .semantic
            .fields()
            .iter()
            .filter(|f| f.is_measure() && !msr_ids.contains(&f.id))
            .filter(|f| ds_with_all.iter().any(|ds| holds(*ds, f.id) && resolves(*ds, f.id) && msr_ids.iter().all(|m| resolves(*ds, *m))))
            .collect();
        Ok(Exploration { dimensions, measures })
    }

    /// As `plan_query`; with `explain` the plan also carries every
    /// node's alias and the identity string it hashes from.
    pub fn plan_query_explained(&self, mut query: zsql_spec::Query, principal: Option<&SecurityContext>, explain: bool) -> Result<Plan> {
        let levels = std::mem::take(&mut query.totals);
        if levels.is_empty() {
            return self.plan_one(query, principal, explain);
        }
        let aggregates = decompose::project_aggregates(self.semantic, self.dialects)?;
        let derived = levels.iter().map(|l| totals::level_query(self.semantic, &aggregates, &query, l)).collect::<Result<Vec<_>>>()?;
        let mut plan = self.plan_one(query, principal, explain)?;
        for (level, d) in levels.into_iter().zip(derived) {
            let p = self.plan_one(d.query, principal, false)?;
            plan.totals.push(LevelPlan {
                level: level.names,
                sql: p.sql,
                root_at: p.root_at,
                datasource: p.datasource,
                datasource_uid: p.datasource_uid,
                adapter: p.adapter,
                columns: p.columns,
                absent: d.absent,
                dropped_filters: d.dropped_filters,
            });
        }
        Ok(plan)
    }

    /// One statement: the detail, or a level made into a query.
    fn plan_one(&self, query: zsql_spec::Query, principal: Option<&SecurityContext>, explain: bool) -> Result<Plan> {
        if let Some(dec) = self.decompose(&query)? {
            let semantic = self.semantic.layered(dec.fields, dec.expressions);
            let universes = self.universes.layered(&semantic, &dec.paths);
            let planner = Planner { semantic: &semantic, dialects: self.dialects, universes };
            return planner.plan_resolved(
                dec.query,
                principal,
                explain,
                &dec.auto_includes,
                &dec.lod_specs,
                &dec.projection_extra_wheres,
                &dec.internal_refs,
                &dec.inferred_lods,
            );
        }
        self.plan_resolved(query, principal, explain, &[], &[], &[], &[], &[])
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_resolved(
        &self,
        query: zsql_spec::Query,
        principal: Option<&SecurityContext>,
        explain: bool,
        auto_includes: &[decompose::AutoIncludeSpec],
        lod_specs: &[decompose::LodSpec],
        projection_extra_wheres: &[(String, decompose::ExtraWhere)],
        internal_refs: &[String],
        inferred_lods: &[InferredLod],
    ) -> Result<Plan> {
        let mut rquery = resolved::ResolvedQuery::resolve(self.semantic, query)?;
        for iref in internal_refs {
            if let Some(p) = rquery.projections.iter().find(|p| p.def.reference == *iref) {
                rquery.mark_internal(p.pid);
            }
        }
        for (pref, ew) in projection_extra_wheres {
            if let Some(p) = rquery.projections.iter_mut().find(|p| p.def.reference == *pref) {
                let mut fields = Vec::new();
                for uid in &ew.dimension_uids {
                    if let Some(f) = self.semantic.field_by_uid(uid, Some(zsql_semantic::FieldKind::Dimension)) {
                        if !fields.iter().any(|x: &&zsql_semantic::Field| x.id == f.id) {
                            fields.push(f);
                        }
                    }
                }
                if let Some(rp) = std::rc::Rc::get_mut(p) {
                    rp.extra_where.push(dag::ExtraWhereClause { sql: ew.sql.clone(), fields });
                }
            }
        }
        resolved::check_supported(&rquery, self.semantic, principal)?;
        match run_plan(
            self.semantic,
            &self.universes,
            self.dialects,
            &rquery,
            principal,
            vec![],
            explain,
            auto_includes,
            lod_specs,
            inferred_lods,
        ) {
            // A segment keyed in another datasource: resolve again with every key required.
            Err(Error::SegmentDatasource(_)) => {
                let required = visitors::segmentation::all_key_dimensions(&rquery);
                run_plan(
                    self.semantic,
                    &self.universes,
                    self.dialects,
                    &rquery,
                    principal,
                    required,
                    explain,
                    auto_includes,
                    lod_specs,
                    inferred_lods,
                )
            }
            other => other,
        }
    }
}

/// Rails `Planner.run_plan`: resolve, then the visitors in order.
#[allow(clippy::too_many_arguments)]
fn run_plan<'a>(
    semantic: &'a SemanticModel,
    universes: &universe::Universes<'a>,
    dialects: &Dialects,
    rquery: &resolved::ResolvedQuery<'a>,
    principal: Option<&SecurityContext>,
    required_dims: Vec<&'a zsql_semantic::Field>,
    explain: bool,
    auto_includes: &[decompose::AutoIncludeSpec],
    lod_specs: &[decompose::LodSpec],
    inferred_lods: &[InferredLod],
) -> Result<Plan> {
    let opts =
        resolver::Options { required_dims, has_auto_includes: !auto_includes.is_empty() || !lod_specs.is_empty(), ..Default::default() };
    let mut phases: Vec<Phase> = Vec::new();
    macro_rules! phase {
        ($name:literal, $e:expr) => {{
            let _t = profile::span($name);
            let start = explain.then(std::time::Instant::now);
            let out = $e;
            if let Some(start) = start {
                phases.push(Phase { name: $name, us: start.elapsed().as_micros() });
            }
            out
        }};
    }
    let mut graph = phase!("resolve", resolver::resolve_with(semantic, universes, dialects, rquery, &opts)?);

    // A segment planned directly is a population preview: a criteria-only
    // segment resolves to a plain query node whose keys would repeat.
    if rquery.is_segment() {
        let root = graph.root();
        if !graph.nodes[root].is_agg() && !graph.nodes[root].is_merge() {
            graph.nodes[root].should_group_by = Some(true);
        }
    }

    phase!("segment_fork", visitors::segment_fork::run(&mut graph, semantic, universes, rquery)?);
    phase!("complex_measure", visitors::complex_measure::run(&mut graph, semantic, universes, dialects, rquery)?);
    phase!("exclusion", visitors::exclusion::run(&mut graph, semantic, rquery)?);
    phase!("inclusion", visitors::inclusion::run(&mut graph, semantic, rquery)?);
    phase!("snapshot", visitors::snapshot::run(&mut graph, semantic, rquery)?);
    phase!("auto_include", visitors::auto_include::run(&mut graph, semantic, universes, dialects, rquery, auto_includes)?);
    phase!("lod", visitors::lod::run(&mut graph, semantic, universes, dialects, rquery, lod_specs)?);
    phase!("contribution", visitors::contribution::run(&mut graph, semantic, rquery)?);
    phase!("temporal", visitors::temporal::run(&mut graph, semantic, rquery)?);
    phase!("top_n", visitors::top_n::run(&mut graph, semantic, universes, dialects, rquery)?);
    phase!("segment", visitors::segment::run(&mut graph, semantic, universes, dialects, rquery)?);
    phase!("comparison", visitors::comparison::run(&mut graph, rquery)?);
    if let Some(user) = principal {
        phase!("security", visitors::security::run(&mut graph, semantic, user)?);
    }
    phase!("reference", visitors::reference::run(&mut graph, semantic, rquery)?);
    phase!("alias", visitors::alias::run(&mut graph)?);
    phase!("sql", visitors::sql::run(&graph, semantic, rquery)?);
    let (sql, root_at) = phase!("final_query", visitors::final_query::to_sql(&graph, rquery)?);
    if let Some(reference) = sql::expr::untranslated_reference(&sql) {
        return Err(Error::Untranslated(format!(
            "the planner left the model reference {reference} untranslated in its SQL. This is a bug in the planner, \
             not in the query or the model: report it with the query"
        )));
    }
    let explain = explain.then(|| Explain { nodes: explain_nodes(&graph), phases, inferred_lods: inferred_lods.to_vec() });
    let mut columns = columns::of(&graph);
    let mut warnings = std::mem::take(&mut graph.warnings);
    warnings.extend(columns::link_geo(&mut columns));

    Ok(Plan {
        sql,
        root_at,
        columns,
        datasource: graph.datasource.name.clone(),
        datasource_uid: graph.datasource.uid.clone(),
        adapter: graph.datasource.adapter.clone(),
        explain,
        totals: vec![],
        warnings,
    })
}

fn explain_nodes(graph: &dag::Graph) -> Vec<ExplainNode> {
    let order = graph.post_order();
    order
        .iter()
        .map(|&id| {
            let n = &graph.nodes[id];
            let base = n.universe.as_ref();
            ExplainNode {
                id,
                alias: n.alias(graph),
                kind: n.kind.name(),
                root: n.is_root(),
                table: base.map(|b| b.root.name.clone()),
                datasource: base.map(|b| b.datasource.uid.clone()),
                paths: n.subtrees.iter().map(universe::Model::identity).collect(),
                purpose: n.purpose,
                transform: n.transform.clone(),
                segment: n.owner.is_some(),
                projections: n.projections.iter().map(|p| format!("{} AS {}", p.identity(), p.alias)).collect(),
                filters: n.filters.iter().map(|f| f.identity()).collect(),
                inputs: n.plain_inputs(),
                strategies: n.strategies.iter().map(|s| ExplainStrategy { node: s.node, kind: s.kind.name().to_string() }).collect(),
                join_type: if n.is_merge() { n.join_type.clone() } else { String::new() },
                group_by: n.should_group_by.unwrap_or(false),
                security_filters: n.security_filters.iter().map(|(f, allowed)| security_identity(f, allowed)).collect(),
                security_masks: n
                    .security_masks
                    .iter()
                    .map(|(_, f, allowed, mask)| format!("{} mask {mask:?}", security_identity(f, allowed)))
                    .collect(),
                identity: n.identity(graph),
            }
        })
        .collect()
}

fn security_identity(f: &zsql_semantic::Field, allowed: &Option<Vec<String>>) -> String {
    match allowed {
        Some(v) => format!("[{}] in {v:?}", f.name),
        None => format!("[{}] denied", f.name),
    }
}
