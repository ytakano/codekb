//! Fixture: two `#[cfg(feature = "alt")]`-gated versions of the same
//! function. Only one exists in any single build context; the default
//! context (no features enabled) sees the `not(alt)` version.

#[cfg(not(feature = "alt"))]
pub fn mode() -> &'static str {
    "default"
}

#[cfg(feature = "alt")]
pub fn mode() -> &'static str {
    "alt"
}
