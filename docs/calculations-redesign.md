# Calculations, Filtered Measures, LOD, and Post-Aggregation Filtering

Status: rev 4 (2026-12-10) — approved; Phases 0, 1, 2, 3, and 4 complete.

This document specifies the redesign of 0sql's calculation system and the
closely related query primitives that make ad-hoc analytical queries
expressive, predictable, and easy for LLMs and non-technical users to
write right on the first try.

## 1. Goals and Constraints

1. **Maximum analytical expressiveness** without forcing model authors to
   pre-declare every slice, ratio, or bucket in YAML.
2. **Simple, SQL-shaped formulas** — keep `calc(...)` looking like normal
   SQL, with minimal orthogonal spec fields for the few things SQL's flat
   `SELECT` syntax cannot express unambiguously (filtered measures,
   level-of-detail grain, post-window filtering, and ordering).
3. **Easier than pure SQL for LLMs** — declarative building blocks,
   automatic CTE staging, NULL-safe merges, zero `max()` re-aggregation
   hacks, and explicit refusals instead of silent wrong answers.
4. **Golden policy** — existing golden `.jsonl` files are **never edited**.
   All new capabilities get new golden cases in
   `fixtures/golden/cases/zsql_regressions_test.jsonl` (plus DuckDB and
   Postgres execution tests). Before any change alters the output of an
   existing golden case, every affected case is walked through
   individually and explicitly approved (see Section 9).

## 2. What Is Broken Today

Today, `crates/spec/src/spec.rs` classifies every calculation with one
regex heuristic:

```rust
let field_type = if parsed.has_aggregate_functions() { "measure" } else { "dimension" };
```

That single binary produces six cascading problems:

1. **Misclassified post-agg arithmetic and labels.** `[Net Paid] * 2` and
   `case when [Net Paid] > 1000 then 'VIP' else 'Standard' end` have no
   aggregate function, so they are classified as `"dimension"`. Ad-hoc
   workarounds across `resolved.rs` (`measure_dependent`), `spec.rs`
   (`segment_targetable`, `is_level_dimension`), `totals.rs` (`lifts`),
   `visitors/sql.rs` (`ungroupable`), and `lift.rs` try to patch over it —
   and `lift.rs` misses non-aggregating calcs, allowing
   `month(date), store net paid, calc(case when [Item Category]@d = 'Books' then [Store Net Paid]@m end)`
   to silently widen the child CTE to `(Month, Item Category)`, explode
   output rows, and corrupt sibling measures.
2. **Broken re-aggregation over existing measures.** `avg([Store Net Paid]@m)`
   plans a child CTE computing `sum(ss_net_paid)` per group and then runs
   `avg(A0.msr)` on a 1-row-per-group `Merge` — silently returning `sum`
   instead of `avg`. `count(case when [Store Net Paid]@m > 100 then 1 end)`
   silently returns `0` or `1` per group.
3. **Grouping merges and `max()` hacks.** `sum([Web Net Paid]@m)` forces
   `Merge.should_group_by = Some(true)` (`crates/planner/src/resolver.rs`),
   which wraps every sibling measure and `HAVING` filter in an identity
   `max(...)` (`crates/planner/src/visitors/sql.rs`). Any wider child grain
   silently turns sibling totals into `MAX`.
4. **Fragile regex expression parsing.** `crates/spec/src/expr.rs` only
   checks `base.yml`'s `aggregate_functions`, missing dialect-specific
   `extra_aggregate_functions` (`bigquery.yml`, `snowflake.yml`,
   `clickhouse.yml`, `databricks.yml`), parametric calls like ClickHouse's
   `quantile(0.5)([M])`, `PERCENTILE_CONT(...) WITHIN GROUP (ORDER BY ...)`,
   `AGG(...) FILTER (WHERE ...)`, and `AGG(...) OVER (...)`.
5. **No per-projection filtered measures.** There is no way to ask for
   `US Revenue` vs `EU Revenue` (or `US Margin %` / `US Distinct Customers`)
   side by side over already-modeled measures without exposing raw fact
   columns as dimensions or hand-wiring keyed segments.
6. **No post-calculation / post-window filtering, no partitioned `top_n`,
   and no measure-ordered windows.** `FilterLeafSpec.field` resolves only
   semantic model fields, `top_n` is global only, and window `order_by`
   refuses measures and ignores caller key order.

## 3. Core Architecture: Token Parser, `CalcKind`, and NULL-Safe Merges

### 3.1 Token-Based Expression Parser (`crates/spec/src/expr.rs`)

Replace the regex-based aggregate/reference scans in `crates/spec/src/expr.rs`
with a small scanner/parser that tracks balanced parentheses, string
literals, `[bracket]` refs, parametric calls (`quantile(0.5)([M])`),
`WITHIN GROUP (...)`, `FILTER (WHERE ...)`, and `OVER (...)`.

**Dialect aggregate resolution:** Derive the aggregate list directly from
the project's datasource adapter(s) at lowering time (`aggregate_functions`
∪ `extra_aggregate_functions`). When all datasources in a project share
one adapter (the common case), lowering uses that exact dialect's list;
when a project spans multiple adapters, lowering uses their union and the
planner validates against the resolved datasource's dialect.

### 3.2 `CalcKind` and Order-Independent Resolution

Replace `calculation_field_type: Option<String>` with a typed 3-way
`CalcKind`, resolved across calculation `[Alias]` references via a
**topological sort** (so calculation order in `projections` / `calculations`
never affects classification, and cycles between distinct calculations
`A → B → A` are refused cleanly).

**Shadowing and self-reference rules:**
- **No self-reference:** A calculation **never** resolves an `[Alias]`
  reference to its own alias. Thus
  `{"calculation": true, "alias": "Net Paid", "sql": "[Net Paid] * 1.1"}`
  binds `[Net Paid]` to a peer projection or the semantic field `Net Paid`
  rather than creating a self-cycle.
- **Order-independent shadowing:** Because alias lookup sees all peer
  projections (not only earlier ones, a change from today's
  declaration-order `peers` in `crates/spec/src/spec.rs:458-466`), a later
  calculation's alias shadows a model field of the same name for earlier
  calculations as well; `@d`/`@m` reaches past any projection alias to the
  model field.

| `CalcKind` | Rule | Grain & SQL Compilation | `columns[].kind` |
|---|---|---|---|
| **`Dimension`** | No grouping aggregate, no `OVER`, reads only dimensions/constants/other `Dimension` calcs — **or** non-aggregating calc with `lod: "row"` or `lod: {"fixed": [...]}` | Joins `GROUP BY`. Pushed into child `Aggregation`/`Query` nodes (or `LEFT JOIN`ed 1:1 on plain `=` for `lod: fixed`). | `"dimension"` |
| **`Aggregate`** | Contains ≥1 grouping aggregate call outside `OVER (...)` (over dimensions, existing measures, or mixed) | Decomposed **per outermost aggregate call** into lifted synthetic measures (`synmsr:`) or isolated 2-stage LOD CTEs. Any surrounding arithmetic becomes `PostAgg`. | `"measure"` |
| **`PostAgg`** | No grouping aggregate, but depends on ≥1 measure (directly, by alias, or transitively) **or** contains `OVER (...)` | Evaluated after aggregation at the query's output grain. **Never enters `GROUP BY`.** Inlined into a single `SELECT` when single-universe, undecorated, and without `OVER`; otherwise on a non-grouping `Merge`. | `"measure"` (UI reads `data_type` for string/bool labels) |

