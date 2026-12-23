//! Idle work: the sampling nobody is waiting for. One task refreshes
//! samples that have gone stale and, unless told not to, samples the
//! dimensions that have never had one; both only on capacity nothing
//! else is using, and less of it whenever the warehouse says it is
//! loaded. `docs/sampling.md`, "Idle work".
//!
//! Nothing is queued here. Each tick works out again what is stale and
//! what is missing, and hands the runs only the jobs that can start
//! now, so a restart loses nothing and no job waits out its deadline.

use crate::error::ApiError;
use crate::samples::{Ask, Head};
use crate::Shared;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use zsql_core::{Model, SampleStatement};
use zsql_exec::{reason, How, Status};
use zsql_semantic::SampleExpiry;

/// The priority of an idle job: below a caller's work (0) and data
/// prep's pulls (1).
pub(crate) const PRIORITY: u8 = 2;

/// Every number idle work goes by. Three are settings of the server;
/// the rest are here to be changed in one place.
#[derive(Debug, Clone)]
pub struct IdleSettings {
    /// The whole task (`ZSQL_IDLE_WORK`).
    pub on: bool,
    /// Sampling dimensions that have no sample (`ZSQL_IDLE_PRESAMPLING`).
    pub presampling: bool,
    /// The most idle jobs one datasource runs at once (`ZSQL_IDLE_MAX`).
    pub max_window: usize,
    /// How often the signals are read and jobs started.
    pub tick: Duration,
    /// The share of a datasource's idle seats idle work may take.
    pub idle_share: f64,
    /// The share of the server's seats in use past which nothing starts.
    pub busy_workers: f64,
    /// A caller's job waiting this long to start means it is busy.
    pub wait_threshold: Duration,
    /// How long nothing starts after that.
    pub hold: Duration,
    /// How much slower than last time counts as the warehouse loaded.
    pub slow_factor: f64,
    /// A datasource's pause at window 0, at first and at most.
    pub rest: Duration,
    pub rest_max: Duration,
    /// A failed key's pause, at first and at most.
    pub retry: Duration,
    pub retry_max: Duration,
    /// How long after a deploy its missing samples go before refreshes.
    pub presample_lead: Duration,
    /// One start in this many goes to pre-sampling when refresh has
    /// work too.
    pub presample_share: u64,
    /// The most an idle job may take, its time queued included.
    pub idle_deadline: Duration,
}

impl Default for IdleSettings {
    fn default() -> Self {
        IdleSettings {
            on: true,
            presampling: true,
            max_window: 4,
            tick: Duration::from_secs(5),
            idle_share: 0.5,
            busy_workers: 0.5,
            wait_threshold: Duration::from_millis(250),
            hold: Duration::from_secs(30),
            slow_factor: 2.0,
            rest: Duration::from_secs(60),
            rest_max: Duration::from_secs(3600),
            retry: Duration::from_secs(15 * 60),
            retry_max: Duration::from_secs(86_400),
            presample_lead: Duration::from_secs(3600),
            presample_share: 4,
            idle_deadline: Duration::from_secs(300),
        }
    }
}

/// A run time below this is not compared with the last: a statement
/// that takes milliseconds is twice as slow by chance.
const NOISE: i64 = 1000;

fn ms(d: Duration) -> i64 {
    d.as_millis().min(i64::MAX as u128) as i64
}

/// What is read of one datasource at a tick.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Signals {
    /// `max_concurrent_queries`.
    pub(crate) cap: usize,
    /// Statements of callers and of data prep running on it.
    pub(crate) running: usize,
    /// And those waiting.
    pub(crate) queued: usize,
    /// Idle jobs on it, running or about to.
    pub(crate) idle: usize,
    /// Whether the server's own seats are mostly taken.
    pub(crate) server_busy: bool,
    /// Whether nothing starts since a caller's job waited too long.
    pub(crate) held: bool,
}

