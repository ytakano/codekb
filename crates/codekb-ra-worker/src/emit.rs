//! Walks one rust-analyzer crate instance's module tree and emits
//! definitions (plan/codekb.md Phase 4: "Enumerate modules and items. Emit
//! definitions."). Resolution, calls, and trait/impl relations beyond bare
//! `contains` are out of scope for this task; see the module doc comment
//! on [`extract`] for the exact fact set produced.

use std::collections::{HashMap, HashSet};

use anyhow::{Context as _, Result, anyhow};
use ra_ap_cfg::{CfgAtom, CfgExpr};
use ra_ap_hir::{
    self as hir, Adt, AsAssocItem as _, AssocItem, AssocItemContainer, DisplayTarget,
    HasAttrs as _, HasSource, HasVisibility, HirDisplay, HirFileId, Module, ModuleDef,
    Visibility as HirVisibility,
};
use ra_ap_ide_db::RootDatabase;
use ra_ap_paths::{AbsPath, Utf8Path};
use ra_ap_vfs::{FileId as VfsFileId, Vfs};
use text_size::TextRange;

use codekb_schema::{
    BuildContextId, CallSiteFact, CallSiteId, CallTargetFact, DispatchKind, EdgeModality, Evidence,
    EvidenceId, FactBatch, FactOrigin, FileFact, FileId, Language, RelationFact, RelationKind,
    Resolution, SCHEMA_VERSION, SemanticAuthority, SourceSpan, StableSymbolKey, SymbolFact,
    SymbolId, SymbolKind, TypeFact, TypeId, Visibility as SchemaVisibility,
};

use crate::body;
use crate::fingerprint::lower_128_bits_of_sha256;

/// The pinned `ra_ap_*` crate family version this worker was built
/// against, recorded as `Evidence::extractor_version` and
/// `ExtractorOutputHeader::extractor_version` per the task's instruction to
/// use "the pinned `ra_ap` version string". Kept as one named constant
/// (rather than `env!("CARGO_PKG_VERSION")`, which would report this
/// crate's own version) so a version bump in `Cargo.toml` cannot silently
/// drift out of sync with this string without the constant itself being
/// updated alongside the dependency pins.
pub const EXTRACTOR_VERSION: &str = "0.0.345";

/// Extracts every fact this worker is responsible for from `krate`, as one
/// [`FactBatch`].
///
/// Definitional pass: module symbols (nested, crate-root aside -- it is
/// still emitted, as a `Crate`-kind symbol, so relations like `reexports`/
/// `defines` that name the crate root as their subject have a symbol to
/// attach to), structs/enums/unions with their fields/variants, free
/// functions, every trait's own declared associated items, associated
/// items of every impl block in the crate (methods, associated consts,
/// associated type aliases), type aliases, consts/statics, and macros --
/// each with a `contains` edge from its lexical or (for impl/trait
/// members) type/trait parent. Impls additionally emit `implements`
/// (type/anonymous-impl-symbol -> trait) and `overrides` (impl method ->
/// trait method) relations.
///
/// Resolution pass (delegated to [`crate::body`]): calls (inherent/static-
/// trait/trait-object/closure/foreign-function/macro-generated dispatch),
/// `awaits`, `satisfies_bound`, `reexports`, `declares_test` (for every
/// `#[test]`/`#[tokio::test]`-style attributed function -- every Rust
/// context indexed by this worker evaluates `cfg(test)` as enabled, see
/// [`crate::workspace::load_workspace`]), and unresolved records for
/// proc-macro expansion and type-inference failures.
///
/// Every symbol and relation carries its own [`codekb_schema::Evidence`]
/// record (origin `rust_analyzer`, authority `compiler_resolved`).
///
/// # Errors
///
/// Returns an error if the crate has no display name, if a snapshot-local
/// id counter overflows, or if fingerprint hashing fails (see
/// [`crate::fingerprint::lower_128_bits_of_sha256`]).
pub fn extract(
    db: &RootDatabase,
    vfs: &Vfs,
    krate: hir::Crate,
    workspace_root: &AbsPath,
    build_context: BuildContextId,
    is_lib_target: bool,
) -> Result<FactBatch> {
    let crate_name = krate
        .display_name(db)
        .map(|name| name.to_string())
        .ok_or_else(|| anyhow!("crate instance has no display name"))?;
    let display_target = krate.to_display_target(db);

    let mut emitter = Emitter {
        db,
        vfs,
        workspace_root,
        crate_name: crate_name.clone(),
        display_target,
        build_context,
        krate,
        is_lib_target,
        next_symbol: 0,
        next_evidence: 0,
        next_file: 0,
        next_type: 0,
        next_call_site: 0,
        file_ids: HashMap::new(),
        files: Vec::new(),
        symbols: Vec::new(),
        relations: Vec::new(),
        evidence: Vec::new(),
        types: Vec::new(),
        type_ids: HashMap::new(),
        call_sites: Vec::new(),
        call_targets: Vec::new(),
        adt_paths: HashMap::new(),
        trait_paths: HashMap::new(),
        functions_by_def: HashMap::new(),
        consts_by_def: HashMap::new(),
        statics_by_def: HashMap::new(),
        type_aliases_by_def: HashMap::new(),
        macros_by_def: HashMap::new(),
        modules_by_def: HashMap::new(),
        impl_counters: HashMap::new(),
        closure_counters: HashMap::new(),
        closure_symbols: HashMap::new(),
        crate_symbol: SymbolId(0),
        relations_seen: HashSet::new(),
        external_stub_symbols: HashMap::new(),
        foreign_function_stubs: HashMap::new(),
        foreign_adt_stubs: HashMap::new(),
        foreign_trait_stubs: HashMap::new(),
        foreign_type_alias_stubs: HashMap::new(),
    };

    // `Type`-related HIR operations (`Type::display`, `Type::as_adt`, used
    // by impl-member path resolution) require rust-analyzer's next-trait-
    // solver database to be attached to a thread-local for the duration of
    // the call, or they panic (`attach_db`'s own doc comment: "Try to use
    // attached db, but not db is attached"). Wrapping the whole walk
    // (definitional pass and resolution pass alike) in one `attach_db`
    // call, rather than sprinkling it around each `Type` call site, keeps
    // that requirement satisfied everywhere without coupling every helper
    // function to remembering it individually.
    hir::attach_db(db, || -> Result<()> {
        emitter.crate_symbol = emitter.push_symbol(NewSymbol {
            semantic_path: crate_name.clone(),
            display_name: crate_name.clone(),
            kind: SymbolKind::Crate,
            visibility: HirVisibility::Public,
            definition: None,
            coarse_signature: "",
        })?;

        let root_module = krate.root_module(db);
        emitter
            .modules_by_def
            .insert(root_module, (emitter.crate_symbol, crate_name.clone()));
        walk_module(&mut emitter, root_module, None, &crate_name)?;
        for trait_ in all_traits_in_crate(db, krate) {
            emit_trait_items(&mut emitter, trait_)?;
        }
        for imp in hir::Impl::all_in_crate(db, krate) {
            emit_impl(&mut emitter, imp)?;
        }

        body::walk_crate_bodies(&mut emitter)?;
        Ok(())
    })?;

    Ok(FactBatch {
        files: emitter.files,
        types: emitter.types,
        symbols: emitter.symbols,
        relations: emitter.relations,
        call_sites: emitter.call_sites,
        call_targets: emitter.call_targets,
        evidence: emitter.evidence,
    })
}

/// Every `Trait` declared anywhere in `krate`, found by re-walking the
/// module tree (traits are `ModuleDef`s already visited by [`walk_module`],
/// but that pass does not itself accumulate a flat list, so this queries
/// [`hir::Module::declarations`] again -- cheap, salsa-cached -- rather than
/// threading an accumulator through `walk_module`'s recursion).
fn all_traits_in_crate(db: &RootDatabase, krate: hir::Crate) -> Vec<hir::Trait> {
    fn walk(db: &RootDatabase, module: Module, out: &mut Vec<hir::Trait>) {
        for decl in module.declarations(db) {
            if let ModuleDef::Trait(trait_) = decl {
                out.push(trait_);
            }
        }
        for child in module.children(db) {
            walk(db, child, out);
        }
    }
    let mut out = Vec::new();
    walk(db, krate.root_module(db), &mut out);
    out
}