**Mandatory alias rule for modified projections:** Any projection with
`filters` (Section 4) or `lod` (Section 7) **must declare an explicit
`alias`** (refused at lowering if absent). Otherwise a filtered or LOD
projection takes the base field's name and silently shadows it for later
`[Field]` references.

**Structural invariant:** Because every user grouping aggregate lives in a
child `Aggregation` node (or an isolated LOD sub-CTE), **root `Merge`
nodes never set `should_group_by = true` for user queries.** Identity
`max(...)` wrapping (`reaggregable_measure`) is removed from root merges
(kept only on `visitors/inclusion.rs`'s private `re_agg` node). All six
ad-hoc classification checks — `resolved.rs::measure_dependent`,
`spec.rs::segment_targetable`, `spec.rs::is_level_dimension`,
`totals.rs::lifts`, `visitors/sql.rs::ungroupable`, and `lift.rs` —
collapse into `CalcKind`.

### 3.3 NULL-Safe Merge and Join-Back Strategy (Prerequisite of Phase 1)

Today, a grouping `Merge` accidentally folded unmatched `NULL`-key rows
from `FULL OUTER JOIN ... ON A0.dim = A1.dim` back into one row via
`GROUP BY COALESCE(...)`. Removing grouping merges (Phase 1) and adding
filtered forks (Phase 2), LOD merges (Phase 3), and `top_n` join-backs
exposes plain `=` joins on nullable dimensions to duplicate `NULL` rows or
dropped winners.

**One universal plain-equality NULL-safe join form** works on every
dialect with `FULL OUTER JOIN` (verified on local Postgres 18 as
`Merge Full Join`, avoiding both Postgres/BigQuery's rejection of
`IS NOT DISTINCT FROM` on `FULL JOIN` and $O(N^2)$ nested-loop `OR`
plans):

```sql
FULL OUTER JOIN A1
  ON  COALESCE(A1.dim, <c>) = COALESCE(A0.dim, <c>)
  AND (A1.dim IS NULL)      = (A0.dim IS NULL)
```

- **No sentinel collisions:** `<c>` is any constant of the key's type
  (`''`, `0`, `DATE '1970-01-01'`, `TIMESTAMP '1970-01-01 00:00:00'`,
  `false`). The second equality ensures a real value equal to `<c>` never
  matches a `NULL`.
- **Untyped keys (`Field.data_type == None`):** Compare
  `COALESCE(CAST(dim AS <text_type>), '')` on both sides; both sides are
  the same column, so text equality matches value equality.
- **SQL Server boolean equality:** Because T-SQL does not allow
  `(x IS NULL) = (y IS NULL)`, `sqlserver.yml` renders the second
  equality as `CASE WHEN A1.dim IS NULL THEN 1 ELSE 0 END = CASE WHEN A0.dim IS NULL THEN 1 ELSE 0 END`.
- **Chained 3+ inputs:** Preserves today's exact merge structure (including
  broadcasting coarser inputs onto finer detail rows):
  ```sql
  ON  COALESCE(A2.dim, <c>) = COALESCE(A0.dim, A1.dim, <c>)
  AND (A2.dim IS NULL)      = (COALESCE(A0.dim, A1.dim) IS NULL)
  ```
- **Where this applies:**
  - **Applies to:** All `Merge` joins on query dimensions (multi-fact,
    filtered forks, `temporalize`, `contribute`, `lod` merges on query
    dims) and all `top_n` join-backs (both global and partitioned).
  - **Does NOT apply to `lod: fixed` entity join-backs:** A `lod: fixed`
    entity-attribute CTE explicitly filters out NULL keys
    (`WHERE <dims> IS NOT NULL`) and `LEFT JOIN`s back with **plain `=`**
    so fact rows with NULL entity keys receive a `NULL` tier rather than
    matching a NULL-key CTE group (Section 7).
- **MySQL limitation (unchanged in Phase 0):** MySQL has no
  `FULL OUTER JOIN` and continues using `LEFT JOIN` (`dialects/mysql.yml`),
  meaning rows present only in a later input (e.g. a web-only category or
  an EU-only row from `override_filters: true`) are dropped on MySQL, as
  today. A MySQL key spine (`SELECT dims FROM A0 UNION SELECT dims FROM A1`
  followed by `LEFT JOIN` on `<=>`) is deferred as its own follow-up and
  touches no goldens.

## 4. Case 1 — Projection-Scoped Filtered Measures

### Spec & Shorthand

Add two optional fields to `ProjectionSpec`:
- `filters`: the exact same flat array or `{and / or}` filter tree accepted
  at query top-level.
- `override_filters: bool` (default `false`): when `false`, projection
  filters **intersect (`AND`)** with query-level filters; when `true`,
  projection filters **replace** query-level filters on the *same* field(s)
  while keeping query-level filters on other fields (e.g. `Date = 2024`).

Allowed on **measure field projections** and **measure-reading calculation
projections** (pushing the filter down to the measures the calculation
reads, just as `temporalize` and `contribute` do). **Requires an explicit
`alias`.**

```json
{
  "projections": [
    {"field": "Date", "decorators": [{"type": "truncate", "grain": "month"}], "order_by": "asc"},
    {"field": "Store Net Paid", "alias": "Total Revenue"},
    {"field": "Store Net Paid", "alias": "US Revenue",
     "filters": [{"field": "Country", "predicate": "equals", "value": "US"}]},
    {"field": "Margin", "alias": "US Margin",
     "filters": [{"field": "Country", "predicate": "equals", "value": "US"}]},
    {"calculation": true, "alias": "US Share",
     "sql": "[US Revenue] * 1.0 / nullif([Total Revenue], 0)"}
  ],
  "filters": [
    {"field": "Date", "predicate": "between", "value": "2024-01-01", "value_end": "2024-12-31"}
  ]
}
```

Shorthand sketch: `store net paid where (country = US) as US Revenue`.

### Compilation — Unified Through `segment_fork.rs`

Filtered measures compile **exclusively via CTE forking**, reusing
`crates/planner/src/visitors/segment_fork.rs` by generalizing its bucket
key from `(segment_signature, universe)` to `(slice_signature, universe)`
where `slice_signature` combines a projection's segment links and its
projection-level filters:
- Measures sharing the same `(slice_signature, universe)` (e.g. `US Revenue`
  + `US Margin` + `US Customers`) share **one** forked `Aggregation` CTE
  and merge back on the query's dimensions via Section 3.3's two-equality
  NULL-safe `ON` clause.
