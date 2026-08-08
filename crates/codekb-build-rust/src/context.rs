//! Cargo workspace and crate-context discovery
//! (`docs/semantic-model.md` sections 2.2 and 2.3).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use cargo_metadata::{Metadata, MetadataCommand, PackageId, TargetKind as CargoTargetKind};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::RustDiscoveryError;
use crate::toolchain::ToolchainInfo;

/// A byte that separates hashed identity fields from one another, so that
/// `("ab", "c")` and `("a", "bc")` never produce the same digest.
///
/// ASCII unit separator (0x1F); it cannot appear in a Cargo package id,
/// feature name, or target name.
const FIELD_SEPARATOR: u8 = 0x1f;

/// The subset of Cargo target kinds codekb discovers as build contexts by
/// default (`docs/semantic-model.md` section 2.3): a crate's library target
/// — including procedural macros — and, for the workspace's root package
/// only, its binary targets. `test`, `bench`, `example`, and
/// `custom-build` targets are never discovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    /// A `lib` (or `rlib`/`dylib`/`cdylib`/`staticlib`) target.
    Lib,
    /// A `bin` target of the workspace's root package.
    Bin,
    /// A `proc-macro` target.
    ProcMacro,
}

impl TargetKind {
    /// The string this kind contributes to [`RustBuildContext::identity_hash`].
    fn as_identity_str(self) -> &'static str {
        match self {
            Self::Lib => "lib",
            Self::Bin => "bin",
            Self::ProcMacro => "proc_macro",
        }
    }

    /// Maps `cargo metadata`'s target kinds to the kinds codekb discovers,
    /// or `None` for a target kind that is out of scope (e.g. `test`).
    ///
    /// A target's `kind` list can name multiple crate types (e.g.
    /// `["lib", "cdylib"]`); `proc-macro` takes priority since a
    /// proc-macro crate's only target reports exactly `["proc-macro"]`.
    fn from_cargo_kinds(kinds: &[CargoTargetKind]) -> Option<Self> {
        if kinds.contains(&CargoTargetKind::ProcMacro) {
            Some(Self::ProcMacro)
        } else if kinds.contains(&CargoTargetKind::Lib) {
            Some(Self::Lib)
        } else if kinds.contains(&CargoTargetKind::Bin) {
            Some(Self::Bin)
        } else {
            None
        }
    }
}

/// One `[[rust.contexts]]` entry: an explicit opt-in Rust build-context
/// configuration (`docs/semantic-model.md` section 2.3's "explicit opt-in"
/// mechanism).
///
/// Defined independently of `codekb_core::RustContextSpec` (rather than
/// depending on `codekb-core` for it) because `codekb-build-rust` is a
/// lower-layer crate: `codekb-core` sits above build discovery in the
/// dependency order, so this crate cannot depend on it. `codekb-cli` maps
/// one to the other field-by-field at the boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustContextSpec {
    /// This context's name (see [`RustBuildContext::context_spec_name`]).
    pub name: String,
    /// Cargo features to activate for this context.
    pub features: Vec<String>,
    /// Whether to pass `--no-default-features` for this context.
    pub no_default_features: bool,
    /// Cargo target triple to build this context for. `None` means the host
    /// triple.
    pub target: Option<String>,
}

