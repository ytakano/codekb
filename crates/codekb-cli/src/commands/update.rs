//! `codekb update`: the orchestration entry point that drives the snapshot
//! lifecycle (`plan/codekb.md` Phase 1).
//!
//! [`run_update`] is the testable core: it takes an already-discovered
//! [`RepoRoot`], an already-loaded [`Config`], and an already-open [`Store`]
//! so tests can drive it without spawning a process or a real Cargo/Clang
//! toolchain invocation (beyond what the test itself chooses to enable).
//! [`run`] is the CLI-facing wrapper that discovers all three from `--dir`.

use std::fs;
use std::path::{Path, PathBuf};

use codekb_build_rust::SystemRunner;
use codekb_core::{Config, RepoRoot};
use codekb_schema::{FileId, Language, SnapshotId, SnapshotState};
use codekb_scip::{FileResolver, ScipImportAbort};
use codekb_store::Store;
use sha2::{Digest, Sha256};

use super::resolve_dir;
use crate::error::CliError;

/// Summary of one `codekb update` run, returned by [`run_update`] and
/// printed by [`run`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateSummary {
    /// The snapshot this update created and (on success) activated.
    pub snapshot: SnapshotId,
    /// Number of C++ build contexts interned.
    pub cxx_contexts: usize,
    /// Number of Rust build contexts interned.
    pub rust_contexts: usize,
    /// Number of files successfully hashed and recorded.
    pub files_recorded: usize,
    /// Number of build-context main files that could not be found on disk.
    ///
    /// A missing main file does not abort the update: it is counted here
    /// instead, so degraded coverage is visible without discarding the rest
    /// of the snapshot (mirroring `plan/codekb.md`'s general policy of
    /// keeping unresolved/incomplete information explicit rather than
    /// silently dropping it).
    pub missing_files: usize,
    /// Number of previously superseded snapshots removed by the
    /// post-activation garbage collection pass.
    pub gc_removed: usize,
    /// True when Rust discovery was enabled by configuration default but
    /// skipped because `rust.workspace_root` contains no `Cargo.toml`.
    ///
    /// `rust.enabled = true` is the configuration default, not an explicit
    /// user statement that the repository contains Rust, so a repository
    /// without a Cargo manifest must not fail the whole update; the skip is
    /// reported here instead.
    pub rust_skipped_no_manifest: bool,
    /// Number of symbols imported from every configured SCIP index
    /// (`config.scip.indexes`).
    pub scip_symbols: usize,
    /// Number of relations imported from every configured SCIP index.
    pub scip_relations: usize,
    /// Number of documents in configured SCIP indexes whose language was
    /// not `cpp`/`c++`/`cxx`/`rust`, and so contributed nothing.
    pub scip_skipped_documents: usize,
}

/// Runs `codekb update --dir <dir>`.
///
/// # Errors
///
/// Returns [`CliError`] if repository discovery, configuration loading,
/// opening the snapshot database, or the update transaction itself
/// ([`run_update`]) fails.
pub fn run(dir: Option<&Path>) -> Result<(), CliError> {
    let target = resolve_dir(dir)?;
    let repo = RepoRoot::discover(&target)?;
    let config = Config::load(&repo.config_path())?;
    let store = Store::open(&repo.db_path())?;

    let summary = run_update(&repo, &config, &store)?;

    println!("Snapshot {} activated", summary.snapshot.0);
    println!("  C++ build contexts interned: {}", summary.cxx_contexts);
    println!("  Rust build contexts interned: {}", summary.rust_contexts);
    println!("  Files recorded: {}", summary.files_recorded);
    println!("  Missing files: {}", summary.missing_files);
    println!("  Garbage-collected snapshots: {}", summary.gc_removed);
    if summary.rust_skipped_no_manifest {
        println!("  Rust discovery skipped: no Cargo.toml under rust.workspace_root");
    }
    if !config.scip.indexes.is_empty() {
        println!("  SCIP symbols imported: {}", summary.scip_symbols);
        println!("  SCIP relations imported: {}", summary.scip_relations);
        println!(
            "  SCIP documents skipped (unsupported language): {}",
            summary.scip_skipped_documents
        );
    }
    Ok(())
}

