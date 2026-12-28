use crate::l2_placement::{
    compute_placement_plan, BackendMetrics, PlacementClass, PlacementPlan,
    DEFAULT_REFERENCE_CHUNKS,
};
use crate::ssd_tier::SsdTier;
use anyhow::{anyhow, Result};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;
use tracing::{info, warn};

pub const MAX_L2_BACKENDS: usize = 8;

#[derive(Debug, Clone)]
pub struct L2Slot {
    pub backend: u32,
    pub slot: u32,
    /// `0` = raw uncompressed 64 KB slot; `1..=49152` = LZ4 compressed byte length at slot start.
    pub comp_len: u16,
    /// `0` = full `block_size`; `1..=65536` = exact valid byte length for aligned sub-block files/EOF tails.
    pub valid_len: u32,
}

impl L2Slot {
    #[inline]
    pub fn raw(backend: u32, slot: u32) -> Self {
        Self {
            backend,
            slot,
            comp_len: 0,
            valid_len: 0,
        }
    }

    #[inline]
    pub fn effective_len(&self, block_size: usize) -> usize {
        if self.valid_len == 0 {
            block_size
        } else {
            (self.valid_len as usize).min(block_size)
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct DeviceBench {
    pub seq_read_mbps: f64,
    pub seq_write_mbps: f64,
    pub rand_read_latency_us: f64,
}

impl Default for DeviceBench {
    fn default() -> Self {
        Self {
            seq_read_mbps: 100.0,
            seq_write_mbps: 60.0,
            rand_read_latency_us: 250.0,
        }
    }
}

pub struct L2Backend {
    pub id: u8,
    pub uuid: u64,
    pub path: PathBuf,
    pub size_bytes: u64,
    pub tier: SsdTier,
    pub seq_read_mbps: f64,
    pub seq_write_mbps: f64,
    pub rand_read_latency_us: f64,
    live_read_latency_us: AtomicU64,
    removable: AtomicBool,
    draining: AtomicBool,
}

impl L2Backend {
    #[inline]
    pub fn live_latency_us(&self) -> f64 {
        self.live_read_latency_us.load(Ordering::Relaxed) as f64
    }

    #[inline]
    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::Acquire)
    }

    pub fn set_draining(&self, draining: bool) {
        self.draining.store(draining, Ordering::Release);
    }

    fn record_read_latency(&self, elapsed_us: u64) {
        let sample = elapsed_us.clamp(1, 50_000);
        let prev = self.live_read_latency_us.load(Ordering::Relaxed);
        let next = if prev == 0 {
            sample
        } else {
            ((prev as u128 * 15 + sample as u128) / 16) as u64
        };
        self.live_read_latency_us.store(next, Ordering::Relaxed);
    }

    fn metrics(&self) -> BackendMetrics {
        BackendMetrics {
            backend_id: self.id,
            seq_read_mbps: self.seq_read_mbps,
            seq_write_mbps: self.seq_write_mbps,
            rand_read_latency_us: self.rand_read_latency_us,
            live_read_latency_us: self.live_latency_us(),
            free_slots: self.tier.free_slots(),
            total_slots: self.tier.total_slots(),
            online: self.tier.is_healthy(),
            draining: self.is_draining(),
            removable: self.removable.load(Ordering::Relaxed),
        }
    }
}

pub struct L2Pool {
    backends: [Option<L2Backend>; MAX_L2_BACKENDS],
    plan: PlacementPlan,
    block_size: usize,
    hot_demote_strikes: [u8; MAX_L2_BACKENDS],
}

/// Measure real unbuffered device profile: 2 MB sequential write/read throughput
/// plus median latency of 16 pseudo-random 64 KB reads.
pub fn measure_device_profile(dir: &Path) -> DeviceBench {
    const TEST_SIZE: usize = 2 * 1024 * 1024;
    const RAND_BLOCK: usize = 64 * 1024;
    const RAND_SAMPLES: usize = 16;
    let test_path = dir.join(".nova_speed_test.bin");

    #[cfg(windows)]
    {
        use std::alloc::{alloc_zeroed, dealloc, Layout};
        use std::io::{Read, Seek, SeekFrom, Write};
        use std::os::windows::fs::OpenOptionsExt;

        const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
        const FILE_FLAG_WRITE_THROUGH: u32 = 0x8000_0000;

        let layout = match Layout::from_size_align(TEST_SIZE, 4096) {
            Ok(l) => l,
            Err(_) => return DeviceBench::default(),
        };
        let ptr = unsafe { alloc_zeroed(layout) };
        if ptr.is_null() {
            return DeviceBench::default();
        }
        let buf = unsafe { std::slice::from_raw_parts_mut(ptr, TEST_SIZE) };
        for (i, b) in buf.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }

        let mut seq_write_mbps = 0.0;
        let write_ok = match std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .custom_flags(FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH)
            .open(&test_path)
        {
            Ok(mut f) => {
                let start = Instant::now();
                let res = f.write_all(buf);
                let elapsed = start.elapsed();
                if res.is_ok() && !elapsed.is_zero() {
                    seq_write_mbps = (TEST_SIZE as f64 / 1_048_576.0) / elapsed.as_secs_f64();
                    true
                } else {
                    false
                }
            }
            Err(_) => false,
        };

        let mut seq_read_mbps = 0.0;
        let mut rand_read_latency_us = 0.0;

        if write_ok {
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_NO_BUFFERING)
                .open(&test_path)
            {
                let start = Instant::now();
                let read_res = f.read_exact(buf);
                let elapsed = start.elapsed();
                if read_res.is_ok() && !elapsed.is_zero() {
                    seq_read_mbps = (TEST_SIZE as f64 / 1_048_576.0) / elapsed.as_secs_f64();
                }

                // 16 scattered 64 KB random reads (median latency avoids first-read wakeup spike)
                let num_blocks = (TEST_SIZE / RAND_BLOCK) as u64;
                let mut lats = Vec::with_capacity(RAND_SAMPLES);
                let rand_buf = &mut buf[..RAND_BLOCK];
                let mut rng: u64 = 0x9E37_79B9_7F4A_7C15;
                for _ in 0..RAND_SAMPLES {
                    rng ^= rng >> 12;
                    rng ^= rng << 25;
                    rng ^= rng >> 27;
                    let idx = rng.wrapping_mul(0x2545_F491_4F6C_DD1D) % num_blocks;
                    let off = idx * RAND_BLOCK as u64;
                    if f.seek(SeekFrom::Start(off)).is_ok() {
                        let t0 = Instant::now();
                        if f.read_exact(rand_buf).is_ok() {
                            lats.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
                        }
                    }
                }
                if !lats.is_empty() {
                    lats.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                    rand_read_latency_us = lats[lats.len() / 2];
                }
            }
        }

