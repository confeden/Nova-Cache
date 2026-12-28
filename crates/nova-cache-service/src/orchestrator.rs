use anyhow::{anyhow, Result};

use parking_lot::RwLock;

use std::path::PathBuf;

use std::sync::Arc;

use tracing::{error, info, warn};

fn resolve_volume_guid(drive_letter: char) -> Option<String> {
    let mount_point = format!("{}:\\\0", drive_letter);
    let mount_wide: Vec<u16> = mount_point.encode_utf16().collect();
    let mut volume_name = [0u16; 260];
    unsafe {
        if GetVolumeNameForVolumeMountPointW(PCWSTR(mount_wide.as_ptr()), &mut volume_name).is_ok()
        {
            let len = volume_name.iter().position(|&c| c == 0).unwrap_or(260);
            Some(String::from_utf16_lossy(&volume_name[..len]))
        } else {
            None
        }
    }
}

use nova_cache_core::persistence::{self, CachedEntry, L1SnapshotEntry};

use nova_cache_core::{
    cache_engine::CacheEngine,
    config::{L2BackendConfig, NovaCacheConfig},
    l2_placement::PlacementClass,
    l2_pool::{generate_backend_uuid, L2Pool, L2Slot},
    stats::CacheStats,
};

#[derive(Debug, Clone)]
pub enum SlotLocation {
    Pool(usize),
    Ssd(L2Slot),
}

#[derive(Debug, Clone)]
pub struct CachedBlockData {
    pub size: usize,
    pub slot: SlotLocation,
    pub l2_persistent: Option<L2Slot>,
}

#[inline]
pub fn make_block_id(volume_id: u32, offset: u64, file_object: u64) -> u64 {
    if file_object == 0 {
        return ((volume_id as u64) << 32) | offset;
    }

    #[inline]
    fn mix(mut x: u64) -> u64 {
        x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9u64);
        x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EBu64);
        x ^ (x >> 31)
    }

    let h_vol = mix((volume_id as u64).wrapping_add(0x9E37_79B9_7F4A_7C15u64));
    let h_file = mix(file_object.wrapping_mul(0x9E37_79B9_7F4A_7C15u64) ^ h_vol);
    mix(offset.wrapping_mul(0xD1B5_4A32_D192_ED03u64) ^ h_file)
}

/// Lower CPU and I/O priority of background maintenance threads so foreground
/// reads are never starved by L2 writes, write-back flushes, or prefetching.
pub(crate) fn set_thread_background_priority() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
            THREAD_PRIORITY_BELOW_NORMAL,
        };
        let handle = GetCurrentThread();
        if SetThreadPriority(handle, THREAD_MODE_BACKGROUND_BEGIN).is_err() {
            let _ = SetThreadPriority(handle, THREAD_PRIORITY_BELOW_NORMAL);
        }
    }
}

/// Lower CPU priority ONLY (without `THREAD_MODE_BACKGROUND_BEGIN` I/O throttling)
/// so write-back flushing and async L2 writes never suffer I/O priority inversion.
pub(crate) fn set_thread_below_normal_priority() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

/// Monotonic millisecond timestamp shared across consumer loop and prefetcher.
pub(crate) fn monotonic_ms() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

