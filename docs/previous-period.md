# Previous period and retail grain

Status: built on branch `previous-period` (2026-12-14), unreleased.
Requested by Strata's chart session; builds on
`docs/time-resolution.md` section 7. Tests:
`crates/cli/tests/previous_period.rs` (DuckDB, every case executed) and
`previous_period_moves_each_filter_by_its_own_length` in
`crates/planner/src/sql/dates.rs`.

## Why

Strata's number chart compares a figure with "the previous period": the
same length, ending the day before the current range starts. No transform
does that, so Strata runs a second query with its own moved dates. That
costs a round trip and the SQL view can't show it. Separately, `mom` and
`qoq` at day or week grain give wrong comparisons (zsql 0.7.11,
grocery-store, today = 2026-12-14):

- `mom` at week grain, Nov 2–29: the earlier filter is Oct 2–29. Each
  week start moves +1 month and is truncated again, so the week of
  Nov 23 is compared with Oct 26–29 only. Oct 2–4 fall in a week that
  is not shown and are dropped.
- `mom` at day grain: weekdays don't line up (Mar 27, a Friday, meets
  Apr 27, a Monday), and Mar 30 and Mar 31 both map to Apr 30. The
  GROUP BY is on the moved expression, so the two are summed.

## The comparison date

Every period comparison (`yoy`, `qoq`, `mom`, `wow`, `dod`,
`previous_period`) reads the **first projected date** of the query as
the comparison date. Its grain decides how far fixed-unit transforms
move, and it is the date that is pushed forward so the two periods join.
Other projected dates are not consulted. This is the rule today and it
stays; it goes into the spec docs and the site so callers know which
date to put first.

The rule is per measure (fixed 2026-12-16): the comparison date is the
first projected date **the measure is grouped by**. A measure with
`lod: {"exclude": [date]}`, `lod: {"fixed": []}` or `fixed` at
dimensions without the date is one figure for the whole filtered
period: it has no buckets to line up, so it moves exactly as in a query
with no date projected (calendar moves, `yoy` 12 months, none of the
`comparison_moved_by_*` fallbacks), whatever the trend beside it. When
the lod keeps another projected date, the first of those is its
comparison date. Likewise only the date filters that reach the
measure's own nodes count toward having an earlier period: another
measure's own `filters` do not.

Before the fix (0.7.12) an excluded measure took the trend's grain: last
month by day compared Nov 1–30 with Oct 4 – Nov 2, and yoy moved 364
days. With no date filter it came out equal to the current value with
no warning, as did a comparison beside another measure's own date
filter.

## 1. `retail_grain`: the grain rule, shared by `yoy`, `qoq`, `mom`

`retail_year` (`crates/planner/src/visitors/temporal.rs`) becomes
`retail_grain`. It is true when the first projected date is at a fine
grain:

| First projected date | Fine grain? |
|---|---|
| None | no |
| With an `extract` | no |
| Truncated to `hour`, `day` or `week` | yes (hour is new) |
| Truncated to `month`, `quarter`, `year` | no |
| Bare | the field's finest declared `grains`; day when none (new: a bare `order_month` is month grain, not day) |

At a fine grain the fixed units move whole weeks:

| Transform | Fine grain | Otherwise |
|---|---|---|
| `yoy` | 364 days (as today) | 12 months |
| `qoq` | **91 days** (new) | 3 months |
| `mom` | **28 days** (new) | 1 month |
| `wow` | 7 days | 7 days |
| `dod` | 1 day | 1 day |

`transform_date_projections` pushes the projection forward by whatever
`Shift::Days(n)` the filters moved back, not only 364. Because every move
is a whole number of weeks, truncating again at week grain no longer
cuts weeks short.

Consequences, accepted:

- `mom` at day grain means "four weeks earlier", not "the same date last
  month". `= 1m` under `mom` by day compares Nov 1–30 with Oct 4 – Nov 2,
  overlapping the current period, as `yoy` at day grain already does.
- Month, quarter and year grain, and queries with no date projected,
  keep calendar moves. Quarter grain must: a 91-day move puts every
  quarter 1–2 days off and the bucket keys stop joining.
- `yoy` changes only in the two new cases (hour grain; a bare field
  declared at month grain or coarser).

No golden uses `mom` or `qoq` below month grain; `bin/ci` confirms.

## 2. New transform `previous_period`

`transform: "previous_period"`, with `percent_change`. Label `LP` /
`%LP` (the existing first-letter rule). Shorthand `prev(x)` and
`prev_pct(x)`.

