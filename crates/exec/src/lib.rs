//! Running a planned query and keeping its rows.
//!
//! The planner says what to run and where; `zsql-datasource` runs it; this
//! crate decides whether to run it at all, keeps what came back, and
//! finds it again. A result is customer data: it lives where the caller
//! says (the command line puts it under the user's home, outside any
//! repository), it is never deployed, and it is immutable once written.
//! See `docs/run.md`.
//!
//! The store is a layout, not a database: a result is a directory named
//! by its cache key holding `rows.jsonl.gz`, `rows.json` and
//! `manifest.json`, the manifest written last as the commit marker.
//! Nothing is updated in place, so a copy of the directory is a copy of
//! the store.
//!
//! The rows are kept as the bytes a response sends: JSON lines in gzip
//! members of a thousand rows, with a layout that says where each member
//! is and what types the rows were read as (`lines`). A hit sends members
//! as they lie; a reader that wants Arrow decodes them by the schema. See
//! `docs/cache-format.md`.

mod engine;
mod error;
mod jobs;
pub mod json;
mod lines;
mod manifest;
mod objects;
mod postgres;
mod record;
mod registry;
mod requests;
mod runs;
mod store;

pub use engine::{cache_key, sha256, CacheStatus, Connector, Engine, Limit, Outcome, RunRequest, DEFAULT_CAP, DEFAULT_TTL, NEVER_EXPIRES};
pub use engine::{hostname, parse_rfc3339, rfc3339};
pub use error::{Error, Result};
pub use jobs::{now_ms, Group, JobFilter, JobRow, Jobs, NewPrep, PrepRow, SampleEntry, SampleRow, SecretKey, MAX_ATTEMPTS};
pub use lines::rows_file;
pub use lines::{layout_file, Layout, Lines, Member, LAYOUT_FILE, MEMBER_ROWS, ROWS_FILE};
pub use manifest::{Column, Lineage, Manifest, Timings, MANIFEST_FORMAT, ROWS_FORMAT};
pub use objects::{Objects, PREFIX};
pub use postgres::{Postgres, Settings as PostgresSettings, TABLE};
pub use record::reason;
pub use record::{run_cache_key, sample_id, Kind, Record, Status, DEFAULT_ORG};
pub use registry::Registry;
pub use requests::{RequestFilter, RequestRow, Requests};
pub use runs::{How, Limits, Opened, Opener, Resolver, Runs, SampleAsk, Submit, Watcher, RESTARTED};
pub use store::{page, Store, Stored, Writing};
