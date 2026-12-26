use anyhow::{anyhow, Result};
use std::ptr;
use std::sync::atomic::Ordering;
use std::sync::Mutex;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FlushViewOfFile, MapViewOfFile, UnmapViewOfFile, FILE_MAP_ALL_ACCESS,
    MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
};
use windows::Win32::System::Threading::CreateEventW;

#[repr(C)]
#[derive(Debug)]
pub struct SharedMemHeader {
    pub head: u64,
    pub tail: u64,
    pub capacity: u32,
    pub block_size: u32,
    pub volume_bitmap: u32,
    pub ring_capacity: u32,
    pub perf_counter_freq: u64,
    pub cached_hits: u64,
    pub cached_reads_total: u64,
    pub cached_writes_total: u64,
    pub write_back_enabled: u32,
    pub dirty_count: u32,
    pub l2_capacity: u32,
    pub reserved: [u32; 1],
}

pub const SHARED_MEM_IO_CLASS_SHIFT: u32 = 4;
pub const SHARED_MEM_IO_CLASS_MASK: u32 = 0x0000_00F0;
pub const SHARED_MEM_FLAG_L2_HIT: u32 = 0x0000_0100;

/// File I/O class assigned once in kernel `PostCreate` and carried in bits 7:4 of
/// `SharedMemBlockDesc::flags`. Must stay synchronized with `IO_CLASS_*` in `Novacache.h`.
#[repr(u8)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum IoClass {
    Normal = 0,
    SystemCode = 1,
    GameAndShader = 2,
    SmallRandomMeta = 3,
    BypassL2 = 4,
}

impl IoClass {
    #[inline]
    pub fn from_flags(flags: u32) -> Self {
        match (flags & SHARED_MEM_IO_CLASS_MASK) >> SHARED_MEM_IO_CLASS_SHIFT {
            1 => Self::SystemCode,
            2 => Self::GameAndShader,
            3 => Self::SmallRandomMeta,
            4 => Self::BypassL2,
            _ => Self::Normal,
        }
    }
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct SharedMemBlockDesc {
    pub sequence_num: u64,
    pub volume_id: u32,
    pub flags: u32,
    pub offset: u64,
    pub length: u32,
    pub status: u32,
    pub pre_op_tick: u64,
    pub post_op_tick: u64,
    pub file_object: u64,
    pub crc32: u32,
    pub padding: u32,
}

pub const MAX_L2_BACKENDS: usize = 8;

pub const CACHE_DIR_VALID_BIT: u32 = 0x0000_0001;
pub const CACHE_DIR_FREQ_SHIFT: u32 = 1;
pub const CACHE_DIR_FREQ_MASK: u32 = 0x0000_0006;
pub const CACHE_DIR_COMPRESSED_BIT: u32 = 0x0000_0008;
pub const CACHE_DIR_COMP_LEN_SHIFT: u32 = 4;
pub const CACHE_DIR_COMP_LEN_MASK: u32 = 0x000F_FFF0;
pub const CACHE_DIR_BACKEND_SHIFT: u32 = 20;
pub const CACHE_DIR_BACKEND_MASK: u32 = 0x0070_0000;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct EvictedL1Entry {
    pub volume_id: u32,
    pub offset: u64,
    pub file_object: u64,
    pub kernel_freq: u8,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct CacheDirectoryEntry {
    pub offset: u64,
    pub volume_id: u32,
    pub slot_index: u32,
    pub valid: u32,
    pub length: u32,
    pub sequence_num: u64,
    pub file_object: usize,
}

/// Exact mirror of `NovacacheHashBucket` in `driver/novacache/Novacache.c`.
/// Distributes `(volume_id, file_object, block_idx)` uniformly across buckets
/// so offset-0 blocks of different files do not collide into bucket 0.
#[inline]
pub fn hash_bucket(
    volume_id: u32,
    file_object: u64,
    block_idx: u64,
    num_buckets: usize,
) -> usize {
    let mut h = ((volume_id as u64) << 56)
        ^ file_object.wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ block_idx;
    h ^= h >> 30;
    h = h.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94D0_49BB_1331_11EB);
    h ^= h >> 31;
    (h % num_buckets as u64) as usize
}

pub struct SharedMemoryRing {
    section_handle: HANDLE,
    view_ptr: *mut std::ffi::c_void,
    ring_capacity: usize,
    cache_capacity: usize,
    l2_capacity: usize,
    block_size: usize,
    data_event: HANDLE,
    event_name: String,
    pop_lock: Mutex<()>,
    l1_bucket_locks: Box<[Mutex<()>; 64]>,
    l2_bucket_locks: Box<[Mutex<()>; 64]>,
}

#[inline]
fn make_bucket_locks() -> Box<[Mutex<()>; 64]> {
    Box::new(std::array::from_fn(|_| Mutex::new(())))
}

#[inline]
fn lock_bucket(lock: &Mutex<()>) -> std::sync::MutexGuard<'_, ()> {
    lock.lock().unwrap_or_else(|e| e.into_inner())
}

unsafe impl Send for SharedMemoryRing {}
unsafe impl Sync for SharedMemoryRing {}

impl SharedMemoryRing {
    pub fn create(
        name: &str,
        ring_capacity: usize,
        cache_capacity: usize,
        l2_capacity: usize,
        block_size: usize,
    ) -> Result<Self> {
        let header_size = std::mem::size_of::<SharedMemHeader>();
        let desc_size = std::mem::size_of::<SharedMemBlockDesc>();
        let entry_size = std::mem::size_of::<CacheDirectoryEntry>();

        // Extended size layout:
        // Header + Ring Descs + Ring Data + Cache Directory + L2 Cache Directory + Cache Data
        // Ring and cache have independent capacities
        let total_size = header_size
            + (ring_capacity * desc_size)
            + (ring_capacity * block_size)
            + (cache_capacity * entry_size)
            + (l2_capacity * entry_size)
            + (cache_capacity * block_size);

        // Use a unique name per process to prevent stale section reuse.
        // When CreateFileMappingW finds an existing section with the same name,
        // it opens the old one — causing stale Valid=1 entries in the cache directory.
        // A per-PID name guarantees a fresh section every time.
        let session_name = format!("{}_{}", name, std::process::id());
        let name_wide: Vec<u16> = session_name.encode_utf16().chain(Some(0)).collect();

        // Create file mapping
        let section_handle = unsafe {
            CreateFileMappingW(
                HANDLE::default(),
                None,
                PAGE_READWRITE,
                (total_size >> 32) as u32,
                (total_size & 0xFFFFFFFF) as u32,
                PCWSTR(name_wide.as_ptr()),
            )?
        };

        // Map view
        let view_ptr =
            unsafe { MapViewOfFile(section_handle, FILE_MAP_ALL_ACCESS, 0, 0, total_size) };

        if view_ptr.Value.is_null() {
            unsafe {
                let _ = CloseHandle(section_handle);
            }
            return Err(anyhow!("Failed to map view of file mapping"));
        }

        // Initialize header
        let header = view_ptr.Value as *mut SharedMemHeader;
        unsafe {
            ptr::write(
                header,
                SharedMemHeader {
                    head: 0,
                    tail: 0,
                    capacity: cache_capacity as u32,
                    block_size: block_size as u32,
                    volume_bitmap: 0,
                    ring_capacity: ring_capacity as u32,
                    perf_counter_freq: 0,
                    cached_hits: 0,
                    cached_reads_total: 0,
                    cached_writes_total: 0,
                    write_back_enabled: 0,
                    dirty_count: 0,
                    l2_capacity: l2_capacity as u32,
                    reserved: [0; 1],
                },
            );
        }

        // Initialize Cache Directory to zeros (valid = 0)
        let ring_data_offset = header_size + (ring_capacity * desc_size);
        let cache_directory_offset = ring_data_offset + (ring_capacity * block_size);
        let directory_ptr =
            (view_ptr.Value as usize + cache_directory_offset) as *mut CacheDirectoryEntry;
        
        let l2_directory_offset = cache_directory_offset + (cache_capacity * entry_size);
        let l2_directory_ptr = 
            (view_ptr.Value as usize + l2_directory_offset) as *mut CacheDirectoryEntry;
            
        unsafe {
            ptr::write_bytes(directory_ptr, 0, cache_capacity);
            ptr::write_bytes(l2_directory_ptr, 0, l2_capacity);
        }

        // Also zero all ring descriptors and ring data to prevent stale entries
        let descs_ptr = (view_ptr.Value as usize + header_size) as *mut u8;
        let descs_size = ring_capacity * desc_size;
        let ring_data_size = ring_capacity * block_size;
        unsafe {
            ptr::write_bytes(descs_ptr, 0, descs_size + ring_data_size);
        }

        // Flush the entire view to ensure all zeros are committed to the section.
        // Without this, CreateFileMappingW may return cached pages from a previous session.
        unsafe {
            let _ = FlushViewOfFile(view_ptr.Value as *const std::ffi::c_void, total_size);
        }

        // Create data ready notification event (per-session name)
        let event_name = format!("{}_Event", session_name);
        let event_name_wide: Vec<u16> = event_name.encode_utf16().chain(Some(0)).collect();
        let data_event = unsafe {
            CreateEventW(
                None,
                false, // auto reset
                false, // initial state non-signaled
                PCWSTR(event_name_wide.as_ptr()),
            )?
        };

        Ok(Self {
            section_handle,
            view_ptr: view_ptr.Value,
            ring_capacity,
            cache_capacity,
            l2_capacity,
            block_size,
            data_event,
            event_name,
            pop_lock: Mutex::new(()),
            l1_bucket_locks: make_bucket_locks(),
            l2_bucket_locks: make_bucket_locks(),
        })
    }

