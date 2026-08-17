//! `codekb doctor`: reports every missing or incompatible dependency
//! (`plan/codekb.md` Phase 2 acceptance criterion: "codekb doctor reports
//! every missing or incompatible dependency").
//!
//! [`run_doctor`] is the testable core: it takes an already-discovered
//! (optional) [`RepoRoot`], an already-loaded (optional) [`Config`], and a
//! [`CommandRunner`] so external tool probes (`rustc`, `cargo`, `clang++`,
//! `cmake`) can be driven by tests without spawning real processes, mirroring
//! `codekb-build-rust`'s [`probe_toolchain`] pattern. It never stops at the
//! first failing check: every check in the list always runs, and its result
//! is appended to the returned `Vec`, so a caller sees every problem in one
//! pass rather than one at a time across repeated invocations.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use codekb_build_rust::{CommandRunner, SystemRunner, probe_toolchain};
use codekb_core::{Config, RepoRoot};
use codekb_store::Store;

use super::resolve_dir;
use crate::error::CliError;

/// The outcome of one [`run_doctor`] check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckStatus {
    /// The check passed outright.
    Ok,
    /// The check found a condition worth flagging, but not one that should
    /// fail `codekb doctor` as a whole (a missing optional tool, a skipped
    /// check, a partially-stale configuration).
    Warn,
    /// The check found a condition that should fail `codekb doctor`.
    Fail,
}

impl CheckStatus {
    /// The lowercase label this status prints as (`ok`, `warn`, `fail`).
    const fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Fail => "fail",
        }
    }
}

/// One check's name, outcome, and human-readable detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckResult {
    /// Short, stable name of the check (e.g. `"rustc"`, `"config"`).
    pub name: String,
    /// The check's outcome.
    pub status: CheckStatus,
    /// Human-readable detail, printed in parentheses after `name`.
    pub detail: String,
}

impl CheckResult {
    fn new(name: &str, status: CheckStatus, detail: impl Into<String>) -> Self {
        Self {
            name: name.to_string(),
            status,
            detail: detail.into(),
        }
    }
}

