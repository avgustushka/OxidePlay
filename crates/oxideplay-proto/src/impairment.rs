//! Deterministic network packet-loss and reordering simulator for stress testing and benchmarks.

/// Configuration for simulated packet loss and out-of-order delivery.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImpairmentConfig {
    /// Drop probability in percent (`0.0..=50.0`).
    pub loss_percent: f32,
    /// Pairwise swap/reorder probability in percent (`0.0..=50.0`).
    pub reorder_percent: f32,
    /// Deterministic PRNG seed (`0` is normalized cleanly).
    pub seed: u64,
}

impl Default for ImpairmentConfig {
    fn default() -> Self {
        Self {
            loss_percent: 0.0,
            reorder_percent: 0.0,
            seed: 0x0F1D_E57A_6E07_0001,
        }
    }
}

impl ImpairmentConfig {
    /// Convenience constructor for packet-loss-only simulation.
    pub fn loss_only(loss_percent: f32, seed: u64) -> Self {
        Self {
            loss_percent,
            reorder_percent: 0.0,
            seed,
        }
    }
}

/// Lightweight deterministic xorshift64 packet-impairment generator.
pub struct NetImpairment {
    loss_threshold: u32,
    reorder_threshold: u32,
    state: u64,
    total: u64,
    dropped: u64,
}

impl NetImpairment {
    /// Creates a new [`NetImpairment`] simulator clamping rates safely to `0.0..=50.0%`.
    pub fn new(config: ImpairmentConfig) -> Self {
        let loss = if config.loss_percent.is_finite() {
            config.loss_percent.clamp(0.0, 50.0)
        } else {
            0.0
        };
        let reorder = if config.reorder_percent.is_finite() {
            config.reorder_percent.clamp(0.0, 50.0)
        } else {
            0.0
        };
        let loss_threshold = ((f64::from(loss) / 100.0) * f64::from(u32::MAX)).round() as u32;
        let reorder_threshold =
            ((f64::from(reorder) / 100.0) * f64::from(u32::MAX)).round() as u32;
        let state = if config.seed == 0 {
            0x9E37_79B9_7F4A_7C15
        } else {
            config.seed
        };

        Self {
            loss_threshold,
            reorder_threshold,
            state,
            total: 0,
            dropped: 0,
        }
    }

    /// Returns `true` if the simulator is actively dropping or reordering packets.
    pub const fn is_active(&self) -> bool {
        self.loss_threshold > 0 || self.reorder_threshold > 0
    }

    #[inline]
    fn next_u32(&mut self) -> u32 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        (x >> 16) as u32
    }

    /// Evaluates whether the next incoming datagram should be dropped.
    pub fn should_drop(&mut self) -> bool {
        self.total = self.total.saturating_add(1);
        if self.loss_threshold == 0 {
            return false;
        }
        let drop_it = self.next_u32() < self.loss_threshold;
        if drop_it {
            self.dropped = self.dropped.saturating_add(1);
        }
        drop_it
    }

    /// Evaluates whether the next surviving packet should be delayed behind the following packet.
    pub fn should_reorder(&mut self) -> bool {
        if self.reorder_threshold == 0 {
            return false;
        }
        self.next_u32() < self.reorder_threshold
    }

    pub const fn dropped_count(&self) -> u64 {
        self.dropped
    }

    pub const fn total_count(&self) -> u64 {
        self.total
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_loss_never_drops_and_high_loss_clamps_to_50pct() {
        let mut clean = NetImpairment::new(ImpairmentConfig::default());
        assert!(!clean.is_active());
        for _ in 0..1000 {
            assert!(!clean.should_drop());
            assert!(!clean.should_reorder());
        }
        assert_eq!(clean.dropped_count(), 0);

        let mut clamped = NetImpairment::new(ImpairmentConfig::loss_only(95.0, 42));
        assert!(clamped.is_active());
        for _ in 0..2000 {
            let _ = clamped.should_drop();
        }
        let ratio = clamped.dropped_count() as f64 / 2000.0;
        assert!((0.45..=0.55).contains(&ratio), "ratio={ratio:.3}");
    }

    #[test]
    fn deterministic_seed_reproduces_identical_drop_sequence() {
        let mut a = NetImpairment::new(ImpairmentConfig::loss_only(12.5, 1337));
        let mut b = NetImpairment::new(ImpairmentConfig::loss_only(12.5, 1337));
        for _ in 0..500 {
            assert_eq!(a.should_drop(), b.should_drop());
        }
        assert_eq!(a.dropped_count(), b.dropped_count());
    }
}
