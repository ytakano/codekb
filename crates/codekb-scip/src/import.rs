//! Parsing and importing a SCIP index (`plan/codekb.md` Phase 2: "Import
//! SCIP symbols, definitions, references, and implementation relations";
//! section 4: SCIP is a navigation bootstrap, its schema less rich than
//! codekb's own).
//!
//! # Mapping overview
//!
//! * Only documents whose `language` maps to [`Language::Cxx`] or
//!   [`Language::Rust`] (case-insensitively "cpp"/"c++"/"cxx" or "rust")
//!   are imported; everything else is counted in
//!   [`ScipImport::skipped_documents`].
//! * Every distinct SCIP symbol string reachable from an occurrence, a
//!   `document.symbols` entry, or a relationship target becomes exactly one
//!   [`SymbolFact`], via [`crate::key::decode_symbol`] for its stable key
//!   and [`crate::kind::map_kind`] for its [`SymbolKind`].
//! * Every resolvable document also gets one `File`-kind [`SymbolFact`]
//!   (`docs/semantic-model.md` section 4.1); a document whose
//!   [`FileResolver`] returns `None` contributes no `File` symbol and no
//!   `Defines`/`References` file edges, and counts toward
//!   [`ScipImport::unresolved_files`].
//! * A `Definition`-role occurrence produces the symbol's `definition`
//!   span and a `Defines` edge from its file; every other occurrence
//!   produces a `References` edge from its file. SCIP occurrences carry no
//!   enclosing symbol, so file-level reference edges are the honest
//!   granularity for a navigation bootstrap -- edges are deduplicated per
//!   `(file, symbol)` pair, not one fact per occurrence.
//! * `SymbolInformation.relationships` with `is_implementation` produce an
//!   `Implements` edge and `is_reference` a symbol-to-symbol `References`
//!   edge; their target symbols get a (possibly definition-less)
//!   [`SymbolFact`] even if never otherwise seen.
//! * Visibility is always [`Visibility::Public`]: SCIP does not model it.
//!
//! # Determinism
//!
//! Documents and their occurrences are visited in index order, but every
//! fact-producing collection (symbol metadata, definition spans,
//! defines/references edges) is gathered into a `BTreeMap`/`BTreeSet`
//! keyed by symbol string (or `(FileId, symbol string)`) before facts are
//! emitted, so the output for a given input index is independent of
//! incidental iteration order and identical across repeated imports.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use codekb_schema::{
    BuildContextId, Evidence, EvidenceId, FactBatch, FactOrigin, FileFact, FileId, Language,
    RelationFact, RelationKind, SCHEMA_VERSION, SemanticAuthority, SourceSpan, StableSymbolKey,
    SymbolFact, SymbolId, SymbolKind, Visibility,
};
use protobuf::{Enum, Message};
use scip::types::symbol_information::Kind as ScipKind;
use scip::types::{Document, Index, SymbolInformation, SymbolRole};

use crate::error::ScipError;
use crate::key::{decode_symbol, lower_128_bits_of_sha256};
use crate::kind::map_kind;
use crate::resolver::FileResolver;
use crate::span::span_from_range;

/// Maps a SCIP `Document.language` string to the codekb [`Language`] it
/// corresponds to, matched case-insensitively against the common spellings
/// SCIP indexers use. Anything else is out of scope for this bootstrap
/// importer.
fn map_document_language(raw: &str) -> Option<Language> {
    match raw.to_ascii_lowercase().as_str() {
        "cpp" | "c++" | "cxx" => Some(Language::Cxx),
        "rust" => Some(Language::Rust),
        _ => None,
    }
}

/// A parsed SCIP index, grouped by the codekb [`Language`] each document
/// maps to.
///
/// Constructing a [`ScipIndex`] (via [`load_index`] or [`from_index`]) does
/// no snapshot I/O; [`ScipIndex::import`] is the only place that calls into
/// a [`FileResolver`].
#[derive(Debug, Clone, PartialEq)]
pub struct ScipIndex {
    tool_name: String,
    tool_version: String,
    cxx_documents: Vec<Document>,
    rust_documents: Vec<Document>,
    skipped_documents: usize,
}