    pub fn get_event_name(&self) -> &str {
        &self.event_name
    }

    pub fn get_data_event(&self) -> HANDLE {
        self.data_event
    }

    pub fn get_section_handle(&self) -> HANDLE {
        self.section_handle
    }

    pub fn set_volume_bitmap(&self, bitmap: u32) {
        let header = self.view_ptr as *mut SharedMemHeader;
        unsafe {
            ptr::write_volatile(&mut (*header).volume_bitmap, bitmap);
        }
    }

    pub fn get_volume_bitmap(&self) -> u32 {
        let header = self.view_ptr as *const SharedMemHeader;
        unsafe { ptr::read_volatile(&(*header).volume_bitmap) }
    }

    pub fn get_perf_counter_freq(&self) -> u64 {
        let header = self.view_ptr as *const SharedMemHeader;
        unsafe { ptr::read_volatile(&(*header).perf_counter_freq) }
    }

    pub fn get_driver_counters(&self) -> (u64, u64, u64) {
        let header = self.view_ptr as *const SharedMemHeader;
        unsafe {
            let hits = ptr::read_volatile(&(*header).cached_hits);
            let reads = ptr::read_volatile(&(*header).cached_reads_total);
            let writes = ptr::read_volatile(&(*header).cached_writes_total);
            (hits, reads, writes)
        }
    }

    pub fn get_invalidation_epoch(&self) -> u32 {
        let header = self.view_ptr as *const SharedMemHeader;
        unsafe { ptr::read_volatile(&(*header).reserved[0]) }
    }

    /// Scan currently queued ring descriptors for any pending `INVALIDATE`
    /// targeting `(volume_id, file_object)` and return its highest `StreamEpoch`.
    pub fn max_pending_invalidation_epoch(&self, volume_id: u32, file_object: u64) -> Option<u32> {
        let _guard = self.pop_lock.lock().unwrap_or_else(|e| e.into_inner());
        let header = self.view_ptr as *const SharedMemHeader;
        let tail = unsafe { ptr::read_volatile(&(*header).tail) };
        self.max_pending_invalidation_epoch_from_inner(tail, volume_id, file_object)
    }

    /// Scan ring descriptors starting at `from_tail` (after a peeked batch) for any pending
    /// `INVALIDATE` targeting `(volume_id, file_object)` and return its highest `StreamEpoch`.
    pub fn max_pending_invalidation_epoch_from(
        &self,
        from_tail: u64,
        volume_id: u32,
        file_object: u64,
    ) -> Option<u32> {
        let _guard = self.pop_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.max_pending_invalidation_epoch_from_inner(from_tail, volume_id, file_object)
    }

    fn max_pending_invalidation_epoch_from_inner(
        &self,
        from_tail: u64,
        volume_id: u32,
        file_object: u64,
    ) -> Option<u32> {
        let header = self.view_ptr as *const SharedMemHeader;
        let head = unsafe { ptr::read_volatile(&(*header).head) };
        if head <= from_tail || self.ring_capacity == 0 {
            return None;
        }
        let pending = (head - from_tail).min(self.ring_capacity as u64);
        let header_size = std::mem::size_of::<SharedMemHeader>();
        let descs_ptr = (self.view_ptr as usize + header_size) as *const SharedMemBlockDesc;
        let mut max_epoch: Option<u32> = None;
        for i in 0..pending {
            let idx = ((from_tail + i) as usize) % self.ring_capacity;
            let desc = unsafe { ptr::read_volatile(descs_ptr.add(idx)) };
            if (desc.flags & 0x08 != 0)
                && desc.volume_id == volume_id
                && desc.file_object == file_object
            {
                max_epoch = Some(max_epoch.map_or(desc.status, |m| m.max(desc.status)));
            }
        }
        max_epoch
    }

    /// Peek up to `max_items` ring entries WITHOUT advancing `header.tail`.
    /// Call `commit_tail(new_tail)` only after every item in the batch has been applied
    /// so kernel write-bucket fences stay closed until user-mode invalidations are visible.
    pub fn peek_batch(&self, max_items: usize) -> (Vec<(SharedMemBlockDesc, Vec<u8>)>, u64) {
        let _guard = self.pop_lock.lock().unwrap_or_else(|e| e.into_inner());
        let header = self.view_ptr as *mut SharedMemHeader;
        let head = unsafe { ptr::read_volatile(&(*header).head) };
        let tail = unsafe { ptr::read_volatile(&(*header).tail) };
        std::sync::atomic::fence(Ordering::Acquire);

        if tail >= head || max_items == 0 || self.ring_capacity == 0 {
            return (Vec::new(), tail);
        }

        let count = ((head - tail) as usize).min(max_items).min(self.ring_capacity);
        let header_size = std::mem::size_of::<SharedMemHeader>();
        let desc_size = std::mem::size_of::<SharedMemBlockDesc>();
        let descs_ptr = (self.view_ptr as usize + header_size) as *const SharedMemBlockDesc;
        let data_start_ptr =
            (self.view_ptr as usize + header_size + self.ring_capacity * desc_size) as *const u8;

        let mut items = Vec::with_capacity(count);
        for i in 0..count {
            let idx = ((tail + i as u64) % self.ring_capacity as u64) as usize;
            let desc = unsafe { ptr::read(descs_ptr.add(idx)) };
            let block_ptr = unsafe { data_start_ptr.add(idx * self.block_size) };
            let len = (desc.length as usize).min(self.block_size);
            let mut data = vec![0u8; len];
            if len > 0 {
                unsafe {
                    ptr::copy_nonoverlapping(block_ptr, data.as_mut_ptr(), len);
                }
            }
            items.push((desc, data));
        }

        (items, tail + count as u64)
    }

    /// Commit `tail` after a `peek_batch` has been completely processed.
    pub fn commit_tail(&self, new_tail: u64) {
        let header = self.view_ptr as *mut SharedMemHeader;
        std::sync::atomic::fence(Ordering::Release);
        unsafe {
            ptr::write_volatile(&mut (*header).tail, new_tail);
        }
    }

    pub fn get_debug_counter(&self) -> u32 {
        self.get_invalidation_epoch()
    }

    pub fn set_write_back_enabled(&self, enabled: bool) {
        let header = self.view_ptr as *mut SharedMemHeader;
        unsafe {
            ptr::write_volatile(
                &mut (*header).write_back_enabled,
                if enabled { 1 } else { 0 },
            );
        }
    }

    pub fn get_write_back_enabled(&self) -> bool {
        let header = self.view_ptr as *const SharedMemHeader;
        unsafe { ptr::read_volatile(&(*header).write_back_enabled) != 0 }
    }

    pub fn set_dirty_count(&self, count: u32) {
        let header = self.view_ptr as *mut SharedMemHeader;
        unsafe {
            ptr::write_volatile(&mut (*header).dirty_count, count);
        }
    }

    pub fn get_dirty_count(&self) -> u32 {
        let header = self.view_ptr as *const SharedMemHeader;
        unsafe { ptr::read_volatile(&(*header).dirty_count) }
    }

    pub fn pop(&self) -> Option<(SharedMemBlockDesc, Vec<u8>)> {
        let _guard = self.pop_lock.lock().unwrap_or_else(|e| e.into_inner());

        let header = self.view_ptr as *mut SharedMemHeader;

        // Read tail and head
        let head = unsafe { ptr::read_volatile(&((*header).head)) };
        let tail = unsafe { ptr::read_volatile(&((*header).tail)) };

        if tail >= head {
            return None;
        }

        let idx = (tail % self.ring_capacity as u64) as usize;

        // Get descriptor
        let header_size = std::mem::size_of::<SharedMemHeader>();
        let desc_size = std::mem::size_of::<SharedMemBlockDesc>();
        let descs_ptr = (self.view_ptr as usize + header_size) as *const SharedMemBlockDesc;
        let desc = unsafe { ptr::read(descs_ptr.add(idx)) };

        // Get data
        let data_start_ptr =
            (self.view_ptr as usize + header_size + self.ring_capacity * desc_size) as *const u8;
        let block_ptr = unsafe { data_start_ptr.add(idx * self.block_size) };

        // Validate length against block size to prevent out-of-bounds read
        let len = (desc.length as usize).min(self.block_size);
        let mut data = vec![0u8; len];
        unsafe {
            ptr::copy_nonoverlapping(block_ptr, data.as_mut_ptr(), len);
        }

        // Increment tail
        unsafe {
            ptr::write_volatile(&mut ((*header).tail), tail + 1);
        }

        Some((desc, data))
    }

    pub fn insert_l1_cache(
        &self,
        volume_id: u32,
        offset: u64,
        data: &[u8],
        file_object: usize,
    ) -> Option<EvictedL1Entry> {
        self.insert_l1_cache_returning_slot(volume_id, offset, data, file_object)
            .1
            .map(|(ev, _)| ev)
    }

