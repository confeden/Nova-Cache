use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tracing::{error, info, warn};

use crate::journal::Journal;
use nova_cache_driver_comm::shared_mem::SharedMemoryRing;

#[derive(Debug, Clone)]
pub struct DirtyBlock {
    pub block_id: u64,
    pub volume_id: u32,
    pub offset: u64,
    pub file_object: usize,
    pub data: Vec<u8>,
    pub journal_sequence: u64,
    pub backend_id: u32,
    pub slot_id: u32,
    pub write_gen: u64,
    pub file_gen: u64,
}

pub struct FlushThread {
    dirty_blocks: Arc<Mutex<HashMap<u64, DirtyBlock>>>,
    journal: Arc<Journal>,
    flush_interval_ms: u64,
    flush_interval_max_ms: u64,
    flush_dirty_threshold: u32,
    max_dirty_blocks: usize,
    l2_pool: Arc<parking_lot::RwLock<nova_cache_core::l2_pool::L2Pool>>,
    block_size: usize,
    running: Arc<AtomicBool>,
    l2_sync_interval_ms: u64,
    shared_ring: Arc<SharedMemoryRing>,
    l2_index_map: Arc<dashmap::DashMap<u64, crate::orchestrator::L2ResidentEntry>>,
    state: Arc<crate::orchestrator::ServiceStateShared>,
}

