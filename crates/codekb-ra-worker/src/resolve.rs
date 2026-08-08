//! Computing `cfg_overrides` that defeat cargo's whole-workspace feature
//! unification for a `--select`ed package closure (plan/codekb.md
//! Remaining-work #11).
//!
//! Cargo resolves an entire workspace as one unit unless a build is scoped
//! to a package selection (`cargo build -p <pkg>`, resolver v2's
//! selected-package semantics): a dependency shared by two workspace
//! members with mutually exclusive feature requirements (for example, two
//! architecture-specific members of an embedded-kernel workspace) is built
//! with the *union* of both members' features when the whole workspace is
//! resolved together. `codekb-ra-worker` always loads the whole workspace
//! (`workspace::load_workspace` never restricts `cargo metadata` to a
//! selection, since a batch's OTHER crate instances may need the rest of
//! the graph), so a shared dependency's `hir::Crate` carries one unified
//! `CfgOptions` regardless of `--select` -- fixing this requires directly
//! overriding that crate's cfg after the fact, via
//! `ra_ap_project_model::CargoConfig::cfg_overrides`.
//!
//! [`compute_overrides`] is the ground-truth comparison this is built on:
//! it runs `cargo tree -p <selections...>` (the same narrower resolution
//! `cargo build -p` performs) to learn each selected-closure package's
//! CORRECT feature set, then `cargo metadata` (whole-workspace, exactly what
//! `workspace::load_workspace` itself resolves through) to learn each
//! package's UNIFIED feature set. Any feature present in the unified set but
//! absent from the tree set is "excess": a `cfg_overrides.selective` entry
//! disabling that `feature="..."` atom for that package name defeats the
//! unification `workspace::load_workspace` would otherwise bake into that
//! crate's `CfgOptions`.
//!
//! Mirrors `codekb_build_rust::context::selection_closure`'s identical
//! `cargo tree` invocation and parsing on the discovery side of this same
//! feature; the two crates sit in different layers with no shared
//! dependency between them, so the small amount of overlap is duplicated
//! rather than factored out (see that function's doc comment for the same
//! rationale stated from its side).
//!
//! # Known limitation: the override does not survive crate-graph construction
//!
//! Verified empirically (`tests/selection_overrides.rs`'s
//! `select_a_isolates_l_to_arch_a_only`, which currently fails and is left
//! failing on purpose as a documented regression target rather than
//! adjusted or ignored) against the pinned `ra_ap_project_model` 0.0.345:
//! for an ordinary `ProjectWorkspaceKind::Cargo` workspace,
//! `workspace.rs::cargo_to_crate_graph`'s per-package loop calls
//! `cfg_overrides.apply(&mut cfg_options, &cargo[pkg].name)` **before**
//! `add_target_crate_root` unconditionally re-inserts `pkg.active_features`
//! (cargo's own, still-unified, `cargo_metadata`-resolved feature list) into
//! that same `cfg_options` a few hundred lines later. A `selective` diff
//! disabling `feature="X"` is therefore removed from a set that does not
//! contain that atom yet, and then the atom is unconditionally re-added
//! afterward -- the override is a structural no-op for this code path, not
//! a configuration mistake on this crate's side. (`CargoConfig::
//! metadata_extra_args` is not a workaround either: `cargo metadata` has no
//! `-p`/package-selection flag at all -- confirmed by direct invocation,
//! `error: unexpected argument '-p' found` -- so the underlying feature
//! resolution this worker's `ProjectWorkspace::load` performs cannot itself
//! be scoped to a selection the way `cargo tree -p` can.)
//!
//! The guardrail this module's `expected_absent` return value feeds
//! (`main.rs`'s `survived_excess_features`/`selection_guardrail_diagnostic`)
//! still does its job even though the underlying fix does not: it turns
//! this limitation into a visible `Warning` diagnostic on the affected
//! session rather than a silently-wrong fact set, consistent with
//! `docs/semantic-model.md`'s "unknowns stay visible" contract. Making the
//! override actually take effect needs either a newer `ra_ap_project_model`
//! release with a real per-crate feature-override hook, or restructuring
//! this worker to load a generated sub-workspace mirroring the selection
//! closure instead of overriding cfg after the fact -- both larger changes
//! than this module, left as follow-up work.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

