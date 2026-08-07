//! Fixture: a trait method called on a statically known concrete receiver
//! type (no generics, no trait object) -- classic static dispatch.

pub trait Speak {
    fn speak(&self) -> String;
}

pub struct Dog;

impl Speak for Dog {
    fn speak(&self) -> String {
        String::from("Woof")
    }
}

/// The receiver type is the concrete `Dog`, so the compiler selects
/// `Dog::speak` at compile time even though the call is spelled through the
/// trait method.
pub fn make_dog_speak(dog: &Dog) -> String {
    dog.speak()
}
