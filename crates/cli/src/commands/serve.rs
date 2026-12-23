//! `zsql serve`: the server, in this process, and `zsql server
//! start|stop|status|logs`, the same thing kept running in the
//! background.
//!
//! Inside a project, `serve` serves that project: once the server is
//! up it deploys the directory and redeploys as the files change, so
//! one command gives a teammate a live endpoint over the model they
//! are editing. Outside a project it serves whatever its data
//! directory holds. The server itself is the `zsql_server` library;
//! this module configures it and keeps it company. The settings come
//! from `ZSQL_*` variables, the environment file a deployment loads,
//! with flags overriding what they name; this is the one place in the
//! product a `ZSQL_*` variable is read.

use crate::cli::Where;
use crate::{config, project, remote, show};
use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand};
use std::ffi::OsString;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use zsql_server::{Config, McpSettings};

/// Where the server listens when nothing else is said: the address the
/// CLI's other commands talk to by default.
const DEFAULT_BIND: &str = "127.0.0.1:3699";

#[derive(Args, Clone, Debug)]
pub struct ServeArgs {
    /// Address to listen on; port 0 takes a free one, which is logged.
    #[arg(long, env = "ZSQL_BIND", default_value = DEFAULT_BIND)]
    pub bind: String,
    /// Where deployed models live; $ZSQL_HOME/data when neither this nor the variable says.
    #[arg(long, env = "ZSQL_DATA_DIR")]
    pub data_dir: Option<PathBuf>,
    /// Allow listening beyond the loopback, for a server other machines reach, such as one behind a proxy elsewhere. The server asks nobody who they are: anyone who can reach the port deploys, removes and runs statements.
    #[arg(long, env = "ZSQL_OPEN", value_parser = clap::builder::BoolishValueParser::new())]
    pub open: bool,
    /// Serve only the data directory, even inside a project.
    #[arg(long)]
    pub no_project: bool,
    /// Where the server is reached from outside, for `zsql server status` to report.
    #[arg(long, env = "ZSQL_PUBLIC_URL")]
    pub public_url: Option<String>,
}

impl ServeArgs {
    fn bind(&self) -> String {
        self.bind.clone()
    }

    /// Where deployed models live, as an absolute path: the background
    /// form records it, and `status` and `stop` read it from wherever
    /// they are run.
    fn data_dir(&self) -> Result<PathBuf> {
        let dir = match &self.data_dir {
            Some(d) => d.clone(),
            None => home()?.join("data"),
        };
        Ok(std::path::absolute(&dir).unwrap_or(dir))
    }