use anyhow::{Context as _, Result, bail};
use cargo_metadata::{CargoOpt, MetadataCommand};
use ra_ap_cfg::{CfgAtom, CfgDiff};
use ra_ap_intern::Symbol;
use ra_ap_project_model::CfgOverrides;
use rustc_hash::FxHashMap;

/// The result of [`compute_overrides`]: the `CfgOverrides` to plug into
/// `CargoConfig::cfg_overrides`, and, per package, the excess feature names
/// that override is expected to have disabled -- consulted by `main.rs`
/// after the workspace loads to verify no excess atom survived (mirroring
/// the existing degraded-cfg guardrail's shape).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SelectionOverrides {
    /// The `cfg_overrides` to install on the `CargoConfig` used to load the
    /// workspace. Empty (default) when `selections` was empty.
    pub cfg_overrides: CfgOverrides,
    /// Per package name, the `feature="..."` atoms
    /// [`SelectionOverrides::cfg_overrides`] disables for it -- i.e. the
    /// features that were part of the whole-workspace unified resolution
    /// but not part of the selected-package closure's resolution. Only
    /// packages with at least one excess feature appear here.
    pub expected_absent: BTreeMap<String, BTreeSet<String>>,
}

/// Computes [`SelectionOverrides`] for a `--select`ed package closure.
///
/// Returns a default (empty) [`SelectionOverrides`] without running any
/// subprocess when `selections` is empty: package selection is opt-in, so a
/// worker invocation that never uses `--select` pays no extra cost and
/// leaves cfg resolution exactly as it always was.
///
/// `features`/`no_default_features`/`target_triple` are the same values
/// `workspace::load_workspace` itself resolves the crate graph with; both
/// the `cargo tree` and `cargo metadata` calls this function makes are
/// given the identical flags, so the only thing that can differ between
/// their results is the package-selection restriction itself.
///
/// # Errors
///
/// Returns an error if `cargo tree` or `cargo metadata` cannot be run or
/// exits with a failure.
pub fn compute_overrides(
    workspace_root: &Path,
    selections: &[String],
    features: &[String],
    no_default_features: bool,
    target_triple: Option<&str>,
) -> Result<SelectionOverrides> {
    if selections.is_empty() {
        return Ok(SelectionOverrides::default());
    }

    let tree_features = run_cargo_tree(
        workspace_root,
        selections,
        features,
        no_default_features,
        target_triple,
    )
    .context("failed to compute the selected-package closure via `cargo tree`")?;
    let unified_features =
        run_cargo_metadata(workspace_root, features, no_default_features, target_triple).context(
            "failed to compute the unified whole-workspace feature resolution via `cargo metadata`",
        )?;

    let mut selective: FxHashMap<String, CfgDiff> = FxHashMap::default();
    let mut expected_absent: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (package, tree_set) in &tree_features {
        let unified_set = unified_features.get(package);
        let excess: BTreeSet<String> = unified_set
            .into_iter()
            .flatten()
            .filter(|feature| !tree_set.contains(*feature))
            .cloned()
            .collect();
        if excess.is_empty() {
            continue;
        }
        let disable: Vec<CfgAtom> = excess
            .iter()
            .map(|feature| CfgAtom::KeyValue {
                key: Symbol::intern("feature"),
                value: Symbol::intern(feature),
            })
            .collect();
        selective.insert(package.clone(), CfgDiff::new(Vec::new(), disable));
        expected_absent.insert(package.clone(), excess);
    }

    Ok(SelectionOverrides {
        cfg_overrides: CfgOverrides {
            global: CfgDiff::default(),
            selective,
        },
        expected_absent,
    })
}