/// How many idle jobs a datasource may have at once by what is read of
/// it, and the rule that set the number.
pub(crate) fn limit_of(s: &Signals, set: &IdleSettings) -> (usize, &'static str) {
    if s.server_busy {
        return (0, "busy_workers");
    }
    if s.queued > 0 {
        return (0, "queued");
    }
    if s.held {
        return (0, "hold");
    }
    let idle = s.cap.saturating_sub(s.running);
    let share = (idle as f64 * set.idle_share).floor() as usize;
    if share > set.max_window {
        (set.max_window, "max_window")
    } else {
        (share, "idle_share")
    }
}

/// One datasource's window: how many idle jobs it may have running,
/// moved by how its idle jobs fare.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Window {
    /// At least 1 unless it is resting.
    pub(crate) w: usize,
    /// Times in a row it has come to rest.
    rests: u32,
    /// Resting until then, in milliseconds.
    pub(crate) rest_until: Option<i64>,
    /// Starts so far: which of them go to pre-sampling.
    starts: u64,
    limit: usize,
    rule: &'static str,
    stale: usize,
    missing: usize,
    running: usize,
}

impl Default for Window {
    fn default() -> Self {
        Window { w: 1, rests: 0, rest_until: None, starts: 0, limit: 0, rule: "idle_share", stale: 0, missing: 0, running: 0 }
    }
}

impl Window {
    /// An idle job did as well as last time: one more at once.
    pub(crate) fn grow(&mut self, set: &IdleSettings) {
        self.w = (self.w + 1).min(set.max_window.max(1));
        self.rests = 0;
    }

    /// An idle job was slow, timed out or failed at the source: half as
    /// many at once, and at none a rest, longer each time in a row.
    pub(crate) fn shrink(&mut self, now: i64, set: &IdleSettings) {
        self.w /= 2;
        if self.w == 0 {
            let rest = ms(set.rest).saturating_mul(1i64 << self.rests.min(20)).min(ms(set.rest_max));
            self.rest_until = Some(now + rest);
            self.rests += 1;
        }
    }

    /// How many idle jobs may run at once now, under `limit`.
    pub(crate) fn allowed(&mut self, now: i64, limit: usize) -> usize {
        match self.rest_until {
            Some(until) if now < until => return 0,
            // The rest is over: one job, to see.
            Some(_) => {
                self.rest_until = None;
                self.w = 1;
            }
            None => {}
        }
        // A busy moment narrows the window but never shuts it: at
        // least one once there is room again.
        self.w = self.w.min(limit).max(1);
        self.w.min(limit)
    }
}

/// What a candidate is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Work {
    Refresh,
    Presample,
}

impl Work {
    fn origin(self) -> &'static str {
        match self {
            Work::Refresh => "refresh",
            Work::Presample => "presample",
        }
    }
}

/// The four lines candidates wait in, each in its own order.
pub(crate) struct Lines<T> {
    /// Missing samples of a deploy made within the lead.
    pub(crate) recent: Vec<T>,
    /// Stale samples a read was answered from since they went stale.
    pub(crate) flagged: Vec<T>,
    /// The other stale samples.
    pub(crate) stale: Vec<T>,
    /// The other missing ones.
    pub(crate) missing: Vec<T>,
}

impl<T> Default for Lines<T> {
    fn default() -> Self {
        Lines { recent: Vec::new(), flagged: Vec::new(), stale: Vec::new(), missing: Vec::new() }
    }
}

impl<T> Lines<T> {
    /// The next candidate: recent deploys' missing samples first, then
    /// stale samples, flagged ones ahead; with one start in `share`
    /// going to the older missing ones whenever both have some.
    pub(crate) fn next(&mut self, starts: u64, share: u64) -> Option<(Work, T)> {
        if !self.recent.is_empty() {
            return Some((Work::Presample, self.recent.remove(0)));
        }
        let refresh = !self.flagged.is_empty() || !self.stale.is_empty();
        let turn = share > 0 && starts % share == share - 1;
        if !self.missing.is_empty() && (!refresh || turn) {
            return Some((Work::Presample, self.missing.remove(0)));
        }
        if !self.flagged.is_empty() {
            return Some((Work::Refresh, self.flagged.remove(0)));
        }
        if !self.stale.is_empty() {
            return Some((Work::Refresh, self.stale.remove(0)));
        }
        None
    }
}

