//! Fixture: calls inside a RECURSIVELY-EXPANDING declarative macro (the
//! `tokio::select!` shape) must still reach the call graph (plan/codekb.md
//! item 40). `sel!` mirrors `select!`'s own normalization idiom: the first
//! expansion re-invokes the same macro under a private `@inner` arm before
//! the user's call syntax finally appears as a plain `CallExpr`/
//! `MethodCallExpr` -- a single-level expansion never sees it.
//!
//! Also covers a method call reached through a (one-level) macro expansion,
//! and a deliberately infinitely-recursive macro invocation that must not
//! hang or fail extraction -- it simply contributes no call fact, pinning
//! the worker's own expansion-depth cap as a safety backstop independent of
//! rust-analyzer's.

macro_rules! sel {
    // The `@inner` arm MUST be listed first: `macro_rules!` tries arms in
    // order and picks the first that matches, and the catch-all
    // `$($body:tt)*` below would otherwise also match `@inner ...` tokens
    // (there is no "most specific arm wins" rule), so the private arm would
    // never be reached and this pair would recurse forever instead of
    // terminating in two steps.
    (@inner $e:expr) => {
        $e
    };
    ($($body:tt)*) => {
        sel!(@inner $($body)*)
    };
}

pub fn target() -> i32 {
    1
}

pub struct W;

impl W {
    pub fn method(&self) -> i32 {
        2
    }
}

/// `sel!(target())` matches the catch-all `$($body:tt)*` arm (its tokens
/// don't start with a literal `@inner`), re-invoking `sel!(@inner
/// target())`; only THAT nested invocation matches the `@inner` arm and
/// produces `target()` as a plain `CallExpr`. Reaching it requires
/// following a nested `ast::MacroCall` inside the first expansion, not
/// just scanning the first expansion's top level.
pub fn caller() -> i32 {
    sel!(target())
}

/// A method call reached through a single-level macro expansion (the
/// `@inner` arm applies directly, no recursion needed).
pub fn method_caller(w: &W) -> i32 {
    sel!(@inner w.method())
}

macro_rules! forever {
    () => {
        forever!()
    };
}

/// Deliberately infinitely self-recursive: every expansion step produces
/// another `forever!()` invocation and never a real call. Extraction must
/// complete without hanging or erroring; this call site contributes no
/// call fact at all. Returns `()` rather than a concrete type so this stays
/// scoped to the expansion-depth cap: a return type the never-resolving
/// expansion could actually mismatch would additionally trip the
/// pre-existing, unrelated `type_inference_failure` fallback (see
/// `crate::body::maybe_emit_type_mismatch_fallback`).
pub fn recurses_forever() {
    forever!()
}
