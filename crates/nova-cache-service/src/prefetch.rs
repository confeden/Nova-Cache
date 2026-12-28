use crossbeam::channel::Receiver;
use dashmap::DashSet;
use std::alloc::{alloc, dealloc, Layout};
use std::sync::Arc;
use tracing::info;

#[cfg(windows)]
use windows::core::PCWSTR;
#[cfg(windows)]
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
#[cfg(windows)]
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FileIdType, GetFileSizeEx, GetFinalPathNameByHandleW, OpenFileById, ReadFile,
    SetFilePointerEx, FILE_BEGIN, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_NO_BUFFERING,
    FILE_FLAG_RANDOM_ACCESS, FILE_GENERIC_READ, FILE_ID_DESCRIPTOR, FILE_ID_DESCRIPTOR_0,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GETFINALPATHNAMEBYHANDLE_FLAGS, OPEN_EXISTING,
};

use crate::orchestrator::SlotLocation;
use nova_cache_driver_comm::shared_mem::IoClass;

#[derive(Debug, Clone, Copy)]
pub struct BlockMetadata {
    pub volume_id: u32,
    pub offset: u64,
    pub file_object: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PrefetchSource {
    Markov,
    Leap,
    BundleHead,
    SubblockFill,
    TraceReplay,
    PagingWarm,
}

/// Maximum entries for the unopenable-file negative cache.
const UNOPENABLE_MAX_ENTRIES: usize = 4096;
/// Maximum queue age before a speculative HDD prefetch job is dropped as stale.
const STALE_HDD_JOB_MS: u64 = 150;
/// Maximum queue age before a data-mapped PagingWarm hint is dropped (keeps reads inside DataSectionObject RAM).
const STALE_PAGING_WARM_RAM_MS: u64 = 350;
/// Maximum queue age before a SystemCode (SEC_IMAGE) PagingWarm hint is dropped.
const STALE_PAGING_WARM_HDD_MS: u64 = 1000;
/// Per-volume cooldown deadline (monotonic ms) triggered when a cached PagingWarm read unexpectedly hits disk (>= 5 ms).
static PAGING_WARM_DISK_COOLDOWN_UNTIL: [std::sync::atomic::AtomicU64; 26] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 26];

/// Exponential backoff TTL for persistently unopenable files (1m -> 5m -> 15m -> 30m).
fn unopenable_ttl_ms(fail_count: u32) -> u64 {
    match fail_count {
        0 | 1 => 60_000,
        2 => 300_000,
        3 => 900_000,
        _ => 1_800_000,
    }
}

pub(crate) fn is_file_unopenable(
    state: &crate::orchestrator::ServiceStateShared,
    volume_id: u32,
    file_object: u64,
    now_ms: u64,
) -> bool {
    if file_object == 0 {
        return true;
    }
    if let Some(entry) = state.unopenable_files.get(&(volume_id, file_object)) {
        let (marked_at, fail_count) = *entry.value();
        if now_ms.saturating_sub(marked_at) < unopenable_ttl_ms(fail_count) {
            return true;
        }
        // Keep entry on expiry so repeated failures escalate backoff instead of resetting to 1.
    }
    false
}

pub(crate) fn mark_file_unopenable(
    state: &crate::orchestrator::ServiceStateShared,
    volume_id: u32,
    file_object: u64,
    now_ms: u64,
) {
    if file_object == 0 {
        return;
    }
    if state.unopenable_files.len() >= UNOPENABLE_MAX_ENTRIES
        && !state.unopenable_files.contains_key(&(volume_id, file_object))
    {
        let keys: Vec<(u32, u64)> = state
            .unopenable_files
            .iter()
            .take(UNOPENABLE_MAX_ENTRIES / 2)
            .map(|e| *e.key())
            .collect();
        for k in keys {
            state.unopenable_files.remove(&k);
        }
    }
    state
        .unopenable_files
        .entry((volume_id, file_object))
        .and_modify(|(marked_at, fail_count)| {
            *marked_at = now_ms;
            *fail_count = fail_count.saturating_add(1);
        })
        .or_insert((now_ms, 1));
}

fn job_block_ids(
    job: &PrefetchJob,
    block_size: usize,
    count: usize,
    stride: i64,
    out: &mut [(u64, u64); COALESCE_MAX_BLOCKS],
) -> usize {
    let bs = block_size as u64;
    let base_off = job.offset - (job.offset % bs);
    let mut n = 0usize;
    let limit = count.min(COALESCE_MAX_BLOCKS);
    for k in 0..limit {
        let off_i128 = base_off as i128 + (k as i128) * (stride as i128);
        if off_i128 < 0 || off_i128 > u64::MAX as i128 {
            break;
        }
        let raw_off = off_i128 as u64;
        let blk_off = raw_off - (raw_off % bs);
        let bid = crate::orchestrator::make_block_id(job.volume_id, blk_off, job.file_object);
        out[n] = (blk_off, bid);
        n += 1;
    }
    n
}

fn cancel_inflight_all(state: &crate::orchestrator::ServiceStateShared, items: &[(u64, u64)]) {
    for &(_, bid) in items {
        state.prefetch_telemetry.cancel_inflight(bid);
    }
}

#[derive(Debug, Clone)]
pub struct PrefetchJob {
    pub block_id: u64,
    pub volume_id: u32,
    pub offset: u64,
    pub file_object: u64,
    /// Number of blocks to prefetch starting at `offset` (default 1, capped to COALESCE_MAX_BLOCKS).
    pub count: u32,
    /// Signed byte stride between consecutive blocks in this job (default `block_size as i64`).
    pub stride_bytes: i64,
    /// File I/O class (used when `admit_to_l2` is true for sub-block full-block fills).
    pub io_class: IoClass,
    /// When true (unaligned sub-block fill), admit fetched full 64 KB blocks to L2 SSD.
    pub admit_to_l2: bool,
    /// Originating prefetch subsystem (used for read-only telemetry).
    pub source: PrefetchSource,
    /// True when kernel confirmed `FileObject->SectionObjectPointer->DataSectionObject != NULL`
    /// on a `PagingWarm` hint (safe to copy from RAM via `FILE_FLAG_RANDOM_ACCESS`).
    pub has_data_section: bool,
    /// Monotonic ms timestamp when the job was enqueued (used for lead-time telemetry).
    pub enqueued_ms: u64,
}

