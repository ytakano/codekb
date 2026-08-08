//! Loading a Cargo project into rust-analyzer's HIR and locating the one
//! crate instance a `codekb-ra-worker` invocation was asked to extract
//! (plan/codekb.md Phase 4: "Load the Cargo project model. Construct crate
//! instances with their active cfg values.").
//!
//! This module deliberately does not call
//! `ra_ap_load_cargo::load_workspace_at`: that convenience function
//! discovers the manifest, loads the `ProjectWorkspace`, and loads it into
//! a database all in one call, but it consumes the `ProjectWorkspace`
//! internally and never hands it back. This worker needs the
//! `ProjectWorkspace`'s `CargoWorkspace` (package/target metadata, in
//! particular each target's main-source-file path) to identify *which* of
//! the resulting `hir::Crate`s corresponds to `--package`/`--target`, so it
//! inlines `load_workspace_at`'s three steps -- discover the manifest, load
//! the workspace, load it into a database -- keeping its own reference to
//! the workspace between the first two.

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

/// A loaded rust-analyzer database together with the specific crate
/// instance a worker invocation targets.
pub struct LoadedCrate {
    pub db: RootDatabase,
    pub vfs: Vfs,
    pub krate: hir::Crate,
    /// The absolute, canonicalized workspace root -- used to compute
    /// repository-relative paths for the files table.
    pub workspace_root: AbsPathBuf,
}

/// Loads `workspace_root` as a Cargo project and locates the `hir::Crate`
/// for `package`'s `target`.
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
/// (see `codekb-cli`'s `extract_rust_shard`, which forwards
/// `RustBuildContext::explicit_target`, never the always-concrete
/// `target_triple` field, for exactly this reason).
///
/// # Errors
///
/// Returns an error if `workspace_root` is not a valid absolute UTF-8
/// path, if no Cargo project can be discovered there, if the workspace or
/// its build scripts fail to load, if `package`/`target` does not name an
/// existing Cargo target, or if no local crate instance's root file
/// matches that target's main source file.
pub fn load(
    workspace_root: &Path,
    package: &str,
    target: &TargetSelector,
    run_build_scripts: bool,
    features: &[String],
    no_default_features: bool,
    target_triple: Option<&str>,
) -> Result<LoadedCrate> {
    let workspace_root = absolutize(workspace_root)?;

    let cargo_config = CargoConfig {
        sysroot: Some(RustLibSource::Discover),
        features: CargoFeatures::Selected {
            features: features.to_vec(),
            no_default_features,
        },
        target: target_triple.map(str::to_owned),
        ..CargoConfig::default()
    };

    let manifest = ProjectManifest::discover_single(&workspace_root)
        .with_context(|| format!("failed to discover a Cargo project at {workspace_root}"))?;
    let mut project_workspace = ProjectWorkspace::load(manifest, &cargo_config, &|_| {})
        .context("failed to load the Cargo workspace")?;

    let target_root = find_target_root(&project_workspace, package, target)?;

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

    let krate = find_crate(&db, &vfs, &target_root).ok_or_else(|| {
        anyhow!(
            "no local crate instance found whose root file is {target_root} \
             (package `{package}`, target {target:?})"
        )
    })?;

    Ok(LoadedCrate {
        db,
        vfs,
        krate,
        workspace_root,
    })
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

/// Finds the main source file of `package`'s `target` in `workspace`'s
/// Cargo metadata.
fn find_target_root(
    workspace: &ProjectWorkspace,
    package: &str,
    target: &TargetSelector,
) -> Result<AbsPathBuf> {
    let ProjectWorkspaceKind::Cargo { cargo, .. } = &workspace.kind else {
        bail!(
            "only Cargo-based projects are supported (rust-project.json and \
             detached-file workspaces are not)"
        );
    };
    let cargo: &CargoWorkspace = cargo;

    for pkg in cargo.packages() {
        let pkg_data = &cargo[pkg];
        if pkg_data.name != package {
            continue;
        }
        for &pkg_target in &pkg_data.targets {
            let target_data = &cargo[pkg_target];
            if target_matches(target, target_data.kind, &target_data.name) {
                return Ok(target_data.root.clone());
            }
        }
    }
    bail!("package `{package}` has no target matching {target:?}")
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
/// Restricting the search to [`hir::CrateOrigin::is_local`] crates before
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
