//! Lightweight, read-only Prefetch Telemetry Profiler.
//!
//! Records aggregated read-access patterns (per `IoClass`), per-file hotness,
//! Markov/Leap prefetch decision funnels, timeliness (`useful` / `too_late` / `wasted`),
//! and load-burst repeatability to `temp/prefetch_stats.jsonl` and IPC without changing
//! any caching or prefetch behavior.

use crate::prefetch::PrefetchSource;
use dashmap::DashMap;
use nova_cache_driver_comm::shared_mem::IoClass;
use nova_cache_monitor::prefetch::LeapRejectReason;
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{create_dir_all, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_LAST_BLOCK_MAP: usize = 4096;
const MAX_FILE_STATS: usize = 2048;
const MAX_PATH_CACHE: usize = 1024;
const MAX_INFLIGHT_TRACKED: usize = 16_384;
const MAX_RECENT_BURSTS: usize = 16;
const MAX_BURST_FINGERPRINTS: usize = 12;
const MAX_BURST_UNIQUE_BLOCKS: usize = 4096;
const MAX_BURST_UNIQUE_FILES: usize = 512;
const MAX_BURST_ANCHORS: usize = 8;
const BURST_TRIGGER_READS_PER_SEC: u64 = 40;
const BURST_QUIET_TAIL_MS: u64 = 2000;
const BURST_MAX_DURATION_MS: u64 = 30_000;
const NUM_CLASSES: usize = 5;

fn io_class_idx(c: IoClass) -> usize {
    match c {
        IoClass::Normal => 0,
        IoClass::SystemCode => 1,
        IoClass::GameAndShader => 2,
        IoClass::SmallRandomMeta => 3,
        IoClass::BypassL2 => 4,
    }
}

fn io_class_name(idx: usize) -> &'static str {
    match idx {
        0 => "normal",
        1 => "system_code",
        2 => "game_and_shader",
        3 => "small_random_meta",
        4 => "bypass_l2",
        _ => "unknown",
    }
}

fn unix_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct ClassPatternStats {
    pub total_reads: u64,
    pub l2_hit_reads: u64,
    pub hdd_miss_reads: u64,
    pub unaligned_subblock_reads: u64,
    pub first_in_file: u64,
    pub same_block_delta_0: u64,
    pub seq_plus_1: u64,
    pub fwd_2_4: u64,
    pub fwd_5_16: u64,
    pub cluster_fwd_17_256: u64,
    pub bwd_1_16: u64,
    pub cluster_bwd_17_256: u64,
    pub far_jump_gt_256: u64,
    pub interleaved_file_switches: u64,
    pub same_file_consecutive: u64,
}

