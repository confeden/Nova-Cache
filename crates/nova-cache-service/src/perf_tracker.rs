use std::sync::atomic::{AtomicU64, Ordering};

const MIN_PHYSICAL_HDD_READ_NS: u64 = 150_000;
const MIN_PHYSICAL_HDD_WRITE_NS: u64 = 100_000;

pub struct PerformanceTracker {
    pub total_hdd_read_time_ns: AtomicU64,
    pub total_cache_read_time_ns: AtomicU64,
    pub total_hdd_write_time_ns: AtomicU64,
    pub total_cache_write_time_ns: AtomicU64,
    pub total_hdd_read_ops: AtomicU64,
    pub total_cache_read_ops: AtomicU64,
    pub total_hdd_write_ops: AtomicU64,
    pub total_cache_write_ops: AtomicU64,
    pub driver_cache_hits: AtomicU64,
    pub driver_total_reads: AtomicU64,
    pub driver_total_writes: AtomicU64,
    pub ewma_hdd_read_ns: AtomicU64,
    pub ewma_hdd_write_ns: AtomicU64,
    pub ewma_cache_read_ns: AtomicU64,
    pub ewma_l2_read_ns: AtomicU64,
    pub window_hits: AtomicU64,
    pub window_misses: AtomicU64,
    pub window_l2_hits: AtomicU64,
    pub last_driver_hits: AtomicU64,
    pub last_driver_reads: AtomicU64,
    pub perf_counter_freq: AtomicU64,
}

impl PerformanceTracker {
    pub fn new() -> Self {
        Self {
            total_hdd_read_time_ns: AtomicU64::new(0),
            total_cache_read_time_ns: AtomicU64::new(0),
            total_hdd_write_time_ns: AtomicU64::new(0),
            total_cache_write_time_ns: AtomicU64::new(0),
            total_hdd_read_ops: AtomicU64::new(0),
            total_cache_read_ops: AtomicU64::new(0),
            total_hdd_write_ops: AtomicU64::new(0),
            total_cache_write_ops: AtomicU64::new(0),
            driver_cache_hits: AtomicU64::new(0),
            driver_total_reads: AtomicU64::new(0),
            driver_total_writes: AtomicU64::new(0),
            ewma_hdd_read_ns: AtomicU64::new(0),
            ewma_hdd_write_ns: AtomicU64::new(0),
            ewma_cache_read_ns: AtomicU64::new(0),
            ewma_l2_read_ns: AtomicU64::new(0),
            window_hits: AtomicU64::new(0),
            window_misses: AtomicU64::new(0),
            window_l2_hits: AtomicU64::new(0),
            last_driver_hits: AtomicU64::new(0),
            last_driver_reads: AtomicU64::new(0),
            perf_counter_freq: AtomicU64::new(0),
        }
    }

    fn update_ewma(slot: &AtomicU64, sample_ns: u64) {
        let mut prev = slot.load(Ordering::Relaxed);
        loop {
            let next = if prev == 0 {
                sample_ns
            } else {
                ((prev as u128 * 31 + sample_ns as u128) / 32) as u64
            };
            match slot.compare_exchange_weak(prev, next, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => break,
                Err(cur) => prev = cur,
            }
        }
    }