/// A key idle work failed at, and when it may be tried again.
#[derive(Debug, Clone)]
struct Failed {
    count: u32,
    until: i64,
    /// Set when the statement itself was refused: not again until the
    /// model is deployed anew, which this is the deploy time of.
    invalid_since: Option<String>,
}

/// An idle job this task started and has yet to hear the end of.
struct Active {
    job: String,
    key: String,
    source: Source,
    /// How long the key's sample took last time, in milliseconds.
    previous: Option<i64>,
}

/// What the cap counts by: an org's project's datasource.
type Source = (String, String, String);

/// A dimension that could be sampled now.
struct Candidate {
    model: Arc<Model>,
    org: String,
    statement: Arc<SampleStatement>,
    key: String,
    expiry: SampleExpiry,
    /// The job its sample was last read by, when it has one.
    last_job: Option<String>,
    /// What it is ordered by within its line; smaller first.
    order: (i64, i64),
}

#[derive(Default)]
struct State {
    windows: BTreeMap<Source, Window>,
    failed: HashMap<String, Failed>,
    active: Vec<Active>,
    hold_until: i64,
    last_tick: i64,
    ticks: u64,
    started: u64,
}

/// The idle task's settings and what it remembers between ticks: all
/// of it in memory, so a restart begins every window at 1.
pub(crate) struct Idle {
    pub(crate) settings: IdleSettings,
    state: Mutex<State>,
}

/// How long a job ran, in milliseconds.
fn run_ms(app: &Shared, job: &str) -> Option<i64> {
    app.runs.jobs().row(job).ok().flatten().and_then(|row| row.run_ms)
}

/// When a model was deployed, in milliseconds, from the minute it
/// writes down.
fn deployed_ms(model: &Model) -> i64 {
    let text = format!("{}:00Z", model.loaded_at.replace(' ', "T"));
    zsql_exec::parse_rfc3339(&text).map_or(0, |secs| secs as i64 * 1000)
}

impl Idle {
    pub(crate) fn new(settings: IdleSettings) -> Idle {
        Idle { settings, state: Mutex::new(State::default()) }
    }

    /// One tick: hears how the jobs it started ended, reads the load,
    /// and starts what may start now. The jobs it started.
    pub(crate) fn tick(&self, app: &Shared) -> Vec<String> {
        let set = &self.settings;
        if !set.on {
            return Vec::new();
        }
        let now = zsql_exec::now_ms();
        let mut state = crate::lock(&self.state);
        state.ticks += 1;
        self.settle(app, &mut state, now);

        // The server as a whole.
        let jobs = app.runs.jobs();
        let everything = jobs.load(None).unwrap_or_default();
        let running: usize = everything.iter().map(|(_, _, running)| running).sum();
        let server_busy = running as f64 > app.runs.concurrent() as f64 * set.busy_workers;
        let since = if state.last_tick == 0 { now - ms(set.tick) } else { state.last_tick };
        if jobs.longest_wait(1, since).unwrap_or(0) > ms(set.wait_threshold) {
            state.hold_until = now + ms(set.hold);
        }
        state.last_tick = now;
        let held = now < state.hold_until;

        let mut started = Vec::new();
        let mut lines = self.candidates(app, &state, now);
        let sources: HashSet<Source> = lines.keys().cloned().chain(state.windows.keys().cloned()).collect();
        for source in sources {
            let mut line = lines.remove(&source).unwrap_or_default();
            let load = jobs.load(Some((&source.0, &source.1, &source.2))).unwrap_or_default();
            let count = |which: fn(u8) -> bool, queued: bool, running: bool| -> usize {
                load.iter().filter(|(p, _, _)| which(*p)).map(|(_, q, r)| usize::from(queued) * q + usize::from(running) * r).sum()
            };
            let cap = line_cap(&line, &source).unwrap_or(app.max_concurrent_queries as usize);
            let signals = Signals {
                cap,
                running: count(|p| p < PRIORITY, false, true),
                queued: count(|p| p < PRIORITY, true, false),
                idle: count(|p| p >= PRIORITY, true, true),
                server_busy,
                held,
            };
            let (limit, rule) = limit_of(&signals, set);
            let window = state.windows.entry(source.clone()).or_default();
            let allowed = window.allowed(now, limit);
            (window.limit, window.rule, window.running) = (limit, rule, signals.idle);
            (window.stale, window.missing) = (line.flagged.len() + line.stale.len(), line.recent.len() + line.missing.len());
            let mut room = allowed.saturating_sub(signals.idle);
            let mut begun = Vec::new();
            let mut failed = Vec::new();
            while room > 0 {
                let Some((work, candidate)) = line.next(window.starts, set.presample_share) else { break };
                window.starts += 1;
                match self.begin(app, &source, work, &candidate) {
                    Ok(Some(job)) => {
                        room -= 1;
                        let previous = candidate.last_job.as_deref().and_then(|last| run_ms(app, last));
                        begun.push(Active { job, key: candidate.key.clone(), source: source.clone(), previous });
                    }
                    // Somebody else's job reads it already.
                    Ok(None) => {}
                    Err(e) => {
                        tracing::debug!(field = %candidate.statement.field_uid, org = %candidate.org, "idle work could not ask for a sample: {}", e.2);
                        failed.push(candidate.key.clone());
                    }
                }
            }
            for key in failed {
                fail(&mut state.failed, &key, now, set, None);
            }
            state.started += begun.len() as u64;
            started.extend(begun.iter().map(|a| a.job.clone()));
            state.active.extend(begun);
        }
        started
    }