    /// The whole configuration: the environment's settings, with the
    /// flags over them.
    fn config(&self) -> Result<Config> {
        let mut cfg = Config::local(self.data_dir()?, self.bind());
        cfg.public_url = self.public_url.clone();
        let a = &mut cfg.admission;
        for (name, slot) in [
            ("ZSQL_ADMIT_PLAN", &mut a.plan),
            ("ZSQL_ADMIT_EXPLORE", &mut a.explore),
            ("ZSQL_ADMIT_HEAVY", &mut a.heavy),
            ("ZSQL_ADMIT_PROBE", &mut a.probe),
            ("ZSQL_ADMIT_PREP", &mut a.prep),
        ] {
            if let Some(v) = var(name) {
                *slot = number(&v, name)?;
            }
        }
        // The statements the server runs: how many at once, how many of
        // one datasource's, how long a job is kept once it has ended, and
        // the row limit a request with none is given. Nothing caps the
        // queue: a job's deadline, its time queued included, does.
        if let Some(v) = var("ZSQL_CONCURRENT_RUNS") {
            cfg.runs.concurrent = number(&v, "ZSQL_CONCURRENT_RUNS")?;
        }
        if let Some(v) = var("ZSQL_MAX_CONCURRENT_QUERIES") {
            cfg.runs.max_concurrent_queries = number(&v, "ZSQL_MAX_CONCURRENT_QUERIES")?.clamp(1, u32::MAX as usize) as u32;
        }
        if let Some(v) = var("ZSQL_JOB_RETENTION") {
            cfg.runs.retention = span(&v, "ZSQL_JOB_RETENTION")?;
        }
        // The key a request's own credential is sealed with while its job
        // waits; without it, a key file in the data directory.
        if let Some(v) = var("ZSQL_SECRET_KEY") {
            zsql_exec::SecretKey::parse(&v).map_err(anyhow::Error::msg)?;
            cfg.runs.secret_key = Some(v);
        }
        if let Some(v) = var("ZSQL_DEFAULT_SQL_LIMIT") {
            cfg.runs.default_sql_limit = Some(number(&v, "ZSQL_DEFAULT_SQL_LIMIT")? as u64).filter(|n| *n > 0);
        }
        // A Postgres for the records of runs and an object store for
        // their rows are clustered mode's, which this build does not
        // offer. A server set up for it refuses to start rather than come
        // up as a single node its operator believes is clustered.
        let clustered: Vec<String> =
            std::env::vars().filter(|(name, value)| clustered_variable(name) && !value.trim().is_empty()).map(|(name, _)| name).collect();
        if !clustered.is_empty() {
            bail!(
                "{} {} set, and clustered mode is not available in this build: unset {} to run a single server",
                clustered.join(", "),
                if clustered.len() == 1 { "is" } else { "are" },
                if clustered.len() == 1 { "it" } else { "them" },
            );
        }
        if let Some(v) = var("ZSQL_LOCAL_CACHE_MAX_PERCENT") {
            let percent = number(&v, "ZSQL_LOCAL_CACHE_MAX_PERCENT")?;
            if !(1..=100).contains(&percent) {
                bail!("ZSQL_LOCAL_CACHE_MAX_PERCENT is a share of the disk, 1 to 100; it is {percent}");
            }
            cfg.runs.local_cache_max_percent = percent as u8;
        }
        if let Some(v) = var("ZSQL_POOL_MAX") {
            cfg.runs.pool_max = number(&v, "ZSQL_POOL_MAX")?;
        }
        if let Some(v) = var("ZSQL_POOL_IDLE_SECS") {
            cfg.runs.pool_idle = Duration::from_secs(number(&v, "ZSQL_POOL_IDLE_SECS")? as u64);
        }
        if let Some(v) = var("ZSQL_CACHE_SWEEP_SECS") {
            cfg.runs.cache_sweep = Duration::from_secs(number(&v, "ZSQL_CACHE_SWEEP_SECS")?.max(1) as u64);
        }
        // A modeller's sample_sql is run unless turned off.
        match var("ZSQL_SAMPLE_SQL").as_deref().map(str::trim) {
            Some("off" | "0" | "false" | "no") => cfg.samples.own_sql = false,
            Some("on" | "1" | "true" | "yes") | None => {}
            Some(other) => bail!("ZSQL_SAMPLE_SQL is on or off; it is {other}"),
        }
        match var("ZSQL_AUTOSAMPLE").as_deref().map(str::trim) {
            Some("off" | "0" | "false" | "no") => cfg.samples.autosample = false,
            Some("on" | "1" | "true" | "yes") | None => {}
            Some(other) => bail!("ZSQL_AUTOSAMPLE is on or off; it is {other}"),
        }
        if let Some(v) = var("ZSQL_SAMPLE_KEEP") {
            cfg.samples.keep = span(&v, "ZSQL_SAMPLE_KEEP")?;
        }
        if let Some(v) = var("ZSQL_SAMPLE_MEMORY") {
            cfg.samples.memory = zsql_server::sample_memory(&v).map_err(|e| anyhow::anyhow!("ZSQL_SAMPLE_MEMORY: {e}"))?;
        }
        if let Some(v) = var("ZSQL_SAMPLE_SIZE_MAX") {
            cfg.samples.size_max = v
                .trim()
                .parse()
                .ok()
                .filter(|n| *n >= 1)
                .ok_or_else(|| anyhow::anyhow!("ZSQL_SAMPLE_SIZE_MAX is a number of values, 1 or more; it is {v}"))?;
        }
        if let Some(v) = var("ZSQL_SAMPLE_IDLE") {
            cfg.samples.idle = span(&v, "ZSQL_SAMPLE_IDLE")?;
        }
        // Idle work: on unless turned off, pre-sampling with it.
        for (name, on) in [("ZSQL_IDLE_WORK", &mut cfg.idle.on), ("ZSQL_IDLE_PRESAMPLING", &mut cfg.idle.presampling)] {
            match var(name).as_deref().map(str::trim) {
                Some("off" | "0" | "false" | "no") => *on = false,
                Some("on" | "1" | "true" | "yes") | None => {}
                Some(other) => bail!("{name} is on or off; it is {other}"),
            }
        }
        if let Some(v) = var("ZSQL_IDLE_MAX") {
            cfg.idle.max_window = v
                .trim()
                .parse()
                .ok()
                .filter(|n| *n >= 1)
                .ok_or_else(|| anyhow::anyhow!("ZSQL_IDLE_MAX is a number, 1 or more; it is {v}"))?;
        }
        // Data prep: on unless turned off, and bounded.
        match var("ZSQL_DATASETS").as_deref().map(str::trim) {
            Some("off" | "0" | "false" | "no") => cfg.datasets = None,
            Some("on" | "1" | "true" | "yes") | None => {}
            Some(other) => bail!("ZSQL_DATASETS is on or off; it is {other}"),
        }
        if let Some(d) = cfg.datasets.as_mut() {
            if let Some(v) = var("ZSQL_DATASET_MAX_ROWS") {
                d.max_rows = number(&v, "ZSQL_DATASET_MAX_ROWS")?;
            }
            if let Some(v) = var("ZSQL_DATASET_MAX_BYTES") {
                d.max_bytes = number(&v, "ZSQL_DATASET_MAX_BYTES")? as u64;
            }
            if let Some(v) = var("ZSQL_PREP_MEMORY") {
                d.engine.memory = v;
            }
            if let Some(v) = var("ZSQL_PREP_THREADS") {
                d.engine.threads = number(&v, "ZSQL_PREP_THREADS")?;
            }
            // How long a data prep run may take, time queued included.
            if let Some(v) = var("ZSQL_PREP_TIMEOUT") {
                d.run_timeout = span(&v, "ZSQL_PREP_TIMEOUT")?;
            }
            if let Some(v) = var("ZSQL_PREP_AT_ONCE") {
                d.at_once = number(&v, "ZSQL_PREP_AT_ONCE")?.max(1);
            }
        }
        let tools = var("ZSQL_MCP_TOOLS").map(|v| v.split(',').map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect());
        cfg.mcp = McpSettings::new(file("ZSQL_MCP_PROMPTS")?.as_deref(), file("ZSQL_MCP_SPEC_SCHEMA")?.as_deref(), tools)
            .map_err(|e| anyhow::anyhow!(e))?;
        Ok(cfg)
    }

