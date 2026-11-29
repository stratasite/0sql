//! Cache format benchmark: the Arrow IPC store ("today" below, the store
//! before `docs/cache-format.md`) against chunked,
//! gzipped JSON lines kept as the bytes a response sends.
//!
//!   cargo run --release -p zsql-exec --example cache_bench [rows...]
//!
//! Every number is server-side work only: the bytes a response or an
//! export would send, made in this process, with nothing on the network.
//! Sizes are reported so transfer time can be worked out separately.
//!
//! Hit, today: read a page of rows.arrow, turn it into JSON values with
//! `zsql_exec::json::rows` (the server's own path), serialize the array.
//! Hit, candidate: send the gzip members that cover the page verbatim,
//! re-cutting only the first and last when the page ends inside them.
//! Export: CSV from the IPC file (arrow display) and from the JSON lines
//! (parse each line), plain or gzip 1 or 6, on one thread or on all.

use arrow_array::{ArrayRef, Date32Array, Decimal128Array, Float64Array, Int64Array, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde_json::Value;
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use zsql_datasource::Batches;

const BATCH: usize = 8192;
const PAGE: u64 = 1000;

// ---------------------------------------------------------------- data

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// A BI-shaped result: a few dimensions of rising cardinality, a date,
/// counts, a decimal amount and a float with some nulls.
fn schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("region", DataType::Utf8, false),
        Field::new("category", DataType::Utf8, false),
        Field::new("product_name", DataType::Utf8, false),
        Field::new("order_date", DataType::Date32, false),
        Field::new("orders", DataType::Int64, false),
        Field::new("customers", DataType::Int64, false),
        Field::new("revenue", DataType::Decimal128(18, 2), false),
        Field::new("margin_pct", DataType::Float64, true),
    ]))
}

fn generate(rows: usize) -> Batches {
    let regions = ["North America", "South America", "Europe", "Middle East", "Africa", "Asia Pacific", "Oceania"];
    let categories: Vec<String> = (0..48).map(|i| format!("Category {i:02} — Home & Garden")).collect();
    let products: Vec<String> = (0..5000).map(|i| format!("Product {i:05}, 12oz \"Classic\" pack")).collect();
    let schema = schema();
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut batches = Vec::new();
    let mut left = rows;
    while left > 0 {
        let n = left.min(BATCH);
        left -= n;
        let mut cols: Vec<ArrayRef> = Vec::new();
        cols.push(Arc::new(StringArray::from_iter_values((0..n).map(|_| regions[rng.below(7) as usize]))));
        cols.push(Arc::new(StringArray::from_iter_values((0..n).map(|_| categories[rng.below(48) as usize].as_str()))));
        cols.push(Arc::new(StringArray::from_iter_values((0..n).map(|_| products[rng.below(5000) as usize].as_str()))));
        cols.push(Arc::new(Date32Array::from_iter_values((0..n).map(|_| 19000 + rng.below(1500) as i32))));
        cols.push(Arc::new(Int64Array::from_iter_values((0..n).map(|_| rng.below(10_000) as i64))));
        cols.push(Arc::new(Int64Array::from_iter_values((0..n).map(|_| rng.below(2_000) as i64))));
        cols.push(Arc::new(
            Decimal128Array::from_iter_values((0..n).map(|_| rng.below(100_000_000) as i128)).with_precision_and_scale(18, 2).unwrap(),
        ));
        cols.push(Arc::new(Float64Array::from_iter((0..n).map(|_| {
            if rng.below(20) == 0 {
                None
            } else {
                Some(rng.below(1_000_000) as f64 / 10_000.0 - 20.0)
            }
        }))));
        batches.push(RecordBatch::try_new(schema.clone(), cols).unwrap());
    }
    Batches { schema, batches }
}

// ------------------------------------------------------------ storage