    /// Hears the end of the jobs this task started: the window grows
    /// or shrinks by how each fared, and a key that failed waits.
    fn settle(&self, app: &Shared, state: &mut State, now: i64) {
        let set = &self.settings;
        let active = std::mem::take(&mut state.active);
        for a in active {
            let record = match app.runs.get(&a.job) {
                Ok(Some(record)) if !record.status.is_final() => {
                    state.active.push(a);
                    continue;
                }
                Ok(Some(record)) => record,
                _ => continue,
            };
            let window = state.windows.entry(a.source.clone()).or_default();
            match record.status {
                Status::Succeeded => {
                    state.failed.remove(&a.key);
                    let took = run_ms(app, &record.id).unwrap_or(0);
                    let slow = a.previous.is_some_and(|before| took > NOISE && took as f64 > before.max(1) as f64 * set.slow_factor);
                    if slow {
                        window.shrink(now, set);
                    } else {
                        window.grow(set);
                    }
                }
                Status::Failed => {
                    let why = record.reason.as_deref();
                    if matches!(why, Some(reason::TIMEOUT | reason::SOURCE_ERROR)) {
                        window.shrink(now, set);
                    }
                    let invalid = (why == Some(reason::INVALID)).then(|| deployed_of(app, &record));
                    fail(&mut state.failed, &a.key, now, set, invalid.flatten());
                }
                // Cancelled by somebody: nothing is learned from it.
                _ => {}
            }
        }
    }

