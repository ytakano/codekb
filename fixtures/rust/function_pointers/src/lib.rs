//! Fixture: a function pointer stored in a parameter and called through it.
//! Points-to analysis for value-dependent indirect calls is out of scope, so
//! the call site is recorded as unresolved rather than guessed.

pub fn add_one(x: i32) -> i32 {
    x + 1
}

pub fn call_through_pointer(f: fn(i32) -> i32, x: i32) -> i32 {
    f(x)
}

pub fn run() -> i32 {
    call_through_pointer(add_one, 5)
}
