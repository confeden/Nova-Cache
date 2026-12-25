use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tracing::debug;

const DEFAULT_SEQUENTIAL_THRESHOLD_KB: u32 = 512;
const DEFAULT_PREFETCH_AHEAD_MB: u32 = 16;
const MAX_WINDOW_SIZE: usize = 64;
const PREFETCH_DEBOUNCE: Duration = Duration::from_millis(40);

/// Minimum window size in blocks.
const MIN_PREFETCH_BLOCKS: u64 = 4;

/// Track effectiveness over this many prefetch events.
const EFFECTIVENESS_WINDOW: usize = 100;

/// Reason why the Leap/sequential prefetcher did not emit a request for a read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeapRejectReason {
    NoPattern,
    StreakTooShort,
    Debounced,
    AlreadyRecent,
    Underflow,
}

#[derive(Debug)]
struct FileAccessTracker {
    offsets: VecDeque<u64>,
    last_prefetch: Option<Instant>,
    is_sequential: bool,
    sequential_streak: u32,
    high_water_block: u64,
    recent_prefetches: VecDeque<u64>,
}

impl FileAccessTracker {
    fn new() -> Self {
        Self {
            offsets: VecDeque::with_capacity(MAX_WINDOW_SIZE),
            last_prefetch: None,
            is_sequential: false,
            sequential_streak: 0,
            high_water_block: 0,
            recent_prefetches: VecDeque::with_capacity(64),
        }
    }

    fn record_read(
        &mut self,
        offset: u64,
        block_size: u64,
        threshold_bytes: u64,
    ) -> Result<(u64, i64), LeapRejectReason> {
        self.offsets.push_back(offset);
        if self.offsets.len() > MAX_WINDOW_SIZE {
            self.offsets.pop_front();
        }
        if block_size > 0 {
            let curr_blk = offset / block_size;
            if curr_blk > self.high_water_block {
                self.high_water_block = curr_blk;
            }
        }

        let detected = self
            .detect_leap_stride(block_size, threshold_bytes)
            .or_else(|| self.detect_sequential(block_size, threshold_bytes).then_some(1))
            .map(|stride_blocks| (None, stride_blocks))
            .or_else(|| {
                self.detect_local_cluster(block_size)
                    .map(|start_off| (Some(start_off), 1i64))
            });

        let Some((cluster_start_opt, stride_blocks)) = detected else {
            self.sequential_streak = 0;
            self.is_sequential = false;
            return Err(LeapRejectReason::NoPattern);
        };

        self.sequential_streak += 1;
        self.is_sequential = true;

        if self.sequential_streak < 1 {
            return Err(LeapRejectReason::StreakTooShort);
        }

        if let Some(last) = self.last_prefetch {
            if last.elapsed() < PREFETCH_DEBOUNCE {
                return Err(LeapRejectReason::Debounced);
            }
        }

        let stride_bytes = stride_blocks.saturating_mul(block_size as i64);
        let prefetch_start = if let Some(start_off) = cluster_start_opt {
            start_off
        } else {
            let latest = *self.offsets.back().unwrap();
            let start_i64 = (latest as i64)
                .checked_add(stride_bytes)
                .ok_or(LeapRejectReason::Underflow)?;
            if start_i64 < 0 {
                return Err(LeapRejectReason::Underflow);
            }
            start_i64 as u64
        };

        if self.recent_prefetches.contains(&prefetch_start) {
            return Err(LeapRejectReason::AlreadyRecent);
        }

        self.last_prefetch = Some(Instant::now());
        self.recent_prefetches.push_back(prefetch_start);
        if self.recent_prefetches.len() > 64 {
            self.recent_prefetches.pop_front();
        }

        Ok((prefetch_start, stride_bytes))
    }

