//! rust-analyzer HIR and semantic extraction worker (plan/codekb.md
//! Phase 4).
//!
//! Loads one Cargo package/target as a rust-analyzer crate instance and
//! streams its semantic facts -- definitions, structural/type relations
//! (`contains`, `implements`, `overrides`, `reexports`, `satisfies_bound`,
//! `defines`), and resolved call sites (inherent/static-trait/trait-object/
//! closure/foreign-function/macro-generated dispatch, `awaits`, and
//! unresolved records; see `emit.rs` and `body.rs`) -- over stdout using
//! the `codekb-schema` extractor wire protocol.

mod body;
mod cli;
mod emit;
mod fingerprint;
mod workspace;

use std::collections::BTreeSet;

use anyhow::{Context as _, Result};
use clap::Parser as _;
use codekb_schema::{
    BuildContextId, DiagnosticSeverity, ExtractorCapability, ExtractorDiagnostic,
    ExtractorOutputHeader, ExtractorSummary, ExtractorWriter, Language, PROTOCOL_VERSION,
    SCHEMA_VERSION,
};
use ra_ap_hir::CfgOptions;

use cli::TargetSelector;

fn main() -> Result<()> {
    let args = cli::Args::parse();
    let build_context = BuildContextId(args.build_context);
    let is_lib_target = matches!(args.target, TargetSelector::Lib);

    let loaded = workspace::load(
        &args.workspace_root,
        &args.package,
        &args.target,
        args.run_build_scripts,
        &args.features,
        args.no_default_features,
        args.target_triple.as_deref(),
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

    let facts_sent = count_facts(&batch)?;
    let active_cfgs = render_active_cfgs(loaded.krate.cfg(&loaded.db));
    let degraded_cfg = lacks_target_arch(&active_cfgs);

    let header = ExtractorOutputHeader {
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
    };

    let stdout = std::io::stdout();
    let mut writer = ExtractorWriter::new(stdout.lock(), header)
        .context("failed to write the extractor protocol header")?;
    writer
        .send_facts(batch)
        .context("failed to write the extractor fact batch")?;
    if degraded_cfg {
        writer
            .send_diagnostic(ExtractorDiagnostic {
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
            })
            .context("failed to write the extractor degraded-cfg diagnostic")?;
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

/// Counts every fact record in `batch`, for [`ExtractorSummary::facts_sent`].
fn count_facts(batch: &codekb_schema::FactBatch) -> Result<u64> {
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
