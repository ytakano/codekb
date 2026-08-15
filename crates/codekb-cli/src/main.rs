//! Command-line interface for the codekb semantic knowledge base
//! (`plan/codekb.md` section 1, Phase 1).
//!
//! This binary is deliberately thin: argument parsing and error printing
//! only. Every subcommand's actual work lives in [`commands`], and
//! `codekb update`'s orchestration is further factored into a
//! dependency-injected `run_update` (see [`commands::update`]) so it can be
//! driven by tests without spawning this binary.

mod commands;
mod error;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use error::CliError;

/// codekb: a local semantic knowledge base for large C++ and Rust
/// repositories.
#[derive(Debug, Parser)]
#[command(name = "codekb", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Bootstrap a new codekb repository (`.codekb/config.toml`).
    Init {
        /// Repository root to initialize. Defaults to the current directory.
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Discover build contexts, extract facts, and activate a new snapshot.
    ///
    /// Incremental (plan/codekb.md Phase 11) is the default whenever a
    /// previous active snapshot exists: a build context whose identity is
    /// unchanged, whose last extraction succeeded, and whose referenced
    /// files still hash the same on disk reuses its previous facts instead
    /// of re-running the extractor. `--full` forces every discovered
    /// context to be extracted fresh, regardless.
    Update {
        /// Repository root to update. Defaults to the current directory.
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Force re-extraction of every discovered build context, ignoring
        /// any previous active snapshot's shards.
        #[arg(long)]
        full: bool,
        /// Number of `codekb-clang-driver` processes to run concurrently
        /// during C++ extraction (plan/codekb.md item 5's "parallel
        /// extraction" lever). Defaults to the host's available
        /// parallelism, clamped to `[1, 8]` -- each `codekb-clang-driver`
        /// invocation can use roughly 0.5-1.5 GiB of memory, so an
        /// unclamped default on a very wide machine risks exhausting
        /// memory. Passing this flag always runs the update through the
        /// direct path, even when a resident daemon is available, since the
        /// daemon's update job has no way to honor a job count of its own.
        #[arg(long)]
        jobs: Option<usize>,
    },
    /// Report the repository's active snapshot and build-context coverage.
    Status {
        /// Repository root to inspect. Defaults to the current directory.
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Also print a semantic-coverage summary.
        #[arg(long)]
        semantic: bool,
    },
    /// Report every missing or incompatible dependency (rustc, cargo,
    /// clang++, cmake, the configured compile database, ...).
    Doctor {
        /// Repository root to inspect. Defaults to the current directory.
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Validate the active snapshot's semantic invariants and print quality
    /// metrics (`plan/codekb.md` Phase 6: "Semantic Validation and Quality
    /// Gates").
    Validate {
        /// Repository root to inspect. Defaults to the current directory.
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Reserved for a future, more expensive validation pass; currently
        /// equivalent to the default (see `commands::validate::run`).
        #[arg(long)]
        semantic: bool,
    },
    /// Query semantic facts computed for the repository's active snapshot
    /// (`plan/codekb.md` Phase 10: "CLI and MCP Query Interface").
    Query {
        #[command(subcommand)]
        query: commands::query::QueryCommand,
    },
    /// Serve semantic queries to coding agents or human viewers
    /// (`plan/codekb.md` Phase 10: "the MCP server"; Phase 14: "the
    /// live-monitoring dashboard").
    Serve {
        /// Repository root to serve. Defaults to the current directory.
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Serve the read-only MCP tool set over stdio. Mutually exclusive
        /// with `--viz`; exactly one of the two is required explicitly, so
        /// a bare `codekb serve` is never mistaken for a no-op.
        #[arg(long)]
        mcp: bool,
        /// Serve the live-monitoring dashboard on `127.0.0.1`: a real-time
        /// feed of every coding-agent query the resident daemon answers,
        /// plus an investigation-chain view. Ensures a resident daemon is
        /// running first (auto-spawning one, exactly like `codekb query`)
        /// -- there is no dashboard without it. Mutually exclusive with
        /// `--mcp`.
        #[arg(long)]
        viz: bool,
        /// Port `--viz` binds on `127.0.0.1`. Ignored without `--viz`.
        #[arg(long, default_value_t = codekb_viz::DEFAULT_PORT)]
        port: u16,
    },
    /// Manage the resident UDS daemon that backs `codekb query`/`codekb
    /// update`'s thin-client path (`plan/codekb.md` item 17, Phase B'-2).
    Daemon {
        #[command(subcommand)]
        command: DaemonCommand,
    },
}

/// `codekb daemon <SUBCOMMAND>` (`plan/codekb.md` item 17, Phase B'-2).
#[derive(Debug, Subcommand)]
enum DaemonCommand {
    /// Run the daemon in the foreground until it is shut down (the
    /// `shutdown` tool, or the idle-exit timer). Normally not run directly
    /// -- `codekb query`/`codekb update` auto-spawn a detached daemon on
    /// demand, and `codekb daemon start` does the same explicitly.
    Run {
        /// Repository root to serve. Defaults to the current directory.
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Exit once the daemon has had zero open connections for this
        /// many seconds.
        #[arg(long, default_value_t = codekb_mcp::daemon::DEFAULT_IDLE_TIMEOUT.as_secs())]
        idle_timeout_secs: u64,
        /// Watch the repository for source changes and turn debounced
        /// changes into incremental update jobs (`codekb_mcp::daemon`'s
        /// "File watching" doc section). The effective setting is this flag
        /// OR the repository's `[daemon] watch` config -- either one turns
        /// watching on.
        #[arg(long)]
        watch: bool,
        /// How many milliseconds of quiet time the file watcher waits for
        /// before acting on a burst of changes. Only meaningful when
        /// watching is on (`--watch` or `[daemon] watch = true`).
        #[arg(long, default_value_t = default_watch_debounce_ms())]
        watch_debounce_ms: u64,
    },
    /// Spawn a detached daemon process and wait for it to become ready.
    Start {
        /// Repository root to serve. Defaults to the current directory.
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Request a graceful shutdown of the resident daemon (falls back to
    /// `SIGTERM` if no live connection can be made).
    Stop {
        /// Repository root whose daemon to stop. Defaults to the current
        /// directory.
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Report whether a daemon is running for this repository, and its
    /// socket path, pid, and version-handshake string.
    Status {
        /// Repository root to inspect. Defaults to the current directory.
        #[arg(long)]
        dir: Option<PathBuf>,
    },
}

/// `codekb daemon run --watch`'s `--watch-debounce-ms` default: the same
/// quiet period [`codekb_mcp::daemon::DaemonOptions::watch_debounce`]
/// defaults to, expressed in milliseconds for clap's flag surface. Falls
/// back to `2000` (matching [`codekb_mcp::daemon::DEFAULT_WATCH_DEBOUNCE`]'s
/// own value) only if that duration's millisecond count somehow did not fit
/// a `u64` -- unreachable for the fixed, small constant this crate ships,
/// but `default_value_t` still needs a total function.
fn default_watch_debounce_ms() -> u64 {
    u64::try_from(codekb_mcp::daemon::DEFAULT_WATCH_DEBOUNCE.as_millis()).unwrap_or(2000)
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    match cli.command {
        Command::Init { dir } => finish(commands::init::run(dir.as_deref())),
        Command::Update { dir, full, jobs } => {
            finish(commands::update::run(dir.as_deref(), full, jobs))
        }
        Command::Status { dir, semantic } => {
            finish(commands::status::run(dir.as_deref(), semantic))
        }
        // `codekb doctor` never treats a failing check as a `CliError`: it
        // reports every check and encodes overall pass/fail in the
        // `ExitCode` it returns directly, rather than in `main`'s
        // `Ok(()) -> SUCCESS` / `Err(_) -> FAILURE` convention used by every
        // other subcommand (see `commands::doctor::run`'s doc comment).
        Command::Doctor { dir } => match commands::doctor::run(dir.as_deref()) {
            Ok(code) => code,
            Err(err) => {
                print_error(&err);
                ExitCode::FAILURE
            }
        },
        // Mirrors `Command::Doctor`: a violation is encoded in the returned
        // `ExitCode` directly, not as a `CliError` (see
        // `commands::validate::run`'s doc comment).
        Command::Validate { dir, semantic } => {
            match commands::validate::run(dir.as_deref(), semantic) {
                Ok(code) => code,
                Err(err) => {
                    print_error(&err);
                    ExitCode::FAILURE
                }
            }
        }
        Command::Query { query } => finish(commands::query::run(query)),
        Command::Serve {
            dir,
            mcp,
            viz,
            port,
        } => finish(commands::serve::run(dir.as_deref(), mcp, viz, port)),
        Command::Daemon { command } => match command {
            DaemonCommand::Run {
                dir,
                idle_timeout_secs,
                watch,
                watch_debounce_ms,
            } => finish(commands::daemon::run(
                dir.as_deref(),
                idle_timeout_secs,
                watch,
                watch_debounce_ms,
            )),
            DaemonCommand::Start { dir } => finish(commands::daemon::start(dir.as_deref())),
            DaemonCommand::Stop { dir } => finish(commands::daemon::stop(dir.as_deref())),
            DaemonCommand::Status { dir } => finish(commands::daemon::status(dir.as_deref())),
        },
    }
}

/// Converts a subcommand's `Result<(), CliError>` into an [`ExitCode`],
/// printing the error (and its cause chain) first if it failed.
fn finish(result: Result<(), CliError>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            print_error(&err);
            ExitCode::FAILURE
        }
    }
}

/// Prints `err` as a single `error: {err}` line, followed by one
/// `caused by: ` line per cause in its [`std::error::Error::source`] chain.
fn print_error(err: &CliError) {
    eprintln!("error: {err}");
    let mut cause = std::error::Error::source(err);
    while let Some(source) = cause {
        eprintln!("caused by: {source}");
        cause = source.source();
    }
}
