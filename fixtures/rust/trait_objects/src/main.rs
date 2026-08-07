//! Fixture (bin target): a `dyn Trait` call through a private trait. Because
//! `PrivateMatcher` is not `pub`, every possible impl is repository-local by
//! construction, so the candidate set is `complete_within_repository`.

trait PrivateMatcher {
    fn matches(&self, input: &str) -> bool;
}

struct Suffix {
    suffix: String,
}

impl PrivateMatcher for Suffix {
    fn matches(&self, input: &str) -> bool {
        input.ends_with(&self.suffix)
    }
}

fn run_private_matcher(m: &dyn PrivateMatcher, input: &str) -> bool {
    m.matches(input)
}

fn main() {
    let p = fixture_trait_objects::Prefix {
        prefix: "a".to_string(),
    };
    println!("{}", fixture_trait_objects::run_pub_matcher(&p, "abc"));

    let s = Suffix {
        suffix: "c".to_string(),
    };
    println!("{}", run_private_matcher(&s, "abc"));
}