### How far each filter moves

Each `between` or `=` date filter is resolved to its range
`[start, end)` (after rounding to a coarse field's grain) and moves back
by its own amount:

1. **Whole calendar months** (start on the 1st, end at a month's end):
   back that many calendar months.
2. **To date** (the start is a relative value at week grain or coarser,
   the end is not on that grain's boundary): back by the fewest whole
   units of the start's grain that cover the range.
3. **Otherwise:** back by the exact length. `Shift::Days` becomes an
   exact duration so hour and `/now` ranges work.

| Filter (today 2026-12-14) | Earlier range |
|---|---|
| `between 28d and 1d` (Nov 16 – Dec 13) | Oct 19 – Nov 15 |
| `between 2026-03-03 and 2026-04-17` | Jan 16 – Mar 2 |
| `0q` | Jul 1 – Sep 30 |
| `= 1m` | October |
| `between 12m and 1m` | Dec 2024 – Nov 2025 |
| `between 0q and 0d` (QTD) | Jul 1 – Sep 14 |
| `between 0m and 0d` (MTD) | Nov 1 – 14 |
| `between 2m and 0d` | 3 months back: Jul 1 – Sep 14 |
| `= 2026-11-15` | Nov 14 |

Month ends and leap days: whole-month ranges always end at a month's end,
so they need no clamp (Mar 2024 → Feb 1–29 2024). A length move counts
Feb 29 as an ordinary day. A to-date move uses the existing clamp: MTD on
Mar 30 compares with Feb 1–28.

### Predicates

- Accepted: `between`, `=`.
- Left alone: `is null`, `is not null`, comparisons with another field
  (`value_field`).
- Not moved, with a warning (section 4) that points to `between`: a
  lone `>`, `>=`, `<`, `<=` (no length); `!=`, `in`, `not in`. When no
  date filter could be moved, the comparison column is NULL rather than
  a copy of the current value.
- Two range filters on the same field that would move by different
  amounts: both move by the longer one, with a warning.

Each date field moves by its own length, including a measure's own
`filters` and `override_filters`.

### With a date projected

The first projected date is pushed forward by the move of the filter on
that same field. The move must line up with its buckets: any days at
day or hour grain, multiples of 7 days at week, whole months at month,
multiples of 3 months at quarter, of 12 at year. `28d..1d` by day works
day for day; `0q` by month or quarter works.

A range of one unit, whole or to date (`0q`, `= 1m`, `0y`, QTD, MTD,
YTD, WTD), moves exactly as that unit's transform does, at every grain:
QTD is `qoq`, MTD is `mom`, YTD is `yoy`. At day or week grain that is
the retail move (91, 28, 364 days), with the same overlap `mom` has
there.

A longer calendar-month move (`between 12m and 1m`, `between 2m and 0d`)
does not line up with day, hour or week buckets, so there it falls back
to a move in days: the range's length, rounded up to whole weeks at week
grain. A warning says so.

The other way round, a move in days (`between 28d and 1d`) does not line
up with month, quarter or year buckets: it falls back to the fewest whole
buckets that cover the range (one month for 28 days), with a warning.

With no filter on the projected date, `previous_period` falls back to one
bucket of the projected grain (by month it is `mom`), as fixed units
behave today with no filter.

### No date projected

The main use: a number with its date filters moved back.

With no date filter and no date projected, there is nothing to move, for
any period transform. Today the comparison silently equals the current
value. Instead the comparison column is NULL, with a warning. The NULL takes
the measure's place in the statement as it is, with no extra pass. Rails
showed the current value here; the two goldens that pin it
(`TemporalizerTest#test_should_skip_yoy_calc_since_no_date_proj_or_filter`,
`SegmentTest#test_a_snapshot_segment_shared_by_two_nodes_renders_its_date_join`,
with their `@dev` twins) are on `KNOWN_DIFFERENCES`, approved
2026-12-14.

## 3. `temporalize` with lod and measure filters

Works today: a measure's own `filters` and `override_filters` (each date
filter moves on its own), and `lod: include`.

Planned:

- Lift the refusal at `crates/spec/src/spec.rs` (temporalize/contribute
  over `lod: exclude` / `lod: fixed`) for `exclude` and coarse `fixed`.
  Lod runs before temporal (`crates/planner/src/lib.rs`), so temporal
  clones the coarse node with its filters moved back; with the date
  excluded there is nothing to push forward, and the move is the one
  for no date projected ("The comparison date"). With no date filter
  either, the column is NULL with `comparison_without_dates`.
  Fixed-entity stays refused (it is unbuilt, not a question of intent).
  This gives Strata the trend, the whole-period headline and its
  previous period from one spec.
- Fix: `lod: {"exclude": ["date"]}` with a bare field is ignored when the
  date is projected with a truncate, so the "headline" still groups by
  day. A bare field excludes that field at any grain, and an excluded
  dimension that matches no projection is ignored with a warning.
- Note for callers: `query_filters: "ignore_excluded"` on such a headline
  would drop the date filter too.

## 4. Warnings in responses (a standard)

A plan can come back with warnings: it planned, but something in the spec
was not applied as written. This is the general rule from now on:

- **Refuse** (an error, no SQL) when no sensible statement can be formed:
  an unknown field, a malformed spec, something the planner cannot build.
- **Warn** (SQL plus a warning) when a sensible statement exists but
  differs from the literal request: a part was ignored, a fallback was
  used, or a value is NULL because it could not be computed.

Shape, alongside `corrections` in every plan answer (server `sql`/query
endpoints, MCP tools, `zsql sql --json`) and in a run's answer:

```json
"warnings": [
  {
    "code": "comparison_filter_not_moved",
    "message": "previous_period cannot move the filter `date >= 28d`: it has no length. It applies to both periods; use between.",
    "projection": "before",
    "field": "date"
  }
]
```

- `code`: stable snake_case, for programs (Strata keys its UI on it).
- `message`: one sentence for people: what was done instead, and how to
  get what was meant.
- `projection` / `field`: the alias and the field uid it concerns, when
  there is one.
- Always present, `[]` when empty. The CLI prints each warning to stderr
  as `warning: <message>`. A warning never changes the exit code.

In the planner, warnings collect on the plan as `Plan::warnings`, pushed
from any phase. They are part of the plan's cache identity like the SQL.

Warnings this plan adds:

| Code | When |
|---|---|
| `comparison_filter_not_moved` | `previous_period` meets a predicate without a length beside something it can move (another filter, or a date the measure is grouped by); the filter applies to both periods |
| `comparison_filters_merged` | two ranges on one field move by the longer |
| `comparison_moved_by_days` | a calendar move falls back to days to line up buckets |
| `comparison_moved_by_months` | a move in days falls back to whole months (or quarters, years) to line up month, quarter or year buckets |
| `comparison_without_dates` | the measure has no date filter (for `previous_period`, none with a length) and is grouped by no date: the column is NULL. A NULL column always carries this code, also when a lone `>=` was the only date filter |
| `lod_dimension_not_projected` | an excluded or fixed lod dimension matches no projection |

Existing refusals stay as they are. Converting any of them to warnings is
case by case, later.

A run (`POST .../run`, the MCP `run` tool) answers with its plan's
warnings too, worked out when it is planned. They are not kept with the
job: jobs are shared by SQL, and two specs that plan the same statement
may warn differently, so `GET /results/{id}` has none
(docs/operating.md).

## Decisions (2026-12-14)

1. `yoy` on a number with no date projected stays 12 calendar months
   (time-resolution 7.4): `between 28d and 1d` compares with the same
   dates a year earlier. 364 days applies only when the first projected
   date is at day or week grain. Strata switches from 364 days to match.
2. A range of one unit, whole or to date, moves as that unit's
   transform: QTD under `previous_period` is `qoq`.
3. Fixed-date ranges use rules 1 and 3 only: `between 2026-10-01 and
   2026-12-14` moves by its length, not as QTD.
4. Warnings instead of refusals where a sensible statement exists
   (section 4), as a standard.
5. Sections 1–4 ship as one PR.

## Work

1. `retail_grain`, `shift_of` for `qoq`/`mom`, `transform_date_projections`
   for any day move; tests at day, week, hour and bare-month grain.
2. `Shift` exact duration; `previous_period` in `TRANSFORMS`, shorthand,
   label; per-filter move in `transform_date_filters`; bucket alignment
   and day fallback; tests for every row of the tables above.
3. Docs: the first-date rule and `previous_period` in the spec docs and
   on the site; time-resolution section 7.
4. Section 3 (lod exclude/fixed, bare-date exclude) and section 4
   (`Plan::warnings`, server, MCP, CLI), in the same PR.
5. `./bin/ci`.
