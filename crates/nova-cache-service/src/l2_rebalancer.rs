//! Background smart L2 rebalancer.
//!
//! When heterogeneous L2 drives are hot-added, removed, or resized:
//! - Pass 1 (Hot-Tier Promotion): promotes top-scoring blocks from slower `ColdOverflow`
//!   or slower `HotStripe` devices onto faster `HotStripe` devices.
//! - Pass 2 (Weighted Multi-Device Re-Striping): migrates chunks whose deterministic
//!   makespan-optimal stripe owner changed after topology updates, so adding a second or
//!   third drive immediately delivers parallel read-speed gains.
//!
//! Every move pins payload bytes in `inflight_l2_blocks`, writes + WAL-logs the target
//! before atomically switching `arc_cache` / `l2_priority` / kernel L2 directory, and
//! only then frees the source slot — guaranteeing zero data loss on unplug or crash.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use rustc_hash::FxHashSet;
use serde::Serialize;
use tracing::{debug, info};

use nova_cache_core::l2_placement::{BackendTierRole, PlacementClass};
use nova_cache_core::persistence::crc32_ieee;

use crate::orchestrator::{CachedBlockData, ServiceStateShared, SlotLocation};

#[derive(Debug, Clone)]
pub enum RebalanceTrigger {
    TopologyChanged(String),
    PeriodicCheck,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct RebalanceProgress {
    pub active: bool,
    pub moved_blocks: u64,
    pub total_candidates: u64,
    pub reason: String,
}

fn should_restripe_hot_tier(trigger: &RebalanceTrigger) -> bool {
    matches!(trigger, RebalanceTrigger::TopologyChanged(_))
}

pub fn start_l2_rebalancer(
    rx: crossbeam::channel::Receiver<RebalanceTrigger>,
    shutdown_rx: crossbeam::channel::Receiver<()>,
    state: Arc<ServiceStateShared>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("nova-l2-rebalancer".to_string())
        .spawn(move || {
            crate::orchestrator::set_thread_background_priority();
            info!("L2 smart rebalancer started");

            loop {
                crossbeam::select! {
                    recv(rx) -> msg => match msg {
                        Ok(trigger) => {
                            let is_topology_change = should_restripe_hot_tier(&trigger);
                            let reason = match trigger {
                                RebalanceTrigger::TopologyChanged(r) => r,
                                RebalanceTrigger::PeriodicCheck => "periodic optimization".to_string(),
                            };
                            run_rebalance_pass(&state, &reason, is_topology_change);
                        }
                        Err(_) => break,
                    },
                    recv(shutdown_rx) -> _ => break,
                }
            }
            info!("L2 smart rebalancer exiting");
        })
        .expect("Failed to spawn L2 rebalancer thread")
}

fn lookup_block_meta(
    state: &ServiceStateShared,
    block_id: u64,
) -> Option<crate::prefetch::BlockMetadata> {
    state
        .block_metadata_map
        .get(&block_id)
        .map(|m| m.clone())
        .or_else(|| {
            state
                .l2_index_map
                .get(&block_id)
                .map(|e| crate::prefetch::BlockMetadata {
                    volume_id: e.volume_id,
                    offset: e.offset,
                    file_object: e.file_object,
                })
        })
}

/// Remove a stale/orphaned entry from `l2_priority` when `l2_index_map` no longer maps
/// `block_id` to `(src_id, src_slot_id)`. Frees the physical slot + WAL entry only when
/// no other resident or dirty block owns `(src_id, src_slot_id)`.
fn cleanup_orphaned_priority_slot(
    state: &ServiceStateShared,
    src_id: u8,
    src_slot_id: u32,
    block_id: u64,
    valid_len: u32,
    comp_len: u16,
) -> bool {
    let _cg = state.coherency_lock(block_id);
    let busy = state.pending_l2_writes.contains(&block_id)
        || state.dirty_blocks.lock().contains_key(&block_id);
    if busy {
        return false;
    }
    let owner_matches = state
        .l2_index_map
        .get(&block_id)
        .map(|e| (e.slot.backend as u8, e.slot.slot))
        == Some((src_id, src_slot_id));
    if owner_matches {
        return false;
    }
    state.l2_priority.clear_slot_on(src_id as u32, src_slot_id);
    let owned_by_other = state
        .l2_index_map
        .iter()
        .any(|e| e.slot.backend == src_id as u32 && e.slot.slot == src_slot_id);
    let owned_by_dirty = state
        .dirty_blocks
        .lock()
        .values()
        .any(|d| d.backend_id == src_id as u32 && d.slot_id == src_slot_id);
    if !owned_by_other && !owned_by_dirty {
        if let Some(wal) = state.l2_meta_wals.get(&src_id).map(|v| v.value().clone()) {
            let _ = wal.append_delete(src_slot_id, block_id);
        }
        let orphan_slot = nova_cache_core::l2_pool::L2Slot {
            backend: src_id as u32,
            slot: src_slot_id,
            comp_len,
            valid_len,
        };
        state.l2_pool.read().free(&orphan_slot);
        let _ = state.stats.l2_block_count.fetch_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            |v| Some(v.saturating_sub(1)),
        );
    }
    true
}

