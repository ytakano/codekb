//! Fixture: a single trait impl, its override edge, and its implements edge.

pub trait Greet {
    fn greet(&self) -> String;
}

pub struct Person {
    pub name: String,
}

impl Greet for Person {
    fn greet(&self) -> String {
        format!("Hello, {}", self.name)
    }
}

pub fn say_hello(p: &Person) -> String {
    p.greet()
}
