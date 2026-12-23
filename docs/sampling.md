# Sampling: the values a dimension holds

Status: **built** on branch `sampling` (2026-12-03, from `main` at
22d4690), all six phases; not merged, not released. The decisions below
are the owner's, taken 2026-12-03 over four rounds; what the plan left
open and was chosen while building is under "Decided while building" at
the end.

A sample is the list of values a dimension holds, most frequent first,
with a count beside each. A dropdown shows it, a filter box searches it,
and an agent reads it to turn "shoes" into `Item Category = 'Shoes'`.

The server collects samples itself, on request or the first time one is
read, keeps each as a result in the result cache under the same key as any
other result, refreshes and pre-samples in the background when it has
nothing better to do, and serves them from memory.

There is one way a sample comes to exist: the server runs a statement.
Nothing is sampled on a developer's machine, no samples file is written,
and a deploy carries none. The application in front decides when and how
to sample, through the endpoint.

## Decisions

| Topic | Decision |
|---|---|
| Where sampling happens | On the server only. The CLI is a thin client of the endpoint. |
| Who decides what may be sampled | The modeller, with `enable_sampling`. It gates the endpoint, the read, autosample and all idle work. A dimension without it is refused, with the reason. |
| What a sample is | A stored result of one statement, in the result cache, in the cache's own format. Not a new store. |
| Identity | The existing result cache key: `(org, project, statement)`. No key of its own, no digest of the connection. |
| Sharing | Every field in any branch of one project whose statement text is the same reads the same sample. Not across projects. A `/run` result with the same statement may answer a sample, and a sample a `/run`. |
| Sample size | Part of the statement, so part of the identity. A request's `sample_size` is not remembered; it names a different statement. |
| Timestamp | `sampled_at` is when the rows were read from the warehouse. A request answered by an existing result gets that result's timestamp, and expiry is measured from it. |
| Job kind | `sample`, a third statement kind. It is a label for the jobs API and the scheduler; the queue, cache lookup, attach, deadline, cap and cancel are the statement engine's. |
| Dedupe | By statement: a second request for a statement in flight attaches to it. |
| What the planned statement returns | One row per value: the value and its row count, most frequent first. Always grouped, always counted. |
| `sample_sql` | A statement the modeller wrote, run in place of the planned one under the sample's row limit: the field's `sample_size` (or the request's), never more than the server's `ZSQL_SAMPLE_SIZE_MAX` (20,000 unless set), written into the statement in its dialect in place of any limit of its own. No count is added. Value in the first column, optional count in the second. The server runs it; `ZSQL_SAMPLE_SQL` defaults on. |
| Expiry | A duration from `sampled_at`. Declared on the field, else the datasource, else `weekly`. A request may judge by its own. No table or project level. |
| Expired samples | Served, marked stale, and refreshed by idle work. A caller can force a refresh. |
| Idle work | One system for refreshing stale samples and, when `ZSQL_IDLE_PRESAMPLING` is on (the default), sampling enabled dimensions that have none. It takes only idle capacity. It has its own section, meant to be tuned. |
| Autosample | On by default: a read that finds no sample starts one, waits up to 10 s, then answers 202 with the job. |
| Source tables | Recorded with every sample and returned with it. Invalidation by table marks samples stale. |
| Reads | Always a page. Served from memory: `limit`, `offset`, search, prefix search, `ETag`. |
| Memory | An LRU of loaded samples, capped at 10% of available memory by default. An evicted sample is read back from its result file on the next read. |
| Unread samples | Dropped after 30 days without a read, and never refreshed while unread. |
| Security | Deferred. Samples are context-free; hidden and policy-named dimensions are not excluded. See "Deferred". |
| Planner | Does not read samples. |

## What a sample is

### The planned statement and what it returns

Each dimension resolves to one statement. One function in `zsql-core`
(new `crates/core/src/sample.rs`) builds it, and nothing else does. When
the field has no `sample_sql`, the planner is asked, as for any query, for

```
"<dimension>", calc(count(*), integer) as n desc, limit <sample_size + 2>, hints (<lookup tables>)
```

under an empty security context. The planner picks the table and the
datasource.

**The count is always there.** It is what makes the statement a
`GROUP BY` on the dimension, so the warehouse returns each value once, and
it is what "most frequent first" is ordered by. A planned sample is never
a bare `SELECT DISTINCT`.

What comes back, one row per value:

| Column | What |
|---|---|
| value | the dimension's value, in the JSON type a result gives it: text, a number, a date as text |
| `n` | `COUNT(*)`: rows that hold the value **in the table the planner chose**. On a dimension table that is dimension rows, so a near-unique column gives `n = 1` throughout. It is not weighted by a fact table (see "Deferred"). |

ordered by `n` descending (ties are the warehouse's to break), at most
`sample_size + 2` rows: the values, one row more that says the list was
cut, and one for the null group, which is a row of the result and not a
value. The planner lays the dimension first and the
calculation last, so the columns are read by position, never by name
(`crates/cli/src/commands/sample.rs:361-365` relies on the same).

What is worked out from those rows when the sample is loaded:

| Statistic | How |
|---|---|
| `complete` | fewer than `sample_size + 2` rows came back, and no more than `sample_size` of them hold a value. Otherwise the list was cut: the first `sample_size` values are kept and `complete` is false. The null group is never counted as a value, so it takes no value's place and does not make a whole list look cut. |
| `distinct` | the number of values, when `complete`; unknown (null) when cut. |
| `nulls` | the `n` of the null group, when it was among the rows. A null is not a value: it is left out of the list and reported here. `0` when the sample is complete and had none; null when cut and not seen. |
| `rows` | the sum of `n` over the values kept: the rows the list accounts for. With `complete`, a client can show each value's share as `n / rows`. |

**Stored**: the rows exactly as the warehouse returned them, as any
result is (`[value, n]` per line; "On disk" below). The statistics are
derived at load and kept with the loaded sample; they are not a second
file.

**Served**: each value as `[value, n]` in the order stored, and
`complete`, `distinct`, `nulls` and `rows` on every page.

### `sample_sql`

For most dimensions there is nothing to write: the planner generates the
statement above, and the same dimension gives the same statement every
time.

`sample_sql` is for when that statement is not the one wanted. It is a
whole SQL statement the modeller writes in the model file, on the field:

```yaml
- name: Customer City
  enable_sampling: true
  sample_sql: |
    select city, count(*) from analytics.customers
    where is_test = false and city is not null
    group by 1 order by 2 desc limit 500
```

People write one to leave out test rows, to trim or normalize values, to
read a small lookup table instead of a large fact table, or to order by
something other than frequency.

When a field has one, the planner is not asked, and the server sends that
text to the warehouse with **one change: its row limit**. No count is
added and no order is appended. What it returns is taken as documented:

- the **first column** is the value;
- the **second column**, if there is one and it is a number, is the
  count. With one column, or a second that is not a number, the sample
  has no counts: values are served as `[value, null]`, and `rows` and
  `nulls` are null;
- further columns are ignored;
- the **order is the statement's**. The server does not re-sort;
- a null in the first column is dropped, as for a planned sample;
- it is cut at the sample's size by the rule a planned sample is:
  `complete` is false when it has more values than that, and otherwise
  true, with `distinct` the number of values, on the modeller's word that
  the statement returns each value once.

**The row limit.** A `sample_sql` always runs under a limit, and the limit
is the sample's: the field's `sample_size`, or a request's in its place,
which is never more than the server's `ZSQL_SAMPLE_SIZE_MAX` (20,000,
`DEFAULT_SAMPLE_SIZE_MAX`, unless set). The statement is
limited to `sample_size + 2` rows, as a planned one is, so `complete`
means the same for both. A limit the modeller wrote is **replaced**,
whether it was larger or smaller: `limit 500` on a field whose
`sample_size` is 1000 becomes `limit 1002`. To keep fewer values, set
`sample_size`.

The limit is written in the datasource's dialect by
`Dialect::limit_statement` (`crates/dialect/src/limit.rs`). The repo has
no SQL parser and none was added: re-rendering a modeller's statement
from a syntax tree would change more of it than its limit. The statement
is read as tokens instead (strings, quoted names, comments and brackets
told apart from words), and only the words outside every bracket are
looked at, so a subquery's or a common table expression's limit is never
taken for the statement's.

| The statement has | What is done |
|---|---|
| `LIMIT n`, with or without `OFFSET m`; MySQL's `LIMIT m, n` | the count is replaced |
| `FETCH FIRST n ROWS ONLY`, `OFFSET m ROWS FETCH NEXT n ROWS ONLY` | the count is replaced |
| `TOP n` or `TOP (n)` (SQL Server; Redshift and Snowflake take it too) | replaced by the limit |
| no limit | the dialect's clause is added: `LIMIT n` at the end, or `TOP (n)` in the `SELECT` on SQL Server (after `DISTINCT`; `FETCH NEXT n ROWS ONLY` when it ends in an `OFFSET`) |
| anything it is not sure of | wrapped, below |
| not a query (`SHOW`, `DESCRIBE`, `PRAGMA`) | left as it is |

When the statement cannot be read surely enough to change, it is not
guessed at. It is **wrapped as a derived table** and the limit goes on the
query around it: `SELECT * FROM (<statement>) AS zsql_sample LIMIT n`,
with its common table expressions left in front. That is what happens to
a limit that is not a plain number (`LIMIT ALL`, a parameter, an
expression), `TOP ... PERCENT` or `WITH TIES`, `FETCH FIRST ... WITH
TIES`, set operations (`UNION` and the rest) with no limit after them, a
statement that begins with a bracket, one with a clause that must stay
last (`FOR UPDATE`, ClickHouse's `SETTINGS` and `FORMAT`), two kinds of
limit at once, and text whose strings cannot be told apart for certain
(a backslash before a quote, a dollar-quoted string, a quote left open).
Two things differ for a wrapped statement, and a modeller who minds
writes the statement so it is not wrapped: a limit of its own still holds
inside, so the smaller of the two wins; and a warehouse that does not
keep a derived table's order (Trino, BigQuery, Snowflake) may return the
rows in another, and SQL Server refuses an `ORDER BY` there outright.

A statement left as it is has no limit in its text, so its job is cut
instead: a `sample` job stops reading at its `row_limit`
(`sample_size + 2`) whatever its statement returns, and keeps no row past
it. A load reads no more than those rows of a result either, and leaves
the gzip members past them packed.

"Running `sample_sql` on the server" means the server sends the warehouse a
whole statement that came from a deployed model file, not one the planner
built. The decision is to run it:

- The server already sends model-authored SQL on every query: a field's
  `sql` expression is spliced into the planned statement. And
  `POST .../sql-exec` runs any statement, writable
  (`crates/server/src/exec.rs:254-258`). Whoever can deploy can already
  have the server send their SQL.
- It is read-checked: a statement that is not a read is refused before it
  is sent (`Access::ReadOnly`, `crates/datasource/src/source.rs:155-166`).
- It runs as a `sample` job: one in flight per statement, under the
  deadline, the cap and the idle rules.
- Its text comes only from the deployed model, never from a request.

`ZSQL_SAMPLE_SQL` defaults **on**. Off, a field with `sample_sql` is not
sampled and its reads answer `NotSampled` saying why; for an operator
running models someone else wrote.

Field keys: `enable_sampling` (false), `sample_size` (1000, 1 or more; a
server samples a field above its `ZSQL_SAMPLE_SIZE_MAX` at that most, with a
`sample_size_capped` warning on the sample's answers and on the deploy)
and `sample_sql`, as they are
(`crates/semantic/src/snapshot.rs:19-28`, `:303-316`), and a new
`sample_expiry`.

### Identity: the result cache key

A sample is found by the key every result is found by, unchanged:

```
run_cache_key(org, project, statement)        crates/exec/src/record.rs:152-157
```

"Not the user, the credential, the datasource or the branch", as that
function's comment says. Samples add nothing to it and get no key of their
own.

What that means for samples:

- **Statement** is the exact text sent to the warehouse, limit included.
  The same dimension at two sizes is two samples. This is what makes a
  request's `sample_size` stateless: it resolves to a different statement,
  finds or makes that statement's result, and changes nothing about what
  the field's own size resolves to. Nothing remembers an override.
- **Sharing scope: one project, all its branches.** Two branches that plan
  the same text for a dimension share one sample, and so do two fields of
  one model that happen to plan the same text. Two projects never share,
  even with identical models: the project is in the key.
- **A changed dimension is a new sample.** A different expression, alias,
  table choice or size plans different text, which is a different key,
  which has no sample yet. No rule is needed for "the model changed".
- **Results and samples answer each other.** A `/run` whose planned
  statement is byte for byte a sample's is answered by the sample, if it is
  young enough for that run's `cache_ttl`; a sample request is answered by
  a `/run` result under the same key. They are the same rows.
- **The credential is not in the key.** A sample made with one credential
  is served to requests that would have used another pointing at the same
  place, which is accepted. It also means, as for every cached result,
  that a request sending a `connection` that points somewhere else is
  answered from the same key. Samples inherit that property of the cache
  and do not change it.
- A `sample_sql` is keyed by its own text with the sample's limit in it,
  so the same field at two sizes is two samples, as for a planned one.

The key is shown as the sample's `id`: `s-` and its first 20 hex digits.

### Resolving a field to its sample

`field -> statement -> key -> result`.

The first step costs a plan (about 70 µs, `docs/admission.md`) and the
second a digest. Both are memoized on the loaded model, per field and
size; the memo dies with the model at the next deploy. After the first
read of a dimension the hot path does no planning.

## Samples in the result cache

A sample is a row in `jobs` and `results` and a directory of the result
store, like any statement's (`docs/run-lifecycle.md`,
`docs/cache-format.md`):

- `Kind::Sample` joins `Kind::{Semantic, Sql}`
  (`crates/exec/src/record.rs:15-21`) and `STATEMENTS`
  (`crates/exec/src/jobs.rs:122`). The workers that claim statements claim
  it (`crates/exec/src/runs.rs:673`).
- It goes through `Runs::submit` with the result key as its cache key. The
  lookup that is `Semantic`-only today (`runs.rs:401`) takes both kinds,
  each finding the other's results. So, in one transaction, as for any
  query:
  - a stored result young enough for this request **answers it** (`hit`):
    nothing runs, and the answer carries the stored result's `finished_at`
    as `sampled_at`;
  - else a job for the same key that is queued or running is **joined**
    (`attached`), fresh request or not (`runs.rs:413-417`);
  - else a job is **started**.
- That is all the dedupe there is. A thousand reads of one unsampled
  dimension, from any mix of branches, make one job.
- It is opened read-only, with the deployed credential or the request's,
  sealed in `job_secrets` while the job lives.
- Deadline: the datasource's `query_timeout`, queue time included. Cap:
  its `max_concurrent_queries`. Cancel, restart (rerun once, as a query
  is) and retention: unchanged.

Why a kind of its own when the engine and the key are the same:
`GET /jobs?type=sample` is the monitoring the application needs; the
scheduler must tell sampling from people's queries; and it is opened
read-only where a `semantic` job is unchecked (`exec.rs:246-249`).

Three things differ from a query's result:

- **A result used as a sample is kept as one.** A query's result leaves
  the store at its `cache_ttl` (a day by default). A sample must outlive
  that, since its expiry is weekly by default and an expired one is still
  served. So a result is marked `sample` when a sample job makes it or a
  sample read first uses it; a marked result does not expire in the store,
  and a newer result under the same key, whoever made it, takes the mark
  over when it replaces the old one (`Jobs::supersede`, `jobs.rs:990`).
  Whether a sample is expired is a judgment each reader makes from
  `sampled_at` (below): two fields sharing one sample may declare
  different expiries.
- **A dirty one is still found.** The cache lookup skips dirty results
  (`jobs.rs:653`), and a `/run` goes on skipping them. A sample marked
  dirty by an invalidation is stale, not gone, so the sample read takes
  the newest succeeded result for the key, dirty or not, and reports
  which.
- **It leaves when nobody reads it.** A sample not read for
  `ZSQL_SAMPLE_KEEP` (30 days) loses its mark and its rows on the sweep,
  and is never refreshed while unread. Without an object store, a result
  that still answers is never evicted for disk (`runs.rs:841-846`), so
  this is what bounds them.

Migration 5 of `jobs.db` adds `results.sample` (the mark) and
`results.origin` (`request`, `read`, `refresh` or `presample` on a sample
job), and a table

```
samples (cache_key PRIMARY KEY, org_uid, project_uid, last_read_at, reads, dropped_at)
```

written from memory about once a minute. The keep rule and the idle
ordering read it, and its row outlives the dropped rows so that a key
that once had a sample is not pre-sampled again. The source tables are
already in `results.tables`, and the datasource in `jobs.datasource_uid`.

### On disk

Nothing new. A sample's rows are `rows.jsonl.gz` under
`<data-dir>/.cache/results/<job id>/`: one line per row as the warehouse
returned it, `["Books", 1234]`, in gzip members of 1000 rows, with
`rows.json` beside it giving each member's offset, length and row count
(`docs/cache-format.md`, decisions 1 and 2). A default sample is two
members; the largest is twenty-one.

## Reading

`GET /values/{dim}` is the hot path: a dropdown opening, then a request
per keystroke.

### In memory

A loaded sample is built once from its file:

- **The rows as text**, one buffer of `[value, n]` lines plus an offset per
  row. For a planned sample these are the stored lines with the null group
  and the rows past the cut taken out; for a `sample_sql` each line is rewritten to
  that two-element shape. A page is a slice of the buffer joined with
  commas: no value is parsed or serialized to answer (decision 3 of
  `docs/cache-format.md`, applied in memory).
- **Each value folded** (lowercased), in one buffer with offsets, for
  search. Folded once, never per request.
- **A permutation sorted by folded value**: a prefix is two binary
  searches and a slice.
- **The statistics**: `complete`, `distinct`, `nulls`, `rows`.
- **The first page**, at the default limit with no search, already
  enveloped, plain and gzipped, with its `ETag`.

About `2 × the text + 12 bytes` a value: 60 KB for a thousand
twenty-character values, a little over 1 MB for twenty thousand.

A substring search is a `memmem` pass over the folded buffer. At 20,000
values that is well under a millisecond, and no index is worth its memory.

### The LRU

- A map `key -> Arc<Loaded>` behind an `RwLock` held only long enough to
  clone the `Arc`. Each entry has an atomic last-read tick, so a read
  takes no write lock.
- **Cap**: `ZSQL_SAMPLE_MEMORY`, a share (`10%`, the default) or a size
  (`2g`). The share is of the memory available when the server starts:
  `MemAvailable`, or the cgroup's limit when that is lower; total physical
  memory where neither exists.
- **Eviction**: when a load would pass the cap, the entries read longest
  ago go until it fits. An entry not read for `ZSQL_SAMPLE_IDLE` (1 h)
  goes on the sweep whatever the cap, so a quiet server gives the memory
  back.
- **In use is safe**: eviction drops the map's reference. A response
  still sending holds its own `Arc`, and the bytes are freed when it
  ends.
- **A refresh** builds the new entry beside the old and swaps it in. A
  reader sees the whole old list or the whole new one.
- A sample larger than the whole cap is served from its file, a page at a
  time, and not held.

Beside it, a small map of **heads**, `key -> (job id, sampled_at, row
count, tables, datasource, dirty)`, about 200 bytes each, filled on first
touch by one indexed read of `results` and updated when a job for the key
ends. With the memo on the model, the hot path is: memo, head, entry,
bytes. No SQLite, no file, no plan.

### A cold read

A sample that was evicted, or never loaded since the server started,
comes back from disk on the next read: read `rows.json`, inflate the
members, find the line breaks, work out the statistics, fold, sort the
permutation, build the first page. The request that finds it missing does
the load, and concurrent requests for the same key wait on that one load
rather than repeating it.

Budgets, server-side, on the machine `docs/admission.md` measured on, held
by a bench beside `crates/exec/examples/cache_bench.rs`:

| Read | Budget | Measured |
|---|---|---|
| first page, loaded | 50 µs | 0.1 µs |
| any other page, loaded | 100 µs | 0.4 µs |
| prefix search over 20,000 values | 100 µs | 4.2 µs |
| substring search over 20,000 values | 1 ms | 0.39 ms |
| cold load, 1,000 values | 2 ms | 0.32 ms |
| cold load, 20,000 values | 15 ms | 6.4 ms |
| `GET .../samples` for a branch of 2,000 dimensions | 2 ms | 0.88 ms |

Measured 2026-12-03 on the build machine, release build, medians:
`cargo run --release -p zsql-exec --example sample_bench` for the first
six, which exits non-zero when one is over; the list by the server test
`the_samples_of_a_wide_branch_are_listed_from_memory`, through the
router. The page and search numbers are the work on the rows alone; a
whole `GET .../values/{dim}` for a first page, through the router with
the dimension resolved and the envelope written, took 6.7 µs in the same
test. The list's first call on a branch plans every statement (0.33 s
for the 2,000), once for the life of the deployed model.

The cold numbers are estimates from the cache format's own measurements
(a 1000-row member unpacks in about 0.4 ms) plus the sort, and are the
first thing the bench checks.

## Expiry

### Declaring it

`sample_expiry`, most specific first:

1. `expiry` on a request: this request judges by it. Nothing is stored.
2. the field's `sample_expiry`;
3. the datasource entry's `sample_expiry`, beside `cache_ttl`;
4. `weekly`.

It is read from the live model when a sample is read, never frozen into
the sample. A sample has a `sampled_at`; whether it is expired depends on
who is asking.

| Written | Means |
|---|---|
| `hourly` `daily` `weekly` `monthly` `quarterly` `yearly` | `1h` `1d` `1w` `1mo` `1q` `1y` |
| `<n>h` `<n>d` `<n>w` `<n>mo` `<n>q` `<n>y` | every n of them: `2w`, `6h`, `3mo` |
| `never` | until it is refreshed by request or invalidated |

Months are `mo`: `m` is minutes in `cache_ttl`
(`crates/datasource/src/ttl.rs:35-41`) and months in a relative date
(`docs/time-resolution.md:65`), so a bare `m` is refused with a message
that says so. Nothing is finer than an hour. `cache_ttl` keeps its own
grammar. The key is validated at load, naming the field, as `sample_size`
is (`crates/project/src/builder.rs:548-557`); it is optional and skipped
when absent, so the snapshot format stays 2 (`snapshot.rs:6-13`).

### A duration from `sampled_at`

`expires_at = sampled_at + n units`, UTC. `h`, `d` and `w` are fixed
lengths; `mo`, `q` and `y` add calendar months and clamp the day (Jan 31 +
`1mo` is Feb 28).

Not a calendar boundary (next midnight, next Monday):

- every sample of every org would expire in the same second;
- a boundary needs a timezone and a week start, and "now" is UTC here
  (`docs/time-resolution.md:42`);
- a sample taken at 23:58 would live two minutes;
- `sampled_at` is when the rows were read, so a sample answered from an
  older result is exactly as old as its data, which is what expiry should
  measure.

"Resample after the nightly load" is the pipeline's to say: invalidate the
tables it loaded, or ask for the samples fresh.

### Stale

| Why | How |
|---|---|
| `expired` | `now > expires_at` by the reader's expiry |
| `invalidated` | a table it read was invalidated ("Source tables and invalidation") |

A stale sample is **served**, marked, and moved to the front of the idle
line. The reader does not wait and does not start a job.

### Force refresh

`POST .../sample` with `"fresh": true` runs the statement now, at
interactive priority, whatever exists. This is the button. It joins a job
already in flight for the statement rather than starting a second.

## Idle work: refresh and pre-sampling

One task in the server does all the sampling nobody is waiting for. It
has two kinds of work and one set of rules, so there is one thing to
watch and one thing to tune. Everything in this section is a first guess
meant to be changed; "Settings" lists every number in one place.

### The two kinds of work

| Kind | What | When |
|---|---|---|
| **refresh** | run again the statement of a sample that is stale | always, unless `ZSQL_IDLE_WORK=off` |
| **pre-sample** | run the statement of an enabled dimension that has no sample | when `ZSQL_IDLE_PRESAMPLING=on`, the default |

(`ZSQL_IDLE_PRESAMPLING` is the setting asked for as
`IDLE_PRESAMPLING_ON`: the `ZSQL_` prefix every server setting has, and
`on`/`off` as its value the way `ZSQL_DATASETS` takes it,
`crates/cli/src/commands/serve.rs:134-137`.)

Both make `sample` jobs at **priority 2**, below a caller's work (0) and
data prep's pulls (1); claim order is already `priority, seq`. Their
`origin` is `refresh` or `presample`.

### No queue of its own

The task keeps no list of work to do. Each tick it works out what is
stale and what is missing from the deployed models and the heads, and
submits a job **only when that job can start now**. A job waiting in
`jobs` would be burning its deadline, which counts queue time, and a
stored backlog would need its own recovery after a restart. A restart
loses nothing: the next tick works it out again.

### What is eligible

Every field with `enable_sampling` in a deployed model, resolved to its
key (the memo):

- **refresh**, if the key has a sample that is stale by that field's
  expiry, the sample has been read within the keep period, and the key is
  not backing off;
- **pre-sample**, if the key has no sample, has no row in `samples` at all
  (it has never had one), and is not backing off.

"Never had one" is what stops a loop: a sample dropped after 30 days
unread leaves its `samples` row behind, so pre-sampling does not bring
back what nobody read. A read brings it back, through autosample.

### What a deploy costs

Pre-sampling follows deploys, because a deploy is what makes a dimension
have no sample. It costs statements only for keys that have none:

| Deploy | Statements pre-sampling will run |
|---|---|
| the same model again | none: every statement is the same text, so every key already has its sample |
| a new branch of a project, same model | none: the branch is not in the key |
| a dimension newly given `enable_sampling` | one |
| a dimension whose planned statement changed: its expression, its name or alias, the table the planner picks, its lookup hints, its `sample_size`, its `sample_sql`, or a dialect change that alters the text | one each; the old sample stays until it goes unread for 30 days |
| a project's first deploy, or the same model deployed as another project | one per enabled dimension, once: the project is in the key |

So a redeploy of an unchanged model costs nothing, and a normal change
costs a handful. The expensive case is a first deploy of a large model,
which is why it runs only on idle capacity, and `ZSQL_IDLE_PRESAMPLING=off`
turns it off.

### Order

Each tick, candidates are taken in this order until the window is full:

1. **pre-sample, recent**: dimensions of a deploy made within
   `presample_lead` (1 h) that have no sample, most recent deploy first,
   then the model's own field order. These are the dropdowns people open
   next, and they have nothing to show; a stale sample at least has a
   list.
2. **refresh, flagged**: samples a read found stale since the last tick,
   oldest flag first. Someone is looking at an old list right now.
3. **refresh, the rest**: most reads since sampled first, then most
   recently read.
4. **pre-sample, the rest**: older deploys' missing dimensions, in the same
   order as 1.

Past the lead, refresh is ahead of pre-sampling because a refresh serves a
list people are known to use. To keep a steady stream of refreshes from
starving pre-sampling forever, **one start in four goes to pre-sampling**
whenever both have candidates (`presample_share`).

### The signals

Read every tick, all of them already kept:

| Signal | From |
|---|---|
| per datasource: statements running, by priority | `jobs`, the `jobs_running` index (`jobs.rs:65`) |
| per datasource: jobs queued at priority 0 or 1 | `jobs`, the `jobs_claim` index (`jobs.rs:64`) |
| per datasource: whether any priority 0 job waited longer than `wait_threshold` to start since the last tick | `queued_at`, `started_at` |
| server: workers in use against `ZSQL_CONCURRENT_RUNS` | `Runs::workers` (`runs.rs:568`) |
| per idle job: how long it ran against how long that key's sample took last time | `started_at`, `finished_at` of both jobs |

A datasource here is what the cap counts by: a datasource of a project
(`org, project, datasource`), as `max_concurrent_queries` is.

### The window

Each datasource has a window `w`: how many idle jobs it may have running.
Each tick:

```
idle   = cap - running(priority 0 and 1)           cap = max_concurrent_queries
limit  = floor(idle * idle_share)                   at most max_window
limit  = 0   if anything is queued at priority 0 or 1
limit  = 0   if a priority 0 job waited over wait_threshold     and hold for hold
limit  = 0   if the server's workers are over busy_workers in use

w      = min(w, limit)
start  = w - running(priority 2)      submit that many, in the order above
```

With the defaults: idle work takes at most half of what is idle, never the
last seat, at most four at a time, and nothing while anyone is queued.

An idle job already running is **left to finish**, not cancelled, when the
datasource gets busy: the seats it could not take are free for whoever
arrived, and cancelling would throw away a statement the warehouse has
mostly paid for.

### Adapting

The window moves on what the warehouse says, since the warehouse has
other users this server cannot see:

- it starts at `1`;
- **grow**: an idle job that succeeds within `slow_factor` times its key's
  previous run time (any success, for a pre-sample, which has no previous
  run) adds 1, up to `limit`;
- **shrink**: one that runs longer than that, times out, or fails with a
  source error halves it, rounded down;
- **rest**: at 0 the datasource rests for `rest`, doubling each time it
  gets there again up to `rest_max`, then tries one job.

### Back-off, per key

A key whose idle job fails is not tried again for `retry`, doubling per
consecutive failure up to `retry_max`. A stale sample goes on being
served meanwhile; a missing one stays missing until a read or a request
asks. A failure with reason `invalid` (the statement does not plan or
parse) is not retried until the next deploy.

### Deadline

An idle job's deadline is the datasource's `query_timeout`, at most
`idle_deadline`. A sample that needs longer should be made by request.

### Settings

| Name | Default | What |
|---|---|---|
| `ZSQL_IDLE_WORK` | `on` | the whole task. Off: nothing is refreshed or pre-sampled; stale samples are served until a request refreshes them. |
| `ZSQL_IDLE_PRESAMPLING` | `on` | pre-sampling. Off: a dimension's first sample comes from a request or a read. |
| `ZSQL_IDLE_MAX` | `4` | `max_window`: idle jobs running at once per datasource |
| `tick` | 5 s | how often the signals are read and jobs started |
| `idle_share` | 0.5 | the share of a datasource's idle seats idle work may take |
| `busy_workers` | 0.5 | the share of server workers in use past which nothing starts |
| `wait_threshold` | 250 ms | a caller's job waiting this long to start means the datasource is busy |
| `hold` | 30 s | how long nothing starts after that |
| `slow_factor` | 2 | how much slower than last time counts as the warehouse being loaded |
| `rest`, `rest_max` | 1 min, 1 h | a datasource's pause at window 0 |
| `retry`, `retry_max` | 15 min, 1 day | a failed key's pause |
| `presample_lead` | 1 h | how long after a deploy its missing samples go ahead of refreshes |
| `presample_share` | 1 in 4 | starts given to pre-sampling when refresh also has work |
| `idle_deadline` | 5 min | the most an idle job may take, queue included |

The three `ZSQL_` names are environment settings. The rest are constants
in one struct in one file, so a change to any of them is one line and one
test; any of them becomes a setting once tuning shows people turn it
(decided 2026-12-03: the three are enough to start).

The window, rests and back-offs are in memory. A restart begins every
window at 1 with nothing backing off.

### Watching it

`GET /status` reports per datasource: the window, its limit and which
rule set it, idle jobs running, stale and missing counts, whether it is
resting and until when. `GET /jobs?type=sample&origin=refresh` and
`&origin=presample` list what it ran.

## Autosample

`GET /values/{dim}` and the MCP `values` tool:

1. Resolve the dimension by uid, name or unique substring: 404
   `NotFound`, 400 `Ambiguous`.
2. The field does not have `enable_sampling`: 404 `NotSampled`, "sampling
   is not enabled for <field>: set enable_sampling: true in the model".
   Nothing is read or started, even if a result exists under its key.
3. Resolve it to its key (memoized).
4. **A sample exists**: answer the page from memory, `fresh` or `stale`.
   A stale one is flagged for idle work.
5. **None exists** and autosample is on: submit a `sample` job at
   priority 0 with `origin: read` (or join the one in flight) and wait on
   the job's notifier, as `exec::settled` does (`exec.rs:722-743`). Done
   in time: 200 with the page. Not done: **202** with the job and
   `Retry-After: 2`. The job runs on whatever the client does next.
6. **None exists** and autosample is off: 404 `NoSample`, naming
   `POST .../sample`.

- **The wait** is `?wait=` seconds: by default the datasource's
  `query_wait_time` (10 s, `crates/datasource/src/connection.rs:256-259`),
  at most 20 s, so the answer is the handler's and not the 30 s plan
  deadline's (`crates/server/src/admission.rs:101`). `wait=0` never
  waits. Before waiting, the handler takes a run seat and gives up its
  plan seat (`crates/server/src/guard.rs:41-47`), so dropdowns on
  unsampled dimensions cannot fill the seats planning needs.
- **After a failure**, reads of that key start nothing for 1 min, doubling
  per consecutive failure to 1 h, and answer 409 `SampleFailed` with the
  job and the first line of its error. A branch with no deployed
  credential lands here on its first read and stays cheap.
- **Off**: `ZSQL_AUTOSAMPLE=off` for the server, `autosample: false` on a
  datasource entry, `?autosample=false` on a request.
- A GET has no body, so autosample uses the deployed credential. A
  service that sends a credential per request calls `POST .../sample`.

## Source tables and invalidation

Every sample records the physical tables its statement read:
`Model::tables_read` (`crates/core/src/model.rs:436`) over the statement,
kept in `results.tables` as for any run. They are returned wherever a
sample is described, with the datasource they are on.

- `POST /cache/invalidate {"datasource": "...", "tables": [...]}`
  (`exec.rs:1134`) needs no change to reach samples: they are results, and
  `Jobs::mark_dirty` (`jobs.rs:972`) marks them with the rest. What
  changes is what dirty means for a sample: stale (`invalidated`), still
  served, first in the idle line.
- `GET /samples?table=&datasource=&project=` lists the org's samples with
  their tables, so the application can see what a table feeds and choose:
  invalidate by table, or ask for particular fields fresh.

For a `sample_sql`, the tables are the model's physical tables whose
names appear in its text. A table the model does not know is not found,
and such a sample is not reached by table invalidation.

## API

Every route is also under `/orgs/{org}`.

### `POST /projects/{uid}/branches/{branch}/sample`

```json
{ "fields": ["Item Category", "store-state", "Customer Email"],
  "sample_size": 500,
  "expiry": "1d",
  "fresh": false,
  "wait": 10,
  "connection": {}, "connections": {} }
```

- `fields`: required, 1 to 200 dimensions by uid or exact name. An
  unknown or ambiguous one refuses the request, 400.
- A field without `enable_sampling` is **refused**: it gets an entry with
  `"status": "refused"` and the reason, and nothing runs for it. The
  others go ahead. If every field is refused the answer is 400
  `NotSampled` with the same entries.
- `sample_size`: optional, 1 to 20000, in place of each field's own. Not
  remembered. For a field with `sample_sql` it is the limit that
  statement runs under.
- `expiry`: optional. An existing sample older than this does not answer.
  Without it, each field's own expiry decides.
- `fresh`: run even though a sample would answer.
- `wait`: seconds, default 0. `connection` and `connections` as on `/run`
  (`exec.rs:57-68`).
- Run-class admission.

202, or 200 once every part has ended within `wait`:

```json
{ "id": "g-4be1...", "status": "running",
  "samples": [
    { "field": "item-category", "sample": "s-91c0...", "how": "hit", "status": "succeeded",
      "job": "r-...", "sampled_at": "2026-12-01T08:02:11Z", "values": 11, "complete": true,
      "datasource": "tpcds", "tables": ["main.item"] },
    { "field": "store-state", "sample": "s-7d2a...", "how": "started", "status": "running", "job": "r-..." },
    { "field": "customer-email", "status": "refused",
      "why": "sampling is not enabled for Customer Email: set enable_sampling: true in the model" } ] }
```

`how` is `hit`, `attached` or `started`. A hit's `sampled_at` is the
stored result's, not now. Two fields that resolve to one sample name the
same `sample` and `job`. The jobs are a group (`Jobs::put_group`,
`jobs.rs:1080`), so `POST /jobs/g-.../cancel` cancels what is still
queued or running. Values are never in this answer.

### `GET /projects/{uid}/branches/{branch}/values/{dim}`

`?q=&match=contains|prefix&limit=&offset=&sample_size=&expiry=&wait=&autosample=`

Always a page. `limit` defaults to 100 and is at most 10,000.

```json
{ "field": "item-category", "name": "Item Category",
  "sample": "s-91c0...", "status": "fresh",
  "sampled_at": "2026-12-01T08:02:11Z", "expires_at": "2026-12-08T08:02:11Z",
  "datasource": "tpcds", "tables": ["main.item"],
  "sample_size": 1000, "own_sql": false,
  "complete": true, "distinct": 11, "nulls": 0, "rows": 18000,
  "total": 11, "matched": 11, "offset": 0, "limit": 100, "next_offset": null,
  "values": [ ["Books", 1234], ["Music", 987] ] }
```

- `values` are `[value, n]` rows in the sample's order. `n` is null
  throughout for a `sample_sql` that returned no count.
- `complete`, `distinct`, `nulls`, `rows`: the statistics of "The planned
  statement and what it returns". `complete: false` means the list is the
  most frequent `sample_size` values and the column has more.
- `total` is how many values the sample holds, `matched` how many `q`
  kept, `next_offset` where the next page starts or null.
- `status`: `fresh`, `stale` (with `"stale_because"`) or, on a 202,
  `sampling` with `"job": {"id", "status"}` and no values.
- `q` is a case-insensitive substring. Matches are ordered: equal to `q`,
  then starting with it, then holding a word that starts with it, then
  the rest; in the sample's order within each. `match=prefix` keeps the
  first two.
- `sample_size` reads the sample of that size, autosampling it if
  allowed. Without it, the field's own.
- `ETag` on every 200; `If-None-Match` answers 304.

### `GET /projects/{uid}/branches/{branch}/samples`

`?status=&q=&limit=&offset=`: every dimension of the branch with
`enable_sampling`, at its own size.

```json
{ "samples": [
  { "field": "item-category", "name": "Item Category", "sample": "s-91c0...",
    "status": "fresh", "sampled_at": "...", "expires_at": "...",
    "expiry": "weekly", "expiry_from": "default",
    "values": 11, "complete": true, "bytes": 212,
    "datasource": "tpcds", "tables": ["main.item"],
    "job": "r-...", "pending_job": null, "last_error": null, "own_sql": false },
  { "field": "customer-city", "status": "missing", "own_sql": true } ] }
```

`status`: `fresh`, `stale`, `sampling`, `missing`, `failed`.

### `GET /samples`

`?table=&datasource=&project=&limit=&cursor=`: the org's samples, each
with its id, project, datasource, tables, `sampled_at`, size on disk,
last read, and the fields of deployed models that resolve to it.

### Jobs, the request log, status

- `GET /jobs?type=sample` lists them; add `origin=` as a filter. A sample
  job's row carries `sample` (its id) and `origin`. Detail, cancel and
  the summary's counts by type work as for any job
  (`crates/server/src/jobs.rs`).
- Request log: `POST .../sample` is kind `sample`. A `GET /values` is
  logged, kind `values`, only when it started or joined a job; a read
  answered from memory is not, or dropdowns would push everything else
  out of a log that drops rows under load. `mcp:values` is logged as
  every tool call is.
- `GET /status` gains `samples`: how many are loaded, their bytes against
  the cap, evictions, cold loads; and the idle task's state ("Watching
  it").

### MCP

The `values` tool takes `project`, `branch`, `dimension`, `q`, `limit`
(default 50, at most 1000) and `offset`, and autosamples as the route
does. Not done in time, it answers
`{"status": "sampling", "job": "...", "retry_in": 2}`.

Its description says: values are sampled on demand; `sampling` means call
again; `NotSampled` means the model does not allow this dimension to be
sampled and calling again will not help; `complete: false` means these
are the most frequent values and an absent one may still exist; `matched`
over `limit` means page or narrow `q`. It has to fit Claude Code's
2,000-character cap, and `harness/mcp-eval` is run when it changes.

There is no `sample` tool: an agent has no reason to force a refresh.

### CLI

A thin client. Every command needs a server.

- `zsql sample <fields...> [--size n] [--expiry 1d] [--fresh] [--wait s]`:
  `POST .../sample`, printing a line per field. `--status` prints
  `GET .../samples`.
- `zsql values <dim> [q] [--limit n] [--offset n] [--prefix]`: one page.
- The REPL completes values from the server with `wait=0` and a prefix,
  so a keystroke never blocks. With no server there are no values to
  complete.

## The planner

The planner does not read samples. A plan is a function of model, spec
and context; that is what the goldens test and what makes a planned
statement a cache key. A sample differs by hour and is cut at its limit,
so "not in the sample" means "not in the column" only when `complete` is
true and the sample is fresh.

Resolving a word to a value belongs in front of the planner, where the
caller sees what was assumed. Later: a search across a branch's
dimensions (`GET .../values?q=shoes`, no dimension), and a note beside
`corrections` when a filter value is absent from a complete, fresh
sample.

## Deferred

- **Security.** The sampler and the read apply no security rule. A hidden
  dimension, or one a policy names, is sampled and served like any other
  if it has `enable_sampling`. Samples are context-free: made under an
  empty security context and served to every caller of the project. Until
  this is designed, the modeller's `enable_sampling` and the application
  in front are the only controls.
- **The distinct total of a cut list.** An optional `sample` job of its
  own, run as idle work and never by a read, so it stays off the
  dropdown's path: the count of the grouped statement as a derived table,
  filling `distinct` for a sample whose `complete` is false.
- **Answering a smaller size from a larger sample**, and any size from a
  complete one, without a statement.
- **Ranges** for numbers and dates in place of a list.
- **Counts weighted by a fact table**, in place of rows of the
  dimension's own table.
- **Clustered mode.** Sample jobs are rows in `jobs`, so whatever claims
  jobs across nodes claims these, and the rows are in the object store
  with every other result. What it adds: each node's loaded copy checked
  against the head's job id; one idle task, or one window, per cluster.

## Phases

Each ships alone and leaves `./bin/ci` green.

| Phase | What | Proved by |
|---|---|---|
| 1. The statement | `crates/core/src/sample.rs`: the planned statement, the `size + 2` rule, the `sample_sql` rules and its row limit, the statistics, the field-to-key memo. `SampleExpiry`, `sample_expiry` on field and datasource, `autosample` on datasource (both among `HOW_IT_IS_USED`, `crates/server/src/credentials.rs:31-42`). The local sampler, the samples file and its reader are removed, with the deploy's handling of it. | Unit tests: the statistics for a complete list, a cut list, a null group, and a `sample_sql` with one column, two, and a non-numeric second. Expiry parsing: every unit, `m` refused, month-end clamp. |
| 2. Samples as results | `Kind::Sample`, migration 5, the lookup taking both kinds, the `sample` mark and its carry-over, read-only opening. `POST .../sample` with `fresh`, `expiry`, `sample_size`, and the refusal. Jobs filter and row fields, request log kind. | In `zsql-exec`: a second submit hits and carries the first's `finished_at`; a concurrent one attaches; `fresh` runs; a `/run` of the same text is answered by the sample and the reverse; a marked result outlives its `cache_ttl`; a dirty sample is still found. On the DuckDB TPC-DS project: values and counts match a hand-written query. |
| 3. Reads | Heads, the loaded form, the LRU, cold load. `GET /values` with paging, search, `ETag`. `GET .../samples`, `GET /samples`. `/status`. | The bench meets the budgets. Under a cap of a few entries: eviction, cold reload, and a response in flight across an eviction are all correct. Pages cover a sample exactly once. |
| 4. Autosample and invalidation | Read-started sampling, wait and 202, the seat hand-over, failure back-off, the off switches. Dirty samples served stale. `sample_sql` on the server and `ZSQL_SAMPLE_SQL`. The 30-day drop. | 1,000 concurrent reads across two branches make one job. A write in `sample_sql` is refused, and a `sample_sql` reaches the warehouse byte for byte. Invalidating a table makes exactly the samples that read it stale. |
| 5. Idle work | The task: eligibility, order, signals, window, adapting, back-off, settings, its part of `/status`. Recent deploys' pre-samples first, then refresh, then older pre-samples, behind `ZSQL_IDLE_PRESAMPLING`. | With a scripted source, one test per rule: an idle datasource climbs to the maximum; one queued priority-0 job stops new starts within a tick; a slow job halves the window; a failing key backs off; idle work never holds more than its share of idle seats; one start in four is a pre-sample; a deploy's missing samples go first within the lead. Redeploying the same model pre-samples nothing; changing one dimension pre-samples one. |
| 6. MCP and CLI | The `values` tool and its description; `zsql sample`, `zsql values`, REPL completion. | `harness/mcp-eval` rerun. CLI tests against a local server. |

**Goldens** are never edited. The planner, the spec and the dialects are
not touched, so no planned statement moves. Phase 1 adds an optional
snapshot key; a test round-trips the fixtures' snapshots and compares
bytes before anything else in the phase. A golden that differs means the
change is wrong; nothing goes on `KNOWN_DIFFERENCES` without asking.

## Risks

- **A read reaches the warehouse.** Autosample turns a GET into a
  statement on the deployed credential. Bounded by `enable_sampling`, one
  job per statement, failure back-off, the cap, and three off switches.
- **Sharing by text is exact.** One different alias and two branches
  stop sharing, silently; the cost is a duplicate statement, not a wrong
  answer. `GET /samples` shows how many fields each sample serves.
- **The key ignores where a statement ran.** This is the result cache's
  rule and samples take it as it is: two branches of a project that point
  the same statement at different warehouses share one sample, whichever
  ran first.
- **The `sample` mark changes one thing for runs.** A `/run` result that
  a sample read has used no longer leaves the store at its `cache_ttl`.
  It still answers a `/run` only while young enough for that run.
- **A `sample_sql` is trusted on its shape.** One that returns a value
  twice, or a count that is not a count, is served as returned.
- **The idle thresholds are guesses.** They are constants in one place
  and phase 5 has a test per rule, so changing one is cheap.
- **Deadline on big requests.** Queue time counts, so 200 fields on a
  slow warehouse can time out queued. The answer says which; the caller
  sends those again.
- **Available memory is read once.** A server started while the machine
  was busy gets a small cap. `ZSQL_SAMPLE_MEMORY` as a size fixes it.

## Decided in the last round

1. `ZSQL_IDLE_PRESAMPLING` ships **on**.
2. A fresh deploy's missing samples go **first** for `presample_lead`
   (1 h), then behind refreshes with one start in four.
3. The `sample` mark: a result a sample has used outlives its
   `cache_ttl`.
4. Three environment settings; the rest stay constants.

## Decided after review

5. **A `sample_sql` always runs under the sample's row limit**
   (2026-12-03, replacing "run exactly as written"): the field's
   `sample_size` or the request's, never more than 20,000, in place of
   any limit the modeller wrote, larger or smaller, and cut by the rule
   a planned sample is. See "`sample_sql`".

## Decided while building

Choices the plan did not settle, each taken the conservative way.

1. **A `POST .../sample` is never answered by an invalidated sample.**
   An invalidated sample is served to readers, stale, but a request
   that asks for a sample reads again.
2. **One field that cannot be planned does not fail the request.** It
   comes back as a `refused` entry with the planner's reason, as a
   field without `enable_sampling` does. Only when every field is
   refused is the answer a 400 `NotSampled`.
3. **`wait` defaults to 0 and is at most 60 seconds** on
   `POST .../sample`: the request answers at once with the jobs unless
   it asks to wait.
4. **A request's `connection` applies to one datasource.** When the
   fields named are on several, the request is refused unless it names
   each under `connections`.
5. **`sample_sql` is read as the model compiles it**, which is as
   written but for the white space at its two ends: every text key of a
   model is trimmed when it is read. (What is sent has the sample's row
   limit in it: decision 28.)
6. **A sample job's `cache_ttl` is its datasource's**, so `/run`
   judges the result as it would any other; the `sample` mark is what
   keeps it past that for readers of the sample.
7. **`GET /jobs/{id}` does not take a `g-` id**, as it does not for a
   run's group; `/results/g-...` and `/jobs/g-.../cancel` do.
8. **The list of a branch's samples says `values` and `complete` only
   for a sample whose rows are in memory.** The stored row count has
   the null group and the row past the cut in it, so it is not shown in
   their place.
9. **Which job is reading a key, and how its last one failed, are kept
   in memory**, for the keys this server has asked for: `pending_job`
   and `last_error` begin empty after a restart, and the jobs list has
   the rest.
10. **Reads are counted in memory and written to `samples` once a
    minute**, so `reads` and `last_read_at` in `GET /samples` can trail
    by that much, and a crash loses the last minute of them.
11. **A read that waited on a job is logged whether it was answered or
    not**: kind `values`, outcome `sampled` for the 200 and `sampling`
    for the 202. A read answered from the sample there was is not
    logged.
12. **The first read to find a failure is told it at once**: the job a
    read started and waited on that fails answers 409 `SampleFailed`
    itself, and the back-off begins there. The back-off is in memory:
    a restart forgets it, and the next read tries once more.
13. **The MCP `values` tool waits as the route does** by default: the
    datasource's `query_wait_time`, 20 seconds at most.
14. **A read does not wait on a seat it cannot have.** With every run
    seat taken, the read answers 503 with `Retry-After` as any refused
    request does, and starts nothing.
15. **Whether a caller's job waited too long is read for the whole
    server**, not for each datasource: one job of priority 0 or 1 that
    waited past `wait_threshold` holds idle work on every datasource
    for `hold`. Wider than planned, and on the cautious side.
16. **Whether the server is busy is the statements running against
    `ZSQL_CONCURRENT_RUNS`**, read from `jobs`, not the worker count.
17. **A window is kept at 1 or more unless the datasource is resting.**
    A busy moment sets what may start to the limit, down to none, but
    does not shut the window: with room again one job starts, and the
    window grows from there. Only an idle job that does badly takes it
    to none, which is the rest.
18. **"Most reads since sampled" is most reads**: the `samples` table
    counts every read of a key, and the stale line is ordered by that
    count, then by the latest read.
19. **A run time under a second is not compared with the last.** A
    statement that takes milliseconds is twice as slow by chance, and
    would halve the window for nothing.
20. **A sample that cannot be asked for at all**, as on a datasource
    deployed without a credential, backs its key off like a failure
    but does not shrink the window: the warehouse said nothing.
21. **A model counts as deployed when this server loaded it**, so
    after a restart every model is within `presample_lead` and its
    missing samples go ahead of refreshes for an hour.
22. **A sample dropped after `ZSQL_SAMPLE_KEEP` is not refreshed
    either**: while its result still answers a run it is served, and
    once that is gone a read brings it back.
23. **`zsql sample` waits ten seconds unless `--wait` says**, so the
    common case prints what was sampled; the route's own default stays
    0.
24. **The REPL asks for values that start with what is typed, and when
    none does, for those that hold it**, as it completes a field's
    name. Both with `wait=0`. An answer of no values is not remembered,
    since the sample may be on its way; any other is, for the session
    or until the model is read again.
25. **`zsql values` with no server refuses** in the words the local
    side already had: a server samples, and this is the model on disk.
26. **Two proofs are not the ones the phases table names.** Values
    and counts are checked against a small DuckDB warehouse written in
    the test, with the expected rows written by hand, not against the
    TPC-DS project. And the idle rules are each tested on the function
    that is the rule (the limit, the window, the order, the back-off),
    with DuckDB behind the tests of the whole tick, not on a scripted
    source: nothing in the server stands in for a warehouse that can be
    told to be slow.

27. **A sample is read from `sample_size + 2` rows, not `+ 1`.** The
    null group is a row of the result and not a value: with one spare
    row it took the place of the last value and made a whole list read
    as cut. Two spare rows are one for the cut and one for the null
    group, on every dialect, with the statement otherwise unchanged; a
    list is whole when fewer rows than that came back and no more than
    `sample_size` of them hold a value.
28. **A `sample_sql`'s limit is written by reading the statement as
    tokens, not by a SQL parser.** The repo has none, and one would
    re-render the modeller's whole statement to change one number. What
    the tokens do not settle is wrapped as a derived table, never
    guessed at.
29. **A wrapped `sample_sql` keeps its own limit inside**, so the
    smaller of the two holds, where an unwrapped one's is replaced
    outright; and its order is the warehouse's to keep or not.
30. **A statement that is not a query is not rewritten** (`SHOW`,
    `DESCRIBE`, `PRAGMA`): no limit can be written into one, and
    wrapping would break it. Its job is cut at `row_limit` instead.
31. **`row_limit` cuts a `sample` job, and only a `sample` job.** For
    every other kind it stays what it was, a record of the limit in the
    statement. A sample job that reaches it stops reading, keeps the
    rows up to it and succeeds; its connection is closed and not kept,
    since the rest of its rows are still arriving on it.
32. **A run that a sample request joins is marked as a sample at
    once**, while it is still running, and whatever becomes of it: a
    mark on a job that then fails keeps nothing, since only a result
    that succeeded is ever read as a sample.
33. **A read whose rows cannot be loaded looks the key up again
    first.** A newer sample answers it; none is a sample to make, by
    the rules for a dimension that has none; and only rows that are
    there and cannot be read are an error. A remembered result that no
    sample has marked is looked up again once its `cache_ttl` has
    passed, and is marked only after its rows were read.

`harness/mcp-eval` has not been run against the new `values`
description (646 characters) and tool arguments. It needs a rerun
before the description is taken as tuned.