- **Why no inline `CASE WHEN` fold:** Inline folding is **not**
  semantically equivalent to CTE forking (`count(CASE WHEN ...)` yields `0`
  instead of `NULL`; all-filtered queries emit empty groups; `override_filters`
  fails under the base `WHERE`; `INNER JOIN`s leak into sibling measures).
  Using `segment_fork.rs` guarantees one uniform semantics across every
  measure type with zero join leakage.

### Edge-Case Rules for Filtered Measures

- **Dimension filters only:** Measure filters (`HAVING`) inside
  `ProjectionSpec.filters` are refused with a message pointing to
  `segments` (for entity cohorts) or a `PostAgg` `CASE` (for group masking).
- **Unreachable filter dimension:** If `ProjectionSpec.filters` names a
  dimension `D` that the measure's universe cannot reach, **refuse** at
  resolution naming the measure's table(s) and `D`.
- **`override_filters: true` against an `OR` tree:** If any field named in
  the projection's `filters` appears inside an `OR` branch of the query's
  filter tree, **refuse** rather than mutating half of an `OR` expression.
- **`override_filters: true` row set:** A query filtered to `Country = US`
  with an `EU Revenue` (`override_filters: true`) column emits EU rows
  with `Total Revenue = NULL, EU Revenue = $X` on all dialects with
  `FULL OUTER JOIN` (on MySQL, `LEFT JOIN` drops EU-only rows per §3.3).
- **Filtered calculation reading an already-filtered alias:** The two
  filter sets **intersect** (unless `override_filters: true` on the outer
  calculation overrides filters on the same field).
- **`top_n` inside `ProjectionSpec.filters`:** Allowed; planned inside the
  forked CTE's own `top_n` sub-plan scoped to that slice's dimension
  filters.
- **Query-level `HAVING` with forked slices:** When a query has a
  query-level measure filter (e.g. `Total Revenue > 1000`) alongside a
  full-joined filtered fork, the measure filter applies on the root `Merge`
  so a `FULL OUTER JOIN` fork can never reintroduce groups that failed
  `HAVING`.
- **Composition with `temporalize` and `contribute`:** Because a filtered
  measure lives in a forked aggregation node with its own filters (exactly
  like a segmented measure), `temporalize` clones that node with shifted
  date filters — shifting any **projection-level date filter** alongside
  query-level date filters — and `contribute` builds its denominator node
  keeping the measure's own projection `filters` while applying
  `ignore_partition_filters` only to query-level dimension filters.
- **Non-matching groups remain `NULL`** (never auto-coalesced to `0`).
- **Security policies** always apply inside filtered slices.

## 5. Case 2 — Re-Aggregation Over Existing Measures (Per-Call Pushdown)

Replace `crates/planner/src/lift.rs` with a per-aggregate-call
decomposition pass (`decompose.rs`) that inspects every outermost grouping
aggregate call `C` inside a `CalcKind::Aggregate` formula.

### Row-Unwrappable Measures

A measure `M` on table `T` is **row-unwrappable** iff:
1. `M` has no semantic rules (`exclusions`, `inclusions`, `snapshot`).
2. `M`'s expression on `T` has no `measure_ref_ids` and parses as a single
   top-level value aggregate `AGG_0(inner)` where `AGG_0 ∈ {sum, min, max}`
   with no `DISTINCT` and no `OVER (...)`.
   - If `M` uses `FILTER (WHERE cond)`, unwrap to
     `(CASE WHEN cond THEN inner END)` so `M`'s built-in filter is kept.
3. **Open outer aggregate support:** Any SQL or dialect aggregate function
   (`sum`, `avg`, `min`, `max`, `stddev*`, `median`, `percentile_cont`,
   ClickHouse `quantile(0.5)(...)`, BigQuery `approx_quantiles`, etc.) may
   override a row-unwrappable measure — no closed allowlist is required.
4. **`avg(e)` measures:**
   - Not row-unwrapped for **different** outer aggregates (so
     `sum([Avg Price])` never silently becomes `sum(unit_price)`).
   - **Same-aggregate conditional filter (`AGG_1 == avg`):**
     `avg(case when [Category] = 'Books' then [Avg Price] end)` is NOT an
     aggregate override — it unwraps `avg(unit_price)` →
     `avg(CASE WHEN T1."i_category" = 'Books' THEN T0."unit_price" END)`
     (and bare `avg([Avg Price])` collapses via the identity shortcut).
   - For multi-level rollups over `avg(e)` (e.g. max of per-store avg
     price), use explicit `lod`.
5. **Other non-unwrappable measures:** `count(*)`, `count(e)`,
   `count(distinct x)`, wrapped expressions like `sum(x) / 100` or
   `coalesce(sum(x), 0)`, ratios (`sum(a) / sum(b)`), and rule-bearing
   measures are refused for row pushdown with a message naming `M`'s
   expression (except the identity shortcuts and filtered-slice lowering
   in rules 1 and 4a below).

### Per-Call Compilation Rules

1. **Identity shortcuts (no synthetic field, no grouping merge):**
   - `sum([M])` where `M` is `sum(e)` **or** `count(*)` / `count(e)` /
     `count(distinct e)` collapses directly to `[M]`.
   - `avg([M])` where `M` is `avg(e)`, `min([M])` where `M` is `min(e)`,
     and `max([M])` where `M` is `max(e)` collapse directly to `[M]`.
2. **Linear `sum` distribution (`sum(c1 * [A] ± c2 * [B] ± c)`):**
   - Whenever `sum(...)` wraps a pure linear combination of measures with
     no row-level predicates or non-linear ops coupling them (e.g.
     `sum([Gross] - [Discount])`, `sum([Store Net Paid] + [Catalog Net Paid])`,
     `sum(2 * [A] - [B])`), distribute to separate measure sums combined
     with an **all-NULL guard** so a group missing one term (e.g. zero
     discounts, or no catalog rows) does not collapse the entire group to
     `NULL`, while a group with zero rows across all terms stays `NULL`:
     ```sql
     CASE WHEN (s1) IS NULL AND (s2) IS NULL THEN NULL
          ELSE COALESCE(s1, 0) - COALESCE(s2, 0)
     END
     ```
   - **Additive constants** (e.g. `sum(2 * [A] + 1)`): on a **single host
     table**, distribute the constant `c` as `c * count(*)` under the same
     all-NULL guard so a `NULL` value in `a` does not drop the row's `+ 1`.
     Across **two fact tables**, refuse additive constants without a shared
     `lod` because `count(*)` has no single host table.
   - **Note vs. separate calls:** `sum([A]) + sum([B])` (or `[A] + [B]`,
     separate calls) follows standard SQL and evaluates to `NULL` when one
     side is missing, unlike a single `sum([A] + [B])` call.
