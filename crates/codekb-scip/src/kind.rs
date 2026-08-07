//! Mapping SCIP's `SymbolInformation.kind` to codekb's [`SymbolKind`]
//! (docs/semantic-model.md section 4.1).

use codekb_schema::SymbolKind;
use scip::types::symbol_information::Kind;

/// Maps a SCIP symbol kind to the closest codekb [`SymbolKind`].
///
/// This is a bootstrap heuristic (`plan/codekb.md` section 4: SCIP is a
/// navigation bootstrap, not the compiler-resolved source of truth): only
/// the SCIP kinds that correspond directly to a kind
/// docs/semantic-model.md section 4.1 names get an explicit mapping. Every
/// other SCIP kind -- including `UnspecifiedKind`, which indexers emit for
/// symbols with no dedicated `SymbolInformation` entry at all -- falls back
/// to [`kind_from_descriptor_suffix`]. Compiler-backed extraction (Phase
/// 3/4) is the source of truth for symbol kind; this mapping only needs to
/// be good enough for navigation.
#[must_use]
pub fn map_kind(kind: Kind, semantic_path: &str) -> SymbolKind {
    match kind {
        Kind::Method => SymbolKind::Method,
        Kind::Function => SymbolKind::Function,
        Kind::Class => SymbolKind::Class,
        Kind::Struct => SymbolKind::Struct,
        Kind::Trait => SymbolKind::Trait,
        Kind::TypeAlias => SymbolKind::TypeAlias,
        Kind::Enum => SymbolKind::Enum,
        Kind::EnumMember => SymbolKind::EnumVariant,
        Kind::Field => SymbolKind::Field,
        Kind::Variable => SymbolKind::Variable,
        Kind::Module => SymbolKind::Module,
        Kind::Namespace => SymbolKind::Namespace,
        Kind::Macro => SymbolKind::Macro,
        Kind::Constructor => SymbolKind::Constructor,
        _ => kind_from_descriptor_suffix(semantic_path),
    }
}

/// Guesses a [`SymbolKind`] from the trailing punctuation SCIP's descriptor
/// grammar attaches to a symbol's suffix, for symbols with no
/// `SymbolInformation.kind` or one this module does not map explicitly.
///
/// Deliberately coarse: for example, a method descriptor with a
/// disambiguator (`foo(+1).`) does not end in `().` and falls through to
/// `Variable`, same as a plain term descriptor. This bootstrap importer
/// trades that precision for simplicity.
#[must_use]
pub fn kind_from_descriptor_suffix(semantic_path: &str) -> SymbolKind {
    if semantic_path.ends_with("().") || semantic_path.ends_with("()") {
        SymbolKind::Function
    } else if semantic_path.ends_with('#') {
        SymbolKind::Class
    } else if semantic_path.ends_with('/') {
        SymbolKind::Module
    } else {
        SymbolKind::Variable
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
mod tests {
    use super::*;

    #[test]
    fn explicit_kinds_map_directly() {
        assert_eq!(map_kind(Kind::Method, "x().",), SymbolKind::Method);
        assert_eq!(map_kind(Kind::Function, "x()."), SymbolKind::Function);
        assert_eq!(map_kind(Kind::Class, "x#"), SymbolKind::Class);
        assert_eq!(map_kind(Kind::Struct, "x#"), SymbolKind::Struct);
        assert_eq!(map_kind(Kind::Trait, "x#"), SymbolKind::Trait);
        assert_eq!(map_kind(Kind::TypeAlias, "x#"), SymbolKind::TypeAlias);
        assert_eq!(map_kind(Kind::Enum, "x#"), SymbolKind::Enum);
        assert_eq!(map_kind(Kind::EnumMember, "x."), SymbolKind::EnumVariant);
        assert_eq!(map_kind(Kind::Field, "x."), SymbolKind::Field);
        assert_eq!(map_kind(Kind::Variable, "x."), SymbolKind::Variable);
        assert_eq!(map_kind(Kind::Module, "x/"), SymbolKind::Module);
        assert_eq!(map_kind(Kind::Namespace, "x/"), SymbolKind::Namespace);
        assert_eq!(map_kind(Kind::Macro, "x!"), SymbolKind::Macro);
        assert_eq!(
            map_kind(Kind::Constructor, "new()."),
            SymbolKind::Constructor
        );
    }

    #[test]
    fn unspecified_and_unmapped_kinds_fall_back_to_the_descriptor_heuristic() {
        assert_eq!(
            map_kind(Kind::UnspecifiedKind, "foo()."),
            SymbolKind::Function
        );
        assert_eq!(
            map_kind(Kind::UnspecifiedKind, "foo()"),
            SymbolKind::Function
        );
        assert_eq!(map_kind(Kind::UnspecifiedKind, "Foo#"), SymbolKind::Class);
        assert_eq!(
            map_kind(Kind::UnspecifiedKind, "mymod/"),
            SymbolKind::Module
        );
        assert_eq!(
            map_kind(Kind::UnspecifiedKind, "foo."),
            SymbolKind::Variable
        );
        // A kind SCIP defines but codekb's model does not name explicitly
        // (e.g. `Interface`) also falls back to the heuristic.
        assert_eq!(map_kind(Kind::Interface, "Foo#"), SymbolKind::Class);
    }
}
