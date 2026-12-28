use std::sync::Arc;
use tracing::{error, info, warn};

use nova_cache_core::l2_placement::{BackendTierRole, PlacementClass};
use nova_cache_core::l2_pool::L2Slot;

#[derive(Debug)]
pub struct L2WriteJob {
    pub block_id: u64,
    pub volume_id: u32,
    pub offset: u64,
    pub file_object: usize,
    pub slot: L2Slot,
    pub data: Arc<Vec<u8>>,
    pub is_sequential: bool,
    pub initial_score: u32,
    pub retried: bool,
    pub expected_block_gen: u64,
    pub expected_file_gen: u64,
}

fn ensure_l1_backup(state: &Arc<crate::orchestrator::ServiceStateShared>, job: &L2WriteJob) {
    let _cg = state.coherency_lock(job.block_id);
    if state.snapshot_gen(job.block_id, job.volume_id, job.file_object as u64)
        != (job.expected_block_gen, job.expected_file_gen)
    {
        return;
    }
    let _ = state.shared_ring.read().insert_l1_cache(
        job.volume_id,
        job.offset,
        job.data.as_slice(),
        job.file_object,
    );
}

fn process_job(
    job: L2WriteJob,
    state: &Arc<crate::orchestrator::ServiceStateShared>,
    is_drain: bool,
) {
    let gen_ok = state.snapshot_gen(job.block_id, job.volume_id, job.file_object as u64)
        == (job.expected_block_gen, job.expected_file_gen);
    if !gen_ok
        || state.cancelled_l2_writes.remove(&job.block_id).is_some()
        || !state.block_metadata_map.contains_key(&job.block_id)
    {
        state.cancelled_l2_writes.remove(&job.block_id);
        state.l2_comp_len_map.remove(&job.block_id);
        state.l2_pool.read().free(&job.slot);
        state.l2_priority.clear_slot_on(job.slot.backend, job.slot.slot);
        state.inflight_l2_blocks.remove(&job.block_id);
        state.pending_l2_writes.remove(&job.block_id);
        return;
    }

    let backend_id = job.slot.backend as u8;
    let (pool_healthy, block_size, is_overflow, failover_slot) = {
        let pool = state.l2_pool.read();
        let healthy = pool.is_backend_healthy(backend_id);
        let bs = pool.block_size().max(1);
        let overflow = pool.placement_plan().role_of(backend_id) == BackendTierRole::ColdOverflow;
        let retry_slot = if !healthy && !is_drain && !job.retried {
            let chunk_idx = job.offset / bs as u64;
            let class = if job.is_sequential {
                PlacementClass::ParallelStripe
            } else {
                PlacementClass::LatencyCritical
            };
            pool.allocate_placed(job.file_object as u64, chunk_idx, class)
        } else {
            None
        };
        if !healthy {
            state.l2_priority.clear_slot_on(job.slot.backend, job.slot.slot);
            pool.free(&job.slot);
        }
        (healthy, bs, overflow, retry_slot)
    };

    if !pool_healthy {
        ensure_l1_backup(state, &job);
        if let Some(new_slot) = failover_slot {
            let block_id = job.block_id;
            let retry_job = L2WriteJob {
                slot: new_slot.clone(),
                retried: true,
                ..job
            };
            if state.l2_writer_tx.send(retry_job).is_err() {
                state.l2_pool.read().free(&new_slot);
                state.inflight_l2_blocks.remove(&block_id);
                state.pending_l2_writes.remove(&block_id);
            }
            return;
        }
        state.inflight_l2_blocks.remove(&job.block_id);
        state.pending_l2_writes.remove(&job.block_id);
        return;
    }

    let mut slot = job.slot.clone();
    let is_full_block = job.data.len() == block_size;
    let file_key = (job.volume_id, job.file_object as u64);
    let allow_compress = if is_full_block {
        let fail_limit: u8 = if is_overflow { 8 } else { 2 };
        let streak = state
            .lz4_fail_streaks
            .get(&file_key)
            .map(|v| *v.value())
            .unwrap_or(0);
        let allow = job.file_object == 0 || streak < fail_limit;
        if allow {
            state
                .lz4_attempted
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        } else {
            state
                .lz4_skipped_incompressible
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        allow
    } else {
        false
    };
    let write_res =
        state
            .l2_pool
            .read()
            .write_with_crc(&mut slot, job.data.as_slice(), allow_compress);

    match write_res {
        Ok((did_comp, data_crc)) => {
            if is_full_block && job.file_object != 0 {
                if did_comp {
                    state.lz4_fail_streaks.remove(&file_key);
                } else if allow_compress {
                    if state.lz4_fail_streaks.len() >= 8192
                        && !state.lz4_fail_streaks.contains_key(&file_key)
                    {
                        let keys: Vec<(u32, u64)> = state
                            .lz4_fail_streaks
                            .iter()
                            .take(4096)
                            .map(|e| *e.key())
                            .collect();
                        for k in keys {
                            state.lz4_fail_streaks.remove(&k);
                        }
                    }
                    state
                        .lz4_fail_streaks
                        .entry(file_key)
                        .and_modify(|c| *c = c.saturating_add(1))
                        .or_insert(1);
                }
            }
            let still_valid = {
                let _cg = state.coherency_lock(job.block_id);
                let gen_match =
                    state.snapshot_gen(job.block_id, job.volume_id, job.file_object as u64)
                        == (job.expected_block_gen, job.expected_file_gen);
                let cancelled = state.cancelled_l2_writes.remove(&job.block_id).is_some();
                let meta_ok = state.block_metadata_map.contains_key(&job.block_id);
                if gen_match && !cancelled && meta_ok {
                    state
                        .stats
                        .l2_block_count
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if did_comp && slot.comp_len > 0 {
                        state.l2_comp_len_map.insert(job.block_id, slot.comp_len);
                        let saved = (job.data.len() as u64)
                            .saturating_sub((slot.comp_len as u64 + 4095) & !4095);
                        state
                            .stats
                            .l2_compressed_blocks
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        state
                            .stats
                            .l2_bytes_saved
                            .fetch_add(saved, std::sync::atomic::Ordering::Relaxed);
                    } else {
                        state.l2_comp_len_map.remove(&job.block_id);
                    }

                    if let Some(wal) = state.l2_meta_wals.get(&backend_id).map(|v| v.value().clone())
                    {
                        let _ = wal.append_put(
                            slot.slot,
                            slot.comp_len,
                            job.volume_id,
                            job.block_id,
                            job.offset,
                            job.file_object as u64,
                            data_crc,
                            slot.valid_len,
                        );
                    }

                    state.register_l2_resident(
                        job.block_id,
                        crate::orchestrator::L2ResidentEntry {
                            slot: slot.clone(),
                            volume_id: job.volume_id,
                            offset: job.offset,
                            file_object: job.file_object as u64,
                        },
                    );
                    state.l2_priority.insert_baleen_vol_on(
                        slot.backend,
                        slot.slot,
                        job.block_id,
                        job.volume_id,
                        job.file_object as u64,
                        job.initial_score,
                        job.is_sequential,
                    );
                    let same_byte = nova_cache_driver_comm::shared_mem::detect_uniform_byte(
                        job.data.as_slice(),
                    );
                    state.shared_ring.read().insert_l2_cache_entry_full(
                        job.volume_id,
                        job.offset,
                        job.file_object,
                        backend_id,
                        slot.slot,
                        slot.comp_len,
                        slot.valid_len,
                        true,
                        same_byte,
                    );
                    true
                } else {
                    false
                }
            };
            if !still_valid {
                state.l2_comp_len_map.remove(&job.block_id);
                state.l2_pool.read().free(&slot);
                state.l2_priority.clear_slot_on(slot.backend, slot.slot);
            }
            state.failed_l2_writes.remove(&job.block_id);
            state.inflight_l2_blocks.remove(&job.block_id);
            state.pending_l2_writes.remove(&job.block_id);
        }
        Err(e) => {
            error!(
                "L2 writer: write failed for block 0x{:016X} backend={} slot={}: {:?}",
                job.block_id, backend_id, slot.slot, e
            );
            state.remove_l2_resident(job.block_id);
            state.l2_comp_len_map.remove(&job.block_id);
            state.l2_priority.clear_slot_on(slot.backend, slot.slot);
            ensure_l1_backup(state, &job);
            state.handle_backend_fault(backend_id, "L2 write I/O error");

            if !is_drain && !job.retried {
                let pool = state.l2_pool.read();
                let chunk_idx = job.offset / pool.block_size().max(1) as u64;
                let class = if job.is_sequential {
                    PlacementClass::ParallelStripe
                } else {
                    PlacementClass::LatencyCritical
                };
                if let Some(new_slot) =
                    pool.allocate_placed(job.file_object as u64, chunk_idx, class)
                {
                    drop(pool);
                    warn!(
                        "L2 writer: failing over block 0x{:016X} from backend {} to backend {}",
                        job.block_id, backend_id, new_slot.backend
                    );
                    let block_id = job.block_id;
                    let retry_job = L2WriteJob {
                        slot: new_slot.clone(),
                        retried: true,
                        ..job
                    };
                    if state.l2_writer_tx.send(retry_job).is_err() {
                        state.l2_pool.read().free(&new_slot);
                        state.failed_l2_writes.insert(block_id);
                        state.inflight_l2_blocks.remove(&block_id);
                        state.pending_l2_writes.remove(&block_id);
                    }
                    return;
                }
            }
            state.failed_l2_writes.insert(job.block_id);
            state.inflight_l2_blocks.remove(&job.block_id);
            state.pending_l2_writes.remove(&job.block_id);
        }
    }
}

fn finish_write_success(
    job: L2WriteJob,
    slot: L2Slot,
    did_comp: bool,
    data_crc: u32,
    is_full_block: bool,
    allow_compress: bool,
    backend_id: u8,
    state: &Arc<crate::orchestrator::ServiceStateShared>,
) {
    let file_key = (job.volume_id, job.file_object as u64);
    if is_full_block && job.file_object != 0 {
        if did_comp {
            state.lz4_fail_streaks.remove(&file_key);
        } else if allow_compress {
            if state.lz4_fail_streaks.len() >= 8192
                && !state.lz4_fail_streaks.contains_key(&file_key)
            {
                let keys: Vec<(u32, u64)> = state
                    .lz4_fail_streaks
                    .iter()
                    .take(4096)
                    .map(|e| *e.key())
                    .collect();
                for k in keys {
                    state.lz4_fail_streaks.remove(&k);
                }
            }
            state
                .lz4_fail_streaks
                .entry(file_key)
                .and_modify(|c| *c = c.saturating_add(1))
                .or_insert(1);
        }
    }
    let still_valid = {
        let _cg = state.coherency_lock(job.block_id);
        let gen_match = state.snapshot_gen(job.block_id, job.volume_id, job.file_object as u64)
            == (job.expected_block_gen, job.expected_file_gen);
        let cancelled = state.cancelled_l2_writes.remove(&job.block_id).is_some();
        let meta_ok = state.block_metadata_map.contains_key(&job.block_id);
        if gen_match && !cancelled && meta_ok {
            state
                .stats
                .l2_block_count
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if did_comp && slot.comp_len > 0 {
                state.l2_comp_len_map.insert(job.block_id, slot.comp_len);
                let saved = (job.data.len() as u64)
                    .saturating_sub((slot.comp_len as u64 + 4095) & !4095);
                state
                    .stats
                    .l2_compressed_blocks
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                state
                    .stats
                    .l2_bytes_saved
                    .fetch_add(saved, std::sync::atomic::Ordering::Relaxed);
            } else {
                state.l2_comp_len_map.remove(&job.block_id);
            }

            if let Some(wal) = state.l2_meta_wals.get(&backend_id).map(|v| v.value().clone()) {
                let _ = wal.append_put(
                    slot.slot,
                    slot.comp_len,
                    job.volume_id,
                    job.block_id,
                    job.offset,
                    job.file_object as u64,
                    data_crc,
                    slot.valid_len,
                );
            }

            state.register_l2_resident(
                job.block_id,
                crate::orchestrator::L2ResidentEntry {
                    slot: slot.clone(),
                    volume_id: job.volume_id,
                    offset: job.offset,
                    file_object: job.file_object as u64,
                },
            );
            state.l2_priority.insert_baleen_vol_on(
                slot.backend,
                slot.slot,
                job.block_id,
                job.volume_id,
                job.file_object as u64,
                job.initial_score,
                job.is_sequential,
            );
            let same_byte =
                nova_cache_driver_comm::shared_mem::detect_uniform_byte(job.data.as_slice());
            state.shared_ring.read().insert_l2_cache_entry_full(
                job.volume_id,
                job.offset,
                job.file_object,
                backend_id,
                slot.slot,
                slot.comp_len,
                slot.valid_len,
                true,
                same_byte,
            );
            true
        } else {
            false
        }
    };
    if !still_valid {
        state.l2_comp_len_map.remove(&job.block_id);
        state.l2_pool.read().free(&slot);
        state.l2_priority.clear_slot_on(slot.backend, slot.slot);
    }
    state.failed_l2_writes.remove(&job.block_id);
    state.inflight_l2_blocks.remove(&job.block_id);
    state.pending_l2_writes.remove(&job.block_id);
}

fn finish_write_error(
    job: L2WriteJob,
    slot: L2Slot,
    backend_id: u8,
    err_msg: String,
    is_drain: bool,
    state: &Arc<crate::orchestrator::ServiceStateShared>,
) {
    error!(
        "L2 writer: write failed for block 0x{:016X} backend={} slot={}: {:?}",
        job.block_id, backend_id, slot.slot, err_msg
    );
    state.remove_l2_resident(job.block_id);
    state.l2_comp_len_map.remove(&job.block_id);
    state.l2_priority.clear_slot_on(slot.backend, slot.slot);
    ensure_l1_backup(state, &job);
    state.handle_backend_fault(backend_id, "L2 write I/O error");

    if !is_drain && !job.retried {
        let pool = state.l2_pool.read();
        let chunk_idx = job.offset / pool.block_size().max(1) as u64;
        let class = if job.is_sequential {
            PlacementClass::ParallelStripe
        } else {
            PlacementClass::LatencyCritical
        };
        if let Some(new_slot) = pool.allocate_placed(job.file_object as u64, chunk_idx, class) {
            drop(pool);
            warn!(
                "L2 writer: failing over block 0x{:016X} from backend {} to backend {}",
                job.block_id, backend_id, new_slot.backend
            );
            let block_id = job.block_id;
            let retry_job = L2WriteJob {
                slot: new_slot.clone(),
                retried: true,
                ..job
            };
            if state.l2_writer_tx.send(retry_job).is_err() {
                state.l2_pool.read().free(&new_slot);
                state.failed_l2_writes.insert(block_id);
                state.inflight_l2_blocks.remove(&block_id);
                state.pending_l2_writes.remove(&block_id);
            }
            return;
        }
    }
    state.failed_l2_writes.insert(job.block_id);
    state.inflight_l2_blocks.remove(&job.block_id);
    state.pending_l2_writes.remove(&job.block_id);
}

fn process_job_batch(
    jobs: Vec<L2WriteJob>,
    state: &Arc<crate::orchestrator::ServiceStateShared>,
    is_drain: bool,
) {
    struct ReadyJob {
        job: L2WriteJob,
        backend_id: u8,
        is_full_block: bool,
        allow_compress: bool,
    }
    let mut ready = Vec::with_capacity(jobs.len());
    for job in jobs {
        let gen_ok = state.snapshot_gen(job.block_id, job.volume_id, job.file_object as u64)
            == (job.expected_block_gen, job.expected_file_gen);
        if !gen_ok
            || state.cancelled_l2_writes.remove(&job.block_id).is_some()
            || !state.block_metadata_map.contains_key(&job.block_id)
        {
            state.cancelled_l2_writes.remove(&job.block_id);
            state.l2_comp_len_map.remove(&job.block_id);
            state.l2_pool.read().free(&job.slot);
            state.l2_priority.clear_slot_on(job.slot.backend, job.slot.slot);
            state.inflight_l2_blocks.remove(&job.block_id);
            state.pending_l2_writes.remove(&job.block_id);
            continue;
        }

        let backend_id = job.slot.backend as u8;
        let (pool_healthy, block_size, is_overflow, failover_slot) = {
            let pool = state.l2_pool.read();
            let healthy = pool.is_backend_healthy(backend_id);
            let bs = pool.block_size().max(1);
            let overflow =
                pool.placement_plan().role_of(backend_id) == BackendTierRole::ColdOverflow;
            let retry_slot = if !healthy && !is_drain && !job.retried {
                let chunk_idx = job.offset / bs as u64;
                let class = if job.is_sequential {
                    PlacementClass::ParallelStripe
                } else {
                    PlacementClass::LatencyCritical
                };
                pool.allocate_placed(job.file_object as u64, chunk_idx, class)
            } else {
                None
            };
            if !healthy {
                state.l2_priority.clear_slot_on(job.slot.backend, job.slot.slot);
                pool.free(&job.slot);
            }
            (healthy, bs, overflow, retry_slot)
        };
        if !pool_healthy {
            ensure_l1_backup(state, &job);
            if let Some(new_slot) = failover_slot {
                let block_id = job.block_id;
                let retry_job = L2WriteJob {
                    slot: new_slot.clone(),
                    retried: true,
                    ..job
                };
                if state.l2_writer_tx.send(retry_job).is_err() {
                    state.l2_pool.read().free(&new_slot);
                    state.inflight_l2_blocks.remove(&block_id);
                    state.pending_l2_writes.remove(&block_id);
                }
            } else {
                state.inflight_l2_blocks.remove(&job.block_id);
                state.pending_l2_writes.remove(&job.block_id);
            }
            continue;
        }

        let is_full_block = job.data.len() == block_size;
        let file_key = (job.volume_id, job.file_object as u64);
        let allow_compress = if is_full_block {
            let fail_limit: u8 = if is_overflow { 8 } else { 2 };
            let streak = state
                .lz4_fail_streaks
                .get(&file_key)
                .map(|v| *v.value())
                .unwrap_or(0);
            let allow = job.file_object == 0 || streak < fail_limit;
            if allow {
                state
                    .lz4_attempted
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            } else {
                state
                    .lz4_skipped_incompressible
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            allow
        } else {
            false
        };
        ready.push(ReadyJob {
            job,
            backend_id,
            is_full_block,
            allow_compress,
        });
    }

    if ready.is_empty() {
        return;
    }

    let mut batch_args: Vec<(L2Slot, &[u8], bool)> = ready
        .iter()
        .map(|r| (r.job.slot.clone(), r.job.data.as_slice(), r.allow_compress))
        .collect();
    let results = state.l2_pool.read().write_batch_with_crc(&mut batch_args);
    let updated_slots: Vec<L2Slot> = batch_args.into_iter().map(|(slot, _, _)| slot).collect();

    for ((r, slot), res) in ready
        .into_iter()
        .zip(updated_slots.into_iter())
        .zip(results.into_iter())
    {
        match res {
            Ok((did_comp, data_crc)) => finish_write_success(
                r.job,
                slot,
                did_comp,
                data_crc,
                r.is_full_block,
                r.allow_compress,
                r.backend_id,
                state,
            ),
            Err(e) => finish_write_error(r.job, slot, r.backend_id, e, is_drain, state),
        }
    }
}

pub fn start_l2_writers(
    rx: crossbeam::channel::Receiver<L2WriteJob>,
    shutdown_rx: crossbeam::channel::Receiver<()>,
    state: Arc<crate::orchestrator::ServiceStateShared>,
    worker_count: usize,
) -> Vec<std::thread::JoinHandle<()>> {
    let count = worker_count.clamp(1, 4);
    let mut handles = Vec::with_capacity(count);
    for id in 0..count {
        let rx_clone = rx.clone();
        let sd_clone = shutdown_rx.clone();
        let state_clone = state.clone();
        let h = std::thread::Builder::new()
            .name(format!("nova-l2-writer-{}", id))
            .spawn(move || {
                crate::orchestrator::set_thread_below_normal_priority();
                info!("L2 writer {} started", id);
                let mut batch = Vec::with_capacity(16);

                loop {
                    crossbeam::select! {
                        recv(rx_clone) -> msg => match msg {
                            Ok(job) => {
                                batch.push(job);
                                while batch.len() < 16 {
                                    match rx_clone.try_recv() {
                                        Ok(more) => batch.push(more),
                                        Err(_) => break,
                                    }
                                }
                                if batch.len() == 1 {
                                    process_job(batch.pop().unwrap(), &state_clone, false);
                                } else {
                                    let jobs = std::mem::take(&mut batch);
                                    process_job_batch(jobs, &state_clone, false);
                                }
                            }
                            Err(_) => break,
                        },
                        recv(sd_clone) -> _ => break,
                    }
                }

                if id == 0 {
                    info!("L2 writer 0 draining remaining {} jobs", rx_clone.len());
                }
                while let Ok(job) = rx_clone.try_recv() {
                    batch.push(job);
                    if batch.len() >= 16 {
                        let jobs = std::mem::take(&mut batch);
                        process_job_batch(jobs, &state_clone, true);
                    }
                }
                if !batch.is_empty() {
                    if batch.len() == 1 {
                        process_job(batch.pop().unwrap(), &state_clone, true);
                    } else {
                        process_job_batch(batch, &state_clone, true);
                    }
                }

                info!("L2 writer {} exiting", id);
            })
            .expect("Failed to spawn L2 writer thread");
        handles.push(h);
    }
    handles
}