/// Maximum number of contiguous or strided blocks to fetch per `OpenFileById` job.
pub const COALESCE_MAX_BLOCKS: usize = 8;

/// Required buffer alignment for Win32 `FILE_FLAG_NO_BUFFERING`.
const NO_BUFFERING_ALIGN: usize = 4096;

/// Blocks that have been prefetched but not yet consumed by the application.
pub type PrefetchedSet = Arc<DashSet<u64>>;

pub fn new_prefetched_set() -> PrefetchedSet {
    Arc::new(DashSet::new())
}

/// RAII wrapper for a Win32 `HANDLE`.
#[cfg(windows)]
struct OwnedHandle(HANDLE);

#[cfg(windows)]
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// 4 KB-aligned heap buffer suitable for `FILE_FLAG_NO_BUFFERING` reads.
struct AlignedBuffer {
    ptr: *mut u8,
    layout: Layout,
    len: usize,
}

impl AlignedBuffer {
    fn new(size: usize) -> Option<Self> {
        let alloc_size = size.max(NO_BUFFERING_ALIGN);
        let rounded = (alloc_size + NO_BUFFERING_ALIGN - 1) & !(NO_BUFFERING_ALIGN - 1);
        let layout = Layout::from_size_align(rounded, NO_BUFFERING_ALIGN).ok()?;
        let ptr = unsafe { alloc(layout) };
        if ptr.is_null() {
            return None;
        }
        Some(Self {
            ptr,
            layout,
            len: rounded,
        })
    }

    fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl Drop for AlignedBuffer {
    fn drop(&mut self) {
        unsafe {
            dealloc(self.ptr, self.layout);
        }
    }
}

#[cfg(windows)]
fn get_volume_root_handle(volume_id: u32) -> Option<HANDLE> {
    use std::sync::atomic::{AtomicIsize, Ordering};
    if volume_id >= 26 {
        return None;
    }
    static CACHE: [AtomicIsize; 26] = [const { AtomicIsize::new(0) }; 26];
    let slot = &CACHE[volume_id as usize];
    let existing = slot.load(Ordering::Acquire);
    if existing != 0 {
        return Some(HANDLE(existing as *mut std::ffi::c_void));
    }

    let drive_char = (volume_id as u8 + b'A') as char;
    let vol_path = format!("\\\\.\\{}:\\\0", drive_char);
    let wide: Vec<u16> = vol_path.encode_utf16().collect();

    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    }
    .ok()?;

    if handle.is_invalid() || handle == INVALID_HANDLE_VALUE {
        return None;
    }

    match slot.compare_exchange(0, handle.0 as isize, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => Some(handle),
        Err(prev) => {
            unsafe {
                let _ = CloseHandle(handle);
            }
            Some(HANDLE(prev as *mut std::ffi::c_void))
        }
    }
}

#[cfg(windows)]
fn open_handle_by_id(volume_id: u32, file_id: u64) -> Option<OwnedHandle> {
    if file_id == 0 {
        return None;
    }
    let vol_handle = get_volume_root_handle(volume_id)?;
    let desc = FILE_ID_DESCRIPTOR {
        dwSize: std::mem::size_of::<FILE_ID_DESCRIPTOR>() as u32,
        Type: FileIdType,
        Anonymous: FILE_ID_DESCRIPTOR_0 {
            FileId: file_id as i64,
        },
    };
    let handle = unsafe {
        OpenFileById(
            vol_handle,
            &desc,
            FILE_GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            FILE_FLAG_NO_BUFFERING,
        )
    }
    .ok()?;

    if handle.is_invalid() || handle == INVALID_HANDLE_VALUE {
        return None;
    }
    Some(OwnedHandle(handle))
}

#[cfg(windows)]
fn open_handle_by_id_cached(volume_id: u32, file_id: u64) -> Option<OwnedHandle> {
    if file_id == 0 {
        return None;
    }
    let vol_handle = get_volume_root_handle(volume_id)?;
    let desc = FILE_ID_DESCRIPTOR {
        dwSize: std::mem::size_of::<FILE_ID_DESCRIPTOR>() as u32,
        Type: FileIdType,
        Anonymous: FILE_ID_DESCRIPTOR_0 {
            FileId: file_id as i64,
        },
    };
    let handle = unsafe {
        OpenFileById(
            vol_handle,
            &desc,
            FILE_GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            FILE_FLAG_RANDOM_ACCESS,
        )
    }
    .ok()?;

    if handle.is_invalid() || handle == INVALID_HANDLE_VALUE {
        return None;
    }
    Some(OwnedHandle(handle))
}

#[cfg(windows)]
fn read_unbuffered_at(handle: HANDLE, offset: u64, buf: &mut [u8], read_len: usize) -> Option<usize> {
    let aligned_len = read_len.min(buf.len());
    unsafe {
        SetFilePointerEx(handle, offset as i64, None, FILE_BEGIN).ok()?;
        let mut bytes_read: u32 = 0;
        ReadFile(handle, Some(&mut buf[..aligned_len]), Some(&mut bytes_read), None).ok()?;
        Some(bytes_read as usize)
    }
}

#[cfg(all(windows, test))]
pub fn open_file_by_id_and_read(
    volume_id: u32,
    file_id: u64,
    offset: u64,
    len: usize,
) -> Option<Vec<u8>> {
    let file = open_handle_by_id(volume_id, file_id)?;
    let mut file_size: i64 = 0;
    unsafe {
        GetFileSizeEx(file.0, &mut file_size).ok()?;
    }
    if file_size <= 0 || offset >= file_size as u64 {
        return None;
    }
    let mut buf = AlignedBuffer::new(len)?;
    let max_len = buf.len;
    let n = read_unbuffered_at(file.0, offset, buf.as_mut_slice(), max_len)?;
    let clamped = n.min(len).min((file_size as u64 - offset) as usize);
    Some(buf.as_slice()[..clamped].to_vec())
}

