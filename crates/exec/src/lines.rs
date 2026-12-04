//! A result's rows as they are kept: the bytes a response sends.
//!
//! The rows are `rows.jsonl.gz`, one row a line and each line a JSON
//! array of the row's values, as `crate::json` writes them. The file is
//! a run of gzip members of [`MEMBER_ROWS`] rows each, the last perhaps
//! shorter. Members joined end to end are one gzip file, so the whole
//! of a result is the file as it lies, and any run of whole members is
//! a gzip file of those rows.
//!
//! Beside it, `rows.json` is the layout: the Arrow schema the rows were
//! read as, field metadata and all, the row count, and where each member
//! starts, how long it is and how many rows it holds. A page reads only
//! the members it covers. The layout is written after the rows, so a
//! layout found is a file whole.
//!
//! A reader that wants typed rows decodes them by the schema. A type
//! JSON has (integers, floats, booleans, text) comes back as itself.
//! A decimal, date, time or timestamp comes back from its text by
//! Arrow's own parsing, which refuses what it cannot read exactly.
//! Anything else (lists, structs, binary, intervals, durations) comes
//! back as `Utf8`, the text it was sent as. See `docs/cache-format.md`.

use crate::error::{Error, Result};
use arrow_array::{make_array, Array, ArrayRef, BooleanArray, Float64Array, Int64Array, NullArray, RecordBatch, StringArray, UInt64Array};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use zsql_datasource::Batches;

/// The rows.
pub const ROWS_FILE: &str = "rows.jsonl.gz";
/// The layout of the rows.
pub const LAYOUT_FILE: &str = "rows.json";
/// Rows in a gzip member: small enough that the first page of a result
/// is a member sent as it is, and no smaller than compression needs.
pub const MEMBER_ROWS: u64 = 1000;
/// Level 1: level 6 takes twice as long and saves a fifth of the bytes.
const LEVEL: u32 = 1;
/// Members a reader of typed rows decodes into one batch.
const MEMBERS_A_BATCH: usize = 8;

/// Where the rows are in their file, and what they were read as.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Layout {
    pub layout_format: u32,
    /// The types the transport returned, with their field metadata.
    pub schema: Schema,
    pub rows: u64,
    pub members: Vec<Member>,
}

pub const LAYOUT_FORMAT: u32 = 1;

/// One gzip member of the rows file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    /// Where it starts in the file, in bytes.
    pub offset: u64,
    /// How many bytes it is.
    pub len: u64,
    pub rows: u64,
}

/// The rows file and layout of `dir`.
pub fn rows_file(dir: &Path) -> PathBuf {
    dir.join(ROWS_FILE)
}

pub fn layout_file(dir: &Path) -> PathBuf {
    dir.join(LAYOUT_FILE)
}

fn io(path: &Path) -> impl Fn(std::io::Error) -> Error + '_ {
    move |e| Error::Io(path.display().to_string(), e)
}

fn arrow(what: &str) -> impl Fn(arrow_schema::ArrowError) -> Error + '_ {
    move |e| Error::Arrow(what.to_string(), e)
}

// ---------------------------------------------------------------- writing

/// Rows being written into a directory, a member at a time. A member's
/// rows are turned into JSON and compressed on the shared pool while
/// the next ones arrive; the members are put in the file in order.
pub(crate) struct LineWriter {
    dir: PathBuf,
    file: std::io::BufWriter<std::fs::File>,
    schema: SchemaRef,
    /// The rows of the member being gathered: slices of the batches as
    /// they came, nothing copied.
    pending: Vec<RecordBatch>,
    pending_rows: u64,
    /// Members handed to the pool, oldest first, each with its rows.
    in_flight: std::collections::VecDeque<(u64, std::sync::mpsc::Receiver<Result<Vec<u8>>>)>,
    offset: u64,
    rows: u64,
    members: Vec<Member>,
}

impl LineWriter {
    pub(crate) fn create(dir: &Path, schema: &SchemaRef) -> Result<LineWriter> {
        let path = rows_file(dir);
        let file = std::fs::File::create(&path).map_err(io(&path))?;
        Ok(LineWriter {
            dir: dir.to_path_buf(),
            file: std::io::BufWriter::with_capacity(256 * 1024, file),
            schema: schema.clone(),
            pending: Vec::new(),
            pending_rows: 0,
            in_flight: std::collections::VecDeque::new(),
            offset: 0,
            rows: 0,
            members: Vec::new(),
        })
    }

    pub(crate) fn write(&mut self, batch: &RecordBatch) -> Result<()> {
        let n = batch.num_rows() as u64;
        let mut at = 0;
        while at < n {
            let take = (MEMBER_ROWS - self.pending_rows).min(n - at);
            self.pending.push(batch.slice(at as usize, take as usize));
            self.pending_rows += take;
            self.rows += take;
            at += take;
            if self.pending_rows == MEMBER_ROWS {
                self.hand_off()?;
            }
        }
        Ok(())
    }

    /// The gathered rows to the pool as a member. Members that are done
    /// at the front are put in the file; with too many in flight, this
    /// waits for the oldest.
    fn hand_off(&mut self) -> Result<()> {
        let slices = std::mem::take(&mut self.pending);
        let rows = std::mem::replace(&mut self.pending_rows, 0);
        let named = rows_file(&self.dir).display().to_string();
        self.in_flight.push_back((rows, pool::run(move || pack_member(&slices, &named))));
        while let Some((_, front)) = self.in_flight.front() {
            match front.try_recv() {
                Ok(made) => self.put_front(Some(made))?,
                Err(std::sync::mpsc::TryRecvError::Empty) if self.in_flight.len() >= pool::in_flight_max() => self.put_front(None)?,
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.put_front(None)?,
            }
        }
        Ok(())
    }