    /// Every dimension a deployed model marks whose sample is stale or
    /// was never made, by datasource and in the order it would go.
    fn candidates(&self, app: &Shared, state: &State, now: i64) -> HashMap<Source, Lines<Candidate>> {
        let set = &self.settings;
        let samples = &app.samples;
        let rows: HashMap<String, zsql_exec::SampleRow> =
            app.runs.jobs().sample_rows().unwrap_or_default().into_iter().map(|row| (row.cache_key.clone(), row)).collect();
        let waiting: HashSet<&str> = state.active.iter().map(|a| a.key.as_str()).collect();
        let mut models: Vec<(String, Arc<Model>)> =
            crate::read(&app.models).iter().map(|(k, m)| (k.split('/').next().unwrap_or_default().to_string(), m.clone())).collect();
        // The most recent deploy first, then by name, so the order is
        // the same from tick to tick.
        models.sort_by(|a, b| (&b.1.loaded_at, &a.0, &a.1.uid, &a.1.branch).cmp(&(&a.1.loaded_at, &b.0, &b.1.uid, &b.1.branch)));
        let mut seen = HashSet::new();
        let mut out: HashMap<Source, Lines<Candidate>> = HashMap::new();
        for (org, model) in models {
            let recent = now - deployed_ms(&model) < ms(set.presample_lead);
            for (at, field) in model.sampled_dimensions().enumerate() {
                let planned = model
                    .sampling_of(field, samples.settings.own_sql)
                    .and_then(|()| model.sample_statement(field, None, samples.settings.size_max));
                let Ok(statement) = planned else { continue };
                let key = crate::samples::key_of(&org, &model.uid, &statement).to_string();
                if !seen.insert(key.clone()) || waiting.contains(key.as_str()) || samples.pending_of(&key).is_some() {
                    continue;
                }
                if let Some(failed) = state.failed.get(&key) {
                    let again = match &failed.invalid_since {
                        Some(since) => *since != model.loaded_at,
                        None => now >= failed.until,
                    };
                    if !again {
                        continue;
                    }
                }
                let (expiry, _) = model.sample_expiry_of(field, &statement.datasource_uid);
                let source = (org.clone(), model.uid.clone(), statement.datasource_uid.clone());
                let lines = out.entry(source).or_default();
                let Ok(head) = samples.head(&app.runs, &key) else { continue };
                let mut candidate =
                    Candidate { model: model.clone(), org: org.clone(), statement, key, expiry, last_job: None, order: (0, at as i64) };
                match head {
                    Some(head) => {
                        if crate::samples::stale_because(&head, expiry, now / 1000).is_none() {
                            continue;
                        }
                        candidate.last_job = Some(head.record.id.clone());
                        let row = rows.get(&candidate.key);
                        // Refreshed only while it is a sample somebody
                        // reads: one dropped for want of readers, or a
                        // run's result nothing has read as a sample, is
                        // left as it is.
                        if row.is_none_or(|r| r.dropped_at.is_some()) {
                            continue;
                        }
                        let (reads, read_at) = row.map_or((0, 0), |r| (r.reads as i64, r.last_read_at));
                        match flagged_at(&head) {
                            Some(flagged) => {
                                candidate.order = (flagged, at as i64);
                                lines.flagged.push(candidate);
                            }
                            None => {
                                candidate.order = (-reads, -read_at);
                                lines.stale.push(candidate);
                            }
                        }
                    }
                    // Missing: pre-sampled only if it never had one. A
                    // sample dropped for want of readers stays dropped
                    // until somebody reads.
                    None if set.presampling && !rows.contains_key(&candidate.key) => {
                        if recent {
                            lines.recent.push(candidate);
                        } else {
                            lines.missing.push(candidate);
                        }
                    }
                    None => {}
                }
            }
        }
        for lines in out.values_mut() {
            lines.flagged.sort_by_key(|c| c.order);
            lines.stale.sort_by_key(|c| c.order);
        }
        out
    }

    /// Hands a candidate's statement to the runs. The job, when one of
    /// its own was started; `None` when somebody else's job reads the
    /// key already; `Err` when it could not be asked for at all, as
    /// with a datasource deployed without a credential.
    fn begin(&self, app: &Shared, source: &Source, work: Work, c: &Candidate) -> Result<Option<String>, ApiError> {
        let ask = Ask {
            origin: work.origin(),
            expiry: c.expiry,
            stale_ok: false,
            // A stale sample is read again whatever a run would make of
            // its result.
            fresh: work == Work::Refresh,
            priority: PRIORITY,
            sent: &Map::new(),
            within: Some(self.settings.idle_deadline),
        };
        let (record, how, _) = crate::samples::submit(app, (&source.0, &source.1, &c.model.branch), &c.model, &c.statement, ask)?;
        if how != How::Started {
            return Ok(None);
        }
        app.samples.expect(&app.runs, &c.key, &record);
        Ok(Some(record.id))
    }