impl ScipIndex {
    /// Every [`Language`] this index has at least one document for, in a
    /// fixed order (C++ before Rust).
    #[must_use]
    pub fn languages(&self) -> Vec<Language> {
        let mut out = Vec::new();
        if !self.cxx_documents.is_empty() {
            out.push(Language::Cxx);
        }
        if !self.rust_documents.is_empty() {
            out.push(Language::Rust);
        }
        out
    }

    /// The indexer identity (`"name version"`, from the index's metadata),
    /// used as every emitted [`Evidence::extractor_version`] and, by
    /// callers, as an input to the build context's identity hash.
    #[must_use]
    pub fn tool_identity(&self) -> String {
        format!("{} {}", self.tool_name, self.tool_version)
    }

    /// Imports every document of `language` into one [`FactBatch`] tagged
    /// with `build_context`.
    ///
    /// # Errors
    ///
    /// See [`ScipError`]'s variants; in particular, an aborting
    /// [`FileResolver`] surfaces as [`ScipError::Aborted`].
    pub fn import(
        &self,
        language: Language,
        build_context: BuildContextId,
        resolver: &mut dyn FileResolver,
    ) -> Result<ScipImport, ScipError> {
        // SCIP indexers only ever tag a document `"cpp"`/`"c++"`/`"cxx"` or
        // `"rust"` (see `map_document_language`); there is no distinct SCIP
        // language tag for C, so this index never has a `Language::C`
        // document bucket to begin with. Requesting it yields zero
        // documents, consistent with requesting any other language absent
        // from the index (e.g. `Language::Rust` against a C++-only index),
        // rather than silently substituting the C++ bucket.
        let documents: &[Document] = match language {
            Language::Cxx => &self.cxx_documents,
            Language::Rust => &self.rust_documents,
            Language::C => &[],
        };
        import_documents(
            documents,
            language,
            build_context,
            &self.tool_identity(),
            self.skipped_documents,
            resolver,
        )
    }
}

/// The result of importing one language's documents out of a [`ScipIndex`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScipImport {
    /// The language these facts were imported for.
    pub language: Language,
    /// The imported facts, tagged with the build context passed to
    /// [`ScipIndex::import`].
    pub batch: FactBatch,
    /// Documents in the whole index (any language) that were not `cpp` or
    /// `rust`, and so contributed nothing to this or any other language's
    /// import. Reported on every [`ScipImport`] from the same index since
    /// it does not depend on which language was requested.
    pub skipped_documents: usize,
    /// Symbols imported for this language whose `SymbolFact::definition` is
    /// `None`, whether because no `Definition`-role occurrence was found or
    /// because the file it was found in could not be resolved.
    pub symbols_without_definition: usize,
    /// Documents of this language whose [`FileResolver`] call returned
    /// `None`: no `File` symbol or file-scoped relation was produced for
    /// them.
    pub unresolved_files: usize,
}

/// Reads and parses the SCIP index at `path`.
///
/// # Errors
///
/// Returns [`ScipError::Io`] if `path` cannot be read, or
/// [`ScipError::Protobuf`] if its contents are not a valid SCIP `Index`
/// protobuf message.
pub fn load_index(path: &Path) -> Result<ScipIndex, ScipError> {
    let bytes = fs::read(path).map_err(|source| ScipError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let index = Index::parse_from_bytes(&bytes).map_err(|source| ScipError::Protobuf {
        path: path.to_path_buf(),
        source: Box::new(source),
    })?;
    from_index(index)
}

/// Groups an already-parsed SCIP [`Index`] by language.
///
/// Exposed separately from [`load_index`] so tests can construct a
/// `scip::types::Index` in memory instead of round-tripping it through a
/// file.
///
/// # Errors
///
/// Returns [`ScipError::IdOverflow`] only if the index contains more
/// non-`cpp`/`rust` documents than fit in a `usize` counter, which cannot
/// happen for an index that fits in memory.
pub fn from_index(index: Index) -> Result<ScipIndex, ScipError> {
    let tool_info = index
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.tool_info.as_ref());
    let tool_name = tool_info.map(|tool| tool.name.clone()).unwrap_or_default();
    let tool_version = tool_info
        .map(|tool| tool.version.clone())
        .unwrap_or_default();

    let mut cxx_documents = Vec::new();
    let mut rust_documents = Vec::new();
    let mut skipped_documents = 0_usize;
    for document in index.documents {
        match map_document_language(&document.language) {
            Some(Language::Cxx) => cxx_documents.push(document),
            Some(Language::Rust) => rust_documents.push(document),
            // `map_document_language` never actually produces
            // `Some(Language::C)` -- no SCIP indexer tags a document as
            // plain C, only `"cpp"`/`"c++"`/`"cxx"` or `"rust"` -- but the
            // match must still be exhaustive over `Option<Language>`. Fold
            // it into the same "skipped, not cpp/rust" bucket `None` gets.
            None | Some(Language::C) => {
                skipped_documents = skipped_documents
                    .checked_add(1)
                    .ok_or(ScipError::IdOverflow)?;
            }
        }
    }

    Ok(ScipIndex {
        tool_name,
        tool_version,
        cxx_documents,
        rust_documents,
        skipped_documents,
    })
}