impl FlushThread {
    pub fn new(
        dirty_blocks: Arc<Mutex<HashMap<u64, DirtyBlock>>>,
        journal: Arc<Journal>,
        flush_interval_ms: u64,
        flush_interval_max_ms: u64,
        flush_dirty_threshold: u32,
        max_dirty_blocks: usize,
        l2_pool: Arc<parking_lot::RwLock<nova_cache_core::l2_pool::L2Pool>>,
        block_size: usize,
        shared_ring: Arc<SharedMemoryRing>,
        l2_index_map: Arc<dashmap::DashMap<u64, crate::orchestrator::L2ResidentEntry>>,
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
            block_size,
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

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    pub fn running_handle(&self) -> Arc<AtomicBool> {
        self.running.clone()
    }

    fn adaptive_sleep(dirty_count: usize, base_ms: u64, max_ms: u64, threshold: u32) -> u64 {
        if dirty_count == 0 {
            return max_ms;
        }
        let ratio = dirty_count as f64 / threshold as f64;
        if ratio >= 1.0 {
            base_ms
        } else if ratio >= 0.5 {
            // Between 50-100% of threshold: aggressive flush
            base_ms / 2
        } else {
            let ms = base_ms as f64 + (max_ms as f64 - base_ms as f64) * (1.0 - ratio);
            ms.clamp(base_ms as f64, max_ms as f64) as u64
        }
    }

    pub fn start(&self) -> std::thread::JoinHandle<()> {
        let dirty_blocks = self.dirty_blocks.clone();
        let journal = self.journal.clone();
        let base_ms = self.flush_interval_ms;
        let max_ms = self.flush_interval_max_ms;
        let threshold = self.flush_dirty_threshold;
        let max_dirty = self.max_dirty_blocks;
        let l2_pool = self.l2_pool.clone();
        let _block_size = self.block_size;
        let running = self.running.clone();
        let l2_sync_ms = self.l2_sync_interval_ms;
        let shared_ring = self.shared_ring.clone();
        let l2_index_map = self.l2_index_map.clone();
        let state = self.state.clone();

        std::thread::Builder::new()
            .name("nova-flush".to_string())
            .spawn(move || {
                // CPU below-normal only (NO THREAD_MODE_BACKGROUND_BEGIN) to avoid I/O priority
                // inversion across FlushFileBuffers/sync_all on the write-back journal.
                crate::orchestrator::set_thread_below_normal_priority();
                info!(
                    "Flush thread started (base={}ms, max={}ms, threshold={}, max_dirty={}, l2_sync={}ms)",
                    base_ms, max_ms, threshold, max_dirty, l2_sync_ms
                );

                let mut last_l2_sync = std::time::Instant::now();
                const JOURNAL_TRUNCATE_THRESHOLD_BYTES: u64 = 32 * 1024 * 1024;

                while running.load(Ordering::Relaxed) {
                    let current_dirty = dirty_blocks.lock().len();
                    let journal_oversized = journal.file_size() > JOURNAL_TRUNCATE_THRESHOLD_BYTES;

                    // If over max dirty limit or journal exceeded 32 MB, skip sleep and flush immediately
                    if current_dirty >= max_dirty {
                        warn!(
                            "Dirty block cap reached ({}/{}), flushing all",
                            current_dirty, max_dirty
                        );
                    } else if journal_oversized && current_dirty > 0 {
                        info!(
                            "Journal exceeds 32 MB ({} MB), flushing all {} dirty blocks to truncate",
                            journal.file_size() / (1024 * 1024),
                            current_dirty
                        );
                    } else {
                        let sleep_ms =
                            Self::adaptive_sleep(current_dirty, base_ms, max_ms, threshold);
                        std::thread::sleep(std::time::Duration::from_millis(sleep_ms));
                    }

                    // Periodically sync L2 direct-I/O backing file to disk (never trim process WS!)
                    if last_l2_sync.elapsed() >= std::time::Duration::from_millis(l2_sync_ms) {
                        l2_pool.read().flush();
                        last_l2_sync = std::time::Instant::now();
                    }

                    // 1. Pick keys to flush — flush ALL if over cap or journal oversized, else dynamic batch
                    let keys: Vec<u64> = {
                        let map = dirty_blocks.lock();
                        if current_dirty >= max_dirty || journal_oversized {
                            map.keys().copied().collect()
                        } else {
                            // Dynamic batch: more blocks when dirty count is high
                            let batch_size = if current_dirty > threshold as usize * 4 {
                                128
                            } else if current_dirty > threshold as usize * 2 {
                                64
                            } else {
                                32
                            };
                            map.keys().copied().take(batch_size).collect()
                        }
                    };

                    if keys.is_empty() {
                        continue;
                    }

                    // 2. Clone blocks for flushing and mark them in-flight so orchestrator
                    //    never frees their L2 slot while flush_batch_to_disk writes to SSD.
                    let batch: Vec<DirtyBlock> = {
                        let map = dirty_blocks.lock();
                        let b: Vec<DirtyBlock> =
                            keys.iter().filter_map(|k| map.get(k).cloned()).collect();
                        for blk in &b {
                            state
                                .flushing_dirty_blocks
                                .insert((blk.block_id, blk.journal_sequence));
                        }
                        b
                    };

                    if batch.is_empty() {
                        continue;
                    }

                    if !l2_pool.read().is_healthy() {
                        for blk in &batch {
                            state
                                .flushing_dirty_blocks
                                .remove(&(blk.block_id, blk.journal_sequence));
                        }
                        continue;
                    }

                    info!("Flush thread: flushing {} dirty blocks", batch.len());

                    // 3. Write to L2 via direct-I/O L2 pool
                    let (flushed_sequences, failed_ids) = flush_batch_to_disk(&l2_pool, &batch);

                    if !flushed_sequences.is_empty() {
                        info!(
                            "Flush thread: wrote {} blocks to L2, committing journal...",
                            flushed_sequences.len()
                        );
                        if let Err(e) = journal.commit_batch(&flushed_sequences) {
                            error!(
                                "Failed to batch commit {} journal entries: {:?}",
                                flushed_sequences.len(),
                                e
                            );
                        } else {
                            info!(
                                "Flush thread: committed {} journal entries",
                                flushed_sequences.len()
                            );
                        }
                    }

                    // 4. Single-owner finalize per block under coherency_lock:
                    //    - If flushed AND still current AND generation matches -> publish to L2 dir.
                    //    - If superseded or invalidated mid-flush -> free its L2 slot right here (no UAF/leak).
                    //    - If failed AND still current -> keep in dirty_blocks for retry.
                    let mut l2_updated: usize = 0;
                    for block in &batch {
                        let failed = failed_ids.contains(&block.block_id);
                        let _cg = state.coherency_lock(block.block_id);
                        let mut map = dirty_blocks.lock();
                        let is_current = map
                            .get(&block.block_id)
                            .map(|cur| cur.journal_sequence)
                            == Some(block.journal_sequence);
                        let gen_matches = state.snapshot_gen(
                            block.block_id,
                            block.volume_id,
                            block.file_object as u64,
                        ) == (block.write_gen, block.file_gen);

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
                            l2_index_map.insert(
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
                            shared_ring.insert_l2_cache_entry(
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
                            // Superseded or invalidated during flush — single-owner slot reclamation.
                            let slot = nova_cache_core::l2_pool::L2Slot::raw(
                                block.backend_id,
                                block.slot_id,
                            );
                            state.l2_priority.clear_slot_on(block.backend_id, block.slot_id);
                            l2_pool.read().free(&slot);
                            if is_current {
                                map.remove(&block.block_id);
                            }
                        } else {
                            // Failed write and still current: ensure present for retry.
                            map.entry(block.block_id).or_insert_with(|| block.clone());
                        }
                        drop(map);
                        state
                            .flushing_dirty_blocks
                            .remove(&(block.block_id, block.journal_sequence));
                    }
                    if l2_updated > 0 {
                        info!("Flush thread: updated L2 directory for {} blocks", l2_updated);
                    }

                    let remaining = dirty_blocks.lock().len();
                    shared_ring.set_dirty_count(remaining as u32);
                    if remaining > 0 {
                        info!("Flush thread: {} blocks still dirty", remaining);
                    } else if journal.file_size() > 1024 * 1024 {
                        info!(
                            "Flush thread: all dirty blocks flushed, truncating journal ({}KB)",
                            journal.file_size() / 1024
                        );
                        if let Err(e) = journal.truncate() {
                            warn!("Failed to truncate journal: {:?}", e);
                        } else {
                            info!("Journal truncated to {}KB", journal.file_size() / 1024);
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

    let mut flushed = Vec::new();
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