    /// Insert a block into the 4-way SIEVE/Clock shared-memory L1 cache directly,
    /// returning `(assigned_shared_slot, evicted_entry_with_optional_bytes)`.
    /// Victim payload bytes are copied ONLY when `kernel_freq > 0` and the victim
    /// is a full aligned block (zero allocation on cold evictions).
    pub fn insert_l1_cache_returning_slot(
        &self,
        volume_id: u32,
        offset: u64,
        data: &[u8],
        file_object: usize,
    ) -> (Option<usize>, Option<(EvictedL1Entry, Option<Vec<u8>>)>) {
        if data.is_empty() || data.len() > self.block_size || file_object == 0 {
            return (None, None);
        }

        let header_size = std::mem::size_of::<SharedMemHeader>();
        let desc_size = std::mem::size_of::<SharedMemBlockDesc>();
        let entry_size = std::mem::size_of::<CacheDirectoryEntry>();

        let ring_data_offset = header_size + (self.ring_capacity * desc_size);
        let cache_directory_offset = ring_data_offset + (self.ring_capacity * self.block_size);
        let l2_directory_offset = cache_directory_offset + (self.cache_capacity * entry_size);
        let cache_data_offset = l2_directory_offset + (self.l2_capacity * entry_size);

        let directory_ptr =
            (self.view_ptr as usize + cache_directory_offset) as *mut CacheDirectoryEntry;
        let data_start_ptr = (self.view_ptr as usize + cache_data_offset) as *mut u8;

        // 4-way set associative: capacity/4 buckets, 4 slots each
        let num_buckets = self.cache_capacity / 4;
        if num_buckets == 0 {
            return (None, None);
        }

        let file_object = file_object as u64;
        let block_idx = offset / self.block_size as u64;
        let bucket = hash_bucket(volume_id, file_object, block_idx, num_buckets);
        let chunk_data_offset = (offset % self.block_size as u64) as usize;
        if chunk_data_offset + data.len() > self.block_size {
            return (None, None);
        }
        let base_slot = bucket * 4;
        let _bucket_guard = lock_bucket(&self.l1_bucket_locks[bucket & 63]);

        unsafe {
            let mut matched_slot: Option<usize> = None;
            let mut empty_slot: Option<usize> = None;
            let mut victim_slot = base_slot;
            let mut min_freq = u32::MAX;
            let mut min_seq = u64::MAX;

            for w in 0..4 {
                let idx = base_slot + w;
                let entry = &*directory_ptr.add(idx);
                let v = ptr::read_volatile(&entry.valid);
                if (v & CACHE_DIR_VALID_BIT) != 0 {
                    if entry.volume_id == volume_id
                        && (entry.offset / self.block_size as u64) == block_idx
                        && entry.file_object as u64 == file_object
                    {
                        matched_slot = Some(idx);
                        break;
                    }
                    let freq = (v & CACHE_DIR_FREQ_MASK) >> CACHE_DIR_FREQ_SHIFT;
                    let seq = ptr::read_volatile(&entry.sequence_num);
                    if freq < min_freq || (freq == min_freq && seq < min_seq) {
                        min_freq = freq;
                        min_seq = seq;
                        victim_slot = idx;
                    }
                } else if empty_slot.is_none() {
                    empty_slot = Some(idx);
                }
            }

            let mut evicted: Option<(EvictedL1Entry, Option<Vec<u8>>)> = None;
            let slot = if let Some(s) = matched_slot {
                if data.len() < self.block_size {
                    let existing = &*directory_ptr.add(s);
                    let existing_off = ptr::read_volatile(&existing.offset);
                    let existing_len = ptr::read_volatile(&existing.length) as usize;
                    let existing_end = existing_off.saturating_add(existing_len as u64);
                    let new_end = offset.saturating_add(data.len() as u64);
                    if existing_off <= offset && new_end <= existing_end {
                        return (Some(s), None);
                    }
                }
                s
            } else if let Some(s) = empty_slot {
                s
            } else {
                // All 4 ways occupied: SIEVE/Clock victim selection + decay remaining ways
                let vic = &*directory_ptr.add(victim_slot);
                let vic_valid = ptr::read_volatile(&vic.valid);
                if (vic_valid & CACHE_DIR_VALID_BIT) != 0 {
                    let vic_freq =
                        ((vic_valid & CACHE_DIR_FREQ_MASK) >> CACHE_DIR_FREQ_SHIFT) as u8;
                    let vic_offset = ptr::read_volatile(&vic.offset);
                    let vic_len = ptr::read_volatile(&vic.length) as usize;
                    let vic_data = if vic_freq > 0
                        && vic_len == self.block_size
                        && (vic_offset % self.block_size as u64) == 0
                    {
                        let mut buf = vec![0u8; self.block_size];
                        let vic_ptr = data_start_ptr.add(victim_slot * self.block_size);
                        ptr::copy_nonoverlapping(vic_ptr, buf.as_mut_ptr(), self.block_size);
                        Some(buf)
                    } else {
                        None
                    };
                    evicted = Some((
                        EvictedL1Entry {
                            volume_id: ptr::read_volatile(&vic.volume_id),
                            offset: vic_offset,
                            file_object: ptr::read_volatile(&vic.file_object) as u64,
                            kernel_freq: vic_freq,
                        },
                        vic_data,
                    ));
                }
                for w in 0..4 {
                    let idx = base_slot + w;
                    if idx == victim_slot {
                        continue;
                    }
                    let entry_ptr = directory_ptr.add(idx);
                    let valid_atomic = &*(&(*entry_ptr).valid as *const u32 as *const std::sync::atomic::AtomicU32);
                    let cur = valid_atomic.load(Ordering::Relaxed);
                    if (cur & CACHE_DIR_VALID_BIT) != 0 {
                        let freq = (cur & CACHE_DIR_FREQ_MASK) >> CACHE_DIR_FREQ_SHIFT;
                        if freq > 0 {
                            let next = (cur & !CACHE_DIR_FREQ_MASK) | ((freq - 1) << CACHE_DIR_FREQ_SHIFT);
                            let _ = valid_atomic.compare_exchange(
                                cur,
                                next,
                                Ordering::Relaxed,
                                Ordering::Relaxed,
                            );
                        }
                    }
                }
                victim_slot
            };

            // 1. Invalidate slot first (prevents driver from reading partial data)
            let entry_ptr = directory_ptr.add(slot);
            ptr::write_volatile(&mut (*entry_ptr).valid, 0);
            std::sync::atomic::fence(Ordering::Release);

            // 2. Write metadata (store EXACT offset and EXACT length)
            ptr::write_volatile(&mut (*entry_ptr).offset, offset);
            ptr::write_volatile(&mut (*entry_ptr).volume_id, volume_id);
            ptr::write_volatile(&mut (*entry_ptr).slot_index, slot as u32);
            ptr::write_volatile(&mut (*entry_ptr).length, data.len() as u32);
            ptr::write_volatile(&mut (*entry_ptr).file_object, file_object as usize);

            // 3. Write data to cache data slot AT THE EXACT CHUNK OFFSET
            let slot_ptr = data_start_ptr.add(slot * self.block_size);
            ptr::copy_nonoverlapping(data.as_ptr(), slot_ptr.add(chunk_data_offset), data.len());

            // 4. Increment generation counter, then mark valid (freq=0)
            let new_seq = (*entry_ptr).sequence_num.wrapping_add(1);
            ptr::write_volatile(&mut (*entry_ptr).sequence_num, new_seq);
            std::sync::atomic::fence(Ordering::Release);
            ptr::write_volatile(&mut (*entry_ptr).valid, CACHE_DIR_VALID_BIT);

            (Some(slot), evicted)
        }
    }

    /// Snapshot all valid, full-block, non-zero L1 entries directly from shared memory
    /// using seqlock validation (Invariant I4). Eliminates the need for a duplicate user-mode MemoryPool.
    pub fn read_l1_snapshot_entries(&self) -> Vec<(u32, u64, u64, Vec<u8>)> {
        let mut out = Vec::new();
        if self.cache_capacity == 0 || self.block_size == 0 {
            return out;
        }
        let header_size = std::mem::size_of::<SharedMemHeader>();
        let desc_size = std::mem::size_of::<SharedMemBlockDesc>();
        let entry_size = std::mem::size_of::<CacheDirectoryEntry>();
        let ring_data_offset = header_size + (self.ring_capacity * desc_size);
        let cache_directory_offset = ring_data_offset + (self.ring_capacity * self.block_size);
        let l2_directory_offset = cache_directory_offset + (self.cache_capacity * entry_size);
        let cache_data_offset = l2_directory_offset + (self.l2_capacity * entry_size);

        let directory_ptr =
            (self.view_ptr as usize + cache_directory_offset) as *const CacheDirectoryEntry;
        let data_start_ptr = (self.view_ptr as usize + cache_data_offset) as *const u8;

        for idx in 0..self.cache_capacity {
            unsafe {
                let entry = &*directory_ptr.add(idx);
                let v_before = ptr::read_volatile(&entry.valid);
                if (v_before & CACHE_DIR_VALID_BIT) == 0 {
                    continue;
                }
                let seq_before = ptr::read_volatile(&entry.sequence_num);
                let vol_id = ptr::read_volatile(&entry.volume_id);
                let offset = ptr::read_volatile(&entry.offset);
                let len = ptr::read_volatile(&entry.length) as usize;
                let file_obj = ptr::read_volatile(&entry.file_object) as u64;
                if len != self.block_size
                    || (offset % self.block_size as u64) != 0
                    || file_obj == 0
                {
                    continue;
                }
                let mut buf = vec![0u8; self.block_size];
                ptr::copy_nonoverlapping(
                    data_start_ptr.add(idx * self.block_size),
                    buf.as_mut_ptr(),
                    self.block_size,
                );
                std::sync::atomic::fence(Ordering::Acquire);
                let seq_after = ptr::read_volatile(&entry.sequence_num);
                let v_after = ptr::read_volatile(&entry.valid);
                if seq_before == seq_after
                    && (v_after & CACHE_DIR_VALID_BIT) != 0
                    && !buf.iter().all(|&b| b == 0)
                {
                    out.push((vol_id, offset, file_obj, buf));
                }
            }
        }
        out
    }

