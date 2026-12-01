use crate::{Batches, Connection, Error, Result, Rows};
use arrow_array::RecordBatch;
use arrow_schema::SchemaRef;

/// Where a result goes as it arrives: a file being written, a response
/// being sent. A read hands over one batch at a time and holds no more
/// than that, so what bounds a result is where it is going and not the
/// memory of whoever fetched it.
pub trait Sink {
    /// Once, before any batch, and for a result with no rows too: the
    /// columns and their types.
    fn schema(&mut self, schema: &SchemaRef) -> Result<()>;

    /// Each batch, in order. An error ends the read: the transport stops
    /// fetching and the error is the read's.
    fn batch(&mut self, batch: RecordBatch) -> Result<()>;

    /// How many rows a statement that returned none changed, from a
    /// transport whose warehouse says. Not every one does.
    fn affected(&mut self, _rows: u64) -> Result<()> {
        Ok(())
    }
}

/// Whether `sql` is one statement: nothing follows a semicolon but
/// space, with what is inside a string or a comment not counted.
pub fn single_statement(sql: &str) -> bool {
    let text = skeleton(sql);
    let trimmed = text.trim().trim_end_matches(';').trim();
    !trimmed.is_empty() && !trimmed.contains(';')
}

/// The row cap a read is given when it is to have none.
const UNBOUNDED: usize = usize::MAX - 1;

/// One read-only statement in, rows out. Implemented once per transport,
/// which is three implementations for thirteen adapters.
/// Stops a running statement, from any thread. Calling it again does
/// nothing more.
pub type Canceller = Box<dyn Fn() + Send + Sync>;

/// A cancel asked of a connection, for a transport that waits on its
/// warehouse in a loop: the loop looks at it as it looks at its deadline,
/// and sends the warehouse's own cancel. Once raised it stays raised: a
/// connection a cancel was asked of is not used again.
#[derive(Clone, Default)]
pub(crate) struct Stop(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Stop {
    pub(crate) fn asked(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// What raises it, from any thread.
    pub(crate) fn canceller(&self) -> Canceller {
        let flag = self.0.clone();
        Box::new(move || flag.store(true, std::sync::atomic::Ordering::SeqCst))
    }

    /// Sleeps `d`, waking early when a cancel is asked.
    pub(crate) fn sleep(&self, d: std::time::Duration) {
        let until = std::time::Instant::now() + d;
        while !self.asked() {
            let left = until.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return;
            }
            std::thread::sleep(left.min(std::time::Duration::from_millis(50)));
        }
    }

    /// The error of a statement stopped by a cancel.
    pub(crate) fn error(uid: &str) -> Error {
        Error::Query(uid.to_string(), "cancelled".into())
    }
}

pub trait Source: Send {
    /// Runs `sql` and returns at most `max_rows` rows, refusing rather
    /// than truncating past it so a caller never averages a partial
    /// answer. Implementations call [`read_only`] first.
    fn query(&mut self, sql: &str, max_rows: usize) -> Result<Rows>;

    /// The same read with its types kept: what a result that is stored
    /// or handed on is made of. A transport that only has text answers
    /// with `Utf8` columns, which is what this default does.
    fn batches(&mut self, sql: &str, max_rows: usize) -> Result<Batches> {
        Ok(Batches::from_text(&self.query(sql, max_rows)?))
    }

    /// The same read handed over as it arrives, a batch at a time, with
    /// no row cap of its own: a statement that should return fewer rows
    /// says so in its SQL, and a sink that has had enough answers with an
    /// error. Every adapter here fetches incrementally; this default,
    /// which reads the whole result first, is for an implementation that
    /// has nothing better.
    fn stream(&mut self, sql: &str, sink: &mut dyn Sink) -> Result<()> {
        let all = self.batches(sql, UNBOUNDED)?;
        sink.schema(&all.schema)?;
        for batch in all.batches {
            sink.batch(batch)?;
        }
        Ok(())
    }

    /// What stops the statement this connection is running, from another
    /// thread: the warehouse's own cancel, where this transport can send
    /// one. `None` and a cancel is seen only when the next rows arrive,
    /// or at the statement's timeout.
    fn canceller(&self) -> Option<Canceller> {
        None
    }

    /// Gives the next statement on this connection `timeout` in place of
    /// the datasource's `query_timeout`: what a run that waited in a queue
    /// has left of its deadline. A connection kept for reuse is handed on
    /// with the time its next run has, not the time its first one had.
    fn set_timeout(&mut self, timeout: std::time::Duration) -> Result<()> {
        let _ = timeout;
        Ok(())
    }

    /// The adapter's name, for an error that says where it happened.
    fn adapter(&self) -> &str;

    /// How the last read travelled: `native` for a wire protocol or an
    /// engine in this process, `rest` for a warehouse's HTTP API, `adbc`
    /// for its driver. Kept with a stored result, because the same
    /// datasource can answer through two of them.
    fn transport(&self) -> &str {
        "native"
    }

    /// What a caller should be told about this connection that is not an
    /// error: that `prefer` ended plaintext, for one.
    fn warnings(&self) -> &[String] {
        &[]
    }

    /// The connection this was opened from, for a catalog read that
    /// needs more than the adapter's name: BigQuery's project and location.
    fn connection(&self) -> Option<&Connection> {
        None
    }
}

/// How far a connection is trusted with a statement.
///
/// A command reading a catalog or sampling values is handed statements
/// this crate wrote or an author typed, and checks each for being a
/// read. A server that runs statements for the service in front of it
/// checks nothing: what may be done to a database is the database's to
/// say, through the credential it was given.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Access {
    /// Each statement is checked for being a read, and an engine that
    /// can be opened read-only is.
    #[default]
    ReadOnly,
    /// No statement is checked. An engine in this process is still
    /// opened for reading where opening it for writing would lock its
    /// file against everyone else, which is DuckDB.
    Unchecked,
    /// No statement is checked, and every engine is opened for writing.
    Writable,
}

