//! Fixture: a trait with an associated type, an associated const, and an
//! associated fn, plus a concrete impl of all three.

pub trait Container {
    type Item;
    const CAPACITY: usize;

    fn get(&self, index: usize) -> Option<&Self::Item>;
}

pub struct FixedBuffer {
    items: [i32; 4],
}

impl Container for FixedBuffer {
    type Item = i32;
    const CAPACITY: usize = 4;

    fn get(&self, index: usize) -> Option<&Self::Item> {
        self.items.get(index)
    }
}
