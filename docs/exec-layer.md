# The execution layer: transports, typed results, tokens

A plan, started 2026-11-23 on branch `exec-layer`. It prepares the
ground an execution service will stand on, in three phases, and stops
before the service itself: what that service is and does is the next
discussion, and `docs/exec.md` is the earlier survey of it.

Nothing here adds a key to `datasources.yml`. Each warehouse has one
best way in and the code picks it.

Phases are the checklist; tick them off here.

## What each warehouse is reached by

| Datasource | Transport | Result types |
|---|---|---|
| Snowflake | ADBC driver when installed, SQL REST API otherwise | Arrow from the driver; text over REST |
| BigQuery | ADBC driver when installed, REST otherwise | Arrow from the driver; text over REST |
| DuckDB | in this process | Arrow, the engine's own |
| Postgres, Redshift | wire protocol (`tokio-postgres`) | text |
| MySQL | wire protocol (`mysql_async`) | text |
| SQL Server | TDS (`tiberius`) | text |
| SQLite | in this process (`rusqlite`) | text |
| ClickHouse, Databricks, Trino, Athena, Druid | their HTTP APIs | text |

"Text" means every column is `Utf8`: the truth about what that transport
is told today. Giving those transports their types is work this plan
leaves open, listed at the end.

### Why ADBC for two and not the rest

Researched 2026-11-23 against ADBC release 25 (26 October 2026) and the
ADBC Driver Foundry's registry.

- **Snowflake (driver 1.16.0) and BigQuery (1.15.0)** are Apache-2.0,
  open source, past 1.0, and replace the two weakest transports here:
  JSON strings, a page at a time.
- **Redshift (1.9.0) and SQL Server (1.8.0)** are mature and bring
  logins this crate lacks (IAM and serverless; Entra ID). They are also
  closed source, binaries under Columnar's Permissive Binary License,
  with only an issue tracker public. Loading one hands a warehouse
  credential to code nobody here can read. **[OWNER]** to decide; they
  stay native until then.
- **PostgreSQL (1.13.0)** is stable but reads `NUMERIC` as a string and
  is reported slow to connect; the native transport stays.
- **Databricks (0.4.0), ClickHouse (0.1.2), Trino and MySQL (0.8.0),
  Druid (alpha)** are early. Databricks and ClickHouse can return Arrow
  over the HTTP transports already here, which is the better route.
- **Athena** has no driver.

### What an ADBC driver costs

A driver is a shared library, written in Go for these two: 65 MB for
Snowflake, 54 MB for BigQuery. Two consequences.

It is not bundled. `dbc install snowflake` puts it where every ADBC
driver manager looks (`ADBC_DRIVER_PATH`, `~/.config/adbc/drivers`,
`/etc/adbc/drivers`), and it is used when it is there. The search never
takes a relative path, so a project directory cannot supply the library
that is handed the credentials.

A static musl binary cannot load a library, and through 0.7.0 the Linux
releases were static musl, so a released Linux `zsql` always used REST
for these two. Since 2026-11-25 the Linux releases are dynamic glibc
builds (`docs/releasing.md`, `docs/linux-build.md`) and load a driver
as the macOS ones do. A build for a musl target still compiles, without
this module.

### Text reads stay on REST

The catalog and sampled values are read as text, over REST, whether or
not a driver is installed. A sampled value is a string a consumer
matches against; it must not be spelled one way on a machine with the
driver and another way without.

## Phases

- [x] **Phase 0 — the result contract.** `zsql_datasource::Batches`: a
  schema and Arrow record batches. `Source::batches` beside
  `Source::query`, defaulting to the text read as `Utf8` columns, so
  every adapter answers it. `Source::transport` says `native`, `rest`
  or `adbc`. DuckDB hands over its own batches.
- [ ] **Phase 1 — ADBC for Snowflake and BigQuery.** `crates/datasource/src/adbc.rs`:
  the driver loaded on first use, the REST transport's credentials
  mapped to driver options, the row cap and the statement timeout kept.
  The statement runs on its own thread; at the timeout the caller is
  answered whether or not the driver can cancel, and told which. The
  SQLite driver cannot (found 2026-11-23, when a test waiting on its
  cancellation never returned). Written and
  unit-tested. Run on 2026-11-23 against the real drivers without an
  account: typed batches through the SQLite driver; the Snowflake
  driver took every option and reached its login request for all five
  logins; the BigQuery driver took its options and stopped at the
  missing credentials; all three loaded into one process. Run against
  a BigQuery account the same day: the driver logged in with the key
  file and ran the statement, then could not read the result, because
  its reader uses the Storage Read API and the account lacked
  `bigquery.readsessions.create` (`roles/bigquery.readSessionUser`).
  REST needs no such permission, so a datasource that answered before
  the driver was installed would have stopped answering. `WithAdbc`
  now gives the driver up for the connection on that error, reads over
  REST and says so in its warnings; the first statement runs twice.
  Run against that account on 2026-11-23, with the driver installed
  and the role missing: the statement answered over REST, the
  transport read `rest`, the warning named the permission and the
  role, and a second statement went straight to REST.
  With the role granted, the same day: the driver read through the
  Storage Read API and every type arrived as itself (`Int64`,
  `Decimal128(38, 9)` for NUMERIC, `Decimal256(76, 38)` for BIGNUMERIC,
  `Date32`, `Timestamp(µs, "UTC")`, `Time64`, `List`, `Struct`), where
  REST gives a TIMESTAMP as `1.767323045123456E9` and an array as its
  JSON wrapper. A first statement took 2.5 s and 1,000 rows of a table
  2.3 s; the row cap refused; a statement past a 3 s timeout was
  cancelled by the driver in 3.25 s. One fault found and fixed: a
  timestamp labeled `UTC` could not be printed without a time zone
  database, so it is printed at offset `+00:00`, as `...Z`.
  BigQuery's NUMERIC is nine decimal places whatever the column, so
  through the driver `12.5` arrived as `12.500000000`. A driver whose
  scale is nominal marks its decimal columns, and a marked column
  prints without trailing zeros, as REST spells it; the mark is field
  metadata and is stored with the result. Decimals inside a struct or
  a list are not trimmed.
  **Still unknown**: everything about a Snowflake account.