fn write_ipc(path: &Path, rows: &Batches) {
    let file = std::fs::File::create(path).unwrap();
    let options = arrow_ipc::writer::IpcWriteOptions::default().try_with_compression(Some(arrow_ipc::CompressionType::LZ4_FRAME)).unwrap();
    let mut w = arrow_ipc::writer::FileWriter::try_new_with_options(std::io::BufWriter::new(file), &rows.schema, options).unwrap();
    for b in &rows.batches {
        w.write(b).unwrap();
    }
    w.finish().unwrap();
}

/// Where each gzip member starts in the file and how many rows it holds.
#[derive(Clone)]
struct Chunk {
    offset: u64,
    len: u64,
    first_row: u64,
    rows: u64,
}

/// JSON lines, one row an array, in gzip members of `chunk` rows each.
fn write_jsonl(path: &Path, rows: &Batches, chunk: u64, level: u32) -> Vec<Chunk> {
    let mut file = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
    let mut index = Vec::new();
    let (mut offset, mut row, mut in_chunk) = (0u64, 0u64, 0u64);
    let mut enc = GzEncoder::new(Vec::new(), Compression::new(level));
    let mut line = Vec::with_capacity(512);
    let mut close = |enc: GzEncoder<Vec<u8>>, in_chunk: u64, row: u64, offset: &mut u64, file: &mut std::io::BufWriter<std::fs::File>| {
        let bytes = enc.finish().unwrap();
        file.write_all(&bytes).unwrap();
        index.push(Chunk { offset: *offset, len: bytes.len() as u64, first_row: row - in_chunk, rows: in_chunk });
        *offset += bytes.len() as u64;
    };
    for b in &rows.batches {
        let one = Batches { schema: rows.schema.clone(), batches: vec![b.clone()] };
        for v in zsql_exec::json::rows(&one).unwrap() {
            line.clear();
            serde_json::to_writer(&mut line, &v).unwrap();
            line.push(b'\n');
            enc.write_all(&line).unwrap();
            row += 1;
            in_chunk += 1;
            if in_chunk == chunk {
                let full = std::mem::replace(&mut enc, GzEncoder::new(Vec::new(), Compression::new(level)));
                close(full, in_chunk, row, &mut offset, &mut file);
                in_chunk = 0;
            }
        }
    }
    if in_chunk > 0 {
        close(enc, in_chunk, row, &mut offset, &mut file);
    }
    file.flush().unwrap();
    index
}

// ---------------------------------------------------------------- hits

/// Today: the page as the server's JSON rows array, uncompressed (the
/// server has no response compression), and gzip 1 for comparison.
fn hit_today(path: &Path, offset: u64, limit: u64, gzip: bool) -> usize {
    let page = ipc_page(path, offset, limit);
    let rows = zsql_exec::json::rows(&page).unwrap();
    let body = serde_json::to_vec(&Value::Array(rows)).unwrap();
    if gzip {
        let mut e = GzEncoder::new(Vec::with_capacity(body.len() / 4), Compression::fast());
        e.write_all(&body).unwrap();
        e.finish().unwrap().len()
    } else {
        body.len()
    }
}

/// The page the Arrow store read, as it read it: every batch before
/// the page decoded and skipped.
fn ipc_page(path: &Path, offset: u64, limit: u64) -> Batches {
    let file = std::fs::File::open(path).unwrap();
    let mut reader = arrow_ipc::reader::FileReader::try_new(std::io::BufReader::new(file), None).unwrap();
    let schema = reader.schema();
    let (mut skip, mut left) = (offset, limit);
    let mut batches = Vec::new();
    while left > 0 {
        let Some(batch) = reader.next() else { break };
        let batch = batch.unwrap();
        let rows = batch.num_rows() as u64;
        if skip >= rows {
            skip -= rows;
            continue;
        }
        let take = (rows - skip).min(left);
        batches.push(batch.slice(skip as usize, take as usize));
        left -= take;
        skip = 0;
    }
    Batches { schema, batches }
}

fn read_member(file: &mut std::fs::File, c: &Chunk) -> Vec<u8> {
    use std::io::Seek;
    file.seek(std::io::SeekFrom::Start(c.offset)).unwrap();
    let mut buf = vec![0; c.len as usize];
    file.read_exact(&mut buf).unwrap();
    buf
}

