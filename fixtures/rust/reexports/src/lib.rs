//! Fixture: a `pub use` re-export of a nested item at the crate root.

mod inner {
    pub mod detail {
        pub fn helper() -> i32 {
            7
        }
    }
}

// The source-facing path is `fixture_reexports::helper`; the defining
// (semantic) path stays `fixture_reexports::inner::detail::helper`.
pub use inner::detail::helper;

/// Calls through the re-exported path; the call target still resolves to
/// the defining path, not the re-export path.
pub fn caller() -> i32 {
    helper()
}
