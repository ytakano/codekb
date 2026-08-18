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

/// Environment variable that, when set to exactly `1`, makes [`main`]
/// install [`install_sigusr1_backtrace_handler`]'s `SIGUSR1` handler before
/// dispatching to any subcommand.
const BACKTRACE_ON_SIGUSR1_ENV_VAR: &str = "CODEKB_BACKTRACE_ON_SIGUSR1";

/// Installs a `SIGUSR1` handler that dumps the interrupted thread's
/// backtrace to stderr, gated behind `$CODEKB_BACKTRACE_ON_SIGUSR1=1`
/// (`plan/codekb.md` item 43, DEFECT-D). A no-op when the variable is
/// unset, so this has zero effect on ordinary runs.
///
/// # Why this exists, and why it is opt-in
///
/// DEFECT-D records a `codekb update` observed busy-spinning at 100%
/// single-threaded user CPU for hours, on a machine where
/// `perf_event_paranoid=4` blocks `perf` and `yama.ptrace_scope=1` blocks
/// `ptrace` attach -- so the spin could not be attributed with either of the
/// usual external tools. This handler exists solely to make a *future*
/// occurrence attributable from inside the process itself: `kill -SIGUSR1
/// <pid>` is delivered to whichever thread the kernel currently picks
/// (exactly the spinning one, if there is one, since it is the one actually
/// running), and that thread prints its own backtrace to stderr -- no perf,
/// no ptrace, and no debugger attach required.
///
/// # Signal-safety: intentionally, narrowly violated
///
/// [`std::backtrace::Backtrace::force_capture`] and `eprintln!` both
/// allocate and format text, so calling them from a signal handler is not
/// async-signal-safe: if the interrupted code was itself inside a
/// non-reentrant allocator call, running this handler is technically
/// undefined behavior. This is accepted deliberately, not overlooked --
/// this handler is diagnostic-only, opt-in, default-off, and its only
/// realistic failure mode is crashing a process that is already stuck and
/// about to be killed for diagnosis anyway. A strictly async-signal-safe
/// handler (writing raw, unresolved frame addresses with `write(2)`) would
/// not answer DEFECT-D's actual question -- "which function is this thread
/// spinning in" -- without a separate offline symbolization pass this
/// project has no other use for.
///
/// # `RUST_BACKTRACE`
///
/// Unaffected either way: unlike the panic hook's backtrace,
/// [`std::backtrace::Backtrace::force_capture`] always resolves symbols
/// regardless of `RUST_BACKTRACE`/`RUST_LIB_BACKTRACE`.
#[cfg(unix)]
fn install_sigusr1_backtrace_handler() {
    if std::env::var(BACKTRACE_ON_SIGUSR1_ENV_VAR).as_deref() != Ok("1") {
        return;
    }

    #[expect(
        clippy::as_conversions,
        reason = "libc::sigaction's sa_sigaction field is a raw `sighandler_t` (usize); casting \
                  an extern \"C\" fn pointer to it (via an intermediate raw pointer, required by \
                  rustc's function_casts_as_integer lint) has no TryFrom/From alternative"
    )]
    let handler_addr = handle_sigusr1_backtrace as *const () as usize;

    // SAFETY: `action` is a `libc::sigaction` fully zero-initialized by
    // `mem::zeroed` and then every field the kernel reads
    // (`sa_sigaction`/`sa_mask`/`sa_flags`) is explicitly set before
    // `sigaction` is called, so no field is read uninitialized.
    // `sigemptyset`/`sigaction` are each given a live, valid pointer to
    // `action` (or `action.sa_mask`) for the duration of their own call and
    // nothing else aliases it concurrently. The installed handler,
    // `handle_sigusr1_backtrace`, is a plain `extern "C" fn(c_int)`, matching
    // the signature `sigaction` expects for a non-`SA_SIGINFO` handler.
    // Passing `null_mut()` for `oldact` is valid per `sigaction(2)` (the
    // previous disposition is simply not returned); this process never
    // needs to restore it.
    #[allow(
        unsafe_code,
        reason = "raw libc::sigaction: no signal-handling crate (e.g. signal-hook) is a direct \
                  dependency of codekb-cli -- only signal-hook-registry is, transitively through \
                  tokio's \"signal\" feature, and it exposes no public handler-registration API \
                  of its own -- so this narrow, best-effort handler uses libc directly; see \
                  SAFETY above"
    )]
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = handler_addr;
        action.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&raw mut action.sa_mask);
        if libc::sigaction(libc::SIGUSR1, &raw const action, std::ptr::null_mut()) != 0 {
            eprintln!(
                "codekb: failed to install SIGUSR1 backtrace handler: {}",
                std::io::Error::last_os_error()
            );
        }
    }
}

/// Non-Unix fallback: `SIGUSR1` and `sigaction` are POSIX-only, so this
/// diagnostic is simply unavailable elsewhere -- `$CODEKB_BACKTRACE_ON_SIGUSR1`
/// is silently a no-op rather than a build error on those platforms.
#[cfg(not(unix))]
fn install_sigusr1_backtrace_handler() {}

/// The `SIGUSR1` handler [`install_sigusr1_backtrace_handler`] installs:
/// dumps the interrupted thread's backtrace to stderr behind a fixed marker
/// line (`codekb: SIGUSR1 backtrace (CODEKB_BACKTRACE_ON_SIGUSR1)`) that log
/// greps can key on, followed by this process's pid. See
/// [`install_sigusr1_backtrace_handler`]'s doc comment for why this
/// deliberately does not keep to strict async-signal-safety.
#[cfg(unix)]
extern "C" fn handle_sigusr1_backtrace(_signum: libc::c_int) {
    let backtrace = std::backtrace::Backtrace::force_capture();
    eprintln!(
        "codekb: SIGUSR1 backtrace (CODEKB_BACKTRACE_ON_SIGUSR1) pid={}\n{backtrace}",
        std::process::id()
    );
}

fn main() -> ExitCode {
    install_sigusr1_backtrace_handler();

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
