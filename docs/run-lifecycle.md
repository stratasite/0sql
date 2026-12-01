# The run lifecycle

Status: **built** on branch `run-lifecycle` (2026-12-01), phase by phase;
"As built" below says where it differs from the plan. Agreed with the
owner 2026-12-01. It replaces `docs/run-queue.md` for a single server; the
clustered parts of that plan move to "Later" below.

What this is: one lifecycle for every piece of work the server does on a
caller's behalf — a semantic query, a raw SQL statement, a data prep run —
kept in one SQLite file on the server's own disk, with a queue that survives
a restart, deadlines that include time spent waiting, cancel that reaches the
warehouse, and an API an upstream app can page through and act on.

## Why

A review of the current code (`main` at 5c495fa) found:

| # | Finding | Where |
|---|---|---|
| H1 | Writes are unguarded: `save` is `UPDATE … WHERE id = $1`, so a run another party already ended can be overwritten when its worker finishes, and `cancelled_at` is clobbered. | `exec/src/postgres.rs:99-101`, `runs.rs:766` |
| H2 | A request after an invalidation attaches to the dirty run in flight and is served pre-invalidation rows. `in_flight` ignores `dirty`. | `runs.rs:257-260`, `registry.rs:155-157`, `postgres.rs:385-387` |
| H3 | Queued work lives in process memory and dies with it; SIGTERM leaves warehouse statements running with no owner and records saying `running`. | `runs.rs:176`, `server/src/run.rs:342-358` |
| H4 | Nothing is counted: hits, attaches, refusals and plan failures leave no trace; no request id. | `runs.rs:254,259,263`, `exec.rs:139-155` |
| M1 | The state mutex is held across registry I/O. | `runs.rs:241-302` |
| M2 | Waiters poll the registry every 5–200 ms; `Runs::wait` exists and is unused. | `exec.rs:320-331` |
| M3 | Every run walks the whole result directory to check disk use. | `runs.rs:569-574` |
| M5 | Cancel answers 200 with the record still `running`, and a cancel between claim and send still sends. | `runs.rs:351-368,408,686` |
| M6 | A failure has no cause, only prose. | `record.rs:34-40` |
| — | Data prep keeps a separate lifecycle (six states, JSON files, a 409 when a dataset is busy). | `prep/src/record.rs:16`, `prep/src/lib.rs:501` |

## Decisions

| Topic | Decision |
|---|---|
| Scope today | Single-server ("free") items only, plus the removals below. Clustered mode is a later paid upgrade. |
| Store | One SQLite file in the data directory. Start empty: no import of today's JSON records or cached results. |
| Tables | One `jobs` table for the lifecycle; `results` and `prep_runs` hold what only that kind of job has; `requests` logs every request. |
| States | Five, for every job: `queued`, `running`, `succeeded`, `failed`, `cancelled`, plus a `reason`. Prep's `held` → `failed/held`; `suspended`/`interrupted` → `failed/node_lost`. |
| Query deadline | `query_timeout` includes queue time. No separate queue timeout. |
| Prep deadline | `ZSQL_PREP_TIMEOUT`, default 1 h, includes queue time, covers the whole prep run with its pulls. |
| Retries | A retried or resumed job keeps its first deadline. |
| Restart, queries | A `query` job interrupted by a restart is rerun once. `sql` jobs are never rerun. |
| Restart, prep | A prep job resumes from its first unfinished step, after a restart or when the same run id is sent again after a failure. Two attempts at most. |
| Prep checkpoints | A DuckDB session file per prep job; a failed job's file is kept 24 h for a resend. |
| Request secrets | Kept encrypted in `job_secrets` while the job lives, deleted when it ends. Key from `ZSQL_SECRET_KEY`, else a generated key file in the data directory. |
| Busy dataset | A second prep run on a dataset queues behind the first (no more 409). |
| Concurrency | `max_concurrent_queries` per datasource in `datasources.yml`, default 40, in the CLI template. Prep pulls count. `ZSQL_CONCURRENT` stays as the worker-thread cap. |
| Queue limit | None. `ZSQL_QUEUE_MAX` goes; the deadline bounds the queue. |
| Cancel | Ends the job for everyone attached; answers 202. Cancelling a prep job cancels its pulls. |
| Retention | `ZSQL_JOB_RETENTION`, default 30 days, for `jobs`, `prep_runs` and `requests` rows. Result rows on disk follow their cache TTL. |
| Routes | New `/orgs/{org}/jobs…` and `/orgs/{org}/requests`; old `/results/{id}` cancel and prep run routes are replaced, no aliases. |
| Request log | A `requests` table; plan-only calls are logged; the request body is kept only for failures; rows are written in batches and may be dropped under load. |
| Metrics | No `/metrics` now. A server-wide `GET /status` and the jobs summary cover it. Prometheus comes with clustered mode. |
| CLI | `zsql jobs` deferred (Later). The jobs UI lives in the upstream app. |
| `ZSQL_DB`, `ZSQL_OBJECT_STORE` | Removed from configuration; the server refuses to start if any `ZSQL_DB*` or `ZSQL_OBJECT_STORE*` variable is set. The code stays, unused; its tests keep running in CI. Dataset backup and restore go with the object store. |