    /// These arguments as `zsql serve` would take them, for the
    /// background form to hand on; kept next to the fields so a new
    /// flag cannot be forgotten here.
    fn to_argv(&self, project: Option<&Path>) -> Result<Vec<OsString>> {
        let mut argv: Vec<OsString> = vec!["serve".into(), "--bind".into(), self.bind.clone().into()];
        argv.extend(["--data-dir".into(), self.data_dir()?.into()]);
        if self.open {
            argv.push("--open".into());
        }
        if self.no_project {
            argv.push("--no-project".into());
        } else if let Some(p) = project {
            argv.extend(["--project".into(), p.into()]);
        }
        if let Some(u) = &self.public_url {
            argv.extend(["--public-url".into(), u.clone().into()]);
        }
        Ok(argv)
    }
}

#[derive(Subcommand, Debug)]
pub enum ServerCommand {
    /// Start `zsql serve` in the background, logging to $ZSQL_HOME/server.log.
    Start {
        #[command(flatten)]
        args: ServeArgs,
    },
    /// Stop the background server (SIGTERM, then wait for it to finish).
    /// Data prep jobs still running after a grace period are marked
    /// interrupted by the stop; nothing is resumed, the application
    /// sends again what it wants run.
    Stop,
    /// Whether the background server is running, and whether it answers;
    /// also whether a foreground `zsql serve` holds the data directory.
    Status {
        /// The data directory to look at for a foreground server; $ZSQL_HOME/data when neither this nor the variable says.
        #[arg(long, env = "ZSQL_DATA_DIR")]
        data_dir: Option<PathBuf>,
        /// Print the answer as JSON.
        #[arg(long)]
        json: bool,
    },
    /// The last lines of the background server's log.
    Logs {
        /// How many lines from the end.
        #[arg(long, default_value_t = 100)]
        lines: usize,
    },
    /// Whether a server answers: this machine's, or the one --server names.
    Health {
        /// The server to ask; the configured one when unsaid.
        #[arg(long)]
        server: Option<String>,
    },
}

