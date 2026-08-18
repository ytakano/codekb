//! rust-analyzer HIR and semantic extraction worker (plan/codekb.md
//! Phase 4; Remaining-work #12's `--batch` mode).
//!
//! Loads one Cargo package/target as a rust-analyzer crate instance and
//! streams its semantic facts -- definitions, structural/type relations
//! (`contains`, `implements`, `overrides`, `reexports`, `satisfies_bound`,
//! `defines`), and resolved call sites (inherent/static-trait/trait-object/
//! closure/foreign-function/macro-generated dispatch, `awaits`, and
//! unresolved records; see `emit.rs` and `body.rs`) -- over stdout using
//! the `codekb-schema` extractor wire protocol.
//!
//! With `--batch`, the workspace is loaded exactly once
//! (`workspace::load_workspace`) and one such session is emitted per named
//! crate instance, consecutively on the same stdout stream (`run_batch`):
//! this is the "one process per (workspace, spec)" optimization plan/
//! codekb.md Remaining-work #12 describes, replacing what would otherwise
//! be one full rust-analyzer workspace load per build context.

mod batch;
mod body;
mod cli;
mod emit;
mod fingerprint;
mod oracle;
mod resolve;
mod workspace;

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context as _, Result, anyhow};
use clap::Parser as _;
use codekb_schema::{
    BuildContextId, DiagnosticSeverity, ExtractorCapability, ExtractorDiagnostic,
    ExtractorOutputHeader, ExtractorSummary, ExtractorWriter, FactBatch, Language,
    PROTOCOL_VERSION, SCHEMA_VERSION,
};
use ra_ap_hir::CfgOptions;

use batch::BatchEntry;
use cli::TargetSelector;

fn main() -> Result<()> {
    // `--print-extractor-version` (plan/codekb.md's live extractor-version
    // staleness fix): a standalone probe `codekb-extract-rust` runs once per
    // `codekb update` to detect an upgraded worker, checked directly against
    // the raw arguments before `cli::Args::parse()` ever runs -- mirroring
    // `codekb-clang-driver --print-extractor-version`'s own pre-parse check
    // (see `cli::Args`'s own doc comment for why this is not one of that
    // struct's fields) -- so it never needs `--workspace-root` or any other
    // otherwise-required flag.
    if std::env::args().any(|arg| arg == "--print-extractor-version") {
        println!("{}", emit::EXTRACTOR_VERSION);
        return Ok(());
    }
    let args = cli::Args::parse();
    match (&args.batch, &args.oracle) {
        (Some(batch_path), None) => run_batch(&args, batch_path),
        (None, Some(oracle_path)) => run_oracle(&args, oracle_path),
        (None, None) => run_single(&args),
        // Unreachable given `--oracle`'s `conflicts_with_all = [..,
        // "batch"]`, but modeled as a typed error rather than an
        // `unreachable!()` per this worker's no-panics rule.
        (Some(_), Some(_)) => Err(anyhow!("--batch and --oracle are mutually exclusive")),
    }
}

/// Runs the non-batch (`--package`/`--target`/`--build-context`) path:
/// behaves exactly as this worker did before it gained `--batch` support.
/// A failure anywhere here -- workspace load, crate lookup, or extraction
/// itself -- fails the whole process: there is only one crate instance in
/// play, so there is no "rest of the batch" to keep going with.
fn run_single(args: &cli::Args) -> Result<()> {
    let build_context = BuildContextId(require(args.build_context, "build-context")?);
    let package = require_ref(args.package.as_deref(), "package")?;
    let target = require_ref(args.target.as_ref(), "target")?;
    let is_lib_target = matches!(target, TargetSelector::Lib);

    let loaded = workspace::load(
        &args.workspace_root,
        package,
        target,
        args.run_build_scripts,
        &args.features,
        args.no_default_features,
        args.target_triple.as_deref(),
        &args.select,
    )
    .context("failed to load the requested crate instance")?;

    let batch = emit::extract(
        &loaded.db,
        &loaded.vfs,
        loaded.krate,
        &loaded.workspace_root,
        build_context,
        is_lib_target,
    )
    .context("failed to extract semantic facts")?;

    let active_cfgs = render_active_cfgs(loaded.krate.cfg(&loaded.db));
    write_success_session(build_context, active_cfgs, batch, &loaded.excess_features)
}

