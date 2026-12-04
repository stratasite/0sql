//! Sample read benchmark: what a read of a dimension's values costs the
//! server, against the budgets of `docs/sampling.md` ("A cold read").
//!
//!   cargo run --release -p zsql-exec --example sample_bench
//!
//! Every number is server-side work only, made in this process: the
//! bytes a response would send. A cold load is the whole way back from
//! a result on disk: read the file, inflate its gzip members, and build
//! what is held in memory, the first page gzipped included.

use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use std::io::{Read, Write};
use std::time::{Duration, Instant};
use zsql_core::{LoadedSample, Match, Shape};

/// Lines in one gzip member, as the result store writes them.
const MEMBER: usize = 1000;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// A planned sample's rows as they are stored: `["value", n]` lines,
/// most frequent first, values about twenty characters long, one row
/// more than the sample keeps and a null group among them.
fn stored(values: usize) -> Vec<u8> {
    const WORDS: [&str; 12] = ["North", "South", "East", "West", "Central", "Upper", "Lower", "Greater", "Port", "Saint", "New", "Old"];
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut out = Vec::new();
    for i in 0..=values {
        let n = (values + 1 - i) * 7;
        if i == 3 {
            writeln!(out, "[null,{n}]").unwrap();
            continue;
        }
        let (a, b) = (WORDS[(rng.next() % 12) as usize], WORDS[(rng.next() % 12) as usize]);
        writeln!(out, "[\"{a} {b} {:08}\",{n}]", rng.next() % 100_000_000).unwrap();
    }
    out
}

/// The lines as gzip members of `MEMBER` lines each: the file a result
/// is.
fn packed(lines: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let all: Vec<&[u8]> = lines.split_inclusive(|b| *b == b'\n').collect();
    for chunk in all.chunks(MEMBER) {
        let mut gz = GzEncoder::new(Vec::new(), Compression::new(1));
        for line in chunk {
            gz.write_all(line).unwrap();
        }
        out.extend(gz.finish().unwrap());
    }
    out
}

fn cold(path: &std::path::Path, values: usize) -> (LoadedSample, Vec<u8>) {
    let file = std::fs::read(path).unwrap();
    let mut text = Vec::new();
    MultiGzDecoder::new(&file[..]).read_to_end(&mut text).unwrap();
    let loaded = LoadedSample::build(text.split(|b| *b == b'\n'), Shape::Planned { size: values }).unwrap();
    let mut gz = GzEncoder::new(Vec::new(), Compression::new(1));
    gz.write_all(loaded.first_page()).unwrap();
    let first = gz.finish().unwrap();
    (loaded, first)
}

/// The median of `runs` timings of `work`.
fn timed<T>(runs: usize, mut work: impl FnMut() -> T) -> Duration {
    let mut times: Vec<Duration> = (0..runs)
        .map(|_| {
            let at = Instant::now();
            std::hint::black_box(work());
            at.elapsed()
        })
        .collect();
    times.sort();
    times[times.len() / 2]
}

fn report(what: &str, took: Duration, budget: Duration) -> bool {
    let ok = took <= budget;
    println!(
        "{what:<46} {:>9.1} µs   budget {:>7.0} µs   {}",
        took.as_secs_f64() * 1e6,
        budget.as_secs_f64() * 1e6,
        if ok { "ok" } else { "OVER" }
    );
    ok
}

/// A response's body: what is said of the sample, then the page.
fn body(prefix: &[u8], rows: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(prefix.len() + rows.len() + 2);
    out.extend_from_slice(prefix);
    out.extend_from_slice(rows);
    out.extend_from_slice(b"]}");
    out
}

fn main() {
    let dir = std::env::temp_dir().join(format!("zsql-sample-bench-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let prefix = br#"{"field":"customer-city","name":"Customer City","sample":"s-91c0aa11bb22cc33dd44","status":"fresh","sampled_at":"2026-12-01T08:02:11Z","expires_at":"2026-12-08T08:02:11Z","datasource":"dw","tables":["main.customer"],"sample_size":20000,"own_sql":false,"complete":false,"distinct":null,"nulls":7,"rows":123456,"total":20000,"matched":20000,"offset":0,"limit":100,"next_offset":100,"values":["#;
    let mut ok = true;
    for (values, budget_ms) in [(1000usize, 2u64), (20_000, 15)] {
        let path = dir.join(format!("rows-{values}.json"));
        std::fs::write(&path, packed(&stored(values))).unwrap();
        let took = timed(31, || cold(&path, values));
        ok &= report(&format!("cold load, {values} values"), took, Duration::from_millis(budget_ms));
        let (loaded, _) = cold(&path, values);
        println!("{:<46} {:>9} bytes held, {} values", "", loaded.bytes(), loaded.len());
    }
    let path = dir.join("rows-20000.json");
    let (loaded, _) = cold(&path, 20_000);
    ok &= report("first page, loaded", timed(2001, || body(prefix, loaded.first_page())), Duration::from_micros(50));
    ok &= report(
        "another page, loaded (offset 5000, 100)",
        timed(2001, || body(prefix, &loaded.page(5000, 100).0)),
        Duration::from_micros(100),
    );
    ok &= report(
        "prefix search over 20,000 values",
        timed(2001, || {
            let hits = loaded.search("north s", Match::Prefix);
            body(prefix, &loaded.rows_of(&hits[..hits.len().min(100)]))
        }),
        Duration::from_micros(100),
    );
    ok &= report(
        "substring search over 20,000 values",
        timed(501, || {
            let hits = loaded.search("ort 1", Match::Contains);
            body(prefix, &loaded.rows_of(&hits[..hits.len().min(100)]))
        }),
        Duration::from_millis(1),
    );
    let _ = std::fs::remove_dir_all(&dir);
    if !ok {
        println!("\nover budget: see docs/sampling.md, \"A cold read\"");
        std::process::exit(1);
    }
}