        unsafe { dealloc(ptr, layout) };
        let _ = std::fs::remove_file(&test_path);
        if seq_read_mbps > 0.0 {
            return DeviceBench {
                seq_read_mbps,
                seq_write_mbps: if seq_write_mbps > 0.0 {
                    seq_write_mbps
                } else {
                    seq_read_mbps * 0.6
                },
                rand_read_latency_us: if rand_read_latency_us > 0.0 {
                    rand_read_latency_us
                } else {
                    250.0
                },
            };
        }
    }

    // Fallback benchmark for non-Windows or filesystems rejecting NO_BUFFERING
    let data: Vec<u8> = (0..1024 * 1024).map(|i| (i % 256) as u8).collect();
    let w_start = Instant::now();
    if std::fs::write(&test_path, &data).is_err() {
        return DeviceBench::default();
    }
    let w_elapsed = w_start.elapsed();
    let r_start = Instant::now();
    let result = std::fs::read(&test_path);
    let r_elapsed = r_start.elapsed();
    let _ = std::fs::remove_file(&test_path);

    let seq_read_mbps = match result {
        Ok(_) if !r_elapsed.is_zero() => 1.0 / r_elapsed.as_secs_f64(),
        _ => 100.0,
    };
    let seq_write_mbps = if !w_elapsed.is_zero() {
        1.0 / w_elapsed.as_secs_f64()
    } else {
        60.0
    };
    DeviceBench {
        seq_read_mbps,
        seq_write_mbps,
        rand_read_latency_us: 250.0,
    }
}

pub fn generate_backend_uuid() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x1234_5678_9ABC_DEF0);
    let mut x = nanos ^ ((std::process::id() as u64) << 32);
    x ^= x >> 30;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    // Keep bit 63 clear so UUIDs always serialize cleanly as signed TOML integers.
    x &= 0x7FFF_FFFF_FFFF_FFFF;
    if x == 0 {
        1
    } else {
        x
    }
}

impl L2Pool {
    pub fn empty_with_block_size(block_size: usize) -> Self {
        Self {
            backends: std::array::from_fn(|_| None),
            plan: PlacementPlan::default(),
            block_size,
            hot_demote_strikes: [0; MAX_L2_BACKENDS],
        }
    }

    pub fn new_from_specs_with_bench(
        specs: &[(u8, u64, PathBuf, u64, Option<DeviceBench>)],
        block_size: usize,
    ) -> Result<Self> {
        let mut pool = Self::empty_with_block_size(block_size);
        for &(id, uuid, ref path, size_bytes, bench) in specs {
            if let Err(e) = pool.add_backend(id, uuid, path.clone(), size_bytes, bench) {
                warn!("Failed to initialize L2 backend {} ({}): {:?}", id, path.display(), e);
            }
        }
        if pool.backend_count() == 0 {
            return Err(anyhow!("No valid L2 backends could be created"));
        }
        Ok(pool)
    }

    pub fn new(paths: &[PathBuf], size_per_backend: u64, block_size: usize) -> Result<Self> {
        let mut specs = Vec::new();
        for (idx, path) in paths.iter().take(MAX_L2_BACKENDS).enumerate() {
            specs.push((idx as u8, generate_backend_uuid(), path.clone(), size_per_backend, None));
        }
        Self::new_from_specs_with_bench(&specs, block_size)
    }

    pub fn block_size(&self) -> usize {
        self.block_size
    }

    pub fn next_free_backend_id(&self) -> Option<u8> {
        self.backends
            .iter()
            .position(|slot| slot.is_none())
            .map(|i| i as u8)
    }

    /// Hot-add or replace a backend at `id` (`0..7`), benchmark if `bench_override` is None,
    /// and immediately recompute the makespan-optimal placement plan.
    pub fn add_backend(
        &mut self,
        id: u8,
        uuid: u64,
        path: PathBuf,
        size_bytes: u64,
        bench_override: Option<DeviceBench>,
    ) -> Result<DeviceBench> {
        let idx = id as usize;
        if idx >= MAX_L2_BACKENDS {
            return Err(anyhow!("Backend ID {} exceeds MAX_L2_BACKENDS ({})", id, MAX_L2_BACKENDS));
        }
        if size_bytes < self.block_size as u64 {
            return Err(anyhow!("Backend size {} bytes is smaller than block_size {}", size_bytes, self.block_size));
        }
        let dir = path.parent().unwrap_or(Path::new("."));
        if !dir.exists() {
            return Err(anyhow!("L2 backend directory {} does not exist", dir.display()));
        }

        let bench = bench_override.unwrap_or_else(|| measure_device_profile(dir));
        let tier = SsdTier::new(&path, size_bytes, self.block_size)?;
        info!(
            "L2 backend {} initialized at {}: {} slots, seq_r={:.1} MB/s, seq_w={:.1} MB/s, rand_lat={:.0} us",
            id,
            path.display(),
            tier.total_slots(),
            bench.seq_read_mbps,
            bench.seq_write_mbps,
            bench.rand_read_latency_us
        );

        self.backends[idx] = Some(L2Backend {
            id,
            uuid: if uuid == 0 { generate_backend_uuid() } else { uuid },
            path,
            size_bytes,
            tier,
            seq_read_mbps: bench.seq_read_mbps,
            seq_write_mbps: bench.seq_write_mbps,
            rand_read_latency_us: bench.rand_read_latency_us,
            live_read_latency_us: AtomicU64::new(0),
            removable: AtomicBool::new(false),
            draining: AtomicBool::new(false),
        });
        self.recompute_plan();
        Ok(bench)
    }