/// Drives the Phase 1 update transaction against an already-open `store`:
/// creates a new snapshot, discovers and interns build contexts under
/// `repo` per `config`, records file hashes, and — on success — advances
/// the snapshot through `Extracting -> Normalizing -> Validating -> Ready`
/// and activates it.
///
/// # Failure semantics
///
/// If any step after [`Store::create_snapshot`] fails, the new snapshot is
/// best-effort demoted to `Failed` (or, if it had already reached `Ready`
/// when the failure happened — for example, if [`Store::activate_snapshot`]
/// itself failed — to `GarbageCollectable`, since `Ready -> Failed` is not a
/// legal transition) and the *original* error is returned. A failure from
/// that demotion is deliberately swallowed rather than surfaced: the store
/// already guarantees the previously active snapshot is left untouched by
/// anything short of a successful [`Store::activate_snapshot`] call
/// (`plan/codekb.md` Phase 1 acceptance criterion: "a failed update leaves
/// the active snapshot unchanged"), so replacing the real cause of the
/// failed update with a secondary bookkeeping error would only obscure it.
///
/// On success, [`Store::collect_garbage`] runs once, after activation, and
/// its result is reported in [`UpdateSummary::gc_removed`].
///
/// # Errors
///
/// Returns [`CliError::PathEscapesRepo`] if `config.cxx.compile_commands`
/// or `config.rust.workspace_root` resolves outside `repo`, and otherwise
/// propagates any [`CliError`] produced by build discovery or the store.
pub fn run_update(
    repo: &RepoRoot,
    config: &Config,
    store: &Store,
) -> Result<UpdateSummary, CliError> {
    let snapshot =
        store.create_snapshot(codekb_schema::SCHEMA_VERSION, env!("CARGO_PKG_VERSION"))?;

    match extract_into_snapshot(repo, config, store, snapshot) {
        Ok(mut summary) => {
            let removed = store.collect_garbage()?;
            summary.gc_removed = removed.len();
            Ok(summary)
        }
        Err(err) => {
            demote_failed_snapshot(store, snapshot);
            Err(err)
        }
    }
}

/// Best-effort demotion of `snapshot` after a failed update; see
/// [`run_update`]'s "Failure semantics" section for why its own failure is
/// swallowed.
fn demote_failed_snapshot(store: &Store, snapshot: SnapshotId) {
    let target = match store.snapshot_state(snapshot) {
        Ok(
            SnapshotState::Creating
            | SnapshotState::Extracting
            | SnapshotState::Normalizing
            | SnapshotState::Validating,
        ) => SnapshotState::Failed,
        Ok(SnapshotState::Ready) => SnapshotState::GarbageCollectable,
        Ok(SnapshotState::Active | SnapshotState::Failed | SnapshotState::GarbageCollectable)
        | Err(_) => return,
    };
    if store.advance_snapshot(snapshot, target).is_err() {
        // Best-effort: see the doc comment on `run_update`.
    }
}