    /// Lock-free 4-way lookup returning the 2-bit kernel hit counter (0..3) if valid in L1.
    pub fn read_l1_freq(&self, volume_id: u32, offset: u64, file_object: u64) -> u8 {
        let header_size = std::mem::size_of::<SharedMemHeader>();
        let desc_size = std::mem::size_of::<SharedMemBlockDesc>();
        let ring_data_offset = header_size + (self.ring_capacity * desc_size);
        let cache_directory_offset = ring_data_offset + (self.ring_capacity * self.block_size);
        let directory_ptr =
            (self.view_ptr as usize + cache_directory_offset) as *const CacheDirectoryEntry;

        let num_buckets = self.cache_capacity / 4;
        if num_buckets == 0 || self.block_size == 0 {
            return 0;
        }
        let block_idx = offset / self.block_size as u64;
        let bucket = hash_bucket(volume_id, file_object, block_idx, num_buckets);
        let base_slot = bucket * 4;

        unsafe {
            for w in 0..4 {
                let entry_ptr = directory_ptr.add(base_slot + w);
                let v = ptr::read_volatile(&(*entry_ptr).valid);
                if (v & CACHE_DIR_VALID_BIT) != 0
                    && ptr::read_volatile(&(*entry_ptr).volume_id) == volume_id
                    && (ptr::read_volatile(&(*entry_ptr).offset) / self.block_size as u64)
                        == block_idx
                    && ptr::read_volatile(&(*entry_ptr).file_object) as u64 == file_object
                {
                    return ((v & CACHE_DIR_FREQ_MASK) >> CACHE_DIR_FREQ_SHIFT) as u8;
                }
            }
        }
        0
    }

    pub fn invalidate_volume_entries(&self, volume_id: u32) -> (usize, usize) {
        let header_size = std::mem::size_of::<SharedMemHeader>();
        let desc_size = std::mem::size_of::<SharedMemBlockDesc>();
        let entry_size = std::mem::size_of::<CacheDirectoryEntry>();

        let ring_data_offset = header_size + (self.ring_capacity * desc_size);
        let cache_directory_offset = ring_data_offset + (self.ring_capacity * self.block_size);
        let l2_directory_offset = cache_directory_offset + (self.cache_capacity * entry_size);

        let l1_ptr =
            (self.view_ptr as usize + cache_directory_offset) as *mut CacheDirectoryEntry;
        let l2_ptr =
            (self.view_ptr as usize + l2_directory_offset) as *mut CacheDirectoryEntry;

        let mut l1_cleared = 0usize;
        let mut l2_cleared = 0usize;

        unsafe {
            for i in 0..self.cache_capacity {
                let entry_ptr = l1_ptr.add(i);
                if (ptr::read_volatile(&(*entry_ptr).valid) & CACHE_DIR_VALID_BIT) != 0
                    && ptr::read_volatile(&(*entry_ptr).volume_id) == volume_id
                {
                    ptr::write_volatile(&mut (*entry_ptr).valid, 0);
                    l1_cleared += 1;
                }
            }
            for i in 0..self.l2_capacity {
                let entry_ptr = l2_ptr.add(i);
                if (ptr::read_volatile(&(*entry_ptr).valid) & CACHE_DIR_VALID_BIT) != 0
                    && ptr::read_volatile(&(*entry_ptr).volume_id) == volume_id
                {
                    ptr::write_volatile(&mut (*entry_ptr).valid, 0);
                    l2_cleared += 1;
                }
            }
        }
        if l1_cleared > 0 || l2_cleared > 0 {
            std::sync::atomic::fence(Ordering::Release);
        }
        (l1_cleared, l2_cleared)
    }

    pub fn invalidate_l1_cache(&self, volume_id: u32, offset: u64, file_object: usize) {
        let header_size = std::mem::size_of::<SharedMemHeader>();
        let desc_size = std::mem::size_of::<SharedMemBlockDesc>();
        let ring_data_offset = header_size + (self.ring_capacity * desc_size);
        let cache_directory_offset = ring_data_offset + (self.ring_capacity * self.block_size);
        let directory_ptr =
            (self.view_ptr as usize + cache_directory_offset) as *mut CacheDirectoryEntry;

        let num_buckets = self.cache_capacity / 4;
        if num_buckets == 0 {
            return;
        }

        let file_object = file_object as u64;
        let block_idx = offset / self.block_size as u64;
        let bucket = hash_bucket(volume_id, file_object, block_idx, num_buckets);
        let base_slot = bucket * 4;
        let _bucket_guard = lock_bucket(&self.l1_bucket_locks[bucket & 63]);

        unsafe {
            for w in 0..4 {
                let entry_ptr = directory_ptr.add(base_slot + w);
                if (ptr::read_volatile(&(*entry_ptr).valid) & CACHE_DIR_VALID_BIT) != 0
                    && (*entry_ptr).volume_id == volume_id
                    && ((*entry_ptr).offset / self.block_size as u64) == block_idx
                    && (*entry_ptr).file_object as u64 == file_object
                {
                    ptr::write_volatile(&mut (*entry_ptr).valid, 0);
                    std::sync::atomic::fence(Ordering::Release);
                }
            }
        }
    }

    pub fn insert_l2_cache(
        &self,
        volume_id: u32,
        offset: u64,
        file_object: usize,
        l2_slot: u32,
        valid: bool,
    ) {
        self.insert_l2_cache_with_comp(volume_id, offset, file_object, l2_slot, 0, valid);
    }

    pub fn insert_l2_cache_with_comp(
        &self,
        volume_id: u32,
        offset: u64,
        file_object: usize,
        l2_slot: u32,
        comp_len: u16,
        valid: bool,
    ) {
        self.insert_l2_cache_entry(volume_id, offset, file_object, 0, l2_slot, comp_len, valid);
    }

    pub fn insert_l2_cache_entry(
        &self,
        volume_id: u32,
        offset: u64,
        file_object: usize,
        backend_id: u8,
        l2_slot: u32,
        comp_len: u16,
        valid: bool,
    ) {
        self.insert_l2_cache_entry_with_len(
            volume_id,
            offset,
            file_object,
            backend_id,
            l2_slot,
            comp_len,
            self.block_size as u32,
            valid,
        );
    }

