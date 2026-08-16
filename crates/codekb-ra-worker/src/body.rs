//! Resolution pass: walks every function body in the crate through
//! [`hir::Semantics`] to emit calls, `awaits`, `satisfies_bound`,
//! `reexports`, and unresolved records (plan/codekb.md Phase 4 remainder;
//! docs/semantic-model.md sections 3, 5, 6).
//!
//! # Why every syntax node here must come from `Semantics` itself
//!
//! [`hir::Semantics`] resolution methods (`resolve_method_call`,
//! `resolve_path`, `type_of_expr`, ...) panic if handed a [`SyntaxNode`]
//! that was not reached through that same `Semantics` instance: internally
//! they call `find_file`, which looks up the node's tree root in a cache
//! populated only by `Semantics::parse`/`Semantics::expand_macro_call`/
//! similar, and panics with "Make sure to only query nodes derived from
//! this instance of Semantics" if the lookup misses. [`walk_crate_bodies`]
//! therefore never uses `HasSource::source`/`source_with_range` (the
//! plain, `Semantics`-independent hir queries `emit.rs`'s definitional pass
//! uses) to obtain a node it intends to hand back to `sema` -- every
//! `ast::Fn`, `ast::Adt`, and `ast::Use` this module walks is discovered by
//! parsing each real file once via `sema.parse`/`sema.attach_first_edition`
//! and then descending through that same tree, so every node reachable
//! from it (including nested closures, macro calls, and expressions deep
//! inside a function body) is safe to resolve.
//!
//! # Scope and documented simplifications
//!
//! This pass does not attempt full points-to or monomorphization analysis.
//! Several call shapes are resolved through a narrow, explicitly documented
//! heuristic rather than a general algorithm:
//!
//! * **Observed-instantiation calls** (a call inside a generic function to
//!   a type-parameter-bound trait method, or to a generic `Fn`-bound
//!   parameter): resolved by scanning every other function body in the
//!   crate for a direct call site to the generic function and inspecting
//!   the concrete argument passed at the relevant parameter position (see
//!   [`find_observed_argument`]). Only the *first* such call site found is
//!   used; a generic function instantiated more than once in the crate
//!   would need one call-site fact per instantiation to be fully accurate,
//!   which is out of scope here (no fixture exercises more than one
//!   instantiation).
//! * **`use` re-exports**: only simple, non-list, non-glob trees
//!   (`use a::b::c;`) are resolved; `use a::{b, c}` and `use a::*` require
//!   tree-list/glob path recombination this worker does not implement (see
//!   [`walk_reexports`]).
//! * **Dynamic-loading provenance** and **closure-literal provenance**: both
//!   found via a bounded local-variable initializer chain walk (see
//!   [`traces_to_dlsym`] and [`resolve_to_closure_literal`]), not general
//!   dataflow.

use ra_ap_hir::{
    self as hir, AnyDiagnostic, AsAssocItem as _, AssocItem, AssocItemContainer, HasSource as _,
    HasVisibility as _, HirDisplay as _, PathResolution, Semantics,
};
use ra_ap_ide_db::RootDatabase;
use ra_ap_syntax::ast::{self, HasArgList as _, HasAttrs as _, HasVisibility as _};
use ra_ap_syntax::{AstNode as _, SyntaxNode};
use ra_ap_vfs::FileId as VfsFileId;

use anyhow::Result;
use codekb_schema::{
    CandidateCompleteness, DispatchKind, EdgeModality, RelationKind, Resolution, ResolutionFailure,
    SourceSpan, SymbolId, TypeId,
};

use crate::emit::{Emitter, span_for_file_range};

/// Bundles the pieces every resolution helper in this module needs:
/// mutable access to the batch being built, the `Semantics` instance every
/// syntax node here was reached through, and the flat list of every
/// function body in the crate (needed by the observed-instantiation
/// search, which looks for call sites in bodies *other* than the one
/// currently being walked).
struct Walker<'e, 'db> {
    emitter: &'e mut Emitter<'db>,
    sema: &'e Semantics<'db, RootDatabase>,
    all_fns: &'e [(hir::Function, ast::Fn, VfsFileId)],
    all_adts: &'e [(hir::Adt, ast::Adt, VfsFileId)],
}