/// The extraction-through-activation body of [`run_update`], factored out
/// so `run_update` can uniformly demote `snapshot` on any error this
/// function returns.
fn extract_into_snapshot(
    repo: &RepoRoot,
    config: &Config,
    store: &Store,
    snapshot: SnapshotId,
) -> Result<UpdateSummary, CliError> {
    store.advance_snapshot(snapshot, SnapshotState::Extracting)?;

    let mut summary = UpdateSummary {
        snapshot,
        cxx_contexts: 0,
        rust_contexts: 0,
        files_recorded: 0,
        missing_files: 0,
        gc_removed: 0,
        rust_skipped_no_manifest: false,
        scip_symbols: 0,
        scip_relations: 0,
        scip_skipped_documents: 0,
    };

    if let Some(compile_commands) = &config.cxx.compile_commands {
        extract_cxx(repo, compile_commands, store, snapshot, &mut summary)?;
    }
    if config.rust.enabled {
        extract_rust(repo, config, store, snapshot, &mut summary)?;
    }
    extract_scip(repo, config, store, snapshot, &mut summary)?;

    // Normalization and validation have no extractor output to act on yet
    // (plan/codekb.md Phase 1 leaves fact-level extraction to later phases);
    // advancing through both states records that the snapshot passed them.
    store.advance_snapshot(snapshot, SnapshotState::Normalizing)?;
    store.advance_snapshot(snapshot, SnapshotState::Validating)?;
    store.advance_snapshot(snapshot, SnapshotState::Ready)?;
    store.activate_snapshot(snapshot)?;

    Ok(summary)
}

/// Loads `compile_commands` (resolved against `repo`), interns each
/// resulting C++ build context, and records its main file's content hash.
fn extract_cxx(
    repo: &RepoRoot,
    compile_commands: &Path,
    store: &Store,
    snapshot: SnapshotId,
    summary: &mut UpdateSummary,
) -> Result<(), CliError> {
    let resolved = resolve_repo_relative(repo, compile_commands, "cxx.compile_commands")?;
    let contexts = codekb_build_cxx::load_compilation_database(&resolved)?;

    for context in &contexts {
        let identity_hash = context.identity_hash();
        let payload = context.payload_json()?;
        store.intern_build_context(snapshot, Language::Cxx, &identity_hash, &payload)?;
        increment(&mut summary.cxx_contexts)?;
        record_main_file(repo, &context.main_file, store, snapshot, summary)?;
    }
    Ok(())
}

/// Probes the Rust toolchain, discovers this workspace's default build
/// contexts, interns each, and records its crate root's content hash.
fn extract_rust(
    repo: &RepoRoot,
    config: &Config,
    store: &Store,
    snapshot: SnapshotId,
    summary: &mut UpdateSummary,
) -> Result<(), CliError> {
    let workspace_root =
        resolve_repo_relative(repo, &config.rust.workspace_root, "rust.workspace_root")?;
    if !workspace_root.join("Cargo.toml").is_file() {
        summary.rust_skipped_no_manifest = true;
        return Ok(());
    }
    let toolchain = codekb_build_rust::probe_toolchain(&SystemRunner)?;
    let contexts = codekb_build_rust::discover_contexts(
        &workspace_root,
        &toolchain,
        config.rust.run_build_scripts,
    )?;

    for context in &contexts {
        let identity_hash = context.identity_hash();
        let payload = context.payload_json()?;
        store.intern_build_context(snapshot, Language::Rust, &identity_hash, &payload)?;
        increment(&mut summary.rust_contexts)?;
        record_main_file(repo, &context.crate_root, store, snapshot, summary)?;
    }
    Ok(())
}

