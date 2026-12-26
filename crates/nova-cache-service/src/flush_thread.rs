use parking_lot::Mutex;
use rustc_hash::{FxHashMap, FxHashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tracing::{debug, error, info, warn};

use crate::journal::Journal;
use nova_cache_driver_comm::shared_mem::SharedMemoryRing;

#[derive(Debug, Clone)]
pub struct DirtyBlock {
    pub block_id: u64,
    pub volume_id: u32,
    pub offset: u64,
    pub file_object: usize,
    pub data: Arc<Vec<u8>>,
    pub journal_sequence: u64,
    pub backend_id: u32,
    pub slot_id: u32,
    pub write_gen: u64,
    pub file_gen: u64,
}

pub struct FlushThread {
    dirty_blocks: Arc<Mutex<FxHashMap<u64, DirtyBlock>>>,
    journal: Arc<Journal>,
    flush_interval_ms: u64,
    flush_interval_max_ms: u64,
    flush_dirty_threshold: u32,
    max_dirty_blocks: usize,
    l2_pool: Arc<parking_lot::RwLock<nova_cache_core::l2_pool::L2Pool>>,
    running: Arc<AtomicBool>,
    l2_sync_interval_ms: u64,
    shared_ring: Arc<SharedMemoryRing>,
    l2_index_map: Arc<dashmap::DashMap<u64, crate::orchestrator::L2ResidentEntry, rustc_hash::FxBuildHasher>>,
    state: Arc<crate::orchestrator::ServiceStateShared>,
}

impl FlushThread {
    pub fn new(
        dirty_blocks: Arc<Mutex<FxHashMap<u64, DirtyBlock>>>,
        journal: Arc<Journal>,
        flush_interval_ms: u64,
        flush_interval_max_ms: u64,
        flush_dirty_threshold: u32,
        max_dirty_blocks: usize,
        l2_pool: Arc<parking_lot::RwLock<nova_cache_core::l2_pool::L2Pool>>,
        shared_ring: Arc<SharedMemoryRing>,
        l2_index_map: Arc<dashmap::DashMap<u64, crate::orchestrator::L2ResidentEntry, rustc_hash::FxBuildHasher>>,
        state: Arc<crate::orchestrator::ServiceStateShared>,
    ) -> Self {
        Self {
            dirty_blocks,
            journal,
            flush_interval_ms,
            flush_interval_max_ms,
            flush_dirty_threshold,
            max_dirty_blocks,
            l2_pool,
            running: Arc::new(AtomicBool::new(true)),
            l2_sync_interval_ms: 30000,
            shared_ring,
            l2_index_map,
            state,
        }
    }

    pub fn stop(&self) {
        self.running.store(false, Ordering::Relaxed);
    }

    pub fn running_handle(&self) -> Arc<AtomicBool> {
        self.running.clone()
    }

    pub fn adaptive_sleep(dirty_count: usize, base_ms: u64, max_ms: u64, threshold: u32) -> u64 {
        if dirty_count == 0 {
            return max_ms;
        }
        let ratio = dirty_count as f64 / threshold.max(1) as f64;
        if ratio >= 1.0 {
            (base_ms / 4).max(10)
        } else if ratio >= 0.5 {
            (base_ms / 2).max(10)
        } else {
            let ms = base_ms as f64 + (max_ms as f64 - base_ms as f64) * (1.0 - ratio);
            ms.clamp(base_ms as f64, max_ms as f64) as u64
        }
    }

    pub fn flush_batch_cycle(
        state: &Arc<crate::orchestrator::ServiceStateShared>,
        flush_all: bool,
        batch_limit: usize,
    ) -> (usize, usize) {
        let batch: Vec<DirtyBlock> = {
            let map = state.dirty_blocks.lock();
            let iter = map.values();
            let b: Vec<DirtyBlock> = if flush_all {
                iter.cloned().collect()
            } else {
                iter.take(batch_limit).cloned().collect()
            };
            for blk in &b {
                state
                    .flushing_dirty_blocks
                    .insert((blk.block_id, blk.journal_sequence));
            }
            b
        };

        if batch.is_empty() {
            return (0, 0);
        }

        if !state.l2_pool.read().is_healthy() {
            for blk in &batch {
                state
                    .flushing_dirty_blocks
                    .remove(&(blk.block_id, blk.journal_sequence));
            }
            return (0, batch.len());
        }

        debug!("Flush thread: flushing {} dirty blocks", batch.len());

        let (flushed_sequences, failed_ids) = flush_batch_to_disk(&state.l2_pool, &batch);
        let failed_set: FxHashSet<u64> = failed_ids.into_iter().collect();

        if !flushed_sequences.is_empty() {
            if let Err(e) = state.journal.commit_batch(&flushed_sequences) {
                error!(
                    "Failed to batch commit {} journal entries: {:?}",
                    flushed_sequences.len(),
                    e
                );
            } else {
                debug!(
                    "Flush thread: committed {} journal entries",
                    flushed_sequences.len()
                );
            }
        }

        let mut l2_updated: usize = 0;
        let ring = state.shared_ring.read();
        for block in &batch {
            let failed = failed_set.contains(&block.block_id);
            let _cg = state.coherency_lock(block.block_id);
            let mut map = state.dirty_blocks.lock();
            let is_current = map
                .get(&block.block_id)
                .map(|cur| cur.journal_sequence)
                == Some(block.journal_sequence);
            let gen_matches =
                state.snapshot_gen(block.block_id, block.volume_id, block.file_object as u64)
                    == (block.write_gen, block.file_gen);

            if !failed && is_current && gen_matches {
                if let Some(wal) = state
                    .l2_meta_wals
                    .get(&(block.backend_id as u8))
                    .map(|v| v.value().clone())
                {
                    let data_crc = nova_cache_core::persistence::crc32_ieee(&block.data);
                    let _ = wal.append_put(
                        block.slot_id,
                        0,
                        block.volume_id,
                        block.block_id,
                        block.offset,
                        block.file_object as u64,
                        data_crc,
                        block.data.len() as u32,
                    );
                }
                state.register_l2_resident(
                    block.block_id,
                    crate::orchestrator::L2ResidentEntry {
                        slot: nova_cache_core::l2_pool::L2Slot::raw(
                            block.backend_id,
                            block.slot_id,
                        ),
                        volume_id: block.volume_id,
                        offset: block.offset,
                        file_object: block.file_object as u64,
                    },
                );
                ring.insert_l2_cache_entry(
                    block.volume_id,
                    block.offset,
                    block.file_object,
                    block.backend_id as u8,
                    block.slot_id,
                    0,
                    true,
                );
                map.remove(&block.block_id);
                l2_updated += 1;
            } else if !is_current || !gen_matches {
                let slot = nova_cache_core::l2_pool::L2Slot::raw(block.backend_id, block.slot_id);
                state.l2_priority.clear_slot_on(block.backend_id, block.slot_id);
                state.l2_pool.read().free(&slot);
                if is_current {
                    map.remove(&block.block_id);
                }
            } else {
                map.entry(block.block_id).or_insert_with(|| block.clone());
            }
            drop(map);
            state
                .flushing_dirty_blocks
                .remove(&(block.block_id, block.journal_sequence));
        }

        let remaining = state.dirty_blocks.lock().len();
        ring.set_dirty_count(remaining as u32);
        drop(ring);

        if l2_updated > 0 {
            debug!("Flush thread: updated L2 directory for {} blocks", l2_updated);
        }
        (l2_updated, failed_set.len())
    }

    pub fn start(&self) -> std::thread::JoinHandle<()> {
        let dirty_blocks = self.dirty_blocks.clone();
        let journal = self.journal.clone();
        let base_ms = self.flush_interval_ms;
        let max_ms = self.flush_interval_max_ms;
        let threshold = self.flush_dirty_threshold;
        let max_dirty = self.max_dirty_blocks;
        let l2_pool = self.l2_pool.clone();
        let running = self.running.clone();
        let l2_sync_ms = self.l2_sync_interval_ms;
        let _shared_ring = self.shared_ring.clone();
        let _l2_index_map = self.l2_index_map.clone();
        let state = self.state.clone();

        std::thread::Builder::new()
            .name("nova-flush".to_string())
            .spawn(move || {
                crate::orchestrator::set_thread_below_normal_priority();
                info!(
                    "Flush thread started (base={}ms, max={}ms, threshold={}, max_dirty={}, l2_sync={}ms)",
                    base_ms, max_ms, threshold, max_dirty, l2_sync_ms
                );

                let mut last_l2_sync = std::time::Instant::now();
                const JOURNAL_TRUNCATE_THRESHOLD_BYTES: u64 = 32 * 1024 * 1024;

                while running.load(Ordering::Relaxed) {
                    let current_dirty = dirty_blocks.lock().len();
                    let j_size = journal.file_size();
                    let journal_oversized = j_size > JOURNAL_TRUNCATE_THRESHOLD_BYTES;

                    if current_dirty >= max_dirty {
                        warn!(
                            "Dirty block cap reached ({}/{}), flushing all",
                            current_dirty, max_dirty
                        );
                    } else if journal_oversized && current_dirty > 0 {
                        debug!(
                            "Journal exceeds 32 MB ({} MB), flushing all {} dirty blocks to truncate",
                            j_size / (1024 * 1024),
                            current_dirty
                        );
                    } else {
                        let sleep_ms =
                            Self::adaptive_sleep(current_dirty, base_ms, max_ms, threshold);
                        std::thread::sleep(std::time::Duration::from_millis(sleep_ms));
                    }

                    if last_l2_sync.elapsed() >= std::time::Duration::from_millis(l2_sync_ms) {
                        l2_pool.read().flush();
                        last_l2_sync = std::time::Instant::now();
                    }

                    let flush_all = current_dirty >= max_dirty || journal_oversized;
                    let batch_size = if current_dirty > threshold as usize * 4 {
                        128
                    } else if current_dirty > threshold as usize * 2 {
                        64
                    } else {
                        32
                    };

                    let (flushed, _) = Self::flush_batch_cycle(&state, flush_all, batch_size);
                    if flushed == 0 && current_dirty == 0 && journal.file_size() > 1024 * 1024 {
                        if let Err(e) = journal.truncate() {
                            warn!("Failed to truncate journal: {:?}", e);
                        } else {
                            debug!("Journal truncated to {}KB", journal.file_size() / 1024);
                        }
                    }
                }
            })
            .expect("Failed to spawn flush thread")
    }
}

pub fn flush_batch_to_disk(
    l2_pool: &Arc<parking_lot::RwLock<nova_cache_core::l2_pool::L2Pool>>,
    batch: &[DirtyBlock],
) -> (Vec<u64>, Vec<u64>) {
    if batch.is_empty() {
        return (Vec::new(), Vec::new());
    }

    let pool = l2_pool.read();
    if !pool.is_healthy() {
        return (Vec::new(), batch.iter().map(|b| b.block_id).collect());
    }

    let mut flushed = Vec::with_capacity(batch.len());
    let mut failed = Vec::new();

    for block in batch {
        let slot = nova_cache_core::l2_pool::L2Slot::raw(block.backend_id, block.slot_id);

        match pool.write(&slot, &block.data) {
            Ok(_) => {
                flushed.push(block.journal_sequence);
            }
            Err(e) => {
                failed.push(block.block_id);
                error!(
                    "Failed to flush block 0x{:016X} to L2 backend {} slot {}: {:?}",
                    block.block_id, block.backend_id, block.slot_id, e
                );
            }
        }
    }

    (flushed, failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_adaptive_sleep_monotonic() {
        let idle = FlushThread::adaptive_sleep(0, 200, 1000, 64);
        let low = FlushThread::adaptive_sleep(16, 200, 1000, 64);
        let mid = FlushThread::adaptive_sleep(48, 200, 1000, 64);
        let high = FlushThread::adaptive_sleep(64, 200, 1000, 64);
        assert!(idle >= low && low >= mid && mid >= high);
        assert_eq!(high, 50);
        assert_eq!(mid, 100);
    }
}