/// Accumulates the batch's tables and the snapshot-local id counters while
/// [`extract`]'s definitional and resolution passes run.
pub(crate) struct Emitter<'a> {
    pub(crate) db: &'a RootDatabase,
    pub(crate) vfs: &'a Vfs,
    workspace_root: &'a AbsPath,
    pub(crate) crate_name: String,
    pub(crate) display_target: DisplayTarget,
    build_context: BuildContextId,
    pub(crate) krate: hir::Crate,
    /// Whether this invocation is extracting the package's `lib` target
    /// (as opposed to a `bin`/`proc-macro` target). Used by
    /// [`crate::body`]'s trait-object candidate-completeness computation:
    /// a `pub` trait declared in a lib target is reachable by other
    /// crates (`RepositoryLocal`); a trait declared in a bin target never
    /// is, regardless of its own visibility, because nothing can depend on
    /// a binary artifact (`CompleteWithinRepository`).
    pub(crate) is_lib_target: bool,
    next_symbol: u32,
    next_evidence: u64,
    next_file: u32,
    next_type: u32,
    next_call_site: u32,
    file_ids: HashMap<VfsFileId, FileId>,
    files: Vec<FileFact>,
    symbols: Vec<SymbolFact>,
    relations: Vec<RelationFact>,
    evidence: Vec<Evidence>,
    types: Vec<TypeFact>,
    type_ids: HashMap<String, TypeId>,
    call_sites: Vec<codekb_schema::CallSiteFact>,
    call_targets: Vec<codekb_schema::CallTargetFact>,
    /// Maps a local `Adt` to the `(SymbolId, semantic_path)` [`walk_module`]
    /// already recorded for it, so the impl pass (which runs after the
    /// whole module tree has been walked, via [`hir::Impl::all_in_crate`])
    /// can build `"Type::method"` paths and `contains` edges regardless of
    /// which module declares the impl relative to the type.
    pub(crate) adt_paths: HashMap<Adt, (SymbolId, String)>,
    /// Maps a local `Trait` to its own `(SymbolId, semantic_path)`,
    /// populated by [`emit_trait_items`] (which runs after [`walk_module`]
    /// has already emitted the bare trait symbol itself).
    pub(crate) trait_paths: HashMap<hir::Trait, (SymbolId, String)>,
    /// Maps every `Function` this crate has a symbol for -- free functions,
    /// inherent/trait-impl methods, and trait declarations' own methods
    /// alike -- to its `(SymbolId, semantic_path)`. This is the single
    /// lookup [`crate::body`]'s call-resolution logic uses to turn a
    /// `hir::Function` resolved from a call site into a [`SymbolId`],
    /// regardless of which of those four origins produced it.
    pub(crate) functions_by_def: HashMap<hir::Function, (SymbolId, String)>,
    pub(crate) consts_by_def: HashMap<hir::Const, (SymbolId, String)>,
    pub(crate) statics_by_def: HashMap<hir::Static, (SymbolId, String)>,
    pub(crate) type_aliases_by_def: HashMap<hir::TypeAlias, (SymbolId, String)>,
    pub(crate) macros_by_def: HashMap<hir::Macro, (SymbolId, String)>,
    pub(crate) modules_by_def: HashMap<Module, (SymbolId, String)>,
    /// Per-enclosing-module counters for naming anonymous impl-block
    /// symbols (`{impl#N}`, rustc's own def-path convention), used when an
    /// impl's self type is not a locally declared `Adt` (blanket impls
    /// over a generic parameter, or impls on a foreign type).
    impl_counters: HashMap<String, u32>,
    /// Per-enclosing-function counters for naming anonymous closure
    /// symbols (`{closure#N}`), populated lazily by [`crate::body`] the
    /// first time a given closure literal is observed.
    pub(crate) closure_counters: HashMap<String, u32>,
    /// Caches the [`SymbolId`] already created for a closure literal, keyed
    /// by its defining file and source span, so a closure observed from
    /// more than one call site (or visited more than once during the
    /// cross-function "observed instantiation" search) gets exactly one
    /// symbol.
    pub(crate) closure_symbols: HashMap<(VfsFileId, TextRange), (SymbolId, String)>,
    /// The `Crate`-kind symbol for `krate` itself (path = the crate name),
    /// used as the subject of `reexports`/`defines` relations that
    /// attribute a fact to the crate root rather than to a nested module.
    pub(crate) crate_symbol: SymbolId,
    /// Every `(subject, kind, object)` triple already pushed through
    /// [`Emitter::push_relation`], so an edge reached more than once in one
    /// session (e.g. two `unsafe` blocks in the same function each wanting
    /// the same `contains_unsafe_operation` self-edge) is recorded once.
    /// Mirrors `codekb-clang-driver`'s own relation dedup
    /// (`FactBuilder::emitted_relations_`, "first evidence wins") and the
    /// store's primary key on `(snapshot_id, subject_id, kind, object_id,
    /// build_context_id)`, which would otherwise reject a duplicate insert
    /// as an error.
    relations_seen: HashSet<(SymbolId, RelationKind, SymbolId)>,
    /// Stub symbols already interned for an out-of-crate function reached
    /// only as an effect-relation target (`spawns`'s non-closure fallback,
    /// `panics`'s `Option`/`Result::{unwrap,expect}`), keyed by
    /// fully-qualified path -- see [`Emitter::push_external_function_stub`].
    external_stub_symbols: HashMap<String, SymbolId>,
    /// Stub symbols already interned for a cross-crate resolved call target
    /// reached from [`crate::body`]'s general call-resolution paths (a
    /// workspace crate or external dependency, `std`/`core` included),
    /// keyed by the resolved [`hir::Function`] itself so a callee reached
    /// from more than one call site in this session gets exactly one stub
    /// -- see [`Emitter::foreign_function_stub`].
    foreign_function_stubs: HashMap<hir::Function, SymbolId>,
    /// Stub symbols already interned for a cross-crate ADT reached as a
    /// `constructs`/`references` target -- see [`Emitter::adt_symbol_or_stub`].
    foreign_adt_stubs: HashMap<Adt, SymbolId>,
    /// Stub symbols already interned for a cross-crate trait reached as a
    /// `references` target (a `dyn Trait`/bound in type position) -- see
    /// [`Emitter::trait_symbol_or_stub`].
    foreign_trait_stubs: HashMap<hir::Trait, SymbolId>,
    /// Stub symbols already interned for a cross-crate type alias reached
    /// as a `references` target -- see [`Emitter::type_alias_symbol_or_stub`].
    foreign_type_alias_stubs: HashMap<hir::TypeAlias, SymbolId>,
}