    /// Remove and close only backend `id`, leaving all other L2 backends untouched.
    pub fn remove_backend(&mut self, id: u8) -> Option<PathBuf> {
        let idx = id as usize;
        if idx >= MAX_L2_BACKENDS {
            return None;
        }
        let removed = self.backends[idx].take().map(|b| b.path);
        if removed.is_some() {
            self.recompute_plan();
        }
        removed
    }

    pub fn mark_backend_draining(&self, id: u8, draining: bool) {
        if let Some(Some(b)) = self.backends.get(id as usize) {
            b.set_draining(draining);
        }
    }

    pub fn mark_backend_unhealthy(&self, id: u8) {
        if let Some(Some(b)) = self.backends.get(id as usize) {
            b.tier.mark_unhealthy();
        }
    }

    pub fn is_backend_healthy(&self, id: u8) -> bool {
        self.backends
            .get(id as usize)
            .and_then(|o| o.as_ref())
            .map(|b| b.tier.is_healthy() && !b.is_draining())
            .unwrap_or(false)
    }

    pub fn recompute_plan(&mut self) {
        let metrics = self.backend_metrics();
        self.plan = compute_placement_plan(&metrics, DEFAULT_REFERENCE_CHUNKS);
    }

    pub fn backend_live_latency_us(&self, id: u8) -> f64 {
        self.backends
            .get(id as usize)
            .and_then(|o| o.as_ref())
            .map(|b| b.live_latency_us())
            .unwrap_or(0.0)
    }

    /// Decay live read latencies 25% closer to each backend's baseline benchmark so
    /// temporary SSD GC spikes automatically recover once the drive stabilizes.
    pub fn decay_live_latencies(&self) {
        for b in self.backends.iter().flatten() {
            let live = b.live_read_latency_us.load(Ordering::Relaxed);
            if live == 0 {
                continue;
            }
            let base = b.rand_read_latency_us.max(10.0).round() as u64;
            let next = (live.saturating_mul(3).saturating_add(base)) / 4;
            b.live_read_latency_us.store(next, Ordering::Relaxed);
        }
    }

    pub fn set_backend_removable(&mut self, id: u8, removable: bool) {
        if let Some(Some(b)) = self.backends.get(id as usize) {
            b.removable.store(removable, Ordering::Relaxed);
            self.recompute_plan();
        }
    }

    /// Decay live latencies and recompute the placement plan.
    /// Requires 3 consecutive bad ticks before demoting a fixed `HotStripe` SSD to `ColdOverflow`.
    /// Returns `true` if any backend changed tier role or shifted stripe share by >= 20%
    /// with a >= 5% estimated makespan change.
    pub fn refresh_placement_plan(&mut self) -> bool {
        use crate::l2_placement::BackendTierRole;
        self.decay_live_latencies();
        let prev_plan = self.plan.clone();
        let prev: Vec<(u8, BackendTierRole, f64)> = prev_plan
            .weights
            .iter()
            .map(|w| (w.backend_id, w.role, w.share_pct))
            .collect();
        let metrics = self.backend_metrics();
        let candidate_plan = compute_placement_plan(&metrics, DEFAULT_REFERENCE_CHUNKS);

        let mut suppress_demotion = false;
        for w in &candidate_plan.weights {
            let idx = w.backend_id as usize;
            if idx >= MAX_L2_BACKENDS {
                continue;
            }
            let old_role = prev
                .iter()
                .find(|&&(id, _, _)| id == w.backend_id)
                .map(|&(_, r, _)| r);
            let m_opt = metrics.iter().find(|m| m.backend_id == w.backend_id);
            let is_fixed_online = m_opt
                .map(|m| m.online && !m.draining && !m.removable)
                .unwrap_or(false);
            if old_role == Some(BackendTierRole::HotStripe)
                && w.role == BackendTierRole::ColdOverflow
                && is_fixed_online
            {
                self.hot_demote_strikes[idx] = self.hot_demote_strikes[idx].saturating_add(1);
                if self.hot_demote_strikes[idx] < 3 {
                    suppress_demotion = true;
                }
            } else if w.role == BackendTierRole::HotStripe
                || !m_opt.map(|m| m.online && !m.draining).unwrap_or(false)
            {
                self.hot_demote_strikes[idx] = 0;
            }
        }

        if suppress_demotion {
            return false;
        }

        let len_changed = prev.len() != candidate_plan.weights.len();
        let mut role_changed = false;
        let mut large_share_shift = false;
        for w in &candidate_plan.weights {
            match prev.iter().find(|&&(id, _, _)| id == w.backend_id) {
                Some(&(_, old_role, old_share)) => {
                    if old_role != w.role {
                        role_changed = true;
                    } else if (old_share - w.share_pct).abs() >= 20.0 {
                        large_share_shift = true;
                    }
                }
                None => role_changed = true,
            }
        }
        let makespan_changed = prev_plan.estimated_makespan_us <= 0.0
            || ((candidate_plan.estimated_makespan_us - prev_plan.estimated_makespan_us).abs()
                / prev_plan.estimated_makespan_us)
                >= 0.05;

        if len_changed || role_changed || (large_share_shift && makespan_changed) {
            self.plan = candidate_plan;
            true
        } else {
            self.plan = prev_plan;
            false
        }
    }

    pub fn placement_plan(&self) -> &PlacementPlan {
        &self.plan
    }

    pub fn backend_metrics(&self) -> Vec<BackendMetrics> {
        self.backends
            .iter()
            .filter_map(|o| o.as_ref())
            .map(|b| b.metrics())
            .collect()
    }

    pub fn online_backend_ids(&self) -> Vec<u8> {
        self.backends
            .iter()
            .filter_map(|o| o.as_ref())
            .filter(|b| b.tier.is_healthy() && !b.is_draining())
            .map(|b| b.id)
            .collect()
    }

