//! Fixture: a function containing an unsafe block that dereferences a raw
//! pointer. Rust's MVP scope flags unsafe blocks; it does not attempt to
//! prove or disprove the operation's soundness.

pub fn read_through_raw_pointer(value: &i32) -> i32 {
    let ptr: *const i32 = value;
    unsafe { *ptr }
}
