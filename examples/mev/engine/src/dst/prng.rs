//! Deterministic PRNG for the DST harness: xoshiro256++ seeded through SplitMix64,
//! plus the FNV-1a 64-bit hasher used for state hashing.
//!
//! No external rand crate, no heap, no global state: every stream is a plain Copy value,
//! so two runs with the same seed produce bit-identical draws.

pub const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
pub const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Upper bound on Lemire rejection rounds (probability of exceeding even 8 is negligible).
const MAX_REJECTION_ROUNDS: u32 = 64;

/// FNV-1a 64-bit incremental hasher.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fnv64(u64);

impl Default for Fnv64 {
    fn default() -> Self {
        Self::new()
    }
}

impl Fnv64 {
    pub const fn new() -> Self {
        Self(FNV_OFFSET)
    }

    pub const fn with_state(state: u64) -> Self {
        Self(state)
    }

    #[inline]
    pub fn write_u8(&mut self, b: u8) {
        self.0 ^= b as u64;
        self.0 = self.0.wrapping_mul(FNV_PRIME);
    }

    #[inline]
    pub fn write_u64(&mut self, v: u64) {
        let bytes = v.to_le_bytes();
        for b in bytes {
            self.write_u8(b);
        }
    }

    #[inline]
    pub fn write_u128(&mut self, v: u128) {
        self.write_u64(v as u64);
        self.write_u64((v >> 64) as u64);
    }

    #[inline]
    pub fn write_i128(&mut self, v: i128) {
        self.write_u128(v as u128);
    }

    #[inline]
    pub fn write_bool(&mut self, v: bool) {
        self.write_u8(v as u8);
    }

    #[inline]
    pub const fn finish(&self) -> u64 {
        self.0
    }
}

/// One-shot FNV-1a over a byte slice.
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h = Fnv64::new();
    for &b in bytes {
        h.write_u8(b);
    }
    h.finish()
}

/// SplitMix64: used only to expand a 64-bit seed into xoshiro state.
#[derive(Clone, Copy, Debug)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    pub const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    #[inline]
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

/// xoshiro256++ (Blackman and Vigna), period 2^256 - 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Prng {
    s: [u64; 4],
    draws: u64,
}

impl Prng {
    /// Seed through SplitMix64. The all-zero state is unreachable, but we assert it anyway.
    pub fn new(seed: u64) -> Self {
        let mut sm = SplitMix64::new(seed);
        let s = [sm.next_u64(), sm.next_u64(), sm.next_u64(), sm.next_u64()];
        assert!(s != [0; 4], "xoshiro state must be non-zero");
        Self { s, draws: 0 }
    }

    /// Independent sub-stream derived from (seed, label): unaffected by how many draws any other
    /// stream has consumed, so adding a draw in one subsystem never perturbs another.
    pub fn stream(seed: u64, label: u64) -> Self {
        let mut sm = SplitMix64::new(seed ^ label.wrapping_mul(0xD1B5_4A32_D192_ED03));
        let mixed = sm.next_u64() ^ label.rotate_left(32);
        Self::new(mixed)
    }

    #[inline]
    pub fn next_u64(&mut self) -> u64 {
        let result = self.s[0].wrapping_add(self.s[3]).rotate_left(23).wrapping_add(self.s[0]);
        let t = self.s[1] << 17;
        self.s[2] ^= self.s[0];
        self.s[3] ^= self.s[1];
        self.s[1] ^= self.s[2];
        self.s[0] ^= self.s[3];
        self.s[2] ^= t;
        self.s[3] = self.s[3].rotate_left(45);
        self.draws += 1;
        result
    }

    /// Number of 64-bit draws consumed so far (diagnostics and determinism checks).
    pub fn draws(&self) -> u64 {
        self.draws
    }