    pub fn insert_l2_cache_entry_with_len(
        &self,
        volume_id: u32,
        offset: u64,
        file_object: usize,
        backend_id: u8,
        l2_slot: u32,
        comp_len: u16,
        valid_len: u32,
        valid: bool,
    ) {
        if self.l2_capacity == 0 {
            return;
        }
        let backend_bits = ((backend_id as u32) & 0x07) << CACHE_DIR_BACKEND_SHIFT;

        let header_size = std::mem::size_of::<SharedMemHeader>();
        let desc_size = std::mem::size_of::<SharedMemBlockDesc>();
        let entry_size = std::mem::size_of::<CacheDirectoryEntry>();

        // Safe checked offsets calculation
        let ring_data_offset = match self.ring_capacity.checked_mul(desc_size) {
            Some(val) => header_size + val,
            None => {
                tracing::error!("Overflow calculating ring_data_offset");
                return;
            }
        };
        let cache_directory_offset = match self.ring_capacity.checked_mul(self.block_size) {
            Some(val) => ring_data_offset + val,
            None => {
                tracing::error!("Overflow calculating cache_directory_offset");
                return;
            }
        };
        let l2_directory_offset = match self.cache_capacity.checked_mul(entry_size) {
            Some(val) => cache_directory_offset + val,
            None => {
                tracing::error!("Overflow calculating l2_directory_offset");
                return;
            }
        };

        let l2_directory_ptr =
            (self.view_ptr as usize + l2_directory_offset) as *mut CacheDirectoryEntry;

        let num_buckets = self.l2_capacity / 4;
        if num_buckets == 0 {
            return;
        }

        if self.block_size == 0 {
            tracing::error!("block_size is zero in insert_l2_cache");
            return;
        }

        let bucket = hash_bucket(
            volume_id,
            file_object as u64,
            offset / self.block_size as u64,
            num_buckets,
        );
        let base_slot = match bucket.checked_mul(4) {
            Some(val) => val,
            None => {
                tracing::error!("Overflow calculating base_slot: bucket={}", bucket);
                return;
            }
        };
        let _bucket_guard = lock_bucket(&self.l2_bucket_locks[bucket & 63]);

        unsafe {
            // If invalidating, we must find the entry that has this l2_slot and invalidate it
            if !valid {
                for i in 0..4 {
                    let idx = match base_slot.checked_add(i) {
                        Some(val) => val,
                        None => continue,
                    };
                    if idx >= self.l2_capacity {
                        tracing::error!("idx {} out of bounds for l2_capacity {}", idx, self.l2_capacity);
                        continue;
                    }
                    let entry = &mut *l2_directory_ptr.add(idx);
                    if (ptr::read_volatile(&entry.valid) & CACHE_DIR_VALID_BIT) != 0
                        && entry.volume_id == volume_id
                        && entry.offset == offset
                        && entry.file_object as usize == file_object
                    {
                        ptr::write_volatile(&mut (*entry).valid, 0);
                        std::sync::atomic::fence(Ordering::Release);
                        break;
                    }
                }
                return;
            }

            let mut target_idx = base_slot;
            let mut found_empty = false;

            // Try to find exact match or empty slot
            for i in 0..4 {
                let idx = match base_slot.checked_add(i) {
                    Some(val) => val,
                    None => continue,
                };
                if idx >= self.l2_capacity {
                    tracing::error!("idx {} out of bounds for l2_capacity {}", idx, self.l2_capacity);
                    continue;
                }
                let entry = &mut *l2_directory_ptr.add(idx);
                let v = ptr::read_volatile(&entry.valid);
                if (v & CACHE_DIR_VALID_BIT) != 0
                    && entry.volume_id == volume_id
                    && entry.offset == offset
                    && entry.file_object as usize == file_object
                {
                    target_idx = idx;
                    found_empty = true;
                    break;
                } else if (v & CACHE_DIR_VALID_BIT) == 0 {
                    target_idx = idx;
                    found_empty = true;
                }
            }

            // If no empty slot and no match, evict lowest 2-bit kernel freq (tie-break: lowest sequence_num)
            if !found_empty {
                let mut min_freq = u32::MAX;
                let mut min_seq = u64::MAX;
                for i in 0..4 {
                    let idx = match base_slot.checked_add(i) {
                        Some(val) => val,
                        None => continue,
                    };
                    if idx >= self.l2_capacity {
                        tracing::error!("idx {} out of bounds for l2_capacity {}", idx, self.l2_capacity);
                        continue;
                    }
                    let entry = &*l2_directory_ptr.add(idx);
                    let freq = (ptr::read_volatile(&entry.valid) & CACHE_DIR_FREQ_MASK)
                        >> CACHE_DIR_FREQ_SHIFT;
                    let seq = ptr::read_volatile(&entry.sequence_num);
                    if freq < min_freq || (freq == min_freq && seq < min_seq) {
                        min_freq = freq;
                        min_seq = seq;
                        target_idx = idx;
                    }
                }
            }

            if target_idx >= self.l2_capacity {
                tracing::error!("target_idx {} out of bounds for l2_capacity {}", target_idx, self.l2_capacity);
                return;
            }
            let entry_ptr = l2_directory_ptr.add(target_idx);

            // Invalidate first
            ptr::write_volatile(&mut (*entry_ptr).valid, 0);
            std::sync::atomic::fence(Ordering::Release);

            // Write metadata
            ptr::write_volatile(&mut (*entry_ptr).offset, offset);
            ptr::write_volatile(&mut (*entry_ptr).volume_id, volume_id);
            ptr::write_volatile(&mut (*entry_ptr).slot_index, l2_slot);
            let entry_len = if valid_len == 0 || (valid_len as usize) > self.block_size {
                self.block_size as u32
            } else {
                valid_len
            };
            ptr::write_volatile(&mut (*entry_ptr).length, entry_len);
            ptr::write_volatile(&mut (*entry_ptr).file_object, file_object as usize);

            // Increment generation counter, then mark valid with optional LZ4 length & backend ID metadata
            let new_seq = (*entry_ptr).sequence_num.wrapping_add(1);
            ptr::write_volatile(&mut (*entry_ptr).sequence_num, new_seq);
            std::sync::atomic::fence(Ordering::Release);
            let valid_word = if comp_len > 0 {
                CACHE_DIR_VALID_BIT
                    | CACHE_DIR_COMPRESSED_BIT
                    | ((comp_len as u32) << CACHE_DIR_COMP_LEN_SHIFT)
                    | backend_bits
            } else {
                CACHE_DIR_VALID_BIT | backend_bits
            };
            ptr::write_volatile(&mut (*entry_ptr).valid, valid_word);
        }
    }

    /// Reset the 2-bit kernel hit counter back to 0 on an L2 directory entry while
    /// preserving valid, compressed, comp_len, and backend bits, so a re-accessed L2
    /// block automatically re-promotes into L1 RAM after earlier L1 eviction.
    pub fn reset_l2_freq(&self, volume_id: u32, offset: u64, file_object: u64) {
        if self.l2_capacity == 0 || self.block_size == 0 {
            return;
        }
        let header_size = std::mem::size_of::<SharedMemHeader>();
        let desc_size = std::mem::size_of::<SharedMemBlockDesc>();
        let entry_size = std::mem::size_of::<CacheDirectoryEntry>();
        let l2_directory_offset = header_size
            + (self.ring_capacity * desc_size)
            + (self.ring_capacity * self.block_size)
            + (self.cache_capacity * entry_size);
        let l2_directory_ptr =
            (self.view_ptr as usize + l2_directory_offset) as *mut CacheDirectoryEntry;
        let num_buckets = self.l2_capacity / 4;
        if num_buckets == 0 {
            return;
        }
        let block_idx = offset / self.block_size as u64;
        let bucket = hash_bucket(volume_id, file_object, block_idx, num_buckets);
        let base_slot = bucket * 4;

        unsafe {
            for w in 0..4 {
                let idx = base_slot + w;
                if idx >= self.l2_capacity {
                    break;
                }
                let entry_ptr = l2_directory_ptr.add(idx);
                let valid_atomic =
                    &*(&(*entry_ptr).valid as *const u32 as *const std::sync::atomic::AtomicU32);
                let cur = valid_atomic.load(Ordering::Relaxed);
                if (cur & CACHE_DIR_VALID_BIT) != 0
                    && ptr::read_volatile(&(*entry_ptr).volume_id) == volume_id
                    && (ptr::read_volatile(&(*entry_ptr).offset) / self.block_size as u64)
                        == block_idx
                    && ptr::read_volatile(&(*entry_ptr).file_object) as u64 == file_object
                {
                    if (cur & CACHE_DIR_FREQ_MASK) != 0 {
                        let next = cur & !CACHE_DIR_FREQ_MASK;
                        let _ = valid_atomic.compare_exchange(
                            cur,
                            next,
                            Ordering::Release,
                            Ordering::Relaxed,
                        );
                    }
                    break;
                }
            }
        }
    }

    /// Invalidate all kernel L2 directory entries belonging to a specific backend ID (`0..7`).
    pub fn invalidate_l2_backend(&self, backend_id: u8) {
        if self.l2_capacity == 0 {
            return;
        }
        let header_size = std::mem::size_of::<SharedMemHeader>();
        let desc_size = std::mem::size_of::<SharedMemBlockDesc>();
        let entry_size = std::mem::size_of::<CacheDirectoryEntry>();
        let l2_directory_offset = header_size
            + self.ring_capacity * desc_size
            + self.ring_capacity * self.block_size
            + self.cache_capacity * entry_size;
        let l2_directory_ptr =
            (self.view_ptr as usize + l2_directory_offset) as *mut CacheDirectoryEntry;
        let target = (backend_id as u32) & 0x07;
        unsafe {
            for i in 0..self.l2_capacity {
                let entry_ptr = l2_directory_ptr.add(i);
                let v = ptr::read_volatile(&(*entry_ptr).valid);
                if (v & CACHE_DIR_VALID_BIT) != 0
                    && ((v & CACHE_DIR_BACKEND_MASK) >> CACHE_DIR_BACKEND_SHIFT) == target
                {
                    ptr::write_volatile(&mut (*entry_ptr).valid, 0);
                }
            }
            std::sync::atomic::fence(Ordering::Release);
        }
    }
}

impl Drop for SharedMemoryRing {
    fn drop(&mut self) {
        unsafe {
            let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.view_ptr,
            });
            let _ = CloseHandle(self.section_handle);
            let _ = CloseHandle(self.data_event);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messages::ConnectionContext;

