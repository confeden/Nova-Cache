//! Cost-aware group-level learned policy (`GL-Cache` + `HALP` + `LHD` hybrid).
//!
//! Tracks lock-free online reuse probability and EWMA miss cost across 10 workload
//! groups (`IoClass` 0..4 × `{Random, Sequential}`). Produces:
//! - dynamic L2 priority bonuses (0..=60) so high-reuse / high-latency groups stay resident longer
//! - compact 0..=2 `cost_hint` bytes for `S3FifoCache` HALP-style 2-candidate tie-breaking

use std::sync::atomic::{AtomicU64, Ordering};

pub const NUM_GROUPS: usize = 10;
const DECAY_INTERVAL_OPS: u64 = 16_384;
const MAX_L2_BONUS: u32 = 60;
const MIN_SAMPLES_FULL_WEIGHT: f64 = 16.0;

struct GroupStats {
    admissions: AtomicU64,
    reuses: AtomicU64,
    ewma_miss_cost_us: AtomicU64,
}

impl Default for GroupStats {
    fn default() -> Self {
        Self {
            admissions: AtomicU64::new(0),
            reuses: AtomicU64::new(0),
            ewma_miss_cost_us: AtomicU64::new(0),
        }
    }
}

pub struct GroupLearnedPolicy {
    groups: [GroupStats; NUM_GROUPS],
    total_ops: AtomicU64,
}

impl Default for GroupLearnedPolicy {
    fn default() -> Self {
        Self::new()
    }
}

impl GroupLearnedPolicy {
    pub fn new() -> Self {
        Self {
            groups: std::array::from_fn(|_| GroupStats::default()),
            total_ops: AtomicU64::new(0),
        }
    }

    #[inline]
    pub fn group_index(io_class: u8, is_sequential: bool) -> usize {
        (io_class.min(4) as usize) * 2 + (is_sequential as usize)
    }

    #[inline]
    fn prior_bonus(io_class: u8, is_sequential: bool) -> f64 {
        match (io_class.min(4), is_sequential) {
            (2, false) => 35.0, // GameAndShader random
            (2, true) => 18.0,  // GameAndShader seq
            (3, false) => 30.0, // SmallRandomMeta random
            (1, false) => 28.0, // SystemCode random
            (1, true) => 16.0,  // SystemCode seq
            (3, true) => 12.0,
            (0, false) => 14.0, // Normal random
            (0, true) => 4.0,   // Normal seq
            _ => 0.0,           // BypassL2
        }
    }

    #[inline]
    fn maybe_decay(&self) {
        let ops = self.total_ops.fetch_add(1, Ordering::Relaxed) + 1;
        if ops & (DECAY_INTERVAL_OPS - 1) == 0 {
            for g in &self.groups {
                let a = g.admissions.load(Ordering::Relaxed);
                let r = g.reuses.load(Ordering::Relaxed);
                g.admissions.store(a >> 1, Ordering::Relaxed);
                g.reuses.store(r >> 1, Ordering::Relaxed);
            }
        }
    }

    pub fn record_admission(&self, io_class: u8, is_sequential: bool, miss_cost_us: u64) {
        let g = &self.groups[Self::group_index(io_class, is_sequential)];
        g.admissions.fetch_add(1, Ordering::Relaxed);
        let cost = miss_cost_us.clamp(10, 100_000);
        let prev = g.ewma_miss_cost_us.load(Ordering::Relaxed);
        let next = if prev == 0 {
            cost
        } else {
            ((prev * 15) + cost) / 16
        };
        g.ewma_miss_cost_us.store(next, Ordering::Relaxed);
        self.maybe_decay();
    }

    pub fn record_reuse(&self, io_class: u8, is_sequential: bool) {
        let g = &self.groups[Self::group_index(io_class, is_sequential)];
        g.reuses.fetch_add(1, Ordering::Relaxed);
        self.maybe_decay();
    }

    /// Learned L2 priority bonus (`0..=60`), blending smoothly from priors while warming up.
    pub fn l2_group_bonus(&self, io_class: u8, is_sequential: bool) -> u32 {
        let g = &self.groups[Self::group_index(io_class, is_sequential)];
        let admissions = g.admissions.load(Ordering::Relaxed) as f64;
        let reuses = g.reuses.load(Ordering::Relaxed) as f64;
        let cost_us = g.ewma_miss_cost_us.load(Ordering::Relaxed).max(50) as f64;

        let prior = Self::prior_bonus(io_class, is_sequential);
        if admissions < 1.0 {
            return (prior.round() as u32).min(MAX_L2_BONUS);
        }

        let reuse_rate = (reuses / admissions).clamp(0.0, 1.0);
        let cost_factor = (1.0 + (cost_us / 100.0)).log2().clamp(0.5, 8.0);
        let learned = (reuse_rate * cost_factor * 10.0).clamp(0.0, MAX_L2_BONUS as f64);

        let weight = (admissions / MIN_SAMPLES_FULL_WEIGHT).clamp(0.0, 1.0);
        let blended = prior * (1.0 - weight) + learned * weight;
        (blended.round() as u32).min(MAX_L2_BONUS)
    }

    /// Compact HALP eviction-resistance hint (`0..=2`) for `S3FifoCache` entries.
    pub fn l1_cost_hint(&self, io_class: u8, is_sequential: bool, in_l2: bool) -> u8 {
        let bonus = self.l2_group_bonus(io_class, is_sequential);
        if !is_sequential && !in_l2 && bonus >= 25 {
            2
        } else if bonus >= 15 {
            1
        } else {
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_learns_high_reuse_random_over_oneshot_sequential() {
        let policy = GroupLearnedPolicy::new();
        for _ in 0..64 {
            policy.record_admission(2, false, 8_000); // random game, 8ms HDD miss
            policy.record_reuse(2, false);
        }
        for _ in 0..64 {
            policy.record_admission(0, true, 500); // sequential scan, 0.5ms
        }
        let game_bonus = policy.l2_group_bonus(2, false);
        let scan_bonus = policy.l2_group_bonus(0, true);
        assert!(game_bonus >= 40, "expected high game bonus, got {}", game_bonus);
        assert_eq!(scan_bonus, 0, "expected zero scan bonus, got {}", scan_bonus);

        assert_eq!(policy.l1_cost_hint(2, false, false), 2);
        assert_eq!(policy.l1_cost_hint(0, true, true), 0);
    }

    #[test]
    fn test_decay_adapts_on_workload_shift() {
        let policy = GroupLearnedPolicy::new();
        for _ in 0..64 {
            policy.record_admission(3, false, 4_000);
            policy.record_reuse(3, false);
        }
        let hot = policy.l2_group_bonus(3, false);
        assert!(hot >= 30);

        // Trigger several decay windows with zero new reuses.
        for _ in 0..(DECAY_INTERVAL_OPS * 4) {
            policy.record_admission(0, true, 200);
        }
        // Now admit fresh un-reused samples for class 3.
        for _ in 0..64 {
            policy.record_admission(3, false, 500);
        }
        let cooled = policy.l2_group_bonus(3, false);
        assert!(cooled < hot, "expected cooled {} < hot {}", cooled, hot);
    }
}
