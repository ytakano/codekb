//! Loading a Cargo project into rust-analyzer's HIR and locating the crate
//! instance(s) a `codekb-ra-worker` invocation was asked to extract
//! (plan/codekb.md Phase 4: "Load the Cargo project model. Construct crate
//! instances with their active cfg values."; Remaining-work #12: batch
//! extraction, one workspace load shared by any number of crate-instance
//! lookups).
//!
//! This module deliberately does not call
//! `ra_ap_load_cargo::load_workspace_at`: that convenience function
//! discovers the manifest, loads the `ProjectWorkspace`, and loads it into
//! a database all in one call, but it consumes the `ProjectWorkspace`
//! internally and never hands it back. This worker needs the
//! `ProjectWorkspace`'s `CargoWorkspace` (package/target metadata, in
//! particular each target's main-source-file path) to identify *which* of
//! the resulting `hir::Crate`s corresponds to a requested package/target,
//! so it inlines `load_workspace_at`'s three steps -- discover the
//! manifest, load the workspace, load it into a database -- keeping its
//! own reference to the workspace between the first two, long enough to
//! snapshot every local package/target's main source file
//! ([`snapshot_targets`]) before the workspace is consumed loading the
//! database.
//!
//! [`load_workspace`] loads the database once and returns a
//! [`LoadedWorkspace`] against which [`find_crate_instance`] can be called
//! any number of times, in any order, for any (package, target) pair --
//! the entry point `main.rs`'s `--batch` mode uses. [`load`] (the single-
//! crate-instance entry point used by non-batch invocations) is
//! implemented in terms of both.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context as _, Result, anyhow, bail};
use ra_ap_hir as hir;
use ra_ap_ide_db::RootDatabase;
use ra_ap_load_cargo::{LoadCargoConfig, ProcMacroServerChoice};
use ra_ap_paths::{AbsPath, AbsPathBuf, Utf8PathBuf};
use ra_ap_project_model::{
    CargoConfig, CargoFeatures, CargoWorkspace, ProjectManifest, ProjectWorkspace,
    ProjectWorkspaceKind, RustLibSource, TargetKind,
};
use ra_ap_vfs::Vfs;

use crate::cli::TargetSelector;
use crate::resolve;

/// A loaded rust-analyzer database together with the specific crate
/// instance a worker invocation targets.
pub struct LoadedCrate {
    pub db: RootDatabase,
    pub vfs: Vfs,
    pub krate: hir::Crate,
    /// The absolute, canonicalized workspace root -- used to compute
    /// repository-relative paths for the files table.
    pub workspace_root: AbsPathBuf,
    /// The `feature="..."` atoms `--select`'s `cfg_overrides` were supposed
    /// to disable for this crate's package (empty when `--select` was not
    /// given, or this package had no excess features) -- `main.rs`'s
    /// post-load guardrail checks these never survived into `active_cfgs`.
    /// See [`resolve::SelectionOverrides::expected_absent`].
    pub excess_features: BTreeSet<String>,
}

/// One local Cargo package/target's main source file, snapshotted from a
/// [`ProjectWorkspace`]'s Cargo metadata (see [`snapshot_targets`]'s doc
/// comment for why this is captured up front rather than re-derived per
/// lookup).
struct CargoTargetEntry {
    package: String,
    kind: TargetKind,
    name: String,
    root: AbsPathBuf,
}

/// A loaded rust-analyzer database for a whole Cargo workspace, without any
/// one crate instance yet selected -- the entry point [`find_crate_instance`]
/// uses to look up any number of crate instances against a single
/// workspace load (plan/codekb.md Remaining-work #12: "one process per
/// (workspace, spec) emitting consecutive protocol sessions from a single
/// rust-analyzer load"). [`load`] (the single-crate-instance entry point
/// used by non-batch invocations) is implemented in terms of this plus one
/// [`find_crate_instance`] call.
pub struct LoadedWorkspace {
    pub db: RootDatabase,
    pub vfs: Vfs,
    /// The absolute, canonicalized workspace root -- used to compute
    /// repository-relative paths for the files table.
    pub workspace_root: AbsPathBuf,
    /// Every local Cargo package/target's main source file, snapshotted
    /// once when the workspace was loaded.
    targets: Vec<CargoTargetEntry>,
    /// Per package name, the `feature="..."` atoms `--select`'s
    /// `cfg_overrides` were supposed to disable for it (empty map when
    /// `--select` was not given). See
    /// [`resolve::SelectionOverrides::expected_absent`].
    expected_absent_features: BTreeMap<String, BTreeSet<String>>,
}