impl Emitter<'_> {
    fn alloc_symbol(&mut self) -> Result<SymbolId> {
        let id = self.next_symbol;
        self.next_symbol = id
            .checked_add(1)
            .context("symbol id counter overflowed u32")?;
        Ok(SymbolId(id))
    }

    fn alloc_evidence(&mut self) -> Result<EvidenceId> {
        let id = self.next_evidence;
        self.next_evidence = id
            .checked_add(1)
            .context("evidence id counter overflowed u64")?;
        Ok(EvidenceId(id))
    }

    fn alloc_file(&mut self) -> Result<FileId> {
        let id = self.next_file;
        self.next_file = id
            .checked_add(1)
            .context("file id counter overflowed u32")?;
        Ok(FileId(id))
    }

    pub(crate) fn alloc_call_site(&mut self) -> Result<codekb_schema::CallSiteId> {
        let id = self.next_call_site;
        self.next_call_site = id
            .checked_add(1)
            .context("call site id counter overflowed u32")?;
        Ok(codekb_schema::CallSiteId(id))
    }

    /// Returns the [`FileId`] already interned for `vfs_file_id`, or
    /// interns it (recording a repository-relative path when the file
    /// lives under the workspace root, else its absolute path).
    pub(crate) fn intern_file(&mut self, vfs_file_id: VfsFileId) -> Result<FileId> {
        if let Some(&id) = self.file_ids.get(&vfs_file_id) {
            return Ok(id);
        }
        let vfs_path = self.vfs.file_path(vfs_file_id);
        let relative_path = match vfs_path.as_path() {
            Some(abs) => match abs.strip_prefix(self.workspace_root) {
                Some(rel) => AsRef::<Utf8Path>::as_ref(rel).as_str().to_owned(),
                None => AsRef::<Utf8Path>::as_ref(abs).as_str().to_owned(),
            },
            None => vfs_path.to_string(),
        };
        let id = self.alloc_file()?;
        self.files.push(FileFact { id, relative_path });
        self.file_ids.insert(vfs_file_id, id);
        Ok(id)
    }

    /// Every real (non-macro) file this crate has interned a definition
    /// span for -- the file universe [`crate::body`]'s resolution pass
    /// walks looking for `ast::Fn` bodies, `use` items, and derive
    /// attributes.
    pub(crate) fn interned_files(&self) -> Vec<VfsFileId> {
        self.file_ids.keys().copied().collect()
    }

    pub(crate) fn push_evidence(&mut self, source_span: Option<SourceSpan>) -> Result<EvidenceId> {
        self.push_evidence_with_expansion(source_span, None)
    }

    pub(crate) fn push_evidence_with_expansion(
        &mut self,
        source_span: Option<SourceSpan>,
        expansion_span: Option<SourceSpan>,
    ) -> Result<EvidenceId> {
        let id = self.alloc_evidence()?;
        self.evidence.push(Evidence {
            id,
            source_span,
            expansion_span,
            origin: FactOrigin::RustAnalyzer,
            extractor_version: EXTRACTOR_VERSION.to_owned(),
            build_context: self.build_context,
            semantic_authority: SemanticAuthority::CompilerResolved,
        });
        Ok(id)
    }

    fn push_contains(
        &mut self,
        subject: SymbolId,
        object: SymbolId,
        evidence_span: Option<SourceSpan>,
    ) -> Result<()> {
        self.push_relation(subject, RelationKind::Contains, object, evidence_span)
    }

    pub(crate) fn push_relation(
        &mut self,
        subject: SymbolId,
        kind: RelationKind,
        object: SymbolId,
        evidence_span: Option<SourceSpan>,
    ) -> Result<()> {
        if !self.relations_seen.insert((subject, kind, object)) {
            return Ok(());
        }
        let evidence = self.push_evidence(evidence_span)?;
        self.relations.push(RelationFact {
            subject,
            kind,
            object,
            build_context: self.build_context,
            evidence,
        });
        Ok(())
    }

    /// Records one call-site fact together with every one of its targets,
    /// allocating a fresh [`CallSiteId`] and one shared [`EvidenceId`] (the
    /// site and every target it produces share one evidence record -- they
    /// are all evidenced by the same source span).
    ///
    /// `targets` is empty for `resolution: Unresolved(_)` (an unresolved
    /// site produces no target edges, per docs/semantic-model.md section
    /// 3.1) and for `resolution: CandidateSet(_)` when the candidate set
    /// itself is legitimately empty; callers are responsible for choosing
    /// the right `resolution`/`targets` combination for their dispatch
    /// kind.
    #[expect(
        clippy::too_many_arguments,
        reason = "one CallSiteFact's worth of fields, grouping them into a \
                  struct would only move the arity problem to every call site \
                  instead of removing it"
    )]
    pub(crate) fn emit_call(
        &mut self,
        caller: SymbolId,
        source_span: SourceSpan,
        expansion_span: Option<SourceSpan>,
        dispatch: DispatchKind,
        declared_target: Option<SymbolId>,
        receiver_type: Option<TypeId>,
        resolution: Resolution,
        targets: Vec<(SymbolId, EdgeModality)>,
    ) -> Result<CallSiteId> {
        let evidence = self.push_evidence_with_expansion(Some(source_span), expansion_span)?;
        let id = self.alloc_call_site()?;
        self.call_sites.push(CallSiteFact {
            id,
            caller,
            span: source_span,
            dispatch,
            declared_target,
            receiver_type,
            resolution,
            build_context: self.build_context,
            evidence,
        });
        for (target, modality) in targets {
            self.call_targets.push(CallTargetFact {
                call_site: id,
                target,
                modality,
                evidence,
            });
        }
        Ok(id)
    }

    /// The number of call-site facts recorded so far, used by the
    /// resolution pass to detect "this function's body produced zero calls"
    /// without threading a separate counter through the recursive walk.
    pub(crate) fn call_site_count(&self) -> usize {
        self.call_sites.len()
    }

    /// Interns a type by its rendered `name`, returning the existing
    /// [`TypeId`] if `name` was already interned in this session, else a
    /// fresh one recorded in the batch's type table.
    pub(crate) fn intern_type(&mut self, name: String, symbol: Option<SymbolId>) -> Result<TypeId> {
        if let Some(&id) = self.type_ids.get(&name) {
            return Ok(id);
        }
        let id = self.next_type;
        self.next_type = id
            .checked_add(1)
            .context("type id counter overflowed u32")?;
        let id = TypeId(id);
        self.types.push(TypeFact {
            id,
            name: name.clone(),
            symbol,
        });
        self.type_ids.insert(name, id);
        Ok(id)
    }

    /// Interns one symbol and its evidence, returning its new [`SymbolId`].
    fn push_symbol(&mut self, new_symbol: NewSymbol) -> Result<SymbolId> {
        let NewSymbol {
            semantic_path,
            display_name,
            kind,
            visibility,
            definition,
            coarse_signature,
        } = new_symbol;
        let id = self.alloc_symbol()?;
        let signature_fingerprint = fingerprint(&semantic_path, coarse_signature)?;
        let evidence = self.push_evidence(definition)?;
        self.symbols.push(SymbolFact {
            id,
            stable_key: StableSymbolKey {
                schema_version: SCHEMA_VERSION,
                language: Language::Rust,
                package_or_crate: self.crate_name.clone(),
                semantic_path: semantic_path.clone(),
                kind,
                signature_fingerprint,
            },
            language: Language::Rust,
            kind,
            display_name,
            qualified_name: semantic_path,
            definition,
            build_context: self.build_context,
            visibility: map_visibility(visibility),
            evidence,
        });
        Ok(id)
    }

    /// Looks up the symbol/path already recorded for `module`, falling back
    /// to the crate-root symbol when `module` is `krate`'s own root module
    /// (which [`walk_module`] never emits a distinct symbol for, since it
    /// has no name of its own -- [`extract`] pre-seeds `modules_by_def`
    /// with the crate symbol under that key instead).
    pub(crate) fn module_symbol(&self, module: Module) -> Option<(SymbolId, &str)> {
        self.modules_by_def
            .get(&module)
            .map(|(id, path)| (*id, path.as_str()))
    }

    /// The definition span already recorded for symbol `id`, if any.
    /// [`emit_impl_function`]/[`emit_impl_const`]/[`emit_impl_type_alias`]
    /// use this to fall back to the implementing type's own definition span
    /// for an associated item whose own source lives only inside a macro
    /// expansion (a proc-macro-derived impl member has no real-file span of
    /// its own; attributing it to the decorated type's span keeps
    /// `has_definition` honestly `true` rather than silently `false` for a
    /// fact that plainly does exist, just not at a source location this
    /// worker can name more precisely).
    fn symbol_definition(&self, id: SymbolId) -> Option<SourceSpan> {
        let index = usize::try_from(id.0).ok()?;
        self.symbols.get(index).and_then(|symbol| symbol.definition)
    }

    /// Allocates the next `{impl#N}` name for an anonymous impl block
    /// lexically declared in `module_path`.
    pub(crate) fn next_anonymous_impl_name(&mut self, module_path: &str) -> Result<String> {
        let counter = self
            .impl_counters
            .entry(module_path.to_owned())
            .or_insert(0);
        let index = *counter;
        *counter = counter
            .checked_add(1)
            .context("anonymous impl counter overflowed u32")?;
        Ok(format!("{{impl#{index}}}"))
    }

    /// Allocates the next `{closure#N}` name for a closure literal lexically
    /// declared in `enclosing_path` (the function or closure that contains
    /// it).
    pub(crate) fn next_anonymous_closure_name(&mut self, enclosing_path: &str) -> Result<String> {
        let counter = self
            .closure_counters
            .entry(enclosing_path.to_owned())
            .or_insert(0);
        let index = *counter;
        *counter = counter
            .checked_add(1)
            .context("anonymous closure counter overflowed u32")?;
        Ok(format!("{{closure#{index}}}"))
    }

    /// Interns a closure literal's symbol (kind `function`, path
    /// `parent_path::{closure#N}`, per the task's naming convention). A
    /// closure has no source-level visibility declaration of its own, so
    /// this always records `Private` -- consistent with "not nameable
    /// outside its defining scope", the same meaning `Private` carries for
    /// every other unmarked item.
    pub(crate) fn push_closure_symbol(
        &mut self,
        semantic_path: String,
        display_name: String,
        definition: Option<SourceSpan>,
    ) -> Result<SymbolId> {
        let id = self.alloc_symbol()?;
        let signature_fingerprint = fingerprint(&semantic_path, "")?;
        let evidence = self.push_evidence(definition)?;
        self.symbols.push(SymbolFact {
            id,
            stable_key: StableSymbolKey {
                schema_version: SCHEMA_VERSION,
                language: Language::Rust,
                package_or_crate: self.crate_name.clone(),
                semantic_path: semantic_path.clone(),
                kind: SymbolKind::Function,
                signature_fingerprint,
            },
            language: Language::Rust,
            kind: SymbolKind::Function,
            display_name,
            qualified_name: semantic_path,
            definition,
            build_context: self.build_context,
            visibility: SchemaVisibility::Private,
            evidence,
        });
        Ok(id)
    }

    /// Interns a stub `Function`-kind symbol for an external (out-of-crate)
    /// function this worker never walks a definition for, reached only as
    /// the target of an effect relation (`spawns`'s non-closure fallback,
    /// `panics`'s `Option`/`Result::{unwrap,expect}`). `package_or_crate`
    /// and `qualified_path` are the external function's *own* crate/path --
    /// never [`Emitter::crate_name`] -- so the stub's stable identity does
    /// not borrow this session's own crate identity for a symbol it never
    /// defined. Idempotent per `qualified_path` within one session.
    pub(crate) fn push_external_function_stub(
        &mut self,
        package_or_crate: String,
        qualified_path: String,
    ) -> Result<SymbolId> {
        if let Some(&id) = self.external_stub_symbols.get(&qualified_path) {
            return Ok(id);
        }
        let display_name = match qualified_path.rsplit("::").next() {
            Some(name) => name.to_owned(),
            None => qualified_path.clone(),
        };
        let id = self.alloc_symbol()?;
        let signature_fingerprint = fingerprint(&qualified_path, "")?;
        let evidence = self.push_evidence(None)?;
        self.symbols.push(SymbolFact {
            id,
            stable_key: StableSymbolKey {
                schema_version: SCHEMA_VERSION,
                language: Language::Rust,
                package_or_crate,
                semantic_path: qualified_path.clone(),
                kind: SymbolKind::Function,
                signature_fingerprint,
            },
            language: Language::Rust,
            kind: SymbolKind::Function,
            display_name,
            qualified_name: qualified_path.clone(),
            definition: None,
            build_context: self.build_context,
            visibility: SchemaVisibility::Public,
            evidence,
        });
        self.external_stub_symbols.insert(qualified_path, id);
        Ok(id)
    }

    /// Returns the [`SymbolId`] this session already has for `function`:
    /// its own definitional-pass entry in [`Emitter::functions_by_def`] when
    /// `function` is one of this crate's own items, or a cached/freshly
    /// interned declaration-only stub (`definition: None`) when it is not.
    ///
    /// Before this method existed, [`crate::body`]'s call-resolution
    /// helpers looked up a resolved callee in `functions_by_def` alone and
    /// silently produced no call-target fact at all when that lookup
    /// missed -- correct for a target this worker genuinely could not
    /// resolve, but wrong for a call this pass *did* resolve exactly, to a
    /// function this session simply never walked a definition for (another
    /// workspace crate, an external dependency, or the standard library).
    /// That is exactly the "unknowns stay visible" violation this method
    /// closes: the call is real and resolved, so it gets a real call-target
    /// edge, to a stub symbol standing in for the callee's own identity.
    ///
    /// That stub's [`StableSymbolKey`] is built by [`foreign_function_identity`],
    /// which reconstructs -- from hir queries alone, without needing to
    /// have walked the defining crate at all -- the *exact* `package_or_crate`/
    /// `semantic_path` the defining crate's own extraction session would
    /// assign the same item, and [`coarse_signature`]'s fingerprint input is
    /// likewise computed from the callee's own owning crate rather than
    /// this session's, so the two sessions hash identical bytes. Normalization's
    /// stable-key grouping (docs/semantic-model.md 4.3) therefore unifies
    /// this stub with the defining session's own symbol into one identity,
    /// and that symbol -- carrying a real `definition` -- wins as canonical
    /// (docs/semantic-model.md section 8: at equal authority, a symbol with
    /// a definition outranks one without).
    ///
    /// Returns `Ok(None)` when `function`'s own crate has no display name,
    /// or when [`foreign_function_identity`] cannot reconstruct its defining
    /// path deterministically from the call site alone -- see that
    /// function's doc comment for the one shape this covers (a blanket or
    /// foreign-type trait impl, whose subject symbol the defining session
    /// names through a per-session anonymous-impl counter this
    /// reconstruction has no way to replay). Callers treat `None` exactly as
    /// they treated a missing `functions_by_def` entry before this method
    /// existed: the call site is left unresolved.
    pub(crate) fn foreign_function_stub(
        &mut self,
        function: hir::Function,
    ) -> Result<Option<SymbolId>> {
        if let Some(&(id, _)) = self.functions_by_def.get(&function) {
            return Ok(Some(id));
        }
        if let Some(&id) = self.foreign_function_stubs.get(&function) {
            return Ok(Some(id));
        }
        let Some((package_or_crate, semantic_path, kind)) =
            foreign_function_identity(self.db, function)?
        else {
            return Ok(None);
        };
        let display_name = function.name(self.db).as_str().to_owned();
        let visibility = map_visibility(function.visibility(self.db));
        let coarse_sig = coarse_signature(self.db, function);
        let signature_fingerprint = fingerprint(&semantic_path, &coarse_sig)?;
        let id = self.alloc_symbol()?;
        let evidence = self.push_evidence(None)?;
        self.symbols.push(SymbolFact {
            id,
            stable_key: StableSymbolKey {
                schema_version: SCHEMA_VERSION,
                language: Language::Rust,
                package_or_crate,
                semantic_path: semantic_path.clone(),
                kind,
                signature_fingerprint,
            },
            language: Language::Rust,
            kind,
            display_name,
            qualified_name: semantic_path,
            definition: None,
            build_context: self.build_context,
            visibility,
            evidence,
        });
        self.foreign_function_stubs.insert(function, id);
        Ok(Some(id))
    }

    /// Returns the [`SymbolId`] this session already has for `adt`: its own
    /// definitional-pass entry in [`Emitter::adt_paths`] when `adt` is one
    /// of this crate's own items, else a cached/freshly interned
    /// declaration-only stub -- mirroring [`Emitter::foreign_function_stub`]
    /// byte-identically in how the stub's [`StableSymbolKey`] is built
    /// (`package_or_crate`/`semantic_path` reconstructed from the *defining*
    /// crate via [`adt_semantic_path`], `signature_fingerprint` hashed with
    /// the same empty coarse signature [`emit_struct`]/[`emit_enum`]/
    /// [`emit_union`] use for their own symbols), so normalization's
    /// stable-key grouping unifies this stub with the defining session's own
    /// symbol exactly as it does for a cross-crate call target.
    ///
    /// Returns `Ok(None)` when `adt`'s defining crate is a sysroot crate
    /// (`core`/`alloc`/`std`/...): every function body in an indexed
    /// repository incidentally constructs and type-references dozens of
    /// standard-library types (`String`, `Vec`, `Option`, ...), and a stub
    /// per such type would dominate `constructs`/`references` volume with
    /// facts no query in this task needs -- a deliberate, documented
    /// pragmatic bound, not a resolution failure (the site is simply not
    /// recorded, the same way an unresolved macro expansion's absence does
    /// not populate `unresolved_frontier` for a construct this worker
    /// intentionally does not model).
    pub(crate) fn adt_symbol_or_stub(&mut self, adt: Adt) -> Result<Option<SymbolId>> {
        if let Some(&(id, _)) = self.adt_paths.get(&adt) {
            return Ok(Some(id));
        }
        if adt.module(self.db).krate(self.db).is_builtin(self.db) {
            return Ok(None);
        }
        if let Some(&id) = self.foreign_adt_stubs.get(&adt) {
            return Ok(Some(id));
        }
        let semantic_path = adt_semantic_path(self.db, adt)?;
        let package_or_crate = adt
            .module(self.db)
            .krate(self.db)
            .display_name(self.db)
            .map(|name| name.to_string())
            .ok_or_else(|| anyhow!("crate instance has no display name"))?;
        let display_name = adt.name(self.db).as_str().to_owned();
        let visibility = map_visibility(adt.visibility(self.db));
        let kind = match adt {
            Adt::Struct(_) => SymbolKind::Struct,
            Adt::Union(_) => SymbolKind::Union,
            Adt::Enum(_) => SymbolKind::Enum,
        };
        let signature_fingerprint = fingerprint(&semantic_path, "")?;
        let id = self.alloc_symbol()?;
        let evidence = self.push_evidence(None)?;
        self.symbols.push(SymbolFact {
            id,
            stable_key: StableSymbolKey {
                schema_version: SCHEMA_VERSION,
                language: Language::Rust,
                package_or_crate,
                semantic_path: semantic_path.clone(),
                kind,
                signature_fingerprint,
            },
            language: Language::Rust,
            kind,
            display_name,
            qualified_name: semantic_path,
            definition: None,
            build_context: self.build_context,
            visibility,
            evidence,
        });
        self.foreign_adt_stubs.insert(adt, id);
        Ok(Some(id))
    }

    /// The trait analogue of [`Emitter::adt_symbol_or_stub`]: looks up
    /// [`Emitter::trait_paths`] first, else builds/caches a declaration-only
    /// stub via [`trait_semantic_path`], skipping (returning `Ok(None)`) a
    /// sysroot-defined trait for the same pragmatic-volume reason.
    pub(crate) fn trait_symbol_or_stub(&mut self, trait_: hir::Trait) -> Result<Option<SymbolId>> {
        if let Some(&(id, _)) = self.trait_paths.get(&trait_) {
            return Ok(Some(id));
        }
        if trait_.module(self.db).krate(self.db).is_builtin(self.db) {
            return Ok(None);
        }
        if let Some(&id) = self.foreign_trait_stubs.get(&trait_) {
            return Ok(Some(id));
        }
        let semantic_path = trait_semantic_path(self.db, trait_)?;
        let package_or_crate = trait_
            .module(self.db)
            .krate(self.db)
            .display_name(self.db)
            .map(|name| name.to_string())
            .ok_or_else(|| anyhow!("crate instance has no display name"))?;
        let display_name = trait_.name(self.db).as_str().to_owned();
        let visibility = map_visibility(trait_.visibility(self.db));
        let signature_fingerprint = fingerprint(&semantic_path, "")?;
        let id = self.alloc_symbol()?;
        let evidence = self.push_evidence(None)?;
        self.symbols.push(SymbolFact {
            id,
            stable_key: StableSymbolKey {
                schema_version: SCHEMA_VERSION,
                language: Language::Rust,
                package_or_crate,
                semantic_path: semantic_path.clone(),
                kind: SymbolKind::Trait,
                signature_fingerprint,
            },
            language: Language::Rust,
            kind: SymbolKind::Trait,
            display_name,
            qualified_name: semantic_path,
            definition: None,
            build_context: self.build_context,
            visibility,
            evidence,
        });
        self.foreign_trait_stubs.insert(trait_, id);
        Ok(Some(id))
    }

    /// The type-alias analogue of [`Emitter::adt_symbol_or_stub`]: looks up
    /// [`Emitter::type_aliases_by_def`] first, else builds/caches a
    /// declaration-only stub via [`type_alias_semantic_path`], skipping
    /// (returning `Ok(None)`) a sysroot-defined alias for the same
    /// pragmatic-volume reason.
    pub(crate) fn type_alias_symbol_or_stub(
        &mut self,
        type_alias: hir::TypeAlias,
    ) -> Result<Option<SymbolId>> {
        if let Some(&(id, _)) = self.type_aliases_by_def.get(&type_alias) {
            return Ok(Some(id));
        }
        if type_alias
            .module(self.db)
            .krate(self.db)
            .is_builtin(self.db)
        {
            return Ok(None);
        }
        if let Some(&id) = self.foreign_type_alias_stubs.get(&type_alias) {
            return Ok(Some(id));
        }
        let semantic_path = type_alias_semantic_path(self.db, type_alias)?;
        let package_or_crate = type_alias
            .module(self.db)
            .krate(self.db)
            .display_name(self.db)
            .map(|name| name.to_string())
            .ok_or_else(|| anyhow!("crate instance has no display name"))?;
        let display_name = type_alias.name(self.db).as_str().to_owned();
        let visibility = map_visibility(type_alias.visibility(self.db));
        let signature_fingerprint = fingerprint(&semantic_path, "")?;
        let id = self.alloc_symbol()?;
        let evidence = self.push_evidence(None)?;
        self.symbols.push(SymbolFact {
            id,
            stable_key: StableSymbolKey {
                schema_version: SCHEMA_VERSION,
                language: Language::Rust,
                package_or_crate,
                semantic_path: semantic_path.clone(),
                kind: SymbolKind::TypeAlias,
                signature_fingerprint,
            },
            language: Language::Rust,
            kind: SymbolKind::TypeAlias,
            display_name,
            qualified_name: semantic_path,
            definition: None,
            build_context: self.build_context,
            visibility,
            evidence,
        });
        self.foreign_type_alias_stubs.insert(type_alias, id);
        Ok(Some(id))
    }
}