    /// Detects out-of-order async game-bundle chunk clusters (e.g. `0 -> 2 -> 1 -> 3`)
    /// within the last 6 accesses. Triggers forward sequential read-ahead from `max_blk + 1`
    /// once at least 2 prior distinct blocks fall within ±8 blocks of the current read.
    fn detect_local_cluster(&self, block_size: u64) -> Option<u64> {
        if block_size == 0 || self.offsets.len() < 3 {
            return None;
        }
        let len = self.offsets.len();
        let start = len.saturating_sub(6);
        let curr_blk = self.offsets[len - 1] / block_size;
        let lo = curr_blk.saturating_sub(8);
        let hi = curr_blk.saturating_add(8);

        let mut max_blk = curr_blk;
        let mut prior_distinct = [0u64; 5];
        let mut prior_count = 0usize;

        for idx in start..(len - 1) {
            let blk = self.offsets[idx] / block_size;
            if blk >= lo && blk <= hi && blk != curr_blk {
                if blk > max_blk {
                    max_blk = blk;
                }
                if !prior_distinct[..prior_count].contains(&blk) && prior_count < prior_distinct.len() {
                    prior_distinct[prior_count] = blk;
                    prior_count += 1;
                }
            }
        }

        if prior_count >= 2 && curr_blk.saturating_add(1) >= max_blk {
            let next_off = max_blk.checked_add(1)?.checked_mul(block_size)?;
            if !self.recent_prefetches.contains(&next_off) {
                return Some(next_off);
            }
        }
        None
    }

    /// Leap (USENIX ATC) Boyer-Moore Majority Vote stride detection over the last 16 non-zero
    /// block deltas. Detects linear (`+1`), strided game-archive (`+2`, `+4`, ...), and reverse
    /// (`-1`, ...) access patterns while tolerating minor interleaved noise.
    fn detect_leap_stride(&self, block_size: u64, threshold_bytes: u64) -> Option<i64> {
        if block_size == 0 || self.offsets.len() < 3 {
            return None;
        }

        let mut deltas = [0i64; 16];
        let mut num_deltas = 0usize;
        let len = self.offsets.len();
        let start_idx = len.saturating_sub(17);

        for i in (start_idx + 1)..len {
            let prev_blk = (self.offsets[i - 1] / block_size) as i64;
            let curr_blk = (self.offsets[i] / block_size) as i64;
            let delta = curr_blk - prev_blk;
            if delta != 0 && num_deltas < deltas.len() {
                deltas[num_deltas] = delta;
                num_deltas += 1;
            }
        }

        if num_deltas < 2 {
            return None;
        }

        // Boyer-Moore Majority Vote candidate selection
        let mut candidate: i64 = 0;
        let mut balance: i32 = 0;
        for &d in &deltas[..num_deltas] {
            if balance == 0 {
                candidate = d;
                balance = 1;
            } else if d == candidate {
                balance += 1;
            } else {
                balance -= 1;
            }
        }

        if candidate == 0 || candidate.abs() > 16 {
            return None;
        }

        let exact_hits = deltas[..num_deltas].iter().filter(|&&d| d == candidate).count();
        let min_votes = ((threshold_bytes / block_size).max(2) as usize).min(6);
        let majority_floor = num_deltas.min(8);

        if exact_hits >= min_votes && exact_hits * 2 >= majority_floor {
            Some(candidate)
        } else {
            None
        }
    }

    fn detect_sequential(&self, block_size: u64, threshold_bytes: u64) -> bool {
        let window: Vec<u64> = self.offsets.iter().cloned().collect();
        if window.len() < 2 {
            return false;
        }

        let mut contiguous_bytes: u64 = 0;
        let mut max_contiguous: u64 = 0;

        for i in 1..window.len() {
            let prev = window[i - 1];
            let curr = window[i];

            if curr == prev + block_size {
                contiguous_bytes += block_size;
            } else if curr > prev && curr <= prev + block_size * 4 {
                contiguous_bytes += block_size;
            } else {
                contiguous_bytes = 0;
            }

            if contiguous_bytes > max_contiguous {
                max_contiguous = contiguous_bytes;
            }
        }

        max_contiguous >= threshold_bytes
    }
}