/// Loads every configured SCIP index (`config.scip.indexes`), interns one
/// build context per (index, language) pair it contains, and ingests the
/// resulting facts (`plan/codekb.md` Phase 2: "Import SCIP symbols,
/// definitions, references, and implementation relations").
///
/// A configured index path is explicit user configuration, so a missing or
/// unreadable index file is a hard error (propagated from
/// [`codekb_scip::load_index`]) rather than a countable, non-fatal
/// condition like [`UpdateSummary::missing_files`].
fn extract_scip(
    repo: &RepoRoot,
    config: &Config,
    store: &Store,
    snapshot: SnapshotId,
    summary: &mut UpdateSummary,
) -> Result<(), CliError> {
    for configured_path in &config.scip.indexes {
        let index_path = resolve_repo_relative(repo, configured_path, "scip.indexes")?;
        let index = codekb_scip::load_index(&index_path)?;
        let tool_identity = index.tool_identity();
        let index_rel = repo_relative_string(repo, &index_path);

        let mut skipped_documents_recorded = false;
        for language in index.languages() {
            let language_tag = scip_language_tag(language);
            let identity_hash = hex::encode(Sha256::digest(
                format!("scip\0{tool_identity}\0{index_rel}\0{language_tag}").as_bytes(),
            ));
            let payload = serde_json::to_string(&serde_json::json!({
                "kind": "scip",
                "index": index_rel,
                "tool": tool_identity,
                "language": language_tag,
            }))
            .map_err(CliError::ScipContextPayload)?;
            let build_context =
                store.intern_build_context(snapshot, language, &identity_hash, &payload)?;

            let mut resolver = SnapshotFileResolver {
                repo,
                store,
                snapshot,
            };
            let import = index.import(language, build_context, &mut resolver)?;

            if !skipped_documents_recorded {
                summary.scip_skipped_documents = summary
                    .scip_skipped_documents
                    .checked_add(import.skipped_documents)
                    .ok_or(CliError::CountOverflow)?;
                skipped_documents_recorded = true;
            }

            let stats = store.ingest_batch(snapshot, &import.batch)?;
            summary.scip_symbols = summary
                .scip_symbols
                .checked_add(stats.symbols)
                .ok_or(CliError::CountOverflow)?;
            summary.scip_relations = summary
                .scip_relations
                .checked_add(stats.relations)
                .ok_or(CliError::CountOverflow)?;
        }
    }
    Ok(())
}

/// The `language` string stored in a SCIP build context's identity hash
/// input and JSON payload.
fn scip_language_tag(language: Language) -> &'static str {
    match language {
        Language::Cxx => "cxx",
        Language::Rust => "rust",
    }
}

/// Resolves a SCIP document's `relative_path` against `repo`'s root,
/// hashing and recording the file when it exists there.
///
/// Mirrors [`record_main_file`]'s missing-file tolerance, but returns the
/// [`FileId`] directly (as [`codekb_scip::FileResolver`] requires) instead
/// of updating an [`UpdateSummary`] counter: [`ScipImport::unresolved_files`]
/// (docs on [`codekb_scip::ScipImport`]) already reports this count back to
/// the caller.
struct SnapshotFileResolver<'a> {
    repo: &'a RepoRoot,
    store: &'a Store,
    snapshot: SnapshotId,
}

impl FileResolver for SnapshotFileResolver<'_> {
    fn resolve(&mut self, relative_path: &str) -> Result<Option<FileId>, ScipImportAbort> {
        let absolute = self.repo.path().join(relative_path);
        if !self.repo.contains(&absolute) {
            // A SCIP document path that lexically escapes the repository
            // root cannot be recorded against this snapshot; treat it the
            // same as "missing on disk" rather than aborting the whole
            // import over one untrustworthy path.
            return Ok(None);
        }
        match fs::read(&absolute) {
            Ok(bytes) => {
                let content_hash = hex::encode(Sha256::digest(&bytes));
                self.store
                    .record_file(self.snapshot, relative_path, &content_hash)
                    .map(Some)
                    .map_err(|source| ScipImportAbort::new(CliError::Store(source)))
            }
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(ScipImportAbort::new(CliError::ReadFile {
                path: absolute,
                source,
            })),
        }
    }
}