fn home() -> Result<PathBuf> {
    config::home().context("neither ZSQL_HOME nor HOME is set")
}

// ---------------------------------------------------- the environment

/// A variable of clustered mode: `ZSQL_DB` and its user and password,
/// `ZSQL_OBJECT_STORE` and its options.
fn clustered_variable(name: &str) -> bool {
    name == "ZSQL_DB" || name.starts_with("ZSQL_DB_") || name.starts_with("ZSQL_OBJECT_STORE")
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// A length of time as a variable spells it: seconds, or a number with
/// `s`, `m`, `h` or `d`.
fn span(v: &str, name: &str) -> Result<Duration> {
    let v = v.trim();
    let (digits, unit) = match v.char_indices().last() {
        Some((at, c)) if c.is_ascii_alphabetic() => (&v[..at], c.to_ascii_lowercase()),
        _ => (v, 's'),
    };
    let n: u64 = digits.trim().parse().with_context(|| format!("{name}: {v:?} is not a length of time, as 3600, 30m, 12h or 30d"))?;
    let secs = match unit {
        's' => n,
        'm' => n * 60,
        'h' => n * 3600,
        'd' => n * 86_400,
        _ => bail!("{name}: {v:?} is not a length of time, as 3600, 30m, 12h or 30d"),
    };
    Ok(Duration::from_secs(secs))
}

fn number(v: &str, name: &str) -> Result<usize> {
    v.parse().with_context(|| format!("{name}: {v:?} is not a number"))
}

/// The address in a data directory's lock, when the process that wrote
/// it is `pid`: a running server puts its pid there, then where it
/// listens once it does.
fn locked_address(data_dir: &Path, pid: u32) -> Option<String> {
    let text = std::fs::read_to_string(data_dir.join("lock")).ok()?;
    let mut lines = text.lines();
    (lines.next()?.trim() == pid.to_string()).then_some(())?;
    lines.next().map(str::trim).filter(|a| !a.is_empty()).map(str::to_string)
}

/// A file named by a variable, read whole, or nothing.
fn file(name: &str) -> Result<Option<String>> {
    match var(name) {
        Some(path) => {
            let text = std::fs::read_to_string(&path).with_context(|| format!("{name}: cannot read {path}"))?;
            tracing::info!("mcp: {name} read from {path}");
            Ok(Some(text))
        }
        None => Ok(None),
    }
}

fn loopback(bind: &str) -> bool {
    bind.parse::<SocketAddr>().map(|a| a.ip().is_loopback()).unwrap_or(false) || bind.starts_with("localhost:")
}

/// Runs the server here until it is stopped. Inside a project, the
/// project is deployed to it and redeployed as its files change.
pub fn serve(args: ServeArgs, at: Where) -> Result<()> {
    serve_with(args, at, |_| {}, |_, _, _| {})
}

/// [`serve`], allowing an embedding binary to adjust [`zsql_server::Config`]
/// before startup and invoking `on_ready` inside the server's Tokio runtime
/// once the HTTP listener is bound.
pub fn serve_with(
    args: ServeArgs,
    at: Where,
    configure: impl FnOnce(&mut zsql_server::Config),
    on_ready: impl FnOnce(SocketAddr, zsql_server::ServerHandle, zsql_server::Shutdown) + Send + 'static,
) -> Result<()> {
    let bind = args.bind();
    let mut cfg = args.config()?;
    configure(&mut cfg);
    // The server asks nobody who they are, so where it listens is who
    // may use it. Beyond this machine, that has to be meant.
    if !args.open && !loopback(&bind) {
        bail!("{bind} is not a loopback address, and anyone who reaches it may deploy, remove and run statements; add --open, or set ZSQL_OPEN=1, to mean it");
    }
    // A project named explicitly must be there; one looked for is optional.
    let project = match (args.no_project, at.project.is_some()) {
        (true, _) => None,
        (false, true) => Some(at.project_dir()?),
        (false, false) => at.project_dir().ok(),
    };

    let (tx, rx) = std::sync::mpsc::channel::<SocketAddr>();
    let server = std::thread::Builder::new()
        .name("zsqld".into())
        .spawn(move || {
            zsql_server::run_blocking_with(cfg, move |addr, handle, shutdown| {
                on_ready(addr, handle, shutdown);
                let _ = tx.send(addr);
            })
        })
        .context("starting the server thread")?;

    // The address, or the reason there is none.
    let addr = loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(a) => break a,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) if !server.is_finished() => continue,
            Err(_) => return finish(server),
        }
    };

    if let Some(p) = project {
        // An unspecified address is listened on, not connected to.
        let reach = match addr.ip() {
            IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
            ip => ip,
        };
        let client = remote::Client::new(&format!("http://{}", SocketAddr::new(reach, addr.port())));
        let branch = config::git_branch(&p.dir).unwrap_or_else(|_| "main".into());
        let org = p.org.as_deref().filter(|o| *o != remote::DEFAULT_ORG).map(|o| format!("{o}/")).unwrap_or_default();
        eprintln!("zsql: serving {} as {org}{}/{branch}; redeploying as its files change", p.dir.display(), p.uid);
        let deploy = || -> Result<()> {
            let archive = project::archive(&p.dir, project::For::Deploy)?;
            let v = client.post_bytes(
                &format!("{}/deploy", remote::branch_path(p.org.as_deref(), &p.uid, &branch)),
                "application/gzip",
                &archive,
            )?;
            show::print_deploy(&v);
            Ok(())
        };
        if let Err(e) = deploy() {
            eprintln!("error: {e}");
        }
        project::watch(
            &p.dir,
            || server.is_finished(),
            || {
                println!();
                if let Err(e) = deploy() {
                    eprintln!("error: {e}");
                }
            },
        );
    }
    finish(server)
}