impl Access {
    /// Refuses a statement that is not a read, when statements are checked.
    pub fn check(self, sql: &str) -> Result<()> {
        match self {
            Access::ReadOnly => read_only(sql),
            Access::Unchecked | Access::Writable => Ok(()),
        }
    }
}

/// Refuses a statement that is not a read.
///
/// `zsql` writes every statement this crate runs, so this is a second
/// pair of eyes rather than a defense: it catches a generated statement
/// that went wrong, and a `sample_sql` an author wrote by hand. The
/// protection that matters is a credential with no write grant, which the
/// documentation asks for.
pub fn read_only(sql: &str) -> Result<()> {
    let refuse = || Error::NotARead(sql.chars().take(80).collect());
    let text = skeleton(sql);
    let trimmed = text.trim().trim_end_matches(';').trim();
    if trimmed.is_empty() || trimmed.contains(';') {
        // One statement per call: a second one is how a read becomes a write.
        return Err(refuse());
    }
    let first: String = trimmed.chars().take_while(|c| c.is_ascii_alphabetic()).collect();
    const READS: [&str; 5] = ["SELECT", "WITH", "SHOW", "DESCRIBE", "PRAGMA"];
    if !READS.contains(&first.to_uppercase().as_str()) {
        return Err(refuse());
    }
    // A read can still carry a write: a data-modifying CTE, `SELECT …
    // INTO`, `INSERT … SELECT` behind a `WITH`. None of these words has a
    // place in a read, so any of them as a bare word refuses. A quoted
    // identifier was blanked with the literals, so a column called
    // `update` in quotes is not caught by this.
    const WRITES: [&str; 16] = [
        "INSERT", "UPDATE", "DELETE", "MERGE", "INTO", "CREATE", "DROP", "ALTER", "TRUNCATE", "GRANT", "REVOKE", "EXEC", "EXECUTE", "CALL",
        "COPY", "UNLOAD",
    ];
    let words = trimmed.split(|c: char| !(c.is_alphanumeric() || c == '_')).filter(|w| !w.is_empty());
    for w in words {
        if WRITES.contains(&w.to_uppercase().as_str()) {
            return Err(refuse());
        }
    }
    Ok(())
}

/// The statement with its comments removed and the inside of every string
/// literal blanked, keeping the quotes. Comments go so that a leading
/// `/* */` cannot hide what the statement starts with and a `--` cannot
/// hide what follows it; literals are blanked so that a semicolon a value
/// legitimately contains is not read as a second statement. Only
/// [`read_only`] sees this; the warehouse gets the statement as written.
fn skeleton(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut chars = sql.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
                out.push(c);
            } else {
                // Whatever a value holds, it is not syntax.
                out.push(if c == '\n' { '\n' } else { ' ' });
            }
            continue;
        }
        match c {
            '\'' | '"' => {
                quote = Some(c);
                out.push(c);
            }
            '-' if chars.peek() == Some(&'-') => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut last = ' ';
                for c in chars.by_ref() {
                    if last == '*' && c == '/' {
                        break;
                    }
                    last = c;
                }
                out.push(' ');
            }
            _ => out.push(c),
        }
    }
    out
}

/// When a read must be over: `query_timeout` from the moment it began,
/// the fetch of its rows included. A transport whose warehouse only
/// times the statement checks this between the pages it fetches, so a
/// result that is slow to arrive is under the same limit as one that is
/// slow to compute.
pub(crate) struct Deadline {
    uid: String,
    timeout: std::time::Duration,
    at: std::time::Instant,
}

impl Deadline {
    pub(crate) fn of(conn: &Connection) -> Deadline {
        Deadline { uid: conn.uid.clone(), timeout: conn.timeout(), at: std::time::Instant::now() + conn.timeout() }
    }

    pub(crate) fn passed(&self) -> bool {
        std::time::Instant::now() >= self.at
    }

    /// Refuses once the deadline has passed, with rows still to come.
    pub(crate) fn check(&self) -> Result<()> {
        if self.passed() {
            return Err(self.arriving());
        }
        Ok(())
    }

    /// The error of a read whose rows were still arriving at the deadline.
    pub(crate) fn arriving(&self) -> Error {
        Error::Query(self.uid.clone(), format!("the result was still arriving after {}s; stopped (query_timeout)", self.timeout.as_secs()))
    }
}