    /// Uniform in [0, bound) using Lemire's nearly-divisionless method with bounded rejection.
    #[inline]
    pub fn next_below(&mut self, bound: u64) -> u64 {
        assert!(bound > 0, "next_below: bound must be > 0");
        let mut m = (self.next_u64() as u128) * (bound as u128);
        let mut low = m as u64;
        if low < bound {
            let threshold = bound.wrapping_neg() % bound;
            let mut rounds = 0;
            while low < threshold {
                assert!(rounds < MAX_REJECTION_ROUNDS, "next_below: rejection bound exceeded");
                m = (self.next_u64() as u128) * (bound as u128);
                low = m as u64;
                rounds += 1;
            }
        }
        (m >> 64) as u64
    }

    /// Uniform in [lo, hi).
    #[inline]
    pub fn next_range(&mut self, lo: u64, hi: u64) -> u64 {
        assert!(lo < hi, "next_range: empty range");
        lo + self.next_below(hi - lo)
    }

    /// Uniform in [lo, hi].
    #[inline]
    pub fn next_range_inclusive(&mut self, lo: u64, hi: u64) -> u64 {
        assert!(lo <= hi, "next_range_inclusive: empty range");
        if lo == 0 && hi == u64::MAX {
            return self.next_u64();
        }
        lo + self.next_below(hi - lo + 1)
    }

    /// Uniform in [lo, hi) for wei-sized quantities. Modulo bias is below 2^-64 for any span that
    /// fits in 64 bits, which covers every wei range the simulator uses.
    pub fn next_range_u128(&mut self, lo: u128, hi: u128) -> u128 {
        assert!(lo < hi, "next_range_u128: empty range");
        let span = hi - lo;
        let wide = ((self.next_u64() as u128) << 64) | self.next_u64() as u128;
        lo + (wide % span)
    }

    /// Bernoulli trial with probability bps / 10_000. ALWAYS consumes exactly one draw (even for
    /// 0 and 10_000) so that toggling one fault class never shifts later draws in the same stream.
    #[inline]
    pub fn chance(&mut self, bps: u32) -> bool {
        assert!(bps <= 10_000, "chance: bps must be <= 10_000");
        let roll = self.next_below(10_000) as u32;
        roll < bps
    }