/// One Rust build context: one crate instance compiled with one
/// configuration (`docs/semantic-model.md` section 2.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RustBuildContext {
    /// `cargo metadata`'s package id representation for the owning package.
    pub package_id: String,
    /// The owning package's name.
    pub package_name: String,
    /// The owning package's version.
    pub package_version: String,
    /// The target's name.
    pub target_name: String,
    /// The target's kind.
    pub target_kind: TargetKind,
    /// The target's main source file (`cargo metadata`'s `src_path`).
    pub crate_root: PathBuf,
    /// The Rust edition this target is compiled with.
    pub edition: String,
    /// The features enabled for this context, sorted.
    ///
    /// For the **implicit default context** (`discover_contexts` was called
    /// with no `[[rust.contexts]]` specs), this is this target's
    /// package-local `default` feature expansion (see
    /// [`resolve_default_features`]). For an **explicit, user-provided
    /// spec**, this is that spec's `features` verbatim -- a documented
    /// approximation: real per-spec feature unification across the whole
    /// dependency graph is Cargo's job and out of scope here, mirroring
    /// [`resolve_default_features`]'s own package-local-approximation
    /// documentation.
    pub enabled_features: Vec<String>,
    /// The target triple this context is compiled for. Always a concrete
    /// value (the host triple when neither the spec nor discovery names one
    /// explicitly) -- see [`RustBuildContext::explicit_target`] for whether
    /// a specific triple was actually requested.
    pub target_triple: String,
    /// The toolchain this context is compiled with.
    pub toolchain: ToolchainInfo,
    /// A digest of the dependency graph reachable from the owning package
    /// (see [`RustBuildContext::identity_hash`] for how it participates in
    /// identity).
    pub dependency_fingerprint: String,
    /// Whether build scripts and proc macros are run for this context.
    pub run_build_scripts: bool,
    /// The originating `[[rust.contexts]]` entry's name, or `"default"` for
    /// the implicit context used when no `[[rust.contexts]]` are configured.
    pub context_spec_name: String,
    /// The originating spec's `features`, verbatim (see
    /// [`RustBuildContext::enabled_features`]'s doc comment for how the two
    /// differ for the implicit default spec).
    pub spec_features: Vec<String>,
    /// The originating spec's `no_default_features`.
    pub spec_no_default_features: bool,
    /// The originating spec's `target`, verbatim (`None` for the implicit
    /// default spec, or for an explicit spec that did not set one). Kept
    /// distinct from `target_triple` (which always has a concrete value) so
    /// callers that invoke `codekb-ra-worker` can tell whether the user
    /// actually asked for a specific triple -- see this field's use in
    /// `codekb-cli` for why that distinction matters operationally.
    pub explicit_target: Option<String>,
}

impl RustBuildContext {
    /// Computes this build context's identity hash
    /// (`docs/semantic-model.md` section 2.2): a SHA-256 digest over the
    /// package id, target name and kind, toolchain fields, target triple,
    /// the originating context spec's name, sorted enabled features, the
    /// dependency-graph fingerprint, the `run_build_scripts` flag, the
    /// originating spec's sorted `features`, its `no_default_features`
    /// flag, and its `target`.
    ///
    /// Edition is deliberately excluded: it is not part of the identity
    /// fields the semantic model lists, since two editions of the same
    /// package/target/feature/toolchain combination cannot coexist in one
    /// `Cargo.toml`.
    ///
    /// Each field is hashed followed by a separator byte
    /// ([`FIELD_SEPARATOR`]), so field boundaries cannot be confused with
    /// field contents.
    #[must_use]
    pub fn identity_hash(&self) -> String {
        let mut sorted_features = self.enabled_features.clone();
        sorted_features.sort();
        let mut sorted_spec_features = self.spec_features.clone();
        sorted_spec_features.sort();

        let mut hasher = Sha256::new();
        hash_field(&mut hasher, &self.package_id);
        hash_field(&mut hasher, &self.target_name);
        hash_field(&mut hasher, self.target_kind.as_identity_str());
        hash_field(&mut hasher, &self.toolchain.rustc_version);
        hash_field(&mut hasher, &self.toolchain.host_triple);
        hash_field(
            &mut hasher,
            self.toolchain.commit_hash.as_deref().unwrap_or(""),
        );
        hash_field(
            &mut hasher,
            self.toolchain.release_channel.as_deref().unwrap_or(""),
        );
        hash_field(&mut hasher, &self.target_triple);
        hash_field(&mut hasher, &self.context_spec_name);
        for feature in &sorted_features {
            hash_field(&mut hasher, feature);
        }
        hash_field(&mut hasher, &self.dependency_fingerprint);
        hash_field(&mut hasher, if self.run_build_scripts { "1" } else { "0" });
        for feature in &sorted_spec_features {
            hash_field(&mut hasher, feature);
        }
        hash_field(
            &mut hasher,
            if self.spec_no_default_features {
                "1"
            } else {
                "0"
            },
        );
        hash_field(&mut hasher, self.explicit_target.as_deref().unwrap_or(""));

        to_hex(&hasher.finalize())
    }