/// Dense per-import ID allocation (this module's "Determinism" docs above).
/// Counters start at 0 and are never reused across `import()` calls; Phase
/// 5's normalizer renumbers IDs across importers/extractors. Each fact
/// family has its own counter, matching every other extractor's session-local
/// numbering (for example `codekb-ra-worker`'s `Emitter::alloc_file`).
#[derive(Debug, Default)]
struct IdAllocator {
    next_symbol: u32,
    next_evidence: u64,
    allocated_files: u32,
}

impl IdAllocator {
    fn next_symbol(&mut self) -> Result<SymbolId, ScipError> {
        let id = self.next_symbol;
        self.next_symbol = id.checked_add(1).ok_or(ScipError::IdOverflow)?;
        Ok(SymbolId(id))
    }

    fn next_evidence(&mut self) -> Result<EvidenceId, ScipError> {
        let id = self.next_evidence;
        self.next_evidence = id.checked_add(1).ok_or(ScipError::IdOverflow)?;
        Ok(EvidenceId(id))
    }

    fn next_file(&mut self) -> Result<FileId, ScipError> {
        let id = self.allocated_files;
        self.allocated_files = id.checked_add(1).ok_or(ScipError::IdOverflow)?;
        Ok(FileId(id))
    }
}

/// The (language, build context, extractor identity) shared by every fact
/// one `import()` call produces, plus the running evidence sink they all
/// append to via [`ImportCtx::push_evidence`].
struct ImportCtx<'a> {
    language: Language,
    build_context: BuildContextId,
    tool_identity: &'a str,
    evidence: Vec<Evidence>,
}

impl ImportCtx<'_> {
    /// Allocates an [`EvidenceId`], appends its [`Evidence`] record (origin
    /// `Scip`, authority `SemanticIndexer`), and returns the ID for a fact
    /// to reference.
    fn push_evidence(
        &mut self,
        allocator: &mut IdAllocator,
        source_span: Option<SourceSpan>,
    ) -> Result<EvidenceId, ScipError> {
        let id = allocator.next_evidence()?;
        self.evidence.push(Evidence {
            id,
            source_span,
            expansion_span: None,
            origin: FactOrigin::Scip,
            extractor_version: self.tool_identity.to_owned(),
            build_context: self.build_context,
            semantic_authority: SemanticAuthority::SemanticIndexer,
        });
        Ok(id)
    }
}

/// Registers `symbol` in `map` with no metadata, unless it is already
/// present (with or without metadata).
fn register_symbol(map: &mut BTreeMap<String, Option<SymbolInformation>>, symbol: &str) {
    map.entry(symbol.to_owned()).or_insert(None);
}

/// Registers `info` in `map`, keyed by `info.symbol`. The first
/// `SymbolInformation` seen for a given symbol wins, matching this module's
/// "iterate in index order, first occurrence wins" rule for metadata that
/// could conflict across documents.
fn register_info(map: &mut BTreeMap<String, Option<SymbolInformation>>, info: &SymbolInformation) {
    if !matches!(map.get(&info.symbol), Some(Some(_))) {
        map.insert(info.symbol.clone(), Some(info.clone()));
    }
}

