//! The records of runs in a database every node of a cluster shares:
//! the contract the Postgres registry keeps. Clustered mode is not in
//! this build, and a single server keeps its jobs in `jobs`; this stays
//! for when it is.

use crate::error::Result;
use crate::record::Record;

/// The records of runs.
pub trait Registry: Send + Sync {
    /// A new record. Its id is the caller's and must not be taken.
    fn insert(&self, record: &Record) -> Result<()>;

    /// The record as it now stands, in place of what was kept under its id.
    fn save(&self, record: &Record) -> Result<()>;

    fn get(&self, id: &str) -> Result<Option<Record>>;

    /// The newest result that answers `cache_key` now: succeeded, not
    /// dirty, not expired.
    fn cached(&self, cache_key: &str) -> Result<Option<Record>>;

    /// A run of `cache_key` that has not ended, for an identical request
    /// to attach to.
    fn in_flight(&self, cache_key: &str) -> Result<Option<Record>>;

    /// Ends every run this node had queued or running, as failed with
    /// `why`: what a node does when it starts, since nothing it was
    /// running survived. How many it ended.
    fn fail_unfinished(&self, hostname: &str, why: &str) -> Result<usize>;

    /// Says these runs are alive: each is marked as seen now. A node
    /// names the runs a thread of its own actually holds, so a record
    /// left unfinished by anything else stops being marked and is ended.
    fn touch(&self, ids: &[String]) -> Result<()>;

    /// Ends, as failed with `why`, every run that is queued or running
    /// and has not been seen for `quiet_for`: its node stopped, or was
    /// replaced under another name, and nothing is running it. How many.
    fn fail_abandoned(&self, quiet_for: std::time::Duration, why: &str) -> Result<usize>;

    /// Marks as dirty every result of `datasource_uid` in `org_uid`
    /// that read any of `tables`, in one project or, with `None`, in
    /// all of them. A run still in flight is marked too, so what it
    /// returns does not answer either. How many were marked.
    fn mark_dirty(&self, org_uid: &str, project_uid: Option<&str>, datasource_uid: &str, tables: &[String]) -> Result<usize>;

    /// What a result run again does to the ones under its cache key it
    /// replaced. One that never expired ends now: it is marked dirty and
    /// its `expires_at` is now, so it is cleared away at the next sweep.
    /// Any other expires no later than `newer` does, and is read by its
    /// id until then. How many changed.
    fn supersede(&self, newer: &Record) -> Result<usize>;

    /// Results that no longer answer, dirty or expired, and are still
    /// in the object store: at most `limit` of them.
    fn stale_objects(&self, limit: usize) -> Result<Vec<Record>>;

    /// Forgets records nobody will ask about again, where the records
    /// are this registry's own to forget. How many.
    fn prune(&self) -> Result<usize>;
}