    /// Serializes this build context to its JSON storage payload.
    ///
    /// # Errors
    ///
    /// Returns a [`serde_json::Error`] if serialization fails. This is not
    /// expected to happen for this type's fields, but callers should not
    /// assume it is infallible.
    pub fn payload_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }
}

/// Hashes `value` into `hasher`, followed by [`FIELD_SEPARATOR`].
fn hash_field(hasher: &mut Sha256, value: &str) {
    hasher.update(value.as_bytes());
    hasher.update([FIELD_SEPARATOR]);
}

/// Renders `bytes` as lowercase hexadecimal.
fn to_hex(bytes: &[u8]) -> String {
    hex::encode(bytes)
}

/// Expands a package's `default` feature through its own feature table,
/// collecting every feature name the default set turns on.
///
/// This is a **package-local approximation** of Cargo's feature resolution:
/// real feature unification happens across the whole dependency graph, which
/// is Cargo's job and out of scope here (`docs/semantic-model.md` section
/// 2.2 names "enabled features (resolved feature graph)" as an identity
/// field, but codekb approximates it per-package rather than reimplementing
/// Cargo's resolver). Concretely:
///
/// * `dep:name` entries enable an optional dependency directly and do not
///   contribute a local feature name.
/// * `name/feat` and `name?/feat` entries enable a feature on another
///   dependency and do not contribute `name` (or `feat`) as a local feature
///   name.
/// * A plain name that is itself a key in `features` is a feature group: it
///   is collected and its own requirements are expanded recursively.
/// * A plain name that is not a key in `features` is treated as an implicit
///   optional-dependency feature: it is collected as a leaf, with no further
///   expansion.
///
/// Returns the resulting feature names sorted and deduplicated. If `features`
/// has no `default` key, returns an empty list, matching Cargo: a package
/// with no declared default features enables none.
#[must_use]
pub fn resolve_default_features(features: &BTreeMap<String, Vec<String>>) -> Vec<String> {
    let mut resolved: BTreeSet<String> = BTreeSet::new();
    // Absence of a `default` key means "no default features", not a failure.
    let mut stack: Vec<String> = features.get("default").cloned().unwrap_or_default();

    while let Some(name) = stack.pop() {
        if name.starts_with("dep:") || name.contains('/') {
            continue;
        }
        if !resolved.insert(name.clone()) {
            // Already expanded (also breaks cycles between features).
            continue;
        }
        if let Some(requirements) = features.get(&name) {
            stack.extend(requirements.iter().cloned());
        }
    }

    resolved.into_iter().collect()
}

/// The implicit default context's [`RustContextSpec::name`]
/// ([`RustBuildContext::context_spec_name`] when `discover_contexts` is
/// called with no explicit specs).
const IMPLICIT_DEFAULT_CONTEXT_NAME: &str = "default";

