use anyhow::{anyhow, Result};
use std::ptr;
use std::sync::atomic::Ordering;
use std::sync::Mutex;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, FILE_MAP_ALL_ACCESS,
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

pub const NOVACACHE_TELEMETRY_MAGIC: u32 = 0x4E43_544D;
pub const NOVACACHE_TELEMETRY_VERSION: u32 = 3;

/// Optional 64-byte-aligned telemetry tail appended after `CacheData`.
/// Must match `SHARED_MEM_TELEMETRY_TAIL` in `driver/novacache/Novacache.h` byte-for-byte.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct SharedMemTelemetryTail {
    pub magic: u32,
    pub version: u32,
    pub l1_hit_irps: u64,
    pub l1_hit_bytes: u64,
    pub l1_hit_ticks: u64,
    pub l2_hit_irps: u64,
    pub l2_hit_bytes: u64,
    pub l2_hit_ticks: u64,
    pub miss_irps: u64,
    pub miss_bytes: u64,
    pub miss_ticks: u64,
    pub phys_miss_irps: u64,
    pub phys_miss_bytes: u64,
    pub phys_miss_ticks: u64,
    pub large_phys_miss_bytes: u64,
    pub large_phys_miss_ticks: u64,
    pub external_disk_io_seq: u64,
    pub last_external_io_tick: u64,
    pub paging_read_irps: u64,
    pub paging_read_bytes: u64,
    pub oversized_read_irps: u64,
    pub oversized_read_bytes: u64,
    pub paging_l1_hit_irps: u64,
    pub paging_l1_hit_bytes: u64,
    pub paging_l2_hit_irps: u64,
    pub paging_l2_hit_bytes: u64,
    pub paging_warm_chunks: u64,
    pub paging_bypass_irps: u64,
}

pub const SHARED_MEM_IO_CLASS_SHIFT: u32 = 4;
pub const SHARED_MEM_IO_CLASS_MASK: u32 = 0x0000_00F0;
pub const SHARED_MEM_FLAG_L2_HIT: u32 = 0x0000_0100;
pub const SHARED_MEM_FLAG_PAGING_WARM: u32 = 0x0000_0200;
pub const SHARED_MEM_FLAG_PAGING_DATA_SECTION: u32 = 0x0000_0400;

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
pub const CACHE_DIR_SAME_BYTE_BIT: u32 = 0x0080_0000;
pub const CACHE_DIR_FILL_BYTE_SHIFT: u32 = 24;
pub const CACHE_DIR_FILL_BYTE_MASK: u32 = 0xFF00_0000;

