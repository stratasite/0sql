# Time resolution

How a relative date (`1m`, `30d`, `0y`) and a fixed one (`2026-11-15`)
become a range in SQL, how weeks start, and how both interact with the
period comparisons (`yoy`, `mom`, ...). Branch `time-resolution`.

Status: decided; being built.

## 1. What happens today

Measured on 2026-12-02 by running `date_lit` over every built-in dialect.
`created at between 1m and 1m` plans as:

| Dialect | DATE column | TIMESTAMP column |
|---|---|---|
| postgres, snowflake, redshift | `BETWEEN '2026-11-01'::DATE AND '2026-11-30'::DATE` | same |
| bigquery, duckdb, trino, athena | `BETWEEN DATE '2026-11-01' AND DATE '2026-11-30'` | same |
| clickhouse | `BETWEEN toDate('2026-11-01') AND toDate('2026-11-30')` | same |
| mysql, sqlserver, databricks, sqlite | `BETWEEN '2026-11-01' AND '2026-11-30'` | same |
| druid | `BETWEEN '2026-11-01' AND '2026-11-30'` | `... AND TIMESTAMP '2026-11-30 23:59:59'` |

`dynamic_to_date` computes the end as `2026-11-30 23:59:59`, and
`date_lit` then writes any relative value in the date-only format, which
drops the time. Correct on a DATE column. On a timestamp column the
warehouse reads the end as Nov 30 00:00, so almost all of the last day
falls out (on SQLite, through string comparison). Druid's
`extend_ending_date_to_last_hour_of_day` puts 23:59:59 back but still
misses fractional seconds.

Other defects in the same code:

- `d` and `h` are not snapped: `between 1d and 1d` is the instant
  `now - 24h` on both ends.
- `q` steps back `90 * n` days, not `3 * n` months; `8q` on 2026-03-25
  lands in Q2 2024, not Q1.
- Three different week starts: relative `w` hard-codes Sunday, period
  comparisons (`temporal.rs` `beginning_of`) hard-code Monday, and week
  truncation uses the dialect's `week_start_day`.

## 2. Decisions

- "Now" is UTC. Where a different timezone would come from (project,
  datasource, request) is not decided; UTC stays the default.
- Week start is a datasource setting (section 5).
- A DATE column gets the predicate the user wrote. A timestamp column
  gets a half-open range wherever the literal form would drop part of
  the last day.
- A relative value is a whole period for `=`, `!=` and `between`: `1m`
  is last month. For `>`, `>=`, `<` and `<=` it is the day the period
  starts on, as Looker reads `before`/`after 2 months ago`: `> 1m` is
  after Nov 1.
- An optional `/grain` suffix chooses the snap grain separately from the
  offset unit (`1m/d`, `24h/now`). A slash, because `@d` and `@m` already
  mark fields in the expression language.
- A relative value on a field coarser than its grain rounds to the
  field's grain.
- The grain of a filter comes from the filter's value (and the filtered
  field), never from what the query projects.

## 3. The model

A relative value is `<n><unit>[/<grain>]`:

- `n` is how many units back; `0` is the current one.
- `unit` is `h d w m q y`. Months, quarters and years shift by calendar
  months (`q` = 3, `y` = 12).
- `grain` is `h d w m q y` or `now`, and defaults to `unit`. The value is
  the period of that grain containing `now - n units`. `/now` is no
  period: the instant itself, for rolling windows.

A fixed date without a time (`2026-11-15`) is that day as a period. A
fixed timestamp (`2026-11-15 10:00:00`) is an instant.

Each value is a half-open period `[start, end)` (an instant has
`start = end`). Under `>`, `>=`, `<` and `<=` a relative value is first
narrowed to the day it starts on (an hour value to its first instant).
On a DATE column anything finer than a day is its day. Then:

| Predicate | DATE column | Timestamp column |
|---|---|---|
| `= v` | `x = day`, or `x BETWEEN first AND last` | `x >= start AND x < end` |
| `!= v` | `x != day`, or `(x < first OR x > last)` | `(x < start OR x >= end)` |
| `>= v` | `x >= first` | `x >= start` |
| `> v` | `x > last` | `x >= end` |
| `< v` | `x < first` | `x < start` |
| `<= v` | `x <= last` | `x < end` |
| `between a and b` | `x BETWEEN first(a) AND last(b)` | `x >= start(a) AND x < end(b)` |