/// Candidate, gzip to the client: whole members verbatim, the edge ones
/// unpacked, cut to the page's lines and packed again at level 1.
fn hit_jsonl_gz(path: &Path, index: &[Chunk], offset: u64, limit: u64) -> usize {
    let mut file = std::fs::File::open(path).unwrap();
    let end = offset + limit;
    let mut out = Vec::new();
    for c in index.iter().filter(|c| c.first_row < end && c.first_row + c.rows > offset) {
        let raw = read_member(&mut file, c);
        let (from, to) = (offset.saturating_sub(c.first_row), (end - c.first_row).min(c.rows));
        if from == 0 && to == c.rows {
            out.extend_from_slice(&raw);
        } else {
            let lines = cut(&raw, from, to);
            let mut e = GzEncoder::new(Vec::new(), Compression::fast());
            e.write_all(&lines).unwrap();
            out.extend_from_slice(&e.finish().unwrap());
        }
    }
    out.len()
}

/// Candidate, plain to the client: the page's lines unpacked.
fn hit_jsonl_plain(path: &Path, index: &[Chunk], offset: u64, limit: u64) -> usize {
    let mut file = std::fs::File::open(path).unwrap();
    let end = offset + limit;
    let mut out = Vec::new();
    for c in index.iter().filter(|c| c.first_row < end && c.first_row + c.rows > offset) {
        let raw = read_member(&mut file, c);
        let (from, to) = (offset.saturating_sub(c.first_row), (end - c.first_row).min(c.rows));
        out.extend_from_slice(&cut(&raw, from, to));
    }
    out.len()
}

fn cut(member: &[u8], from: u64, to: u64) -> Vec<u8> {
    let mut text = Vec::new();
    MultiGzDecoder::new(member).read_to_end(&mut text).unwrap();
    let mut out = Vec::new();
    for (i, line) in text.split_inclusive(|&b| b == b'\n').enumerate() {
        let i = i as u64;
        if i >= to {
            break;
        }
        if i >= from {
            out.extend_from_slice(line);
        }
    }
    out
}

// -------------------------------------------------------------- export

fn csv_field(out: &mut Vec<u8>, s: &str) {
    if s.contains([',', '"', '\n', '\r']) {
        out.push(b'"');
        for ch in s.bytes() {
            if ch == b'"' {
                out.push(b'"');
            }
            out.push(ch);
        }
        out.push(b'"');
    } else {
        out.extend_from_slice(s.as_bytes());
    }
}

fn header(schema: &Schema) -> Vec<u8> {
    let mut out = Vec::new();
    for (i, f) in schema.fields().iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        csv_field(&mut out, f.name());
    }
    out.push(b'\n');
    out
}

/// Plain bytes into the output: kept, or packed at `level`.
enum Sink {
    Plain(Vec<u8>),
    Gz(GzEncoder<Vec<u8>>),
}
impl Sink {
    fn new(level: Option<u32>) -> Sink {
        match level {
            None => Sink::Plain(Vec::new()),
            Some(l) => Sink::Gz(GzEncoder::new(Vec::new(), Compression::new(l))),
        }
    }
    fn put(&mut self, b: &[u8]) {
        match self {
            Sink::Plain(v) => v.extend_from_slice(b),
            Sink::Gz(e) => e.write_all(b).unwrap(),
        }
    }
    fn done(self) -> Vec<u8> {
        match self {
            Sink::Plain(v) => v,
            Sink::Gz(e) => e.finish().unwrap(),
        }
    }
}