#[derive(Debug, Clone)]
struct FileHotness {
    io_class: IoClass,
    reads: u64,
    l2_hits: u64,
    hdd_misses: u64,
    seq_plus_1: u64,
    cluster_hits: u64,
    far_jumps: u64,
    min_block: u64,
    max_block: u64,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct SourceWorkerStats {
    pub enqueued_jobs: u64,
    pub enqueued_blocks: u64,
    pub channel_full_drops: u64,
    pub skip_already_l1: u64,
    pub skip_already_cached_l1_blocks: u64,
    pub skip_already_cached_l2_blocks: u64,
    pub skip_hdd_busy_single: u64,
    pub skip_hdd_busy_multi: u64,
    pub skip_hdd_busy_multi_was_in_l2: u64,
    pub skip_hdd_lock_busy: u64,
    pub skip_stale_hdd_job: u64,
    pub skip_unopenable_file: u64,
    pub l2_promoted_blocks: u64,
    pub hdd_fetched_blocks: u64,
    pub hdd_errors: u64,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct MarkovFunnelStats {
    pub no_prediction: u64,
    pub hdd_busy_skipped: u64,
    pub no_metadata: u64,
    pub predicted_in_l2: u64,
    pub predicted_hdd_only: u64,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct LeapFunnelStats {
    pub no_pattern: u64,
    pub streak_too_short: u64,
    pub debounced: u64,
    pub already_recent: u64,
    pub underflow: u64,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct LeadTimeBuckets {
    pub lt_10ms: u64,
    pub ms_10_50: u64,
    pub ms_50_250: u64,
    pub ms_250_1000: u64,
    pub gt_1000ms: u64,
}

impl LeadTimeBuckets {
    fn record(&mut self, lead_ms: u64) {
        if lead_ms < 10 {
            self.lt_10ms += 1;
        } else if lead_ms < 50 {
            self.ms_10_50 += 1;
        } else if lead_ms < 250 {
            self.ms_50_250 += 1;
        } else if lead_ms < 1000 {
            self.ms_250_1000 += 1;
        } else {
            self.gt_1000ms += 1;
        }
    }
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct SourceTimeliness {
    pub useful_l2: u64,
    pub useful_hdd: u64,
    pub too_late: u64,
    pub wasted_l2: u64,
    pub wasted_hdd: u64,
    pub lead_time_ms: LeadTimeBuckets,
}

#[derive(Debug, Clone, Copy)]
struct TrackedPrefetch {
    source: PrefetchSource,
    #[allow(dead_code)]
    enqueued_ms: u64,
    ready_ms: u64, // 0 while still in-flight
    from_l2: bool,
}

#[derive(Debug, Clone)]
struct BurstAnchor {
    volume_id: u32,
    file_object: u64,
    aligned_offset: u64,
    io_class: IoClass,
}

#[derive(Debug, Clone)]
struct ActiveBurst {
    burst_id: u64,
    start_ms: u64,
    start_unix_ms: u64,
    last_active_ms: u64,
    vol_counts: HashMap<u32, u64>,
    total_reads: u64,
    l2_hits: u64,
    hdd_misses: u64,
    game_reads: u64,
    meta_reads: u64,
    normal_reads: u64,
    useful_during_burst: u64,
    too_late_during_burst: u64,
    unique_blocks: HashSet<u64>,
    unique_files: HashSet<(u32, u64)>,
    anchors: Vec<BurstAnchor>,
}

#[derive(Debug, Clone)]
struct FinishedBurstFingerprint {
    burst_id: u64,
    blocks: HashSet<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BurstAnchorSummary {
    pub volume: String,
    pub file_id: u64,
    pub offset: u64,
    pub io_class: &'static str,
    pub path: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BurstSummary {
    pub burst_id: u64,
    pub start_unix_ms: u64,
    pub duration_ms: u64,
    pub primary_volume: String,
    pub total_reads: u64,
    pub l2_hits: u64,
    pub hdd_misses: u64,
    pub l2_hit_pct: f64,
    pub game_reads: u64,
    pub meta_reads: u64,
    pub normal_reads: u64,
    pub useful_during_burst: u64,
    pub too_late_during_burst: u64,
    pub unique_blocks: usize,
    pub unique_files: usize,
    pub matched_burst_id: Option<u64>,
    pub max_overlap_pct: f64,
    pub anchors: Vec<BurstAnchorSummary>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TopFileSummary {
    pub volume: String,
    pub file_id: u64,
    pub io_class: &'static str,
    pub reads: u64,
    pub l2_hits: u64,
    pub hdd_misses: u64,
    pub seq_plus_1: u64,
    pub cluster_hits: u64,
    pub far_jumps: u64,
    pub span_blocks: u64,
    pub path: Option<String>,
}

struct TelemetryInner {
    by_class: [ClassPatternStats; NUM_CLASSES],
    last_block_per_file: HashMap<(u32, u64), u64>,
    last_global_file: Option<(u32, u64)>,
    file_stats: HashMap<(u32, u64), FileHotness>,
    markov_worker: SourceWorkerStats,
    leap_worker: SourceWorkerStats,
    bundle_head_worker: SourceWorkerStats,
    subblock_worker: SourceWorkerStats,
    trace_replay_worker: SourceWorkerStats,
    paging_warm_worker: SourceWorkerStats,
    markov_funnel: MarkovFunnelStats,
    leap_funnel: LeapFunnelStats,
    markov_time: SourceTimeliness,
    leap_time: SourceTimeliness,
    bundle_head_time: SourceTimeliness,
    trace_replay_time: SourceTimeliness,
    sec_start_ms: u64,
    reads_this_sec: u64,
    next_burst_id: u64,
    active_burst: Option<ActiveBurst>,
    burst_fingerprints: VecDeque<FinishedBurstFingerprint>,
    recent_bursts: VecDeque<BurstSummary>,
    last_periodic_total_reads: u64,
}

impl Default for TelemetryInner {
    fn default() -> Self {
        Self {
            by_class: Default::default(),
            last_block_per_file: HashMap::new(),
            last_global_file: None,
            file_stats: HashMap::new(),
            markov_worker: Default::default(),
            leap_worker: Default::default(),
            bundle_head_worker: Default::default(),
            subblock_worker: Default::default(),
            trace_replay_worker: Default::default(),
            paging_warm_worker: Default::default(),
            markov_funnel: Default::default(),
            leap_funnel: Default::default(),
            markov_time: Default::default(),
            leap_time: Default::default(),
            bundle_head_time: Default::default(),
            trace_replay_time: Default::default(),
            sec_start_ms: 0,
            reads_this_sec: 0,
            next_burst_id: 1,
            active_burst: None,
            burst_fingerprints: VecDeque::with_capacity(MAX_BURST_FINGERPRINTS),
            recent_bursts: VecDeque::with_capacity(MAX_RECENT_BURSTS),
            last_periodic_total_reads: 0,
        }
    }
}

impl TelemetryInner {
    fn worker_stats_mut(&mut self, source: PrefetchSource) -> &mut SourceWorkerStats {
        match source {
            PrefetchSource::Markov => &mut self.markov_worker,
            PrefetchSource::Leap => &mut self.leap_worker,
            PrefetchSource::BundleHead => &mut self.bundle_head_worker,
            PrefetchSource::SubblockFill => &mut self.subblock_worker,
            PrefetchSource::TraceReplay => &mut self.trace_replay_worker,
            PrefetchSource::PagingWarm => &mut self.paging_warm_worker,
        }
    }

    fn timeliness_mut(&mut self, source: PrefetchSource) -> Option<&mut SourceTimeliness> {
        match source {
            PrefetchSource::Markov => Some(&mut self.markov_time),
            PrefetchSource::Leap => Some(&mut self.leap_time),
            PrefetchSource::BundleHead => Some(&mut self.bundle_head_time),
            PrefetchSource::SubblockFill => None,
            PrefetchSource::TraceReplay => Some(&mut self.trace_replay_time),
            PrefetchSource::PagingWarm => None,
        }
    }

    fn total_reads(&self) -> u64 {
        self.by_class.iter().map(|c| c.total_reads).sum()
    }
}

fn volume_label(vol_id: u32) -> String {
    if vol_id < 26 {
        format!("{}:", (b'A' + vol_id as u8) as char)
    } else {
        format!("vol{}", vol_id)
    }
}

fn trim_half<K: Clone + Eq + std::hash::Hash, V>(map: &mut HashMap<K, V>) {
    let target = map.len() / 2;
    let keys: Vec<K> = map.keys().take(target).cloned().collect();
    for k in keys {
        map.remove(&k);
    }
}

fn compute_burst_overlap(
    blocks: &HashSet<u64>,
    fingerprints: &VecDeque<FinishedBurstFingerprint>,
) -> (Option<u64>, f64) {
    if blocks.is_empty() {
        return (None, 0.0);
    }
    let mut best_id = None;
    let mut best_pct = 0.0f64;
    for fp in fingerprints {
        if fp.blocks.is_empty() {
            continue;
        }
        let (small, large) = if blocks.len() <= fp.blocks.len() {
            (blocks, &fp.blocks)
        } else {
            (&fp.blocks, blocks)
        };
        let mut inter = 0usize;
        for b in small {
            if large.contains(b) {
                inter += 1;
            }
        }
        let union = blocks.len() + fp.blocks.len() - inter;
        if union == 0 {
            continue;
        }
        let pct = (inter as f64 * 100.0) / (union as f64);
        if pct > best_pct {
            best_pct = pct;
            best_id = Some(fp.burst_id);
        }
    }
    (best_id, best_pct)
}

const DEFAULT_MAX_JSONL_BYTES: u64 = 10 * 1024 * 1024;

pub struct PrefetchTelemetry {
    inner: Mutex<TelemetryInner>,
    inflight: DashMap<u64, TrackedPrefetch>,
    path_cache: Mutex<HashMap<(u32, u64), Option<String>>>,
    output_path: PathBuf,
    max_file_bytes: u64,
    write_to_disk: bool,
    writer_lock: Mutex<()>,
}

impl PrefetchTelemetry {
    pub fn new(output_path: PathBuf) -> Self {
        Self::with_max_file_bytes(output_path, DEFAULT_MAX_JSONL_BYTES)
    }

    pub fn with_disk_logging(output_path: PathBuf, write_to_disk: bool) -> Self {
        Self {
            inner: Mutex::new(TelemetryInner::default()),
            inflight: DashMap::new(),
            path_cache: Mutex::new(HashMap::new()),
            output_path,
            max_file_bytes: DEFAULT_MAX_JSONL_BYTES,
            write_to_disk,
            writer_lock: Mutex::new(()),
        }
    }

    pub fn with_max_file_bytes(output_path: PathBuf, max_file_bytes: u64) -> Self {
        Self {
            inner: Mutex::new(TelemetryInner::default()),
            inflight: DashMap::new(),
            path_cache: Mutex::new(HashMap::new()),
            output_path,
            max_file_bytes: max_file_bytes.max(128),
            write_to_disk: true,
            writer_lock: Mutex::new(()),
        }
    }

    pub fn default_path() -> PathBuf {
        std::env::current_dir()
            .unwrap_or_default()
            .join("temp")
            .join("prefetch_stats.jsonl")
    }

    pub fn output_path(&self) -> &PathBuf {
        &self.output_path
    }

    fn append_jsonl(&self, value: &Value) {
        if !self.write_to_disk {
            return;
        }
        let _guard = self.writer_lock.lock();
        if let Some(parent) = self.output_path.parent() {
            let _ = create_dir_all(parent);
        }
        if std::fs::metadata(&self.output_path)
            .map(|m| m.len())
            .unwrap_or(0)
            >= self.max_file_bytes
        {
            let prev = self.output_path.with_extension("prev.jsonl");
            let _ = std::fs::remove_file(&prev);
            let _ = std::fs::rename(&self.output_path, &prev);
        }
        if let Ok(line) = serde_json::to_string(value) {
            if let Ok(mut f) = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.output_path)
            {
                let _ = writeln!(f, "{}", line);
            }
        }
    }

    fn resolve_path_cached(&self, volume_id: u32, file_object: u64) -> Option<String> {
        if file_object == 0 {
            return None;
        }
        {
            let cache = self.path_cache.lock();
            if let Some(cached) = cache.get(&(volume_id, file_object)) {
                return cached.clone();
            }
        }
        let resolved = crate::prefetch::resolve_file_path_by_id(volume_id, file_object);
        let mut cache = self.path_cache.lock();
        if cache.len() >= MAX_PATH_CACHE {
            trim_half(&mut cache);
        }
        cache.insert((volume_id, file_object), resolved.clone());
        resolved
    }

    pub fn write_session_start(
        &self,
        block_size_kb: u32,
        prefetch_enabled: bool,
        l1_size_mb: u64,
        l2_backends: Vec<Value>,
    ) {
        self.append_jsonl(&json!({
            "kind": "session_start",
            "unix_ms": unix_ms_now(),
            "block_size_kb": block_size_kb,
            "prefetch_enabled": prefetch_enabled,
            "l1_size_mb": l1_size_mb,
            "l2_backends": l2_backends,
        }));
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_read_event(
        &self,
        volume_id: u32,
        file_object: u64,
        aligned_offset: u64,
        block_size: u64,
        _data_len: usize,
        is_unaligned_subblock: bool,
        is_l2_hit: bool,
        io_class: IoClass,
        now_ms: u64,
    ) {
        if block_size == 0 {
            return;
        }
        let curr_blk = aligned_offset / block_size;
        let file_key = (volume_id, file_object);
        let class_i = io_class_idx(io_class);

        let mut inner = self.inner.lock();
        let mut is_seq_plus_1 = false;
        let mut is_cluster = false;
        let mut is_far = false;

        // Interleaving tracking
        if let Some(prev_file) = inner.last_global_file {
            if prev_file == file_key {
                inner.by_class[class_i].same_file_consecutive += 1;
            } else {
                inner.by_class[class_i].interleaved_file_switches += 1;
            }
        }
        inner.last_global_file = Some(file_key);

        // Class counters & same-file delta histogram
        {
            let cs = &mut inner.by_class[class_i];
            cs.total_reads += 1;
            if is_l2_hit {
                cs.l2_hit_reads += 1;
            } else {
                cs.hdd_miss_reads += 1;
            }
            if is_unaligned_subblock {
                cs.unaligned_subblock_reads += 1;
            }
        }

        if file_object != 0 {
            let prev_blk_opt = inner.last_block_per_file.insert(file_key, curr_blk);
            if inner.last_block_per_file.len() > MAX_LAST_BLOCK_MAP {
                trim_half(&mut inner.last_block_per_file);
            }
            let cs = &mut inner.by_class[class_i];
            match prev_blk_opt {
                None => cs.first_in_file += 1,
                Some(prev_blk) => {
                    let delta = curr_blk as i128 - prev_blk as i128;
                    if delta == 0 {
                        cs.same_block_delta_0 += 1;
                    } else if delta == 1 {
                        cs.seq_plus_1 += 1;
                        is_seq_plus_1 = true;
                    } else if (2..=4).contains(&delta) {
                        cs.fwd_2_4 += 1;
                        is_cluster = true;
                    } else if (5..=16).contains(&delta) {
                        cs.fwd_5_16 += 1;
                        is_cluster = true;
                    } else if (17..=256).contains(&delta) {
                        cs.cluster_fwd_17_256 += 1;
                        is_cluster = true;
                    } else if (-16..=-1).contains(&delta) {
                        cs.bwd_1_16 += 1;
                        is_cluster = true;
                    } else if (-256..=-17).contains(&delta) {
                        cs.cluster_bwd_17_256 += 1;
                        is_cluster = true;
                    } else {
                        cs.far_jump_gt_256 += 1;
                        is_far = true;
                    }
                }
            }

            // Per-file hotness table
            if inner.file_stats.len() >= MAX_FILE_STATS && !inner.file_stats.contains_key(&file_key)
            {
                trim_half(&mut inner.file_stats);
            }
            let fs = inner.file_stats.entry(file_key).or_insert(FileHotness {
                io_class,
                reads: 0,
                l2_hits: 0,
                hdd_misses: 0,
                seq_plus_1: 0,
                cluster_hits: 0,
                far_jumps: 0,
                min_block: curr_blk,
                max_block: curr_blk,
            });
            fs.io_class = io_class;
            fs.reads += 1;
            if is_l2_hit {
                fs.l2_hits += 1;
            } else {
                fs.hdd_misses += 1;
            }
            if is_seq_plus_1 {
                fs.seq_plus_1 += 1;
            }
            if is_cluster {
                fs.cluster_hits += 1;
            }
            if is_far {
                fs.far_jumps += 1;
            }
            if curr_blk < fs.min_block {
                fs.min_block = curr_blk;
            }
            if curr_blk > fs.max_block {
                fs.max_block = curr_blk;
            }
        }

        // Load-burst detector (1-second rolling window)
        if inner.sec_start_ms == 0 || now_ms.saturating_sub(inner.sec_start_ms) >= 1000 {
            inner.sec_start_ms = now_ms;
            inner.reads_this_sec = 0;
        }
        inner.reads_this_sec += 1;

        if inner.active_burst.is_none() && inner.reads_this_sec >= BURST_TRIGGER_READS_PER_SEC {
            let id = inner.next_burst_id;
            inner.next_burst_id += 1;
            inner.active_burst = Some(ActiveBurst {
                burst_id: id,
                start_ms: now_ms,
                start_unix_ms: unix_ms_now(),
                last_active_ms: now_ms,
                vol_counts: HashMap::new(),
                total_reads: 0,
                l2_hits: 0,
                hdd_misses: 0,
                game_reads: 0,
                meta_reads: 0,
                normal_reads: 0,
                useful_during_burst: 0,
                too_late_during_burst: 0,
                unique_blocks: HashSet::new(),
                unique_files: HashSet::new(),
                anchors: Vec::with_capacity(MAX_BURST_ANCHORS),
            });
        }

        if let Some(ref mut burst) = inner.active_burst {
            burst.last_active_ms = now_ms;
            burst.total_reads += 1;
            *burst.vol_counts.entry(volume_id).or_insert(0) += 1;
            if is_l2_hit {
                burst.l2_hits += 1;
            } else {
                burst.hdd_misses += 1;
            }
            match io_class {
                IoClass::GameAndShader => burst.game_reads += 1,
                IoClass::SmallRandomMeta => burst.meta_reads += 1,
                IoClass::Normal | IoClass::SystemCode | IoClass::BypassL2 => {
                    burst.normal_reads += 1
                }
            }
            if burst.unique_blocks.len() < MAX_BURST_UNIQUE_BLOCKS {
                burst.unique_blocks.insert(
                    crate::orchestrator::make_block_id(volume_id, aligned_offset, file_object),
                );
            }
            if file_object != 0 && burst.unique_files.len() < MAX_BURST_UNIQUE_FILES {
                burst.unique_files.insert(file_key);
            }
            if file_object != 0 && burst.anchors.len() < MAX_BURST_ANCHORS {
                if !burst
                    .anchors
                    .iter()
                    .any(|a| a.volume_id == volume_id && a.file_object == file_object)
                {
                    burst.anchors.push(BurstAnchor {
                        volume_id,
                        file_object,
                        aligned_offset,
                        io_class,
                    });
                }
            }
        }
    }

    // ---- Funnel recording ----

    pub fn record_markov_no_prediction(&self) {
        self.inner.lock().markov_funnel.no_prediction += 1;
    }

    pub fn record_markov_hdd_busy_skipped(&self) {
        self.inner.lock().markov_funnel.hdd_busy_skipped += 1;
    }

    pub fn record_markov_no_metadata(&self) {
        self.inner.lock().markov_funnel.no_metadata += 1;
    }

    pub fn record_markov_predicted(&self, in_l2: bool) {
        let mut inner = self.inner.lock();
        if in_l2 {
            inner.markov_funnel.predicted_in_l2 += 1;
        } else {
            inner.markov_funnel.predicted_hdd_only += 1;
        }
    }

    pub fn record_leap_rejected(&self, reason: LeapRejectReason) {
        let mut inner = self.inner.lock();
        match reason {
            LeapRejectReason::NoPattern => inner.leap_funnel.no_pattern += 1,
            LeapRejectReason::Debounced => inner.leap_funnel.debounced += 1,
            LeapRejectReason::AlreadyRecent => inner.leap_funnel.already_recent += 1,
            LeapRejectReason::Underflow => inner.leap_funnel.underflow += 1,
        }
    }

    pub fn record_enqueued_job(&self, source: PrefetchSource, blocks: u64, dropped: bool) {
        let mut inner = self.inner.lock();
        let ws = inner.worker_stats_mut(source);
        if dropped {
            ws.channel_full_drops += 1;
        } else {
            ws.enqueued_jobs += 1;
            ws.enqueued_blocks += blocks;
        }
    }

    pub fn record_enqueued(&self, block_id: u64, source: PrefetchSource, now_ms: u64) {
        if matches!(source, PrefetchSource::SubblockFill | PrefetchSource::PagingWarm) {
            return;
        }
        if self.inflight.len() >= MAX_INFLIGHT_TRACKED {
            return;
        }
        self.inflight.entry(block_id).or_insert(TrackedPrefetch {
            source,
            enqueued_ms: now_ms,
            ready_ms: 0,
            from_l2: false,
        });
    }

    pub fn record_worker_skip_already_l1(&self, source: PrefetchSource) {
        self.inner.lock().worker_stats_mut(source).skip_already_l1 += 1;
    }

    pub fn record_worker_skip_already_cached(
        &self,
        source: PrefetchSource,
        skipped_l1_blocks: u64,
        skipped_l2_blocks: u64,
    ) {
        let mut inner = self.inner.lock();
        let ws = inner.worker_stats_mut(source);
        ws.skip_already_cached_l1_blocks += skipped_l1_blocks;
        ws.skip_already_cached_l2_blocks += skipped_l2_blocks;
    }

    pub fn record_worker_skip_hdd_busy(
        &self,
        source: PrefetchSource,
        is_multi: bool,
        first_in_l2: bool,
    ) {
        let mut inner = self.inner.lock();
        let ws = inner.worker_stats_mut(source);
        if is_multi {
            ws.skip_hdd_busy_multi += 1;
            if first_in_l2 {
                ws.skip_hdd_busy_multi_was_in_l2 += 1;
            }
        } else {
            ws.skip_hdd_busy_single += 1;
        }
    }

    pub fn record_worker_skip_hdd_lock_busy(&self, source: PrefetchSource) {
        self.inner.lock().worker_stats_mut(source).skip_hdd_lock_busy += 1;
    }

    pub fn record_worker_skip_stale(&self, source: PrefetchSource) {
        self.inner.lock().worker_stats_mut(source).skip_stale_hdd_job += 1;
    }

    pub fn record_worker_skip_unopenable(&self, source: PrefetchSource) {
        self.inner.lock().worker_stats_mut(source).skip_unopenable_file += 1;
    }

    /// Remove an in-flight entry only if it has not yet finished loading into L1.
    pub fn cancel_inflight(&self, block_id: u64) {
        self.inflight.remove_if(&block_id, |_, v| v.ready_ms == 0);
    }

    pub fn record_worker_hdd_error(&self, source: PrefetchSource) {
        self.inner.lock().worker_stats_mut(source).hdd_errors += 1;
    }

    pub fn record_worker_l2_promoted(
        &self,
        source: PrefetchSource,
        block_id: u64,
        enqueued_ms: u64,
        ready_ms: u64,
    ) {
        self.inner.lock().worker_stats_mut(source).l2_promoted_blocks += 1;
        if !matches!(source, PrefetchSource::SubblockFill | PrefetchSource::PagingWarm)
            && self.inflight.len() < MAX_INFLIGHT_TRACKED
        {
            self.inflight.insert(
                block_id,
                TrackedPrefetch {
                    source,
                    enqueued_ms,
                    ready_ms: ready_ms.max(1),
                    from_l2: true,
                },
            );
        }
    }

    pub fn record_worker_hdd_fetched(
        &self,
        source: PrefetchSource,
        block_id: u64,
        enqueued_ms: u64,
        ready_ms: u64,
    ) {
        self.inner.lock().worker_stats_mut(source).hdd_fetched_blocks += 1;
        if !matches!(source, PrefetchSource::SubblockFill | PrefetchSource::PagingWarm)
            && self.inflight.len() < MAX_INFLIGHT_TRACKED
        {
            self.inflight.insert(
                block_id,
                TrackedPrefetch {
                    source,
                    enqueued_ms,
                    ready_ms: ready_ms.max(1),
                    from_l2: false,
                },
            );
        }
    }

    // ---- Timeliness recording ----

    pub fn record_foreground_read_hit(&self, block_id: u64, now_ms: u64) {
        let Some((_, entry)) = self.inflight.remove(&block_id) else {
            return;
        };
        let mut inner = self.inner.lock();
        if entry.ready_ms == 0 {
            if let Some(t) = inner.timeliness_mut(entry.source) {
                t.too_late += 1;
            }
            if let Some(ref mut burst) = inner.active_burst {
                burst.too_late_during_burst += 1;
            }
        } else {
            let lead = now_ms.saturating_sub(entry.ready_ms);
            if let Some(t) = inner.timeliness_mut(entry.source) {
                if entry.from_l2 {
                    t.useful_l2 += 1;
                } else {
                    t.useful_hdd += 1;
                }
                t.lead_time_ms.record(lead);
            }
            if let Some(ref mut burst) = inner.active_burst {
                burst.useful_during_burst += 1;
            }
        }
    }

    pub fn record_wasted(&self, block_id: u64) {
        let Some((_, entry)) = self.inflight.remove(&block_id) else {
            return;
        };
        let mut inner = self.inner.lock();
        if let Some(t) = inner.timeliness_mut(entry.source) {
            if entry.from_l2 {
                t.wasted_l2 += 1;
            } else {
                t.wasted_hdd += 1;
            }
        }
    }

    // ---- Burst finalization & periodic flush ----

    fn finalize_burst(&self, burst: ActiveBurst, now_ms: u64) {
        let duration_ms = now_ms.saturating_sub(burst.start_ms);
        let primary_vol = burst
            .vol_counts
            .iter()
            .max_by_key(|(_, c)| *c)
            .map(|(v, _)| *v)
            .unwrap_or(0);
        let l2_hit_pct = if burst.total_reads > 0 {
            (burst.l2_hits as f64 * 100.0) / burst.total_reads as f64
        } else {
            0.0
        };

        let (matched_burst_id, max_overlap_pct) = {
            let mut inner = self.inner.lock();
            let res = compute_burst_overlap(&burst.unique_blocks, &inner.burst_fingerprints);
            inner.burst_fingerprints.push_back(FinishedBurstFingerprint {
                burst_id: burst.burst_id,
                blocks: burst.unique_blocks.clone(),
            });
            while inner.burst_fingerprints.len() > MAX_BURST_FINGERPRINTS {
                inner.burst_fingerprints.pop_front();
            }
            res
        };

        // Resolve anchor paths outside the telemetry lock
        let anchors: Vec<BurstAnchorSummary> = burst
            .anchors
            .into_iter()
            .map(|a| BurstAnchorSummary {
                volume: volume_label(a.volume_id),
                file_id: a.file_object,
                offset: a.aligned_offset,
                io_class: io_class_name(io_class_idx(a.io_class)),
                path: self.resolve_path_cached(a.volume_id, a.file_object),
            })
            .collect();

        let summary = BurstSummary {
            burst_id: burst.burst_id,
            start_unix_ms: burst.start_unix_ms,
            duration_ms,
            primary_volume: volume_label(primary_vol),
            total_reads: burst.total_reads,
            l2_hits: burst.l2_hits,
            hdd_misses: burst.hdd_misses,
            l2_hit_pct,
            game_reads: burst.game_reads,
            meta_reads: burst.meta_reads,
            normal_reads: burst.normal_reads,
            useful_during_burst: burst.useful_during_burst,
            too_late_during_burst: burst.too_late_during_burst,
            unique_blocks: burst.unique_blocks.len(),
            unique_files: burst.unique_files.len(),
            matched_burst_id,
            max_overlap_pct,
            anchors,
        };

        self.append_jsonl(&json!({
            "kind": "burst",
            "burst": summary,
        }));

        let mut inner = self.inner.lock();
        inner.recent_bursts.push_back(summary);
        while inner.recent_bursts.len() > MAX_RECENT_BURSTS {
            inner.recent_bursts.pop_front();
        }
    }

    pub fn tick_1s(&self, now_ms: u64) {
        if !self.inflight.is_empty() {
            self.inflight
                .retain(|_, v| now_ms.saturating_sub(v.enqueued_ms) <= 30_000);
        }

        let to_finalize = {
            let mut inner = self.inner.lock();
            let should_finish = inner
                .active_burst
                .as_ref()
                .map(|b| {
                    now_ms.saturating_sub(b.last_active_ms) >= BURST_QUIET_TAIL_MS
                        || now_ms.saturating_sub(b.start_ms) >= BURST_MAX_DURATION_MS
                })
                .unwrap_or(false);
            if should_finish {
                inner.active_burst.take()
            } else {
                None
            }
        };
        if let Some(burst) = to_finalize {
            self.finalize_burst(burst, now_ms);
        }
    }

    fn build_snapshot(&self, resolve_paths: bool) -> Value {
        let (
            by_class_json,
            funnel_json,
            timeliness_json,
            recent_bursts,
            active_burst_json,
            top_raw,
            total_reads,
        ) = {
            let inner = self.inner.lock();
            let mut by_class_map = serde_json::Map::new();
            for i in 0..NUM_CLASSES {
                by_class_map.insert(
                    io_class_name(i).to_string(),
                    serde_json::to_value(&inner.by_class[i]).unwrap_or(Value::Null),
                );
            }
            let funnel = json!({
                "markov": {
                    "worker": inner.markov_worker,
                    "decisions": inner.markov_funnel,
                },
                "leap": {
                    "worker": inner.leap_worker,
                    "rejects": inner.leap_funnel,
                },
                "bundle_head": {
                    "worker": inner.bundle_head_worker,
                },
                "subblock_fill": {
                    "worker": inner.subblock_worker,
                },
                "trace_replay": {
                    "worker": inner.trace_replay_worker,
                },
                "paging_warm": {
                    "worker": inner.paging_warm_worker,
                },
            });
            let timeliness = json!({
                "markov": inner.markov_time,
                "leap": inner.leap_time,
                "bundle_head": inner.bundle_head_time,
                "trace_replay": inner.trace_replay_time,
                "tracked_inflight": self.inflight.len(),
            });
            let bursts: Vec<BurstSummary> = inner.recent_bursts.iter().cloned().collect();
            let active = inner.active_burst.as_ref().map(|b| {
                json!({
                    "burst_id": b.burst_id,
                    "total_reads": b.total_reads,
                    "l2_hits": b.l2_hits,
                    "hdd_misses": b.hdd_misses,
                    "unique_blocks": b.unique_blocks.len(),
                })
            });

            let mut files: Vec<((u32, u64), FileHotness)> = inner
                .file_stats
                .iter()
                .map(|(k, v)| (*k, v.clone()))
                .collect();
            files.sort_by(|a, b| b.1.reads.cmp(&a.1.reads));
            files.truncate(16);

            (
                Value::Object(by_class_map),
                funnel,
                timeliness,
                bursts,
                active,
                files,
                inner.total_reads(),
            )
        };

        let top_files: Vec<TopFileSummary> = top_raw
            .into_iter()
            .map(|((vol_id, fid), fs)| {
                let path = if resolve_paths {
                    self.resolve_path_cached(vol_id, fid)
                } else {
                    None
                };
                TopFileSummary {
                    volume: volume_label(vol_id),
                    file_id: fid,
                    io_class: io_class_name(io_class_idx(fs.io_class)),
                    reads: fs.reads,
                    l2_hits: fs.l2_hits,
                    hdd_misses: fs.hdd_misses,
                    seq_plus_1: fs.seq_plus_1,
                    cluster_hits: fs.cluster_hits,
                    far_jumps: fs.far_jumps,
                    span_blocks: fs.max_block.saturating_sub(fs.min_block).saturating_add(1),
                    path,
                }
            })
            .collect();

        json!({
            "unix_ms": unix_ms_now(),
            "output_path": self.output_path.to_string_lossy(),
            "total_reads_observed": total_reads,
            "by_class": by_class_json,
            "funnel": funnel_json,
            "timeliness": timeliness_json,
            "active_burst": active_burst_json,
            "recent_bursts": recent_bursts,
            "top_files": top_files,
        })
    }

    pub fn maybe_flush_periodic(
        &self,
        driver_hits: u64,
        driver_reads: u64,
        l1_blocks: u64,
        l2_blocks: u64,
        hardware: Value,
    ) {
        let should_flush = {
            let mut inner = self.inner.lock();
            let total = inner.total_reads();
            if total > inner.last_periodic_total_reads {
                inner.last_periodic_total_reads = total;
                true
            } else {
                false
            }
        };
        if !should_flush {
            return;
        }
        let mut snap = self.build_snapshot(true);
        if let Some(obj) = snap.as_object_mut() {
            obj.insert("kind".to_string(), json!("periodic"));
            obj.insert("driver_hits".to_string(), json!(driver_hits));
            obj.insert("driver_reads".to_string(), json!(driver_reads));
            obj.insert("l1_blocks".to_string(), json!(l1_blocks));
            obj.insert("l2_blocks".to_string(), json!(l2_blocks));
            obj.insert("hardware".to_string(), hardware);
        }
        self.append_jsonl(&snap);
    }

    pub fn flush_shutdown(
        &self,
        now_ms: u64,
        driver_hits: u64,
        driver_reads: u64,
        l1_blocks: u64,
        l2_blocks: u64,
        hardware: Value,
    ) {
        let active = self.inner.lock().active_burst.take();
        if let Some(burst) = active {
            self.finalize_burst(burst, now_ms);
        }
        let mut snap = self.build_snapshot(true);
        if let Some(obj) = snap.as_object_mut() {
            obj.insert("kind".to_string(), json!("shutdown_summary"));
            obj.insert("driver_hits".to_string(), json!(driver_hits));
            obj.insert("driver_reads".to_string(), json!(driver_reads));
            obj.insert("l1_blocks".to_string(), json!(l1_blocks));
            obj.insert("l2_blocks".to_string(), json!(l2_blocks));
            obj.insert("hardware".to_string(), hardware);
        }
        self.append_jsonl(&snap);
    }

    pub fn snapshot_json(&self) -> Value {
        self.build_snapshot(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_jsonl(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("novacache_pf_tel_{}.jsonl", name))
    }

    #[test]
    fn test_delta_histogram_and_interleaving() {
        let path = temp_jsonl("delta");
        let _ = std::fs::remove_file(&path);
        let tel = PrefetchTelemetry::new(path.clone());
        let bs = 64 * 1024;

        // File 10: 0 -> 1 (+1), 1 -> 4 (+3), 4 -> 54 (+50), 54 -> 554 (+500)
        tel.record_read_event(3, 10, 0, bs, bs as usize, false, false, IoClass::GameAndShader, 100);
        tel.record_read_event(3, 10, 1 * bs, bs, bs as usize, false, true, IoClass::GameAndShader, 101);
        // Interleave file 20
        tel.record_read_event(3, 20, 0, bs, bs as usize, false, false, IoClass::SmallRandomMeta, 102);
        tel.record_read_event(3, 10, 4 * bs, bs, bs as usize, false, false, IoClass::GameAndShader, 103);
        tel.record_read_event(3, 10, 54 * bs, bs, bs as usize, false, true, IoClass::GameAndShader, 104);
        tel.record_read_event(3, 10, 554 * bs, bs, bs as usize, false, false, IoClass::GameAndShader, 105);

        let snap = tel.snapshot_json();
        let game = &snap["by_class"]["game_and_shader"];
        assert_eq!(game["total_reads"], 5);
        assert_eq!(game["l2_hit_reads"], 2);
        assert_eq!(game["hdd_miss_reads"], 3);
        assert_eq!(game["first_in_file"], 1);
        assert_eq!(game["seq_plus_1"], 1);
        assert_eq!(game["fwd_2_4"], 1);
        assert_eq!(game["cluster_fwd_17_256"], 1);
        assert_eq!(game["far_jump_gt_256"], 1);
        assert_eq!(game["same_file_consecutive"], 3);
        assert_eq!(game["interleaved_file_switches"], 1);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_timeliness_useful_too_late_wasted() {
        let path = temp_jsonl("time");
        let _ = std::fs::remove_file(&path);
        let tel = PrefetchTelemetry::new(path.clone());

        // Block 1: useful from L2 with 30 ms lead time
        tel.record_enqueued(1, PrefetchSource::Markov, 1000);
        tel.record_worker_l2_promoted(PrefetchSource::Markov, 1, 1000, 1005);
        tel.record_foreground_read_hit(1, 1035);

        // Block 2: too_late (consumed while still in-flight)
        tel.record_enqueued(2, PrefetchSource::Leap, 1000);
        tel.record_foreground_read_hit(2, 1002);

        // Block 3: wasted from HDD
        tel.record_enqueued(3, PrefetchSource::Leap, 1000);
        tel.record_worker_hdd_fetched(PrefetchSource::Leap, 3, 1000, 1020);
        tel.record_wasted(3);

        let snap = tel.snapshot_json();
        assert_eq!(snap["timeliness"]["markov"]["useful_l2"], 1);
        assert_eq!(snap["timeliness"]["markov"]["lead_time_ms"]["ms_10_50"], 1);
        assert_eq!(snap["timeliness"]["leap"]["too_late"], 1);
        assert_eq!(snap["timeliness"]["leap"]["wasted_hdd"], 1);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_burst_detection_and_repeatability() {
        let path = temp_jsonl("burst");
        let _ = std::fs::remove_file(&path);
        let tel = PrefetchTelemetry::new(path.clone());
        let bs = 64 * 1024;

        // Burst 1: 100 reads of blocks 0..100 (burst starts at read 40 -> captures 39..100)
        for i in 0..100u64 {
            tel.record_read_event(3, 99, i * bs, bs, bs as usize, false, i % 2 == 0, IoClass::GameAndShader, 1000 + i);
        }
        tel.tick_1s(4000); // quiet tail >= 2000ms

        // Burst 2: 100 reads of blocks 20..120 (burst starts at read 40 -> captures 59..120, overlaps 59..100)
        for i in 20..120u64 {
            tel.record_read_event(3, 99, i * bs, bs, bs as usize, false, true, IoClass::GameAndShader, 5000 + i);
        }
        tel.tick_1s(8000);

        let snap = tel.snapshot_json();
        let bursts = snap["recent_bursts"].as_array().unwrap();
        assert_eq!(bursts.len(), 2);
        assert_eq!(bursts[0]["burst_id"], 1);
        assert_eq!(bursts[1]["matched_burst_id"], 1);
        let overlap = bursts[1]["max_overlap_pct"].as_f64().unwrap();
        assert!(overlap > 10.0 && overlap < 100.0, "unexpected overlap: {}", overlap);

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("\"kind\":\"burst\""));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_cancel_inflight_and_ttl_prune() {
        let path = temp_jsonl("prune");
        let _ = std::fs::remove_file(&path);
        let tel = PrefetchTelemetry::new(path.clone());

        // Entry 1: cancelled while in-flight
        tel.record_enqueued(1, PrefetchSource::BundleHead, 1000);
        tel.cancel_inflight(1);
        assert_eq!(tel.snapshot_json()["timeliness"]["tracked_inflight"], 0);

        // Entry 2: ready entry must NOT be removed by cancel_inflight
        tel.record_enqueued(2, PrefetchSource::BundleHead, 1000);
        tel.record_worker_l2_promoted(PrefetchSource::BundleHead, 2, 1000, 1005);
        tel.cancel_inflight(2);
        assert_eq!(tel.snapshot_json()["timeliness"]["tracked_inflight"], 1);

        // Entry 2 pruned after 30s TTL
        tel.tick_1s(32_000);
        assert_eq!(tel.snapshot_json()["timeliness"]["tracked_inflight"], 0);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_jsonl_auto_rotation() {
        let path = temp_jsonl("rotate");
        let prev = path.with_extension("prev.jsonl");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&prev);

        let tel = PrefetchTelemetry::with_max_file_bytes(path.clone(), 256);
        tel.write_session_start(64, true, 1024, vec![]);
        tel.write_session_start(64, true, 1024, vec![]);
        tel.write_session_start(64, true, 1024, vec![]);
        tel.write_session_start(64, true, 1024, vec![]);

        assert!(prev.exists(), "expected rotated .prev.jsonl file");
        assert!(path.exists(), "expected active .jsonl file");
        assert!(std::fs::metadata(&path).unwrap().len() < 512);

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&prev);
    }

    #[test]
    fn test_disabled_disk_logging_creates_no_file() {
        let path = temp_jsonl("disabled");
        let _ = std::fs::remove_file(&path);
        let tel = PrefetchTelemetry::with_disk_logging(path.clone(), false);
        tel.write_session_start(64, true, 1024, vec![]);
        assert!(!path.exists(), "disabled disk logging must not create JSONL file");
    }

    #[test]
    fn test_paging_warm_worker_stats_and_snapshot() {
        let path = temp_jsonl("paging_warm");
        let _ = std::fs::remove_file(&path);
        let tel = PrefetchTelemetry::with_disk_logging(path.clone(), false);
        tel.record_enqueued_job(PrefetchSource::PagingWarm, 4, false);
        tel.record_enqueued(42, PrefetchSource::PagingWarm, 1000);
        tel.record_worker_hdd_fetched(PrefetchSource::PagingWarm, 42, 1000, 1010);
        tel.record_worker_l2_promoted(PrefetchSource::PagingWarm, 43, 1000, 1005);

        let snap = tel.snapshot_json();
        assert_eq!(snap["funnel"]["paging_warm"]["worker"]["enqueued_jobs"], 1);
        assert_eq!(snap["funnel"]["paging_warm"]["worker"]["enqueued_blocks"], 4);
        assert_eq!(snap["funnel"]["paging_warm"]["worker"]["hdd_fetched_blocks"], 1);
        assert_eq!(snap["funnel"]["paging_warm"]["worker"]["l2_promoted_blocks"], 1);
        // PagingWarm must not pollute speculative inflight timeliness tracking.
        assert_eq!(snap["timeliness"]["tracked_inflight"], 0);
    }
}