/// Runs the whole resolution pass over `emitter`'s crate: collects every
/// real file's `ast::Fn`/`ast::Adt`/`ast::Use` nodes, then walks re-exports,
/// derive-unavailability records, and every function body in turn.
///
/// # Errors
///
/// Returns an error if a snapshot-local id counter overflows or span
/// computation fails (see [`crate::emit::span_for_file_range`]).
pub(crate) fn walk_crate_bodies(emitter: &mut Emitter<'_>) -> Result<()> {
    let sema = hir::Semantics::new(emitter.db);

    let mut all_fns: Vec<(hir::Function, ast::Fn, VfsFileId)> = Vec::new();
    let mut all_adts: Vec<(hir::Adt, ast::Adt, VfsFileId)> = Vec::new();
    let mut all_uses: Vec<ast::Use> = Vec::new();

    for vfs_file_id in emitter.interned_files() {
        let editioned = sema.attach_first_edition(vfs_file_id);
        let source_file = sema.parse(editioned);
        for node in source_file.syntax().descendants() {
            if let Some(fn_node) = ast::Fn::cast(node.clone()) {
                if let Some(function) = sema.to_def(&fn_node) {
                    all_fns.push((function, fn_node, vfs_file_id));
                }
            } else if let Some(adt_node) = ast::Adt::cast(node.clone()) {
                if let Some(adt) = sema.to_def(&adt_node) {
                    all_adts.push((adt, adt_node, vfs_file_id));
                }
            } else if let Some(use_node) = ast::Use::cast(node) {
                all_uses.push(use_node);
            }
        }
    }

    let mut walker = Walker {
        emitter,
        sema: &sema,
        all_fns: &all_fns,
        all_adts: &all_adts,
    };

    walk_reexports(&mut walker, &all_uses)?;
    walk_adt_derive_unresolved(&mut walker)?;

    for (function, fn_node, vfs_file_id) in &all_fns {
        let Some(&(caller_symbol, ref path)) = walker.emitter.functions_by_def.get(function) else {
            continue;
        };
        let caller_path = path.clone();

        if has_test_attribute(fn_node) {
            emit_declares_test(&mut walker, *function, caller_symbol, *vfs_file_id, fn_node)?;
        }

        emit_signature_references(&mut walker, *function, caller_symbol, *vfs_file_id, fn_node)?;

        let Some(body) = fn_node.body() else {
            continue;
        };

        if fn_node.unsafe_token().is_some() {
            let span =
                span_for_file_range(walker.emitter, *vfs_file_id, fn_node.syntax().text_range())?;
            walker.emitter.push_relation(
                caller_symbol,
                RelationKind::ContainsUnsafeOperation,
                caller_symbol,
                span,
            )?;
        }

        let before = walker.emitter.call_site_count();
        walk_node(
            &mut walker,
            *vfs_file_id,
            *function,
            caller_symbol,
            &caller_path,
            body.syntax(),
        )?;
        let produced_calls = walker.emitter.call_site_count() > before;

        if !produced_calls {
            maybe_emit_type_mismatch_fallback(&mut walker, *vfs_file_id, *function, caller_symbol)?;
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------
// Test declarations
// ---------------------------------------------------------------------

/// Whether `fn_node` carries an attribute whose path's *final* segment is
/// literally `test` -- covers `#[test]`, `#[tokio::test]`,
/// `#[actix_rt::test]`, and any other `#[<path>::test]`-shaped test-harness
/// attribute (plan/codekb.md dogfooding item 14's documented suffix
/// heuristic).
///
/// This is a syntactic check of the attribute's own path, not a resolved-
/// macro-identity check: a hypothetical `#[some_crate::test]` attribute that
/// is not actually a test-harness entry point would be a false positive.
/// The alternative -- resolving each attribute macro and checking it
/// against a maintained allowlist of known test-harness crates -- would be
/// strictly narrower (it can only ever recognize harnesses this worker has
/// been told about in advance) without being any more correct in practice:
/// every real-world test-harness attribute this worker is aware of
/// (`#[test]`, `#[tokio::test]`, `#[actix_rt::test]`, ...) follows the
/// `#[<path>::test]` convention, and nothing else in the ecosystem is known
/// to reuse a bare `test` final segment for a non-test purpose.
fn has_test_attribute(fn_node: &ast::Fn) -> bool {
    fn_node.attrs().any(|attr| {
        attr.path()
            .and_then(|path| path.segment())
            .and_then(|segment| segment.name_ref())
            .is_some_and(|name_ref| name_ref.text() == "test")
    })
}

/// Emits the `declares_test` relation for `function` (already established by
/// [`has_test_attribute`] to carry a `#[test]`/`#[tokio::test]`-style
/// attribute): subject = `function`'s containing module symbol, object =
/// `function`'s own symbol (docs/semantic-model.md section 5.5's
/// `declares_test` contract).
///
/// Does nothing (rather than failing the whole extraction) when
/// `function`'s module has no symbol recorded yet -- not expected for any
/// function this pass already has a `functions_by_def` entry for, since
/// `emit.rs`'s definitional pass always records a module's own symbol
/// before walking any of that module's declarations, but this resolution
/// pass makes no assumption about ordering beyond what `functions_by_def`
/// itself already guarantees.
fn emit_declares_test(
    walker: &mut Walker<'_, '_>,
    function: hir::Function,
    function_symbol: SymbolId,
    vfs_file_id: VfsFileId,
    fn_node: &ast::Fn,
) -> Result<()> {
    let module_symbol = walker
        .emitter
        .module_symbol(function.module(walker.emitter.db))
        .map(|(id, _)| id);
    let Some(module_symbol) = module_symbol else {
        return Ok(());
    };
    let span = span_for_file_range(walker.emitter, vfs_file_id, fn_node.syntax().text_range())?;
    walker.emitter.push_relation(
        module_symbol,
        RelationKind::DeclaresTest,
        function_symbol,
        span,
    )
}

// ---------------------------------------------------------------------
// Re-exports
// ---------------------------------------------------------------------

/// Emits a `reexports` relation for every `pub use simple::path::to::item;`
/// found in `uses` (see the module doc comment's "documented
/// simplifications" for the `{list, *}` forms this does not handle).
fn walk_reexports(w: &mut Walker<'_, '_>, uses: &[ast::Use]) -> Result<()> {
    for use_item in uses {
        if use_item.visibility().is_none() {
            continue;
        }
        let Some(tree) = use_item.use_tree() else {
            continue;
        };
        if tree.use_tree_list().is_some() || tree.star_token().is_some() {
            continue;
        }
        let Some(path) = tree.path() else {
            continue;
        };
        let Some(PathResolution::Def(target_def)) = w.sema.resolve_path(&path) else {
            continue;
        };
        let Some(target_symbol) = symbol_for_module_def(w.emitter, target_def) else {
            continue;
        };
        let Some(module) = enclosing_module_for_use(w, use_item) else {
            continue;
        };
        let Some((module_symbol, _)) = w.emitter.module_symbol(module) else {
            continue;
        };

        w.emitter
            .push_relation(module_symbol, RelationKind::Reexports, target_symbol, None)?;
    }
    Ok(())
}

/// The module that lexically owns `use_item`: the nearest ancestor
/// `mod foo { ... }`, or -- when `use_item` sits at a file's top level --
/// the module that file itself defines (the crate root for `lib.rs`/
/// `main.rs`, or the module a `mod foo;` declaration names for `foo.rs`).
fn enclosing_module_for_use(w: &Walker<'_, '_>, use_item: &ast::Use) -> Option<hir::Module> {
    if let Some(ancestor_module) = use_item.syntax().ancestors().find_map(ast::Module::cast) {
        return w.sema.to_module_def(&ancestor_module);
    }
    let hir_file = w.sema.hir_file_for(use_item.syntax());
    let editioned = hir_file.file_id()?;
    let vfs_file_id = editioned.file_id(w.emitter.db);
    w.sema.file_to_module_def(vfs_file_id)
}

/// Looks up the [`SymbolId`] already interned for `def`, across every
/// per-kind def-map [`crate::emit::extract`]'s definitional pass populated.
fn symbol_for_module_def(emitter: &Emitter<'_>, def: hir::ModuleDef) -> Option<SymbolId> {
    match def {
        hir::ModuleDef::Function(f) => emitter.functions_by_def.get(&f).map(|(id, _)| *id),
        hir::ModuleDef::Adt(adt) => emitter.adt_paths.get(&adt).map(|(id, _)| *id),
        hir::ModuleDef::Trait(t) => emitter.trait_paths.get(&t).map(|(id, _)| *id),
        hir::ModuleDef::TypeAlias(t) => emitter.type_aliases_by_def.get(&t).map(|(id, _)| *id),
        hir::ModuleDef::Const(c) => emitter.consts_by_def.get(&c).map(|(id, _)| *id),
        hir::ModuleDef::Static(s) => emitter.statics_by_def.get(&s).map(|(id, _)| *id),
        hir::ModuleDef::Macro(m) => emitter.macros_by_def.get(&m).map(|(id, _)| *id),
        hir::ModuleDef::Module(m) => emitter.module_symbol(m).map(|(id, _)| id),
        hir::ModuleDef::BuiltinType(_) | hir::ModuleDef::EnumVariant(_) => None,
    }
}

// ---------------------------------------------------------------------
// Proc-macro-derive unavailability
// ---------------------------------------------------------------------

/// Emits one unresolved record (`unresolved_macro_expansion`) for every
/// ADT whose `#[derive(...)]` names a proc-macro that produced no impl in
/// this crate -- see [`adt_has_unexpanded_proc_macro_derive`] for exactly
/// what "produced no impl" means and why it is a reliable proxy for
/// "expansion did not run" without needing to know *why* it did not run.
fn walk_adt_derive_unresolved(w: &mut Walker<'_, '_>) -> Result<()> {
    let candidates: Vec<(hir::Adt, VfsFileId, ra_ap_syntax::TextRange)> = w
        .all_adts
        .iter()
        .map(|(adt, node, vfs_file_id)| (*adt, *vfs_file_id, node.syntax().text_range()))
        .collect();

    for (adt, vfs_file_id, range) in candidates {
        if !adt_has_unexpanded_proc_macro_derive(w, adt) {
            continue;
        }
        let Some(&(adt_symbol, _)) = w.emitter.adt_paths.get(&adt) else {
            continue;
        };
        let Some(span) = span_for_file_range(w.emitter, vfs_file_id, range)? else {
            continue;
        };
        w.emitter.emit_call(
            adt_symbol,
            span,
            None,
            DispatchKind::MacroGenerated,
            None,
            None,
            Resolution::Unresolved(ResolutionFailure::UnresolvedMacroExpansion),
            Vec::new(),
        )?;
    }
    Ok(())
}

/// Whether `adt` carries a `#[derive(...)]` attribute naming a proc-macro,
/// and that proc-macro's effect is not visible anywhere in this crate's
/// impls.
///
/// This is a proxy, not a direct check of "expansion was permitted to
/// run": when expansion *does* run, the derive produces a real `impl` for
/// `adt` (found by [`hir::Impl::all_in_crate`]); when it does not run
/// (build scripts/proc macros disabled, expansion failure, ...), no such
/// impl exists in HIR at all. Checking "zero impls for this ADT" rather
/// than trying to name the specific missing trait sidesteps needing to
/// know what the derive *would have* produced, at the cost of also (rarely
/// incorrectly) flagging an ADT that has a proc-macro derive but
/// deliberately adds no impl of its own -- not a shape any fixture in this
/// worker's scope exercises.
fn adt_has_unexpanded_proc_macro_derive(w: &Walker<'_, '_>, adt: hir::Adt) -> bool {
    let Some((_, adt_node, _)) = w
        .all_adts
        .iter()
        .find(|(candidate, _, _)| *candidate == adt)
    else {
        return false;
    };
    let has_proc_macro_derive = adt_node.attrs().any(|attr| {
        attr.meta().is_some_and(|meta| {
            w.sema
                .resolve_derive_macro(&meta)
                .is_some_and(|macros| macros.iter().flatten().any(|m| m.is_proc_macro()))
        })
    });
    if !has_proc_macro_derive {
        return false;
    }
    !hir::Impl::all_in_crate(w.emitter.db, w.emitter.krate)
        .into_iter()
        .any(|imp| imp.self_ty(w.emitter.db).as_adt() == Some(adt))
}

/// Fallback classification for a call site that names a trait method but
/// resolves to no concrete impl in this crate, when the caller cannot name
/// a more specific reason: `unresolved_macro_expansion` when the concrete
/// type's own proc-macro derive is unexpanded (see
/// [`adt_has_unexpanded_proc_macro_derive`]), else `type_inference_failure`
/// as the documented catch-all (per the task's "IF the crate has
/// proc-macro deps whose expansion is off ... else `type_inference_failure`"
/// rule).
fn classify_missing_impl_reason(w: &Walker<'_, '_>, path: &ast::Path) -> ResolutionFailure {
    if let Some(qualifier_ty) = ufcs_qualifier_type(path)
        && let Some(resolved_ty) = w.sema.resolve_type(&qualifier_ty)
        && let Some(adt) = resolved_ty.as_adt()
        && adt_has_unexpanded_proc_macro_derive(w, adt)
    {
        return ResolutionFailure::UnresolvedMacroExpansion;
    }
    ResolutionFailure::TypeInferenceFailure
}

/// A function body that produced zero call facts is checked once more for
/// a type-mismatch diagnostic (`broken()` in `fixtures/rust/
/// type_inference_failure`: a bad `let` binding with no call at all).
/// `DefWithBody::diagnostics` is the general rust-analyzer diagnostics
/// collector; this checks specifically for `AnyDiagnostic::TypeMismatch`
/// rather than "any diagnostic at all" to avoid flagging unrelated lints
/// (unused variables, style warnings, ...) as a semantic resolution
/// failure.
fn maybe_emit_type_mismatch_fallback(
    w: &mut Walker<'_, '_>,
    vfs_file_id: VfsFileId,
    function: hir::Function,
    caller_symbol: SymbolId,
) -> Result<()> {
    let mut diagnostics = Vec::new();
    hir::DefWithBody::Function(function).diagnostics(w.emitter.db, &mut diagnostics, false);
    let has_type_mismatch = diagnostics
        .iter()
        .any(|diag| matches!(diag, AnyDiagnostic::TypeMismatch(_)));
    if !has_type_mismatch {
        return Ok(());
    }
    let Some(src) = function.source_with_range(w.emitter.db) else {
        return Ok(());
    };
    let Some(span) = span_for_file_range(w.emitter, vfs_file_id, src.value.0)? else {
        return Ok(());
    };
    w.emitter.emit_call(
        caller_symbol,
        span,
        None,
        DispatchKind::Unknown,
        None,
        None,
        Resolution::Unresolved(ResolutionFailure::TypeInferenceFailure),
        Vec::new(),
    )?;
    Ok(())
}

// ---------------------------------------------------------------------
// Type-position references (docs/semantic-model.md 5.1's widened
// "references" contract, dogfooding item 15): a function's own signature
// (this section) and, inside a walked body, every `ast::PathType` the walk
// visits (`walk_node`'s own `ast::PathType` arm, since a let-statement type
// ascription, a turbofish generic argument, and a UFCS/`dyn Trait` bound's
// type are all ordinary descendants of the body's syntax tree once it is
// parsed -- no separate traversal is needed for those shapes).
// ---------------------------------------------------------------------

/// The ADT `function`'s own enclosing impl is implemented for, i.e. what
/// `Self` resolves to inside `function`'s signature and body -- `None` for a
/// free function, a trait's own default-bodied method, or an impl whose
/// self type is not a locally-nameable `Adt` (blanket/foreign-type impls).
/// Used by [`emit_path_type_reference`] to drop a signature/body type
/// reference that merely names the method's own type (see that function's
/// doc comment for why).
fn enclosing_self_adt(db: &RootDatabase, function: hir::Function) -> Option<hir::Adt> {
    match function.as_assoc_item(db)?.container(db) {
        AssocItemContainer::Impl(imp) => imp.self_ty(db).as_adt(),
        AssocItemContainer::Trait(_) => None,
    }
}

/// Emits `references` relations for every ADT/trait/type-alias path found
/// anywhere in `function`'s own parameter types and return type (`self`'s
/// type is never visited: `ast::ParamList::params` already excludes it).
/// Descends each type's full syntax subtree via [`ra_ap_syntax::SyntaxNode::descendants`]
/// rather than only its top-level shape, so a nested occurrence -- a generic
/// argument (`Vec<Widget>`), a `dyn Trait`/`impl Trait` bound's own trait
/// path, a reference/pointer's pointee -- is covered by the same single
/// [`ast::PathType`] match [`emit_path_type_reference`] already implements
/// for body positions, rather than needing a second, parallel walk.
fn emit_signature_references(
    w: &mut Walker<'_, '_>,
    function: hir::Function,
    caller_symbol: SymbolId,
    vfs_file_id: VfsFileId,
    fn_node: &ast::Fn,
) -> Result<()> {
    let self_adt = enclosing_self_adt(w.emitter.db, function);

    let param_types = fn_node
        .param_list()
        .into_iter()
        .flat_map(|params| params.params())
        .filter_map(|param| param.ty());
    let ret_type = fn_node.ret_type().and_then(|ret| ret.ty());

    for ty in param_types.chain(ret_type) {
        for path_type in ty.syntax().descendants().filter_map(ast::PathType::cast) {
            emit_path_type_reference(w, vfs_file_id, caller_symbol, self_adt, &path_type)?;
        }
    }
    Ok(())
}

/// Resolves `path_type`'s own path and, when it names an ADT, trait, or
/// type alias, emits a `references` relation from `caller_symbol` to that
/// item's symbol -- interned locally when this crate owns it, else stubbed
/// cross-crate via [`Emitter::adt_symbol_or_stub`]/[`Emitter::trait_symbol_or_stub`]/
/// [`Emitter::type_alias_symbol_or_stub`] (each of which also silently skips
/// a sysroot-defined target, this task's documented pragmatic volume
/// bound). Resolving through `Semantics::resolve_path` rather than
/// `Semantics::resolve_type` is what lets a type alias surface as
/// its own `TypeAlias`-kind target instead of being silently expanded to
/// whatever concrete type it names -- `resolve_type` would erase that
/// distinction, since a `hir::Type` has no alias identity of its own.
///
/// `self_adt` is `Some` when `caller_symbol`'s own enclosing impl is a
/// locally-nameable ADT (see [`enclosing_self_adt`]); a path resolving to
/// that exact ADT -- however it is spelled, `Self` or the type's own name --
/// is dropped rather than recorded. Every method signature and most method
/// bodies otherwise re-mention their own type at least once (`&self`'s type
/// aside, which is never visited at all -- see [`emit_signature_references`]),
/// so recording it here would dominate `references` volume for a fact any
/// consumer can already derive from the method's own `contains` parent.
/// This is a deliberate scope decision for this task, not a general
/// self-reference suppression: an *unrelated* function that happens to
/// mention the same ADT by name still gets a normal edge.
fn emit_path_type_reference(
    w: &mut Walker<'_, '_>,
    vfs_file_id: VfsFileId,
    caller_symbol: SymbolId,
    self_adt: Option<hir::Adt>,
    path_type: &ast::PathType,
) -> Result<()> {
    let Some(path) = path_type.path() else {
        return Ok(());
    };
    let Some(resolution) = w.sema.resolve_path(&path) else {
        return Ok(());
    };
    let target = match resolution {
        PathResolution::Def(hir::ModuleDef::Adt(adt)) if Some(adt) == self_adt => None,
        PathResolution::Def(hir::ModuleDef::Adt(adt)) => w.emitter.adt_symbol_or_stub(adt)?,
        PathResolution::Def(hir::ModuleDef::Trait(trait_)) => {
            w.emitter.trait_symbol_or_stub(trait_)?
        }
        PathResolution::Def(hir::ModuleDef::TypeAlias(type_alias)) => {
            w.emitter.type_alias_symbol_or_stub(type_alias)?
        }
        _ => None,
    };
    let Some(target) = target else {
        return Ok(());
    };
    let span = span_for_file_range(w.emitter, vfs_file_id, path_type.syntax().text_range())?;
    w.emitter
        .push_relation(caller_symbol, RelationKind::References, target, span)?;
    Ok(())
}

// ---------------------------------------------------------------------
// Construction: `constructs`
// ---------------------------------------------------------------------

/// Resolves `record_expr`'s own path and, when it names a struct/union
/// literal, a record-variant literal (target = the variant's *parent enum*,
/// per this task's design: `docs/semantic-model.md` 5.3's `constructs`
/// contract names the type being constructed, and a variant is not itself
/// addressable as a distinct constructible type), or a `Self { .. }`
/// literal inside an impl whose self type is a locally-nameable ADT, emits
/// a `constructs` relation from `caller_symbol` to that ADT's symbol
/// (interned locally or stubbed cross-crate exactly like
/// [`emit_path_type_reference`]'s ADT case -- sysroot ADTs skipped for the
/// same pragmatic-volume reason). Unlike the `references` self-drop above,
/// a `Self { .. }` construction is *not* dropped: constructing one's own
/// type (the common `Self::new() -> Self { Self { .. } }` shape) is exactly
/// what `constructs` exists to record, not noise.
fn handle_record_expr(
    w: &mut Walker<'_, '_>,
    vfs_file_id: VfsFileId,
    caller_symbol: SymbolId,
    record_expr: &ast::RecordExpr,
) -> Result<()> {
    let Some(path) = record_expr.path() else {
        return Ok(());
    };
    let Some(resolution) = w.sema.resolve_path(&path) else {
        return Ok(());
    };
    let adt = match resolution {
        PathResolution::Def(hir::ModuleDef::Adt(adt)) => adt,
        PathResolution::Def(hir::ModuleDef::EnumVariant(variant)) => {
            hir::Adt::Enum(variant.parent_enum(w.emitter.db))
        }
        PathResolution::SelfType(imp) => match imp.self_ty(w.emitter.db).as_adt() {
            Some(adt) => adt,
            None => return Ok(()),
        },
        _ => return Ok(()),
    };
    let Some(target_symbol) = w.emitter.adt_symbol_or_stub(adt)? else {
        return Ok(());
    };
    let span = span_for_file_range(w.emitter, vfs_file_id, record_expr.syntax().text_range())?;
    w.emitter
        .push_relation(caller_symbol, RelationKind::Constructs, target_symbol, span)?;
    Ok(())
}

// ---------------------------------------------------------------------
// Body walk
// ---------------------------------------------------------------------

/// Recursively walks `node` (a function or closure body, or any of its
/// descendants), attributing every call it finds to `caller_symbol`.
/// `enclosing_function` is the nearest *named* function containing `node`
/// (used by the observed-instantiation search, which reasons about that
/// function's own parameter list even when the immediate caller is a
/// nested closure).
fn walk_node(
    w: &mut Walker<'_, '_>,
    vfs_file_id: VfsFileId,
    enclosing_function: hir::Function,
    caller_symbol: SymbolId,
    caller_path: &str,
    node: &SyntaxNode,
) -> Result<()> {
    if let Some(await_expr) = ast::AwaitExpr::cast(node.clone()) {
        if let Some(inner) = await_expr.expr() {
            let target = dispatch_call_like(
                w,
                vfs_file_id,
                enclosing_function,
                caller_symbol,
                caller_path,
                &inner,
            )?;
            if let Some(target_symbol) = target {
                w.emitter.push_relation(
                    caller_symbol,
                    RelationKind::Awaits,
                    target_symbol,
                    None,
                )?;
            }
            for child in inner.syntax().children() {
                walk_node(
                    w,
                    vfs_file_id,
                    enclosing_function,
                    caller_symbol,
                    caller_path,
                    &child,
                )?;
            }
        }
        return Ok(());
    }

    if let Some(closure) = ast::ClosureExpr::cast(node.clone()) {
        let (closure_symbol, closure_path) =
            get_or_create_closure_symbol(w, caller_path, &closure)?;
        if let Some(closure_body) = closure.body() {
            walk_node(
                w,
                vfs_file_id,
                enclosing_function,
                closure_symbol,
                &closure_path,
                closure_body.syntax(),
            )?;
        }
        return Ok(());
    }

    if let Some(macro_call) = ast::MacroCall::cast(node.clone()) {
        handle_macro_call(w, vfs_file_id, caller_symbol, &macro_call)?;
        return Ok(());
    }

    // `contains_unsafe_operation` (docs/semantic-model.md Phase 13a): a
    // self-edge, syntactic in extraction method -- it flags the presence of
    // an `unsafe` block without classifying which operation inside it is
    // actually unsafe. The `unsafe fn` case is handled once per function in
    // `walk_crate_bodies`, before this recursive walk starts.
    if let Some(block) = ast::BlockExpr::cast(node.clone())
        && block.unsafe_token().is_some()
    {
        let span = span_for_file_range(w.emitter, vfs_file_id, node.text_range())?;
        w.emitter.push_relation(
            caller_symbol,
            RelationKind::ContainsUnsafeOperation,
            caller_symbol,
            span,
        )?;
    }

    if let Some(path_expr) = ast::PathExpr::cast(node.clone()) {
        handle_static_access(w, vfs_file_id, caller_symbol, &path_expr)?;
    }

    if let Some(record_expr) = ast::RecordExpr::cast(node.clone()) {
        handle_record_expr(w, vfs_file_id, caller_symbol, &record_expr)?;
    }

    if let Some(path_type) = ast::PathType::cast(node.clone()) {
        let self_adt = enclosing_self_adt(w.emitter.db, enclosing_function);
        emit_path_type_reference(w, vfs_file_id, caller_symbol, self_adt, &path_type)?;
    }

    if let Some(expr) = ast::Expr::cast(node.clone())
        && matches!(expr, ast::Expr::CallExpr(_) | ast::Expr::MethodCallExpr(_))
    {
        dispatch_call_like(
            w,
            vfs_file_id,
            enclosing_function,
            caller_symbol,
            caller_path,
            &expr,
        )?;
    }

    for child in node.children() {
        walk_node(
            w,
            vfs_file_id,
            enclosing_function,
            caller_symbol,
            caller_path,
            &child,
        )?;
    }
    Ok(())
}

/// Resolves and emits a call fact for `expr` when it is a call-like
/// expression (`CallExpr`/`MethodCallExpr`), returning the single `Must`
/// target symbol when resolution was exact (used by the `AwaitExpr`
/// handler to link an `awaits` relation to the awaited call's target).
/// Returns `Ok(None)` both for non-call expressions and for calls that
/// resolved to a candidate set or stayed unresolved.
fn dispatch_call_like(
    w: &mut Walker<'_, '_>,
    vfs_file_id: VfsFileId,
    enclosing_function: hir::Function,
    caller_symbol: SymbolId,
    caller_path: &str,
    expr: &ast::Expr,
) -> Result<Option<SymbolId>> {
    match expr {
        ast::Expr::MethodCallExpr(call) => {
            handle_method_call(w, vfs_file_id, enclosing_function, caller_symbol, call)
        }
        ast::Expr::CallExpr(call) => handle_call_expr(
            w,
            vfs_file_id,
            enclosing_function,
            caller_symbol,
            caller_path,
            call,
        ),
        _ => Ok(None),
    }
}

// ---------------------------------------------------------------------
// Static access: `accesses_global_state`
// ---------------------------------------------------------------------

/// Resolves `path_expr` and, if it names a `static` item this worker has a
/// symbol for, emits an `accesses_global_state` self -> target edge from
/// `caller_symbol` to the static's own symbol (docs/semantic-model.md Phase
/// 13a). Every static counts, read or write, mutable or not: a `static`
/// binding is shared global state regardless of mutability, and cheaply
/// distinguishing interior-mutable statics from plain ones is not attempted
/// here.
fn handle_static_access(
    w: &mut Walker<'_, '_>,
    vfs_file_id: VfsFileId,
    caller_symbol: SymbolId,
    path_expr: &ast::PathExpr,
) -> Result<()> {
    let Some(path) = path_expr.path() else {
        return Ok(());
    };
    let Some(PathResolution::Def(hir::ModuleDef::Static(statik))) = w.sema.resolve_path(&path)
    else {
        return Ok(());
    };
    let Some(&(target_symbol, _)) = w.emitter.statics_by_def.get(&statik) else {
        return Ok(());
    };
    let span = span_for_file_range(w.emitter, vfs_file_id, path_expr.syntax().text_range())?;
    w.emitter.push_relation(
        caller_symbol,
        RelationKind::AccessesGlobalState,
        target_symbol,
        span,
    )?;
    Ok(())
}

// ---------------------------------------------------------------------
// Method calls: inherent, static trait dispatch, trait objects, generic
// bounds
// ---------------------------------------------------------------------

fn handle_method_call(
    w: &mut Walker<'_, '_>,
    vfs_file_id: VfsFileId,
    enclosing_function: hir::Function,
    caller_symbol: SymbolId,
    call: &ast::MethodCallExpr,
) -> Result<Option<SymbolId>> {
    let Some(resolved) = w.sema.resolve_method_call(call) else {
        return Ok(None);
    };
    let Some(span) = span_for_file_range(w.emitter, vfs_file_id, call.syntax().text_range())?
    else {
        return Ok(None);
    };

    if is_option_or_result_unwrap_or_expect(w.emitter.db, resolved)
        && let Some(stub_symbol) = w.emitter.foreign_function_stub(resolved)?
    {
        w.emitter
            .push_relation(caller_symbol, RelationKind::Panics, stub_symbol, Some(span))?;
    }

    let receiver_ty = call
        .receiver()
        .and_then(|receiver| w.sema.type_of_expr(&receiver))
        .map(|info| info.original.strip_references());

    match resolved
        .as_assoc_item(w.emitter.db)
        .map(|item| item.container(w.emitter.db))
    {
        Some(AssocItemContainer::Impl(imp)) => {
            let Some(target_symbol) = w.emitter.foreign_function_stub(resolved)? else {
                return Ok(None);
            };
            if let Some(trait_) = imp.trait_(w.emitter.db) {
                let name = resolved.name(w.emitter.db);
                let declared = trait_method_symbol(w.emitter, trait_, &name)?;
                let receiver_type = match &receiver_ty {
                    Some(ty) => Some(intern_receiver_type(w.emitter, ty)?),
                    None => None,
                };
                w.emitter.emit_call(
                    caller_symbol,
                    span,
                    None,
                    DispatchKind::RustTraitStatic,
                    declared,
                    receiver_type,
                    Resolution::Exact,
                    vec![(target_symbol, EdgeModality::Must)],
                )?;
            } else {
                w.emitter.emit_call(
                    caller_symbol,
                    span,
                    None,
                    DispatchKind::RustInherentMethod,
                    None,
                    None,
                    Resolution::Exact,
                    vec![(target_symbol, EdgeModality::Must)],
                )?;
            }
            Ok(Some(target_symbol))
        }
        Some(AssocItemContainer::Trait(trait_)) => handle_trait_container_call(
            w,
            enclosing_function,
            caller_symbol,
            span,
            trait_,
            resolved,
            receiver_ty.as_ref(),
            call,
        ),
        None => Ok(None),
    }
}

/// The `AssocItemContainer::Trait` arm of [`handle_method_call`], factored
/// out to keep that function under the workspace's function-length lint:
/// classifies a method call that resolved to a trait's own method (dyn
/// dispatch along the receiver's autoderef chain, generic-bound dispatch,
/// opaque `impl Trait` dispatch, or a default-body trait method on a
/// concrete receiver).
#[expect(
    clippy::too_many_arguments,
    reason = "a private helper carrying handle_method_call's own locals"
)]
fn handle_trait_container_call(
    w: &mut Walker<'_, '_>,
    enclosing_function: hir::Function,
    caller_symbol: SymbolId,
    span: SourceSpan,
    trait_: hir::Trait,
    resolved: hir::Function,
    receiver_ty: Option<&hir::Type<'_>>,
    call: &ast::MethodCallExpr,
) -> Result<Option<SymbolId>> {
    // Dyn-ness must be tested along the receiver's AUTODEREF chain,
    // not only on the syntactic receiver type: `updater.run(..)`
    // with `updater: Arc<dyn Runner>` resolves through `Arc`'s
    // `Deref` to the trait method, but `Arc<dyn Runner>` itself is
    // an ADT, so an `as_dyn_trait`-only check classified nothing --
    // and the call was silently dropped, violating the
    // unknowns-stay-visible contract (dogfooding finding
    // 2026-08-10, found hand-labeling plan item 1's ground truth:
    // `codekb_mcp::state`'s `Arc<dyn UpdateRunner>` job call was
    // absent from callers/frontier/empty-candidates alike).
    // `autoderef` yields the type itself first, so the plain
    // `&dyn Trait` case (stripped to `dyn Trait` above) still
    // matches on the first step exactly as before.
    let dyn_trait = receiver_ty.and_then(|ty| {
        ty.autoderef(w.emitter.db)
            .find_map(|step| step.as_dyn_trait())
    });
    if let Some(dyn_trait) = dyn_trait {
        let name = resolved.name(w.emitter.db);
        emit_trait_object_call(w, caller_symbol, span, dyn_trait, &name)?;
        Ok(None)
    } else if receiver_ty.is_some_and(|ty| ty.as_type_param(w.emitter.db).is_some()) {
        handle_generic_bound_call(
            w,
            enclosing_function,
            caller_symbol,
            span,
            trait_,
            resolved,
            call,
        )
    } else if receiver_ty.is_some_and(|ty| ty.as_impl_traits(w.emitter.db).is_some()) {
        // `impl Trait` opaque receiver: the concrete type is
        // deliberately hidden, so model the dispatch like a trait
        // object -- a candidate set over the trait's impls, never a
        // guessed single target (modality must not be stronger than
        // the evidence).
        let name = resolved.name(w.emitter.db);
        emit_trait_object_call(w, caller_symbol, span, trait_, &name)?;
        Ok(None)
    } else if resolved.has_body(w.emitter.db) {
        // A concrete receiver resolving to the trait's own method:
        // a default-body trait method no impl overrides. Static
        // dispatch to that default body, exactly like an impl
        // method (`Must`), with the trait's declaration recorded as
        // the declared target.
        let Some(target_symbol) = w.emitter.foreign_function_stub(resolved)? else {
            return Ok(None);
        };
        let name = resolved.name(w.emitter.db);
        let declared = trait_method_symbol(w.emitter, trait_, &name)?;
        let receiver_type = match receiver_ty {
            Some(ty) => Some(intern_receiver_type(w.emitter, ty)?),
            None => None,
        };
        w.emitter.emit_call(
            caller_symbol,
            span,
            None,
            DispatchKind::RustTraitStatic,
            declared,
            receiver_type,
            Resolution::Exact,
            vec![(target_symbol, EdgeModality::Must)],
        )?;
        Ok(Some(target_symbol))
    } else {
        // A bodyless trait method resolved against a receiver that
        // is neither dyn (along autoderef), a type parameter, nor
        // opaque: no known Rust construction produces this (a
        // concrete implementing type resolves to its impl's method
        // instead). Left unemitted; the differential eval harness
        // (codekb-bench eval) exists to surface such a case if one
        // ever appears in practice.
        Ok(None)
    }
}

/// Looks up (or, when `trait_` is not one of this crate's own definitions,
/// stubs -- see [`Emitter::foreign_function_stub`]) the [`SymbolId`] of
/// `trait_`'s own declared method named `name`.
fn trait_method_symbol(
    emitter: &mut Emitter<'_>,
    trait_: hir::Trait,
    name: &hir::Name,
) -> Result<Option<SymbolId>> {
    let Some(f) = trait_.function(emitter.db, name.clone()) else {
        return Ok(None);
    };
    emitter.foreign_function_stub(f)
}

/// Whether `resolved` is exactly `Option`/`Result`'s own inherent
/// `unwrap`/`expect` method (docs/semantic-model.md Phase 13a `panics`:
/// index-out-of-bounds and arithmetic-overflow panics have no method call
/// at their site at all and are not detected this way). The stub symbol
/// itself is built generically by [`Emitter::foreign_function_stub`] --
/// same as any other cross-crate resolved call target -- which reproduces
/// the identical `"core::option::Option::{unwrap,expect}"`/
/// `"core::result::Result::{unwrap,expect}"` path this predicate used to
/// build by hand, since `Option`/`Result::unwrap`/`expect` are ordinary
/// inherent impl methods from that mechanism's point of view.
fn is_option_or_result_unwrap_or_expect(db: &RootDatabase, resolved: hir::Function) -> bool {
    let method_name = resolved.name(db);
    if !matches!(method_name.as_str(), "unwrap" | "expect") {
        return false;
    }
    let Some(AssocItemContainer::Impl(imp)) =
        resolved.as_assoc_item(db).map(|item| item.container(db))
    else {
        return false;
    };
    let Some(hir::Adt::Enum(en)) = imp.self_ty(db).as_adt() else {
        return false;
    };
    if en
        .module(db)
        .krate(db)
        .display_name(db)
        .map(|n| n.to_string())
        != Some("core".to_owned())
    {
        return false;
    }
    matches!(en.name(db).as_str(), "Option" | "Result")
}

/// Interns `ty` as a receiver type, preferring the crate-rooted semantic
/// path already recorded for a local `Adt` over rust-analyzer's own
/// `Display` rendering (which does not consistently include the crate-
/// rooted path fixtures expect).
fn intern_receiver_type(emitter: &mut Emitter<'_>, ty: &hir::Type<'_>) -> Result<TypeId> {
    let local_adt_path = ty
        .as_adt()
        .and_then(|adt| emitter.adt_paths.get(&adt).cloned());
    if let Some((symbol_id, path)) = local_adt_path {
        return emitter.intern_type(path, Some(symbol_id));
    }
    let name = ty.display(emitter.db, emitter.display_target).to_string();
    emitter.intern_type(name, None)
}

/// Emits a `rust_trait_object` candidate-set call: `declared_target` is the
/// trait's own method, `receiver_type` is `"dyn <trait path>"`, and the
/// candidate set lists every impl of `dyn_trait` in this crate.
/// Completeness follows docs/semantic-model.md section 3.2 via
/// [`Emitter::is_lib_target`]: a `pub` trait declared in a `lib` target is
/// reachable by other crates (`RepositoryLocal`); any other case -- a
/// non-`pub` trait, or a trait declared in a `bin` target (nothing can
/// depend on a binary artifact regardless of the trait's own visibility)
/// -- means every implementor must already be in this crate
/// (`CompleteWithinRepository`).
fn emit_trait_object_call(
    w: &mut Walker<'_, '_>,
    caller_symbol: SymbolId,
    span: SourceSpan,
    dyn_trait: hir::Trait,
    method_name: &hir::Name,
) -> Result<()> {
    let declared = trait_method_symbol(w.emitter, dyn_trait, method_name)?;
    let trait_path = w
        .emitter
        .trait_paths
        .get(&dyn_trait)
        .map(|(_, path)| path.clone());
    let receiver_type = match trait_path {
        Some(path) => Some(w.emitter.intern_type(format!("dyn {path}"), None)?),
        None => None,
    };

    let is_public = matches!(dyn_trait.visibility(w.emitter.db), hir::Visibility::Public);
    let completeness = if is_public && w.emitter.is_lib_target {
        CandidateCompleteness::RepositoryLocal
    } else {
        CandidateCompleteness::CompleteWithinRepository
    };

    let mut targets = Vec::new();
    for imp in hir::Impl::all_in_crate(w.emitter.db, w.emitter.krate) {
        if imp.trait_(w.emitter.db) != Some(dyn_trait) {
            continue;
        }
        // Same-crate half of plan/codekb.md item 28's fix: an impl that
        // only exists in a build with `cfg(test)` enabled (a test-double
        // impl, e.g. a `PanicRunner`-style `CommandRunner` in a
        // `#[cfg(test)] mod tests`) can never be constructed from a
        // non-test binary, so it must not be offered as a candidate here.
        // `crate::emit::impl_is_test_gated` also drives the `TestGated`
        // relation `emit_impl` records on each of `imp`'s associated
        // items -- `codekb-normalize`'s cross-context widening consults
        // that relation for the other half, candidates reached only
        // through another crate's `overrides` chain.
        if crate::emit::impl_is_test_gated(w.emitter.db, imp) {
            continue;
        }
        for item in imp.items(w.emitter.db) {
            if let AssocItem::Function(f) = item
                && f.name(w.emitter.db) == *method_name
                && let Some(&(target_symbol, _)) = w.emitter.functions_by_def.get(&f)
            {
                targets.push((target_symbol, EdgeModality::May));
            }
        }
    }

    w.emitter.emit_call(
        caller_symbol,
        span,
        None,
        DispatchKind::RustTraitObject,
        declared,
        receiver_type,
        Resolution::CandidateSet(completeness),
        targets,
    )?;
    Ok(())
}

/// Resolves a method call on a generic, trait-bounded receiver (e.g.
/// `t.area()` inside `fn generic<T: Shape>(t: &T)`) via the
/// observed-instantiation contract: find a call site elsewhere in the
/// crate that instantiates `enclosing_function` with a concrete argument
/// at the receiver's parameter position, resolve that argument's concrete
/// type, and record both `satisfies_bound` (concrete type -> trait) and
/// the call's `Must` target (that type's impl method) at the *original*,
/// still-generic call site. Returns `Ok(None)` -- not a records-as-
/// unresolved outcome, since "no observed instantiation" is a coverage gap
/// this worker does not attempt to classify -- whenever any step of that
/// chain fails to find a value.
fn handle_generic_bound_call(
    w: &mut Walker<'_, '_>,
    enclosing_function: hir::Function,
    caller_symbol: SymbolId,
    span: SourceSpan,
    trait_: hir::Trait,
    trait_method: hir::Function,
    call: &ast::MethodCallExpr,
) -> Result<Option<SymbolId>> {
    let Some(receiver_expr) = call.receiver() else {
        return Ok(None);
    };
    let Some(index) = local_param_index(w, &receiver_expr, enclosing_function) else {
        return Ok(None);
    };
    let Some((_, _, arg_expr)) = find_observed_argument(w, enclosing_function, index) else {
        return Ok(None);
    };
    let Some(concrete_ty) = w
        .sema
        .type_of_expr(&arg_expr)
        .map(|info| info.original.strip_references())
    else {
        return Ok(None);
    };
    let Some(adt) = concrete_ty.as_adt() else {
        return Ok(None);
    };
    let Some(&(adt_symbol, _)) = w.emitter.adt_paths.get(&adt) else {
        return Ok(None);
    };
    let Some(&(trait_symbol, _)) = w.emitter.trait_paths.get(&trait_) else {
        return Ok(None);
    };

    let method_name = trait_method.name(w.emitter.db);
    let target_fn = hir::Impl::all_in_crate(w.emitter.db, w.emitter.krate)
        .into_iter()
        .find(|imp| {
            imp.trait_(w.emitter.db) == Some(trait_)
                && imp.self_ty(w.emitter.db).as_adt() == Some(adt)
        })
        .and_then(|imp| {
            imp.items(w.emitter.db)
                .into_iter()
                .find_map(|item| match item {
                    AssocItem::Function(f) if f.name(w.emitter.db) == method_name => Some(f),
                    _ => None,
                })
        });
    let Some(target_fn) = target_fn else {
        return Ok(None);
    };
    let Some(&(target_symbol, _)) = w.emitter.functions_by_def.get(&target_fn) else {
        return Ok(None);
    };

    w.emitter.push_relation(
        adt_symbol,
        RelationKind::SatisfiesBound,
        trait_symbol,
        Some(span),
    )?;
    let declared = w
        .emitter
        .functions_by_def
        .get(&trait_method)
        .map(|(id, _)| *id);
    w.emitter.emit_call(
        caller_symbol,
        span,
        None,
        DispatchKind::RustTraitStatic,
        declared,
        None,
        Resolution::Exact,
        vec![(target_symbol, EdgeModality::Must)],
    )?;
    Ok(Some(target_symbol))
}

/// If `expr` is a bare reference to a parameter of `function`, returns that
/// parameter's index (matching `Function::params_without_self`'s
/// ordering, which is also how `ast::ArgList::args`/`ast::MethodCallExpr`'s
/// argument lists are ordered).
fn local_param_index(
    w: &Walker<'_, '_>,
    expr: &ast::Expr,
    function: hir::Function,
) -> Option<usize> {
    let ast::Expr::PathExpr(path_expr) = expr else {
        return None;
    };
    let path = path_expr.path()?;
    let Some(PathResolution::Local(local)) = w.sema.resolve_path(&path) else {
        return None;
    };
    if !local.is_param(w.emitter.db) {
        return None;
    }
    function
        .params_without_self(w.emitter.db)
        .into_iter()
        .position(|p| p.as_local(w.emitter.db) == Some(local))
}

/// Searches every function body in the crate other than `target_fn` itself
/// for a direct call site to `target_fn`, returning the calling function,
/// the file it lives in, and the concrete argument expression passed at
/// `param_index` the first time one is found. See the module doc comment's
/// "observed-instantiation calls" simplification for why only the first
/// match is used.
fn find_observed_argument(
    w: &Walker<'_, '_>,
    target_fn: hir::Function,
    param_index: usize,
) -> Option<(hir::Function, VfsFileId, ast::Expr)> {
    for (candidate_fn, fn_node, vfs_file_id) in w.all_fns {
        if *candidate_fn == target_fn {
            continue;
        }
        let Some(body) = fn_node.body() else {
            continue;
        };
        for node in body.syntax().descendants() {
            let Some(call) = ast::CallExpr::cast(node) else {
                continue;
            };
            let Some(ast::Expr::PathExpr(path_expr)) = call.expr() else {
                continue;
            };
            let Some(path) = path_expr.path() else {
                continue;
            };
            let Some(PathResolution::Def(hir::ModuleDef::Function(f))) = w.sema.resolve_path(&path)
            else {
                continue;
            };
            if f != target_fn {
                continue;
            }
            if let Some(arg) = call
                .arg_list()
                .and_then(|args| args.args().nth(param_index))
            {
                return Some((*candidate_fn, *vfs_file_id, arg));
            }
        }
    }
    None
}

// ---------------------------------------------------------------------
// Path calls: direct, foreign function, UFCS trait-static, and calls
// through a local (closures, function pointers, dynamic loading)
// ---------------------------------------------------------------------

fn handle_call_expr(
    w: &mut Walker<'_, '_>,
    vfs_file_id: VfsFileId,
    enclosing_function: hir::Function,
    caller_symbol: SymbolId,
    caller_path: &str,
    call: &ast::CallExpr,
) -> Result<Option<SymbolId>> {
    let Some(callee) = call.expr() else {
        return Ok(None);
    };
    let ast::Expr::PathExpr(path_expr) = &callee else {
        return Ok(None);
    };
    let Some(path) = path_expr.path() else {
        return Ok(None);
    };
    let Some(span) = span_for_file_range(w.emitter, vfs_file_id, call.syntax().text_range())?
    else {
        return Ok(None);
    };

    match w.sema.resolve_path(&path) {
        Some(PathResolution::Def(hir::ModuleDef::Function(f))) => {
            if let Some((spawn_crate, spawn_path)) =
                std_thread_spawn_path(w.emitter.db, w.emitter.krate, f)
            {
                return handle_thread_spawn_call(
                    w,
                    caller_symbol,
                    caller_path,
                    span,
                    spawn_crate,
                    spawn_path,
                    call,
                );
            }
            handle_resolved_function_call(w, span, caller_symbol, &path, f)
        }
        Some(PathResolution::Local(local)) => {
            handle_call_through_local(w, enclosing_function, caller_symbol, span, &callee, local)
        }
        _ => Ok(None),
    }
}

// ---------------------------------------------------------------------
// `std::thread::spawn`: `spawns`
// ---------------------------------------------------------------------

/// Returns `("std", "std::thread::spawn")` (or the `core` alias) when `f`
/// resolves to exactly that function, else `None`. Detection is by `f`'s
/// canonical *public* import path -- not the raw module `f` happens to be
/// physically defined in (standard-library internals routinely define a
/// public function in a private submodule and re-export it, e.g. `spawn` is
/// actually defined in `std::thread::functions` and re-exported as
/// `pub use functions::spawn;` from `std::thread`), and not call-site text,
/// so it recognizes the target regardless of how the call names it
/// (`std::thread::spawn(...)`, `thread::spawn(...)` after `use
/// std::thread;`, or a direct `use std::thread::spawn;` import).
/// [`hir::Module::find_path`] (the same query IDE "auto-import" features
/// use) resolves that public path, following re-exports correctly.
fn std_thread_spawn_path(
    db: &RootDatabase,
    krate: hir::Crate,
    f: hir::Function,
) -> Option<(String, String)> {
    if f.name(db).as_str() != "spawn" {
        return None;
    }
    let item = hir::ItemInNs::Values(hir::ModuleDef::Function(f));
    let cfg = hir::FindPathConfig {
        prefer_no_std: false,
        prefer_prelude: false,
        prefer_absolute: false,
        allow_unstable: false,
    };
    let path = krate.root_module(db).find_path(db, item, cfg)?;
    let mut names = path.segments().iter().map(hir::Name::as_str);
    match (names.next(), names.next(), names.next(), names.next()) {
        (Some(crate_name @ ("std" | "core")), Some("thread"), Some("spawn"), None) => Some((
            crate_name.to_owned(),
            format!("{crate_name}::thread::spawn"),
        )),
        _ => None,
    }
}

/// Emits the `direct` call-site fact for a `std::thread::spawn`/
/// `core::thread::spawn` call (`spawn_stub_symbol`, a stub created on first use
/// since this worker never walks `std`'s own definitions -- see
/// [`crate::emit::Emitter::push_external_function_stub`]) plus the `spawns`
/// effect relation: `object` is the spawned closure's own symbol when the
/// sole argument is a closure literal defined right there in the call (the
/// same bounded local-initializer-chain walk as
/// [`resolve_to_closure_literal`]), else the `spawn` callee stub itself.
/// Runtime spawners other than `std::thread::spawn` (tokio, rayon, ...) are
/// project policy, out of this core rule's scope (docs/semantic-model.md
/// `spawns`: "recognized thread/task spawn through the standard APIs").
fn handle_thread_spawn_call(
    w: &mut Walker<'_, '_>,
    caller_symbol: SymbolId,
    caller_path: &str,
    span: SourceSpan,
    spawn_crate: String,
    spawn_path: String,
    call: &ast::CallExpr,
) -> Result<Option<SymbolId>> {
    let spawn_stub_symbol = w
        .emitter
        .push_external_function_stub(spawn_crate, spawn_path)?;
    w.emitter.emit_call(
        caller_symbol,
        span,
        None,
        DispatchKind::Direct,
        None,
        None,
        Resolution::Exact,
        vec![(spawn_stub_symbol, EdgeModality::Must)],
    )?;

    let closure_literal = call
        .arg_list()
        .and_then(|args| args.args().next())
        .and_then(|arg| resolve_to_closure_literal(w, arg));
    let object = match closure_literal {
        Some(closure_expr) => get_or_create_closure_symbol(w, caller_path, &closure_expr)?.0,
        None => spawn_stub_symbol,
    };
    w.emitter
        .push_relation(caller_symbol, RelationKind::Spawns, object, Some(span))?;
    Ok(Some(spawn_stub_symbol))
}

fn handle_resolved_function_call(
    w: &mut Walker<'_, '_>,
    span: SourceSpan,
    caller_symbol: SymbolId,
    path: &ast::Path,
    f: hir::Function,
) -> Result<Option<SymbolId>> {
    if f.extern_block(w.emitter.db).is_some() {
        return handle_foreign_function_call(w, span, caller_symbol, f);
    }
    match f
        .as_assoc_item(w.emitter.db)
        .map(|item| item.container(w.emitter.db))
    {
        None => handle_free_function_call(w, span, caller_symbol, f),
        Some(AssocItemContainer::Impl(imp)) => {
            handle_impl_method_call(w, span, caller_symbol, imp, f)
        }
        Some(AssocItemContainer::Trait(trait_)) => {
            handle_ufcs_trait_call(w, span, caller_symbol, path, trait_, f)
        }
    }
}

fn handle_foreign_function_call(
    w: &mut Walker<'_, '_>,
    span: SourceSpan,
    caller_symbol: SymbolId,
    f: hir::Function,
) -> Result<Option<SymbolId>> {
    let Some(&(target_symbol, _)) = w.emitter.functions_by_def.get(&f) else {
        return Ok(None);
    };
    w.emitter.emit_call(
        caller_symbol,
        span,
        None,
        DispatchKind::ForeignFunction,
        None,
        None,
        Resolution::Exact,
        vec![(target_symbol, EdgeModality::Must)],
    )?;
    w.emitter.push_relation(
        caller_symbol,
        RelationKind::CrossesFfiBoundary,
        target_symbol,
        Some(span),
    )?;
    Ok(Some(target_symbol))
}

fn handle_free_function_call(
    w: &mut Walker<'_, '_>,
    span: SourceSpan,
    caller_symbol: SymbolId,
    f: hir::Function,
) -> Result<Option<SymbolId>> {
    let Some(target_symbol) = w.emitter.foreign_function_stub(f)? else {
        return Ok(None);
    };
    w.emitter.emit_call(
        caller_symbol,
        span,
        None,
        DispatchKind::Direct,
        None,
        None,
        Resolution::Exact,
        vec![(target_symbol, EdgeModality::Must)],
    )?;
    Ok(Some(target_symbol))
}

fn handle_impl_method_call(
    w: &mut Walker<'_, '_>,
    span: SourceSpan,
    caller_symbol: SymbolId,
    imp: hir::Impl,
    f: hir::Function,
) -> Result<Option<SymbolId>> {
    let Some(target_symbol) = w.emitter.foreign_function_stub(f)? else {
        return Ok(None);
    };
    if let Some(trait_) = imp.trait_(w.emitter.db) {
        let name = f.name(w.emitter.db);
        let declared = trait_method_symbol(w.emitter, trait_, &name)?;
        w.emitter.emit_call(
            caller_symbol,
            span,
            None,
            DispatchKind::RustTraitStatic,
            declared,
            None,
            Resolution::Exact,
            vec![(target_symbol, EdgeModality::Must)],
        )?;
    } else {
        w.emitter.emit_call(
            caller_symbol,
            span,
            None,
            DispatchKind::RustInherentMethod,
            None,
            None,
            Resolution::Exact,
            vec![(target_symbol, EdgeModality::Must)],
        )?;
    }
    Ok(Some(target_symbol))
}

/// A UFCS call naming a trait directly (`<Type as Trait>::method(...)` or
/// `Trait::method(...)`, resolved by name resolution straight to the
/// trait's own declaration rather than any concrete impl): resolves the
/// concrete impl for the UFCS qualifier's type when one exists in this
/// crate, else records the site unresolved via
/// [`classify_missing_impl_reason`].
fn handle_ufcs_trait_call(
    w: &mut Walker<'_, '_>,
    span: SourceSpan,
    caller_symbol: SymbolId,
    path: &ast::Path,
    trait_: hir::Trait,
    f: hir::Function,
) -> Result<Option<SymbolId>> {
    let name = f.name(w.emitter.db);
    let declared = trait_method_symbol(w.emitter, trait_, &name)?;
    if let Some(target_symbol) = resolve_ufcs_trait_impl(w, path, trait_, &name)? {
        w.emitter.emit_call(
            caller_symbol,
            span,
            None,
            DispatchKind::RustTraitStatic,
            declared,
            None,
            Resolution::Exact,
            vec![(target_symbol, EdgeModality::Must)],
        )?;
        return Ok(Some(target_symbol));
    }
    let reason = classify_missing_impl_reason(w, path);
    w.emitter.emit_call(
        caller_symbol,
        span,
        None,
        DispatchKind::Unknown,
        declared,
        None,
        Resolution::Unresolved(reason),
        Vec::new(),
    )?;
    Ok(None)
}

/// Resolves a UFCS trait-qualified call (`<Type as Trait>::method(...)`) to
/// the concrete impl method selected for `Type`: first among impls declared
/// in this crate, then -- when `Type` itself belongs to a different crate --
/// among that crate's own impls too (the orphan rules place a trait impl in
/// either the trait's crate or the type's crate; this worker does not also
/// walk the trait's own crate's impls when neither this crate nor the
/// type's owns it, a narrower gap than what this task requires). A
/// cross-crate hit is routed through [`Emitter::foreign_function_stub`]
/// exactly like every other resolved call target.
fn resolve_ufcs_trait_impl(
    w: &mut Walker<'_, '_>,
    path: &ast::Path,
    trait_: hir::Trait,
    method_name: &hir::Name,
) -> Result<Option<SymbolId>> {
    let Some(qualifier_ty_node) = ufcs_qualifier_type(path) else {
        return Ok(None);
    };
    let Some(resolved_ty) = w.sema.resolve_type(&qualifier_ty_node) else {
        return Ok(None);
    };
    let Some(adt) = resolved_ty.as_adt() else {
        return Ok(None);
    };

    let local_krate = w.emitter.krate;
    let adt_krate = adt.module(w.emitter.db).krate(w.emitter.db);
    let mut krates = vec![local_krate];
    if adt_krate != local_krate {
        krates.push(adt_krate);
    }

    for krate in krates {
        let found = hir::Impl::all_in_crate(w.emitter.db, krate)
            .into_iter()
            .find(|imp| {
                imp.trait_(w.emitter.db) == Some(trait_)
                    && imp.self_ty(w.emitter.db).as_adt() == Some(adt)
            })
            .and_then(|imp| {
                imp.items(w.emitter.db)
                    .into_iter()
                    .find_map(|item| match item {
                        AssocItem::Function(f) if f.name(w.emitter.db) == *method_name => Some(f),
                        _ => None,
                    })
            });
        if let Some(f) = found {
            return w.emitter.foreign_function_stub(f);
        }
    }
    Ok(None)
}

/// Extracts the `Type` node out of a UFCS path's leading `<Type as
/// Trait>` qualifier, when `path` has one.
fn ufcs_qualifier_type(path: &ast::Path) -> Option<ast::Type> {
    let qualifier = path.qualifier()?;
    let segment = qualifier.segment()?;
    let anchor = segment.type_anchor()?;
    anchor.ty()
}

/// Handles a `CallExpr` whose callee is a local variable: dynamic-loading
/// provenance takes priority over everything else (a `dlsym`-derived
/// function pointer is unsupported regardless of its declared type), then
/// a generic `Fn`-bounded parameter is resolved via the observed-
/// instantiation search (matching [`handle_generic_bound_call`]'s
/// contract), and anything else falls back to `unknown_function_pointer_target`
/// -- deliberately including a concretely-typed `fn(...)` parameter even
/// when a caller happens to pass a known function, per
/// `fixtures/rust/function_pointers`' own documented contract.
fn handle_call_through_local(
    w: &mut Walker<'_, '_>,
    enclosing_function: hir::Function,
    caller_symbol: SymbolId,
    span: SourceSpan,
    callee: &ast::Expr,
    local: hir::Local<'_>,
) -> Result<Option<SymbolId>> {
    if traces_to_dlsym(w, callee.clone()) {
        w.emitter.emit_call(
            caller_symbol,
            span,
            None,
            DispatchKind::FunctionPointer,
            None,
            None,
            Resolution::Unresolved(ResolutionFailure::UnsupportedDynamicLoading),
            Vec::new(),
        )?;
        return Ok(None);
    }

    if local.is_param(w.emitter.db)
        && local.ty(w.emitter.db).as_type_param(w.emitter.db).is_some()
        && let Some(index) = enclosing_function
            .params_without_self(w.emitter.db)
            .into_iter()
            .position(|p| p.as_local(w.emitter.db) == Some(local))
        && let Some((calling_fn, _, arg_expr)) =
            find_observed_argument(w, enclosing_function, index)
        && let Some(closure_expr) = resolve_to_closure_literal(w, arg_expr)
    {
        let enclosing_path = w
            .emitter
            .functions_by_def
            .get(&calling_fn)
            .map(|(_, path)| path.clone());
        if let Some(enclosing_path) = enclosing_path {
            let (closure_symbol, _) =
                get_or_create_closure_symbol(w, &enclosing_path, &closure_expr)?;
            w.emitter.emit_call(
                caller_symbol,
                span,
                None,
                DispatchKind::Closure,
                None,
                None,
                Resolution::Exact,
                vec![(closure_symbol, EdgeModality::Must)],
            )?;
            return Ok(Some(closure_symbol));
        }
    }

    w.emitter.emit_call(
        caller_symbol,
        span,
        None,
        DispatchKind::FunctionPointer,
        None,
        None,
        Resolution::Unresolved(ResolutionFailure::UnknownFunctionPointerTarget),
        Vec::new(),
    )?;
    Ok(None)
}

/// Follows a bounded local-variable initializer chain from `expr`, looking
/// for a `dlsym` extern call at the end of it: `PathExpr`s to a local
/// resolve to that local's own `let` initializer and continue from there;
/// a call to a function named `transmute` continues from its first
/// argument (the one wrapper this worker understands, matching
/// `fixtures/rust/dynamic_loading`'s `std::mem::transmute(sym)`); anything
/// else stops the search. Bounded to 16 hops so a pathological chain
/// cannot loop forever.
fn traces_to_dlsym(w: &Walker<'_, '_>, mut expr: ast::Expr) -> bool {
    for _ in 0..16 {
        match &expr {
            ast::Expr::ParenExpr(paren) => match paren.expr() {
                Some(inner) => expr = inner,
                None => return false,
            },
            ast::Expr::PathExpr(path_expr) => {
                let Some(path) = path_expr.path() else {
                    return false;
                };
                match w.sema.resolve_path(&path) {
                    Some(PathResolution::Local(local)) => {
                        let Some(next) = local_initializer(w, local) else {
                            return false;
                        };
                        expr = next;
                    }
                    Some(PathResolution::Def(hir::ModuleDef::Function(f))) => {
                        return is_dlsym_fn(w.emitter.db, f);
                    }
                    _ => return false,
                }
            }
            ast::Expr::CallExpr(call) => {
                let Some(ast::Expr::PathExpr(callee_path)) = call.expr() else {
                    return false;
                };
                let Some(path) = callee_path.path() else {
                    return false;
                };
                let Some(PathResolution::Def(hir::ModuleDef::Function(f))) =
                    w.sema.resolve_path(&path)
                else {
                    return false;
                };
                if is_dlsym_fn(w.emitter.db, f) {
                    return true;
                }
                if f.name(w.emitter.db).as_str() == "transmute"
                    && let Some(arg) = call.arg_list().and_then(|args| args.args().next())
                {
                    expr = arg;
                } else {
                    return false;
                }
            }
            _ => return false,
        }
    }
    false
}

fn is_dlsym_fn(db: &RootDatabase, f: hir::Function) -> bool {
    f.extern_block(db).is_some() && f.name(db).as_str() == "dlsym"
}

/// Resolves `expr` down to a closure literal via the same bounded
/// local-variable initializer chain as [`traces_to_dlsym`], stopping the
/// moment a `ClosureExpr` is found.
fn resolve_to_closure_literal(w: &Walker<'_, '_>, mut expr: ast::Expr) -> Option<ast::ClosureExpr> {
    for _ in 0..16 {
        match expr {
            ast::Expr::ParenExpr(paren) => expr = paren.expr()?,
            ast::Expr::ClosureExpr(closure) => return Some(closure),
            ast::Expr::PathExpr(path_expr) => {
                let path = path_expr.path()?;
                let PathResolution::Local(local) = w.sema.resolve_path(&path)? else {
                    return None;
                };
                expr = local_initializer(w, local)?;
            }
            _ => return None,
        }
    }
    None
}

/// The initializer expression of `local`'s `let` binding, when it has
/// exactly the shape this worker understands (a single `ast::IdentPat`
/// bound by a `let` statement with an initializer -- not a parameter, not
/// a destructuring pattern, not a `let else`/`for`/`if let` binding).
fn local_initializer(w: &Walker<'_, '_>, local: hir::Local<'_>) -> Option<ast::Expr> {
    let source = local.sources(w.emitter.db).into_iter().next()?;
    let ident_pat = source.as_ident_pat()?;
    let let_stmt = ident_pat
        .syntax()
        .ancestors()
        .find_map(ast::LetStmt::cast)?;
    let_stmt.initializer()
}

// ---------------------------------------------------------------------
// Macro-generated calls
// ---------------------------------------------------------------------

/// Whether `macro_call` names one of the four built-in panicking macros --
/// `panic!`, `unreachable!`, `todo!`, `unimplemented!` -- by the literal
/// name written at the call site ("macro path match": this does not resolve
/// the macro semantically, so a user-defined `macro_rules!` that shadows one
/// of these names would also match, an accepted false-positive edge case).
fn is_panic_macro(macro_call: &ast::MacroCall) -> bool {
    let Some(name) = macro_call
        .path()
        .and_then(|path| path.segment())
        .and_then(|segment| segment.name_ref())
    else {
        return false;
    };
    matches!(
        name.text(),
        "panic" | "unreachable" | "todo" | "unimplemented"
    )
}

/// Bound on how many nested `macro_rules!` invocations [`scan_expansion`]
/// will follow while scanning one macro's expansion (plan item 40): a
/// recursive normalizing macro like `tokio::select!` re-invokes itself
/// (internally, under a different arm) to canonicalize its arms before the
/// user's call actually appears as a plain `CallExpr`/`MethodCallExpr`, so
/// a single-level expansion misses it entirely. 16 is deep enough for that
/// kind of bounded self-normalization while still bounding a pathologically
/// self-recursive `macro_rules!` (rust-analyzer's own macro expansion has
/// its own, separate recursion limit; this cap is this worker's independent
/// backstop). Hitting the cap is a silent stop for that branch, exactly
/// like `expand_macro_call` returning `None` below -- not an error.
const MAX_MACRO_EXPANSION_DEPTH: u32 = 16;

/// Expands `macro_call` and emits one `macro_generated` call fact for each
/// function/method call found inside the expansion, recursing into any
/// further nested macro invocation the expansion itself contains (see
/// [`scan_expansion`]). Evidence keeps both the macro-use span (`macro_call`'s
/// own text range in the real file) and the expansion span (where the
/// resolved call is *spelled* -- inside the macro's own definition body
/// for tokens that were not substituted, via `Semantics::original_range_opt`'s
/// token-provenance mapping). Also emits `panics` (see [`is_panic_macro`])
/// independently of whether the macro's own expansion succeeds.
fn handle_macro_call(
    w: &mut Walker<'_, '_>,
    vfs_file_id: VfsFileId,
    caller_symbol: SymbolId,
    macro_call: &ast::MacroCall,
) -> Result<()> {
    let Some(source_span) =
        span_for_file_range(w.emitter, vfs_file_id, macro_call.syntax().text_range())?
    else {
        return Ok(());
    };

    if is_panic_macro(macro_call) {
        w.emitter.push_relation(
            caller_symbol,
            RelationKind::Panics,
            caller_symbol,
            Some(source_span),
        )?;
    }

    let Some(expanded) = w.sema.expand_macro_call(macro_call) else {
        return Ok(());
    };

    scan_expansion(w, caller_symbol, source_span, &expanded.value, 0)
}

/// Recursively scans one macro expansion tree (`root`) for direct function
/// calls, method calls, and further nested macro invocations, emitting a
/// `macro_generated` call fact for each function/method call it can resolve
/// exactly (see [`handle_macro_call`]'s doc comment for the overall shape
/// and evidence convention). `source_span` is always the ORIGINAL (outermost)
/// macro invocation's own text span, unchanged across recursive calls: every
/// call fact discovered anywhere in the expansion cites where the user wrote
/// the macro invocation, not an intermediate expansion step.
///
/// Descending into a nested `ast::MacroCall` re-expands it via
/// `Semantics::expand_macro_call` and recurses into that fresh tree; the
/// nested macro call's own (unexpanded) syntax node is what `descendants()`
/// sees here, which is a distinct tree from its expansion, so the same call
/// is never visited twice by this walk.
fn scan_expansion(
    w: &mut Walker<'_, '_>,
    caller_symbol: SymbolId,
    source_span: SourceSpan,
    root: &SyntaxNode,
    depth: u32,
) -> Result<()> {
    for node in root.descendants() {
        if let Some(call) = ast::CallExpr::cast(node.clone()) {
            handle_expanded_call_expr(w, caller_symbol, source_span, &call)?;
        }
        if let Some(call) = ast::MethodCallExpr::cast(node.clone()) {
            handle_expanded_method_call(w, caller_symbol, source_span, &call)?;
        }
        if depth < MAX_MACRO_EXPANSION_DEPTH
            && let Some(nested) = ast::MacroCall::cast(node)
            && let Some(expanded) = w.sema.expand_macro_call(&nested)
        {
            let next_depth = depth
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("macro expansion depth counter overflowed"))?;
            scan_expansion(w, caller_symbol, source_span, &expanded.value, next_depth)?;
        }
    }
    Ok(())
}