fn finish(server: std::thread::JoinHandle<Result<()>>) -> Result<()> {
    match server.join() {
        Ok(outcome) => outcome,
        Err(_) => bail!("the server thread panicked"),
    }
}

// --------------------------------------------------------- in the background

/// What `start` records about the server it started, so `status` can
/// ask the right address and `stop` the right process.
#[derive(serde::Serialize, serde::Deserialize)]
struct Started {
    pid: u32,
    bind: String,
    data_dir: PathBuf,
    /// Where the server is reached from outside, when it was told.
    #[serde(default)]
    public_url: Option<String>,
}

fn pid_file() -> Result<PathBuf> {
    Ok(home()?.join("server.pid"))
}

fn log_file() -> Result<PathBuf> {
    Ok(home()?.join("server.log"))
}

/// Who holds a data directory's lock: the server itself writes its pid
/// there under the lock, so this is the one answer that a stale pidfile
/// or a reused pid cannot fake.
enum Lock {
    /// Nobody: the file could be opened and locked.
    Free,
    /// A process, by the pid it wrote, and the address and public URL
    /// it wrote once it was bound.
    Held { pid: Option<u32>, addr: Option<String>, public: Option<String> },
    /// The file could not be opened, so nothing can be said.
    Unreachable,
}

#[cfg(unix)]
fn lock_holder(data_dir: &Path) -> Lock {
    use std::io::Read;
    use std::os::unix::io::AsRawFd;
    let Ok(mut file) = std::fs::OpenOptions::new().read(true).write(true).open(data_dir.join("lock")) else { return Lock::Unreachable };
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        return Lock::Free;
    }
    let mut text = String::new();
    let _ = file.read_to_string(&mut text);
    let mut lines = text.lines().map(str::trim);
    let pid = lines.next().and_then(|l| l.parse().ok());
    let mut rest = lines.map(|l| if l.is_empty() { None } else { Some(l.to_string()) });
    Lock::Held { pid, addr: rest.next().flatten(), public: rest.next().flatten() }
}