3. **Pure dimension aggregate:** `count(distinct [Customer ID])` lifts to a
   synthetic measure (`synmsr:`) on every table reaching its dimensions
   (now composable inside compound formulas like
   `sum([Store Net Paid]) / nullif(count(distinct [Customer ID]), 0)`!).
   - **Zero-field aggregates (`count(*)`, `sum(1)`):** Host on the query's
     chosen fact universe when unambiguous (single universe or another
     projected measure pins the universe); if multiple candidate tables
     exist with no disambiguating measure or `hints`, **refuse as
     ambiguous** and ask for `hints` or a field from the intended table.
4. **Pure Structure Default Grain (when `lod` is omitted):**
   Default grain is determined **strictly by the aggregate call's own
   AST — never by what else the query projects or totals**, so meaning
   never flips when dimensions are added, dropped, or rolled up.
   `AGG(target) FILTER (WHERE cond)` is normalized identically to
   `AGG(CASE WHEN cond THEN target END)` and compiles portably across all
   13 dialects.

   | Call structure | Default behavior | Examples |
   |---|---|---|
   | **4a. `[M]` in value position only** (never inside a boolean predicate in `CASE WHEN` / `FILTER WHERE`) | **`row` grain** (unwrap `M`; for `sum(case when <dim_cond> then [M] end)`: `count(*)` → `1`, `count(e)` → `CASE WHEN e IS NOT NULL THEN 1 END`; for `avg(case when <dim_cond> then [AvgMeasure] end)`, unwrap `avg(e)`; for **identity `agg`** over a non-unwrappable `count(distinct)` or ratio measure under a single pure-dimension condition, e.g. `sum(case when [Category] = 'Books' then [Customers] end)`, lower to a **§4 filtered slice fork** of `M`!) | `avg([Store Net Paid])`, `max([Store Net Paid])`, `sum(case when [Item Category] = 'Books' then [Store Net Paid] end)`, `avg(case when [Item Category] = 'Books' then [Avg Price] end)`, `sum(case when [Item Category] = 'Books' then [Orders] end)`, `sum(case when [Item Category] = 'Books' then [Customers] end)` (slice fork), `avg([Store Net Paid] - [Store Wholesale Cost])` |
   | **4b. `[M]` in a predicate, NO entity dim `E` in target (`THEN`/`ELSE`/main arg)** | **`row` grain** (unwrap `M`) | `count(case when [Store Net Paid] > 100 then 1 end)`, `count(case when [Item Category] = 'Books' and [Store Net Paid] > 100 then 1 end)`, `sum(case when [Item Category] = 'Books' and [Store Net Paid] > 100 then [Store Net Paid] end)`, `avg(case when [Store Net Paid] > 0 then [Store Net Paid] end)` |
   | **4c. `[M]` in a predicate WITH entity dim(s) `E` in target** | **Auto `lod: {"include": E}`** (`query_dims ∪ E`, **whether or not `E` is projected!**), pushing any top-level pure-dimension `AND` conjuncts from `WHEN` / `FILTER` into the inner CTE's **`WHERE`** (never into its `GROUP BY`) | `count(distinct case when [Store Net Paid] > 100 then [Customer ID] end)`, `count(distinct [Customer ID]) filter (where [Store Net Paid] > 100)`, `count(distinct case when [Item Category] in ('Books', 'Music') and [Store Net Paid] > 100 then [Customer ID] end)` (pushes `i_category IN ('Books', 'Music')` to inner `WHERE`), `count(distinct case when [Orders] >= 3 then [Customer ID] end)` (`count(*)`), `count(distinct case when [Margin] > 0.30 then [Item ID] end)` (ratios), `count(distinct case when [Store Net Paid] > coalesce([Catalog Net Paid], 0) then [Customer ID] end)` |
   | **4d. Condition-only dim coupled with a measure predicate across `OR` or multiple `WHEN` branches** | **Refuse** (cannot push to a single inner `WHERE` and grouping by the condition dim splits entity totals) | `count(distinct case when [Item Category] = 'Books' or [Store Net Paid] > 100 then [Customer ID] end)`, multi-`WHEN` with different category filters + measure thresholds → ask for explicit `lod` (`"row"` or `{"include": [...]}`) or separate `filters`-scoped calculations |

   - **Cross-fact NULL note in 4c:** In
     `count(distinct case when [Store Net Paid] > [Catalog Net Paid] then [Customer ID] end)`,
     standard SQL applies: a customer with no catalog rows compares against
     `NULL` and is excluded unless written with `coalesce([Catalog Net Paid], 0)`.
   - **Non-additivity across time totals (expected):** In 4c, *"customers
     who spent > $100 in Jan"* (`0` for Alice at `$60`) + *"in Feb"* (`0`
     for Alice at `$60`) vs. grand total *"across Jan+Feb"* (`1` for Alice
     at `$120`) is intentionally non-additive — exactly like
     `count(distinct customer_id)` across months.
   - **Override & observability:** Passing explicit `lod: "row"` overrides
     4c to single-row semantics (*"customers with a single line item > $100"*).
     `/explain` (and `zsql sql --explain`) reports the inferred grain on
     each calculation (`inferred_lod: {"include": ["Customer ID"]}` or
     `"row"`).
5. **Aggregates over projection aliases:**
   - **Filtered simple measure alias** (`avg([US Revenue])` where `US Revenue`
     is `Store Net Paid` with `filters: [Country = US]`): supported —
     unwraps `Store Net Paid` → `ss_net_paid` and carries `US Revenue`'s
     `filters` onto the lifted `avg(ss_net_paid)` measure.
   - **`Dimension` calc alias** (`count(distinct [Full Name])`): supported —
     inlines the dimension calc's formula into the lifted measure.
   - **`PostAgg` calc alias** (`avg([AOV])`, `sum([2x Paid])`): supported
     **only with explicit `lod`** (2-stage rollup); otherwise refused.
   - **`temporalize`, `contribute`, or `lod` alias:** Refused in v1 (same
     as `PostAgg` aliases without `lod`).
6. **Non-linear cross-fact expressions inside a single aggregate call:**
   - **Separate calls:** `avg([Store Net Paid]) / nullif(avg([Catalog Net Paid]), 0)`
     lifts each call onto its own fact table and combines on a non-grouping
     `Merge`.
   - **Non-linear combined inside one call without `lod`**
     (`avg([Store Net Paid] + [Catalog Net Paid])`, `max([A] + [B])`,
     `sum([A] * [B])`): refused, suggesting either separate calls or an
     explicit shared `lod` (e.g. `lod: {"include": ["Customer ID"]}`).

## 6. Case 3 — Simple Post-Aggregation Calculations (`CalcKind::PostAgg`)

Examples: `[Web Net Paid] * 2`, `[Store Net Paid] / nullif([Orders], 0)`,
`case when [Item Category] = 'Books' then [Store Net Paid] * 1.1 else [Store Net Paid] end`,
`case when [Store Net Paid] > 1000 then 'VIP' else 'Standard' end`, and
window expressions (`[Net Paid] - lag([Net Paid], 1) over (order by [Date])`).

