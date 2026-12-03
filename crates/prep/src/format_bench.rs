//! An experiment, not a test: how a dataset's rows file performs kept as
//! Arrow IPC (as results are kept, and datasets were) and as Parquet (as
//! datasets are), at the operations data prep does with one. Ignored; run it with
//!
//! ```text
//! cargo test -p zsql-prep --release format_bench -- --ignored --nocapture
//! ```
//!
//! `ZSQL_FMT_BENCH_ROWS` is a comma-separated list of sizes (1,000,000
//! by default). Each operation is timed warm (the file in the page cache)
//! and, for the reads, cold too: the file's pages are dropped with
//! `posix_fadvise` first, so the read comes from the disk.
//!
//! The operations, each as data prep does it or would:
//! - **write**: batches to a file, synced, as `store::write_rows` does.
//! - **read all**: the file to batches, as a graph input or a blend is read.
//! - **page**: 100 rows at the middle and at the end, as the grid asks,
//!   with no sort or filter: read straight from the file.
//! - **view**: a filtered, sorted page and its count, as the grid asks
//!   with a sort or filter: today the whole file is read, appended into
//!   the engine and queried. For Parquet also the engine reading the file
//!   in place. The bench allows the directory for that; the store's
//!   sessions instead read their inputs before external access goes off.
//! - **load**: the file into an engine table, as a graph's input is.

use crate::engine::{Bound, Engine, EngineLimits};
use crate::schema::ColumnType;
use arrow_array::RecordBatch;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use zsql_datasource::Batches;

use parquet::arrow::arrow_reader::{ArrowReaderOptions, ParquetRecordBatchReaderBuilder};
use parquet::arrow::ArrowWriter;
use parquet::basic::{Compression, ZstdLevel};
use parquet::file::properties::WriterProperties;

#[derive(Clone, Copy)]
enum Fmt {
    Ipc(Option<arrow_ipc::CompressionType>),
    Parquet(Compression, usize),
}

impl Fmt {
    fn name(self) -> String {
        match self {
            Fmt::Ipc(None) => "arrow ipc, none".into(),
            Fmt::Ipc(Some(arrow_ipc::CompressionType::LZ4_FRAME)) => "arrow ipc, lz4 (today)".into(),
            Fmt::Ipc(Some(_)) => "arrow ipc, zstd".into(),
            Fmt::Parquet(c, rg) => {
                let c = match c {
                    Compression::UNCOMPRESSED => "none".to_string(),
                    Compression::SNAPPY => "snappy".into(),
                    Compression::LZ4_RAW => "lz4".into(),
                    Compression::ZSTD(l) => format!("zstd {}", l.compression_level()),
                    other => format!("{other:?}"),
                };
                format!("parquet, {c}, rg {}k", rg / 1024)
            }
        }
    }
    fn is_parquet(self) -> bool {
        matches!(self, Fmt::Parquet(..))
    }
}

fn formats() -> [Fmt; 8] {
    [
        Fmt::Ipc(Some(arrow_ipc::CompressionType::LZ4_FRAME)),
        Fmt::Ipc(None),
        Fmt::Ipc(Some(arrow_ipc::CompressionType::ZSTD)),
        Fmt::Parquet(Compression::SNAPPY, 1024 * 1024),
        Fmt::Parquet(Compression::LZ4_RAW, 1024 * 1024),
        Fmt::Parquet(Compression::ZSTD(ZstdLevel::try_new(1).unwrap()), 1024 * 1024),
        Fmt::Parquet(Compression::ZSTD(ZstdLevel::try_new(1).unwrap()), 120 * 1024),
        Fmt::Parquet(Compression::ZSTD(ZstdLevel::try_new(3).unwrap()), 1024 * 1024),
    ]
}

/// The columns, as an output has them: every type a step makes but
/// boolean, low- and high-cardinality text among them.
const COLUMNS: &[(&str, ColumnType)] = &[
    ("id", ColumnType::Integer),
    ("region", ColumnType::Text),
    ("store", ColumnType::Integer),
    ("day", ColumnType::Date),
    ("amount", ColumnType::Decimal(2)),
    ("qty", ColumnType::Integer),
    ("note", ColumnType::Text),
    ("city", ColumnType::Text),
    ("email", ColumnType::Text),
    ("at", ColumnType::Timestamp),
    ("score", ColumnType::Double),
];