## Removals

- `crates/cli/src/commands/serve.rs:92-112`: stop reading `ZSQL_DB`,
  `ZSQL_DB_USER`, `ZSQL_DB_PASSWORD`, `ZSQL_OBJECT_STORE`,
  `ZSQL_OBJECT_STORE_*`. If any `ZSQL_DB*` or
  `ZSQL_OBJECT_STORE*` is set, refuse to start: "clustered mode is not
  available in this build; unset ZSQL_DB…".
- `RunLimits.db` and `object_store` stay, always `None`. `zsql_exec::Postgres`
  and `Objects` stay, unused by the server; their crate tests keep running
  (`bin/ci:72`, `.github/workflows/ci.yml:80`).
- Dataset backup and restore routes go; their tests change accordingly.
- Docs: drop the variables from `docs/operating.md`, `docs/run.md`,
  `README.md`; mark `docs/clustering.md` and `docs/run-queue.md` as the
  clustered-mode plan.

## Data model

One SQLite file, `<data-dir>/.cache/jobs.db`, WAL mode, one writer
connection and a small read pool. The server creates and migrates it with
numbered migrations, so the same numbering can be replayed into Postgres
later.

**`jobs`** — every job, one row:

| Column | |
|---|---|
| `id` | text, as today (unique across nodes already) |
| `seq` | integer, autoincrement: claim order and paging cursor |
| `type` | `query`, `sql`, `prep` |
| `status`, `reason` | the lifecycle |
| `attempts` | incremented at claim; the fence on every worker write |
| `priority` | 0 interactive, 1 background (prep pulls) |
| `parent_id` | a pull's prep job |
| `org_uid`, `project_uid`, `branch` | scope |
| `datasource_uid`, `dataset` | what it runs on (one or the other) |
| `queued_at`, `started_at`, `finished_at`, `deadline_at`, `cancelled_at`, `heartbeat_at` | milliseconds since the epoch |
| `queue_ms`, `run_ms` | derived at finish, for the summary |
| `error` | prose |
| `request_id` | the request that created it |

**`results`** — what only `query` and `sql` jobs have: `job_id`, `cache_key`,
`dirty`, `expires_at`, `tables` (JSON), `sql`, `spec`, `expr`, `row_limit`,
`row_count`, `result_bytes`.