/// The crate-rooted semantic path [`walk_module`]'s definitional pass would
/// assign to `module`: the owning crate's display name, followed by each
/// enclosing module's own name in root-to-leaf order. [`Module::path_segments`]
/// already drops the unnamed crate root and any block-expression scope,
/// exactly matching `walk_module`'s own recursive `"{parent}::{name}"`
/// construction, so this reproduces the same string for a module in *any*
/// crate -- not only the one currently being extracted -- from hir queries
/// alone. Used to reconstruct a foreign (out-of-crate) item's defining-
/// session path from the call-resolution pass; see
/// [`Emitter::foreign_function_stub`].
fn module_semantic_path(db: &RootDatabase, module: Module) -> Result<String> {
    let mut path = module
        .krate(db)
        .display_name(db)
        .map(|name| name.to_string())
        .ok_or_else(|| anyhow!("crate instance has no display name"))?;
    for segment in module.path_segments(db) {
        path.push_str("::");
        path.push_str(segment.as_str());
    }
    Ok(path)
}

/// Mirrors [`emit_struct`]/[`emit_enum`]/[`emit_union`]'s own
/// `"{module_path}::{name}"` convention for an ADT that may belong to a
/// crate other than the one currently being extracted.
fn adt_semantic_path(db: &RootDatabase, adt: Adt) -> Result<String> {
    let module_path = module_semantic_path(db, adt.module(db))?;
    Ok(format!("{module_path}::{}", adt.name(db).as_str()))
}

/// Mirrors [`emit_trait`]'s own `"{module_path}::{name}"` convention for a
/// trait that may belong to a crate other than the one currently being
/// extracted.
fn trait_semantic_path(db: &RootDatabase, trait_: hir::Trait) -> Result<String> {
    let module_path = module_semantic_path(db, trait_.module(db))?;
    Ok(format!("{module_path}::{}", trait_.name(db).as_str()))
}

/// Mirrors [`emit_type_alias`]'s own `"{module_path}::{name}"` convention
/// for a type alias that may belong to a crate other than the one currently
/// being extracted.
fn type_alias_semantic_path(db: &RootDatabase, type_alias: hir::TypeAlias) -> Result<String> {
    let module_path = module_semantic_path(db, type_alias.module(db))?;
    Ok(format!("{module_path}::{}", type_alias.name(db).as_str()))
}