/// Resolves every document's file exactly once (never per-occurrence:
/// resolution may do real I/O, and every occurrence in a document shares
/// the same file), returning one `Option<FileId>` per document (in
/// `documents`' order) and the count of documents that did not resolve.
///
/// The returned [`FileId`]s are the snapshot's *discovery-time* ids
/// [`FileResolver`] assigned them (used here only to classify each document
/// resolved-or-not); they never flow into a span or `batch.files` entry --
/// see [`build_local_file_table`].
fn resolve_documents(
    documents: &[Document],
    resolver: &mut dyn FileResolver,
) -> Result<(Vec<Option<FileId>>, usize), ScipError> {
    let mut resolved_files = Vec::with_capacity(documents.len());
    let mut unresolved_files = 0_usize;
    for document in documents {
        let file_id = resolver.resolve(&document.relative_path)?;
        if file_id.is_none() {
            unresolved_files = unresolved_files
                .checked_add(1)
                .ok_or(ScipError::IdOverflow)?;
        }
        resolved_files.push(file_id);
    }
    Ok((resolved_files, unresolved_files))
}

/// Assigns a batch-local, 0-based dense [`FileId`] to each resolved document
/// (in `resolved` order), and builds this import's own `batch.files` table
/// from them -- the same convention every other extractor follows
/// ([`FactBatch::files`]'s doc comment: "IDs are extractor-assigned and
/// session-local"). A document whose [`FileResolver`] call returned `None`
/// gets no local id and no `batch.files` entry, so every span this import
/// emits can only ever reference a file this batch itself declares.
fn build_local_file_table(
    documents: &[Document],
    resolved: &[Option<FileId>],
    allocator: &mut IdAllocator,
) -> Result<(Vec<Option<FileId>>, Vec<FileFact>), ScipError> {
    let mut local_files = Vec::with_capacity(documents.len());
    let mut file_table = Vec::new();
    for (document, resolved) in documents.iter().zip(resolved) {
        if resolved.is_none() {
            local_files.push(None);
            continue;
        }
        let id = allocator.next_file()?;
        file_table.push(FileFact {
            id,
            relative_path: document.relative_path.clone(),
        });
        local_files.push(Some(id));
    }
    Ok((local_files, file_table))
}

/// Builds one `File`-kind [`SymbolFact`] per resolvable document
/// (docs/semantic-model.md section 4.1), returning the facts and a lookup
/// from each document's batch-local [`FileId`] (`local_files`, from
/// [`build_local_file_table`]) to its `File` symbol's [`SymbolId`] (used as
/// the subject of `Defines`/`References` edges).
fn build_file_symbols(
    documents: &[Document],
    local_files: &[Option<FileId>],
    ctx: &mut ImportCtx<'_>,
    allocator: &mut IdAllocator,
) -> Result<(Vec<SymbolFact>, BTreeMap<FileId, SymbolId>), ScipError> {
    let mut symbols = Vec::new();
    let mut file_symbol_ids = BTreeMap::new();
    for (document, resolved) in documents.iter().zip(local_files) {
        let Some(&file_id) = resolved.as_ref() else {
            continue;
        };
        let symbol_id = allocator.next_symbol()?;
        let semantic_path = format!("file:{}", document.relative_path);
        let signature_fingerprint = lower_128_bits_of_sha256(semantic_path.as_bytes())?;
        let evidence_id = ctx.push_evidence(allocator, None)?;
        symbols.push(SymbolFact {
            id: symbol_id,
            stable_key: StableSymbolKey {
                schema_version: SCHEMA_VERSION,
                language: ctx.language,
                package_or_crate: ".".to_owned(),
                semantic_path,
                kind: SymbolKind::File,
                signature_fingerprint,
            },
            language: ctx.language,
            kind: SymbolKind::File,
            display_name: document.relative_path.clone(),
            qualified_name: document.relative_path.clone(),
            definition: None,
            build_context: ctx.build_context,
            visibility: Visibility::Public,
            evidence: evidence_id,
        });
        file_symbol_ids.insert(file_id, symbol_id);
    }
    Ok((symbols, file_symbol_ids))
}