fn run_rebalance_pass(state: &Arc<ServiceStateShared>, reason: &str, is_topology_change: bool) {
    let (plan, block_size, online_ids) = {
        let pool = state.l2_pool.read();
        let online = pool.online_backend_ids();
        if online.len() < 2 {
            return;
        }
        (pool.placement_plan().clone(), pool.block_size(), online)
    };

    let hdd_lat_us = state.perf_tracker.get_snapshot().hdd_read_latency_us;
    let mut moves: Vec<(u8, u32, u64, u64, u8, u32)> = Vec::new();
    let mut seen_blocks = FxHashSet::default();
    let dirty_keys: FxHashSet<u64> = state.dirty_blocks.lock().keys().copied().collect();

    for &src_id in &plan.hot_order {
        let (free, total) = state
            .l2_pool
            .read()
            .backend_slot_counts(src_id)
            .unwrap_or((0, 0));
        if total == 0 || (total.saturating_sub(free) * 100) / total < 85 {
            continue;
        }
        let dst_opt = plan.best_warm_overflow_backend(hdd_lat_us, |bid| {
            let pool = state.l2_pool.read();
            pool.is_backend_healthy(bid)
                && pool.backend_live_latency_us(bid) <= 5_000.0
                && pool
                    .backend_slot_counts(bid)
                    .map(|(f, _)| f > 64)
                    .unwrap_or(false)
        });
        let Some(dst_id) = dst_opt else {
            break;
        };
        let cold = state.l2_priority.bottom_blocks_on(src_id as u32, 256);
        for (slot_id, block_id, file_id, _score) in cold {
            if dirty_keys.contains(&block_id) || state.pending_l2_writes.contains(&block_id) {
                continue;
            }
            if seen_blocks.insert(block_id) {
                moves.push((src_id, slot_id, block_id, file_id, dst_id, 10));
            }
        }
    }

    if let Some(&fastest_id) = plan.hot_order.first() {
        let fastest_live_us = state.l2_pool.read().backend_live_latency_us(fastest_id);
        let fastest_ok = fastest_live_us <= 5_000.0;
        let (fastest_free, fastest_total) = if fastest_ok {
            state
                .l2_pool
                .read()
                .backend_slot_counts(fastest_id)
                .unwrap_or((0, 0))
        } else {
            (0, 0)
        };
        let fastest_util_pct = if fastest_total > 0 {
            (fastest_total.saturating_sub(fastest_free) * 100) / fastest_total
        } else {
            100
        };
        let fastest_worst = state
            .l2_priority
            .worst_score_on(fastest_id as u32)
            .unwrap_or(0);

        let mut remaining_budget = if fastest_ok {
            fastest_free.min(256)
        } else {
            0
        };
        for &slow_id in &online_ids {
            if slow_id == fastest_id || remaining_budget == 0 {
                continue;
            }
            let slow_role = plan.role_of(slow_id);
            let promote_ok = if slow_role == BackendTierRole::ColdOverflow {
                fastest_util_pct < 80
            } else if !is_topology_change {
                false
            } else {
                plan.role_of(fastest_id) == BackendTierRole::HotStripe && fastest_free > 64
            };
            if !promote_ok {
                continue;
            }
            let candidates = state.l2_priority.top_blocks_on(slow_id as u32, 128);
            for (slot_id, block_id, file_id, score) in candidates {
                if remaining_budget == 0 {
                    break;
                }
                if slow_role == BackendTierRole::ColdOverflow && score < 35 {
                    continue;
                }
                if fastest_free == 0 && score <= fastest_worst.saturating_add(20) {
                    continue;
                }
                if slow_role == BackendTierRole::HotStripe {
                    let Some(meta) = lookup_block_meta(state, block_id) else {
                        continue;
                    };
                    let chunk_idx = meta.offset / block_size as u64;
                    if plan.ideal_stripe_backend(
                        meta.file_object,
                        chunk_idx,
                        PlacementClass::ParallelStripe,
                    ) != Some(fastest_id)
                    {
                        continue;
                    }
                }
                if seen_blocks.insert(block_id) {
                    moves.push((slow_id, slot_id, block_id, file_id, fastest_id, 25));
                    remaining_budget -= 1;
                }
            }
        }
    }

    if is_topology_change && plan.hot_order.len() >= 2 {
        let mut stripe_budget = 512usize;
        for &src_id in &plan.hot_order {
            if stripe_budget == 0 {
                break;
            }
            let blocks = state
                .l2_priority
                .sample_blocks_on(src_id as u32, stripe_budget.saturating_mul(4));
            for (slot_id, block_id, file_id, _score) in blocks {
                if stripe_budget == 0 {
                    break;
                }
                if seen_blocks.contains(&block_id) {
                    continue;
                }
                let Some(meta) = lookup_block_meta(state, block_id) else {
                    continue;
                };
                let chunk_idx = meta.offset / block_size as u64;
                let Some(ideal) = plan.ideal_stripe_backend(
                    meta.file_object,
                    chunk_idx,
                    PlacementClass::ParallelStripe,
                ) else {
                    continue;
                };
                if ideal == src_id {
                    continue;
                }
                let (dst_has_space, dst_live_us) = {
                    let pg = state.l2_pool.read();
                    let has = pg
                        .backend_slot_counts(ideal)
                        .map(|(f, _)| f > 0)
                        .unwrap_or(false);
                    (has, pg.backend_live_latency_us(ideal))
                };
                if dst_has_space && dst_live_us <= 5_000.0 && seen_blocks.insert(block_id) {
                    moves.push((src_id, slot_id, block_id, file_id, ideal, 25));
                    stripe_budget -= 1;
                }
            }
        }
    }

    if moves.is_empty() {
        return;
    }

    let total = moves.len() as u64;
    {
        let mut prog = state.rebalance_progress.write();
        prog.active = true;
        prog.moved_blocks = 0;
        prog.total_candidates = total;
        prog.reason = reason.to_string();
    }
    info!(
        "L2 rebalancer starting pass ({}): {} candidate blocks",
        reason, total
    );

    let mut moved = 0u64;
    for (idx, (src_id, src_slot_id, block_id, file_id, dst_id, target_score)) in
        moves.into_iter().enumerate()
    {
        if state.shutdown_requested.load(Ordering::Relaxed) {
            break;
        }
        if state.pending_l2_writes.contains(&block_id)
            || state.dirty_blocks.lock().contains_key(&block_id)
        {
            continue;
        }
        let owner_matches = state
            .l2_index_map
            .get(&block_id)
            .map(|e| (e.slot.backend as u8, e.slot.slot))
            == Some((src_id, src_slot_id));
        let Some(meta) = lookup_block_meta(state, block_id) else {
            cleanup_orphaned_priority_slot(state, src_id, src_slot_id, block_id, 0, 0);
            continue;
        };
        if !owner_matches {
            cleanup_orphaned_priority_slot(state, src_id, src_slot_id, block_id, 0, 0);
            continue;
        }

        if state.paused_volume_usn.contains_key(&meta.volume_id) {
            continue;
        }

        let comp_len = state
            .l2_comp_len_map
            .get(&block_id)
            .map(|v| *v.value())
            .unwrap_or(0);
        let valid_len = state
            .l2_index_map
            .get(&block_id)
            .map(|e| e.slot.valid_len)
            .unwrap_or(0);
        let src_slot = nova_cache_core::l2_pool::L2Slot {
            backend: src_id as u32,
            slot: src_slot_id,
            comp_len,
            valid_len,
        };

        // Snapshot per-block & per-file write generations BEFORE reading src_slot
        let (expected_bg, expected_fg) =
            state.snapshot_gen(block_id, meta.volume_id, meta.file_object);

        // Step 1: Read raw payload from source (zero recompression)
        let mut payload = Vec::new();
        let read_res = state.l2_pool.read().read_raw_payload(&src_slot, &mut payload);
        if read_res.is_err() {
            state.handle_backend_fault(src_id, "rebalancer read failed");
            break;
        }

        // Pin in inflight_l2_blocks during move so unplug can restore L1 safely
        let pinned = Arc::new(payload);
        state.inflight_l2_blocks.insert(block_id, pinned.clone());

        // Step 2: Allocate slot on target & write payload + WAL Put
        let Some(mut dst_slot) = state.l2_pool.read().allocate_on(dst_id) else {
            state.inflight_l2_blocks.remove(&block_id);
            continue;
        };
        dst_slot.comp_len = comp_len;
        dst_slot.valid_len = valid_len;

        let write_res = state.l2_pool.read().write_raw_payload(&dst_slot, &pinned);
        if write_res.is_err() {
            state.l2_pool.read().free(&dst_slot);
            state.handle_backend_fault(dst_id, "rebalancer write failed");
            if comp_len == 0 && pinned.len() == block_size {
                let _ = state.shared_ring.read().insert_l1_cache(
                    meta.volume_id,
                    meta.offset,
                    &pinned,
                    meta.file_object as usize,
                );
            }
            state.inflight_l2_blocks.remove(&block_id);
            break;
        }

        let data_crc = crc32_ieee(&pinned);

        // Step 3: Under coherency lock, verify no write/invalidation/replacement occurred
        // mid-move before publishing dst_slot or freeing src_slot.
        let committed = {
            let _cg = state.coherency_lock(block_id);
            let gen_ok = state.snapshot_gen(block_id, meta.volume_id, meta.file_object)
                == (expected_bg, expected_fg);
            let src_still_owner = state
                .l2_index_map
                .get(&block_id)
                .map(|e| (e.slot.backend as u8, e.slot.slot))
                == Some((src_id, src_slot_id));
            let busy = state.pending_l2_writes.contains(&block_id)
                || state.dirty_blocks.lock().contains_key(&block_id);
            if !gen_ok || !src_still_owner || busy {
                false
            } else {
                if let Some(wal) = state.l2_meta_wals.get(&dst_id).map(|v| v.value().clone()) {
                    let _ = wal.append_put(
                        dst_slot.slot,
                        dst_slot.comp_len,
                        meta.volume_id,
                        block_id,
                        meta.offset,
                        meta.file_object,
                        data_crc,
                        dst_slot.valid_len,
                    );
                }

                state.register_l2_resident(
                    block_id,
                    crate::orchestrator::L2ResidentEntry {
                        slot: dst_slot.clone(),
                        volume_id: meta.volume_id,
                        offset: meta.offset,
                        file_object: meta.file_object,
                    },
                );
                let arc = state.arc_cache.read().clone();
                if let Some(existing) = arc.get(&block_id) {
                    let new_slot_loc = match existing.slot {
                        SlotLocation::Ssd(_) => SlotLocation::Ssd(dst_slot.clone()),
                        SlotLocation::Pool(p) => SlotLocation::Pool(p),
                    };
                    let _ = arc.insert(
                        block_id,
                        CachedBlockData {
                            size: existing.size,
                            slot: new_slot_loc,
                            l2_persistent: Some(dst_slot.clone()),
                        },
                    );
                }
                state.l2_priority.insert_baleen_vol_on(
                    dst_id as u32,
                    dst_slot.slot,
                    block_id,
                    meta.volume_id,
                    file_id,
                    target_score,
                    false,
                );
                state.l2_priority.clear_slot_on(src_id as u32, src_slot_id);
                state.shared_ring.read().insert_l2_cache_entry_with_len(
                    meta.volume_id,
                    meta.offset,
                    meta.file_object as usize,
                    dst_id,
                    dst_slot.slot,
                    comp_len,
                    dst_slot.valid_len,
                    true,
                );

                // WAL Delete BEFORE freeing source slot so slot can never be reallocated first
                if let Some(wal) = state.l2_meta_wals.get(&src_id).map(|v| v.value().clone()) {
                    let _ = wal.append_delete(src_slot_id, block_id);
                }
                state.l2_pool.read().free(&src_slot);
                true
            }
        };

        if !committed {
            state.l2_pool.read().free(&dst_slot);
            state.inflight_l2_blocks.remove(&block_id);
            cleanup_orphaned_priority_slot(state, src_id, src_slot_id, block_id, valid_len, comp_len);
            continue;
        }
        state.inflight_l2_blocks.remove(&block_id);

        moved += 1;
        state.rebalance_progress.write().moved_blocks = moved;

        if idx % 8 == 7 {
            std::thread::sleep(Duration::from_millis(8));
        }
    }

    {
        let mut prog = state.rebalance_progress.write();
        prog.active = false;
        prog.moved_blocks = moved;
    }
    if moved > 0 {
        info!("L2 rebalancer pass ({}) complete: moved {} blocks", reason, moved);
    } else {
        debug!("L2 rebalancer pass ({}): 0 blocks moved", reason);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_periodic_check_skips_hot_stripe_restripe_flag() {
        assert!(!should_restripe_hot_tier(&RebalanceTrigger::PeriodicCheck));
        assert!(should_restripe_hot_tier(&RebalanceTrigger::TopologyChanged(
            "hot-add".to_string()
        )));
    }

    #[test]
    fn test_orphan_priority_slot_cleanup_clears_and_frees() {
        let dir = std::env::temp_dir().join(format!(
            "nova_rebal_orphan_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let bs = 65_536usize;
        let p0 = dir.join("b0.dat");
        let bench = Some(nova_cache_core::l2_pool::DeviceBench {
            seq_read_mbps: 450.0,
            seq_write_mbps: 400.0,
            rand_read_latency_us: 250.0,
        });
        let pool = nova_cache_core::l2_pool::L2Pool::new_from_specs_with_bench(
            &[(0, 1, p0, (bs * 4) as u64, bench)],
            bs,
        )
        .unwrap();
        let s0 = pool.allocate_on(0).unwrap();
        let s1 = pool.allocate_on(0).unwrap();
        let bid = 0x1234u64;
        let l2_priority = nova_cache_core::l2_priority::L2PriorityHeap::new(4);
        l2_priority.insert_with_score_on(0, s0.slot, bid, 20);
        l2_priority.insert_with_score_on(0, s1.slot, bid, 20);
        assert_eq!(l2_priority.top_blocks_on(0, 10).len(), 2);

        let l2_index_map: dashmap::DashMap<u64, crate::orchestrator::L2ResidentEntry, rustc_hash::FxBuildHasher> =
            dashmap::DashMap::with_hasher(rustc_hash::FxBuildHasher);
        l2_index_map.insert(
            bid,
            crate::orchestrator::L2ResidentEntry {
                slot: s1.clone(),
                volume_id: 3,
                offset: 0,
                file_object: 0xAA,
            },
        );
        // Simulate cleanup logic: s0 is orphaned (bid now points to s1)
        let owner_matches = l2_index_map
            .get(&bid)
            .map(|e| (e.slot.backend as u8, e.slot.slot))
            == Some((0, s0.slot));
        assert!(!owner_matches);
        l2_priority.clear_slot_on(0, s0.slot);
        let owned_by_other = l2_index_map
            .iter()
            .any(|e| e.slot.backend == 0 && e.slot.slot == s0.slot);
        assert!(!owned_by_other);
        pool.free(&s0);
        assert_eq!(l2_priority.top_blocks_on(0, 10).len(), 1);
        assert_eq!(l2_priority.top_blocks_on(0, 10)[0].0, s1.slot);
        assert_eq!(pool.backend_slot_counts(0).unwrap().0, 3);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