    #[test]
    fn test_shared_mem_struct_layouts_match_kernel_header() {
        assert_eq!(std::mem::size_of::<SharedMemHeader>(), 80);
        assert_eq!(std::mem::offset_of!(SharedMemHeader, head), 0);
        assert_eq!(std::mem::offset_of!(SharedMemHeader, tail), 8);
        assert_eq!(std::mem::offset_of!(SharedMemHeader, capacity), 16);
        assert_eq!(std::mem::offset_of!(SharedMemHeader, block_size), 20);
        assert_eq!(std::mem::offset_of!(SharedMemHeader, volume_bitmap), 24);
        assert_eq!(std::mem::offset_of!(SharedMemHeader, ring_capacity), 28);
        assert_eq!(std::mem::offset_of!(SharedMemHeader, perf_counter_freq), 32);
        assert_eq!(std::mem::offset_of!(SharedMemHeader, cached_hits), 40);
        assert_eq!(std::mem::offset_of!(SharedMemHeader, cached_reads_total), 48);
        assert_eq!(std::mem::offset_of!(SharedMemHeader, cached_writes_total), 56);
        assert_eq!(std::mem::offset_of!(SharedMemHeader, write_back_enabled), 64);
        assert_eq!(std::mem::offset_of!(SharedMemHeader, dirty_count), 68);
        assert_eq!(std::mem::offset_of!(SharedMemHeader, l2_capacity), 72);
        assert_eq!(std::mem::offset_of!(SharedMemHeader, reserved), 76);

        assert_eq!(std::mem::size_of::<SharedMemBlockDesc>(), 64);
        assert_eq!(std::mem::offset_of!(SharedMemBlockDesc, sequence_num), 0);
        assert_eq!(std::mem::offset_of!(SharedMemBlockDesc, volume_id), 8);
        assert_eq!(std::mem::offset_of!(SharedMemBlockDesc, flags), 12);
        assert_eq!(std::mem::offset_of!(SharedMemBlockDesc, offset), 16);
        assert_eq!(std::mem::offset_of!(SharedMemBlockDesc, length), 24);
        assert_eq!(std::mem::offset_of!(SharedMemBlockDesc, status), 28);
        assert_eq!(std::mem::offset_of!(SharedMemBlockDesc, pre_op_tick), 32);
        assert_eq!(std::mem::offset_of!(SharedMemBlockDesc, post_op_tick), 40);
        assert_eq!(std::mem::offset_of!(SharedMemBlockDesc, file_object), 48);
        assert_eq!(std::mem::offset_of!(SharedMemBlockDesc, crc32), 56);
        assert_eq!(std::mem::offset_of!(SharedMemBlockDesc, padding), 60);

        assert_eq!(std::mem::size_of::<CacheDirectoryEntry>(), 40);
        assert_eq!(std::mem::offset_of!(CacheDirectoryEntry, offset), 0);
        assert_eq!(std::mem::offset_of!(CacheDirectoryEntry, volume_id), 8);
        assert_eq!(std::mem::offset_of!(CacheDirectoryEntry, slot_index), 12);
        assert_eq!(std::mem::offset_of!(CacheDirectoryEntry, valid), 16);
        assert_eq!(std::mem::offset_of!(CacheDirectoryEntry, length), 20);
        assert_eq!(std::mem::offset_of!(CacheDirectoryEntry, sequence_num), 24);
        assert_eq!(std::mem::offset_of!(CacheDirectoryEntry, file_object), 32);

        assert_eq!(std::mem::size_of::<ConnectionContext>(), 656);
    }

    #[test]
    fn test_hash_bucket_distributes_offset_zero_files() {
        let mut distinct = std::collections::HashSet::new();
        for file_id in 1u64..=32 {
            distinct.insert(hash_bucket(4, file_id, 0, 4096));
        }
        assert!(
            distinct.len() >= 28,
            "expected wide distribution, got {}",
            distinct.len()
        );
        assert_eq!(hash_bucket(4, 1, 0, 4096), hash_bucket(4, 1, 0, 4096));
    }

    #[test]
    fn test_io_class_from_flags() {
        assert_eq!(IoClass::from_flags(0), IoClass::Normal);
        assert_eq!(IoClass::from_flags(0x01), IoClass::Normal);
        assert_eq!(IoClass::from_flags(0x03 | (1 << 4)), IoClass::SystemCode);
        assert_eq!(IoClass::from_flags(0x00 | (2 << 4)), IoClass::GameAndShader);
        assert_eq!(IoClass::from_flags(0x02 | (3 << 4)), IoClass::SmallRandomMeta);
        assert_eq!(IoClass::from_flags(0x01 | (4 << 4)), IoClass::BypassL2);
        // Unknown class value safely falls back to Normal
        assert_eq!(IoClass::from_flags(0x0F | (15 << 4)), IoClass::Normal);
    }

    #[test]
    fn test_cache_dir_valid_and_freq_bits() {
        for freq in 0u32..=3 {
            let v = CACHE_DIR_VALID_BIT | (freq << CACHE_DIR_FREQ_SHIFT);
            assert_ne!(v & CACHE_DIR_VALID_BIT, 0);
            assert_eq!((v & CACHE_DIR_FREQ_MASK) >> CACHE_DIR_FREQ_SHIFT, freq);
            // Invalidating clears bit 0
            assert_eq!((0u32) & CACHE_DIR_VALID_BIT, 0);
        }
    }

    #[test]
    fn test_cache_dir_comp_bits_preserve_on_freq_bump() {
        let comp_len = 18_432u32;
        let base = CACHE_DIR_VALID_BIT
            | CACHE_DIR_COMPRESSED_BIT
            | (comp_len << CACHE_DIR_COMP_LEN_SHIFT);
        assert_ne!(base & CACHE_DIR_VALID_BIT, 0);
        assert_ne!(base & CACHE_DIR_COMPRESSED_BIT, 0);
        assert_eq!((base & CACHE_DIR_COMP_LEN_MASK) >> CACHE_DIR_COMP_LEN_SHIFT, comp_len);
        assert_eq!((base & CACHE_DIR_FREQ_MASK) >> CACHE_DIR_FREQ_SHIFT, 0);

        for freq in 1u32..=3 {
            let bumped = (base & !CACHE_DIR_FREQ_MASK) | (freq << CACHE_DIR_FREQ_SHIFT);
            assert_ne!(bumped & CACHE_DIR_VALID_BIT, 0);
            assert_ne!(bumped & CACHE_DIR_COMPRESSED_BIT, 0);
            assert_eq!((bumped & CACHE_DIR_FREQ_MASK) >> CACHE_DIR_FREQ_SHIFT, freq);
            assert_eq!((bumped & CACHE_DIR_COMP_LEN_MASK) >> CACHE_DIR_COMP_LEN_SHIFT, comp_len);
        }
    }

    #[test]
    fn test_cache_dir_backend_bits_isolated_from_freq_and_comp() {
        for backend in 0u32..(MAX_L2_BACKENDS as u32) {
            let comp_len = 65_535u32;
            let word = CACHE_DIR_VALID_BIT
                | CACHE_DIR_COMPRESSED_BIT
                | (comp_len << CACHE_DIR_COMP_LEN_SHIFT)
                | (backend << CACHE_DIR_BACKEND_SHIFT);
            assert_eq!((word & CACHE_DIR_BACKEND_MASK) >> CACHE_DIR_BACKEND_SHIFT, backend);
            assert_eq!((word & CACHE_DIR_COMP_LEN_MASK) >> CACHE_DIR_COMP_LEN_SHIFT, comp_len);
            assert_eq!(word & 0x8000_0000, 0);
            let freq_bumped = (word & !CACHE_DIR_FREQ_MASK) | (3 << CACHE_DIR_FREQ_SHIFT);
            assert_eq!((freq_bumped & CACHE_DIR_BACKEND_MASK) >> CACHE_DIR_BACKEND_SHIFT, backend);
            assert_eq!((freq_bumped & CACHE_DIR_COMP_LEN_MASK) >> CACHE_DIR_COMP_LEN_SHIFT, comp_len);
            assert_eq!((freq_bumped & CACHE_DIR_FREQ_MASK) >> CACHE_DIR_FREQ_SHIFT, 3);
        }
    }

    #[test]
    fn test_invalidate_volume_entries_only_clears_target_volume() {
        let block_size = 64usize;
        let ring_capacity = 2usize;
        let cache_capacity = 8usize;
        let l2_capacity = 8usize;
        let total_size = std::mem::size_of::<SharedMemHeader>()
            + ring_capacity * std::mem::size_of::<SharedMemBlockDesc>()
            + ring_capacity * block_size
            + (cache_capacity + l2_capacity) * std::mem::size_of::<CacheDirectoryEntry>()
            + cache_capacity * block_size;
        let mut backing = vec![0u8; total_size];
        let ring = SharedMemoryRing {
            section_handle: HANDLE::default(),
            view_ptr: backing.as_mut_ptr() as *mut std::ffi::c_void,
            ring_capacity,
            cache_capacity,
            l2_capacity,
            block_size,
            data_event: HANDLE::default(),
            event_name: String::new(),
            pop_lock: Mutex::new(()),
            l1_bucket_locks: make_bucket_locks(),
            l2_bucket_locks: make_bucket_locks(),
        };

        let header_size = std::mem::size_of::<SharedMemHeader>();
        let desc_size = std::mem::size_of::<SharedMemBlockDesc>();
        let ring_data_offset = header_size + (ring_capacity * desc_size);
        let cache_directory_offset = ring_data_offset + (ring_capacity * block_size);
        let l2_directory_offset =
            cache_directory_offset + (cache_capacity * std::mem::size_of::<CacheDirectoryEntry>());

        unsafe {
            let l1_ptr =
                (ring.view_ptr as usize + cache_directory_offset) as *mut CacheDirectoryEntry;
            let l2_ptr =
                (ring.view_ptr as usize + l2_directory_offset) as *mut CacheDirectoryEntry;
            // vol 3 = D, vol 4 = E
            (*l1_ptr.add(0)).volume_id = 3;
            (*l1_ptr.add(0)).valid = CACHE_DIR_VALID_BIT;
            (*l1_ptr.add(1)).volume_id = 4;
            (*l1_ptr.add(1)).valid = CACHE_DIR_VALID_BIT;
            (*l2_ptr.add(0)).volume_id = 3;
            (*l2_ptr.add(0)).valid = CACHE_DIR_VALID_BIT;
            (*l2_ptr.add(2)).volume_id = 4;
            (*l2_ptr.add(2)).valid = CACHE_DIR_VALID_BIT;
            (*l2_ptr.add(3)).volume_id = 4;
            (*l2_ptr.add(3)).valid = CACHE_DIR_VALID_BIT;

            let (l1_c, l2_c) = ring.invalidate_volume_entries(4);
            assert_eq!((l1_c, l2_c), (1, 2));
            assert_eq!((*l1_ptr.add(0)).valid & CACHE_DIR_VALID_BIT, 1);
            assert_eq!((*l1_ptr.add(1)).valid & CACHE_DIR_VALID_BIT, 0);
            assert_eq!((*l2_ptr.add(0)).valid & CACHE_DIR_VALID_BIT, 1);
            assert_eq!((*l2_ptr.add(2)).valid & CACHE_DIR_VALID_BIT, 0);
            assert_eq!((*l2_ptr.add(3)).valid & CACHE_DIR_VALID_BIT, 0);
        }
    }

