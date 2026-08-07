//! Fixture: a closure passed into a local higher-order function and called
//! there. The closure is locally defined, so at its one observed call site
//! the target is known exactly rather than merely candidate.

pub fn apply_twice<F: Fn(i32) -> i32>(f: F, x: i32) -> i32 {
    f(f(x))
}

pub fn run() -> i32 {
    let increment = |v: i32| v + 1;
    apply_twice(increment, 10)
}