/// Resolve an NTFS file ID to its Win32 path (best-effort, background threads only).
/// Uses `FILE_READ_ATTRIBUTES` with full sharing so locked game/browser files succeed.
#[cfg(windows)]
pub(crate) fn resolve_file_path_by_id(volume_id: u32, file_id: u64) -> Option<String> {
    if file_id == 0 {
        return None;
    }
    let vol_handle = get_volume_root_handle(volume_id)?;
    let desc = FILE_ID_DESCRIPTOR {
        dwSize: std::mem::size_of::<FILE_ID_DESCRIPTOR>() as u32,
        Type: FileIdType,
        Anonymous: FILE_ID_DESCRIPTOR_0 {
            FileId: file_id as i64,
        },
    };
    let handle = unsafe {
        OpenFileById(
            vol_handle,
            &desc,
            FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            Default::default(),
        )
    }
    .ok()?;
    if handle.is_invalid() || handle == INVALID_HANDLE_VALUE {
        return None;
    }
    let owned = OwnedHandle(handle);

    let mut buf = vec![0u16; 512];
    let len = unsafe {
        GetFinalPathNameByHandleW(owned.0, &mut buf, GETFINALPATHNAMEBYHANDLE_FLAGS(0))
    };
    if len == 0 {
        return None;
    }
    if (len as usize) >= buf.len() {
        buf.resize(len as usize + 1, 0);
        let len2 = unsafe {
            GetFinalPathNameByHandleW(owned.0, &mut buf, GETFINALPATHNAMEBYHANDLE_FLAGS(0))
        };
        if len2 == 0 || (len2 as usize) >= buf.len() {
            return None;
        }
        let s = String::from_utf16_lossy(&buf[..len2 as usize]);
        return Some(s.strip_prefix(r"\\?\").unwrap_or(&s).to_string());
    }
    let s = String::from_utf16_lossy(&buf[..len as usize]);
    Some(s.strip_prefix(r"\\?\").unwrap_or(&s).to_string())
}

#[cfg(not(windows))]
pub(crate) fn resolve_file_path_by_id(_volume_id: u32, _file_id: u64) -> Option<String> {
    None
}

/// Check if this block was prefetched. If so, report effectiveness and remove from tracking.
pub fn check_prefetch_effectiveness(
    block_id: u64,
    prefetched: &PrefetchedSet,
    stats: &nova_cache_core::stats::CacheStats,
    prefetch_engine: &Arc<parking_lot::Mutex<nova_cache_monitor::prefetch::PrefetchEngine>>,
    telemetry: &crate::prefetch_telemetry::PrefetchTelemetry,
) {
    telemetry.record_foreground_read_hit(block_id, crate::orchestrator::monotonic_ms());
    if prefetched.remove(&block_id).is_some() {
        stats
            .prefetch_useful
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some(mut engine) = prefetch_engine.try_lock() {
            engine.report_useful();
        }
    }
}

fn is_block_in_l1(state: &crate::orchestrator::ServiceStateShared, block_id: u64) -> bool {
    let cache = state.arc_cache.read().clone();
    if let Some(cached) = cache.peek(&block_id) {
        matches!(cached.slot, SlotLocation::Pool(_))
    } else {
        false
    }
}

fn record_prefetched_block(
    state: &Arc<crate::orchestrator::ServiceStateShared>,
    block_id: u64,
    volume_id: u32,
    offset: u64,
    file_object: u64,
    data: &[u8],
    l2_persistent: Option<nova_cache_core::l2_pool::L2Slot>,
    io_class: IoClass,
    admit_to_l2: bool,
    is_speculative: bool,
    block_size: usize,
    expected_bg: u64,
    expected_fg: u64,
) -> bool {
    let _cg = state.coherency_lock(block_id);
    if state.snapshot_gen(block_id, volume_id, file_object) != (expected_bg, expected_fg) {
        return false;
    }
    state.block_metadata_map.insert(
        block_id,
        BlockMetadata {
            volume_id,
            offset,
            file_object,
        },
    );
    state.register_file_block(volume_id, file_object, block_id);
    if is_speculative {
        state.prefetched_blocks.insert(block_id);
    }

    let mut l2_slot_opt = l2_persistent;
    let is_aligned_valid_chunk =
        !data.is_empty() && data.len() <= block_size && offset % (block_size as u64) == 0;
    if admit_to_l2 && is_aligned_valid_chunk {
        if let Some(ref existing) = l2_slot_opt {
            if existing.effective_len(block_size) < data.len() {
                if let Some(old_entry) = state.remove_l2_resident(block_id) {
                    // Golden invariant: invalidate kernel L2 dir + priority + WAL BEFORE freeing slot.
                    state.shared_ring.read().insert_l2_cache_entry(
                        old_entry.volume_id,
                        old_entry.offset,
                        old_entry.file_object as usize,
                        old_entry.slot.backend as u8,
                        old_entry.slot.slot,
                        0,
                        false,
                    );
                    state
                        .l2_priority
                        .clear_slot_on(old_entry.slot.backend, old_entry.slot.slot);
                    state.l2_comp_len_map.remove(&block_id);
                    if let Some(wal) = state
                        .l2_meta_wals
                        .get(&(old_entry.slot.backend as u8))
                        .map(|v| v.value().clone())
                    {
                        let _ = wal.append_delete(old_entry.slot.slot, block_id);
                    }
                    state.l2_pool.read().free(&old_entry.slot);
                    state
                        .stats
                        .l2_block_count
                        .fetch_update(
                            std::sync::atomic::Ordering::Relaxed,
                            std::sync::atomic::Ordering::Relaxed,
                            |v| Some(v.saturating_sub(1)),
                        )
                        .ok();
                }
                l2_slot_opt = None;
            }
        }
    }
    if admit_to_l2
        && l2_slot_opt.is_none()
        && is_aligned_valid_chunk
        && !state.pending_l2_writes.contains(&block_id)
        && state.l2_pool.read().is_healthy()
    {
        let cache_seq = state.config.read().cache.l2.cache_sequential;
        let vol_prof = state.volume_stats.volume_intensity_profile(volume_id);
        let l2_total = state.l2_pool.read().total_slots().max(1) as f64;
        let l2_used = state
            .stats
            .l2_block_count
            .load(std::sync::atomic::Ordering::Relaxed) as f64;
        let l2_util_pct = (l2_used / l2_total) * 100.0;
        let (should_admit, initial_score) = crate::orchestrator::decide_l2_admission_with_util(
            io_class,
            false,
            cache_seq,
            false,
            &state.tinylfu,
            block_id,
            vol_prof.l2_score_delta,
            vol_prof.suppress_seq_normal,
            l2_util_pct,
        );
        if should_admit {
            let placement_class = match io_class {
                IoClass::GameAndShader => nova_cache_core::l2_placement::PlacementClass::ParallelStripe,
                IoClass::BypassL2 => nova_cache_core::l2_placement::PlacementClass::ColdOverflow,
                _ => nova_cache_core::l2_placement::PlacementClass::LatencyCritical,
            };
            let chunk_idx = offset / block_size.max(1) as u64;
            let slot_opt = state
                .l2_pool
                .read()
                .allocate_placed(file_object, chunk_idx, placement_class);
            if let Some(slot) = slot_opt {
                let arc_buf = Arc::new(data.to_vec());
                state.inflight_l2_blocks.insert(block_id, arc_buf.clone());
                state.pending_l2_writes.insert(block_id);
                let _ = state.l2_writer_tx.send(crate::l2_writer::L2WriteJob {
                    block_id,
                    volume_id,
                    offset,
                    file_object: file_object as usize,
                    slot: slot.clone(),
                    data: arc_buf,
                    is_sequential: false,
                    initial_score,
                    retried: false,
                    expected_block_gen: expected_bg,
                    expected_file_gen: expected_fg,
                });
                l2_slot_opt = Some(slot);
            }
        }
    }

    let (shared_slot, _) = state
        .shared_ring
        .read()
        .insert_l1_cache_returning_slot(volume_id, offset, data, file_object as usize);
    let arc_cache = state.arc_cache.read().clone();
    if let Some(slot) = shared_slot {
        if crate::orchestrator::insert_into_l1_cache(
            state,
            &arc_cache,
            block_id,
            slot,
            data.len(),
            l2_slot_opt,
            false,
        ) && is_speculative
        {
            state
                .stats
                .prefetch_ops
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    true
}

struct SubblockFillGuard<'a> {
    set: &'a DashSet<u64>,
    block_id: u64,
    active: bool,
}

impl Drop for SubblockFillGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            self.set.remove(&self.block_id);
        }
    }
}

struct PrefetchInflightGuard<'a> {
    set: &'a DashSet<u64>,
    items: [(u64, u64); COALESCE_MAX_BLOCKS],
    len: usize,
}

impl Drop for PrefetchInflightGuard<'_> {
    fn drop(&mut self) {
        for i in 0..self.len {
            self.set.remove(&self.items[i].1);
        }
    }
}