    #[test]
    fn test_reset_l2_freq_preserves_backend_and_comp_bits() {
        let block_size = 64usize;
        let ring_capacity = 2usize;
        let cache_capacity = 8usize;
        let l2_capacity = 8usize;
        let total_size = std::mem::size_of::<SharedMemHeader>()
            + ring_capacity * std::mem::size_of::<SharedMemBlockDesc>()
            + ring_capacity * block_size
            + (cache_capacity + l2_capacity) * std::mem::size_of::<CacheDirectoryEntry>()
            + cache_capacity * block_size;
        let mut backing = vec![0u8; total_size];
        let ring = SharedMemoryRing {
            section_handle: HANDLE::default(),
            view_ptr: backing.as_mut_ptr() as *mut std::ffi::c_void,
            ring_capacity,
            cache_capacity,
            l2_capacity,
            block_size,
            data_event: HANDLE::default(),
            event_name: String::new(),
            pop_lock: Mutex::new(()),
            l1_bucket_locks: make_bucket_locks(),
            l2_bucket_locks: make_bucket_locks(),
        };

        let comp_len = 1234u16;
        let backend_id = 3u8;
        ring.insert_l2_cache_entry(4, 128, 777, backend_id, 42, comp_len, true);

        let header_size = std::mem::size_of::<SharedMemHeader>();
        let desc_size = std::mem::size_of::<SharedMemBlockDesc>();
        let l2_directory_offset = header_size
            + (ring_capacity * desc_size)
            + (ring_capacity * block_size)
            + (cache_capacity * std::mem::size_of::<CacheDirectoryEntry>());
        let bucket = hash_bucket(4, 777, 128 / block_size as u64, l2_capacity / 4);
        unsafe {
            let l2_ptr =
                (ring.view_ptr as usize + l2_directory_offset) as *mut CacheDirectoryEntry;
            let mut found_idx = None;
            for w in 0..4 {
                let idx = bucket * 4 + w;
                if ((*l2_ptr.add(idx)).valid & CACHE_DIR_VALID_BIT) != 0 {
                    found_idx = Some(idx);
                    break;
                }
            }
            let entry = &mut *l2_ptr.add(found_idx.expect("inserted L2 entry not found"));
            entry.valid |= 3u32 << CACHE_DIR_FREQ_SHIFT;
            assert_eq!((entry.valid & CACHE_DIR_FREQ_MASK) >> CACHE_DIR_FREQ_SHIFT, 3);

            ring.reset_l2_freq(4, 128, 777);

            let v = entry.valid;
            assert_ne!(v & CACHE_DIR_VALID_BIT, 0);
            assert_ne!(v & CACHE_DIR_COMPRESSED_BIT, 0);
            assert_eq!((v & CACHE_DIR_FREQ_MASK) >> CACHE_DIR_FREQ_SHIFT, 0);
            assert_eq!((v & CACHE_DIR_COMP_LEN_MASK) >> CACHE_DIR_COMP_LEN_SHIFT, comp_len as u32);
            assert_eq!((v & CACHE_DIR_BACKEND_MASK) >> CACHE_DIR_BACKEND_SHIFT, backend_id as u32);
        }
    }

    #[test]
    fn test_insert_l1_returning_slot_and_snapshot_roundtrip() {
        let block_size = 64usize;
        let ring_capacity = 2usize;
        let cache_capacity = 4usize; // 1 bucket, 4 ways
        let l2_capacity = 4usize;
        let total_size = std::mem::size_of::<SharedMemHeader>()
            + ring_capacity * std::mem::size_of::<SharedMemBlockDesc>()
            + ring_capacity * block_size
            + (cache_capacity + l2_capacity) * std::mem::size_of::<CacheDirectoryEntry>()
            + cache_capacity * block_size;
        let mut backing = vec![0u8; total_size];
        let ring = SharedMemoryRing {
            section_handle: HANDLE::default(),
            view_ptr: backing.as_mut_ptr() as *mut std::ffi::c_void,
            ring_capacity,
            cache_capacity,
            l2_capacity,
            block_size,
            data_event: HANDLE::default(),
            event_name: String::new(),
            pop_lock: Mutex::new(()),
            l1_bucket_locks: make_bucket_locks(),
            l2_bucket_locks: make_bucket_locks(),
        };

        let make_block = |b: u8| vec![b; block_size];
        // Fill all 4 ways in bucket 0 with distinct file_objects mapping to bucket 0
        let mut slots = Vec::new();
        for i in 1usize..=4 {
            let (slot, ev) = ring.insert_l1_cache_returning_slot(4, 0, &make_block(i as u8), i);
            assert!(slot.is_some());
            assert!(ev.is_none());
            slots.push(slot.unwrap());
        }

        // Snapshot should contain all 4 non-zero full blocks
        let snap = ring.read_l1_snapshot_entries();
        assert_eq!(snap.len(), 4);

        // Cold eviction (freq == 0): returns evicted entry with data=None
        let (_, ev_cold) = ring.insert_l1_cache_returning_slot(4, 0, &make_block(5), 5);
        let (ev_meta, ev_bytes) = ev_cold.expect("expected eviction on 5th insert");
        assert_eq!(ev_meta.kernel_freq, 0);
        assert!(ev_bytes.is_none());

        // Bump freq on all 4 ways so next eviction returns victim bytes
        let header_size = std::mem::size_of::<SharedMemHeader>();
        let desc_size = std::mem::size_of::<SharedMemBlockDesc>();
        let dir_off = header_size + ring_capacity * desc_size + ring_capacity * block_size;
        unsafe {
            let dir_ptr = (ring.view_ptr as usize + dir_off) as *mut CacheDirectoryEntry;
            for w in 0..4 {
                (*dir_ptr.add(w)).valid |= 2u32 << CACHE_DIR_FREQ_SHIFT;
            }
        }
        let (_, ev_hot) = ring.insert_l1_cache_returning_slot(4, 0, &make_block(6), 6);
        let (ev_meta2, ev_bytes2) = ev_hot.expect("expected hot eviction");
        assert_eq!(ev_meta2.kernel_freq, 2);
        let bytes = ev_bytes2.expect("expected victim bytes for kernel_freq > 0");
        assert_eq!(bytes.len(), block_size);
        assert_eq!(bytes, make_block(ev_meta2.file_object as u8));
    }

    #[test]
    fn test_insert_l2_cache_entry_with_len_stores_exact_subblock_length() {
        let block_size = 65536usize;
        let ring_capacity = 4usize;
        let cache_capacity = 4usize;
        let l2_capacity = 4usize;
        let total_size = std::mem::size_of::<SharedMemHeader>()
            + ring_capacity * std::mem::size_of::<SharedMemBlockDesc>()
            + ring_capacity * block_size
            + (cache_capacity + l2_capacity) * std::mem::size_of::<CacheDirectoryEntry>()
            + cache_capacity * block_size;
        let mut backing = vec![0u8; total_size];
        let ring = SharedMemoryRing {
            section_handle: HANDLE::default(),
            view_ptr: backing.as_mut_ptr() as *mut std::ffi::c_void,
            ring_capacity,
            cache_capacity,
            l2_capacity,
            block_size,
            data_event: HANDLE::default(),
            event_name: String::new(),
            pop_lock: Mutex::new(()),
            l1_bucket_locks: make_bucket_locks(),
            l2_bucket_locks: make_bucket_locks(),
        };

        ring.insert_l2_cache_entry_with_len(3, 0, 0x1234, 0, 7, 0, 12_345, true);

        let l2_dir_off = std::mem::size_of::<SharedMemHeader>()
            + ring_capacity * std::mem::size_of::<SharedMemBlockDesc>()
            + ring_capacity * block_size
            + cache_capacity * std::mem::size_of::<CacheDirectoryEntry>();
        let mut found_len = 0u32;
        unsafe {
            let l2_ptr = (ring.view_ptr as usize + l2_dir_off) as *const CacheDirectoryEntry;
            for w in 0..4 {
                let e = &*l2_ptr.add(w);
                if (e.valid & CACHE_DIR_VALID_BIT) != 0 && e.file_object == 0x1234 {
                    found_len = e.length;
                    break;
                }
            }
        }
        assert_eq!(found_len, 12_345);
    }

