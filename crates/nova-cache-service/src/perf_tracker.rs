use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use nova_cache_driver_comm::shared_mem::SharedMemTelemetryTail;

const MIN_PHYSICAL_HDD_READ_NS: u64 = 150_000;
const MIN_PHYSICAL_HDD_WRITE_NS: u64 = 100_000;
const MAX_PHYSICAL_HDD_BPS: u64 = 2_500_000_000;
const MIN_HDD_BW_BPS: u64 = 10_000_000;
const DEFAULT_HDD_BW_BPS: u64 = 150_000_000;
const DEFAULT_HDD_OVERHEAD_NS: u64 = 1_500_000;
const DEFAULT_CHUNK_BYTES: u64 = 65_536;

const FALLBACK_L1_OVERHEAD_NS: f64 = 1_500.0;
const FALLBACK_L1_BW_BPS: f64 = 20_000_000_000.0;
const DEFAULT_L2_BW_BPS: f64 = 350_000_000.0;
const DEFAULT_L2_LAT_NS: f64 = 350_000.0;
const LZ4_DECOMP_BW_BPS: f64 = 2_000_000_000.0;
const RAM_CEILING_BW_BPS: f64 = 80_000_000_000.0;

const WINDOW_MAX_IRPS: u64 = 32_768;
const WINDOW_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_IRPS_LATENCY_NS: u64 = 250_000_000;
const MAX_MODELED_HDD_SEEK_NS: f64 = 12_000_000.0;
const LARGE_READ_THRESHOLD_BYTES: u64 = 131_072;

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
    l2_bench_lat_ns: AtomicU64,
    l2_read_bw_bps: AtomicU64,
    l2_lz4_ratio_permille: AtomicU64,
    ewma_hdd_overhead_ns: AtomicU64,
    has_hdd_overhead_sample: AtomicBool,
    ewma_hdd_bw_bps: AtomicU64,
    ewma_miss_chunk_bytes: AtomicU64,
    // Unified sliding window (all decayed together with the same shift)
    win_l1_irps: AtomicU64,
    win_l1_bytes: AtomicU64,
    win_l1_ns: AtomicU64,
    win_l2_irps: AtomicU64,
    win_l2_bytes: AtomicU64,
    win_l2_ns: AtomicU64,
    win_miss_irps: AtomicU64,
    win_miss_bytes: AtomicU64,
    win_miss_ns: AtomicU64,
    win_miss_unmeasured_irps: AtomicU64,
    win_miss_unmeasured_bytes: AtomicU64,
    window_decaying: AtomicBool,
    // Legacy fallback reconciliation
    pending_fallback_l2_hits: AtomicU64,
    fallback_miss_irps_from_ring: AtomicU64,
    // Driver telemetry tail mode & monotonic watermarks
    driver_telemetry_active: AtomicBool,
    last_tel_l1_irps: AtomicU64,
    last_tel_l1_bytes: AtomicU64,
    last_tel_l1_ticks: AtomicU64,
    last_tel_l2_irps: AtomicU64,
    last_tel_l2_bytes: AtomicU64,
    last_tel_l2_ticks: AtomicU64,
    last_tel_miss_irps: AtomicU64,
    last_tel_miss_bytes: AtomicU64,
    last_tel_miss_ticks: AtomicU64,
    last_tel_phys_irps: AtomicU64,
    last_tel_phys_bytes: AtomicU64,
    last_tel_phys_ticks: AtomicU64,
    last_tel_large_bytes: AtomicU64,
    last_tel_large_ticks: AtomicU64,
    pub last_driver_hits: AtomicU64,
    pub last_driver_reads: AtomicU64,
    pub last_decay_hdd_ops: AtomicU64,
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
            l2_bench_lat_ns: AtomicU64::new(0),
            l2_read_bw_bps: AtomicU64::new(0),
            l2_lz4_ratio_permille: AtomicU64::new(1000),
            ewma_hdd_overhead_ns: AtomicU64::new(0),
            has_hdd_overhead_sample: AtomicBool::new(false),
            ewma_hdd_bw_bps: AtomicU64::new(0),
            ewma_miss_chunk_bytes: AtomicU64::new(DEFAULT_CHUNK_BYTES),
            win_l1_irps: AtomicU64::new(0),
            win_l1_bytes: AtomicU64::new(0),
            win_l1_ns: AtomicU64::new(0),
            win_l2_irps: AtomicU64::new(0),
            win_l2_bytes: AtomicU64::new(0),
            win_l2_ns: AtomicU64::new(0),
            win_miss_irps: AtomicU64::new(0),
            win_miss_bytes: AtomicU64::new(0),
            win_miss_ns: AtomicU64::new(0),
            win_miss_unmeasured_irps: AtomicU64::new(0),
            win_miss_unmeasured_bytes: AtomicU64::new(0),
            window_decaying: AtomicBool::new(false),
            pending_fallback_l2_hits: AtomicU64::new(0),
            fallback_miss_irps_from_ring: AtomicU64::new(0),
            driver_telemetry_active: AtomicBool::new(false),
            last_tel_l1_irps: AtomicU64::new(0),
            last_tel_l1_bytes: AtomicU64::new(0),
            last_tel_l1_ticks: AtomicU64::new(0),
            last_tel_l2_irps: AtomicU64::new(0),
            last_tel_l2_bytes: AtomicU64::new(0),
            last_tel_l2_ticks: AtomicU64::new(0),
            last_tel_miss_irps: AtomicU64::new(0),
            last_tel_miss_bytes: AtomicU64::new(0),
            last_tel_miss_ticks: AtomicU64::new(0),
            last_tel_phys_irps: AtomicU64::new(0),
            last_tel_phys_bytes: AtomicU64::new(0),
            last_tel_phys_ticks: AtomicU64::new(0),
            last_tel_large_bytes: AtomicU64::new(0),
            last_tel_large_ticks: AtomicU64::new(0),
            last_driver_hits: AtomicU64::new(0),
            last_driver_reads: AtomicU64::new(0),
            last_decay_hdd_ops: AtomicU64::new(0),
            perf_counter_freq: AtomicU64::new(0),
        }
    }

    #[inline]
    fn monotonic_delta(slot: &AtomicU64, current: u64) -> u64 {
        let prev = slot.fetch_max(current, Ordering::Relaxed);
        current.saturating_sub(prev)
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

    fn update_ewma_allow_zero(slot: &AtomicU64, has_sample: &AtomicBool, sample_ns: u64) {
        if !has_sample.load(Ordering::Acquire) {
            slot.store(sample_ns, Ordering::Relaxed);
            has_sample.store(true, Ordering::Release);
            return;
        }
        let mut prev = slot.load(Ordering::Relaxed);
        loop {
            let next = ((prev as u128 * 31 + sample_ns as u128) / 32) as u64;
            match slot.compare_exchange_weak(prev, next, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => break,
                Err(cur) => prev = cur,
            }
        }
    }

    #[inline]
    fn is_physical_read(bytes: u64, latency_ns: u64) -> bool {
        latency_ns >= MIN_PHYSICAL_HDD_READ_NS
            && (bytes == 0
                || (bytes as u128) * 1_000_000_000u128
                    <= (latency_ns as u128) * (MAX_PHYSICAL_HDD_BPS as u128))
    }

    fn update_hdd_model(
        &self,
        irps: u64,
        bytes: u64,
        total_ns: u64,
        large_bytes: u64,
        large_ns: u64,
    ) {
        if large_bytes > 0 && large_ns > 0 {
            let bw = ((large_bytes as u128 * 1_000_000_000u128) / large_ns as u128)
                .clamp(MIN_HDD_BW_BPS as u128, MAX_PHYSICAL_HDD_BPS as u128) as u64;
            Self::update_ewma(&self.ewma_hdd_bw_bps, bw);
        } else if irps > 0 && bytes / irps >= DEFAULT_CHUNK_BYTES && total_ns > 0 {
            let inst_bw = ((bytes as u128 * 1_000_000_000u128) / total_ns as u128)
                .clamp(MIN_HDD_BW_BPS as u128, MAX_PHYSICAL_HDD_BPS as u128) as u64;
            let floor_bw = self
                .ewma_hdd_bw_bps
                .load(Ordering::Relaxed)
                .max(DEFAULT_HDD_BW_BPS);
            if inst_bw > floor_bw {
                Self::update_ewma(&self.ewma_hdd_bw_bps, inst_bw);
            }
        }

        if irps > 0 && total_ns > 0 {
            let avg_ns = total_ns / irps;
            let avg_bytes = bytes / irps;
            Self::update_ewma(&self.ewma_hdd_read_ns, avg_ns);
            let bw = match self.ewma_hdd_bw_bps.load(Ordering::Relaxed) {
                0 => DEFAULT_HDD_BW_BPS,
                v => v,
            };
            let transfer_ns = ((avg_bytes as u128 * 1_000_000_000u128) / bw as u128) as u64;
            let overhead_ns = avg_ns.saturating_sub(transfer_ns);
            Self::update_ewma_allow_zero(
                &self.ewma_hdd_overhead_ns,
                &self.has_hdd_overhead_sample,
                overhead_ns,
            );
        }
    }

    fn shift_atomic(slot: &AtomicU64, shift: u32) {
        let _ = slot.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| Some(v >> shift));
    }

    fn maybe_decay_window(&self) {
        let total_irps = self
            .win_l1_irps
            .load(Ordering::Relaxed)
            .saturating_add(self.win_l2_irps.load(Ordering::Relaxed))
            .saturating_add(self.win_miss_irps.load(Ordering::Relaxed));
        let total_bytes = self
            .win_l1_bytes
            .load(Ordering::Relaxed)
            .saturating_add(self.win_l2_bytes.load(Ordering::Relaxed))
            .saturating_add(self.win_miss_bytes.load(Ordering::Relaxed));
        if total_irps < WINDOW_MAX_IRPS && total_bytes < WINDOW_MAX_BYTES {
            return;
        }
        if self
            .window_decaying
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        let mut shift = 0u32;
        let mut ti = total_irps;
        let mut tb = total_bytes;
        while (ti >= WINDOW_MAX_IRPS || tb >= WINDOW_MAX_BYTES) && shift < 63 {
            ti >>= 1;
            tb >>= 1;
            shift += 1;
        }
        if shift > 0 {
            Self::shift_atomic(&self.win_l1_irps, shift);
            Self::shift_atomic(&self.win_l1_bytes, shift);
            Self::shift_atomic(&self.win_l1_ns, shift);
            Self::shift_atomic(&self.win_l2_irps, shift);
            Self::shift_atomic(&self.win_l2_bytes, shift);
            Self::shift_atomic(&self.win_l2_ns, shift);
            Self::shift_atomic(&self.win_miss_irps, shift);
            Self::shift_atomic(&self.win_miss_bytes, shift);
            Self::shift_atomic(&self.win_miss_ns, shift);
            Self::shift_atomic(&self.win_miss_unmeasured_irps, shift);
            Self::shift_atomic(&self.win_miss_unmeasured_bytes, shift);
        }
        self.window_decaying.store(false, Ordering::Release);
    }

    pub fn set_perf_counter_freq(&self, freq: u64) {
        self.perf_counter_freq.store(freq, Ordering::Relaxed);
    }

    pub fn is_driver_telemetry_active(&self) -> bool {
        self.driver_telemetry_active.load(Ordering::Relaxed)
    }

    /// Pull stale high HDD latency spikes 1/8th closer to a neutral 1.5 ms baseline
    /// when no new physical HDD read occurred, without inflating fast sequential reads.
    pub fn decay_hdd_latency_ewma(&self) {
        let ops = self.total_hdd_read_ops.load(Ordering::Relaxed);
        let prev_ops = self.last_decay_hdd_ops.swap(ops, Ordering::Relaxed);
        if ops > prev_ops {
            return;
        }
        let mut cur = self.ewma_hdd_read_ns.load(Ordering::Relaxed);
        while cur > DEFAULT_HDD_OVERHEAD_NS {
            let next = ((cur as u128 * 7 + DEFAULT_HDD_OVERHEAD_NS as u128) / 8) as u64;
            match self.ewma_hdd_read_ns.compare_exchange_weak(
                cur,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(c) => cur = c,
            }
        }
        if self.has_hdd_overhead_sample.load(Ordering::Acquire) {
            let mut cur_oh = self.ewma_hdd_overhead_ns.load(Ordering::Relaxed);
            while cur_oh > DEFAULT_HDD_OVERHEAD_NS {
                let next = ((cur_oh as u128 * 7 + DEFAULT_HDD_OVERHEAD_NS as u128) / 8) as u64;
                match self.ewma_hdd_overhead_ns.compare_exchange_weak(
                    cur_oh,
                    next,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(c) => cur_oh = c,
                }
            }
        }
    }

    pub fn ticks_to_ns(&self, ticks: u64) -> u64 {
        let freq = self.perf_counter_freq.load(Ordering::Relaxed);
        if freq == 0 {
            return 0;
        }
        ((ticks as u128).saturating_mul(1_000_000_000u128) / (freq as u128)) as u64
    }

    pub fn record_hdd_read_irp(&self, bytes: u64, pre_op_tick: u64, post_op_tick: u64) {
        if post_op_tick == 0 {
            return;
        }
        let latency_ns = if pre_op_tick > 0 && post_op_tick > pre_op_tick {
            self.ticks_to_ns(post_op_tick - pre_op_tick)
                .min(MAX_IRPS_LATENCY_NS)
        } else {
            0
        };
        let eff_bytes = bytes.max(4_096);
        self.total_hdd_read_time_ns
            .fetch_add(latency_ns, Ordering::Relaxed);
        self.total_hdd_read_ops.fetch_add(1, Ordering::Relaxed);
        if bytes > 0 {
            Self::update_ewma(
                &self.ewma_miss_chunk_bytes,
                bytes.clamp(4_096, DEFAULT_CHUNK_BYTES),
            );
        }
        if Self::is_physical_read(eff_bytes, latency_ns) {
            let (large_bytes, large_ns) = if eff_bytes >= LARGE_READ_THRESHOLD_BYTES {
                (eff_bytes, latency_ns)
            } else {
                (0, 0)
            };
            self.update_hdd_model(1, eff_bytes, latency_ns, large_bytes, large_ns);
        }
        if !self.driver_telemetry_active.load(Ordering::Relaxed) {
            self.win_miss_irps.fetch_add(1, Ordering::Relaxed);
            self.win_miss_bytes
                .fetch_add(eff_bytes, Ordering::Relaxed);
            self.win_miss_ns.fetch_add(latency_ns, Ordering::Relaxed);
            self.fallback_miss_irps_from_ring
                .fetch_add(1, Ordering::Relaxed);
            self.maybe_decay_window();
        }
    }

    #[cfg(test)]
    pub fn record_hdd_read(&self, pre_op_tick: u64, post_op_tick: u64) {
        self.record_hdd_read_irp(DEFAULT_CHUNK_BYTES, pre_op_tick, post_op_tick);
    }

    pub fn record_hdd_write(&self, pre_op_tick: u64, post_op_tick: u64) {
        if post_op_tick > 0 {
            let latency_ns = if pre_op_tick > 0 && post_op_tick > pre_op_tick {
                self.ticks_to_ns(post_op_tick - pre_op_tick)
                    .min(MAX_IRPS_LATENCY_NS)
            } else {
                0
            };
            self.total_hdd_write_time_ns
                .fetch_add(latency_ns, Ordering::Relaxed);
            self.total_hdd_write_ops.fetch_add(1, Ordering::Relaxed);
            if latency_ns >= MIN_PHYSICAL_HDD_WRITE_NS {
                Self::update_ewma(&self.ewma_hdd_write_ns, latency_ns);
            }
        }
    }

    pub fn record_l2_hit(&self) {
        if !self.driver_telemetry_active.load(Ordering::Relaxed) {
            self.pending_fallback_l2_hits.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn set_l2_perf(&self, latency_us: f64, read_mbps: f64, lz4_ratio: f64) {
        if latency_us > 0.0 {
            let ns = (latency_us * 1000.0).round() as u64;
            self.l2_bench_lat_ns
                .store(ns.clamp(1_000, MAX_IRPS_LATENCY_NS), Ordering::Relaxed);
        }
        if read_mbps > 0.0 {
            let bps = (read_mbps * 1_048_576.0).round() as u64;
            self.l2_read_bw_bps
                .store(bps.clamp(1_000_000, 100_000_000_000), Ordering::Relaxed);
        }
        let ratio_pm = (lz4_ratio.clamp(0.25, 1.0) * 1000.0).round() as u64;
        self.l2_lz4_ratio_permille.store(ratio_pm, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub fn set_l2_read_latency_us(&self, latency_us: f64) {
        self.set_l2_perf(latency_us, 0.0, 1.0);
    }

    pub fn update_driver_telemetry(&self, tel: &SharedMemTelemetryTail) {
        self.driver_telemetry_active.store(true, Ordering::Relaxed);

        let d_l1_irps = Self::monotonic_delta(&self.last_tel_l1_irps, tel.l1_hit_irps);
        let d_l1_bytes = Self::monotonic_delta(&self.last_tel_l1_bytes, tel.l1_hit_bytes);
        let d_l1_ticks = Self::monotonic_delta(&self.last_tel_l1_ticks, tel.l1_hit_ticks);

        let d_l2_irps = Self::monotonic_delta(&self.last_tel_l2_irps, tel.l2_hit_irps);
        let d_l2_bytes = Self::monotonic_delta(&self.last_tel_l2_bytes, tel.l2_hit_bytes);
        let d_l2_ticks = Self::monotonic_delta(&self.last_tel_l2_ticks, tel.l2_hit_ticks);

        let d_miss_irps = Self::monotonic_delta(&self.last_tel_miss_irps, tel.miss_irps);
        let d_miss_bytes = Self::monotonic_delta(&self.last_tel_miss_bytes, tel.miss_bytes);
        let d_miss_ticks = Self::monotonic_delta(&self.last_tel_miss_ticks, tel.miss_ticks);

        let d_phys_irps = Self::monotonic_delta(&self.last_tel_phys_irps, tel.phys_miss_irps);
        let d_phys_bytes = Self::monotonic_delta(&self.last_tel_phys_bytes, tel.phys_miss_bytes);
        let d_phys_ticks = Self::monotonic_delta(&self.last_tel_phys_ticks, tel.phys_miss_ticks);

        let d_large_bytes =
            Self::monotonic_delta(&self.last_tel_large_bytes, tel.large_phys_miss_bytes);
        let d_large_ticks =
            Self::monotonic_delta(&self.last_tel_large_ticks, tel.large_phys_miss_ticks);

        if d_l1_irps == 0 && d_l2_irps == 0 && d_miss_irps == 0 && d_phys_irps == 0 {
            return;
        }

        let d_l1_ns = self.ticks_to_ns(d_l1_ticks);
        let d_l2_ns = self.ticks_to_ns(d_l2_ticks);
        let d_miss_ns = self.ticks_to_ns(d_miss_ticks);
        let d_phys_ns = self.ticks_to_ns(d_phys_ticks);
        let d_large_ns = self.ticks_to_ns(d_large_ticks);

        if d_l1_irps > 0 && d_l1_ns > 0 {
            Self::update_ewma(&self.ewma_cache_read_ns, d_l1_ns / d_l1_irps);
        }
        if d_l2_irps > 0 && d_l2_ns > 0 {
            Self::update_ewma(&self.ewma_l2_read_ns, d_l2_ns / d_l2_irps);
        }
        if d_phys_irps > 0 {
            self.total_hdd_read_ops
                .fetch_add(d_phys_irps, Ordering::Relaxed);
            self.total_hdd_read_time_ns
                .fetch_add(d_phys_ns, Ordering::Relaxed);
            self.update_hdd_model(d_phys_irps, d_phys_bytes, d_phys_ns, d_large_bytes, d_large_ns);
        }

        if d_l1_irps > 0 {
            self.win_l1_irps.fetch_add(d_l1_irps, Ordering::Relaxed);
            self.win_l1_bytes.fetch_add(d_l1_bytes, Ordering::Relaxed);
            self.win_l1_ns.fetch_add(d_l1_ns, Ordering::Relaxed);
        }
        if d_l2_irps > 0 {
            self.win_l2_irps.fetch_add(d_l2_irps, Ordering::Relaxed);
            self.win_l2_bytes.fetch_add(d_l2_bytes, Ordering::Relaxed);
            self.win_l2_ns.fetch_add(d_l2_ns, Ordering::Relaxed);
        }
        if d_miss_irps > 0 {
            self.win_miss_irps.fetch_add(d_miss_irps, Ordering::Relaxed);
            self.win_miss_bytes
                .fetch_add(d_miss_bytes, Ordering::Relaxed);
            self.win_miss_ns.fetch_add(d_miss_ns, Ordering::Relaxed);
        }
        self.maybe_decay_window();
    }

    fn avg_latency_us(total_ns: u64, count: u64) -> f64 {
        if count == 0 {
            return 0.0;
        }
        ((total_ns / count) / 1000) as f64
    }

    pub fn update_driver_counters(&self, cached_hits: u64, total_reads: u64, total_writes: u64) {
        self.driver_cache_hits
            .store(cached_hits, Ordering::Relaxed);
        self.driver_total_reads
            .store(total_reads, Ordering::Relaxed);
        self.driver_total_writes
            .store(total_writes, Ordering::Relaxed);

        let delta_hits = Self::monotonic_delta(&self.last_driver_hits, cached_hits);
        let delta_misses = Self::monotonic_delta(&self.last_driver_reads, total_reads);

        if self.driver_telemetry_active.load(Ordering::Relaxed) {
            return;
        }

        let avg_bytes = match self.ewma_miss_chunk_bytes.load(Ordering::Relaxed) {
            0 => DEFAULT_CHUNK_BYTES,
            v => v,
        };
        let mut changed = false;

        if delta_hits > 0 {
            let delta_l2 = self
                .pending_fallback_l2_hits
                .swap(0, Ordering::Relaxed)
                .min(delta_hits);
            let delta_l1 = delta_hits - delta_l2;
            if delta_l1 > 0 {
                self.win_l1_irps.fetch_add(delta_l1, Ordering::Relaxed);
                self.win_l1_bytes
                    .fetch_add(delta_l1.saturating_mul(avg_bytes), Ordering::Relaxed);
                changed = true;
            }
            if delta_l2 > 0 {
                self.win_l2_irps.fetch_add(delta_l2, Ordering::Relaxed);
                self.win_l2_bytes
                    .fetch_add(delta_l2.saturating_mul(avg_bytes), Ordering::Relaxed);
                changed = true;
            }
        }
        if delta_misses > 0 {
            let already = self
                .fallback_miss_irps_from_ring
                .swap(0, Ordering::Relaxed);
            let extra = delta_misses.saturating_sub(already);
            if extra > 0 {
                let extra_bytes = extra.saturating_mul(avg_bytes);
                self.win_miss_irps.fetch_add(extra, Ordering::Relaxed);
                self.win_miss_bytes.fetch_add(extra_bytes, Ordering::Relaxed);
                self.win_miss_unmeasured_irps
                    .fetch_add(extra, Ordering::Relaxed);
                self.win_miss_unmeasured_bytes
                    .fetch_add(extra_bytes, Ordering::Relaxed);
                changed = true;
            }
        }
        if changed {
            self.maybe_decay_window();
        }
    }

    /// Returns `(multiplier, effective_read_mbps, baseline_read_mbps)` comparing total
    /// theoretical transfer time without Nova Cache vs actual/modeled time with Nova Cache.
    pub fn compute_perf_metrics(&self) -> (f64, f64, f64) {
        let n1 = self.win_l1_irps.load(Ordering::Relaxed) as f64;
        let b1 = self.win_l1_bytes.load(Ordering::Relaxed) as f64;
        let t1 = self.win_l1_ns.load(Ordering::Relaxed) as f64;

        let n2 = self.win_l2_irps.load(Ordering::Relaxed) as f64;
        let b2 = self.win_l2_bytes.load(Ordering::Relaxed) as f64;
        let t2 = self.win_l2_ns.load(Ordering::Relaxed) as f64;

        let n_m = self.win_miss_irps.load(Ordering::Relaxed) as f64;
        let b_m = self.win_miss_bytes.load(Ordering::Relaxed) as f64;
        let t_m = self.win_miss_ns.load(Ordering::Relaxed) as f64;
        let n_m_unm = self.win_miss_unmeasured_irps.load(Ordering::Relaxed) as f64;
        let b_m_unm = self.win_miss_unmeasured_bytes.load(Ordering::Relaxed) as f64;

        let total_irps = n1 + n2 + n_m;
        let total_bytes = b1 + b2 + b_m;
        if total_irps < 10.0 || total_bytes <= 0.0 {
            return (1.0, 0.0, 0.0);
        }

        let hdd_bw = match self.ewma_hdd_bw_bps.load(Ordering::Relaxed) {
            0 => DEFAULT_HDD_BW_BPS as f64,
            v => v as f64,
        };
        let avg_bytes = total_bytes / total_irps;
        let hdd_overhead_ns = if self.has_hdd_overhead_sample.load(Ordering::Acquire) {
            self.ewma_hdd_overhead_ns.load(Ordering::Relaxed) as f64
        } else {
            let ewma_hdd = self.ewma_hdd_read_ns.load(Ordering::Relaxed);
            if ewma_hdd > 0 {
                (ewma_hdd as f64 - (avg_bytes / hdd_bw) * 1e9).max(0.0)
            } else {
                DEFAULT_HDD_OVERHEAD_NS as f64
            }
        };

        let modeled_hdd_overhead_ns = hdd_overhead_ns.min(MAX_MODELED_HDD_SEEK_NS);
        let hit_irps = n1 + n2;
        let hit_bytes = b1 + b2;
        let t_without_hits = if hit_irps > 0.0 {
            let avg_hit_bytes = hit_bytes / hit_irps;
            let seek_scale = (avg_hit_bytes / DEFAULT_CHUNK_BYTES as f64).clamp(0.0625, 1.0);
            hit_irps * (modeled_hdd_overhead_ns * seek_scale) + (hit_bytes / hdd_bw) * 1e9
        } else {
            0.0
        };
        let t_without_miss = if t_m > 0.0 {
            t_m + n_m_unm * modeled_hdd_overhead_ns + (b_m_unm / hdd_bw) * 1e9
        } else {
            n_m * modeled_hdd_overhead_ns + (b_m / hdd_bw) * 1e9
        };
        let t_without = t_without_hits + t_without_miss;

        let t_l1 = if n1 <= 0.0 {
            0.0
        } else if t1 > 0.0 {
            t1.max(n1 * 100.0 + (b1 / RAM_CEILING_BW_BPS) * 1e9)
        } else {
            n1 * FALLBACK_L1_OVERHEAD_NS + (b1 / FALLBACK_L1_BW_BPS) * 1e9
        };

        let t_l2 = if n2 <= 0.0 {
            0.0
        } else if t2 > 0.0 {
            t2.max(n2 * 100.0 + (b2 / RAM_CEILING_BW_BPS) * 1e9)
        } else {
            let l2_bw = match self.l2_read_bw_bps.load(Ordering::Relaxed) {
                0 => DEFAULT_L2_BW_BPS,
                v => v as f64,
            };
            let ewma_l2 = self.ewma_l2_read_ns.load(Ordering::Relaxed);
            let bench_l2 = self.l2_bench_lat_ns.load(Ordering::Relaxed);
            let l2_lat = if ewma_l2 > 0 {
                ewma_l2 as f64
            } else if bench_l2 > 0 {
                bench_l2 as f64
            } else {
                DEFAULT_L2_LAT_NS
            };
            let l2_overhead = (l2_lat - (DEFAULT_CHUNK_BYTES as f64 / l2_bw) * 1e9).max(0.0);
            let lz4_ratio =
                (self.l2_lz4_ratio_permille.load(Ordering::Relaxed) as f64 / 1000.0).clamp(0.25, 1.0);
            let decomp_ns = if lz4_ratio < 0.99 {
                (b2 / LZ4_DECOMP_BW_BPS) * 1e9
            } else {
                0.0
            };
            n2 * l2_overhead + ((b2 * lz4_ratio) / l2_bw) * 1e9 + decomp_ns
        };

        let t_with = t_l1 + t_l2 + t_without_miss;
        if t_with <= 0.0 || !t_without.is_finite() || !t_with.is_finite() {
            return (1.0, 0.0, 0.0);
        }

        let multiplier = (t_without / t_with).max(0.01);
        let total_mb = total_bytes / 1_048_576.0;
        let effective_mbps = total_mb / (t_with / 1e9);
        let baseline_mbps = total_mb / (t_without / 1e9);
        (multiplier, effective_mbps, baseline_mbps)
    }

    pub fn get_perf_multiplier(&self) -> f64 {
        self.compute_perf_metrics().0
    }

    pub fn get_snapshot(&self) -> PerfSnapshot {
        let ewma_r = self.ewma_hdd_read_ns.load(Ordering::Relaxed);
        let ewma_w = self.ewma_hdd_write_ns.load(Ordering::Relaxed);
        let ewma_c = self.ewma_cache_read_ns.load(Ordering::Relaxed);
        let (perf_multiplier, effective_read_mbps, baseline_read_mbps) =
            self.compute_perf_metrics();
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
                ((ewma_c + 500) / 1000).max(1) as f64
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
            perf_multiplier,
            effective_read_mbps,
            baseline_read_mbps,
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
    pub effective_read_mbps: f64,
    pub baseline_read_mbps: f64,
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
    use nova_cache_driver_comm::shared_mem::{
        NOVACACHE_TELEMETRY_MAGIC, NOVACACHE_TELEMETRY_VERSION,
    };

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

        assert!((4.5..=6.0).contains(&l2_mult), "got {}", l2_mult);
        assert!(l2_mult < l1_mult);
    }

    #[test]
    fn test_window_decay_handles_large_burst() {
        let tracker = PerformanceTracker::new();
        tracker.update_driver_counters(100_000, 10_000, 0);
        let h = tracker.win_l1_irps.load(Ordering::Relaxed);
        let m = tracker.win_miss_irps.load(Ordering::Relaxed);
        assert!(h + m < WINDOW_MAX_IRPS);
        let ratio = h as f64 / m as f64;
        assert!((9.5..=10.5).contains(&ratio));
    }

    #[test]
    fn test_decay_hdd_latency_ewma_pulls_stale_spike_toward_baseline() {
        let tracker = PerformanceTracker::new();
        tracker.set_perf_counter_freq(1_000_000);
        tracker.record_hdd_read(100, 25_100); // 25 ms spike
        assert_eq!(tracker.get_snapshot().hdd_read_latency_us, 25_000.0);
        tracker.decay_hdd_latency_ewma();
        assert_eq!(tracker.get_snapshot().hdd_read_latency_us, 25_000.0);
        for _ in 0..16 {
            tracker.decay_hdd_latency_ewma();
        }
        let decayed = tracker.get_snapshot().hdd_read_latency_us;
        assert!(decayed < 5_000.0 && decayed >= 1_500.0, "got {} us", decayed);
    }

    #[test]
    fn test_pure_l1_hits_exceed_100x_no_cap() {
        let tracker = PerformanceTracker::new();
        tracker.set_perf_counter_freq(1_000_000); // 1 tick = 1 us
        let tel = SharedMemTelemetryTail {
            magic: NOVACACHE_TELEMETRY_MAGIC,
            version: NOVACACHE_TELEMETRY_VERSION,
            l1_hit_irps: 1_000,
            l1_hit_bytes: 1_000 * 65_536,
            l1_hit_ticks: 1_000 * 2, // 2 us each
            l2_hit_irps: 0,
            l2_hit_bytes: 0,
            l2_hit_ticks: 0,
            miss_irps: 0,
            miss_bytes: 0,
            miss_ticks: 0,
            phys_miss_irps: 0,
            phys_miss_bytes: 0,
            phys_miss_ticks: 0,
            large_phys_miss_bytes: 0,
            large_phys_miss_ticks: 0,
            external_disk_io_seq: 0,
            last_external_io_tick: 0,
            ..Default::default()
        };
        tracker.update_driver_telemetry(&tel);
        let (mult, eff_mbps, base_mbps) = tracker.compute_perf_metrics();
        // Default HDD: 1.5ms overhead + 64KB/150MB/s (~437us) = ~1937us per 64KB
        // L1: max(2us, 0.1us + 0.8us) = 2us -> ~968x (definitely > 100x)
        assert!(mult > 500.0, "expected uncapped > 500x, got {}", mult);
        assert!(eff_mbps > 0.0 && base_mbps > 0.0);
        assert!(((eff_mbps / base_mbps) - mult).abs() < 0.01);
        assert_eq!(tracker.get_snapshot().l1_read_latency_us, 2.0);
    }

    #[test]
    fn test_mixed_l1_l2_miss_obeys_amdahl_and_speed_ratio() {
        let tracker = PerformanceTracker::new();
        tracker.set_perf_counter_freq(1_000_000);
        let tel = SharedMemTelemetryTail {
            magic: NOVACACHE_TELEMETRY_MAGIC,
            version: NOVACACHE_TELEMETRY_VERSION,
            l1_hit_irps: 800,
            l1_hit_bytes: 800 * 65_536,
            l1_hit_ticks: 800 * 3, // 3 us
            l2_hit_irps: 100,
            l2_hit_bytes: 100 * 65_536,
            l2_hit_ticks: 100 * 300, // 300 us
            miss_irps: 100,
            miss_bytes: 100 * 65_536,
            miss_ticks: 100 * 5_000, // 5 ms
            phys_miss_irps: 100,
            phys_miss_bytes: 100 * 65_536,
            phys_miss_ticks: 100 * 5_000,
            large_phys_miss_bytes: 0,
            large_phys_miss_ticks: 0,
            external_disk_io_seq: 0,
            last_external_io_tick: 0,
            ..Default::default()
        };
        tracker.update_driver_telemetry(&tel);
        let (mult, eff_mbps, base_mbps) = tracker.compute_perf_metrics();
        // Amdahl ceiling with 10% misses is ~10x; actual ~9.4x
        assert!(mult > 7.0 && mult < 10.0, "got {}", mult);
        assert!(((eff_mbps / base_mbps) - mult).abs() < 0.001);
    }

    #[test]
    fn test_slow_usb_l2_seq_below_1x_random_above_1x() {
        // Large sequential reads from slow 30 MB/s USB L2 vs 150 MB/s HDD -> < 1.0x
        let seq = PerformanceTracker::new();
        seq.set_perf_counter_freq(1_000_000);
        seq.set_l2_perf(1_500.0, 30.0, 1.0);
        let tel_seq = SharedMemTelemetryTail {
            magic: NOVACACHE_TELEMETRY_MAGIC,
            version: NOVACACHE_TELEMETRY_VERSION,
            l2_hit_irps: 50,
            l2_hit_bytes: 50 * 1_048_576,
            l2_hit_ticks: 50 * 35_000, // 35 ms per MB (~30 MB/s)
            phys_miss_irps: 10,
            phys_miss_bytes: 10 * 1_048_576,
            phys_miss_ticks: 10 * 7_000, // 7 ms per MB (~150 MB/s)
            large_phys_miss_bytes: 10 * 1_048_576,
            large_phys_miss_ticks: 10 * 7_000,
            miss_irps: 10,
            miss_bytes: 10 * 1_048_576,
            miss_ticks: 10 * 7_000,
            ..Default::default()
        };
        seq.update_driver_telemetry(&tel_seq);
        assert!(
            seq.get_perf_multiplier() < 0.5,
            "slow USB seq should be < 1.0x, got {}",
            seq.get_perf_multiplier()
        );

        // Small random 64KB reads from 30 MB/s USB L2 (2.5ms) vs HDD seek (8ms) -> > 1.0x
        let rnd = PerformanceTracker::new();
        rnd.set_perf_counter_freq(1_000_000);
        let tel_rnd = SharedMemTelemetryTail {
            magic: NOVACACHE_TELEMETRY_MAGIC,
            version: NOVACACHE_TELEMETRY_VERSION,
            l2_hit_irps: 50,
            l2_hit_bytes: 50 * 65_536,
            l2_hit_ticks: 50 * 2_500,
            phys_miss_irps: 50,
            phys_miss_bytes: 50 * 65_536,
            phys_miss_ticks: 50 * 8_000,
            miss_irps: 50,
            miss_bytes: 50 * 65_536,
            miss_ticks: 50 * 8_000,
            ..Default::default()
        };
        rnd.update_driver_telemetry(&tel_rnd);
        assert!(
            rnd.get_perf_multiplier() > 1.5,
            "USB random read vs HDD seek should be > 1.5x, got {}",
            rnd.get_perf_multiplier()
        );
    }

    #[test]
    fn test_large_page_cache_miss_filtered_from_hdd_model() {
        let tracker = PerformanceTracker::new();
        tracker.set_perf_counter_freq(1_000_000);
        tracker.record_hdd_read_irp(65_536, 100, 4_100); // 4 ms physical read
        // 1 MB in 200 us = 5.2 GB/s -> OS RAM page cache, must be ignored
        tracker.record_hdd_read_irp(1_048_576, 100, 300);
        assert_eq!(tracker.get_snapshot().hdd_read_latency_us, 4_000.0);
        assert_eq!(tracker.ewma_hdd_bw_bps.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_monotonic_telemetry_delta_never_double_counts() {
        let tracker = PerformanceTracker::new();
        tracker.set_perf_counter_freq(1_000_000);
        let tel = SharedMemTelemetryTail {
            magic: NOVACACHE_TELEMETRY_MAGIC,
            version: NOVACACHE_TELEMETRY_VERSION,
            l1_hit_irps: 100,
            l1_hit_bytes: 100 * 65_536,
            l1_hit_ticks: 200,
            ..Default::default()
        };
        tracker.update_driver_telemetry(&tel);
        tracker.update_driver_telemetry(&tel); // identical poll
        assert_eq!(tracker.win_l1_irps.load(Ordering::Relaxed), 100);
        assert_eq!(tracker.win_l1_bytes.load(Ordering::Relaxed), 100 * 65_536);

        // Stale lower snapshot must not wrap or decrease
        let stale = SharedMemTelemetryTail {
            magic: NOVACACHE_TELEMETRY_MAGIC,
            version: NOVACACHE_TELEMETRY_VERSION,
            l1_hit_irps: 50,
            l1_hit_bytes: 50 * 65_536,
            l1_hit_ticks: 100,
            ..Default::default()
        };
        tracker.update_driver_telemetry(&stale);
        assert_eq!(tracker.win_l1_irps.load(Ordering::Relaxed), 100);
    }

    #[test]
    fn test_coalesced_miss_irp_prevents_inflation() {
        let tracker = PerformanceTracker::new();
        tracker.set_perf_counter_freq(1_000_000);
        // 16 chunks read in a single 1 MB IRP taking 8 ms -> 131 MB/s
        tracker.record_hdd_read_irp(16 * 65_536, 100, 8_100);
        let bw = tracker.ewma_hdd_bw_bps.load(Ordering::Relaxed);
        assert!((120_000_000..=140_000_000).contains(&bw), "got {} B/s", bw);
        assert_eq!(tracker.win_miss_irps.load(Ordering::Relaxed), 1);
        assert_eq!(tracker.win_miss_bytes.load(Ordering::Relaxed), 16 * 65_536);
    }

    #[test]
    fn test_decay_does_not_inflate_fast_sequential_hdd_latency() {
        let tracker = PerformanceTracker::new();
        tracker.set_perf_counter_freq(1_000_000);
        tracker.record_hdd_read_irp(65_536, 100, 600); // 500 us
        tracker.decay_hdd_latency_ewma();
        for _ in 0..16 {
            tracker.decay_hdd_latency_ewma();
        }
        assert_eq!(tracker.get_snapshot().hdd_read_latency_us, 500.0);
    }

    #[test]
    fn test_subblock_hits_do_not_multiply_hdd_seek_overhead() {
        let sub = PerformanceTracker::new();
        sub.set_perf_counter_freq(1_000_000);
        let tel_sub = SharedMemTelemetryTail {
            magic: NOVACACHE_TELEMETRY_MAGIC,
            version: NOVACACHE_TELEMETRY_VERSION,
            l1_hit_irps: 1_000,
            l1_hit_bytes: 1_000 * 4_096, // 4 KB sub-block hits (1/16 of 64 KB)
            l1_hit_ticks: 1_000 * 2,
            phys_miss_irps: 10,
            phys_miss_bytes: 10 * 65_536,
            phys_miss_ticks: 10 * 10_000, // 10 ms
            miss_irps: 10,
            miss_bytes: 10 * 65_536,
            miss_ticks: 10 * 10_000,
            ..Default::default()
        };
        sub.update_driver_telemetry(&tel_sub);

        let full = PerformanceTracker::new();
        full.set_perf_counter_freq(1_000_000);
        let tel_full = SharedMemTelemetryTail {
            magic: NOVACACHE_TELEMETRY_MAGIC,
            version: NOVACACHE_TELEMETRY_VERSION,
            l1_hit_irps: 1_000,
            l1_hit_bytes: 1_000 * 65_536,
            l1_hit_ticks: 1_000 * 2,
            phys_miss_irps: 10,
            phys_miss_bytes: 10 * 65_536,
            phys_miss_ticks: 10 * 10_000,
            miss_irps: 10,
            miss_bytes: 10 * 65_536,
            miss_ticks: 10 * 10_000,
            ..Default::default()
        };
        full.update_driver_telemetry(&tel_full);

        assert!(
            sub.get_perf_multiplier() < full.get_perf_multiplier() * 0.25,
            "4KB subblock hits should scale seek overhead down: sub={} full={}",
            sub.get_perf_multiplier(),
            full.get_perf_multiplier()
        );
    }

    #[test]
    fn test_queued_hdd_spike_capped_in_speed_boost_model() {
        let tracker = PerformanceTracker::new();
        tracker.set_perf_counter_freq(1_000_000);
        let tel = SharedMemTelemetryTail {
            magic: NOVACACHE_TELEMETRY_MAGIC,
            version: NOVACACHE_TELEMETRY_VERSION,
            l1_hit_irps: 1_000,
            l1_hit_bytes: 1_000 * 65_536,
            l1_hit_ticks: 1_000 * 2,
            phys_miss_irps: 50,
            phys_miss_bytes: 50 * 65_536,
            phys_miss_ticks: 50 * 60_000, // 60 ms queued HDD spike
            ..Default::default()
        };
        tracker.update_driver_telemetry(&tel);
        let (mult, _, base_mbps) = tracker.compute_perf_metrics();
        // Raw observed latency stays accurate (~60 ms)
        assert!(tracker.get_snapshot().hdd_read_latency_us >= 55_000.0);
        // Modeled baseline uses <= 12 ms seek cap (~5 MB/s for 64KB chunks, not ~1 MB/s)
        assert!(base_mbps > 4.0, "expected capped baseline > 4 MB/s, got {}", base_mbps);
        assert!(mult > 100.0);
    }
}