/// Today: CSV straight from the IPC file, with arrow's display formats.
fn export_ipc(path: &Path, level: Option<u32>) -> usize {
    let file = std::fs::File::open(path).unwrap();
    let reader = arrow_ipc::reader::FileReader::try_new(std::io::BufReader::new(file), None).unwrap();
    let mut sink = Sink::new(level);
    sink.put(&header(&reader.schema()));
    let opts = arrow_cast::display::FormatOptions::default();
    let mut line = Vec::with_capacity(512);
    let mut cell = String::new();
    for batch in reader {
        let batch = batch.unwrap();
        let fmts: Vec<_> =
            batch.columns().iter().map(|c| arrow_cast::display::ArrayFormatter::try_new(c.as_ref(), &opts).unwrap()).collect();
        for r in 0..batch.num_rows() {
            line.clear();
            for (i, f) in fmts.iter().enumerate() {
                if i > 0 {
                    line.push(b',');
                }
                if batch.column(i).is_valid(r) {
                    cell.clear();
                    use std::fmt::Write as _;
                    write!(cell, "{}", f.value(r)).unwrap();
                    csv_field(&mut line, &cell);
                }
            }
            line.push(b'\n');
            sink.put(&line);
        }
    }
    sink.done().len()
}

use arrow_array::Array as _;

/// One member's JSON lines as CSV lines, packed or not.
fn member_to_csv(member: &[u8], level: Option<u32>) -> Vec<u8> {
    let mut sink = Sink::new(level);
    let mut line = Vec::with_capacity(512);
    let mut buf = String::new();
    let reader = std::io::BufReader::with_capacity(256 * 1024, MultiGzDecoder::new(member));
    for text in reader.split(b'\n') {
        let text = text.unwrap();
        if text.is_empty() {
            continue;
        }
        let values: Vec<Value> = serde_json::from_slice(&text).unwrap();
        line.clear();
        for (i, v) in values.iter().enumerate() {
            if i > 0 {
                line.push(b',');
            }
            match v {
                Value::Null => {}
                Value::String(s) => csv_field(&mut line, s),
                Value::Number(n) => {
                    buf.clear();
                    use std::fmt::Write as _;
                    write!(buf, "{n}").unwrap();
                    line.extend_from_slice(buf.as_bytes());
                }
                Value::Bool(b) => line.extend_from_slice(if *b { b"true" } else { b"false" }),
                other => csv_field(&mut line, &other.to_string()),
            }
        }
        line.push(b'\n');
        sink.put(&line);
    }
    sink.done()
}

/// Candidate: CSV from the JSON lines, a member at a time, on `threads`.
/// The output's members join in order, which is still one gzip file.
fn export_jsonl(path: &Path, index: &[Chunk], level: Option<u32>, threads: usize) -> usize {
    let data = std::fs::read(path).unwrap();
    let members: Vec<&[u8]> = index.iter().map(|c| &data[c.offset as usize..(c.offset + c.len) as usize]).collect();
    let mut head = Sink::new(level);
    head.put(&header(&schema()));
    let mut total = head.done().len();
    if threads <= 1 {
        for m in &members {
            total += member_to_csv(m, level).len();
        }
        return total;
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let parts: Vec<std::sync::Mutex<Vec<u8>>> = members.iter().map(|_| std::sync::Mutex::new(Vec::new())).collect();
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if i >= members.len() {
                    break;
                }
                *parts[i].lock().unwrap() = member_to_csv(members[i], level);
            });
        }
    });
    total + parts.iter().map(|p| p.lock().unwrap().len()).sum::<usize>()
}

// ------------------------------------------------------------- harness

fn time<T>(reps: usize, mut f: impl FnMut() -> T) -> (Duration, T) {
    let mut times = Vec::with_capacity(reps);
    let mut last = None;
    for _ in 0..reps {
        let t = Instant::now();
        last = Some(f());
        times.push(t.elapsed());
    }
    times.sort();
    (times[reps / 2], last.unwrap())
}

fn ms(d: Duration) -> String {
    let m = d.as_secs_f64() * 1000.0;
    if m < 10.0 {
        format!("{m:.2} ms")
    } else {
        format!("{m:.0} ms")
    }
}

fn mb(n: u64) -> String {
    format!("{:.2} MB", n as f64 / 1e6)
}

fn row(cols: &[String]) {
    println!("| {} |", cols.join(" | "));
}