### Rules

1. **Transitive classification:** Any non-aggregating calculation reading a
   measure, a measure projection alias, another `PostAgg` calc, or an
   `OVER (...)` window is `CalcKind::PostAgg`.
2. **Projected-dimension guard:** Every dimension referenced by a `PostAgg`
   calculation must be projected (plain or decorated). Referencing an
   unprojected dimension without an aggregate or `lod` is refused,
   closing the grain-explosion bug where
   `case when [Item Category]@d = 'Books' then [Store Net Paid]@m end`
   silently widened `GROUP BY`.
3. **Decorated dimension references (`[Date]` in `Dimension` vs. `PostAgg`):**
   - In a **`CalcKind::Dimension`** calc (`extract(day from [Date])`
     beside `month(Date)`), `[Date]` refers to the underlying column
     `T1."d_date"` (computed pre-aggregation on base rows, preserving
     existing behavior).
   - In a **`CalcKind::PostAgg`** calc (`case when [Date] >= '2024-06-01' then [Store Net Paid] end`
     beside `month(Date)`), only the grouped `Month(Date)` value exists
     post-aggregation, so `[Date]` resolves through `Reference::Proj` to
     the **decorated projection SQL** (`DATE_TRUNC('month', T1."d_date")::DATE`),
     never raw `T1."d_date"`, ensuring inlined `SELECT` expressions always
     agree with `GROUP BY`. If the same dimension is projected twice with
     different decorators (`month(Date)` and `year(Date)`), bare `[Date]`
     is refused as ambiguous and must name the projection alias.
4. **Single-universe inlining:** When `chosen.len() == 1`, no visitor
   requires a `Merge` (no `temporalize`, `contribute`, `segment_fork`,
   `lod`, `exclusion`, `inclusion`, `snapshot`, `complex_measure`), and
   the calc has no `OVER (...)` or `window` decorator, inline the `PostAgg`
   expression directly in the single `SELECT`:
   ```sql
   SELECT
       T1."i_category" AS "Item Category",
       sum(T0."ws_net_paid") AS "Web Net Paid",
       (sum(T0."ws_net_paid")) * 2 AS "2x WPaid"
   FROM web_sales T0
   JOIN item T1 ON T0.ws_item_sk = T1.i_item_sk
   GROUP BY T1."i_category"
   ```
   When a `Merge` or `OVER` is present, evaluate on a non-grouping `Merge`.
5. **Column metadata:** `columns[].kind` is `"measure"` for all `PostAgg`
   calculations; UIs read `data_type` (`string`, `boolean`, `decimal`,
   etc.) for categorical vs. numeric rendering.

## 7. Case 4 — Explicit Level-of-Detail (`lod`)

Add an optional `lod` field to `ProjectionSpec` (usable on calculations
and, for `exclude`/`fixed` on query dims, directly on plain measure
projections). **Requires an explicit `alias`.**

```json
"lod": "row"
"lod": {"include": ["Customer ID"], "query_filters": "apply"}
"lod": {"exclude": ["Item Category"], "query_filters": "ignore_excluded"}
"lod": {"fixed": ["Customer ID"], "query_filters": "ignore"}
```

Dimension entries inside `include` / `exclude` / `fixed` accept either a
dimension name/uid string or a decorated projection object
(`{"field": "Date", "decorators": [{"type": "truncate", "grain": "day"}]}`).

**Multiple aggregate calls in one `lod` formula:** `lod` applies uniformly
to **every** aggregate call in that calculation (e.g.,
`lod: {"include": ["Customer ID"]}` on `avg([Store Net Paid]) / max([Store Net Paid])`
computes both over the same `(query_dims, Customer ID)` inner CTE). If two
aggregates need *different* LOD grains, define them as separate
projections and combine them in a `PostAgg` calculation.

### The Four Modes

| `lod` | Inner CTE Grain | Behavior |
|---|---|---|
| **`"row"`** | Fact-table row | Unwraps simple measures to row expressions. Non-aggregating formulas become `CalcKind::Dimension` in `GROUP BY` (fact-row histograms like `Order Size`). Aggregating formulas override 4c to row grain (e.g. single line item `> $100`). |
| **`{"include": [...]}`** | `query_dims ∪ dims` | Isolated inner aggregation at `query_dims ∪ dims` (supporting cross-fact merges at that common grain, e.g. `avg(coalesce([Store Net Paid], 0) + coalesce([Catalog Net Paid], 0))` per `Customer ID`), rolled up via the outer aggregate to `query_dims` and merged back on `query_dims`. If the formula also references an entity dimension `E` not listed in `include`, `E` is auto-added to the inner grain and reported in `inferred_lod`. |
| **`{"exclude": [...]}`** | `query_dims − dims` | Coarser aggregation CTE merged back on remaining `query_dims` (or `CROSS JOIN` when empty). Reuses `visitors/exclusion.rs`. **Refused** if any listed dimension is not projected by the query (no-op). |
| **`{"fixed": [...]}`** | Exactly `dims` | **1. Non-aggregating calc** (e.g. `Spend Tier`): builds a 1:1 entity-attribute CTE keyed on `dims` with **`WHERE <dims> IS NOT NULL`** (subject to `query_filters`), **`LEFT JOIN`s** it back onto consuming fact tables with **plain `=`** (zero fan-out; fact rows with `NULL` entity keys stay unmatched and get a `NULL` tier so grand totals reconcile), and projects it as a `CalcKind::Dimension` in `GROUP BY`. **2. Measure / aggregating calc with `dims ⊆ query_dims`**: coarser CTE at `dims` merged on `dims` via Section 3.3's NULL-safe join (pinned coarse total). **3. Aggregating calc with entity `dims` outside `query_dims`** (e.g. `State, calc(avg([Store Net Paid]))` with `fixed: ["Customer ID"]`): CTE 1 computes each entity's total at `dims` alone (`WHERE <dims> IS NOT NULL`, ignoring `State`, honoring `query_filters`); CTE 2 computes `SELECT DISTINCT <query_dims>, <dims>` from the fact universe (subject to query filters) to identify participating entities per output group; outer rollup joins CTE 2 `LEFT JOIN` CTE 1 on plain `=` and aggregates (`avg`/`max`/etc.) grouped by `<query_dims>`. *(A plain field projection with `fixed` dims outside `query_dims` has no rollup aggregate and is **refused**, pointing to an aggregating calc.)* |

### Query-Level Filters Inside `lod`

Unlike Tableau's `FIXED` (which ignores regular dimension filters by
default), 0sql applies query dimension filters by default across **all**
`lod` modes (`"row"`, `include`, `exclude`, `fixed`) so date filters prune
partitions and queries stay scoped to their filter window. Pass
`query_filters` to change this explicitly (RLS security policies are
**always** enforced regardless of `query_filters`):