    /// The oldest member in flight into the file: `made` when it was
    /// already taken, else waited for.
    fn put_front(&mut self, made: Option<Result<Vec<u8>>>) -> Result<()> {
        let path = rows_file(&self.dir);
        let Some((rows, rx)) = self.in_flight.pop_front() else { return Ok(()) };
        let made = match made {
            Some(made) => made,
            None => rx.recv().unwrap_or_else(|_| Err(Error::Io(path.display().to_string(), std::io::Error::other("a worker stopped")))),
        };
        let bytes = made?;
        self.file.write_all(&bytes).map_err(io(&path))?;
        self.members.push(Member { offset: self.offset, len: bytes.len() as u64, rows });
        self.offset += bytes.len() as u64;
        Ok(())
    }

    /// The last member, every member in the file, then the layout
    /// beside the rows.
    pub(crate) fn finish(mut self) -> Result<Layout> {
        if self.pending_rows > 0 {
            self.hand_off()?;
        }
        while !self.in_flight.is_empty() {
            self.put_front(None)?;
        }
        let path = rows_file(&self.dir);
        self.file.flush().map_err(io(&path))?;
        let layout = Layout { layout_format: LAYOUT_FORMAT, schema: self.schema.as_ref().clone(), rows: self.rows, members: self.members };
        let at = layout_file(&self.dir);
        std::fs::write(&at, serde_json::to_vec(&layout)?).map_err(io(&at))?;
        Ok(layout)
    }
}

/// A member's rows as their JSON lines, gzipped.
fn pack_member(slices: &[RecordBatch], named: &str) -> Result<Vec<u8>> {
    let mut member = new_member();
    for slice in slices {
        crate::json::each_line(slice, |line| member.write_all(line).map_err(|e| Error::Io(named.to_string(), e)))?;
    }
    member.finish().map_err(|e| Error::Io(named.to_string(), e))
}

/// The threads every write packs its members on: one set for the
/// process, a thread a core, so writes that run at once share the cores
/// and do not each take all of them.
mod pool {
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex, OnceLock};

    type Job = Box<dyn FnOnce() + Send>;

    struct Pool {
        jobs: Option<mpsc::Sender<Job>>,
        threads: usize,
    }

    fn pool() -> &'static Pool {
        static POOL: OnceLock<Pool> = OnceLock::new();
        POOL.get_or_init(|| {
            let wanted = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
            let (tx, rx) = mpsc::channel::<Job>();
            let rx = Arc::new(Mutex::new(rx));
            let mut threads = 0;
            for i in 0..wanted {
                let rx = rx.clone();
                let started = std::thread::Builder::new().name(format!("zsql-rows-{i}")).spawn(move || loop {
                    let job = rx.lock().unwrap_or_else(|e| e.into_inner()).recv();
                    match job {
                        // A job that panics loses its member, which its
                        // writer is told; the thread goes on.
                        Ok(job) => drop(std::panic::catch_unwind(std::panic::AssertUnwindSafe(job))),
                        Err(_) => return,
                    }
                });
                if started.is_ok() {
                    threads += 1;
                }
            }
            Pool { jobs: (threads > 0).then_some(tx), threads }
        })
    }

    /// Members a write may have in flight: two a thread keeps every
    /// thread busy and holds little.
    pub(super) fn in_flight_max() -> usize {
        pool().threads.max(1) * 2
    }

    /// `work` on the pool, its result on the receiver; done here, at
    /// once, when there is no pool to do it.
    pub(super) fn run<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> mpsc::Receiver<T> {
        let (tx, rx) = mpsc::sync_channel(1);
        let job: Job = Box::new(move || {
            let _ = tx.send(work());
        });
        match &pool().jobs {
            Some(jobs) => {
                if let Err(mpsc::SendError(job)) = jobs.send(job) {
                    job();
                }
            }
            None => job(),
        }
        rx
    }
}

fn new_member() -> GzEncoder<Vec<u8>> {
    GzEncoder::new(Vec::with_capacity(64 * 1024), Compression::new(LEVEL))
}

// ---------------------------------------------------------------- reading

/// A result's rows, opened by their layout. The rows file is opened
/// once, with the layout, and every read goes through that one handle:
/// a result evicted or replaced while it is read is still the result
/// that was opened, to the last byte.
#[derive(Debug, Clone)]
pub struct Lines {
    dir: PathBuf,
    layout: Layout,
    file: Arc<std::fs::File>,
}

impl Lines {
    pub fn open(dir: &Path) -> Result<Lines> {
        let (rows_path, at) = (rows_file(dir), layout_file(dir));
        // The rows first, then the layout, which is checked against them:
        // a result of the same key landing between the two would give a
        // layout that is not these rows', and the two are opened again.
        for _ in 0..3 {
            let file = std::fs::File::open(&rows_path).map_err(io(&rows_path))?;
            let text = std::fs::read(&at).map_err(io(&at))?;
            let layout: Layout = serde_json::from_slice(&text)?;
            if layout.layout_format != LAYOUT_FORMAT {
                return Err(Error::RowsFormat(dir.display().to_string(), format!("layout format {}", layout.layout_format)));
            }
            let size = file.metadata().map_err(io(&rows_path))?.len();
            if size == layout.members.iter().map(|m| m.len).sum::<u64>() {
                return Ok(Lines { dir: dir.to_path_buf(), layout, file: Arc::new(file) });
            }
        }
        Err(Error::Io(rows_path.display().to_string(), std::io::Error::other("the rows are not the ones their layout describes")))
    }

    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    pub fn schema(&self) -> SchemaRef {
        Arc::new(self.layout.schema.clone())
    }

    pub fn rows(&self) -> u64 {
        self.layout.rows
    }

