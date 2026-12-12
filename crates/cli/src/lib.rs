//! `zsql` CLI library entrypoints, re-usable by downstream binaries
//! (such as enterprise wrappers) that extend `serve` while keeping
//! every `zsql` subcommand identical.

mod assist;
mod cli;
mod commands;
mod config;
mod failure;
mod local;
mod project;
mod remote;
mod show;
mod side;
mod templates;
mod tty;

use clap::Parser;
use cli::{Cli, Command, Remote};
use std::ffi::OsString;
use std::path::Path;

#[cfg(feature = "server")]
pub use commands::serve::ServeArgs;

/// Run `zsql` from `std::env::args_os()`.
pub fn run_default() {
    run_cli(Cli::parse());
}

/// Run `zsql` from an explicit argv iterator (useful when a wrapper CLI
/// delegates non-extended subcommands directly to `zsql`).
pub fn run_from_os<I, T>(itr: I)
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    run_cli(Cli::parse_from(itr));
}

/// Run `serve` with a `configure` hook to customize [`zsql_server::Config`]
/// and an `on_ready` callback executed on the server's Tokio runtime once
/// the HTTP listener is bound.
#[cfg(feature = "server")]
pub fn run_serve_with(
    args: ServeArgs,
    project: Option<std::path::PathBuf>,
    verbose: u8,
    log: Option<String>,
    log_format: String,
    configure: impl FnOnce(&mut zsql_server::Config),
    on_ready: impl FnOnce(std::net::SocketAddr, zsql_server::ServerHandle, zsql_server::Shutdown) + Send + 'static,
) {
    let installed = log_format.parse::<zsql_log::Format>().and_then(|format| {
        zsql_log::init(&zsql_log::Config { name: "zsqld", filter: log.unwrap_or_else(|| zsql_log::filter_for(verbose, "info")), format })
    });
    if let Err(e) = installed {
        eprintln!("error: {e}");
        std::process::exit(2);
    }
    if let Err(e) = commands::serve::serve_with(args, cli::Where::here(project), configure, on_ready) {
        if e.downcast_ref::<tty::Cancelled>().is_some() {
            eprintln!("{e}");
            std::process::exit(130);
        }
        failure::report(&e, false);
        std::process::exit(1);
    }
}

fn run_cli(cli: Cli) {
    let Cli { command, project, no_input, agent, verbose, log, log_format } = cli;
    tty::set_no_input(no_input);
    tty::set_agent(agent);
    let command = match command {
        Some(c) => c,
        // Bare `zsql` on a terminal inside a project is the repl; anywhere
        // else, or with no terminal to talk to, the help.
        None if tty::interactive() && (project.is_some() || config::find_project(Path::new(".")).is_ok()) => {
            Command::Repl { context: None, remote: Remote::default() }
        }
        None => {
            use clap::CommandFactory;
            let _ = Cli::command().print_help();
            return;
        }
    };
    // A closed pipe (`zsql ... | head`) ends the command quietly instead
    // of panicking. The server must keep Rust's default of ignoring
    // SIGPIPE instead, or a client hanging up mid-answer would kill it.
    #[cfg(unix)]
    if !command.serves() {
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        }
    }
    // The log, before anything that might report to it. A server says
    // what it is doing unless told not to; a command says nothing
    // unless asked, so what it prints stays what it always printed.
    let serves = command.serves();
    let installed = log_format.parse::<zsql_log::Format>().and_then(|format| {
        zsql_log::init(&zsql_log::Config {
            name: if serves { "zsqld" } else { "zsql" },
            filter: log.unwrap_or_else(|| zsql_log::filter_for(verbose, if serves { "info" } else { "off" })),
            format,
        })
    });
    if let Err(e) = installed {
        eprintln!("error: {e}");
        std::process::exit(2);
    }
    let json = command.wants_json();
    if let Err(e) = commands::run(command, project) {
        if e.downcast_ref::<tty::Cancelled>().is_some() {
            eprintln!("{e}");
            std::process::exit(130);
        }
        failure::report(&e, json);
        std::process::exit(1);
    }
}