- `"apply"` (default): push all query-level dimension filters into the
  LOD CTE — **excluding** any filter targeting the `lod` alias itself
  (e.g., `Spend Tier = 'VIP'` filters the consuming query *after* the tier
  CTE is joined back, never inside the tier CTE itself!).
- `"ignore"`: ignore all query-level dimension filters (Tableau-style
  filter-independent `FIXED`).
- `"ignore_excluded"`:
  - On `exclude: [D1, D2]`: keep unrelated query filters (`Date = 2024`),
    drop query filters on `D1, D2`.
  - On `fixed: [K1]`: keep query filters on `K1`, drop query filters on
    all dimensions *not* in `[K1]`.
  - Refused if any dropped field sits inside an `OR` branch of the query's
    filter tree (same rule as `override_filters`).

### Interactions With `temporalize`, `contribute`, and `totals`

| Combination | Behavior |
|---|---|
| `lod: "row"` + `temporalize` / `contribute` / `totals` | Behaves identically to any `CalcKind::Dimension` (or lifted measure when aggregating). |
| `lod: fixed` (entity dimension) + `totals` | Behaves like any dimension (`LEFT JOIN`ed 1:1 CTE): keeping the tier keeps the join; dropping it drops the join; totals sum cleanly because `LEFT JOIN` drops no fact rows. |
| `lod: fixed` (entity dimension) + `temporalize` sibling | With `query_filters: "apply"`, each period computes its own entity CTE with shifted date filters (period-relative cohorts: *"2024 VIPs vs. 2023 VIPs"*). With `query_filters: "ignore"`, both periods share one fixed entity CTE (stable cohort: *"same lifetime-VIP customers in 2024 vs. 2023"*). |
| `lod: include` / `exclude` / `fixed` (measure) + `totals` | `include` and `fixed` recompute at the coarser level (unless the formula reads a dropped projected dim outside an aggregate, in which case it is marked `absent`). `exclude: [D]` simplifies when `D` is already dropped by the level. |
| `lod: include` / `exclude` / `fixed` (measure) + `temporalize` / `contribute` | **v1 scope:** Supported for `lod: include` (pushing shifted date filters into the inner CTE, matching `snapshot` in `temporal.rs`); explicitly **refused** with a clear message for `contribute` over `lod: exclude` or `lod: fixed` measures until composed in a follow-up. `temporalize` over a plain measure with `lod: exclude` or coarse `lod: fixed` is planned (`docs/previous-period.md` section 3); over such a calculation it stays refused. |

## 8. Case 5 — Alias Filtering, Partitioned `top_n`, and Windows

### 8.1 Filtering on Any Projection Alias

`FilterLeafSpec.field` (and `value_field` / `value_end_field`) may target
any projection alias — calculations, `yoy_pct`, `share`, `lod` outputs, or
`window` projections — including `hidden: true` projections.

**Ambiguity rule** ("matches a semantic field" checks **exact names and
synonyms only — never fuzzy near-miss corrections**):
- Matches only a semantic field → semantic field.
- Matches only a projection alias → projection alias.
- Matches an undecorated, unfiltered, non-LOD projection of that exact
  same semantic field → unambiguous (same thing).
- Matches **both** a semantic field **and** a *different* projection alias
  (a calculation, decorated/filtered/`lod` projection, or renamed field) →
  **refuse as ambiguous** and require `field_type: "alias"` vs.
  `"dimension"` / `"measure"`.

**Deterministic 3-stage filter placement (works identically for flat
arrays AND `{and / or}` trees across all 13 dialects):**
1. **Stage 1 — Pre-agg (`WHERE` + `top_n`):** Semantic dimension filters,
   `CalcKind::Dimension` / `lod: "row"` / `lod: fixed` dimension filters,
   and `top_n` filters (both global and partitioned — see §8.2).
2. **Stage 2 — Post-agg / Pre-window (`HAVING` or post-merge `WHERE`):**
   Semantic measure filters **and** filters on non-window `PostAgg`,
   `temporalize`, `contribute`, and `lod` measure aliases. Equivalent
   filters (`Store Net Paid > 100` and `Double > 200`) therefore always
   execute at the **exact same stage** (before windows!).
3. **Stage 3 — Post-window (outer `SELECT ... WHERE`):** Filters
   referencing any `window` decorator or calculation containing `OVER (...)`.
- **Mixed-stage `OR` trees:** An `OR` group runs at the **latest stage**
  required by any of its leaves (e.g. `{or: [YoY > 0.10, Rank <= 3]}`
  runs at Stage 3 where both exist). **Explicit refusals:**
  - `top_n` inside any `OR` group is refused (set-ranking filter, not a
    row predicate).
  - A Stage-2/Stage-3 `OR` referencing an unprojected dimension is refused.
  - A date filter inside a Stage-2/Stage-3 `OR` when the query has a
    `temporalize` projection is refused (cannot shift half of a post-agg
    `OR` into the prior period).
- **Both Top-N orderings remain expressible without array-order magic:**
  - *"Among the top 3 best-selling items per category, keep only those with
    YoY > 10%"* → partitioned `top_n` (Stage 1) + `YoY > 0.10` (Stage 2).
  - *"Top 3 items per category among those with YoY > 10%"* → `YoY > 0.10`
    (Stage 2) + `rank(Store Net Paid by Category)` + `Rank <= 3` (Stage 3).

### 8.2 Partitioned `top_n`, Bottom-N, and Deterministic Ties

Extend `visitors/top_n.rs` (NOT post-agg row filtering) with optional
fields on the `top_n` filter leaf:
- `partition_by: Vec<String>` (default `[]` = global top-N).
- `direction: "desc" | "asc"` (default `"desc"`; `"asc"` = Bottom-N).
- `with_ties: bool` (default `false` → `ROW_NUMBER()`; `true` → `RANK()`).
- `top_n_measure` accepts semantic measures, `CalcKind::Aggregate` calcs
  (e.g. `avg([Store Net Paid])`, `count(distinct [Customer ID])`), and
  plain `PostAgg` arithmetic over measures well-defined at the ranking
  grain (e.g. `Margin % = [Profit] / [Sales]`). Filtered, `window`,
  `temporalize`, `contribute`, and `lod` aliases are refused as
  `top_n_measure` in v1 with a clear message.

**Grain, SQL compilation, and golden preservation:**
- **Global `top_n` (`partition_by: []`, `direction: "desc"`, `with_ties: false`):**
  Keeps the exact existing `ORDER BY ... LIMIT N` sub-plan in
  `visitors/top_n.rs`. In Phase 4, emitting the dialect `nulls_last`
  template whenever the ranking expression can be `NULL` (anything other
  than `count(*)`) fixes Postgres NULL-first sorting on nullable measures
  (touches **6** existing base goldens that rank by `sum(...)`, reviewed
  individually in Phase 4). Its `INNER JOIN` join-back uses Section 3.3's
  two-equality NULL-safe `ON` clause in Phase 0 so a NULL-key winner is
  never dropped after taking a slot.