impl LoadedWorkspace {
    /// The `feature="..."` atoms expected to have been disabled for
    /// `package` (empty when `--select` was not given, or `package` had no
    /// excess features) -- see [`LoadedCrate::excess_features`].
    pub fn excess_features_for(&self, package: &str) -> BTreeSet<String> {
        self.expected_absent_features
            .get(package)
            .cloned()
            .unwrap_or_default()
    }
}

/// Loads `workspace_root` as a Cargo project, without yet selecting which
/// crate instance to extract (see [`find_crate_instance`] for that) -- the
/// entry point `main.rs`'s `--batch` mode uses so a whole batch shares one
/// workspace load.
///
/// `run_build_scripts` gates both build-script execution and proc-macro
/// expansion together (plan/codekb.md Phase 4's build-script/proc-macro
/// policy ties the two to the same opt-in): without it, macro-expansion-
/// and build-script-output-dependent facts simply are not produced by this
/// worker run.
///
/// `features`/`no_default_features` select this crate instance's Cargo
/// feature set (`docs/semantic-model.md` section 2.2's "enabled features");
/// an empty `features` with `no_default_features: false` reproduces
/// rust-analyzer's own default feature resolution, unchanged from a worker
/// invocation with neither flag set.
///
/// `target_triple` selects the Cargo target triple this crate instance is
/// loaded for. **`None` is not the same as `Some(host_triple)`, even when
/// the string values are equal**: `ra_ap_project_model`'s
/// `toolchain_info::target_tuple::get` short-circuits to the single
/// requested triple when `target_triple` is `Some`, but queries `rustc -vV`/
/// cargo config for the *full* list of target triples when it is `None` --
/// and that list feeds `cargo metadata --filter-platform <target>`, which
/// changes which platform-conditional dependencies get resolved. Passing
/// `Some(host_triple)` for an ordinary, no-explicit-target extraction would
/// therefore be a real behavior change, not a no-op; callers must forward
/// `None` verbatim unless the caller actually asked for a specific triple
/// (see `codekb-cli`'s per-spec-group `run_worker_batch` calls, which
/// forward `RustBuildContext::explicit_target`, never the always-concrete
/// `target_triple` field, for exactly this reason).
///
/// A `target_triple` ending in `.json` names a custom target-spec file
/// rather than a builtin triple. Such a value is resolved against
/// `workspace_root` before it reaches `CargoConfig` (mirroring Cargo's own
/// handling of a `.json` `build.target` entry read from
/// `.cargo/config.toml`, which `ra_ap_project_model` joins against that
/// config file's directory): a relative path is therefore always read
/// relative to the crate instance's own workspace, regardless of this
/// process's current directory, and this worker also unlocks the cargo/
/// rustc behavior a `.json` target spec needs to probe cfgs and resolve
/// metadata under the pinned toolchain (see the `CARGO_UNSTABLE_JSON_TARGET_SPEC`
/// comment in this function's body for why, and for the failure this
/// fixes).
///
/// `selections` names a Cargo package selection to defeat whole-workspace
/// feature unification for (plan/codekb.md Remaining-work #11): when
/// non-empty, [`resolve::compute_overrides`] computes the `cfg_overrides`
/// that make the selected packages' crates resolve their features as `cargo
/// build -p <selections...>` would, rather than picking up features only a
/// *different*, unselected workspace member needed. Empty leaves cargo's
/// ordinary whole-workspace unification in effect, unchanged from a caller
/// that never uses this mechanism.
///
/// Every crate instance loaded through this function evaluates `cfg(test)`
/// as enabled (`CargoConfig::set_test`, unconditional -- see the inline
/// comment on this function's `set_test: true` for why this is not gated by
/// any parameter): `#[cfg(test)] mod tests { ... }` and its `#[test]`-
/// attributed functions are indexed like any other code, matching
/// rust-analyzer's own IDE view of a crate (docs/semantic-model.md 2.3).
///
/// # Errors
///
/// Returns an error if `workspace_root` is not a valid absolute UTF-8
/// path, if `selections` is non-empty and computing its overrides fails, or
/// if the workspace or its build scripts fail to load.
pub fn load_workspace(
    workspace_root: &Path,
    run_build_scripts: bool,
    features: &[String],
    no_default_features: bool,
    target_triple: Option<&str>,
    selections: &[String],
) -> Result<LoadedWorkspace> {
    let workspace_root = absolutize(workspace_root)?;

    let overrides = resolve::compute_overrides(
        workspace_root.as_ref(),
        selections,
        features,
        no_default_features,
        target_triple,
    )?;

    let mut cargo_config = CargoConfig {
        sysroot: Some(RustLibSource::Discover),
        features: CargoFeatures::Selected {
            features: features.to_vec(),
            no_default_features,
        },
        target: target_triple.map(|triple| resolve_target_triple(&workspace_root, triple)),
        cfg_overrides: overrides.cfg_overrides,
        // rust-analyzer IDE parity (dogfooding item 14, docs/semantic-model.md
        // 2.3): every local crate this worker ever loads evaluates
        // `cfg(test)` as enabled, the same as rust-analyzer's own IDE view of
        // a crate, so `#[cfg(test)] mod tests { ... }` and its `#[test]`-
        // attributed functions are indexed instead of being invisible to
        // `query callers`/`query impact`. `set_test` is `ra_ap_project_model`'s
        // own sanctioned mechanism for this (`cargo_to_crate_graph` inserts
        // the `test` cfg atom for every `is_local` package -- workspace
        // members and path dependencies, never a sysroot or crates.io
        // dependency -- before `cfg_overrides` is applied to that same
        // package), so it composes with `overrides.cfg_overrides.selective`
        // (the `--select` per-package feature disables above) without
        // needing to merge cfg diffs by hand: the two fields are independent
        // inputs to the same per-package `CfgOptions` construction.
        set_test: true,
        ..CargoConfig::default()
    };
    if target_triple.is_some_and(is_custom_target_spec) {
        // A `.json` `--target-triple` names a custom target spec (plan/
        // codekb.md Phase 4 cross-target loading). `ra_ap_project_model`
        // 0.0.345's cfg/metadata probes for such a target
        // (`toolchain_info::rustc_cfg::get`'s `cargo rustc --print cfg
        // --target <path>` and `cargo_workspace::FetchMetadata`'s `cargo
        // metadata --filter-platform <path>`) both hard-fail with `` `.json`
        // target specs require -Zjson-target-spec to be added to the cargo
        // invocation `` on the pinned nightly used here (verified
        // empirically against this worker's actual toolchain: neither call
        // site threads a caller-supplied `-Z` flag through to the `cargo`
        // subprocess it spawns, so this cannot be fixed by
        // `CargoConfig::extra_args`). `rustc_cfg::get` swallows that failure
        // silently (`tracing::warn!` and `return vec![]`), and
        // `FetchMetadata::exec`'s failure surfaces indirectly as a
        // `filter-platform`-less metadata result -- the net effect,
        // observed end to end through this worker, is `active_cfgs`
        // collapsing to just `["rust_analyzer", "true"]` with *no*
        // `target_arch`/`target_os`/feature atoms at all, for every crate,
        // silently (worker exit code 0, `summary.failed` unset).
        //
        // `CARGO_UNSTABLE_JSON_TARGET_SPEC=true` unlocks the same cargo
        // behavior `-Zjson-target-spec` does, verified empirically to fix
        // both the `cargo rustc --print cfg` probe and `cargo metadata
        // --filter-platform` (this crate's own `--features`/`--no-default-
        // features` resolution runs through the same `cargo metadata` call,
        // so this one variable also restores feature-cfg atoms, not just
        // target ones). It is passed as `CargoConfig::extra_env` rather than
        // `extra_args` because the `cargo rustc`/rustc-direct probe path
        // never forwards `extra_args` at all -- only the environment
        // reaches every subprocess `ra_ap_project_model` spawns for this
        // workspace load.
        cargo_config.extra_env.insert(
            "CARGO_UNSTABLE_JSON_TARGET_SPEC".to_owned(),
            Some("true".to_owned()),
        );
    }

    let manifest = ProjectManifest::discover_single(&workspace_root)
        .with_context(|| format!("failed to discover a Cargo project at {workspace_root}"))?;
    let mut project_workspace = ProjectWorkspace::load(manifest, &cargo_config, &|_| {})
        .context("failed to load the Cargo workspace")?;

    let targets = snapshot_targets(&project_workspace)?;

    if run_build_scripts {
        let build_scripts = project_workspace
            .run_build_scripts(&cargo_config, &|_| {})
            .context("failed to run Cargo build scripts")?;
        project_workspace.set_build_scripts(build_scripts);
    }

    let load_config = LoadCargoConfig {
        load_out_dirs_from_check: run_build_scripts,
        with_proc_macro_server: if run_build_scripts {
            ProcMacroServerChoice::Sysroot
        } else {
            ProcMacroServerChoice::None
        },
        prefill_caches: false,
        num_worker_threads: 1,
        proc_macro_processes: 1,
    };

    let (db, vfs, _proc_macro_client) =
        ra_ap_load_cargo::load_workspace(project_workspace, &cargo_config.extra_env, &load_config)
            .context("failed to load the workspace into rust-analyzer")?;

    Ok(LoadedWorkspace {
        db,
        vfs,
        workspace_root,
        targets,
        expected_absent_features: overrides.expected_absent,
    })
}