/// Returns `Some(byte)` iff `data` is non-empty and every byte equals `byte`.
/// Uses 8-byte word comparison so non-uniform data rejects on the first word (~2 ns).
#[inline]
pub fn detect_uniform_byte(data: &[u8]) -> Option<u8> {
    let first = *data.first()?;
    let word = u64::from_ne_bytes([first; 8]);
    let (prefix, middle, suffix) = unsafe { data.align_to::<u64>() };
    if prefix.iter().any(|&b| b != first)
        || middle.iter().any(|&w| w != word)
        || suffix.iter().any(|&b| b != first)
    {
        return None;
    }
    Some(first)
}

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
    block_shift: u32,
    block_is_pow2: bool,
    ring_descs_ptr: *const SharedMemBlockDesc,
    ring_data_ptr: *const u8,
    l1_dir_ptr: *mut CacheDirectoryEntry,
    l2_dir_ptr: *mut CacheDirectoryEntry,
    l1_data_ptr: *mut u8,
    telemetry_ptr: *const SharedMemTelemetryTail,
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
        // + optional 64B-aligned SharedMemTelemetryTail (ignored by older drivers).
        // Ring and cache have independent capacities
        let base_size = header_size
            + (ring_capacity * desc_size)
            + (ring_capacity * block_size)
            + (cache_capacity * entry_size)
            + (l2_capacity * entry_size)
            + (cache_capacity * block_size);
        let telemetry_offset = (base_size + 63) & !63;
        let telemetry_size = std::mem::size_of::<SharedMemTelemetryTail>();
        let total_size = telemetry_offset + telemetry_size;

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

        let ring_descs_ptr = (view_ptr.Value as usize + header_size) as *const SharedMemBlockDesc;
        let ring_data_ptr = (view_ptr.Value as usize + ring_data_offset) as *const u8;
        let cache_data_offset = l2_directory_offset + (l2_capacity * entry_size);
        let l1_data_ptr = (view_ptr.Value as usize + cache_data_offset) as *mut u8;
        let telemetry_ptr = (view_ptr.Value as usize + telemetry_offset) as *mut SharedMemTelemetryTail;
        unsafe {
            ptr::write_bytes(telemetry_ptr as *mut u8, 0, telemetry_size);
        }
        let block_is_pow2 = block_size > 0 && block_size.is_power_of_two();
        let block_shift = if block_is_pow2 {
            block_size.trailing_zeros()
        } else {
            0
        };
        let event_name = format!("{}_Event", session_name);
        let event_name_wide: Vec<u16> = event_name.encode_utf16().chain(Some(0)).collect();
        let data_event = unsafe {
            CreateEventW(
                None,
                false,
                false,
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
            block_shift,
            block_is_pow2,
            ring_descs_ptr,
            ring_data_ptr,
            l1_dir_ptr: directory_ptr,
            l2_dir_ptr: l2_directory_ptr,
            l1_data_ptr,
            telemetry_ptr: telemetry_ptr as *const SharedMemTelemetryTail,
            data_event,
            event_name,
            pop_lock: Mutex::new(()),
            l1_bucket_locks: make_bucket_locks(),
            l2_bucket_locks: make_bucket_locks(),
        })
    }

    #[inline]
    fn block_index(&self, offset: u64) -> u64 {
        if self.block_is_pow2 {
            offset >> self.block_shift
        } else {
            offset / self.block_size as u64
        }
    }

    #[inline]
    fn block_offset_in_slot(&self, offset: u64) -> usize {
        if self.block_is_pow2 {
            (offset & (self.block_size as u64 - 1)) as usize
        } else {
            (offset % self.block_size as u64) as usize
        }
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

    pub fn get_driver_telemetry(&self) -> Option<SharedMemTelemetryTail> {
        if self.telemetry_ptr.is_null() {
            return None;
        }
        unsafe {
            let t = self.telemetry_ptr;
            let magic = ptr::read_volatile(&(*t).magic);
            if magic != NOVACACHE_TELEMETRY_MAGIC {
                return None;
            }
            let version = ptr::read_volatile(&(*t).version);
            if version == 0 || version > NOVACACHE_TELEMETRY_VERSION {
                return None;
            }
            std::sync::atomic::fence(Ordering::Acquire);
            let (paging_read_irps, paging_read_bytes, oversized_read_irps, oversized_read_bytes) =
                if version >= 2 {
                    (
                        ptr::read_volatile(&(*t).paging_read_irps),
                        ptr::read_volatile(&(*t).paging_read_bytes),
                        ptr::read_volatile(&(*t).oversized_read_irps),
                        ptr::read_volatile(&(*t).oversized_read_bytes),
                    )
                } else {
                    (0, 0, 0, 0)
                };
            let (
                paging_l1_hit_irps,
                paging_l1_hit_bytes,
                paging_l2_hit_irps,
                paging_l2_hit_bytes,
                paging_warm_chunks,
                paging_bypass_irps,
            ) = if version >= 3 {
                (
                    ptr::read_volatile(&(*t).paging_l1_hit_irps),
                    ptr::read_volatile(&(*t).paging_l1_hit_bytes),
                    ptr::read_volatile(&(*t).paging_l2_hit_irps),
                    ptr::read_volatile(&(*t).paging_l2_hit_bytes),
                    ptr::read_volatile(&(*t).paging_warm_chunks),
                    ptr::read_volatile(&(*t).paging_bypass_irps),
                )
            } else {
                (0, 0, 0, 0, 0, 0)
            };
            Some(SharedMemTelemetryTail {
                magic,
                version,
                l1_hit_irps: ptr::read_volatile(&(*t).l1_hit_irps),
                l1_hit_bytes: ptr::read_volatile(&(*t).l1_hit_bytes),
                l1_hit_ticks: ptr::read_volatile(&(*t).l1_hit_ticks),
                l2_hit_irps: ptr::read_volatile(&(*t).l2_hit_irps),
                l2_hit_bytes: ptr::read_volatile(&(*t).l2_hit_bytes),
                l2_hit_ticks: ptr::read_volatile(&(*t).l2_hit_ticks),
                miss_irps: ptr::read_volatile(&(*t).miss_irps),
                miss_bytes: ptr::read_volatile(&(*t).miss_bytes),
                miss_ticks: ptr::read_volatile(&(*t).miss_ticks),
                phys_miss_irps: ptr::read_volatile(&(*t).phys_miss_irps),
                phys_miss_bytes: ptr::read_volatile(&(*t).phys_miss_bytes),
                phys_miss_ticks: ptr::read_volatile(&(*t).phys_miss_ticks),
                large_phys_miss_bytes: ptr::read_volatile(&(*t).large_phys_miss_bytes),
                large_phys_miss_ticks: ptr::read_volatile(&(*t).large_phys_miss_ticks),
                external_disk_io_seq: ptr::read_volatile(&(*t).external_disk_io_seq),
                last_external_io_tick: ptr::read_volatile(&(*t).last_external_io_tick),
                paging_read_irps,
                paging_read_bytes,
                oversized_read_irps,
                oversized_read_bytes,
                paging_l1_hit_irps,
                paging_l1_hit_bytes,
                paging_l2_hit_irps,
                paging_l2_hit_bytes,
                paging_warm_chunks,
                paging_bypass_irps,
            })
        }
    }

    pub fn get_invalidation_epoch(&self) -> u32 {
        let header = self.view_ptr as *const SharedMemHeader;
        unsafe { ptr::read_volatile(&(*header).reserved[0]) }
    }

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
        let descs_ptr = self.ring_descs_ptr;
        let data_start_ptr = self.ring_data_ptr;

        let mut items = Vec::with_capacity(count);
        for i in 0..count {
            let idx = ((tail + i as u64) % self.ring_capacity as u64) as usize;
            let desc = unsafe { ptr::read(descs_ptr.add(idx)) };
            let block_ptr = unsafe { data_start_ptr.add(idx * self.block_size) };
            let len = (desc.length as usize).min(self.block_size);
            let mut data = Vec::with_capacity(len);
            if len > 0 {
                // SAFETY: `block_ptr` points into the valid ring slot bounded by `block_size`,
                // `data` has capacity `len`, and `set_len(len)` runs immediately after copying all `len` bytes.
                unsafe {
                    ptr::copy_nonoverlapping(block_ptr, data.as_mut_ptr(), len);
                    data.set_len(len);
                }
            }
            items.push((desc, data));
        }

        (items, tail + count as u64)
    }

    pub fn commit_tail(&self, new_tail: u64) {
        let header = self.view_ptr as *mut SharedMemHeader;
        std::sync::atomic::fence(Ordering::Release);
        unsafe {
            ptr::write_volatile(&mut (*header).tail, new_tail);
        }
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

        let directory_ptr = self.l1_dir_ptr;
        let data_start_ptr = self.l1_data_ptr;

        let num_buckets = self.cache_capacity / 4;
        if num_buckets == 0 || self.block_size == 0 {
            return (None, None);
        }

        let file_object = file_object as u64;
        let block_idx = self.block_index(offset);
        let bucket = hash_bucket(volume_id, file_object, block_idx, num_buckets);
        let chunk_data_offset = self.block_offset_in_slot(offset);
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
            let mut coalesce_range: Option<(u64, usize)> = None;
            let mut existing_same_byte: Option<u8> = None;
            let mut existing_range: Option<(u64, usize)> = None;
            let new_fill = detect_uniform_byte(data);
            let slot = if let Some(s) = matched_slot {
                let existing = &*directory_ptr.add(s);
                let existing_valid = ptr::read_volatile(&existing.valid);
                let existing_off = ptr::read_volatile(&existing.offset);
                let existing_len = ptr::read_volatile(&existing.length) as usize;
                existing_range = Some((existing_off, existing_len));
                if (existing_valid & CACHE_DIR_SAME_BYTE_BIT) != 0 {
                    existing_same_byte = Some(
                        ((existing_valid & CACHE_DIR_FILL_BYTE_MASK) >> CACHE_DIR_FILL_BYTE_SHIFT)
                            as u8,
                    );
                }
                if data.len() < self.block_size {
                    let existing_end = existing_off.saturating_add(existing_len as u64);
                    let new_end = offset.saturating_add(data.len() as u64);
                    if existing_off <= offset && new_end <= existing_end {
                        return (Some(s), None);
                    }
                    // Coalesce contiguous or overlapping sub-block reads inside the same 64 KB block.
                    if existing_len > 0
                        && self.block_index(existing_off) == block_idx
                        && offset <= existing_end
                        && new_end >= existing_off
                    {
                        let merged_off = existing_off.min(offset);
                        let merged_end = existing_end.max(new_end);
                        let merged_len = (merged_end - merged_off) as usize;
                        if self.block_offset_in_slot(merged_off) + merged_len <= self.block_size {
                            coalesce_range = Some((merged_off, merged_len));
                        }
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
                        && self.block_offset_in_slot(vic_offset) == 0
                    {
                        if (vic_valid & CACHE_DIR_SAME_BYTE_BIT) != 0 {
                            let fill = ((vic_valid & CACHE_DIR_FILL_BYTE_MASK)
                                >> CACHE_DIR_FILL_BYTE_SHIFT)
                                as u8;
                            Some(vec![fill; self.block_size])
                        } else {
                            let mut buf = Vec::with_capacity(self.block_size);
                            let vic_ptr = data_start_ptr.add(victim_slot * self.block_size);
                            // SAFETY: victim slot is bounded by `cache_capacity * block_size`.
                            ptr::copy_nonoverlapping(vic_ptr, buf.as_mut_ptr(), self.block_size);
                            buf.set_len(self.block_size);
                            Some(buf)
                        }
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

            // 2. Write metadata (store merged range when coalescing, otherwise EXACT offset/length)
            let (final_off, final_len) = coalesce_range.unwrap_or((offset, data.len()));
            ptr::write_volatile(&mut (*entry_ptr).offset, final_off);
            ptr::write_volatile(&mut (*entry_ptr).volume_id, volume_id);
            ptr::write_volatile(&mut (*entry_ptr).slot_index, slot as u32);
            ptr::write_volatile(&mut (*entry_ptr).length, final_len as u32);
            ptr::write_volatile(&mut (*entry_ptr).file_object, file_object as usize);

            // 3. Write data to cache data slot (skip copy completely for uniform same-byte blocks)
            let slot_ptr = data_start_ptr.add(slot * self.block_size);
            let final_valid = if coalesce_range.is_none() {
                if let Some(fill) = new_fill {
                    CACHE_DIR_VALID_BIT
                        | CACHE_DIR_SAME_BYTE_BIT
                        | ((fill as u32) << CACHE_DIR_FILL_BYTE_SHIFT)
                } else {
                    ptr::copy_nonoverlapping(
                        data.as_ptr(),
                        slot_ptr.add(chunk_data_offset),
                        data.len(),
                    );
                    CACHE_DIR_VALID_BIT
                }
            } else if existing_same_byte.is_some() && existing_same_byte == new_fill {
                let fill = new_fill.unwrap();
                CACHE_DIR_VALID_BIT
                    | CACHE_DIR_SAME_BYTE_BIT
                    | ((fill as u32) << CACHE_DIR_FILL_BYTE_SHIFT)
            } else {
                if let (Some(old_fill), Some((ex_off, ex_len))) =
                    (existing_same_byte, existing_range)
                {
                    let ex_in_slot = self.block_offset_in_slot(ex_off);
                    if ex_in_slot + ex_len <= self.block_size {
                        ptr::write_bytes(slot_ptr.add(ex_in_slot), old_fill, ex_len);
                    }
                }
                ptr::copy_nonoverlapping(data.as_ptr(), slot_ptr.add(chunk_data_offset), data.len());
                CACHE_DIR_VALID_BIT
            };

            // 4. Increment generation counter, then mark valid (freq=0)
            let new_seq = (*entry_ptr).sequence_num.wrapping_add(1);
            ptr::write_volatile(&mut (*entry_ptr).sequence_num, new_seq);
            std::sync::atomic::fence(Ordering::Release);
            ptr::write_volatile(&mut (*entry_ptr).valid, final_valid);

            (Some(slot), evicted)
        }
    }

    pub fn read_l1_snapshot_entries(&self) -> Vec<(u32, u64, u64, Vec<u8>)> {
        let mut out = Vec::new();
        if self.cache_capacity == 0 || self.block_size == 0 {
            return out;
        }
        let directory_ptr = self.l1_dir_ptr as *const CacheDirectoryEntry;
        let data_start_ptr = self.l1_data_ptr as *const u8;
        let mut scratch = vec![0u8; self.block_size];

        for idx in 0..self.cache_capacity {
            unsafe {
                let entry = &*directory_ptr.add(idx);
                let v_before = ptr::read_volatile(&entry.valid);
                if (v_before & CACHE_DIR_VALID_BIT) == 0 {
                    continue;
                }
                let seq_before = ptr::read_volatile(&entry.sequence_num);
                std::sync::atomic::fence(Ordering::Acquire);
                let vol_id = ptr::read_volatile(&entry.volume_id);
                let offset = ptr::read_volatile(&entry.offset);
                let len = ptr::read_volatile(&entry.length) as usize;
                let file_obj = ptr::read_volatile(&entry.file_object) as u64;
                if len != self.block_size
                    || self.block_offset_in_slot(offset) != 0
                    || file_obj == 0
                {
                    continue;
                }
                let is_same_byte = (v_before & CACHE_DIR_SAME_BYTE_BIT) != 0;
                let fill_byte =
                    ((v_before & CACHE_DIR_FILL_BYTE_MASK) >> CACHE_DIR_FILL_BYTE_SHIFT) as u8;
                if is_same_byte {
                    scratch.fill(fill_byte);
                } else {
                    ptr::copy_nonoverlapping(
                        data_start_ptr.add(idx * self.block_size),
                        scratch.as_mut_ptr(),
                        self.block_size,
                    );
                }
                std::sync::atomic::fence(Ordering::Acquire);
                let seq_after = ptr::read_volatile(&entry.sequence_num);
                let v_after = ptr::read_volatile(&entry.valid);
                if seq_before == seq_after && (v_after & CACHE_DIR_VALID_BIT) != 0 {
                    let is_zero = (is_same_byte && fill_byte == 0)
                        || (!is_same_byte
                            && scratch
                                .chunks_exact(8)
                                .all(|c| u64::from_ne_bytes(c.try_into().unwrap()) == 0)
                            && scratch.chunks_exact(8).remainder().iter().all(|&b| b == 0));
                    if !is_zero {
                        out.push((vol_id, offset, file_obj, scratch.clone()));
                    }
                }
            }
        }
        out
    }

    pub fn read_l1_freq(&self, volume_id: u32, offset: u64, file_object: u64) -> u8 {
        let directory_ptr = self.l1_dir_ptr as *const CacheDirectoryEntry;
        let num_buckets = self.cache_capacity / 4;
        if num_buckets == 0 || self.block_size == 0 {
            return 0;
        }
        let block_idx = self.block_index(offset);
        let bucket = hash_bucket(volume_id, file_object, block_idx, num_buckets);
        let base_slot = bucket * 4;

        unsafe {
            for w in 0..4 {
                let entry_ptr = directory_ptr.add(base_slot + w);
                let v = ptr::read_volatile(&(*entry_ptr).valid);
                if (v & CACHE_DIR_VALID_BIT) != 0
                    && ptr::read_volatile(&(*entry_ptr).volume_id) == volume_id
                    && self.block_index(ptr::read_volatile(&(*entry_ptr).offset)) == block_idx
                    && ptr::read_volatile(&(*entry_ptr).file_object) as u64 == file_object
                {
                    return ((v & CACHE_DIR_FREQ_MASK) >> CACHE_DIR_FREQ_SHIFT) as u8;
                }
            }
        }
        0
    }

    pub fn invalidate_volume_entries(&self, volume_id: u32) -> (usize, usize) {
        let l1_ptr = self.l1_dir_ptr;
        let l2_ptr = self.l2_dir_ptr;
        let mut l1_cleared = 0usize;
        let mut l2_cleared = 0usize;

        let l1_guards: Vec<_> = self.l1_bucket_locks.iter().map(lock_bucket).collect();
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
        }
        drop(l1_guards);

        let l2_guards: Vec<_> = self.l2_bucket_locks.iter().map(lock_bucket).collect();
        unsafe {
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
        drop(l2_guards);

        if l1_cleared > 0 || l2_cleared > 0 {
            std::sync::atomic::fence(Ordering::Release);
        }
        (l1_cleared, l2_cleared)
    }

    /// Invalidate a specific L1 directory slot by raw index (e.g. during balloon shrinking).
    pub fn invalidate_l1_slot(&self, slot: usize) {
        if slot >= self.cache_capacity {
            return;
        }
        let bucket = slot / 4;
        let _bucket_guard = lock_bucket(&self.l1_bucket_locks[bucket & 63]);
        unsafe {
            let entry_ptr = self.l1_dir_ptr.add(slot);
            if (ptr::read_volatile(&(*entry_ptr).valid) & CACHE_DIR_VALID_BIT) != 0 {
                let new_seq = (*entry_ptr).sequence_num.wrapping_add(1);
                ptr::write_volatile(&mut (*entry_ptr).sequence_num, new_seq);
                ptr::write_volatile(&mut (*entry_ptr).valid, 0);
                std::sync::atomic::fence(Ordering::Release);
            }
        }
    }

    /// Discard physical pages strictly inside an invalidated L1 data slot via
    /// `DiscardVirtualMemory`, leaving adjacent live slots and directories resident.
    pub fn discard_l1_slot_if_invalid(&self, slot: usize) -> bool {
        if slot >= self.cache_capacity || self.block_size < 4096 {
            return false;
        }
        let bucket = slot / 4;
        let _bucket_guard = lock_bucket(&self.l1_bucket_locks[bucket & 63]);
        unsafe {
            let entry_ptr = self.l1_dir_ptr.add(slot);
            if (ptr::read_volatile(&(*entry_ptr).valid) & CACHE_DIR_VALID_BIT) != 0 {
                return false;
            }
        }
        // `l1_data_ptr` is not guaranteed 4 KB aligned (`SharedMemHeader` is 80 B),
        // so round inward to avoid discarding bytes belonging to neighboring slots.
        let start = (self.l1_data_ptr as usize) + slot * self.block_size;
        let end = start + self.block_size;
        let page_start = (start + 4095) & !4095;
        let page_end = end & !4095;
        if page_end <= page_start {
            return false;
        }
        #[cfg(windows)]
        unsafe {
            let slice =
                std::slice::from_raw_parts_mut(page_start as *mut u8, page_end - page_start);
            windows::Win32::System::Memory::DiscardVirtualMemory(slice) == 0
        }
        #[cfg(not(windows))]
        {
            false
        }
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
        self.insert_l2_cache_entry_full(
            volume_id,
            offset,
            file_object,
            backend_id,
            l2_slot,
            comp_len,
            valid_len,
            valid,
            None,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn insert_l2_cache_entry_full(
        &self,
        volume_id: u32,
        offset: u64,
        file_object: usize,
        backend_id: u8,
        l2_slot: u32,
        comp_len: u16,
        valid_len: u32,
        valid: bool,
        same_byte: Option<u8>,
    ) {
        if self.l2_capacity == 0 {
            return;
        }
        let backend_bits = ((backend_id as u32) & 0x07) << CACHE_DIR_BACKEND_SHIFT;

        let l2_directory_ptr = self.l2_dir_ptr;
        let num_buckets = self.l2_capacity / 4;
        if num_buckets == 0 || self.block_size == 0 {
            return;
        }
        let block_idx = self.block_index(offset);
        let bucket = hash_bucket(volume_id, file_object as u64, block_idx, num_buckets);
        let base_slot = bucket * 4;
        let _bucket_guard = lock_bucket(&self.l2_bucket_locks[bucket & 63]);

        unsafe {
            if !valid {
                for i in 0..4 {
                    let idx = base_slot + i;
                    if idx >= self.l2_capacity {
                        break;
                    }
                    let entry = &mut *l2_directory_ptr.add(idx);
                    if (ptr::read_volatile(&entry.valid) & CACHE_DIR_VALID_BIT) != 0
                        && entry.volume_id == volume_id
                        && self.block_index(entry.offset) == block_idx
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
            let mut found_match = false;
            let mut empty_idx: Option<usize> = None;

            for i in 0..4 {
                let idx = base_slot + i;
                if idx >= self.l2_capacity {
                    break;
                }
                let entry = &mut *l2_directory_ptr.add(idx);
                let v = ptr::read_volatile(&entry.valid);
                if (v & CACHE_DIR_VALID_BIT) != 0
                    && entry.volume_id == volume_id
                    && self.block_index(entry.offset) == block_idx
                    && entry.file_object as usize == file_object
                {
                    target_idx = idx;
                    found_match = true;
                    break;
                } else if (v & CACHE_DIR_VALID_BIT) == 0 && empty_idx.is_none() {
                    empty_idx = Some(idx);
                }
            }
            let found_empty = if found_match {
                true
            } else if let Some(idx) = empty_idx {
                target_idx = idx;
                true
            } else {
                false
            };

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
            let valid_word = if let Some(fill) = same_byte {
                CACHE_DIR_VALID_BIT
                    | CACHE_DIR_SAME_BYTE_BIT
                    | ((fill as u32) << CACHE_DIR_FILL_BYTE_SHIFT)
                    | backend_bits
            } else if comp_len > 0 {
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

    pub fn reset_l2_freq(&self, volume_id: u32, offset: u64, file_object: u64) {
        if self.l2_capacity == 0 || self.block_size == 0 {
            return;
        }
        let l2_directory_ptr = self.l2_dir_ptr;
        let num_buckets = self.l2_capacity / 4;
        if num_buckets == 0 {
            return;
        }
        let block_idx = self.block_index(offset);
        let bucket = hash_bucket(volume_id, file_object, block_idx, num_buckets);
        let base_slot = bucket * 4;
        let _bucket_guard = lock_bucket(&self.l2_bucket_locks[bucket & 63]);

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
                    && self.block_index(ptr::read_volatile(&(*entry_ptr).offset)) == block_idx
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

    pub fn invalidate_l2_backend(&self, backend_id: u8) {
        if self.l2_capacity == 0 {
            return;
        }
        let l2_directory_ptr = self.l2_dir_ptr;
        let target = (backend_id as u32) & 0x07;
        let _l2_guards: Vec<_> = self.l2_bucket_locks.iter().map(lock_bucket).collect();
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

        assert_eq!(std::mem::size_of::<SharedMemTelemetryTail>(), 216);
        assert_eq!(std::mem::offset_of!(SharedMemTelemetryTail, magic), 0);
        assert_eq!(std::mem::offset_of!(SharedMemTelemetryTail, version), 4);
        assert_eq!(std::mem::offset_of!(SharedMemTelemetryTail, l1_hit_irps), 8);
        assert_eq!(std::mem::offset_of!(SharedMemTelemetryTail, l1_hit_bytes), 16);
        assert_eq!(std::mem::offset_of!(SharedMemTelemetryTail, l1_hit_ticks), 24);
        assert_eq!(std::mem::offset_of!(SharedMemTelemetryTail, l2_hit_irps), 32);
        assert_eq!(std::mem::offset_of!(SharedMemTelemetryTail, l2_hit_bytes), 40);
        assert_eq!(std::mem::offset_of!(SharedMemTelemetryTail, l2_hit_ticks), 48);
        assert_eq!(std::mem::offset_of!(SharedMemTelemetryTail, miss_irps), 56);
        assert_eq!(std::mem::offset_of!(SharedMemTelemetryTail, miss_bytes), 64);
        assert_eq!(std::mem::offset_of!(SharedMemTelemetryTail, miss_ticks), 72);
        assert_eq!(std::mem::offset_of!(SharedMemTelemetryTail, phys_miss_irps), 80);
        assert_eq!(std::mem::offset_of!(SharedMemTelemetryTail, phys_miss_bytes), 88);
        assert_eq!(std::mem::offset_of!(SharedMemTelemetryTail, phys_miss_ticks), 96);
        assert_eq!(std::mem::offset_of!(SharedMemTelemetryTail, large_phys_miss_bytes), 104);
        assert_eq!(std::mem::offset_of!(SharedMemTelemetryTail, large_phys_miss_ticks), 112);
        assert_eq!(std::mem::offset_of!(SharedMemTelemetryTail, external_disk_io_seq), 120);
        assert_eq!(std::mem::offset_of!(SharedMemTelemetryTail, last_external_io_tick), 128);
        assert_eq!(std::mem::offset_of!(SharedMemTelemetryTail, paging_read_irps), 136);
        assert_eq!(std::mem::offset_of!(SharedMemTelemetryTail, paging_read_bytes), 144);
        assert_eq!(std::mem::offset_of!(SharedMemTelemetryTail, oversized_read_irps), 152);
        assert_eq!(std::mem::offset_of!(SharedMemTelemetryTail, oversized_read_bytes), 160);
        assert_eq!(std::mem::offset_of!(SharedMemTelemetryTail, paging_l1_hit_irps), 168);
        assert_eq!(std::mem::offset_of!(SharedMemTelemetryTail, paging_l1_hit_bytes), 176);
        assert_eq!(std::mem::offset_of!(SharedMemTelemetryTail, paging_l2_hit_irps), 184);
        assert_eq!(std::mem::offset_of!(SharedMemTelemetryTail, paging_l2_hit_bytes), 192);
        assert_eq!(std::mem::offset_of!(SharedMemTelemetryTail, paging_warm_chunks), 200);
        assert_eq!(std::mem::offset_of!(SharedMemTelemetryTail, paging_bypass_irps), 208);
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

    #[cfg(test)]
    fn make_test_ring(
        backing: &mut [u8],
        ring_capacity: usize,
        cache_capacity: usize,
        l2_capacity: usize,
        block_size: usize,
    ) -> SharedMemoryRing {
        let header_size = std::mem::size_of::<SharedMemHeader>();
        let desc_size = std::mem::size_of::<SharedMemBlockDesc>();
        let entry_size = std::mem::size_of::<CacheDirectoryEntry>();
        let base = backing.as_mut_ptr() as usize;
        let ring_data_off = header_size + ring_capacity * desc_size;
        let l1_dir_off = ring_data_off + ring_capacity * block_size;
        let l2_dir_off = l1_dir_off + cache_capacity * entry_size;
        let l1_data_off = l2_dir_off + l2_capacity * entry_size;
        let block_is_pow2 = block_size > 0 && block_size.is_power_of_two();
        let block_shift = if block_is_pow2 { block_size.trailing_zeros() } else { 0 };
        SharedMemoryRing {
            section_handle: HANDLE::default(),
            view_ptr: backing.as_mut_ptr() as *mut std::ffi::c_void,
            ring_capacity,
            cache_capacity,
            l2_capacity,
            block_size,
            block_shift,
            block_is_pow2,
            ring_descs_ptr: (base + header_size) as *const SharedMemBlockDesc,
            ring_data_ptr: (base + ring_data_off) as *const u8,
            l1_dir_ptr: (base + l1_dir_off) as *mut CacheDirectoryEntry,
            l2_dir_ptr: (base + l2_dir_off) as *mut CacheDirectoryEntry,
            l1_data_ptr: (base + l1_data_off) as *mut u8,
            telemetry_ptr: ptr::null(),
            data_event: HANDLE::default(),
            event_name: String::new(),
            pop_lock: Mutex::new(()),
            l1_bucket_locks: make_bucket_locks(),
            l2_bucket_locks: make_bucket_locks(),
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
        let ring = make_test_ring(&mut backing, ring_capacity, cache_capacity, l2_capacity, block_size);
        let cache_directory_offset = std::mem::size_of::<SharedMemHeader>()
            + (ring_capacity * std::mem::size_of::<SharedMemBlockDesc>())
            + (ring_capacity * block_size);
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
        let ring = make_test_ring(&mut backing, ring_capacity, cache_capacity, l2_capacity, block_size);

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
        let ring = make_test_ring(&mut backing, ring_capacity, cache_capacity, l2_capacity, block_size);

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
        let ring = make_test_ring(&mut backing, ring_capacity, cache_capacity, l2_capacity, block_size);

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
        let ring = make_test_ring(&mut backing, ring_capacity, cache_capacity, l2_capacity, block_size);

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
        let ring = std::sync::Arc::new(make_test_ring(
            &mut backing,
            ring_capacity,
            cache_capacity,
            l2_capacity,
            block_size,
        ));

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
        let ring = make_test_ring(&mut backing, ring_capacity, cache_capacity, l2_capacity, block_size);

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
        let _cache_data_off = cache_dir_off + (cache_capacity + l2_capacity) * entry_size;
        unsafe {
            let dir_ptr = (ring.view_ptr as usize + cache_dir_off) as *const CacheDirectoryEntry;
            let entry = &*dir_ptr.add(s2);
            assert_eq!(entry.volume_id, 4);
            assert_eq!(entry.offset, 16);
            assert_eq!(entry.length, 16);
            assert_eq!(entry.file_object, 0x202);
            assert_ne!(entry.valid & CACHE_DIR_SAME_BYTE_BIT, 0);
            assert_eq!(
                (entry.valid & CACHE_DIR_FILL_BYTE_MASK) >> CACHE_DIR_FILL_BYTE_SHIFT,
                0xCC
            );
        }
    }

    #[test]
    fn test_insert_l1_subblock_coalesces_contiguous_and_overlapping() {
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
        let ring = make_test_ring(&mut backing, ring_capacity, cache_capacity, l2_capacity, block_size);

        let header_size = std::mem::size_of::<SharedMemHeader>();
        let desc_size = std::mem::size_of::<SharedMemBlockDesc>();
        let entry_size = std::mem::size_of::<CacheDirectoryEntry>();
        let cache_dir_off = header_size + ring_capacity * desc_size + ring_capacity * block_size;
        let cache_data_off = cache_dir_off + (cache_capacity + l2_capacity) * entry_size;

        let part1 = vec![0x11u8; 16];
        let (s1, _) = ring.insert_l1_cache_returning_slot(4, 0, &part1, 0x303);
        let slot = s1.unwrap();

        // Contiguous: 0..16 + 16..32 -> 0..32
        let part2 = vec![0x22u8; 16];
        let (s2, _) = ring.insert_l1_cache_returning_slot(4, 16, &part2, 0x303);
        assert_eq!(s2, Some(slot));

        // Overlapping: 0..32 + 24..48 -> 0..48 (bytes 24..48 updated to 0x33, 0..16=0x11, 16..24=0x22)
        let part3 = vec![0x33u8; 24];
        let (s3, _) = ring.insert_l1_cache_returning_slot(4, 24, &part3, 0x303);
        assert_eq!(s3, Some(slot));

        unsafe {
            let dir_ptr = (ring.view_ptr as usize + cache_dir_off) as *const CacheDirectoryEntry;
            let entry = &*dir_ptr.add(slot);
            assert_eq!(entry.offset, 0);
            assert_eq!(entry.length, 48);
            let data_ptr = (ring.view_ptr as usize + cache_data_off + slot * block_size) as *const u8;
            let bytes = std::slice::from_raw_parts(data_ptr, 48);
            assert!(bytes[0..16].iter().all(|&b| b == 0x11));
            assert!(bytes[16..24].iter().all(|&b| b == 0x22));
            assert!(bytes[24..48].iter().all(|&b| b == 0x33));
        }

        // Disjoint: 0..48 + 56..64 -> falls back to replacing with 56..64
        let part4 = vec![0x44u8; 8];
        let (s4, _) = ring.insert_l1_cache_returning_slot(4, 56, &part4, 0x303);
        assert_eq!(s4, Some(slot));
        unsafe {
            let dir_ptr = (ring.view_ptr as usize + cache_dir_off) as *const CacheDirectoryEntry;
            let entry = &*dir_ptr.add(slot);
            assert_eq!(entry.offset, 56);
            assert_eq!(entry.length, 8);
            assert_ne!(entry.valid & CACHE_DIR_SAME_BYTE_BIT, 0);
            assert_eq!(
                (entry.valid & CACHE_DIR_FILL_BYTE_MASK) >> CACHE_DIR_FILL_BYTE_SHIFT,
                0x44
            );
        }
    }

    #[test]
    fn test_detect_uniform_byte() {
        assert_eq!(detect_uniform_byte(&[]), None);
        assert_eq!(detect_uniform_byte(&[0u8; 64]), Some(0));
        assert_eq!(detect_uniform_byte(&[0xABu8; 65_536]), Some(0xAB));
        let mut mixed = vec![0x55u8; 1024];
        mixed[777] = 0x56;
        assert_eq!(detect_uniform_byte(&mixed), None);
        // Unaligned subslice check
        let buf = vec![0x33u8; 67];
        assert_eq!(detect_uniform_byte(&buf[3..64]), Some(0x33));
    }

    #[test]
    fn test_l1_same_byte_dedup_does_not_touch_data_and_snapshot_reads_fill() {
        let block_size = 64usize;
        let ring_capacity = 2usize;
        let cache_capacity = 4usize;
        let l2_capacity = 4usize;
        let total_size = std::mem::size_of::<SharedMemHeader>()
            + ring_capacity * std::mem::size_of::<SharedMemBlockDesc>()
            + ring_capacity * block_size
            + (cache_capacity + l2_capacity) * std::mem::size_of::<CacheDirectoryEntry>()
            + cache_capacity * block_size;
        let mut backing = vec![0xCCu8; total_size];
        let ring = make_test_ring(&mut backing, ring_capacity, cache_capacity, l2_capacity, block_size);

        let header_size = std::mem::size_of::<SharedMemHeader>();
        let desc_size = std::mem::size_of::<SharedMemBlockDesc>();
        let entry_size = std::mem::size_of::<CacheDirectoryEntry>();
        let cache_dir_off = header_size + ring_capacity * desc_size + ring_capacity * block_size;
        let cache_data_off = cache_dir_off + (cache_capacity + l2_capacity) * entry_size;

        let uniform = vec![0x7Au8; block_size];
        let (slot_opt, _) = ring.insert_l1_cache_returning_slot(5, 0, &uniform, 0x505);
        let slot = slot_opt.unwrap();

        unsafe {
            let dir_ptr = (ring.view_ptr as usize + cache_dir_off) as *const CacheDirectoryEntry;
            let entry = &*dir_ptr.add(slot);
            assert_ne!(entry.valid & CACHE_DIR_SAME_BYTE_BIT, 0);
            assert_eq!((entry.valid & CACHE_DIR_FILL_BYTE_MASK) >> CACHE_DIR_FILL_BYTE_SHIFT, 0x7A);
            // Verify l1Data bytes were NOT written (sentinel 0xCC remains untouched)
            let data_ptr = (ring.view_ptr as usize + cache_data_off + slot * block_size) as *const u8;
            let raw = std::slice::from_raw_parts(data_ptr, block_size);
            assert!(raw.iter().all(|&b| b == 0xCC));
        }

        let snap = ring.read_l1_snapshot_entries();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].0, 5);
        assert_eq!(snap[0].1, 0);
        assert_eq!(snap[0].2, 0x505);
        assert_eq!(snap[0].3, uniform);
    }

    #[test]
    fn test_l1_same_byte_coalesce_materializes_on_mixed_slice() {
        let block_size = 64usize;
        let ring_capacity = 2usize;
        let cache_capacity = 4usize;
        let l2_capacity = 4usize;
        let total_size = std::mem::size_of::<SharedMemHeader>()
            + ring_capacity * std::mem::size_of::<SharedMemBlockDesc>()
            + ring_capacity * block_size
            + (cache_capacity + l2_capacity) * std::mem::size_of::<CacheDirectoryEntry>()
            + cache_capacity * block_size;
        let mut backing = vec![0xEEu8; total_size];
        let ring = make_test_ring(&mut backing, ring_capacity, cache_capacity, l2_capacity, block_size);

        let header_size = std::mem::size_of::<SharedMemHeader>();
        let desc_size = std::mem::size_of::<SharedMemBlockDesc>();
        let entry_size = std::mem::size_of::<CacheDirectoryEntry>();
        let cache_dir_off = header_size + ring_capacity * desc_size + ring_capacity * block_size;
        let cache_data_off = cache_dir_off + (cache_capacity + l2_capacity) * entry_size;

        let uniform_first = vec![0x11u8; 32];
        let (s1, _) = ring.insert_l1_cache_returning_slot(5, 0, &uniform_first, 0x606);
        let slot = s1.unwrap();

        let mut mixed_second = vec![0x22u8; 32];
        mixed_second[0] = 0x99;
        let (s2, _) = ring.insert_l1_cache_returning_slot(5, 32, &mixed_second, 0x606);
        assert_eq!(s2, Some(slot));

        unsafe {
            let dir_ptr = (ring.view_ptr as usize + cache_dir_off) as *const CacheDirectoryEntry;
            let entry = &*dir_ptr.add(slot);
            assert_eq!(entry.valid & CACHE_DIR_SAME_BYTE_BIT, 0);
            assert_eq!(entry.offset, 0);
            assert_eq!(entry.length, 64);
            let data_ptr = (ring.view_ptr as usize + cache_data_off + slot * block_size) as *const u8;
            let bytes = std::slice::from_raw_parts(data_ptr, 64);
            assert!(bytes[0..32].iter().all(|&b| b == 0x11));
            assert_eq!(&bytes[32..64], &mixed_second[..]);
        }
    }

    #[test]
    fn test_l2_same_byte_valid_bits_roundtrip() {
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
        let ring = make_test_ring(&mut backing, ring_capacity, cache_capacity, l2_capacity, block_size);

        ring.insert_l2_cache_entry_full(3, 0, 0x707, 2, 99, 128, 64, true, Some(0x42));
        let num_buckets = l2_capacity / 4;
        let bucket = hash_bucket(3, 0x707, 0, num_buckets);
        let base_slot = bucket * 4;
        unsafe {
            let mut found = false;
            for w in 0..4 {
                let e = &*ring.l2_dir_ptr.add(base_slot + w);
                if (e.valid & CACHE_DIR_VALID_BIT) != 0 && e.file_object == 0x707 {
                    assert_ne!(e.valid & CACHE_DIR_SAME_BYTE_BIT, 0);
                    assert_eq!(e.valid & CACHE_DIR_COMPRESSED_BIT, 0);
                    assert_eq!((e.valid & CACHE_DIR_FILL_BYTE_MASK) >> CACHE_DIR_FILL_BYTE_SHIFT, 0x42);
                    assert_eq!((e.valid & CACHE_DIR_BACKEND_MASK) >> CACHE_DIR_BACKEND_SHIFT, 2);
                    found = true;
                }
            }
            assert!(found);
        }
    }

    #[test]
    fn test_driver_telemetry_magic_gating() {
        let mut backing = vec![0u8; 4096];
        let mut ring = make_test_ring(&mut backing, 2, 4, 4, 64);
        assert_eq!(ring.get_driver_telemetry(), None);

        let mut tail = vec![0u8; std::mem::size_of::<SharedMemTelemetryTail>() + 64];
        let align_pad = (64 - (tail.as_ptr() as usize % 64)) % 64;
        let tail_ptr = unsafe { tail.as_mut_ptr().add(align_pad) as *mut SharedMemTelemetryTail };
        ring.telemetry_ptr = tail_ptr as *const SharedMemTelemetryTail;
        assert_eq!(ring.get_driver_telemetry(), None);

        unsafe {
            (*tail_ptr).version = NOVACACHE_TELEMETRY_VERSION;
            (*tail_ptr).l1_hit_irps = 12;
            (*tail_ptr).l1_hit_bytes = 786_432;
            (*tail_ptr).l1_hit_ticks = 500;
            (*tail_ptr).phys_miss_irps = 3;
            (*tail_ptr).phys_miss_bytes = 393_216;
            (*tail_ptr).phys_miss_ticks = 45_000;
            (*tail_ptr).large_phys_miss_bytes = 262_144;
            (*tail_ptr).large_phys_miss_ticks = 20_000;
            (*tail_ptr).paging_read_irps = 7;
            (*tail_ptr).paging_read_bytes = 28_672;
            (*tail_ptr).oversized_read_irps = 2;
            (*tail_ptr).oversized_read_bytes = 10_485_760;
            (*tail_ptr).paging_l1_hit_irps = 5;
            (*tail_ptr).paging_l1_hit_bytes = 20_480;
            (*tail_ptr).paging_l2_hit_irps = 3;
            (*tail_ptr).paging_l2_hit_bytes = 12_288;
            (*tail_ptr).paging_warm_chunks = 9;
            (*tail_ptr).paging_bypass_irps = 4;
            (*tail_ptr).magic = NOVACACHE_TELEMETRY_MAGIC;
        }
        let got = ring.get_driver_telemetry().expect("expected telemetry");
        assert_eq!(got.l1_hit_irps, 12);
        assert_eq!(got.l1_hit_bytes, 786_432);
        assert_eq!(got.phys_miss_irps, 3);
        assert_eq!(got.large_phys_miss_bytes, 262_144);
        assert_eq!(got.paging_read_irps, 7);
        assert_eq!(got.paging_read_bytes, 28_672);
        assert_eq!(got.oversized_read_irps, 2);
        assert_eq!(got.oversized_read_bytes, 10_485_760);
        assert_eq!(got.paging_l1_hit_irps, 5);
        assert_eq!(got.paging_l1_hit_bytes, 20_480);
        assert_eq!(got.paging_l2_hit_irps, 3);
        assert_eq!(got.paging_l2_hit_bytes, 12_288);
        assert_eq!(got.paging_warm_chunks, 9);
        assert_eq!(got.paging_bypass_irps, 4);

        // v2 telemetry remains readable with zeroed v3 fields
        unsafe {
            (*tail_ptr).version = 2;
        }
        let got_v2 = ring.get_driver_telemetry().expect("expected v2 telemetry");
        assert_eq!(got_v2.paging_read_irps, 7);
        assert_eq!(got_v2.oversized_read_bytes, 10_485_760);
        assert_eq!(got_v2.paging_l1_hit_irps, 0);
        assert_eq!(got_v2.paging_l2_hit_bytes, 0);
        assert_eq!(got_v2.paging_warm_chunks, 0);
        assert_eq!(got_v2.paging_bypass_irps, 0);

        // v1 telemetry remains readable with zeroed v2 & v3 fields
        unsafe {
            (*tail_ptr).version = 1;
        }
        let got_v1 = ring.get_driver_telemetry().expect("expected v1 telemetry");
        assert_eq!(got_v1.l1_hit_irps, 12);
        assert_eq!(got_v1.paging_read_irps, 0);
        assert_eq!(got_v1.oversized_read_bytes, 0);
        assert_eq!(got_v1.paging_l1_hit_irps, 0);
        assert_eq!(got_v1.paging_bypass_irps, 0);
    }

    #[test]
    fn test_paging_warm_flag_distinct() {
        assert_eq!(SHARED_MEM_FLAG_PAGING_WARM, 0x0000_0200);
        assert_eq!(SHARED_MEM_FLAG_PAGING_DATA_SECTION, 0x0000_0400);
        assert_eq!(SHARED_MEM_FLAG_PAGING_WARM & SHARED_MEM_FLAG_L2_HIT, 0);
        assert_eq!(SHARED_MEM_FLAG_PAGING_WARM & SHARED_MEM_IO_CLASS_MASK, 0);
        assert_eq!(SHARED_MEM_FLAG_PAGING_WARM & 0x0000_000F, 0);
        assert_eq!(SHARED_MEM_FLAG_PAGING_DATA_SECTION & SHARED_MEM_FLAG_PAGING_WARM, 0);
        assert_eq!(SHARED_MEM_FLAG_PAGING_DATA_SECTION & SHARED_MEM_FLAG_L2_HIT, 0);
        assert_eq!(SHARED_MEM_FLAG_PAGING_DATA_SECTION & SHARED_MEM_IO_CLASS_MASK, 0);
        assert_eq!(SHARED_MEM_FLAG_PAGING_DATA_SECTION & 0x0000_000F, 0);
    }

    #[cfg(windows)]
    #[test]
    fn test_discard_l1_slot_if_invalid_preserves_neighbors() {
        let name = format!("Local\\NovaCacheDiscardTest_{}", std::process::id());
        let ring = SharedMemoryRing::create(&name, 8, 8, 4, 65536).expect("create ring");

        // Non-uniform payloads bypass same-byte dedup so `l1_data_ptr` is actually written.
        let d0: Vec<u8> = (0usize..65536).map(|i| (i.wrapping_mul(31) ^ 0xAA) as u8).collect();
        let d1: Vec<u8> = (0usize..65536).map(|i| (i.wrapping_mul(37) ^ 0xBB) as u8).collect();
        let d2: Vec<u8> = (0usize..65536).map(|i| (i.wrapping_mul(41) ^ 0xCC) as u8).collect();
        let s0 = ring
            .insert_l1_cache_returning_slot(3, 0, &d0, 100)
            .0
            .expect("slot 0");
        let s1 = ring
            .insert_l1_cache_returning_slot(3, 65536, &d1, 100)
            .0
            .expect("slot 1");
        let s2 = ring
            .insert_l1_cache_returning_slot(3, 131072, &d2, 100)
            .0
            .expect("slot 2");

        // Must refuse to discard a still-valid slot.
        assert!(!ring.discard_l1_slot_if_invalid(s1));

        // After invalidation, interior pages of s1 discard cleanly and neighbors stay intact.
        ring.invalidate_l1_slot(s1);
        assert!(ring.discard_l1_slot_if_invalid(s1));

        unsafe {
            let b0 = std::slice::from_raw_parts(ring.l1_data_ptr.add(s0 * 65536), 65536);
            let b2 = std::slice::from_raw_parts(ring.l1_data_ptr.add(s2 * 65536), 65536);
            assert_eq!(b0, d0.as_slice(), "neighbor slot 0 corrupted");
            assert_eq!(b2, d2.as_slice(), "neighbor slot 2 corrupted");
        }
    }
}
