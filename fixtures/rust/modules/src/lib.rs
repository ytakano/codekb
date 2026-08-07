//! Fixture: nested module tree with a direct call resolved across modules.

pub mod outer {
    pub mod inner {
        pub fn helper() -> i32 {
            42
        }
    }

    /// Calls into a sibling-nested module; the target is resolved exactly
    /// across the `outer` -> `outer::inner` module boundary.
    pub fn caller() -> i32 {
        inner::helper()
    }
}

/// Calls into `outer`, one more module hop from the crate root.
pub fn top_level_caller() -> i32 {
    outer::caller()
}