/// Reconstructs the `(package_or_crate, semantic_path, kind)` triple the
/// *defining* crate's own extraction session would assign to `function`,
/// entirely from hir queries available to any session that merely resolved
/// a call to it -- the mechanism [`Emitter::foreign_function_stub`] relies
/// on for cross-session [`StableSymbolKey`] unification. Mirrors
/// [`emit_free_function`]/[`emit_trait_items`]/[`emit_impl_function`]'s own
/// per-kind path conventions exactly:
///
/// * a free function: `"{module_path}::{name}"` ([`emit_free_function`]);
/// * a trait's own directly-called method (an `AssocItemContainer::Trait`
///   container -- rust-analyzer's method resolution already picked the
///   concrete impl for a resolved call wherever one exists, so this is only
///   reached for a call that genuinely targets the trait's own item):
///   `"{trait_path}::{name}"` ([`emit_trait_items`]);
/// * an inherent or trait-impl method on a locally-nameable `Adt`:
///   `"{adt_path}::{name}"` ([`emit_impl_function`] via [`impl_subject`]'s
///   first branch);
/// * an inherent impl on a foreign/generic self type (no trait): the self
///   type's own rendered text as the path prefix ([`impl_subject`]'s second
///   branch) -- reproducible cross-session because `Type::display`'s
///   default `DisplayKind::Diagnostics` renders an ADT by its bare name
///   alone, never krate-qualified, so it does not depend on which crate's
///   [`DisplayTarget`] computed it.
///
/// Returns `Ok(None)` when `function` is an associated item of a trait impl
/// whose self type is *not* a locally-nameable `Adt` (a blanket impl, or an
/// impl of a trait for a foreign/generic type): [`impl_subject`]'s third
/// branch names that impl's subject through a per-session `{impl#N}`
/// counter ([`Emitter::next_anonymous_impl_name`]), which this
/// reconstruction has no way to replay from the call site alone. This is a
/// narrower, deliberately scoped gap: every other call-target shape this
/// worker resolves exactly is reconstructed exactly.
fn foreign_function_identity(
    db: &RootDatabase,
    function: hir::Function,
) -> Result<Option<(String, String, SymbolKind)>> {
    let package_or_crate = function
        .module(db)
        .krate(db)
        .display_name(db)
        .map(|name| name.to_string())
        .ok_or_else(|| anyhow!("crate instance has no display name"))?;
    let method_name = function.name(db);

    match function.as_assoc_item(db).map(|item| item.container(db)) {
        None => {
            let semantic_path = format!(
                "{}::{}",
                module_semantic_path(db, function.module(db))?,
                method_name.as_str()
            );
            Ok(Some((
                package_or_crate,
                semantic_path,
                SymbolKind::Function,
            )))
        }
        Some(AssocItemContainer::Trait(trait_)) => {
            let semantic_path = format!(
                "{}::{}",
                trait_semantic_path(db, trait_)?,
                method_name.as_str()
            );
            Ok(Some((package_or_crate, semantic_path, SymbolKind::Method)))
        }
        Some(AssocItemContainer::Impl(imp)) => {
            let self_ty = imp.self_ty(db);
            let subject_path = if let Some(adt) = self_ty.as_adt() {
                adt_semantic_path(db, adt)?
            } else if imp.trait_(db).is_none() {
                let display_target = imp.module(db).krate(db).to_display_target(db);
                self_ty.display(db, display_target).to_string()
            } else {
                return Ok(None);
            };
            let semantic_path = format!("{subject_path}::{}", method_name.as_str());
            Ok(Some((package_or_crate, semantic_path, SymbolKind::Method)))
        }
    }
}

/// Hashes the bootstrap fingerprint input for a symbol at `semantic_path`
/// with coarse signature text `coarse_signature` (see `crate::fingerprint`'s
/// module doc comment). `\0` separates the two components so a
/// path/signature split at different points cannot collide (e.g.
/// `"a::b"`+`"c"` vs `"a"`+`"b::c"`).
fn fingerprint(semantic_path: &str, coarse_signature: &str) -> Result<u128> {
    let input = format!("{semantic_path}\0{coarse_signature}");
    lower_128_bits_of_sha256(input.as_bytes())
}

/// Arguments to [`Emitter::push_symbol`], grouped into a struct so the
/// call sites below stay readable and clippy's arity limit is not fought
/// with a suppression.
struct NewSymbol<'a> {
    semantic_path: String,
    display_name: String,
    kind: SymbolKind,
    visibility: HirVisibility,
    definition: Option<SourceSpan>,
    coarse_signature: &'a str,
}

/// Maps rust-analyzer's resolved [`HirVisibility`] onto
/// [`SchemaVisibility`] per docs/semantic-model.md's Rust mapping: `pub` ->
/// `Public`, `pub(crate)` -> `Crate`, `pub(super)`/`pub(in path)` ->
/// `Restricted`, unmarked -> `Private`.
///
/// rust-analyzer's resolved `Visibility::Module` carries a
/// `VisibilityExplicitness` that already distinguishes the unmarked-item
/// case (`Implicit`: the item's default privacy, restricted to its own
/// defining module) from an explicit `pub(super)`/`pub(in path)`
/// (`Explicit`), which is exactly the private/restricted split this schema
/// needs -- and `pub(crate)` resolves to its own `Visibility::PubCrate`
/// variant rather than `Module`, so it never needs that distinction at all.
fn map_visibility(visibility: HirVisibility) -> SchemaVisibility {
    match visibility {
        HirVisibility::Public => SchemaVisibility::Public,
        HirVisibility::PubCrate(_) => SchemaVisibility::Crate,
        HirVisibility::Module(_, explicitness) => {
            if explicitness.is_explicit() {
                SchemaVisibility::Restricted
            } else {
                SchemaVisibility::Private
            }
        }
    }
}

/// Converts a HIR file+range pair into a [`SourceSpan`], interning the
/// file. Returns `Ok(None)` (never an error) when the definition exists
/// only inside a macro expansion (no plain source file to anchor a span
/// to) or when the line index cannot resolve the byte offset -- both are
/// "no span available" outcomes, not extraction failures.
fn definition_span(
    emitter: &mut Emitter<'_>,
    hir_file: HirFileId,
    range: TextRange,
) -> Result<Option<SourceSpan>> {
    let Some(editioned_file_id) = hir_file.file_id() else {
        return Ok(None);
    };
    let vfs_file_id = editioned_file_id.file_id(emitter.db);
    span_for_file_range(emitter, vfs_file_id, range)
}

/// Converts a real (non-macro) file's `vfs_file_id`/`range` pair into a
/// [`SourceSpan`], interning the file. Returns `Ok(None)` (never an error)
/// when the line index cannot resolve the byte offset -- see
/// [`definition_span`]'s doc comment for why that is "no span available"
/// rather than an extraction failure. Used both by [`definition_span`]
/// (which additionally has to unwrap a `HirFileId` that might name a macro
/// expansion with no real file at all) and directly by [`crate::body`],
/// which already has a `VfsFileId` in hand for every node it walks (they
/// all come from real, `Semantics::parse`d files -- see that module's
/// `walk_crate_bodies` doc comment).
pub(crate) fn span_for_file_range(
    emitter: &mut Emitter<'_>,
    vfs_file_id: VfsFileId,
    range: TextRange,
) -> Result<Option<SourceSpan>> {
    let file = emitter.intern_file(vfs_file_id)?;
    let line_index = ra_ap_ide_db::line_index(emitter.db, vfs_file_id);
    let (Some(start), Some(end)) = (
        line_index.try_line_col(range.start()),
        line_index.try_line_col(range.end()),
    ) else {
        return Ok(None);
    };
    // `LineCol` is zero-based; `SourceSpan` is documented 1-based. A
    // `checked_add` overflow here (a `u32::MAX`-th line) has no valid
    // 1-based representation either, so it degrades to "no span" exactly
    // like the unresolvable-offset case above, rather than failing the
    // whole extraction over one symbol's span.
    let bump = |value: u32| value.checked_add(1);
    let (Some(start_line), Some(start_col), Some(end_line), Some(end_col)) = (
        bump(start.line),
        bump(start.col),
        bump(end.line),
        bump(end.col),
    ) else {
        return Ok(None);
    };
    Ok(Some(SourceSpan {
        file,
        start_line,
        start_col,
        end_line,
        end_col,
    }))
}

/// Computes the bootstrap coarse signature for a function's fingerprint:
/// its non-self parameter count followed by each parameter's HIR-rendered
/// type, so overloads sharing a `semantic_path` (there are none in today's
/// stable Rust, but associated functions across different impls of the
/// same inherent type could coincide once generics are considered) get
/// distinct fingerprints. Non-function symbols use an empty signature
/// (documented on [`EXTRACTOR_VERSION`]'s sibling module doc comment in
/// `crate::fingerprint`).
///
/// The [`DisplayTarget`] used to render each parameter type is computed
/// from `function`'s *own* owning crate, not the crate currently being
/// extracted (which is the same crate for every symbol this pass emits for
/// itself, but not for a cross-crate stub built by
/// [`Emitter::foreign_function_stub`], from a session that never walked
/// `function`'s defining crate at all). This makes the string identical
/// regardless of which session computes it: `Type::display`'s default
/// `DisplayKind::Diagnostics` renders every ADT by its bare name alone
/// (never krate-qualified), so in practice the only [`DisplayTarget`] field
/// that could vary the rendered text is `edition` -- and using the callee's
/// own crate's edition, rather than the caller's, is what keeps that fixed
/// too.
fn coarse_signature(db: &RootDatabase, function: hir::Function) -> String {
    let display_target = function.module(db).krate(db).to_display_target(db);
    let params = function.params_without_self(db);
    let mut signature = params.len().to_string();
    for param in &params {
        signature.push(':');
        signature.push_str(&param.ty().display(db, display_target).to_string());
    }
    signature
}