/// [`scan_expansion`]'s `ast::CallExpr` arm: a bare path call to a known
/// function (the only shape `fixtures/rust/declarative_macros` exercised
/// before plan item 40 added recursion and method-call support).
fn handle_expanded_call_expr(
    w: &mut Walker<'_, '_>,
    caller_symbol: SymbolId,
    source_span: SourceSpan,
    call: &ast::CallExpr,
) -> Result<()> {
    let Some(ast::Expr::PathExpr(path_expr)) = call.expr() else {
        return Ok(());
    };
    let Some(path) = path_expr.path() else {
        return Ok(());
    };
    let Some(PathResolution::Def(hir::ModuleDef::Function(f))) = w.sema.resolve_path(&path) else {
        return Ok(());
    };
    let Some(&(target_symbol, _)) = w.emitter.functions_by_def.get(&f) else {
        return Ok(());
    };
    let expansion_span = match w.sema.original_range_opt(call.syntax()) {
        Some(file_range) => file_range_to_span(w.emitter, file_range)?,
        None => None,
    };
    w.emitter.emit_call(
        caller_symbol,
        source_span,
        expansion_span,
        DispatchKind::MacroGenerated,
        None,
        None,
        Resolution::Exact,
        vec![(target_symbol, EdgeModality::Must)],
    )?;
    Ok(())
}

