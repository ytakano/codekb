//! Walks one rust-analyzer crate instance's module tree and emits
//! definitions (plan/codekb.md Phase 4: "Enumerate modules and items. Emit
//! definitions."). Resolution, calls, and trait/impl relations beyond bare
//! `contains` are out of scope for this task; see the module doc comment
//! on [`extract`] for the exact fact set produced.

use std::collections::HashMap;

use anyhow::{Context as _, Result, anyhow};
use ra_ap_hir::{
    self as hir, Adt, AssocItem, DisplayTarget, HasSource, HasVisibility, HirDisplay, HirFileId,
    Module, ModuleDef, Visibility as HirVisibility,
};
use ra_ap_ide_db::RootDatabase;
use ra_ap_paths::{AbsPath, Utf8Path};
use ra_ap_vfs::{FileId as VfsFileId, Vfs};
use text_size::TextRange;

use codekb_schema::{
    BuildContextId, Evidence, EvidenceId, FactBatch, FactOrigin, FileFact, FileId, Language,
    RelationFact, RelationKind, SCHEMA_VERSION, SemanticAuthority, SourceSpan, StableSymbolKey,
    SymbolFact, SymbolId, SymbolKind, Visibility as SchemaVisibility,
};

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

/// Extracts every definition-level fact this task is responsible for from
/// `krate`, as one [`FactBatch`].
///
/// Emits: module symbols (nested, crate-root excluded since it has no
/// name and this task defines no `Crate`-kind symbol), structs/enums/
/// unions with their fields/variants, free functions, associated items of
/// every impl block in the crate (methods, associated consts, associated
/// type aliases), traits, type aliases, consts/statics, and macros --
/// each with a `contains` edge from its lexical or (for impl members) type
/// parent. Every symbol and relation carries its own
/// [`codekb_schema::Evidence`] record (origin `rust_analyzer`, authority
/// `compiler_resolved`).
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
        crate_name,
        display_target,
        build_context,
        next_symbol: 0,
        next_evidence: 0,
        next_file: 0,
        file_ids: HashMap::new(),
        files: Vec::new(),
        symbols: Vec::new(),
        relations: Vec::new(),
        evidence: Vec::new(),
        adt_paths: HashMap::new(),
    };

    // `Type`-related HIR operations (`Type::display`, `Type::as_adt`, used
    // by impl-member path resolution) require rust-analyzer's next-trait-
    // solver database to be attached to a thread-local for the duration of
    // the call, or they panic (`attach_db`'s own doc comment: "Try to use
    // attached db, but not db is attached"). Wrapping the whole walk in one
    // `attach_db` call, rather than sprinkling it around each `Type` call
    // site, keeps that requirement satisfied everywhere without coupling
    // every helper function to remembering it individually.
    hir::attach_db(db, || -> Result<()> {
        let crate_name = emitter.crate_name.clone();
        let root_module = krate.root_module(db);
        walk_module(&mut emitter, root_module, None, &crate_name)?;
        for imp in hir::Impl::all_in_crate(db, krate) {
            emit_impl(&mut emitter, imp)?;
        }
        Ok(())
    })?;

    Ok(FactBatch {
        files: emitter.files,
        types: Vec::new(),
        symbols: emitter.symbols,
        relations: emitter.relations,
        call_sites: Vec::new(),
        call_targets: Vec::new(),
        evidence: emitter.evidence,
    })
}