const VIEW: &str = "WHERE qty > 10 AND region <> 'anz' ORDER BY amount DESC, id";

fn engine(dir: &Path) -> Engine {
    // What a server has by default: ZSQL_PREP_MEMORY and ZSQL_PREP_THREADS.
    let limits = EngineLimits { memory: "1GB".into(), threads: 2, spill: dir.join("spill"), job: Duration::from_secs(600) };
    Engine::new(limits, Bound { rows: 100_000_000, bytes: 64 << 30 })
}

/// The rows, made by the engine so their batches are shaped as an
/// output's are.
fn rows(engine: &Engine, n: usize) -> Batches {
    let s = engine.session().unwrap();
    let sql = format!(
        "SELECT i::BIGINT AS id,
                ['emea','apac','amer','latam','anz'][i % 5 + 1] AS region,
                ((i * 7919) % 1000)::BIGINT AS store,
                (DATE '2025-01-01' + (i % 730)::INTEGER) AS day,
                (((i * 31) % 500000) / 100.0)::{amount} AS amount,
                ((i * 13) % 20)::BIGINT AS qty,
                ['', 'promo', 'returned', '', 'gift wrap', 'promo code SPRING'][(i // 3) % 6 + 1] AS note,
                'city ' || (i % 97) AS city,
                'user' || ((i * 2654435761) % 10000019) || '@example.com' AS email,
                (TIMESTAMP '2025-01-01' + to_seconds(i * 37)) AS at,
                (hash(i) % 1000000) / 1000.0 AS score
         FROM range({n}) t(i)",
        amount = ColumnType::Decimal(2).sql()
    );
    s.query(&sql).unwrap()
}

fn write(fmt: Fmt, path: &Path, rows: &Batches) -> u64 {
    let file = File::create(path).unwrap();
    match fmt {
        Fmt::Ipc(c) => {
            let options = arrow_ipc::writer::IpcWriteOptions::default().try_with_compression(c).unwrap();
            let mut w = arrow_ipc::writer::FileWriter::try_new_with_options(std::io::BufWriter::new(file), &rows.schema, options).unwrap();
            for b in &rows.batches {
                w.write(b).unwrap();
            }
            w.finish().unwrap();
        }
        Fmt::Parquet(c, rg) => {
            let props = WriterProperties::builder().set_compression(c).set_max_row_group_row_count(Some(rg)).build();
            let mut w = ArrowWriter::try_new(std::io::BufWriter::new(file), rows.schema.clone(), Some(props)).unwrap();
            for b in &rows.batches {
                w.write(b).unwrap();
            }
            w.close().unwrap();
        }
    }
    File::open(path).unwrap().sync_all().unwrap();
    std::fs::metadata(path).unwrap().len()
}

fn read_all(fmt: Fmt, path: &Path) -> Batches {
    match fmt {
        Fmt::Ipc(_) => crate::store::read_rows(path).unwrap(),
        Fmt::Parquet(..) => {
            let b = ParquetRecordBatchReaderBuilder::try_new(File::open(path).unwrap()).unwrap().with_batch_size(8192);
            let schema = b.schema().clone();
            let batches: Vec<RecordBatch> = b.build().unwrap().collect::<Result<_, _>>().unwrap();
            Batches { schema, batches }
        }
    }
}

fn page(fmt: Fmt, path: &Path, offset: usize, limit: usize) -> Batches {
    match fmt {
        Fmt::Ipc(_) => crate::store::read_rows_range(path, offset, limit).unwrap(),
        Fmt::Parquet(..) => {
            let options = ArrowReaderOptions::new().with_page_index_policy(parquet::file::metadata::PageIndexPolicy::Optional);
            let b = ParquetRecordBatchReaderBuilder::try_new_with_options(File::open(path).unwrap(), options)
                .unwrap()
                .with_offset(offset)
                .with_limit(limit)
                .with_batch_size(limit);
            let schema = b.schema().clone();
            let batches: Vec<RecordBatch> = b.build().unwrap().collect::<Result<_, _>>().unwrap();
            Batches { schema, batches }
        }
    }
}

fn typed() -> Vec<(String, ColumnType)> {
    COLUMNS.iter().map(|(n, t)| (n.to_string(), *t)).collect()
}

/// A filtered, sorted page and the count of the view, the way a page
/// with a view is made today: the rows appended into a session first.
fn view_appended(engine: &Engine, rows: &Batches) -> (u64, usize) {
    let s = engine.session().unwrap();
    s.load("v", &typed(), &rows.batches).unwrap();
    let count = s.count(&format!("SELECT count(*) FROM v {}", VIEW.split(" ORDER BY").next().unwrap())).unwrap();
    let page = s.query(&format!("SELECT * FROM v {VIEW} LIMIT 100")).unwrap();
    (count, page.num_rows())
}

/// A connection configured as a session is, external access off, but
/// allowed to read one directory: the engine reading a Parquet file in
/// place. `None` when this DuckDB will not have it.
fn in_place(dir: &Path) -> Result<duckdb::Connection, String> {
    let config = duckdb::Config::default()
        .enable_autoload_extension(false)
        .and_then(|c| c.max_memory("1GB"))
        .and_then(|c| c.threads(2))
        .and_then(|c| c.with("autoinstall_known_extensions", "false"))
        .map_err(|e| e.to_string())?;
    let conn = duckdb::Connection::open_in_memory_with_flags(config).map_err(|e| e.to_string())?;
    let allowed = format!("{}/", dir.display());
    conn.execute_batch(&format!(
        "SET allowed_directories = ['{allowed}']; SET enable_external_access = false; SET lock_configuration = true"
    ))
    .map_err(|e| e.to_string())?;
    Ok(conn)
}

fn view_in_place(conn: &duckdb::Connection, path: &Path) -> (u64, usize) {
    let from = format!("read_parquet('{}')", path.display());
    let count: u64 = conn
        .query_row(&format!("SELECT count(*) FROM {from} {}", VIEW.split(" ORDER BY").next().unwrap()), [], |r| r.get::<_, i64>(0))
        .unwrap() as u64;
    let mut stmt = conn.prepare(&format!("SELECT * FROM {from} {VIEW} LIMIT 100")).unwrap();
    let n = stmt.query_arrow([]).unwrap().map(|b| b.num_rows()).sum();
    (count, n)
}

fn load_in_place(conn: &duckdb::Connection, path: &Path) -> u64 {
    conn.execute_batch("DROP TABLE IF EXISTS t").unwrap();
    conn.execute_batch(&format!("CREATE TABLE t AS SELECT * FROM read_parquet('{}')", path.display())).unwrap();
    conn.query_row("SELECT count(*) FROM t", [], |r| r.get::<_, i64>(0)).unwrap() as u64
}

/// Drops a file's pages from the page cache, so the next read is the disk's.
fn evict(path: &Path) {
    use std::os::fd::AsRawFd;
    let f = File::open(path).unwrap();
    unsafe {
        libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
    }
}

/// The median of `reps` timings of `f`, in milliseconds; `cold` drops
/// the file from the page cache before each.
fn timed<T>(reps: usize, cold: Option<&Path>, mut f: impl FnMut() -> T) -> (f64, T) {
    let mut ms = Vec::with_capacity(reps);
    let mut last = None;
    for _ in 0..reps {
        if let Some(p) = cold {
            evict(p);
        }
        let t = Instant::now();
        let out = f();
        ms.push(t.elapsed().as_secs_f64() * 1e3);
        last = Some(out);
    }
    ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
    (ms[ms.len() / 2], last.unwrap())
}

fn first_id(b: &Batches) -> i64 {
    let c = b.batches.iter().find(|b| b.num_rows() > 0).unwrap().column(0);
    c.as_any().downcast_ref::<arrow_array::Int64Array>().unwrap().value(0)
}

#[test]
#[ignore]
fn format_bench() {
    let sizes: Vec<usize> = std::env::var("ZSQL_FMT_BENCH_ROWS")
        .ok()
        .map(|v| v.split(',').filter_map(|s| s.trim().replace('_', "").parse().ok()).collect())
        .unwrap_or_else(|| vec![1_000_000]);
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/format-bench");
    let dir: PathBuf = base.join(format!("{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let e = engine(&dir);
    let conn = in_place(&dir);
    if let Err(why) = &conn {
        eprintln!("the engine cannot read a file in place with external access off: {why}");
    }
    let mut report = Vec::new();

    for &n in &sizes {
        let t = Instant::now();
        let rows = rows(&e, n);
        eprintln!(
            "\n== {n} rows: {} batches, {:.0} MB in memory, made in {:.0} ms",
            rows.batches.len(),
            rows.batches.iter().map(|b| b.get_array_memory_size()).sum::<usize>() as f64 / 1e6,
            t.elapsed().as_secs_f64() * 1e3
        );
        eprintln!(
            "{:<28} {:>8} {:>7} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8}",
            "format", "MB", "write", "read", "read*", "pg mid", "pg mid*", "pg end", "pg end*", "view", "view†", "load",
        );
        let reps = if n > 2_000_000 { 3 } else { 5 };
        for fmt in formats() {
            let path = dir.join(format!(
                "{n}-{}.{}",
                fmt.name().replace([' ', ',', '(', ')'], ""),
                if fmt.is_parquet() { "parquet" } else { "arrow" }
            ));
            let (write_ms, bytes) = timed(reps, None, || write(fmt, &path, &rows));
            let (read_ms, all) = timed(reps, None, || read_all(fmt, &path));
            assert_eq!(all.num_rows(), n);
            let (read_cold, _) = timed(reps, Some(&path), || read_all(fmt, &path));
            let (mid, end) = (n / 2, n - 100);
            let (pm, p) = timed(reps, None, || page(fmt, &path, mid, 100));
            assert_eq!((p.num_rows(), first_id(&p)), (100, mid as i64), "{}", fmt.name());
            let (pm_cold, _) = timed(reps, Some(&path), || page(fmt, &path, mid, 100));
            let (pe, p) = timed(reps, None, || page(fmt, &path, end, 100));
            assert_eq!((p.num_rows(), first_id(&p)), (100, end as i64));
            let (pe_cold, _) = timed(reps, Some(&path), || page(fmt, &path, end, 100));
            // A view today: the file read whole, appended, queried.
            let (view_ms, (count, got)) = timed(reps, None, || view_appended(&e, &read_all(fmt, &path)));
            assert_eq!(got, 100);
            // A view by the engine reading the Parquet file in place.
            let view_place = match (&conn, fmt.is_parquet()) {
                (Ok(c), true) => {
                    let (ms, (c2, got)) = timed(reps, None, || view_in_place(c, &path));
                    assert_eq!((c2, got), (count, 100));
                    Some(ms)
                }
                _ => None,
            };
            // A graph's input: read and appended, or for Parquet, also
            // the engine reading it in place.
            let (load_ms, _) = timed(reps, None, || {
                let s = e.session().unwrap();
                s.load("t", &typed(), &read_all(fmt, &path).batches).unwrap();
                s.count("SELECT count(*) FROM t").unwrap()
            });
            let load_place = match (&conn, fmt.is_parquet()) {
                (Ok(c), true) => Some(timed(reps, None, || load_in_place(c, &path)).0),
                _ => None,
            };
            let opt = |v: Option<f64>| v.map_or("-".to_string(), |v| format!("{v:.0}"));
            eprintln!(
                "{:<28} {:>8.1} {:>7.0} {:>8.0} {:>8.0} {:>8.1} {:>8.1} {:>8.1} {:>8.1} {:>8.0} {:>8} {:>8}",
                fmt.name(),
                bytes as f64 / 1e6,
                write_ms,
                read_ms,
                read_cold,
                pm,
                pm_cold,
                pe,
                pe_cold,
                view_ms,
                opt(view_place),
                match load_place {
                    Some(p) => format!("{load_ms:.0}/{p:.0}"),
                    None => format!("{load_ms:.0}"),
                },
            );
            report.push(serde_json::json!({
                "rows": n, "format": fmt.name(), "bytes": bytes, "write_ms": write_ms,
                "read_ms": read_ms, "read_cold_ms": read_cold,
                "page_mid_ms": pm, "page_mid_cold_ms": pm_cold, "page_end_ms": pe, "page_end_cold_ms": pe_cold,
                "view_appended_ms": view_ms, "view_in_place_ms": view_place,
                "load_appended_ms": load_ms, "load_in_place_ms": load_place,
            }));
            let _ = std::fs::remove_file(&path);
        }
    }
    eprintln!(
        "\n* cold: the file dropped from the page cache first. † the engine reading the Parquet file in place. load: appended / in place."
    );
    let out = base.join("results.json");
    std::fs::write(&out, serde_json::to_string_pretty(&report).unwrap()).unwrap();
    eprintln!("results: {}", out.display());
    let _ = std::fs::remove_dir_all(&dir);
}
