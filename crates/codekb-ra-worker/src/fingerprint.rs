//! Bootstrap signature fingerprinting
//! (`codekb_schema::StableSymbolKey::signature_fingerprint`).
//!
//! docs/semantic-model.md section 4.3 defines the fingerprint as a hash of
//! "the canonical signature (parameter types, return type, const/ref
//! qualifiers, ABI)". This worker does not yet have a canonical Rust type
//! representation to hash precisely, so it hashes a coarser stand-in --
//! the symbol's `semantic_path` plus, for functions, their parameter count
//! and each parameter's HIR-rendered type text (see `emit::coarse_signature`)
//! -- documented here as a bootstrap pending richer signatures in a later
//! task. It is still deterministic and still disambiguates same-path
//! overloads by parameter shape, which is what call resolution (next task)
//! needs from it.

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

/// Hashes `bytes` with SHA-256 and returns its lower 128 bits as a `u128`.
///
/// # Errors
///
/// Returns an error only if SHA-256's fixed 32-byte output were ever
/// shorter than the 16 bytes this function reads from it, which cannot
/// happen for the `sha2` crate's `Sha256`; modeled as a typed error rather
/// than assumed away, per the project's hardening rules.
pub fn lower_128_bits_of_sha256(bytes: &[u8]) -> Result<u128> {
    let digest = Sha256::digest(bytes);
    let low_half = digest
        .get(16..)
        .context("SHA-256 digest shorter than 32 bytes")?;
    let low_half: [u8; 16] = low_half
        .try_into()
        .context("SHA-256 digest's lower half was not 16 bytes")?;
    Ok(u128::from_be_bytes(low_half))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
mod tests {
    use super::lower_128_bits_of_sha256;

    #[test]
    fn deterministic_and_128_bits_wide() {
        let a = lower_128_bits_of_sha256(b"same input").unwrap();
        let b = lower_128_bits_of_sha256(b"same input").unwrap();
        assert_eq!(a, b);
        let c = lower_128_bits_of_sha256(b"different input").unwrap();
        assert_ne!(a, c);
    }
}