**`prep_runs`** — what only `prep` jobs have: `job_id`, `run_id` (the
application's id), `request_hash`, `context_hash`, `reads`, `inputs`,
`nodes`, `problems` (JSON), `version`.

**`prep_steps`** — a prep job's progress, one row per step:
`job_id`, `step` (`pull:<source>`, `node:<id>`, `check`, `write`), `status`
(`done`, `failed`), `finished_at`, `error`. A step counts as done only once
its row says so.

**`job_secrets`** — the connection a request sent with its own credential:
`job_id` and a ChaCha20-Poly1305 sealed blob (`ring`, already a
dependency). Written when the job is queued, deleted when it ends, never
served or logged. A prep job's pulls read their parent's row. The key is
`ZSQL_SECRET_KEY` when set; otherwise the server generates a key file in the
data directory on first start, readable only by the server's user.

**`requests`** — see "Request log".

Indexes: claim `(priority, seq) WHERE status = 'queued'`; running per
datasource `(datasource_uid) WHERE status = 'running'`; running per dataset
`(dataset) WHERE status IN ('queued','running')`; in flight, unique on
`results(cache_key)` for jobs queued or running and not dirty; cache lookup
on `results(cache_key)` for succeeded, not dirty; paging `(org_uid, seq)`;
retention `(finished_at)`.

## State machine

```
            claim (fenced: attempts+1)        finish (owner, fenced)
  queued ───────────────────────────► running ─────────────────────► succeeded
    │                                    │                            failed
    ├── cancel ──────► cancelled         ├── deadline ──► failed/timeout
    └── deadline ────► failed/timeout    └── restart  ──► queued (query, once,
                                                           deadline allowing)
                                                          or failed/node_lost
```

| Transition | Guard |
|---|---|
| insert `queued` | unique in-flight index for queries |
| `queued` → `running` | `status = 'queued'`, under the datasource cap and the dataset rule; `attempts = attempts + 1` |
| `queued` → `cancelled` | `status = 'queued'` |
| `queued` → `failed/timeout` | `deadline_at < now` |
| `running` → final | `status = 'running' AND attempts = $mine` |
| cancel on `running` | sets `cancelled_at`; the worker ends it `cancelled` |

- The registry gets one method per transition; each says whether it won. A
  worker whose `finish` touches no row discards what it made.
- Terminal is terminal for lifecycle columns. `dirty` and `expires_at` belong
  to the result's own life after the job.
- Reasons: `source_error`, `timeout`, `node_lost`, `held`, `invalid`,
  `store_error`, `disk_full`, `internal`, `cancelled`.
- Attach excludes dirty jobs (fixes H2).

## Deadlines

- A query job's `deadline_at = queued_at + query_timeout` of its datasource.
  At claim the statement is given the time left as its warehouse timeout;
  none left ends it `failed/timeout`, with an error that says it waited in
  the queue.
- An attaching request inherits the job's deadline. Requests cannot set
  `query_timeout`, so every job on a datasource has the same budget.
- A prep job's `deadline_at = queued_at + ZSQL_PREP_TIMEOUT` (default 1 h).
  Its pulls keep their own datasource deadline, capped at the prep job's.
- A retry keeps the first deadline.
- Behavior change for the release note: under a backlog a query that used
  to succeed can now time out at the 15-minute default.

## Scheduler

- One scheduler: workers claim from `jobs`; the in-memory `VecDeque` goes.
- Claim order: `priority, seq`. A query job is claimable when its datasource
  has fewer than `max_concurrent_queries` running. A prep job is claimable
  when no other prep job on its dataset is running.
- No queue limit. The admission seats (`admission.rs`) still bound HTTP
  requests in flight.
- Startup: a `query` job left `running` by the previous process is
  requeued once if it is within its deadline; otherwise it ends
  `failed/node_lost`. A `sql` job is never rerun. A `prep` job is requeued
  to resume (below). A job whose secret cannot be read (key changed or
  lost) ends `failed/node_lost`, saying so.
- Shutdown (SIGTERM): stop claiming, send the warehouse cancel for each
  running statement, end them `failed/node_lost` (queued jobs stay queued
  for the next start).
- The connection is built at claim time from the deployed credential, not
  held in memory with the job.

## Prep resume

A prep job runs in steps: pulls, then the graph's nodes, then its checks,
then writing the output version. Each finished step is recorded in
`prep_steps`, and its output survives a restart:

- Pulls land as snapshots on disk, keyed by their planned SQL.
- Node outputs are tables in the job's DuckDB session, which is a file in
  the job's scratch directory, not memory (`prep/src/engine.rs:211` today
  opens it in memory).
- Writing the output version goes through a staging directory, so redoing
  it is safe.

Resuming skips the finished steps and starts at the first unfinished one.
It happens when the server restarts with the job unfinished, and when a
failed job's run id is sent again. It resumes only when the graph hash, the
context hash, the input snapshots and the deployed model of its query
sources all still match; otherwise it starts over. A job gets two attempts
in all: one that takes the server down twice ends `failed/node_lost`, saying
it was tried twice (this keeps what `prep/src/recovery.rs` guards against).
The session file is removed when the job succeeds, kept 24 hours after a
failure for a resend, and swept at startup once expired. A resumed job keeps
its first deadline. An OAuth token in `job_secrets` may have expired while
the server was down; the pull then fails with the warehouse's own error.

The file-backed session is slower than an in-memory one; measure it
before phase 2 settles.

## Cancel

`POST /orgs/{org}/jobs/{id}/cancel` → 202 with the job.

