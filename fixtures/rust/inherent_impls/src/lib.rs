//! Fixture: an inherent impl method called directly on a concrete type.

pub struct Counter {
    value: i32,
}

impl Counter {
    pub fn new() -> Self {
        Counter { value: 0 }
    }

    /// Inherent method; calls to it are always exact, never dispatched.
    pub fn increment(&mut self) {
        self.value += 1;
    }

    pub fn value(&self) -> i32 {
        self.value
    }
}

pub fn make_and_bump() -> i32 {
    let mut c = Counter::new();
    c.increment();
    c.value()
}