/// Hashes `path`'s contents with SHA-256 and records it in `snapshot` under
/// its path relative to `repo` (or its absolute path, if it is not under
/// `repo`).
///
/// A missing file increments [`UpdateSummary::missing_files`] instead of
/// failing the update; any other read failure is a genuine error.
fn record_main_file(
    repo: &RepoRoot,
    path: &Path,
    store: &Store,
    snapshot: SnapshotId,
    summary: &mut UpdateSummary,
) -> Result<(), CliError> {
    match fs::read(path) {
        Ok(bytes) => {
            let content_hash = hex::encode(Sha256::digest(&bytes));
            let path_str = repo_relative_string(repo, path);
            store.record_file(snapshot, &path_str, &content_hash)?;
            increment(&mut summary.files_recorded)
        }
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
            increment(&mut summary.missing_files)
        }
        Err(source) => Err(CliError::ReadFile {
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// Resolves `relative` (a configuration path, expected to be relative to
/// `repo`) against `repo`'s root, rejecting the result if it lexically
/// escapes the root.
fn resolve_repo_relative(
    repo: &RepoRoot,
    relative: &Path,
    field: &'static str,
) -> Result<PathBuf, CliError> {
    let resolved = repo.path().join(relative);
    if repo.contains(&resolved) {
        Ok(resolved)
    } else {
        Err(CliError::PathEscapesRepo {
            field,
            path: resolved,
        })
    }
}

/// Renders `path` relative to `repo`'s root when possible, falling back to
/// `path` itself (as a lossily-decoded string) when it is not under `repo`.
fn repo_relative_string(repo: &RepoRoot, path: &Path) -> String {
    match path.strip_prefix(repo.path()) {
        Ok(relative) => relative.to_string_lossy().into_owned(),
        Err(_) => path.to_string_lossy().into_owned(),
    }
}

/// Increments `*counter` by one, propagating a [`CliError::CountOverflow`]
/// instead of wrapping.
fn increment(counter: &mut usize) -> Result<(), CliError> {
    *counter = counter.checked_add(1).ok_or(CliError::CountOverflow)?;
    Ok(())
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "test code"
)]
mod tests {
    use codekb_core::{
        CONFIG_VERSION, CxxSection, RepositorySection, RustSection, ScipSection, init_repository,
    };
    use codekb_schema::SnapshotState;
    use serde_json::json;

    use super::*;

    fn temp_repo(tag: &str) -> RepoRoot {
        let root = std::env::temp_dir().join(format!(
            "codekb-cli-update-test-{tag}-{}",
            std::process::id()
        ));
        if fs::remove_dir_all(&root).is_err() {
            // first run: nothing to clean up
        }
        fs::create_dir_all(&root).unwrap();
        init_repository(&root, &Config::default_for(tag)).unwrap();
        RepoRoot::discover(&root).unwrap()
    }

    /// Writes a minimal `compile_commands.json` (one entry) plus the dummy
    /// `.cpp` file it references, both under `repo`, and returns a `Config`
    /// pointing at it with Rust disabled.
    fn config_with_cxx_fixture(repo: &RepoRoot) -> Config {
        let source_rel = "src/dummy.cpp";
        let source_abs = repo.path().join(source_rel);
        fs::create_dir_all(source_abs.parent().unwrap()).unwrap();
        fs::write(&source_abs, "int main() { return 0; }\n").unwrap();

        let compile_commands = json!([
            {
                "directory": repo.path().to_string_lossy(),
                "file": source_rel,
                "arguments": ["clang++", "-std=c++17", "-c", source_rel],
            }
        ]);
        let compile_commands_path = repo.path().join("compile_commands.json");
        fs::write(
            &compile_commands_path,
            serde_json::to_string_pretty(&compile_commands).unwrap(),
        )
        .unwrap();

        Config {
            version: CONFIG_VERSION,
            repository: RepositorySection::default(),
            cxx: CxxSection {
                compile_commands: Some(PathBuf::from("compile_commands.json")),
            },
            rust: RustSection {
                enabled: false,
                ..RustSection::default()
            },
            scip: ScipSection::default(),
        }
    }

    /// Writes a minimal single-document, single-symbol SCIP index to
    /// `path`: one Rust document `src/lib.rs` defining `MyStruct`.
    fn write_minimal_scip_index(path: &Path) {
        use scip::types::symbol_information::Kind as ScipKind;
        use scip::types::{Document, Index, Metadata, Occurrence, SymbolInformation, ToolInfo};

        // `scip::types::SymbolRole::Definition`'s bit value; spelled out as
        // a constant so this test does not need `protobuf::Enum` in scope
        // just to call `.value()`.
        const DEFINITION_ROLE: i32 = 1;

        let document = Document {
            language: "rust".to_owned(),
            relative_path: "src/lib.rs".to_owned(),
            symbols: vec![SymbolInformation {
                symbol: "rust-analyzer cargo demo 0.1.0 MyStruct#".to_owned(),
                kind: ScipKind::Struct.into(),
                display_name: "MyStruct".to_owned(),
                ..Default::default()
            }],
            occurrences: vec![Occurrence {
                range: vec![0, 7, 15],
                symbol: "rust-analyzer cargo demo 0.1.0 MyStruct#".to_owned(),
                symbol_roles: DEFINITION_ROLE,
                ..Default::default()
            }],
            ..Default::default()
        };
        let index = Index {
            metadata: Some(Metadata {
                tool_info: Some(ToolInfo {
                    name: "test-indexer".to_owned(),
                    version: "0.1.0".to_owned(),
                    ..Default::default()
                })
                .into(),
                ..Default::default()
            })
            .into(),
            documents: vec![document],
            ..Default::default()
        };
        scip::write_message_to_file(path, index).unwrap();
    }

    #[test]
    fn happy_path_activates_snapshot_with_one_cxx_context() {
        let repo = temp_repo("happy-path");
        let config = config_with_cxx_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        let summary = run_update(&repo, &config, &store).unwrap();

        assert_eq!(summary.cxx_contexts, 1);
        assert_eq!(summary.rust_contexts, 0);
        assert_eq!(summary.files_recorded, 1);
        assert_eq!(summary.missing_files, 0);

        assert_eq!(store.active_snapshot().unwrap(), Some(summary.snapshot));
        let meta = store.snapshot_meta(summary.snapshot).unwrap();
        assert_eq!(meta.state, SnapshotState::Active);

        let contexts = store.build_contexts(summary.snapshot).unwrap();
        assert_eq!(contexts.len(), 1);
        assert_eq!(contexts[0].1, Language::Cxx);
    }

    #[test]
    fn rust_enabled_without_manifest_is_skipped_not_fatal() {
        let repo = temp_repo("rust-skip");
        let mut config = config_with_cxx_fixture(&repo);
        config.rust = RustSection::default();
        assert!(config.rust.enabled);
        let store = Store::open(&repo.db_path()).unwrap();

        let summary = run_update(&repo, &config, &store).unwrap();

        assert!(summary.rust_skipped_no_manifest);
        assert_eq!(summary.rust_contexts, 0);
        assert_eq!(store.active_snapshot().unwrap(), Some(summary.snapshot));
    }

    #[test]
    fn failed_update_leaves_previously_active_snapshot_unchanged() {
        let repo = temp_repo("failed-update");
        let good_config = config_with_cxx_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        let first = run_update(&repo, &good_config, &store).unwrap();
        assert_eq!(store.active_snapshot().unwrap(), Some(first.snapshot));

        let mut bad_config = good_config.clone();
        bad_config.cxx.compile_commands = Some(PathBuf::from("does/not/exist.json"));

        let before = store.list_snapshots().unwrap();
        let err = run_update(&repo, &bad_config, &store).unwrap_err();
        assert!(matches!(err, CliError::CxxDiscovery(_)));

        // Phase 1 acceptance criterion: a failed update leaves the active
        // snapshot unchanged.
        assert_eq!(store.active_snapshot().unwrap(), Some(first.snapshot));

        let after = store.list_snapshots().unwrap();
        let new_snapshot = after
            .iter()
            .find(|entry| !before.contains(entry))
            .expect("run_update creates a new snapshot even when it fails");
        assert_eq!(new_snapshot.1, SnapshotState::Failed);
    }

    #[test]
    fn escaping_compile_commands_path_is_rejected() {
        let repo = temp_repo("path-escape");
        let mut config = config_with_cxx_fixture(&repo);
        config.cxx.compile_commands = Some(PathBuf::from("../outside.json"));
        let store = Store::open(&repo.db_path()).unwrap();

        let err = run_update(&repo, &config, &store).unwrap_err();
        assert!(matches!(
            err,
            CliError::PathEscapesRepo {
                field: "cxx.compile_commands",
                ..
            }
        ));

        // The snapshot created for this attempt is demoted, not left
        // dangling in a mutable state.
        let snapshots = store.list_snapshots().unwrap();
        assert!(
            snapshots
                .iter()
                .all(|(_, state)| *state == SnapshotState::Failed)
        );
    }

    /// A repo with SCIP indexing configured, C++ disabled and Rust disabled
    /// (so the SCIP import is the only source of facts), and a real
    /// `src/lib.rs` under the repo root so the importer's [`FileResolver`]
    /// resolves it.
    fn config_with_scip_fixture(repo: &RepoRoot) -> Config {
        fs::create_dir_all(repo.path().join("src")).unwrap();
        fs::write(repo.path().join("src/lib.rs"), "struct MyStruct;\n").unwrap();
        write_minimal_scip_index(&repo.path().join("index.scip"));

        Config {
            version: CONFIG_VERSION,
            repository: RepositorySection::default(),
            cxx: CxxSection::default(),
            rust: RustSection {
                enabled: false,
                ..RustSection::default()
            },
            scip: ScipSection {
                indexes: vec![PathBuf::from("index.scip")],
            },
        }
    }

    #[test]
    fn scip_index_is_imported_into_the_active_snapshot() {
        let repo = temp_repo("scip-happy-path");
        let config = config_with_scip_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        let summary = run_update(&repo, &config, &store).unwrap();

        // One File symbol (src/lib.rs, resolved) plus MyStruct.
        assert_eq!(summary.scip_symbols, 2);
        // One Defines edge from the file to MyStruct.
        assert_eq!(summary.scip_relations, 1);
        assert_eq!(summary.scip_skipped_documents, 0);

        assert_eq!(store.active_snapshot().unwrap(), Some(summary.snapshot));
        let counts = store.fact_counts(summary.snapshot).unwrap();
        assert_eq!(counts.symbols, 2);
        assert_eq!(counts.relations, 1);

        let contexts = store.build_contexts(summary.snapshot).unwrap();
        assert_eq!(contexts.len(), 1);
        assert_eq!(contexts[0].1, Language::Rust);
    }

    #[test]
    fn missing_scip_index_fails_the_update_and_leaves_previous_snapshot_active() {
        let repo = temp_repo("scip-missing-index");
        let good_config = config_with_scip_fixture(&repo);
        let store = Store::open(&repo.db_path()).unwrap();

        let first = run_update(&repo, &good_config, &store).unwrap();
        assert_eq!(store.active_snapshot().unwrap(), Some(first.snapshot));

        let mut bad_config = good_config.clone();
        bad_config.scip.indexes = vec![PathBuf::from("does/not/exist.scip")];

        let before = store.list_snapshots().unwrap();
        let err = run_update(&repo, &bad_config, &store).unwrap_err();
        assert!(matches!(err, CliError::Scip(_)));

        // A missing configured SCIP index is a hard error: it must not
        // touch the previously active snapshot.
        assert_eq!(store.active_snapshot().unwrap(), Some(first.snapshot));

        let after = store.list_snapshots().unwrap();
        let new_snapshot = after
            .iter()
            .find(|entry| !before.contains(entry))
            .expect("run_update creates a new snapshot even when it fails");
        assert_eq!(new_snapshot.1, SnapshotState::Failed);
    }
}