pub struct PrefetchEngine {
    trackers: HashMap<String, FileAccessTracker>,
    block_size: u64,
    sequential_threshold_bytes: u64,
    /// Current adaptive window size in bytes.
    prefetch_ahead_bytes: u64,
    /// Minimum window size in bytes.
    min_window_bytes: u64,
    /// Maximum window size in bytes.
    max_window_bytes: u64,
    /// Rolling effectiveness tracking: how many of the last N prefetches were useful.
    effectiveness_window: VecDeque<bool>,
    /// Total prefetches initiated.
    prefetch_count: AtomicU64,
    /// Total sequential detections.
    sequential_count: AtomicU64,
}

impl PrefetchEngine {
    pub fn new(
        block_size_bytes: u64,
        sequential_threshold_kb: u32,
        prefetch_ahead_mb: u32,
        min_window_mb: u32,
        max_window_mb: u32,
    ) -> Self {
        Self {
            trackers: HashMap::new(),
            block_size: block_size_bytes,
            sequential_threshold_bytes: sequential_threshold_kb as u64 * 1024,
            prefetch_ahead_bytes: prefetch_ahead_mb as u64 * 1024 * 1024,
            min_window_bytes: min_window_mb as u64 * 1024 * 1024,
            max_window_bytes: max_window_mb as u64 * 1024 * 1024,
            effectiveness_window: VecDeque::with_capacity(EFFECTIVENESS_WINDOW),
            prefetch_count: AtomicU64::new(0),
            sequential_count: AtomicU64::new(0),
        }
    }

    pub fn with_defaults() -> Self {
        Self::new(
            64 * 1024,
            DEFAULT_SEQUENTIAL_THRESHOLD_KB,
            DEFAULT_PREFETCH_AHEAD_MB,
            1,   // min 1 MB
            64,  // max 64 MB
        )
    }

    /// Update configuration at runtime (e.g., from IPC).
    pub fn reconfigure(&mut self, threshold_kb: u32, ahead_mb: u32, min_window_mb: u32, max_window_mb: u32) {
        self.sequential_threshold_bytes = threshold_kb as u64 * 1024;
        self.prefetch_ahead_bytes = ahead_mb as u64 * 1024 * 1024;
        self.min_window_bytes = min_window_mb as u64 * 1024 * 1024;
        self.max_window_bytes = max_window_mb as u64 * 1024 * 1024;
    }

    /// Report whether a prefetched block was actually consumed by the application.
    /// Call this from the consumer loop when a block matched a prefetch.
    pub fn report_useful(&mut self) {
        self.effectiveness_window.push_back(true);
        if self.effectiveness_window.len() > EFFECTIVENESS_WINDOW {
            self.effectiveness_window.pop_front();
        }
        self.adapt_window();
    }

    /// Report that a prefetched block was evicted or never consumed.
    pub fn report_wasted(&mut self) {
        self.effectiveness_window.push_back(false);
        if self.effectiveness_window.len() > EFFECTIVENESS_WINDOW {
            self.effectiveness_window.pop_front();
        }
        self.adapt_window();
    }

    /// Scale the prefetch window based on recent effectiveness.
    fn adapt_window(&mut self) {
        if self.effectiveness_window.len() < 10 {
            return; // Not enough data yet
        }
        let useful = self.effectiveness_window.iter().filter(|&&b| b).count();
        let ratio = useful as f64 / self.effectiveness_window.len() as f64;

        let current_mb = self.prefetch_ahead_bytes / (1024 * 1024);
        let new_mb = if ratio > 0.5 {
            // High effectiveness: increase window (up to max)
            (current_mb * 2).min(self.max_window_bytes / (1024 * 1024))
        } else if ratio < 0.1 {
            // Low effectiveness: shrink window (down to min)
            (current_mb / 2).max(self.min_window_bytes / (1024 * 1024))
        } else {
            current_mb // Stable: keep current size
        };

        if new_mb != current_mb {
            self.prefetch_ahead_bytes = new_mb * 1024 * 1024;
            debug!(
                "Adaptive prefetch: effectiveness={:.1}%, window={}MB",
                ratio * 100.0,
                new_mb
            );
        }

        // Also adapt sequential threshold
        if ratio < 0.05 && self.sequential_threshold_bytes < 1024 * 1024 {
            // Very low effectiveness: raise threshold to reduce false positives
            let new_threshold = (self.sequential_threshold_bytes * 2).min(4 * 1024 * 1024);
            self.sequential_threshold_bytes = new_threshold;
            debug!(
                "Adaptive threshold: increased to {}KB",
                new_threshold / 1024
            );
        } else if ratio > 0.7 && self.sequential_threshold_bytes > 64 * 1024 {
            // High effectiveness: lower threshold to prefetch more aggressively
            let new_threshold = (self.sequential_threshold_bytes / 2).max(64 * 1024);
            self.sequential_threshold_bytes = new_threshold;
            debug!(
                "Adaptive threshold: decreased to {}KB",
                new_threshold / 1024
            );
        }
    }