#[cfg(not(unix))]
fn lock_holder(_data_dir: &Path) -> Lock {
    Lock::Unreachable
}

/// The server `start` recorded, when it is the one holding its data
/// directory's lock. When the lock cannot be reached, the recorded pid
/// is believed only while that process exists.
fn running() -> Result<Option<Started>> {
    let Ok(text) = std::fs::read_to_string(pid_file()?) else { return Ok(None) };
    let Ok(s) = serde_json::from_str::<Started>(&text) else { return Ok(None) };
    let yes = match lock_holder(&s.data_dir) {
        Lock::Held { pid, .. } => pid == Some(s.pid),
        Lock::Free => false,
        Lock::Unreachable => alive(s.pid),
    };
    Ok(yes.then_some(s))
}

/// Whether a process exists. Not being allowed to signal it still means
/// it exists; only "no such process" means it does not.
#[cfg(unix)]
fn alive(pid: u32) -> bool {
    // errno through std, which knows where each platform keeps it;
    // `libc::__errno_location` is Linux's name alone and does not build
    // on macOS.
    if unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(not(unix))]
fn alive(_pid: u32) -> bool {
    false
}

#[cfg(unix)]
fn signal(pid: u32, sig: libc::c_int) {
    unsafe {
        libc::kill(pid as libc::pid_t, sig);
    }
}

#[cfg(not(unix))]
fn signal(_pid: u32, _sig: i32) {}

pub fn server(command: ServerCommand, at: Where) -> Result<()> {
    match command {
        ServerCommand::Start { args } => start(args, at),
        ServerCommand::Stop => stop(),
        ServerCommand::Health { server } => {
            let project = at.project_dir().ok();
            let client = crate::remote::Client::new(&config::server(server.as_deref(), project.as_ref()));
            let v = client.get("/healthz")?;
            println!("{} {}", client.server, v.as_str().unwrap_or("ok"));
            Ok(())
        }
        ServerCommand::Status { data_dir, json } => status(data_dir, json || crate::tty::agent()),
        ServerCommand::Logs { lines } => {
            let text = std::fs::read_to_string(log_file()?).unwrap_or_default();
            let all: Vec<&str> = text.lines().collect();
            for l in &all[all.len().saturating_sub(lines)..] {
                println!("{l}");
            }
            Ok(())
        }
    }
}