/// Finds the `hir::Crate` for `package`'s `target` within `loaded`.
///
/// # Errors
///
/// Returns an error if `package`/`target` does not name an existing Cargo
/// target in `loaded`'s workspace, or if no local crate instance's root
/// file matches that target's main source file.
pub fn find_crate_instance(
    loaded: &LoadedWorkspace,
    package: &str,
    target: &TargetSelector,
) -> Result<hir::Crate> {
    let target_root = find_target_root(&loaded.targets, package, target)?;
    find_crate(&loaded.db, &loaded.vfs, &target_root).ok_or_else(|| {
        anyhow!(
            "no local crate instance found whose root file is {target_root} \
             (package `{package}`, target {target:?})"
        )
    })
}

/// Loads `workspace_root` as a Cargo project and locates the `hir::Crate`
/// for `package`'s `target` -- the single-crate-instance entry point used
/// by non-batch worker invocations. Implemented as [`load_workspace`] plus
/// one [`find_crate_instance`] lookup; see both for the full parameter and
/// error documentation.
///
/// # Errors
///
/// Returns an error if `workspace_root` is not a valid absolute UTF-8
/// path, if `selections` is non-empty and computing its overrides fails, if
/// no Cargo project can be discovered there, if the workspace or its build
/// scripts fail to load, if `package`/`target` does not name an existing
/// Cargo target, or if no local crate instance's root file matches that
/// target's main source file.
#[expect(
    clippy::too_many_arguments,
    reason = "threads per-context feature/target-triple/selection configuration through the \
              one call that loads a single crate instance; mirrors codekb-extract-rust::run_worker"
)]
pub fn load(
    workspace_root: &Path,
    package: &str,
    target: &TargetSelector,
    run_build_scripts: bool,
    features: &[String],
    no_default_features: bool,
    target_triple: Option<&str>,
    selections: &[String],
) -> Result<LoadedCrate> {
    let loaded = load_workspace(
        workspace_root,
        run_build_scripts,
        features,
        no_default_features,
        target_triple,
        selections,
    )?;
    let krate = find_crate_instance(&loaded, package, target)?;
    let excess_features = loaded.excess_features_for(package);
    Ok(LoadedCrate {
        db: loaded.db,
        vfs: loaded.vfs,
        krate,
        workspace_root: loaded.workspace_root,
        excess_features,
    })
}

