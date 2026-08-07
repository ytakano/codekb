//! Fixture: a generic function bounded by a trait, called at one observed
//! concrete instantiation.

pub trait Shape {
    fn area(&self) -> f64;
}

pub struct Square {
    pub side: f64,
}

impl Shape for Square {
    fn area(&self) -> f64 {
        self.side * self.side
    }
}

/// The bound `T: Shape` is proved at each call site; `t.area()` inside this
/// function is only resolvable per-instantiation.
pub fn generic<T: Shape>(t: &T) -> f64 {
    t.area()
}

/// Instantiates `generic` at `Square`, the only instantiation this fixture
/// observes.
pub fn observe() -> f64 {
    generic(&Square { side: 2.0 })
}