/// Runs the `--batch` path (plan/codekb.md Remaining-work #12): loads the
/// requested workspace exactly once, then emits one complete protocol
/// session per batch entry, in file order (see [`emit_batch_entry`] for
/// what "complete" means on a per-entry failure). Only a failure to load
/// the workspace itself (shared by every entry, and read before any entry
/// can be processed) fails the whole invocation.
fn run_batch(args: &cli::Args, batch_path: &Path) -> Result<()> {
    let entries = batch::parse_batch_file(batch_path)?;

    let loaded = workspace::load_workspace(
        &args.workspace_root,
        args.run_build_scripts,
        &args.features,
        args.no_default_features,
        args.target_triple.as_deref(),
        &args.select,
    )
    .context("failed to load the workspace for batch extraction")?;

    for entry in &entries {
        emit_batch_entry(&loaded, entry)?;
    }
    Ok(())
}

/// Runs the `--oracle` path (plan/codekb.md Remaining-work #1): loads the
/// requested workspace exactly once, then hands it to [`oracle::run`] to
/// answer the request stream at `requests_path`, writing responses to
/// stdout. Only a failure to load the workspace itself, or a failure in
/// `oracle::run` that prevents the whole stream from being processed,
/// fails this invocation; a single request's own resolution failure is
/// reported inline instead (see `oracle`'s module doc comment).
fn run_oracle(args: &cli::Args, requests_path: &Path) -> Result<()> {
    let loaded = workspace::load_workspace(
        &args.workspace_root,
        args.run_build_scripts,
        &args.features,
        args.no_default_features,
        args.target_triple.as_deref(),
        &args.select,
    )
    .context("failed to load the workspace for oracle mode")?;

    let stdout = std::io::stdout();
    let mut writer = stdout.lock();
    oracle::run(loaded, requests_path, &mut writer)
}

/// Emits one complete protocol session for `entry` against the already
/// loaded `loaded` workspace: a successful extraction, or -- if `entry`'s
/// package/target cannot be found, or extraction itself fails -- a session
/// whose `Done.failed` is `true` and whose diagnostic names the problem.
/// Either way this writes exactly one well-formed session; only an I/O
/// failure actually writing to stdout propagates as an error from this
/// function, so one bad entry never aborts the rest of the batch.
fn emit_batch_entry(loaded: &workspace::LoadedWorkspace, entry: &BatchEntry) -> Result<()> {
    let build_context = BuildContextId(entry.build_context);
    match workspace::find_crate_instance(loaded, &entry.package, &entry.target) {
        Ok(krate) => {
            let active_cfgs = render_active_cfgs(krate.cfg(&loaded.db));
            let excess_features = loaded.excess_features_for(&entry.package);
            let is_lib_target = matches!(entry.target, TargetSelector::Lib);
            match emit::extract(
                &loaded.db,
                &loaded.vfs,
                krate,
                &loaded.workspace_root,
                build_context,
                is_lib_target,
            ) {
                Ok(batch) => {
                    write_success_session(build_context, active_cfgs, batch, &excess_features)
                }
                Err(err) => write_failed_session(
                    build_context,
                    active_cfgs,
                    format!("extraction failed for package `{}`: {err:#}", entry.package),
                ),
            }
        }
        // No crate instance was found, so there is no `active_cfgs` to
        // report for it: an empty list, not a guess.
        Err(err) => write_failed_session(
            build_context,
            Vec::new(),
            format!(
                "failed to locate package `{}` target {:?}: {err:#}",
                entry.package, entry.target
            ),
        ),
    }
}

/// Writes one successful protocol session to stdout: header, the extracted
/// `batch`, an optional degraded-cfg diagnostic, an optional package-
/// selection guardrail diagnostic (see [`survived_excess_features`]), then
/// `Done{failed: false}`.
fn write_success_session(
    build_context: BuildContextId,
    active_cfgs: Vec<String>,
    batch: FactBatch,
    excess_features: &BTreeSet<String>,
) -> Result<()> {
    let facts_sent = count_facts(&batch)?;
    let degraded_cfg = lacks_target_arch(&active_cfgs);
    let survived = survived_excess_features(&active_cfgs, excess_features);
    let header = build_header(build_context, active_cfgs);

    let stdout = std::io::stdout();
    let mut writer = ExtractorWriter::new(stdout.lock(), header)
        .context("failed to write the extractor protocol header")?;
    writer
        .send_facts(batch)
        .context("failed to write the extractor fact batch")?;
    if degraded_cfg {
        writer
            .send_diagnostic(degraded_cfg_diagnostic())
            .context("failed to write the extractor degraded-cfg diagnostic")?;
    }
    if !survived.is_empty() {
        writer
            .send_diagnostic(selection_guardrail_diagnostic(&survived))
            .context("failed to write the extractor selection-guardrail diagnostic")?;
    }
    writer
        .finish(ExtractorSummary {
            batches_sent: 1,
            facts_sent,
            failed: false,
            failure_reason: None,
        })
        .context("failed to write the extractor protocol summary")?;
    Ok(())
}