fn process_prefetch_job(
    state: &Arc<crate::orchestrator::ServiceStateShared>,
    job: PrefetchJob,
    block_size: usize,
    l2_scratch: &mut Vec<u8>,
    hdd_buf: &mut Option<AlignedBuffer>,
) {
    let _guard = SubblockFillGuard {
        set: &state.inflight_subblock_fills,
        block_id: job.block_id,
        active: job.source == PrefetchSource::SubblockFill,
    };

    if job.file_object == 0 || block_size == 0 {
        return;
    }
    let count = (job.count.max(1) as usize).min(COALESCE_MAX_BLOCKS);
    let stride = if job.stride_bytes == 0 {
        block_size as i64
    } else {
        job.stride_bytes
    };
    let is_speculative = !matches!(
        job.source,
        PrefetchSource::SubblockFill | PrefetchSource::PagingWarm
    );
    let mut all_buf = [(0u64, 0u64); COALESCE_MAX_BLOCKS];
    let all_len = job_block_ids(&job, block_size, count, stride, &mut all_buf);
    if all_len == 0 {
        return;
    }
    let _inflight_guard = PrefetchInflightGuard {
        set: &state.inflight_prefetch_blocks,
        items: all_buf,
        len: all_len,
    };
    let all_items = &all_buf[..all_len];

    let now_ms = crate::orchestrator::monotonic_ms();
    if is_file_unopenable(state, job.volume_id, job.file_object, now_ms) {
        state
            .prefetch_telemetry
            .record_worker_skip_unopenable(job.source);
        cancel_inflight_all(state, all_items);
        return;
    }

    let arc_cache_snap = state.arc_cache.read().clone();
    let mut skipped_l1 = 0u64;
    let mut rem_buf = [(0u64, 0u64); COALESCE_MAX_BLOCKS];
    let mut rem_len = 0usize;
    for &(blk_off, bid) in all_items {
        let cached_opt = arc_cache_snap.peek(&bid);
        if cached_opt
            .as_ref()
            .map(|c| {
                matches!(c.slot, SlotLocation::Pool(_))
                    && (job.source != PrefetchSource::SubblockFill || c.size >= block_size)
            })
            .unwrap_or(false)
        {
            skipped_l1 += 1;
            state.prefetch_telemetry.cancel_inflight(bid);
            continue;
        }
        let cached_l2_slot = state
            .l2_index_map
            .get(&bid)
            .map(|e| e.slot.clone())
            .or_else(|| cached_opt.and_then(|c| c.l2_persistent));
        if let Some(mut l2_slot) = cached_l2_slot {
            let is_partial_subblock = job.source == PrefetchSource::SubblockFill
                && l2_slot.effective_len(block_size) < block_size;
            if !is_partial_subblock
                && !state.pending_l2_writes.contains(&bid)
                && !state.failed_l2_writes.contains(&bid)
            {
                if l2_slot.comp_len == 0 {
                    if let Some(cl) = state.l2_comp_len_map.get(&bid) {
                        l2_slot.comp_len = *cl.value();
                    }
                }
                let read_len = l2_slot.effective_len(block_size);
                let (exp_bg, exp_fg) = state.snapshot_gen(bid, job.volume_id, job.file_object);
                l2_scratch.resize(read_len, 0);
                if state.l2_pool.read().read(&l2_slot, &mut l2_scratch[..read_len]).is_ok() {
                    let ready_ms = crate::orchestrator::monotonic_ms();
                    if record_prefetched_block(
                        state,
                        bid,
                        job.volume_id,
                        blk_off,
                        job.file_object,
                        &l2_scratch[..read_len],
                        Some(l2_slot),
                        job.io_class,
                        false,
                        is_speculative,
                        block_size,
                        exp_bg,
                        exp_fg,
                    ) {
                        state.prefetch_telemetry.record_worker_l2_promoted(
                            job.source,
                            bid,
                            job.enqueued_ms,
                            ready_ms,
                        );
                    } else {
                        state.prefetch_telemetry.cancel_inflight(bid);
                    }
                    continue;
                }
            }
        }
        rem_buf[rem_len] = (blk_off, bid);
        rem_len += 1;
    }
    let remaining = &rem_buf[..rem_len];

    if remaining.is_empty() {
        if count == 1 && skipped_l1 > 0 {
            state
                .prefetch_telemetry
                .record_worker_skip_already_l1(job.source);
        } else if skipped_l1 > 0 {
            state
                .prefetch_telemetry
                .record_worker_skip_already_cached(job.source, skipped_l1, 0);
        }
        return;
    }

    // BundleHead, Markov, and TraceReplay are strictly L2 SSD -> L1 RAM pre-warmers (0.35 ms, zero HDD contention).
    if matches!(
        job.source,
        PrefetchSource::BundleHead | PrefetchSource::Markov | PrefetchSource::TraceReplay
    ) {
        cancel_inflight_all(state, &remaining);
        return;
    }

    // Stale-job guard: drop queued speculative HDD fetches (and SubblockFill) older than 150 ms
    // so workers always stay focused on the game's current loading phase.
    // Data-mapped PagingWarm hints use a short 350 ms window so pages are still hot in DataSectionObject RAM;
    // SystemCode (SEC_IMAGE) PagingWarm hints allow 1000 ms for idle-only NO_BUFFERING warm-up.
    if job.enqueued_ms > 0 {
        let age_ms = crate::orchestrator::monotonic_ms().saturating_sub(job.enqueued_ms);
        let max_age_ms = if job.source == PrefetchSource::PagingWarm {
            if job.has_data_section {
                STALE_PAGING_WARM_RAM_MS
            } else {
                STALE_PAGING_WARM_HDD_MS
            }
        } else {
            STALE_HDD_JOB_MS
        };
        if age_ms > max_age_ms {
            state.prefetch_telemetry.record_worker_skip_stale(job.source);
            cancel_inflight_all(state, &remaining);
            return;
        }
    }

    // Leap HDD fallback is allowed ONLY for sequential streams while HDD is idle;
    // SubblockFill yields during active foreground HDD loading bursts;
    // SystemCode (NO_BUFFERING) PagingWarm — and data-mapped PagingWarm during a disk-miss cooldown —
    // yield to active foreground HDD misses;
    // non-game speculative prefetch also yields to active foreground misses (< 25 ms).
    if job.source == PrefetchSource::SubblockFill {
        let last_miss = state
            .last_foreground_miss_ms
            .load(std::sync::atomic::Ordering::Relaxed);
        if last_miss > job.enqueued_ms
            && crate::orchestrator::monotonic_ms().saturating_sub(last_miss) < 50
        {
            state
                .prefetch_telemetry
                .record_worker_skip_hdd_busy(job.source, false, false);
            cancel_inflight_all(state, &remaining);
            return;
        }
    } else if job.source == PrefetchSource::PagingWarm {
        let vol_idx = (job.volume_id as usize).min(25);
        let now_ms = crate::orchestrator::monotonic_ms();
        let in_disk_cooldown = now_ms
            < PAGING_WARM_DISK_COOLDOWN_UNTIL[vol_idx].load(std::sync::atomic::Ordering::Relaxed);
        if !job.has_data_section || in_disk_cooldown {
            let last_miss = state
                .last_foreground_miss_ms
                .load(std::sync::atomic::Ordering::Relaxed);
            if last_miss > job.enqueued_ms && now_ms.saturating_sub(last_miss) < 150 {
                state.prefetch_telemetry.record_worker_skip_hdd_busy(
                    job.source,
                    remaining.len() > 1,
                    false,
                );
                cancel_inflight_all(state, &remaining);
                return;
            }
        }
    } else if job.source == PrefetchSource::Leap {
        let last_miss = state
            .last_foreground_miss_ms
            .load(std::sync::atomic::Ordering::Relaxed);
        let hdd_busy =
            last_miss > 0 && crate::orchestrator::monotonic_ms().saturating_sub(last_miss) < 100;
        if job.io_class != IoClass::GameAndShader || stride != block_size as i64 || hdd_busy {
            let first_in_l2 = state.l2_index_map.contains_key(&remaining[0].1);
            state.prefetch_telemetry.record_worker_skip_hdd_busy(
                job.source,
                remaining.len() > 1,
                first_in_l2,
            );
            cancel_inflight_all(state, &remaining);
            return;
        }
    } else if is_speculative && job.io_class != IoClass::GameAndShader {
        let last_miss = state
            .last_foreground_miss_ms
            .load(std::sync::atomic::Ordering::Relaxed);
        if last_miss > 0 && crate::orchestrator::monotonic_ms().saturating_sub(last_miss) < 25 {
            let first_in_l2 = state.l2_index_map.contains_key(&remaining[0].1);
            state.prefetch_telemetry.record_worker_skip_hdd_busy(
                job.source,
                remaining.len() > 1,
                first_in_l2,
            );
            cancel_inflight_all(state, &remaining);
            return;
        }
    }

    fetch_from_hdd(state, &job, &remaining, block_size, stride, is_speculative, hdd_buf);
}

