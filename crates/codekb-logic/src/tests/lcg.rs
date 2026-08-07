//! A tiny linear congruential generator: deterministic pseudo-random graphs
//! for `reference`'s property-style tests, without adding a `rand`
//! dev-dependency for one file's worth of small synthetic graphs.

/// PCG/Numerical-Recipes-style 64-bit LCG. Not suitable for anything but
/// generating small test fixtures.
pub(super) struct Lcg {
    state: u64,
}

impl Lcg {
    pub(super) fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        // Constants from Knuth's MMIX generator.
        self.state = self
            .state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.state
    }

    /// A pseudo-random value in `0..bound`. Returns `0` for `bound == 0`.
    pub(super) fn next_below(&mut self, bound: u32) -> u32 {
        if bound == 0 {
            return 0;
        }
        let value = self.next_u64() % u64::from(bound);
        u32::try_from(value).unwrap_or(0)
    }
}