/// Writes one failed protocol session to stdout: header (with whatever
/// `active_cfgs` is known, empty if none), an error diagnostic naming
/// `reason`, then `Done{failed: true, failure_reason: Some(reason)}`.
fn write_failed_session(
    build_context: BuildContextId,
    active_cfgs: Vec<String>,
    reason: String,
) -> Result<()> {
    let header = build_header(build_context, active_cfgs);
    let stdout = std::io::stdout();
    let mut writer = ExtractorWriter::new(stdout.lock(), header)
        .context("failed to write the extractor protocol header")?;
    writer
        .send_diagnostic(ExtractorDiagnostic {
            severity: DiagnosticSeverity::Error,
            message: reason.clone(),
            file: None,
            line: None,
        })
        .context("failed to write the extractor failure diagnostic")?;
    writer
        .finish(ExtractorSummary {
            batches_sent: 0,
            facts_sent: 0,
            failed: true,
            failure_reason: Some(reason),
        })
        .context("failed to write the extractor protocol summary")?;
    Ok(())
}

/// Builds the [`ExtractorOutputHeader`] shared by every session this
/// worker emits, whether from [`run_single`] or one entry of [`run_batch`].
fn build_header(build_context: BuildContextId, active_cfgs: Vec<String>) -> ExtractorOutputHeader {
    ExtractorOutputHeader {
        protocol_version: PROTOCOL_VERSION,
        schema_version: SCHEMA_VERSION,
        extractor_name: "codekb-ra-worker".to_owned(),
        extractor_version: emit::EXTRACTOR_VERSION.to_owned(),
        language: Language::Rust,
        build_context,
        capabilities: vec![
            ExtractorCapability::Symbols,
            ExtractorCapability::Calls,
            ExtractorCapability::Types,
            ExtractorCapability::Overrides,
            ExtractorCapability::MacroProvenance,
        ],
        active_cfgs,
    }
}

/// The degraded-cfg-evaluation diagnostic emitted whenever
/// [`lacks_target_arch`] flags a session's `active_cfgs` (see that
/// function's doc comment for what triggers it).
fn degraded_cfg_diagnostic() -> ExtractorDiagnostic {
    ExtractorDiagnostic {
        severity: DiagnosticSeverity::Warning,
        message: "degraded cfg evaluation: active_cfgs has no target_arch atom; \
                  rustc/cargo cfg probing likely failed for this crate instance's \
                  target (a custom target-spec JSON needs cargo/rustc support this \
                  worker's pinned toolchain may not provide -- see workspace::load's \
                  CARGO_UNSTABLE_JSON_TARGET_SPEC handling), so facts below reflect an \
                  impoverished cfg-empty skeleton rather than this crate instance's \
                  real configuration"
            .to_owned(),
        file: None,
        line: None,
    }
}

/// Resolves a required single-mode argument. Clap's
/// `required_unless_present = "batch"` already guarantees this is `Some`
/// by the time `run_single` runs; still expressed as a propagated
/// [`Result`] rather than an `unwrap`, per this worker's no-panics rule.
fn require<T>(value: Option<T>, flag: &str) -> Result<T> {
    value.ok_or_else(|| anyhow!("--{flag} is required when --batch is not given"))
}

/// Reference-taking counterpart of [`require`], for fields borrowed rather
/// than moved out of `args`.
fn require_ref<'a, T: ?Sized>(value: Option<&'a T>, flag: &str) -> Result<&'a T> {
    value.ok_or_else(|| anyhow!("--{flag} is required when --batch is not given"))
}

/// Counts every fact record in `batch`, for [`ExtractorSummary::facts_sent`].
fn count_facts(batch: &FactBatch) -> Result<u64> {
    let counts = [
        batch.symbols.len(),
        batch.relations.len(),
        batch.call_sites.len(),
        batch.call_targets.len(),
    ];
    let mut total: u64 = 0;
    for count in counts {
        let count = u64::try_from(count).context("fact count exceeds u64")?;
        total = total
            .checked_add(count)
            .context("fact count overflowed u64")?;
    }
    Ok(total)
}

