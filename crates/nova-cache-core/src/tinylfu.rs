use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};

const NUM_ROWS: usize = 4;
const COUNTER_BITS: usize = 4;
const COUNTER_MASK: u8 = 0x0F;
const MIN_DOORKEEPER_BITS: usize = 65_536;

pub struct TinyLFU {
    sketch: Vec<AtomicU8>,
    sketch_width: usize,
    sketch_mask: usize,
    doorkeeper: Vec<AtomicU64>,
    doorkeeper_mask: usize,
    access_count: AtomicU64,
    reset_window: u64,
    threshold: AtomicU64,
    pub admitted: AtomicU64,
    pub rejected: AtomicU64,
}

pub const MAX_ADMISSION_THRESHOLD: u64 = 3;

impl TinyLFU {
    pub fn new(estimated_entries: usize) -> Self {
        let sketch_width = (estimated_entries / 2).next_power_of_two().max(64);
        let sketch_size = (sketch_width * NUM_ROWS + 1) / 2;
        let doorkeeper_bits = estimated_entries
            .saturating_mul(4)
            .next_power_of_two()
            .max(MIN_DOORKEEPER_BITS);
        let doorkeeper_words = doorkeeper_bits / 64;
        let reset_window = (estimated_entries.saturating_mul(10) as u64).clamp(65_536, 1_000_000);

        Self {
            sketch: (0..sketch_size).map(|_| AtomicU8::new(0)).collect(),
            sketch_width,
            sketch_mask: sketch_width - 1,
            doorkeeper: (0..doorkeeper_words).map(|_| AtomicU64::new(0)).collect(),
            doorkeeper_mask: doorkeeper_bits - 1,
            access_count: AtomicU64::new(0),
            reset_window,
            threshold: AtomicU64::new(1),
            admitted: AtomicU64::new(0),
            rejected: AtomicU64::new(0),
        }
    }

    /// Record an access to `key` and return the estimated frequency.
    ///
    /// This should be called on every cache access (hit or miss) to keep
    /// the frequency sketch up to date.
    pub fn access(&self, key: u64) -> u64 {
        let count = self.access_count.fetch_add(1, Ordering::Relaxed);

        // Periodic W-TinyLFU aging: halve sketch counters and clear doorkeeper
        if count > 0 && count % self.reset_window == 0 {
            self.reset_sketch();
        }

        // Check doorkeeper first using splitmix64 to avoid clustering sequential keys
        let dk_idx = (splitmix64(key) as usize) & self.doorkeeper_mask;
        let dk_word = dk_idx / 64;
        let dk_bit = dk_idx % 64;
        let dk_mask = 1u64 << dk_bit;

        let prev = self.doorkeeper[dk_word].fetch_or(dk_mask, Ordering::Relaxed);
        if prev & dk_mask == 0 {
            // Not seen before → admitted to doorkeeper only, return frequency 0
            return 0;
        }

        // Seen at least once → increment in sketch and return count
        self.increment_sketch(key)
    }

    /// Check if a key would be admitted (without modifying state).
    ///
    /// Returns `true` if the key's frequency exceeds the admission threshold.
    pub fn should_admit(&self, key: u64) -> bool {
        let freq = self.count_sketch(key);
        freq >= self.threshold.load(Ordering::Relaxed)
    }

    /// Check whether `key` is already present in the doorkeeper Bloom filter (read-only).
    /// Returns `false` on a key's very first encounter before `access()` records it.
    pub fn seen_in_doorkeeper(&self, key: u64) -> bool {
        let dk_idx = (splitmix64(key) as usize) & self.doorkeeper_mask;
        let dk_word = dk_idx / 64;
        let dk_bit = dk_idx % 64;
        (self.doorkeeper[dk_word].load(Ordering::Relaxed) & (1u64 << dk_bit)) != 0
    }

    /// Get the current admission threshold.
    pub fn threshold(&self) -> u64 {
        self.threshold.load(Ordering::Relaxed)
    }

    /// Get total access count since last reset.
    pub fn access_count(&self) -> u64 {
        self.access_count.load(Ordering::Relaxed)
    }

    /// Get admission statistics.
    pub fn stats(&self) -> (u64, u64, u64) {
        (
            self.access_count(),
            self.admitted.load(Ordering::Relaxed),
            self.rejected.load(Ordering::Relaxed),
        )
    }

