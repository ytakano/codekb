//! Fixture: dlopen/dlsym-style dynamic loading, then a call through the
//! looked-up pointer. Dynamic loading targets are unknowable statically
//! since the symbol name is a runtime string.

use std::ffi::c_void;
use std::os::raw::c_char;

extern "C" {
    fn dlopen(filename: *const c_char, flag: i32) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

/// # Safety
///
/// `path` and `symbol` must be valid, NUL-terminated C strings for as long
/// as this call runs.
pub unsafe fn call_dynamic_symbol(path: *const c_char, symbol: *const c_char) -> i32 {
    let handle = dlopen(path, 2);
    let sym = dlsym(handle, symbol);
    let func: extern "C" fn(i32) -> i32 = std::mem::transmute(sym);
    func(7)
}