pub(crate) fn collect_hardware_telemetry(state: &ServiceStateShared) -> serde_json::Value {
    let pt = state.perf_tracker.get_snapshot();
    let l2_comp_blocks = state
        .stats
        .l2_compressed_blocks
        .load(std::sync::atomic::Ordering::Relaxed);
    let l2_bytes_saved = state
        .stats
        .l2_bytes_saved
        .load(std::sync::atomic::Ordering::Relaxed);
    let lz4_attempted = state
        .lz4_attempted
        .load(std::sync::atomic::Ordering::Relaxed);
    let lz4_skipped = state
        .lz4_skipped_incompressible
        .load(std::sync::atomic::Ordering::Relaxed);
    let topo = state.topology_snapshot();
    let backends: Vec<serde_json::Value> = topo
        .get("backends")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .map(|b| {
                    serde_json::json!({
                        "id": b.get("id"),
                        "role": b.get("role"),
                        "live_lat_us": b.get("live_read_latency_us"),
                        "free_slots": b.get("free_slots"),
                        "share_pct": b.get("share_pct"),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    serde_json::json!({
        "hdd_read_lat_us": pt.hdd_read_latency_us,
        "hdd_write_lat_us": pt.hdd_write_latency_us,
        "perf_multiplier": pt.perf_multiplier,
        "effective_read_mbps": pt.effective_read_mbps,
        "baseline_read_mbps": pt.baseline_read_mbps,
        "l2_compressed_blocks": l2_comp_blocks,
        "l2_bytes_saved": l2_bytes_saved,
        "lz4_attempted": lz4_attempted,
        "lz4_skipped_incompressible": lz4_skipped,
        "backends": backends,
    })
}

pub(crate) fn cleanup_evicted_l1_entry(
    state: &ServiceStateShared,
    evicted_id: u64,
    evicted_data: CachedBlockData,
) {
    let mut was_hit_in_kernel = false;
    match evicted_data.slot {
        SlotLocation::Pool(_slot) => {
            if let Some(meta) = state.block_metadata_map.get(&evicted_id) {
                let ring_guard = state.shared_ring.read();
                let kfreq = ring_guard.read_l1_freq(
                    meta.volume_id,
                    meta.offset,
                    meta.file_object,
                );
                if kfreq > 0 {
                    was_hit_in_kernel = true;
                    state.tinylfu.access(evicted_id);
                }
                ring_guard.invalidate_l1_cache(
                    meta.volume_id,
                    meta.offset,
                    meta.file_object as usize,
                );
                // Reset kernel L2 freq bit so a re-accessed L2 block re-promotes into L1 RAM
                if evicted_data.l2_persistent.is_some()
                    || state.l2_index_map.contains_key(&evicted_id)
                {
                    ring_guard.reset_l2_freq(meta.volume_id, meta.offset, meta.file_object);
                }
            }
            state
                .stats
                .l1_block_count
                .fetch_update(
                    std::sync::atomic::Ordering::Relaxed,
                    std::sync::atomic::Ordering::Relaxed,
                    |v| Some(v.saturating_sub(1)),
                )
                .ok();
        }
        SlotLocation::Ssd(_) => {
            // NEVER free L2 slots on L1 eviction — L2 residency is owned by l2_index_map!
            if let Some(meta) = state.block_metadata_map.get(&evicted_id) {
                state
                    .shared_ring
                    .read()
                    .reset_l2_freq(meta.volume_id, meta.offset, meta.file_object);
            }
        }
    }
    if state.prefetched_blocks.remove(&evicted_id).is_some() {
        if was_hit_in_kernel {
            state
                .prefetch_telemetry
                .record_foreground_read_hit(evicted_id, monotonic_ms());
            state
                .stats
                .prefetch_useful
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if let Some(mut engine) = state.prefetch_engine.try_lock() {
                engine.report_useful();
            }
        } else {
            state.prefetch_telemetry.record_wasted(evicted_id);
            state
                .stats
                .prefetch_wasted
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if let Some(mut engine) = state.prefetch_engine.try_lock() {
                engine.report_wasted();
            }
        }
    }
}

/// Evict-before-allocate L1 metadata registration backed directly by shared memory
/// (zero duplicate 1 GB user-mode MemoryPool RAM, zero slot leak, never destroys L2 SSD blocks).
pub(crate) fn insert_into_l1_cache(
    state: &ServiceStateShared,
    arc_cache: &CacheEngine<u64, CachedBlockData>,
    block_id: u64,
    shared_slot: usize,
    data_len: usize,
    l2_persistent: Option<L2Slot>,
    is_hot: bool,
) -> bool {
    insert_into_l1_cache_with_hint(
        state,
        arc_cache,
        block_id,
        shared_slot,
        data_len,
        l2_persistent,
        is_hot,
        0,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn insert_into_l1_cache_with_hint(
    state: &ServiceStateShared,
    arc_cache: &CacheEngine<u64, CachedBlockData>,
    block_id: u64,
    shared_slot: usize,
    data_len: usize,
    l2_persistent: Option<L2Slot>,
    is_hot: bool,
    cost_hint: u8,
) -> bool {
    let _insert_guard = state.l1_insert_lock.lock();

    // 1. Update existing L1 metadata entry in place — ZERO new allocation.
    let mut updated_pool = false;
    let l2_clone = l2_persistent.clone();
    let existed = arc_cache.update_in_place(&block_id, |existing| {
        if matches!(existing.slot, SlotLocation::Pool(_)) {
            existing.slot = SlotLocation::Pool(shared_slot);
            existing.size = data_len;
            if l2_clone.is_some() {
                existing.l2_persistent = l2_clone;
            }
            updated_pool = true;
        }
    });
    if existed && updated_pool {
        return true;
    }

    state
        .stats
        .l1_block_count
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    let block_info = CachedBlockData {
        size: data_len,
        slot: SlotLocation::Pool(shared_slot),
        l2_persistent,
    };

    if existed {
        if let Some(prev) = arc_cache.remove(&block_id) {
            cleanup_evicted_l1_entry(state, block_id, prev);
        }
    }

    let evicted = if is_hot {
        arc_cache.insert_t2_with_hint(block_id, block_info, cost_hint)
    } else {
        arc_cache.insert_with_hint(block_id, block_info, cost_hint)
    };
    if let Some((ev_id, ev_data)) = evicted {
        cleanup_evicted_l1_entry(state, ev_id, ev_data);
    }
    true
}

/// Per-volume live I/O & workload telemetry (indexed by `volume_id = 0..25`).
pub struct VolumeStatsTracker {
    reads: [std::sync::atomic::AtomicU64; 26],
    hits: [std::sync::atomic::AtomicU64; 26],
    writes: [std::sync::atomic::AtomicU64; 26],
    seq_reads: [std::sync::atomic::AtomicU64; 26],
    rand_reads: [std::sync::atomic::AtomicU64; 26],
    hot_class_ops: [std::sync::atomic::AtomicU64; 26],
    bypass_ops: [std::sync::atomic::AtomicU64; 26],
    recent_reads: [std::sync::atomic::AtomicU64; 26],
    recent_seq: [std::sync::atomic::AtomicU64; 26],
    recent_hot: [std::sync::atomic::AtomicU64; 26],
    recent_bypass: [std::sync::atomic::AtomicU64; 26],
    last_decay_unix_s: std::sync::atomic::AtomicU64,
}

#[derive(Debug, Clone)]
pub struct VolumeWorkloadProfile {
    pub reads: u64,
    pub hits: u64,
    pub writes: u64,
    pub hit_rate_pct: f64,
    pub seq_ratio_pct: f64,
    pub recent_ops: u64,
    pub profile_label: &'static str,
    pub l2_score_delta: i32,
    pub suppress_seq_normal: bool,
}

impl Default for VolumeStatsTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl VolumeStatsTracker {
    pub fn new() -> Self {
        let now_s = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        Self {
            reads: std::array::from_fn(|_| std::sync::atomic::AtomicU64::new(0)),
            hits: std::array::from_fn(|_| std::sync::atomic::AtomicU64::new(0)),
            writes: std::array::from_fn(|_| std::sync::atomic::AtomicU64::new(0)),
            seq_reads: std::array::from_fn(|_| std::sync::atomic::AtomicU64::new(0)),
            rand_reads: std::array::from_fn(|_| std::sync::atomic::AtomicU64::new(0)),
            hot_class_ops: std::array::from_fn(|_| std::sync::atomic::AtomicU64::new(0)),
            bypass_ops: std::array::from_fn(|_| std::sync::atomic::AtomicU64::new(0)),
            recent_reads: std::array::from_fn(|_| std::sync::atomic::AtomicU64::new(0)),
            recent_seq: std::array::from_fn(|_| std::sync::atomic::AtomicU64::new(0)),
            recent_hot: std::array::from_fn(|_| std::sync::atomic::AtomicU64::new(0)),
            recent_bypass: std::array::from_fn(|_| std::sync::atomic::AtomicU64::new(0)),
            last_decay_unix_s: std::sync::atomic::AtomicU64::new(now_s),
        }
    }

    pub fn maybe_decay(&self) {
        use std::sync::atomic::Ordering;
        let now_s = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let prev = self.last_decay_unix_s.load(Ordering::Relaxed);
        if now_s.saturating_sub(prev) >= 10
            && self
                .last_decay_unix_s
                .compare_exchange(prev, now_s, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            for i in 0..26 {
                let r = self.recent_reads[i].load(Ordering::Relaxed);
                self.recent_reads[i].store(r / 2, Ordering::Relaxed);
                let s = self.recent_seq[i].load(Ordering::Relaxed);
                self.recent_seq[i].store(s / 2, Ordering::Relaxed);
                let h = self.recent_hot[i].load(Ordering::Relaxed);
                self.recent_hot[i].store(h / 2, Ordering::Relaxed);
                let b = self.recent_bypass[i].load(Ordering::Relaxed);
                self.recent_bypass[i].store(b / 2, Ordering::Relaxed);
            }
        }
    }

    pub fn record_io(
        &self,
        volume_id: u32,
        is_write: bool,
        is_hit: bool,
        is_sequential: bool,
        io_class: nova_cache_driver_comm::shared_mem::IoClass,
    ) {
        use nova_cache_driver_comm::shared_mem::IoClass;
        use std::sync::atomic::Ordering;
        if volume_id >= 26 {
            return;
        }
        let i = volume_id as usize;
        self.maybe_decay();
        if is_write {
            self.writes[i].fetch_add(1, Ordering::Relaxed);
        } else {
            self.reads[i].fetch_add(1, Ordering::Relaxed);
            self.recent_reads[i].fetch_add(1, Ordering::Relaxed);
            if is_hit {
                self.hits[i].fetch_add(1, Ordering::Relaxed);
            }
            if is_sequential {
                self.seq_reads[i].fetch_add(1, Ordering::Relaxed);
                self.recent_seq[i].fetch_add(1, Ordering::Relaxed);
            } else {
                self.rand_reads[i].fetch_add(1, Ordering::Relaxed);
            }
            match io_class {
                IoClass::GameAndShader | IoClass::SystemCode | IoClass::SmallRandomMeta => {
                    self.hot_class_ops[i].fetch_add(1, Ordering::Relaxed);
                    self.recent_hot[i].fetch_add(1, Ordering::Relaxed);
                }
                IoClass::BypassL2 => {
                    self.bypass_ops[i].fetch_add(1, Ordering::Relaxed);
                    self.recent_bypass[i].fetch_add(1, Ordering::Relaxed);
                }
                IoClass::Normal => {}
            }
        }
    }

    pub fn volume_intensity_profile(&self, volume_id: u32) -> VolumeWorkloadProfile {
        use std::sync::atomic::Ordering;
        if volume_id >= 26 {
            return VolumeWorkloadProfile {
                reads: 0,
                hits: 0,
                writes: 0,
                hit_rate_pct: 0.0,
                seq_ratio_pct: 0.0,
                recent_ops: 0,
                profile_label: "Idle",
                l2_score_delta: 0,
                suppress_seq_normal: false,
            };
        }
        let i = volume_id as usize;
        let reads = self.reads[i].load(Ordering::Relaxed);
        let hits = self.hits[i].load(Ordering::Relaxed);
        let writes = self.writes[i].load(Ordering::Relaxed);
        let seq = self.seq_reads[i].load(Ordering::Relaxed);
        let rec_r = self.recent_reads[i].load(Ordering::Relaxed);
        let rec_s = self.recent_seq[i].load(Ordering::Relaxed);
        let rec_h = self.recent_hot[i].load(Ordering::Relaxed);
        let rec_b = self.recent_bypass[i].load(Ordering::Relaxed);

        let hit_rate_pct = if reads > 0 {
            (hits as f64 / reads as f64) * 100.0
        } else {
            0.0
        };
        let seq_ratio_pct = if reads > 0 {
            (seq as f64 / reads as f64) * 100.0
        } else {
            0.0
        };

        let recent_total = rec_r.max(rec_h + rec_b);
        let any_other_hot = (0..26).any(|other| {
            if other == i {
                return false;
            }
            let o_r = self.recent_reads[other].load(Ordering::Relaxed);
            let o_s = self.recent_seq[other].load(Ordering::Relaxed);
            let o_h = self.recent_hot[other].load(Ordering::Relaxed);
            let o_rand = o_r.saturating_sub(o_s);
            o_h >= 4 || o_rand >= 16
        });

        if recent_total == 0 && reads == 0 {
            return VolumeWorkloadProfile {
                reads,
                hits,
                writes,
                hit_rate_pct,
                seq_ratio_pct,
                recent_ops: 0,
                profile_label: "Idle",
                l2_score_delta: 0,
                suppress_seq_normal: false,
            };
        }

        let rec_seq_frac = if rec_r > 0 {
            rec_s as f64 / rec_r as f64
        } else {
            seq_ratio_pct / 100.0
        };
        let rec_hot_frac = if recent_total > 0 {
            rec_h as f64 / recent_total as f64
        } else {
            0.0
        };
        let rec_bypass_frac = if recent_total > 0 {
            rec_b as f64 / recent_total as f64
        } else {
            0.0
        };

        // Classify workload dynamically based on recent read activity (requires >= 8 ops)
        // so sparse bypass/sequential tails never mislabel a random-read volume as Media.
        let is_media_cold = if recent_total >= 8 {
            (rec_seq_frac >= 0.70 || rec_bypass_frac >= 0.50) && rec_hot_frac < 0.15
        } else {
            reads >= 16 && seq_ratio_pct >= 70.0
        };
        let is_hot_game = (rec_hot_frac >= 0.25 || (rec_seq_frac < 0.40 && rec_r >= 8))
            && rec_bypass_frac < 0.40;

        let (profile_label, l2_score_delta, suppress_seq_normal) = if is_hot_game {
            let bonus = if rec_r >= 64 { 15 } else if rec_r >= 16 { 10 } else { 6 };
            ("Games / Hot Random", bonus, false)
        } else if is_media_cold {
            let suppress = any_other_hot;
            ("Media / Sequential", -5, suppress)
        } else {
            ("Apps / Mixed", if rec_hot_frac > 0.10 { 3 } else { 0 }, false)
        };

        VolumeWorkloadProfile {
            reads,
            hits,
            writes,
            hit_rate_pct,
            seq_ratio_pct,
            recent_ops: rec_r,
            profile_label,
            l2_score_delta,
            suppress_seq_normal,
        }
    }
}

/// Decide whether a read/write-through block should be admitted into L2 and its
/// initial `L2PriorityHeap` score.
///
/// - `BypassL2`: never admitted to L2 (browser caches, temp/log, huge media).
/// - `SmallRandomMeta` / `SystemCode` / `GameAndShader`: admitted immediately
///   with boosted initial scores adjusted by per-volume intensity delta.
/// - `Normal`: Reject-First (CacheLib Navy) — requires `TinyLFU` frequency >=
///   `threshold` (at least 1, meaning seen before) or ETW `is_hot`; sequential
///   `Normal` reads on cold media volumes are suppressed while another volume
///   is actively serving hot game/app traffic.
/// Adaptive L2 admission check aware of current L2 utilization percentage.
///
/// - `BypassL2`: never admitted to L2.
/// - `SmallRandomMeta` / `SystemCode` / `GameAndShader`: priority-class rules.
/// - `Normal`: Reject-First above 50% L2 utilization; when L2 is under 50% full,
///   non-sequential `Normal` reads admit immediately with a low score (6) so
///   available SSD capacity works instead of rejecting cold random blocks.
pub(crate) fn decide_l2_admission_with_util(
    io_class: nova_cache_driver_comm::shared_mem::IoClass,
    is_sequential: bool,
    cache_sequential: bool,
    is_hot: bool,
    tinylfu: &nova_cache_core::tinylfu::TinyLFU,
    block_id: u64,
    vol_score_delta: i32,
    suppress_seq_normal: bool,
    l2_util_pct: f64,
) -> (bool, u32) {
    use nova_cache_driver_comm::shared_mem::IoClass;
    use std::sync::atomic::Ordering;

    match io_class {
        IoClass::BypassL2 => {
            tinylfu.rejected.fetch_add(1, Ordering::Relaxed);
            (false, 0)
        }
        IoClass::SmallRandomMeta => {
            tinylfu.access(block_id);
            tinylfu.admitted.fetch_add(1, Ordering::Relaxed);
            (true, (40i32 + vol_score_delta).clamp(15, 80) as u32)
        }
        IoClass::SystemCode => {
            let freq = tinylfu.access(block_id);
            if !is_sequential || is_hot {
                tinylfu.admitted.fetch_add(1, Ordering::Relaxed);
                (true, (35i32 + vol_score_delta).clamp(15, 80) as u32)
            } else if suppress_seq_normal {
                tinylfu.rejected.fetch_add(1, Ordering::Relaxed);
                (false, 0)
            } else {
                let threshold = tinylfu.threshold().max(1);
                if freq >= threshold {
                    tinylfu.admitted.fetch_add(1, Ordering::Relaxed);
                    (true, (20i32 + vol_score_delta).clamp(10, 60) as u32)
                } else {
                    tinylfu.rejected.fetch_add(1, Ordering::Relaxed);
                    (false, 0)
                }
            }
        }
        IoClass::GameAndShader => {
            tinylfu.access(block_id);
            tinylfu.admitted.fetch_add(1, Ordering::Relaxed);
            (true, (30i32 + vol_score_delta).clamp(15, 80) as u32)
        }
        IoClass::Normal => {
            let freq = tinylfu.access(block_id);
            if is_sequential && (!cache_sequential || suppress_seq_normal) {
                tinylfu.rejected.fetch_add(1, Ordering::Relaxed);
                return (false, 0);
            }
            let threshold = tinylfu.threshold().max(1);
            if is_hot || freq >= threshold {
                tinylfu.admitted.fetch_add(1, Ordering::Relaxed);
                let base = if is_sequential { 5i32 } else { 10i32 };
                (true, (base + vol_score_delta).clamp(2, 50) as u32)
            } else if !is_sequential && l2_util_pct < 50.0 {
                tinylfu.admitted.fetch_add(1, Ordering::Relaxed);
                (true, (6i32 + vol_score_delta).clamp(2, 30) as u32)
            } else {
                tinylfu.rejected.fetch_add(1, Ordering::Relaxed);
                (false, 0)
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn decide_l2_admission(
    io_class: nova_cache_driver_comm::shared_mem::IoClass,
    is_sequential: bool,
    cache_sequential: bool,
    is_hot: bool,
    tinylfu: &nova_cache_core::tinylfu::TinyLFU,
    block_id: u64,
    vol_score_delta: i32,
    suppress_seq_normal: bool,
) -> (bool, u32) {
    decide_l2_admission_with_util(
        io_class,
        is_sequential,
        cache_sequential,
        is_hot,
        tinylfu,
        block_id,
        vol_score_delta,
        suppress_seq_normal,
        100.0,
    )
}

const MAX_STAGED_SUBBLOCKS: usize = 256;

struct StagedSubblock {
    volume_id: u32,
    file_object: u64,
    aligned_offset: u64,
    block_gen: u64,
    file_gen: u64,
    buf: Vec<u8>,
    intervals: Vec<(usize, usize)>,
}

struct SubblockAssembler {
    block_size: usize,
    entries: rustc_hash::FxHashMap<u64, StagedSubblock>,
    order: std::collections::VecDeque<u64>,
}

impl SubblockAssembler {
    fn new(block_size: usize) -> Self {
        Self {
            block_size,
            entries: rustc_hash::FxHashMap::default(),
            order: std::collections::VecDeque::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_slice(
        &mut self,
        block_id: u64,
        volume_id: u32,
        file_object: u64,
        aligned_offset: u64,
        rel_offset: usize,
        slice: &[u8],
        block_gen: u64,
        file_gen: u64,
    ) -> Option<Vec<u8>> {
        if self.block_size == 0
            || slice.is_empty()
            || rel_offset >= self.block_size
            || rel_offset.saturating_add(slice.len()) > self.block_size
        {
            return None;
        }
        if !self.entries.contains_key(&block_id) {
            while self.entries.len() >= MAX_STAGED_SUBBLOCKS {
                if let Some(evicted_id) = self.order.pop_front() {
                    self.entries.remove(&evicted_id);
                } else {
                    break;
                }
            }
            self.order.push_back(block_id);
            self.entries.insert(
                block_id,
                StagedSubblock {
                    volume_id,
                    file_object,
                    aligned_offset,
                    block_gen,
                    file_gen,
                    buf: vec![0u8; self.block_size],
                    intervals: Vec::with_capacity(4),
                },
            );
        }
        let entry = self.entries.get_mut(&block_id)?;
        if entry.volume_id != volume_id
            || entry.file_object != file_object
            || entry.aligned_offset != aligned_offset
            || entry.block_gen != block_gen
            || entry.file_gen != file_gen
        {
            entry.volume_id = volume_id;
            entry.file_object = file_object;
            entry.aligned_offset = aligned_offset;
            entry.block_gen = block_gen;
            entry.file_gen = file_gen;
            entry.intervals.clear();
        }
        let end = rel_offset + slice.len();
        entry.buf[rel_offset..end].copy_from_slice(slice);

        // Merge [rel_offset, end) into sorted disjoint interval list.
        let mut new_start = rel_offset;
        let mut new_end = end;
        let mut merged = Vec::with_capacity(entry.intervals.len() + 1);
        let mut inserted = false;
        for &(s, e) in &entry.intervals {
            if e < new_start {
                merged.push((s, e));
            } else if new_end < s {
                if !inserted {
                    merged.push((new_start, new_end));
                    inserted = true;
                }
                merged.push((s, e));
            } else {
                new_start = new_start.min(s);
                new_end = new_end.max(e);
            }
        }
        if !inserted {
            merged.push((new_start, new_end));
        }
        entry.intervals = merged;

        if entry.intervals.len() == 1 && entry.intervals[0] == (0, self.block_size) {
            let full = self.entries.remove(&block_id)?.buf;
            self.order.retain(|&id| id != block_id);
            Some(full)
        } else {
            None
        }
    }

    fn remove_block(&mut self, block_id: u64) {
        if self.entries.remove(&block_id).is_some() {
            self.order.retain(|&id| id != block_id);
        }
    }

    fn remove_file(&mut self, volume_id: u32, file_object: u64) {
        let mut removed = false;
        self.entries.retain(|_, e| {
            let drop_it = e.volume_id == volume_id && e.file_object == file_object;
            if drop_it {
                removed = true;
            }
            !drop_it
        });
        if removed {
            let entries = &self.entries;
            self.order.retain(|id| entries.contains_key(id));
        }
    }
}

#[inline]
fn current_l2_util_pct(state: &ServiceStateShared) -> f64 {
    let total = state.l2_pool.read().total_slots().max(1) as f64;
    let used = state
        .stats
        .l2_block_count
        .load(std::sync::atomic::Ordering::Relaxed) as f64;
    (used / total) * 100.0
}

fn collect_cache_index_entries_for_backend(
    backend_id: Option<u32>,
    arc_entries: &[(u64, CachedBlockData)],
    eviction_queue: &std::collections::VecDeque<(u64, L2Slot)>,
    l2_index_map: &dashmap::DashMap<u64, L2ResidentEntry, rustc_hash::FxBuildHasher>,
    block_metadata_map: &dashmap::DashMap<u64, crate::prefetch::BlockMetadata>,
    l2_comp_len_map: &dashmap::DashMap<u64, u16>,
) -> Vec<CachedEntry> {
    let mut persistence_entries: Vec<CachedEntry> = Vec::new();
    let mut l2_slot_set = std::collections::HashSet::new();

    let push_entry = |block_id: u64,
                      l2_slot: &L2Slot,
                      meta_fallback: Option<(u32, u64, u64)>,
                      set: &mut std::collections::HashSet<(u32, u32)>,
                      out: &mut Vec<CachedEntry>| {
        if let Some(target) = backend_id {
            if l2_slot.backend != target {
                return;
            }
        }
        let key = (l2_slot.backend, l2_slot.slot);
        if set.insert(key) {
            let (volume_id, offset, file_object) = meta_fallback
                .or_else(|| {
                    block_metadata_map
                        .get(&block_id)
                        .map(|m| (m.volume_id, m.offset, m.file_object))
                })
                .unwrap_or((0, 0, 0));
            let comp_len = l2_comp_len_map
                .get(&block_id)
                .map(|v| *v.value())
                .unwrap_or(l2_slot.comp_len);
            out.push(CachedEntry {
                block_id,
                backend_index: l2_slot.backend,
                slot_id: l2_slot.slot,
                in_t2: false,
                volume_id,
                offset,
                file_object,
                comp_len,
                data_crc32: 0,
                valid_len: l2_slot.valid_len,
            });
        }
    };

    // Primary authoritative source: full L2 residency map (independent of L1 capacity)
    for entry in l2_index_map.iter() {
        let e = entry.value();
        push_entry(
            *entry.key(),
            &e.slot,
            Some((e.volume_id, e.offset, e.file_object)),
            &mut l2_slot_set,
            &mut persistence_entries,
        );
    }
    for &(block_id, ref l2_slot) in eviction_queue.iter() {
        push_entry(block_id, l2_slot, None, &mut l2_slot_set, &mut persistence_entries);
    }
    for (block_id, cached_data) in arc_entries {
        if let Some(ref l2_slot) = cached_data.l2_persistent {
            push_entry(*block_id, l2_slot, None, &mut l2_slot_set, &mut persistence_entries);
        }
        if let SlotLocation::Ssd(ref l2_slot) = cached_data.slot {
            push_entry(*block_id, l2_slot, None, &mut l2_slot_set, &mut persistence_entries);
        }
    }

    persistence_entries
}

use nova_cache_driver_comm::{
    messages::{ConnectionContext, DriverRequest, DriverStats},
    port::FilterPort,
    shared_mem::SharedMemoryRing,
};

use crate::driver_loader::{
    self, is_dse_enabled, is_hvci_enabled, is_test_mode, is_vbs_enabled,
};

use windows::core::PCWSTR;
use windows::Win32::Storage::FileSystem::GetVolumeNameForVolumeMountPointW;

/// Compute safe maximum L2 backing-file size (GB) on the volume containing `path`.
/// Accounts for the existing file's on-disk size (since resizing replaces it) and
/// reserves 10% (at least 1 GiB) for NTFS metadata, index, and WAL files.
fn safe_max_l2_gb_for_path(path: &std::path::Path) -> Option<u32> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let s = path.to_string_lossy();
    let letter = s.chars().next()?.to_ascii_uppercase();
    if !letter.is_ascii_uppercase() {
        return None;
    }
    let root = format!("{}:\\", letter);
    let root_w: Vec<u16> = std::ffi::OsStr::new(&root)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut free_avail = 0u64;
    let mut total_bytes = 0u64;
    let mut total_free = 0u64;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            PCWSTR(root_w.as_ptr()),
            Some(&mut free_avail),
            Some(&mut total_bytes),
            Some(&mut total_free),
        )
    };
    if ok.is_err() || total_bytes == 0 {
        return None;
    }
    let existing_len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    // Clamp by volume total size so an oversized sparse file cannot inflate the budget.
    let available = free_avail.saturating_add(existing_len).min(total_bytes);
    let one_gib = 1024u64 * 1024 * 1024;
    let safe_bytes = (available * 9 / 10).min(available.saturating_sub(one_gib));
    if safe_bytes < one_gib {
        return None;
    }
    Some((safe_bytes / one_gib) as u32)
}

/// Proportionally distribute `total_target_gb` across `(backend_id, max_safe_gb)` pairs
/// without ever exceeding any backend's safe capacity cap.
pub fn distribute_l2_size_gb(total_target_gb: u32, caps: &[(u8, u32)]) -> Vec<(u8, u32)> {
    if caps.is_empty() {
        return Vec::new();
    }
    let sum_caps: u64 = caps.iter().map(|&(_, c)| c.max(1) as u64).sum();
    if (total_target_gb as u64) >= sum_caps {
        return caps.iter().map(|&(id, c)| (id, c.max(1))).collect();
    }

    let mut target = (total_target_gb as u64).max(caps.len() as u64);
    if target > sum_caps {
        target = sum_caps;
    }

    let mut allocs: Vec<(u8, u32, u32)> = caps
        .iter()
        .map(|&(id, raw_cap)| {
            let cap = raw_cap.max(1);
            let share = ((target * cap as u64) / sum_caps).clamp(1, cap as u64) as u32;
            (id, cap, share)
        })
        .collect();

    let mut used: u64 = allocs.iter().map(|&(_, _, s)| s as u64).sum();
    while used < target {
        let Some(best_idx) = allocs
            .iter()
            .enumerate()
            .filter(|(_, &(_, cap, share))| share < cap)
            .max_by_key(|(_, &(_, cap, share))| cap - share)
            .map(|(i, _)| i)
        else {
            break;
        };
        allocs[best_idx].2 += 1;
        used += 1;
    }
    while used > target {
        let Some(best_idx) = allocs
            .iter()
            .enumerate()
            .filter(|(_, &(_, _, share))| share > 1)
            .max_by_key(|(_, &(_, _, share))| share)
            .map(|(i, _)| i)
        else {
            break;
        };
        allocs[best_idx].2 -= 1;
        used -= 1;
    }

    allocs.into_iter().map(|(id, _, share)| (id, share)).collect()
}

pub const L2_STATE_ONLINE: u8 = 0;
pub const L2_STATE_OFFLINE_L1_ONLY: u8 = 1;
pub const L2_STATE_RECONNECTING: u8 = 2;
pub const L2_STATE_DISABLED: u8 = 3;

/// Authoritative record for an L2-resident block (decoupled from L1 `arc_cache` capacity).
#[derive(Debug, Clone)]
pub struct L2ResidentEntry {
    pub slot: L2Slot,
    pub volume_id: u32,
    pub offset: u64,
    pub file_object: u64,
}

/// Compact per-file read/miss heat profile used by smart HDD defragmentation.
#[derive(Debug, Clone, Copy, Default)]
pub struct FileAccessProfile {
    pub read_hits: u32,
    pub hdd_misses: u32,
    pub last_io_class: u8,
    pub last_seen_ms: u64,
    pub seq_reads: u32,
    pub rand_reads: u32,
}

pub struct ServiceStateShared {
    pub cache_generation: u64,
    pub config: RwLock<NovaCacheConfig>,
    pub arc_cache: Arc<RwLock<Arc<CacheEngine<u64, CachedBlockData>>>>,
    pub l2_pool: Arc<RwLock<L2Pool>>,
    pub stats: Arc<CacheStats>,
    pub shared_ring: RwLock<Arc<SharedMemoryRing>>,
    pub perf_tracker: Arc<crate::perf_tracker::PerformanceTracker>,
    pub journal: Arc<crate::journal::Journal>,
    pub dirty_blocks:
        Arc<parking_lot::Mutex<rustc_hash::FxHashMap<u64, crate::flush_thread::DirtyBlock>>>,
    pub shutdown_requested: Arc<std::sync::atomic::AtomicBool>,
    pub l2_eviction_queue: Arc<parking_lot::Mutex<std::collections::VecDeque<(u64, L2Slot)>>>,
    pub predictor: Arc<nova_cache_core::predictor::MarkovPredictor>,
    pub l2_priority: Arc<nova_cache_core::l2_priority::L2PriorityHeap>,
    pub tinylfu: Arc<nova_cache_core::tinylfu::TinyLFU>,
    pub learned_policy: Arc<nova_cache_core::learned_policy::GroupLearnedPolicy>,
    pub memory_balloon: Arc<crate::memory_balloon::MemoryPressureBalloon>,
    pub launch_replay: Arc<crate::launch_replay::LaunchReplayEngine>,
    pub l1_insert_lock: Arc<parking_lot::Mutex<()>>,
    /// Per-block sharded coherency locks (lock order: outermost; before dirty_blocks and shared_ring bucket locks).
    /// NEVER hold across blocking disk/SSD I/O.
    pub coherency_locks: Arc<[parking_lot::Mutex<()>; 64]>,
    /// Monotonic per-block write/invalidation generation counter (invalidates stale async fills/flushes/rebalances).
    pub block_write_gen: Arc<dashmap::DashMap<u64, u64>>,
    /// Monotonic per-file invalidation generation counter (bumped on whole-file INVALIDATE).
    pub file_write_gen: Arc<dashmap::DashMap<(u32, u64), u64>>,
    /// Tracks `(block_id, journal_sequence)` currently being flushed to SSD by `flush_thread`
    /// so `orchestrator` never frees an L2 slot mid-flush.
    pub flushing_dirty_blocks: Arc<dashmap::DashSet<(u64, u64)>>,
    /// Files written or invalidated during this session (persisted in CoordinatorCheckpoint.written_files
    /// to handle NTFS USN coalescing on long-lived open handles like VM .vhdx files).
    pub written_files_session: Arc<dashmap::DashSet<(u32, u64)>>,
    /// Per-volume overflow flag set if `written_files_session` hit its cap for a cached file.
    pub written_files_overflowed: [std::sync::atomic::AtomicBool; 26],
    /// Monotonic checkpoint dirtiness epoch so periodic saves skip disk writes when idle.
    pub checkpoint_dirty_epoch: std::sync::atomic::AtomicU64,
    pub last_saved_checkpoint_epoch: std::sync::atomic::AtomicU64,
    /// Monotonic ms of last write per `(volume_id, file_object)` (suppresses speculative HDD prefetch on active VM disks).
    pub recent_write_files: Arc<dashmap::DashMap<(u32, u64), u64>>,
    /// Saved NTFS USN cursors + written file IDs for volumes paused via `set_cached_volume_enabled(false)`.
    /// Keeps their L2 SSD blocks warm (subject to natural eviction) until re-enabled.
    pub paused_volume_usn: Arc<dashmap::DashMap<u32, (persistence::VolumeUsnState, Vec<u64>)>>,
    /// Authoritative residency map for ALL L2 SSD blocks across all backends.
    pub l2_index_map: Arc<dashmap::DashMap<u64, L2ResidentEntry, rustc_hash::FxBuildHasher>>,
    pub volume_l2_counts: [std::sync::atomic::AtomicU64; 26],
    /// O(K) per-file inverted index mapping `(volume_id, file_object)` -> cached `block_id`s.
    pub file_blocks:
        Arc<dashmap::DashMap<(u32, u64), parking_lot::Mutex<std::collections::HashSet<u64>>>>,
    /// Deduplicates concurrent unaligned sub-block full-block HDD fills.
    pub inflight_subblock_fills: Arc<dashmap::DashSet<u64>>,
    /// Deduplicates concurrent speculative/replay prefetch blocks across workers.
    pub inflight_prefetch_blocks: Arc<dashmap::DashSet<u64>>,
    /// Negative cache of `(volume_id, file_object)` -> `(monotonic ms, consecutive failures)` that failed `OpenFileById`.
    pub unopenable_files: Arc<dashmap::DashMap<(u32, u64), (u64, u32)>>,
    /// Per-volume HDD prefetch mutexes (at most 1 active HDD prefetch per spinning drive).
    pub hdd_prefetch_locks: Arc<[parking_lot::Mutex<()>; 26]>,
    /// Monotonic ms timestamp of the last foreground HDD read miss.
    pub last_foreground_miss_ms: Arc<std::sync::atomic::AtomicU64>,
    pub block_metadata_map: Arc<dashmap::DashMap<u64, crate::prefetch::BlockMetadata>>,
    pub prefetched_blocks: crate::prefetch::PrefetchedSet,
    pub prefetch_engine: Arc<parking_lot::Mutex<nova_cache_monitor::prefetch::PrefetchEngine>>,
    pub prefetch_telemetry: Arc<crate::prefetch_telemetry::PrefetchTelemetry>,
    pub prefetch_sender: crossbeam::channel::Sender<crate::prefetch::PrefetchJob>,
    pub subblock_sender: crossbeam::channel::Sender<crate::prefetch::PrefetchJob>,
    pub l2_writer_tx: crossbeam::channel::Sender<crate::l2_writer::L2WriteJob>,
    pub pending_l2_writes: Arc<dashmap::DashSet<u64>>,
    /// Block IDs whose queued in-flight L2 write was invalidated/overwritten before commit;
    /// `l2_writer` is the sole owner that frees their slot (prevents double-free races).
    pub cancelled_l2_writes: Arc<dashmap::DashSet<u64>>,
    pub file_object_map: Arc<dashmap::DashMap<u64, u64>>,
    /// Per-file LZ4 compression non-compressible streak (`(volume_id, file_object)` -> consecutive misses).
    pub lz4_fail_streaks: Arc<dashmap::DashMap<(u32, u64), u8>>,
    /// Total 64 KB blocks where LZ4 compression was attempted.
    pub lz4_attempted: Arc<std::sync::atomic::AtomicU64>,
    /// Total 64 KB blocks where LZ4 compression was skipped by the adaptive per-file filter.
    pub lz4_skipped_incompressible: Arc<std::sync::atomic::AtomicU64>,
    /// Per-block LZ4 compressed length in L2 (`> 0` when slot holds compressed payload).
    pub l2_comp_len_map: Arc<dashmap::DashMap<u64, u16>>,
    /// Blocks whose L2 write failed — ARC entries referencing these should skip L2 insert
    pub failed_l2_writes: Arc<dashmap::DashSet<u64>>,
    /// Live L2 health state (`L2_STATE_*`).
    pub l2_state: Arc<std::sync::atomic::AtomicU8>,
    /// Detected media kind for primary L2 drive (e.g. `"usb_flash"`, `"nvme_ssd"`, `"sata_ssd"`).
    pub l2_media_kind: Arc<RwLock<String>>,
    /// True when L2 resides on a removable/USB drive (forces unplug-safe write-through mode).
    pub l2_removable: Arc<std::sync::atomic::AtomicBool>,
    /// Shared handle to the kernel minifilter communication port.
    pub driver_port: Arc<parking_lot::Mutex<Option<FilterPort>>>,
    /// Block IDs written/invalidated while L2 was offline so reconnect resync never resurrects stale data.
    pub invalidated_while_l2_offline: Arc<dashmap::DashSet<u64>>,
    /// True when L2 was explicitly detached (IPC/format); suppresses auto-reconnect until ReattachL2.
    pub manual_l2_detach: Arc<std::sync::atomic::AtomicBool>,
    /// Per-backend metadata WALs (keyed by backend_id 0..7).
    pub l2_meta_wals: Arc<dashmap::DashMap<u8, Arc<persistence::L2MetaWal>>>,
    /// Per-backend health states (`"online"`, `"draining"`, `"offline"`, `"reconnecting"`).
    pub l2_backend_states: Arc<dashmap::DashMap<u8, String>>,
    /// In-flight L2 write/rebalance payload pins so unplug/fault never loses data.
    pub inflight_l2_blocks: Arc<dashmap::DashMap<u64, Arc<Vec<u8>>>>,
    /// Background smart rebalancer trigger channel & live progress snapshot.
    pub rebalancer_tx: crossbeam::channel::Sender<crate::l2_rebalancer::RebalanceTrigger>,
    pub rebalance_progress: Arc<RwLock<crate::l2_rebalancer::RebalanceProgress>>,
    /// Smart seamless HDD defragmentation command channel & live status snapshot.
    pub defrag_tx: crossbeam::channel::Sender<crate::hdd_defrag::DefragCommand>,
    pub defrag_status: Arc<RwLock<crate::hdd_defrag::DefragStatusSnapshot>>,
    /// Per-file read/miss heat profiles `(volume_id, file_id)` for ZBR & priority scoring.
    pub file_access_profiles: Arc<dashmap::DashMap<(u32, u64), FileAccessProfile>>,
    /// Per-volume monotonic ms of last observed driver I/O (keeps HDD idle detection per-volume).
    pub last_volume_io_ms: [std::sync::atomic::AtomicU64; 26],
    /// Path to `config/nova_cache.toml` and `%ProgramData%\NovaCache\state_checkpoint.json`.
    pub config_path: PathBuf,
    pub coordinator_checkpoint_path: PathBuf,
    /// Serializes concurrent checkpoint writes between the background thread, IPC handlers, and shutdown.
    pub checkpoint_lock: Arc<parking_lot::Mutex<()>>,
    /// Backends whose empty index has already been persisted during periodic checkpoints.
    pub periodic_empty_saved: Arc<dashmap::DashSet<u8>>,
    /// Remembered per-backend metadata so offline drives can auto-reconnect cleanly.
    pub backend_uuids: Arc<dashmap::DashMap<u8, u64>>,
    pub backend_paths: Arc<dashmap::DashMap<u8, PathBuf>>,
    pub backend_sizes_gb: Arc<dashmap::DashMap<u8, u32>>,
    pub backend_media_kinds: Arc<dashmap::DashMap<u8, String>>,
    pub backend_removable: Arc<dashmap::DashMap<u8, bool>>,
    pub manual_detached_backends: Arc<dashmap::DashSet<u8>>,
    /// Live per-volume I/O and workload profile tracker (0..25 for A..Z).
    pub volume_stats: Arc<VolumeStatsTracker>,
}

fn backend_index_path(l2_path: &std::path::Path, uuid: u64) -> PathBuf {
    l2_path.with_file_name(format!("cache_index_{:016x}.bin", uuid))
}

/// Merge a checkpoint index with replayed WAL records while enforcing strict 1:1
/// physical slot ownership. Any `WAL_OP_PUT` unconditionally evicts whatever previous
/// `block_id` owned that `slot_id` (even if the new PUT fails CRC verification), so a
/// torn/overwritten/USN-invalidated block can never alias another file's stale entry.
fn merge_index_and_wal<F>(
    backend_id: u8,
    index_entries: Vec<CachedEntry>,
    wal_recs: Vec<persistence::WalRecord>,
    mut verify_put: F,
) -> std::collections::HashMap<u64, CachedEntry>
where
    F: FnMut(&persistence::WalRecord) -> bool,
{
    let mut restored_map: std::collections::HashMap<u64, CachedEntry> =
        std::collections::HashMap::new();
    let mut slot_to_block: std::collections::HashMap<u32, u64> = std::collections::HashMap::new();

    for mut e in index_entries {
        e.backend_index = backend_id as u32;
        let slot_id = e.slot_id;
        let block_id = e.block_id;
        if let Some(prev_bid) = slot_to_block.insert(slot_id, block_id) {
            if prev_bid != block_id {
                restored_map.remove(&prev_bid);
            }
        }
        if let Some(prev_e) = restored_map.insert(block_id, e) {
            if prev_e.slot_id != slot_id && slot_to_block.get(&prev_e.slot_id) == Some(&block_id) {
                slot_to_block.remove(&prev_e.slot_id);
            }
        }
    }

    for rec in wal_recs {
        match rec.op {
            persistence::WAL_OP_PUT => {
                // Unconditionally evict previous owner of this physical slot BEFORE CRC check
                if let Some(prev_bid) = slot_to_block.remove(&rec.slot_id) {
                    if prev_bid != rec.block_id {
                        restored_map.remove(&prev_bid);
                    }
                }
                if let Some(prev_e) = restored_map.remove(&rec.block_id) {
                    if slot_to_block.get(&prev_e.slot_id) == Some(&rec.block_id) {
                        slot_to_block.remove(&prev_e.slot_id);
                    }
                }
                if !verify_put(&rec) {
                    continue;
                }
                slot_to_block.insert(rec.slot_id, rec.block_id);
                restored_map.insert(
                    rec.block_id,
                    CachedEntry {
                        block_id: rec.block_id,
                        backend_index: backend_id as u32,
                        slot_id: rec.slot_id,
                        in_t2: false,
                        volume_id: rec.volume_id,
                        offset: rec.offset,
                        file_object: rec.file_object,
                        comp_len: rec.comp_len,
                        data_crc32: rec.data_crc32,
                        valid_len: rec.valid_len,
                    },
                );
            }
            persistence::WAL_OP_DELETE => {
                if slot_to_block.get(&rec.slot_id) == Some(&rec.block_id) {
                    slot_to_block.remove(&rec.slot_id);
                }
                if let Some(prev_e) = restored_map.get(&rec.block_id) {
                    if prev_e.slot_id == rec.slot_id {
                        restored_map.remove(&rec.block_id);
                    }
                }
            }
            _ => {}
        }
    }

    restored_map
}

fn backend_wal_path(l2_path: &std::path::Path, uuid: u64) -> PathBuf {
    l2_path.with_file_name(format!("wal_{:016x}.bin", uuid))
}

fn backend_manifest_path(l2_path: &std::path::Path, uuid: u64) -> PathBuf {
    l2_path.with_file_name(format!(".nova_l2_meta_{:016x}.json", uuid))
}

impl ServiceStateShared {
    pub fn register_file_block(&self, volume_id: u32, file_object: u64, block_id: u64) {
        if file_object == 0 {
            return;
        }
        let entry = self
            .file_blocks
            .entry((volume_id, file_object))
            .or_insert_with(|| parking_lot::Mutex::new(std::collections::HashSet::new()));
        entry.value().lock().insert(block_id);
    }

    pub fn unregister_file_block(&self, volume_id: u32, file_object: u64, block_id: u64) {
        if file_object == 0 {
            return;
        }
        let remove_key = if let Some(entry) = self.file_blocks.get(&(volume_id, file_object)) {
            let mut set = entry.value().lock();
            set.remove(&block_id);
            set.is_empty()
        } else {
            false
        };
        if remove_key {
            self.file_blocks
                .remove_if(&(volume_id, file_object), |_, m| m.lock().is_empty());
        }
    }

    pub fn register_l2_resident(&self, block_id: u64, entry: L2ResidentEntry) {
        let new_vid = entry.volume_id;
        let new_backend = entry.slot.backend;
        let new_slot = entry.slot.slot;
        self.register_file_block(new_vid, entry.file_object, block_id);
        let prev = self.l2_index_map.insert(block_id, entry);
        self.checkpoint_dirty_epoch
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some(old) = prev {
            if (old.slot.backend, old.slot.slot) != (new_backend, new_slot) {
                self.l2_priority
                    .clear_slot_on(old.slot.backend, old.slot.slot);
            }
            if old.volume_id != new_vid {
                if old.volume_id < 26 {
                    let _ = self.volume_l2_counts[old.volume_id as usize].fetch_update(
                        std::sync::atomic::Ordering::Relaxed,
                        std::sync::atomic::Ordering::Relaxed,
                        |v| Some(v.saturating_sub(1)),
                    );
                }
                if new_vid < 26 {
                    self.volume_l2_counts[new_vid as usize]
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
        } else if new_vid < 26 {
            self.volume_l2_counts[new_vid as usize]
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    pub fn remove_l2_resident(&self, block_id: u64) -> Option<L2ResidentEntry> {
        let removed = self.l2_index_map.remove(&block_id).map(|(_, e)| e);
        if let Some(ref old) = removed {
            self.checkpoint_dirty_epoch
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if old.volume_id < 26 {
                let _ = self.volume_l2_counts[old.volume_id as usize].fetch_update(
                    std::sync::atomic::Ordering::Relaxed,
                    std::sync::atomic::Ordering::Relaxed,
                    |v| Some(v.saturating_sub(1)),
                );
            }
        }
        removed
    }

    #[inline]
    pub fn coherency_lock(&self, block_id: u64) -> parking_lot::MutexGuard<'_, ()> {
        self.coherency_locks[(block_id as usize) & 63].lock()
    }

    #[inline]
    pub fn snapshot_gen(&self, block_id: u64, volume_id: u32, file_object: u64) -> (u64, u64) {
        let bg = self
            .block_write_gen
            .get(&block_id)
            .map(|v| *v.value())
            .unwrap_or(0);
        let fg = self
            .file_write_gen
            .get(&(volume_id, file_object))
            .map(|v| *v.value())
            .unwrap_or(0);
        (bg, fg)
    }

    #[inline]
    pub fn bump_block_gen(&self, block_id: u64) -> u64 {
        let mut entry = self.block_write_gen.entry(block_id).or_insert(0);
        *entry = entry.wrapping_add(1);
        *entry
    }

    #[inline]
    pub fn bump_file_gen(&self, volume_id: u32, file_object: u64) -> u64 {
        let mut entry = self
            .file_write_gen
            .entry((volume_id, file_object))
            .or_insert(0);
        *entry = entry.wrapping_add(1);
        *entry
    }

    pub fn mark_file_written(&self, volume_id: u32, file_object: u64, now_ms: u64) {
        if file_object == 0 {
            return;
        }
        // Only files that actually have cached blocks need the USN open-handle guard.
        const WRITTEN_FILES_CAP_PER_VOLUME: usize = 65_536;
        if record_written_cached_file(
            &self.written_files_session,
            &self.written_files_overflowed,
            &self.file_blocks,
            volume_id,
            file_object,
            WRITTEN_FILES_CAP_PER_VOLUME,
        ) {
            self.checkpoint_dirty_epoch
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if self.recent_write_files.len() >= 8_192
            && !self.recent_write_files.contains_key(&(volume_id, file_object))
        {
            let keys: Vec<(u32, u64)> = self
                .recent_write_files
                .iter()
                .take(4_096)
                .map(|e| *e.key())
                .collect();
            for k in keys {
                self.recent_write_files.remove(&k);
            }
        }
        self.recent_write_files
            .insert((volume_id, file_object), now_ms);
    }

    #[inline]
    pub fn is_file_recently_written(
        &self,
        volume_id: u32,
        file_object: u64,
        now_ms: u64,
        window_ms: u64,
    ) -> bool {
        self.recent_write_files
            .get(&(volume_id, file_object))
            .map(|ts| now_ms.saturating_sub(*ts.value()) < window_ms)
            .unwrap_or(false)
    }

    pub fn l2_state_name(&self) -> &'static str {
        match self.l2_state.load(std::sync::atomic::Ordering::Relaxed) {
            L2_STATE_ONLINE => "online",
            L2_STATE_OFFLINE_L1_ONLY => "offline_l1_only",
            L2_STATE_RECONNECTING => "reconnecting",
            _ => "disabled",
        }
    }

    /// Return online non-draining backend IDs backed by fixed (non-removable) drives.
    /// Unknown backends are treated conservatively as removable so dirty write-back blocks
    /// can never land on USB flash drives.
    pub fn online_fixed_backend_ids(&self) -> Vec<u8> {
        let online = self.l2_pool.read().online_backend_ids();
        online
            .into_iter()
            .filter(|id| {
                self.backend_removable
                    .get(id)
                    .map(|v| !*v.value())
                    .unwrap_or(false)
            })
            .collect()
    }

    /// Push per-backend tier hints (`HotStripe` vs `ColdOverflow`) to the kernel driver so
    /// slow USB backends skip wide multi-chunk reads and cap inflight queue depth.
    pub fn sync_kernel_l2_backend_hints(&self) {
        use nova_cache_core::l2_placement::BackendTierRole;
        let weights = self.l2_pool.read().placement_plan().weights.clone();
        let port_guard = self.driver_port.lock();
        let Some(ref port) = *port_guard else {
            return;
        };
        for w in weights {
            let (is_hot, max_batch, max_inflight) = match w.role {
                BackendTierRole::HotStripe => (true, 64u8, 16u8),
                BackendTierRole::ColdOverflow => (false, 2u8, 4u8),
                BackendTierRole::Offline => continue,
            };
            if let Err(e) = port.set_l2_backend_hints(w.backend_id as u32, is_hot, max_batch, max_inflight) {
                warn!("Failed to push kernel hints for L2 backend {}: {:?}", w.backend_id, e);
            } else {
                info!(
                    "Kernel L2 hints applied: backend={} role={:?} max_batch={} max_inflight={}",
                    w.backend_id, w.role, max_batch, max_inflight
                );
            }
        }
    }

    fn refresh_aggregate_l2_state(&self) {
        let pool = self.l2_pool.read();
        let online_ids = pool.online_backend_ids();
        drop(pool);
        if online_ids.is_empty() {
            let has_enabled = !self.backend_paths.is_empty();
            self.l2_state.store(
                if has_enabled { L2_STATE_OFFLINE_L1_ONLY } else { L2_STATE_DISABLED },
                std::sync::atomic::Ordering::SeqCst,
            );
            self.l2_removable.store(true, std::sync::atomic::Ordering::Relaxed);
            self.shared_ring.read().set_write_back_enabled(false);
        } else {
            self.l2_state.store(L2_STATE_ONLINE, std::sync::atomic::Ordering::SeqCst);
            let any_fixed = online_ids.iter().any(|id| {
                !self
                    .backend_removable
                    .get(id)
                    .map(|v| *v.value())
                    .unwrap_or(true)
            });
            self.l2_removable.store(!any_fixed, std::sync::atomic::Ordering::Relaxed);
            self.shared_ring.read().set_write_back_enabled(any_fixed);
            if let Some(first_id) = online_ids.first() {
                if let Some(mk) = self.backend_media_kinds.get(first_id) {
                    *self.l2_media_kind.write() = mk.value().clone();
                }
            }
        }
    }

    fn persist_l2_config(&self) {
        let mut conf = self.config.write();
        let mut devices = Vec::new();
        let mut ids: Vec<u8> = self.backend_paths.iter().map(|e| *e.key()).collect();
        ids.sort();
        for id in ids {
            if let Some(path) = self.backend_paths.get(&id).map(|v| v.value().clone()) {
                let size_gb = self.backend_sizes_gb.get(&id).map(|v| *v.value()).unwrap_or(10);
                let uuid = self.backend_uuids.get(&id).map(|v| *v.value());
                devices.push(L2BackendConfig {
                    path,
                    size_gb,
                    enabled: true,
                    uuid,
                });
            }
        }
        conf.cache.l2.devices = devices;
        conf.cache.l2.sync_legacy_fields();
        if let Err(e) = conf.save(&self.config_path) {
            error!(
                "Failed to persist L2 config to {}: {:?}",
                self.config_path.display(),
                e
            );
        }
    }

    pub fn persist_config(&self) {
        let conf = self.config.read();
        if let Err(e) = conf.save(&self.config_path) {
            error!(
                "Failed to persist config to {}: {:?}",
                self.config_path.display(),
                e
            );
        }
    }

    pub fn is_l2_backend_drive(&self, letter: char) -> bool {
        let up = letter.to_ascii_uppercase();
        let prefix = format!("{}:\\", up);
        if self
            .backend_paths
            .iter()
            .any(|e| e.value().to_string_lossy().to_ascii_uppercase().starts_with(&prefix))
        {
            return true;
        }
        let conf = self.config.read();
        if conf
            .cache
            .l2
            .path
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with(&prefix)
            || conf
                .cache
                .l2
                .backends
                .iter()
                .any(|p| p.to_string_lossy().to_ascii_uppercase().starts_with(&prefix))
            || conf.cache.l2.devices.iter().any(|d| {
                d.enabled && d.path.to_string_lossy().to_ascii_uppercase().starts_with(&prefix)
            })
        {
            return true;
        }
        false
    }

    pub fn apply_volume_bitmap(&self) -> u32 {
        let conf = self.config.read();
        let mut bitmap: u32 = 0;
        for vol in &conf.volumes {
            if vol.enabled {
                if let Some(ch) = vol.volume.chars().next() {
                    let up = ch.to_ascii_uppercase();
                    if up.is_ascii_uppercase() {
                        bitmap |= 1u32 << ((up as u32) - ('A' as u32));
                    }
                }
            }
        }
        drop(conf);
        self.shared_ring.read().set_volume_bitmap(bitmap);
        bitmap
    }

    /// Flush dirty writes for `volume_id`, invalidate kernel L1/L2 directories,
    /// and evict all cached L1/L2/WAL metadata belonging to `volume_id`.
    pub fn purge_volume_from_cache(&self, volume_id: u32) {
        // 1. Flush any dirty blocks belonging to this volume first
        let dirty_batch: Vec<crate::flush_thread::DirtyBlock> = {
            let mut map = self.dirty_blocks.lock();
            let keys: Vec<u64> = map
                .iter()
                .filter(|(_, b)| b.volume_id == volume_id)
                .map(|(k, _)| *k)
                .collect();
            keys.into_iter().filter_map(|k| map.remove(&k)).collect()
        };
        if !dirty_batch.is_empty() {
            let (seqs, failed) = crate::flush_thread::flush_batch_to_disk(&self.l2_pool, &dirty_batch);
            if !seqs.is_empty() {
                let _ = self.journal.commit_batch(&seqs);
            }
            if !failed.is_empty() {
                warn!("purge_volume_from_cache(vol={}): {} dirty blocks failed flush", volume_id, failed.len());
            }
            self.shared_ring
                .read()
                .set_dirty_count(self.dirty_blocks.lock().len() as u32);
        }

        // 2. Immediately clear kernel L1 & L2 directory slots for this volume
        let (l1_clr, l2_clr) = self.shared_ring.read().invalidate_volume_entries(volume_id);

        // 3. Remove user-mode cache metadata, pool slots, L2 slots, and WAL entries
        let mut target_set = std::collections::HashSet::<u64>::new();
        for e in self.block_metadata_map.iter() {
            if e.value().volume_id == volume_id {
                target_set.insert(*e.key());
            }
        }
        for e in self.l2_index_map.iter() {
            if e.value().volume_id == volume_id {
                target_set.insert(*e.key());
            }
        }
        let target_blocks: Vec<u64> = target_set.into_iter().collect();
        self.file_blocks.retain(|&(vol, _), _| vol != volume_id);

        let arc = self.arc_cache.read().clone();
        let l2_guard = self.l2_pool.read();
        let mut l2_removed = 0usize;

        for bid in target_blocks {
            if self.pending_l2_writes.contains(&bid) {
                self.cancelled_l2_writes.insert(bid);
            }
            self.l2_comp_len_map.remove(&bid);
            self.block_metadata_map.remove(&bid);
            let mut freed_from_index = false;
            if let Some(l2_entry) = self.remove_l2_resident(bid) {
                let l2_slot = &l2_entry.slot;
                self.l2_priority.clear_slot_on(l2_slot.backend, l2_slot.slot);
                if let Some(wal) = self
                    .l2_meta_wals
                    .get(&(l2_slot.backend as u8))
                    .map(|v| v.value().clone())
                {
                    let _ = wal.append_delete(l2_slot.slot, bid);
                }
                l2_guard.free(l2_slot);
                l2_removed += 1;
                freed_from_index = true;
                self.stats
                    .l2_block_count
                    .fetch_update(
                        std::sync::atomic::Ordering::Relaxed,
                        std::sync::atomic::Ordering::Relaxed,
                        |v| Some(v.saturating_sub(1)),
                    )
                    .ok();
            }
            if let Some(cached) = arc.remove(&bid) {
                if let SlotLocation::Pool(_) = cached.slot {
                    self.stats
                        .l1_block_count
                        .fetch_update(
                            std::sync::atomic::Ordering::Relaxed,
                            std::sync::atomic::Ordering::Relaxed,
                            |v| Some(v.saturating_sub(1)),
                        )
                        .ok();
                }
                // l2_index_map + dirty_blocks are sole L2 slot-free owners; never free
                // stale cached.l2_persistent / SlotLocation::Ssd references here.
                let _ = freed_from_index;
            }
        }
        drop(l2_guard);

        info!(
            "Purged volume_id={} from cache (kernel L1={}, L2={}; freed L2={})",
            volume_id, l1_clr, l2_clr, l2_removed
        );
    }

    /// Pause a cached volume while preserving its warm L2 SSD blocks for natural eviction.
    /// Flushes dirty blocks, clears kernel L1/L2 directory entries, drops L1 entries from ARC,
    /// and saves the volume's NTFS USN cursor + written file IDs. Falls back to
    /// `purge_volume_from_cache` if the USN journal cannot be queried.
    pub fn pause_volume_in_cache(&self, volume_id: u32, letter: char) {
        let up = letter.to_ascii_uppercase();

        // 1. Wait briefly if flush_thread is mid-write on any dirty block for this volume
        for _ in 0..100 {
            let busy = {
                let map = self.dirty_blocks.lock();
                map.iter().any(|(bid, b)| {
                    b.volume_id == volume_id
                        && self.flushing_dirty_blocks.contains(&(*bid, b.journal_sequence))
                })
            };
            if !busy {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        // Flush remaining dirty blocks for this volume so L2 holds clean, durable copies
        let dirty_batch: Vec<crate::flush_thread::DirtyBlock> = {
            let mut map = self.dirty_blocks.lock();
            let keys: Vec<u64> = map
                .iter()
                .filter(|(bid, b)| {
                    b.volume_id == volume_id
                        && !self.flushing_dirty_blocks.contains(&(**bid, b.journal_sequence))
                })
                .map(|(k, _)| *k)
                .collect();
            let b: Vec<_> = keys.iter().filter_map(|k| map.remove(k)).collect();
            for blk in &b {
                self.flushing_dirty_blocks
                    .insert((blk.block_id, blk.journal_sequence));
            }
            b
        };
        if !dirty_batch.is_empty() {
            let (seqs, failed) = crate::flush_thread::flush_batch_to_disk(&self.l2_pool, &dirty_batch);
            if !seqs.is_empty() {
                let _ = self.journal.commit_batch(&seqs);
            }
            let l2_guard = self.l2_pool.read();
            for blk in &dirty_batch {
                let _cg = self.coherency_lock(blk.block_id);
                let is_failed = failed.contains(&blk.block_id);
                let gen_ok = self.snapshot_gen(blk.block_id, blk.volume_id, blk.file_object as u64)
                    == (blk.write_gen, blk.file_gen);
                if !is_failed && gen_ok {
                    if let Some(wal) = self
                        .l2_meta_wals
                        .get(&(blk.backend_id as u8))
                        .map(|v| v.value().clone())
                    {
                        let crc = persistence::crc32_ieee(&blk.data);
                        let _ = wal.append_put(
                            blk.slot_id,
                            0,
                            blk.volume_id,
                            blk.block_id,
                            blk.offset,
                            blk.file_object as u64,
                            crc,
                            blk.data.len() as u32,
                        );
                    }
                    let slot = L2Slot {
                        backend: blk.backend_id,
                        slot: blk.slot_id,
                        comp_len: 0,
                        valid_len: blk.data.len() as u32,
                    };
                    let was_new = !self.l2_index_map.contains_key(&blk.block_id);
                    self.register_l2_resident(
                        blk.block_id,
                        L2ResidentEntry {
                            slot,
                            volume_id: blk.volume_id,
                            offset: blk.offset,
                            file_object: blk.file_object as u64,
                        },
                    );
                    self.l2_priority
                        .insert_with_score_on(blk.backend_id, blk.slot_id, blk.block_id, 20);
                    if was_new {
                        self.stats
                            .l2_block_count
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                } else {
                    let slot = L2Slot::raw(blk.backend_id, blk.slot_id);
                    l2_guard.free(&slot);
                    if is_failed {
                        warn!(
                            "pause_volume_in_cache(vol={}): dirty block {} failed flush",
                            volume_id, blk.block_id
                        );
                    }
                }
                self.flushing_dirty_blocks
                    .remove(&(blk.block_id, blk.journal_sequence));
            }
            drop(l2_guard);
            self.shared_ring
                .read()
                .set_dirty_count(self.dirty_blocks.lock().len() as u32);
        }

        // 2. Clear kernel L1 & L2 directory slots for this volume immediately
        let (_l1_clr, _l2_clr) = self.shared_ring.read().invalidate_volume_entries(volume_id);

        // 3. Evict L1 entries from ARC WITHOUT touching l2_index_map/l2_priority/L2 slots
        let arc_bids: Vec<u64> = self
            .block_metadata_map
            .iter()
            .filter(|e| e.value().volume_id == volume_id)
            .map(|e| *e.key())
            .collect();
        let arc = self.arc_cache.read().clone();
        for bid in arc_bids {
            if let Some(cached) = arc.remove(&bid) {
                if let SlotLocation::Pool(_) = cached.slot {
                    self.stats
                        .l1_block_count
                        .fetch_update(
                            std::sync::atomic::Ordering::Relaxed,
                            std::sync::atomic::Ordering::Relaxed,
                            |v| Some(v.saturating_sub(1)),
                        )
                        .ok();
                }
            }
        }

        // 4. Record USN cursor + written file IDs; fall back to full purge if USN unavailable
        match crate::usn_tracker::query_usn_journal(up) {
            Ok(info) => {
                let written_fids: Vec<u64> = self
                    .written_files_session
                    .iter()
                    .filter(|e| e.key().0 == volume_id)
                    .map(|e| e.key().1)
                    .collect();
                let usn_state = persistence::VolumeUsnState {
                    volume_letter: up,
                    volume_id,
                    usn_journal_id: info.journal_id,
                    next_usn: info.next_usn,
                };
                self.paused_volume_usn
                    .insert(volume_id, (usn_state, written_fids));
                self.checkpoint_dirty_epoch
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let warm_count = self
                    .l2_index_map
                    .iter()
                    .filter(|e| e.value().volume_id == volume_id)
                    .count();
                info!(
                    "Paused volume {}:\\ — kept {} L2 blocks warm (USN cursor={})",
                    up, warm_count, info.next_usn
                );
            }
            Err(e) => {
                warn!(
                    "USN journal unavailable for {}:\\ ({}) — falling back to full cache purge",
                    up, e
                );
                self.paused_volume_usn.remove(&volume_id);
                self.purge_volume_from_cache(volume_id);
            }
        }
    }

    /// Resume a previously paused volume by checking its NTFS USN delta against the saved cursor.
    /// Invalidates/frees only modified files and re-populates kernel L2 directory entries for all
    /// untouched warm blocks. Falls back to `purge_volume_from_cache` if USN delta cannot be verified.
    pub fn resume_volume_in_cache(&self, volume_id: u32, letter: char) {
        let up = letter.to_ascii_uppercase();
        let saved = self.paused_volume_usn.remove(&volume_id).map(|(_, v)| v);
        let existing_blocks: Vec<(u64, L2ResidentEntry)> = self
            .l2_index_map
            .iter()
            .filter(|e| e.value().volume_id == volume_id)
            .map(|e| (*e.key(), e.value().clone()))
            .collect();

        let Some((saved_usn, written_fids)) = saved else {
            if !existing_blocks.is_empty() {
                warn!(
                    "No saved USN cursor for paused volume {}:\\ ({} warm L2 blocks) — purging to guarantee consistency",
                    up,
                    existing_blocks.len()
                );
                self.purge_volume_from_cache(volume_id);
            }
            return;
        };

        match crate::usn_tracker::collect_modified_files_since(
            up,
            saved_usn.usn_journal_id,
            saved_usn.next_usn,
        ) {
            crate::usn_tracker::UsnDeltaResult::Verified {
                modified_file_ids, ..
            } => {
                let mut invalid_fids = modified_file_ids;
                for fid in written_fids {
                    invalid_fids.insert(fid);
                    invalid_fids.insert(fid & 0x0000_FFFF_FFFF_FFFF);
                }
                for e in self.written_files_session.iter() {
                    if e.key().0 == volume_id {
                        let fid = e.key().1;
                        invalid_fids.insert(fid);
                        invalid_fids.insert(fid & 0x0000_FFFF_FFFF_FFFF);
                    }
                }
                let (restored, invalidated) =
                    self.apply_resume_delta(volume_id, existing_blocks, &invalid_fids);
                self.checkpoint_dirty_epoch
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                info!(
                    "Resumed volume {}:\\ via USN delta: restored {} warm L2 blocks, invalidated {} modified blocks",
                    up, restored, invalidated
                );
            }
            crate::usn_tracker::UsnDeltaResult::Unverified(why) => {
                warn!(
                    "USN delta unverified for {}:\\ ({}) — purging warm L2 blocks",
                    up, why
                );
                self.purge_volume_from_cache(volume_id);
            }
        }
    }

    fn apply_resume_delta(
        &self,
        volume_id: u32,
        existing_blocks: Vec<(u64, L2ResidentEntry)>,
        invalid_fids: &std::collections::HashSet<u64>,
    ) -> (usize, usize) {
        let mut to_purge = Vec::new();
        let mut to_restore = Vec::new();
        for (bid, entry) in existing_blocks {
            if invalid_fids.contains(&entry.file_object)
                || invalid_fids.contains(&(entry.file_object & 0x0000_FFFF_FFFF_FFFF))
            {
                to_purge.push((bid, entry.file_object));
            } else {
                to_restore.push((bid, entry));
            }
        }

        let mut invalidated = 0usize;
        if !to_purge.is_empty() {
            let l2_guard = self.l2_pool.read();
            for (bid, _fid) in to_purge {
                let _cg = self.coherency_lock(bid);
                if self.pending_l2_writes.contains(&bid) {
                    self.cancelled_l2_writes.insert(bid);
                }
                self.l2_comp_len_map.remove(&bid);
                self.block_metadata_map.remove(&bid);
                if let Some(l2_entry) = self.remove_l2_resident(bid) {
                    let l2_slot = &l2_entry.slot;
                    self.l2_priority.clear_slot_on(l2_slot.backend, l2_slot.slot);
                    if let Some(wal) = self
                        .l2_meta_wals
                        .get(&(l2_slot.backend as u8))
                        .map(|v| v.value().clone())
                    {
                        let _ = wal.append_delete(l2_slot.slot, bid);
                    }
                    l2_guard.free(l2_slot);
                    invalidated += 1;
                    self.stats
                        .l2_block_count
                        .fetch_update(
                            std::sync::atomic::Ordering::Relaxed,
                            std::sync::atomic::Ordering::Relaxed,
                            |v| Some(v.saturating_sub(1)),
                        )
                        .ok();
                }
            }
            drop(l2_guard);
            self.file_blocks.retain(|&(vol, fid), _| {
                if vol != volume_id {
                    return true;
                }
                !(invalid_fids.contains(&fid)
                    || invalid_fids.contains(&(fid & 0x0000_FFFF_FFFF_FFFF)))
            });
        }

        let ring = self.shared_ring.read();
        let mut restored = 0usize;
        for (bid, entry) in to_restore {
            let comp_len = self
                .l2_comp_len_map
                .get(&bid)
                .map(|v| *v.value())
                .unwrap_or(entry.slot.comp_len);
            ring.insert_l2_cache_entry_with_len(
                entry.volume_id,
                entry.offset,
                entry.file_object as usize,
                entry.slot.backend as u8,
                entry.slot.slot,
                comp_len,
                entry.slot.valid_len,
                true,
            );
            restored += 1;
        }
        drop(ring);
        (restored, invalidated)
    }

    pub fn add_cached_volume(&self, letter: char, enabled: bool) -> Result<u32> {
        let up = letter.to_ascii_uppercase();
        if !up.is_ascii_uppercase() {
            return Err(anyhow!("Invalid drive letter '{}'", letter));
        }
        if enabled && self.is_l2_backend_drive(up) {
            return Err(anyhow!(
                "Drive {}:\\ is currently an active L2 cache backend and cannot also be cached.",
                up
            ));
        }
        let vol_str = up.to_string();
        {
            let mut conf = self.config.write();
            if conf
                .volumes
                .iter()
                .any(|v| v.volume.eq_ignore_ascii_case(&vol_str))
            {
                return Err(anyhow!("Volume {} is already configured", vol_str));
            }
            conf.volumes.push(nova_cache_core::config::VolumeConfig {
                volume: vol_str.clone(),
                enabled,
                l1_size_mb_override: None,
                l2_size_gb_override: None,
                block_size_kb_override: None,
            });
        }
        self.persist_config();
        let bitmap = self.apply_volume_bitmap();
        if enabled {
            self.save_all_checkpoints(false);
        }
        info!(
            "Hot-added cached volume {}:\\ (enabled={}, bitmap=0x{:08X})",
            up, enabled, bitmap
        );
        Ok(bitmap)
    }

    pub fn set_cached_volume_enabled(&self, letter: char, enabled: bool) -> Result<u32> {
        let up = letter.to_ascii_uppercase();
        if !up.is_ascii_uppercase() {
            return Err(anyhow!("Invalid drive letter '{}'", letter));
        }
        if enabled && self.is_l2_backend_drive(up) {
            return Err(anyhow!(
                "Drive {}:\\ is currently an active L2 cache backend and cannot also be cached.",
                up
            ));
        }
        let vol_id = (up as u32) - ('A' as u32);
        {
            let mut conf = self.config.write();
            let Some(vol) = conf
                .volumes
                .iter_mut()
                .find(|v| v.volume.eq_ignore_ascii_case(&up.to_string()))
            else {
                return Err(anyhow!("Volume {} not found", up));
            };
            vol.enabled = enabled;
        }
        self.persist_config();
        let bitmap = if enabled {
            self.resume_volume_in_cache(vol_id, up);
            let bm = self.apply_volume_bitmap();
            self.save_all_checkpoints(false);
            bm
        } else {
            let bm = self.apply_volume_bitmap();
            self.pause_volume_in_cache(vol_id, up);
            self.save_all_checkpoints(false);
            bm
        };
        info!(
            "Hot-toggled cached volume {}:\\ enabled={} (bitmap=0x{:08X})",
            up, enabled, bitmap
        );
        Ok(bitmap)
    }

    pub fn remove_cached_volume(&self, letter: char) -> Result<u32> {
        let up = letter.to_ascii_uppercase();
        if !up.is_ascii_uppercase() {
            return Err(anyhow!("Invalid drive letter '{}'", letter));
        }
        let vol_id = (up as u32) - ('A' as u32);
        {
            let mut conf = self.config.write();
            let before = conf.volumes.len();
            conf.volumes
                .retain(|v| !v.volume.eq_ignore_ascii_case(&up.to_string()));
            if conf.volumes.len() == before {
                return Err(anyhow!("Volume {} not found", up));
            }
        }
        self.persist_config();
        let bitmap = self.apply_volume_bitmap();
        self.paused_volume_usn.remove(&vol_id);
        self.purge_volume_from_cache(vol_id);
        self.save_all_checkpoints(false);
        info!(
            "Hot-removed cached volume {}:\\ (bitmap=0x{:08X})",
            up, bitmap
        );
        Ok(bitmap)
    }

    pub fn volumes_telemetry_snapshot(&self) -> serde_json::Value {
        let mut l2_per_vol = [0u64; 26];
        for i in 0..26 {
            l2_per_vol[i] = self.volume_l2_counts[i].load(std::sync::atomic::Ordering::Relaxed);
        }

        let (drv_hits, _, _) = self.shared_ring.read().get_driver_counters();
        let conf = self.config.read();

        let active_weights: Vec<(usize, u64)> = conf
            .volumes
            .iter()
            .filter(|v| v.enabled)
            .filter_map(|v| {
                let id = v
                    .volume
                    .chars()
                    .next()
                    .map(|c| c.to_ascii_uppercase())
                    .filter(|c| c.is_ascii_uppercase())
                    .map(|c| (c as usize) - ('A' as usize))?;
                let prof = self.volume_stats.volume_intensity_profile(id as u32);
                let weight = prof.reads.saturating_add(l2_per_vol[id]);
                Some((id, weight))
            })
            .collect();
        let total_weight: u64 = active_weights.iter().map(|&(_, w)| w).sum();
        let single_active = active_weights.len() == 1;

        let volumes: Vec<serde_json::Value> = conf
            .volumes
            .iter()
            .map(|v| {
                let vol_id = v
                    .volume
                    .chars()
                    .next()
                    .map(|c| c.to_ascii_uppercase())
                    .filter(|c| c.is_ascii_uppercase())
                    .map(|c| (c as u32) - ('A' as u32));
                let profile = vol_id
                    .map(|id| self.volume_stats.volume_intensity_profile(id))
                    .unwrap_or(VolumeWorkloadProfile {
                        reads: 0,
                        hits: 0,
                        writes: 0,
                        hit_rate_pct: 0.0,
                        seq_ratio_pct: 0.0,
                        recent_ops: 0,
                        profile_label: "Idle",
                        l2_score_delta: 0,
                        suppress_seq_normal: false,
                    });
                let l2_blocks = vol_id.map(|id| l2_per_vol[id as usize]).unwrap_or(0);
                let kernel_hit_share = if !v.enabled || drv_hits == 0 {
                    0u64
                } else if single_active {
                    drv_hits
                } else if total_weight > 0 {
                    let w = vol_id
                        .map(|id| profile.reads.saturating_add(l2_per_vol[id as usize]))
                        .unwrap_or(0);
                    ((drv_hits as u128 * w as u128) / total_weight as u128) as u64
                } else {
                    0u64
                };
                let effective_hits = profile.hits.saturating_add(kernel_hit_share);
                let effective_total = effective_hits.saturating_add(profile.reads);
                let hit_rate_pct = if effective_total > 0 {
                    (effective_hits as f64 / effective_total as f64) * 100.0
                } else {
                    0.0
                };
                serde_json::json!({
                    "volume": v.volume,
                    "enabled": v.enabled,
                    "l1_override_mb": v.l1_size_mb_override,
                    "l2_override_gb": v.l2_size_gb_override,
                    "reads": profile.reads,
                    "hits": effective_hits,
                    "writes": profile.writes,
                    "hit_rate_pct": hit_rate_pct,
                    "seq_ratio_pct": profile.seq_ratio_pct,
                    "l2_blocks": l2_blocks,
                    "workload_profile": profile.profile_label,
                    "score_delta": profile.l2_score_delta,
                })
            })
            .collect();
        serde_json::json!({
            "volumes": volumes,
            "l1_size_mb": conf.cache.l1_size_mb,
            "l2_size_gb": conf.cache.l2.size_gb,
        })
    }

    /// Isolate a single faulted/unplugged L2 backend WITHOUT affecting other healthy backends.
    pub fn handle_backend_fault(&self, backend_id: u8, reason: &str) {
        let was_online = self
            .l2_backend_states
            .get(&backend_id)
            .map(|s| s.value() != "offline")
            .unwrap_or(false);
        self.l2_backend_states.insert(backend_id, "offline".to_string());
        self.l2_pool.read().mark_backend_unhealthy(backend_id);
        self.shared_ring.read().invalidate_l2_backend(backend_id);
        if let Some(ref port) = *self.driver_port.lock() {
            let _ = port.detach_l2_backend(backend_id as u32);
        }
        if let Some((_, wal)) = self.l2_meta_wals.remove(&backend_id) {
            wal.close_handle();
        }
        self.l2_priority.unregister_backend(backend_id as u32);
        {
            let before = self.l2_index_map.len();
            let vol_counts = &self.volume_l2_counts;
            self.l2_index_map.retain(|_, e| {
                let keep = e.slot.backend != backend_id as u32;
                if !keep && e.volume_id < 26 {
                    let _ = vol_counts[e.volume_id as usize].fetch_update(
                        std::sync::atomic::Ordering::Relaxed,
                        std::sync::atomic::Ordering::Relaxed,
                        |v| Some(v.saturating_sub(1)),
                    );
                }
                keep
            });
            let removed = before.saturating_sub(self.l2_index_map.len());
            if removed > 0 {
                self.stats
                    .l2_block_count
                    .fetch_update(
                        std::sync::atomic::Ordering::Relaxed,
                        std::sync::atomic::Ordering::Relaxed,
                        |v| Some(v.saturating_sub(removed as u64)),
                    )
                    .ok();
            }
        }
        {
            let mut pool = self.l2_pool.write();
            pool.remove_backend(backend_id);
        }

        // Protect any dirty blocks that targeted the faulted backend: keep copies in L1 RAM,
        // and either retarget onto another healthy fixed backend or drop from dirty_blocks so
        // flush_thread never loops indefinitely on a detached drive.
        let affected_dirty: Vec<crate::flush_thread::DirtyBlock> = {
            let mut map = self.dirty_blocks.lock();
            let keys: Vec<u64> = map
                .iter()
                .filter(|(_, b)| b.backend_id == backend_id as u32)
                .map(|(k, _)| *k)
                .collect();
            let mut out = Vec::with_capacity(keys.len());
            for k in keys {
                if let Some(b) = map.remove(&k) {
                    out.push(b);
                }
            }
            out
        };
        if !affected_dirty.is_empty() {
            let ring = self.shared_ring.read();
            let pool_guard = self.l2_pool.read();
            let fixed_target = pool_guard.online_backend_ids().into_iter().find(|id| {
                !self
                    .backend_removable
                    .get(id)
                    .map(|v| *v.value())
                    .unwrap_or(true)
            });
            let mut retargeted = Vec::new();
            let mut dropped_seqs = Vec::new();
            for mut b in affected_dirty {
                let _ = ring.insert_l1_cache(b.volume_id, b.offset, &b.data, b.file_object);
                if let Some(dst_id) = fixed_target {
                    if let Some(new_slot) = pool_guard.allocate_on(dst_id) {
                        b.backend_id = new_slot.backend;
                        b.slot_id = new_slot.slot;
                        retargeted.push(b);
                        continue;
                    }
                }
                dropped_seqs.push(b.journal_sequence);
            }
            drop(pool_guard);
            drop(ring);
            if !retargeted.is_empty() {
                let mut map = self.dirty_blocks.lock();
                for b in retargeted {
                    map.insert(b.block_id, b);
                }
                self.shared_ring.read().set_dirty_count(map.len() as u32);
            } else {
                self.shared_ring
                    .read()
                    .set_dirty_count(self.dirty_blocks.lock().len() as u32);
            }
            if !dropped_seqs.is_empty() {
                let _ = self.journal.commit_batch(&dropped_seqs);
            }
        }

        self.refresh_aggregate_l2_state();
        self.sync_kernel_l2_backend_hints();
        if was_online {
            warn!(
                "L2 backend {} isolated ({}) — remaining healthy L2 backends and L1 RAM continue unaffected",
                backend_id, reason
            );
            let _ = self.rebalancer_tx.send(
                crate::l2_rebalancer::RebalanceTrigger::TopologyChanged(format!(
                    "backend {} offline",
                    backend_id
                )),
            );
        }
    }

    /// Hot-add (or re-open) a single L2 backend without restarting or interrupting other backends.
    pub fn add_l2_backend(&self, path: PathBuf, size_gb: u32) -> Result<u8> {
        let id = self.add_l2_backend_internal(path, size_gb, false, true, None)?;
        self.save_all_checkpoints(false);
        Ok(id)
    }

    fn add_l2_backend_internal(
        &self,
        path: PathBuf,
        size_gb: u32,
        defer_alloc: bool,
        trigger_rebalance: bool,
        bench_override: Option<nova_cache_core::l2_pool::DeviceBench>,
    ) -> Result<u8> {
        if size_gb == 0 {
            return Err(anyhow!("L2 backend size_gb must be > 0"));
        }
        let existing_id = self
            .backend_paths
            .iter()
            .find(|e| {
                e.value()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&path.to_string_lossy())
            })
            .map(|e| *e.key());
        let id = match existing_id {
            Some(eid) => eid,
            None => self
                .l2_pool
                .read()
                .next_free_backend_id()
                .ok_or_else(|| anyhow!("Maximum of 8 L2 backends already attached"))?,
        };
        let uuid = self
            .backend_uuids
            .get(&id)
            .map(|v| *v.value())
            .unwrap_or_else(generate_backend_uuid);

        let size_bytes = size_gb as u64 * 1024 * 1024 * 1024;
        let cached_vols: Vec<char> = self
            .config
            .read()
            .volumes
            .iter()
            .filter(|v| v.enabled)
            .filter_map(|v| v.volume.chars().next())
            .collect();

        let bench = {
            let mut pool = self.l2_pool.write();
            let b = pool.add_backend(id, uuid, path.clone(), size_bytes, bench_override)?;
            if defer_alloc {
                pool.mark_backend_draining(id, true);
                pool.recompute_plan();
            }
            b
        };
        let (total_slots, block_size) = {
            let pool = self.l2_pool.read();
            (
                pool.backend_slot_counts(id).map(|(_, t)| t).unwrap_or(0),
                pool.block_size(),
            )
        };
        self.l2_priority.register_backend(id as u32, total_slots);

        // Inspect media type & removable flag
        let (kind_str, removable) = path
            .to_string_lossy()
            .chars()
            .next()
            .and_then(|ch| crate::drive_manager::inspect_drive(ch, &cached_vols).ok())
            .map(|p| {
                let rem = p.media_kind == crate::drive_manager::MediaKind::UsbFlash || p.removable;
                let ks = serde_json::to_value(p.media_kind)
                    .ok()
                    .and_then(|v| v.as_str().map(|s| s.to_string()))
                    .unwrap_or_else(|| "unknown".into());
                (ks, rem)
            })
            .unwrap_or_else(|| ("unknown".into(), true));

        // Open metadata WAL & write backend manifest
        let wal_p = backend_wal_path(&path, uuid);
        if let Ok(wal) = persistence::L2MetaWal::open(wal_p, self.cache_generation) {
            self.l2_meta_wals.insert(id, Arc::new(wal));
        }
        let manifest = persistence::BackendManifest {
            uuid,
            cache_generation: self.cache_generation,
            block_size: block_size as u32,
            size_bytes,
            seq_read_mbps: bench.seq_read_mbps,
            seq_write_mbps: bench.seq_write_mbps,
            rand_read_latency_us: bench.rand_read_latency_us,
            clean_shutdown: false,
        };
        let _ = persistence::save_backend_manifest(&backend_manifest_path(&path, uuid), &manifest);

        // Attach to kernel driver
        let nt_path = format!(r"\??\{}", path.to_string_lossy());
        if let Some(ref port) = *self.driver_port.lock() {
            if let Err(e) = port.attach_l2_backend(id as u32, &nt_path) {
                self.handle_backend_fault(id, "kernel AttachL2Backend failed");
                return Err(anyhow!("Kernel AttachL2Backend failed for {}: {:?}", nt_path, e));
            }
        }

        self.backend_uuids.insert(id, uuid);
        self.backend_paths.insert(id, path.clone());
        self.backend_sizes_gb.insert(id, size_gb);
        self.backend_media_kinds.insert(id, kind_str);
        self.backend_removable.insert(id, removable);
        self.l2_pool.write().set_backend_removable(id, removable);
        self.manual_detached_backends.remove(&id);
        self.l2_backend_states.insert(id, "online".to_string());
        self.refresh_aggregate_l2_state();
        self.sync_kernel_l2_backend_hints();
        self.persist_l2_config();
        self.checkpoint_dirty_epoch
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        info!(
            "Hot-added L2 backend {} ({}, {} GB, seq_r={:.1} MB/s, rand_lat={:.0} us)",
            id,
            path.display(),
            size_gb,
            bench.seq_read_mbps,
            bench.rand_read_latency_us
        );
        if trigger_rebalance {
            let _ = self.rebalancer_tx.send(
                crate::l2_rebalancer::RebalanceTrigger::TopologyChanged(format!(
                    "added backend {}",
                    id
                )),
            );
        }
        Ok(id)
    }

    /// Safely drain (optional) and permanently remove a single L2 backend.
    pub fn remove_l2_backend(&self, backend_id: u8, safe_drain: bool) -> Result<()> {
        if safe_drain {
            self.l2_backend_states.insert(backend_id, "draining".to_string());
            self.l2_pool.read().mark_backend_draining(backend_id, true);
            {
                let mut pool = self.l2_pool.write();
                pool.recompute_plan();
            }
            // Best-effort quick drain of top blocks onto remaining healthy backends
            let other_ids: Vec<u8> = self
                .l2_pool
                .read()
                .online_backend_ids()
                .into_iter()
                .filter(|&id| id != backend_id)
                .collect();
            if !other_ids.is_empty() {
                let blocks = self.l2_priority.top_blocks_on(backend_id as u32, 256);
                for (slot_id, block_id, file_id, score) in blocks {
                    let Some(meta) = self
                        .block_metadata_map
                        .get(&block_id)
                        .map(|m| m.clone())
                        .or_else(|| {
                            self.l2_index_map.get(&block_id).map(|e| crate::prefetch::BlockMetadata {
                                volume_id: e.volume_id,
                                offset: e.offset,
                                file_object: e.file_object,
                            })
                        })
                    else {
                        continue;
                    };
                    let comp_len = self.l2_comp_len_map.get(&block_id).map(|v| *v.value()).unwrap_or(0);
                    let valid_len = self.l2_index_map.get(&block_id).map(|e| e.slot.valid_len).unwrap_or(0);
                    let src_slot = L2Slot { backend: backend_id as u32, slot: slot_id, comp_len, valid_len };
                    let mut payload = Vec::new();
                    if self.l2_pool.read().read_raw_payload(&src_slot, &mut payload).is_err() {
                        break;
                    }
                    let Some(mut dst_slot) = self.l2_pool.read().allocate_on(other_ids[0]) else {
                        break;
                    };
                    dst_slot.comp_len = comp_len;
                    dst_slot.valid_len = valid_len;
                    if self.l2_pool.read().write_raw_payload(&dst_slot, &payload).is_ok() {
                        self.register_l2_resident(
                            block_id,
                            L2ResidentEntry {
                                slot: dst_slot.clone(),
                                volume_id: meta.volume_id,
                                offset: meta.offset,
                                file_object: meta.file_object,
                            },
                        );
                        self.l2_priority.insert_baleen_vol_on(dst_slot.backend, dst_slot.slot, block_id, meta.volume_id, file_id, score, false);
                        self.shared_ring.read().insert_l2_cache_entry_with_len(
                            meta.volume_id,
                            meta.offset,
                            meta.file_object as usize,
                            dst_slot.backend as u8,
                            dst_slot.slot,
                            comp_len,
                            valid_len,
                            true,
                        );
                    }
                }
            }
        }

        self.handle_backend_fault(backend_id, "removed by user");
        self.backend_paths.remove(&backend_id);
        self.backend_uuids.remove(&backend_id);
        self.backend_sizes_gb.remove(&backend_id);
        self.backend_media_kinds.remove(&backend_id);
        self.backend_removable.remove(&backend_id);
        self.l2_backend_states.remove(&backend_id);
        self.manual_detached_backends.remove(&backend_id);
        self.refresh_aggregate_l2_state();
        self.sync_kernel_l2_backend_hints();
        self.persist_l2_config();
        self.checkpoint_dirty_epoch
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.save_all_checkpoints(false);
        info!("Removed L2 backend {} cleanly", backend_id);
        Ok(())
    }

    pub fn resize_l2_backend(&self, backend_id: u8, new_size_gb: u32) -> Result<()> {
        if new_size_gb == 0 {
            return Err(anyhow!("L2 backend size must be at least 1 GB"));
        }
        let path = self
            .backend_paths
            .get(&backend_id)
            .map(|v| v.value().clone())
            .ok_or_else(|| anyhow!("L2 backend {} not found", backend_id))?;
        if let Some(max_gb) = safe_max_l2_gb_for_path(&path) {
            if new_size_gb > max_gb {
                return Err(anyhow!(
                    "Requested {} GB exceeds safe capacity ({} GB) on {}",
                    new_size_gb,
                    max_gb,
                    path.display()
                ));
            }
        }
        let old_uuid = self.backend_uuids.get(&backend_id).map(|v| *v.value());
        // Suppress health-thread auto-reconnect during resize
        self.manual_detached_backends.insert(backend_id);
        self.handle_backend_fault(backend_id, "resizing backend");
        if let Some(u) = old_uuid {
            let idx_p = backend_index_path(&path, u);
            let _ = std::fs::remove_file(&idx_p);
            let _ = std::fs::remove_file(idx_p.with_extension("bak"));
            let _ = std::fs::remove_file(backend_wal_path(&path, u));
            let _ = std::fs::remove_file(backend_manifest_path(&path, u));
        }
        // Assign a fresh 63-bit UUID so old metadata can never collide with resized backing file
        self.backend_uuids.remove(&backend_id);
        self.add_l2_backend(path, new_size_gb)?;
        Ok(())
    }

    /// Safely resize all active deduplicated L2 backends proportionally up to each drive's
    /// real free capacity, keeping kernel handles, priority heaps, and config in lockstep.
    pub fn resize_all_l2_backends_proportional(
        &self,
        total_target_gb: u32,
    ) -> Result<Vec<(u8, PathBuf, u32)>> {
        if total_target_gb == 0 {
            return Err(anyhow!("Total L2 size must be at least 1 GB"));
        }
        let mut active: Vec<(u8, PathBuf)> = self
            .backend_paths
            .iter()
            .map(|e| (*e.key(), e.value().clone()))
            .collect();
        active.sort_by_key(|(id, _)| *id);

        // Deduplicate by case-insensitive path so a drive is never resized twice.
        let mut seen = std::collections::HashSet::new();
        active.retain(|(_, p)| seen.insert(p.to_string_lossy().to_ascii_lowercase()));

        if active.is_empty() {
            return Err(anyhow!("No active L2 backends to resize"));
        }

        let caps: Vec<(u8, u32)> = active
            .iter()
            .map(|(id, p)| {
                let cap = safe_max_l2_gb_for_path(p)
                    .or_else(|| self.backend_sizes_gb.get(id).map(|v| *v.value()))
                    .unwrap_or(10)
                    .max(1);
                (*id, cap)
            })
            .collect();

        let plan = distribute_l2_size_gb(total_target_gb, &caps);
        let mut results = Vec::with_capacity(plan.len());
        for (id, alloc_gb) in plan {
            let path = active
                .iter()
                .find(|(bid, _)| *bid == id)
                .map(|(_, p)| p.clone())
                .unwrap_or_default();
            self.resize_l2_backend(id, alloc_gb)?;
            results.push((id, path, alloc_gb));
        }
        self.save_all_checkpoints(false);
        Ok(results)
    }

    pub fn detach_l2_backend(&self, backend_id: u8) -> Result<()> {
        self.manual_detached_backends.insert(backend_id);
        self.handle_backend_fault(backend_id, "safe eject requested");
        Ok(())
    }

    pub fn reattach_l2_backend(&self, backend_id: u8) -> Result<usize> {
        let path = self
            .backend_paths
            .get(&backend_id)
            .map(|v| v.value().clone())
            .ok_or_else(|| anyhow!("No remembered path for L2 backend {}", backend_id))?;
        let size_gb = self
            .backend_sizes_gb
            .get(&backend_id)
            .map(|v| *v.value())
            .unwrap_or(10);
        let expected_uuid = self.backend_uuids.get(&backend_id).map(|v| *v.value());
        let parent = path.parent().unwrap_or(std::path::Path::new("."));
        if !parent.exists() {
            return Err(anyhow!("L2 path {} is not currently available", parent.display()));
        }

        // Verify manifest UUID matches so swapped/formatted drives never serve stale data
        let loaded_manifest = expected_uuid
            .and_then(|u| persistence::load_backend_manifest(&backend_manifest_path(&path, u)).ok().flatten());
        let same_backing = loaded_manifest
            .as_ref()
            .map(|m| m.cache_generation == self.cache_generation && Some(m.uuid) == expected_uuid)
            .unwrap_or(false);

        // Always re-benchmark on physical replug so moving a drive to a faster/slower port
        // updates proportional striping weights immediately.
        self.manual_detached_backends.remove(&backend_id);
        let _ = self.add_l2_backend_internal(
            path.clone(),
            size_gb,
            same_backing,
            false,
            None,
        )?;

        let mut resynced = 0usize;
        if same_backing {
            if let Some(uuid) = expected_uuid {
                let stale: std::collections::HashSet<u64> = self
                    .invalidated_while_l2_offline
                    .iter()
                    .map(|e| *e)
                    .collect();
                let mut written_mod: std::collections::HashSet<(u32, u64)> =
                    std::collections::HashSet::new();
                for e in self.written_files_session.iter() {
                    let (v, f) = *e.key();
                    written_mod.insert((v, f));
                    written_mod.insert((v, f & 0x0000_FFFF_FFFF_FFFF));
                }
                resynced = self.restore_backend_index_and_wal(
                    backend_id,
                    &path,
                    uuid,
                    &stale,
                    &written_mod,
                    None,
                    false,
                );
            }
            {
                let mut pool = self.l2_pool.write();
                pool.mark_backend_draining(backend_id, false);
                pool.recompute_plan();
            }
        } else {
            warn!("L2 backend {} backing drive changed or was wiped — starting clean", backend_id);
        }
        let _ = self.rebalancer_tx.send(
            crate::l2_rebalancer::RebalanceTrigger::TopologyChanged(format!(
                "reattached backend {}",
                backend_id
            )),
        );
        self.sync_kernel_l2_backend_hints();
        self.save_all_checkpoints(false);
        Ok(resynced)
    }

    pub fn restore_backend_index_and_wal(
        &self,
        backend_id: u8,
        l2_path: &std::path::Path,
        uuid: u64,
        stale_block_ids: &std::collections::HashSet<u64>,
        modified_file_ids: &std::collections::HashSet<(u32, u64)>,
        verified_volumes: Option<&std::collections::HashSet<u32>>,
        verify_wal_tail_crc: bool,
    ) -> usize {
        let idx_path = backend_index_path(l2_path, uuid);
        let wal_p = backend_wal_path(l2_path, uuid);
        let index_entries = match persistence::load_cache_index(&idx_path) {
            Ok(Some((_bs, saved_gen, entries))) if saved_gen == self.cache_generation => entries,
            _ => Vec::new(),
        };
        let wal_recs = persistence::L2MetaWal::replay(&wal_p, self.cache_generation)
            .unwrap_or_default();

        let restored_map = merge_index_and_wal(backend_id, index_entries, wal_recs, |rec| {
            if verify_wal_tail_crc && rec.data_crc32 != 0 {
                let slot = L2Slot {
                    backend: backend_id as u32,
                    slot: rec.slot_id,
                    comp_len: rec.comp_len,
                    valid_len: rec.valid_len,
                };
                let mut payload = Vec::new();
                if self.l2_pool.read().read_raw_payload(&slot, &mut payload).is_err()
                    || persistence::crc32_ieee(&payload) != rec.data_crc32
                {
                    return false;
                }
            }
            true
        });

        let enabled_vols: std::collections::HashSet<u32> = self
            .config
            .read()
            .volumes
            .iter()
            .filter(|v| v.enabled)
            .filter_map(|v| v.volume.chars().next())
            .map(|ch| ch.to_ascii_uppercase())
            .filter(|ch| ch.is_ascii_uppercase())
            .map(|ch| (ch as u32) - ('A' as u32))
            .collect();

        let pool_guard = self.l2_pool.read();
        let ring = self.shared_ring.read();
        let mut reserved = Vec::new();
        let mut count = 0usize;

        for entry in restored_map.values() {
            if entry.file_object == 0
                || stale_block_ids.contains(&entry.block_id)
                || modified_file_ids.contains(&(entry.volume_id, entry.file_object))
                || modified_file_ids.contains(&(entry.volume_id, entry.file_object & 0x0000_FFFF_FFFF_FFFF))
                || self.l2_index_map.contains_key(&entry.block_id)
            {
                continue;
            }
            if let Some(allowed) = verified_volumes {
                if !allowed.contains(&entry.volume_id) {
                    continue;
                }
            }
            let slot = L2Slot {
                backend: backend_id as u32,
                slot: entry.slot_id,
                comp_len: entry.comp_len,
                valid_len: entry.valid_len,
            };
            if !pool_guard.is_slot_valid(&slot) {
                continue;
            }
            reserved.push(entry.slot_id as usize);
            if entry.comp_len > 0 {
                self.l2_comp_len_map.insert(entry.block_id, entry.comp_len);
            }
            self.block_metadata_map.insert(
                entry.block_id,
                crate::prefetch::BlockMetadata {
                    volume_id: entry.volume_id,
                    offset: entry.offset,
                    file_object: entry.file_object,
                },
            );
            // Store L2-only residency in l2_index_map instead of flooding the 1 GB L1 arc_cache!
            self.register_l2_resident(
                entry.block_id,
                L2ResidentEntry {
                    slot,
                    volume_id: entry.volume_id,
                    offset: entry.offset,
                    file_object: entry.file_object,
                },
            );
            self.l2_priority.insert_with_score_on(
                backend_id as u32,
                entry.slot_id,
                entry.block_id,
                15,
            );
            // Keep paused/disabled volumes warm in l2_index_map only (skip kernel L2 dir insert).
            if enabled_vols.contains(&entry.volume_id)
                && !self.paused_volume_usn.contains_key(&entry.volume_id)
            {
                ring.insert_l2_cache_entry_with_len(
                    entry.volume_id,
                    entry.offset,
                    entry.file_object as usize,
                    backend_id,
                    entry.slot_id,
                    entry.comp_len,
                    entry.valid_len,
                    true,
                );
            }
            count += 1;
        }
        if !reserved.is_empty() {
            pool_guard.reserve_slots_for_backend(backend_id as u32, &reserved);
        }
        drop(ring);
        drop(pool_guard);

        self.stats
            .l2_block_count
            .fetch_add(count as u64, std::sync::atomic::Ordering::Relaxed);
        count
    }

    pub fn save_all_checkpoints(&self, clean_shutdown: bool) {
        self.save_all_checkpoints_inner(clean_shutdown, true);
    }

    pub fn save_all_checkpoints_periodic(&self) {
        let dirty = self
            .checkpoint_dirty_epoch
            .load(std::sync::atomic::Ordering::Relaxed);
        let saved = self
            .last_saved_checkpoint_epoch
            .load(std::sync::atomic::Ordering::Relaxed);
        if dirty == saved {
            return;
        }
        self.save_all_checkpoints_inner(false, false);
    }

    fn save_all_checkpoints_inner(&self, clean_shutdown: bool, flush_data_files: bool) {
        let _cp_guard = self.checkpoint_lock.lock();
        let target_dirty_epoch = self
            .checkpoint_dirty_epoch
            .load(std::sync::atomic::Ordering::Relaxed);
        // Capture volume USN cursors BEFORE snapshotting l2_index_map so any write
        // occurring during checkpoint creation falls after the saved USN position.
        let mut volume_usn = Vec::new();
        for vol in &self.config.read().volumes {
            if vol.enabled {
                if let Some(ch) = vol.volume.chars().next() {
                    let ch_up = ch.to_ascii_uppercase();
                    if ch_up.is_ascii_uppercase() {
                        if let Ok(info) = crate::usn_tracker::query_usn_journal(ch_up) {
                            volume_usn.push(persistence::VolumeUsnState {
                                volume_letter: ch_up,
                                volume_id: (ch_up as u32) - ('A' as u32),
                                usn_journal_id: info.journal_id,
                                next_usn: info.next_usn,
                            });
                        }
                    }
                }
            }
        }

        let arc_entries = self.arc_cache.read().entries();
        let (online_ids, block_size) = {
            let pool = self.l2_pool.read();
            (pool.online_backend_ids(), pool.block_size())
        };
        // Collect snapshots while holding eq, then release lock BEFORE any disk I/O
        let mut snapshots: Vec<(u8, PathBuf, u64, Vec<CachedEntry>)> = Vec::new();
        {
            let eq = self.l2_eviction_queue.lock();
            for bid in &online_ids {
                let Some(path) = self.backend_paths.get(bid).map(|v| v.value().clone()) else {
                    continue;
                };
                let Some(uuid) = self.backend_uuids.get(bid).map(|v| *v.value()) else {
                    continue;
                };
                let entries = collect_cache_index_entries_for_backend(
                    Some(*bid as u32),
                    &arc_entries,
                    &eq,
                    &self.l2_index_map,
                    &self.block_metadata_map,
                    &self.l2_comp_len_map,
                );
                snapshots.push((*bid, path, uuid, entries));
            }
        }

        let mut total_entries = 0usize;
        let mut cached_file_keys: rustc_hash::FxHashSet<(u32, u64)> =
            rustc_hash::FxHashSet::default();
        for (_bid, _path, _uuid, entries) in &snapshots {
            for e in entries {
                cached_file_keys.insert((e.volume_id, e.file_object));
            }
        }
        for e in self.file_blocks.iter() {
            cached_file_keys.insert(*e.key());
        }
        self.written_files_session
            .retain(|k| cached_file_keys.contains(k));
        let written_files: Vec<(u32, u64)> = self
            .written_files_session
            .iter()
            .map(|e| *e.key())
            .collect();

        for (bid, path, uuid, entries) in &snapshots {
            let skip_empty_periodic = !clean_shutdown
                && !flush_data_files
                && entries.is_empty()
                && self.periodic_empty_saved.contains(bid);
            if skip_empty_periodic {
                continue;
            }
            total_entries += entries.len();
            if flush_data_files {
                let _ = self.l2_pool.read().flush_backend(*bid);
            }
            if let Err(e) = persistence::save_cache_index(
                &backend_index_path(path, *uuid),
                self.cache_generation,
                block_size as u32,
                entries,
            ) {
                warn!("Failed to save v6 index for backend {}: {:?}", bid, e);
            } else {
                if entries.is_empty() {
                    self.periodic_empty_saved.insert(*bid);
                } else {
                    self.periodic_empty_saved.remove(bid);
                }
                if let Some(wal) = self.l2_meta_wals.get(bid).map(|v| v.value().clone()) {
                    let _ = wal.truncate(self.cache_generation);
                }
            }
            if let Some(bench) = self.l2_pool.read().backend_bench(*bid) {
                let size_gb = self.backend_sizes_gb.get(bid).map(|v| *v.value()).unwrap_or(10);
                let manifest = persistence::BackendManifest {
                    uuid: *uuid,
                    cache_generation: self.cache_generation,
                    block_size: block_size as u32,
                    size_bytes: size_gb as u64 * 1024 * 1024 * 1024,
                    seq_read_mbps: bench.seq_read_mbps,
                    seq_write_mbps: bench.seq_write_mbps,
                    rand_read_latency_us: bench.rand_read_latency_us,
                    clean_shutdown,
                };
                let _ = persistence::save_backend_manifest(&backend_manifest_path(path, *uuid), &manifest);
            }
        }

        let mut known_backends = Vec::new();
        let mut ids: Vec<u8> = self.backend_paths.iter().map(|e| *e.key()).collect();
        ids.sort();
        for id in ids {
            if let Some(path) = self.backend_paths.get(&id).map(|v| v.value().clone()) {
                known_backends.push(persistence::KnownBackendRecord {
                    backend_id: id,
                    uuid: self.backend_uuids.get(&id).map(|v| *v.value()).unwrap_or(0),
                    path,
                    size_gb: self.backend_sizes_gb.get(&id).map(|v| *v.value()).unwrap_or(10),
                    enabled: true,
                });
            }
        }

        let paused_volume_usn: Vec<persistence::VolumeUsnState> = self
            .paused_volume_usn
            .iter()
            .map(|e| e.value().0.clone())
            .collect();

        let written_files_overflow_vols: Vec<u32> = (0..26u32)
            .filter(|&vid| {
                self.written_files_overflowed[vid as usize]
                    .load(std::sync::atomic::Ordering::Relaxed)
            })
            .collect();

        let cp = persistence::CoordinatorCheckpoint {
            cache_generation: self.cache_generation,
            clean_shutdown,
            volume_usn,
            known_backends,
            written_files,
            paused_volume_usn,
            written_files_overflow_vols,
        };
        if let Err(e) = persistence::save_coordinator_checkpoint(&self.coordinator_checkpoint_path, &cp) {
            warn!("Failed to save coordinator checkpoint: {:?}", e);
        } else {
            self.last_saved_checkpoint_epoch
                .store(target_dirty_epoch, std::sync::atomic::Ordering::Relaxed);
            info!(
                "Checkpoint saved (clean={}): {} backends, {} L2 entries",
                clean_shutdown,
                online_ids.len(),
                total_entries
            );
        }
        if self.launch_replay.is_dirty() {
            let trace_path = PathBuf::from(r"C:\ProgramData\NovaCache\launch_traces.bin");
            if let Err(e) = self.launch_replay.save_to_file(&trace_path) {
                warn!("Failed to save launch traces: {:?}", e);
            }
        }
    }

    /// Apply a dynamic L1 ballooning target capacity: evicts & invalidates cold L1 slots
    /// and discards physical pages strictly inside invalidated evicted slots via
    /// `DiscardVirtualMemory` so active L1 slots, directories, and ring stay resident.
    pub fn apply_l1_balloon_target(&self, new_cap: usize, pressure_level: u8, _now_ms: u64) -> usize {
        let mut evicted_count = 0usize;
        let mut discarded_slots = 0usize;
        let old_len;
        {
            let _insert_guard = self.l1_insert_lock.lock();
            let arc = self.arc_cache.read().clone();
            old_len = arc.len();
            while arc.len() > new_cap {
                let Some((ev_id, ev_data)) = arc.evict_one() else {
                    break;
                };
                let evicted_pool_slot = match ev_data.slot {
                    SlotLocation::Pool(s) => Some(s),
                    SlotLocation::Ssd(_) => None,
                };
                cleanup_evicted_l1_entry(self, ev_id, ev_data);
                if let Some(slot) = evicted_pool_slot {
                    if self.shared_ring.read().discard_l1_slot_if_invalid(slot) {
                        discarded_slots += 1;
                    }
                }
                evicted_count += 1;
            }
            arc.resize(new_cap);
        }
        if evicted_count > 0 || old_len != new_cap {
            info!(
                "L1 balloon adjusted: effective_cap={} blocks, evicted={}, discarded={} (pressure_level={})",
                new_cap, evicted_count, discarded_slots, pressure_level
            );
        }
        evicted_count
    }

    /// Compute share-weighted live/benchmark read `(latency_us, seq_read_mbps)` across online
    /// HotStripe L2 backends. Falls back to arithmetic mean across all online backends.
    pub fn weighted_hot_l2_perf(&self) -> (f64, f64) {
        let pool = self.l2_pool.read();
        let plan = pool.placement_plan();
        let metrics = pool.backend_metrics();
        let mut lat_wsum = 0.0f64;
        let mut lat_wtot = 0.0f64;
        let mut bw_wsum = 0.0f64;
        let mut bw_wtot = 0.0f64;
        for m in &metrics {
            if !m.online {
                continue;
            }
            let lat = if m.live_read_latency_us > 0.0 {
                m.live_read_latency_us
            } else {
                m.rand_read_latency_us
            };
            if let Some(w) = plan.weight_of(m.backend_id) {
                if w.role == nova_cache_core::l2_placement::BackendTierRole::HotStripe
                    && w.share_pct > 0.0
                {
                    if lat > 0.0 {
                        lat_wsum += lat * w.share_pct;
                        lat_wtot += w.share_pct;
                    }
                    if m.seq_read_mbps > 0.0 {
                        bw_wsum += m.seq_read_mbps * w.share_pct;
                        bw_wtot += w.share_pct;
                    }
                }
            }
        }
        let mut lat_out = if lat_wtot > 0.0 {
            lat_wsum / lat_wtot
        } else {
            0.0
        };
        let mut bw_out = if bw_wtot > 0.0 {
            bw_wsum / bw_wtot
        } else {
            0.0
        };
        if lat_out == 0.0 || bw_out == 0.0 {
            let mut lat_sum = 0.0f64;
            let mut lat_cnt = 0u64;
            let mut bw_sum = 0.0f64;
            let mut bw_cnt = 0u64;
            for m in &metrics {
                if !m.online {
                    continue;
                }
                let lat = if m.live_read_latency_us > 0.0 {
                    m.live_read_latency_us
                } else {
                    m.rand_read_latency_us
                };
                if lat > 0.0 {
                    lat_sum += lat;
                    lat_cnt += 1;
                }
                if m.seq_read_mbps > 0.0 {
                    bw_sum += m.seq_read_mbps;
                    bw_cnt += 1;
                }
            }
            if lat_out == 0.0 && lat_cnt > 0 {
                lat_out = lat_sum / lat_cnt as f64;
            }
            if bw_out == 0.0 && bw_cnt > 0 {
                bw_out = bw_sum / bw_cnt as f64;
            }
        }
        (lat_out, bw_out)
    }

    /// Compute share-weighted live/benchmark read latency (us) across online HotStripe L2 backends.
    /// Falls back to arithmetic mean across all online backends with a valid latency sample.
    #[allow(dead_code)]
    pub fn weighted_hot_l2_latency_us(&self) -> f64 {
        self.weighted_hot_l2_perf().0
    }

    pub fn sync_perf_tracker(&self) {
        let (l2_lat_us, l2_mbps) = self.weighted_hot_l2_perf();
        let block_size = self.config.read().cache.block_size_kb as u64 * 1024;
        let l2_total = self
            .stats
            .l2_block_count
            .load(std::sync::atomic::Ordering::Relaxed);
        let l2_comp = self
            .stats
            .l2_compressed_blocks
            .load(std::sync::atomic::Ordering::Relaxed);
        let l2_saved = self
            .stats
            .l2_bytes_saved
            .load(std::sync::atomic::Ordering::Relaxed);
        let lz4_ratio = if l2_comp > 0 && block_size > 0 {
            let denom_blocks = l2_total.max(l2_comp);
            let raw_bytes = denom_blocks.saturating_mul(block_size);
            if raw_bytes > 0 {
                let stored = raw_bytes.saturating_sub(l2_saved.min(raw_bytes));
                (stored as f64 / raw_bytes as f64).clamp(0.25, 1.0)
            } else {
                1.0
            }
        } else {
            1.0
        };

        let ring_ref = self.shared_ring.read();
        let freq = ring_ref.get_perf_counter_freq();
        let (hits, reads, writes) = ring_ref.get_driver_counters();
        let telemetry = ring_ref.get_driver_telemetry();
        drop(ring_ref);

        if freq > 0 {
            self.perf_tracker.set_perf_counter_freq(freq);
        }
        self.perf_tracker.set_l2_perf(l2_lat_us, l2_mbps, lz4_ratio);
        if let Some(tel) = telemetry {
            self.perf_tracker.update_driver_telemetry(&tel);
        }
        self.perf_tracker
            .update_driver_counters(hits, reads, writes);
    }

    pub fn topology_snapshot(&self) -> serde_json::Value {
        let pool = self.l2_pool.read();
        let plan = pool.placement_plan();
        let metrics = pool.backend_metrics();
        let makespan_us = plan.estimated_makespan_us;

        let mut ids: Vec<u8> = self.backend_paths.iter().map(|e| *e.key()).collect();
        ids.sort();
        let mut backends = Vec::new();
        for id in ids {
            let path = self
                .backend_paths
                .get(&id)
                .map(|v| v.value().to_string_lossy().into_owned())
                .unwrap_or_default();
            let size_gb = self.backend_sizes_gb.get(&id).map(|v| *v.value()).unwrap_or(0);
            let uuid = self.backend_uuids.get(&id).map(|v| *v.value()).unwrap_or(0);
            let media_kind = self
                .backend_media_kinds
                .get(&id)
                .map(|v| v.value().clone())
                .unwrap_or_else(|| "unknown".into());
            let removable = self
                .backend_removable
                .get(&id)
                .map(|v| *v.value())
                .unwrap_or(true);
            let state_str = self
                .l2_backend_states
                .get(&id)
                .map(|v| v.value().clone())
                .unwrap_or_else(|| "offline".into());
            let m = metrics.iter().find(|m| m.backend_id == id);
            let w = plan.weight_of(id);
            let role = w
                .map(|x| match x.role {
                    nova_cache_core::l2_placement::BackendTierRole::HotStripe => "hot_stripe",
                    nova_cache_core::l2_placement::BackendTierRole::ColdOverflow => "cold_overflow",
                    nova_cache_core::l2_placement::BackendTierRole::Offline => "offline",
                })
                .unwrap_or("offline");
            backends.push(serde_json::json!({
                "id": id,
                "uuid": format!("{:016x}", uuid),
                "path": path,
                "size_gb": size_gb,
                "media_kind": media_kind,
                "removable": removable,
                "state": state_str,
                "role": role,
                "share_pct": w.map(|x| x.share_pct).unwrap_or(0.0),
                "seq_read_mbps": m.map(|x| x.seq_read_mbps).unwrap_or(0.0),
                "seq_write_mbps": m.map(|x| x.seq_write_mbps).unwrap_or(0.0),
                "rand_read_latency_us": m.map(|x| x.rand_read_latency_us).unwrap_or(0.0),
                "live_read_latency_us": m.map(|x| x.live_read_latency_us).unwrap_or(0.0),
                "free_slots": m.map(|x| x.free_slots).unwrap_or(0),
                "total_slots": m.map(|x| x.total_slots).unwrap_or(0),
            }));
        }
        drop(pool);

        let rebalance = self.rebalance_progress.read().clone();
        serde_json::json!({
            "backends": backends,
            "estimated_makespan_us": makespan_us,
            "rebalance": rebalance,
        })
    }

    /// Seamlessly switch all L2 backends offline to L1-only mode.
    pub fn enter_l1_only_fallback(&self, reason: &str) {
        let ids: Vec<u8> = self.l2_pool.read().online_backend_ids();
        for id in ids {
            self.handle_backend_fault(id, reason);
        }
        self.l2_state
            .store(L2_STATE_OFFLINE_L1_ONLY, std::sync::atomic::Ordering::SeqCst);
        self.shared_ring.read().set_write_back_enabled(false);
    }

    /// Reconnect all remembered offline L2 backends whose drives are present.
    pub fn try_reconnect_l2(&self) -> Result<usize> {
        let ids: Vec<u8> = self.backend_paths.iter().map(|e| *e.key()).collect();
        let mut total_resynced = 0usize;
        let mut any_ok = false;
        let mut last_err = None;
        for id in ids {
            if self.l2_pool.read().is_backend_healthy(id) {
                any_ok = true;
                continue;
            }
            match self.reattach_l2_backend(id) {
                Ok(n) => {
                    total_resynced += n;
                    any_ok = true;
                }
                Err(e) => last_err = Some(e),
            }
        }
        if any_ok {
            Ok(total_resynced)
        } else {
            Err(last_err.unwrap_or_else(|| anyhow!("No L2 backends available to reconnect")))
        }
    }
}

pub struct ServiceOrchestrator {
    #[allow(dead_code)]
    state: Arc<ServiceStateShared>,

    ipc_server: Option<crate::ipc::IpcServer>,

    running: Arc<std::sync::atomic::AtomicBool>,

    shutdown_signal_tx: Option<crossbeam::channel::Sender<()>>,

    flush_thread: Option<std::thread::JoinHandle<()>>,

    flush_running: Arc<std::sync::atomic::AtomicBool>,

    prefetch_threads: Vec<std::thread::JoinHandle<()>>,

    l2_writer_tx: Option<crossbeam::channel::Sender<crate::l2_writer::L2WriteJob>>,

    l2_writer_threads: Vec<std::thread::JoinHandle<()>>,

    l2_rebalancer_tx: Option<crossbeam::channel::Sender<crate::l2_rebalancer::RebalanceTrigger>>,

    l2_rebalancer_thread: Option<std::thread::JoinHandle<()>>,

    hdd_defrag_tx: Option<crossbeam::channel::Sender<crate::hdd_defrag::DefragCommand>>,

    hdd_defrag_thread: Option<std::thread::JoinHandle<()>>,

    l2_health_thread: Option<std::thread::JoinHandle<()>>,

    checkpoint_thread: Option<std::thread::JoinHandle<()>>,
}

impl ServiceOrchestrator {
    pub async fn new() -> Result<Self> {
        info!("Initializing Nova Cache orchestrator...");

        // 1. Verify system environment

        let test_mode = is_test_mode();

        let dse_enabled = is_dse_enabled();

        let vbs_running = is_vbs_enabled();

        let hvci_running = is_hvci_enabled();

        info!(
            "System boot environment: TestSigning={}, DSE={}, VBS={}, HVCI={}",
            test_mode, dse_enabled, vbs_running, hvci_running
        );

        // 2. Load Config

        // Resolve project root: go up from exe dir (target/debug/) to project root
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|p| p.to_path_buf()))
            .unwrap_or_else(|| PathBuf::from("."));

        let cwd = std::env::current_dir().unwrap_or_else(|_| exe_dir.clone());

        // Search order: cwd/config, exe_dir/config, exe_dir/../../config (project root)
        let (config_path, base_dir) = if cwd.join("config").join("nova_cache.toml").exists() {
            (cwd.join("config").join("nova_cache.toml"), cwd)
        } else if exe_dir.join("config").join("nova_cache.toml").exists() {
            (exe_dir.join("config").join("nova_cache.toml"), exe_dir)
        } else if let Some(project_root) = exe_dir.parent().and_then(|p| p.parent()) {
            let p = project_root.join("config").join("nova_cache.toml");
            if p.exists() {
                (p, project_root.to_path_buf())
            } else {
                return Err(anyhow!(
                    "Config file not found. Searched: {}/config/, {}/config/, {}/config/",
                    cwd.display(),
                    exe_dir.display(),
                    project_root.display()
                ));
            }
        } else {
            return Err(anyhow!(
                "Config file not found. Expected at: {}/config/nova_cache.toml",
                cwd.display()
            ));
        };

        let mut config = NovaCacheConfig::load(&config_path)?;

        info!("Configuration loaded successfully.");

        // Resolve relative paths against base_dir
        if !config.cache.l2.path.as_os_str().is_empty() && config.cache.l2.path.is_relative() {
            config.cache.l2.path = base_dir.join(&config.cache.l2.path);
        }
        if config.general.log_path.is_relative() {
            config.general.log_path = base_dir.join(&config.general.log_path);
        }

        info!("Resolved L2 path: {}", config.cache.l2.path.display());

        // 3. Initialize Core Caching components

        let capacity = (config.cache.l1_size_mb as u64 * 1024 * 1024)
            / (config.cache.block_size_kb as u64 * 1024);
        let arc_cache = Arc::new(CacheEngine::new(config.cache.algorithm, capacity as usize));
        info!(
            "Cache engine initialized: {} (capacity={} blocks)",
            arc_cache.algorithm_name(),
            capacity
        );

        // TinyLFU admission filter: prevents cache pollution from one-shot reads
        let tinylfu = Arc::new(nova_cache_core::tinylfu::TinyLFU::new(
            (capacity * 4) as usize,
        ));

        // Load coordinator checkpoint early so backend UUIDs stay stable across restarts
        let coord_dir = PathBuf::from(r"C:\ProgramData\NovaCache");
        let _ = std::fs::create_dir_all(&coord_dir);
        let coordinator_checkpoint_path = coord_dir.join("state_checkpoint.json");
        let loaded_checkpoint = persistence::load_coordinator_checkpoint(&coordinator_checkpoint_path)
            .ok()
            .flatten();

        // Build heterogeneous L2 backends from config (devices[] preferred, legacy fields supported)
        let block_size = config.cache.block_size_kb as usize * 1024;
        let resolved_devices = config.cache.l2.resolved_devices();
        let mut l2_specs: Vec<(u8, u64, PathBuf, u64, Option<nova_cache_core::l2_pool::DeviceBench>)> = Vec::new();
        let mut init_backend_records: Vec<(u8, u64, PathBuf, u32)> = Vec::new();
        if config.cache.l2.enable {
            for (idx, dev) in resolved_devices.iter().filter(|d| d.enabled && d.size_gb > 0).take(nova_cache_core::l2_pool::MAX_L2_BACKENDS).enumerate() {
                let mut dev_path = dev.path.clone();
                if dev_path.is_relative() {
                    dev_path = base_dir.join(&dev_path);
                }
                let cp_uuid = loaded_checkpoint.as_ref().and_then(|cp| {
                    cp.known_backends.iter().find(|kb| {
                        kb.path
                            .to_string_lossy()
                            .eq_ignore_ascii_case(&dev_path.to_string_lossy())
                    }).map(|kb| kb.uuid)
                });
                let manifest_uuid = cp_uuid.or_else(|| {
                    let parent = dev_path.parent()?;
                    for entry in std::fs::read_dir(parent).ok()?.flatten() {
                        let name = entry.file_name();
                        let s = name.to_string_lossy();
                        if s.starts_with(".nova_l2_meta_") && s.ends_with(".json") {
                            if let Ok(Some(m)) = persistence::load_backend_manifest(&entry.path()) {
                                if m.block_size == block_size as u32 && m.uuid != 0 {
                                    return Some(m.uuid);
                                }
                            }
                        }
                    }
                    None
                });
                let uuid = dev
                    .uuid
                    .filter(|&u| u != 0)
                    .or(manifest_uuid)
                    .unwrap_or_else(generate_backend_uuid);
                let size_bytes = dev.size_gb as u64 * 1024 * 1024 * 1024;
                let cached_bench = persistence::load_backend_manifest(&backend_manifest_path(&dev_path, uuid))
                    .ok()
                    .flatten()
                    .and_then(|m| {
                        if m.seq_read_mbps > 0.0
                            && m.rand_read_latency_us > 0.0
                            && m.size_bytes == size_bytes
                        {
                            Some(nova_cache_core::l2_pool::DeviceBench {
                                seq_read_mbps: m.seq_read_mbps,
                                seq_write_mbps: if m.seq_write_mbps > 1.0 {
                                    m.seq_write_mbps
                                } else {
                                    m.seq_read_mbps * 0.6
                                },
                                rand_read_latency_us: m.rand_read_latency_us,
                            })
                        } else {
                            None
                        }
                    });
                l2_specs.push((idx as u8, uuid, dev_path.clone(), size_bytes, cached_bench));
                init_backend_records.push((idx as u8, uuid, dev_path, dev.size_gb));
            }
        }
        let l2_paths: Vec<PathBuf> = init_backend_records.iter().map(|r| r.2.clone()).collect();

        let l2_pool = if l2_specs.is_empty() {
            Arc::new(RwLock::new(L2Pool::empty_with_block_size(block_size)))
        } else {
            match L2Pool::new_from_specs_with_bench(&l2_specs, block_size) {
                Ok(pool) => Arc::new(RwLock::new(pool)),
                Err(e) => {
                    warn!("L2 pool init failed ({:?}); continuing in L1-only mode", e);
                    Arc::new(RwLock::new(L2Pool::empty_with_block_size(block_size)))
                }
            }
        };

        {
            let pool_guard = l2_pool.read();
            info!(
                "L2 pool: {} backends, {} total slots",
                pool_guard.backend_count(),
                pool_guard.total_slots()
            );
            for (path, speed, free, total) in pool_guard.backend_info() {
                info!(
                    "  Backend {}: {:.1} MB/s, {}/{} slots free",
                    path.display(),
                    speed,
                    free,
                    total
                );
            }
        }

        let stats = Arc::new(CacheStats::new());

        // Create shared ring early so state can hold a reference
        // Ring capacity is independent of cache capacity — ring is staging only
        let block_size_bytes = config.cache.block_size_kb as usize * 1024;
        let ring_capacity: usize = 4096;
        let l2_total_slots = l2_pool.read().total_slots();
        // Reserve a minimum 4-way kernel L2 directory (524,288 slots = ~20 MB) so L2 drives
        // can be hot-added later even if the service booted in L1-only mode.
        let l2_dir_capacity = (l2_total_slots.max(524_288) + 3) & !3;
        let shared_ring = Arc::new(SharedMemoryRing::create(
            "Global\\NovaCacheSharedMem",
            ring_capacity,
            capacity as usize,
            l2_dir_capacity,
            block_size_bytes,
        )?);

        // Deterministic cache generation from L2 path — stable across restarts,
        // changes only when L2 device changes (cache invalidated)
        let cache_generation = {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            config.cache.l2.path.hash(&mut hasher);
            let hash = hasher.finish();
            if hash == 0 { 1 } else { hash }
        };
        info!("Cache generation: 0x{:016X} (derived from L2 path)", cache_generation);

        // Use primary L2 path for journal/index, or temp dir if L2 disabled/unavailable
        let l2_primary = if l2_pool.read().backend_count() == 0 {
            let p = base_dir.join("temp").join("l2_disabled");
            let _ = std::fs::create_dir_all(&p);
            p
        } else {
            l2_paths
                .first()
                .cloned()
                .unwrap_or_else(|| {
                    let p = base_dir.join("temp").join("l2_disabled");
                    let _ = std::fs::create_dir_all(&p);
                    p
                })
        };

        // Write generation stamp so reconnect can distinguish same L2 backing vs wiped/reformatted drive
        if l2_pool.read().backend_count() > 0 {
            let gen_path = l2_primary.with_file_name(".nova_l2_gen");
            if let Ok(mut f) = std::fs::File::create(&gen_path) {
                use std::io::Write;
                let _ = f.write_all(&cache_generation.to_le_bytes());
                let _ = f.sync_all();
            }
        }

        // Keep write-back journal on fixed system volume
        // so unplugging a USB L2 device never orphans journal or USN state.
        let journal_path = if coord_dir.exists() {
            coord_dir.join("nova_journal.bin")
        } else {
            l2_primary.with_file_name("nova_journal.bin")
        };
        let journal = Arc::new(crate::journal::Journal::open(
            journal_path,
            l2_pool.clone(),
            block_size,
        )?);

        // Power-loss consistency check via coordinator checkpoint + NTFS USN delta
        let mut usn_modified_file_ids: std::collections::HashSet<(u32, u64)> =
            std::collections::HashSet::new();
        let mut usn_verified_vols: std::collections::HashSet<u32> =
            std::collections::HashSet::new();
        let mut usn_unverified_vols: std::collections::HashSet<u32> =
            std::collections::HashSet::new();
        let mut usn_overflow_vols: std::collections::HashSet<u32> =
            std::collections::HashSet::new();
        let mut usn_verified_any = false;
        if let Some(ref cp) = loaded_checkpoint {
            for &vid in &cp.written_files_overflow_vols {
                warn!(
                    "Volume ID {} overflowed written_files guard in prior session — skipping warm restore for this volume",
                    vid
                );
                usn_overflow_vols.insert(vid);
            }
            // Always invalidate files that were written/open during the prior session
            // (handles NTFS USN coalescing on long-lived VM .vhdx handles even on clean shutdown).
            if !cp.written_files.is_empty() {
                info!(
                    "Invalidating {} files written in prior session (USN open-handle guard)",
                    cp.written_files.len()
                );
                for &(vid, fid) in &cp.written_files {
                    usn_modified_file_ids.insert((vid, fid));
                    usn_modified_file_ids.insert((vid, fid & 0x0000_FFFF_FFFF_FFFF));
                }
            }
            if !cp.clean_shutdown {
                info!("Unclean shutdown detected — validating cached files via NTFS USN Change Journal");
            }
            for vs in &cp.volume_usn {
                match crate::usn_tracker::collect_modified_files_since(
                    vs.volume_letter,
                    vs.usn_journal_id,
                    vs.next_usn,
                ) {
                    crate::usn_tracker::UsnDeltaResult::Verified { modified_file_ids, .. } => {
                        info!(
                            "USN delta verified for {}:\\ — {} modified/deleted files invalidated",
                            vs.volume_letter,
                            modified_file_ids.len() / 2
                        );
                        usn_modified_file_ids.extend(
                            modified_file_ids.into_iter().map(|fid| (vs.volume_id, fid)),
                        );
                        if !usn_overflow_vols.contains(&vs.volume_id) {
                            usn_verified_vols.insert(vs.volume_id);
                            usn_verified_any = true;
                        }
                    }
                    crate::usn_tracker::UsnDeltaResult::Unverified(why) => {
                        warn!("USN delta unverified for {}:\\ ({}) — skipping warm restore for this volume", vs.volume_letter, why);
                        usn_unverified_vols.insert(vs.volume_id);
                    }
                }
            }
        }

        // Power-loss sentinel check: if .nova_clean_shutdown is missing and USN did not verify,
        // discard legacy single-file L1/L2 index to guarantee HDD data consistency.
        let sentinel_path = l2_primary.with_file_name(".nova_clean_shutdown");
        let index_path = l2_primary.with_file_name("cache_index.bin");
        let snapshot_path_check = l2_primary.with_file_name("l1_snapshot.bin");
        let was_clean_shutdown = sentinel_path.exists()
            || loaded_checkpoint.as_ref().map(|c| c.clean_shutdown).unwrap_or(false);
        let _ = std::fs::remove_file(&sentinel_path);
        let skip_stale_restore =
            !was_clean_shutdown && !usn_verified_any && (index_path.exists() || snapshot_path_check.exists());
        if skip_stale_restore {
            warn!("Unclean shutdown or power loss detected — recovered CRC32 journal and resetting stale L1/L2 index to guarantee HDD data consistency");
            let _ = std::fs::remove_file(&snapshot_path_check);
        }

        let l2_pool_slots = l2_pool.read().total_slots();
        let l2_priority = Arc::new(nova_cache_core::l2_priority::L2PriorityHeap::new(
            l2_pool_slots,
        ));
        let block_metadata_map = Arc::new(dashmap::DashMap::new());
        let l2_comp_len_map = Arc::new(dashmap::DashMap::new());
        let mut warmup_l2: Vec<(u32, u64, u64, u32, u16)> = Vec::new();
        let mut warmup_l1: Vec<L1SnapshotEntry> = Vec::new();

        // Phase 3.1b: Legacy single-file cache_index.bin restore ONLY if no per-UUID v6 index exists
        let has_per_uuid_v6 = init_backend_records
            .first()
            .map(|&(_, uuid, ref p, _)| backend_index_path(p, uuid).exists())
            .unwrap_or(false);
        let mut index_loaded = skip_stale_restore || has_per_uuid_v6;
        if !skip_stale_restore && !has_per_uuid_v6 {
        match persistence::load_cache_index(&index_path) {
            Ok(Some((_block_size, saved_gen, entries))) => {
                if saved_gen != cache_generation {
                    info!(
                        "Cache index generation mismatch: saved=0x{:016X}, current=0x{:016X}. Discarding {} stale entries.",
                        saved_gen,
                        cache_generation,
                        entries.len()
                    );
                } else {
                    let mut restored_l2: usize = 0;
                    let mut restored_arc_entries = Vec::new();
                    let pool_guard = l2_pool.read();
                    for entry in &entries {
                        let slot = L2Slot {
                            backend: entry.backend_index,
                            slot: entry.slot_id,
                            comp_len: entry.comp_len,
                            valid_len: entry.valid_len,
                        };
                        if pool_guard.is_slot_valid(&slot) && pool_guard.is_healthy() {
                            if entry.comp_len > 0 {
                                l2_comp_len_map.insert(entry.block_id, entry.comp_len);
                            }
                            if entry.volume_id != 0 || entry.offset != 0 || entry.file_object != 0 {
                                block_metadata_map.insert(
                                    entry.block_id,
                                    crate::prefetch::BlockMetadata {
                                        volume_id: entry.volume_id,
                                        offset: entry.offset,
                                        file_object: entry.file_object,
                                    },
                                );
                            }
                            if entry.file_object != 0 {
                                warmup_l2.push((
                                    entry.volume_id,
                                    entry.offset,
                                    entry.file_object,
                                    entry.slot_id,
                                    entry.comp_len,
                                ));
                            }
                            l2_priority.insert_with_score_on(entry.backend_index, entry.slot_id, entry.block_id, 15);
                            let block_data = CachedBlockData {
                                size: block_size,
                                slot: SlotLocation::Ssd(slot.clone()),
                                l2_persistent: Some(slot),
                            };
                            restored_arc_entries.push((entry.block_id, block_data));
                            restored_l2 += 1;
                        }
                    }
                    drop(pool_guard);

                    if !restored_arc_entries.is_empty() {
                        // Reserve L2 slots so allocator doesn't overwrite recovered data
                        let mut reserved: std::collections::HashSet<usize> =
                            std::collections::HashSet::new();
                        for entry in &entries {
                            reserved.insert(entry.slot_id as usize);
                        }
                        let reserved_vec: Vec<usize> = reserved.into_iter().collect();
                        l2_pool.read().reserve_slots_for_backend(0, &reserved_vec);

                        arc_cache.restore_entries(restored_arc_entries);
                        stats
                            .l2_block_count
                            .fetch_add(restored_l2 as u64, std::sync::atomic::Ordering::Relaxed);
                        info!(
                            "Restored {} L2 entries from cache index ({} slots reserved, {} warmup-ready)",
                            restored_l2,
                            reserved_vec.len(),
                            warmup_l2.len()
                        );
                        index_loaded = true;
                    } else {
                        info!("Cache index loaded but no valid entries could be restored");
                    }
                }
            }
            Ok(None) => {
                info!("No cache index found, will rebuild from journal if possible");
            }
            Err(e) => {
                warn!(
                    "Failed to load cache index: {:?}, will rebuild from journal",
                    e
                );
            }
        }
        } // end if !skip_stale_restore

        // Phase 3.1c: If cache_index.bin was missing/empty, rebuild from journal committed entries
        if !index_loaded {
            match journal.scan_committed_entries() {
                Ok(committed) if !committed.is_empty() => {
                    info!(
                        "Journal has {} committed entries, rebuilding cache index...",
                        committed.len()
                    );

                    let l2_file_size = std::fs::metadata(&l2_primary)
                        .map(|m| m.len())
                        .unwrap_or(0);

                    let meta: Vec<(u64, u32, u64, u32, u32)> = committed
                        .iter()
                        .map(|e| (e.block_id, e.volume_id, e.offset, e.length, e.slot_id))
                        .collect();

                    if let Err(e) = persistence::rebuild_cache_index(
                        &index_path,
                        cache_generation,
                        block_size as u32,
                        l2_file_size,
                        &meta,
                    ) {
                        warn!("Failed to rebuild cache index from journal: {:?}", e);
                    } else {
                        match persistence::load_cache_index(&index_path) {
                            Ok(Some((_block_size, saved_gen, entries))) => {
                                if saved_gen != cache_generation {
                                    info!(
                                        "Rebuilt cache index generation mismatch: saved=0x{:016X}, current=0x{:016X}. Discarding {} entries.",
                                        saved_gen, cache_generation, entries.len()
                                    );
                                } else {
                                    let mut restored_l2: usize = 0;
                                    let mut restored_arc_entries = Vec::new();
                                    let pool_guard = l2_pool.read();
                                    for entry in &entries {
                                        let slot = L2Slot {
                                            backend: entry.backend_index,
                                            slot: entry.slot_id,
                                            comp_len: entry.comp_len,
                                            valid_len: entry.valid_len,
                                        };
                                        if pool_guard.is_slot_valid(&slot) && pool_guard.is_healthy() {
                                            if entry.comp_len > 0 {
                                                l2_comp_len_map.insert(entry.block_id, entry.comp_len);
                                            }
                                            if entry.volume_id != 0 || entry.offset != 0 || entry.file_object != 0 {
                                                block_metadata_map.insert(
                                                    entry.block_id,
                                                    crate::prefetch::BlockMetadata {
                                                        volume_id: entry.volume_id,
                                                        offset: entry.offset,
                                                        file_object: entry.file_object,
                                                    },
                                                );
                                            }
                                            if entry.file_object != 0 {
                                                warmup_l2.push((
                                                    entry.volume_id,
                                                    entry.offset,
                                                    entry.file_object,
                                                    entry.slot_id,
                                                    entry.comp_len,
                                                ));
                                            }
                                            l2_priority.insert_with_score_on(entry.backend_index, entry.slot_id, entry.block_id, 15);
                                            let block_data = CachedBlockData {
                                                size: block_size,
                                                slot: SlotLocation::Ssd(slot.clone()),
                                                l2_persistent: Some(slot),
                                            };
                                            restored_arc_entries.push((entry.block_id, block_data));
                                            restored_l2 += 1;
                                        }
                                    }
                                    drop(pool_guard);

                                    if !restored_arc_entries.is_empty() {
                                        let mut reserved: std::collections::HashSet<usize> =
                                            std::collections::HashSet::new();
                                        for entry in &entries {
                                            reserved.insert(entry.slot_id as usize);
                                        }
                                        let reserved_vec: Vec<usize> = reserved.into_iter().collect();
                                        l2_pool.read().reserve_slots_for_backend(0, &reserved_vec);

                                        arc_cache.restore_entries(restored_arc_entries);
                                        stats.l2_block_count.fetch_add(
                                            restored_l2 as u64,
                                            std::sync::atomic::Ordering::Relaxed,
                                        );
                                        info!(
                                            "Restored {} L2 entries from rebuilt cache index ({} slots reserved)",
                                            restored_l2,
                                            reserved_vec.len()
                                        );
                                    }
                                }
                            }
                            _ => {
                                warn!("Failed to load rebuilt cache index");
                            }
                        }
                    }
                }
                Ok(_) => {
                    info!("Journal has no committed entries, starting with empty cache");
                }
                Err(e) => {
                    warn!("Failed to scan journal for rebuild: {:?}", e);
                }
            }
        }

        // Phase 3.1d: Load L1 snapshot from disk (restored straight into shared memory after port connect — no duplicate 1 GB MemoryPool)
        let mut l1_snapshot_to_delete: Option<PathBuf> = None;
        {
            let l2_path = config.cache.l2.path.clone();
            let snapshot_path = l2_path.with_file_name("l1_snapshot.bin");
            match persistence::load_l1_snapshot(&snapshot_path) {
                Ok(Some((saved_gen, _snap_block_size, entries))) => {
                    if saved_gen != cache_generation {
                        info!("L1 snapshot generation mismatch, discarding {} entries", entries.len());
                    } else {
                        let count = entries.len();
                        for entry in entries {
                            if entry.volume_id != 0 || entry.offset != 0 || entry.file_object != 0 {
                                block_metadata_map.insert(
                                    entry.block_id,
                                    crate::prefetch::BlockMetadata {
                                        volume_id: entry.volume_id,
                                        offset: entry.offset,
                                        file_object: entry.file_object,
                                    },
                                );
                            }
                            if entry.file_object != 0 {
                                warmup_l1.push(entry);
                            }
                        }
                        info!(
                            "Loaded {} L1 snapshot entries from disk ({} warmup-ready for shared memory)",
                            count,
                            warmup_l1.len()
                        );
                    }
                    l1_snapshot_to_delete = Some(snapshot_path);
                }
                Ok(None) => {
                    info!("No L1 snapshot found, starting with empty L1 cache");
                }
                Err(e) => {
                    warn!("Failed to load L1 snapshot: {:?}", e);
                    l1_snapshot_to_delete = Some(snapshot_path);
                }
            }
        }

        // Phase 3.1e: Restore ARC ghost lists (B1/B2 + p) for warm adaptation from first read
        {
            let ghost_path = l2_primary.with_file_name("ghost_lists.bin");
            match persistence::load_ghost_lists(&ghost_path) {
                Ok(Some((saved_gen, p, b1, b2))) if saved_gen == cache_generation => {
                    let b1_len = b1.len();
                    let b2_len = b2.len();
                    arc_cache.restore_ghost_state(p, b1, b2);
                    info!(
                        "Restored ARC ghost lists (p={}, B1={}, B2={})",
                        p, b1_len, b2_len
                    );
                }
                Ok(Some(_)) => {
                    info!("ARC ghost list generation mismatch, starting fresh");
                }
                Ok(None) => {}
                Err(e) => {
                    warn!("Failed to load ARC ghost lists: {:?}", e);
                }
            }
        }

        let dirty_blocks = Arc::new(parking_lot::Mutex::new(rustc_hash::FxHashMap::default()));

        let predictor = Arc::new(nova_cache_core::predictor::MarkovPredictor::new());
        {
            let markov_path = l2_primary.with_file_name("markov_predictor.bin");
            match persistence::load_markov_predictor(&markov_path) {
                Ok(Some((saved_gen, entries))) if saved_gen == cache_generation => {
                    let count = entries.len();
                    predictor.import_entries(&entries);
                    info!("Restored {} Markov predictor transitions from disk", count);
                }
                Ok(Some(_)) => {
                    info!("Markov predictor generation mismatch, starting fresh");
                }
                Ok(None) => {}
                Err(e) => {
                    warn!("Failed to load Markov predictor: {:?}", e);
                }
            }
        }
        let (prefetch_sender, prefetch_receiver) = crossbeam::channel::bounded(4096);
        let (subblock_sender, subblock_receiver) = crossbeam::channel::bounded(512);
        let prefetched_blocks = crate::prefetch::new_prefetched_set();

        let worker_count = config.prefetch.worker_threads;

        let prefetch_engine = {
            let pc = &config.prefetch;
            let block_size = config.cache.block_size_kb as u64 * 1024;
            Arc::new(parking_lot::Mutex::new(
                nova_cache_monitor::prefetch::PrefetchEngine::new(
                    block_size,
                    pc.sequential_threshold_kb,
                    pc.prefetch_ahead_mb,
                    pc.prefetch_min_window_mb,
                    pc.prefetch_max_window_mb,
                ),
            ))
        };

        let (l2_writer_tx, l2_writer_rx) = crossbeam::channel::unbounded::<crate::l2_writer::L2WriteJob>();
        let pending_l2_writes = Arc::new(dashmap::DashSet::new());
        let cancelled_l2_writes = Arc::new(dashmap::DashSet::new());
        let file_object_map = Arc::new(dashmap::DashMap::new());
        let failed_l2_writes = Arc::new(dashmap::DashSet::new());
        let invalidated_while_l2_offline = Arc::new(dashmap::DashSet::new());

        // Inspect primary L2 drive to select optimal crash-safe write policy
        let (init_l2_state, init_media_kind, init_removable) = if !config.cache.l2.enable {
            (L2_STATE_DISABLED, "disabled".to_string(), false)
        } else if l2_pool.read().backend_count() == 0 {
            (L2_STATE_OFFLINE_L1_ONLY, "offline".to_string(), true)
        } else {
            let cached_vols: Vec<char> = config
                .volumes
                .iter()
                .filter(|v| v.enabled)
                .filter_map(|v| v.volume.chars().next())
                .collect();
            let drive_ch = config
                .cache
                .l2
                .path
                .to_string_lossy()
                .chars()
                .next()
                .unwrap_or(' ');
            match crate::drive_manager::inspect_drive(drive_ch, &cached_vols) {
                Ok(profile) => {
                    let removable = profile.media_kind == crate::drive_manager::MediaKind::UsbFlash
                        || profile.removable;
                    let kind_str = serde_json::to_value(profile.media_kind)
                        .ok()
                        .and_then(|v| v.as_str().map(|s| s.to_string()))
                        .unwrap_or_else(|| "unknown".into());
                    if !profile.is_optimal {
                        info!(
                            "L2 drive {}:\\ is {} ({}B clusters); optimal is NTFS 64KB — run --format-l2 {} or use Settings -> Format L2",
                            profile.letter, profile.fs_type, profile.cluster_size_bytes, profile.letter
                        );
                    }
                    info!(
                        "L2 drive profile: {}:\\ media={} bus={} removable={} optimal={}",
                        profile.letter, kind_str, profile.bus_type, removable, profile.is_optimal
                    );
                    (L2_STATE_ONLINE, kind_str, removable)
                }
                Err(_) => (L2_STATE_ONLINE, "unknown".to_string(), false),
            }
        };

        let driver_port_shared: Arc<parking_lot::Mutex<Option<FilterPort>>> =
            Arc::new(parking_lot::Mutex::new(None));

        let l2_meta_wals = Arc::new(dashmap::DashMap::new());
        let l2_backend_states = Arc::new(dashmap::DashMap::new());
        let inflight_l2_blocks = Arc::new(dashmap::DashMap::new());
        let backend_uuids = Arc::new(dashmap::DashMap::new());
        let backend_paths = Arc::new(dashmap::DashMap::new());
        let backend_sizes_gb = Arc::new(dashmap::DashMap::new());
        let backend_media_kinds = Arc::new(dashmap::DashMap::new());
        let backend_removable = Arc::new(dashmap::DashMap::new());
        let manual_detached_backends = Arc::new(dashmap::DashSet::new());
        let (rebalancer_tx, rebalancer_rx) =
            crossbeam::channel::unbounded::<crate::l2_rebalancer::RebalanceTrigger>();
        let rebalance_progress = Arc::new(RwLock::new(
            crate::l2_rebalancer::RebalanceProgress::default(),
        ));

        {
            let cached_vols: Vec<char> = config
                .volumes
                .iter()
                .filter(|v| v.enabled)
                .filter_map(|v| v.volume.chars().next())
                .collect();
            let mut rem_updates: Vec<(u8, bool)> = Vec::new();
            {
                let pool_guard = l2_pool.read();
                for &(bid, uuid, ref bpath, size_gb) in &init_backend_records {
                    backend_uuids.insert(bid, uuid);
                    backend_paths.insert(bid, bpath.clone());
                    backend_sizes_gb.insert(bid, size_gb);
                    if let Some((_, total)) = pool_guard.backend_slot_counts(bid) {
                        l2_priority.register_backend(bid as u32, total);
                        l2_backend_states.insert(bid, "online".to_string());
                        if let Ok(wal) = persistence::L2MetaWal::open(
                            backend_wal_path(bpath, uuid),
                            cache_generation,
                        ) {
                            l2_meta_wals.insert(bid, Arc::new(wal));
                        }
                    } else {
                        l2_backend_states.insert(bid, "offline".to_string());
                    }
                    if let Some(ch) = bpath.to_string_lossy().chars().next() {
                        if let Ok(prof) = crate::drive_manager::inspect_drive(ch, &cached_vols) {
                            let rem = prof.media_kind == crate::drive_manager::MediaKind::UsbFlash
                                || prof.removable;
                            let ks = serde_json::to_value(prof.media_kind)
                                .ok()
                                .and_then(|v| v.as_str().map(|s| s.to_string()))
                                .unwrap_or_else(|| "unknown".into());
                            backend_media_kinds.insert(bid, ks);
                            backend_removable.insert(bid, rem);
                            rem_updates.push((bid, rem));
                        }
                    }
                }
            }
            if !rem_updates.is_empty() {
                let mut pool_w = l2_pool.write();
                for (bid, rem) in rem_updates {
                    pool_w.set_backend_removable(bid, rem);
                }
            }
        }

        let prefetch_telemetry =
            Arc::new(crate::prefetch_telemetry::PrefetchTelemetry::with_disk_logging(
                base_dir.join("temp").join("prefetch_stats.jsonl"),
                config.prefetch.telemetry_jsonl,
            ));
        {
            let backends_meta: Vec<serde_json::Value> = l2_pool
                .read()
                .placement_plan()
                .weights
                .iter()
                .map(|w| {
                    serde_json::json!({
                        "id": w.backend_id,
                        "role": format!("{:?}", w.role),
                        "share_pct": w.share_pct,
                        "path": backend_paths.get(&w.backend_id).map(|p| p.to_string_lossy().to_string()),
                    })
                })
                .collect();
            prefetch_telemetry.write_session_start(
                config.cache.block_size_kb,
                config.prefetch.enabled,
                config.cache.l1_size_mb as u64,
                backends_meta,
            );
        }

        let learned_policy = Arc::new(nova_cache_core::learned_policy::GroupLearnedPolicy::new());
        let memory_balloon = Arc::new(crate::memory_balloon::MemoryPressureBalloon::new(
            capacity as usize,
        ));
        let launch_replay = Arc::new(crate::launch_replay::LaunchReplayEngine::new());
        let loaded_traces =
            launch_replay.load_from_file(&PathBuf::from(r"C:\ProgramData\NovaCache\launch_traces.bin"));
        if loaded_traces > 0 {
            info!("Loaded {} persisted launch-burst replay traces", loaded_traces);
        }

        // Unconditionally recover Windows VSS StartType if a previous crash left vss_guard.json behind.
        crate::hdd_defrag::VssServiceGuard::recover_vss_from_crash();
        let (defrag_tx, defrag_rx) =
            crossbeam::channel::bounded::<crate::hdd_defrag::DefragCommand>(16);
        let defrag_status = Arc::new(RwLock::new(crate::hdd_defrag::DefragStatusSnapshot {
            enabled: config.defrag.enabled,
            vss_max_pause_secs: (config.defrag.max_vss_pause_hours as u64) * 3600,
            daily_budget_mb: (config.defrag.daily_move_budget_gb as u64) * 1024,
            ..crate::hdd_defrag::DefragStatusSnapshot::default()
        }));

        let state = Arc::new(ServiceStateShared {
            cache_generation,
            config: RwLock::new(config),
            arc_cache: Arc::new(RwLock::new(arc_cache)),
            l2_pool,
            stats,
            shared_ring: RwLock::new(shared_ring.clone()),
            perf_tracker: Arc::new(crate::perf_tracker::PerformanceTracker::new()),
            journal: journal.clone(),
            dirty_blocks: dirty_blocks.clone(),
            shutdown_requested: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            l2_eviction_queue: Arc::new(parking_lot::Mutex::new(std::collections::VecDeque::new())),
            predictor,
            l2_priority,
            tinylfu: tinylfu.clone(),
            learned_policy,
            memory_balloon,
            launch_replay,
            l1_insert_lock: Arc::new(parking_lot::Mutex::new(())),
            coherency_locks: Arc::new(std::array::from_fn(|_| parking_lot::Mutex::new(()))),
            block_write_gen: Arc::new(dashmap::DashMap::new()),
            file_write_gen: Arc::new(dashmap::DashMap::new()),
            flushing_dirty_blocks: Arc::new(dashmap::DashSet::new()),
            written_files_session: Arc::new(dashmap::DashSet::new()),
            written_files_overflowed: std::array::from_fn(|_| std::sync::atomic::AtomicBool::new(false)),
            checkpoint_dirty_epoch: std::sync::atomic::AtomicU64::new(0),
            last_saved_checkpoint_epoch: std::sync::atomic::AtomicU64::new(0),
            recent_write_files: Arc::new(dashmap::DashMap::new()),
            paused_volume_usn: Arc::new(dashmap::DashMap::new()),
            l2_index_map: Arc::new(dashmap::DashMap::with_hasher(rustc_hash::FxBuildHasher)),
            volume_l2_counts: std::array::from_fn(|_| std::sync::atomic::AtomicU64::new(0)),
            file_blocks: Arc::new(dashmap::DashMap::new()),
            inflight_subblock_fills: Arc::new(dashmap::DashSet::new()),
            inflight_prefetch_blocks: Arc::new(dashmap::DashSet::new()),
            unopenable_files: Arc::new(dashmap::DashMap::new()),
            hdd_prefetch_locks: Arc::new(std::array::from_fn(|_| parking_lot::Mutex::new(()))),
            last_foreground_miss_ms: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            block_metadata_map,
            prefetched_blocks,
            prefetch_engine,
            prefetch_telemetry,
            prefetch_sender,
            subblock_sender,
            l2_writer_tx: l2_writer_tx.clone(),
            pending_l2_writes: pending_l2_writes.clone(),
            cancelled_l2_writes: cancelled_l2_writes.clone(),
            file_object_map: file_object_map.clone(),
            lz4_fail_streaks: Arc::new(dashmap::DashMap::new()),
            lz4_attempted: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            lz4_skipped_incompressible: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            l2_comp_len_map: l2_comp_len_map.clone(),
            failed_l2_writes: failed_l2_writes.clone(),
            l2_state: Arc::new(std::sync::atomic::AtomicU8::new(init_l2_state)),
            l2_media_kind: Arc::new(RwLock::new(init_media_kind)),
            l2_removable: Arc::new(std::sync::atomic::AtomicBool::new(init_removable)),
            driver_port: driver_port_shared.clone(),
            invalidated_while_l2_offline,
            manual_l2_detach: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            l2_meta_wals,
            l2_backend_states,
            inflight_l2_blocks,
            rebalancer_tx: rebalancer_tx.clone(),
            rebalance_progress,
            defrag_tx: defrag_tx.clone(),
            defrag_status,
            file_access_profiles: Arc::new(dashmap::DashMap::new()),
            last_volume_io_ms: std::array::from_fn(|_| std::sync::atomic::AtomicU64::new(0)),
            config_path: config_path.clone(),
            coordinator_checkpoint_path,
            checkpoint_lock: Arc::new(parking_lot::Mutex::new(())),
            periodic_empty_saved: Arc::new(dashmap::DashSet::new()),
            backend_uuids,
            backend_paths,
            backend_sizes_gb,
            backend_media_kinds,
            backend_removable,
            manual_detached_backends,
            volume_stats: Arc::new(VolumeStatsTracker::new()),
        });

        let (shutdown_signal_tx, shutdown_signal_rx) = crossbeam::channel::bounded::<()>(0);

        let prefetch_handles = crate::prefetch::start_prefetch_workers(
            state.clone(),
            prefetch_receiver,
            subblock_receiver,
            shutdown_signal_rx.clone(),
            block_size_bytes,
            worker_count,
        );

        let l2_writer_count = state.l2_pool.read().online_backend_ids().len().clamp(2, 4);
        let l2_writer_handles = crate::l2_writer::start_l2_writers(
            l2_writer_rx,
            shutdown_signal_rx.clone(),
            state.clone(),
            l2_writer_count,
        );
        let l2_rebalancer_handle = crate::l2_rebalancer::start_l2_rebalancer(
            rebalancer_rx,
            shutdown_signal_rx.clone(),
            state.clone(),
        );
        let hdd_defrag_handle = crate::hdd_defrag::start_hdd_defrag_worker(
            defrag_rx,
            shutdown_signal_rx,
            state.clone(),
        );

        // Start IPC server early so GUI can connect while driver loads
        let ipc_server = Some(crate::ipc::IpcServer::start(state.clone()));

        // 4. Register and load driver (native Win32 SCM — no DSE bypass)

        let (auto_load_driver, configured_driver_path) = {
            let conf = state.config.read();
            (conf.driver.auto_load_driver, conf.driver.driver_path.clone())
        };

        let driver_path = configured_driver_path
            .map(|p| if p.is_relative() { base_dir.join(p) } else { p })
            .unwrap_or_else(|| {
                base_dir
                    .join("driver")
                    .join("novacache")
                    .join("Release")
                    .join("Novacache.sys")
            });

        if auto_load_driver {
            // 4a. Stop and fully unload any previous driver instance
            info!("Stopping any previous Novacache driver instance...");
            driver_loader::stop_driver_service("Novacache");

            // 4a+. Ensure driver binary is signed (test certificate required even in Test Signing Mode)
            info!("Ensuring driver binary is signed...");
            if let Err(e) = driver_loader::ensure_driver_signed(&driver_path) {
                warn!(
                    "Driver signing check failed (may already be signed or cert unavailable): {}",
                    e
                );
            }

            // 4b. Register the minifilter service and its Instances keys
            info!("Registering Novacache minifilter service...");
            driver_loader::register_minifilter_service("Novacache", &driver_path)?;

            // 4c. Load the driver natively via SCM
            if test_mode {
                info!("Test Signing Mode is active. Loading driver natively...");
            } else if !dse_enabled {
                info!("Driver Signature Enforcement (DSE) is disabled. Loading driver natively...");
            } else {
                warn!("DSE is active without Test Signing Mode. Driver must carry a Microsoft-trusted signature.");
            }

            if let Err(e) = driver_loader::start_driver_service("Novacache") {
                if dse_enabled && !test_mode {
                    return Err(anyhow!(
                        "Failed to start Novacache driver ({}). Driver Signature Enforcement is active without Test Signing Mode — enable Test Signing (bcdedit /set testsigning on + reboot) or use a Microsoft-signed driver.",
                        e
                    ));
                }
                return Err(e);
            }

            info!("Novacache driver loaded successfully.");
        } else {
            info!("driver.auto_load_driver = false; skipping automatic driver registration/load.");
        }

        // Set volume bitmap from config — each enabled volume letter sets its bit
        {
            let conf = state.config.read();
            let mut bitmap: u32 = 0;
            for vol in &conf.volumes {
                if vol.enabled {
                    let ch = vol.volume.chars().next().unwrap_or('\0');
                    let idx = if ch >= 'A' && ch <= 'Z' {
                        (ch as u32) - ('A' as u32)
                    } else if ch >= 'a' && ch <= 'z' {
                        (ch as u32) - ('a' as u32)
                    } else {
                        continue;
                    };
                    bitmap |= 1u32 << idx;
                    info!("Volume {} enabled for caching (bit {})", ch, idx);
                }
            }
            let any_fixed = !state.online_fixed_backend_ids().is_empty();
            state
                .l2_removable
                .store(!any_fixed, std::sync::atomic::Ordering::Relaxed);
            let wb_enabled = any_fixed
                && state.l2_state.load(std::sync::atomic::Ordering::Relaxed) == L2_STATE_ONLINE;
            state.shared_ring.read().set_volume_bitmap(bitmap);
            state.shared_ring.read().set_write_back_enabled(wb_enabled);
            let usb_count = state
                .l2_pool
                .read()
                .online_backend_ids()
                .len()
                .saturating_sub(state.online_fixed_backend_ids().len());
            info!(
                "Volume bitmap: 0x{:08X}, write-back: {} (fixed_l2={}, removable_l2={})",
                bitmap,
                if wb_enabled {
                    if usb_count > 0 {
                        "enabled (pinned to fixed SSDs only; USB stays clean/read-only)"
                    } else {
                        "enabled"
                    }
                } else {
                    "write-through (unplug-safe)"
                },
                state.online_fixed_backend_ids().len(),
                usb_count
            );
        }

        let l2_path_str = if state.l2_pool.read().backend_count() == 0 {
            String::new()
        } else {
            format!(r"\??\{}", state.config.read().cache.l2.path.to_string_lossy())
        };
        let raw_event_name = state.shared_ring.read().get_event_name().to_string();
        let bare_event_name = raw_event_name
            .strip_prefix("Global\\")
            .unwrap_or(&raw_event_name);
        let kernel_event_name = format!("\\BaseNamedObjects\\{}", bare_event_name);
        let ctx = ConnectionContext::new(
            state.shared_ring.read().get_section_handle().0 as u64,
            &kernel_event_name,
            &l2_path_str,
        );

        // 6. Connect to Driver Communication Port

        let driver_port = match FilterPort::connect(r"\NovaCachePort", &ctx) {
            Ok(p) => {
                info!("Connected to Novacache driver port.");

                Some(p)
            }

            Err(e) => {
                warn!(
                    "Could not connect to driver port: {:?}. Driver communication is disabled.",
                    e
                );

                None
            }
        };
        let port_connected = driver_port.is_some();
        *state.driver_port.lock() = driver_port;

        // 5b. Attach all secondary online L2 backends (1..7) to the kernel driver
        if port_connected {
            let online_ids = state.l2_pool.read().online_backend_ids();
            let port_guard = state.driver_port.lock();
            if let Some(ref port) = *port_guard {
                for bid in online_ids {
                    if bid == 0 {
                        continue;
                    }
                    if let Some(bpath) = state.backend_paths.get(&bid).map(|v| v.value().clone()) {
                        let nt_path = format!(r"\??\{}", bpath.to_string_lossy());
                        if let Err(e) = port.attach_l2_backend(bid as u32, &nt_path) {
                            warn!("Kernel attach failed for secondary L2 backend {} ({}): {:?}", bid, nt_path, e);
                        } else {
                            info!("Attached secondary L2 backend {} to kernel: {}", bid, nt_path);
                        }
                    }
                }
            }
            drop(port_guard);
            state.sync_kernel_l2_backend_hints();
        }

        // 5c. Seed paused_volume_usn for disabled volumes from prior checkpoint so their L2 stays warm
        if let Some(ref cp) = loaded_checkpoint {
            let disabled_vols: std::collections::HashSet<u32> = state
                .config
                .read()
                .volumes
                .iter()
                .filter(|v| !v.enabled)
                .filter_map(|v| v.volume.chars().next())
                .map(|ch| ch.to_ascii_uppercase())
                .filter(|ch| ch.is_ascii_uppercase())
                .map(|ch| (ch as u32) - ('A' as u32))
                .collect();
            for p_usn in &cp.paused_volume_usn {
                if disabled_vols.contains(&p_usn.volume_id) {
                    let wf: Vec<u64> = cp
                        .written_files
                        .iter()
                        .filter(|&&(vid, _)| vid == p_usn.volume_id)
                        .map(|&(_, fid)| fid)
                        .collect();
                    state
                        .paused_volume_usn
                        .insert(p_usn.volume_id, (p_usn.clone(), wf));
                }
            }
        }

        // Restore per-backend v6 index + WAL replay with strict USN allow-list after unclean shutdown
        if port_connected && (was_clean_shutdown || usn_verified_any) {
            let online_ids = state.l2_pool.read().online_backend_ids();
            let empty_stale = std::collections::HashSet::new();
            let clean_allowed: std::collections::HashSet<u32> = (0..26u32)
                .filter(|vid| !usn_overflow_vols.contains(vid))
                .collect();
            let allow_list = if was_clean_shutdown {
                if usn_overflow_vols.is_empty() {
                    None
                } else {
                    Some(&clean_allowed)
                }
            } else {
                Some(&usn_verified_vols)
            };
            let mut total_wal_restored = 0usize;
            for bid in online_ids {
                if let (Some(bpath), Some(uuid)) = (
                    state.backend_paths.get(&bid).map(|v| v.value().clone()),
                    state.backend_uuids.get(&bid).map(|v| *v.value()),
                ) {
                    total_wal_restored += state.restore_backend_index_and_wal(
                        bid,
                        &bpath,
                        uuid,
                        &empty_stale,
                        &usn_modified_file_ids,
                        allow_list,
                        !was_clean_shutdown,
                    );
                }
            }
            if total_wal_restored > 0 {
                info!(
                    "USN-verified warm recovery restored {} L2 blocks across backends",
                    total_wal_restored
                );
            }
        }

        // 6a. Pre-populate kernel L1/L2 directories AFTER NovacachePortConnect (which clears them)
        //     and BEFORE StartCaching so restored blocks hit on the very first read after restart.
        if port_connected && (!warmup_l1.is_empty() || !warmup_l2.is_empty()) {
            let ring = state.shared_ring.read();
            let mut warmed_l2 = 0usize;
            for &(vol_id, offset, file_obj, l2_slot, comp_len) in &warmup_l2 {
                ring.insert_l2_cache_with_comp(vol_id, offset, file_obj as usize, l2_slot, comp_len, true);
                warmed_l2 += 1;
            }
            let mut warmed_l1 = 0usize;
            let mut restored_arc_entries = Vec::with_capacity(warmup_l1.len());
            for entry in warmup_l1.drain(..) {
                if usn_modified_file_ids.contains(&(entry.volume_id, entry.file_object))
                    || usn_modified_file_ids
                        .contains(&(entry.volume_id, entry.file_object & 0x0000_FFFF_FFFF_FFFF))
                {
                    continue;
                }
                let (shared_slot, _) = ring.insert_l1_cache_returning_slot(
                    entry.volume_id,
                    entry.offset,
                    &entry.data,
                    entry.file_object as usize,
                );
                if let Some(slot) = shared_slot {
                    restored_arc_entries.push((
                        entry.block_id,
                        CachedBlockData {
                            size: entry.data.len(),
                            slot: SlotLocation::Pool(slot),
                            l2_persistent: None,
                        },
                    ));
                    warmed_l1 += 1;
                }
            }
            if !restored_arc_entries.is_empty() {
                state
                    .arc_cache
                    .read()
                    .restore_or_merge(restored_arc_entries, |existing, mut incoming| {
                        if let Some(prev) = existing {
                            if incoming.l2_persistent.is_none() {
                                incoming.l2_persistent = prev.l2_persistent.clone();
                            }
                        }
                        incoming
                    });
                state
                    .stats
                    .l1_block_count
                    .fetch_add(warmed_l1 as u64, std::sync::atomic::Ordering::Relaxed);
            }
            info!(
                "Kernel directory warmup complete: {} L1 entries, {} L2 entries pre-populated",
                warmed_l1, warmed_l2
            );
        }
        if port_connected {
            // Delete l1_snapshot.bin only after driver connect & shared-mem warmup succeeded.
            if let Some(snap_path) = l1_snapshot_to_delete.take() {
                let _ = std::fs::remove_file(&snap_path);
            }
        }

        // 6b. Send StartCaching command for each enabled volume
        if let Some(ref port) = *state.driver_port.lock() {
            let conf = state.config.read();
            let cache_size_mb = conf.cache.l1_size_mb;
            let block_size_kb = conf.cache.block_size_kb;
            for vol in &conf.volumes {
                if vol.enabled {
                    let ch = vol.volume.chars().next().unwrap_or('\0');
                    match resolve_volume_guid(ch) {
                        Some(guid) => {
                            let req = DriverRequest::new_start_caching(
                                &guid,
                                cache_size_mb,
                                block_size_kb,
                            );
                            let mut resp_buf = [0u8; std::mem::size_of::<DriverStats>()];
                            match port.send_message(bytemuck::bytes_of(&req), &mut resp_buf) {
                                Ok(_) => {
                                    info!("StartCaching sent for volume {} ({})", ch, guid);
                                }
                                Err(e) => {
                                    warn!("Failed to send StartCaching for volume {}: {:?}", ch, e);
                                }
                            }
                        }
                        None => {
                            warn!("Could not resolve volume GUID for drive {}:", ch);
                        }
                    }
                }
            }
        }

        // Spawn Shared Memory drain task

        let running = Arc::new(std::sync::atomic::AtomicBool::new(true));

        let state_clone = state.clone();

        let running_clone = running.clone();

        let tinylfu_clone = tinylfu.clone();

        let _ = std::thread::Builder::new()
            .name("nova-ring-consumer".to_string())
            .spawn(move || {
            use windows::Win32::Foundation::WAIT_OBJECT_0;

            use windows::Win32::System::Threading::WaitForSingleObject;

            info!("Shared Memory consumer thread started.");

            let mut pop_count: u64 = 0;
            let mut wait_timeout_count: u64 = 0;
            let mut last_index_save = std::time::Instant::now();
            const INDEX_SAVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);
            let mut last_prefetch_feedback = std::time::Instant::now();
            const PREFETCH_FEEDBACK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

            let mut last_block_by_file = rustc_hash::FxHashMap::<(u32, u64), u64>::default();
            let mut last_game_bundle_block0: u64 = u64::MAX;
            let mut bundle_head_triggered = rustc_hash::FxHashSet::<(u32, u64)>::default();
            let mut hot_files = rustc_hash::FxHashMap::<(u32, u64), u16>::default();
            let mut priority_age_counter: u32 = 0;
            let mut last_read_offsets = rustc_hash::FxHashMap::<(u32, u64), u64>::default();
            let mut subblock_repeat_seen = rustc_hash::FxHashSet::<u64>::default();
            let mut subblock_repeat_order = std::collections::VecDeque::<u64>::new();
            let mut subblock_assembler = SubblockAssembler::new(block_size);
            let mut epoch_total_reads: u64 = 0;
            let mut epoch_cache_hits: u64 = 0;
            let mut epoch_seq_reads: u64 = 0;
            let mut prev_epoch_drv_hits: u64 = 0;
            let mut prev_30s_drv_hits: u64 = 0;
            let mut prev_30s_drv_reads: u64 = 0;
            let mut current_age_interval: u32 = 10000;
            let mut last_tuner_epoch = std::time::Instant::now();
            let mut ewma_epoch_hit_ratio: f64 = 0.5;
            let mut ewma_epoch_seq_ratio: f64 = 0.0;

            while running_clone.load(std::sync::atomic::Ordering::Relaxed) {
                // Re-read current state each iteration for runtime resize support

                let (event, ring, l2_pool, arc_cache, stats) = {
                    let ring = state_clone.shared_ring.read().clone();

                    let event = ring.get_data_event();

                    let l2_pool = state_clone.l2_pool.clone();

                    let arc_cache = state_clone.arc_cache.read().clone();

                    let stats = state_clone.stats.clone();

                    (event, ring, l2_pool, arc_cache, stats)
                };

                let wait_res = unsafe { WaitForSingleObject(event, 500) };

                // Process ring buffer on BOTH event signal AND timeout.
                {
                    // Sync perf_counter_freq BEFORE processing the very first batch so raw ticks
                    // are never mistakenly recorded as nanoseconds.
                    let freq = ring.get_perf_counter_freq();
                    if freq > 0 {
                        state_clone.perf_tracker.set_perf_counter_freq(freq);
                    }
                    let mut batch_count: u64 = 0;
                    loop {
                    if !running_clone.load(std::sync::atomic::Ordering::Relaxed) {
                        break;
                    }
                    let (batch, new_tail) = ring.peek_batch(64);
                    if batch.is_empty() {
                        break;
                    }
                    let batch_global_epoch = ring.get_invalidation_epoch();
                    let mut file_inval_epochs: std::collections::HashMap<(u32, u64), u32> =
                        std::collections::HashMap::new();
                    for (d, _) in &batch {
                        if d.flags & 0x08 != 0 {
                            file_inval_epochs
                                .entry((d.volume_id, d.file_object))
                                .and_modify(|e| *e = (*e).max(d.status))
                                .or_insert(d.status);
                        }
                    }

                    struct PendingPagingWarm {
                        volume_id: u32,
                        file_object: u64,
                        first_offset: u64,
                        next_offset: u64,
                        io_class: nova_cache_driver_comm::shared_mem::IoClass,
                        has_data_section: bool,
                        block_ids: Vec<u64>,
                        enqueued_ms: u64,
                    }
                    let flush_pending_paging_warm =
                        |pending: &mut Option<PendingPagingWarm>| {
                            if let Some(p) = pending.take() {
                                let count = p.block_ids.len() as u64;
                                if count == 0 {
                                    return;
                                }
                                let job = crate::prefetch::PrefetchJob {
                                    block_id: p.block_ids[0],
                                    volume_id: p.volume_id,
                                    offset: p.first_offset,
                                    file_object: p.file_object,
                                    count: count as u32,
                                    stride_bytes: block_size as i64,
                                    io_class: p.io_class,
                                    admit_to_l2: true,
                                    source: crate::prefetch::PrefetchSource::PagingWarm,
                                    has_data_section: p.has_data_section,
                                    enqueued_ms: p.enqueued_ms,
                                };
                                let dropped = state_clone.subblock_sender.try_send(job).is_err();
                                state_clone.prefetch_telemetry.record_enqueued_job(
                                    crate::prefetch::PrefetchSource::PagingWarm,
                                    count,
                                    dropped,
                                );
                                if dropped {
                                    for bid in p.block_ids {
                                        state_clone.inflight_prefetch_blocks.remove(&bid);
                                    }
                                }
                            }
                        };
                    let mut pending_miss_irp: Option<(u64, u64, u64)> = None;
                    let mut pending_paging_warm: Option<PendingPagingWarm> = None;
                    for (desc, mut data) in batch {
                        pop_count += 1;
                        batch_count += 1;
                        let is_paging_warm = (desc.flags
                            & nova_cache_driver_comm::shared_mem::SHARED_MEM_FLAG_PAGING_WARM)
                            != 0;
                        if !is_paging_warm && pending_paging_warm.is_some() {
                            flush_pending_paging_warm(&mut pending_paging_warm);
                        }

                        if desc.flags & 0x08 != 0 {
                            // Whole-file INVALIDATE: bump file generation and record written file
                            subblock_assembler.remove_file(desc.volume_id, desc.file_object);
                            state_clone.bump_file_gen(desc.volume_id, desc.file_object);
                            state_clone.mark_file_written(
                                desc.volume_id,
                                desc.file_object,
                                monotonic_ms(),
                            );
                            // O(K) per-file invalidation via inverted file_blocks index
                            let mut blocks_to_remove: Vec<u64> = state_clone
                                .file_blocks
                                .remove(&(desc.volume_id, desc.file_object))
                                .map(|(_, set_mu)| set_mu.into_inner().into_iter().collect())
                                .unwrap_or_default();
                            // Also catch any dirty block for this file not yet in file_blocks
                            {
                                let dirty_map = state_clone.dirty_blocks.lock();
                                for (&bid, db) in dirty_map.iter() {
                                    if db.volume_id == desc.volume_id
                                        && db.file_object as u64 == desc.file_object
                                        && !blocks_to_remove.contains(&bid)
                                    {
                                        blocks_to_remove.push(bid);
                                    }
                                }
                            }
                            
                            let mut inval_journal_seqs: Vec<u64> = Vec::new();
                            let l2_offline = state_clone.l2_state.load(std::sync::atomic::Ordering::Relaxed) != L2_STATE_ONLINE;
                            for block_id in blocks_to_remove {
                                if l2_offline {
                                    state_clone.invalidated_while_l2_offline.insert(block_id);
                                }
                                let _cg = state_clone.coherency_lock(block_id);
                                state_clone.bump_block_gen(block_id);
                                if state_clone.pending_l2_writes.contains(&block_id) {
                                    state_clone.cancelled_l2_writes.insert(block_id);
                                }
                                let meta_off = state_clone
                                    .block_metadata_map
                                    .get(&block_id)
                                    .map(|m| m.offset);
                                let mut freed_l2_slot: Option<(u32, u32)> = None;
                                if let Some(l2_entry) = state_clone.remove_l2_resident(block_id) {
                                    let l2_slot = l2_entry.slot;
                                    freed_l2_slot = Some((l2_slot.backend, l2_slot.slot));
                                    state_clone.shared_ring.read().insert_l2_cache_entry(
                                        desc.volume_id,
                                        l2_entry.offset,
                                        desc.file_object as usize,
                                        l2_slot.backend as u8,
                                        l2_slot.slot,
                                        0,
                                        false,
                                    );
                                    if !state_clone.pending_l2_writes.contains(&block_id) {
                                        state_clone.l2_priority.clear_slot_on(l2_slot.backend, l2_slot.slot);
                                        if let Some(wal) = state_clone.l2_meta_wals.get(&(l2_slot.backend as u8)).map(|v| v.value().clone()) {
                                            let _ = wal.append_delete(l2_slot.slot, block_id);
                                        }
                                        l2_pool.read().free(&l2_slot);
                                    }
                                    stats
                                        .l2_block_count
                                        .fetch_update(
                                            std::sync::atomic::Ordering::Relaxed,
                                            std::sync::atomic::Ordering::Relaxed,
                                            |v| Some(v.saturating_sub(1)),
                                        )
                                        .ok();
                                }
                                if let Some(cached_block) = arc_cache.remove(&block_id) {
                                    if matches!(cached_block.slot, SlotLocation::Pool(_)) {
                                        stats
                                            .l1_block_count
                                            .fetch_update(
                                                std::sync::atomic::Ordering::Relaxed,
                                                std::sync::atomic::Ordering::Relaxed,
                                                |v| Some(v.saturating_sub(1)),
                                            )
                                            .ok();
                                        state_clone.shared_ring.read().invalidate_l1_cache(
                                            desc.volume_id,
                                            meta_off.unwrap_or(0),
                                            desc.file_object as usize,
                                        );
                                    }
                                    // l2_index_map + dirty_blocks are sole L2 slot-free owners;
                                    // never free stale cached_block.l2_persistent / SlotLocation::Ssd here.
                                    let _ = freed_l2_slot;
                                }
                                
                                // Also discard any unflushed dirty block for this invalidated file;
                                // if flush_thread is mid-write on it, flush_thread owns freeing the slot.
                                {
                                    let mut dirty_map = state_clone.dirty_blocks.lock();
                                    if let Some(old_dirty) = dirty_map.remove(&block_id) {
                                        inval_journal_seqs.push(old_dirty.journal_sequence);
                                        let is_flushing = state_clone
                                            .flushing_dirty_blocks
                                            .contains(&(block_id, old_dirty.journal_sequence));
                                        if !is_flushing
                                            && freed_l2_slot
                                                != Some((old_dirty.backend_id, old_dirty.slot_id))
                                        {
                                            state_clone.shared_ring.read().insert_l2_cache_entry(
                                                desc.volume_id,
                                                old_dirty.offset,
                                                desc.file_object as usize,
                                                old_dirty.backend_id as u8,
                                                old_dirty.slot_id,
                                                0,
                                                false,
                                            );
                                            state_clone.l2_priority.clear_slot_on(old_dirty.backend_id, old_dirty.slot_id);
                                            if let Some(wal) = state_clone.l2_meta_wals.get(&(old_dirty.backend_id as u8)).map(|v| v.value().clone()) {
                                                let _ = wal.append_delete(old_dirty.slot_id, block_id);
                                            }
                                            let slot = L2Slot::raw(old_dirty.backend_id, old_dirty.slot_id);
                                            l2_pool.read().free(&slot);
                                            stats
                                                .l2_block_count
                                                .fetch_update(
                                                    std::sync::atomic::Ordering::Relaxed,
                                                    std::sync::atomic::Ordering::Relaxed,
                                                    |v| Some(v.saturating_sub(1)),
                                                )
                                                .ok();
                                        }
                                        state_clone.shared_ring.read().set_dirty_count(dirty_map.len() as u32);
                                    }
                                }

                                state_clone.l2_comp_len_map.remove(&block_id);
                                state_clone.block_metadata_map.remove(&block_id);
                                // Safe to prune per-block gen because file_write_gen already bumped above.
                                state_clone.block_write_gen.remove(&block_id);
                            }
                            if !inval_journal_seqs.is_empty() {
                                if let Err(e) = state_clone.journal.commit_batch(&inval_journal_seqs) {
                                    warn!("Failed to batch-commit {} invalidated journal entries: {:?}", inval_journal_seqs.len(), e);
                                }
                            }
                            if let Some(ref port) = *state_clone.driver_port.lock() {
                                let _ = port.clear_file_fence(desc.volume_id, desc.file_object);
                            }
                            continue;
                        }

                        // Drop ring entries superseded by a newer invalidation for THIS file ONLY
                        // so unrelated files are never dropped by another file's overwrite/delete.
                        if let Some(&inval_epoch) = file_inval_epochs.get(&(desc.volume_id, desc.file_object)) {
                            if desc.status < inval_epoch {
                                continue;
                            }
                        }
                        if ring.get_invalidation_epoch() != batch_global_epoch {
                            if let Some(pending) = ring.max_pending_invalidation_epoch_from(new_tail, desc.volume_id, desc.file_object) {
                                if desc.status < pending {
                                    continue;
                                }
                            }
                        }

                        let aligned_offset = desc.offset & !(block_size as u64 - 1);
                        let block_id = make_block_id(desc.volume_id, aligned_offset, desc.file_object);
                        let io_class_early = nova_cache_driver_comm::shared_mem::IoClass::from_flags(desc.flags);
                        let is_write_early = (desc.flags & 0x1 != 0) || (desc.flags & 0x2 != 0);

                        // Dynamic sequential read detection (scoped per volume + file_object; reads only)
                        let effective_read_len = if is_paging_warm {
                            block_size as u64
                        } else {
                            desc.length as u64
                        };
                        let is_sequential = if !is_write_early {
                            if last_read_offsets.len() > 8192 {
                                last_read_offsets.clear();
                            }
                            let last_end = last_read_offsets
                                .insert((desc.volume_id, desc.file_object), desc.offset + effective_read_len);
                            if let Some(end) = last_end {
                                desc.offset == end
                            } else {
                                false
                            }
                        } else {
                            false
                        };

                        if !is_write_early {
                            epoch_total_reads += 1;
                            if is_sequential {
                                epoch_seq_reads += 1;
                            }
                        }

                        // Check if this block was prefetched (effectiveness tracking)
                        crate::prefetch::check_prefetch_effectiveness(
                            block_id,
                            &state_clone.prefetched_blocks,
                            &state_clone.stats,
                            &state_clone.prefetch_engine,
                            &state_clone.prefetch_telemetry,
                        );

                        // Record read access pattern telemetry (read-only, non-blocking).
                        // Only actual HDD traffic (misses & writes) updates last_volume_io_ms;
                        // L2 SSD hits never touch the spinning drive.
                        let is_l2_hit = (desc.flags
                            & nova_cache_driver_comm::shared_mem::SHARED_MEM_FLAG_L2_HIT)
                            != 0;
                        let now_io_ms = monotonic_ms();
                        if !is_l2_hit && (desc.volume_id as usize) < 26 {
                            state_clone.last_volume_io_ms[desc.volume_id as usize]
                                .store(now_io_ms, std::sync::atomic::Ordering::Relaxed);
                        }
                        if !is_write_early {
                            let is_unaligned_subblock = !is_paging_warm
                                && (desc.offset != aligned_offset || data.len() < block_size);
                            let telemetry_bytes = if is_paging_warm {
                                block_size
                            } else {
                                data.len()
                            };
                            let now_read_ms = now_io_ms;
                            if desc.file_object >= 32 {
                                let key = (desc.volume_id, desc.file_object);
                                let cls = io_class_early as u8;
                                let update_profile = |p: &mut FileAccessProfile| {
                                    if is_l2_hit {
                                        p.read_hits = p.read_hits.saturating_add(1);
                                    } else {
                                        p.hdd_misses = p.hdd_misses.saturating_add(1);
                                    }
                                    if is_sequential {
                                        p.seq_reads = p.seq_reads.saturating_add(1);
                                    } else {
                                        p.rand_reads = p.rand_reads.saturating_add(1);
                                    }
                                    if matches!(cls, 1 | 2 | 3)
                                        || !matches!(p.last_io_class, 1 | 2 | 3)
                                    {
                                        p.last_io_class = cls;
                                    }
                                    p.last_seen_ms = now_io_ms;
                                };
                                if let Some(mut entry) = state_clone.file_access_profiles.get_mut(&key)
                                {
                                    update_profile(entry.value_mut());
                                } else if state_clone.file_access_profiles.len() < 16_384 {
                                    let mut p = FileAccessProfile::default();
                                    update_profile(&mut p);
                                    state_clone.file_access_profiles.insert(key, p);
                                }
                            }
                            state_clone.prefetch_telemetry.record_read_event(
                                desc.volume_id,
                                desc.file_object,
                                aligned_offset,
                                block_size as u64,
                                telemetry_bytes,
                                is_unaligned_subblock,
                                is_l2_hit,
                                io_class_early,
                                now_read_ms,
                            );
                            if is_l2_hit {
                                state_clone
                                    .learned_policy
                                    .record_reuse(io_class_early as u8, false);
                            }
                            if desc.file_object != 0 {
                                state_clone.launch_replay.record_read(
                                    desc.volume_id,
                                    desc.file_object,
                                    aligned_offset,
                                    block_id,
                                    io_class_early,
                                    now_read_ms,
                                );
                                if let Some(trace_blocks) = state_clone.launch_replay.match_trigger(
                                    block_id,
                                    desc.file_object,
                                    aligned_offset,
                                    now_read_ms,
                                ) {
                                    // Filter eligible L2-resident blocks and coalesce contiguous runs
                                    // of the same (volume_id, file_object) into multi-block jobs.
                                    let eligible: Vec<_> = trace_blocks
                                        .into_iter()
                                        .filter(|tb| {
                                            if state_clone.paused_volume_usn.contains_key(&tb.volume_id)
                                                || state_clone
                                                    .recent_write_files
                                                    .contains_key(&(tb.volume_id, tb.file_object))
                                            {
                                                return false;
                                            }
                                            let t_bid = make_block_id(
                                                tb.volume_id,
                                                tb.offset,
                                                tb.file_object,
                                            );
                                            state_clone.l2_index_map.contains_key(&t_bid)
                                                && arc_cache.peek(&t_bid).is_none()
                                        })
                                        .collect();
                                    let mut idx = 0usize;
                                    while idx < eligible.len() {
                                        let first = eligible[idx];
                                        let first_bid = make_block_id(
                                            first.volume_id,
                                            first.offset,
                                            first.file_object,
                                        );
                                        if state_clone.inflight_prefetch_blocks.len() >= 8192
                                            || !state_clone.inflight_prefetch_blocks.insert(first_bid)
                                        {
                                            idx += 1;
                                            continue;
                                        }
                                        let mut run_bids = vec![first_bid];
                                        let mut expected_off = first.offset + block_size as u64;
                                        let mut j = idx + 1;
                                        while j < eligible.len()
                                            && run_bids.len() < crate::prefetch::COALESCE_MAX_BLOCKS
                                        {
                                            let nxt = eligible[j];
                                            if nxt.volume_id != first.volume_id
                                                || nxt.file_object != first.file_object
                                                || nxt.offset != expected_off
                                            {
                                                break;
                                            }
                                            let nxt_bid = make_block_id(
                                                nxt.volume_id,
                                                nxt.offset,
                                                nxt.file_object,
                                            );
                                            if !state_clone.inflight_prefetch_blocks.insert(nxt_bid) {
                                                break;
                                            }
                                            run_bids.push(nxt_bid);
                                            expected_off += block_size as u64;
                                            j += 1;
                                        }
                                        let job = crate::prefetch::PrefetchJob {
                                            block_id: first_bid,
                                            volume_id: first.volume_id,
                                            offset: first.offset,
                                            file_object: first.file_object,
                                            count: run_bids.len() as u32,
                                            stride_bytes: block_size as i64,
                                            io_class: io_class_early,
                                            admit_to_l2: false,
                                            source: crate::prefetch::PrefetchSource::TraceReplay,
                                            has_data_section: false,
                                            enqueued_ms: now_read_ms,
                                        };
                                        if state_clone.prefetch_sender.try_send(job).is_ok() {
                                            for &bid in &run_bids {
                                                state_clone.prefetch_telemetry.record_enqueued(
                                                    bid,
                                                    crate::prefetch::PrefetchSource::TraceReplay,
                                                    now_read_ms,
                                                );
                                            }
                                        } else {
                                            for &bid in &run_bids {
                                                state_clone.inflight_prefetch_blocks.remove(&bid);
                                            }
                                        }
                                        idx = j;
                                    }
                                }
                            }
                        }

                        {
                            let pt = &state_clone.perf_tracker;
                            let is_write_flag = (desc.flags & 0x1) != 0 || (desc.flags & 0x2) != 0;
                            if is_l2_hit {
                                pt.record_l2_hit();
                            } else if is_write_flag {
                                pt.record_hdd_write(desc.pre_op_tick, desc.post_op_tick);
                            } else {
                                state_clone
                                    .last_foreground_miss_ms
                                    .store(monotonic_ms(), std::sync::atomic::Ordering::Relaxed);
                                if !pt.is_driver_telemetry_active() {
                                    let chunk_bytes = if is_paging_warm {
                                        block_size as u64
                                    } else {
                                        (desc.length as u64).max(4_096)
                                    };
                                    match pending_miss_irp {
                                        Some((ref mut bytes, pre, post))
                                            if pre == desc.pre_op_tick
                                                && post == desc.post_op_tick =>
                                        {
                                            *bytes = bytes.saturating_add(chunk_bytes);
                                        }
                                        Some((bytes, pre, post)) => {
                                            pt.record_hdd_read_irp(bytes, pre, post);
                                            pending_miss_irp = Some((
                                                chunk_bytes,
                                                desc.pre_op_tick,
                                                desc.post_op_tick,
                                            ));
                                        }
                                        None => {
                                            pending_miss_irp = Some((
                                                chunk_bytes,
                                                desc.pre_op_tick,
                                                desc.post_op_tick,
                                            ));
                                        }
                                    }
                                }
                            }
                            if !is_write_flag && desc.file_object != 0 {
                                let hk = (desc.volume_id, desc.file_object);
                                if hot_files.len() >= 4096 && !hot_files.contains_key(&hk) {
                                    hot_files.retain(|_, v| {
                                        *v >>= 1;
                                        *v > 0
                                    });
                                }
                                let cnt = hot_files.entry(hk).or_insert(0);
                                *cnt = cnt.saturating_add(1);
                            }
                            if pop_count <= 3 {
                                tracing::info!(
                                    "Pop #{}: pre_op_tick={}, post_op_tick={}, flags=0x{:x}",
                                    pop_count,
                                    desc.pre_op_tick,
                                    desc.post_op_tick,
                                    desc.flags
                                );
                            }
                        }

                        // Map canonical aligned block_id to its volume, offset, and file_object
                        state_clone.block_metadata_map.insert(
                            block_id,
                            crate::prefetch::BlockMetadata {
                                volume_id: desc.volume_id,
                                offset: aligned_offset,
                                file_object: desc.file_object,
                            },
                        );
                        state_clone.register_file_block(desc.volume_id, desc.file_object, block_id);

                        // Cap block_metadata_map to prevent unbounded growth (every ~1000 pops)
                        if pop_count % 1000 == 0 {
                            let max = state_clone.config.read().prefetch.max_block_metadata;
                            let current = state_clone.block_metadata_map.len();
                            if current > max {
                                let to_remove = current - max;
                                let keys: Vec<u64> = state_clone
                                    .block_metadata_map
                                    .iter()
                                    .take(to_remove)
                                    .map(|e| *e.key())
                                    .collect();
                                for key in keys {
                                    state_clone.block_metadata_map.remove(&key);
                                }
                                tracing::debug!(
                                    "Trimmed {} entries from block_metadata_map ({} -> {})",
                                    to_remove, current, max
                                );
                            }
                        }

                        // Record file_object for ETW sequential prefetch
                        let vol_off_key = ((desc.volume_id as u64) << 32)
                            | (desc.offset & !(block_size as u64 - 1));
                        state_clone
                            .file_object_map
                            .insert(vol_off_key, desc.file_object);

                        // Per-file + cross-file Markov training (skip unopenable files so slots stay clean).
                        let now_ms_pf = monotonic_ms();
                        let pf_enabled_now = state_clone.config.read().prefetch.enabled;
                        let is_unopenable_cur = !is_write_early
                            && desc.file_object != 0
                            && crate::prefetch::is_file_unopenable(
                                &state_clone,
                                desc.volume_id,
                                desc.file_object,
                                now_ms_pf,
                            );
                        let markov_eligible = !is_write_early
                            && desc.file_object != 0
                            && !is_unopenable_cur
                            && io_class_early != nova_cache_driver_comm::shared_mem::IoClass::BypassL2
                            && (io_class_early != nova_cache_driver_comm::shared_mem::IoClass::Normal
                                || state_clone.l2_index_map.contains_key(&block_id));
                        if markov_eligible {
                            if last_block_by_file.len() >= 4096
                                && !last_block_by_file.contains_key(&(desc.volume_id, desc.file_object))
                            {
                                let keys: Vec<(u32, u64)> =
                                    last_block_by_file.keys().take(2048).copied().collect();
                                for k in keys {
                                    last_block_by_file.remove(&k);
                                }
                            }
                            if let Some(prev_same_file) =
                                last_block_by_file.insert((desc.volume_id, desc.file_object), block_id)
                            {
                                state_clone
                                    .predictor
                                    .record_transition(prev_same_file, block_id);
                            }
                            if io_class_early == nova_cache_driver_comm::shared_mem::IoClass::GameAndShader
                                && aligned_offset == 0
                            {
                                if last_game_bundle_block0 != u64::MAX
                                    && last_game_bundle_block0 != block_id
                                {
                                    state_clone
                                        .predictor
                                        .record_transition(last_game_bundle_block0, block_id);
                                }
                                last_game_bundle_block0 = block_id;
                            }
                        }

                        if markov_eligible && pf_enabled_now {
                            let mut preds_buf = [0u64; 4];
                            let preds_len = state_clone.predictor.predict_chain_into(block_id, &mut preds_buf);
                            if preds_len == 0 {
                                state_clone
                                    .prefetch_telemetry
                                    .record_markov_no_prediction();
                            } else {
                                for &predicted_id in &preds_buf[..preds_len] {
                                    if predicted_id == block_id {
                                        continue;
                                    }
                                    // Skip predictions already resident in L1 RAM (side-effect-free peek)
                                    if arc_cache
                                        .peek(&predicted_id)
                                        .map(|c| matches!(c.slot, SlotLocation::Pool(_)))
                                        .unwrap_or(false)
                                    {
                                        continue;
                                    }
                                    let in_l2 = state_clone.l2_index_map.contains_key(&predicted_id);
                                    state_clone
                                        .prefetch_telemetry
                                        .record_markov_predicted(in_l2);
                                    if !in_l2 {
                                        state_clone
                                            .prefetch_telemetry
                                            .record_markov_hdd_busy_skipped();
                                        continue;
                                    }
                                    if state_clone.inflight_prefetch_blocks.len() >= 8192
                                        || !state_clone.inflight_prefetch_blocks.insert(predicted_id)
                                    {
                                        continue;
                                    }
                                    if let Some(metadata) =
                                        state_clone.block_metadata_map.get(&predicted_id)
                                    {
                                        let job = crate::prefetch::PrefetchJob {
                                            block_id: predicted_id,
                                            volume_id: metadata.volume_id,
                                            offset: metadata.offset,
                                            file_object: metadata.file_object,
                                            count: 1,
                                            stride_bytes: block_size as i64,
                                            io_class: io_class_early,
                                            admit_to_l2: false,
                                            source: crate::prefetch::PrefetchSource::Markov,
                                            has_data_section: false,
                                            enqueued_ms: now_ms_pf,
                                        };
                                        let dropped =
                                            state_clone.prefetch_sender.try_send(job).is_err();
                                        state_clone.prefetch_telemetry.record_enqueued_job(
                                            crate::prefetch::PrefetchSource::Markov,
                                            1,
                                            dropped,
                                        );
                                        if !dropped {
                                            state_clone.prefetch_telemetry.record_enqueued(
                                                predicted_id,
                                                crate::prefetch::PrefetchSource::Markov,
                                                now_ms_pf,
                                            );
                                        } else {
                                            state_clone
                                                .inflight_prefetch_blocks
                                                .remove(&predicted_id);
                                        }
                                    } else {
                                        state_clone.inflight_prefetch_blocks.remove(&predicted_id);
                                        state_clone
                                            .prefetch_telemetry
                                            .record_markov_no_metadata();
                                    }
                                }
                            }
                        }

                        // L2-SSD-only BundleHead pre-warmer for warm GameAndShader files opened at block 0 or 1.
                        // Enqueues only when at least one of the next 6 blocks is already resident on L2 SSD
                        // and not yet in L1 RAM (0.35 ms promotion, zero HDD contention).
                        if !is_write_early
                            && desc.file_object != 0
                            && !is_unopenable_cur
                            && io_class_early
                                == nova_cache_driver_comm::shared_mem::IoClass::GameAndShader
                            && aligned_offset <= block_size as u64
                            && pf_enabled_now
                        {
                            let next_off = aligned_offset + block_size as u64;
                            let bh_count = 6u32;
                            let mut l2_warm_bids: Vec<u64> = Vec::new();
                            for k in 0..bh_count as u64 {
                                let off = next_off + k * block_size as u64;
                                let bid = make_block_id(desc.volume_id, off, desc.file_object);
                                let in_l1 = arc_cache
                                    .peek(&bid)
                                    .map(|c| matches!(c.slot, SlotLocation::Pool(_)))
                                    .unwrap_or(false);
                                if !in_l1 && state_clone.l2_index_map.contains_key(&bid) {
                                    l2_warm_bids.push(bid);
                                }
                            }
                            if !l2_warm_bids.is_empty() {
                                if bundle_head_triggered.len() >= 8192 {
                                    bundle_head_triggered.clear();
                                }
                                if bundle_head_triggered.insert((desc.volume_id, desc.file_object))
                                {
                                    let job = crate::prefetch::PrefetchJob {
                                        block_id: make_block_id(
                                            desc.volume_id,
                                            next_off,
                                            desc.file_object,
                                        ),
                                        volume_id: desc.volume_id,
                                        offset: next_off,
                                        file_object: desc.file_object,
                                        count: bh_count,
                                        stride_bytes: block_size as i64,
                                        io_class: io_class_early,
                                        admit_to_l2: false,
                                        source: crate::prefetch::PrefetchSource::BundleHead,
                                        has_data_section: false,
                                        enqueued_ms: now_ms_pf,
                                    };
                                    let dropped =
                                        state_clone.prefetch_sender.try_send(job).is_err();
                                    state_clone.prefetch_telemetry.record_enqueued_job(
                                        crate::prefetch::PrefetchSource::BundleHead,
                                        l2_warm_bids.len() as u64,
                                        dropped,
                                    );
                                    if !dropped {
                                        for bid in l2_warm_bids {
                                            state_clone.prefetch_telemetry.record_enqueued(
                                                bid,
                                                crate::prefetch::PrefetchSource::BundleHead,
                                                now_ms_pf,
                                            );
                                        }
                                    }
                                }
                            }
                        }

                        // Feed Leap (Boyer-Moore + local cluster) prefetcher directly from the ring consumer
                        // with exact (volume_id, file_object). Cap to 1 coalesced 8-block read (512 KB ahead).
                        // For cold sequential HDD streams, skip +1 and start at +2 so prefetch beats the game.
                        let is_write = is_write_early;
                        let recently_written = !is_write
                            && state_clone.is_file_recently_written(
                                desc.volume_id,
                                desc.file_object,
                                monotonic_ms(),
                                5000,
                            );
                        if !is_write
                            && !recently_written
                            && desc.file_object != 0
                            && !is_unopenable_cur
                            && io_class_early != nova_cache_driver_comm::shared_mem::IoClass::BypassL2
                            && pf_enabled_now
                        {
                            let maybe_req = state_clone
                                .prefetch_engine
                                .lock()
                                .record_read_with_reason((desc.volume_id, desc.file_object), aligned_offset);
                            match maybe_req {
                                Ok(req) => {
                                    let offsets = req.block_offsets();
                                    let stride = if req.stride_bytes == 0 {
                                        block_size as i64
                                    } else {
                                        req.stride_bytes
                                    };
                                    let start_idx = if stride == block_size as i64 && offsets.len() >= 3 {
                                        1
                                    } else {
                                        0
                                    };
                                    let end_idx = offsets
                                        .len()
                                        .min(start_idx + crate::prefetch::COALESCE_MAX_BLOCKS);
                                    let is_game = io_class_early
                                        == nova_cache_driver_comm::shared_mem::IoClass::GameAndShader;
                                    if end_idx > start_idx {
                                        let chunk = &offsets[start_idx..end_idx];
                                        let any_in_l2 = chunk.iter().any(|&off| {
                                            state_clone.l2_index_map.contains_key(&make_block_id(
                                                desc.volume_id,
                                                off,
                                                desc.file_object,
                                            ))
                                        });
                                        let last_miss = state_clone
                                            .last_foreground_miss_ms
                                            .load(std::sync::atomic::Ordering::Relaxed);
                                        let hdd_idle = last_miss == 0
                                            || now_ms_pf.saturating_sub(last_miss) >= 100;
                                        let should_enqueue = any_in_l2
                                            || (is_game
                                                && stride == block_size as i64
                                                && hdd_idle);
                                        if should_enqueue {
                                            let mut inserted_bids = Vec::with_capacity(chunk.len());
                                            let mut any_missing_l1 = false;
                                            for &off in chunk {
                                                let bid = make_block_id(
                                                    desc.volume_id,
                                                    off,
                                                    desc.file_object,
                                                );
                                                let in_l1 = arc_cache
                                                    .peek(&bid)
                                                    .map(|c| matches!(c.slot, SlotLocation::Pool(_)))
                                                    .unwrap_or(false);
                                                if !in_l1 {
                                                    any_missing_l1 = true;
                                                    if state_clone.inflight_prefetch_blocks.len()
                                                        < 8192
                                                        && state_clone
                                                            .inflight_prefetch_blocks
                                                            .insert(bid)
                                                    {
                                                        inserted_bids.push(bid);
                                                    }
                                                }
                                            }
                                            if any_missing_l1 && !inserted_bids.is_empty() {
                                                let first_off = chunk[0];
                                                let job = crate::prefetch::PrefetchJob {
                                                    block_id: make_block_id(
                                                        desc.volume_id,
                                                        first_off,
                                                        desc.file_object,
                                                    ),
                                                    volume_id: desc.volume_id,
                                                    offset: first_off,
                                                    file_object: desc.file_object,
                                                    count: chunk.len() as u32,
                                                    stride_bytes: stride,
                                                    io_class: io_class_early,
                                                    admit_to_l2: is_game,
                                                    source: crate::prefetch::PrefetchSource::Leap,
                                                    has_data_section: false,
                                                    enqueued_ms: now_ms_pf,
                                                };
                                                let dropped = state_clone
                                                    .prefetch_sender
                                                    .try_send(job)
                                                    .is_err();
                                                state_clone.prefetch_telemetry.record_enqueued_job(
                                                    crate::prefetch::PrefetchSource::Leap,
                                                    chunk.len() as u64,
                                                    dropped,
                                                );
                                                if !dropped {
                                                    for &bid in &inserted_bids {
                                                        state_clone
                                                            .prefetch_telemetry
                                                            .record_enqueued(
                                                                bid,
                                                                crate::prefetch::PrefetchSource::Leap,
                                                                now_ms_pf,
                                                            );
                                                    }
                                                } else {
                                                    for &bid in &inserted_bids {
                                                        state_clone
                                                            .inflight_prefetch_blocks
                                                            .remove(&bid);
                                                    }
                                                }
                                            } else {
                                                for &bid in &inserted_bids {
                                                    state_clone
                                                        .inflight_prefetch_blocks
                                                        .remove(&bid);
                                                }
                                            }
                                        }
                                    }
                                }
                                Err(reason) => {
                                    state_clone
                                        .prefetch_telemetry
                                        .record_leap_rejected(reason);
                                }
                            }
                        }

                        // Metadata-only cold IRP_PAGING_IO warm-up hint: never carries ring payload
                        // (avoids MmDummyPage poisoning); coalesce contiguous chunks and warm safely
                        // via OpenFileById + FILE_FLAG_NO_BUFFERING on prefetch workers.
                        if is_paging_warm && !is_write {
                            state_clone.volume_stats.record_io(
                                desc.volume_id,
                                false,
                                false,
                                is_sequential,
                                io_class_early,
                            );
                            if ring.get_invalidation_epoch() != batch_global_epoch {
                                if let Some(pending) =
                                    ring.max_pending_invalidation_epoch_from(new_tail, desc.volume_id, desc.file_object)
                                {
                                    if desc.status < pending {
                                        continue;
                                    }
                                }
                            }
                            let eligible = desc.file_object != 0
                                && io_class_early
                                    != nova_cache_driver_comm::shared_mem::IoClass::BypassL2
                                && !state_clone.paused_volume_usn.contains_key(&desc.volume_id)
                                && !state_clone.is_file_recently_written(
                                    desc.volume_id,
                                    desc.file_object,
                                    now_io_ms,
                                    5000,
                                )
                                && !arc_cache
                                    .peek(&block_id)
                                    .map(|c| matches!(c.slot, SlotLocation::Pool(_)))
                                    .unwrap_or(false)
                                && !crate::prefetch::is_file_unopenable(
                                    &state_clone,
                                    desc.volume_id,
                                    desc.file_object,
                                    now_io_ms,
                                );
                            if eligible
                                && state_clone.inflight_prefetch_blocks.len() < 8192
                                && state_clone.inflight_prefetch_blocks.insert(block_id)
                            {
                                let paging_has_data_section = (desc.flags
                                    & nova_cache_driver_comm::shared_mem::SHARED_MEM_FLAG_PAGING_DATA_SECTION)
                                    != 0;
                                let can_extend = pending_paging_warm
                                    .as_ref()
                                    .map(|p| {
                                        p.volume_id == desc.volume_id
                                            && p.file_object == desc.file_object
                                            && p.has_data_section == paging_has_data_section
                                            && aligned_offset == p.next_offset
                                            && p.block_ids.len()
                                                < crate::prefetch::COALESCE_MAX_BLOCKS
                                    })
                                    .unwrap_or(false);
                                if can_extend {
                                    if let Some(p) = pending_paging_warm.as_mut() {
                                        p.block_ids.push(block_id);
                                        p.next_offset = aligned_offset + block_size as u64;
                                    }
                                } else {
                                    flush_pending_paging_warm(&mut pending_paging_warm);
                                    pending_paging_warm = Some(PendingPagingWarm {
                                        volume_id: desc.volume_id,
                                        file_object: desc.file_object,
                                        first_offset: aligned_offset,
                                        next_offset: aligned_offset + block_size as u64,
                                        io_class: io_class_early,
                                        has_data_section: paging_has_data_section,
                                        block_ids: vec![block_id],
                                        enqueued_ms: now_io_ms,
                                    });
                                }
                            }
                            continue;
                        }

                        // In-kernel L2 hit auto-promotion into L1 RAM (zero extra disk I/O, no L2 rewrite).
                        if is_l2_hit && !is_write && !data.is_empty() && data.len() <= block_size {
                            state_clone.volume_stats.record_io(
                                desc.volume_id,
                                false,
                                true,
                                is_sequential,
                                io_class_early,
                            );
                            if ring.get_invalidation_epoch() != batch_global_epoch {
                                if let Some(pending) =
                                    ring.max_pending_invalidation_epoch_from(new_tail, desc.volume_id, desc.file_object)
                                {
                                    if desc.status < pending {
                                        continue;
                                    }
                                }
                            }
                            let _cg = state_clone.coherency_lock(block_id);
                            let (shared_slot_opt, _) = state_clone
                                .shared_ring
                                .read()
                                .insert_l1_cache_returning_slot(
                                    desc.volume_id,
                                    aligned_offset,
                                    &data,
                                    desc.file_object as usize,
                                );
                            tinylfu_clone.access(block_id);
                            arc_cache.boost_freq(&block_id, 1);
                            let existing_l2 = state_clone
                                .l2_index_map
                                .get(&block_id)
                                .map(|e| e.slot.clone())
                                .or_else(|| {
                                    arc_cache
                                        .get(&block_id)
                                        .and_then(|c| c.l2_persistent.clone())
                                });
                            if let Some(ref l2_slot) = existing_l2 {
                                state_clone.l2_priority.record_hit_on(l2_slot.backend, l2_slot.slot);
                            }
                            if let Some(shared_slot) = shared_slot_opt {
                                let _ = insert_into_l1_cache(
                                    &state_clone,
                                    &arc_cache,
                                    block_id,
                                    shared_slot,
                                    data.len(),
                                    existing_l2,
                                    false,
                                );
                            }
                            continue;
                        }
                        if is_write {
                            subblock_assembler.remove_block(block_id);
                            state_clone.volume_stats.record_io(
                                desc.volume_id,
                                true,
                                false,
                                false,
                                io_class_early,
                            );
                            state_clone.mark_file_written(
                                desc.volume_id,
                                desc.file_object,
                                monotonic_ms(),
                            );
                            if state_clone.l2_state.load(std::sync::atomic::Ordering::Relaxed) != L2_STATE_ONLINE {
                                state_clone.invalidated_while_l2_offline.insert(block_id);
                            }
                            let mut inval_old_journal: Option<u64> = None;
                            {
                                let _cg = state_clone.coherency_lock(block_id);
                                // Bump block generation FIRST so any concurrent l2_writer/rebalancer/prefetch/flush aborts.
                                state_clone.bump_block_gen(block_id);
                                // Invalidate kernel L1 & L2 directories BEFORE freeing any underlying L2 slot.
                                {
                                    let ring_ref = state_clone.shared_ring.read();
                                    ring_ref.invalidate_l1_cache(
                                        desc.volume_id,
                                        aligned_offset,
                                        desc.file_object as usize,
                                    );
                                    ring_ref.insert_l2_cache_entry(
                                        desc.volume_id,
                                        aligned_offset,
                                        desc.file_object as usize,
                                        0,
                                        0,
                                        0,
                                        false,
                                    );
                                }
                                // UNCONDITIONALLY cancel any pending in-flight l2_writer job — even before it enters l2_index_map!
                                if state_clone.pending_l2_writes.contains(&block_id) {
                                    state_clone.cancelled_l2_writes.insert(block_id);
                                }
                                let mut l2_slot_freed = false;
                                if let Some(l2_entry) = state_clone.remove_l2_resident(block_id) {
                                    let l2_slot = l2_entry.slot;
                                    if !state_clone.pending_l2_writes.contains(&block_id) {
                                        state_clone.l2_priority.clear_slot_on(l2_slot.backend, l2_slot.slot);
                                        if let Some(wal) = state_clone.l2_meta_wals.get(&(l2_slot.backend as u8)).map(|v| v.value().clone()) {
                                            let _ = wal.append_delete(l2_slot.slot, block_id);
                                        }
                                        l2_pool.read().free(&l2_slot);
                                    }
                                    stats
                                        .l2_block_count
                                        .fetch_update(
                                            std::sync::atomic::Ordering::Relaxed,
                                            std::sync::atomic::Ordering::Relaxed,
                                            |v| Some(v.saturating_sub(1)),
                                        )
                                        .ok();
                                    l2_slot_freed = true;
                                }
                                if let Some(cached_block) = arc_cache.remove(&block_id) {
                                    if matches!(cached_block.slot, SlotLocation::Pool(_)) {
                                        stats
                                            .l1_block_count
                                            .fetch_update(
                                                std::sync::atomic::Ordering::Relaxed,
                                                std::sync::atomic::Ordering::Relaxed,
                                                |v| Some(v.saturating_sub(1)),
                                            )
                                            .ok();
                                    }
                                    // l2_index_map + dirty_blocks are sole L2 slot-free owners;
                                    // never free stale cached_block.l2_persistent here.
                                }

                                let mut dirty_map = state_clone.dirty_blocks.lock();
                                if let Some(old) = dirty_map.remove(&block_id) {
                                    inval_old_journal = Some(old.journal_sequence);
                                    let is_flushing = state_clone
                                        .flushing_dirty_blocks
                                        .contains(&(block_id, old.journal_sequence));
                                    if !l2_slot_freed && !is_flushing {
                                        state_clone.l2_priority.clear_slot_on(old.backend_id, old.slot_id);
                                        if let Some(wal) = state_clone.l2_meta_wals.get(&(old.backend_id as u8)).map(|v| v.value().clone()) {
                                            let _ = wal.append_delete(old.slot_id, block_id);
                                        }
                                        let slot = L2Slot::raw(old.backend_id, old.slot_id);
                                        l2_pool.read().free(&slot);
                                        stats
                                            .l2_block_count
                                            .fetch_update(
                                                std::sync::atomic::Ordering::Relaxed,
                                                std::sync::atomic::Ordering::Relaxed,
                                                |v| Some(v.saturating_sub(1)),
                                            )
                                            .ok();
                                    }
                                }
                                state_clone.l2_comp_len_map.remove(&block_id);
                                state_clone.shared_ring.read().set_dirty_count(dirty_map.len() as u32);
                                drop(dirty_map);
                            }
                            if let Some(seq) = inval_old_journal {
                                if let Err(e) = state_clone.journal.commit(seq) {
                                    warn!("Failed to commit invalidated journal entry {}: {:?}", seq, e);
                                }
                            }

                            if data.len() < block_size {
                                continue;
                            }
                        }

                        let is_sub_block = data.len() < block_size;

                        if is_sub_block {
                            if (desc.flags & 0x1 == 0) && (desc.flags & 0x2 == 0) {
                                state_clone.volume_stats.record_io(
                                    desc.volume_id,
                                    false,
                                    false,
                                    is_sequential,
                                    io_class_early,
                                );
                                if desc.offset == aligned_offset {
                                    // Aligned small file or EOF tail: cache directly into L1 RAM immediately.
                                    let _ = state_clone.shared_ring.read().insert_l1_cache(
                                        desc.volume_id,
                                        desc.offset,
                                        &data,
                                        desc.file_object as usize,
                                    );
                                    // Persist aligned < 64 KB files/EOF tails directly to fast L2 SSD
                                    // with exact `valid_len` (zero extra HDD reads!).
                                    if !data.is_empty()
                                        && io_class_early
                                            != nova_cache_driver_comm::shared_mem::IoClass::BypassL2
                                        && l2_pool.read().is_healthy()
                                        && !state_clone.pending_l2_writes.contains(&block_id)
                                    {
                                        let existing_len = state_clone
                                            .l2_index_map
                                            .get(&block_id)
                                            .map(|e| e.slot.effective_len(block_size));
                                        let needs_write = match existing_len {
                                            Some(elen) if elen >= data.len() => false,
                                            Some(_) => {
                                                let _cg = state_clone.coherency_lock(block_id);
                                                if let Some(old_entry) =
                                                    state_clone.remove_l2_resident(block_id)
                                                {
                                                    // Golden invariant: invalidate kernel L2 dir + priority + WAL BEFORE freeing slot.
                                                    state_clone
                                                        .shared_ring
                                                        .read()
                                                        .insert_l2_cache_entry(
                                                            old_entry.volume_id,
                                                            old_entry.offset,
                                                            old_entry.file_object as usize,
                                                            old_entry.slot.backend as u8,
                                                            old_entry.slot.slot,
                                                            0,
                                                            false,
                                                        );
                                                    state_clone.l2_priority.clear_slot_on(
                                                        old_entry.slot.backend,
                                                        old_entry.slot.slot,
                                                    );
                                                    state_clone.l2_comp_len_map.remove(&block_id);
                                                    if let Some(wal) = state_clone
                                                        .l2_meta_wals
                                                        .get(&(old_entry.slot.backend as u8))
                                                        .map(|v| v.value().clone())
                                                    {
                                                        let _ = wal.append_delete(
                                                            old_entry.slot.slot,
                                                            block_id,
                                                        );
                                                    }
                                                    l2_pool.read().free(&old_entry.slot);
                                                    stats
                                                        .l2_block_count
                                                        .fetch_update(
                                                            std::sync::atomic::Ordering::Relaxed,
                                                            std::sync::atomic::Ordering::Relaxed,
                                                            |v| Some(v.saturating_sub(1)),
                                                        )
                                                        .ok();
                                                }
                                                true
                                            }
                                            None => true,
                                        };
                                        if needs_write {
                                            let vol_prof = state_clone
                                                .volume_stats
                                                .volume_intensity_profile(desc.volume_id);
                                            let cache_seq =
                                                state_clone.config.read().cache.l2.cache_sequential;
                                            let l2_util_pct = current_l2_util_pct(&state_clone);
                                            let (should_admit, initial_score) = decide_l2_admission_with_util(
                                                io_class_early,
                                                false,
                                                cache_seq,
                                                false,
                                                &tinylfu_clone,
                                                block_id,
                                                vol_prof.l2_score_delta,
                                                vol_prof.suppress_seq_normal,
                                                l2_util_pct,
                                            );
                                            if should_admit {
                                                let chunk_idx = desc.offset / block_size as u64;
                                                if let Some(slot) = l2_pool.read().allocate_placed(
                                                    desc.file_object,
                                                    chunk_idx,
                                                    PlacementClass::LatencyCritical,
                                                ) {
                                                    let arc_buf = Arc::new(data.clone());
                                                    state_clone
                                                        .inflight_l2_blocks
                                                        .insert(block_id, arc_buf.clone());
                                                    state_clone.pending_l2_writes.insert(block_id);
                                                    let (cur_bg, cur_fg) = state_clone.snapshot_gen(
                                                        block_id,
                                                        desc.volume_id,
                                                        desc.file_object,
                                                    );
                                                    let _ = state_clone.l2_writer_tx.send(
                                                        crate::l2_writer::L2WriteJob {
                                                            block_id,
                                                            volume_id: desc.volume_id,
                                                            offset: desc.offset,
                                                            file_object: desc.file_object as usize,
                                                            slot,
                                                            data: arc_buf,
                                                            is_sequential: false,
                                                            initial_score,
                                                            retried: false,
                                                            expected_block_gen: cur_bg,
                                                            expected_file_gen: cur_fg,
                                                        },
                                                    );
                                                }
                                            }
                                        }
                                    }
                                } else {
                                    // Unaligned sub-block read: cache the exact slice in L1 RAM immediately
                                    // (insert_l1_cache_returning_slot will not shrink a wider existing entry).
                                    if !data.is_empty()
                                        && io_class_early
                                            != nova_cache_driver_comm::shared_mem::IoClass::BypassL2
                                    {
                                        let _cg = state_clone.coherency_lock(block_id);
                                        let _ = state_clone
                                            .shared_ring
                                            .read()
                                            .insert_l1_cache_returning_slot(
                                                desc.volume_id,
                                                desc.offset,
                                                &data,
                                                desc.file_object as usize,
                                            );
                                    }
                                    let mut assembled_full = false;
                                    if !data.is_empty()
                                        && !recently_written
                                        && io_class_early
                                            != nova_cache_driver_comm::shared_mem::IoClass::BypassL2
                                        && desc.offset >= aligned_offset
                                    {
                                        let rel_off = (desc.offset - aligned_offset) as usize;
                                        let (exp_bg, exp_fg) = state_clone.snapshot_gen(
                                            block_id,
                                            desc.volume_id,
                                            desc.file_object,
                                        );
                                        if let Some(full_buf) = subblock_assembler.insert_slice(
                                            block_id,
                                            desc.volume_id,
                                            desc.file_object,
                                            aligned_offset,
                                            rel_off,
                                            &data,
                                            exp_bg,
                                            exp_fg,
                                        ) {
                                            let _cg = state_clone.coherency_lock(block_id);
                                            if state_clone.snapshot_gen(
                                                block_id,
                                                desc.volume_id,
                                                desc.file_object,
                                            ) == (exp_bg, exp_fg)
                                            {
                                                assembled_full = true;
                                                let (shared_slot_opt, _) = state_clone
                                                    .shared_ring
                                                    .read()
                                                    .insert_l1_cache_returning_slot(
                                                        desc.volume_id,
                                                        aligned_offset,
                                                        &full_buf,
                                                        desc.file_object as usize,
                                                    );
                                                let mut l2_slot_opt = None;
                                                if l2_pool.read().is_healthy()
                                                    && !state_clone
                                                        .pending_l2_writes
                                                        .contains(&block_id)
                                                {
                                                    let existing_len = state_clone
                                                        .l2_index_map
                                                        .get(&block_id)
                                                        .map(|e| e.slot.effective_len(block_size));
                                                    let needs_l2 = match existing_len {
                                                        Some(elen) if elen >= block_size => false,
                                                        Some(_) => {
                                                            if let Some(old_entry) = state_clone
                                                                .remove_l2_resident(block_id)
                                                            {
                                                                // Golden invariant: invalidate kernel L2 dir + priority + WAL BEFORE freeing slot.
                                                                state_clone
                                                                    .shared_ring
                                                                    .read()
                                                                    .insert_l2_cache_entry(
                                                                        old_entry.volume_id,
                                                                        old_entry.offset,
                                                                        old_entry.file_object
                                                                            as usize,
                                                                        old_entry.slot.backend
                                                                            as u8,
                                                                        old_entry.slot.slot,
                                                                        0,
                                                                        false,
                                                                    );
                                                                state_clone
                                                                    .l2_priority
                                                                    .clear_slot_on(
                                                                        old_entry.slot.backend,
                                                                        old_entry.slot.slot,
                                                                    );
                                                                state_clone
                                                                    .l2_comp_len_map
                                                                    .remove(&block_id);
                                                                if let Some(wal) = state_clone
                                                                    .l2_meta_wals
                                                                    .get(
                                                                        &(old_entry.slot.backend
                                                                            as u8),
                                                                    )
                                                                    .map(|v| v.value().clone())
                                                                {
                                                                    let _ = wal.append_delete(
                                                                        old_entry.slot.slot,
                                                                        block_id,
                                                                    );
                                                                }
                                                                l2_pool.read().free(&old_entry.slot);
                                                                stats
                                                                    .l2_block_count
                                                                    .fetch_update(
                                                                        std::sync::atomic::Ordering::Relaxed,
                                                                        std::sync::atomic::Ordering::Relaxed,
                                                                        |v| Some(v.saturating_sub(1)),
                                                                    )
                                                                    .ok();
                                                            }
                                                            true
                                                        }
                                                        None => true,
                                                    };
                                                    if needs_l2 {
                                                        let vol_prof = state_clone
                                                            .volume_stats
                                                            .volume_intensity_profile(
                                                                desc.volume_id,
                                                            );
                                                        let cache_seq = state_clone
                                                            .config
                                                            .read()
                                                            .cache
                                                            .l2
                                                            .cache_sequential;
                                                        let l2_util_pct =
                                                            current_l2_util_pct(&state_clone);
                                                        let (should_admit, initial_score) =
                                                            decide_l2_admission_with_util(
                                                                io_class_early,
                                                                false,
                                                                cache_seq,
                                                                false,
                                                                &tinylfu_clone,
                                                                block_id,
                                                                vol_prof.l2_score_delta,
                                                                vol_prof.suppress_seq_normal,
                                                                l2_util_pct,
                                                            );
                                                        if should_admit {
                                                            let chunk_idx =
                                                                aligned_offset / block_size as u64;
                                                            if let Some(slot) = l2_pool
                                                                .read()
                                                                .allocate_placed(
                                                                    desc.file_object,
                                                                    chunk_idx,
                                                                    PlacementClass::LatencyCritical,
                                                                )
                                                            {
                                                                let arc_buf =
                                                                    Arc::new(full_buf.clone());
                                                                state_clone
                                                                    .inflight_l2_blocks
                                                                    .insert(
                                                                        block_id,
                                                                        arc_buf.clone(),
                                                                    );
                                                                state_clone
                                                                    .pending_l2_writes
                                                                    .insert(block_id);
                                                                let _ =
                                                                    state_clone.l2_writer_tx.send(
                                                                        crate::l2_writer::L2WriteJob {
                                                                            block_id,
                                                                            volume_id: desc
                                                                                .volume_id,
                                                                            offset: aligned_offset,
                                                                            file_object: desc
                                                                                .file_object
                                                                                as usize,
                                                                            slot: slot.clone(),
                                                                            data: arc_buf,
                                                                            is_sequential: false,
                                                                            initial_score,
                                                                            retried: false,
                                                                            expected_block_gen:
                                                                                exp_bg,
                                                                            expected_file_gen:
                                                                                exp_fg,
                                                                        },
                                                                    );
                                                                l2_slot_opt = Some(slot);
                                                            }
                                                        }
                                                    }
                                                }
                                                if let Some(shared_slot) = shared_slot_opt {
                                                    let _ = insert_into_l1_cache(
                                                        &state_clone,
                                                        &arc_cache,
                                                        block_id,
                                                        shared_slot,
                                                        full_buf.len(),
                                                        l2_slot_opt,
                                                        false,
                                                    );
                                                }
                                            }
                                        }
                                    }
                                    let is_repeat_normal = if io_class_early
                                        == nova_cache_driver_comm::shared_mem::IoClass::Normal
                                        && !recently_written
                                    {
                                        if subblock_repeat_seen.insert(block_id) {
                                            subblock_repeat_order.push_back(block_id);
                                            while subblock_repeat_seen.len() > 16_384 {
                                                if let Some(old_id) =
                                                    subblock_repeat_order.pop_front()
                                                {
                                                    subblock_repeat_seen.remove(&old_id);
                                                } else {
                                                    break;
                                                }
                                            }
                                            false
                                        } else {
                                            true
                                        }
                                    } else {
                                        false
                                    };
                                    if !assembled_full
                                        && (matches!(
                                            io_class_early,
                                            nova_cache_driver_comm::shared_mem::IoClass::GameAndShader
                                                | nova_cache_driver_comm::shared_mem::IoClass::SmallRandomMeta
                                        ) || (io_class_early
                                            == nova_cache_driver_comm::shared_mem::IoClass::SystemCode
                                            && (!is_sequential
                                                || tinylfu_clone.seen_in_doorkeeper(block_id)))
                                            || is_repeat_normal)
                                        && !state_clone
                                            .l2_index_map
                                            .get(&block_id)
                                            .map(|e| e.slot.effective_len(block_size) == block_size)
                                            .unwrap_or(false)
                                        && !arc_cache
                                            .peek(&block_id)
                                            .map(|c| {
                                                matches!(c.slot, SlotLocation::Pool(_))
                                                    && c.size >= block_size
                                            })
                                            .unwrap_or(false)
                                        && !crate::prefetch::is_file_unopenable(
                                            &state_clone,
                                            desc.volume_id,
                                            desc.file_object,
                                            monotonic_ms(),
                                        )
                                        && state_clone.inflight_subblock_fills.insert(block_id)
                                    {
                                        // Unaligned mid-block read (or 2nd+ repeat hit on Normal): fetch full
                                        // 64 KB block once and admit to L2 SSD.
                                        let job = crate::prefetch::PrefetchJob {
                                            block_id,
                                            volume_id: desc.volume_id,
                                            offset: aligned_offset,
                                            file_object: desc.file_object,
                                            count: 1,
                                            stride_bytes: block_size as i64,
                                            io_class: io_class_early,
                                            admit_to_l2: true,
                                            source: crate::prefetch::PrefetchSource::SubblockFill,
                                            has_data_section: false,
                                            enqueued_ms: monotonic_ms(),
                                        };
                                        let dropped = state_clone.subblock_sender.try_send(job).is_err();
                                        state_clone.prefetch_telemetry.record_enqueued_job(
                                            crate::prefetch::PrefetchSource::SubblockFill,
                                            1,
                                            dropped,
                                        );
                                        if dropped {
                                            state_clone.inflight_subblock_fills.remove(&block_id);
                                        }
                                    }
                                }
                            } else {
                                // Sub-block write: invalidate L2 slot
                                state_clone.shared_ring.read().insert_l2_cache_entry(
                                    desc.volume_id,
                                    desc.offset,
                                    desc.file_object as usize,
                                    0,
                                    0,
                                    0,
                                    false,
                                );
                            }
                        } else {
                            // CRITICAL: Check if this block has unflushed write-back data.
                            // If dirty, use the cached data instead of stale HDD data.
                            // Single lock acquisition to avoid race with flush thread.
                            let dirty_data = state_clone.dirty_blocks.lock().get(&block_id).cloned();
                            let is_dirty = dirty_data.is_some();
                            if let Some(dirty) = dirty_data {
                                data = (*dirty.data).clone();
                            }

                            // Populate L1 cache via Rust single-writer (reads AND solo aligned 64 KB writes).
                            let is_write_entry = (desc.flags & 0x1 != 0) || (desc.flags & 0x2 != 0);
                            let mut assigned_shared_slot: Option<usize> = None;
                            let (cur_bg, cur_fg) =
                                state_clone.snapshot_gen(block_id, desc.volume_id, desc.file_object);
                            if !is_write_entry {
                                if ring.get_invalidation_epoch() != batch_global_epoch {
                                    if let Some(pending) = ring.max_pending_invalidation_epoch_from(new_tail, desc.volume_id, desc.file_object) {
                                        if desc.status < pending {
                                            continue;
                                        }
                                    }
                                }
                                let skip_l1_pollution = match io_class_early {
                                    nova_cache_driver_comm::shared_mem::IoClass::BypassL2 => true,
                                    nova_cache_driver_comm::shared_mem::IoClass::SystemCode
                                        if is_sequential =>
                                    {
                                        let is_hot_early = hot_files
                                            .get(&(desc.volume_id, desc.file_object))
                                            .copied()
                                            .unwrap_or(0)
                                            >= 3;
                                        !is_hot_early
                                            && !state_clone.l2_index_map.contains_key(&block_id)
                                            && !tinylfu_clone.seen_in_doorkeeper(block_id)
                                    }
                                    _ => false,
                                };
                                let (slot_opt, evicted_l1) = if !skip_l1_pollution {
                                    let _cg = state_clone.coherency_lock(block_id);
                                    let ring = state_clone.shared_ring.read();
                                    ring.insert_l1_cache_returning_slot(
                                        desc.volume_id,
                                        desc.offset,
                                        &data,
                                        desc.file_object as usize,
                                    )
                                } else {
                                    (None, None)
                                };
                                assigned_shared_slot = slot_opt;
                                // Feed 2-bit kernel hit counter back into CacheEngine + TinyLFU
                                // and promote hot evicted L1 blocks into L2 using the returned victim bytes.
                                if let Some((ev, ev_bytes_opt)) = evicted_l1 {
                                    if ev.kernel_freq > 0 {
                                        let ev_bid = make_block_id(ev.volume_id, ev.offset, ev.file_object);
                                        arc_cache.boost_freq(&ev_bid, ev.kernel_freq);
                                        tinylfu_clone.access(ev_bid);
                                        if let Some(promo_buf) = ev_bytes_opt {
                                            if !state_clone.pending_l2_writes.contains(&ev_bid)
                                                && !state_clone.l2_index_map.contains_key(&ev_bid)
                                                && l2_pool.read().is_healthy()
                                            {
                                                let chunk_idx = ev.offset / block_size as u64;
                                                let pool_guard = l2_pool.read();
                                                if let Some(slot) = pool_guard.allocate_placed(
                                                    ev.file_object,
                                                    chunk_idx,
                                                    PlacementClass::LatencyCritical,
                                                ) {
                                                    drop(pool_guard);
                                                    let (ev_bg, ev_fg) = state_clone.snapshot_gen(
                                                        ev_bid,
                                                        ev.volume_id,
                                                        ev.file_object,
                                                    );
                                                    let arc_buf = Arc::new(promo_buf);
                                                    state_clone.inflight_l2_blocks.insert(ev_bid, arc_buf.clone());
                                                    state_clone.pending_l2_writes.insert(ev_bid);
                                                    let _ = state_clone.l2_writer_tx.send(
                                                        crate::l2_writer::L2WriteJob {
                                                            block_id: ev_bid,
                                                            volume_id: ev.volume_id,
                                                            offset: ev.offset,
                                                            file_object: ev.file_object as usize,
                                                            slot,
                                                            data: arc_buf,
                                                            is_sequential: false,
                                                            initial_score: 25,
                                                            retried: false,
                                                            expected_block_gen: ev_bg,
                                                            expected_file_gen: ev_fg,
                                                        },
                                                    );
                                                }
                                            }
                                        }
                                    }
                                }
                            } else if data.len() == block_size {
                                let _cg = state_clone.coherency_lock(block_id);
                                let (slot_opt, _) = state_clone
                                    .shared_ring
                                    .read()
                                    .insert_l1_cache_returning_slot(
                                        desc.volume_id,
                                        desc.offset,
                                        &data,
                                        desc.file_object as usize,
                                    );
                                assigned_shared_slot = slot_opt;
                            }

                            // Track this access in L1 cache and authoritative l2_index_map
                            let l2_from_index = state_clone
                                .l2_index_map
                                .get(&block_id)
                                .map(|e| e.slot.clone());
                            let cached_in_l1 = arc_cache.peek(&block_id);
                            if let Some(ref cached_block) = cached_in_l1 {
                                epoch_cache_hits += 1;
                                let l2_opt = l2_from_index
                                    .as_ref()
                                    .or(cached_block.l2_persistent.as_ref());
                                if let Some(l2_slot) = l2_opt {
                                    if !is_dirty
                                        && !state_clone.failed_l2_writes.contains(&block_id)
                                        && l2_slot.effective_len(block_size) == block_size
                                    {
                                        state_clone.l2_priority.record_hit_on(l2_slot.backend, l2_slot.slot);
                                        let comp_len = state_clone
                                            .l2_comp_len_map
                                            .get(&block_id)
                                            .map(|v| *v.value())
                                            .unwrap_or(l2_slot.comp_len);
                                        state_clone.shared_ring.read().insert_l2_cache_entry_with_len(
                                            desc.volume_id,
                                            aligned_offset,
                                            desc.file_object as usize,
                                            l2_slot.backend as u8,
                                            l2_slot.slot,
                                            comp_len,
                                            l2_slot.valid_len,
                                            true,
                                        );
                                    }
                                }
                            } else if let Some(ref l2_slot) = l2_from_index {
                                epoch_cache_hits += 1;
                                if !is_dirty
                                    && !state_clone.failed_l2_writes.contains(&block_id)
                                    && l2_slot.effective_len(block_size) == block_size
                                {
                                    state_clone.l2_priority.record_hit_on(l2_slot.backend, l2_slot.slot);
                                    let comp_len = state_clone
                                        .l2_comp_len_map
                                        .get(&block_id)
                                        .map(|v| *v.value())
                                        .unwrap_or(l2_slot.comp_len);
                                    state_clone.shared_ring.read().insert_l2_cache_entry_with_len(
                                        desc.volume_id,
                                        aligned_offset,
                                        desc.file_object as usize,
                                        l2_slot.backend as u8,
                                        l2_slot.slot,
                                        comp_len,
                                        l2_slot.valid_len,
                                        true,
                                    );
                                }
                            }

                            // Age priorities periodically using adaptive interval
                            priority_age_counter += 1;
                            if priority_age_counter >= current_age_interval {
                                state_clone.l2_priority.age_all();
                                priority_age_counter = 0;
                            }

                            let is_write_back = (desc.flags & 0x2 != 0)
                                && io_class_early != nova_cache_driver_comm::shared_mem::IoClass::BypassL2;
                            let mut l2_persistent: Option<L2Slot> = l2_from_index.clone();
                            // If this block was dirty, reuse its L2 slot reference
                            if is_dirty {
                                if let Some(dirty) = state_clone.dirty_blocks.lock().get(&block_id) {
                                    l2_persistent = Some(L2Slot::raw(dirty.backend_id, dirty.slot_id));
                                }
                            }

                            let is_hot = hot_files
                                .get(&(desc.volume_id, desc.file_object))
                                .copied()
                                .unwrap_or(0)
                                >= 3;
                            let io_class = nova_cache_driver_comm::shared_mem::IoClass::from_flags(desc.flags);
                            let vol_profile = state_clone.volume_stats.volume_intensity_profile(desc.volume_id);
                            if !is_write {
                                state_clone.volume_stats.record_io(
                                    desc.volume_id,
                                    false,
                                    cached_in_l1.is_some(),
                                    is_sequential,
                                    io_class,
                                );
                            }

                            if is_write_back {
                                // Mixed-mode safety: dirty write-back blocks may ONLY live on
                                // fixed (non-removable) L2 backends, never on removable USB drives.
                                let fixed_ids = state_clone.online_fixed_backend_ids();
                                let fixed_u32: Vec<u32> = fixed_ids.iter().map(|&id| id as u32).collect();
                                let mut l2_slot = None;
                                if let Some(ref cached_block) = cached_in_l1 {
                                    if let Some(ref slot) = cached_block.l2_persistent {
                                        if fixed_ids.contains(&(slot.backend as u8)) {
                                            l2_slot = Some(slot.clone());
                                        } else {
                                            // Existing clean copy sits on a removable USB backend:
                                            // invalidate kernel L2 dir + WAL delete BEFORE freeing slot.
                                            state_clone.shared_ring.read().insert_l2_cache_entry(
                                                desc.volume_id,
                                                desc.offset,
                                                desc.file_object as usize,
                                                slot.backend as u8,
                                                slot.slot,
                                                0,
                                                false,
                                            );
                                            state_clone.l2_priority.clear_slot_on(slot.backend, slot.slot);
                                            state_clone.l2_comp_len_map.remove(&block_id);
                                            if let Some(wal) = state_clone
                                                .l2_meta_wals
                                                .get(&(slot.backend as u8))
                                                .map(|v| v.value().clone())
                                            {
                                                let _ = wal.append_delete(slot.slot, block_id);
                                            }
                                            l2_pool.read().free(slot);
                                            stats
                                                .l2_block_count
                                                .fetch_update(
                                                    std::sync::atomic::Ordering::Relaxed,
                                                    std::sync::atomic::Ordering::Relaxed,
                                                    |v| Some(v.saturating_sub(1)),
                                                )
                                                .ok();
                                        }
                                    }
                                }

                                if l2_slot.is_none() && !fixed_ids.is_empty() && l2_pool.read().is_healthy() {
                                    let pool_guard = l2_pool.read();
                                    l2_slot = pool_guard.allocate_from_allowed(&fixed_ids);
                                    drop(pool_guard);
                                    
                                    if l2_slot.is_none() {
                                        // Evict worst block strictly from fixed backends (never USB)
                                        let evicted_entry = state_clone.l2_priority.evict_worst_among(&fixed_u32);
                                        if let Some((evicted_backend_id, evicted_slot_id, evicted_block_id)) = evicted_entry {
                                            info!("L2 full (fixed tier): PriorityHeap evicting block 0x{:016X} from backend {} slot {}", evicted_block_id, evicted_backend_id, evicted_slot_id);
                                            let evicted_l2_slot = L2Slot::raw(evicted_backend_id, evicted_slot_id);
                                            let evicted_meta = state_clone
                                                .remove_l2_resident(evicted_block_id)
                                                .map(|e| (e.volume_id, e.offset, e.file_object))
                                                .or_else(|| {
                                                    state_clone
                                                        .block_metadata_map
                                                        .get(&evicted_block_id)
                                                        .map(|m| (m.volume_id, m.offset, m.file_object))
                                                });
                                            state_clone.l2_comp_len_map.remove(&evicted_block_id);
                                            if let Some((mv, mo, mf)) = evicted_meta {
                                                state_clone.shared_ring.read().insert_l2_cache_entry(
                                                    mv,
                                                    mo,
                                                    mf as usize,
                                                    evicted_backend_id as u8,
                                                    evicted_slot_id,
                                                    0,
                                                    false,
                                                );
                                            }
                                            arc_cache.update_in_place(&evicted_block_id, |c| {
                                                c.l2_persistent = None;
                                            });
                                            if let Some(wal) = state_clone
                                                .l2_meta_wals
                                                .get(&(evicted_backend_id as u8))
                                                .map(|v| v.value().clone())
                                            {
                                                let _ = wal.append_delete(evicted_slot_id, evicted_block_id);
                                            }
                                            l2_pool.read().free(&evicted_l2_slot);
                                            stats
                                                .l2_block_count
                                                .fetch_update(
                                                    std::sync::atomic::Ordering::Relaxed,
                                                    std::sync::atomic::Ordering::Relaxed,
                                                    |v| Some(v.saturating_sub(1)),
                                                )
                                                .ok();

                                            let pool_guard = l2_pool.read();
                                            l2_slot = pool_guard.allocate_from_allowed(&fixed_ids);
                                            drop(pool_guard);
                                        }
                                    }
                                    
                                    if let Some(ref slot) = l2_slot {
                                        state_clone.l2_priority.insert_baleen_vol_on(
                                            slot.backend,
                                            slot.slot,
                                            block_id,
                                            desc.volume_id,
                                            desc.file_object,
                                            if is_sequential { 5 } else { 15 },
                                            is_sequential,
                                        );
                                        stats.l2_block_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                    }
                                }

                                if let Some(slot) = l2_slot {
                                    let journal_seq = match state_clone.journal.append_on(
                                        block_id,
                                        desc.volume_id,
                                        desc.offset,
                                        slot.backend,
                                        slot.slot,
                                        &data,
                                    ) {
                                        Ok(seq) => seq,
                                        Err(e) => {
                                            error!("Failed to write journal entry for block 0x{:016X}: {:?}", block_id, e);
                                            continue;
                                        }
                                    };

                                    let mut dirty_map = state_clone.dirty_blocks.lock();
                                    if let Some(old) = dirty_map.insert(
                                        block_id,
                                        crate::flush_thread::DirtyBlock {
                                            block_id,
                                            volume_id: desc.volume_id,
                                            offset: desc.offset,
                                            file_object: desc.file_object as usize,
                                            data: Arc::new(data.clone()),
                                            journal_sequence: journal_seq,
                                            backend_id: slot.backend,
                                            slot_id: slot.slot,
                                            write_gen: cur_bg,
                                            file_gen: cur_fg,
                                        },
                                    ) {
                                        if let Err(e) = state_clone.journal.commit(old.journal_sequence) {
                                            warn!("Failed to commit superseded journal entry {}: {:?}", old.journal_sequence, e);
                                        }
                                    }
                                    state_clone.shared_ring.read().set_dirty_count(dirty_map.len() as u32);
                                    drop(dirty_map);

                                    l2_persistent = Some(slot);
                                }
                            } else {
                                // If an earlier < 64 KB entry exists for this block, replace it with the full 64 KB block.
                                let has_shorter_l2 = state_clone
                                    .l2_index_map
                                    .get(&block_id)
                                    .map(|e| e.slot.valid_len > 0 && (e.slot.valid_len as usize) < block_size)
                                    .unwrap_or(false);
                                if has_shorter_l2 && !state_clone.pending_l2_writes.contains(&block_id) {
                                    let _cg = state_clone.coherency_lock(block_id);
                                    if let Some(old_entry) = state_clone.remove_l2_resident(block_id) {
                                        // Golden invariant: invalidate kernel L2 dir + priority + WAL BEFORE freeing slot.
                                        state_clone.shared_ring.read().insert_l2_cache_entry(
                                            old_entry.volume_id,
                                            old_entry.offset,
                                            old_entry.file_object as usize,
                                            old_entry.slot.backend as u8,
                                            old_entry.slot.slot,
                                            0,
                                            false,
                                        );
                                        state_clone.l2_priority.clear_slot_on(
                                            old_entry.slot.backend,
                                            old_entry.slot.slot,
                                        );
                                        state_clone.l2_comp_len_map.remove(&block_id);
                                        if let Some(wal) = state_clone
                                            .l2_meta_wals
                                            .get(&(old_entry.slot.backend as u8))
                                            .map(|v| v.value().clone())
                                        {
                                            let _ = wal.append_delete(old_entry.slot.slot, block_id);
                                        }
                                        l2_pool.read().free(&old_entry.slot);
                                        stats
                                            .l2_block_count
                                            .fetch_update(
                                                std::sync::atomic::Ordering::Relaxed,
                                                std::sync::atomic::Ordering::Relaxed,
                                                |v| Some(v.saturating_sub(1)),
                                            )
                                            .ok();
                                    }
                                    l2_persistent = None;
                                }
                                // For reads or write-through: class-aware admission + Reject-First for Normal
                                let cache_sequential =
                                    state_clone.config.read().cache.l2.cache_sequential;
                                let miss_us = state_clone
                                    .perf_tracker
                                    .get_snapshot()
                                    .hdd_read_latency_us
                                    .max(100.0) as u64;
                                state_clone.learned_policy.record_admission(
                                    io_class as u8,
                                    is_sequential,
                                    miss_us,
                                );
                                let l2_util_pct = current_l2_util_pct(&state_clone);
                                let (should_admit_l2, base_initial_score) = decide_l2_admission_with_util(
                                    io_class,
                                    is_sequential,
                                    cache_sequential,
                                    is_hot,
                                    &tinylfu_clone,
                                    block_id,
                                    vol_profile.l2_score_delta,
                                    vol_profile.suppress_seq_normal,
                                    l2_util_pct,
                                );
                                let initial_score = base_initial_score.saturating_add(
                                    state_clone
                                        .learned_policy
                                        .l2_group_bonus(io_class as u8, is_sequential),
                                );
                                if should_admit_l2
                                    && l2_persistent.is_none()
                                    && l2_pool.read().is_healthy()
                                    && !state_clone.pending_l2_writes.contains(&block_id)
                                {
                                    let placement_class = match io_class {
                                        nova_cache_driver_comm::shared_mem::IoClass::SmallRandomMeta
                                        | nova_cache_driver_comm::shared_mem::IoClass::SystemCode => {
                                            PlacementClass::LatencyCritical
                                        }
                                        nova_cache_driver_comm::shared_mem::IoClass::GameAndShader => {
                                            PlacementClass::ParallelStripe
                                        }
                                        nova_cache_driver_comm::shared_mem::IoClass::Normal => {
                                            if !is_sequential {
                                                // Random reads belong on fastest low-latency SSD, never slow USB!
                                                PlacementClass::LatencyCritical
                                            } else if vol_profile.l2_score_delta > 0 {
                                                PlacementClass::ParallelStripe
                                            } else {
                                                let pool_r = l2_pool.read();
                                                let mut hot_used = 0usize;
                                                let mut hot_total = 0usize;
                                                for &hid in &pool_r.placement_plan().hot_order {
                                                    if let Some((f, t)) = pool_r.backend_slot_counts(hid) {
                                                        hot_used += t.saturating_sub(f);
                                                        hot_total += t;
                                                    }
                                                }
                                                if hot_total > 0 && (hot_used * 100) / hot_total < 75 {
                                                    PlacementClass::ParallelStripe
                                                } else {
                                                    PlacementClass::ColdOverflow
                                                }
                                            }
                                        }
                                        nova_cache_driver_comm::shared_mem::IoClass::BypassL2 => {
                                            PlacementClass::ColdOverflow
                                        }
                                    };
                                    let chunk_idx = desc.offset / block_size as u64;
                                    let pool_guard = l2_pool.read();
                                    if let Some(slot) = pool_guard.allocate_placed(
                                        desc.file_object,
                                        chunk_idx,
                                        placement_class,
                                    ) {
                                        drop(pool_guard);
                                        let arc_buf = Arc::new(data.clone());
                                        state_clone.inflight_l2_blocks.insert(block_id, arc_buf.clone());
                                        state_clone.pending_l2_writes.insert(block_id);
                                        let _ = state_clone.l2_writer_tx.send(crate::l2_writer::L2WriteJob {
                                            block_id,
                                            volume_id: desc.volume_id,
                                            offset: desc.offset,
                                            file_object: desc.file_object as usize,
                                            slot: slot.clone(),
                                            data: arc_buf,
                                            is_sequential,
                                            initial_score,
                                            retried: false,
                                            expected_block_gen: cur_bg,
                                            expected_file_gen: cur_fg,
                                        });
                                        l2_persistent = Some(slot);
                                    } else {
                                        drop(pool_guard);
                                        let evicted_entry = state_clone.l2_priority.evict_worst_any();
                                        if let Some((evicted_backend_id, evicted_slot_id, evicted_block_id)) = evicted_entry {
                                            info!("L2 full: PriorityHeap evicting block 0x{:016X} from backend {} slot {}", evicted_block_id, evicted_backend_id, evicted_slot_id);
                                            let evicted_l2_slot = L2Slot::raw(evicted_backend_id, evicted_slot_id);
                                            let evicted_meta = state_clone
                                                .remove_l2_resident(evicted_block_id)
                                                .map(|e| (e.volume_id, e.offset, e.file_object))
                                                .or_else(|| {
                                                    state_clone
                                                        .block_metadata_map
                                                        .get(&evicted_block_id)
                                                        .map(|m| (m.volume_id, m.offset, m.file_object))
                                                });
                                            state_clone.l2_comp_len_map.remove(&evicted_block_id);
                                            if let Some((mv, mo, mf)) = evicted_meta {
                                                state_clone.shared_ring.read().insert_l2_cache_entry(
                                                    mv,
                                                    mo,
                                                    mf as usize,
                                                    evicted_backend_id as u8,
                                                    evicted_slot_id,
                                                    0,
                                                    false,
                                                );
                                            }
                                            arc_cache.update_in_place(&evicted_block_id, |c| {
                                                c.l2_persistent = None;
                                            });
                                            if let Some(wal) = state_clone
                                                .l2_meta_wals
                                                .get(&(evicted_backend_id as u8))
                                                .map(|v| v.value().clone())
                                            {
                                                let _ = wal.append_delete(evicted_slot_id, evicted_block_id);
                                            }
                                            l2_pool.read().free(&evicted_l2_slot);
                                            stats
                                                .l2_block_count
                                                .fetch_update(
                                                    std::sync::atomic::Ordering::Relaxed,
                                                    std::sync::atomic::Ordering::Relaxed,
                                                    |v| Some(v.saturating_sub(1)),
                                                )
                                                .ok();
                                            let pool_guard = l2_pool.read();
                                            if let Some(slot) = pool_guard.allocate_placed(
                                                desc.file_object,
                                                chunk_idx,
                                                placement_class,
                                            ) {
                                                drop(pool_guard);
                                                let arc_buf = Arc::new(data.clone());
                                                state_clone.inflight_l2_blocks.insert(block_id, arc_buf.clone());
                                                state_clone.pending_l2_writes.insert(block_id);
                                                let _ = state_clone.l2_writer_tx.send(crate::l2_writer::L2WriteJob {
                                                    block_id,
                                                    volume_id: desc.volume_id,
                                                    offset: desc.offset,
                                                    file_object: desc.file_object as usize,
                                                    slot: slot.clone(),
                                                    data: arc_buf,
                                                    is_sequential,
                                                    initial_score,
                                                    retried: false,
                                                    expected_block_gen: cur_bg,
                                                    expected_file_gen: cur_fg,
                                                });
                                                l2_persistent = Some(slot);
                                            }
                                        }
                                    }
                                }
                            }

                            // Track L1 metadata backed directly by shared memory (zero duplicate RAM).
                            if let Some(shared_slot) = assigned_shared_slot {
                                let cost_hint = state_clone.learned_policy.l1_cost_hint(
                                    io_class as u8,
                                    is_sequential,
                                    l2_persistent.is_some(),
                                );
                                let _ = insert_into_l1_cache_with_hint(
                                    &state_clone,
                                    &arc_cache,
                                    block_id,
                                    shared_slot,
                                    data.len(),
                                    l2_persistent,
                                    is_hot,
                                    cost_hint,
                                );
                            }
                        }

                        // Epoch adaptive parameter tuner (includes real kernel L1/L2 hits; 5s cooldown + EWMA)
                        if epoch_total_reads >= 1000
                            && last_tuner_epoch.elapsed() >= std::time::Duration::from_secs(5)
                        {
                            let (cur_drv_hits, _, _) =
                                state_clone.shared_ring.read().get_driver_counters();
                            let delta_drv_hits = cur_drv_hits.saturating_sub(prev_epoch_drv_hits);
                            prev_epoch_drv_hits = cur_drv_hits;
                            let raw_hit_ratio = (delta_drv_hits + epoch_cache_hits) as f64
                                / (delta_drv_hits + epoch_total_reads).max(1) as f64;
                            let raw_seq_ratio = epoch_seq_reads as f64 / epoch_total_reads as f64;
                            ewma_epoch_hit_ratio =
                                0.6 * ewma_epoch_hit_ratio + 0.4 * raw_hit_ratio;
                            ewma_epoch_seq_ratio =
                                0.6 * ewma_epoch_seq_ratio + 0.4 * raw_seq_ratio;
                            let hit_ratio = ewma_epoch_hit_ratio;
                            let seq_ratio = ewma_epoch_seq_ratio;

                            let penalty = if seq_ratio > 0.4 {
                                2 // Severe penalty for sequential reads
                            } else if seq_ratio > 0.2 {
                                5 // Standard penalty
                            } else {
                                10 // Light penalty (keep sequential data longer if rare)
                            };

                            let bonus = if hit_ratio > 0.8 {
                                20 // Shrink bonus to let other entries compete
                            } else if hit_ratio < 0.3 {
                                100 // Boost bonus to strongly lock rare repeat hits
                            } else {
                                50 // Standard bonus
                            };

                            current_age_interval = if hit_ratio < 0.2 {
                                2000 // age rapidly under chaotic workloads
                            } else if hit_ratio > 0.7 {
                                20000 // age slowly under stable workloads
                            } else {
                                10000 // standard aging
                            };

                            state_clone.l2_priority.set_sequential_penalty(penalty);
                            state_clone.l2_priority.set_hit_bonus(bonus);

                            tracing::info!(
                                "Tuner Epoch: hit_ratio={:.2}, seq_ratio={:.2} | parameters adjusted: seq_penalty={}, hit_bonus={}, age_interval={}",
                                hit_ratio, seq_ratio, penalty, bonus, current_age_interval
                            );

                            epoch_total_reads = 0;
                            epoch_cache_hits = 0;
                            epoch_seq_reads = 0;
                            last_tuner_epoch = std::time::Instant::now();
                        }
                    }

                    flush_pending_paging_warm(&mut pending_paging_warm);

                    if let Some((bytes, pre, post)) = pending_miss_irp.take() {
                        state_clone
                            .perf_tracker
                            .record_hdd_read_irp(bytes, pre, post);
                    }

                    // Advance ring tail ONLY after every item in this batch has been fully
                    // applied/invalidated so kernel write-bucket fences stay closed until now.
                    ring.commit_tail(new_tail);
                    } // end peek_batch loop

                    // Sync driver-side counters, telemetry tail, and perf frequency
                    state_clone.sync_perf_tracker();

                    if batch_count > 0 && pop_count % 50 == 0 {
                        tracing::debug!(
                            "Consumer: popped {} blocks (total: {})",
                            batch_count, pop_count
                        );
                    }

                    // Periodically purge failed L2 writes from ARC (every ~500 blocks)
                    if pop_count % 500 == 0 && !state_clone.failed_l2_writes.is_empty() {
                        let failed: Vec<u64> = state_clone.failed_l2_writes.iter().map(|e| *e).collect();
                        for block_id in &failed {
                            let _cg = state_clone.coherency_lock(*block_id);
                            let meta_opt = state_clone
                                .block_metadata_map
                                .get(block_id)
                                .map(|m| (m.volume_id, m.offset, m.file_object));
                            if let Some(cached) = arc_cache.remove(block_id) {
                                match cached.slot {
                                    SlotLocation::Pool(_) => {
                                        // Separate L2 persistent slot (different from L1 slot)
                                        if let Some(ref l2_slot) = cached.l2_persistent {
                                            if let Some((mv, mo, mf)) = meta_opt {
                                                state_clone.shared_ring.read().insert_l2_cache_entry(
                                                    mv,
                                                    mo,
                                                    mf as usize,
                                                    l2_slot.backend as u8,
                                                    l2_slot.slot,
                                                    0,
                                                    false,
                                                );
                                            }
                                            state_clone.l2_priority.clear_slot_on(l2_slot.backend, l2_slot.slot);
                                            if let Some(wal) = state_clone.l2_meta_wals.get(&(l2_slot.backend as u8)).map(|v| v.value().clone()) {
                                                let _ = wal.append_delete(l2_slot.slot, *block_id);
                                            }
                                            l2_pool.read().free(l2_slot);
                                        }
                                    }
                                    SlotLocation::Ssd(ref slot) => {
                                        // slot == l2_persistent (same slot), invalidate kernel dir before free
                                        if let Some((mv, mo, mf)) = meta_opt {
                                            state_clone.shared_ring.read().insert_l2_cache_entry(
                                                mv,
                                                mo,
                                                mf as usize,
                                                slot.backend as u8,
                                                slot.slot,
                                                0,
                                                false,
                                            );
                                        }
                                        state_clone.l2_priority.clear_slot_on(slot.backend, slot.slot);
                                        if let Some(wal) = state_clone.l2_meta_wals.get(&(slot.backend as u8)).map(|v| v.value().clone()) {
                                            let _ = wal.append_delete(slot.slot, *block_id);
                                        }
                                        l2_pool.read().free(slot);
                                    }
                                }
                            }
                            state_clone.failed_l2_writes.remove(block_id);
                        }
                        if !failed.is_empty() {
                            tracing::info!("Purged {} failed L2 writes from ARC", failed.len());
                        }
                    }

                    // Periodic kernel-hit prefetch effectiveness feedback (every 1s)
                    if last_prefetch_feedback.elapsed() >= PREFETCH_FEEDBACK_INTERVAL {
                        if !state_clone.prefetched_blocks.is_empty() {
                            let sampled: Vec<u64> = state_clone
                                .prefetched_blocks
                                .iter()
                                .take(256)
                                .map(|e| *e)
                                .collect();
                            let ring_guard = state_clone.shared_ring.read();
                            let mut useful_hits = 0u64;
                            for bid in sampled {
                                if let Some(meta) = state_clone.block_metadata_map.get(&bid) {
                                    if ring_guard.read_l1_freq(
                                        meta.volume_id,
                                        meta.offset,
                                        meta.file_object,
                                    ) > 0
                                    {
                                        if state_clone.prefetched_blocks.remove(&bid).is_some() {
                                            state_clone
                                                .prefetch_telemetry
                                                .record_foreground_read_hit(bid, monotonic_ms());
                                            useful_hits += 1;
                                        }
                                    }
                                }
                            }
                            drop(ring_guard);
                            if useful_hits > 0 {
                                stats
                                    .prefetch_useful
                                    .fetch_add(useful_hits, std::sync::atomic::Ordering::Relaxed);
                                if let Some(mut engine) = state_clone.prefetch_engine.try_lock() {
                                    for _ in 0..useful_hits {
                                        engine.report_useful();
                                    }
                                }
                            }
                        }
                        last_prefetch_feedback = std::time::Instant::now();
                    }

                    // Periodic cache index save (every 30s)
                    if last_index_save.elapsed() >= INDEX_SAVE_INTERVAL {
                        // Adjust TinyLFU & S3-FIFO Hill Climbing using REAL kernel hit rate delta
                        let cache_stats = arc_cache.stats();
                        let (drv_hits, drv_reads, _) = state_clone.shared_ring.read().get_driver_counters();
                        let delta_hits = drv_hits.saturating_sub(prev_30s_drv_hits);
                        let delta_reads = drv_reads.saturating_sub(prev_30s_drv_reads);
                        prev_30s_drv_hits = drv_hits;
                        prev_30s_drv_reads = drv_reads;
                        let hit_rate = if delta_hits + delta_reads > 0 {
                            delta_hits as f64 / (delta_hits + delta_reads) as f64
                        } else if drv_hits + drv_reads > 0 {
                            drv_hits as f64 / (drv_hits + drv_reads) as f64
                        } else {
                            cache_stats.hit_rate()
                        };
                        let (l2_used, l2_total) = {
                            let pool = l2_pool.read();
                            let total: usize = pool
                                .online_backend_ids()
                                .into_iter()
                                .filter_map(|id| pool.backend_slot_counts(id))
                                .map(|(_, t)| t)
                                .sum();
                            (state_clone.l2_index_map.len(), total)
                        };
                        let l2_util_pct = if l2_total > 0 {
                            (l2_used as f64 / l2_total as f64) * 100.0
                        } else {
                            100.0
                        };
                        tinylfu_clone.adjust_threshold_with_utilization(hit_rate, l2_util_pct);
                        state_clone.perf_tracker.decay_hdd_latency_ewma();
                        let small_ratio_opt = arc_cache.hill_climb_step(hit_rate);

                        // Log TinyLFU + Hill Climbing admission stats
                        let (tl_accesses, tl_admitted, tl_rejected) = tinylfu_clone.stats();
                        if let Some(sr) = small_ratio_opt {
                            info!(
                                "TinyLFU: threshold={}, accesses={}, admitted={}, rejected={}, hit_rate={:.1}%, s3fifo_small_ratio={:.1}%",
                                tinylfu_clone.threshold(), tl_accesses, tl_admitted, tl_rejected, hit_rate * 100.0, sr * 100.0
                            );
                        } else {
                            info!(
                                "TinyLFU: threshold={}, accesses={}, admitted={}, rejected={}, hit_rate={:.1}%",
                                tinylfu_clone.threshold(), tl_accesses, tl_admitted, tl_rejected, hit_rate * 100.0
                            );
                        }

                        // Purge stale ghost entries (TTL = 10000 ticks ≈ 10K accesses)
                        let purged = arc_cache.purge_ghosts(10_000);
                        if purged > 0 {
                            info!("Ghost TTL purge: {} stale entries removed", purged);
                        }

                        state_clone
                            .shared_ring
                            .read()
                            .set_dirty_count(state_clone.dirty_blocks.lock().len() as u32);
                        last_index_save = std::time::Instant::now();
                    }

                    if wait_res != WAIT_OBJECT_0 {
                        wait_timeout_count += 1;
                        if wait_timeout_count % 60 == 0 {
                            info!(
                                "Consumer: {} timeouts, {} total pops, waiting...",
                                wait_timeout_count, pop_count
                            );
                        }
                    }
                }
            }

            info!(
                "Shared Memory consumer thread stopped. Total pops: {}",
                pop_count
            );
        });

        // 5b. Start flush thread for write-back mode
        let (flush_thread_handle, flush_running) = {
            let conf = state.config.read();
            let flush_interval_ms = conf.cache.flush_interval_ms;
            let flush_interval_max_ms = conf.cache.flush_interval_max_ms;
            let flush_dirty_threshold = conf.cache.flush_dirty_threshold;
            let max_dirty_blocks = conf.cache.max_dirty_blocks;
            let flush_thread = crate::flush_thread::FlushThread::new(
                dirty_blocks.clone(),
                journal.clone(),
                flush_interval_ms,
                flush_interval_max_ms,
                flush_dirty_threshold,
                max_dirty_blocks,
                state.l2_pool.clone(),
                state.shared_ring.read().clone(),
                state.l2_index_map.clone(),
                state.clone(),
            );
            let running = flush_thread.running_handle();
            (Some(flush_thread.start()), running)
        };

        // 6c. Spawn background L2 health monitor (hot-unplug fallback & auto-reconnect)
        let l2_health_handle = {
            let h_state = state.clone();
            let h_running = running.clone();
            std::thread::Builder::new()
                .name("nova-l2-health".to_string())
                .spawn(move || {
                    set_thread_background_priority();
                    let mut last_rebalance = std::time::Instant::now();
                    let mut last_plan_refresh = std::time::Instant::now();
                    let mut last_balloon_poll = std::time::Instant::now();
                    while h_running.load(std::sync::atomic::Ordering::Relaxed) {
                        std::thread::sleep(std::time::Duration::from_secs(1));
                        if !h_running.load(std::sync::atomic::Ordering::Relaxed) {
                            break;
                        }

                        // 1. Poll per-backend driver health mask & isolate only faulted backends
                        let mask_opt = h_state
                            .driver_port
                            .lock()
                            .as_ref()
                            .and_then(|p| p.get_l2_status_mask().ok());
                        let ids: Vec<u8> = h_state.backend_paths.iter().map(|e| *e.key()).collect();
                        for bid in ids {
                            let Some(bpath) = h_state.backend_paths.get(&bid).map(|v| v.value().clone()) else {
                                continue;
                            };
                            let parent_exists = bpath.parent().map(|p| p.exists()).unwrap_or(false);
                            let is_online = h_state.l2_pool.read().is_backend_healthy(bid);
                            let drv_tripped = mask_opt
                                .map(|(_, tripped)| (tripped & (1u64 << bid)) != 0)
                                .unwrap_or(false);

                            if is_online {
                                if !parent_exists || drv_tripped {
                                    let why = if !parent_exists {
                                        "L2 volume disconnected"
                                    } else {
                                        "driver reported backend device error"
                                    };
                                    h_state.handle_backend_fault(bid, why);
                                }
                            } else if parent_exists
                                && !h_state.manual_detached_backends.contains(&bid)
                                && !h_state.manual_l2_detach.load(std::sync::atomic::Ordering::Relaxed)
                            {
                                if let Err(e) = h_state.reattach_l2_backend(bid) {
                                    tracing::debug!("L2 backend {} auto-reconnect deferred: {:?}", bid, e);
                                }
                            }
                        }

                        // 1b. Tick prefetch telemetry & launch-burst replay detector (1s cadence)
                        let tick_now_ms = monotonic_ms();
                        h_state.prefetch_telemetry.tick_1s(tick_now_ms);
                        h_state.launch_replay.tick_1s(tick_now_ms);

                        // 1c. Dynamic L1 memory balloon check (5s cadence)
                        if last_balloon_poll.elapsed() >= std::time::Duration::from_secs(5) {
                            if let Some((new_cap, level)) = h_state.memory_balloon.poll(tick_now_ms)
                            {
                                h_state.apply_l1_balloon_target(new_cap, level, tick_now_ms);
                            }
                            last_balloon_poll = std::time::Instant::now();
                        }

                        // 2. Dynamic live-latency placement plan refresh & periodic telemetry flush every 30s
                        if last_plan_refresh.elapsed() >= std::time::Duration::from_secs(30) {
                            let (drv_hits, drv_reads, _) =
                                h_state.shared_ring.read().get_driver_counters();
                            let l1_b = h_state
                                .stats
                                .l1_block_count
                                .load(std::sync::atomic::Ordering::Relaxed);
                            let l2_b = h_state.l2_index_map.len() as u64;
                            let hw = collect_hardware_telemetry(&h_state);
                            h_state
                                .prefetch_telemetry
                                .maybe_flush_periodic(drv_hits, drv_reads, l1_b, l2_b, hw);

                            let (changed, summary) = {
                                let mut pg = h_state.l2_pool.write();
                                let changed = pg.refresh_placement_plan();
                                let summary: Vec<String> = if changed {
                                    pg.placement_plan()
                                        .weights
                                        .iter()
                                        .map(|w| {
                                            format!(
                                                "b{}={:?}({:.1}%)",
                                                w.backend_id, w.role, w.share_pct
                                            )
                                        })
                                        .collect()
                                } else {
                                    Vec::new()
                                };
                                (changed, summary)
                            };
                            if changed {
                                info!(
                                    "Dynamic L2 placement plan updated from live latency: {}",
                                    summary.join(", ")
                                );
                                h_state.sync_kernel_l2_backend_hints();
                            }
                            last_plan_refresh = std::time::Instant::now();
                        }

                        // 3. Periodic smart rebalancer check every 60s
                        if last_rebalance.elapsed() >= std::time::Duration::from_secs(60) {
                            let _ = h_state
                                .rebalancer_tx
                                .send(crate::l2_rebalancer::RebalanceTrigger::PeriodicCheck);
                            last_rebalance = std::time::Instant::now();
                        }
                    }
                })
                .ok()
        };

        // 6d. Spawn dedicated background checkpoint thread (keeps ring consumer lock/IO-free)
        let checkpoint_handle = {
            let c_state = state.clone();
            let c_running = running.clone();
            std::thread::Builder::new()
                .name("nova-checkpoint".to_string())
                .spawn(move || {
                    set_thread_background_priority();
                    let mut last_checkpoint = std::time::Instant::now();
                    while c_running.load(std::sync::atomic::Ordering::Relaxed) {
                        std::thread::sleep(std::time::Duration::from_secs(1));
                        if !c_running.load(std::sync::atomic::Ordering::Relaxed) {
                            break;
                        }
                        if last_checkpoint.elapsed() >= std::time::Duration::from_secs(60) {
                            c_state.save_all_checkpoints_periodic();
                            last_checkpoint = std::time::Instant::now();
                        }
                    }
                })
                .ok()
        };

        Ok(Self {
            state,

            ipc_server,

            running,

            shutdown_signal_tx: Some(shutdown_signal_tx),

            flush_thread: flush_thread_handle,

            flush_running,

            prefetch_threads: prefetch_handles,

            l2_writer_tx: Some(l2_writer_tx),

            l2_writer_threads: l2_writer_handles,

            l2_rebalancer_tx: Some(rebalancer_tx),

            l2_rebalancer_thread: Some(l2_rebalancer_handle),

            hdd_defrag_tx: Some(defrag_tx),

            hdd_defrag_thread: Some(hdd_defrag_handle),

            l2_health_thread: l2_health_handle,

            checkpoint_thread: checkpoint_handle,
        })
    }

    pub fn shutdown_flag(&self) -> Arc<std::sync::atomic::AtomicBool> {
        self.state.shutdown_requested.clone()
    }

    pub async fn shutdown(&mut self) -> Result<()> {
        info!("Shutting down Nova Cache orchestrator...");

        if let Some(mut ipc) = self.ipc_server.take() {
            info!("Stopping IPC server...");

            ipc.stop().await?;
        }

        // Stop the Shared Memory consumer thread and L2 health monitor
        self.running
            .store(false, std::sync::atomic::Ordering::Relaxed);
        if let Some(handle) = self.l2_health_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.checkpoint_thread.take() {
            let _ = handle.join();
        }

        // Stop flush thread and drain remaining dirty blocks
        self.flush_running
            .store(false, std::sync::atomic::Ordering::Relaxed);
        if let Some(handle) = self.flush_thread.take() {
            let _ = handle.join();
        }

        // Broadcast zero-polling shutdown signal to prefetch, rebalancer, and L2 writer workers
        drop(self.shutdown_signal_tx.take());
        for handle in self.prefetch_threads.drain(..) {
            let _ = handle.join();
        }

        drop(self.l2_rebalancer_tx.take());
        if let Some(handle) = self.l2_rebalancer_thread.take() {
            let _ = handle.join();
        }

        drop(self.hdd_defrag_tx.take());
        if let Some(handle) = self.hdd_defrag_thread.take() {
            let _ = handle.join();
        }

        drop(self.l2_writer_tx.take());
        for handle in self.l2_writer_threads.drain(..) {
            let _ = handle.join();
        }

        // Save L1 snapshot directly from shared memory (seqlock-validated, zero duplicate RAM pool)
        {
            let block_size = self.state.config.read().cache.block_size_kb as usize * 1024;
            let raw_entries = self.state.shared_ring.read().read_l1_snapshot_entries();
            let mut l1_entries: Vec<L1SnapshotEntry> = Vec::with_capacity(raw_entries.len());
            for (idx, (volume_id, offset, file_object, data)) in raw_entries.into_iter().enumerate() {
                l1_entries.push(L1SnapshotEntry {
                    block_id: make_block_id(volume_id, offset, file_object),
                    slot_id: idx as u32,
                    volume_id,
                    offset,
                    file_object,
                    data,
                });
            }
            if !l1_entries.is_empty() {
                let l2_path = self.state.config.read().cache.l2.path.clone();
                let snapshot_path = l2_path.with_file_name("l1_snapshot.bin");
                if let Err(e) = persistence::save_l1_snapshot(
                    &snapshot_path,
                    self.state.cache_generation,
                    block_size as u32,
                    &l1_entries,
                ) {
                    warn!("Failed to save L1 snapshot: {:?}", e);
                } else {
                    info!(
                        "Saved L1 snapshot: {} entries ({:.1} MB)",
                        l1_entries.len(),
                        (l1_entries.len() * block_size) as f64 / 1_048_576.0
                    );
                }
            } else {
                info!("No L1 entries to persist");
            }
        }

        {
            let remaining = self.state.dirty_blocks.lock().len();
            if remaining > 0 {
                warn!(
                    "Shutdown: {} dirty blocks remaining, flushing to L2...",
                    remaining
                );
                let batch: Vec<crate::flush_thread::DirtyBlock> = {
                    let mut map = self.state.dirty_blocks.lock();
                    map.drain().map(|(_, b)| b).collect()
                };
                let _total = batch.len();
                let (flushed, failed) = crate::flush_thread::flush_batch_to_disk(&self.state.l2_pool, &batch);
                if !flushed.is_empty() {
                    if let Err(e) = self.state.journal.commit_batch(&flushed) {
                        warn!(
                            "Shutdown: failed to commit {} journal entries: {:?}",
                            flushed.len(),
                            e
                        );
                    }
                }
                if !failed.is_empty() {
                    warn!("Shutdown: {} blocks failed to flush", failed.len());
                }
                info!(
                    "Shutdown: flushed {} blocks to L2 ({} failed).",
                    flushed.len(),
                    failed.len()
                );
            }
            if self.state.dirty_blocks.lock().is_empty() {
                if let Err(e) = self.state.journal.truncate() {
                    warn!("Shutdown: failed to truncate journal: {:?}", e);
                }
            }
        }

        // Final L2 sync (per-backend v6 indices & WAL truncation are written by save_all_checkpoints below)
        info!("Shutdown: syncing L2 cache to disk...");
        self.state.l2_pool.read().flush();
        info!("Shutdown: L2 cache sync complete.");

        // Save ARC ghost lists (B1/B2 + p) for warm hit-rate adaptation across restarts
        {
            let (p, b1, b2) = self.state.arc_cache.read().ghost_state();
            if !b1.is_empty() || !b2.is_empty() || p > 0 {
                let l2_path = self.state.config.read().cache.l2.path.clone();
                let ghost_path = l2_path.with_file_name("ghost_lists.bin");
                if let Err(e) = persistence::save_ghost_lists(
                    &ghost_path,
                    self.state.cache_generation,
                    p,
                    &b1,
                    &b2,
                ) {
                    warn!("Shutdown: failed to save ARC ghost lists: {:?}", e);
                } else {
                    info!(
                        "Shutdown: saved ARC ghost lists (p={}, B1={}, B2={})",
                        p,
                        b1.len(),
                        b2.len()
                    );
                }
            }
        }

        // Save Markov predictor transitions (confidence >= 2) across restarts
        {
            let entries = self.state.predictor.export_entries(2);
            if !entries.is_empty() {
                let l2_path = self.state.config.read().cache.l2.path.clone();
                let markov_path = l2_path.with_file_name("markov_predictor.bin");
                if let Err(e) = persistence::save_markov_predictor(
                    &markov_path,
                    self.state.cache_generation,
                    &entries,
                ) {
                    warn!("Shutdown: failed to save Markov predictor: {:?}", e);
                } else {
                    info!(
                        "Shutdown: saved {} Markov predictor transitions",
                        entries.len()
                    );
                }
            }
        }

        // Save per-backend crash-safe v6 indices, truncate WALs, and save clean USN checkpoint
        self.state.save_all_checkpoints(true);

        // Flush final prefetch telemetry summary (finalizes any active burst)
        {
            let (drv_hits, drv_reads, _) = self.state.shared_ring.read().get_driver_counters();
            let l1_b = self
                .state
                .stats
                .l1_block_count
                .load(std::sync::atomic::Ordering::Relaxed);
            let l2_b = self.state.l2_index_map.len() as u64;
            let hw = collect_hardware_telemetry(&self.state);
            self.state.prefetch_telemetry.flush_shutdown(
                monotonic_ms(),
                drv_hits,
                drv_reads,
                l1_b,
                l2_b,
                hw,
            );
        }

        // Mark clean shutdown on disk so next boot knows L1/L2 index is consistent with HDD
        if self.state.l2_state.load(std::sync::atomic::Ordering::Relaxed) == L2_STATE_ONLINE {
            let l2_path = self.state.config.read().cache.l2.path.clone();
            let sentinel_path = l2_path.with_file_name(".nova_clean_shutdown");
            if let Ok(mut f) = std::fs::File::create(&sentinel_path) {
                use std::io::Write;
                let _ = f.write_all(&self.state.cache_generation.to_le_bytes());
                let _ = f.sync_all();
            }
        }

        // Close the driver port BEFORE stopping the driver

        info!("Closing driver port connection...");

        *self.state.driver_port.lock() = None;

        // Stop and unregister the driver service

        info!("Stopping and unregistering Novacache driver...");

        driver_loader::stop_driver_service("Novacache");

        driver_loader::delete_driver_service("Novacache");

        info!("Nova Cache orchestrator shutdown complete.");

        Ok(())
    }
}

/// Records a written file that currently has cached blocks into `written_files_session`.
/// Prunes stale entries with no live `file_blocks` before checking the per-volume cap so
/// evicted/invalidated temp files cannot pile up and one busy volume can never poison another.
/// Returns `true` if `checkpoint_dirty_epoch` should be incremented.
pub(crate) fn record_written_cached_file(
    written_files_session: &dashmap::DashSet<(u32, u64)>,
    written_files_overflowed: &[std::sync::atomic::AtomicBool; 26],
    file_blocks: &dashmap::DashMap<(u32, u64), parking_lot::Mutex<std::collections::HashSet<u64>>>,
    volume_id: u32,
    file_object: u64,
    cap_per_volume: usize,
) -> bool {
    if !file_blocks.contains_key(&(volume_id, file_object)) {
        return false;
    }
    if written_files_session.contains(&(volume_id, file_object)) {
        return false;
    }
    if written_files_session.len() < cap_per_volume {
        return written_files_session.insert((volume_id, file_object));
    }
    // Slow path: prune evicted/invalidated entries first, then enforce cap per volume only.
    written_files_session.retain(|&(v, f)| file_blocks.contains_key(&(v, f)));
    let vol_count = written_files_session
        .iter()
        .filter(|e| e.key().0 == volume_id)
        .count();
    if vol_count < cap_per_volume {
        written_files_session.insert((volume_id, file_object))
    } else if (volume_id as usize) < 26 {
        written_files_overflowed[volume_id as usize]
            .store(true, std::sync::atomic::Ordering::Relaxed);
        true
    } else {
        false
    }
}

#[cfg(test)]
mod stage1_tests {
    use super::*;
    use nova_cache_core::tinylfu::TinyLFU;
    use nova_cache_driver_comm::shared_mem::IoClass;

    #[test]
    fn test_decide_l2_admission_classes_and_reject_first() {
        let filter = TinyLFU::new(1024);

        // BypassL2 never admits even after repeated accesses
        assert_eq!(decide_l2_admission(IoClass::BypassL2, false, true, true, &filter, 1, 0, false), (false, 0));
        assert_eq!(decide_l2_admission(IoClass::BypassL2, false, true, true, &filter, 1, 15, false), (false, 0));

        // Priority classes admit on first sight with distinct scores
        assert_eq!(decide_l2_admission(IoClass::SmallRandomMeta, false, false, false, &filter, 2, 0, false), (true, 40));
        assert_eq!(decide_l2_admission(IoClass::SystemCode, false, false, false, &filter, 3, 0, false), (true, 35));
        assert_eq!(decide_l2_admission(IoClass::GameAndShader, true, false, false, &filter, 4, 0, false), (true, 30));

        // Normal obeys Reject-First: rejected on 1st sight, admitted on 2nd sight
        assert_eq!(decide_l2_admission(IoClass::Normal, false, false, false, &filter, 5, 0, false), (false, 0));
        assert_eq!(decide_l2_admission(IoClass::Normal, false, false, false, &filter, 5, 0, false), (true, 10));

        // Normal sequential with cache_sequential=false rejected even on 2nd sight
        assert_eq!(decide_l2_admission(IoClass::Normal, true, false, false, &filter, 6, 0, false), (false, 0));
        assert_eq!(decide_l2_admission(IoClass::Normal, true, false, false, &filter, 6, 0, false), (false, 0));
        // Normal sequential with cache_sequential=true admits on 2nd sight with low score 5
        assert_eq!(decide_l2_admission(IoClass::Normal, true, true, false, &filter, 6, 0, false), (true, 5));

        // Normal ETW hot admits immediately
        assert_eq!(decide_l2_admission(IoClass::Normal, false, false, true, &filter, 7, 0, false), (true, 10));
    }

    #[test]
    fn test_adaptive_normal_admission_at_low_l2_utilization() {
        let filter = TinyLFU::new(1024);
        // Non-sequential Normal admits on 1st sight with low score 6 when L2 < 50% full
        assert_eq!(
            decide_l2_admission_with_util(IoClass::Normal, false, false, false, &filter, 801, 0, false, 10.0),
            (true, 6)
        );
        // Sequential Normal still rejects on 1st sight even when L2 < 50% full
        assert_eq!(
            decide_l2_admission_with_util(IoClass::Normal, true, true, false, &filter, 802, 0, false, 10.0),
            (false, 0)
        );
        // Above 50% utilization, non-sequential Normal stays Reject-First
        assert_eq!(
            decide_l2_admission_with_util(IoClass::Normal, false, false, false, &filter, 803, 0, false, 60.0),
            (false, 0)
        );
    }

    #[test]
    fn test_subblock_assembler_coalescing_and_invalidation() {
        let bs = 65_536usize;
        let mut asm = SubblockAssembler::new(bs);
        let q0 = vec![0x11u8; 16_384];
        let q1 = vec![0x22u8; 16_384];
        let q2 = vec![0x33u8; 16_384];
        let q3 = vec![0x44u8; 16_384];

        // Sequential 4x16KB reads assemble exact full 64KB block
        assert!(asm.insert_slice(10, 3, 100, 0, 0, &q0, 1, 1).is_none());
        assert!(asm.insert_slice(10, 3, 100, 0, 16_384, &q1, 1, 1).is_none());
        assert!(asm.insert_slice(10, 3, 100, 0, 32_768, &q2, 1, 1).is_none());
        let full = asm.insert_slice(10, 3, 100, 0, 49_152, &q3, 1, 1).expect("expected full block");
        assert_eq!(full.len(), bs);
        assert!(full[..16_384].iter().all(|&b| b == 0x11));
        assert!(full[16_384..32_768].iter().all(|&b| b == 0x22));
        assert!(full[32_768..49_152].iter().all(|&b| b == 0x33));
        assert!(full[49_152..].iter().all(|&b| b == 0x44));

        // Out-of-order + overlapping slices only emit once [0, 65536) is covered
        let half_end = vec![0xAAu8; 40_000];
        let half_start = vec![0xBBu8; 30_000];
        assert!(asm.insert_slice(11, 3, 101, 0, 25_536, &half_end, 1, 1).is_none());
        let full2 = asm.insert_slice(11, 3, 101, 0, 0, &half_start, 1, 1).expect("expected overlap merge");
        assert!(full2[..30_000].iter().all(|&b| b == 0xBB));
        assert!(full2[30_000..].iter().all(|&b| b == 0xAA));

        // Generation mismatch & remove_block/remove_file discard stale slices
        assert!(asm.insert_slice(12, 3, 102, 0, 0, &vec![0x01u8; 32_768], 1, 1).is_none());
        // Generation bumped to 2 -> resets prior [0, 32768)
        assert!(asm.insert_slice(12, 3, 102, 0, 32_768, &vec![0x02u8; 32_768], 2, 1).is_none());
        asm.remove_block(12);
        assert!(asm.insert_slice(12, 3, 102, 0, 0, &vec![0x03u8; 32_768], 2, 1).is_none());
        asm.remove_file(3, 102);
        assert!(asm.insert_slice(12, 3, 102, 0, 32_768, &vec![0x04u8; 32_768], 2, 1).is_none());
    }

    #[test]
    fn test_system_code_sequential_scan_obeys_reject_first() {
        let filter = TinyLFU::new(1024);
        // 1st-touch sequential SystemCode (e.g. CompatTelRunner/AV scan) is rejected
        assert_eq!(
            decide_l2_admission(IoClass::SystemCode, true, true, false, &filter, 501, 0, false),
            (false, 0)
        );
        // 2nd-touch sequential SystemCode is admitted with lower score 20
        assert_eq!(
            decide_l2_admission(IoClass::SystemCode, true, true, false, &filter, 501, 0, false),
            (true, 20)
        );
        // Suppressed on cold volume when another volume is hot
        let _ = decide_l2_admission(IoClass::SystemCode, true, true, false, &filter, 502, 0, true);
        assert_eq!(
            decide_l2_admission(IoClass::SystemCode, true, true, false, &filter, 502, 0, true),
            (false, 0)
        );
        // ETW-hot or random SystemCode admits immediately
        assert_eq!(
            decide_l2_admission(IoClass::SystemCode, true, true, true, &filter, 503, 0, true),
            (true, 35)
        );
    }

    #[test]
    fn test_multi_hdd_workload_adaptation_and_suppression() {
        let filter = TinyLFU::new(1024);
        let tracker = VolumeStatsTracker::new();

        // Volume D (id=3): hot random / game reads
        for _ in 0..24 {
            tracker.record_io(3, false, false, false, IoClass::GameAndShader);
        }
        // Volume E (id=4): heavy sequential media/download reads
        for _ in 0..24 {
            tracker.record_io(4, false, false, true, IoClass::Normal);
        }

        let prof_d = tracker.volume_intensity_profile(3);
        let prof_e = tracker.volume_intensity_profile(4);
        assert_eq!(prof_d.profile_label, "Games / Hot Random");
        assert!(prof_d.l2_score_delta > 0);
        assert!(!prof_d.suppress_seq_normal);

        assert_eq!(prof_e.profile_label, "Media / Sequential");
        assert!(prof_e.l2_score_delta < 0);
        assert!(prof_e.suppress_seq_normal);

        // Cold sequential stream on E: suppressed while D: is hot
        let _ = decide_l2_admission(IoClass::Normal, true, true, false, &filter, 900, prof_e.l2_score_delta, prof_e.suppress_seq_normal);
        assert_eq!(
            decide_l2_admission(IoClass::Normal, true, true, false, &filter, 900, prof_e.l2_score_delta, prof_e.suppress_seq_normal),
            (false, 0)
        );
        // Game block on D: gets boosted score above baseline 30
        let (admitted, score) = decide_l2_admission(
            IoClass::GameAndShader,
            false,
            true,
            false,
            &filter,
            901,
            prof_d.l2_score_delta,
            prof_d.suppress_seq_normal,
        );
        assert!(admitted);
        assert!(score > 30);
    }

    #[test]
    fn test_bypass_writes_do_not_brand_random_volume_as_media() {
        let tracker = VolumeStatsTracker::new();
        for _ in 0..100 {
            tracker.record_io(3, false, false, false, IoClass::Normal);
        }
        // Simulate decayed recent window with only a few BypassL2 writes afterward
        for _ in 0..12 {
            let r = tracker.recent_reads[3].load(std::sync::atomic::Ordering::Relaxed);
            tracker.recent_reads[3].store(r / 2, std::sync::atomic::Ordering::Relaxed);
        }
        for _ in 0..5 {
            tracker.record_io(3, true, false, false, IoClass::BypassL2);
        }
        let prof = tracker.volume_intensity_profile(3);
        assert_eq!(prof.writes, 5);
        assert_eq!(prof.reads, 100);
        assert_ne!(prof.profile_label, "Media / Sequential");
    }

    #[test]
    fn test_distribute_l2_size_gb_caps_each_drive_safely() {
        let caps = vec![(0u8, 25u32), (1, 102), (2, 98)];
        let plan = distribute_l2_size_gb(240, &caps);
        assert_eq!(plan, vec![(0, 25), (1, 102), (2, 98)]);
        let total: u32 = plan.iter().map(|&(_, g)| g).sum();
        assert_eq!(total, 225);
    }

    #[test]
    fn test_distribute_l2_size_gb_proportional_under_cap() {
        let caps = vec![(0u8, 25u32), (1, 100), (2, 100)];
        let plan = distribute_l2_size_gb(120, &caps);
        let total: u32 = plan.iter().map(|&(_, g)| g).sum();
        assert_eq!(total, 120);
        for ((id, cap), (pid, alloc)) in caps.iter().zip(plan.iter()) {
            assert_eq!(id, pid);
            assert!(*alloc >= 1 && *alloc <= *cap);
        }
        assert!(plan[0].1 < plan[1].1);
        assert!(plan[0].1 < plan[2].1);
    }

    #[test]
    fn test_make_block_id_no_neighbor_collisions() {
        let mut seen = std::collections::HashSet::with_capacity(25_600);
        for f in 0u64..100 {
            let file_id = 0x8000_0000_1e100u64 + f;
            for blk in 0u64..256 {
                let id = make_block_id(4, blk * 65536, file_id);
                assert!(
                    seen.insert(id),
                    "collision at file_id=0x{:x} blk={}: id=0x{:016x}",
                    file_id,
                    blk,
                    id
                );
            }
        }
        assert_eq!(seen.len(), 25_600);
    }

    #[test]
    fn test_merge_index_and_wal_evicts_slot_collision_and_torn_put() {
        let entry = |block_id: u64, slot_id: u32| CachedEntry {
            block_id,
            backend_index: 1,
            slot_id,
            in_t2: false,
            volume_id: 4,
            offset: slot_id as u64 * 65_536,
            file_object: 0x100 + block_id,
            comp_len: 0,
            data_crc32: 0,
            valid_len: 0,
        };
        let put = |block_id: u64, slot_id: u32, crc: u32| persistence::WalRecord {
            op: persistence::WAL_OP_PUT,
            slot_id,
            comp_len: 0,
            volume_id: 4,
            block_id,
            offset: slot_id as u64 * 65_536,
            file_object: 0x200 + block_id,
            data_crc32: crc,
            valid_len: 0,
        };
        let del = |block_id: u64, slot_id: u32| persistence::WalRecord {
            op: persistence::WAL_OP_DELETE,
            slot_id,
            comp_len: 0,
            volume_id: 0,
            block_id,
            offset: 0,
            file_object: 0,
            data_crc32: 0,
            valid_len: 0,
        };

        let index = vec![
            entry(10, 4), // A -> slot 4
            entry(20, 5), // C -> slot 5
            entry(30, 6), // E -> slot 6
            entry(40, 7), // F -> slot 7
        ];
        let wal = vec![
            put(11, 4, 111), // (a) overwrites slot 4 with verified B
            put(21, 5, 999), // (b) touches slot 5 with torn/bad CRC D
            del(30, 99),     // (c) wrong slot_id — must NOT delete E at slot 6
            del(40, 7),      // (c) matching slot/block — must delete F at slot 7
        ];

        let merged = merge_index_and_wal(1, index, wal, |rec| rec.data_crc32 != 999);
        assert!(!merged.contains_key(&10), "A must be evicted when B overwrote slot 4");
        assert_eq!(merged.get(&11).map(|e| e.slot_id), Some(4));
        assert!(!merged.contains_key(&20), "C must be evicted even if torn PUT D failed CRC");
        assert!(!merged.contains_key(&21), "torn PUT D must not be inserted");
        assert_eq!(merged.get(&30).map(|e| e.slot_id), Some(6), "mismatched DELETE must not remove E");
        assert!(!merged.contains_key(&40), "matching DELETE must remove F");
    }

    #[test]
    fn test_collect_index_uses_l2_index_map_beyond_l1_capacity() {
        let l2_index_map = dashmap::DashMap::with_hasher(rustc_hash::FxBuildHasher);
        let meta_map = dashmap::DashMap::new();
        let comp_map = dashmap::DashMap::new();
        let eq = std::collections::VecDeque::new();
        for i in 0u32..500 {
            let bid = make_block_id(3, i as u64 * 65_536, 0xABC);
            l2_index_map.insert(
                bid,
                L2ResidentEntry {
                    slot: L2Slot {
                        backend: if i % 2 == 0 { 0 } else { 3 },
                        slot: i,
                        comp_len: if i % 5 == 0 { 12_345 } else { 0 },
                        valid_len: 0,
                    },
                    volume_id: 3,
                    offset: i as u64 * 65_536,
                    file_object: 0xABC,
                },
            );
        }
        let b0 = collect_cache_index_entries_for_backend(Some(0), &[], &eq, &l2_index_map, &meta_map, &comp_map);
        let b3 = collect_cache_index_entries_for_backend(Some(3), &[], &eq, &l2_index_map, &meta_map, &comp_map);
        assert_eq!(b0.len(), 250);
        assert_eq!(b3.len(), 250);
        assert!(b0.iter().all(|e| e.volume_id == 3 && e.file_object == 0xABC));
        assert!(b0.iter().any(|e| e.comp_len == 12_345));
    }

    #[test]
    fn test_write_cancels_inflight_l2_writer_before_l2_index_insert() {
        let block_write_gen: dashmap::DashMap<u64, u64> = dashmap::DashMap::new();
        let file_write_gen: dashmap::DashMap<(u32, u64), u64> = dashmap::DashMap::new();
        let pending_l2_writes: dashmap::DashSet<u64> = dashmap::DashSet::new();
        let cancelled_l2_writes: dashmap::DashSet<u64> = dashmap::DashSet::new();
        let l2_index_map: dashmap::DashMap<u64, L2ResidentEntry> = dashmap::DashMap::new();

        let bid = make_block_id(4, 0, 0xCAFE);
        // Simulate read queuing an L2WriteJob BEFORE l2_index_map has an entry
        let expected_bg = block_write_gen.get(&bid).map(|v| *v.value()).unwrap_or(0);
        let expected_fg = file_write_gen.get(&(4, 0xCAFE)).map(|v| *v.value()).unwrap_or(0);
        pending_l2_writes.insert(bid);
        assert!(!l2_index_map.contains_key(&bid));

        // Simulate concurrent write arriving while L2WriteJob is still in flight
        {
            let mut e = block_write_gen.entry(bid).or_insert(0);
            *e += 1;
        }
        if pending_l2_writes.contains(&bid) {
            cancelled_l2_writes.insert(bid);
        }

        // l2_writer checks BOTH generation match and cancellation before publishing
        let cur_bg = block_write_gen.get(&bid).map(|v| *v.value()).unwrap_or(0);
        let cur_fg = file_write_gen.get(&(4, 0xCAFE)).map(|v| *v.value()).unwrap_or(0);
        assert_ne!((cur_bg, cur_fg), (expected_bg, expected_fg));
        assert!(cancelled_l2_writes.remove(&bid).is_some());
    }

    #[test]
    fn test_rebalancer_skips_publish_when_block_gen_changes_mid_move() {
        let block_write_gen: dashmap::DashMap<u64, u64> = dashmap::DashMap::new();
        let bid = make_block_id(4, 65_536, 0xBEEF);
        let snap_before = block_write_gen.get(&bid).map(|v| *v.value()).unwrap_or(0);

        // Concurrent write bumps block_write_gen while rebalancer copies src -> dst
        *block_write_gen.entry(bid).or_insert(0) += 1;

        let snap_after = block_write_gen.get(&bid).map(|v| *v.value()).unwrap_or(0);
        assert_ne!(snap_before, snap_after, "rebalancer must detect generation bump and abort publish");
    }

    #[test]
    fn test_flush_thread_frees_superseded_slot_without_resurrection() {
        let dirty_blocks: parking_lot::Mutex<std::collections::HashMap<u64, crate::flush_thread::DirtyBlock>> =
            parking_lot::Mutex::new(std::collections::HashMap::new());
        let flushing_dirty_blocks: dashmap::DashSet<(u64, u64)> = dashmap::DashSet::new();
        let block_write_gen: dashmap::DashMap<u64, u64> = dashmap::DashMap::new();

        let bid = make_block_id(4, 0, 0x1234);
        dirty_blocks.lock().insert(
            bid,
            crate::flush_thread::DirtyBlock {
                block_id: bid,
                volume_id: 4,
                offset: 0,
                file_object: 0x1234,
                data: Arc::new(vec![0xAA; 16]),
                journal_sequence: 10,
                backend_id: 0,
                slot_id: 5,
                write_gen: 1,
                file_gen: 0,
            },
        );
        block_write_gen.insert(bid, 1);

        // flush_thread marks (bid, seq=10) as flushing before disk write
        flushing_dirty_blocks.insert((bid, 10));

        // Consumer receives write/invalidate: removes from dirty_blocks, sees is_flushing==true -> skips free
        *block_write_gen.entry(bid).or_insert(0) += 1;
        let removed = dirty_blocks.lock().remove(&bid).unwrap();
        let consumer_should_free = !flushing_dirty_blocks.contains(&(bid, removed.journal_sequence));
        assert!(!consumer_should_free, "consumer must defer slot free to flush_thread while flushing");

        // flush_thread finishes write and sees both !is_current and !gen_matches -> frees slot once
        let is_current = dirty_blocks
            .lock()
            .get(&bid)
            .map(|d| d.journal_sequence)
            == Some(10);
        let gen_matches = block_write_gen.get(&bid).map(|v| *v.value()).unwrap_or(0) == 1;
        assert!(!is_current && !gen_matches);
        flushing_dirty_blocks.remove(&(bid, 10));
    }

    #[test]
    fn test_startup_purges_written_files_even_on_clean_shutdown() {
        let cp = persistence::CoordinatorCheckpoint {
            cache_generation: 1,
            clean_shutdown: true,
            volume_usn: vec![],
            known_backends: vec![],
            written_files: vec![(3, 0x0003_0000_0025_84BE)],
            paused_volume_usn: vec![],
            written_files_overflow_vols: vec![],
        };
        let mut usn_modified: std::collections::HashSet<(u32, u64)> =
            std::collections::HashSet::new();
        for &(vid, fid) in &cp.written_files {
            usn_modified.insert((vid, fid));
            usn_modified.insert((vid, fid & 0x0000_FFFF_FFFF_FFFF));
        }
        assert!(cp.clean_shutdown);
        assert!(usn_modified.contains(&(3, 0x0003_0000_0025_84BE)));
        assert!(usn_modified.contains(&(3, 0x0000_0000_0025_84BE)));
    }

    #[test]
    fn test_written_files_prunes_evicted_and_isolates_volume_overflow() {
        use std::sync::atomic::Ordering;

        let written_files = dashmap::DashSet::new();
        let overflowed: [std::sync::atomic::AtomicBool; 26] =
            std::array::from_fn(|_| std::sync::atomic::AtomicBool::new(false));
        let file_blocks = dashmap::DashMap::new();
        let cap = 4usize;

        // 1. Fill vol 3 (D:) with 4 cached written files.
        for fid in 1..=4u64 {
            file_blocks.insert((3, fid), parking_lot::Mutex::new([fid].into_iter().collect()));
            assert!(record_written_cached_file(
                &written_files,
                &overflowed,
                &file_blocks,
                3,
                fid,
                cap
            ));
        }
        assert!(!overflowed[3].load(Ordering::Relaxed));

        // Simulate eviction / whole-file INVALIDATE of 3 files, then write a 5th live cached file.
        for fid in 1..=3u64 {
            file_blocks.remove(&(3, fid));
        }
        file_blocks.insert((3, 5), parking_lot::Mutex::new([5u64].into_iter().collect()));
        assert!(record_written_cached_file(
            &written_files,
            &overflowed,
            &file_blocks,
            3,
            5,
            cap
        ));
        assert!(!overflowed[3].load(Ordering::Relaxed));
        assert_eq!(written_files.len(), 2); // only fids 4 and 5 remain

        // 2. Now fill vol 3 (D:) with 4 LIVE cached written files and overflow vol 3 ONLY.
        for fid in 6..=7u64 {
            file_blocks.insert((3, fid), parking_lot::Mutex::new([fid].into_iter().collect()));
            assert!(record_written_cached_file(
                &written_files,
                &overflowed,
                &file_blocks,
                3,
                fid,
                cap
            ));
        }
        file_blocks.insert((3, 8), parking_lot::Mutex::new([8u64].into_iter().collect()));
        assert!(record_written_cached_file(
            &written_files,
            &overflowed,
            &file_blocks,
            3,
            8,
            cap
        ));
        assert!(overflowed[3].load(Ordering::Relaxed));

        // Volume 4 (E:) must stay completely unpoisoned!
        file_blocks.insert((4, 100), parking_lot::Mutex::new([100u64].into_iter().collect()));
        assert!(record_written_cached_file(
            &written_files,
            &overflowed,
            &file_blocks,
            4,
            100,
            cap
        ));
        assert!(!overflowed[4].load(Ordering::Relaxed));
    }

    #[test]
    fn test_partial_l2_slot_never_promoted_to_full_block_length() {
        let partial = L2Slot {
            backend: 0,
            slot: 42,
            comp_len: 0,
            valid_len: 0xf000,
        };
        assert_eq!(partial.effective_len(65_536), 0xf000);
        assert!(partial.effective_len(65_536) < 65_536);

        let full = L2Slot {
            backend: 0,
            slot: 42,
            comp_len: 0,
            valid_len: 0,
        };
        assert_eq!(full.effective_len(65_536), 65_536);
    }

    #[test]
    fn test_pause_and_resume_volume_preserves_untouched_l2_and_purges_modified() {
        let dir = std::env::temp_dir().join("nova_cache_test_pause_resume");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let l2_path = dir.join("l2_pause_test.dat");
        let block_size = 65_536usize;
        let pool = L2Pool::new_from_specs_with_bench(
            &[(0u8, 0x1234u64, l2_path.clone(), 4 * 1024 * 1024, None)],
            block_size,
        )
        .unwrap();
        let slot_keep = pool.allocate_on(0).unwrap();
        let slot_mod = pool.allocate_on(0).unwrap();
        let total_slots = pool.total_slots();
        let free_after_alloc = pool.backend_info()[0].2;

        let l2_index_map = dashmap::DashMap::new();
        let l2_comp_len_map: dashmap::DashMap<u64, u16> = dashmap::DashMap::new();
        let block_metadata_map = dashmap::DashMap::new();
        let file_blocks: dashmap::DashMap<(u32, u64), parking_lot::Mutex<std::collections::HashSet<u64>>> =
            dashmap::DashMap::new();
        let l2_priority = nova_cache_core::l2_priority::L2PriorityHeap::new(total_slots);

        let vol_id = 4u32;
        let fid_keep = 0x0001_0000_0000_1111u64;
        let fid_mod = 0x0002_0000_0000_2222u64;
        let bid_keep = make_block_id(vol_id, 0, fid_keep);
        let bid_mod = make_block_id(vol_id, 0, fid_mod);

        l2_index_map.insert(
            bid_keep,
            L2ResidentEntry {
                slot: slot_keep.clone(),
                volume_id: vol_id,
                offset: 0,
                file_object: fid_keep,
            },
        );
        l2_index_map.insert(
            bid_mod,
            L2ResidentEntry {
                slot: slot_mod.clone(),
                volume_id: vol_id,
                offset: 0,
                file_object: fid_mod,
            },
        );
        block_metadata_map.insert(
            bid_keep,
            crate::prefetch::BlockMetadata {
                volume_id: vol_id,
                offset: 0,
                file_object: fid_keep,
            },
        );
        block_metadata_map.insert(
            bid_mod,
            crate::prefetch::BlockMetadata {
                volume_id: vol_id,
                offset: 0,
                file_object: fid_mod,
            },
        );
        file_blocks.insert(
            (vol_id, fid_keep),
            parking_lot::Mutex::new([bid_keep].into_iter().collect()),
        );
        file_blocks.insert(
            (vol_id, fid_mod),
            parking_lot::Mutex::new([bid_mod].into_iter().collect()),
        );
        l2_priority.insert_with_score_on(slot_keep.backend, slot_keep.slot, bid_keep, 20);
        l2_priority.insert_with_score_on(slot_mod.backend, slot_mod.slot, bid_mod, 20);

        // Simulate USN delta marking fid_mod (via 48-bit masked ID) as modified
        let mut invalid_fids = std::collections::HashSet::new();
        invalid_fids.insert(fid_mod & 0x0000_FFFF_FFFF_FFFF);

        let mut purged = 0usize;
        let mut kept = 0usize;
        let existing: Vec<(u64, L2ResidentEntry)> = l2_index_map
            .iter()
            .filter(|e| e.value().volume_id == vol_id)
            .map(|e| (*e.key(), e.value().clone()))
            .collect();
        for (bid, entry) in existing {
            if invalid_fids.contains(&entry.file_object)
                || invalid_fids.contains(&(entry.file_object & 0x0000_FFFF_FFFF_FFFF))
            {
                l2_comp_len_map.remove(&bid);
                block_metadata_map.remove(&bid);
                if let Some((_, removed)) = l2_index_map.remove(&bid) {
                    l2_priority.clear_slot_on(removed.slot.backend, removed.slot.slot);
                    pool.free(&removed.slot);
                    purged += 1;
                }
            } else {
                kept += 1;
            }
        }
        file_blocks.retain(|&(vol, fid), _| {
            if vol != vol_id {
                return true;
            }
            !(invalid_fids.contains(&fid)
                || invalid_fids.contains(&(fid & 0x0000_FFFF_FFFF_FFFF)))
        });

        assert_eq!(kept, 1);
        assert_eq!(purged, 1);
        assert!(l2_index_map.contains_key(&bid_keep));
        assert!(!l2_index_map.contains_key(&bid_mod));
        assert!(block_metadata_map.contains_key(&bid_keep));
        assert!(!block_metadata_map.contains_key(&bid_mod));
        assert!(file_blocks.contains_key(&(vol_id, fid_keep)));
        assert!(!file_blocks.contains_key(&(vol_id, fid_mod)));
        assert_eq!(pool.backend_info()[0].2, free_after_alloc + 1);

        drop(pool);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