    /// The members that hold any of rows `offset..offset + limit`, each
    /// with the number of its first row.
    fn covering(&self, offset: u64, limit: u64) -> Vec<(Member, u64)> {
        let end = offset.saturating_add(limit);
        let mut first = 0;
        let mut out = Vec::new();
        for m in &self.layout.members {
            if first >= end {
                break;
            }
            if first + m.rows > offset {
                out.push((*m, first));
            }
            first += m.rows;
        }
        out
    }

    fn read_members(&self, members: &[(Member, u64)]) -> Result<Vec<Vec<u8>>> {
        use std::os::unix::fs::FileExt;
        let path = rows_file(&self.dir);
        let mut out = Vec::with_capacity(members.len());
        for (m, _) in members {
            let mut bytes = vec![0; m.len as usize];
            self.file.read_exact_at(&mut bytes, m.offset).map_err(io(&path))?;
            out.push(bytes);
        }
        Ok(out)
    }

    /// Rows `offset..offset + limit` as their lines, each ending in a
    /// line break, and how many there are. Members before the page are
    /// not read.
    pub fn page(&self, offset: u64, limit: u64) -> Result<(Vec<u8>, u64)> {
        let covering = self.covering(offset, limit);
        let raw = self.read_members(&covering)?;
        let end = offset.saturating_add(limit);
        let mut out = Vec::new();
        let mut count = 0;
        for ((m, first), bytes) in covering.iter().zip(&raw) {
            let text = unpack(bytes, &rows_file(&self.dir))?;
            let (from, to) = (offset.saturating_sub(*first), (end - first).min(m.rows));
            if from == 0 && to == m.rows {
                out.extend_from_slice(&text);
                count += m.rows;
                continue;
            }
            for (i, line) in text.split_inclusive(|&b| b == b'\n').enumerate() {
                let i = i as u64;
                if i >= to {
                    break;
                }
                if i >= from {
                    out.extend_from_slice(line);
                    count += 1;
                }
            }
        }
        Ok((out, count))
    }

    /// The whole of the rows as gzip, the file as it lies, a piece at a
    /// time.
    pub fn each_gzip(&self, mut emit: impl FnMut(Vec<u8>) -> Result<()>) -> Result<()> {
        use std::os::unix::fs::FileExt;
        let path = rows_file(&self.dir);
        let size: u64 = self.layout.members.iter().map(|m| m.len).sum();
        let mut at = 0;
        while at < size {
            let mut piece = vec![0; (size - at).min(256 * 1024) as usize];
            self.file.read_exact_at(&mut piece, at).map_err(io(&path))?;
            at += piece.len() as u64;
            emit(piece)?;
        }
        Ok(())
    }

    /// The whole of the rows as their lines, unpacked a member at a time.
    pub fn each_plain(&self, emit: impl FnMut(Vec<u8>) -> Result<()>) -> Result<()> {
        let path = rows_file(&self.dir);
        self.each_member(|bytes| unpack(&bytes, &path), emit)
    }

    /// The lines of the first `rows` rows, unpacked a member at a time:
    /// whole members, so perhaps more rows than asked, and no member
    /// past the one the last of them is in is read or unpacked.
    pub fn first_plain(&self, rows: u64, emit: impl FnMut(Vec<u8>) -> Result<()>) -> Result<()> {
        let path = rows_file(&self.dir);
        self.members_of(&self.covering(0, rows), |bytes| unpack(&bytes, &path), emit)
    }

    /// The whole result as CSV: a header of the column names, then each
    /// row. Made a member at a time on every core and given to `emit` in
    /// order. Gzipped, each member's CSV is a gzip member of its own, and
    /// the whole is one gzip file.
    pub fn csv(&self, gzip: bool, mut emit: impl FnMut(Vec<u8>) -> Result<()>) -> Result<()> {
        let path = rows_file(&self.dir);
        let out = |text: Vec<u8>| if gzip { pack(&text, &path) } else { Ok(text) };
        let mut head = Vec::new();
        for (i, f) in self.layout.schema.fields().iter().enumerate() {
            if i > 0 {
                head.push(b',');
            }
            csv_field(&mut head, f.name());
        }
        head.push(b'\n');
        emit(out(head)?)?;
        self.each_member(|bytes| out(csv_of(&unpack(&bytes, &path)?, &path)?), emit)
    }

    /// Each member read in order, worked on by `work` on every core, and
    /// what it made given to `emit` in order. No more than a few members
    /// a core are held at once.
    fn each_member<T: Send>(&self, work: impl Fn(Vec<u8>) -> Result<T> + Sync, emit: impl FnMut(T) -> Result<()>) -> Result<()> {
        self.members_of(&self.covering(0, u64::MAX), work, emit)
    }

    /// [`each_member`](Self::each_member), of the members named.
    fn members_of<T: Send>(
        &self,
        all: &[(Member, u64)],
        work: impl Fn(Vec<u8>) -> Result<T> + Sync,
        mut emit: impl FnMut(T) -> Result<()>,
    ) -> Result<()> {
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
        for window in all.chunks(threads * 4) {
            let raw = self.read_members(window)?;
            for made in in_parallel(raw, threads, &rows_file(&self.dir), &work) {
                emit(made?)?;
            }
        }
        Ok(())
    }

    /// The rows, typed by the schema they were read as, a few members to
    /// a batch, decoded on every core.
    pub fn batches(&self) -> Result<Batches> {
        let all = self.covering(0, u64::MAX);
        let raw = self.read_members(&all)?;
        let path = rows_file(&self.dir);
        let groups: Vec<Vec<Vec<u8>>> = {
            let mut raw = raw.into_iter().peekable();
            let mut groups = Vec::new();
            while raw.peek().is_some() {
                groups.push(raw.by_ref().take(MEMBERS_A_BATCH).collect());
            }
            groups
        };
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
        let schema = self.schema();
        let raws = in_parallel(groups, threads, &path, &|group: Vec<Vec<u8>>| {
            let mut text = Vec::new();
            for bytes in &group {
                text.extend_from_slice(&unpack(bytes, &path)?);
            }
            raw_columns(&schema, &text, &path)
        });
        typed(&schema, raws.into_iter().collect::<Result<Vec<_>>>()?, &path)
    }