/// Walks `module`'s own declarations and impl-less child modules,
/// recursing into [`Module::children`]. `parent_symbol` is `Some` for
/// every module except the crate root (which has no name and is not
/// itself emitted as a symbol this task -- see [`extract`]'s doc comment);
/// `current_path` is `module`'s own crate-rooted semantic path (just the
/// crate name for the root).
fn walk_module(
    emitter: &mut Emitter<'_>,
    module: Module,
    parent_symbol: Option<SymbolId>,
    current_path: &str,
) -> Result<()> {
    let db = emitter.db;

    for declaration in module.declarations(db) {
        match declaration {
            // `Module`: child modules are walked through `Module::children`
            // below, not through `declarations`, so a module can carry its
            // own definition span/visibility lookup uniformly regardless of
            // whether `declarations` also happens to surface it.
            // `EnumVariant`: reached through `Enum::variants` while emitting
            // the owning enum, never as a direct module declaration.
            // `BuiltinType`: a reference to a built-in type (`i32`, `str`,
            // ...) that happens to be nameable from this scope, not a
            // symbol this crate defines.
            ModuleDef::Module(_) | ModuleDef::EnumVariant(_) | ModuleDef::BuiltinType(_) => {}
            ModuleDef::Function(function) => {
                emit_free_function(emitter, function, current_path, parent_symbol)?;
            }
            ModuleDef::Adt(Adt::Struct(structure)) => {
                emit_struct(emitter, structure, current_path, parent_symbol)?;
            }
            ModuleDef::Adt(Adt::Enum(enumeration)) => {
                emit_enum(emitter, enumeration, current_path, parent_symbol)?;
            }
            ModuleDef::Adt(Adt::Union(union)) => {
                emit_union(emitter, union, current_path, parent_symbol)?;
            }
            ModuleDef::Const(constant) => {
                emit_const(emitter, constant, current_path, parent_symbol)?;
            }
            ModuleDef::Static(statik) => {
                emit_static(emitter, statik, current_path, parent_symbol)?;
            }
            ModuleDef::Trait(trait_) => {
                emit_trait(emitter, trait_, current_path, parent_symbol)?;
            }
            ModuleDef::TypeAlias(type_alias) => {
                emit_type_alias(emitter, type_alias, current_path, parent_symbol)?;
            }
            ModuleDef::Macro(macro_) => {
                emit_macro(emitter, macro_, current_path, parent_symbol)?;
            }
        }
    }

    // `macro_rules!` macros without `#[macro_export]` are not surfaced by
    // `Module::declarations` (that only lists path-namespace items); they
    // live in the module's separate "legacy macro" (textual) scope
    // instead, per `fixtures/rust/declarative_macros`'s `call_helper!`.
    for macro_ in module.legacy_macros(db) {
        if !emitter.macros_by_def.contains_key(&macro_) {
            emit_macro(emitter, macro_, current_path, parent_symbol)?;
        }
    }

    for child in module.children(db) {
        let Some(name) = child.name(db) else {
            // Nameless child modules (block-expression scopes) are not
            // reachable through `Module::children` in practice, but skip
            // gracefully rather than assuming that invariant.
            continue;
        };
        let child_path = format!("{current_path}::{}", name.as_str());
        let visibility = child.visibility(db);
        let source_range = child.definition_source_range(db);
        let definition = definition_span(emitter, source_range.file_id, source_range.value)?;
        let child_symbol = emitter.push_symbol(NewSymbol {
            semantic_path: child_path.clone(),
            display_name: name.as_str().to_owned(),
            kind: SymbolKind::Module,
            visibility,
            definition,
            coarse_signature: "",
        })?;
        if let Some(parent) = parent_symbol {
            emitter.push_contains(parent, child_symbol, definition)?;
        }
        emitter
            .modules_by_def
            .insert(child, (child_symbol, child_path.clone()));
        walk_module(emitter, child, Some(child_symbol), &child_path)?;
    }

    Ok(())
}

fn emit_free_function(
    emitter: &mut Emitter<'_>,
    function: hir::Function,
    module_path: &str,
    parent: Option<SymbolId>,
) -> Result<()> {
    let db = emitter.db;
    let name = function.name(db);
    let semantic_path = format!("{module_path}::{}", name.as_str());
    let visibility = function.visibility(db);
    let definition = match function.source_with_range(db) {
        Some(src) => definition_span(emitter, src.file_id, src.value.0)?,
        None => None,
    };
    let coarse_signature = coarse_signature(db, function);
    let id = emitter.push_symbol(NewSymbol {
        semantic_path: semantic_path.clone(),
        display_name: name.as_str().to_owned(),
        kind: SymbolKind::Function,
        visibility,
        definition,
        coarse_signature: &coarse_signature,
    })?;
    if let Some(parent) = parent {
        emitter.push_contains(parent, id, definition)?;
    }
    emitter
        .functions_by_def
        .insert(function, (id, semantic_path));
    Ok(())
}

fn emit_struct(
    emitter: &mut Emitter<'_>,
    structure: hir::Struct,
    module_path: &str,
    parent: Option<SymbolId>,
) -> Result<()> {
    let db = emitter.db;
    let name = structure.name(db);
    let semantic_path = format!("{module_path}::{}", name.as_str());
    let visibility = structure.visibility(db);
    let definition = match structure.source_with_range(db) {
        Some(src) => definition_span(emitter, src.file_id, src.value.0)?,
        None => None,
    };
    let id = emitter.push_symbol(NewSymbol {
        semantic_path: semantic_path.clone(),
        display_name: name.as_str().to_owned(),
        kind: SymbolKind::Struct,
        visibility,
        definition,
        coarse_signature: "",
    })?;
    if let Some(parent) = parent {
        emitter.push_contains(parent, id, definition)?;
    }
    emitter
        .adt_paths
        .insert(Adt::Struct(structure), (id, semantic_path.clone()));
    for field in structure.fields(db) {
        emit_field(emitter, field, &semantic_path, id)?;
    }
    Ok(())
}

fn emit_union(
    emitter: &mut Emitter<'_>,
    union: hir::Union,
    module_path: &str,
    parent: Option<SymbolId>,
) -> Result<()> {
    let db = emitter.db;
    let name = union.name(db);
    let semantic_path = format!("{module_path}::{}", name.as_str());
    let visibility = union.visibility(db);
    let definition = match union.source_with_range(db) {
        Some(src) => definition_span(emitter, src.file_id, src.value.0)?,
        None => None,
    };
    let id = emitter.push_symbol(NewSymbol {
        semantic_path: semantic_path.clone(),
        display_name: name.as_str().to_owned(),
        kind: SymbolKind::Union,
        visibility,
        definition,
        coarse_signature: "",
    })?;
    if let Some(parent) = parent {
        emitter.push_contains(parent, id, definition)?;
    }
    emitter
        .adt_paths
        .insert(Adt::Union(union), (id, semantic_path.clone()));
    for field in union.fields(db) {
        emit_field(emitter, field, &semantic_path, id)?;
    }
    Ok(())
}

fn emit_enum(
    emitter: &mut Emitter<'_>,
    enumeration: hir::Enum,
    module_path: &str,
    parent: Option<SymbolId>,
) -> Result<()> {
    let db = emitter.db;
    let name = enumeration.name(db);
    let semantic_path = format!("{module_path}::{}", name.as_str());
    let visibility = enumeration.visibility(db);
    let definition = match enumeration.source_with_range(db) {
        Some(src) => definition_span(emitter, src.file_id, src.value.0)?,
        None => None,
    };
    let id = emitter.push_symbol(NewSymbol {
        semantic_path: semantic_path.clone(),
        display_name: name.as_str().to_owned(),
        kind: SymbolKind::Enum,
        visibility,
        definition,
        coarse_signature: "",
    })?;
    if let Some(parent) = parent {
        emitter.push_contains(parent, id, definition)?;
    }
    emitter
        .adt_paths
        .insert(Adt::Enum(enumeration), (id, semantic_path.clone()));
    for variant in enumeration.variants(db) {
        emit_variant(emitter, variant, &semantic_path, id)?;
    }
    Ok(())
}

fn emit_variant(
    emitter: &mut Emitter<'_>,
    variant: hir::EnumVariant,
    enum_path: &str,
    enum_symbol: SymbolId,
) -> Result<()> {
    let db = emitter.db;
    let name = variant.name(db);
    let semantic_path = format!("{enum_path}::{}", name.as_str());
    let visibility = variant.visibility(db);
    let definition = match variant.source_with_range(db) {
        Some(src) => definition_span(emitter, src.file_id, src.value.0)?,
        None => None,
    };
    let id = emitter.push_symbol(NewSymbol {
        semantic_path: semantic_path.clone(),
        display_name: name.as_str().to_owned(),
        kind: SymbolKind::EnumVariant,
        visibility,
        definition,
        coarse_signature: "",
    })?;
    emitter.push_contains(enum_symbol, id, definition)?;
    for field in variant.fields(db) {
        emit_field(emitter, field, &semantic_path, id)?;
    }
    Ok(())
}

fn emit_field(
    emitter: &mut Emitter<'_>,
    field: hir::Field,
    parent_path: &str,
    parent_symbol: SymbolId,
) -> Result<()> {
    let db = emitter.db;
    let name = field.name(db);
    let semantic_path = format!("{parent_path}::{}", name.as_str());
    let visibility = field.visibility(db);
    let definition = match field.source_with_range(db) {
        Some(src) => definition_span(emitter, src.file_id, src.value.0)?,
        None => None,
    };
    let id = emitter.push_symbol(NewSymbol {
        semantic_path,
        display_name: name.as_str().to_owned(),
        kind: SymbolKind::Field,
        visibility,
        definition,
        coarse_signature: "",
    })?;
    emitter.push_contains(parent_symbol, id, definition)?;
    Ok(())
}

fn emit_const(
    emitter: &mut Emitter<'_>,
    constant: hir::Const,
    module_path: &str,
    parent: Option<SymbolId>,
) -> Result<()> {
    let db = emitter.db;
    // Unnamed consts (`const _: () = { ... };`) have no path to assign and
    // are skipped; their contents (e.g. a nested impl block) are still
    // reachable and emitted through `hir::Impl::all_in_crate`.
    let Some(name) = constant.name(db) else {
        return Ok(());
    };
    let semantic_path = format!("{module_path}::{}", name.as_str());
    let visibility = constant.visibility(db);
    let definition = match constant.source_with_range(db) {
        Some(src) => definition_span(emitter, src.file_id, src.value.0)?,
        None => None,
    };
    let id = emitter.push_symbol(NewSymbol {
        semantic_path: semantic_path.clone(),
        display_name: name.as_str().to_owned(),
        kind: SymbolKind::Variable,
        visibility,
        definition,
        coarse_signature: "",
    })?;
    if let Some(parent) = parent {
        emitter.push_contains(parent, id, definition)?;
    }
    emitter.consts_by_def.insert(constant, (id, semantic_path));
    Ok(())
}