    pub fn adjust_threshold_with_utilization(&self, hit_rate: f64, l2_util_pct: f64) {
        if l2_util_pct < 70.0 {
            self.threshold.store(1, Ordering::Relaxed);
            return;
        }
        let current = self.threshold.load(Ordering::Relaxed);
        let next = if hit_rate > 0.8 {
            (current + 1).clamp(1, MAX_ADMISSION_THRESHOLD)
        } else if hit_rate < 0.6 && current > 1 {
            (current - 1).clamp(1, MAX_ADMISSION_THRESHOLD)
        } else {
            current.clamp(1, MAX_ADMISSION_THRESHOLD)
        };
        self.threshold.store(next, Ordering::Relaxed);
    }

    /// Standard W-TinyLFU aging: halve every 4-bit counter in the sketch and clear the doorkeeper.
    fn reset_sketch(&self) {
        for slot in &self.sketch {
            let b = slot.load(Ordering::Relaxed);
            slot.store((b >> 1) & 0x77, Ordering::Relaxed);
        }
        for word in &self.doorkeeper {
            word.store(0, Ordering::Relaxed);
        }
    }

    /// Increment the count for `key` in the sketch and return the new value.
    fn increment_sketch(&self, key: u64) -> u64 {
        let mut min_freq = u64::MAX;

        for row in 0..NUM_ROWS {
            let idx = self.sketch_index(key, row);
            let byte_idx = idx / 2;
            let is_high = idx % 2 == 1;

            let slot = &self.sketch[byte_idx];
            let new_counter = loop {
                let byte = slot.load(Ordering::Relaxed);
                let counter = if is_high {
                    (byte >> COUNTER_BITS) & COUNTER_MASK
                } else {
                    byte & COUNTER_MASK
                };
                if counter >= COUNTER_MASK {
                    break COUNTER_MASK;
                }
                let next = counter + 1;
                let new_byte = if is_high {
                    (byte & 0x0F) | (next << COUNTER_BITS)
                } else {
                    (byte & 0xF0) | next
                };
                if slot
                    .compare_exchange_weak(byte, new_byte, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
                {
                    break next;
                }
            };

            if (new_counter as u64) < min_freq {
                min_freq = new_counter as u64;
            }
        }

        min_freq
    }

    /// Read the count for `key` from the sketch (without incrementing).
    fn count_sketch(&self, key: u64) -> u64 {
        let mut min_freq = u64::MAX;

        for row in 0..NUM_ROWS {
            let idx = self.sketch_index(key, row);
            let byte_idx = idx / 2;
            let is_high = idx % 2 == 1;

            let byte = self.sketch[byte_idx].load(Ordering::Relaxed);
            let counter = if is_high {
                (byte >> COUNTER_BITS) & COUNTER_MASK
            } else {
                byte & COUNTER_MASK
            };

            if (counter as u64) < min_freq {
                min_freq = counter as u64;
            }
        }

        min_freq
    }

    #[inline]
    fn sketch_index(&self, key: u64, row: usize) -> usize {
        let hash = splitmix64(key.wrapping_add((row as u64).wrapping_mul(0x9E3779B97F4A7C15)));
        row * self.sketch_width + ((hash as usize) & self.sketch_mask)
    }
}

#[inline]
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E3779B97F4A7C15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
    z ^ (z >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tinylfu_basic() {
        let filter = TinyLFU::new(1024);

        // First access: doorkeeper admits, returns 0
        assert_eq!(filter.access(42), 0);

        // Second access: now in sketch, returns 1
        assert_eq!(filter.access(42), 1);

        // Third access: returns 2
        assert_eq!(filter.access(42), 2);
    }

    #[test]
    fn test_tinylfu_should_admit() {
        let filter = TinyLFU::new(1024);
        filter.threshold.store(2, Ordering::Relaxed);

        // Not seen → should not admit
        assert!(!filter.should_admit(100));

        // Seen once (in doorkeeper) → frequency 0 → reject
        filter.access(100);
        assert!(!filter.should_admit(100));

        // Seen twice → frequency 1 → reject (threshold=2)
        filter.access(100);
        assert!(!filter.should_admit(100));

        // Seen 3 times → frequency 2 → admit
        filter.access(100);
        assert!(filter.should_admit(100));
    }

    #[test]
    fn test_tinylfu_different_keys() {
        let filter = TinyLFU::new(1024);

        for i in 0..100 {
            filter.access(i);
        }

        // Each key seen once → doorkeeper blocks, frequency 0
        for i in 0..100 {
            assert_eq!(filter.count_sketch(i), 0);
        }
    }

    #[test]
    fn test_tinylfu_sketch_accuracy() {
        let filter = TinyLFU::new(4096);

        // Access key 1 many times
        for _ in 0..10 {
            filter.access(1);
        }

        // Access key 2 a few times
        for _ in 0..3 {
            filter.access(2);
        }

        let freq1 = filter.count_sketch(1);
        let freq2 = filter.count_sketch(2);

        assert!(
            freq1 > freq2,
            "key 1 (10x) should have higher freq than key 2 (3x): {} vs {}",
            freq1,
            freq2
        );
    }

    #[test]
    fn test_tinylfu_sketch_uses_all_four_rows() {
        let filter = TinyLFU::new(1024);
        let w = filter.sketch_width;
        for row in 0..NUM_ROWS {
            let idx = filter.sketch_index(42, row);
            assert!(
                idx >= row * w && idx < (row + 1) * w,
                "row {} index {} outside [{}..{})",
                row,
                idx,
                row * w,
                (row + 1) * w
            );
        }
        filter.access(42);
        filter.access(42);
        for row in 0..NUM_ROWS {
            let idx = filter.sketch_index(42, row);
            let byte = filter.sketch[idx / 2].load(Ordering::Relaxed);
            let c = if idx % 2 == 1 { byte >> 4 } else { byte & 0x0F };
            assert_eq!(c, 1, "row {} counter should be incremented", row);
        }
    }

    #[test]
    fn test_tinylfu_adjust_threshold_with_utilization() {
        let filter = TinyLFU::new(1024);
        filter.threshold.store(15, Ordering::Relaxed);

        // Low utilization (< 70%) resets pinned threshold straight to 1 even at 95% hit rate.
        filter.adjust_threshold_with_utilization(0.95, 10.0);
        assert_eq!(filter.threshold(), 1);

        // High utilization (>= 70%) steps up on high hit rate, capped at MAX_ADMISSION_THRESHOLD (3).
        filter.adjust_threshold_with_utilization(0.90, 85.0);
        assert_eq!(filter.threshold(), 2);
        filter.adjust_threshold_with_utilization(0.90, 85.0);
        assert_eq!(filter.threshold(), 3);
        filter.adjust_threshold_with_utilization(0.90, 85.0);
        assert_eq!(filter.threshold(), 3);

        // Low hit rate steps down under high utilization.
        filter.adjust_threshold_with_utilization(0.50, 85.0);
        assert_eq!(filter.threshold(), 2);

        // Clamps pre-existing high threshold immediately on neutral hit rate.
        filter.threshold.store(15, Ordering::Relaxed);
        filter.adjust_threshold_with_utilization(0.70, 85.0);
        assert_eq!(filter.threshold(), 3);
    }

    #[test]
    fn test_tinylfu_halving_preserves_ordering() {
        let filter = TinyLFU::new(4096);
        for _ in 0..9 {
            filter.access(111); // doorkeeper + 8 increments
        }
        for _ in 0..3 {
            filter.access(222); // doorkeeper + 2 increments
        }
        assert_eq!(filter.count_sketch(111), 8);
        assert_eq!(filter.count_sketch(222), 2);

        filter.reset_sketch();
        assert_eq!(filter.count_sketch(111), 4);
        assert_eq!(filter.count_sketch(222), 1);
    }

    #[test]
    fn test_seen_in_doorkeeper_is_read_only() {
        let filter = TinyLFU::new(4096);
        assert!(!filter.seen_in_doorkeeper(4242));
        assert!(!filter.seen_in_doorkeeper(4242));
        assert_eq!(filter.access(4242), 0);
        assert!(filter.seen_in_doorkeeper(4242));
    }

    #[test]
    fn test_splitmix64_distribution() {
        // Verify no collisions for small inputs
        let mut seen = std::collections::HashSet::new();
        for i in 0..1000 {
            let h = splitmix64(i);
            assert!(seen.insert(h), "collision at i={}: hash={}", i, h);
        }
    }
}
