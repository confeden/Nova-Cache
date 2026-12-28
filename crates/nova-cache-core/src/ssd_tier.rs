use anyhow::{Context, Result};
use crossbeam::queue::ArrayQueue;
use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::cell::RefCell;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tracing::warn;

#[cfg(windows)]
const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
#[cfg(windows)]
const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
#[cfg(windows)]
const ERROR_IO_PENDING_CODE: i32 = 997;

const OVERLAPPED_BATCH_MAX: usize = 16;

struct AlignedBounceBuf {
    ptr: *mut u8,
    size: usize,
}

impl AlignedBounceBuf {
    fn new(size: usize) -> Result<Self, String> {
        let layout = Layout::from_size_align(size, 4096).map_err(|e| e.to_string())?;
        let ptr = unsafe { alloc_zeroed(layout) };
        if ptr.is_null() {
            return Err("aligned alloc failed".to_string());
        }
        Ok(Self { ptr, size })
    }

    fn ensure_size(&mut self, size: usize) -> Result<(*mut u8, usize), String> {
        if self.size < size {
            let new_buf = Self::new(size)?;
            *self = new_buf;
        }
        Ok((self.ptr, self.size))
    }
}

impl Drop for AlignedBounceBuf {
    fn drop(&mut self) {
        if !self.ptr.is_null() && self.size > 0 {
            if let Ok(layout) = Layout::from_size_align(self.size, 4096) {
                unsafe { dealloc(self.ptr, layout) };
            }
        }
    }
}

#[cfg(windows)]
struct ThreadOverlappedEvent(windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl ThreadOverlappedEvent {
    fn create() -> Result<Self, String> {
        use windows::Win32::System::Threading::CreateEventW;
        let handle = unsafe { CreateEventW(None, true, false, None) }
            .map_err(|e| format!("CreateEventW failed: {:?}", e))?;
        Ok(Self(handle))
    }
}

#[cfg(windows)]
impl Drop for ThreadOverlappedEvent {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }
}

thread_local! {
    static BOUNCE_BUF: RefCell<Option<AlignedBounceBuf>> = const { RefCell::new(None) };
    #[cfg(windows)]
    static IO_EVENT: RefCell<Option<ThreadOverlappedEvent>> = const { RefCell::new(None) };
    #[cfg(windows)]
    static BATCH_IO_POOL: RefCell<Vec<(ThreadOverlappedEvent, AlignedBounceBuf)>> = const { RefCell::new(Vec::new()) };
}

fn with_bounce_buf<F, R>(size: usize, f: F) -> Result<R, String>
where
    F: FnOnce(&mut [u8]) -> Result<R, String>,
{
    BOUNCE_BUF.with(|cell| {
        let mut opt = cell.borrow_mut();
        if opt.is_none() {
            *opt = Some(AlignedBounceBuf::new(size)?);
        }
        let buf = opt.as_mut().unwrap();
        let (ptr, _) = buf.ensure_size(size)?;
        let slice = unsafe { std::slice::from_raw_parts_mut(ptr, size) };
        f(slice)
    })
}

#[cfg(windows)]
fn with_io_event<F, R>(f: F) -> Result<R, String>
where
    F: FnOnce(windows::Win32::Foundation::HANDLE) -> Result<R, String>,
{
    IO_EVENT.with(|cell| {
        let mut opt = cell.borrow_mut();
        if opt.is_none() {
            *opt = Some(ThreadOverlappedEvent::create()?);
        }
        f(opt.as_ref().unwrap().0)
    })
}

enum TierFile {
    /// Lock-free parallel direct I/O using overlapped Win32 ReadFile/WriteFile.
    #[cfg(windows)]
    OverlappedDirect(File),
    /// Fallback for small unaligned block sizes (tests) or non-Windows platforms.
    Buffered(Mutex<File>),
}

pub struct SsdTier {
    file: TierFile,
    free_slots: Arc<ArrayQueue<usize>>,
    block_size: usize,
    total_slots: usize,
    healthy: AtomicBool,
}