/// Accumulates the batch's tables and the snapshot-local id counters while
/// [`extract`]'s module walk runs.
struct Emitter<'a> {
    db: &'a RootDatabase,
    vfs: &'a Vfs,
    workspace_root: &'a AbsPath,
    crate_name: String,
    display_target: DisplayTarget,
    build_context: BuildContextId,
    next_symbol: u32,
    next_evidence: u64,
    next_file: u32,
    file_ids: HashMap<VfsFileId, FileId>,
    files: Vec<FileFact>,
    symbols: Vec<SymbolFact>,
    relations: Vec<RelationFact>,
    evidence: Vec<Evidence>,
    /// Maps a local `Adt` to the `(SymbolId, semantic_path)` [`walk_module`]
    /// already recorded for it, so the impl pass (which runs after the
    /// whole module tree has been walked, via [`hir::Impl::all_in_crate`])
    /// can build `"Type::method"` paths and `contains` edges regardless of
    /// which module declares the impl relative to the type.
    adt_paths: HashMap<Adt, (SymbolId, String)>,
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

    /// Returns the [`FileId`] already interned for `vfs_file_id`, or
    /// interns it (recording a repository-relative path when the file
    /// lives under the workspace root, else its absolute path).
    fn intern_file(&mut self, vfs_file_id: VfsFileId) -> Result<FileId> {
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

    fn push_evidence(&mut self, source_span: Option<SourceSpan>) -> Result<EvidenceId> {
        let id = self.alloc_evidence()?;
        self.evidence.push(Evidence {
            id,
            source_span,
            expansion_span: None,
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
        let evidence = self.push_evidence(evidence_span)?;
        self.relations.push(RelationFact {
            subject,
            kind: RelationKind::Contains,
            object,
            build_context: self.build_context,
            evidence,
        });
        Ok(())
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
fn coarse_signature(emitter: &Emitter<'_>, function: hir::Function) -> String {
    let params = function.params_without_self(emitter.db);
    let mut signature = params.len().to_string();
    for param in &params {
        signature.push(':');
        signature.push_str(
            &param
                .ty()
                .display(emitter.db, emitter.display_target)
                .to_string(),
        );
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
    let coarse_signature = coarse_signature(emitter, function);
    let id = emitter.push_symbol(NewSymbol {
        semantic_path,
        display_name: name.as_str().to_owned(),
        kind: SymbolKind::Function,
        visibility,
        definition,
        coarse_signature: &coarse_signature,
    })?;
    if let Some(parent) = parent {
        emitter.push_contains(parent, id, definition)?;
    }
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
        semantic_path,
        display_name: name.as_str().to_owned(),
        kind: SymbolKind::Variable,
        visibility,
        definition,
        coarse_signature: "",
    })?;
    if let Some(parent) = parent {
        emitter.push_contains(parent, id, definition)?;
    }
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
        semantic_path,
        display_name: name.as_str().to_owned(),
        kind: SymbolKind::Variable,
        visibility,
        definition,
        coarse_signature: "",
    })?;
    if let Some(parent) = parent {
        emitter.push_contains(parent, id, definition)?;
    }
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
        semantic_path,
        display_name: name.as_str().to_owned(),
        kind: SymbolKind::Trait,
        visibility,
        definition,
        coarse_signature: "",
    })?;
    if let Some(parent) = parent {
        emitter.push_contains(parent, id, definition)?;
    }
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
        semantic_path,
        display_name: name.as_str().to_owned(),
        kind: SymbolKind::TypeAlias,
        visibility,
        definition,
        coarse_signature: "",
    })?;
    if let Some(parent) = parent {
        emitter.push_contains(parent, id, definition)?;
    }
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
        semantic_path,
        display_name: name.as_str().to_owned(),
        kind: SymbolKind::Macro,
        visibility,
        definition,
        coarse_signature: "",
    })?;
    if let Some(parent) = parent {
        emitter.push_contains(parent, id, definition)?;
    }
    Ok(())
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
    let self_ty = imp.self_ty(db);
    let (type_symbol, type_path) = match self_ty.as_adt().and_then(|adt| {
        emitter
            .adt_paths
            .get(&adt)
            .map(|(id, path)| (Some(*id), path.clone()))
    }) {
        Some(found) => found,
        None => (
            None,
            self_ty.display(db, emitter.display_target).to_string(),
        ),
    };

    for item in imp.items(db) {
        match item {
            AssocItem::Function(function) => {
                let name = function.name(db);
                let kind = if function.has_self_param(db) {
                    SymbolKind::Method
                } else {
                    SymbolKind::Function
                };
                let semantic_path = format!("{type_path}::{}", name.as_str());
                let visibility = function.visibility(db);
                let definition = match function.source_with_range(db) {
                    Some(src) => definition_span(emitter, src.file_id, src.value.0)?,
                    None => None,
                };
                let coarse_signature = coarse_signature(emitter, function);
                let id = emitter.push_symbol(NewSymbol {
                    semantic_path,
                    display_name: name.as_str().to_owned(),
                    kind,
                    visibility,
                    definition,
                    coarse_signature: &coarse_signature,
                })?;
                if let Some(type_symbol) = type_symbol {
                    emitter.push_contains(type_symbol, id, definition)?;
                }
            }
            AssocItem::Const(constant) => {
                let Some(name) = constant.name(db) else {
                    continue;
                };
                let semantic_path = format!("{type_path}::{}", name.as_str());
                let visibility = constant.visibility(db);
                let definition = match constant.source_with_range(db) {
                    Some(src) => definition_span(emitter, src.file_id, src.value.0)?,
                    None => None,
                };
                let id = emitter.push_symbol(NewSymbol {
                    semantic_path,
                    display_name: name.as_str().to_owned(),
                    kind: SymbolKind::Variable,
                    visibility,
                    definition,
                    coarse_signature: "",
                })?;
                if let Some(type_symbol) = type_symbol {
                    emitter.push_contains(type_symbol, id, definition)?;
                }
            }
            AssocItem::TypeAlias(type_alias) => {
                let name = type_alias.name(db);
                let semantic_path = format!("{type_path}::{}", name.as_str());
                let visibility = type_alias.visibility(db);
                let definition = match type_alias.source_with_range(db) {
                    Some(src) => definition_span(emitter, src.file_id, src.value.0)?,
                    None => None,
                };
                let id = emitter.push_symbol(NewSymbol {
                    semantic_path,
                    display_name: name.as_str().to_owned(),
                    kind: SymbolKind::TypeAlias,
                    visibility,
                    definition,
                    coarse_signature: "",
                })?;
                if let Some(type_symbol) = type_symbol {
                    emitter.push_contains(type_symbol, id, definition)?;
                }
            }
        }
    }
    Ok(())
}