`first` and `last` are the first and last day of the period. On a
timestamp column an instant keeps its literal operator
(`> 2026-11-15 10:00:00` stays `>`), and as the end of a `between` it is
included (`x <= '2026-11-30 10:00:00'`).

`between` stays inclusive for the caller: `between 2026-11-01 and
2026-11-30` keeps every row on Nov 30, as it always meant. On a
timestamp column only the SQL spelling changes, because an inclusive SQL
`BETWEEN` there includes only the first instant of its end day.

Every bound of a day-or-coarser period is midnight, so it renders as the
dialect's date literal, which is correct against a timestamp column
under `>=` and `<`. Only hour periods and instants render as timestamps.
`extend_ending_date_to_last_hour_of_day` is no longer read for these
filters.

Literal rendering, from an independent review (from knowledge, not yet
run against every warehouse):

- BigQuery refuses `TIMESTAMP >= DATE '…'` ("No matching signature for
  operator >= for argument types: TIMESTAMP, DATE"), and `TIMESTAMP '…'`
  would fail on `DATETIME` columns the same way; the model does not tell
  the two apart. Run on BigQuery 2026-12-02: an untyped string
  (`'2026-11-01'`, `'2026-11-15 09:30:00'`) compares with DATE, DATETIME
  and TIMESTAMP alike. The BigQuery dialect now writes both literals
  untyped.
- Timezone-aware columns (`timestamptz`, Snowflake `TIMESTAMP_TZ`/`LTZ`,
  Trino `with time zone`, Databricks, BigQuery `TIMESTAMP`) read a bare
  literal in the session's zone. Since "now" is UTC, bounds should say
  UTC explicitly where the dialect allows it; to be checked per dialect.
- The column stays bare (`x >= ...`), never `CAST(x AS DATE)`, so
  indexes and partition pruning still apply.
- An end past year 9999 drops the upper bound instead of overflowing.
- SQLite compares ISO text: half-open works; epoch-integer storage does
  not, either way. Before this change SQLite kept no rows of the end day.

Coarse-grain fields: when the filtered field declares only coarser
`grains` (an `order_month` column), each bound rounds to the field's
grain before comparing.

## 4. Expected results

Planned on **Wed 2026-12-02 14:30 UTC**, Postgres, datasource week start
Monday (the default, section 5). Literals are shown bare; Postgres
renders `'2026-11-01'::DATE` and `'... 14:30:00'::TIMESTAMP`. The test
`sql::dates::tests::the_expected_results_table` checks these.

| Phrase | 0sql filter | DATE column | Timestamp column |
|---|---|---|---|
| today | `x = 0d` | `x = '2026-12-02'` | `x >= '2026-12-02' AND x < '2026-12-03'` |
| yesterday | `x = 1d` | `x = '2026-12-01'` | `x >= '2026-12-01' AND x < '2026-12-02'` |
| on a fixed day | `x = 2025-12-11` | `x = '2025-12-11'` | `x >= '2025-12-11' AND x < '2025-12-12'` |
| on or before a day | `x <= 2025-12-11` | `x <= '2025-12-11'` | `x < '2025-12-12'` |
| after a day | `x > 2025-12-11` | `x > '2025-12-11'` | `x >= '2025-12-12'` |
| a fixed range | `x between 2025-12-01 and 2025-12-11` | `x BETWEEN '2025-12-01' AND '2025-12-11'` | `x >= '2025-12-01' AND x < '2025-12-12'` |
| up to a moment | `x <= 2025-12-11 10:00:00` | `x <= '2025-12-11'` | `x <= '2025-12-11 10:00:00'` |
| since 30 days ago | `x >= 30d` | `x >= '2026-11-02'` | `x >= '2026-11-02'` |
| rolling 30 days to now | `x >= 30d/now` | `x >= '2026-11-02'` | `x >= '2026-11-02 14:30:00'` |
| since this hour yesterday | `x >= 24h` | `x >= '2026-12-01'` | `x >= '2026-12-01 14:00:00'` |
| last week | `x = 1w` | `x BETWEEN '2026-11-23' AND '2026-11-29'` | `x >= '2026-11-23' AND x < '2026-11-30'` |
| **last month** | `x = 1m` or `x between 1m and 1m` | `x BETWEEN '2026-11-01' AND '2026-11-30'` | `x >= '2026-11-01' AND x < '2026-12-01'` |
| same day last month | `x = 1m/d` | `x = '2026-11-02'` | `x >= '2026-11-02' AND x < '2026-11-03'` |
| last 3 complete months | `x between 3m and 1m` | `x BETWEEN '2026-09-01' AND '2026-11-30'` | `x >= '2026-09-01' AND x < '2026-12-01'` |
| since last month began | `x >= 1m` | `x >= '2026-11-01'` | `x >= '2026-11-01'` |
| after Nov 1 | `x > 1m` | `x > '2026-11-01'` | `x >= '2026-11-02'` |
| before last month | `x < 1m` | `x < '2026-11-01'` | `x < '2026-11-01'` |
| through Nov 1 | `x <= 1m` | `x <= '2026-11-01'` | `x < '2026-11-02'` |
| not last month | `x != 1m` | `(x < '2026-11-01' OR x > '2026-11-30')` | `(x < '2026-11-01' OR x >= '2026-12-01')` |
| last quarter | `x = 1q` | `x BETWEEN '2026-07-01' AND '2026-09-30'` | `x >= '2026-07-01' AND x < '2026-10-01'` |
| **last year** | `x = 1y` | `x BETWEEN '2025-01-01' AND '2025-12-31'` | `x >= '2025-01-01' AND x < '2026-01-01'` |
| MTD, last year | `x between 1y/m and 1y/d` | `x BETWEEN '2025-12-01' AND '2025-12-02'` | `x >= '2025-12-01' AND x < '2025-12-03'` |
| month-grain field | `order month >= 30d` | `order_month >= '2026-11-01'` | |

Notes:

- "Last 30 days" has two readings (complete days, `between 30d and 1d`,
  or counting today, `between 29d and 0d`).
- `>= 30d` has no upper bound and so keeps future-dated rows.
- `> 1m` and `<= 1m` read the start of last month, as `main` did; "after
  last month" is `>= 0m`, and "last month or earlier" `< 0m`.
- `1m/d` is one word in the expression language, as `28d` is; `/` is not
  structural there.
- The values are fixed at plan time and go into the SQL as literals, so
  a query snapshot keyed by planned SQL rolls over with the period.

## 5. Week start

One setting decides where a week starts, read by every week computation:
relative `w` periods, `/w` snapping, week truncation (`week(order date)`),
and the period comparisons' week snapping.

Where it comes from, most specific first:

1. the query's `db_settings.week_start_day` (already allowed);
2. the datasource entry's `week_start_day` (new);
3. the dialect file's `week_start_day`;
4. `monday`.

Values: `sunday` or `monday`. Others are refused at deploy (the dialects
have templates for these two only).

```yaml
# a datasource entry
name: warehouse
adapter: snowflake
week_start_day: sunday
```

The datasource key joins `DATASOURCE_FIELDS` in `crates/semantic`, so it
is no longer swept into `connection`, and the resolver lays it over the
dialect before the query's own `db_settings`
(`resolver.rs`: `dialects.get(adapter)?.with_overrides(...)`).

Every dialect file sits over `base.yml`, which says `week_start_day:
monday` and `default_week_start_day: monday`, so every warehouse's weeks
already start Monday unless a dialect says otherwise (Druid says
Sunday). When nothing names `week_start_day`, the relative-date code
falls back to the dialect's native `default_week_start_day`, then
Monday, so relative weeks always agree with week truncation.
Databricks had no week-start templates; it has them now.

`extract(day_of_week)` and `extract(week_of_year)` keep the warehouse's
own numbering; the setting does not renumber them.

Behavior change: relative `w` moves from Sunday to the setting (Monday
unless set).

## 6. Other readers of date values

- `crates/planner/src/pruner.rs`: a date range partition holds a date
  filter when the filter's whole span lies inside it, read with the same
  rules (a relative value under a comparison is its first day).
- Greedy date filters (`greedy_apply_date_filters`) write the same SQL
  as the filter itself.
- Still to do: the MCP tool descriptions and the site docs that explain
  `28d`.

## 7. Time transformations

A period comparison (`yoy`, `qoq`, `mom`, `wow`, `dod` and the `_pct`
forms) re-plans the measure with the query's date filters moved back one
unit and joins the two on the projected date. Before this change it
parsed each bound to an instant, shifted it, and, when the comparison
unit was above the projected grain, snapped the start to the beginning
of its grain and the end to 23:59:59 of its end. Now each date filter
carries the shift (`Filtered::shift`) and the SQL visitor resolves the
value's period, moves it, and writes it as section 3 says.

### 7.1 Shift periods, not instants (decided)

Resolve each value to its period first, then shift the period by the
comparison unit:

- A relative period shifts whole: `= 1m` under `yoy` is November 2025,
  `>= 2025-11-01 AND < 2025-12-01`.
- A start shifts by the unit with the day clamped (Mar 31 − 1 month =
  Feb 28).
- An exclusive end shifts as *the last included day*, then adds a day,
  so the clamp cannot drop a day: `< 2026-03-31` (through Mar 30) under
  `mom` becomes `< 2026-03-01` (through Feb 28), where shifting the end
  itself would give `< 2026-02-28` and lose Feb 28.
- A `/now` instant shifts as an instant.

### 7.2 Snapping to the projected grain (decided: dropped)

The prior side is the query's own filter moved back one period, and
nothing snaps to the projected grain. A whole period comes from the
value itself (`0m` is a whole month and shifts as one); a range the
query cuts short (`between 0m and 0d`, or `>= 2026-01-15`) stays cut
short at any grain, so the comparison is like for like.

### 7.3 Periods that contain today (decided: whole period)

`revenue, yoy(revenue), created at = 0m` today compares December 2026
(two days in) with all of December 2025, and that is intended: the
prior side's whole period shows the shortfall still to make up. A
caller who wants to-date on both sides writes it:
`created at between 0m and 0d` is Dec 1–2 2026, and under `yoy`
Dec 1–2 2025.

### 7.4 Year-over-year at week or day grain (decided: retail, 364 days)

When the projected grain is week or day, `yoy` shifts by 364 days
(52 weeks), so each week or day compares with the same weekday a year
earlier, as retail calendars do. At month grain and above, or with no
date projected, `yoy` shifts by 12 calendar months. `wow` is 7 days and
`dod` 1 day as now.

Extended 2026-12-14 (`docs/previous-period.md` section 1): hour grain
counts as fine too, a bare date takes its field's declared grain, and
at a fine grain `qoq` moves 91 days and `mom` 28. The grain is always
that of the first projected date the measure is grouped by: one whose
`lod` leaves the date out moves as with no date projected
(`docs/previous-period.md`, "The comparison date").

### 7.5 Equals under a comparison (decided)

Today "an exact date is that date a period earlier, never snapped". With
section 3, `=` is a period, so it shifts as one (7.1). `= 2026-11-15`
under `mom` is Oct 15; `= 1m` under `yoy` is November a year earlier.

## 8. Goldens

Golden files are never edited. On DATE columns the SQL keeps the user's
predicate, so most goldens are unchanged. Two differ, each from a
decision above, and go on KNOWN_DIFFERENCES once reviewed:

- `TemporalizerTest#test_projection_and_date_filter` (and `@dev`): `yoy`
  at week grain shifts 364 days (7.4), so the prior range is
  `BETWEEN '2001-01-04' AND '2001-06-04'` and the projection is pushed
  forward `'364 day'`; Rails snapped to `2001-01-01` and added a year.
- `TemporalizerTest#test_yoy_calc_local_ref` (and `@dev`): no snapping
  (7.2), so the prior range is `BETWEEN '2001-01-01' AND '2001-02-15'`;
  Rails snapped the end to `2001-02-28`.

## 9. Work

Done: the period resolver (`crates/planner/src/sql/dates.rs`) with
`/grain`, calendar quarters and a test clock; the predicate table for
both column types; the datasource `week_start_day`; comparisons per
section 7; partition pruning and greedy filters; tests for the section 4
table, week start, shifts and coarse fields.

Left: UTC on timezone-aware columns (section 3); site text.
