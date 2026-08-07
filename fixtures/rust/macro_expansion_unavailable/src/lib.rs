//! Fixture: the same derive as `procedural_macros`, but the expected facts
//! describe extraction when proc-macro execution is NOT permitted, so the
//! derived impl cannot be seen and the site degrades to an unresolved
//! record with reason `unresolved_macro_expansion`.

pub trait Answer {
    fn answer() -> u32;
}

pub use fixture_derive::Answer;

#[derive(Answer)]
pub struct Thing;

pub fn use_answer() -> u32 {
    <Thing as Answer>::answer()
}