- Queued: ends `cancelled` at once.
- Running: sets `cancelled_at`; the worker checks it before sending the
  statement and on a short tick while it runs, and sends the warehouse's
  cancel. The UI shows "canceling…" while `cancelled_at` is set and the
  status is `running`.
- Ends it for every attached caller.
- A prep job cancels its queued and running pulls.
- Adapter by adapter; one that cannot cancel (ADBC SQLite) finishes and is
  discarded.

## API

All under `/orgs/{org}`; filters are optional.

- `GET /jobs/summary?since=24h&project=&datasource=` — counts by type and
  status (queued and running are current; the rest are over `since`),
  failures by reason, p50/p95 of `queue_ms` and `run_ms`, cache hit ratio
  and refusals from `requests`.
- `GET /jobs?type=&status=&reason=&project=&branch=&datasource=&dataset=&since=&until=&limit=50&cursor=`
  — newest first, keyset paging on `seq`. Each row: id, type, status,
  reason, scope, datasource or dataset, times, `queue_ms`, `run_ms`, rows,
  first line of the error, `cancellable`, `parent_id`.
- `GET /jobs/{id}` — the row with its detail (SQL, or nodes and problems).
- `POST /jobs/{id}/cancel`.
- `GET /requests?…&job_id=` — the request log, same paging.

Server-wide: `GET /status` — workers in use, warehouse connections open and
idle, cache bytes on disk, queued and running totals.

The existing run and sql-exec endpoints answer with the job's id and shape.
The upstream app moves to these routes; there are no aliases.

## Request log

The `requests` table records every request, including the ones that make no
job: hits, attaches, refusals, plan failures and plan-only calls.

| Column | |
|---|---|
| `id`, `received_at` | request id, returned in a response header |
| `org_uid`, `project_uid`, `branch` | scope |
| `kind` | `run`, `sql_exec`, `prep_run`, `plan`, `mcp:<tool>` |
| `outcome` | `hit`, `attached`, `started`, `refused_invalid`, `plan_failed`, `planned` |
| `job_id` | the job it started or joined |
| `plan_ms`, `wait_ms`, `total_ms`, `http_status` | |
| `error` | first line, on failure |
| `body` | the spec or SQL, kept only for `refused_invalid` and `plan_failed` |

Rows go to a bounded channel and are written in batches about once a
second, off the request path. On overflow rows are dropped and counted (the
count is in `/status`); a crash can lose the last batch.

## Hot paths

- The state lock covers only in-process bookkeeping, never a database call.
- Waiters wait on a per-job notifier, with a 1 s fallback read.
- Disk use is a running byte count; the directory is walked only by the
  sweep.

## Phases

Each ships on its own, on this branch or its successors.

| Phase | What | Proved by |
|---|---|---|
| 0. Removals | The configuration removals above; refuse to start on clustered variables; docs. | `serve` tests: each variable refused, with the message; backup/restore gone. |
| 1. Store and state machine | `jobs.db` with migrations; `jobs`, `results`, `prep_runs`; per-transition methods with fencing; reasons; attach excludes dirty; prep moved onto `jobs`. | A contract suite: finish after a cancel keeps `cancelled`; a stale `attempts` write loses; a submit after an invalidation starts a new job; prep `held` maps to `failed/held`. |
| 2. Scheduler | Claim from the table; deadlines including queue time; `ZSQL_PREP_TIMEOUT`; `max_concurrent_queries` and template; per-dataset prep queue; startup recovery; `job_secrets`; SIGTERM drain; no queue limit. | Kill the server mid-queue and restart: queued jobs run once; expired ones end `failed/timeout`; the cap is never exceeded; a job with a request credential survives. |
| 2b. Prep resume | `prep_steps`; file-backed DuckDB session; resume on restart and on resend; two-attempt guard. | Kill the server at each step of a graph: the job resumes at that step and its output equals an uninterrupted run's; a changed input starts over. |
| 3. Cancel | Pre-send check, running-statement cancel per adapter, 202, prep cascade. | Per adapter against the compose sources: a long statement ends in the warehouse within a tick. |
| 4. API and request log | Jobs list, summary, detail, cancel; `requests` and its route; `/status`; request ids; retention sweep. | Each outcome produces one request row; paging is stable while jobs arrive; retention removes old rows only. |
| 5. Hot paths | Notifier, lock scope, byte counter. | 1,000 waiters on one job make a bounded number of reads. |

Goldens are never edited; any change to a published record shape is checked
against them first.

## As built

