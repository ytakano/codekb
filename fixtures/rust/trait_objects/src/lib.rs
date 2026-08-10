//! Fixture (lib target): a `dyn Trait` call through a public trait. Because
//! `Matcher` is `pub` in a lib crate, external crates could add impls the
//! index cannot see, so the candidate set is only `repository_local`.

pub trait Matcher {
    fn matches(&self, input: &str) -> bool;
}

pub struct Prefix {
    pub prefix: String,
}

impl Matcher for Prefix {
    fn matches(&self, input: &str) -> bool {
        input.starts_with(&self.prefix)
    }
}

pub fn run_pub_matcher(m: &dyn Matcher, input: &str) -> bool {
    m.matches(input)
}

/// A `dyn Trait` receiver behind a smart pointer: the method call resolves
/// through `Arc`'s `Deref` to the trait method, and must be modeled as the
/// same trait-object dispatch as a bare `&dyn Matcher` receiver
/// (regression: such calls were silently dropped -- not `may`, not
/// unresolved, not empty-candidate -- because only the syntactic receiver
/// type was tested for dyn-ness).
pub fn run_arc_matcher(m: std::sync::Arc<dyn Matcher>, input: &str) -> bool {
    m.matches(input)
}

/// Same regression, `Box` flavor.
pub fn run_boxed_matcher(m: Box<dyn Matcher>, input: &str) -> bool {
    m.matches(input)
}

/// A trait with a default-body method that no impl overrides: calling it on
/// a concrete receiver resolves to the trait's own method (container =
/// trait), and must be a `Must` static-dispatch edge to that default body,
/// not silently dropped.
pub trait Describable {
    fn describe(&self) -> String {
        "something".to_owned()
    }
}

impl Describable for Prefix {}

pub fn describe_prefix(p: &Prefix) -> String {
    p.describe()
}
