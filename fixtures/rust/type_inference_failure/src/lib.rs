//! Fixture: deliberately non-compiling source. `broken` assigns a `&str`
//! literal to a `u32`-typed binding, a type mismatch `cargo check` must
//! reject. This fixture exists to exercise `TypeInferenceFailure` as a
//! source-derivable resolution-failure reason (section 3.3); it must never
//! compile.

pub fn broken() -> u32 {
    let x: u32 = "not a number";
    x
}