    fn maybe_decay_window(&self) {
        let h = self.window_hits.load(Ordering::Relaxed);
        let m = self.window_misses.load(Ordering::Relaxed);
        let total = h.saturating_add(m);
        if total < 16_384 {
            return;
        }
        let mut shift = 0u32;
        let mut t = total;
        while t >= 16_384 {
            t >>= 1;
            shift += 1;
        }
        let _ = self.window_hits.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
            Some(v >> shift)
        });
        let _ = self.window_misses.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
            Some(v >> shift)
        });
        let _ = self.window_l2_hits.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
            Some(v >> shift)
        });
    }

    pub fn set_perf_counter_freq(&self, freq: u64) {
        self.perf_counter_freq.store(freq, Ordering::Relaxed);
    }

    pub fn ticks_to_ns(&self, ticks: u64) -> u64 {
        let freq = self.perf_counter_freq.load(Ordering::Relaxed);
        if freq == 0 {
            return 0;
        }
        ((ticks as u128).saturating_mul(1_000_000_000u128) / (freq as u128)) as u64
    }

    pub fn record_hdd_read(&self, pre_op_tick: u64, post_op_tick: u64) {
        if post_op_tick > 0 {
            let latency_ns = if pre_op_tick > 0 && post_op_tick > pre_op_tick {
                self.ticks_to_ns(post_op_tick - pre_op_tick).min(250_000_000)
            } else {
                0
            };
            self.total_hdd_read_time_ns.fetch_add(latency_ns, Ordering::Relaxed);
            self.total_hdd_read_ops.fetch_add(1, Ordering::Relaxed);
            if latency_ns >= MIN_PHYSICAL_HDD_READ_NS {
                Self::update_ewma(&self.ewma_hdd_read_ns, latency_ns);
            }
        }
    }

    pub fn record_hdd_write(&self, pre_op_tick: u64, post_op_tick: u64) {
        if post_op_tick > 0 {
            let latency_ns = if pre_op_tick > 0 && post_op_tick > pre_op_tick {
                self.ticks_to_ns(post_op_tick - pre_op_tick).min(250_000_000)
            } else {
                0
            };
            self.total_hdd_write_time_ns.fetch_add(latency_ns, Ordering::Relaxed);
            self.total_hdd_write_ops.fetch_add(1, Ordering::Relaxed);
            if latency_ns >= MIN_PHYSICAL_HDD_WRITE_NS {
                Self::update_ewma(&self.ewma_hdd_write_ns, latency_ns);
            }
        }
    }

    pub fn record_l2_hit(&self) {
        self.window_l2_hits.fetch_add(1, Ordering::Relaxed);
    }

    pub fn set_l2_read_latency_us(&self, latency_us: f64) {
        if latency_us > 0.0 {
            let ns = (latency_us * 1000.0).round() as u64;
            self.ewma_l2_read_ns
                .store(ns.clamp(1_000, 250_000_000), Ordering::Relaxed);
        }
    }

    fn avg_latency_us(total_ns: u64, count: u64) -> f64 {
        if count == 0 {
            return 0.0;
        }
        ((total_ns / count) / 1000) as f64
    }

    pub fn update_driver_counters(&self, cached_hits: u64, total_reads: u64, total_writes: u64) {
        let prev_drv_hits = self.last_driver_hits.swap(cached_hits, Ordering::Relaxed);
        let prev_drv_reads = self.last_driver_reads.swap(total_reads, Ordering::Relaxed);
        let delta_hits = cached_hits.saturating_sub(prev_drv_hits);
        let delta_misses = total_reads.saturating_sub(prev_drv_reads);
        if delta_hits > 0 {
            self.window_hits.fetch_add(delta_hits, Ordering::Relaxed);
        }
        if delta_misses > 0 {
            self.window_misses.fetch_add(delta_misses, Ordering::Relaxed);
        }
        if delta_hits > 0 || delta_misses > 0 {
            self.maybe_decay_window();
        }
        self.driver_cache_hits.store(cached_hits, Ordering::Relaxed);
        self.driver_total_reads.store(total_reads, Ordering::Relaxed);
        self.driver_total_writes.store(total_writes, Ordering::Relaxed);
    }

    pub fn get_perf_multiplier(&self) -> f64 {
        let hits = self.window_hits.load(Ordering::Relaxed) as f64;
        let misses = self.window_misses.load(Ordering::Relaxed) as f64;
        let total = hits + misses;

        if total < 10.0 {
            return 1.0;
        }

        let ewma_hdd = self.ewma_hdd_read_ns.load(Ordering::Relaxed);
        let hdd_ops = self.total_hdd_read_ops.load(Ordering::Relaxed);
        let avg_hdd_ns = if ewma_hdd > 0 {
            (ewma_hdd as f64).max(MIN_PHYSICAL_HDD_READ_NS as f64)
        } else if hdd_ops > 0 {
            (self.total_hdd_read_time_ns.load(Ordering::Relaxed) as f64 / hdd_ops as f64)
                .max(MIN_PHYSICAL_HDD_READ_NS as f64)
        } else {
            1_500_000.0
        };

        let l2_hits = (self.window_l2_hits.load(Ordering::Relaxed) as f64).min(hits);
        let l1_hits = (hits - l2_hits).max(0.0);

        const L1_NS: f64 = 1_000.0;
        let ewma_l2 = self.ewma_l2_read_ns.load(Ordering::Relaxed);
        let l2_ns = if ewma_l2 > 0 { ewma_l2 as f64 } else { 350_000.0 };
        let without_cache_ns = total * avg_hdd_ns;
        let with_cache_ns = l1_hits * L1_NS + l2_hits * l2_ns + misses * avg_hdd_ns;

        (without_cache_ns / with_cache_ns).clamp(0.01, 100.0)
    }

    pub fn get_snapshot(&self) -> PerfSnapshot {
        let ewma_r = self.ewma_hdd_read_ns.load(Ordering::Relaxed);
        let ewma_w = self.ewma_hdd_write_ns.load(Ordering::Relaxed);
        let ewma_c = self.ewma_cache_read_ns.load(Ordering::Relaxed);
        PerfSnapshot {
            hdd_read_latency_us: if ewma_r > 0 {
                (ewma_r / 1000) as f64
            } else {
                Self::avg_latency_us(
                    self.total_hdd_read_time_ns.load(Ordering::Relaxed),
                    self.total_hdd_read_ops.load(Ordering::Relaxed),
                )
            },
            hdd_write_latency_us: if ewma_w > 0 {
                (ewma_w / 1000) as f64
            } else {
                Self::avg_latency_us(
                    self.total_hdd_write_time_ns.load(Ordering::Relaxed),
                    self.total_hdd_write_ops.load(Ordering::Relaxed),
                )
            },
            l1_read_latency_us: if ewma_c > 0 {
                (ewma_c / 1000) as f64
            } else if self.total_cache_read_ops.load(Ordering::Relaxed) > 0 {
                Self::avg_latency_us(
                    self.total_cache_read_time_ns.load(Ordering::Relaxed),
                    self.total_cache_read_ops.load(Ordering::Relaxed),
                )
            } else if self.driver_cache_hits.load(Ordering::Relaxed) > 0 {
                1.0
            } else {
                0.0
            },
            perf_multiplier: self.get_perf_multiplier(),
            driver_cache_hits: self.driver_cache_hits.load(Ordering::Relaxed),
            driver_total_reads: self.driver_total_reads.load(Ordering::Relaxed),
            driver_total_writes: self.driver_total_writes.load(Ordering::Relaxed),
            total_hdd_read_ops: self.total_hdd_read_ops.load(Ordering::Relaxed),
            total_cache_read_ops: self.total_cache_read_ops.load(Ordering::Relaxed),
            total_hdd_write_ops: self.total_hdd_write_ops.load(Ordering::Relaxed),
            total_cache_write_ops: self.total_cache_write_ops.load(Ordering::Relaxed),
        }
    }
}