/// Runs `codekb doctor --dir <dir>`.
///
/// Prints one `ok: <what> (<detail>)` / `warn: <what> (<detail>)` /
/// `fail: <what> (<detail>)` line per check, followed by a
/// `N ok, N warn, N fail` summary line, and returns [`ExitCode::SUCCESS`] if
/// no check failed (warnings do not affect the exit code) or
/// [`ExitCode::FAILURE`] otherwise.
///
/// Unlike every other subcommand, a failing check is not a [`CliError`]:
/// `codekb doctor`'s entire purpose is to report failures without aborting,
/// so only a failure to resolve `--dir` itself is surfaced as an error.
///
/// # Errors
///
/// Returns [`CliError::ResolveDir`] if `dir` cannot be resolved to an
/// absolute path, or [`CliError::CountOverflow`] if the summary counters
/// overflow `usize`.
pub fn run(dir: Option<&Path>) -> Result<ExitCode, CliError> {
    let target = resolve_dir(dir)?;
    let repo = RepoRoot::discover(&target).ok();
    let config = repo
        .as_ref()
        .and_then(|repo| Config::load(&repo.config_path()).ok());

    let checks = run_doctor(repo.as_ref(), config.as_ref(), &SystemRunner);

    let mut ok_count = 0usize;
    let mut warn_count = 0usize;
    let mut fail_count = 0usize;
    for check in &checks {
        println!(
            "{}: {} ({})",
            check.status.label(),
            check.name,
            check.detail
        );
        let counter = match check.status {
            CheckStatus::Ok => &mut ok_count,
            CheckStatus::Warn => &mut warn_count,
            CheckStatus::Fail => &mut fail_count,
        };
        *counter = counter.checked_add(1).ok_or(CliError::CountOverflow)?;
    }
    println!("{ok_count} ok, {warn_count} warn, {fail_count} fail");

    Ok(if fail_count == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Runs every `codekb doctor` check and returns all of their results.
///
/// `repo` and `config` are `None` when repository discovery or
/// configuration loading failed; checks that depend on either report a
/// `Warn` ("skipped: not in a codekb repository") or are omitted entirely
/// (see each check's own documentation below) rather than aborting the
/// remaining checks.
#[must_use]
pub fn run_doctor(
    repo: Option<&RepoRoot>,
    config: Option<&Config>,
    runner: &dyn CommandRunner,
) -> Vec<CheckResult> {
    let mut checks = vec![
        check_repository(repo),
        check_config(repo, config),
        check_rustc(config, runner),
        check_cargo(config, runner),
        check_clangxx(config, runner),
        check_cmake(runner),
    ];

    if let (Some(repo), Some(config)) = (repo, config) {
        if !config.cxx.compile_commands.is_empty() {
            checks.extend(check_compile_commands(repo, &config.cxx.compile_commands));
        }
        if config.rust.enabled {
            checks.push(check_rust_workspace(repo, config));
        }
    }

    if let Some(repo) = repo {
        checks.push(check_snapshot_database(repo));
        checks.push(check_daemon(repo));
    }

    checks
}

/// Whether Rust tooling is expected to be present: `rust.enabled` when a
/// configuration was loaded, or `true` (the configuration default) when no
/// repository/configuration is available at all.
fn rust_required(config: Option<&Config>) -> bool {
    match config {
        Some(config) => config.rust.enabled,
        None => true,
    }
}

/// Runs `program args...` through `runner` and reports success as `Ok` with
/// the first line of its stdout, trimmed.
fn probe_version(
    runner: &dyn CommandRunner,
    program: &str,
    args: &[&str],
) -> Result<String, String> {
    let output = runner
        .run(program, args)
        .map_err(|source| format!("failed to run `{program}`: {source}"))?;
    if !output.status.success() {
        return Err(format!(
            "`{program}` exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let first_line = stdout.lines().next().unwrap_or("").trim();
    Ok(first_line.to_string())
}

/// Check 1: is there an initialized repository at or above `--dir`?
fn check_repository(repo: Option<&RepoRoot>) -> CheckResult {
    match repo {
        Some(repo) => CheckResult::new(
            "repository",
            CheckStatus::Ok,
            repo.path().display().to_string(),
        ),
        None => CheckResult::new(
            "repository",
            CheckStatus::Fail,
            "no .codekb directory found in this directory or any ancestor",
        ),
    }
}

/// Check 2: does `.codekb/config.toml` load and parse?
fn check_config(repo: Option<&RepoRoot>, config: Option<&Config>) -> CheckResult {
    match (repo, config) {
        (None, _) => CheckResult::new(
            "config",
            CheckStatus::Warn,
            "skipped: not in a codekb repository",
        ),
        (Some(_), Some(config)) => CheckResult::new(
            "config",
            CheckStatus::Ok,
            format!("version {}", config.version),
        ),
        (Some(repo), None) => CheckResult::new(
            "config",
            CheckStatus::Fail,
            format!("failed to load or parse {}", repo.config_path().display()),
        ),
    }
}

/// Check 3: does `rustc -vV` run and parse?
fn check_rustc(config: Option<&Config>, runner: &dyn CommandRunner) -> CheckResult {
    if !rust_required(config) {
        return CheckResult::new("rustc", CheckStatus::Warn, "skipped: rust disabled");
    }
    match probe_toolchain(runner) {
        Ok(info) => CheckResult::new(
            "rustc",
            CheckStatus::Ok,
            format!("{} ({})", info.rustc_version, info.host_triple),
        ),
        Err(source) => CheckResult::new("rustc", CheckStatus::Fail, source.to_string()),
    }
}

/// Check 4: does `cargo --version` run?
fn check_cargo(config: Option<&Config>, runner: &dyn CommandRunner) -> CheckResult {
    if !rust_required(config) {
        return CheckResult::new("cargo", CheckStatus::Warn, "skipped: rust disabled");
    }
    match probe_version(runner, "cargo", &["--version"]) {
        Ok(detail) => CheckResult::new("cargo", CheckStatus::Ok, detail),
        Err(detail) => CheckResult::new("cargo", CheckStatus::Fail, detail),
    }
}

/// Check 5: does `clang++ --version` run? Required (fails when missing)
/// only when `cxx.compile_commands` is configured; otherwise a missing
/// `clang++` is only a warning, since C++ extraction is simply unavailable.
fn check_clangxx(config: Option<&Config>, runner: &dyn CommandRunner) -> CheckResult {
    let required = config.is_some_and(|config| !config.cxx.compile_commands.is_empty());
    match probe_version(runner, "clang++", &["--version"]) {
        Ok(detail) => CheckResult::new("clang++", CheckStatus::Ok, detail),
        Err(_) if required => CheckResult::new(
            "clang++",
            CheckStatus::Fail,
            "not found (required by cxx.compile_commands)",
        ),
        Err(_) => CheckResult::new(
            "clang++",
            CheckStatus::Warn,
            "not found (C++ extraction unavailable)",
        ),
    }
}

/// Check 6: does `cmake --version` run? Never fails: `cmake` is only needed
/// by the future clang driver (`plan/codekb.md` Phase 3), not by anything
/// implemented today.
fn check_cmake(runner: &dyn CommandRunner) -> CheckResult {
    match probe_version(runner, "cmake", &["--version"]) {
        Ok(detail) => CheckResult::new("cmake", CheckStatus::Ok, detail),
        Err(_) => CheckResult::new(
            "cmake",
            CheckStatus::Warn,
            "not found (needed for the planned clang driver)",
        ),
    }
}

/// Check 7 (only when `cxx.compile_commands` is configured): for each
/// configured entry -- a literal path or a glob pattern (see
/// `super::is_glob_pattern`, `commands::update`'s multi-`compile_commands`
/// support) -- does it resolve to file(s) that exist and parse as a
/// compilation database, and do their entries' main files exist on disk?
///
/// Produces one [`CheckResult`] per configured `entries` value, so a
/// multi-entry (colcon-style) configuration's problems are attributable to
/// the specific pattern that caused them. A single-entry configuration
/// keeps the plain `"compile_commands.json"` check name this had before
/// multi-entry support existed.
fn check_compile_commands(repo: &RepoRoot, entries: &[PathBuf]) -> Vec<CheckResult> {
    entries
        .iter()
        .map(|entry| check_compile_commands_entry(repo, entry, entries.len()))
        .collect()
}

/// One [`check_compile_commands`] entry's check, dispatching on whether
/// `entry` is a glob pattern. `entry_count` is the total number of
/// configured entries, used only to decide this result's `name` (see
/// [`check_compile_commands`]'s doc comment).
fn check_compile_commands_entry(repo: &RepoRoot, entry: &Path, entry_count: usize) -> CheckResult {
    let name = if entry_count == 1 {
        "compile_commands.json".to_string()
    } else {
        format!("compile_commands.json ({})", entry.display())
    };

    if super::is_glob_pattern(entry) {
        match super::expand_glob_entry(repo, entry) {
            Ok(matches) if matches.is_empty() => CheckResult::new(
                &name,
                CheckStatus::Warn,
                format!("pattern `{}` matched no files", entry.display()),
            ),
            Ok(matches) => summarize_compile_commands_matches(&name, &matches),
            Err(source) => CheckResult::new(
                &name,
                CheckStatus::Fail,
                format!("failed to expand pattern `{}`: {source}", entry.display()),
            ),
        }
    } else {
        check_single_compile_commands_file(&name, &repo.path().join(entry))
    }
}

/// The original (pre-multi-entry) single-file check: does `resolved` exist,
/// parse as a compilation database, and do its entries' main files exist?
fn check_single_compile_commands_file(name: &str, resolved: &Path) -> CheckResult {
    if !resolved.is_file() {
        return CheckResult::new(
            name,
            CheckStatus::Fail,
            format!("not found at {}", resolved.display()),
        );
    }

    match codekb_build_cxx::load_compilation_database(resolved) {
        Ok(loaded) => {
            let entry_count = loaded.contexts.len();
            let missing = loaded
                .contexts
                .iter()
                .filter(|context| !context.main_file.exists())
                .count();
            if missing > 0 {
                CheckResult::new(
                    name,
                    CheckStatus::Warn,
                    format!("{entry_count} entries ({missing} main file(s) missing)"),
                )
            } else {
                CheckResult::new(name, CheckStatus::Ok, format!("{entry_count} entries"))
            }
        }
        Err(source) => CheckResult::new(
            name,
            CheckStatus::Fail,
            format!("failed to parse: {source}"),
        ),
    }
}

/// Aggregates [`check_single_compile_commands_file`]-equivalent status
/// across every file a glob entry's pattern matched: total matched-file
/// count, summed compilation-database entry count, summed missing-main-file
/// count, and any per-file parse failure.
fn summarize_compile_commands_matches(name: &str, matches: &[PathBuf]) -> CheckResult {
    let mut total_entries: usize = 0;
    let mut total_missing: usize = 0;
    let mut parse_failures = Vec::new();
    for path in matches {
        match codekb_build_cxx::load_compilation_database(path) {
            Ok(loaded) => {
                let missing = loaded
                    .contexts
                    .iter()
                    .filter(|context| !context.main_file.exists())
                    .count();
                let Some(entries_sum) = total_entries.checked_add(loaded.contexts.len()) else {
                    return CheckResult::new(
                        name,
                        CheckStatus::Fail,
                        "entry count overflow while summarizing matches",
                    );
                };
                let Some(missing_sum) = total_missing.checked_add(missing) else {
                    return CheckResult::new(
                        name,
                        CheckStatus::Fail,
                        "missing-file count overflow while summarizing matches",
                    );
                };
                total_entries = entries_sum;
                total_missing = missing_sum;
            }
            Err(source) => parse_failures.push(format!("{}: {source}", path.display())),
        }
    }

    if !parse_failures.is_empty() {
        CheckResult::new(
            name,
            CheckStatus::Fail,
            format!(
                "{} file(s) matched; failed to parse: {}",
                matches.len(),
                parse_failures.join("; ")
            ),
        )
    } else if total_missing > 0 {
        CheckResult::new(
            name,
            CheckStatus::Warn,
            format!(
                "{} file(s) matched ({total_entries} entries, {total_missing} main file(s) missing)",
                matches.len()
            ),
        )
    } else {
        CheckResult::new(
            name,
            CheckStatus::Ok,
            format!(
                "{} file(s) matched ({total_entries} entries)",
                matches.len()
            ),
        )
    }
}

/// Check 8 (only when `rust.enabled`): does `rust.workspace_root` contain a
/// `Cargo.toml`? Mirrors `codekb update`'s own skip behavior
/// (`commands::update::extract_rust`): a missing manifest is a warning, not
/// a failure, since `rust.enabled = true` is a configuration default, not
/// an explicit statement that the repository contains Rust.
fn check_rust_workspace(repo: &RepoRoot, config: &Config) -> CheckResult {
    let workspace_root = repo.path().join(&config.rust.workspace_root);
    if workspace_root.join("Cargo.toml").is_file() {
        CheckResult::new(
            "rust workspace",
            CheckStatus::Ok,
            workspace_root.display().to_string(),
        )
    } else {
        CheckResult::new(
            "rust workspace",
            CheckStatus::Warn,
            "no Cargo.toml (rust discovery will be skipped)",
        )
    }
}

/// Check 9 (only when a repository is present, regardless of whether its
/// configuration loaded): does the snapshot database open, and what is its
/// active snapshot?
fn check_snapshot_database(repo: &RepoRoot) -> CheckResult {
    match Store::open(&repo.db_path()) {
        Ok(store) => match store.active_snapshot() {
            Ok(Some(id)) => CheckResult::new(
                "snapshot database",
                CheckStatus::Ok,
                format!("active snapshot {}", id.0),
            ),
            Ok(None) => {
                CheckResult::new("snapshot database", CheckStatus::Ok, "no active snapshot")
            }
            Err(source) => {
                CheckResult::new("snapshot database", CheckStatus::Fail, source.to_string())
            }
        },
        Err(source) => CheckResult::new("snapshot database", CheckStatus::Fail, source.to_string()),
    }
}

/// Check 10 (only when a repository is present): is a resident daemon
/// (`plan/codekb.md` item 17, Phase B'-2) running for this repository, and
/// does it answer its MCP handshake? No socket present is `Ok` ("not
/// running" is a normal, healthy state -- the thin client auto-spawns one
/// on demand); a socket present but unreachable is `Warn` (the thin client
/// falls back to the direct path either way, so this is not fatal to
/// `codekb`'s own operation, but is worth a human's attention).
fn check_daemon(repo: &RepoRoot) -> CheckResult {
    match super::daemon::doctor_probe(repo) {
        Ok(None) => CheckResult::new("daemon", CheckStatus::Ok, "not running"),
        Ok(Some(version)) => {
            let expected = codekb_mcp::version::expected_server_version();
            if version == expected {
                CheckResult::new(
                    "daemon",
                    CheckStatus::Ok,
                    format!("running, version {version}"),
                )
            } else {
                CheckResult::new(
                    "daemon",
                    CheckStatus::Warn,
                    format!(
                        "running with stale version {version} (this binary expects {expected}); \
                         `codekb daemon stop` to clear it"
                    ),
                )
            }
        }
        Err(detail) => CheckResult::new(
            "daemon",
            CheckStatus::Warn,
            format!("socket present but unreachable: {detail}"),
        ),
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    reason = "test code"
)]
mod tests {
    use std::collections::HashSet;
    use std::fs;
    use std::os::unix::process::ExitStatusExt;
    use std::path::PathBuf;
    use std::process::{ExitStatus, Output};

    use codekb_core::{CxxSection, RustSection, init_repository};

    use super::*;

    /// A [`CommandRunner`] that reports a "not found" I/O error for every
    /// program named in `missing`, and canned success output for every
    /// other program `codekb doctor` probes.
    struct FakeRunner {
        missing: HashSet<&'static str>,
    }

    impl CommandRunner for FakeRunner {
        fn run(&self, program: &str, _args: &[&str]) -> Result<Output, std::io::Error> {
            if self.missing.contains(program) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("{program}: command not found"),
                ));
            }
            let stdout = match program {
                "rustc" => "rustc 1.75.0 (82e1608df 2023-12-21)\nhost: x86_64-unknown-linux-gnu\n",
                "cargo" => "cargo 1.75.0 (1d8b05cdd 2023-11-20)\n",
                "clang++" => "Ubuntu clang version 17.0.6\n",
                "cmake" => "cmake version 3.28.1\n",
                _ => "",
            };
            Ok(Output {
                status: ExitStatus::from_raw(0),
                stdout: stdout.as_bytes().to_vec(),
                stderr: Vec::new(),
            })
        }
    }

    /// Reports every tool `codekb doctor` probes as present.
    fn all_present() -> FakeRunner {
        FakeRunner {
            missing: HashSet::new(),
        }
    }

    /// Reports every program in `programs` as missing; everything else as
    /// present.
    fn missing(programs: &[&'static str]) -> FakeRunner {
        FakeRunner {
            missing: programs.iter().copied().collect(),
        }
    }

    fn temp_repo(tag: &str, config: &Config) -> RepoRoot {
        let root = std::env::temp_dir().join(format!(
            "codekb-cli-doctor-test-{tag}-{}",
            std::process::id()
        ));
        if fs::remove_dir_all(&root).is_err() {
            // first run: nothing to clean up
        }
        fs::create_dir_all(&root).unwrap();
        init_repository(&root, config).unwrap();
        RepoRoot::discover(&root).unwrap()
    }

    fn find<'a>(checks: &'a [CheckResult], name: &str) -> &'a CheckResult {
        checks
            .iter()
            .find(|check| check.name == name)
            .unwrap_or_else(|| panic!("no {name:?} check in {checks:?}"))
    }

    #[test]
    fn happy_path_all_tools_present_reports_no_failures() {
        let repo = temp_repo("happy-path", &Config::default_for("happy-path"));
        let config = Config::load(&repo.config_path()).unwrap();
        let runner = all_present();

        let checks = run_doctor(Some(&repo), Some(&config), &runner);

        assert!(
            checks.iter().all(|check| check.status != CheckStatus::Fail),
            "expected no failures, got {checks:?}"
        );
        assert_eq!(find(&checks, "repository").status, CheckStatus::Ok);
        assert_eq!(find(&checks, "config").status, CheckStatus::Ok);
        assert_eq!(find(&checks, "rustc").status, CheckStatus::Ok);
        assert_eq!(find(&checks, "cargo").status, CheckStatus::Ok);
        // compile_commands is unset by default: clang++ presence is
        // reported, but it is optional either way.
        assert_eq!(find(&checks, "clang++").status, CheckStatus::Ok);
        // No `cxx.compile_commands` configured: the check is omitted.
        assert!(
            !checks
                .iter()
                .any(|check| check.name == "compile_commands.json")
        );
        assert_eq!(find(&checks, "snapshot database").status, CheckStatus::Ok);
    }

    #[test]
    fn clang_missing_is_warn_when_compile_commands_unset() {
        let repo = temp_repo("clang-warn", &Config::default_for("clang-warn"));
        let config = Config::load(&repo.config_path()).unwrap();
        let runner = missing(&["clang++"]);

        let checks = run_doctor(Some(&repo), Some(&config), &runner);

        let clang = find(&checks, "clang++");
        assert_eq!(clang.status, CheckStatus::Warn);
        assert!(clang.detail.contains("not found"));
    }

    #[test]
    fn rustc_missing_with_rust_enabled_fails() {
        let repo = temp_repo("rustc-fail", &Config::default_for("rustc-fail"));
        let config = Config::load(&repo.config_path()).unwrap();
        assert!(config.rust.enabled);
        let runner = missing(&["rustc"]);

        let checks = run_doctor(Some(&repo), Some(&config), &runner);

        assert_eq!(find(&checks, "rustc").status, CheckStatus::Fail);
    }

    #[test]
    fn rustc_missing_with_rust_disabled_is_skipped_not_failed() {
        let mut config = Config::default_for("rustc-skip");
        config.rust = RustSection {
            enabled: false,
            ..config.rust
        };
        let repo = temp_repo("rustc-skip", &config);
        let loaded = Config::load(&repo.config_path()).unwrap();
        let runner = missing(&["rustc"]);

        let checks = run_doctor(Some(&repo), Some(&loaded), &runner);

        let rustc = find(&checks, "rustc");
        assert_eq!(rustc.status, CheckStatus::Warn);
        assert_eq!(rustc.detail, "skipped: rust disabled");
    }

    #[test]
    fn configured_but_missing_compile_commands_fails() {
        let mut config = Config::default_for("cc-missing");
        config.cxx = CxxSection {
            compile_commands: vec![PathBuf::from("compile_commands.json")],
            ..CxxSection::default()
        };
        config.rust = RustSection {
            enabled: false,
            ..config.rust
        };
        let repo = temp_repo("cc-missing", &config);
        let loaded = Config::load(&repo.config_path()).unwrap();
        let runner = all_present();

        let checks = run_doctor(Some(&repo), Some(&loaded), &runner);

        assert_eq!(
            find(&checks, "compile_commands.json").status,
            CheckStatus::Fail
        );
        // Now that `cxx.compile_commands` is configured, clang++ is
        // required (but present here, so still Ok).
        assert_eq!(find(&checks, "clang++").status, CheckStatus::Ok);
    }

    /// Writes a `compile_commands.json` at `repo`-relative `rel` with one
    /// entry naming `source` (also written, so the "main file exists" leg
    /// of [`check_compile_commands`] reports `Ok`).
    fn write_compile_commands_and_source(repo: &RepoRoot, rel: &str, source: &str) {
        let source_abs = repo.path().join(source);
        fs::create_dir_all(source_abs.parent().unwrap()).unwrap();
        fs::write(&source_abs, "int main() { return 0; }\n").unwrap();

        let entries = serde_json::json!([
            {
                "directory": repo.path().to_string_lossy(),
                "file": source,
                "arguments": ["clang++", "-std=c++17", "-c", source],
            }
        ]);
        let path = repo.path().join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, serde_json::to_string_pretty(&entries).unwrap()).unwrap();
    }

    #[test]
    fn glob_compile_commands_pattern_matching_files_reports_ok() {
        let mut config = Config::default_for("cc-glob-ok");
        config.rust = RustSection {
            enabled: false,
            ..config.rust
        };
        let repo = temp_repo("cc-glob-ok", &config);
        write_compile_commands_and_source(&repo, "build/a/compile_commands.json", "src/a.cpp");
        write_compile_commands_and_source(&repo, "build/b/compile_commands.json", "src/b.cpp");

        let mut loaded = Config::load(&repo.config_path()).unwrap();
        loaded.cxx.compile_commands = vec![PathBuf::from("build/*/compile_commands.json")];
        let runner = all_present();

        let checks = run_doctor(Some(&repo), Some(&loaded), &runner);

        let check = find(&checks, "compile_commands.json");
        assert_eq!(check.status, CheckStatus::Ok);
        assert!(
            check.detail.contains("2 file(s) matched"),
            "unexpected detail: {}",
            check.detail
        );
    }

    #[test]
    fn glob_compile_commands_pattern_matching_nothing_is_warn_not_fail() {
        let mut config = Config::default_for("cc-glob-zero-match");
        config.rust = RustSection {
            enabled: false,
            ..config.rust
        };
        let repo = temp_repo("cc-glob-zero-match", &config);
        // `build/` does not exist at all -- a colcon/ROS 2 workspace before
        // its first build.

        let mut loaded = Config::load(&repo.config_path()).unwrap();
        loaded.cxx.compile_commands = vec![PathBuf::from("build/*/compile_commands.json")];
        let runner = all_present();

        let checks = run_doctor(Some(&repo), Some(&loaded), &runner);

        let check = find(&checks, "compile_commands.json");
        assert_eq!(check.status, CheckStatus::Warn);
        assert!(
            check.detail.contains("matched no files"),
            "unexpected detail: {}",
            check.detail
        );
        // A zero-match glob is only a warning: it must not fail `codekb
        // doctor` as a whole.
        assert!(checks.iter().all(|c| c.status != CheckStatus::Fail));
    }

    #[test]
    fn multi_entry_compile_commands_gets_one_named_check_per_entry() {
        let mut config = Config::default_for("cc-multi-entry");
        config.rust = RustSection {
            enabled: false,
            ..config.rust
        };
        let repo = temp_repo("cc-multi-entry", &config);
        write_compile_commands_and_source(&repo, "a/compile_commands.json", "src/a.cpp");

        let mut loaded = Config::load(&repo.config_path()).unwrap();
        loaded.cxx.compile_commands = vec![
            PathBuf::from("a/compile_commands.json"),
            PathBuf::from("does/not/exist.json"),
        ];
        let runner = all_present();

        let checks = run_doctor(Some(&repo), Some(&loaded), &runner);

        let ok_check = find(&checks, "compile_commands.json (a/compile_commands.json)");
        assert_eq!(ok_check.status, CheckStatus::Ok);
        let fail_check = find(&checks, "compile_commands.json (does/not/exist.json)");
        assert_eq!(fail_check.status, CheckStatus::Fail);
    }

    #[test]
    fn not_a_repository_still_runs_tool_checks() {
        let runner = all_present();

        let checks = run_doctor(None, None, &runner);

        assert_eq!(find(&checks, "repository").status, CheckStatus::Fail);
        assert_eq!(find(&checks, "config").status, CheckStatus::Warn);
        assert!(checks.iter().any(|check| check.name == "rustc"));
        assert!(checks.iter().any(|check| check.name == "cargo"));
        assert_eq!(find(&checks, "rustc").status, CheckStatus::Ok);
        assert_eq!(find(&checks, "cargo").status, CheckStatus::Ok);
        // No repository: the repo-only checks are omitted entirely.
        assert!(!checks.iter().any(|check| check.name == "snapshot database"));
    }
}
