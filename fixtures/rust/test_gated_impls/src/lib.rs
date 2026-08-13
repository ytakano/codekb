//! Fixture (plan/codekb.md item 28): a trait with a production `impl` and
//! two flavors of `#[cfg(test)]`-only test-double `impl` -- one where the
//! `impl` block itself carries `#[cfg(test)]`, one where only a lexically
//! containing module (two levels up) does. Neither test-double can ever be
//! constructed from a non-test binary, so `call_runner`'s `dyn Runner` call
//! site's candidate set must contain only `RealRunner::run`; both test
//! doubles' `run` methods must still be indexed (they are real symbols in
//! this snapshot) and carry a `test_gated` relation, never a `declares_test`
//! one. See `fixtures/rust/trait_objects` for the un-gated version of this
//! same `dyn Trait` shape.

pub trait Runner {
    fn run(&self);
}

pub struct RealRunner;

impl Runner for RealRunner {
    fn run(&self) {}
}

pub fn call_runner(r: &dyn Runner) {
    r.run();
}

/// A production module (NOT `#[cfg(test)]`) whose `DirectTestRunner` type
/// exists unconditionally, but whose only `Runner` impl is directly
/// `#[cfg(test)]`-gated -- exercises the impl's *own* attribute, independent
/// of any containing module's cfg.
pub mod direct {
    #[cfg(test)]
    use super::Runner;

    pub struct DirectTestRunner;

    #[cfg(test)]
    impl Runner for DirectTestRunner {
        fn run(&self) {
            panic!("test double: directly cfg(test)-gated impl");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::call_runner;

    /// Two lexical levels below the crate root's `#[cfg(test)] mod tests`:
    /// `PanicRunnerImpl` itself, and its enclosing `nested` module, carry no
    /// `#[cfg(...)]` attribute of their own -- only walking all the way up
    /// to `mod tests` finds the `cfg(test)` that gates it, exercising the
    /// ancestor-module walk beyond a single hop.
    mod nested {
        use crate::Runner;

        pub struct PanicRunnerImpl;

        impl Runner for PanicRunnerImpl {
            fn run(&self) {
                panic!("test double: ancestor-module cfg(test)-gated impl");
            }
        }
    }

    #[test]
    fn real_runner_does_not_panic() {
        call_runner(&super::RealRunner);
    }

    #[test]
    fn panic_runner_is_a_valid_test_double() {
        let _ = nested::PanicRunnerImpl;
    }
}