#[derive(Debug, Clone)]
pub struct PerfSnapshot {
    pub hdd_read_latency_us: f64,
    pub hdd_write_latency_us: f64,
    pub l1_read_latency_us: f64,
    pub perf_multiplier: f64,
    pub driver_cache_hits: u64,
    pub driver_total_reads: u64,
    pub driver_total_writes: u64,
    pub total_hdd_read_ops: u64,
    pub total_cache_read_ops: u64,
    pub total_hdd_write_ops: u64,
    pub total_cache_write_ops: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_avg_latency() {
        assert_eq!(PerformanceTracker::avg_latency_us(0, 0), 0.0);
        assert_eq!(PerformanceTracker::avg_latency_us(10_000, 1), 10.0);
        assert_eq!(PerformanceTracker::avg_latency_us(25_000, 2), 12.0);
    }

    #[test]
    fn test_boost_no_data() {
        let tracker = PerformanceTracker::new();
        assert_eq!(tracker.get_perf_multiplier(), 1.0);
    }

    #[test]
    fn test_boost_counts_driver_cache_hits() {
        let tracker = PerformanceTracker::new();
        tracker.set_perf_counter_freq(1_000_000);
        tracker.record_hdd_read(100, 600);
        tracker.update_driver_counters(100, 1, 0);
        assert!(tracker.get_perf_multiplier() > 10.0);
    }