/// Discovers Rust build contexts for the Cargo workspace rooted at
/// `workspace_root` (`docs/semantic-model.md` sections 2.2 and 2.3).
///
/// When `specs` is empty, reproduces exactly the implicit default selection:
/// the `lib` target of every workspace member (including `proc-macro`
/// targets), plus the `bin` targets of the workspace's root package, if it
/// has one (if the workspace has no root package, no `bin` targets are
/// discovered for any member), with `enabled_features` from
/// [`resolve_default_features`] and `target_triple` set to
/// `toolchain.host_triple`. This is implemented by running the member/target
/// selection loop once against one synthetic implicit spec (name
/// `"default"`, no features, no target).
///
/// When `specs` is non-empty, it *replaces* the implicit default (per
/// `docs/semantic-model.md` section 2.3's "explicit opt-in" mechanism and
/// `codekb_core::RustSection::contexts`'s replace-not-merge semantics): the
/// same member/target selection loop runs once per spec, each producing its
/// own [`RustBuildContext`] per (spec, package, target), with
/// `enabled_features` set to that spec's `features` verbatim (see
/// [`RustBuildContext::enabled_features`]'s doc comment) and `target_triple`
/// set to that spec's `target`, defaulting to the host triple when unset.
///
/// Runs `cargo metadata` with the full dependency graph (not `--no-deps`),
/// since [`RustBuildContext::dependency_fingerprint`] needs the resolve
/// graph. This may update the workspace's `Cargo.lock` if it does not
/// already satisfy the manifests, exactly as a plain `cargo build` would.
///
/// # Errors
///
/// Returns [`RustDiscoveryError::CargoMetadata`] if `cargo metadata` fails
/// to run or its output cannot be parsed, and
/// [`RustDiscoveryError::MalformedOutput`] if a workspace member `cargo
/// metadata` names is missing from its own package list.
pub fn discover_contexts(
    workspace_root: &Path,
    toolchain: &ToolchainInfo,
    run_build_scripts: bool,
    specs: &[RustContextSpec],
) -> Result<Vec<RustBuildContext>, RustDiscoveryError> {
    let metadata = MetadataCommand::new()
        .current_dir(workspace_root)
        .exec()
        .map_err(|source| RustDiscoveryError::CargoMetadata {
            source: Box::new(source),
        })?;

    let root_package_id = metadata.root_package().map(|package| package.id.clone());

    let implicit_default = RustContextSpec {
        name: IMPLICIT_DEFAULT_CONTEXT_NAME.to_string(),
        features: Vec::new(),
        no_default_features: false,
        target: None,
    };
    let effective_specs: &[RustContextSpec] = if specs.is_empty() {
        std::slice::from_ref(&implicit_default)
    } else {
        specs
    };

    let mut contexts = Vec::new();
    // `effective_specs` holds exactly the one synthetic implicit spec when
    // `specs` is empty (see above), so this is constant across the loop in
    // that case; when `specs` is non-empty, every spec is explicit and
    // user-provided regardless of what it happens to be named.
    let is_implicit_default = specs.is_empty();
    for spec in effective_specs {
        let target_triple = spec
            .target
            .clone()
            .unwrap_or_else(|| toolchain.host_triple.clone());

        for member_id in &metadata.workspace_members {
            let package = metadata
                .packages
                .iter()
                .find(|package| &package.id == member_id)
                .ok_or_else(|| RustDiscoveryError::MalformedOutput {
                    program: "cargo metadata".to_string(),
                    reason: format!(
                        "workspace member {member_id} is missing from the package list"
                    ),
                })?;

            let enabled_features = if is_implicit_default {
                resolve_default_features(&package.features)
            } else {
                spec.features.clone()
            };
            let dependency_fingerprint = dependency_fingerprint(&metadata, &package.id);

            for target in &package.targets {
                let Some(kind) = TargetKind::from_cargo_kinds(&target.kind) else {
                    continue;
                };
                // Bin targets: in a workspace with a root package, only its
                // bins are default contexts (docs/semantic-model.md section
                // 2.3). In a VIRTUAL workspace there is no root package at
                // all, and skipping every bin would leave bin-only members
                // entirely unindexed (found by dogfooding: codekb-cli itself
                // was invisible), so every member's bins are included
                // instead.
                if kind == TargetKind::Bin
                    && root_package_id.is_some()
                    && Some(&package.id) != root_package_id.as_ref()
                {
                    continue;
                }

                contexts.push(RustBuildContext {
                    package_id: package.id.repr.clone(),
                    package_name: package.name.to_string(),
                    package_version: package.version.to_string(),
                    target_name: target.name.clone(),
                    target_kind: kind,
                    crate_root: target.src_path.clone().into_std_path_buf(),
                    edition: target.edition.as_str().to_string(),
                    enabled_features: enabled_features.clone(),
                    target_triple: target_triple.clone(),
                    toolchain: toolchain.clone(),
                    dependency_fingerprint: dependency_fingerprint.clone(),
                    run_build_scripts,
                    context_spec_name: spec.name.clone(),
                    spec_features: spec.features.clone(),
                    spec_no_default_features: spec.no_default_features,
                    explicit_target: spec.target.clone(),
                });
            }
        }
    }

    Ok(contexts)
}