/// Every distinct SCIP symbol string needing a [`SymbolFact`], and the
/// edges gathered while collecting them, keyed by `BTreeMap`/`BTreeSet` for
/// deterministic emission order independent of visitation order (this
/// module's "Determinism" docs above).
#[derive(Default)]
struct GatheredSymbols {
    info: BTreeMap<String, Option<SymbolInformation>>,
    definition_spans: BTreeMap<String, SourceSpan>,
    defines_edges: BTreeMap<(FileId, String), SourceSpan>,
    references_edges: BTreeMap<(FileId, String), SourceSpan>,
    implements_edges: BTreeSet<(String, String)>,
    symbol_reference_edges: BTreeSet<(String, String)>,
}

/// Gathers symbol metadata from `document.symbols` (and the
/// relationship-derived symbol-to-symbol edges), then from every
/// occurrence: each symbol's first `Defines`/`References` file edge and
/// first definition span, deduplicated per `(file, symbol)` pair. SCIP
/// occurrences carry no enclosing symbol, so file-level reference edges
/// (not one fact per occurrence) are the honest granularity for a
/// navigation bootstrap.
///
/// `local_files` (from [`build_local_file_table`]) supplies the batch-local
/// [`FileId`] every emitted span references; a document with no local id
/// (unresolved) contributes no span, `Defines`, or `References` edge.
fn gather_symbols(
    documents: &[Document],
    local_files: &[Option<FileId>],
) -> Result<GatheredSymbols, ScipError> {
    let mut gathered = GatheredSymbols::default();

    for document in documents {
        for info in &document.symbols {
            register_info(&mut gathered.info, info);
            for relationship in &info.relationships {
                register_symbol(&mut gathered.info, &relationship.symbol);
                if relationship.is_implementation {
                    gathered
                        .implements_edges
                        .insert((info.symbol.clone(), relationship.symbol.clone()));
                }
                if relationship.is_reference {
                    gathered
                        .symbol_reference_edges
                        .insert((info.symbol.clone(), relationship.symbol.clone()));
                }
            }
        }
    }

    let definition_bit = SymbolRole::Definition.value();
    for (document, resolved) in documents.iter().zip(local_files) {
        for occurrence in &document.occurrences {
            if occurrence.symbol.is_empty() {
                // Occurrences with no symbol (pure syntax highlighting)
                // carry nothing this importer records.
                continue;
            }
            register_symbol(&mut gathered.info, &occurrence.symbol);
            let Some(&file_id) = resolved.as_ref() else {
                continue;
            };
            let span = span_from_range(
                file_id,
                &document.relative_path,
                &occurrence.symbol,
                &occurrence.range,
            )?;
            if occurrence.symbol_roles & definition_bit != 0 {
                gathered
                    .definition_spans
                    .entry(occurrence.symbol.clone())
                    .or_insert(span);
                gathered
                    .defines_edges
                    .entry((file_id, occurrence.symbol.clone()))
                    .or_insert(span);
            } else {
                gathered
                    .references_edges
                    .entry((file_id, occurrence.symbol.clone()))
                    .or_insert(span);
            }
        }
    }

    Ok(gathered)
}

/// Allocates a [`SymbolId`] for every distinct SCIP symbol in `info`, in
/// `BTreeMap` (sorted-by-symbol-string) order.
fn allocate_symbol_ids(
    info: &BTreeMap<String, Option<SymbolInformation>>,
    allocator: &mut IdAllocator,
) -> Result<BTreeMap<String, SymbolId>, ScipError> {
    let mut symbol_ids = BTreeMap::new();
    for raw_symbol in info.keys() {
        symbol_ids.insert(raw_symbol.clone(), allocator.next_symbol()?);
    }
    Ok(symbol_ids)
}