    #[test]
    fn test_ticks_to_ns_zero_freq_and_overflow_safe() {
        let tracker = PerformanceTracker::new();
        assert_eq!(tracker.ticks_to_ns(123_456), 0);
        tracker.set_perf_counter_freq(10_000_000);
        assert_eq!(tracker.ticks_to_ns(20_000_000_000), 2_000_000_000_000);
    }

    #[test]
    fn test_record_hdd_clamps_outliers_to_250ms() {
        let tracker = PerformanceTracker::new();
        tracker.set_perf_counter_freq(1_000_000);
        tracker.record_hdd_read(100, 5_000_100);
        tracker.record_hdd_write(100, 10_000_100);
        let snap = tracker.get_snapshot();
        assert_eq!(snap.hdd_read_latency_us, 250_000.0);
        assert_eq!(snap.hdd_write_latency_us, 250_000.0);
    }

    #[test]
    fn test_ewma_hdd_latency_recovers_after_spike() {
        let tracker = PerformanceTracker::new();
        tracker.set_perf_counter_freq(1_000_000);
        tracker.record_hdd_read(100, 50_100);
        assert_eq!(tracker.get_snapshot().hdd_read_latency_us, 50_000.0);

        for _ in 0..150 {
            tracker.record_hdd_read(100, 1_100);
        }
        let lat = tracker.get_snapshot().hdd_read_latency_us;
        assert!(lat < 2_500.0, "EWMA should recover quickly, got {} us", lat);
    }

    #[test]
    fn test_perf_multiplier_adapts_to_recent_window() {
        let tracker = PerformanceTracker::new();
        tracker.set_perf_counter_freq(1_000_000);
        for _ in 0..12_000 {
            tracker.record_hdd_read(100, 600);
        }
        tracker.update_driver_counters(0, 12_000, 0);
        let low_mult = tracker.get_perf_multiplier();
        assert!(low_mult < 1.05);
        for i in 1..=6 {
            tracker.update_driver_counters(i * 15_000, 12_000, 0);
        }
        assert!(tracker.get_perf_multiplier() > 5.0);
    }

    #[test]
    fn test_ewma_ignores_os_page_cache_reads() {
        let tracker = PerformanceTracker::new();
        tracker.set_perf_counter_freq(1_000_000);
        tracker.record_hdd_read(100, 4_100);
        for _ in 0..200 {
            tracker.record_hdd_read(100, 106);
        }
        assert_eq!(tracker.get_snapshot().hdd_read_latency_us, 4_000.0);
    }

    #[test]
    fn test_perf_multiplier_accounts_for_l2_latency() {
        let l1_only = PerformanceTracker::new();
        l1_only.set_perf_counter_freq(1_000_000);
        l1_only.record_hdd_read(100, 4_100);
        l1_only.set_l2_read_latency_us(400.0);
        l1_only.update_driver_counters(900, 100, 0);
        let l1_mult = l1_only.get_perf_multiplier();

        let l2_only = PerformanceTracker::new();
        l2_only.set_perf_counter_freq(1_000_000);
        l2_only.record_hdd_read(100, 4_100);
        l2_only.set_l2_read_latency_us(400.0);
        for _ in 0..900 {
            l2_only.record_l2_hit();
        }
        l2_only.update_driver_counters(900, 100, 0);
        let l2_mult = l2_only.get_perf_multiplier();

        assert!((4.5..=6.0).contains(&l2_mult));
        assert!(l2_mult < l1_mult);
    }

    #[test]
    fn test_window_decay_handles_large_burst() {
        let tracker = PerformanceTracker::new();
        tracker.update_driver_counters(100_000, 10_000, 0);
        let h = tracker.window_hits.load(Ordering::Relaxed);
        let m = tracker.window_misses.load(Ordering::Relaxed);
        assert!(h + m < 16_384);
        let ratio = h as f64 / m as f64;
        assert!((9.5..=10.5).contains(&ratio));
    }
}