    /// Pick a uniformly random element of a non-empty slice.
    #[inline]
    pub fn pick_slice<'a, T>(&mut self, s: &'a [T]) -> &'a T {
        assert!(!s.is_empty(), "pick_slice: empty slice");
        &s[self.next_below(s.len() as u64) as usize]
    }

    /// Pick an index into a collection of length len.
    #[inline]
    pub fn pick_index(&mut self, len: usize) -> usize {
        assert!(len > 0, "pick_index: len must be > 0");
        self.next_below(len as u64) as usize
    }

    /// Order-sensitive digest of the generator state.
    pub fn digest(&self) -> u64 {
        let mut h = Fnv64::new();
        for w in self.s {
            h.write_u64(w);
        }
        h.write_u64(self.draws);
        h.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splitmix_known_answer() {
        let mut sm = SplitMix64::new(0);
        assert_eq!(sm.next_u64(), 0xe220a8397b1dcdaf);
        assert_eq!(sm.next_u64(), 0x6e789e6aa1b965f4);
        assert_eq!(sm.next_u64(), 0x06c45d188009454f);
        assert_eq!(sm.next_u64(), 0xf88bb8a8724c81ec);
    }

    #[test]
    fn xoshiro_known_answer() {
        // Reference vectors from an independent Python implementation of SplitMix64-seeded xoshiro256++.
        let mut p = Prng::new(0);
        assert_eq!(p.next_u64(), 0x53175d61490b23df);
        assert_eq!(p.next_u64(), 0x61da6f3dc380d507);
        assert_eq!(p.next_u64(), 0x5c0fdf91ec9a7bfc);
        assert_eq!(p.next_u64(), 0x02eebf8c3bbe5e1a);
        let mut q = Prng::new(0xDEADBEEF);
        assert_eq!(q.next_u64(), 0x0c520eb8fea98ede);
        assert_eq!(q.next_u64(), 0x2b74a6338b80e0e2);
        assert_eq!(q.next_u64(), 0xbe238770c3795322);
    }

    #[test]
    fn same_seed_same_stream_different_seed_differs() {
        let mut a = Prng::new(42);
        let mut b = Prng::new(42);
        let mut c = Prng::new(43);
        let mut diff = 0;
        for _ in 0..1000 {
            let (x, y, z) = (a.next_u64(), b.next_u64(), c.next_u64());
            assert_eq!(x, y);
            if x != z {
                diff += 1;
            }
        }
        assert!(diff > 990);
        assert_eq!(a, b);
        assert_eq!(a.draws(), 1000);
    }

    #[test]
    fn range_is_bounded_and_covers() {
        let mut p = Prng::new(7);
        let mut seen = [0u32; 10];
        for _ in 0..10_000 {
            let v = p.next_range(5, 15);
            assert!((5..15).contains(&v));
            seen[(v - 5) as usize] += 1;
        }
        for c in seen {
            assert!(c > 800 && c < 1200, "bucket skew: {c}");
        }
        for _ in 0..1000 {
            let v = p.next_range_inclusive(3, 4);
            assert!(v == 3 || v == 4);
        }
        assert_eq!(p.next_range(9, 10), 9);
        for _ in 0..100 {
            let v = p.next_range_u128(1_000, 5_000_000_000_000_000_000);
            assert!((1_000..5_000_000_000_000_000_000).contains(&v));
        }
    }

    #[test]
    fn chance_matches_bps_and_always_consumes_one_draw() {
        let mut p = Prng::new(99);
        let before = p.draws();
        assert!(!p.chance(0));
        assert!(p.chance(10_000));
        assert_eq!(p.draws() - before, 2, "chance() must consume one draw per call");
        let mut hits = 0u32;
        for _ in 0..100_000 {
            if p.chance(2_500) {
                hits += 1;
            }
        }
        assert!((23_500..26_500).contains(&hits), "25% chance gave {hits}/100000");
    }

    #[test]
    fn pick_slice_is_uniform_and_in_bounds() {
        let items = [10u32, 20, 30, 40];
        let mut p = Prng::new(5);
        let mut counts = [0u32; 4];
        for _ in 0..8_000 {
            let v = *p.pick_slice(&items);
            counts[(v / 10 - 1) as usize] += 1;
        }
        for c in counts {
            assert!(c > 1_700 && c < 2_300, "skew {c}");
        }
    }

    #[test]
    fn streams_are_independent_of_each_other() {
        let mut a1 = Prng::stream(1, 10);
        let mut b1 = Prng::stream(1, 11);
        let a_first = a1.next_u64();
        for _ in 0..50 {
            b1.next_u64();
        }
        let mut a2 = Prng::stream(1, 10);
        assert_eq!(a2.next_u64(), a_first);
        assert_ne!(Prng::stream(1, 10).next_u64(), Prng::stream(1, 11).next_u64());
    }

    #[test]
    fn fnv1a_known_answers() {
        assert_eq!(fnv1a64(b""), 0xcbf29ce484222325);
        assert_eq!(fnv1a64(b"a"), 0xaf63dc4c8601ec8c);
        assert_eq!(fnv1a64(b"foobar"), 0x85944171f73967e8);
        let mut h = Fnv64::new();
        for b in b"foobar" {
            h.write_u8(*b);
        }
        assert_eq!(h.finish(), 0x85944171f73967e8);
    }

    #[test]
    #[should_panic(expected = "empty range")]
    fn empty_range_panics() {
        Prng::new(1).next_range(5, 5);
    }

    #[test]
    #[should_panic(expected = "empty slice")]
    fn empty_slice_panics() {
        let e: [u8; 0] = [];
        Prng::new(1).pick_slice(&e);
    }
}