fn emit_static(
    emitter: &mut Emitter<'_>,
    statik: hir::Static,
    module_path: &str,
    parent: Option<SymbolId>,
) -> Result<()> {
    let db = emitter.db;
    let name = statik.name(db);
    let semantic_path = format!("{module_path}::{}", name.as_str());
    let visibility = statik.visibility(db);
    let definition = match statik.source_with_range(db) {
        Some(src) => definition_span(emitter, src.file_id, src.value.0)?,
        None => None,
    };
    let id = emitter.push_symbol(NewSymbol {
        semantic_path: semantic_path.clone(),
        display_name: name.as_str().to_owned(),
        kind: SymbolKind::Variable,
        visibility,
        definition,
        coarse_signature: "",
    })?;
    if let Some(parent) = parent {
        emitter.push_contains(parent, id, definition)?;
    }
    emitter.statics_by_def.insert(statik, (id, semantic_path));
    Ok(())
}

fn emit_trait(
    emitter: &mut Emitter<'_>,
    trait_: hir::Trait,
    module_path: &str,
    parent: Option<SymbolId>,
) -> Result<()> {
    let db = emitter.db;
    let name = trait_.name(db);
    let semantic_path = format!("{module_path}::{}", name.as_str());
    let visibility = trait_.visibility(db);
    let definition = match trait_.source_with_range(db) {
        Some(src) => definition_span(emitter, src.file_id, src.value.0)?,
        None => None,
    };
    let id = emitter.push_symbol(NewSymbol {
        semantic_path: semantic_path.clone(),
        display_name: name.as_str().to_owned(),
        kind: SymbolKind::Trait,
        visibility,
        definition,
        coarse_signature: "",
    })?;
    if let Some(parent) = parent {
        emitter.push_contains(parent, id, definition)?;
    }
    emitter.trait_paths.insert(trait_, (id, semantic_path));
    Ok(())
}

fn emit_type_alias(
    emitter: &mut Emitter<'_>,
    type_alias: hir::TypeAlias,
    module_path: &str,
    parent: Option<SymbolId>,
) -> Result<()> {
    let db = emitter.db;
    let name = type_alias.name(db);
    let semantic_path = format!("{module_path}::{}", name.as_str());
    let visibility = type_alias.visibility(db);
    let definition = match type_alias.source_with_range(db) {
        Some(src) => definition_span(emitter, src.file_id, src.value.0)?,
        None => None,
    };
    let id = emitter.push_symbol(NewSymbol {
        semantic_path: semantic_path.clone(),
        display_name: name.as_str().to_owned(),
        kind: SymbolKind::TypeAlias,
        visibility,
        definition,
        coarse_signature: "",
    })?;
    if let Some(parent) = parent {
        emitter.push_contains(parent, id, definition)?;
    }
    emitter
        .type_aliases_by_def
        .insert(type_alias, (id, semantic_path));
    Ok(())
}

fn emit_macro(
    emitter: &mut Emitter<'_>,
    macro_: hir::Macro,
    module_path: &str,
    parent: Option<SymbolId>,
) -> Result<()> {
    let db = emitter.db;
    let name = macro_.name(db);
    let semantic_path = format!("{module_path}::{}", name.as_str());
    let visibility = macro_.visibility(db);
    let definition = match macro_.source_with_range(db) {
        Some(src) => definition_span(emitter, src.file_id, src.value.0)?,
        None => None,
    };
    let id = emitter.push_symbol(NewSymbol {
        semantic_path: semantic_path.clone(),
        display_name: name.as_str().to_owned(),
        kind: SymbolKind::Macro,
        visibility,
        definition,
        coarse_signature: "",
    })?;
    if let Some(parent) = parent {
        emitter.push_contains(parent, id, definition)?;
    }
    emitter.macros_by_def.insert(macro_, (id, semantic_path));
    Ok(())
}

/// Emits every associated item declared directly on `trait_` (methods,
/// associated consts, associated type aliases) as `"Trait::member"`, with a
/// `contains` edge from the trait's own symbol. Mirrors [`emit_impl`]'s
/// per-kind handling, but the trait's own items typically have no body
/// (`definition` is `None` for a method with no default body).
fn emit_trait_items(emitter: &mut Emitter<'_>, trait_: hir::Trait) -> Result<()> {
    let db = emitter.db;
    let Some(&(trait_symbol, ref trait_path)) = emitter.trait_paths.get(&trait_) else {
        // The trait's own bare symbol should always have been emitted by
        // `emit_trait` during the module walk; skip gracefully rather than
        // failing the whole extraction if that invariant is ever violated.
        return Ok(());
    };
    let trait_path = trait_path.clone();

    for item in trait_.items(db) {
        match item {
            AssocItem::Function(function) => {
                let name = function.name(db);
                // Every function declared directly on a trait is a "trait
                // method" per docs/semantic-model.md's symbol-kind table,
                // regardless of whether it takes `self`
                // (`fixtures/rust/procedural_macros` asserts `method` for
                // the self-less `fn answer() -> u32`); `Function` is
                // reserved for free, module-level functions.
                let kind = SymbolKind::Method;
                let semantic_path = format!("{trait_path}::{}", name.as_str());
                let visibility = function.visibility(db);
                let definition = match function.source_with_range(db) {
                    Some(src) => definition_span(emitter, src.file_id, src.value.0)?,
                    None => None,
                };
                let coarse_signature = coarse_signature(db, function);
                let id = emitter.push_symbol(NewSymbol {
                    semantic_path: semantic_path.clone(),
                    display_name: name.as_str().to_owned(),
                    kind,
                    visibility,
                    definition,
                    coarse_signature: &coarse_signature,
                })?;
                emitter.push_contains(trait_symbol, id, definition)?;
                emitter
                    .functions_by_def
                    .insert(function, (id, semantic_path));
            }
            AssocItem::Const(constant) => {
                let Some(name) = constant.name(db) else {
                    continue;
                };
                let semantic_path = format!("{trait_path}::{}", name.as_str());
                let visibility = constant.visibility(db);
                let definition = match constant.source_with_range(db) {
                    Some(src) => definition_span(emitter, src.file_id, src.value.0)?,
                    None => None,
                };
                let id = emitter.push_symbol(NewSymbol {
                    semantic_path: semantic_path.clone(),
                    display_name: name.as_str().to_owned(),
                    kind: SymbolKind::Variable,
                    visibility,
                    definition,
                    coarse_signature: "",
                })?;
                emitter.push_contains(trait_symbol, id, definition)?;
                emitter.consts_by_def.insert(constant, (id, semantic_path));
            }
            AssocItem::TypeAlias(type_alias) => {
                let name = type_alias.name(db);
                let semantic_path = format!("{trait_path}::{}", name.as_str());
                let visibility = type_alias.visibility(db);
                let definition = match type_alias.source_with_range(db) {
                    Some(src) => definition_span(emitter, src.file_id, src.value.0)?,
                    None => None,
                };
                let id = emitter.push_symbol(NewSymbol {
                    semantic_path: semantic_path.clone(),
                    display_name: name.as_str().to_owned(),
                    kind: SymbolKind::TypeAlias,
                    visibility,
                    definition,
                    coarse_signature: "",
                })?;
                emitter.push_contains(trait_symbol, id, definition)?;
                emitter
                    .type_aliases_by_def
                    .insert(type_alias, (id, semantic_path));
            }
        }
    }
    Ok(())
}

/// Whether `cfg`, if present, can only ever evaluate to `true` when `test`
/// is enabled -- i.e. the item it is attached to cannot exist in a build
/// that disables `cfg(test)` (plan/codekb.md item 28). Deliberately
/// stricter than `ra_ap_ide`'s own IDE-facing `has_cfg_test` heuristic
/// (which treats `any(test, ...)` the same as `all(test, ...)`, fine for a
/// gutter icon but wrong here): `any(test, feature = "x")` does NOT require
/// `test` (a build with `feature = "x"` set and `test` disabled still
/// satisfies it), so treating it as test-gated would wrongly make a real,
/// possibly-reachable candidate disappear from a call site's `May` set --
/// exactly the kind of unsound narrowing docs/semantic-model.md's
/// modality contract forbids. `Not` and any bare `KeyValue` atom are
/// conservatively `false` (never test-gated) for the same reason: erring
/// toward *not* excluding a candidate is the safe direction.
fn cfg_requires_test(cfg: Option<&CfgExpr>) -> bool {
    fn requires_test(expr: &CfgExpr) -> bool {
        match expr {
            CfgExpr::Atom(CfgAtom::Flag(flag)) => flag.as_str() == "test",
            CfgExpr::Atom(CfgAtom::KeyValue { .. }) | CfgExpr::Invalid | CfgExpr::Not(_) => false,
            // `all(a, b, ..)` cannot be true unless every conjunct is, so it
            // already requires test as soon as ANY conjunct does.
            CfgExpr::All(exprs) => exprs.iter().any(requires_test),
            // `any(a, b, ..)` can be true through a disjunct that does not
            // require test, so it only requires test when EVERY disjunct
            // does (and there is at least one).
            CfgExpr::Any(exprs) => !exprs.is_empty() && exprs.iter().all(requires_test),
        }
    }
    cfg.is_some_and(requires_test)
}

/// Whether `imp` can only exist in a build with `cfg(test)` enabled: either
/// the impl block itself, or a module lexically containing it (walking
/// `hir::Module::parent` up to the crate root), carries a `#[cfg(...)]`
/// attribute [`cfg_requires_test`] recognizes (plan/codekb.md item 28).
///
/// Every Rust build context this worker indexes evaluates `cfg(test)` as
/// enabled (`crate::workspace::load_workspace`), so such an impl's own
/// associated items are still real symbols in this snapshot with their own
/// facts -- they are simply unreachable from any binary built without
/// `--cfg test`. Candidate-set construction must not offer them as
/// dyn-dispatch targets for a call site reachable from non-test code; see
/// this function's two call sites, [`emit_impl`] (marks the items
/// themselves with `RelationKind::TestGated`) and `body::emit_trait_object_call`
/// (excludes them from a same-crate trait-object candidate set).
pub(crate) fn impl_is_test_gated(db: &RootDatabase, imp: hir::Impl) -> bool {
    if cfg_requires_test(imp.attrs(db).cfgs(db)) {
        return true;
    }
    let mut module = Some(imp.module(db));
    while let Some(m) = module {
        if cfg_requires_test(m.attrs(db).cfgs(db)) {
            return true;
        }
        module = m.parent(db);
    }
    false
}