    pub fn record_read_with_reason(
        &mut self,
        file_name: &str,
        offset: u64,
    ) -> Result<PrefetchRequest, LeapRejectReason> {
        let tracker = self
            .trackers
            .entry(file_name.to_string())
            .or_insert_with(FileAccessTracker::new);

        let (prefetch_start, stride_bytes) =
            tracker.record_read(offset, self.block_size, self.sequential_threshold_bytes)?;

        self.sequential_count.fetch_add(1, Ordering::Relaxed);

        let prefetch_blocks =
            (self.prefetch_ahead_bytes / self.block_size).max(MIN_PREFETCH_BLOCKS) as usize;
        let end_offset = if stride_bytes > 0 {
            prefetch_start
                .saturating_add((prefetch_blocks as u64).saturating_mul(stride_bytes as u64))
        } else {
            prefetch_start
        };

        debug!(
            "Prefetch triggered for {} at offset 0x{:X} (stride={}B, {} blocks ahead, {}MB window)",
            file_name,
            prefetch_start,
            stride_bytes,
            prefetch_blocks,
            self.prefetch_ahead_bytes / (1024 * 1024)
        );

        self.prefetch_count.fetch_add(1, Ordering::Relaxed);

        Ok(PrefetchRequest {
            file_name: file_name.to_string(),
            start_offset: prefetch_start,
            end_offset,
            block_size: self.block_size,
            stride_bytes,
            count: prefetch_blocks,
        })
    }

    pub fn record_read(&mut self, file_name: &str, offset: u64) -> Option<PrefetchRequest> {
        self.record_read_with_reason(file_name, offset).ok()
    }

    pub fn prefetch_count(&self) -> u64 {
        self.prefetch_count.load(Ordering::Relaxed)
    }

    pub fn sequential_count(&self) -> u64 {
        self.sequential_count.load(Ordering::Relaxed)
    }

    pub fn tracked_files(&self) -> usize {
        self.trackers.len()
    }

    pub fn current_window_mb(&self) -> u64 {
        self.prefetch_ahead_bytes / (1024 * 1024)
    }

    pub fn current_threshold_kb(&self) -> u64 {
        self.sequential_threshold_bytes / 1024
    }

    pub fn reset(&mut self) {
        self.trackers.clear();
        self.prefetch_count.store(0, Ordering::Relaxed);
        self.sequential_count.store(0, Ordering::Relaxed);
        self.effectiveness_window.clear();
    }
}

#[derive(Debug, Clone)]
pub struct PrefetchRequest {
    pub file_name: String,
    pub start_offset: u64,
    pub end_offset: u64,
    pub block_size: u64,
    pub stride_bytes: i64,
    pub count: usize,
}

impl PrefetchRequest {
    pub fn block_offsets(&self) -> Vec<u64> {
        let stride = if self.stride_bytes == 0 {
            self.block_size as i64
        } else {
            self.stride_bytes
        };
        let target_count = if self.count > 0 {
            self.count
        } else if self.block_size > 0 && self.end_offset > self.start_offset {
            ((self.end_offset - self.start_offset) / self.block_size) as usize
        } else {
            0
        };

        let mut offsets = Vec::with_capacity(target_count);
        let mut cur = self.start_offset as i128;
        for _ in 0..target_count {
            if cur < 0 || cur > u64::MAX as i128 {
                break;
            }
            let off = cur as u64;
            if stride > 0 && self.count == 0 && off >= self.end_offset {
                break;
            }
            offsets.push(off);
            cur += stride as i128;
        }
        offsets
    }

