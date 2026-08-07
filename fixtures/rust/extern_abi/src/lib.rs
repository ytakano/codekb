//! Fixture: an extern "C" fn exported for foreign callers, plus a call
//! outward across the FFI boundary to a declared-but-undefined foreign
//! function (resolved to its stub; `cargo check` does not require linking).

#[no_mangle]
pub extern "C" fn rust_add(a: i32, b: i32) -> i32 {
    a + b
}

extern "C" {
    fn c_abs(x: i32) -> i32;
}

pub fn call_c_abs(x: i32) -> i32 {
    unsafe { c_abs(x) }
}