    /// What `/status` says of idle work.
    pub(crate) fn status(&self) -> Value {
        let state = crate::lock(&self.state);
        let now = zsql_exec::now_ms();
        let datasources: Vec<Value> = state
            .windows
            .iter()
            .map(|((org, project, datasource), w)| {
                let resting = w.rest_until.filter(|until| *until > now);
                json!({
                    "org": org,
                    "project": project,
                    "datasource": datasource,
                    "window": w.w,
                    "limit": w.limit,
                    "limited_by": w.rule,
                    "running": w.running,
                    "stale": w.stale,
                    "missing": w.missing,
                    "resting_until": resting.map(|ms| zsql_exec::rfc3339((ms / 1000).max(0) as u64)),
                })
            })
            .collect();
        json!({
            "on": self.settings.on,
            "presampling": self.settings.presampling,
            "max_window": self.settings.max_window,
            "ticks": state.ticks,
            "started": state.started,
            "holding": now < state.hold_until,
            "backing_off": state.failed.len(),
            "datasources": datasources,
        })
    }
}

/// Notes a failure of `key`: not again for a while, longer each time
/// in a row; or, the statement being at fault, not until a deploy.
fn fail(failed: &mut HashMap<String, Failed>, key: &str, now: i64, set: &IdleSettings, invalid_since: Option<String>) {
    let count = failed.get(key).map_or(0, |f| f.count) + 1;
    let wait = ms(set.retry).saturating_mul(1i64 << (count - 1).min(20)).min(ms(set.retry_max));
    failed.insert(key.to_string(), Failed { count, until: now + wait, invalid_since });
}

/// When the model a job was planned from was deployed.
fn deployed_of(app: &Shared, record: &zsql_exec::Record) -> Option<String> {
    app.model(&record.org_uid, &record.project_uid, &record.branch).ok().map(|m| m.loaded_at.clone())
}

/// When a read was first answered from this sample stale, if one was.
fn flagged_at(head: &Head) -> Option<i64> {
    Some(head.flagged.load(std::sync::atomic::Ordering::Relaxed)).filter(|at| *at > 0)
}

/// The cap of a datasource: its own `max_concurrent_queries`, read
/// from any model that has it, or the server's.
fn line_cap(line: &Lines<Candidate>, source: &Source) -> Option<usize> {
    let c = line.recent.first().or(line.flagged.first()).or(line.stale.first()).or(line.missing.first())?;
    let said = c.model.datasource(&source.2)?.connection.get("max_concurrent_queries")?;
    let n = said.as_i64().or_else(|| said.as_str().and_then(|text| text.trim().parse().ok()))?;
    (n > 0).then_some(n as usize)
}

