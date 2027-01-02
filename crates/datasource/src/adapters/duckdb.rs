//! DuckDB in this process, linked and bundled: a file opened read-only,
//! a statement run through its Arrow interface, every cell rendered to
//! text by Arrow's own formatter so a date, a decimal or a struct prints
//! as DuckDB would print it. The one adapter that costs a build: the
//! engine is C++ and compiles in with the crate, which is the decision
//! `docs/introspection.md` records.
//!
//! Read-only is DuckDB's, not only the guard's: the file is opened in
//! `READ_ONLY` mode, so a write fails inside the engine. A statement
//! past the timeout is interrupted through the engine's own handle.
//!
//! The extensions are the ones built in (ICU, JSON, Parquet), and no
//! other: nothing is downloaded or loaded at query time, whatever a
//! statement asks. DuckDB fetches and loads an extension itself the first
//! time a statement needs one, which bound `strftime(current_date, ...)`
//! wrongly while ICU was loading and crashed the server when queries
//! loaded it at once. So autoloading and autoinstalling are off, `LOAD`
//! and `INSTALL` find no directory and no repository, and the settings
//! are locked so no statement turns any of it back on.

use crate::{Access, Batches, Connection, Error, Result, Rows, Sink, Source};
use std::path::PathBuf;

// Why this crate names a symbol it never calls.
//
// `libduckdb-sys` takes the one object that registers DuckDB's linked
// extensions out of the DuckDB library and links it whole-archive,
// because nothing inside the library references it and the linker
// would drop it, leaving the extensions unregistered. That object
// calls `duckdb_register_static_extensions`, which is defined back in
// the library; cargo bundles the library into an rlib, and rustc emits
// that rlib before the extracted archive.
//
// GNU ld reads the line once. At the rlib nothing wants the symbol
// yet, so the member that defines it is skipped, and the reference
// arrives with nothing left to answer it. LLD keeps every archive's
// symbols and fetches a member whenever a later reference turns up, so
// it does not care about the order: rustc links this target's glibc
// builds with its bundled LLD, and macOS with Apple's linker, which
// is why only musl ever failed.
//
// A reference from this crate is compiled into an object file, and a
// crate's own objects precede every rlib on the line. That makes the
// member load whatever the linker. It replaces a `-Wl,-u` flag in
// `.cargo/config.toml`, which an exported `RUSTFLAGS` would have
// silently discarded and which a build from outside the checkout
// never saw at all.
//
// Found 2026-10-25, when the first release to bundle DuckDB failed to
// link on both Linux targets. Drop it when `libduckdb-sys` orders the
// two itself.
extern "C" {
    fn duckdb_register_static_extensions() -> i32;
}

// Never called: the reference is the point, and `used` keeps it from
// being optimised away before the linker sees it.
#[used]
static KEEP_STATIC_EXTENSIONS: unsafe extern "C" fn() -> i32 = duckdb_register_static_extensions;

/// Where DuckDB looks for extensions to load and fetch: under `/dev/null`,
/// which is never a directory.
const NO_EXTENSIONS: &str = "/dev/null/zsql-duckdb-extensions";

/// DuckDB's refusal of a statement that needs an extension this build
/// leaves out, in zsql's words: its own advice (`INSTALL`, `LOAD`,
/// turning autoloading on) is what zsql does not allow.
fn extension_refusal(why: &str) -> Option<String> {
    let lower = why.to_lowercase();
    let named = |after: &str| {
        let at = lower.find(after)? + after.len();
        let name: String =
            lower[at..].trim_start_matches(['"', '\'', ' ']).chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
        (!name.is_empty()).then_some(name)
    };
    let extension = named("but it exists in the ")
        .or_else(|| lower.contains("extension").then(|| named("install ")).flatten())
        .or_else(|| lower.contains("extension").then(|| named("load ")).flatten())
        .or_else(|| named("extension \""))?;
    Some(format!(
        "this needs DuckDB's {extension} extension, which zsql does not include; zsql installs and loads no extension at query time (built in: icu, json, parquet)"
    ))
}

pub struct DuckDb {
    conn: duckdb::Connection,
    uid: String,
    timeout: std::time::Duration,
    access: Access,
}