/// Computes the dependency-graph fingerprint for `package_id`
/// (`docs/semantic-model.md` section 2.2): a SHA-256 digest over the sorted,
/// deduplicated `"name version source"` lines of every package reachable
/// from `package_id` in the resolve graph (including `package_id` itself).
///
/// If `metadata.resolve` is absent, there is no resolve graph to restrict the
/// set to what is actually reachable, so this falls back to hashing every
/// package `cargo metadata` reported.
fn dependency_fingerprint(metadata: &Metadata, package_id: &PackageId) -> String {
    let reachable = reachable_package_ids(metadata, package_id);

    let mut lines: BTreeSet<String> = BTreeSet::new();
    for package in &metadata.packages {
        if !reachable.contains(&package.id) {
            continue;
        }
        // Packages with no registry/git source (path dependencies, including
        // workspace members) report `source: None`; an empty string is the
        // intended, documented rendering for that case, not an error.
        let source = package
            .source
            .as_ref()
            .map_or("", |source| source.repr.as_str());
        lines.insert(format!("{} {} {source}", package.name, package.version));
    }

    let mut hasher = Sha256::new();
    for line in &lines {
        hash_field(&mut hasher, line);
    }
    to_hex(&hasher.finalize())
}

/// Collects the package ids reachable from `package_id` in
/// `metadata.resolve`'s dependency graph, including `package_id` itself.
///
/// Falls back to every package `cargo metadata` reported when there is no
/// resolve graph to walk.
fn reachable_package_ids(metadata: &Metadata, package_id: &PackageId) -> BTreeSet<PackageId> {
    let Some(resolve) = &metadata.resolve else {
        return metadata
            .packages
            .iter()
            .map(|package| package.id.clone())
            .collect();
    };

    let mut visited: BTreeSet<PackageId> = BTreeSet::new();
    let mut stack: Vec<PackageId> = vec![package_id.clone()];
    while let Some(id) = stack.pop() {
        if !visited.insert(id.clone()) {
            continue;
        }
        if let Some(node) = resolve.nodes.iter().find(|node| node.id == id) {
            stack.extend(node.dependencies.iter().cloned());
        }
    }
    visited
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "test code"
)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use super::{
        RustBuildContext, RustContextSpec, TargetKind, discover_contexts, resolve_default_features,
    };
    use crate::toolchain::ToolchainInfo;

    fn features(pairs: &[(&str, &[&str])]) -> BTreeMap<String, Vec<String>> {
        pairs
            .iter()
            .map(|(name, reqs)| {
                (
                    (*name).to_string(),
                    reqs.iter().map(|req| (*req).to_string()).collect(),
                )
            })
            .collect()
    }

    #[test]
    fn resolve_default_features_flat_list() {
        let table = features(&[("default", &["a", "b"])]);
        assert_eq!(resolve_default_features(&table), vec!["a", "b"]);
    }

    #[test]
    fn resolve_default_features_nested_chain() {
        // default -> a -> b -> c, where c is an implicit optional-dependency
        // feature (not itself a key in the table).
        let table = features(&[("default", &["a"]), ("a", &["b"]), ("b", &["c"])]);
        assert_eq!(resolve_default_features(&table), vec!["a", "b", "c"]);
    }

    #[test]
    fn resolve_default_features_skips_dep_colon_entries() {
        let table = features(&[("default", &["dep:foo", "a"])]);
        assert_eq!(resolve_default_features(&table), vec!["a"]);
    }

    #[test]
    fn resolve_default_features_skips_slash_forms() {
        let table = features(&[("default", &["foo/bar", "foo?/bar", "a"])]);
        assert_eq!(resolve_default_features(&table), vec!["a"]);
    }

    #[test]
    fn resolve_default_features_missing_default_is_empty() {
        let table = features(&[("other", &["a"])]);
        assert!(resolve_default_features(&table).is_empty());
    }

    #[test]
    fn resolve_default_features_breaks_cycles() {
        let table = features(&[("default", &["a"]), ("a", &["b"]), ("b", &["a"])]);
        assert_eq!(resolve_default_features(&table), vec!["a", "b"]);
    }

    fn sample_context() -> RustBuildContext {
        RustBuildContext {
            package_id: "path+file:///workspace/demo#demo@0.1.0".to_string(),
            package_name: "demo".to_string(),
            package_version: "0.1.0".to_string(),
            target_name: "demo".to_string(),
            target_kind: TargetKind::Lib,
            crate_root: PathBuf::from("/workspace/demo/src/lib.rs"),
            edition: "2021".to_string(),
            enabled_features: vec!["b".to_string(), "a".to_string()],
            target_triple: "x86_64-unknown-linux-gnu".to_string(),
            toolchain: ToolchainInfo {
                rustc_version: "1.75.0".to_string(),
                host_triple: "x86_64-unknown-linux-gnu".to_string(),
                commit_hash: Some("deadbeefcafefeed".to_string()),
                release_channel: Some("1.75.0".to_string()),
            },
            dependency_fingerprint:
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcd".to_string(),
            run_build_scripts: false,
            context_spec_name: "default".to_string(),
            spec_features: vec![],
            spec_no_default_features: false,
            explicit_target: None,
        }
    }

    #[test]
    fn identity_hash_matches_golden_value() {
        let context = sample_context();
        assert_eq!(
            context.identity_hash(),
            "1a7a56f717c1be0e438bb9eb9070ddf63a2e3b7f52bf02b8d773cc0b297cf9fb"
        );
    }

    #[test]
    fn identity_hash_changes_when_features_change() {
        let base = sample_context();
        let mut changed = sample_context();
        changed.enabled_features.push("c".to_string());
        assert_ne!(base.identity_hash(), changed.identity_hash());
    }

    #[test]
    fn identity_hash_changes_when_run_build_scripts_flips() {
        let base = sample_context();
        let mut changed = sample_context();
        changed.run_build_scripts = true;
        assert_ne!(base.identity_hash(), changed.identity_hash());
    }

    #[test]
    fn payload_json_round_trips() {
        let context = sample_context();
        let json = context.payload_json().unwrap();
        let back: RustBuildContext = serde_json::from_str(&json).unwrap();
        assert_eq!(back, context);
    }

    fn fixture_path(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/rust")
            .join(name)
    }

    fn manual_toolchain() -> ToolchainInfo {
        ToolchainInfo {
            rustc_version: "1.75.0".to_string(),
            host_triple: "x86_64-unknown-linux-gnu".to_string(),
            commit_hash: None,
            release_channel: None,
        }
    }

    #[test]
    fn discover_contexts_procedural_macros_fixture() {
        let workspace_root = fixture_path("procedural_macros");
        let toolchain = manual_toolchain();
        let contexts = discover_contexts(&workspace_root, &toolchain, false, &[]).unwrap();

        assert_eq!(contexts.len(), 2, "contexts: {contexts:#?}");

        let root = contexts
            .iter()
            .find(|context| context.package_name == "fixture_procedural_macros")
            .expect("fixture_procedural_macros context");
        assert_eq!(root.target_kind, TargetKind::Lib);

        let derive = contexts
            .iter()
            .find(|context| context.package_name == "fixture_derive")
            .expect("fixture_derive context");
        assert_eq!(derive.target_kind, TargetKind::ProcMacro);
    }

    #[test]
    fn discover_contexts_virtual_workspace_includes_member_bins() {
        // A virtual workspace has no root package; bin-only members must
        // still be discovered (dogfooding finding: codekb-cli was invisible
        // when indexing the codekb workspace itself).
        let root = std::env::temp_dir().join(format!(
            "codekb-build-rust-virtual-ws-{}",
            std::process::id()
        ));
        if std::fs::remove_dir_all(&root).is_err() {
            // first run: nothing to clean up
        }
        std::fs::create_dir_all(root.join("tool/src")).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nresolver = \"2\"\nmembers = [\"tool\"]\n",
        )
        .unwrap();
        std::fs::write(
            root.join("tool/Cargo.toml"),
            "[package]\nname = \"tool\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(root.join("tool/src/main.rs"), "fn main() {}\n").unwrap();

        let contexts = discover_contexts(&root, &manual_toolchain(), false, &[]).unwrap();
        assert_eq!(contexts.len(), 1, "contexts: {contexts:#?}");
        let first = contexts.first().unwrap();
        assert_eq!(first.package_name, "tool");
        assert_eq!(first.target_kind, TargetKind::Bin);
    }

    #[test]
    fn discover_contexts_trait_objects_fixture() {
        let workspace_root = fixture_path("trait_objects");
        let toolchain = manual_toolchain();
        let contexts = discover_contexts(&workspace_root, &toolchain, false, &[]).unwrap();

        assert_eq!(contexts.len(), 2, "contexts: {contexts:#?}");
        assert!(
            contexts
                .iter()
                .any(|context| context.target_kind == TargetKind::Lib)
        );
        assert!(
            contexts
                .iter()
                .any(|context| context.target_kind == TargetKind::Bin)
        );
        for context in &contexts {
            assert_eq!(context.package_name, "fixture_trait_objects");
        }
    }

    #[test]
    fn discover_contexts_with_explicit_specs_produces_one_set_per_spec() {
        // `procedural_macros` has one selected target per member (both
        // `Lib`/`ProcMacro`, no `Bin`), so two specs must produce exactly
        // twice as many contexts, each spec's contexts identifiable by
        // `context_spec_name` and distinct in identity from the other
        // spec's, even for the same underlying (package, target).
        let workspace_root = fixture_path("procedural_macros");
        let toolchain = manual_toolchain();
        let specs = vec![
            RustContextSpec {
                name: "spec-a".to_string(),
                features: vec![],
                no_default_features: false,
                target: None,
            },
            RustContextSpec {
                name: "spec-b".to_string(),
                features: vec!["some-feature".to_string()],
                no_default_features: false,
                target: None,
            },
        ];

        let with_no_specs = discover_contexts(&workspace_root, &toolchain, false, &[]).unwrap();
        let with_specs = discover_contexts(&workspace_root, &toolchain, false, &specs).unwrap();

        assert_eq!(
            with_specs.len(),
            with_no_specs.len().checked_mul(2).unwrap(),
            "contexts: {with_specs:#?}"
        );

        let spec_a: Vec<_> = with_specs
            .iter()
            .filter(|context| context.context_spec_name == "spec-a")
            .collect();
        let spec_b: Vec<_> = with_specs
            .iter()
            .filter(|context| context.context_spec_name == "spec-b")
            .collect();
        assert_eq!(spec_a.len(), with_no_specs.len());
        assert_eq!(spec_b.len(), with_no_specs.len());

        for a in &spec_a {
            let b = spec_b
                .iter()
                .find(|context| {
                    context.package_name == a.package_name && context.target_kind == a.target_kind
                })
                .expect("matching spec-b context for the same package/target");
            assert_ne!(
                a.identity_hash(),
                b.identity_hash(),
                "same target under two different specs must hash differently: {a:#?} vs {b:#?}"
            );
        }
    }
}
