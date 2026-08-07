//! Deriving codekb's [`StableSymbolKey`](codekb_schema::StableSymbolKey)
//! pieces from a raw SCIP symbol string (docs/semantic-model.md
//! section 4.3).

use scip::symbol::{SymbolFormatOptions, format_symbol_with, is_local_symbol, parse_symbol};
use scip::types::{Symbol, descriptor};
use sha2::{Digest, Sha256};

use crate::error::ScipError;

/// A SCIP symbol string decomposed into the pieces
/// [`StableSymbolKey`](codekb_schema::StableSymbolKey) and [`SymbolFact`](codekb_schema::SymbolFact)
/// need.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedSymbol {
    /// `StableSymbolKey::package_or_crate`.
    pub package_or_crate: String,
    /// `StableSymbolKey::semantic_path` and `SymbolFact::qualified_name`.
    pub semantic_path: String,
    /// The symbol's last path segment, used as `SymbolFact::display_name`
    /// when the indexer supplied no `display_name`.
    pub last_segment: String,
}

/// Parses `raw_symbol` (the exact text of a SCIP `Occurrence.symbol` or
/// `SymbolInformation.symbol` field) into the pieces of a
/// [`StableSymbolKey`](codekb_schema::StableSymbolKey).
///
/// Local symbols (`local N`, per the SCIP grammar) get `semantic_path =
/// "local:N"` and `package_or_crate = "."`, since a local symbol carries no
/// package and is only unique within its document. Global symbols get
/// `package_or_crate` from the three space-separated package fields
/// (`manager name version`, each `.` when absent -- the SCIP grammar's own
/// convention for "no value") and `semantic_path` from the descriptor
/// suffix alone (scheme and package stripped).
///
/// # Errors
///
/// Returns [`ScipError::Symbol`] if `raw_symbol` does not conform to the
/// SCIP symbol grammar, or [`ScipError::MalformedLocalSymbol`] if it is a
/// `local ...` symbol whose parsed descriptors carry no `Local` descriptor
/// (unreachable for any string `scip::symbol::is_local_symbol` accepts, but
/// modeled as a typed error rather than assumed away).
pub fn decode_symbol(raw_symbol: &str) -> Result<DecodedSymbol, ScipError> {
    let parsed = parse_symbol(raw_symbol).map_err(|parse_error| ScipError::Symbol {
        symbol: raw_symbol.to_owned(),
        parse_error,
    })?;

    if is_local_symbol(raw_symbol) {
        let local_id = parsed
            .descriptors
            .iter()
            .find(|descriptor| {
                matches!(
                    descriptor.suffix.enum_value(),
                    Ok(descriptor::Suffix::Local)
                )
            })
            .map(|descriptor| descriptor.name.clone())
            .ok_or_else(|| ScipError::MalformedLocalSymbol {
                symbol: raw_symbol.to_owned(),
            })?;
        return Ok(DecodedSymbol {
            package_or_crate: ".".to_owned(),
            semantic_path: format!("local:{local_id}"),
            last_segment: local_id,
        });
    }

    let package_or_crate = package_component(&parsed);
    let last_segment = parsed.descriptors.last().map_or_else(
        || raw_symbol.to_owned(),
        |descriptor| descriptor.name.clone(),
    );
    let descriptor_suffix = descriptor_suffix(parsed);
    let semantic_path = if descriptor_suffix.is_empty() {
        raw_symbol.to_owned()
    } else {
        descriptor_suffix
    };
    Ok(DecodedSymbol {
        package_or_crate,
        semantic_path,
        last_segment,
    })
}

/// Renders a SCIP symbol's package component as `"manager name version"`,
/// substituting `.` for any empty field, or `"."` outright when the symbol
/// has no package at all -- the same convention SCIP's own symbol grammar
/// uses to spell an absent package field.
fn package_component(symbol: &Symbol) -> String {
    match symbol.package.as_ref() {
        Some(package) => format!(
            "{} {} {}",
            dot_if_empty(&package.manager),
            dot_if_empty(&package.name),
            dot_if_empty(&package.version),
        ),
        None => ".".to_owned(),
    }
}

fn dot_if_empty(value: &str) -> &str {
    if value.is_empty() { "." } else { value }
}

/// Re-renders `symbol` with the scheme and package fields stripped,
/// leaving only its descriptor suffix (e.g. `mymod/MyStruct#myfn().`).
fn descriptor_suffix(symbol: Symbol) -> String {
    format_symbol_with(
        symbol,
        SymbolFormatOptions {
            include_scheme: false,
            include_package_manager: false,
            include_package_name: false,
            include_package_version: false,
            include_descriptor: true,
        },
    )
}

/// Hashes `bytes` with SHA-256 and returns its lower 128 bits as a `u128`.
///
/// Used for [`StableSymbolKey::signature_fingerprint`](codekb_schema::StableSymbolKey)
/// by hashing the full raw SCIP symbol string -- an indexer-level identity,
/// not a compiler-verified signature -- and for the synthetic fingerprint
/// of the per-document `File` symbols this crate synthesizes, by hashing
/// their `semantic_path` (SCIP has no symbol grammar for files).
///
/// # Errors
///
/// Returns [`ScipError::Internal`] only if SHA-256's fixed 32-byte output
/// were ever shorter than the 16 bytes this function reads from it, which
/// cannot happen for the `sha2` crate's `Sha256`; modeled as a typed error
/// rather than assumed away, per the project's hardening rules.
pub fn lower_128_bits_of_sha256(bytes: &[u8]) -> Result<u128, ScipError> {
    let digest = Sha256::digest(bytes);
    let low_half = digest
        .get(16..)
        .ok_or(ScipError::Internal("SHA-256 digest shorter than 32 bytes"))?;
    let low_half: [u8; 16] = low_half
        .try_into()
        .map_err(|_| ScipError::Internal("SHA-256 digest's lower half was not 16 bytes"))?;
    Ok(u128::from_be_bytes(low_half))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
mod tests {
    use super::*;

    #[test]
    fn global_symbol_splits_package_and_descriptor_suffix() {
        let decoded =
            decode_symbol("rust-analyzer cargo mypkg 1.0.0 mymod/MyStruct#myfn().").unwrap();
        assert_eq!(decoded.package_or_crate, "cargo mypkg 1.0.0");
        assert_eq!(decoded.semantic_path, "mymod/MyStruct#myfn().");
        assert_eq!(decoded.last_segment, "myfn");
    }

    #[test]
    fn local_symbol_uses_a_synthetic_semantic_path() {
        let decoded = decode_symbol("local 1").unwrap();
        assert_eq!(decoded.package_or_crate, ".");
        assert_eq!(decoded.semantic_path, "local:1");
        assert_eq!(decoded.last_segment, "1");
    }

    #[test]
    fn symbol_with_no_package_uses_dots() {
        let decoded = decode_symbol("scip-ctags . . . foo.").unwrap();
        assert_eq!(decoded.package_or_crate, ".");
        assert_eq!(decoded.semantic_path, "foo.");
    }

    #[test]
    fn malformed_symbol_is_a_typed_error() {
        let err = decode_symbol("").unwrap_err();
        assert!(matches!(err, ScipError::Symbol { .. }));
    }

    #[test]
    fn fingerprint_is_deterministic_and_128_bits_wide() {
        let a = lower_128_bits_of_sha256(b"same input").unwrap();
        let b = lower_128_bits_of_sha256(b"same input").unwrap();
        assert_eq!(a, b);
        let c = lower_128_bits_of_sha256(b"different input").unwrap();
        assert_ne!(a, c);
    }
}
