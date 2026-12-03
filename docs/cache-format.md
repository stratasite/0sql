# The cache format: what a response sends, kept as it is sent

November 2026, branch `cache-format-bench`. Replaces phase 2 of
`docs/exec-layer.md` (results stored as Arrow).

## Why

What matters for a stored result is how fast its rows get to whoever
asked. Nothing upstream reads Arrow: the answer goes out as JSON, and
an export as CSV. Today every hit reads the Arrow file, converts each
value to a `serde_json::Value`, and serializes the lot, which is most
of the time a hit takes. The system before this one kept CSV, sent it
as it was, and was fast for that reason.

So a stored result becomes the bytes a response sends: JSON lines,
gzipped, in gzip members of a fixed number of rows, with an index of
where each member starts. A hit sends members as they lie on disk.

Nothing has to stay compatible. Cubes are a separate system
(`docs/exec.md`), so the cache does not need to be one. Filtering and
pivoting a cached result without the warehouse may come later; see
the last section.

## Measured

`crates/exec/examples/cache_bench.rs`, on a synthetic result shaped
like a BI one (three text dimensions, one with commas and quotes in
it, a date, two counts, a decimal, a float with 5% nulls), on one
12-thread machine with the files in the page cache. The times are
server-side work only: the bytes ready to send, with nothing on a
network.

```
cargo run --release -p zsql-exec --example cache_bench [rows...]
```

A hit, 1M rows (time to produce the body · bytes to send):

| | today: Arrow → JSON | JSONL members, sent gzipped | JSONL, unpacked, sent plain |
|---|---|---|---|
| first page of 1000 | 2.6 ms · 0.13 MB | 0.01 ms · 0.03 MB | 0.4 ms · 0.13 MB |
| page of 1000 at 90% | 92 ms · 0.13 MB | 1.4 ms · 0.03 MB | 0.7 ms · 0.13 MB |
| whole result | 2,181 ms · 132 MB | 15 ms · 33 MB | 471 ms · 132 MB |

Writing it, 1M rows: Arrow IPC with LZ4 takes 254 ms and 46 MB on disk;
JSONL in 1000-row members at gzip level 1 takes 3.1 s and 33 MB. Level 6
takes twice as long and saves another 6 MB. Members of 10,000 rows are
no smaller than members of 1000, and they make the first page cost
3.4 ms, because the page has to be cut out of a member and packed
again.

CSV export, 1M rows, gzip level 1: 1.97 s from Arrow on one thread;
3.45 s from JSONL on one thread; 0.37 s from JSONL on twelve, one member
to each thread at a time. Plain, without gzip: 0.71 s, 1.95 s and 0.20 s.

## The decisions

1. **The rows are `rows.jsonl.gz`.** Each line is one row as a JSON
   array, written by `zsql_exec::json`, the same values a response has
   always had. The file is a series of gzip members of 1000 rows each
   (the last may be shorter), at level 1. Concatenated gzip members are
   one gzip file, so `zcat` reads it whole.
2. **Each result also has `rows.json`, its layout:** the Arrow schema
   the rows were read as, with its field metadata (a decimal marked to
   print trimmed keeps its mark), the row count, and each member's byte
   offset, byte length and row count. It is written after the rows,
   inside the same temporary directory, so the rename makes the two
   appear together. On the object store it goes beside the rows, under
   `cache/<id>/`, and is uploaded after them.
3. **A JSON page is spliced, not rebuilt.** The members that cover the
   page are unpacked, the page's lines are cut out, and they are joined
   with commas into the envelope's `rows` array as text. No `Value` is
   built for a row. The members before the page are skipped by the
   index and never read.
4. **NDJSON sends the whole result as it lies.** Asking with
   `Accept: application/x-ndjson` gets the record as the first line
   (everything the JSON answer has but the rows), then every row, one
   line each. With `Accept-Encoding: gzip`, the first line goes out as
   a small gzip member of its own and the rows' members follow as they
   are on disk, under `Content-Encoding: gzip`.
5. **CSV is an export, made on demand.** Asking with
   `Accept: text/csv` gets a header line and every row, converted one
   member at a time on as many threads as there are cores, and joined
   in order. It is gzipped at level 1 when the request accepts gzip.
   A null is an empty field. A string is quoted when it has a comma, a
   quote or a line break in it. Anything else is the text its JSON
   value has.