/// [`scan_expansion`]'s `ast::MethodCallExpr` arm (plan item 40's second
/// gap): resolves via `Semantics::resolve_method_call`, the same
/// resolution [`handle_method_call`] uses for a real (non-macro) method
/// call, but WITHOUT its trait-object/candidate-set machinery -- a method
/// call that resolves to a trait's dyn-dispatch or generic-bound candidate
/// set inside a macro expansion is left unresolved by this pass rather than
/// guessed at (documented future work: only the exactly-resolved target is
/// ever emitted here, the same guarantee [`handle_expanded_call_expr`] gives
/// for a plain path call).
fn handle_expanded_method_call(
    w: &mut Walker<'_, '_>,
    caller_symbol: SymbolId,
    source_span: SourceSpan,
    call: &ast::MethodCallExpr,
) -> Result<()> {
    let Some(resolved) = w.sema.resolve_method_call(call) else {
        return Ok(());
    };
    let Some(&(target_symbol, _)) = w.emitter.functions_by_def.get(&resolved) else {
        return Ok(());
    };
    let expansion_span = match w.sema.original_range_opt(call.syntax()) {
        Some(file_range) => file_range_to_span(w.emitter, file_range)?,
        None => None,
    };
    w.emitter.emit_call(
        caller_symbol,
        source_span,
        expansion_span,
        DispatchKind::MacroGenerated,
        None,
        None,
        Resolution::Exact,
        vec![(target_symbol, EdgeModality::Must)],
    )?;
    Ok(())
}