    /// Rows `offset..offset + limit`, typed.
    pub fn page_batches(&self, offset: u64, limit: u64) -> Result<Batches> {
        let (text, _) = self.page(offset, limit)?;
        let schema = self.schema();
        typed(&schema, vec![raw_columns(&schema, &text, &rows_file(&self.dir))?], &rows_file(&self.dir))
    }
}

fn unpack(member: &[u8], path: &Path) -> Result<Vec<u8>> {
    let mut text = Vec::with_capacity(member.len() * 4);
    MultiGzDecoder::new(member).read_to_end(&mut text).map_err(io(path))?;
    Ok(text)
}

fn pack(text: &[u8], path: &Path) -> Result<Vec<u8>> {
    let mut e = GzEncoder::new(Vec::with_capacity(text.len() / 4), Compression::new(LEVEL));
    e.write_all(text).map_err(io(path))?;
    e.finish().map_err(io(path))
}

/// `work` over each item on up to `threads` threads, the results in the
/// items' order.
fn in_parallel<I: Send, T: Send>(items: Vec<I>, threads: usize, path: &Path, work: &(impl Fn(I) -> Result<T> + Sync)) -> Vec<Result<T>> {
    let n = items.len();
    if threads <= 1 || n <= 1 {
        return items.into_iter().map(work).collect();
    }
    let items: Vec<std::sync::Mutex<Option<I>>> = items.into_iter().map(|i| std::sync::Mutex::new(Some(i))).collect();
    let slots: Vec<std::sync::Mutex<Option<Result<T>>>> = (0..n).map(|_| std::sync::Mutex::new(None)).collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..threads.min(n) {
            s.spawn(|| loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if i >= n {
                    break;
                }
                let item = items[i].lock().unwrap_or_else(|e| e.into_inner()).take();
                if let Some(item) = item {
                    *slots[i].lock().unwrap_or_else(|e| e.into_inner()) = Some(work(item));
                }
            });
        }
    });
    slots
        .into_iter()
        .map(|s| {
            s.into_inner()
                .unwrap_or_else(|e| e.into_inner())
                .unwrap_or_else(|| Err(Error::Io(path.display().to_string(), std::io::Error::other("a worker stopped"))))
        })
        .collect()
}

// -------------------------------------------------------------------- CSV

/// A field as CSV has it: quoted when it holds a comma, a quote or a
/// line break, its quotes doubled.
fn csv_field(out: &mut Vec<u8>, s: &str) {
    if s.contains([',', '"', '\n', '\r']) {
        out.push(b'"');
        for b in s.bytes() {
            if b == b'"' {
                out.push(b'"');
            }
            out.push(b);
        }
        out.push(b'"');
    } else {
        out.extend_from_slice(s.as_bytes());
    }
}

/// JSON lines as CSV lines. A null is an empty field; a string is its
/// text; anything else is the text its JSON has.
fn csv_of(text: &[u8], path: &Path) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len());
    let mut number = String::new();
    for line in text.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
        let values: Vec<Value> = serde_json::from_slice(line).map_err(|e| bad_line(path, e))?;
        for (i, v) in values.iter().enumerate() {
            if i > 0 {
                out.push(b',');
            }
            match v {
                Value::Null => {}
                Value::String(s) => csv_field(&mut out, s),
                Value::Bool(b) => out.extend_from_slice(if *b { b"true" } else { b"false" }),
                Value::Number(n) => {
                    use std::fmt::Write as _;
                    number.clear();
                    let _ = write!(number, "{n}");
                    out.extend_from_slice(number.as_bytes());
                }
                nested => csv_field(&mut out, &nested.to_string()),
            }
        }
        out.push(b'\n');
    }
    Ok(out)
}

fn bad_line(path: &Path, e: serde_json::Error) -> Error {
    Error::Io(path.display().to_string(), std::io::Error::other(format!("a row that is not a JSON array: {e}")))
}

// ------------------------------------------------------------ typed rows

/// How a column comes back from its JSON.
#[derive(Clone, Copy, PartialEq)]
enum Way {
    Int,
    UInt,
    Float,
    Bool,
    Null,
    /// Text, cast to the text type the column was.
    Text,
    /// Parsed from its text by Arrow, or left as text if that fails.
    Parse,
    /// Left as text.
    AsText,
}

fn way(t: &DataType) -> Way {
    match t {
        DataType::Int8 | DataType::Int16 | DataType::Int32 | DataType::Int64 => Way::Int,
        DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => Way::UInt,
        DataType::Float16 | DataType::Float32 | DataType::Float64 => Way::Float,
        DataType::Boolean => Way::Bool,
        DataType::Null => Way::Null,
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => Way::Text,
        // A dictionary of text is its text, cast back into a dictionary.
        DataType::Dictionary(_, values) if matches!(values.as_ref(), DataType::Utf8 | DataType::LargeUtf8) => Way::Text,
        DataType::Decimal32(..)
        | DataType::Decimal64(..)
        | DataType::Decimal128(..)
        | DataType::Decimal256(..)
        | DataType::Date32
        | DataType::Date64
        | DataType::Time32(_)
        | DataType::Time64(_)
        | DataType::Timestamp(..) => Way::Parse,
        _ => Way::AsText,
    }
}