impl SsdTier {
    pub fn new(path: &Path, size_bytes: u64, block_size: usize) -> Result<Self> {
        if block_size == 0 {
            anyhow::bail!("SsdTier block_size must be non-zero");
        }
        let total_slots = (size_bytes / block_size as u64) as usize;
        if total_slots == 0 {
            anyhow::bail!("SsdTier total_slots must be non-zero");
        }

        // Step 1: Open without NO_BUFFERING to set sparse + length
        let setup_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(path)
            .context("Failed to create SSD cache file")?;

        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows::Win32::Foundation::HANDLE;
            use windows::Win32::Storage::FileSystem::{
                GetFileAttributesW, SetFileAttributesW, FILE_ATTRIBUTE_NOT_CONTENT_INDEXED,
                FILE_FLAGS_AND_ATTRIBUTES, INVALID_FILE_ATTRIBUTES,
            };
            use windows::Win32::System::IO::DeviceIoControl;
            use windows::Win32::System::Ioctl::FSCTL_SET_SPARSE;

            let handle = HANDLE(setup_file.as_raw_handle() as _);
            unsafe {
                if let Err(e) =
                    DeviceIoControl(handle, FSCTL_SET_SPARSE, None, 0, None, 0, None, None)
                {
                    warn!(
                        "Could not set sparse flag on {}: {:?}. File will use real disk space.",
                        path.display(),
                        e
                    );
                }
                let wide: Vec<u16> = path
                    .to_string_lossy()
                    .encode_utf16()
                    .chain(std::iter::once(0))
                    .collect();
                let attrs = GetFileAttributesW(windows::core::PCWSTR(wide.as_ptr()));
                if attrs != INVALID_FILE_ATTRIBUTES {
                    let _ = SetFileAttributesW(
                        windows::core::PCWSTR(wide.as_ptr()),
                        FILE_FLAGS_AND_ATTRIBUTES(attrs | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED.0),
                    );
                }
            }
        }

        setup_file
            .set_len(size_bytes)
            .context("Failed to pre-allocate SSD cache file")?;
        drop(setup_file);

        // Step 2: Reopen with FILE_FLAG_NO_BUFFERING | FILE_FLAG_OVERLAPPED when 4KB-aligned
        #[cfg(windows)]
        let file = {
            use std::os::windows::fs::OpenOptionsExt;
            let use_direct = block_size % 4096 == 0;
            let mut opts = OpenOptions::new();
            opts.read(true).write(true).create(false);
            if use_direct {
                opts.custom_flags(FILE_FLAG_NO_BUFFERING | FILE_FLAG_OVERLAPPED);
                TierFile::OverlappedDirect(
                    opts.open(path)
                        .context("Failed to reopen SSD cache file for overlapped direct I/O")?,
                )
            } else {
                TierFile::Buffered(Mutex::new(
                    opts.open(path)
                        .context("Failed to reopen SSD cache file")?,
                ))
            }
        };

        #[cfg(not(windows))]
        let file = TierFile::Buffered(Mutex::new(
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(false)
                .open(path)
                .context("Failed to reopen SSD cache file")?,
        ));

        let free_slots = Arc::new(ArrayQueue::new(total_slots));
        for i in 0..total_slots {
            free_slots
                .push(i)
                .map_err(|_| anyhow::anyhow!("Queue full during initialization"))?;
        }