fn file_range_to_span(
    emitter: &mut Emitter<'_>,
    file_range: hir::FileRange,
) -> Result<Option<SourceSpan>> {
    let hir::FileRange { file_id, range } = file_range;
    let vfs_file_id = file_id.file_id(emitter.db);
    span_for_file_range(emitter, vfs_file_id, range)
}

// ---------------------------------------------------------------------
// Closures
// ---------------------------------------------------------------------

/// Returns the symbol already interned for `closure_expr` (keyed by its
/// defining file and source span), or interns a fresh one named
/// `enclosing_path::{closure#N}`.
fn get_or_create_closure_symbol(
    w: &mut Walker<'_, '_>,
    enclosing_path: &str,
    closure_expr: &ast::ClosureExpr,
) -> Result<(SymbolId, String)> {
    let hir_file = w.sema.hir_file_for(closure_expr.syntax());
    let range = closure_expr.syntax().text_range();

    if let Some(editioned) = hir_file.file_id() {
        let vfs_file_id = editioned.file_id(w.emitter.db);
        if let Some(existing) = w.emitter.closure_symbols.get(&(vfs_file_id, range)) {
            return Ok(existing.clone());
        }
        let name = w.emitter.next_anonymous_closure_name(enclosing_path)?;
        let semantic_path = format!("{enclosing_path}::{name}");
        let definition = span_for_file_range(w.emitter, vfs_file_id, range)?;
        let id = w
            .emitter
            .push_closure_symbol(semantic_path.clone(), name, definition)?;
        w.emitter
            .closure_symbols
            .insert((vfs_file_id, range), (id, semantic_path.clone()));
        Ok((id, semantic_path))
    } else {
        // A closure reached only through a macro expansion has no real
        // file/span to key a cache entry on; give it an uncached symbol
        // rather than failing (this is out of this worker's tested scope).
        let name = w.emitter.next_anonymous_closure_name(enclosing_path)?;
        let semantic_path = format!("{enclosing_path}::{name}");
        let id = w
            .emitter
            .push_closure_symbol(semantic_path.clone(), name, None)?;
        Ok((id, semantic_path))
    }
}