    pub fn registered_backend_ids(&self) -> Vec<u8> {
        self.backends
            .iter()
            .filter_map(|o| o.as_ref())
            .map(|b| b.id)
            .collect()
    }

    pub fn backend_path(&self, id: u8) -> Option<PathBuf> {
        self.backends
            .get(id as usize)
            .and_then(|o| o.as_ref())
            .map(|b| b.path.clone())
    }

    pub fn backend_uuid(&self, id: u8) -> Option<u64> {
        self.backends
            .get(id as usize)
            .and_then(|o| o.as_ref())
            .map(|b| b.uuid)
    }

    pub fn backend_slot_counts(&self, id: u8) -> Option<(usize, usize)> {
        self.backends
            .get(id as usize)
            .and_then(|o| o.as_ref())
            .map(|b| (b.tier.free_slots(), b.tier.total_slots()))
    }

    pub fn backend_bench(&self, id: u8) -> Option<DeviceBench> {
        self.backends
            .get(id as usize)
            .and_then(|o| o.as_ref())
            .map(|b| DeviceBench {
                seq_read_mbps: b.seq_read_mbps,
                seq_write_mbps: b.seq_write_mbps,
                rand_read_latency_us: b.rand_read_latency_us,
            })
    }

    /// Allocate a slot specifically on backend `id`.
    pub fn allocate_on(&self, backend_id: u8) -> Option<L2Slot> {
        let b = self.backends.get(backend_id as usize)?.as_ref()?;
        if b.is_draining() || !b.tier.is_healthy() {
            return None;
        }
        let slot = b.tier.allocate()?;
        Some(L2Slot {
            backend: backend_id as u32,
            slot: slot as u32,
            comp_len: 0,
            valid_len: 0,
        })
    }

    pub fn allocate_placed(
        &self,
        file_object: u64,
        chunk_idx: u64,
        class: PlacementClass,
    ) -> Option<L2Slot> {
        let mut excluded = 0u8;
        loop {
            let chosen = self.plan.choose_target_backend(file_object, chunk_idx, class, |bid| {
                if (excluded & (1u8 << bid)) != 0 {
                    return false;
                }
                self.backends
                    .get(bid as usize)
                    .and_then(|o| o.as_ref())
                    .map(|b| b.tier.is_healthy() && !b.is_draining() && b.tier.free_slots() > 0)
                    .unwrap_or(false)
            })?;
            if let Some(slot) = self.allocate_on(chosen) {
                return Some(slot);
            }
            excluded |= 1u8 << chosen;
        }
    }

    /// Allocate strictly from backends listed in `allowed_ids` (used to guarantee
    /// dirty write-back blocks never land on or spill onto removable USB drives).
    pub fn allocate_from_allowed(&self, allowed_ids: &[u8]) -> Option<L2Slot> {
        if allowed_ids.is_empty() {
            return None;
        }
        for &bid in &self.plan.hot_order {
            if allowed_ids.contains(&bid) {
                if let Some(s) = self.allocate_on(bid) {
                    return Some(s);
                }
            }
        }
        for &bid in &self.plan.overflow_order {
            if allowed_ids.contains(&bid) {
                if let Some(s) = self.allocate_on(bid) {
                    return Some(s);
                }
            }
        }
        for b in self.backends.iter().flatten() {
            if allowed_ids.contains(&b.id) && !b.is_draining() && b.tier.is_healthy() {
                if let Some(slot) = b.tier.allocate() {
                    return Some(L2Slot {
                        backend: b.id as u32,
                        slot: slot as u32,
                        comp_len: 0,
                        valid_len: 0,
                    });
                }
            }
        }
        None
    }

    /// Legacy allocation: picks fastest online backend with free space.
    pub fn allocate(&self) -> Option<L2Slot> {
        for &bid in &self.plan.hot_order {
            if let Some(s) = self.allocate_on(bid) {
                return Some(s);
            }
        }
        for &bid in &self.plan.overflow_order {
            if let Some(s) = self.allocate_on(bid) {
                return Some(s);
            }
        }
        for b in self.backends.iter().flatten() {
            if !b.is_draining() && b.tier.is_healthy() {
                if let Some(slot) = b.tier.allocate() {
                    return Some(L2Slot {
                        backend: b.id as u32,
                        slot: slot as u32,
                        comp_len: 0,
                        valid_len: 0,
                    });
                }
            }
        }
        None
    }

    pub fn read(&self, slot: &L2Slot, dst: &mut [u8]) -> Result<(), String> {
        let backend = self
            .backends
            .get(slot.backend as usize)
            .and_then(|o| o.as_ref())
            .ok_or_else(|| format!("Invalid or offline backend ID {}", slot.backend))?;
        let t0 = Instant::now();
        let res = if slot.comp_len > 0 {
            let comp_len = slot.comp_len as usize;
            backend.tier.read_trimmed_with(slot.slot as usize, comp_len, |comp| {
                crate::lz4_codec::decompress_l2_into(comp, dst)
                    .map(|_| ())
                    .map_err(|e| format!("L2 LZ4 decompress failed: {}", e))
            })
        } else if slot.valid_len > 0 && (slot.valid_len as usize) < dst.len() {
            let vlen = slot.valid_len as usize;
            backend
                .tier
                .read_trimmed(slot.slot as usize, vlen, &mut dst[..vlen])
        } else {
            backend.tier.read(slot.slot as usize, dst)
        };
        if res.is_ok() {
            backend.record_read_latency(t0.elapsed().as_micros() as u64);
        }
        res
    }

    /// Read the raw on-disk payload (compressed bytes when `comp_len > 0`, else raw block).
    pub fn read_raw_payload(&self, slot: &L2Slot, dst: &mut Vec<u8>) -> Result<(), String> {
        let backend = self
            .backends
            .get(slot.backend as usize)
            .and_then(|o| o.as_ref())
            .ok_or_else(|| format!("Invalid or offline backend ID {}", slot.backend))?;
        let t0 = Instant::now();
        let res = if slot.comp_len > 0 {
            dst.resize(slot.comp_len as usize, 0);
            backend.tier.read_trimmed(slot.slot as usize, slot.comp_len as usize, dst)
        } else if slot.valid_len > 0 && (slot.valid_len as usize) < self.block_size {
            let vlen = slot.valid_len as usize;
            dst.resize(vlen, 0);
            backend.tier.read_trimmed(slot.slot as usize, vlen, dst)
        } else {
            dst.resize(self.block_size, 0);
            backend.tier.read(slot.slot as usize, dst)
        };
        if res.is_ok() {
            backend.record_read_latency(t0.elapsed().as_micros() as u64);
        }
        res
    }