6. **Arrow goes out of the answer.** `Accept:
   application/vnd.apache.arrow.stream` is no longer served. Asked for
   alone, it is refused with 406, so a client that read a whole result
   as Arrow is never handed one page of JSON in its place. Beside
   another type, the other is answered. `Accept` is read by quality,
   `q=0` refusing a type, and so is `Accept-Encoding`; every answer
   says `Vary`. `zsql_exec::arrow_stream` and `each_batch` go.
7. **Typed rows are read back by the schema.** Data prep (a model part
   in a blend, a query pulled into a dataset) and the command line need
   Arrow batches, not text. They get the batches decoded from the lines
   by the layout's schema, a group of members per thread:
   - integers, floats, booleans and text become their own types, and a
     float JSON could not say (`"NaN"`, `"inf"`) becomes that float;
   - a decimal of any width, date, time or timestamp is parsed from its
     text by Arrow's own cast, which refuses anything it cannot parse
     exactly; a dictionary of text is cast back into one;
   - an infinite date or timestamp, the largest value its type holds or
     the smallest (DuckDB's and Postgres's `infinity`), is written as
     `infinity` or `-infinity` and read back as the largest value and its
     negation, DuckDB's own. Any other value Arrow's formatter cannot
     print is written as `null`, never as the formatter's error;
   - a column that comes back as text keeps its field's metadata;
   - everything else, lists, structs, binary, intervals and durations
     included, comes back as `Utf8`: the text it was sent as, or a
     nested value's JSON.
   This is slower than reading Arrow. About 1.5 s of parsing per
   million rows on one thread, divided across the cores. It is paid
   only by the readers that need types, not by a response.
8. **A result in an old format is not a result.** A manifest whose
   `rows_format` is not this build's, or a record whose object-store
   key is not a `rows.jsonl.gz`, is a miss. The question runs again and
   the new result replaces the old. The manifest goes to format 3,
   with `rows_format: "jsonl.gz-members"`. The reader for the gzipped
   JSON lines that builds before 0.7 wrote is removed. An old result is
   not listed by `zsql results`. Its record's rows are not found, with
   a message that says why. The sweep clears its directory away, and
   until then it counts against the disk like any other.
9. **A result opened is read to its end.** The rows file is opened once,
   with the layout, and checked against it. Every read of a page or a
   whole result goes through that handle, so one evicted, swept or
   replaced while it streams is still the one that was opened.

## What it costs

- **Writes cost more than Arrow's did.** On one thread they were 3.1 s
  per million rows against 0.25 s. So a member is turned into JSON and
  compressed on a pool of worker threads, one for the process and a
  thread a core, while the next rows arrive. The writer hands a
  member's rows over as slices of the batches, nothing copied, keeps
  two members a thread in flight at most, and puts finished members in
  the file in order. End to end on TPC-DS at scale 1, 2,880,404 rows
  from DuckDB: a cold run took 2.74 s with one thread and 0.93 s with
  the pool, on twelve threads. DuckDB alone answers the statement in
  about 0.26 s.
- **Typed readers pay a parse**, as in decision 7.
- **Lists and structs lose their types** to typed readers. A BigQuery
  result read through ADBC with a `List` column goes back to prep as
  its JSON text. Nothing reads one as a list today.
- **No Arrow for a client.** Nothing upstream wants it.

## Filtering and pivoting a cached result, later

When the cache should answer a filter or a sort without the warehouse,
the members are already a unit of parallel work. A result small enough
to page through is small enough to filter in the client, as before.
One too big for that can be decoded into DuckDB on first use. That is
the place for a columnar copy, made when someone asks for it.

Rolling a cached result up to a coarser grain is a planner question,
not a format question. Sums and counts roll up. An average rolls up
only if its sum and count were kept. A distinct count, a median or a
ratio cannot be rebuilt from the cached rows at all. The manifest
would have to say, column by column, which it is.

## Phases

1. The store, the layout, the object store, the readers, the JSON
   splice, NDJSON, CSV, Arrow removed. Covered by `bin/ci`.
2. Members packed on a pool of worker threads as they fill. Done; see
   "What it costs".
3. Not planned: answering the first page before the write ends. It
   helps one page, not a whole result or an export, and it needs a
   result that is partly written to be one that every reader, attached
   request and node understands. Worth it only if a slow warehouse,
   not the write, is what makes a first page late.
