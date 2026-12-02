# Totals and subtotals

Status: planned and run. `/sql`, `/explain` and `zsql sql` return a
statement per level; `POST .../run` runs the detail and every level as
a group of jobs (below). Data prep, blends, the MCP tools and a local
`zsql run` refuse a spec with totals. The design below was reviewed
twice against the code (2026-12-02), and the run path once more.

A query asks for measures by some dimensions: the **detail**. A total
asks the same question with some of those dimensions dropped: the
grand total drops all of them, a subtotal by Region keeps Region. Each
such question is a **level**.

## Using it

Add `totals` to a spec: a list of levels, each the dimensions it
**keeps**, or `"rollup"`.

```json
{
  "projections": [
    {"field": "Item Category"},
    {"field": "Item Class", "alias": "Class"},
    {"field": "Store Sales Price", "alias": "Sales"},
    {"field": "Store Sales Price", "alias": "Share", "decorators": [{"type": "contribute"}]}
  ],
  "filters": [
    {"field": "Item Category", "predicate": "equals", "value": "Books"},
    {"field": "Store Sales Price", "predicate": "greater_than", "value": "1000"}
  ],
  "totals": [["Item Category"], []]
}
```

- `[]` is the grand total. `"rollup"` is every proper prefix of the
  dimension projections in projection order, so here it is the same as
  `[["Item Category"], []]`. Axis plays no part; a pivot's column
  totals are written as levels of their own (`[["Class"]]`).
- A level names a dimension by its projection's alias, then by field.
  A field projected twice (month and year of a date) is named by alias.
- At most 8 levels. A level may not keep every dimension, name a
  measure, or repeat another.

The plan answers with the detail as before, plus `totals`:

```json
"totals": [
  { "level": ["Item Category"], "sql": "...", "datasource": "tpcds", "datasource_uid": "tpcds", "adapter": "duckdb",
    "columns": [{"name": "Item Category"}, {"name": "Sales"}, {"name": "Share"}],
    "dropped_filters": [{"field": "Store Sales Price", "predicate": "greater_than", "value": "1000"}] },
  { "level": [], "sql": "...", "columns": [{"name": "Sales"}],
    "absent": ["Share"],
    "dropped_filters": [{"field": "Store Sales Price", "predicate": "greater_than", "value": "1000"}] }
]
```

What a level means:

- **Every filter that does not involve a measure applies**, `top_n`
  included: the grand total of a top-10 query is the total of those ten.
- **A filter involving a measure is dropped** and listed in
  `dropped_filters`: `Sales > 1000` is tested per group, so it has no
  meaning at a coarser grain. The level's total then covers every row
  the other filters admit, not only the groups the detail shows.
- **A level takes the detail's row limit** (the spec's `limit`, or on
  `/run` the server's default). It caps how many level rows come back,
  not which rows a total covers: each total is still of every row the
  filters admit, not of the detail rows a limit returned. A grand total
  is one row whatever the limit; a subtotal has fewer rows than its
  detail. Where a subtotal's rows outrun the limit, raising the limit is
  the caller's call.
- **A column that needs a dropped dimension is left out** and named in
  `absent`: a window partitioned or ordered by it, a share partitioned
  by it, a prior period with no date filter once its date is gone, a
  calculation that reads it outside an aggregate. A share whose
  partition survives is computed against the detail's denominator; a
  calculation that only aggregates the dimension
  (`count(distinct [Item Class]@d)`) is computed. A level left with
  nothing to compute is refused, saying why.
- **A level carries its own datasource**: with fewer dimensions a
  smaller table may answer it.
- Each level's columns are the detail's in the same order, minus the
  dropped dimensions and the absent columns, so a client joins a level
  to the rows by dimension values and column names.

`zsql sql --spec file.json` prints each level after the detail, with
`-- absent:` and `-- filter not applied:` lines.

### Running totals

`POST .../run` with `totals` answers with a **group**: the detail and
each level are jobs of their own, each cached by its own SQL like any
query, and the group names them. Its id starts `g-`.