    pub fn block_count(&self) -> usize {
        if self.count > 0 {
            self.count
        } else if self.block_size > 0 && self.end_offset > self.start_offset {
            ((self.end_offset - self.start_offset) / self.block_size) as usize
        } else {
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_prefetch_request_block_offsets() {
        let req = PrefetchRequest {
            file_name: "test.bin".into(),
            start_offset: 0,
            end_offset: 64 * 1024 * 4,
            block_size: 64 * 1024,
            stride_bytes: 64 * 1024,
            count: 4,
        };

        let offsets = req.block_offsets();
        assert_eq!(offsets.len(), 4);
        assert_eq!(offsets[0], 0);
        assert_eq!(offsets[1], 64 * 1024);
        assert_eq!(offsets[2], 128 * 1024);
        assert_eq!(offsets[3], 192 * 1024);
    }

    #[test]
    fn test_sequential_detection() {
        let mut engine = PrefetchEngine::new(64 * 1024, 128, 16, 1, 64);
        let mut prefetches = Vec::new();
        for i in 0..20 {
            let offset = i * 64 * 1024;
            if let Some(req) = engine.record_read("test.bin", offset) {
                prefetches.push(req);
            }
        }
        assert!(!prefetches.is_empty());
        assert!(engine.sequential_count() > 0);
    }

    #[test]
    fn test_random_access_no_prefetch() {
        let mut engine = PrefetchEngine::new(64 * 1024, 512, 16, 1, 64);
        let offsets = [0, 1_000_000, 500_000, 2_000_000, 100_000, 3_000_000];
        let mut prefetch_count = 0;
        for &offset in &offsets {
            if engine.record_read("random.bin", offset).is_some() {
                prefetch_count += 1;
            }
        }
        assert!(
            prefetch_count < 3,
            "Random access should not trigger prefetches: got {}",
            prefetch_count
        );
    }

    #[test]
    fn test_empty_tracker_no_sequential() {
        let mut engine = PrefetchEngine::new(64 * 1024, 512, 16, 1, 64);
        let result = engine.record_read("file.bin", 0);
        assert!(result.is_none());
    }

    #[test]
    fn test_prefetch_debounce() {
        let mut engine = PrefetchEngine::new(64 * 1024, 128, 16, 1, 64);
        for i in 0..5 {
            engine.record_read("debounce.bin", i * 64 * 1024);
        }
        let r1 = engine.record_read("debounce.bin", 5 * 64 * 1024);
        let r2 = engine.record_read("debounce.bin", 6 * 64 * 1024);
        let triggered = [r1, r2].iter().filter(|r| r.is_some()).count();
        assert!(triggered <= 1);
    }

    #[test]
    fn test_adaptive_window() {
        let mut engine = PrefetchEngine::new(64 * 1024, 128, 16, 1, 64);
        let initial = engine.current_window_mb();
        // Report high effectiveness
        for _ in 0..80 {
            engine.report_useful();
        }
        for _ in 0..20 {
            engine.report_wasted();
        }
        assert!(
            engine.current_window_mb() >= initial,
            "Window should grow with high effectiveness"
        );
    }

    #[test]
    fn test_reset() {
        let mut engine = PrefetchEngine::new(64 * 1024, 512, 16, 1, 64);
        for i in 0..10 {
            engine.record_read("file.bin", i * 64 * 1024);
        }
        assert!(engine.tracked_files() > 0);
        engine.reset();
        assert_eq!(engine.tracked_files(), 0);
        assert_eq!(engine.prefetch_count(), 0);
    }

    #[test]
    fn test_leap_strided_forward_detection() {
        let bs = 64 * 1024;
        for stride_blocks in [2i64, 4i64] {
            let mut engine = PrefetchEngine::new(bs, 128, 1, 1, 64);
            let mut req_opt = None;
            for i in 0..6u64 {
                if let Some(r) = engine.record_read("archive.pak", i * stride_blocks as u64 * bs) {
                    req_opt = Some(r);
                    break;
                }
            }
            let req = req_opt.expect("Expected Leap strided prefetch");
            assert_eq!(req.stride_bytes, stride_blocks * bs as i64);
            let offsets = req.block_offsets();
            assert!(offsets.len() >= 4);
            assert_eq!(offsets[1] - offsets[0], (stride_blocks as u64) * bs);
        }
    }

    #[test]
    fn test_leap_noisy_majority_detection() {
        let bs = 64 * 1024;
        let mut engine = PrefetchEngine::new(bs, 128, 1, 1, 64);
        // Stride +2 with one random outlier jump in the middle
        let pattern = [0u64, 2, 4, 25, 27, 29, 31];
        let mut req_opt = None;
        for blk in pattern {
            if let Some(r) = engine.record_read("noisy.pak", blk * bs) {
                req_opt = Some(r);
                break;
            }
        }
        let req = req_opt.expect("Boyer-Moore should detect +2 majority despite noise");
        assert_eq!(req.stride_bytes, 2 * bs as i64);
    }

    #[test]
    fn test_leap_reverse_stride_clamps_at_zero() {
        let bs = 64 * 1024;
        let mut engine = PrefetchEngine::new(bs, 128, 1, 1, 64);
        let pattern = [10u64, 9, 8, 7, 6];
        let mut req_opt = None;
        for blk in pattern {
            if let Some(r) = engine.record_read("rev.bin", blk * bs) {
                req_opt = Some(r);
                break;
            }
        }
        let req = req_opt.expect("Expected reverse stride prefetch");
        assert_eq!(req.stride_bytes, -(bs as i64));

        // Verify clamping when starting near offset 0
        let clamp_req = PrefetchRequest {
            file_name: "rev.bin".into(),
            start_offset: 2 * bs,
            end_offset: 2 * bs,
            block_size: bs,
            stride_bytes: -(bs as i64),
            count: 8,
        };
        let offsets = clamp_req.block_offsets();
        assert_eq!(offsets, vec![2 * bs, bs, 0]);
    }

    #[test]
    fn test_adaptive_window_shrinks_on_waste() {
        let mut engine = PrefetchEngine::new(64 * 1024, 128, 16, 1, 64);
        let initial = engine.current_window_mb();
        for _ in 0..20 {
            engine.report_wasted();
        }
        assert!(
            engine.current_window_mb() < initial,
            "Window should shrink on wasted prefetches: initial={}, now={}",
            initial,
            engine.current_window_mb()
        );
    }

    #[test]
    fn test_leap_reject_reasons() {
        let bs = 64 * 1024;
        let mut engine = PrefetchEngine::new(bs, 128, 1, 1, 64);

        // First read has no pattern yet
        assert_eq!(
            engine.record_read_with_reason("seq.bin", 0).unwrap_err(),
            LeapRejectReason::NoPattern
        );
        // Second read (1 delta) still lacks threshold/majority
        assert_eq!(
            engine.record_read_with_reason("seq.bin", bs).unwrap_err(),
            LeapRejectReason::NoPattern
        );
        // Third read detects +1 pattern and triggers immediately (streak >= 1)
        assert!(engine.record_read_with_reason("seq.bin", 2 * bs).is_ok());
        // Immediate fourth read is debounced (40ms window)
        assert_eq!(
            engine.record_read_with_reason("seq.bin", 3 * bs).unwrap_err(),
            LeapRejectReason::Debounced
        );
    }

    #[test]
    fn test_out_of_order_bundle_cluster_detection() {
        let bs = 64 * 1024;
        let mut engine = PrefetchEngine::new(bs, 128, 1, 1, 64);
        let mut triggered = None;
        for blk in [0u64, 2, 1, 3] {
            if let Ok(req) = engine.record_read_with_reason("bundle.bin", blk * bs) {
                triggered = Some(req);
                break;
            }
        }
        let req = triggered.expect("Expected local cluster prefetch on out-of-order bundle reads");
        assert_eq!(req.stride_bytes, bs as i64);
        assert!(req.start_offset >= 3 * bs);
    }
}