/// The columns of some lines in the shape JSON gives them: integers,
/// floats, booleans, or text.
fn raw_columns(schema: &Schema, text: &[u8], path: &Path) -> Result<Vec<ArrayRef>> {
    let n = schema.fields().len();
    let ways: Vec<Way> = schema.fields().iter().map(|f| way(f.data_type())).collect();
    let mut cells: Vec<Vec<Value>> = vec![Vec::new(); n];
    let wrong = |what: &str| Error::Io(path.display().to_string(), std::io::Error::other(what.to_string()));
    for line in text.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
        let values: Vec<Value> = serde_json::from_slice(line).map_err(|e| bad_line(path, e))?;
        if values.len() != n {
            return Err(wrong(&format!("a row of {} values in a result of {n} columns", values.len())));
        }
        for (c, v) in values.into_iter().enumerate() {
            cells[c].push(v);
        }
    }
    let text_of = |v: &Value| match v {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    };
    ways.iter()
        .zip(cells)
        .map(|(way, values)| -> Result<ArrayRef> {
            Ok(match way {
                Way::Int => Arc::new(
                    values
                        .iter()
                        .map(|v| match v {
                            Value::Null => Ok(None),
                            v => v.as_i64().map(Some).ok_or_else(|| wrong(&format!("{v} where an integer was"))),
                        })
                        .collect::<Result<Int64Array>>()?,
                ),
                Way::UInt => Arc::new(
                    values
                        .iter()
                        .map(|v| match v {
                            Value::Null => Ok(None),
                            v => v.as_u64().map(Some).ok_or_else(|| wrong(&format!("{v} where an integer was"))),
                        })
                        .collect::<Result<UInt64Array>>()?,
                ),
                // A float JSON cannot say is its word: NaN, inf, -inf.
                Way::Float => Arc::new(
                    values
                        .iter()
                        .map(|v| match v {
                            Value::Null => Ok(None),
                            Value::String(s) => s.parse::<f64>().map(Some).map_err(|_| wrong(&format!("{s:?} where a float was"))),
                            v => v.as_f64().map(Some).ok_or_else(|| wrong(&format!("{v} where a float was"))),
                        })
                        .collect::<Result<Float64Array>>()?,
                ),
                Way::Bool => Arc::new(
                    values
                        .iter()
                        .map(|v| match v {
                            Value::Null => Ok(None),
                            v => v.as_bool().map(Some).ok_or_else(|| wrong(&format!("{v} where a boolean was"))),
                        })
                        .collect::<Result<BooleanArray>>()?,
                ),
                Way::Null => Arc::new(NullArray::new(values.len())),
                Way::Text | Way::Parse | Way::AsText => Arc::new(values.iter().map(text_of).collect::<StringArray>()),
            })
        })
        .collect()
}

/// Groups of raw columns as batches of the schema's types. A column
/// that is parsed from its text is parsed in every group or, if any
/// group refuses, left as text in all of them, so every batch has one
/// schema.
fn typed(schema: &SchemaRef, groups: Vec<Vec<ArrayRef>>, path: &Path) -> Result<Batches> {
    let options = arrow_cast::CastOptions { safe: false, ..Default::default() };
    let mut fields: Vec<Field> = Vec::with_capacity(schema.fields().len());
    let mut columns: Vec<Vec<ArrayRef>> = vec![Vec::with_capacity(schema.fields().len()); groups.len()];
    for (c, field) in schema.fields().iter().enumerate() {
        let target = field.data_type();
        let as_text = || Field::new(field.name(), DataType::Utf8, field.is_nullable()).with_metadata(field.metadata().clone());
        let made: Option<Vec<ArrayRef>> = match way(target) {
            Way::AsText => None,
            Way::Parse => groups.iter().map(|g| parse(&g[c], target, &options)).collect(),
            _ => Some(
                groups
                    .iter()
                    .map(|g| arrow_cast::cast_with_options(&g[c], target, &options).map_err(arrow(field.name())))
                    .collect::<Result<Vec<_>>>()?,
            ),
        };
        match made {
            Some(arrays) => {
                fields.push(field.as_ref().clone());
                for (g, a) in arrays.into_iter().enumerate() {
                    columns[g].push(a);
                }
            }
            None => {
                fields.push(as_text());
                for (g, group) in groups.iter().enumerate() {
                    columns[g].push(group[c].clone());
                }
            }
        }
    }
    let schema = Arc::new(Schema::new_with_metadata(fields, schema.metadata().clone()));
    let batches = columns
        .into_iter()
        .map(|cols| RecordBatch::try_new(schema.clone(), cols).map_err(|e| Error::Arrow(path.display().to_string(), e)))
        .collect::<Result<Vec<_>>>()?;
    Ok(Batches { schema, batches })
}

/// Text parsed as `target`, or nothing if any of it will not parse. A
/// timestamp in a time zone is parsed as an instant, offset and all, and
/// then labeled with its zone: its values are the same instants either
/// way, and the label needs no time zone database to put on.
fn parse(text: &ArrayRef, target: &DataType, options: &arrow_cast::CastOptions) -> Option<ArrayRef> {
    let words = infinities(text, target);
    if words.is_empty() {
        return parse_plain(text, target, options);
    }
    // `infinity` and `-infinity` are what an infinite date or timestamp
    // was written as: parsed without them, then put back as the largest
    // value and its negation, which is what DuckDB holds them as.
    let s = text.as_any().downcast_ref::<StringArray>()?;
    let nulled: StringArray =
        (0..s.len()).map(|i| if words.iter().any(|(at, _)| *at == i) || s.is_null(i) { None } else { Some(s.value(i)) }).collect();
    let parsed = parse_plain(&(Arc::new(nulled) as ArrayRef), target, options)?;
    let t = parsed.data_type().clone();
    let data = parsed.to_data();
    let patched = if t == DataType::Date32 {
        let a = arrow_array::Int32Array::from(data.into_builder().data_type(DataType::Int32).build().ok()?);
        let mut v: Vec<Option<i32>> = a.iter().collect();
        for &(at, up) in &words {
            v[at] = Some(if up { i32::MAX } else { -i32::MAX });
        }
        arrow_array::Int32Array::from(v).into_data()
    } else {
        let a = Int64Array::from(data.into_builder().data_type(DataType::Int64).build().ok()?);
        let mut v: Vec<Option<i64>> = a.iter().collect();
        for &(at, up) in &words {
            v[at] = Some(if up { i64::MAX } else { -i64::MAX });
        }
        Int64Array::from(v).into_data()
    };
    Some(make_array(patched.into_builder().data_type(t).build().ok()?))
}

