//! Fixture: `#[derive(Answer)]` generates an `impl Answer for Thing` whose
//! facts exist only after macro expansion runs.

pub trait Answer {
    fn answer() -> u32;
}

pub use fixture_derive::Answer;

#[derive(Answer)]
pub struct Thing;