/// `zsql serve`, detached, with its output in the log file. The project
/// directory is handed over explicitly, so the server keeps serving it
/// after this shell has moved on.
fn start(args: ServeArgs, at: Where) -> Result<()> {
    if let Some(s) = running()? {
        bail!("a server is already running as process {} on {}; `zsql server stop` first", s.pid, s.bind);
    }
    let home = home()?;
    std::fs::create_dir_all(&home)?;
    let data_dir = args.data_dir()?;
    let project = match (args.no_project, at.project.is_some()) {
        (true, _) => None,
        (false, true) => Some(at.project_dir()?.dir),
        (false, false) => at.project_dir().ok().map(|p| p.dir),
    };
    let project = project.map(|p| std::path::absolute(&p).unwrap_or(p));
    let log_path = log_file()?;
    let log = std::fs::OpenOptions::new().create(true).append(true).open(&log_path)?;
    let log_len = log.metadata().map(|m| m.len()).unwrap_or(0);
    let mut cmd = std::process::Command::new(std::env::current_exe()?);
    cmd.args(args.to_argv(project.as_deref())?);
    cmd.stdin(std::process::Stdio::null()).stdout(log.try_clone()?).stderr(log);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Its own session: closing this terminal does not take it down.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    let mut child = cmd.spawn().context("starting zsql serve")?;
    let mut started = Started { pid: child.id(), bind: args.bind(), data_dir, public_url: args.public_url.clone() };
    std::fs::write(pid_file()?, serde_json::to_string(&started)?)?;
    // Wait for it to say where it listens, which is also when a bad
    // bind or a held data directory has been refused. The child is
    // reaped here, not just signaled, since an exited child answers a
    // signal until it is.
    let t0 = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            let _ = std::fs::remove_file(pid_file()?);
            let text = std::fs::read_to_string(&log_path).unwrap_or_default();
            let last = text.lines().rev().take(5).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n");
            bail!("the server stopped at once ({status}); the log ends:\n{last}");
        }
        let text = std::fs::read_to_string(&log_path).unwrap_or_default();
        let since = text.get(log_len as usize..).unwrap_or("");
        // Where it listens: the line it logs, or, when the log was
        // told to be quieter or to be JSON, the lock it writes its pid
        // and address into.
        let said = since.lines().find_map(|l| l.trim().strip_prefix("zsqld: listening on http://")).map(str::to_string);
        if let Some(addr) = said.or_else(|| locked_address(&started.data_dir, started.pid)) {
            // The address actually bound, which a bind of port 0 does not say.
            started.bind = addr;
            std::fs::write(pid_file()?, serde_json::to_string(&started)?)?;
            break;
        }
        if t0.elapsed() > Duration::from_secs(10) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    println!("started process {} on {}; log at {}", started.pid, started.bind, log_path.display());
    Ok(())
}

