//! Fixture: a macro_rules! macro that expands to a call. The call exists
//! only in the expanded code, so its evidence keeps both the macro-use
//! (spelling) span and the expansion span.

pub fn helper(x: i32) -> i32 {
    x * 2
}

macro_rules! call_helper {
    ($x:expr) => {
        helper($x)
    };
}

pub fn run(x: i32) -> i32 {
    call_helper!(x)
}
