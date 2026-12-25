//! Repeatable randomness. Whole numbers only, so a seed gives the same clips on every machine.

/// SplitMix64.
#[derive(Debug, Clone)]
pub struct Dice(u64);

impl Dice {
    pub const fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub const fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A whole number in `0..end`.
    pub const fn below(&mut self, end: u64) -> u64 {
        if end == 0 { 0 } else { self.next() % end }
    }

    /// True `n` times in 1,000.
    pub const fn per_mille(&mut self, n: u64) -> bool {
        self.below(1_000) < n
    }

    pub fn choose<'a, T: ?Sized>(&mut self, from: &[&'a T]) -> &'a T {
        let at = self.below(from.len() as u64) as usize;
        from[at]
    }

    /// Draws from a distribution given as `(share out of 1,000 at or below, value)` points, joined
    /// by straight lines.
    pub fn from_curve(&mut self, curve: &[(u64, u64)]) -> u64 {
        let at = self.below(1_000_000);
        let mut from = (0, 0);
        for &(share, value) in curve {
            let share = share * 1_000;
            if at < share {
                let (low_share, low) = from;
                return low + (value - low) * (at - low_share) / (share - low_share);
            }
            from = (share, value);
        }
        from.1
    }
}