/// Renders `cfg`'s active cfg atoms as canonical strings for
/// [`ExtractorOutputHeader::active_cfgs`]: `key="value"` for a key/value
/// atom (e.g. `feature="alt"`, `target_arch="aarch64"`), or the bare key for
/// a flag atom (e.g. `unix`), sorted and deduplicated.
///
/// Deliberately keeps every atom, including the ever-present `true` flag
/// [`CfgOptions`]'s default state always carries (`docs/semantic-model.md`
/// section 2.2/Remaining-work item 11: this field reports what
/// rust-analyzer actually applied, truth over tidiness, so nothing here is
/// filtered out as noise).
fn render_active_cfgs(cfg: &CfgOptions) -> Vec<String> {
    let mut keys: BTreeSet<String> = BTreeSet::new();
    for key in cfg.get_cfg_keys() {
        keys.insert(key.as_str().to_owned());
    }
    let mut rendered: BTreeSet<String> = BTreeSet::new();
    for key in &keys {
        let mut had_value = false;
        for value in cfg.get_cfg_values(key) {
            had_value = true;
            rendered.insert(format!("{key}=\"{value}\""));
        }
        if !had_value {
            rendered.insert(key.clone());
        }
    }
    rendered.into_iter().collect()
}

/// True when `active_cfgs` (as [`render_active_cfgs`] renders it) carries no
/// `target_arch="..."` atom.
///
/// Every crate instance this worker loads has a target architecture, so a
/// complete cfg evaluation always contributes exactly one `target_arch`
/// atom; its total absence is the signature of the cfg-probe collapse a
/// custom target-spec JSON can trigger against this worker's pinned
/// toolchain (`workspace::load`'s `CARGO_UNSTABLE_JSON_TARGET_SPEC`
/// handling exists to prevent it, but this check stays as a guardrail for
/// any other way the same collapse could occur).
fn lacks_target_arch(active_cfgs: &[String]) -> bool {
    !active_cfgs
        .iter()
        .any(|cfg| cfg.starts_with("target_arch="))
}

/// Which of `excess_features` (see [`workspace::LoadedCrate::excess_features`]/
/// [`workspace::LoadedWorkspace::excess_features_for`]) still show up in
/// `active_cfgs` as a `feature="..."` atom, despite `--select`'s
/// `cfg_overrides` having been set up specifically to disable them
/// (`resolve::compute_overrides`'s module doc comment has the full
/// mechanism). A non-empty result means that guardrail failed for this
/// crate instance -- surfaced as a warning diagnostic rather than silently
/// trusted, mirroring [`lacks_target_arch`]'s existing degraded-cfg
/// guardrail.
fn survived_excess_features(
    active_cfgs: &[String],
    excess_features: &BTreeSet<String>,
) -> Vec<String> {
    excess_features
        .iter()
        .filter(|feature| {
            let atom = format!("feature=\"{feature}\"");
            active_cfgs.contains(&atom)
        })
        .cloned()
        .collect()
}

/// The package-selection guardrail diagnostic emitted whenever
/// [`survived_excess_features`] finds a session's `active_cfgs` still
/// carrying an atom `--select`'s `cfg_overrides` should have disabled.
fn selection_guardrail_diagnostic(survived: &[String]) -> ExtractorDiagnostic {
    ExtractorDiagnostic {
        severity: DiagnosticSeverity::Warning,
        message: format!(
            "package selection guardrail: cfg_overrides did not remove excess feature \
             atom(s) after defeating whole-workspace unification via --select; still present \
             in active_cfgs: {survived:?} (see codekb-ra-worker::resolve::compute_overrides)"
        ),
        file: None,
        line: None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
mod tests {
    use super::lacks_target_arch;

    #[test]
    fn detects_absence_of_target_arch() {
        let degraded = vec!["rust_analyzer".to_owned(), "true".to_owned()];
        assert!(lacks_target_arch(&degraded));
    }

    #[test]
    fn recognizes_presence_of_target_arch() {
        let healthy = vec![
            "rust_analyzer".to_owned(),
            "target_arch=\"aarch64\"".to_owned(),
            "true".to_owned(),
        ];
        assert!(!lacks_target_arch(&healthy));
    }

    #[test]
    fn empty_cfgs_are_degraded() {
        assert!(lacks_target_arch(&[]));
    }
}