    pub fn write(&self, slot: &L2Slot, src: &[u8]) -> Result<(), String> {
        let backend = self
            .backends
            .get(slot.backend as usize)
            .and_then(|o| o.as_ref())
            .ok_or_else(|| format!("Invalid or offline backend ID {}", slot.backend))?;
        backend.tier.write(slot.slot as usize, src)
    }

    pub fn write_with_crc(
        &self,
        slot: &mut L2Slot,
        raw: &[u8],
        allow_compress: bool,
    ) -> Result<(bool, u32), String> {
        thread_local! {
            static COMP_SCRATCH: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        let backend = self
            .backends
            .get(slot.backend as usize)
            .and_then(|o| o.as_ref())
            .ok_or_else(|| format!("Invalid or offline backend ID {}", slot.backend))?;
        if raw.len() == self.block_size && raw.len() == 65_536 {
            if allow_compress {
                let comp_res = COMP_SCRATCH.with(|cell| {
                    let mut scratch = cell.borrow_mut();
                    let comp_len = crate::lz4_codec::try_compress_l2_into(raw, &mut scratch)?;
                    let slice = &scratch[..comp_len];
                    let crc = crate::persistence::crc32_ieee(slice);
                    Some((backend.tier.write_trimmed(slot.slot as usize, slice), comp_len, crc))
                });
                if let Some((write_res, comp_len, crc)) = comp_res {
                    write_res?;
                    slot.comp_len = comp_len as u16;
                    slot.valid_len = 65_536;
                    return Ok((true, crc));
                }
            }
            let crc = crate::persistence::crc32_ieee(raw);
            backend.tier.write(slot.slot as usize, raw)?;
            slot.comp_len = 0;
            slot.valid_len = 65_536;
            return Ok((false, crc));
        }
        if !raw.is_empty() && raw.len() < self.block_size {
            let crc = crate::persistence::crc32_ieee(raw);
            backend.tier.write_trimmed(slot.slot as usize, raw)?;
            slot.comp_len = 0;
            slot.valid_len = raw.len() as u32;
            return Ok((false, crc));
        }
        let crc = crate::persistence::crc32_ieee(raw);
        backend.tier.write(slot.slot as usize, raw)?;
        slot.comp_len = 0;
        slot.valid_len = raw.len() as u32;
        Ok((false, crc))
    }

    /// Batch-write multiple slots with LZ4 compression + CRC32 computation outside backend locks
    /// and true overlapped NCQ batching per backend (`QD=16` on Windows 10+).
    pub fn write_batch_with_crc(
        &self,
        items: &mut [(L2Slot, &[u8], bool)],
    ) -> Vec<Result<(bool, u32), String>> {
        if items.is_empty() {
            return Vec::new();
        }
        // Prepare compressed payloads + CRCs for each item
        struct Prepared {
            did_comp: bool,
            comp_len: u16,
            valid_len: u32,
            crc: u32,
            comp_buf: Option<Vec<u8>>,
        }
        let mut prepared = Vec::with_capacity(items.len());
        for &mut (_, raw, allow_compress) in items.iter_mut() {
            let mut did_comp = false;
            let mut comp_len = 0u16;
            let mut comp_buf = None;
            if raw.len() == self.block_size && raw.len() == 65_536 && allow_compress {
                if let Some(c) = crate::lz4_codec::try_compress_l2_block(raw) {
                    comp_len = c.len() as u16;
                    did_comp = true;
                    comp_buf = Some(c);
                }
            }
            let crc = if let Some(ref c) = comp_buf {
                crate::persistence::crc32_ieee(c)
            } else {
                crate::persistence::crc32_ieee(raw)
            };
            prepared.push(Prepared {
                did_comp,
                comp_len,
                valid_len: raw.len() as u32,
                crc,
                comp_buf,
            });
        }

        let mut results: Vec<Result<(bool, u32), String>> = (0..items.len())
            .map(|_| Err("uninitialized batch result".to_string()))
            .collect();

        // Group indices by backend ID
        let mut by_backend: [Vec<usize>; MAX_L2_BACKENDS] = Default::default();
        for (idx, (slot, _, _)) in items.iter().enumerate() {
            let b = slot.backend as usize;
            if b < MAX_L2_BACKENDS {
                by_backend[b].push(idx);
            } else {
                results[idx] = Err(format!("Invalid backend ID {}", slot.backend));
            }
        }

        for (bid, indices) in by_backend.iter().enumerate() {
            if indices.is_empty() {
                continue;
            }
            let Some(backend) = self.backends.get(bid).and_then(|o| o.as_ref()) else {
                for &idx in indices {
                    results[idx] = Err(format!("Invalid or offline backend ID {}", bid));
                }
                continue;
            };
            if indices.len() == 1 {
                let idx = indices[0];
                let slot_id = items[idx].0.slot as usize;
                let payload = prepared[idx].comp_buf.as_deref().unwrap_or(items[idx].1);
                let wres = if prepared[idx].did_comp || payload.len() < self.block_size {
                    backend.tier.write_trimmed(slot_id, payload)
                } else {
                    backend.tier.write(slot_id, payload)
                };
                match wres {
                    Ok(()) => {
                        items[idx].0.comp_len = prepared[idx].comp_len;
                        items[idx].0.valid_len = prepared[idx].valid_len;
                        results[idx] = Ok((prepared[idx].did_comp, prepared[idx].crc));
                    }
                    Err(e) => results[idx] = Err(e),
                }
            } else {
                let batch_args: Vec<(usize, &[u8])> = indices
                    .iter()
                    .map(|&idx| {
                        let slot_id = items[idx].0.slot as usize;
                        let payload = prepared[idx].comp_buf.as_deref().unwrap_or(items[idx].1);
                        (slot_id, payload)
                    })
                    .collect();
                let batch_res = backend.tier.write_batch(&batch_args);
                for (&idx, wres) in indices.iter().zip(batch_res.into_iter()) {
                    match wres {
                        Ok(()) => {
                            items[idx].0.comp_len = prepared[idx].comp_len;
                            items[idx].0.valid_len = prepared[idx].valid_len;
                            results[idx] = Ok((prepared[idx].did_comp, prepared[idx].crc));
                        }
                        Err(e) => results[idx] = Err(e),
                    }
                }
            }
        }
        results
    }

    pub fn write_raw_payload(&self, slot: &L2Slot, payload: &[u8]) -> Result<(), String> {
        let backend = self
            .backends
            .get(slot.backend as usize)
            .and_then(|o| o.as_ref())
            .ok_or_else(|| format!("Invalid or offline backend ID {}", slot.backend))?;
        if slot.comp_len > 0 || payload.len() < self.block_size {
            backend.tier.write_trimmed(slot.slot as usize, payload)
        } else {
            backend.tier.write(slot.slot as usize, payload)
        }
    }

    pub fn free(&self, slot: &L2Slot) {
        if let Some(Some(backend)) = self.backends.get(slot.backend as usize) {
            backend.tier.free(slot.slot as usize);
        }
    }

    pub fn is_healthy(&self) -> bool {
        self.backends
            .iter()
            .flatten()
            .any(|b| b.tier.is_healthy() && !b.is_draining())
    }

    pub fn total_free_slots(&self) -> usize {
        self.backends
            .iter()
            .flatten()
            .filter(|b| b.tier.is_healthy() && !b.is_draining())
            .map(|b| b.tier.free_slots())
            .sum()
    }

    pub fn total_slots(&self) -> usize {
        self.backends
            .iter()
            .flatten()
            .map(|b| b.tier.total_slots())
            .sum()
    }

    pub fn backend_count(&self) -> usize {
        self.backends.iter().flatten().count()
    }

    /// Returns `(path, seq_read_mbps, free_slots, total_slots)` ordered fastest first.
    pub fn backend_info(&self) -> Vec<(PathBuf, f64, usize, usize)> {
        let mut info: Vec<(PathBuf, f64, usize, usize)> = self
            .backends
            .iter()
            .flatten()
            .map(|b| {
                (
                    b.path.clone(),
                    b.seq_read_mbps,
                    b.tier.free_slots(),
                    b.tier.total_slots(),
                )
            })
            .collect();
        info.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        info
    }

    pub fn reserve_slots_for_backend(&self, backend: u32, slot_ids: &[usize]) {
        if let Some(Some(b)) = self.backends.get(backend as usize) {
            b.tier.reserve_slots(slot_ids);
        }
    }

    pub fn is_slot_valid(&self, slot: &L2Slot) -> bool {
        self.backends
            .get(slot.backend as usize)
            .and_then(|o| o.as_ref())
            .map(|b| (slot.slot as usize) < b.tier.total_slots())
            .unwrap_or(false)
    }

    pub fn flush_backend(&self, backend_id: u8) -> std::io::Result<()> {
        let Some(Some(b)) = self.backends.get(backend_id as usize) else {
            return Ok(());
        };
        if b.tier.is_healthy() {
            b.tier.flush()?;
        }
        Ok(())
    }

    pub fn flush(&self) {
        for backend in self.backends.iter().flatten() {
            if backend.tier.is_healthy() {
                if let Err(e) = backend.tier.flush() {
                    warn!("L2 flush failed for backend {}: {:?}", backend.id, e);
                }
            }
        }
    }

    pub fn close_all(&mut self) {
        for slot in &mut self.backends {
            *slot = None;
        }
        self.plan = PlacementPlan::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("l2_pool_test_{}", name));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_l2_pool_basic() {
        let dir1 = temp_dir("basic1");
        let dir2 = temp_dir("basic2");
        let path1 = dir1.join("l2.dat");
        let path2 = dir2.join("l2.dat");

        let pool = L2Pool::new(&[path1.clone(), path2.clone()], 1024 * 64, 1024).unwrap();
        assert_eq!(pool.backend_count(), 2);
        assert!(pool.total_free_slots() > 0);

        let slot = pool.allocate().unwrap();
        let data = vec![0xABu8; 1024];
        pool.write(&slot, &data).unwrap();

        let mut read_data = vec![0u8; 1024];
        pool.read(&slot, &mut read_data).unwrap();
        assert_eq!(data, read_data);

        pool.free(&slot);

        let _ = std::fs::remove_dir_all(&dir1);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn test_l2_pool_hot_add_remove_and_fault_isolation() {
        let dir1 = temp_dir("hot1");
        let dir2 = temp_dir("hot2");
        let mut pool = L2Pool::empty_with_block_size(4096);
        let b0 = DeviceBench {
            seq_read_mbps: 500.0,
            seq_write_mbps: 400.0,
            rand_read_latency_us: 100.0,
        };
        let b1 = DeviceBench {
            seq_read_mbps: 33.0,
            seq_write_mbps: 20.0,
            rand_read_latency_us: 500.0,
        };
        pool.add_backend(0, 101, dir1.join("l2.dat"), 4096 * 8, Some(b0)).unwrap();
        pool.add_backend(2, 202, dir2.join("l2.dat"), 4096 * 8, Some(b1)).unwrap();

        assert_eq!(pool.backend_count(), 2);
        assert_eq!(pool.placement_plan().hot_order, vec![0]);
        assert_eq!(pool.placement_plan().overflow_order, vec![2]);

        // Faulting backend 2 leaves backend 0 completely healthy
        pool.mark_backend_unhealthy(2);
        assert!(!pool.is_backend_healthy(2));
        assert!(pool.is_backend_healthy(0));
        assert!(pool.is_healthy());
        assert_eq!(pool.allocate_placed(1, 5, PlacementClass::ParallelStripe).unwrap().backend, 0);

        // Removing backend 2 leaves backend 0 intact
        assert!(pool.remove_backend(2).is_some());
        assert_eq!(pool.backend_count(), 1);
        assert_eq!(pool.backend_uuid(0), Some(101));

        let _ = std::fs::remove_dir_all(&dir1);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn test_l2_pool_allocation_order() {
        let dir1 = temp_dir("order1");
        let dir2 = temp_dir("order2");
        let path1 = dir1.join("l2.dat");
        let path2 = dir2.join("l2.dat");

        let pool = L2Pool::new(&[path1, path2], 1024 * 64, 1024).unwrap();
        assert!(pool.backend_count() >= 1);

        let info = pool.backend_info();
        for i in 1..info.len() {
            assert!(
                info[i - 1].1 >= info[i].1,
                "backends should be sorted by speed descending"
            );
        }

        let _ = std::fs::remove_dir_all(&dir1);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn test_l2_pool_compressed_roundtrip() {
        let dir = temp_dir("lz4_roundtrip");
        let path = dir.join("l2_comp.dat");
        let pool = L2Pool::new(&[path], 65_536 * 8, 65_536).unwrap();

        let mut comp_slot = pool.allocate().unwrap();
        let mut text_block = Vec::with_capacity(65_536);
        let line = b"{\"shader\":\"ps_main\",\"flags\":15,\"sampler\":\"linear_wrap\"}\n";
        while text_block.len() + line.len() <= 65_536 {
            text_block.extend_from_slice(line);
        }
        text_block.resize(65_536, b' ');

        let (did_comp, crc) = pool.write_with_crc(&mut comp_slot, &text_block, true).unwrap();
        assert!(did_comp);
        assert_ne!(crc, 0);
        assert!(comp_slot.comp_len > 0 && comp_slot.comp_len <= 49_152);

        let mut restored = vec![0u8; 65_536];
        pool.read(&comp_slot, &mut restored).unwrap();
        assert_eq!(restored, text_block);

        let mut raw_slot = pool.allocate().unwrap();
        let mut s: u64 = 0x1234_5678_9ABC_DEF1;
        let mut rnd_block = vec![0u8; 65_536];
        for b in &mut rnd_block {
            s ^= s >> 12;
            s ^= s << 25;
            s ^= s >> 27;
            *b = (s.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 56) as u8;
        }

        let (did_comp2, _) = pool.write_with_crc(&mut raw_slot, &rnd_block, true).unwrap();
        assert!(!did_comp2);
        assert_eq!(raw_slot.comp_len, 0);

        let mut restored2 = vec![0u8; 65_536];
        pool.read(&raw_slot, &mut restored2).unwrap();
        assert_eq!(restored2, rnd_block);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_allocate_from_allowed_excludes_disallowed_backends() {
        let dir = std::env::temp_dir().join(format!(
            "nova_l2_allowed_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let p0 = dir.join("fixed.dat");
        let p1 = dir.join("usb.dat");
        let bs = 65_536usize;
        let fast = Some(DeviceBench {
            seq_read_mbps: 450.0,
            seq_write_mbps: 380.0,
            rand_read_latency_us: 250.0,
        });
        let slow = Some(DeviceBench {
            seq_read_mbps: 40.0,
            seq_write_mbps: 25.0,
            rand_read_latency_us: 2000.0,
        });
        let pool = L2Pool::new_from_specs_with_bench(
            &[
                (0, 1, p0, (bs * 2) as u64, fast),
                (1, 2, p1, (bs * 8) as u64, slow),
            ],
            bs,
        )
        .unwrap();

        // Fill backend 0 (fixed) completely
        assert_eq!(pool.allocate_from_allowed(&[0]).unwrap().backend, 0);
        assert_eq!(pool.allocate_from_allowed(&[0]).unwrap().backend, 0);
        // Must NOT spill onto backend 1 (removable USB) even though backend 1 has 8 free slots
        assert!(pool.allocate_from_allowed(&[0]).is_none());
        // Unrestricted allocate still sees backend 1
        assert_eq!(pool.allocate().unwrap().backend, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_refresh_placement_plan_demotes_stalled_ssd_and_recovers() {
        use crate::l2_placement::BackendTierRole;

        let dir = std::env::temp_dir().join(format!(
            "nova_l2_live_lat_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let p0 = dir.join("ssd0.dat");
        let p1 = dir.join("ssd1.dat");
        let bs = 65_536usize;
        let b0 = Some(DeviceBench {
            seq_read_mbps: 450.0,
            seq_write_mbps: 400.0,
            rand_read_latency_us: 250.0,
        });
        let b1 = Some(DeviceBench {
            seq_read_mbps: 330.0,
            seq_write_mbps: 400.0,
            rand_read_latency_us: 400.0,
        });
        let mut pool = L2Pool::new_from_specs_with_bench(
            &[
                (0, 1, p0, (bs * 4) as u64, b0),
                (1, 2, p1, (bs * 4) as u64, b1),
            ],
            bs,
        )
        .unwrap();
        assert_eq!(pool.placement_plan().role_of(0), BackendTierRole::HotStripe);
        assert_eq!(pool.placement_plan().role_of(1), BackendTierRole::HotStripe);

        // Sustained 20 ms live latency spike on backend 1 -> must require 3 consecutive bad ticks to demote
        pool.backends[1]
            .as_ref()
            .unwrap()
            .live_read_latency_us
            .store(20_000, Ordering::Relaxed);
        assert!(!pool.refresh_placement_plan());
        assert_eq!(pool.placement_plan().role_of(1), BackendTierRole::HotStripe);
        pool.backends[1]
            .as_ref()
            .unwrap()
            .live_read_latency_us
            .store(20_000, Ordering::Relaxed);
        assert!(!pool.refresh_placement_plan());
        assert_eq!(pool.placement_plan().role_of(1), BackendTierRole::HotStripe);
        pool.backends[1]
            .as_ref()
            .unwrap()
            .live_read_latency_us
            .store(20_000, Ordering::Relaxed);
        let changed = pool.refresh_placement_plan();
        assert!(changed);
        assert_eq!(pool.placement_plan().role_of(1), BackendTierRole::ColdOverflow);

        // Repeated decay rounds bring backend 1 back to baseline -> re-promoted to HotStripe
        let mut recovered = false;
        for _ in 0..20 {
            if pool.refresh_placement_plan()
                && pool.placement_plan().role_of(1) == BackendTierRole::HotStripe
            {
                recovered = true;
                break;
            }
        }
        assert!(recovered, "backend 1 should recover to HotStripe after decay");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_refresh_placement_plan_ignores_small_latency_jitter() {
        let dir = std::env::temp_dir().join(format!(
            "nova_l2_jitter_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let p0 = dir.join("ssd0.dat");
        let p1 = dir.join("ssd1.dat");
        let bs = 65_536usize;
        let b0 = Some(DeviceBench {
            seq_read_mbps: 450.0,
            seq_write_mbps: 400.0,
            rand_read_latency_us: 250.0,
        });
        let b1 = Some(DeviceBench {
            seq_read_mbps: 330.0,
            seq_write_mbps: 400.0,
            rand_read_latency_us: 400.0,
        });
        let mut pool = L2Pool::new_from_specs_with_bench(
            &[
                (0, 1, p0, (bs * 4) as u64, b0),
                (1, 2, p1, (bs * 4) as u64, b1),
            ],
            bs,
        )
        .unwrap();
        let initial_weights: Vec<(u8, f64)> = pool
            .placement_plan()
            .weights
            .iter()
            .map(|w| (w.backend_id, w.share_pct))
            .collect();

        // Small live latency jitter on backend 1 must not trigger plan churn
        pool.backends[1]
            .as_ref()
            .unwrap()
            .live_read_latency_us
            .store(450, Ordering::Relaxed);
        assert!(!pool.refresh_placement_plan());
        let after_weights: Vec<(u8, f64)> = pool
            .placement_plan()
            .weights
            .iter()
            .map(|w| (w.backend_id, w.share_pct))
            .collect();
        assert_eq!(initial_weights, after_weights);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_set_backend_removable_excludes_usb_from_hot_stripe() {
        use crate::l2_placement::BackendTierRole;

        let dir = std::env::temp_dir().join(format!(
            "nova_l2_rem_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let p0 = dir.join("ssd0.dat");
        let p1 = dir.join("usb1.dat");
        let bs = 65_536usize;
        let b0 = Some(DeviceBench {
            seq_read_mbps: 450.0,
            seq_write_mbps: 400.0,
            rand_read_latency_us: 250.0,
        });
        let b1 = Some(DeviceBench {
            seq_read_mbps: 100.0,
            seq_write_mbps: 60.0,
            rand_read_latency_us: 1250.0,
        });
        let mut pool = L2Pool::new_from_specs_with_bench(
            &[
                (0, 1, p0, (bs * 4) as u64, b0),
                (1, 2, p1, (bs * 4) as u64, b1),
            ],
            bs,
        )
        .unwrap();
        pool.set_backend_removable(1, true);
        assert_eq!(pool.placement_plan().role_of(0), BackendTierRole::HotStripe);
        assert_eq!(pool.placement_plan().role_of(1), BackendTierRole::ColdOverflow);

        // Even with a 6 ms live latency spike on fixed SSD 0, removable USB 1 must stay ColdOverflow.
        pool.backends[0]
            .as_ref()
            .unwrap()
            .live_read_latency_us
            .store(6_000, Ordering::Relaxed);
        pool.refresh_placement_plan();
        assert_eq!(pool.placement_plan().role_of(0), BackendTierRole::HotStripe);
        assert_eq!(pool.placement_plan().role_of(1), BackendTierRole::ColdOverflow);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_l2_pool_subblock_write_read_roundtrip() {
        let dir = std::env::temp_dir().join("novacache_l2pool_subblock_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bs = 65_536usize;
        let p0 = dir.join("b0.dat");
        let b0 = Some(DeviceBench {
            seq_read_mbps: 450.0,
            seq_write_mbps: 400.0,
            rand_read_latency_us: 200.0,
        });
        let pool = L2Pool::new_from_specs_with_bench(
            &[(0, 1, p0, (bs * 4) as u64, b0)],
            bs,
        )
        .unwrap();

        let payload: Vec<u8> = (0..12_345).map(|i| (i * 37 % 251) as u8).collect();
        let mut slot = pool.allocate_on(0).unwrap();
        let (did_comp, _crc) = pool.write_with_crc(&mut slot, &payload, true).unwrap();
        assert!(!did_comp);
        assert_eq!(slot.comp_len, 0);
        assert_eq!(slot.valid_len, 12_345);

        let mut out = vec![0u8; payload.len()];
        pool.read(&slot, &mut out).unwrap();
        assert_eq!(out, payload);

        let mut out_full = vec![0u8; bs];
        pool.read(&slot, &mut out_full).unwrap();
        assert_eq!(&out_full[..payload.len()], payload.as_slice());

        let mut raw = Vec::new();
        pool.read_raw_payload(&slot, &mut raw).unwrap();
        assert_eq!(raw, payload);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_write_with_crc_allow_compress_false_skips_lz4() {
        let dir = std::env::temp_dir().join("novacache_l2pool_skip_lz4_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bs = 65_536usize;
        let p0 = dir.join("b0.dat");
        let b0 = Some(DeviceBench {
            seq_read_mbps: 450.0,
            seq_write_mbps: 400.0,
            rand_read_latency_us: 200.0,
        });
        let pool = L2Pool::new_from_specs_with_bench(&[(0, 1, p0, (bs * 4) as u64, b0)], bs).unwrap();

        let payload = vec![0x41u8; bs]; // trivially compressible
        let mut slot = pool.allocate_on(0).unwrap();
        let (did_comp, _crc) = pool.write_with_crc(&mut slot, &payload, false).unwrap();
        assert!(!did_comp);
        assert_eq!(slot.comp_len, 0);
        assert_eq!(slot.valid_len, bs as u32);

        let mut out = vec![0u8; bs];
        pool.read(&slot, &mut out).unwrap();
        assert_eq!(out, payload);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