/// Where a column of dates or timestamps says `infinity` (true) or
/// `-infinity` (false).
fn infinities(text: &ArrayRef, target: &DataType) -> Vec<(usize, bool)> {
    if !matches!(target, DataType::Date32 | DataType::Date64 | DataType::Timestamp(..)) {
        return Vec::new();
    }
    let Some(s) = text.as_any().downcast_ref::<StringArray>() else { return Vec::new() };
    (0..s.len())
        .filter(|&i| !s.is_null(i))
        .filter_map(|i| match s.value(i) {
            "infinity" => Some((i, true)),
            "-infinity" => Some((i, false)),
            _ => None,
        })
        .collect()
}

fn parse_plain(text: &ArrayRef, target: &DataType, options: &arrow_cast::CastOptions) -> Option<ArrayRef> {
    match target {
        DataType::Timestamp(unit, Some(_)) => {
            let instants = arrow_cast::cast_with_options(text, &DataType::Timestamp(*unit, None), options).ok()?;
            let data = instants.to_data().into_builder().data_type(target.clone()).build().ok()?;
            Some(make_array(data))
        }
        _ => arrow_cast::cast_with_options(text, target, options).ok(),
    }
}

/// Lines read from an unpacked member, for tests.
#[cfg(test)]
pub(crate) fn lines_of(text: &[u8]) -> Vec<String> {
    use std::io::BufRead;
    text.lines().map(|l| l.unwrap()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::builder::{Int64Builder, ListBuilder};
    use arrow_array::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("zsql-lines-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn write(dir: &Path, rows: &Batches) -> Layout {
        let mut w = LineWriter::create(dir, &rows.schema).unwrap();
        for b in &rows.batches {
            w.write(b).unwrap();
        }
        w.finish().unwrap()
    }

    fn numbered(n: i64) -> Batches {
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false), Field::new("name", DataType::Utf8, true)]));
        let mut batches = Vec::new();
        let mut at = 0;
        while at < n {
            let k = (n - at).min(777);
            let ids = Int64Array::from_iter_values(at..at + k);
            let names: StringArray = (at..at + k).map(|i| if i % 7 == 0 { None } else { Some(format!("row, \"{i}\"")) }).collect();
            batches.push(RecordBatch::try_new(schema.clone(), vec![Arc::new(ids), Arc::new(names)]).unwrap());
            at += k;
        }
        Batches { schema, batches }
    }

    /// Members of a thousand rows, whatever size the batches arrived in;
    /// the whole file is one gzip of every line; a page is the lines it
    /// covers, from members that cover it, wherever it starts and ends.
    #[test]
    fn rows_are_kept_in_members_and_paged_by_them() {
        let d = dir("members");
        let rows = numbered(2_500);
        let layout = write(&d, &rows);
        assert_eq!(layout.rows, 2_500);
        assert_eq!(layout.members.iter().map(|m| m.rows).collect::<Vec<_>>(), vec![1000, 1000, 500]);
        assert_eq!(layout.members[1].offset, layout.members[0].len, "end to end");
        let lines = Lines::open(&d).unwrap();
        let mut whole = Vec::new();
        lines
            .each_gzip(|piece| {
                whole.extend_from_slice(&piece);
                Ok(())
            })
            .unwrap();
        let all = lines_of(&unpack(&whole, &d).unwrap());
        assert_eq!(all.len(), 2_500, "the file is one gzip of every row");
        assert_eq!(all[0], "[0,null]");
        assert_eq!(all[1], r#"[1,"row, \"1\""]"#);

        for (offset, limit) in [(0, 1000), (0, 10), (995, 10), (1000, 1000), (2_400, 500), (2_499, 1), (2_500, 10), (0, u64::MAX)] {
            let (text, n) = lines.page(offset, limit).unwrap();
            let got = lines_of(&text);
            let want: Vec<String> = all.iter().skip(offset as usize).take(limit.min(10_000) as usize).cloned().collect();
            assert_eq!((got.len() as u64, &got), (n, &want), "page {offset}+{limit}");
        }
        let mut plain = Vec::new();
        lines
            .each_plain(|text| {
                plain.extend_from_slice(&text);
                Ok(())
            })
            .unwrap();
        assert_eq!(lines_of(&plain), all);
        let back = lines.batches().unwrap();
        assert_eq!(back.schema, rows.schema);
        assert_eq!(back.num_rows(), 2_500);
        assert_eq!(back.to_text().unwrap().rows, rows.to_text().unwrap().rows);
        assert_eq!(lines.page_batches(999, 3).unwrap().to_text().unwrap().rows, rows.to_text().unwrap().rows[999..1002]);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A result opened is read to its end even if it is removed while it
    /// is read, as an evicted or swept one is; and rows that are not the
    /// ones their layout describes are refused at open.
    /// The first rows of a result are read from the members that hold
    /// them and no others.
    #[test]
    fn the_first_rows_are_read_without_the_rest() {
        let d = dir("first");
        write(&d, &numbered(5_000));
        let lines = Lines::open(&d).unwrap();
        let read = |rows: u64| {
            let (mut members, mut text) = (0, Vec::new());
            lines
                .first_plain(rows, |piece| {
                    members += 1;
                    text.extend_from_slice(&piece);
                    Ok(())
                })
                .unwrap();
            (members, text.split(|b| *b == b'\n').filter(|l| !l.is_empty()).count())
        };
        assert_eq!(read(1_002), (2, 2_000), "the two members the first 1,002 rows are in");
        assert_eq!(read(1_000), (1, 1_000));
        assert_eq!(read(1), (1, 1_000));
        assert_eq!(read(0), (0, 0));
        assert_eq!(read(u64::MAX), (5, 5_000));
    }

    #[test]
    fn an_open_result_outlives_its_removal() {
        let d = dir("removed");
        write(&d, &numbered(5_000));
        let lines = Lines::open(&d).unwrap();
        let mut first = true;
        let mut text = Vec::new();
        lines
            .csv(false, |piece| {
                if first {
                    std::fs::remove_dir_all(&d).unwrap();
                    first = false;
                }
                text.extend_from_slice(&piece);
                Ok(())
            })
            .unwrap();
        assert!(!d.exists());
        assert_eq!(String::from_utf8(text).unwrap().lines().count(), 5_001, "every row, after the directory went");

        let d = dir("mismatch");
        write(&d, &numbered(2_000));
        std::fs::OpenOptions::new().append(true).open(rows_file(&d)).unwrap().write_all(b"more").unwrap();
        let said = Lines::open(&d).unwrap_err().to_string();
        assert!(said.contains("not the ones their layout describes"), "{said}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Members packed on the pool land in order, however many are in
    /// flight and however many writes share the pool at once.
    #[test]
    fn members_packed_at_once_land_in_order() {
        let writes: Vec<_> = (0..3)
            .map(|w| {
                std::thread::spawn(move || {
                    let d = dir(&format!("order-{w}"));
                    let n = 60_000 + w * 123;
                    let rows = numbered(n);
                    let layout = write(&d, &rows);
                    assert_eq!(layout.members.len() as i64, (n + 999) / 1000, "more members than are ever in flight at once");
                    let mut at = 0;
                    for m in &layout.members {
                        assert_eq!(m.offset, at, "end to end, in order");
                        at += m.len;
                    }
                    let back = Lines::open(&d).unwrap().batches().unwrap();
                    assert_eq!(back.to_text().unwrap().rows, rows.to_text().unwrap().rows);
                    let _ = std::fs::remove_dir_all(&d);
                })
            })
            .collect();
        for w in writes {
            w.join().unwrap();
        }
    }

    /// CSV, plain and gzipped, is the header and every row, quoted where
    /// it has to be, in order across members made on many threads.
    #[test]
    fn a_result_goes_out_as_csv() {
        let d = dir("csv");
        write(&d, &numbered(2_100));
        let lines = Lines::open(&d).unwrap();
        let mut plain = Vec::new();
        lines
            .csv(false, |b| {
                plain.extend_from_slice(&b);
                Ok(())
            })
            .unwrap();
        let text = String::from_utf8(plain).unwrap();
        let rows: Vec<&str> = text.lines().collect();
        assert_eq!(rows.len(), 2_101);
        assert_eq!(rows[0], "id,name");
        assert_eq!(rows[1], "0,");
        assert_eq!(rows[2], r#"1,"row, ""1""""#);
        assert_eq!(rows[2_100], r#"2099,"row, ""2099""""#);
        let mut gz = Vec::new();
        lines
            .csv(true, |b| {
                gz.extend_from_slice(&b);
                Ok(())
            })
            .unwrap();
        assert_eq!(String::from_utf8(unpack(&gz, &d).unwrap()).unwrap(), text, "gzipped, the same text");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Typed rows come back by the schema: what JSON has as itself, what
    /// Arrow can parse from its text as its type, and the rest as text.
    #[test]
    fn typed_rows_come_back_by_the_schema() {
        let mut lists = ListBuilder::new(Int64Builder::new());
        lists.append_value([Some(1), None]);
        lists.append_null();
        let inner: Vec<(Arc<Field>, ArrayRef)> =
            vec![(Arc::new(Field::new("a", DataType::Int64, true)), Arc::new(Int64Array::from(vec![Some(7), None])))];
        let columns: Vec<(&str, ArrayRef)> = vec![
            ("i8", Arc::new(Int8Array::from(vec![Some(-3), None]))),
            ("i64", Arc::new(Int64Array::from(vec![Some(9_007_199_254_740_993), None]))),
            ("u64", Arc::new(UInt64Array::from(vec![Some(u64::MAX), None]))),
            ("f32", Arc::new(Float32Array::from(vec![Some(1.5), None]))),
            ("f64", Arc::new(Float64Array::from(vec![Some(f64::NAN), Some(f64::NEG_INFINITY)]))),
            ("b", Arc::new(BooleanArray::from(vec![Some(true), None]))),
            ("s", Arc::new(StringArray::from(vec![Some("paid"), None]))),
            ("ls", Arc::new(LargeStringArray::from(vec![Some("x"), None]))),
            ("d128", Arc::new(Decimal128Array::from(vec![Some(12_500_000_000), None]).with_precision_and_scale(38, 9).unwrap())),
            (
                "d256",
                arrow_cast::cast(
                    &Decimal128Array::from(vec![Some(-125), None]).with_precision_and_scale(38, 2).unwrap(),
                    &DataType::Decimal256(76, 2),
                )
                .unwrap(),
            ),
            ("date", Arc::new(Date32Array::from(vec![Some(20_455), None]))),
            ("date64", Arc::new(Date64Array::from(vec![Some(1_767_312_000_000), None]))),
            ("time", Arc::new(Time64MicrosecondArray::from(vec![Some(11_045_123_456), None]))),
            ("ts", Arc::new(TimestampMicrosecondArray::from(vec![Some(1_767_323_045_123_456), None]))),
            ("tsz", Arc::new(TimestampMicrosecondArray::from(vec![Some(1_767_323_045_123_456), None]).with_timezone("UTC"))),
            ("tsny", Arc::new(TimestampMillisecondArray::from(vec![Some(1_767_323_045_123), None]).with_timezone("-05:00"))),
            ("list", Arc::new(lists.finish())),
            ("st", Arc::new(StructArray::from(inner))),
            ("bin", Arc::new(BinaryArray::from(vec![Some(&b"\x01\xff"[..]), None]))),
            ("nul", Arc::new(NullArray::new(2))),
        ];
        let schema = Arc::new(Schema::new(columns.iter().map(|(n, a)| Field::new(*n, a.data_type().clone(), true)).collect::<Vec<_>>()));
        let batch = RecordBatch::try_new(schema.clone(), columns.into_iter().map(|(_, a)| a).collect()).unwrap();
        let rows = Batches { schema: schema.clone(), batches: vec![batch.clone()] }.printing_decimals_trimmed();

        let d = dir("typed");
        write(&d, &rows);
        let back = Lines::open(&d).unwrap().batches().unwrap();
        let texts = ["list", "st", "bin"];
        for (was, now) in rows.schema.fields().iter().zip(back.schema.fields()) {
            if texts.contains(&was.name().as_str()) {
                assert_eq!(now.data_type(), &DataType::Utf8, "{} comes back as text", was.name());
            } else {
                assert_eq!(now.as_ref(), was.as_ref(), "{} comes back as itself, metadata and all", was.name());
            }
        }
        let b = &back.batches[0];
        for (c, field) in rows.schema.fields().iter().enumerate() {
            if texts.contains(&field.name().as_str()) || field.name() == "f64" {
                continue;
            }
            assert_eq!(b.column(c).to_data(), batch.column(c).to_data(), "{} has the same values", field.name());
        }
        let f = b.column_by_name("f64").unwrap().as_any().downcast_ref::<Float64Array>().unwrap();
        assert!(f.value(0).is_nan() && f.value(1) == f64::NEG_INFINITY, "the floats JSON cannot say");
        let st = b.column_by_name("st").unwrap().as_any().downcast_ref::<StringArray>().unwrap();
        assert_eq!((st.value(0), st.is_null(1)), (r#"{"a":7}"#, false), "a nested value is its JSON");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// An infinite date or timestamp is kept as `infinity` or
    /// `-infinity` and comes back as the value it was, so the column
    /// keeps its type; a column that does fall back to text keeps its
    /// field's metadata.
    #[test]
    fn infinities_come_back_and_text_keeps_its_metadata() {
        let columns: Vec<(&str, ArrayRef)> = vec![
            ("d", Arc::new(Date32Array::from(vec![Some(i32::MAX), Some(-i32::MAX), Some(20_455), None]))),
            (
                "ts",
                Arc::new(
                    TimestampMicrosecondArray::from(vec![Some(i64::MAX), Some(i64::MIN), Some(1_767_323_045_123_456), None])
                        .with_timezone("UTC"),
                ),
            ),
        ];
        let mut fields: Vec<Field> = columns.iter().map(|(n, a)| Field::new(*n, a.data_type().clone(), true)).collect();
        let mut lists = ListBuilder::new(Int64Builder::new());
        for _ in 0..4 {
            lists.append_value([Some(1)]);
        }
        let marked = std::collections::HashMap::from([("zsql.note".to_string(), "kept".to_string())]);
        fields.push(Field::new("list", lists.finish().data_type().clone(), true).with_metadata(marked.clone()));
        let mut lists = ListBuilder::new(Int64Builder::new());
        for _ in 0..4 {
            lists.append_value([Some(1)]);
        }
        let mut arrays: Vec<ArrayRef> = columns.into_iter().map(|(_, a)| a).collect();
        arrays.push(Arc::new(lists.finish()));
        let schema = Arc::new(Schema::new(fields));
        let batch = RecordBatch::try_new(schema.clone(), arrays).unwrap();
        let rows = Batches { schema: schema.clone(), batches: vec![batch] };

        let d = dir("infinite");
        write(&d, &rows);
        let lines = Lines::open(&d).unwrap();
        let (text, _) = lines.page(0, 2).unwrap();
        assert_eq!(lines_of(&text), [r#"["infinity","infinity",[1]]"#, r#"["-infinity","-infinity",[1]]"#]);
        let back = lines.batches().unwrap();
        assert_eq!(back.schema.field(0), schema.field(0), "dates stay dates");
        assert_eq!(back.schema.field(1), schema.field(1), "timestamps stay timestamps");
        let b = &back.batches[0];
        let dates = b.column(0).as_any().downcast_ref::<Date32Array>().unwrap();
        assert_eq!(dates.iter().collect::<Vec<_>>(), [Some(i32::MAX), Some(-i32::MAX), Some(20_455), None]);
        let ts = b.column(1).as_any().downcast_ref::<TimestampMicrosecondArray>().unwrap();
        assert_eq!(
            ts.iter().collect::<Vec<_>>(),
            [Some(i64::MAX), Some(-i64::MAX), Some(1_767_323_045_123_456), None],
            "-infinity is DuckDB's"
        );
        assert_eq!(back.schema.field(2).data_type(), &DataType::Utf8);
        assert_eq!(back.schema.field(2).metadata().get("zsql.note").map(String::as_str), Some("kept"), "text keeps its field's metadata");
        let _ = std::fs::remove_dir_all(&d);
    }
}