```json
{ "id": "g-3f9c…", "status": "succeeded",
  "detail": { "id": "r-…", "status": "succeeded", "cache": "miss", "row_count": 3,
              "limit_applied": false, "columns": [...], "rows": [...], "complete": true, ... },
  "totals": [ { "level": [], "id": "r-…", "status": "succeeded", "cache": "hit",
                "limit_applied": false, "columns": [...], "rows": [["36.75"]], ... } ] }
```

- Not done within the wait: 202, the same shape, each part with its
  status. `GET /results/g-…?wait=` asks again for the whole set; 200
  once every part has ended. A part is a result like any other, read by
  its own id too.
- `offset` and `limit` page the detail; each level comes with its first
  page (10,000 rows).
- `limit_applied` on a part: its rows were cut by the row limit. On the
  detail it says the totals cover more than the rows shown; on a level,
  that the level needs a higher limit.
- The group's status is `running` while any part is queued or running,
  then the detail's. A level that failed or timed out says so in its own
  entry.
- CSV and NDJSON stream the detail, with the group id in the
  `zsql-group-id` header.
- `POST /jobs/g-…/cancel` cancels every part still queued or running,
  for everyone waiting on it, as any cancel does.
- A part is a job of its own, so a level may be answered by a result
  another request made, and a query of its own that plans a level's
  statement is answered by the level's result. A request whose parts
  are all kept is answered whole from them, under the same group id.
- The group lives while every job it names is kept; once one is
  forgotten, the id answers "no result", and asking again runs only
  what is no longer kept.
- A level may resolve to another datasource than the detail's (a
  smaller table answers it faster), and a client cannot know which.
  `connections` sends a credential for each datasource by uid; each
  statement is opened with the one for where it runs, then `connection`
  on the detail's datasource, then what was deployed. With none, every
  statement runs on the deployed credentials.

Expanding segments are refused with totals.

## Decisions

- **Totals are answered by the datasource**, one planned statement per
  level, not by re-aggregating result rows. Local totaling and
  `GROUPING SETS` are later optimizations with the same answer.
- **A level keeps every filter that does not involve a measure**, `top_n`
  included. Filters that do (a measure filter, a comparison with a
  measure on either side) are tested at a node's own grain, so they
  are **dropped** at a level and listed in its `dropped_filters`. A
  total of a query with `Sales > 1000` by Region × Product is the total
  of everything the dimension filters admit, not of the rows shown.
- **A level takes the detail's row limit**, as a cap on its own rows;
  a total still covers every row the filters admit. Decided 2026-12-02:
  a grand total is unaffected, a coarser level has fewer rows anyway,
  and an unlimited level could return more rows than its detail. Callers
  manage it with the limit. It also means a standalone query with the
  same limit plans to the same statement as a level, and shares its
  cache entry.
- **Separate statements.** `plan.totals[]`, and in a run each level is
  a job of its own, cached by its SQL, named with the detail by a group. Detail rows, paging, the cache layout and dataset prep do
  not change.
- **Spec:** lists of kept dimensions, plus `"rollup"` sugar. Axis plays
  no part.
- **Share-of-total keeps its own rules.** Whether a share is of all
  values or of the set in the result is `ignore_partition_filters`, the
  user's choice; a level computes the share the detail defined.
- **MCP:** the `sql` tool does not return levels in v1. REST and CLI
  do.

## What the code says

- **Measures are free SQL.** Mostly `sum(...)`, but also
  `count(distinct ...)`, `avg(...)` and ratios; nothing declares
  additivity. Summing rows is wrong for these, which rules out local
  totaling as the meaning.
- **Measure filters are applied at a node's own grain**
  (`visitors/sql.rs`, `grain.rs`, `complex_measure.rs`). `Sales > 1000`
  planned by Region tests region sums.
- **Restricting a level to the detail's groups is not available today.**
  A segment join compares each key's raw field expression with plain
  `=` (`visitors/sql.rs`, `join_keys_strategy`): a truncated date key
  matches the wrong rows, a NULL never matches, a calculated dimension
  cannot be a key, measure comparisons are refused in a segment, and a
  segment's sub-plan skips the query's own segments. Hence dropping
  measure filters rather than restricting.