/// Runs `cargo tree --manifest-path <workspace_root>/Cargo.toml -p
/// <selections...> [--features ...] [--no-default-features] [--target ...]
/// -e features --prefix none -f '{p}|{f}'` and parses its output into each
/// reported package's feature set: the selected-package closure's CORRECT,
/// de-unified resolution (`plan/codekb.md` Remaining-work #11's verified
/// precondition).
fn run_cargo_tree(
    workspace_root: &Path,
    selections: &[String],
    features: &[String],
    no_default_features: bool,
    target_triple: Option<&str>,
) -> Result<BTreeMap<String, BTreeSet<String>>> {
    let manifest_path = workspace_root.join("Cargo.toml");
    let mut command = Command::new("cargo");
    command
        .arg("tree")
        .arg("--manifest-path")
        .arg(&manifest_path);
    for package in selections {
        command.arg("-p").arg(package);
    }
    if !features.is_empty() {
        command.arg("--features").arg(features.join(","));
    }
    if no_default_features {
        command.arg("--no-default-features");
    }
    if let Some(triple) = target_triple {
        command
            .arg("--target")
            .arg(resolve_target_arg(workspace_root, triple));
        if is_custom_target_spec(triple) {
            command.env("CARGO_UNSTABLE_JSON_TARGET_SPEC", "true");
        }
    }
    command.args(["-e", "features", "--prefix", "none", "-f", "{p}|{f}"]);

    let output = command.output().context("failed to spawn `cargo tree`")?;
    if !output.status.success() {
        bail!(
            "`cargo tree` failed for selection {selections:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(parse_cargo_tree_output(&String::from_utf8_lossy(
        &output.stdout,
    )))
}

/// Parses `cargo tree -e features --prefix none -f '{p}|{f}'`'s output into
/// a per-package feature-set map.
///
/// `-e features` interleaves synthetic `PKG feature "NAME"` edge-annotation
/// lines (no `|`, since the custom `-f` format is not applied to them)
/// between the actual `{p}|{f}` package lines this function reads; only the
/// latter are parsed. `{p}` renders as `name version (path)`; taking the
/// first whitespace-delimited token of the text before `|` yields the bare
/// package name. `{f}` is a comma-separated feature list, empty for a
/// package with no features enabled, optionally followed by a trailing
/// ` (*)` de-duplication marker for a node already printed elsewhere in the
/// tree -- appended after the whole `{p}|{f}` format string, not inside
/// `{f}` itself, so it is stripped before the comma split.
fn parse_cargo_tree_output(output: &str) -> BTreeMap<String, BTreeSet<String>> {
    const DEDUP_MARKER: &str = " (*)";

    let mut result: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for line in output.lines() {
        let Some((package_field, features_field)) = line.split_once('|') else {
            continue;
        };
        let Some(name) = package_field.split_whitespace().next() else {
            continue;
        };
        let features_field = features_field
            .strip_suffix(DEDUP_MARKER)
            .unwrap_or(features_field);
        let entry = result.entry(name.to_owned()).or_default();
        for feature in features_field.split(',') {
            let feature = feature.trim();
            if !feature.is_empty() {
                entry.insert(feature.to_owned());
            }
        }
    }
    result
}

