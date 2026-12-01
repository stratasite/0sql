# The run queue in the database

> **Status 2026-12-01:** `ZSQL_DB` and `ZSQL_OBJECT_STORE` are switched off; a
> server set up with them refuses to start. Single-server work follows
> `docs/run-lifecycle.md`; this document is kept for clustered mode, a
> later upgrade.

Status: a plan, not built. Written 2026-11-30 for later.

Today a run is queued in the memory of the node that took the request,
and only that node's workers run it. With `ZSQL_DB` set, Postgres holds
the records of runs but not the queue. This is what moving the queue
into the database would take, and what it would give.

## What is there now

`Runs::submit` (`crates/exec/src/runs.rs`) answers from a stored result,
attaches to an identical run in flight, or writes a `queued` record and
pushes a `Job` onto `state.queue`, a `VecDeque` in this process. A
`zsql-run` thread is started when more jobs wait than workers idle, up
to `ZSQL_CONCURRENT_RUNS`; it pops the job, runs it and writes the
record back. A worker idle for thirty seconds ends.

What the database does today:

- A result any node made is found by any node (`registry.cached`), and
  answers where its rows can be read.
- A unique index on `cache_key` among queued and running records keeps
  two nodes from running one question: the second insert attaches.
- The 10-second beat marks the runs a node holds as alive (`touch`);
  any node ends a run nobody has marked for six beats
  (`fail_abandoned`), and a node that starts ends its own unfinished
  runs (`fail_unfinished`).

What follows (`docs/clustering.md`, Runs):

- An idle node never takes work from a busy one.
- A node that dies takes its queue with it: the runs are failed, not
  run elsewhere, and their callers must ask again.
- A cancel reaches only the node asked (see Cancelling below).
- Seats and the queue are per node; nothing caps what the warehouse
  sees across nodes.

## Why a job cannot simply move

A queued `Job` carries an `Opener`: a closure holding the connection
settings and the decrypted secrets, built from the receiving node's
deploy. It cannot be written to a table. A node that claims a row has
to build the connection itself, and three things stand in the way:

1. **Deploys are per node.** The model and the credential are on the
   node that received the deploy. Another node may lack the branch or
   hold an older version.
2. **Secrets a request sends** are part of the job and cannot sit in a
   table in the clear.
3. **Rows without an object store** are on the disk of the node that
   ran the statement; another node cannot serve them.

So which node may run which job is the real design. The queue itself
is small.

## The design

**The table is the queue.** `zsql_results` rows with
`status = 'queued'` already are one. Add:

| column | what |
|---|---|
| `deploy_digest` | the version of the model and credential the statement was planned against |
| `pinned_to` | a hostname, when only the receiving node may run it |
| `connection` | jsonb: the request's settings that are not secrets (schema, warehouse, role, ...) |
| `attempts` | how many times a claim has started it |

and a partial index on `(queued_at) WHERE status = 'queued'`.

**A claim.** An idle worker takes the oldest job it is able to run:

```sql
UPDATE zsql_results
   SET status = 'running', hostname = $me, started_at = now(), attempts = attempts + 1
 WHERE id = (
   SELECT id FROM zsql_results
    WHERE status = 'queued'
      AND (pinned_to IS NULL OR pinned_to = $me)
      AND (org_uid, project_uid, branch, deploy_digest) IN (<what this node has deployed>)
    ORDER BY queued_at
    FOR UPDATE SKIP LOCKED
    LIMIT 1)
RETURNING *;
```

The claiming node builds the opener from its own deploy and the row's
`connection`: what `connection_of` does at submit today, done at claim
time instead.

**Pinned to the receiving node** when:

- the request sent secrets of its own;
- the datasource is a file (DuckDB, SQLite), which is one machine's;
- there is no object store, so the result can only be read where it
  was made.

A pinned job still gains from the table: it is visible, cancellable
from any node, and counted against the cluster's limits.

**Waking workers.** `LISTEN`/`NOTIFY` on a channel per insert, with a
poll every second or so as a fallback for a missed notification. A
second channel for a run ending fixes "a wait on another node does not
hear the end" in `docs/clustering.md`: a request attached to another
node's run is woken when it ends instead of waiting out its time.

**Limits.**

- `ZSQL_CONCURRENT_RUNS` stays per node, as the number of worker
  threads.
- `ZSQL_QUEUE_MAX` becomes a count over the cluster (queued rows).
- A per-datasource cap becomes possible: the claim skips a datasource
  that already has N rows `running`. This is what keeps one slow
  warehouse, or a burst of long queries, from taking every seat.

**A node that dies.** Its `running` rows are failed after six missed
beats, as now. Its `queued` rows are untouched: they belong to the
cluster, and another node claims them. A read cut off mid-run could be
put back in the queue under a limit on `attempts`; a statement that may
write (`sql-exec`) never is.

**One node, no database.** The in-memory `VecDeque` stays. The queue
becomes a trait with two implementations, as `Registry` already is.

## Cancelling

`cancelled_at` already exists on every record. It becomes the request
to stop, not only the record that a run stopped:

- **Queued:** any node runs
  `UPDATE ... SET status = 'cancelled', cancelled_at = now() WHERE id = $1 AND status = 'queued'`.
  Atomic; a job claimed a moment earlier is then running, below.
- **Running:** any node sets `cancelled_at = now()` and leaves `status`
  alone. `cancelled_at` set with `status = 'running'` reads as
  *cancelling*. The beat's `touch` gains `RETURNING id, cancelled_at`,
  and the holding node raises the run's flag; a cancel lands within a
  beat from any node, with no extra query.
- **`save` must not clear it.** It writes every column from the
  worker's copy, which holds no `cancelled_at`. The update needs
  `cancelled_at = COALESCE(zsql_results.cancelled_at, $10)`. The
  records on local disk need the same rule.

Separately, and needed with or without the queue: the flag today is
read only when rows reach the sink, so a statement still computing is
not stopped until its first rows or its `query_timeout`. Adapters need
the cancel handle: `Source::stream` takes it, polling transports
(Snowflake, Databricks, Athena, BigQuery, Trino) check it each poll and
send the warehouse's own cancel, and native ones get a watcher that
fires theirs (Postgres `CancelToken`, MySQL and ClickHouse
`KILL QUERY`, DuckDB's interrupt handle, ADBC `cancel`). Most already
have that call for their timeout.

`DELETE /results/{id}` answers `202` and `cancelling` until the run has
stopped.

Open: an identical request attaches to a run in flight, so one caller's
cancel stops the answer for every caller attached. Either count the
callers and stop the statement when the last one cancels, or keep a
cancel as the end of the run for all of them.

## Order

0. **Cancel:** `cancelled_at` as the signal, the COALESCE on save, the
   cancel handle in the adapters, `cancelling` in the answer.
   Independent of the rest.
1. **The queue in the database**, for jobs any node with the same
   `deploy_digest` can run; pinned otherwise. This covers a cluster
   whose CI deploys every branch to every node. Touches `runs.rs`,
   `registry.rs`, `postgres.rs`, and `exec.rs` for building the
   connection at claim time. Gives: work shared across nodes, queued
   work that survives a node, cancel from any node, cluster-wide and
   per-datasource limits.
2. **Shared deploys:** nodes load the model from the object store, with
   the credentials encrypted under a key every node holds. Then only
   request secrets and files are pinned. This is the open deploy
   question in `docs/clustering.md`, and the largest piece.

Step 1 does not need step 2, but it does need `deploy_digest`: without
it a node holding an older deploy runs a statement planned against a
newer model.