- **Partitioned / `with_ties` / `asc` `top_n`:** Plans a ranking sub-plan
  at the exact grain **`partition_by ∪ {field}`** (applying query
  dimension filters), NOT the query's result-row grain. With `Month,
  Category, Brand`, *"top 3 brands per category"* ranks at `(Category,
  Brand)` and joins the 3 winning `(Category, Brand)` pairs back onto the
  main aggregation via Section 3.3's two-equality NULL-safe `ON` clause —
  keeping all months for those 3 brands.
- **Deterministic tiebreaking:** Because 0sql caches results by planned
  SQL, `with_ties: false` (`ROW_NUMBER()`) always appends `<field_expr> ASC`
  as a deterministic secondary tiebreaker:
  `ROW_NUMBER() OVER (PARTITION BY <part> ORDER BY <measure> DESC <nulls_last>, <field_expr> ASC) <= N`.
- **Survives `totals`:** Because the join-back on `(partition_by, field)`
  does not require `field` (or even `partition_by`) to be projected,
  partitioned `top_n` stays applied at **all** total levels — so category
  subtotals and grand totals cover the exact same winning `(partition_by,
  field)` set as the detail rows, matching global `top_n`.

### 8.3 Measure-Ordered Windows, Frames, and Dialect-Safe `NULLS FIRST/LAST`

1. **Dialect-aware `NULLS FIRST` / `NULLS LAST`:** Add explicit ordering
   templates to `dialects/*.yml` (`base.yml` uses native `NULLS FIRST` /
   `NULLS LAST`; `mysql.yml` and `sqlserver.yml` emit
   `CASE WHEN <expr> IS NULL THEN 1 ELSE 0 END, <expr> <dir>`).
2. **Window `order_by`:** Accept an ordered list
   `[{"field": "...", "dir": "asc"|"desc", "nulls": "first"|"last"}]`
   (keeping legacy map form accepted). Allows **any projected column**
   (dimensions, measures, or calculation aliases) and preserves exact
   multi-key precedence (unlocks Pareto curves, ascending ranks, and
   ranking by a different measure).
3. **Window frames:**
   - `last_value` emits
     `ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING` even with
     explicit `order_by` (fixing SQL's default-frame trap where
     `last_value` otherwise returns the current row; `first_value` already
     works under SQL's default frame).
   - Optional `frame: {"unit": "rows"|"range", "start": ..., "end": ...}`
     for centered/forward/range moving windows alongside `mode: "moving" | "running"`.
4. **Top-level `order_by` (optional):**
   `[{"field": "...", "dir": "asc"|"desc", "nulls": "first"|"last"}]`
   decouples multi-column sort priority from column display order.
5. **`totals` interaction:** Stage-2 and Stage-3 alias filters (`PostAgg`,
   `temporalize`, `window`) are dropped at coarser total levels and
   reported in `dropped_filters` (matching `crates/planner/src/totals.rs`);
   Stage-1 `Dimension`, `lod: "row"`, `lod: fixed` dimension filters, and
   global/partitioned `top_n` are kept.

## 9. Golden Test Policy and Complete Impact Audit

There are **201 base golden cases** in `fixtures/golden/cases/` (390
including the 189 `@dev` variants). Existing golden `.jsonl` files are
**never edited**:
- New capabilities get new test cases in
  `fixtures/golden/cases/zsql_regressions_test.jsonl` and execution tests
  in `crates/project/tests/`.
- Every existing golden case whose SQL changes is walked through
  individually for approval (no legacy golden becomes newly refused under
  this design, so a `SUPERSEDED` error list is not needed for Phases 0–4).

### Proposed Phase 0 Golden Comparison Rule (Needs Approval)

With Section 3.3's two-equality NULL-safe join, the **65 base merge-join
cases** (64 `FULL OUTER JOIN` + 1 `LEFT JOIN` on dimension keys) and the
**10 base `top_n` join-back cases** (`6` in `top_n_test.jsonl`, `3` in
`segment_test.jsonl`, `1` in `zsql_regressions_test.jsonl`) differ from
Rails **solely in their `ON` clause**.

Listing ~150 per-case substring entries in `KNOWN_DIFFERENCES` would
disable full-SQL checking on all of them. Instead, propose adding **one
reversible normalization pass** in `crates/golden/src/lib.rs` that
rewrites
`COALESCE(X, <c>) = COALESCE(Y, <c>) AND (X IS NULL) = (Y IS NULL)` back
to `X = Y` before comparison — keeping every other byte of all 75 base
cases (150 with `@dev`) strictly checked against Rails, while dedicated
new tests pin the exact two-equality `ON` clause.

### Impact by Phase

| Phase | Existing Base Goldens Affected | Notes |
|---|---|---|
| **Phase 0 (NULL-safe ON clauses + parser + `NULLS` templates)** | **65** merge-join + **10** `top_n` join-back base cases (`ON` clause only) | Verified on local Postgres 18 + DuckDB; covered by the reversible ON-clause normalization rule (pending approval). |
| **Phase 1 (Core calc engine — Cases 2 & 3)** | **16** of the 31 base calc cases (exact breakdown below) | 15 unchanged, 10 grouping-merge removed, 1 isolated sub-CTE (`Actives`), 3 single-pass inlined, 2 semantic (`max([Net Paid]@m)`). |
| **Phase 2 (Filtered measures — Case 1)** | **0** | Purely additive (`ProjectionSpec.filters` / `override_filters`). |
| **Phase 3 (Explicit `lod` — Case 4)** | **0** | Purely additive (`ProjectionSpec.lod`). |
| **Phase 4 (Alias filters, partitioned `top_n`, windows — Case 5)** | **6** global `top_n` `NULLS LAST` base cases | 2 in `top_n_test`, 3 in `segment_test`, 1 in `zsql_regressions_test` (rank by `sum(...)`); 0 existing goldens use `last_value` decorator; all other additions are new optional fields. |

### Exact Phase 1 Breakdown — All 31 Base Calculation Goldens

| Category | Count (base) | Cases |
|---|---:|---|
| **Unchanged** (pure dim calcs, multi-universe `PostAgg`, snapshots, temporal calc) | **15** | `test_a_calculation_standing_on_a_measure_stays_at_the_merge`, `test_a_dimension_calculation_over_a_projected_date_...`, `test_a_dimension_calculation_over_an_unprojected_date_...`, `test_cross_domain_query_dim_and_m_calc`, `test_dimension_calc_only`, `test_measure_calc_only_multi_universe`, `test_mixed_references_cross_domain_query`, `test_mulitple_calculations_referencing_same_dimension`, `test_test_multi-pass_calculated_query`, `test_unprojected_dimension_ref`, `ExclusionMeasureTest#test_a_dimension_calculation_...`, `ExtendedBlendQueriesTest#test_calculation_with_blended_dim_ref`, `SnapshotMeasureTest#test_calculated_snapshot_measure`, `SnapshotMeasureTest#test_calculated_snapshot_measure_with_calc_also_projected`, `TemporalizerTest#test_yoy_calc_local_ref` |
| **Same results, grouping Merge & `max()` removed** | **10** | 9 `sum([M]@m)` cases (`test_measure_filter_on_a_grouping_merge_is_aggregated_in_having`, `test_ordering_by_a_measure_on_a_grouping_merge_aggregates_it`, `ContributorTest` ×4, `DecoratedQueriesTest#test_windowing_a_measure_calculation_...`, `SegmentTest#test_expressions_read_the_unsegmented_copy_...`, `TemporalizerTest#test_yoy_measure_is_max-wrapped_...`) + `test_a_window_calculation_over_a_measure_alias_stays_out_of_GROUP_BY` (lifting `Actives` removes the outer `GROUP BY`) |
| **Same results, isolated sub-CTE (removes `max()` from sibling measures)** | **1** | `test_a_shared_dimension_in_a_final-pass_calculation_coalesces_across_the_blend` (under Rule 4c, `[Net Paid]@m > 0 or [Web Net Paid]@m > 0` beside `[Category]@d` auto-plans as `include: [Category]` in its own sub-CTE — adds one isolated sub-CTE so sibling measures no longer get `max()`-wrapped) |
| **Same results, single-pass SQL** (redundant single-universe CTE removed) | **3** | `test_test_single_query_calculation`, `test_measure_calc_only`, `test_case_insensitive_projection_reference` |
| **Semantic changes** (walk through individually + new regression goldens) | **2** | 1. `test_aggregation_functions_wrapping_projection_refs` (`max([Net Paid]@m)` becomes real `max(ss_net_paid)`). 2. `test_a_windowed_measure_re-aggregates_inside_the_window_...` (`max([Net Paid]@m)` becomes real `max(ss_net_paid)`). |
| **Total** | **31** | **15 + 10 + 1 + 3 + 2 = 31** |

### Separate Independent Correctness PRs (Outside Phases 0–4)

1. **`NULLIF(..., 0)` in `visitors/contribution.rs`:** Touches **22 base
   cases** (19 in `contributor_test.jsonl` + 3 in
   `zsql_regressions_test.jsonl`). Audit and approve in its own PR.
2. **Security policy triggers on calculation/filter-only fields
   (`visitors/security.rs`):** Audit all **24 base cases** in
   `security_visitor_test.jsonl` in its own PR.
3. **MySQL full-outer key spine (`UNION` + `<=>`):** Optional follow-up
   for cross-dialect full-outer parity on MySQL (0 goldens affected).

## 10. Phased Build Order

1. **Phase 0 — Foundations & Two-Equality NULL-Safe Joins:**
   - Implement the two-equality NULL-safe join `ON` clause (§3.3, with
     typed constants, untyped `CAST` fallback, and SQL Server `CASE`
     emulation) for `Merge` joins and `top_n` join-backs; add the approved
     ON-clause normalization rule to `crates/golden/src/lib.rs` and verify
     on Postgres + DuckDB.
   - Implement the token-based expression parser in `crates/spec/src/expr.rs`
     (supporting `WITHIN GROUP`, `FILTER`, `OVER`, parametric ClickHouse
     aggregates `quantile(0.5)(...)`, and project-datasource dialect
     `extra_aggregate_functions`).
   - Add dialect `nulls_first` / `nulls_last` templates across
     `dialects/*.yml` (including MySQL/SQL Server `CASE` emulations).
2. **Phase 1 — Core Calculation Engine (Cases 2 & 3):**
   - `CalcKind::{Dimension, Aggregate, PostAgg}` with topological
     dependency resolution (excluding self-references) in `crates/spec`.
   - `crates/planner/src/decompose.rs` (replacing `lift.rs`): per-call
     pushdown (unwrapping `sum`/`min`/`max` for any outer aggregate,
     allowing `avg(case when <dim> then [AvgMeasure] end)`, blocking
     cross-aggregate overrides on `avg`), identity shortcuts, NULL-safe
     linear `sum` distribution (including single-table `c * count(*)`
     constants), Pure Structure default grain (Rules 4a–4d, including §4
     slice-fork lowering for `count(distinct)`/ratio masks and
     `inferred_lod` in `/explain`), alias aggregates, and `PostAgg`
     projected-dimension guard (resolving decorated dims via
     `Reference::Proj`).
   - Remove root `Merge.should_group_by`, `max()` hacks, and the 6 ad-hoc
     classification checks; enable single-universe `PostAgg` inlining.
   - Walk through each of the 16 affected base calc goldens one by one for
     approval; add new regression goldens & DuckDB/Postgres execution
     tests.
3. **Phase 2 — Filtered Measures (Case 1):**
   - `ProjectionSpec.filters` + `override_filters` + mandatory-alias check
     in `crates/spec` and `crates/shorthand`.
   - Generalize `visitors/segment_fork.rs` to bucket by
     `(slice_signature, universe)` with unreachable-dim refusal,
     `OR`-override refusal, `HAVING` on root Merge, filtered-alias
     intersection, and `temporalize`/`contribute` preservation (including
     shifting projection-level date filters).
4. **Phase 3 — Explicit LOD (Case 4):**
   - `ProjectionSpec.lod` (`"row"`, `include`, `exclude`, `fixed`,
     `query_filters`) + mandatory-alias check in `crates/spec` and
     `crates/shorthand`.
   - Unified LOD visitor reusing `inclusion`, `exclusion`, and 1:1
     `LEFT JOIN` entity CTEs (`WHERE <dims> IS NOT NULL`, plain `=`,
     excluding self-filters from `query_filters`), plus `SELECT DISTINCT`
     participating-entity rollup for `fixed` aggregating calcs and
     cross-fact common-grain merges.
5. **Phase 4 — Alias Filtering, Partitioned `top_n`, and Windows (Case 5):**
   - Alias resolution & ambiguity refusal (exact names/synonyms only,
     `field_type: "alias"`) in `crates/spec`.
   - Deterministic 3-stage filter placement (`WHERE` + `top_n` → post-agg
     → post-window CTE) with mixed-stage `OR` refusals (`top_n` in `OR`,
     late date filter under `temporalize`).
   - Partitioned `top_n` (`partition_by`, `direction`, `with_ties`,
     deterministic `<field_expr> ASC` tiebreak, NULL-safe join-back,
     surviving `totals`, global `LIMIT` with `nulls_last` on nullable
     measures) inside `visitors/top_n.rs`.
   - Measure-ordered windows, `last_value` frame fix, optional `frame`,
     top-level `order_by` with `nulls`, `totals.rs` updates, and
     `crates/server/src/mcp_spec_schema.json` updates.
6. **Parallel / Independent Correctness PRs (Individually Audited):**
   - `NULLIF(..., 0)` in `visitors/contribution.rs` (22 base goldens).
   - `visitors/security.rs` calc/filter field trigger audit (24 base goldens).
   - Optional MySQL `UNION` + `<=>` key spine for full-outer parity.