    #[test]
    fn test_peek_batch_and_commit_tail_defers_tail_until_commit() {
        let block_size = 64usize;
        let ring_capacity = 4usize;
        let cache_capacity = 4usize;
        let l2_capacity = 4usize;
        let total_size = std::mem::size_of::<SharedMemHeader>()
            + ring_capacity * std::mem::size_of::<SharedMemBlockDesc>()
            + ring_capacity * block_size
            + (cache_capacity + l2_capacity) * std::mem::size_of::<CacheDirectoryEntry>()
            + cache_capacity * block_size;
        let mut backing = vec![0u8; total_size];
        let ring = SharedMemoryRing {
            section_handle: HANDLE::default(),
            view_ptr: backing.as_mut_ptr() as *mut std::ffi::c_void,
            ring_capacity,
            cache_capacity,
            l2_capacity,
            block_size,
            data_event: HANDLE::default(),
            event_name: String::new(),
            pop_lock: Mutex::new(()),
            l1_bucket_locks: make_bucket_locks(),
            l2_bucket_locks: make_bucket_locks(),
        };

        let header_size = std::mem::size_of::<SharedMemHeader>();
        let desc_size = std::mem::size_of::<SharedMemBlockDesc>();
        unsafe {
            let hdr = ring.view_ptr as *mut SharedMemHeader;
            let descs = (ring.view_ptr as usize + header_size) as *mut SharedMemBlockDesc;
            let data = (ring.view_ptr as usize + header_size + ring_capacity * desc_size) as *mut u8;
            for i in 0..3usize {
                (*descs.add(i)).volume_id = 4;
                (*descs.add(i)).offset = (i * block_size) as u64;
                (*descs.add(i)).length = block_size as u32;
                (*descs.add(i)).flags = if i == 2 { 0x08 } else { 0 };
                (*descs.add(i)).status = if i == 2 { 9 } else { 1 };
                (*descs.add(i)).file_object = 0xCAFE;
                ptr::write_bytes(data.add(i * block_size), (i + 1) as u8, block_size);
            }
            (*hdr).head = 3;
            (*hdr).tail = 0;

            let (batch, new_tail) = ring.peek_batch(2);
            assert_eq!(batch.len(), 2);
            assert_eq!(new_tail, 2);
            // Tail must NOT advance before commit_tail
            assert_eq!((*hdr).tail, 0);
            assert_eq!(batch[0].1[0], 1);
            assert_eq!(batch[1].1[0], 2);
            // Lookahead from new_tail sees item 2's pending INVALIDATE epoch
            assert_eq!(ring.max_pending_invalidation_epoch_from(new_tail, 4, 0xCAFE), Some(9));

            ring.commit_tail(new_tail);
            assert_eq!((*hdr).tail, 2);

            let (batch2, new_tail2) = ring.peek_batch(4);
            assert_eq!(batch2.len(), 1);
            assert_eq!(new_tail2, 3);
            assert_eq!(batch2[0].0.flags, 0x08);
            ring.commit_tail(new_tail2);
            assert_eq!((*hdr).tail, 3);

            let (empty, same_tail) = ring.peek_batch(4);
            assert!(empty.is_empty());
            assert_eq!(same_tail, 3);
        }
    }

    #[test]
    fn test_shared_mem_concurrent_l1_l2_bucket_writes() {
        let block_size = 64usize;
        let ring_capacity = 2usize;
        let cache_capacity = 4usize; // single bucket -> maximum contention
        let l2_capacity = 4usize;    // single bucket -> maximum contention
        let total_size = std::mem::size_of::<SharedMemHeader>()
            + ring_capacity * std::mem::size_of::<SharedMemBlockDesc>()
            + ring_capacity * block_size
            + (cache_capacity + l2_capacity) * std::mem::size_of::<CacheDirectoryEntry>()
            + cache_capacity * block_size;
        let mut backing = vec![0u8; total_size];
        let ring = std::sync::Arc::new(SharedMemoryRing {
            section_handle: HANDLE::default(),
            view_ptr: backing.as_mut_ptr() as *mut std::ffi::c_void,
            ring_capacity,
            cache_capacity,
            l2_capacity,
            block_size,
            data_event: HANDLE::default(),
            event_name: String::new(),
            pop_lock: Mutex::new(()),
            l1_bucket_locks: make_bucket_locks(),
            l2_bucket_locks: make_bucket_locks(),
        });

        std::thread::scope(|s| {
            for t in 0..8u64 {
                let r = ring.clone();
                s.spawn(move || {
                    for i in 0..200u64 {
                        let fo = (t * 1000 + (i % 6) + 1) as usize;
                        let payload = vec![(t as u8).wrapping_add(1); block_size];
                        let _ = r.insert_l1_cache_returning_slot(4, 0, &payload, fo);
                        r.insert_l2_cache_entry_with_len(
                            4,
                            0,
                            fo,
                            (t % 4) as u8,
                            i as u32,
                            0,
                            block_size as u32,
                            i % 5 != 0,
                        );
                        if i % 7 == 0 {
                            r.invalidate_l1_cache(4, 0, fo);
                        }
                    }
                });
            }
        });

        let snap = ring.read_l1_snapshot_entries();
        assert!(snap.len() <= cache_capacity);
        for (vol, off, fo, bytes) in snap {
            assert_eq!(vol, 4);
            assert_eq!(off, 0);
            assert_ne!(fo, 0);
            assert_eq!(bytes.len(), block_size);
            let b0 = bytes[0];
            assert!(bytes.iter().all(|&b| b == b0));
        }
    }

    #[test]
    fn test_insert_l1_subblock_does_not_shrink_wider_entry() {
        let block_size = 64usize;
        let ring_capacity = 2usize;
        let cache_capacity = 4usize;
        let l2_capacity = 4usize;
        let total_size = std::mem::size_of::<SharedMemHeader>()
            + ring_capacity * std::mem::size_of::<SharedMemBlockDesc>()
            + ring_capacity * block_size
            + (cache_capacity + l2_capacity) * std::mem::size_of::<CacheDirectoryEntry>()
            + cache_capacity * block_size;
        let mut backing = vec![0u8; total_size];
        let ring = SharedMemoryRing {
            section_handle: HANDLE::default(),
            view_ptr: backing.as_mut_ptr() as *mut std::ffi::c_void,
            ring_capacity,
            cache_capacity,
            l2_capacity,
            block_size,
            data_event: HANDLE::default(),
            event_name: String::new(),
            pop_lock: Mutex::new(()),
            l1_bucket_locks: make_bucket_locks(),
            l2_bucket_locks: make_bucket_locks(),
        };

        // 1. Insert full 64B block for file 0x101, then insert 16B sub-block at offset 16.
        //    The full entry must stay intact (not shrunk to 16B).
        let full = vec![0xAAu8; block_size];
        let (slot_full, ev1) = ring.insert_l1_cache_returning_slot(4, 0, &full, 0x101);
        assert!(slot_full.is_some());
        assert!(ev1.is_none());

        let sub = vec![0xBBu8; 16];
        let (slot_sub, ev2) = ring.insert_l1_cache_returning_slot(4, 16, &sub, 0x101);
        assert_eq!(slot_sub, slot_full);
        assert!(ev2.is_none());

        let snap = ring.read_l1_snapshot_entries();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].0, 4);
        assert_eq!(snap[0].1, 0);
        assert_eq!(snap[0].2, 0x101);
        assert_eq!(snap[0].3, full);

        // 2. Insert 16B sub-block at offset 16 into an empty slot for file 0x202.
        //    Verify metadata stores exact offset=16, length=16 and bytes sit at offset 16.
        let sub2 = vec![0xCCu8; 16];
        let (slot2, ev3) = ring.insert_l1_cache_returning_slot(4, 16, &sub2, 0x202);
        let s2 = slot2.expect("sub-block insert must return slot");
        assert!(ev3.is_none());

        let header_size = std::mem::size_of::<SharedMemHeader>();
        let desc_size = std::mem::size_of::<SharedMemBlockDesc>();
        let entry_size = std::mem::size_of::<CacheDirectoryEntry>();
        let cache_dir_off = header_size + ring_capacity * desc_size + ring_capacity * block_size;
        let cache_data_off = cache_dir_off + (cache_capacity + l2_capacity) * entry_size;
        unsafe {
            let dir_ptr = (ring.view_ptr as usize + cache_dir_off) as *const CacheDirectoryEntry;
            let entry = &*dir_ptr.add(s2);
            assert_eq!(entry.volume_id, 4);
            assert_eq!(entry.offset, 16);
            assert_eq!(entry.length, 16);
            assert_eq!(entry.file_object, 0x202);
            let data_ptr = (ring.view_ptr as usize + cache_data_off + s2 * block_size) as *const u8;
            let slice = std::slice::from_raw_parts(data_ptr.add(16), 16);
            assert_eq!(slice, &sub2[..]);
        }
    }
}