        Ok(Self {
            file,
            free_slots,
            block_size,
            total_slots,
            healthy: AtomicBool::new(true),
        })
    }

    #[inline]
    pub fn is_healthy(&self) -> bool {
        self.healthy.load(Ordering::Acquire)
    }

    pub fn mark_unhealthy(&self) {
        self.healthy.store(false, Ordering::Release);
        warn!("SSD cache tier marked as unhealthy — all L2 operations will be skipped");
    }

    pub fn allocate(&self) -> Option<usize> {
        if !self.is_healthy() {
            return None;
        }
        self.free_slots.pop()
    }

    pub fn free(&self, slot_id: usize) {
        if slot_id < self.total_slots {
            if self.free_slots.push(slot_id).is_err() {
                tracing::warn!(
                    "Failed to free SSD slot {} (queue full or double-free)",
                    slot_id
                );
            }
        }
    }

    #[cfg(windows)]
    fn overlapped_read(file: &File, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::Storage::FileSystem::ReadFile;
        use windows::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
        use windows::Win32::System::Threading::ResetEvent;

        with_io_event(|event| {
            let _ = unsafe { ResetEvent(event) };
            let handle = HANDLE(file.as_raw_handle() as _);
            let mut ov = OVERLAPPED::default();
            ov.Anonymous.Anonymous.Offset = offset as u32;
            ov.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
            ov.hEvent = event;

            let mut bytes_read = 0u32;
            let res = unsafe { ReadFile(handle, Some(buf), Some(&mut bytes_read), Some(&mut ov)) };
            if let Err(e) = res {
                let win32 = e.code().0 & 0xFFFF;
                if win32 == ERROR_IO_PENDING_CODE {
                    unsafe { GetOverlappedResult(handle, &ov, &mut bytes_read, true) }
                        .map_err(|err| format!("GetOverlappedResult(read) failed: {:?}", err))?;
                } else {
                    return Err(format!("ReadFile failed: {:?}", e));
                }
            }
            Ok(bytes_read as usize)
        })
        .map_err(|msg| std::io::Error::new(std::io::ErrorKind::Other, msg))
    }

    #[cfg(windows)]
    fn overlapped_write(file: &File, offset: u64, buf: &[u8]) -> std::io::Result<usize> {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::Storage::FileSystem::WriteFile;
        use windows::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
        use windows::Win32::System::Threading::ResetEvent;

        with_io_event(|event| {
            let _ = unsafe { ResetEvent(event) };
            let handle = HANDLE(file.as_raw_handle() as _);
            let mut ov = OVERLAPPED::default();
            ov.Anonymous.Anonymous.Offset = offset as u32;
            ov.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
            ov.hEvent = event;

            let mut bytes_written = 0u32;
            let res =
                unsafe { WriteFile(handle, Some(buf), Some(&mut bytes_written), Some(&mut ov)) };
            if let Err(e) = res {
                let win32 = e.code().0 & 0xFFFF;
                if win32 == ERROR_IO_PENDING_CODE {
                    unsafe { GetOverlappedResult(handle, &ov, &mut bytes_written, true) }
                        .map_err(|err| format!("GetOverlappedResult(write) failed: {:?}", err))?;
                } else {
                    return Err(format!("WriteFile failed: {:?}", e));
                }
            }
            Ok(bytes_written as usize)
        })
        .map_err(|msg| std::io::Error::new(std::io::ErrorKind::Other, msg))
    }

    pub fn read(&self, slot_id: usize, dst: &mut [u8]) -> Result<(), String> {
        if !self.is_healthy() {
            return Err("SSD cache tier is unhealthy (device removed or I/O error)".to_string());
        }
        if slot_id >= self.total_slots {
            return Err("Invalid slot ID".to_string());
        }
        if dst.len() > self.block_size {
            return Err("Destination buffer too large".to_string());
        }
        if dst.is_empty() {
            return Ok(());
        }

        let offset = (slot_id as u64) * (self.block_size as u64);
        let len = dst.len();

        let result: Result<(), String> = match &self.file {
            #[cfg(windows)]
            TierFile::OverlappedDirect(file) => {
                if (dst.as_ptr() as usize) & 4095 == 0 && len == self.block_size {
                    Self::overlapped_read(file, offset, dst)
                        .map_err(|e| format!("SSD overlapped read failed: {:?}", e))
                        .and_then(|read| {
                            if read < len {
                                Err(format!("SSD short read: expected {} bytes, got {}", len, read))
                            } else {
                                Ok(())
                            }
                        })
                } else {
                    with_bounce_buf(self.block_size, |bounce| {
                        let read = Self::overlapped_read(file, offset, bounce)
                            .map_err(|e| format!("SSD overlapped read failed: {:?}", e))?;
                        if read < len {
                            return Err(format!(
                                "SSD short read: expected {} bytes, got {}",
                                len, read
                            ));
                        }
                        dst.copy_from_slice(&bounce[..len]);
                        Ok(())
                    })
                }
            }
            TierFile::Buffered(mutex) => {
                let mut guard = mutex.lock().unwrap();
                (|| -> std::io::Result<()> {
                    guard.seek(SeekFrom::Start(offset))?;
                    guard.read_exact(dst)
                })()
                .map_err(|e| format!("SSD read failed: {:?}", e))
            }
        };

        if result.is_err() {
            self.mark_unhealthy();
        }
        result
    }

    pub fn write(&self, slot_id: usize, src: &[u8]) -> Result<(), String> {
        if !self.is_healthy() {
            return Err("SSD cache tier is unhealthy (device removed or I/O error)".to_string());
        }
        if slot_id >= self.total_slots {
            return Err("Invalid slot ID".to_string());
        }
        if src.len() > self.block_size {
            return Err("Source buffer too large".to_string());
        }
        if src.is_empty() {
            return Ok(());
        }

        let offset = (slot_id as u64) * (self.block_size as u64);
        let len = src.len();

        let result: Result<(), String> = match &self.file {
            #[cfg(windows)]
            TierFile::OverlappedDirect(file) => {
                if (src.as_ptr() as usize) & 4095 == 0 && len == self.block_size {
                    Self::overlapped_write(file, offset, src)
                        .map_err(|e| format!("SSD overlapped write failed: {:?}", e))
                        .and_then(|written| {
                            if written != self.block_size {
                                Err(format!(
                                    "SSD short write: expected {} bytes, got {}",
                                    self.block_size, written
                                ))
                            } else {
                                Ok(())
                            }
                        })
                } else {
                    with_bounce_buf(self.block_size, |bounce| {
                        bounce[..len].copy_from_slice(src);
                        if len < self.block_size {
                            bounce[len..].fill(0);
                        }
                        let written = Self::overlapped_write(file, offset, bounce)
                            .map_err(|e| format!("SSD overlapped write failed: {:?}", e))?;
                        if written != self.block_size {
                            return Err(format!(
                                "SSD short write: expected {} bytes, got {}",
                                self.block_size, written
                            ));
                        }
                        Ok(())
                    })
                }
            }
            TierFile::Buffered(mutex) => {
                let mut guard = mutex.lock().unwrap();
                (|| -> std::io::Result<()> {
                    guard.seek(SeekFrom::Start(offset))?;
                    guard.write_all(src)?;
                    if len < self.block_size {
                        let zeros = [0u8; 4096];
                        let mut rem = self.block_size - len;
                        while rem > 0 {
                            let n = rem.min(zeros.len());
                            guard.write_all(&zeros[..n])?;
                            rem -= n;
                        }
                    }
                    Ok(())
                })()
                .map_err(|e| format!("SSD write failed: {:?}", e))
            }
        };

        if result.is_err() {
            self.mark_unhealthy();
        }
        result
    }

    /// Write up to 16 slots concurrently via Win32 `FILE_FLAG_OVERLAPPED` batching
    /// so SATA/NVMe drives see deep NCQ queue depth (works on all Windows 10+ x64).
    pub fn write_batch(&self, items: &[(usize, &[u8])]) -> Vec<Result<(), String>> {
        let mut results = Vec::with_capacity(items.len());
        if items.is_empty() {
            return results;
        }
        if !self.is_healthy() {
            for _ in items {
                results.push(Err(
                    "SSD cache tier is unhealthy (device removed or I/O error)".to_string(),
                ));
            }
            return results;
        }

        match &self.file {
            #[cfg(windows)]
            TierFile::OverlappedDirect(file) => {
                use std::os::windows::io::AsRawHandle;
                use windows::Win32::Foundation::HANDLE;
                use windows::Win32::Storage::FileSystem::WriteFile;
                use windows::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
                use windows::Win32::System::Threading::{
                    ResetEvent, WaitForMultipleObjects, INFINITE,
                };

                let handle = HANDLE(file.as_raw_handle() as _);
                let mut any_error = false;

                for chunk in items.chunks(OVERLAPPED_BATCH_MAX) {
                    let n = chunk.len();
                    let mut chunk_res: Vec<Result<(), String>> = (0..n).map(|_| Ok(())).collect();

                    let pool_err = BATCH_IO_POOL.with(|cell| -> Result<(), String> {
                        let mut pool = cell.borrow_mut();
                        while pool.len() < n {
                            let ev = ThreadOverlappedEvent::create()?;
                            let buf = AlignedBounceBuf::new(self.block_size)?;
                            pool.push((ev, buf));
                        }
                        for (_, buf) in pool.iter_mut().take(n) {
                            let _ = buf.ensure_size(self.block_size)?;
                        }

                        let mut ovs = vec![OVERLAPPED::default(); n];
                        let mut aligned_lens = vec![0usize; n];
                        let mut pending_indices = Vec::with_capacity(n);
                        let mut pending_handles = Vec::with_capacity(n);

                        for (i, &(slot_id, src)) in chunk.iter().enumerate() {
                            if slot_id >= self.total_slots {
                                chunk_res[i] = Err("Invalid slot ID".to_string());
                                continue;
                            }
                            if src.len() > self.block_size {
                                chunk_res[i] = Err("Source buffer too large".to_string());
                                continue;
                            }
                            if src.is_empty() {
                                continue;
                            }
                            let aligned_len = ((src.len() + 4095) & !4095).min(self.block_size);
                            aligned_lens[i] = aligned_len;
                            let offset = (slot_id as u64) * (self.block_size as u64);

                            let (ev, bounce) = &mut pool[i];
                            let slice = unsafe {
                                std::slice::from_raw_parts_mut(bounce.ptr, aligned_len)
                            };
                            slice[..src.len()].copy_from_slice(src);
                            if src.len() < aligned_len {
                                slice[src.len()..aligned_len].fill(0);
                            }

                            unsafe {
                                let _ = ResetEvent(ev.0);
                            }
                            ovs[i].Anonymous.Anonymous.Offset = offset as u32;
                            ovs[i].Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
                            ovs[i].hEvent = ev.0;

                            let mut written = 0u32;
                            let res = unsafe {
                                WriteFile(
                                    handle,
                                    Some(slice),
                                    Some(&mut written),
                                    Some(&mut ovs[i]),
                                )
                            };
                            match res {
                                Ok(()) => {
                                    if written as usize != aligned_len {
                                        chunk_res[i] = Err(format!(
                                            "SSD batch short write: expected {} bytes, got {}",
                                            aligned_len, written
                                        ));
                                        any_error = true;
                                    }
                                }
                                Err(e) => {
                                    let win32 = e.code().0 & 0xFFFF;
                                    if win32 == ERROR_IO_PENDING_CODE {
                                        pending_indices.push(i);
                                        pending_handles.push(ev.0);
                                    } else {
                                        chunk_res[i] =
                                            Err(format!("SSD batch WriteFile failed: {:?}", e));
                                        any_error = true;
                                    }
                                }
                            }
                        }

                        if !pending_handles.is_empty() {
                            let wait_res = unsafe {
                                WaitForMultipleObjects(&pending_handles, true, INFINITE)
                            };
                            let wait_failed = wait_res.0 == u32::MAX;
                            for &i in &pending_indices {
                                if wait_failed {
                                    chunk_res[i] =
                                        Err("WaitForMultipleObjects failed in batch write".to_string());
                                    any_error = true;
                                    continue;
                                }
                                let mut written = 0u32;
                                match unsafe {
                                    GetOverlappedResult(handle, &ovs[i], &mut written, false)
                                } {
                                    Ok(()) => {
                                        if written as usize != aligned_lens[i] {
                                            chunk_res[i] = Err(format!(
                                                "SSD batch short write: expected {} bytes, got {}",
                                                aligned_lens[i], written
                                            ));
                                            any_error = true;
                                        }
                                    }
                                    Err(err) => {
                                        chunk_res[i] = Err(format!(
                                            "GetOverlappedResult(batch write) failed: {:?}",
                                            err
                                        ));
                                        any_error = true;
                                    }
                                }
                            }
                        }
                        Ok(())
                    });

                    if let Err(e) = pool_err {
                        any_error = true;
                        for r in &mut chunk_res {
                            *r = Err(e.clone());
                        }
                    }
                    results.extend(chunk_res);
                }

                if any_error {
                    self.mark_unhealthy();
                }
            }
            TierFile::Buffered(_) => {
                for &(slot_id, src) in items {
                    results.push(self.write_trimmed(slot_id, src));
                }
            }
        }
        results
    }

    pub fn read_trimmed_with<F, R>(&self, slot_id: usize, exact_len: usize, f: F) -> Result<R, String>
    where
        F: FnOnce(&[u8]) -> Result<R, String>,
    {
        if !self.is_healthy() {
            return Err("SSD cache tier is unhealthy (device removed or I/O error)".to_string());
        }
        if slot_id >= self.total_slots {
            return Err("Invalid slot ID".to_string());
        }
        if exact_len > self.block_size {
            return Err("Invalid trimmed read length".to_string());
        }
        if exact_len == 0 {
            return f(&[]);
        }

        let aligned_len = ((exact_len + 4095) & !4095).min(self.block_size);
        let offset = (slot_id as u64) * (self.block_size as u64);

        let result: Result<R, String> = match &self.file {
            #[cfg(windows)]
            TierFile::OverlappedDirect(file) => with_bounce_buf(aligned_len, |bounce| {
                let read = Self::overlapped_read(file, offset, bounce)
                    .map_err(|e| format!("SSD trimmed read failed: {:?}", e))?;
                if read < exact_len {
                    return Err(format!(
                        "SSD trimmed short read: expected >= {} bytes, got {}",
                        exact_len, read
                    ));
                }
                f(&bounce[..exact_len])
            }),
            TierFile::Buffered(mutex) => with_bounce_buf(exact_len, |bounce| {
                let mut guard = mutex.lock().unwrap();
                (|| -> std::io::Result<()> {
                    guard.seek(SeekFrom::Start(offset))?;
                    guard.read_exact(bounce)
                })()
                .map_err(|e| format!("SSD trimmed read failed: {:?}", e))?;
                f(bounce)
            }),
        };

        if result.is_err() {
            self.mark_unhealthy();
        }
        result
    }

    pub fn read_trimmed(&self, slot_id: usize, exact_len: usize, dst: &mut [u8]) -> Result<(), String> {
        if !self.is_healthy() {
            return Err("SSD cache tier is unhealthy (device removed or I/O error)".to_string());
        }
        if slot_id >= self.total_slots {
            return Err("Invalid slot ID".to_string());
        }
        if exact_len > dst.len() || exact_len > self.block_size {
            return Err("Invalid trimmed read length".to_string());
        }
        if exact_len == 0 {
            return Ok(());
        }

        let aligned_len = ((exact_len + 4095) & !4095).min(self.block_size);
        let offset = (slot_id as u64) * (self.block_size as u64);

        let result: Result<(), String> = match &self.file {
            #[cfg(windows)]
            TierFile::OverlappedDirect(file) => with_bounce_buf(aligned_len, |bounce| {
                let read = Self::overlapped_read(file, offset, bounce)
                    .map_err(|e| format!("SSD trimmed read failed: {:?}", e))?;
                if read < exact_len {
                    return Err(format!(
                        "SSD trimmed short read: expected >= {} bytes, got {}",
                        exact_len, read
                    ));
                }
                dst[..exact_len].copy_from_slice(&bounce[..exact_len]);
                Ok(())
            }),
            TierFile::Buffered(mutex) => {
                let mut guard = mutex.lock().unwrap();
                (|| -> std::io::Result<()> {
                    guard.seek(SeekFrom::Start(offset))?;
                    guard.read_exact(&mut dst[..exact_len])
                })()
                .map_err(|e| format!("SSD trimmed read failed: {:?}", e))
            }
        };

        if result.is_err() {
            self.mark_unhealthy();
        }
        result
    }

    /// Write only the 4 KB-aligned prefix covering `src.len()` bytes of a slot.
    pub fn write_trimmed(&self, slot_id: usize, src: &[u8]) -> Result<(), String> {
        if !self.is_healthy() {
            return Err("SSD cache tier is unhealthy (device removed or I/O error)".to_string());
        }
        if slot_id >= self.total_slots {
            return Err("Invalid slot ID".to_string());
        }
        if src.len() > self.block_size {
            return Err("Source buffer too large".to_string());
        }
        if src.is_empty() {
            return Ok(());
        }

        let aligned_len = ((src.len() + 4095) & !4095).min(self.block_size);
        let offset = (slot_id as u64) * (self.block_size as u64);
        let len = src.len();

        let result: Result<(), String> = match &self.file {
            #[cfg(windows)]
            TierFile::OverlappedDirect(file) => with_bounce_buf(aligned_len, |bounce| {
                bounce[..len].copy_from_slice(src);
                if len < aligned_len {
                    bounce[len..].fill(0);
                }
                let written = Self::overlapped_write(file, offset, bounce)
                    .map_err(|e| format!("SSD trimmed write failed: {:?}", e))?;
                if written != aligned_len {
                    return Err(format!(
                        "SSD trimmed short write: expected {} bytes, got {}",
                        aligned_len, written
                    ));
                }
                Ok(())
            }),
            TierFile::Buffered(mutex) => {
                let mut guard = mutex.lock().unwrap();
                (|| -> std::io::Result<()> {
                    guard.seek(SeekFrom::Start(offset))?;
                    guard.write_all(src)
                })()
                .map_err(|e| format!("SSD trimmed write failed: {:?}", e))
            }
        };

        if result.is_err() {
            self.mark_unhealthy();
        }
        result
    }

    pub fn reserve_slots(&self, slots_to_reserve: &[usize]) {
        let reserve_set: std::collections::HashSet<usize> =
            slots_to_reserve.iter().copied().collect();
        let mut kept = Vec::new();
        let initial = self.free_slots.len();
        while let Some(s) = self.free_slots.pop() {
            if !reserve_set.contains(&s) {
                kept.push(s);
            }
        }
        let reserved_count = initial - kept.len();
        for s in kept {
            let _ = self.free_slots.push(s);
        }
        if reserved_count > 0 {
            tracing::info!("SsdTier: reserved {} slots in allocator", reserved_count);
        }
    }

    pub fn free_slots(&self) -> usize {
        self.free_slots.len()
    }

    pub fn block_size(&self) -> usize {
        self.block_size
    }

    pub fn total_slots(&self) -> usize {
        self.total_slots
    }

    pub fn flush(&self) -> std::io::Result<()> {
        if !self.is_healthy() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "SSD cache tier is unhealthy",
            ));
        }
        match &self.file {
            #[cfg(windows)]
            TierFile::OverlappedDirect(file) => file.sync_data(),
            TierFile::Buffered(mutex) => mutex.lock().unwrap().sync_data(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn test_ssd_tier_basic() -> Result<()> {
        let temp_dir = std::env::temp_dir();
        let path = temp_dir.join("ssd_test_basic.bin");
        let size_bytes = 1024 * 64;
        let block_size = 1024;
        let ssd = SsdTier::new(&path, size_bytes, block_size)?;

        assert!(ssd.is_healthy());

        let slot = ssd.allocate().expect("Should allocate");
        let data = vec![0x42u8; block_size];
        ssd.write(slot, &data).map_err(|e| anyhow::anyhow!(e))?;

        let mut read_data = vec![0u8; block_size];
        ssd.read(slot, &mut read_data)
            .map_err(|e| anyhow::anyhow!(e))?;

        assert_eq!(data, read_data);
        ssd.free(slot);
        assert_eq!(ssd.free_slots(), 64);
        let _ = std::fs::remove_file(path);
        Ok(())
    }

    #[test]
    fn test_ssd_tier_concurrent() -> Result<()> {
        let temp_dir = std::env::temp_dir();
        let path = temp_dir.join("ssd_test_concurrent.bin");
        let size_bytes = 1024 * 1024;
        let block_size = 1024;
        let ssd = Arc::new(SsdTier::new(&path, size_bytes, block_size)?);

        let mut handles = Vec::new();
        for _ in 0..10 {
            let ssd_clone = ssd.clone();
            handles.push(thread::spawn(move || {
                let slot = ssd_clone.allocate().expect("Failed to allocate");
                let data = vec![0xafu8; block_size];
                ssd_clone.write(slot, &data).expect("Write failed");

                let mut read_data = vec![0u8; block_size];
                ssd_clone.read(slot, &mut read_data).expect("Read failed");
                assert_eq!(data, read_data);

                ssd_clone.free(slot);
            }));
        }

        for handle in handles {
            handle.join().expect("Thread panicked");
        }

        assert_eq!(ssd.free_slots(), 1024);
        let _ = std::fs::remove_file(path);
        Ok(())
    }

    #[test]
    fn test_ssd_tier_direct_io_parallel_64k() -> Result<()> {
        let temp_dir = std::env::temp_dir();
        let path = temp_dir.join("ssd_test_direct_64k.bin");
        let block_size = 64 * 1024;
        let total_slots = 64usize;
        let ssd = Arc::new(SsdTier::new(
            &path,
            (block_size * total_slots) as u64,
            block_size,
        )?);

        let mut handles = Vec::new();
        for t in 0..8u8 {
            let ssd_clone = ssd.clone();
            handles.push(thread::spawn(move || {
                for iter in 0..4u8 {
                    let slot = ssd_clone.allocate().expect("Failed to allocate 64K slot");
                    let pattern = t.wrapping_mul(17).wrapping_add(iter);
                    let data = vec![pattern; block_size];
                    ssd_clone.write(slot, &data).expect("Direct write failed");

                    let mut read_data = vec![0u8; block_size];
                    ssd_clone
                        .read(slot, &mut read_data)
                        .expect("Direct read failed");
                    assert_eq!(data, read_data);

                    ssd_clone.free(slot);
                }
            }));
        }

        for handle in handles {
            handle.join().expect("Thread panicked");
        }

        ssd.flush()?;
        assert_eq!(ssd.free_slots(), total_slots);
        let _ = std::fs::remove_file(path);
        Ok(())
    }

    #[test]
    fn test_unhealthy_tier_returns_errors() -> Result<()> {
        let temp_dir = std::env::temp_dir();
        let path = temp_dir.join("ssd_test_unhealthy.bin");
        let ssd = SsdTier::new(&path, 1024, 256)?;

        assert!(ssd.is_healthy());

        ssd.mark_unhealthy();
        assert!(!ssd.is_healthy());

        assert!(ssd.allocate().is_none());
        assert!(ssd.read(0, &mut vec![0u8; 256]).is_err());
        assert!(ssd.write(0, &vec![0u8; 256]).is_err());
        assert!(ssd.flush().is_err());

        let _ = std::fs::remove_file(path);
        Ok(())
    }

    #[test]
    fn test_ssd_tier_write_batch_mixed_sizes_direct_64k() -> Result<()> {
        let temp_dir = std::env::temp_dir();
        let path = temp_dir.join("ssd_test_batch_64k.bin");
        let block_size = 64 * 1024;
        let total_slots = 32usize;
        let ssd = SsdTier::new(&path, (block_size * total_slots) as u64, block_size)?;

        let p0 = vec![0x11u8; 4096];
        let p1 = vec![0x22u8; 17_000];
        let p2 = vec![0x33u8; block_size];
        let p3 = vec![0x44u8; 12_345];
        let batch: Vec<(usize, &[u8])> = vec![
            (0, p0.as_slice()),
            (1, p1.as_slice()),
            (2, p2.as_slice()),
            (3, p3.as_slice()),
        ];
        let res = ssd.write_batch(&batch);
        assert_eq!(res.len(), 4);
        for r in res {
            r.expect("batch write item failed");
        }

        for &(slot, expected) in &batch {
            let mut read_buf = vec![0u8; expected.len()];
            ssd.read_trimmed(slot, expected.len(), &mut read_buf)
                .expect("trimmed readback failed");
            assert_eq!(read_buf, expected);
        }

        let _ = std::fs::remove_file(path);
        Ok(())
    }
}