- **`top_n` stays put.** Its ranking sub-plan reads only the dimension
  filters and does not depend on what is projected (`visitors/top_n.rs`),
  so it restricts a level to the same N members as the detail.
- **Share-of-total does not use the query's filters as they are.**
  `denominator_filters` (`visitors/contribution.rs`) drops the measure's
  own filters and, with `ignore_partition_filters` (default true), the
  filters on projected non-partition dimensions. An auto partition is
  derived from the projected dimensions. Both depend on what is
  projected, so a level must be told the detail's answer.
- **Temporal comparisons shift date filters**; they need a date filter
  or a projected date, not both (`visitors/temporal.rs`).
- **The root is often a merge**, so a single `GROUP BY ROLLUP` at the
  end is not available in general.
- **A plan carries no limit**; `Plan::sql_with_limit` adds it at
  execution.
- **A run is a job** (`server/src/exec.rs`, `exec/src/runs.rs`): 200
  with a page or 202 with an id, `/results/{id}`, cancel (which
  cascades to children), timeouts that include queue time, a
  per-connection concurrency cap, CSV and NDJSON streaming. A cache hit
  is decided per SQL key inside `submit`, and a success supersedes
  older entries of its key.

## Options considered

**A. Total the result rows locally.** One implementation, no extra
scan, regroupable from the cache. Wrong for non-additive measures,
calculations, windows and temporal comparisons, and under truncation;
invisible to plan-only callers. Kept only as an optimization.

**B1. `GROUPING SETS` / `ROLLUP`.** One scan, correct per set. Not
expressible as one clause over a merge root; it could go into each
aggregation node and be merged on keys plus `GROUPING()`, but MySQL has
only `WITH ROLLUP`, SQLite neither, and the row limit would cut total
rows. Deferred as an optimization.

**B2. One planned statement per level (chosen).** Correct for every
measure and calculation, through every shape the planner handles, in
every dialect, and visible to plan-only callers as SQL. Cost: one more
warehouse scan per level, plus any ranking or segment sub-plans the
level repeats.

## The spec

```json
"totals": [[], ["Region"]]
"totals": "rollup"
```

- A level is the list of dimension projections it **keeps**. A name
  resolves as segment `apply_to` does: projection alias first, then
  field uid, refused when it matches more than one. Calculated
  dimensions (non-aggregate calculations) count as dimensions.
- `[]` is the grand total. `"rollup"` is every proper prefix of the
  dimension projections in projection order, grand total included,
  regardless of axis. A pivot's column totals are written as explicit
  levels.
- Refused: a level naming a measure or an unknown name, a level that
  keeps every dimension, duplicate levels, more than **8** levels
  (a `"rollup"` over nine or more dimensions is refused, not cut), and
  a kept calculated dimension that reads a dropped one.
- `Query` gains `totals: Vec<Level>`; `to_spec` writes lists, so
  `"rollup"` expands on the way back.
- Refused with totals in v1: expanding segments (their carried columns
  have generated aliases a level cannot name), and a window or share
  whose referenced field is projected more than once (references match
  by field uid, so a pin cannot say which).

## How a level is planned

A level is built from the **lowered detail query**, not by lowering the
spec again (re-lowering refuses a window or share whose reference was
dropped; stripping blindly plans something else). A pass, run before
planning, makes each level's query:

1. **Pin what the detail resolved.** Auto partitions and orders (`-1`)
   on windows and shares become explicit refs (`partition_refs: []`
   for none). A share's ignorable filters, today derived from the
   projected dimensions, are resolved against the detail and handed to
   the level as a new decorator attribute, so the denominator is the
   detail's.
2. **Drop filters that involve a measure**, recording them in
   `dropped_filters`. Every other filter, `top_n` included, stays.
3. **Drop the dimensions the level does not keep**, and mark absent
   every projection that cannot be computed without them (table below),
   transitively: a calculation reading an absent projection by alias is
   absent too. Absent projections are left out of the level's statement
   and its columns, and named in `absent`. A level left with nothing to
   compute is refused, naming what it could not compute.