/// Emits every associated item of `imp` as `"Type::member"` (matching
/// `fixtures/rust/inherent_impls/expected/facts.toml`'s convention: impl
/// members are addressed through their self type, not through the
/// anonymous impl block), with a `contains` edge from the self type's own
/// symbol when it is a local `Adt` this crate already emitted a symbol for.
///
/// An impl on a type this crate did not itself declare (a foreign type, or
/// a generic/non-ADT self type such as in a blanket impl) still has its
/// members emitted -- they are this crate's own source-level items -- but
/// without a `contains` subject, using the self type's rendered display
/// text as the path prefix instead.
fn emit_impl(emitter: &mut Emitter<'_>, imp: hir::Impl) -> Result<()> {
    let db = emitter.db;
    let test_gated = impl_is_test_gated(db, imp);
    let trait_ = imp.trait_(db);
    let impl_definition = match imp.source_with_range(db) {
        Some(src) => definition_span(emitter, src.file_id, src.value.0)?,
        None => None,
    };

    let (subject_symbol, subject_path) = impl_subject(emitter, imp, trait_, impl_definition)?;

    // `trait_symbol_or_stub` (not a bare `trait_paths` lookup): a trait
    // defined in ANOTHER crate still gets an `implements` edge, against a
    // declaration-only stub normalization unifies with the defining
    // crate's own trait symbol. Before this fallback, a cross-crate trait
    // impl emitted no `implements`/`overrides` at all, so hierarchy
    // queries missed it and merge-time widening could not add it to any
    // dyn call's candidate set (dogfooding finding 2026-08-10, plan item
    // 1's labeling pass: `CliUpdateRunner` implements `codekb_mcp`'s
    // `UpdateRunner`, and the daemon's dyn update call had no production
    // candidate).
    if let (Some(subject_symbol), Some(trait_)) = (subject_symbol, trait_)
        && let Some(trait_symbol) = emitter.trait_symbol_or_stub(trait_)?
    {
        emitter.push_relation(
            subject_symbol,
            RelationKind::Implements,
            trait_symbol,
            impl_definition,
        )?;
    }

    for item in imp.items(db) {
        match item {
            AssocItem::Function(function) => {
                emit_impl_function(
                    emitter,
                    function,
                    trait_,
                    subject_symbol,
                    &subject_path,
                    test_gated,
                )?;
            }
            AssocItem::Const(constant) => {
                emit_impl_const(emitter, constant, subject_symbol, &subject_path, test_gated)?;
            }
            AssocItem::TypeAlias(type_alias) => {
                emit_impl_type_alias(
                    emitter,
                    type_alias,
                    subject_symbol,
                    &subject_path,
                    test_gated,
                )?;
            }
        }
    }
    Ok(())
}

/// Determines the `(subject symbol, subject path)` pair impl members are
/// addressed through and `implements` is recorded against: the self
/// type's own symbol when it is a locally declared `Adt`; else, for a
/// trait impl (blanket impl over a generic parameter, or an impl on a
/// foreign type), a freshly synthesized anonymous `{impl#N}` symbol
/// (rustc's own def-path convention, per docs/semantic-model.md's
/// `implements` contract: "Blanket impls store the impl symbol"), numbered
/// per enclosing module; else (an inherent impl on a foreign type) no
/// subject at all -- members are still emitted, addressed through the
/// foreign type's display text, but with no `contains`/`implements`
/// subject.
fn impl_subject(
    emitter: &mut Emitter<'_>,
    imp: hir::Impl,
    trait_: Option<hir::Trait>,
    impl_definition: Option<SourceSpan>,
) -> Result<(Option<SymbolId>, String)> {
    let db = emitter.db;
    let self_ty = imp.self_ty(db);
    let local_adt = self_ty.as_adt().and_then(|adt| {
        emitter
            .adt_paths
            .get(&adt)
            .map(|(id, path)| (*id, path.clone()))
    });

    if let Some((type_symbol, type_path)) = local_adt {
        return Ok((Some(type_symbol), type_path));
    }
    if trait_.is_none() {
        let type_path = self_ty.display(db, emitter.display_target).to_string();
        return Ok((None, type_path));
    }

    let module_path = emitter
        .module_symbol(imp.module(db))
        .map_or_else(|| emitter.crate_name.clone(), |(_, path)| path.to_owned());
    let name = emitter.next_anonymous_impl_name(&module_path)?;
    let anon_path = format!("{module_path}::{name}");
    let id = emitter.push_symbol(NewSymbol {
        semantic_path: anon_path.clone(),
        display_name: name,
        kind: SymbolKind::Impl,
        visibility: HirVisibility::Public,
        definition: impl_definition,
        coarse_signature: "",
    })?;
    Ok((Some(id), anon_path))
}

fn emit_impl_function(
    emitter: &mut Emitter<'_>,
    function: hir::Function,
    trait_: Option<hir::Trait>,
    subject_symbol: Option<SymbolId>,
    subject_path: &str,
    test_gated: bool,
) -> Result<()> {
    let db = emitter.db;
    let name = function.name(db);
    // Every function declared inside an impl block is an inherent/trait
    // method per docs/semantic-model.md's symbol-kind table, regardless of
    // whether it takes `self` (matching `emit_trait_items`'s identical
    // convention for a trait's own declared methods).
    let kind = SymbolKind::Method;
    let semantic_path = format!("{subject_path}::{}", name.as_str());
    let visibility = function.visibility(db);
    let own_definition = match function.source_with_range(db) {
        Some(src) => definition_span(emitter, src.file_id, src.value.0)?,
        None => None,
    };
    let definition =
        own_definition.or_else(|| subject_symbol.and_then(|s| emitter.symbol_definition(s)));
    let coarse_signature = coarse_signature(db, function);
    let id = emitter.push_symbol(NewSymbol {
        semantic_path: semantic_path.clone(),
        display_name: name.as_str().to_owned(),
        kind,
        visibility,
        definition,
        coarse_signature: &coarse_signature,
    })?;
    if let Some(subject_symbol) = subject_symbol {
        emitter.push_contains(subject_symbol, id, definition)?;
    }
    emitter.push_relation(emitter.crate_symbol, RelationKind::Defines, id, definition)?;
    if test_gated {
        emitter.push_relation(
            emitter.crate_symbol,
            RelationKind::TestGated,
            id,
            definition,
        )?;
    }
    // `foreign_function_stub` (which consults `functions_by_def` first):
    // an impl of a foreign crate's trait still gets its `overrides` edge,
    // against a stub normalization unifies with the defining crate's own
    // trait-method symbol -- the edge merge-time widening's transitive
    // overrides closure needs to surface this impl as a candidate for
    // cross-crate dyn dispatch (see `emit_impl`'s matching comment).
    if let Some(trait_) = trait_
        && let Some(trait_method) = trait_.function(db, name)
        && let Some(trait_method_symbol) = emitter.foreign_function_stub(trait_method)?
    {
        emitter.push_relation(id, RelationKind::Overrides, trait_method_symbol, definition)?;
    }
    emitter
        .functions_by_def
        .insert(function, (id, semantic_path));
    Ok(())
}

fn emit_impl_const(
    emitter: &mut Emitter<'_>,
    constant: hir::Const,
    subject_symbol: Option<SymbolId>,
    subject_path: &str,
    test_gated: bool,
) -> Result<()> {
    let db = emitter.db;
    let Some(name) = constant.name(db) else {
        return Ok(());
    };
    let semantic_path = format!("{subject_path}::{}", name.as_str());
    let visibility = constant.visibility(db);
    let own_definition = match constant.source_with_range(db) {
        Some(src) => definition_span(emitter, src.file_id, src.value.0)?,
        None => None,
    };
    let definition =
        own_definition.or_else(|| subject_symbol.and_then(|s| emitter.symbol_definition(s)));
    let id = emitter.push_symbol(NewSymbol {
        semantic_path: semantic_path.clone(),
        display_name: name.as_str().to_owned(),
        kind: SymbolKind::Variable,
        visibility,
        definition,
        coarse_signature: "",
    })?;
    if let Some(subject_symbol) = subject_symbol {
        emitter.push_contains(subject_symbol, id, definition)?;
    }
    emitter.push_relation(emitter.crate_symbol, RelationKind::Defines, id, definition)?;
    if test_gated {
        emitter.push_relation(
            emitter.crate_symbol,
            RelationKind::TestGated,
            id,
            definition,
        )?;
    }
    emitter.consts_by_def.insert(constant, (id, semantic_path));
    Ok(())
}

fn emit_impl_type_alias(
    emitter: &mut Emitter<'_>,
    type_alias: hir::TypeAlias,
    subject_symbol: Option<SymbolId>,
    subject_path: &str,
    test_gated: bool,
) -> Result<()> {
    let db = emitter.db;
    let name = type_alias.name(db);
    let semantic_path = format!("{subject_path}::{}", name.as_str());
    let visibility = type_alias.visibility(db);
    let own_definition = match type_alias.source_with_range(db) {
        Some(src) => definition_span(emitter, src.file_id, src.value.0)?,
        None => None,
    };
    let definition =
        own_definition.or_else(|| subject_symbol.and_then(|s| emitter.symbol_definition(s)));
    let id = emitter.push_symbol(NewSymbol {
        semantic_path: semantic_path.clone(),
        display_name: name.as_str().to_owned(),
        kind: SymbolKind::TypeAlias,
        visibility,
        definition,
        coarse_signature: "",
    })?;
    if let Some(subject_symbol) = subject_symbol {
        emitter.push_contains(subject_symbol, id, definition)?;
    }
    emitter.push_relation(emitter.crate_symbol, RelationKind::Defines, id, definition)?;
    if test_gated {
        emitter.push_relation(
            emitter.crate_symbol,
            RelationKind::TestGated,
            id,
            definition,
        )?;
    }
    emitter
        .type_aliases_by_def
        .insert(type_alias, (id, semantic_path));
    Ok(())
}
