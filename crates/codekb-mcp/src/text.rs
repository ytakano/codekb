//! Hand-written `snake_case` text renderers for a couple of `codekb-schema`
//! enums this crate's bespoke (non-`Response`-shaped) tool payloads need to
//! render as plain JSON strings.
//!
//! Mirrors the same choice `codekb-query::symbol` and `codekb-cli`'s
//! `render.rs` already make for their own external text rendering: a
//! public-facing string should not depend on an internal `Serialize` impl
//! staying exactly as it is today, even though both enums already happen to
//! serialize this way.

use codekb_schema::{Language, SymbolKind};

/// Renders a [`Language`] as its `snake_case` wire tag.
#[must_use]
pub(crate) fn language_text(language: Language) -> &'static str {
    match language {
        Language::Cxx => "cxx",
        Language::Rust => "rust",
        Language::C => "c",
    }
}

/// Renders a [`SymbolKind`] as its `snake_case` wire tag.
#[must_use]
pub(crate) fn symbol_kind_text(kind: SymbolKind) -> &'static str {
    match kind {
        SymbolKind::Namespace => "namespace",
        SymbolKind::Module => "module",
        SymbolKind::Struct => "struct",
        SymbolKind::Class => "class",
        SymbolKind::Union => "union",
        SymbolKind::Enum => "enum",
        SymbolKind::EnumVariant => "enum_variant",
        SymbolKind::TypeAlias => "type_alias",
        SymbolKind::Trait => "trait",
        SymbolKind::Concept => "concept",
        SymbolKind::Function => "function",
        SymbolKind::Method => "method",
        SymbolKind::Constructor => "constructor",
        SymbolKind::Destructor => "destructor",
        SymbolKind::Operator => "operator",
        SymbolKind::Field => "field",
        SymbolKind::Variable => "variable",
        SymbolKind::Macro => "macro",
        SymbolKind::TemplateParameter => "template_parameter",
        SymbolKind::GenericParameter => "generic_parameter",
        SymbolKind::Impl => "impl",
        SymbolKind::Crate => "crate",
        SymbolKind::Package => "package",
        SymbolKind::File => "file",
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
mod tests {
    use super::{language_text, symbol_kind_text};
    use codekb_schema::{Language, SymbolKind};

    #[test]
    fn language_text_matches_schema_vocabulary() {
        assert_eq!(language_text(Language::Cxx), "cxx");
        assert_eq!(language_text(Language::Rust), "rust");
        assert_eq!(language_text(Language::C), "c");
    }

    #[test]
    fn symbol_kind_text_matches_schema_vocabulary() {
        assert_eq!(symbol_kind_text(SymbolKind::Class), "class");
        assert_eq!(
            symbol_kind_text(SymbolKind::TemplateParameter),
            "template_parameter"
        );
    }
}