impl DuckDb {
    pub fn open(conn: &Connection) -> Result<DuckDb> {
        let file: PathBuf = conn.file.clone().ok_or_else(|| Error::Missing(conn.uid.clone(), "file"))?;
        if !file.exists() {
            return Err(Error::Connect(conn.uid.clone(), format!("{} does not exist", file.display())));
        }
        let refused = |e: duckdb::Error| Error::Connect(conn.uid.clone(), e.to_string());
        let config = duckdb::Config::default()
            // A writable open takes the file from every other process,
            // so it is only for a caller that means to write.
            .access_mode(if conn.access == Access::Writable { duckdb::AccessMode::ReadWrite } else { duckdb::AccessMode::ReadOnly })
            .and_then(|c| c.enable_autoload_extension(false))
            .and_then(|c| c.with("autoinstall_known_extensions", "false"))
            // Under a path that can never be a directory: nothing to LOAD,
            // nowhere to INSTALL to, and no repository to fetch from.
            .and_then(|c| c.with("extension_directory", NO_EXTENSIONS))
            .and_then(|c| c.with("custom_extension_repository", NO_EXTENSIONS))
            .and_then(|c| c.with("autoinstall_extension_repository", NO_EXTENSIONS))
            .map_err(refused)?;
        let db = duckdb::Connection::open_with_flags(&file, config).map_err(refused)?;
        db.execute_batch("SET lock_configuration = true").map_err(refused)?;
        Ok(DuckDb { conn: db, uid: conn.uid.clone(), timeout: conn.timeout(), access: conn.access })
    }
}

impl DuckDb {
    /// The statement's batches as the engine made them, under the row
    /// cap and the timeout.
    fn run(&mut self, sql: &str, max_rows: usize) -> Result<Batches> {
        let uid = self.uid.clone();
        self.execute(sql, |schema, batches| crate::batch::collect(&uid, schema, batches.map(Ok::<_, duckdb::Error>), max_rows))
    }

    /// The statement executed and its batches given to `each` as the
    /// engine produces them, all under the timeout: the watcher stays
    /// until the last batch has been taken.
    fn execute<T>(
        &mut self,
        sql: &str,
        each: impl FnOnce(arrow_schema::SchemaRef, &mut dyn Iterator<Item = arrow_array::RecordBatch>) -> Result<T>,
    ) -> Result<T> {
        self.access.check(sql)?;
        let uid = self.uid.clone();
        let fail = |e: duckdb::Error| {
            let why = e.to_string();
            Error::Query(uid.clone(), extension_refusal(&why).unwrap_or(why))
        };
        // The timeout: a watcher interrupts the engine, which then answers
        // the statement with an error naming the interrupt.
        let handle = self.conn.interrupt_handle();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let timeout = self.timeout;
        let watcher = std::thread::spawn(move || {
            if stop_rx.recv_timeout(timeout).is_err() {
                handle.interrupt();
            }
        });
        let outcome = (|| {
            let mut stmt = self.conn.prepare(sql).map_err(fail)?;
            let mut batches = stmt.query_arrow([]).map_err(fail)?;
            // The schema comes from the executed statement: before
            // execution the statement has none to give.
            let schema = batches.get_schema();
            each(schema, &mut batches)
        })();
        let _ = stop_tx.send(());
        let _ = watcher.join();
        match outcome {
            Err(Error::Query(u, why)) if why.to_lowercase().contains("interrupt") => {
                Err(Error::Query(u, format!("no answer within {}s; interrupted", timeout.as_secs())))
            }
            other => other,
        }
    }
}

impl Source for DuckDb {
    fn canceller(&self) -> Option<crate::Canceller> {
        let handle = self.conn.interrupt_handle();
        Some(Box::new(move || handle.interrupt()))
    }

    fn set_timeout(&mut self, timeout: std::time::Duration) -> Result<()> {
        self.timeout = timeout;
        Ok(())
    }

    /// Every cell rendered to text by Arrow's own formatter, so a date,
    /// a decimal or a struct prints as DuckDB would print it.
    fn query(&mut self, sql: &str, max_rows: usize) -> Result<Rows> {
        self.run(sql, max_rows)?.to_text()
    }

    fn batches(&mut self, sql: &str, max_rows: usize) -> Result<Batches> {
        self.run(sql, max_rows)
    }

    fn stream(&mut self, sql: &str, sink: &mut dyn Sink) -> Result<()> {
        self.execute(sql, |schema, batches| {
            sink.schema(&schema)?;
            for batch in batches {
                if batch.num_rows() > 0 {
                    sink.batch(batch)?;
                }
            }
            Ok(())
        })
    }

    fn adapter(&self) -> &str {
        "duckdb"
    }
}