fn fetch_from_hdd(
    state: &Arc<crate::orchestrator::ServiceStateShared>,
    job: &PrefetchJob,
    remaining: &[(u64, u64)],
    block_size: usize,
    stride_bytes: i64,
    is_speculative: bool,
    hdd_buf: &mut Option<AlignedBuffer>,
) {
    #[cfg(not(windows))]
    {
        let _ = (state, job, remaining, block_size, stride_bytes, is_speculative, hdd_buf);
        return;
    }

    #[cfg(windows)]
    {
        // Skip speculative HDD prefetch on actively-written files (e.g. VM .vhdx disks)
        if state.is_file_recently_written(
            job.volume_id,
            job.file_object,
            crate::orchestrator::monotonic_ms(),
            5000,
        ) {
            cancel_inflight_all(state, remaining);
            return;
        }
        // Data-mapped PagingWarm reads straight out of Windows DataSectionObject RAM via
        // FILE_FLAG_RANDOM_ACCESS (no HDD I/O, no read-ahead, no HDD mutex contention).
        // Uses exact kernel `SectionObjectPointer->DataSectionObject != NULL` so SEC_IMAGE
        // game executables/DLLs inside SteamLibrary never mis-route here.
        let use_cached_ram_read =
            job.source == PrefetchSource::PagingWarm && job.has_data_section;
        // At most 1 active HDD prefetch per spinning volume to prevent queue thrashing
        let vol_idx = (job.volume_id as usize).min(25);
        let _hdd_guard = if !use_cached_ram_read {
            let Some(g) = state.hdd_prefetch_locks[vol_idx].try_lock() else {
                state
                    .prefetch_telemetry
                    .record_worker_skip_hdd_lock_busy(job.source);
                cancel_inflight_all(state, remaining);
                return;
            };
            Some(g)
        } else {
            None
        };

        let file = match if use_cached_ram_read {
            open_handle_by_id_cached(job.volume_id, job.file_object)
        } else {
            open_handle_by_id(job.volume_id, job.file_object)
        } {
            Some(h) => h,
            None => {
                mark_file_unopenable(
                    state,
                    job.volume_id,
                    job.file_object,
                    crate::orchestrator::monotonic_ms(),
                );
                state.prefetch_telemetry.record_worker_hdd_error(job.source);
                cancel_inflight_all(state, remaining);
                return;
            }
        };

        let mut file_size: i64 = 0;
        if unsafe { GetFileSizeEx(file.0, &mut file_size) }.is_err() || file_size <= 0 {
            mark_file_unopenable(
                state,
                job.volume_id,
                job.file_object,
                crate::orchestrator::monotonic_ms(),
            );
            state.prefetch_telemetry.record_worker_hdd_error(job.source);
            cancel_inflight_all(state, remaining);
            return;
        }
        let file_size = file_size as u64;
        state
            .unopenable_files
            .remove(&(job.volume_id, job.file_object));

        // Tiny < 64 KB files are valid small files already cached in L1, not errors.
        if job.source == PrefetchSource::SubblockFill && file_size < block_size as u64 {
            cancel_inflight_all(state, remaining);
            return;
        }

        // Leap HDD read-ahead is restricted to genuine large streaming files (>= 4 MB)
        // and capped at 4 blocks (256 KB) so small game bundles never cause wasted HDD seeks.
        let target = if job.source == PrefetchSource::Leap {
            if file_size < 4 * 1024 * 1024 {
                cancel_inflight_all(state, remaining);
                return;
            }
            let capped = remaining.len().min(4);
            if capped < remaining.len() {
                cancel_inflight_all(state, &remaining[capped..]);
            }
            &remaining[..capped]
        } else {
            remaining
        };
        if target.is_empty() {
            return;
        }

        if stride_bytes == block_size as i64 {
            // Contiguous batch: coalesce into ONE SetFilePointerEx + ONE ReadFile per run
            let first_off = target[0].0;
            if first_off >= file_size {
                cancel_inflight_all(state, target);
                return;
            }
            let remaining_blocks =
                ((file_size - first_off) + block_size as u64 - 1) / block_size as u64;
            let max_blocks = target.len().min(remaining_blocks as usize).min(COALESCE_MAX_BLOCKS);
            if max_blocks == 0 {
                cancel_inflight_all(state, target);
                return;
            }
            if max_blocks < target.len() {
                cancel_inflight_all(state, &target[max_blocks..]);
            }

            // Skip leading blocks already present in L1 or L2
            let mut start_idx = 0usize;
            let mut skipped_l1 = 0u64;
            let mut skipped_l2 = 0u64;
            while start_idx < max_blocks {
                let (_, bid) = target[start_idx];
                if is_block_in_l1(state, bid) {
                    skipped_l1 += 1;
                    state.prefetch_telemetry.cancel_inflight(bid);
                } else if state.l2_index_map.contains_key(&bid) {
                    skipped_l2 += 1;
                    state.prefetch_telemetry.cancel_inflight(bid);
                } else {
                    break;
                }
                start_idx += 1;
            }
            if start_idx >= max_blocks {
                state.prefetch_telemetry.record_worker_skip_already_cached(
                    job.source,
                    skipped_l1,
                    skipped_l2,
                );
                return;
            }

            let mut run_blocks = 1usize;
            let mut expected_next_off = target[start_idx].0 + block_size as u64;
            while start_idx + run_blocks < max_blocks {
                let (next_off, next_bid) = target[start_idx + run_blocks];
                if next_off != expected_next_off
                    || is_block_in_l1(state, next_bid)
                    || state.l2_index_map.contains_key(&next_bid)
                {
                    break;
                }
                expected_next_off += block_size as u64;
                run_blocks += 1;
            }
            if start_idx + run_blocks < max_blocks {
                cancel_inflight_all(state, &target[start_idx + run_blocks..max_blocks]);
            }

            let batch_offset = target[start_idx].0;
            let total_bytes = run_blocks * block_size;
            if hdd_buf.as_ref().map(|b| b.len < total_bytes).unwrap_or(true) {
                *hdd_buf = AlignedBuffer::new(COALESCE_MAX_BLOCKS * block_size);
            }
            let Some(buf) = hdd_buf.as_mut() else {
                cancel_inflight_all(state, &target[start_idx..start_idx + run_blocks]);
                return;
            };

            let mut gens = [(0u64, 0u64); COALESCE_MAX_BLOCKS];
            for i in 0..run_blocks {
                gens[i] = state.snapshot_gen(target[start_idx + i].1, job.volume_id, job.file_object);
            }

            let read_len = if use_cached_ram_read {
                total_bytes.min((file_size - batch_offset) as usize)
            } else {
                total_bytes
            };
            let t0 = if use_cached_ram_read {
                Some(std::time::Instant::now())
            } else {
                None
            };
            let bytes_read = match read_unbuffered_at(
                file.0,
                batch_offset,
                &mut buf.as_mut_slice()[..total_bytes],
                read_len,
            ) {
                Some(n) if n > 0 => n,
                _ => {
                    state.prefetch_telemetry.record_worker_hdd_error(job.source);
                    cancel_inflight_all(state, &target[start_idx..start_idx + run_blocks]);
                    return;
                }
            };
            if let Some(started) = t0 {
                if started.elapsed().as_millis() >= 5 {
                    PAGING_WARM_DISK_COOLDOWN_UNTIL[vol_idx].store(
                        crate::orchestrator::monotonic_ms().saturating_add(500),
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
            }

            let slice = buf.as_slice();
            let ready_ms = crate::orchestrator::monotonic_ms();
            for i in 0..run_blocks {
                let (blk_off, bid) = target[start_idx + i];
                let (exp_bg, exp_fg) = gens[i];
                let rel_start = i * block_size;
                if rel_start >= bytes_read || blk_off >= file_size {
                    state.prefetch_telemetry.cancel_inflight(bid);
                    continue;
                }
                let max_valid = (file_size - blk_off) as usize;
                let copy_len = (bytes_read - rel_start).min(block_size).min(max_valid);
                if copy_len == 0 {
                    state.prefetch_telemetry.cancel_inflight(bid);
                    continue;
                }
                if is_block_in_l1(state, bid) || state.pending_l2_writes.contains(&bid) {
                    state.prefetch_telemetry.cancel_inflight(bid);
                    continue;
                }

                let existing_l2 = state
                    .l2_index_map
                    .get(&bid)
                    .map(|e| e.slot.clone())
                    .or_else(|| {
                        let cache = state.arc_cache.read().clone();
                        cache.get(&bid).and_then(|c| c.l2_persistent.clone())
                    });
                if record_prefetched_block(
                    state,
                    bid,
                    job.volume_id,
                    blk_off,
                    job.file_object,
                    &slice[rel_start..rel_start + copy_len],
                    existing_l2,
                    job.io_class,
                    job.admit_to_l2,
                    is_speculative,
                    block_size,
                    exp_bg,
                    exp_fg,
                ) {
                    state.prefetch_telemetry.record_worker_hdd_fetched(
                        job.source,
                        bid,
                        job.enqueued_ms,
                        ready_ms,
                    );
                } else {
                    state.prefetch_telemetry.cancel_inflight(bid);
                }
            }
        } else {
            if hdd_buf.as_ref().map(|b| b.len < block_size).unwrap_or(true) {
                *hdd_buf = AlignedBuffer::new(COALESCE_MAX_BLOCKS * block_size);
            }
            let Some(buf) = hdd_buf.as_mut() else {
                cancel_inflight_all(state, target);
                return;
            };
            for &(blk_off, bid) in target {
                if blk_off >= file_size
                    || is_block_in_l1(state, bid)
                    || state.pending_l2_writes.contains(&bid)
                {
                    state.prefetch_telemetry.cancel_inflight(bid);
                    continue;
                }

                // Prefer L2 hit promotion if available before hitting HDD
                let cached_l2 = state
                    .l2_index_map
                    .get(&bid)
                    .map(|e| e.slot.clone())
                    .or_else(|| {
                        let cache = state.arc_cache.read().clone();
                        cache.get(&bid).and_then(|c| c.l2_persistent.clone())
                    });
                if let Some(mut l2_slot) = cached_l2 {
                    if !state.failed_l2_writes.contains(&bid) {
                        if l2_slot.comp_len == 0 {
                            if let Some(cl) = state.l2_comp_len_map.get(&bid) {
                                l2_slot.comp_len = *cl.value();
                            }
                        }
                        let read_len = l2_slot.effective_len(block_size);
                        let (exp_bg, exp_fg) =
                            state.snapshot_gen(bid, job.volume_id, job.file_object);
                        let mut l2_data = vec![0u8; read_len];
                        if state.l2_pool.read().read(&l2_slot, &mut l2_data).is_ok() {
                            let ready_ms = crate::orchestrator::monotonic_ms();
                            if record_prefetched_block(
                                state,
                                bid,
                                job.volume_id,
                                blk_off,
                                job.file_object,
                                &l2_data,
                                Some(l2_slot),
                                job.io_class,
                                false,
                                is_speculative,
                                block_size,
                                exp_bg,
                                exp_fg,
                            ) {
                                state.prefetch_telemetry.record_worker_l2_promoted(
                                    job.source,
                                    bid,
                                    job.enqueued_ms,
                                    ready_ms,
                                );
                            } else {
                                state.prefetch_telemetry.cancel_inflight(bid);
                            }
                            continue;
                        }
                    }
                }

                let (exp_bg, exp_fg) = state.snapshot_gen(bid, job.volume_id, job.file_object);
                let read_len = if use_cached_ram_read {
                    block_size.min((file_size - blk_off) as usize)
                } else {
                    block_size
                };
                let t0 = if use_cached_ram_read {
                    Some(std::time::Instant::now())
                } else {
                    None
                };
                let bytes_read =
                    match read_unbuffered_at(file.0, blk_off, buf.as_mut_slice(), read_len) {
                        Some(n) if n > 0 => n,
                        _ => {
                            state.prefetch_telemetry.record_worker_hdd_error(job.source);
                            state.prefetch_telemetry.cancel_inflight(bid);
                            continue;
                        }
                    };
                if let Some(started) = t0 {
                    if started.elapsed().as_millis() >= 5 {
                        PAGING_WARM_DISK_COOLDOWN_UNTIL[vol_idx].store(
                            crate::orchestrator::monotonic_ms().saturating_add(500),
                            std::sync::atomic::Ordering::Relaxed,
                        );
                    }
                }
                let copy_len = bytes_read.min(block_size).min((file_size - blk_off) as usize);
                if copy_len == 0 {
                    state.prefetch_telemetry.cancel_inflight(bid);
                    continue;
                }
                let ready_ms = crate::orchestrator::monotonic_ms();
                if record_prefetched_block(
                    state,
                    bid,
                    job.volume_id,
                    blk_off,
                    job.file_object,
                    &buf.as_slice()[..copy_len],
                    None,
                    job.io_class,
                    job.admit_to_l2,
                    is_speculative,
                    block_size,
                    exp_bg,
                    exp_fg,
                ) {
                    state.prefetch_telemetry.record_worker_hdd_fetched(
                        job.source,
                        bid,
                        job.enqueued_ms,
                        ready_ms,
                    );
                } else {
                    state.prefetch_telemetry.cancel_inflight(bid);
                }
            }
        }
    }
}

fn prefetch_worker_loop(
    state: Arc<crate::orchestrator::ServiceStateShared>,
    receiver: Receiver<PrefetchJob>,
    subblock_rx: Receiver<PrefetchJob>,
    shutdown_rx: crossbeam::channel::Receiver<()>,
    block_size: usize,
    worker_id: usize,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name(format!("nova-prefetch-{}", worker_id))
        .spawn(move || {
            crate::orchestrator::set_thread_background_priority();
            info!("Prefetch worker {} started.", worker_id);
            let mut l2_scratch = vec![0u8; block_size];
            let mut hdd_buf: Option<AlignedBuffer> = None;

            loop {
                if shutdown_rx.try_recv().is_ok() {
                    break;
                }
                // Strict priority: always drain fast Markov/Leap/BundleHead jobs before SubblockFill.
                if let Ok(job) = receiver.try_recv() {
                    process_prefetch_job(&state, job, block_size, &mut l2_scratch, &mut hdd_buf);
                    continue;
                }
                crossbeam::select! {
                    recv(shutdown_rx) -> _ => break,
                    recv(receiver) -> msg => match msg {
                        Ok(job) => {
                            process_prefetch_job(&state, job, block_size, &mut l2_scratch, &mut hdd_buf);
                        }
                        Err(_) => break,
                    },
                    recv(subblock_rx) -> msg => match msg {
                        Ok(job) => {
                            process_prefetch_job(&state, job, block_size, &mut l2_scratch, &mut hdd_buf);
                        }
                        Err(_) => {
                            if let Ok(job) = receiver.recv() {
                                process_prefetch_job(&state, job, block_size, &mut l2_scratch, &mut hdd_buf);
                            } else {
                                break;
                            }
                        }
                    },
                }
            }
            info!("Prefetch worker {} exiting.", worker_id);
        })
        .expect("Failed to spawn prefetch worker thread")
}

pub fn start_prefetch_workers(
    state: Arc<crate::orchestrator::ServiceStateShared>,
    receiver: Receiver<PrefetchJob>,
    subblock_rx: Receiver<PrefetchJob>,
    shutdown_rx: crossbeam::channel::Receiver<()>,
    block_size: usize,
    worker_count: usize,
) -> Vec<std::thread::JoinHandle<()>> {
    let mut handles = Vec::with_capacity(worker_count);
    for i in 0..worker_count {
        let h = prefetch_worker_loop(
            state.clone(),
            receiver.clone(),
            subblock_rx.clone(),
            shutdown_rx.clone(),
            block_size,
            i,
        );
        handles.push(h);
    }
    info!("Started {} parallel prefetch workers", worker_count);
    handles
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn test_open_file_by_id_reads_exact_bytes() {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        };

        let dir = std::env::temp_dir().join("novacache_open_by_id_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Determine drive letter index (0='A', 2='C', 4='E', ...)
        let path_str = dir.to_string_lossy();
        let drive_byte = path_str.as_bytes()[0].to_ascii_uppercase();
        let volume_id = (drive_byte - b'A') as u32;

        // Test 1: 3 full 64 KB blocks
        let file_path = dir.join("aligned.bin");
        let mut expected = vec![0u8; 3 * 65536];
        for (i, b) in expected.iter_mut().enumerate() {
            *b = ((i.wrapping_mul(31) ^ (i >> 8)) & 0xFF) as u8;
        }
        std::fs::write(&file_path, &expected).unwrap();

        let f = std::fs::File::open(&file_path).unwrap();
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        unsafe { GetFileInformationByHandle(HANDLE(f.as_raw_handle()), &mut info).unwrap() };
        let file_id = ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64);
        drop(f);

        let got = open_file_by_id_and_read(volume_id, file_id, 0, 3 * 65536)
            .expect("OpenFileById read failed");
        assert_eq!(got, expected);

        let got_mid = open_file_by_id_and_read(volume_id, file_id, 65536, 65536)
            .expect("OpenFileById mid-block read failed");
        assert_eq!(got_mid, expected[65536..2 * 65536]);

        // Test 2: non-block-aligned EOF clamping (70 KB)
        let short_path = dir.join("short.bin");
        let short_data: Vec<u8> = (0..(70 * 1024)).map(|i| (i % 251) as u8).collect();
        std::fs::write(&short_path, &short_data).unwrap();

        let f2 = std::fs::File::open(&short_path).unwrap();
        let mut info2 = BY_HANDLE_FILE_INFORMATION::default();
        unsafe { GetFileInformationByHandle(HANDLE(f2.as_raw_handle()), &mut info2).unwrap() };
        let file_id2 = ((info2.nFileIndexHigh as u64) << 32) | (info2.nFileIndexLow as u64);
        drop(f2);

        let got_tail = open_file_by_id_and_read(volume_id, file_id2, 65536, 65536)
            .expect("OpenFileById short tail read failed");
        assert_eq!(got_tail, short_data[65536..]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_unopenable_ttl_exponential_backoff() {
        assert_eq!(unopenable_ttl_ms(0), 60_000);
        assert_eq!(unopenable_ttl_ms(1), 60_000);
        assert_eq!(unopenable_ttl_ms(2), 300_000);
        assert_eq!(unopenable_ttl_ms(3), 900_000);
        assert_eq!(unopenable_ttl_ms(4), 1_800_000);
        assert_eq!(unopenable_ttl_ms(10), 1_800_000);
    }

    #[cfg(windows)]
    #[test]
    fn test_open_handle_by_id_cached_reads_exact_bytes() {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        };

        let dir = std::env::temp_dir().join("novacache_open_by_id_cached_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let path_str = dir.to_string_lossy();
        let drive_byte = path_str.as_bytes()[0].to_ascii_uppercase();
        let volume_id = (drive_byte - b'A') as u32;

        // 70 KB + 137 B tests both an aligned 64 KB block and an unaligned EOF tail
        let file_path = dir.join("cached_tail.bin");
        let expected: Vec<u8> = (0usize..(70 * 1024 + 137))
            .map(|i| ((i.wrapping_mul(37) ^ (i >> 7)) & 0xFF) as u8)
            .collect();
        std::fs::write(&file_path, &expected).unwrap();

        let f = std::fs::File::open(&file_path).unwrap();
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        unsafe { GetFileInformationByHandle(HANDLE(f.as_raw_handle()), &mut info).unwrap() };
        let file_id = ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64);
        drop(f);

        let h = open_handle_by_id_cached(volume_id, file_id)
            .expect("open_handle_by_id_cached failed");
        let mut buf = AlignedBuffer::new(65536).unwrap();

        let n0 = read_unbuffered_at(h.0, 0, buf.as_mut_slice(), 65536)
            .expect("cached block 0 read failed");
        assert_eq!(n0, 65536);
        assert_eq!(&buf.as_slice()[..n0], &expected[..65536]);

        let tail_len = expected.len() - 65536;
        let n1 = read_unbuffered_at(h.0, 65536, buf.as_mut_slice(), tail_len)
            .expect("cached EOF tail read failed");
        assert_eq!(n1, tail_len);
        assert_eq!(&buf.as_slice()[..n1], &expected[65536..]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
