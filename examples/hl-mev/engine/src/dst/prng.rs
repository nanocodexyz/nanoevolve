//! Deterministic PRNG: xoshiro256++ seeded through SplitMix64 + FNV-1a hasher.
//! No external rand crate, no heap, no global state.

pub const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
pub const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
const MAX_REJECTION_ROUNDS: u32 = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fnv64(u64);

impl Default for Fnv64 {
    fn default() -> Self { Self::new() }
}

impl Fnv64 {
    pub const fn new() -> Self { Self(FNV_OFFSET) }
    pub const fn with_state(state: u64) -> Self { Self(state) }

    #[inline]
    pub fn write_u8(&mut self, b: u8) {
        self.0 ^= b as u64;
        self.0 = self.0.wrapping_mul(FNV_PRIME);
    }

    #[inline]
    pub fn write_u64(&mut self, v: u64) {
        for b in v.to_le_bytes() { self.write_u8(b); }
    }

    #[inline]
    pub fn write_u128(&mut self, v: u128) {
        self.write_u64(v as u64);
        self.write_u64((v >> 64) as u64);
    }

    #[inline]
    pub fn write_i128(&mut self, v: i128) { self.write_u128(v as u128); }

    #[inline]
    pub fn write_bool(&mut self, v: bool) { self.write_u8(v as u8); }

    #[inline]
    pub const fn finish(&self) -> u64 { self.0 }
}

#[derive(Clone, Copy, Debug)]
struct SplitMix64 { state: u64 }

impl SplitMix64 {
    const fn new(seed: u64) -> Self { Self { state: seed } }

    #[inline]
    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Prng {
    s: [u64; 4],
    draws: u64,
}

impl Prng {
    pub fn new(seed: u64) -> Self {
        let mut sm = SplitMix64::new(seed);
        let s = [sm.next_u64(), sm.next_u64(), sm.next_u64(), sm.next_u64()];
        assert!(s != [0; 4], "xoshiro state must be non-zero");
        Self { s, draws: 0 }
    }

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

    pub fn draws(&self) -> u64 { self.draws }

    #[inline]
    pub fn next_below(&mut self, bound: u64) -> u64 {
        assert!(bound > 0);
        let mut m = (self.next_u64() as u128) * (bound as u128);
        let mut low = m as u64;
        if low < bound {
            let threshold = bound.wrapping_neg() % bound;
            let mut rounds = 0;
            while low < threshold {
                assert!(rounds < MAX_REJECTION_ROUNDS);
                m = (self.next_u64() as u128) * (bound as u128);
                low = m as u64;
                rounds += 1;
            }
        }
        (m >> 64) as u64
    }

    #[inline]
    pub fn next_range(&mut self, lo: u64, hi: u64) -> u64 {
        assert!(lo < hi);
        lo + self.next_below(hi - lo)
    }

    #[inline]
    pub fn chance(&mut self, bps: u32) -> bool {
        assert!(bps <= 10_000);
        let roll = self.next_below(10_000) as u32;
        roll < bps
    }

    pub fn digest(&self) -> u64 {
        let mut h = Fnv64::new();
        for w in self.s { h.write_u64(w); }
        h.write_u64(self.draws);
        h.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xoshiro_known_answer() {
        let mut p = Prng::new(0);
        assert_eq!(p.next_u64(), 0x53175d61490b23df);
        assert_eq!(p.next_u64(), 0x61da6f3dc380d507);
    }

    #[test]
    fn same_seed_same_stream() {
        let mut a = Prng::new(42);
        let mut b = Prng::new(42);
        for _ in 0..100 {
            assert_eq!(a.next_u64(), b.next_u64());
        }
    }

    #[test]
    fn streams_independent() {
        assert_ne!(Prng::stream(1, 10).next_u64(), Prng::stream(1, 11).next_u64());
        // But same seed+label reproduces
        assert_eq!(Prng::stream(1, 10).next_u64(), Prng::stream(1, 10).next_u64());
    }
}