/// Whether `target_triple` names a custom target-spec JSON file (as opposed
/// to a builtin triple like `aarch64-unknown-none`), by the same convention
/// Cargo itself uses for `--target`/`build.target`: it ends in `.json`.
fn is_custom_target_spec(target_triple: &str) -> bool {
    Path::new(target_triple)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("json"))
}

/// Resolves a `--target-triple` value for [`CargoConfig::target`].
///
/// A plain triple (no `.json` suffix) is not a path and is forwarded
/// unchanged. A custom target-spec path is joined against `workspace_root`
/// -- absolute inputs are returned unchanged by [`AbsPathBuf::join`], since
/// joining an absolute path onto another simply replaces it -- so a
/// relative path is always resolved against the crate instance's own
/// workspace rather than this process's current directory (which
/// `codekb-extract-rust::run_worker` never pins to `workspace_root` before
/// spawning this worker).
fn resolve_target_triple(workspace_root: &AbsPathBuf, target_triple: &str) -> String {
    if is_custom_target_spec(target_triple) {
        workspace_root.join(target_triple).to_string()
    } else {
        target_triple.to_owned()
    }
}

/// Resolves `path` to an absolute, UTF-8 [`AbsPathBuf`], joining it against
/// the current directory first when it is relative.
fn absolutize(path: &Path) -> Result<AbsPathBuf> {
    let cwd = std::env::current_dir().context("failed to read the current directory")?;
    let joined = cwd.join(path);
    let utf8 = Utf8PathBuf::from_path_buf(joined)
        .map_err(|p| anyhow!("workspace root is not valid UTF-8: {}", p.display()))?;
    AbsPathBuf::try_from(utf8)
        .map_err(|p| anyhow!("workspace root did not resolve to an absolute path: {p}"))
}