4. **Plan** the result as any query.

| Projection | Absent at a level when | Otherwise |
|---|---|---|
| window | its (pinned) partition or order dimension is dropped | computed |
| temporal comparison | the query has no date filter and its date is dropped | computed: with a date filter, LY of a grand total is meaningful |
| share-of-total | a (pinned) denominator dimension is dropped | computed against the detail's denominator |
| calculation reading a dropped dimension inside an aggregate | never | computed: it lifts to a synthetic measure, which dropping the dimension may newly allow |
| calculation reading a dropped dimension outside an aggregate | always | — |
| anything reading an absent projection | always | — |

A format or display template that reads a dropped or absent column is
dropped for that level, and the column's own format applies. An
`order_by` on an absent column is ignored.

## The plan and the result

```json
plan: { sql, columns, ..., totals: [ { level, sql, columns, absent, dropped_filters } ] }
```

- A level's columns are the detail's minus the dropped dimensions and
  the absent columns, in the same order, so a client joins a level to the
  rows by dimension values and by column name.
- A level carries its own datasource: with fewer dimensions, a smaller
  table may answer it.
- A level's `order_by` is the detail's, restricted to what it keeps.

A run is a **group** (decided 2026-12-02, over an earlier child-job
design): the detail and each level are submitted as ordinary jobs, each
cached by its own SQL (`run_cache_key`), so each is a hit, joins an
identical run in flight, or starts. A row in `job_groups` (migration 4)
names them in order, the detail first, with what each part is (level,
absent, dropped filters, columns). It is written once and never
changed, and its id is a digest of what it holds, so the same request
answered by the same results is the same group.

- **Why not parent and child jobs.** With caching by SQL, a level is
  often another request's result and a detail may be a plain query's.
  Child ids written on a cached detail would show totals to a plain
  query that never asked, and two requests with different levels would
  overwrite each other's list. A detail keyed by its levels would not be
  shared with a plain query, and would run again each time the levels
  change. The group runs nothing and changes nothing, so neither
  happens and there is no race.
- **Mixed vintages.** Only what is not kept runs; each part reports its
  own `finished_at` and `cache_age_secs`.
- **Deadline.** A part's timeout counts its time queued as well as its
  time running, as any job's does. Under a cap of one and slow
  statements, a level can time out in the queue; raise the cap or the
  timeout.
- **One wait.** `/run` and `/results/g-…?wait=` wait once, across every
  part.
- **Restart.** The parts requeue as any job does; the group is in
  SQLite and needs nothing.
- **Prune.** A group is deleted with the first of its jobs to be
  forgotten.

## Later: optimizations and extensions

- **Restricting levels to the detail's groups**, so measure filters can
  apply at a level: a planner step that embeds the detail's surviving
  groups and joins them on the decorated expressions, NULL-safe per
  dialect. Would let `dropped_filters` go away.
- **Local totals**, when every measure is known additive (`sum`,
  `count`, `min`, `max`, not distinct), no calculation, window or
  temporal decorator is present, and the detail is complete.
- **`GROUPING SETS`**, pushed into each aggregation node and merged on
  keys plus `GROUPING()`, in the dialects that have it.
- **Sharing** the ranking and segment sub-plans between the detail and
  its levels.

## Build order

1. Spec: `totals`, resolution, refusals, `Query.totals`, `to_spec`.
2. Planner: the level pass (pin, drop filters, drop dimensions, absent)
   and `Plan.totals`, including the share's pinned ignorable filters.
   Planner tests over a single-fact, a multi-fact (merge root), a
   segmented, a share, a window, a temporal, a `top_n`, a measure-filter
   and a lifted-calculation query, asserting levels sum to the detail
   where the measures are additive and nothing is dropped.
3. Server: groups of jobs, the result fields. CLI: `zsql sql` prints
   levels; a local `zsql run` refuses totals. (Done.)
4. Execution tests on the compose datasources, including a truncated
   detail and a `top_n` with its dimension dropped.