/// Runs `cargo metadata` (whole workspace, no `-p` restriction) with the
/// same `--features`/`--no-default-features`/`--target` flags
/// `workspace::load_workspace` itself resolves the crate graph with, and
/// reads each resolved package's UNIFIED feature set off `resolve.nodes`.
fn run_cargo_metadata(
    workspace_root: &Path,
    features: &[String],
    no_default_features: bool,
    target_triple: Option<&str>,
) -> Result<BTreeMap<String, BTreeSet<String>>> {
    let manifest_path = workspace_root.join("Cargo.toml");
    let mut command = MetadataCommand::new();
    command.manifest_path(&manifest_path);
    if !features.is_empty() {
        command.features(CargoOpt::SomeFeatures(features.to_vec()));
    }
    if no_default_features {
        command.features(CargoOpt::NoDefaultFeatures);
    }
    if let Some(triple) = target_triple {
        let resolved = resolve_target_arg(workspace_root, triple);
        command.other_options(vec!["--filter-platform".to_owned(), resolved]);
        if is_custom_target_spec(triple) {
            command.env("CARGO_UNSTABLE_JSON_TARGET_SPEC", "true");
        }
    }

    let metadata = command.exec().context("failed to run `cargo metadata`")?;
    let resolve = metadata
        .resolve
        .as_ref()
        .context("`cargo metadata` returned no resolve graph")?;

    let mut names: BTreeMap<cargo_metadata::PackageId, String> = BTreeMap::new();
    for package in &metadata.packages {
        names.insert(package.id.clone(), package.name.to_string());
    }

    let mut result: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for node in &resolve.nodes {
        let Some(name) = names.get(&node.id) else {
            continue;
        };
        let features: BTreeSet<String> = node.features.iter().map(ToString::to_string).collect();
        result.insert(name.clone(), features);
    }
    Ok(result)
}

/// Whether `target` names a custom target-spec JSON file (as opposed to a
/// builtin triple like `aarch64-unknown-none`), by the same convention
/// Cargo itself uses for `--target`/`build.target`: it ends in `.json`.
///
/// Duplicated from `workspace::is_custom_target_spec`: kept file-private and
/// separate rather than threaded across modules for one string comparison.
fn is_custom_target_spec(target: &str) -> bool {
    Path::new(target)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("json"))
}

/// Resolves `target` for this module's `--target`/`--filter-platform`
/// arguments: a plain triple is forwarded unchanged; a custom target-spec
/// path is joined against `workspace_root` (absolute inputs are returned
/// unchanged by [`Path::join`]), so a relative path is always resolved
/// against the workspace rather than this process's current directory,
/// exactly as `workspace::resolve_target_triple` resolves the same value
/// for the rust-analyzer load itself.
fn resolve_target_arg(workspace_root: &Path, target: &str) -> String {
    if is_custom_target_spec(target) {
        workspace_root.join(target).to_string_lossy().into_owned()
    } else {
        target.to_owned()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
mod tests {
    use super::parse_cargo_tree_output;

    #[test]
    fn parse_cargo_tree_output_reads_only_package_lines() {
        let output = "\
awkernel v0.1.0 (path)|x86
awkernel_lib feature \"x86\"
awkernel_lib v0.1.0 (path)|heap-wf-alloc,x86
awkernel_lib feature \"x86\" (*)
";
        let parsed = parse_cargo_tree_output(output);
        assert_eq!(parsed.len(), 2, "parsed: {parsed:#?}");
        assert_eq!(
            parsed.get("awkernel").map(std::collections::BTreeSet::len),
            Some(1),
            "parsed: {parsed:#?}"
        );
        let lib = parsed.get("awkernel_lib").expect("awkernel_lib entry");
        assert!(lib.contains("heap-wf-alloc"));
        assert!(lib.contains("x86"));
    }

    #[test]
    fn parse_cargo_tree_output_handles_empty_feature_list() {
        let output = "awkernel_aarch64 v0.1.0 (path)|\n";
        let parsed = parse_cargo_tree_output(output);
        assert_eq!(
            parsed
                .get("awkernel_aarch64")
                .map(std::collections::BTreeSet::len),
            Some(0)
        );
    }

    #[test]
    fn parse_cargo_tree_output_dedup_marker_does_not_pollute_the_last_feature() {
        // The ` (*)` de-duplication marker is appended after the whole
        // `{p}|{f}` formatted line, not inside `{f}` itself -- so, without
        // stripping it first, the last feature in the list would otherwise
        // come out as `"utf8 (*)"` instead of `"utf8"`.
        let output = "hybrid-array v0.4.14 (path)|default,utf8 (*)\n";
        let parsed = parse_cargo_tree_output(output);
        let features = parsed.get("hybrid-array").expect("hybrid-array entry");
        assert_eq!(
            features,
            &["default".to_owned(), "utf8".to_owned()]
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>()
        );
    }
}