/// Builds one [`SymbolFact`] per entry in `gathered.info`, returning the
/// facts and the count whose `definition` ended up `None`.
fn build_symbol_facts(
    gathered: &GatheredSymbols,
    symbol_ids: &BTreeMap<String, SymbolId>,
    ctx: &mut ImportCtx<'_>,
    allocator: &mut IdAllocator,
) -> Result<(Vec<SymbolFact>, usize), ScipError> {
    let mut symbols = Vec::new();
    let mut symbols_without_definition = 0_usize;
    for (raw_symbol, info) in &gathered.info {
        let symbol_id = *symbol_ids.get(raw_symbol).ok_or(ScipError::Internal(
            "symbol id missing for a gathered symbol",
        ))?;
        let decoded = decode_symbol(raw_symbol)?;
        let scip_kind = info.as_ref().map_or(ScipKind::UnspecifiedKind, |info| {
            info.kind.enum_value_or(ScipKind::UnspecifiedKind)
        });
        let kind = map_kind(scip_kind, &decoded.semantic_path);
        let display_name = match info.as_ref().map(|info| info.display_name.as_str()) {
            Some(name) if !name.is_empty() => name.to_owned(),
            _ => decoded.last_segment.clone(),
        };
        let definition = gathered.definition_spans.get(raw_symbol).copied();
        if definition.is_none() {
            symbols_without_definition = symbols_without_definition
                .checked_add(1)
                .ok_or(ScipError::IdOverflow)?;
        }
        let signature_fingerprint = lower_128_bits_of_sha256(raw_symbol.as_bytes())?;
        let evidence_id = ctx.push_evidence(allocator, definition)?;
        symbols.push(SymbolFact {
            id: symbol_id,
            stable_key: StableSymbolKey {
                schema_version: SCHEMA_VERSION,
                language: ctx.language,
                package_or_crate: decoded.package_or_crate,
                semantic_path: decoded.semantic_path.clone(),
                kind,
                signature_fingerprint,
            },
            language: ctx.language,
            kind,
            display_name,
            qualified_name: decoded.semantic_path,
            definition,
            build_context: ctx.build_context,
            visibility: Visibility::Public,
            evidence: evidence_id,
        });
    }
    Ok((symbols, symbols_without_definition))
}

/// Looks up `key` in `map`, or an [`ScipError::Internal`] naming `what` if
/// it is unexpectedly absent (every edge gathered by [`gather_symbols`] is
/// built from symbols this module has itself already registered, so a miss
/// here is an internal invariant violation, not malformed input).
fn lookup_symbol_id<K: Ord + std::fmt::Debug>(
    map: &BTreeMap<K, SymbolId>,
    key: &K,
    what: &'static str,
) -> Result<SymbolId, ScipError> {
    map.get(key).copied().ok_or(ScipError::Internal(what))
}

/// Builds every [`RelationFact`] (`Defines`, file-scoped `References`,
/// `Implements`, and relationship-derived symbol-to-symbol `References`)
/// from `gathered`'s edges.
fn build_relations(
    gathered: &GatheredSymbols,
    file_symbol_ids: &BTreeMap<FileId, SymbolId>,
    symbol_ids: &BTreeMap<String, SymbolId>,
    ctx: &mut ImportCtx<'_>,
    allocator: &mut IdAllocator,
) -> Result<Vec<RelationFact>, ScipError> {
    let mut relations = Vec::new();

    for ((file_id, symbol), span) in &gathered.defines_edges {
        let subject = lookup_symbol_id(file_symbol_ids, file_id, "defines edge: unresolved file")?;
        let object = lookup_symbol_id(symbol_ids, symbol, "defines edge: unknown symbol")?;
        let evidence = ctx.push_evidence(allocator, Some(*span))?;
        relations.push(RelationFact {
            subject,
            kind: RelationKind::Defines,
            object,
            build_context: ctx.build_context,
            evidence,
        });
    }

    for ((file_id, symbol), span) in &gathered.references_edges {
        let subject =
            lookup_symbol_id(file_symbol_ids, file_id, "references edge: unresolved file")?;
        let object = lookup_symbol_id(symbol_ids, symbol, "references edge: unknown symbol")?;
        let evidence = ctx.push_evidence(allocator, Some(*span))?;
        relations.push(RelationFact {
            subject,
            kind: RelationKind::References,
            object,
            build_context: ctx.build_context,
            evidence,
        });
    }

    for (subject_symbol, object_symbol) in &gathered.implements_edges {
        let subject = lookup_symbol_id(
            symbol_ids,
            subject_symbol,
            "implements edge: unknown symbol",
        )?;
        let object =
            lookup_symbol_id(symbol_ids, object_symbol, "implements edge: unknown symbol")?;
        let evidence = ctx.push_evidence(allocator, None)?;
        relations.push(RelationFact {
            subject,
            kind: RelationKind::Implements,
            object,
            build_context: ctx.build_context,
            evidence,
        });
    }

    for (subject_symbol, object_symbol) in &gathered.symbol_reference_edges {
        let subject = lookup_symbol_id(
            symbol_ids,
            subject_symbol,
            "references edge: unknown symbol",
        )?;
        let object =
            lookup_symbol_id(symbol_ids, object_symbol, "references edge: unknown symbol")?;
        let evidence = ctx.push_evidence(allocator, None)?;
        relations.push(RelationFact {
            subject,
            kind: RelationKind::References,
            object,
            build_context: ctx.build_context,
            evidence,
        });
    }

    Ok(relations)
}