fn main() {
    let sizes: Vec<usize> = {
        let args: Vec<usize> = std::env::args().skip(1).filter_map(|a| a.parse().ok()).collect();
        if args.is_empty() {
            vec![1_000, 500_000, 1_000_000]
        } else {
            args
        }
    };
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let dir: PathBuf =
        std::env::var_os("BENCH_DIR").map(PathBuf::from).unwrap_or_else(|| std::env::current_dir().unwrap().join("bench-data"));
    std::fs::create_dir_all(&dir).unwrap();
    println!("cache format bench: {threads} threads available, files in {}\n", dir.display());

    for &n in &sizes {
        let reps = if n <= 10_000 { 51 } else { 5 };
        let rows = generate(n);
        let n64 = n as u64;
        println!("## {n} rows\n");

        // Writes and sizes.
        let ipc = dir.join(format!("rows-{n}.arrow"));
        let (t_ipc, _) = time(reps.min(5), || write_ipc(&ipc, &rows));
        println!("| write | time | size on disk |\n|---|---|---|");
        row(&["Arrow IPC, LZ4 (today)".into(), ms(t_ipc), mb(std::fs::metadata(&ipc).unwrap().len())]);
        let mut variants = Vec::new();
        for (chunk, level) in [(1_000u64, 1u32), (10_000, 1), (10_000, 6)] {
            let path = dir.join(format!("rows-{n}-c{chunk}-l{level}.jsonl.gz"));
            let (t, index) = time(reps.min(5), || write_jsonl(&path, &rows, chunk, level));
            row(&[format!("JSONL gz, {chunk}-row members, level {level}"), ms(t), mb(std::fs::metadata(&path).unwrap().len())]);
            variants.push((chunk, level, path, index));
        }
        println!();

        // Hits.
        let pages: Vec<(&str, u64, u64)> = if n64 <= PAGE {
            vec![("whole result", 0, n64)]
        } else {
            vec![("first page (1000)", 0, PAGE), ("deep page (1000 at 90%)", n64 * 9 / 10 + 337, PAGE), ("whole result", 0, n64)]
        };
        println!("| hit | today, JSON | today + gzip 1 | JSONL gz 1k members, sent gzipped | JSONL gz 10k members, sent gzipped | JSONL gz 1k members, sent plain |");
        println!("|---|---|---|---|---|---|");
        let (c1k, c10k) = (&variants[0], &variants[1]);
        for (label, off, lim) in pages {
            let (a, a_b) = time(reps, || hit_today(&ipc, off, lim, false));
            let (b, b_b) = time(reps, || hit_today(&ipc, off, lim, true));
            let (c, c_b) = time(reps, || hit_jsonl_gz(&c1k.2, &c1k.3, off, lim));
            let (d, d_b) = time(reps, || hit_jsonl_gz(&c10k.2, &c10k.3, off, lim));
            let (e, e_b) = time(reps, || hit_jsonl_plain(&c1k.2, &c1k.3, off, lim));
            let cell = |t: Duration, b: usize| format!("{} · {}", ms(t), mb(b as u64));
            row(&[label.into(), cell(a, a_b), cell(b, b_b), cell(c, c_b), cell(d, d_b), cell(e, e_b)]);
        }
        println!();

        // Exports.
        if n >= 100_000 {
            println!("| CSV export | plain | gzip 1 | gzip 6 |\n|---|---|---|---|");
            let line = |label: String, f: &dyn Fn(Option<u32>) -> usize| {
                let cells: Vec<String> = [None, Some(1), Some(6)]
                    .into_iter()
                    .map(|l| {
                        let (t, b) = time(3, || f(l));
                        format!("{} · {}", ms(t), mb(b as u64))
                    })
                    .collect();
                row(&[vec![label], cells].concat());
            };
            line("from Arrow IPC (today), 1 thread".into(), &|l| export_ipc(&ipc, l));
            line("from JSONL, 1 thread".into(), &|l| export_jsonl(&c10k.2, &c10k.3, l, 1));
            line(format!("from JSONL, {threads} threads"), &|l| export_jsonl(&c10k.2, &c10k.3, l, threads));
            println!();
        }
    }
}