/// Snapshots every local Cargo package/target's main source file from
/// `workspace`'s Cargo metadata.
///
/// This is captured once, up front, rather than re-derived per
/// [`find_crate_instance`] lookup, because [`ra_ap_load_cargo::load_workspace`]
/// consumes the `ProjectWorkspace` by value to build the database --
/// `main.rs`'s `--batch` mode needs to look up any number of (package,
/// target) pairs *after* that point, once per batch entry, so the metadata
/// they need has to survive past the point the `ProjectWorkspace` itself no
/// longer does.
fn snapshot_targets(workspace: &ProjectWorkspace) -> Result<Vec<CargoTargetEntry>> {
    let ProjectWorkspaceKind::Cargo { cargo, .. } = &workspace.kind else {
        bail!(
            "only Cargo-based projects are supported (rust-project.json and \
             detached-file workspaces are not)"
        );
    };
    let cargo: &CargoWorkspace = cargo;

    let mut entries = Vec::new();
    for pkg in cargo.packages() {
        let pkg_data = &cargo[pkg];
        for &pkg_target in &pkg_data.targets {
            let target_data = &cargo[pkg_target];
            entries.push(CargoTargetEntry {
                package: pkg_data.name.clone(),
                kind: target_data.kind,
                name: target_data.name.clone(),
                root: target_data.root.clone(),
            });
        }
    }
    Ok(entries)
}

/// Finds `package`'s `target`'s main source file among `targets` (see
/// [`snapshot_targets`]).
fn find_target_root(
    targets: &[CargoTargetEntry],
    package: &str,
    target: &TargetSelector,
) -> Result<AbsPathBuf> {
    targets
        .iter()
        .find(|entry| entry.package == package && target_matches(target, entry.kind, &entry.name))
        .map(|entry| entry.root.clone())
        .ok_or_else(|| anyhow!("package `{package}` has no target matching {target:?}"))
}

/// Whether Cargo target `(kind, name)` is the one `selector` asks for.
fn target_matches(selector: &TargetSelector, kind: TargetKind, name: &str) -> bool {
    match selector {
        TargetSelector::Lib => matches!(
            kind,
            TargetKind::Lib {
                is_proc_macro: false
            }
        ),
        TargetSelector::ProcMacro => matches!(
            kind,
            TargetKind::Lib {
                is_proc_macro: true
            }
        ),
        TargetSelector::Bin(bin_name) => matches!(kind, TargetKind::Bin) && bin_name == name,
    }
}

/// Finds the local `hir::Crate` whose crate-root file is exactly
/// `target_root`.
///
/// Restricting the search to local (`CrateOrigin::is_local`) crates before
/// comparing paths keeps this cheap (rather than resolving every sysroot
/// and dependency crate's root file) and matches this worker's contract of
/// only ever extracting facts for the target crate instance itself, never
/// its dependencies.
fn find_crate(db: &RootDatabase, vfs: &Vfs, target_root: &AbsPath) -> Option<hir::Crate> {
    hir::Crate::all(db).into_iter().find(|krate| {
        krate.origin(db).is_local()
            && vfs
                .file_path(krate.root_file(db))
                .as_path()
                .is_some_and(|path| path == target_root)
    })
}