/// SIGTERM, which finishes what is in flight and interrupts the data
/// prep jobs still running after their grace; then, if the server has
/// not gone in twenty seconds, SIGKILL, since a request that long is
/// not worth a server that cannot be stopped.
fn stop() -> Result<()> {
    let Some(s) = running()? else {
        println!("no server is running");
        let _ = std::fs::remove_file(pid_file()?);
        return Ok(());
    };
    #[cfg(unix)]
    signal(s.pid, libc::SIGTERM);
    let t0 = Instant::now();
    let mut killed = false;
    while alive(s.pid) {
        if !killed && t0.elapsed() > Duration::from_secs(20) {
            #[cfg(unix)]
            signal(s.pid, libc::SIGKILL);
            killed = true;
        }
        if t0.elapsed() > Duration::from_secs(25) {
            bail!("process {} has not stopped", s.pid);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = std::fs::remove_file(pid_file()?);
    if killed {
        println!("killed process {} after 20 s; it did not finish on its own", s.pid);
    } else {
        println!("stopped process {}", s.pid);
    }
    Ok(())
}

/// The server `start` recorded, if it is running; failing that, the
/// data directory's lock, which a foreground `zsql serve` holds too.
/// That server was not started here, so `stop` will not stop it.
fn status(data_dir: Option<PathBuf>, json: bool) -> Result<()> {
    if let Some(s) = running()? {
        if json {
            return crate::show::print_json(&serde_json::json!({
                "running": true,
                "started_by": "zsql server start",
                "pid": s.pid,
                "url": url_of(&s.bind),
                "public_url": s.public_url,
                "answers": answering(&s.bind),
            }));
        }
        println!("running as process {} at {}{}; {}", s.pid, url_of(&s.bind), public_note(s.public_url.as_deref()), answers(&s.bind));
        return Ok(());
    }
    let dir = match data_dir {
        Some(d) => d,
        None => home()?.join("data"),
    };
    let dir = std::path::absolute(&dir).unwrap_or(dir);
    let held = lock_holder(&dir);
    if json {
        // One destructure, so the two answers cannot drift. `Unreachable`
        // means the lock could not be read, which is not the same as free,
        // and the document says which it was rather than flattening both
        // to "not running".
        let (running, pid, addr, public) = match &held {
            Lock::Held { pid, addr, public } => (true, *pid, addr.clone(), public.clone()),
            Lock::Free | Lock::Unreachable => (false, None, None, None),
        };
        return crate::show::print_json(&serde_json::json!({
            "running": running,
            "started_by": if running { "the foreground" } else { "nothing" },
            "held": matches!(held, Lock::Held { .. }),
            // `Unreachable` is the lock file not opening, which is as
            // much the ordinary "this directory was never served" as it is
            // a permission problem, so it says only that nothing is known.
            "lock": match held {
                Lock::Held { .. } => "held",
                Lock::Free => "free",
                Lock::Unreachable => "unknown",
            },
            "pid": pid,
            "url": addr.as_deref().map(url_of),
            "public_url": public,
            "answers": addr.as_deref().is_some_and(answering),
            "data_dir": dir.display().to_string(),
        }));
    }
    match held {
        Lock::Held { pid: Some(pid), addr: Some(addr), public } => println!(
            "not started by `zsql server start`, but process {pid} serves {} in the foreground at {}{}; {}",
            dir.display(),
            url_of(&addr),
            public_note(public.as_deref()),
            answers(&addr)
        ),
        Lock::Held { pid: Some(pid), addr: None, .. } => {
            println!("not started by `zsql server start`, but process {pid} holds {} and has not bound yet", dir.display())
        }
        Lock::Held { pid: None, .. } => println!("not started by `zsql server start`, but another process holds {}", dir.display()),
        Lock::Free | Lock::Unreachable => println!("not running (nothing holds {})", dir.display()),
    }
    Ok(())
}

/// The address as a URL to go to: a server bound to every interface is
/// reached on the loopback from here.
/// Whether the server at the bind answers `/healthz`.
fn answering(bind: &str) -> bool {
    remote::Client::new(&url_of(bind)).get("/healthz").is_ok()
}

fn url_of(bind: &str) -> String {
    let host_port = match bind.rsplit_once(':') {
        Some(("0.0.0.0" | "[::]" | "::", port)) => format!("127.0.0.1:{port}"),
        _ => bind.to_string(),
    };
    format!("http://{host_port}")
}

/// The public URL, when the server was told one, beside the local one.
fn public_note(public: Option<&str>) -> String {
    public.map(|u| format!(" (public URL {u})")).unwrap_or_default()
}

/// Whether the server at the bind answers `/healthz`, as a sentence. The
/// boolean form is [`answering`]: deriving one by comparing against this
/// string would turn into `false` the day the wording changes.
fn answers(bind: &str) -> String {
    match remote::Client::new(&url_of(bind)).get("/healthz") {
        Ok(_) => "it answers".to_string(),
        Err(e) => format!("it does not answer: {e}"),
    }
}