Every phase above is in, each a commit of its own, with its tests. Where
the build differs from the plan:

- **The Postgres registry keeps its old contract.** `zsql_exec::Postgres`
  and its `Registry` trait are as they were, with their own test; the run
  engine no longer runs on them. Clustered mode puts the same tables and
  moves into Postgres; the old two-node test went with the engine it
  tested. The object store still works under the engine, unconfigured.
- **The queue limit went with the queue** (phase 2, not phase 0):
  `ZSQL_QUEUE_MAX` is no longer read.
- **Claims.** A server with nothing to open another's job (no resolver)
  claims only the jobs it took the request for; the server always has
  one, from its models and the sealed connection.
- **A stop** queues again a semantic run it was running, as a restart
  would, rather than ending it lost; a `sql` run is lost.
- **Cancel in the warehouse**, by transport: DuckDB's and SQLite's
  interrupt; Postgres's cancel request (bounded to ten seconds); MySQL's
  `KILL QUERY` from a connection of its own; SQL Server by dropping the
  connection, which ends the batch; ClickHouse's `KILL QUERY` and Druid's
  `DELETE` by the statement's query id; Snowflake, Databricks, BigQuery,
  Athena, Trino and ADBC through the cancel each already sent at its
  timeout, from the loop that waits. A cancel is sent on a thread of its
  own. Live tests cover Postgres, MySQL, SQL Server, ClickHouse and Trino;
  the cloud warehouses' paths are the ones their timeouts already used.
- **Prep.** A run's record and request are in `prep_runs`; `held` is
  `failed/held`. A dataset busy with a run queues the next. Pulls resume
  from their snapshots; nodes resume from a DuckDB session kept in a
  file, when the run reads the same plans and snapshots, and start over
  when a snapshot it read is gone or a resumed attempt fails. A resend
  counts its attempts afresh and gets a new deadline. A worker in the
  server takes runs up, `ZSQL_PREP_AT_ONCE` (4) at a time; failed runs'
  sessions are swept every ten minutes.
- **The request log** is a file of its own, `.cache/requests.db`, so
  writing it never holds up a claim. It keeps `total_ms`, not `plan_ms`
  and `wait_ms`, and links a request to its job by `job_id`; the
  `jobs.request_id` column was dropped. A body is kept only for a 400 or
  422, connection and secrets stripped, cut to 4 KB. Each request is also
  one `zsql::request` log line. Outcomes: `hit`, `attached`, `started`,
  `queued`, `answered`, `planned`, `refused_busy`, `refused_invalid`,
  `plan_failed`, `error`.
- **Columns.** `queue_ms` and `run_ms` are worked out from the times,
  not stored; `result_bytes` is stored. There is no `heartbeat_at`: a
  single server finds what it left running when it starts, and a lease
  is clustered mode's to add.
- **Running deadlines.** A job's warehouse timeout is what is left of
  its deadline when it starts, and the beat holds it there besides: one
  past its deadline is stopped and ends `failed/timeout`, whatever its
  transport did, and rows that come after are not its answer.
- **Nothing is left running.** A job recorded running on this server
  that no worker holds is ended after a minute, statement or prep run,
  and every way a prep take-up fails ends its job.
- **The job store** writes on one connection and reads on another.
- **Waiting** is on a notifier per job, read once a second besides; the
  disk check is a running count, set again whenever the results are
  walked.

## Later

- A read pool and leaner queries for a large backlog (the claim counts
  running jobs per queued row; the summary scans).
- **`zsql jobs`** in the CLI (list, show, cancel).
- **Deployed credentials** move into the encrypted store under the same key.
- **Clustered mode, a paid upgrade.** The same tables in Postgres with the
  same migrations; `ZSQL_DB` and `ZSQL_OBJECT_STORE` return; a `zsql_nodes`
  membership table with leases; one live node free, more licensed; a
  `zsql-cluster` crate for the license, cross-node wake and cluster caps;
  shared deploys and credentials; dataset backup and restore; Prometheus
  `/metrics`; rolling upgrades. `docs/clustering.md` and
  `docs/run-queue.md` hold the earlier thinking.
- A per-project queued cap, if a looping client ever floods a datasource.

## Not changing

- Record before run; a failed job is not a failed request.
- Thread per running job and the blocking `Source` trait.
- The result format (`docs/cache-format.md`).
- The cache key's scope for deployed credentials.
- `zsql run` on the command line: not a server, needs none of this.