- [x] **Phase 2 — results stored as Arrow.** A stored result is
  `rows.arrow`, an Arrow IPC file, LZ4-compressed; manifest format 2
  records the transport and each column's Arrow type. Results written
  before are still read. **Replaced** in November 2026 by
  `docs/cache-format.md`: a result is kept as gzipped JSON lines, the
  bytes a response sends, with its Arrow schema beside them; manifest
  format 3; an Arrow result is a miss.
- [x] **Phase 3 — an OAuth token as the credential.**
  `Secrets::oauth_token`, taken by Snowflake, BigQuery, Databricks,
  Trino and SQL Server; `takes_oauth_token(adapter)` says which. Whoever
  hands the token over keeps it fresh: nothing here refreshes one, and a
  connection lives no longer than its token.

## Running the driver tests

Three tests in `crates/datasource/src/adbc.rs` load real drivers and are
ignored by default. They need no account: two run statements through
the SQLite driver, and one opens the Snowflake and BigQuery drivers
with fake values to check that every option sent is one the driver
knows.

```
dbc install sqlite snowflake bigquery
cargo test -p zsql-datasource adbc::tests -- --ignored --nocapture
```

Neither `bin/ci` nor the workflow runs them: the Sources step skips
`adbc::tests`, because nothing there installs a driver. Until a step
does, a green run says nothing about the driver path.

## Must do, later

### The command line, set aside on 2026-11-23

The command line's side of this is deferred as a whole; the server
side comes first. All of it is logged as stratasite/0sql#41, with what
was decided on 2026-11-24. What is owed to it:

- **ADBC on the Linux release. Done, 2026-11-25, the other way.** The
  intended route was a separate, dynamically linked executor the
  command line hands a query to, not a dynamic `zsql`. That was
  reversed: the Linux release is a dynamic glibc `zsql`
  (`docs/linux-build.md`).
- **Installing a driver without a second tool.** Today a driver arrives
  by `dbc install`, Columnar's tool, which the user has to install
  first. `zsql` should fetch the package itself, check its signature
  and write the manifest. How the signature is verified has not been
  looked at.
- **One datasource, two result shapes.** The same `zsql run` stores
  typed columns on a Mac with the driver and `Utf8` columns on Linux.
  The manifest says which transport ran; nothing reconciles them.
- **The OAuth flow, typed output**: the two entries below that name
  the command line.

### The rest

- **Go inside the server, tested properly.** The Snowflake and BigQuery
  drivers are Go libraries, and a server that runs queries loads them
  into a process that lives for weeks. Before a driver is trusted
  there: what a panic or a crash inside one does to the server; how its
  memory grows over many statements, since the Go heap is outside
  anything Rust accounts for; and whether the Go runtime's signal
  handlers leave the server's graceful stop on SIGTERM and its ignoring
  of SIGPIPE as they are. None of this has been run. Until it has, a
  server should be able to keep to REST (`ZSQL_ADBC=off`).
- **The command line's OAuth flow.** `oauth_token` is read from
  `.zsql` and `ZSQL_DS_<UID>_OAUTH_TOKEN` like any secret, which is
  enough to test with. Obtaining one, a browser or device flow and a
  refresh, is not built.
- **The principal in the cache key.** With a token per end user, two
  users of one datasource see different rows. `Connector::identity`
  must name the principal, or one user's result answers another's
  question. The command line's identity does not include a token today
  (`crates/cli/src/run.rs` says so); a server's connector must, from
  what its upstream tells it.
- **A live run of phase 1 against Snowflake**: PAT, key-pair and OAuth
  logins through the driver; that the timeout cancels a running
  statement; what `NUMBER` and timestamps arrive as. BigQuery's run is
  recorded under phase 1.
- **Types from the text transports.** Postgres, MySQL, SQL Server,
  SQLite, Trino and Athena know their column types and discard them;
  ClickHouse and Databricks can answer in Arrow outright.
- **Typed output.** `zsql run --format json` prints every value as a
  string, as it always has. With types on hand a number could be a
  number; that changes a published format and is its own decision.
- **Streaming.** `Batches` is a whole result under a row cap. A result
  larger than memory needs the batches as a stream, which is the
  execution service's shape and is designed with it.
