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
