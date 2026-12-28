//! Game-launch / load-burst L2 SSD -> L1 RAM trace replay engine.
//!
//! Automatically captures compact load-burst sequences (up to 24 traces x 512 blocks)
//! for latency-sensitive classes (`GameAndShader`, `SystemCode`, `SmallRandomMeta`).
//! When a matching anchor block is read again after a cooldown window, the engine
//! returns the recorded blocks so the service can warm any L2-resident blocks into
//! L1 RAM without issuing a single HDD read.

use dashmap::DashMap;
use nova_cache_core::persistence::crc32_ieee;
use nova_cache_driver_comm::shared_mem::IoClass;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};
use std::path::Path;

const MAX_TRACES: usize = 24;
const MAX_BLOCKS_PER_TRACE: usize = 2048;
const MIN_BURST_BLOCKS: usize = 32;
const MAX_ANCHORS: usize = 3;
const REPLAY_COOLDOWN_MS: u64 = 60_000;
const MAX_REPLAY_ENQUEUE_BLOCKS: usize = 512;
const BURST_START_RATE: u32 = 40;
const BURST_QUIET_MS: u64 = 2_000;
const BURST_MAX_MS: u64 = 20_000;

const LAUNCH_TRACE_MAGIC: &[u8; 8] = b"NOVALTRC";
const LAUNCH_TRACE_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceBlock {
    pub volume_id: u32,
    pub file_object: u64,
    pub offset: u64,
    pub io_class: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LaunchTrace {
    pub id: u64,
    pub anchors: Vec<u64>,
    pub blocks: Vec<TraceBlock>,
    pub hits: u32,
    #[serde(skip)]
    pub last_used_ms: u64,
}

#[derive(Default)]
struct ActiveRecording {
    started_ms: u64,
    last_read_ms: u64,
    blocks: Vec<TraceBlock>,
    seen: HashSet<u64>,
    anchors: Vec<u64>,
    anchor_files: HashSet<u64>,
}

struct ReplayInner {
    next_id: u64,
    traces: Vec<LaunchTrace>,
    active: Option<ActiveRecording>,
    rate_window_ms: u64,
    rate_count: u32,
    recent_window: VecDeque<(u64, TraceBlock)>,
}

impl Default for ReplayInner {
    fn default() -> Self {
        Self {
            next_id: 1,
            traces: Vec::new(),
            active: None,
            rate_window_ms: 0,
            rate_count: 0,
            recent_window: VecDeque::new(),
        }
    }
}

pub struct LaunchReplayEngine {
    inner: RwLock<ReplayInner>,
    /// Lock-free O(1) trigger map (`anchor_block_id -> trace_id`) checked on reads.
    anchor_index: DashMap<u64, u64>,
    dirty: std::sync::atomic::AtomicBool,
}

impl Default for LaunchReplayEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl LaunchReplayEngine {
    pub fn new() -> Self {
        Self {
            inner: RwLock::new(ReplayInner::default()),
            anchor_index: DashMap::new(),
            dirty: std::sync::atomic::AtomicBool::new(false),
        }
    }

    #[inline]
    fn is_eligible(io_class: IoClass) -> bool {
        matches!(
            io_class,
            IoClass::GameAndShader | IoClass::SystemCode | IoClass::SmallRandomMeta
        )
    }

    #[inline]
    fn block_key(volume_id: u32, offset: u64, file_object: u64) -> u64 {
        let mut h = ((volume_id as u64) << 56)
            ^ file_object.wrapping_mul(0x9E37_79B9_7F4A_7C15)
            ^ (offset >> 16);
        h ^= h >> 30;
        h = h.wrapping_mul(0xBF58_476D_1CE4_E5B9);
        h ^= h >> 27;
        h
    }

    fn rebuild_anchor_index(&self, traces: &[LaunchTrace]) {
        self.anchor_index.clear();
        for t in traces {
            for &a in &t.anchors {
                self.anchor_index.entry(a).or_insert(t.id);
            }
        }
    }

    pub fn trace_count(&self) -> usize {
        self.inner.read().traces.len()
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Record an eligible read for automatic load-burst capture.
    pub fn record_read(
        &self,
        volume_id: u32,
        file_object: u64,
        offset: u64,
        block_id: u64,
        io_class: IoClass,
        now_ms: u64,
    ) {
        if file_object == 0 || !Self::is_eligible(io_class) {
            return;
        }
        let tb = TraceBlock {
            volume_id,
            file_object,
            offset,
            io_class: io_class as u8,
        };

        let mut inner = self.inner.write();
        if inner.active.is_none() {
            if now_ms.saturating_sub(inner.rate_window_ms) >= 1_000 {
                inner.rate_window_ms = now_ms;
                inner.rate_count = 0;
                inner.recent_window.clear();
            }
            inner.rate_count = inner.rate_count.saturating_add(1);
            if inner.recent_window.len() < 64 {
                inner.recent_window.push_back((block_id, tb));
            }
            if inner.rate_count >= BURST_START_RATE {
                let mut rec = ActiveRecording {
                    started_ms: now_ms,
                    last_read_ms: now_ms,
                    ..Default::default()
                };
                while let Some((bid, prev_tb)) = inner.recent_window.pop_front() {
                    Self::push_to_recording(&mut rec, bid, prev_tb);
                }
                inner.active = Some(rec);
            } else {
                return;
            }
        }

        if let Some(ref mut rec) = inner.active {
            rec.last_read_ms = now_ms;
            Self::push_to_recording(rec, block_id, tb);
            if rec.blocks.len() >= MAX_BLOCKS_PER_TRACE
                || now_ms.saturating_sub(rec.started_ms) >= BURST_MAX_MS
            {
                let finished = inner.active.take().unwrap();
                self.finalize_locked(&mut inner, finished, now_ms);
            }
        }
    }

    fn push_to_recording(rec: &mut ActiveRecording, block_id: u64, tb: TraceBlock) {
        if rec.blocks.len() >= MAX_BLOCKS_PER_TRACE {
            return;
        }
        if rec.seen.insert(block_id) {
            rec.blocks.push(tb);
        }
        if rec.anchors.len() < MAX_ANCHORS && rec.anchor_files.insert(tb.file_object) {
            // Prefer offset-0 anchors; otherwise record first block seen for this file.
            rec.anchors.push(block_id);
        } else if tb.offset == 0 && rec.anchors.len() < MAX_ANCHORS && !rec.anchors.contains(&block_id)
        {
            rec.anchors.push(block_id);
        }
    }

    /// Close an idle burst recording if it has been quiet for `BURST_QUIET_MS` or exceeded `BURST_MAX_MS`.
    pub fn tick_1s(&self, now_ms: u64) {
        let mut inner = self.inner.write();
        let should_finish = inner.active.as_ref().is_some_and(|rec| {
            now_ms.saturating_sub(rec.last_read_ms) >= BURST_QUIET_MS
                || now_ms.saturating_sub(rec.started_ms) >= BURST_MAX_MS
        });
        if should_finish {
            if let Some(finished) = inner.active.take() {
                self.finalize_locked(&mut inner, finished, now_ms);
            }
        }
    }

    fn finalize_locked(&self, inner: &mut ReplayInner, rec: ActiveRecording, now_ms: u64) {
        if rec.blocks.len() < MIN_BURST_BLOCKS || rec.anchors.is_empty() {
            return;
        }
        let new_set: HashSet<u64> = rec.seen;

        // Deduplicate against existing traces with >= 50% Jaccard overlap.
        let mut merged_idx: Option<usize> = None;
        for (idx, existing) in inner.traces.iter().enumerate() {
            let ex_set: HashSet<u64> = existing
                .blocks
                .iter()
                .map(|b| Self::block_key(b.volume_id, b.offset, b.file_object))
                .collect();
            let inter = ex_set
                .iter()
                .filter(|k| {
                    // Compare by matching (volume_id, offset, file_object) via rec.blocks
                    rec.blocks
                        .iter()
                        .any(|b| Self::block_key(b.volume_id, b.offset, b.file_object) == **k)
                })
                .count();
            let union = ex_set.len() + new_set.len() - inter;
            if union > 0 && (inter as f64 / union as f64) >= 0.50 {
                merged_idx = Some(idx);
                break;
            }
        }

        if let Some(idx) = merged_idx {
            let t = &mut inner.traces[idx];
            t.blocks = rec.blocks;
            t.anchors = rec.anchors;
            t.last_used_ms = now_ms;
        } else {
            if inner.traces.len() >= MAX_TRACES {
                if let Some((ev_idx, _)) = inner
                    .traces
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, t)| (t.hits, t.last_used_ms))
                {
                    inner.traces.remove(ev_idx);
                }
            }
            let id = inner.next_id;
            inner.next_id = inner.next_id.saturating_add(1);
            inner.traces.push(LaunchTrace {
                id,
                anchors: rec.anchors,
                blocks: rec.blocks,
                hits: 0,
                last_used_ms: now_ms,
            });
        }
        self.rebuild_anchor_index(&inner.traces);
        self.dirty.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Returns each recorded cold-start trace's ordered unique `file_object` (NTFS FileId)
    /// list for `volume_id`, used by the optional HDD co-location optimizer.
    pub fn snapshot_volume_burst_file_ids(&self, volume_id: u32) -> Vec<Vec<u64>> {
        let inner = self.inner.read();
        let mut groups = Vec::new();
        for trace in &inner.traces {
            let mut seen = HashSet::new();
            let mut ordered = Vec::new();
            for blk in &trace.blocks {
                if blk.volume_id == volume_id
                    && blk.file_object != 0
                    && seen.insert(blk.file_object)
                {
                    ordered.push(blk.file_object);
                }
            }
            if ordered.len() >= 2 {
                groups.push(ordered);
            }
        }
        groups
    }

    /// Fast trigger check on reads. Lock-free `None` on non-anchor blocks.
    pub fn match_trigger(
        &self,
        trigger_block_id: u64,
        trigger_file_object: u64,
        trigger_offset: u64,
        now_ms: u64,
    ) -> Option<Vec<TraceBlock>> {
        let trace_id = self.anchor_index.get(&trigger_block_id).map(|v| *v)?;
        let mut inner = self.inner.write();
        let trace = inner.traces.iter_mut().find(|t| t.id == trace_id)?;
        if trace.last_used_ms != 0 && now_ms.saturating_sub(trace.last_used_ms) < REPLAY_COOLDOWN_MS
        {
            return None;
        }
        trace.last_used_ms = now_ms;
        trace.hits = trace.hits.saturating_add(1);
        let out: Vec<TraceBlock> = trace
            .blocks
            .iter()
            .copied()
            .filter(|b| !(b.file_object == trigger_file_object && b.offset == trigger_offset))
            .take(MAX_REPLAY_ENQUEUE_BLOCKS)
            .collect();
        if out.is_empty() {
            None
        } else {
            self.dirty.store(true, std::sync::atomic::Ordering::Relaxed);
            Some(out)
        }
    }

    pub fn save_to_file(&self, path: &Path) -> std::io::Result<()> {
        let snapshot: Vec<LaunchTrace> = self.inner.read().traces.clone();
        let payload = serde_json::to_vec(&snapshot)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let mut buf = Vec::with_capacity(12 + payload.len() + 4);
        buf.extend_from_slice(LAUNCH_TRACE_MAGIC);
        buf.extend_from_slice(&LAUNCH_TRACE_VERSION.to_le_bytes());
        buf.extend_from_slice(&payload);
        let crc = crc32_ieee(&buf);
        buf.extend_from_slice(&crc.to_le_bytes());

        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let tmp = path.with_extension("bin.tmp");
        std::fs::write(&tmp, &buf)?;
        std::fs::rename(&tmp, path)?;
        self.dirty.store(false, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    pub fn load_from_file(&self, path: &Path) -> usize {
        let Ok(bytes) = std::fs::read(path) else {
            return 0;
        };
        if bytes.len() < 16 || &bytes[0..8] != LAUNCH_TRACE_MAGIC {
            return 0;
        }
        let body = &bytes[..bytes.len() - 4];
        let stored_crc = u32::from_le_bytes(bytes[bytes.len() - 4..].try_into().unwrap());
        if crc32_ieee(body) != stored_crc {
            return 0;
        }
        let version = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        if version != LAUNCH_TRACE_VERSION {
            return 0;
        }
        let Ok(mut traces) = serde_json::from_slice::<Vec<LaunchTrace>>(&body[12..]) else {
            return 0;
        };
        if traces.len() > MAX_TRACES {
            traces.truncate(MAX_TRACES);
        }
        let next_id = traces.iter().map(|t| t.id).max().unwrap_or(0).saturating_add(1);
        let count = traces.len();
        let mut inner = self.inner.write();
        inner.traces = traces;
        inner.next_id = next_id;
        self.rebuild_anchor_index(&inner.traces);
        count
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn emit_burst(eng: &LaunchReplayEngine, base_file: u64, start_ms: u64, count: u64) -> u64 {
        for i in 0..count {
            let fo = base_file + (i / 16);
            let off = (i % 16) * 65_536;
            let bid = (fo << 16) ^ (i + 1);
            eng.record_read(3, fo, off, bid, IoClass::GameAndShader, start_ms + i);
        }
        (base_file << 16) ^ 1
    }

    #[test]
    fn test_burst_capture_replay_and_cooldown() {
        let eng = LaunchReplayEngine::new();
        let first_anchor = emit_burst(&eng, 0x100, 1_000, 60);
        eng.tick_1s(5_000);
        assert_eq!(eng.trace_count(), 1);

        // Non-anchor returns None fast.
        assert!(eng.match_trigger(0xDEAD, 0, 0, 6_000).is_none());

        // Immediately after capture (t=10s), cooldown prevents redundant replay.
        assert!(eng.match_trigger(first_anchor, 0x100, 0, 10_000).is_none());

        // After 60s cooldown, trigger fires and returns recorded blocks excluding trigger.
        let blocks = eng
            .match_trigger(first_anchor, 0x100, 0, 70_000)
            .expect("anchor should trigger replay after cooldown");
        assert_eq!(blocks.len(), 59);
        assert!(!blocks.iter().any(|b| b.file_object == 0x100 && b.offset == 0));

        // Cooldown suppresses immediate duplicate replay.
        assert!(eng.match_trigger(first_anchor, 0x100, 0, 80_000).is_none());

        // After another 60s cooldown, replay fires again.
        assert!(eng.match_trigger(first_anchor, 0x100, 0, 131_000).is_some());
    }

    #[test]
    fn test_jaccard_deduplication_and_bypass_ignored() {
        let eng = LaunchReplayEngine::new();
        // BypassL2 must never start a recording.
        for i in 0..60u64 {
            eng.record_read(3, 0x200, i * 65_536, i + 1, IoClass::BypassL2, 1_000 + i);
        }
        eng.tick_1s(5_000);
        assert_eq!(eng.trace_count(), 0);

        // Same burst twice should deduplicate to 1 trace.
        emit_burst(&eng, 0x300, 10_000, 50);
        eng.tick_1s(15_000);
        assert_eq!(eng.trace_count(), 1);

        emit_burst(&eng, 0x300, 20_000, 50);
        eng.tick_1s(25_000);
        assert_eq!(eng.trace_count(), 1);
    }

    #[test]
    fn test_persistence_roundtrip_and_corruption_rejected() {
        let dir = std::env::temp_dir().join("nova_launch_replay_test");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("launch_traces.bin");

        let eng = LaunchReplayEngine::new();
        let anchor = emit_burst(&eng, 0x500, 1_000, 48);
        eng.tick_1s(5_000);
        eng.save_to_file(&path).unwrap();

        let eng2 = LaunchReplayEngine::new();
        assert_eq!(eng2.load_from_file(&path), 1);
        assert!(eng2.match_trigger(anchor, 0x500, 0, 10_000).is_some());

        // Corrupt a payload byte -> must reject cleanly.
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[14] ^= 0xFF;
        std::fs::write(&path, bytes).unwrap();
        let eng3 = LaunchReplayEngine::new();
        assert_eq!(eng3.load_from_file(&path), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_large_trace_capacity_roundtrip_and_trigger() {
        let dir = std::env::temp_dir().join("nova_launch_replay_large_test");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("launch_traces.bin");

        let eng = LaunchReplayEngine::new();
        let anchor = emit_burst(&eng, 0x700, 1_000, 640);
        eng.tick_1s(5_000);
        assert_eq!(eng.trace_count(), 1);
        eng.save_to_file(&path).unwrap();

        let eng2 = LaunchReplayEngine::new();
        assert_eq!(eng2.load_from_file(&path), 1);
        let replayed = eng2
            .match_trigger(anchor, 0x700, 0, 70_000)
            .expect("expected replay trigger for large trace");
        assert_eq!(replayed.len(), MAX_REPLAY_ENQUEUE_BLOCKS);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