/// Builds one [`ScipImport`] from `documents` (already filtered to one
/// language).
fn import_documents(
    documents: &[Document],
    language: Language,
    build_context: BuildContextId,
    tool_identity: &str,
    skipped_documents: usize,
    resolver: &mut dyn FileResolver,
) -> Result<ScipImport, ScipError> {
    let mut allocator = IdAllocator::default();
    let mut ctx = ImportCtx {
        language,
        build_context,
        tool_identity,
        evidence: Vec::new(),
    };

    let (resolved_files, unresolved_files) = resolve_documents(documents, resolver)?;
    let (local_files, file_table) =
        build_local_file_table(documents, &resolved_files, &mut allocator)?;
    let (mut symbols, file_symbol_ids) =
        build_file_symbols(documents, &local_files, &mut ctx, &mut allocator)?;

    let gathered = gather_symbols(documents, &local_files)?;
    let symbol_ids = allocate_symbol_ids(&gathered.info, &mut allocator)?;
    let (symbol_facts, symbols_without_definition) =
        build_symbol_facts(&gathered, &symbol_ids, &mut ctx, &mut allocator)?;
    symbols.extend(symbol_facts);

    let relations = build_relations(
        &gathered,
        &file_symbol_ids,
        &symbol_ids,
        &mut ctx,
        &mut allocator,
    )?;

    Ok(ScipImport {
        language,
        batch: FactBatch {
            files: file_table,
            types: Vec::new(),
            symbols,
            relations,
            call_sites: Vec::new(),
            call_targets: Vec::new(),
            evidence: ctx.evidence,
        },
        skipped_documents,
        symbols_without_definition,
        unresolved_files,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
mod tests {
    use super::*;

    #[test]
    fn document_language_matches_case_insensitively() {
        assert_eq!(map_document_language("rust"), Some(Language::Rust));
        assert_eq!(map_document_language("RUST"), Some(Language::Rust));
        assert_eq!(map_document_language("cpp"), Some(Language::Cxx));
        assert_eq!(map_document_language("C++"), Some(Language::Cxx));
        assert_eq!(map_document_language("Cxx"), Some(Language::Cxx));
        assert_eq!(map_document_language("go"), None);
        assert_eq!(map_document_language(""), None);
    }

    #[test]
    fn id_allocator_starts_at_zero_and_increments() {
        let mut allocator = IdAllocator::default();
        assert_eq!(allocator.next_symbol().unwrap(), SymbolId(0));
        assert_eq!(allocator.next_symbol().unwrap(), SymbolId(1));
        assert_eq!(allocator.next_evidence().unwrap(), EvidenceId(0));
        assert_eq!(allocator.next_evidence().unwrap(), EvidenceId(1));
    }

    #[test]
    fn id_allocator_reports_overflow_instead_of_wrapping() {
        // At `next_symbol == u32::MAX`, allocating one more ID would require
        // advancing the counter past `u32::MAX`; the allocator conservatively
        // rejects the call itself rather than hand out an ID it cannot
        // record having allocated.
        let mut allocator = IdAllocator {
            next_symbol: u32::MAX,
            next_evidence: 0,
            allocated_files: 0,
        };
        assert!(matches!(
            allocator.next_symbol(),
            Err(ScipError::IdOverflow)
        ));
    }
}