/// Starts the task: a tick every `tick`, on a blocking thread, for as
/// long as the app lives.
pub(crate) fn start(app: &Shared) {
    if !app.idle.settings.on {
        return;
    }
    let weak = Arc::downgrade(app);
    let every = app.idle.settings.tick;
    let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
    runtime.spawn(async move {
        loop {
            tokio::time::sleep(every).await;
            let Some(app) = weak.upgrade() else { return };
            let _ = tokio::task::spawn_blocking(move || app.idle.tick(&app)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quiet(cap: usize) -> Signals {
        Signals { cap, ..Default::default() }
    }

    /// Idle work takes half of what is idle, never the last seat, at
    /// most the window's maximum, and nothing while anyone waits.
    #[test]
    fn the_limit_is_a_share_of_what_is_idle() {
        let set = IdleSettings::default();
        assert_eq!(limit_of(&quiet(40), &set), (4, "max_window"));
        assert_eq!(limit_of(&quiet(6), &set), (3, "idle_share"));
        assert_eq!(limit_of(&quiet(1), &set), (0, "idle_share"), "never the last seat");
        assert_eq!(limit_of(&Signals { running: 5, ..quiet(8) }, &set), (1, "idle_share"));
        assert_eq!(limit_of(&Signals { running: 8, ..quiet(8) }, &set), (0, "idle_share"));
        assert_eq!(limit_of(&Signals { queued: 1, ..quiet(40) }, &set), (0, "queued"));
        assert_eq!(limit_of(&Signals { held: true, ..quiet(40) }, &set), (0, "hold"));
        assert_eq!(limit_of(&Signals { server_busy: true, ..quiet(40) }, &set), (0, "busy_workers"));
        let wide = IdleSettings { max_window: 10, idle_share: 0.25, ..IdleSettings::default() };
        assert_eq!(limit_of(&quiet(40), &wide), (10, "idle_share"));
    }

    /// The window starts at one, grows by one with each job that does
    /// well, halves with each that does not, and rests at none: longer
    /// each time in a row, then tries one job.
    #[test]
    fn the_window_grows_shrinks_and_rests() {
        let set = IdleSettings::default();
        let mut w = Window::default();
        assert_eq!(w.allowed(0, 4), 1);
        w.grow(&set);
        w.grow(&set);
        assert_eq!(w.allowed(0, 4), 3);
        for _ in 0..9 {
            w.grow(&set);
        }
        assert_eq!(w.allowed(0, 9), 4, "never past the maximum");
        // A busy moment narrows it, and it comes back by growing.
        assert_eq!(w.allowed(0, 0), 0);
        assert_eq!(w.allowed(0, 4), 1);
        w.grow(&set);
        w.grow(&set);
        w.grow(&set);
        w.shrink(0, &set);
        assert_eq!(w.allowed(0, 4), 2, "halved");
        w.shrink(0, &set);
        assert_eq!((w.allowed(0, 4), w.rest_until), (1, None));
        w.shrink(1000, &set);
        assert_eq!(w.rest_until, Some(1000 + 60_000), "at none it rests a minute");
        assert_eq!(w.allowed(60_999, 4), 0);
        assert_eq!(w.allowed(61_000, 4), 1, "then one job, to see");
        w.shrink(61_000, &set);
        assert_eq!(w.rest_until, Some(61_000 + 120_000), "twice as long the second time in a row");
        assert_eq!(w.allowed(181_000, 4), 1);
        w.grow(&set);
        w.shrink(200_000, &set);
        w.shrink(200_000, &set);
        assert_eq!(w.rest_until, Some(200_000 + 60_000), "a job that did well in between starts the count again");
        let mut long = Window::default();
        for _ in 0..12 {
            long.rest_until = None;
            long.w = 1;
            long.shrink(0, &set);
        }
        assert_eq!(long.rest_until, Some(3_600_000), "an hour at most");
    }

    /// Recent deploys' missing samples go first; then stale samples,
    /// those being read ahead; and one start in four goes to the older
    /// missing ones so refreshes never starve them.
    #[test]
    fn candidates_go_in_order() {
        let mut lines =
            Lines { recent: vec!["r1", "r2"], flagged: vec!["f1"], stale: vec!["s1", "s2", "s3", "s4"], missing: vec!["m1", "m2"] };
        let mut order = Vec::new();
        let mut starts = 0;
        while let Some((work, name)) = lines.next(starts, 4) {
            starts += 1;
            order.push((work, name));
        }
        let names: Vec<&str> = order.iter().map(|(_, n)| *n).collect();
        assert_eq!(names, ["r1", "r2", "f1", "m1", "s1", "s2", "s3", "m2", "s4"]);
        assert!(order.iter().all(|(work, n)| (*work == Work::Refresh) == (n.starts_with('f') || n.starts_with('s'))));
        // With nothing stale, the missing ones go one after another.
        let mut only = Lines { missing: vec!["m1", "m2"], ..Lines::<&str>::default() };
        assert_eq!(only.next(0, 4).map(|(_, n)| n), Some("m1"));
        assert_eq!(only.next(1, 4).map(|(_, n)| n), Some("m2"));
        assert_eq!(only.next(2, 4).map(|(_, n)| n), None);
    }

    /// A key that fails waits a quarter of an hour, twice as long each
    /// time in a row, a day at most.
    #[test]
    fn a_failed_key_waits_longer_each_time() {
        let set = IdleSettings::default();
        let mut failed = HashMap::new();
        fail(&mut failed, "k", 0, &set, None);
        assert_eq!(failed["k"].until, 15 * 60_000);
        fail(&mut failed, "k", 0, &set, None);
        assert_eq!(failed["k"].until, 30 * 60_000);
        for _ in 0..10 {
            fail(&mut failed, "k", 0, &set, None);
        }
        assert_eq!(failed["k"].until, 86_400_000);
    }
}
