use anyhow::{anyhow, Result};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::sync::Mutex;
use tracing::{info, warn};

const JOURNAL_MAGIC: u32 = 0x4E4F5641; // "NOVA"
const JOURNAL_VERSION: u32 = 2;
const JOURNAL_HEADER_SIZE: u64 = 16;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct JournalEntryHeader {
    magic: u32,
    sequence: u64,
    block_id: u64,
    volume_id: u32,
    offset: u64,
    length: u32,
    checksum: u32,
    committed: u32,
    slot_id: u32,
    backend_id: u32,
}

impl JournalEntryHeader {
    fn size() -> usize {
        std::mem::size_of::<Self>()
    }
}

const CRC32_TABLE: [u32; 256] = generate_crc32_table();

const fn generate_crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut j = 0;
        while j < 8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB88320;
            } else {
                crc >>= 1;
            }
            j += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFFFFFF;
    for &byte in data {
        crc = CRC32_TABLE[((crc ^ byte as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc ^ 0xFFFFFFFF
}

#[derive(Debug, Clone)]
pub struct JournalEntryMeta {
    pub block_id: u64,
    pub volume_id: u32,
    pub offset: u64,
    pub length: u32,
    pub slot_id: u32,
}

struct JournalState {
    file: Option<File>,
    /// Maps sequence number -> byte offset of `JournalEntryHeader` for O(1) commits.
    offsets: HashMap<u64, u64>,
}

pub struct Journal {
    state: Mutex<JournalState>,
    path: PathBuf,
    l2_pool: Arc<parking_lot::RwLock<nova_cache_core::l2_pool::L2Pool>>,
    max_entry_len: u32,
    next_sequence: AtomicU64,
    uncommitted_count: AtomicU64,
}

impl Journal {
    pub fn open(
        path: PathBuf,
        l2_pool: Arc<parking_lot::RwLock<nova_cache_core::l2_pool::L2Pool>>,
        block_size: usize,
    ) -> Result<Self> {
        let file = if path.exists() {
            OpenOptions::new().read(true).write(true).open(&path)?
        } else {
            let mut f = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .open(&path)?;

            let mut hdr = [0u8; 16];
            hdr[0..4].copy_from_slice(&JOURNAL_MAGIC.to_le_bytes());
            hdr[4..8].copy_from_slice(&JOURNAL_VERSION.to_le_bytes());
            f.write_all(&hdr)?;
            f.sync_all()?;
            info!("Created new journal at {}", path.display());
            f
        };

        let journal = Self {
            state: Mutex::new(JournalState {
                file: Some(file),
                offsets: HashMap::new(),
            }),
            path,
            l2_pool,
            max_entry_len: block_size.max(65536) as u32,
            next_sequence: AtomicU64::new(1),
            uncommitted_count: AtomicU64::new(0),
        };

        journal.scan_and_replay()?;
        Ok(journal)
    }

    /// Release the underlying journal file handle (used on USB eject / L2 offline fallback).
    pub fn close_handle(&self) {
        if let Ok(mut st) = self.state.lock() {
            st.file = None;
            st.offsets.clear();
        }
        self.uncommitted_count.store(0, Ordering::Relaxed);
    }

    /// Reopen the journal file and replay any uncommitted CRC32-valid entries after L2 reconnect.
    pub fn reopen(&self) -> Result<()> {
        let file = if self.path.exists() {
            OpenOptions::new().read(true).write(true).open(&self.path)?
        } else {
            let mut f = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .open(&self.path)?;
            let mut hdr = [0u8; 16];
            hdr[0..4].copy_from_slice(&JOURNAL_MAGIC.to_le_bytes());
            hdr[4..8].copy_from_slice(&JOURNAL_VERSION.to_le_bytes());
            f.write_all(&hdr)?;
            f.sync_all()?;
            f
        };
        {
            let mut st = self
                .state
                .lock()
                .map_err(|e| anyhow!("Lock poisoned: {}", e))?;
            st.file = Some(file);
            st.offsets.clear();
        }
        self.scan_and_replay()
    }

    fn scan_and_replay(&self) -> Result<()> {
        let mut st = self
            .state
            .lock()
            .map_err(|e| anyhow!("Lock poisoned: {}", e))?;

        let JournalState {
            file: ref mut file_opt,
            ref mut offsets,
        } = *st;
        offsets.clear();
        let file = match file_opt.as_mut() {
            Some(f) => f,
            None => return Ok(()),
        };
        file.seek(SeekFrom::Start(0))?;
        let mut hdr_buf = [0u8; 16];
        if file.read(&mut hdr_buf)? < 16 {
            info!("Journal empty or corrupt header, starting fresh");
            return Ok(());
        }

        let magic = u32::from_le_bytes([hdr_buf[0], hdr_buf[1], hdr_buf[2], hdr_buf[3]]);
        let file_version = u32::from_le_bytes([hdr_buf[4], hdr_buf[5], hdr_buf[6], hdr_buf[7]]);
        if magic != JOURNAL_MAGIC || (file_version != 1 && file_version != JOURNAL_VERSION) {
            warn!(
                "Journal header mismatch (magic=0x{:08X}, ver={}), reinitializing as v{}",
                magic, file_version, JOURNAL_VERSION
            );
            file.set_len(0)?;
            file.seek(SeekFrom::Start(0))?;
            file.write_all(&JOURNAL_MAGIC.to_le_bytes())?;
            file.write_all(&JOURNAL_VERSION.to_le_bytes())?;
            file.write_all(&[0u8; 8])?;
            file.sync_all()?;
            return Ok(());
        }

        let hdr_read_size = if file_version == 1 {
            56usize
        } else {
            std::mem::size_of::<JournalEntryHeader>()
        };
        let mut max_seq: u64 = 0;
        let mut uncommitted: Vec<(JournalEntryHeader, Vec<u8>)> = Vec::new();

        loop {
            let pos = file.stream_position()?;
            let mut entry_hdr_buf = [0u8; std::mem::size_of::<JournalEntryHeader>()];
            match file.read_exact(&mut entry_hdr_buf[..hdr_read_size]) {
                Ok(_) => {}
                Err(_) => break,
            }

            let entry_hdr =
                unsafe { std::ptr::read(entry_hdr_buf.as_ptr() as *const JournalEntryHeader) };

            if entry_hdr.magic != JOURNAL_MAGIC {
                break;
            }

            if entry_hdr.sequence > max_seq {
                max_seq = entry_hdr.sequence;
            }

            if entry_hdr.length > 0 && entry_hdr.length <= self.max_entry_len {
                offsets.insert(entry_hdr.sequence, pos);
                if entry_hdr.committed == 0 {
                    let mut data = vec![0u8; entry_hdr.length as usize];
                    if file.read_exact(&mut data).is_err() {
                        break;
                    }
                    uncommitted.push((entry_hdr, data));
                } else {
                    if file.seek(SeekFrom::Current(entry_hdr.length as i64)).is_err() {
                        break;
                    }
                }
            } else {
                break;
            }
        }

        self.next_sequence.store(max_seq + 1, Ordering::Relaxed);

        if !uncommitted.is_empty() {
            info!(
                "Journal: {} uncommitted entries found, replaying...",
                uncommitted.len()
            );
            for (hdr, data) in &uncommitted {
                let actual_crc = crc32_ieee(data);
                if actual_crc != hdr.checksum {
                    warn!(
                        "Journal replay: CRC32 mismatch for block_id=0x{:016X} (expected 0x{:08X}, got 0x{:08X}). Skipping.",
                        hdr.block_id, hdr.checksum, actual_crc
                    );
                    Self::mark_committed_o1(&mut st, hdr.sequence, self.max_entry_len)?;
                    continue;
                }
                if let Err(e) = self.replay_entry_to_disk(hdr, data) {
                    warn!(
                        "Journal replay failed for block_id=0x{:016X}: {:?}. Marking committed anyway.",
                        hdr.block_id, e
                    );
                } else {
                    info!(
                        "Journal replay: block_id=0x{:016X} written to disk",
                        hdr.block_id
                    );
                }
                Self::mark_committed_o1(&mut st, hdr.sequence, self.max_entry_len)?;
            }
            if let Some(f) = st.file.as_mut() {
                f.sync_all()?;
            }
            info!("Journal replay complete");
        } else {
            info!("Journal: all entries committed");
        }

        if file_version == 1 {
            // Upgrade legacy v1 journal file header in-place after replay (all entries committed).
            if let Some(f) = st.file.as_mut() {
                f.set_len(0)?;
                f.seek(SeekFrom::Start(0))?;
                f.write_all(&JOURNAL_MAGIC.to_le_bytes())?;
                f.write_all(&JOURNAL_VERSION.to_le_bytes())?;
                f.write_all(&[0u8; 8])?;
                f.sync_all()?;
            }
            st.offsets.clear();
            info!("Journal upgraded from v1 to v{}", JOURNAL_VERSION);
        }

        self.uncommitted_count.store(0, Ordering::Relaxed);
        Ok(())
    }

    fn mark_committed_o1(st: &mut JournalState, sequence: u64, max_entry_len: u32) -> Result<()> {
        let file = match st.file.as_mut() {
            Some(f) => f,
            None => return Ok(()),
        };
        if let Some(&pos) = st.offsets.get(&sequence) {
            let committed_offset = pos + std::mem::offset_of!(JournalEntryHeader, committed) as u64;
            file.seek(SeekFrom::Start(committed_offset))?;
            file.write_all(&1u32.to_le_bytes())?;
            return Ok(());
        }

        // Fallback scan only if sequence was not indexed
        file.seek(SeekFrom::Start(JOURNAL_HEADER_SIZE))?;
        loop {
            let pos = file.stream_position()?;
            let mut entry_hdr_buf = [0u8; std::mem::size_of::<JournalEntryHeader>()];
            match file.read_exact(&mut entry_hdr_buf) {
                Ok(_) => {}
                Err(_) => break,
            }

            let entry_hdr =
                unsafe { std::ptr::read(entry_hdr_buf.as_ptr() as *const JournalEntryHeader) };

            if entry_hdr.magic != JOURNAL_MAGIC {
                break;
            }

            if entry_hdr.sequence == sequence {
                st.offsets.insert(sequence, pos);
                let committed_offset =
                    pos + std::mem::offset_of!(JournalEntryHeader, committed) as u64;
                file.seek(SeekFrom::Start(committed_offset))?;
                file.write_all(&1u32.to_le_bytes())?;
                return Ok(());
            }

            if entry_hdr.length > 0 && entry_hdr.length <= max_entry_len {
                if file.seek(SeekFrom::Current(entry_hdr.length as i64)).is_err() {
                    break;
                }
            } else {
                break;
            }
        }
        Ok(())
    }

    fn replay_entry_to_disk(&self, hdr: &JournalEntryHeader, data: &[u8]) -> Result<()> {
        let pool = self.l2_pool.read();
        let slot = nova_cache_core::l2_pool::L2Slot::raw(hdr.backend_id, hdr.slot_id);
        pool.write(&slot, data).map_err(|e| anyhow!(e))
    }

    pub fn append(
        &self,
        block_id: u64,
        volume_id: u32,
        offset: u64,
        slot_id: u32,
        data: &[u8],
    ) -> Result<u64> {
        self.append_on(block_id, volume_id, offset, 0, slot_id, data)
    }

    pub fn append_on(
        &self,
        block_id: u64,
        volume_id: u32,
        offset: u64,
        backend_id: u32,
        slot_id: u32,
        data: &[u8],
    ) -> Result<u64> {
        let mut st = self
            .state
            .lock()
            .map_err(|e| anyhow!("Lock poisoned: {}", e))?;

        let sequence = self.next_sequence.fetch_add(1, Ordering::Relaxed);
        let checksum = crc32_ieee(data);

        let entry = JournalEntryHeader {
            magic: JOURNAL_MAGIC,
            sequence,
            block_id,
            volume_id,
            offset,
            length: data.len() as u32,
            checksum,
            committed: 0,
            slot_id,
            backend_id,
        };

        let file = st
            .file
            .as_mut()
            .ok_or_else(|| anyhow!("Journal handle is offline (L1-only mode)"))?;
        let pos = file.seek(SeekFrom::End(0))?;

        let hdr_bytes = unsafe {
            std::slice::from_raw_parts(
                &entry as *const JournalEntryHeader as *const u8,
                JournalEntryHeader::size(),
            )
        };
        file.write_all(hdr_bytes)?;
        file.write_all(data)?;
        st.offsets.insert(sequence, pos);

        self.uncommitted_count.fetch_add(1, Ordering::Relaxed);

        Ok(sequence)
    }

    pub fn commit_batch(&self, sequences: &[u64]) -> Result<()> {
        if sequences.is_empty() {
            return Ok(());
        }

        let mut st = self
            .state
            .lock()
            .map_err(|e| anyhow!("Lock poisoned: {}", e))?;
        if st.file.is_none() {
            return Ok(());
        }

        for &seq in sequences {
            Self::mark_committed_o1(&mut st, seq, self.max_entry_len)?;
        }

        if let Some(f) = st.file.as_mut() {
            f.sync_all()?;
        }
        self.uncommitted_count
            .fetch_sub(sequences.len() as u64, Ordering::Relaxed);

        Ok(())
    }

    pub fn commit(&self, sequence: u64) -> Result<()> {
        let mut st = self
            .state
            .lock()
            .map_err(|e| anyhow!("Lock poisoned: {}", e))?;
        if st.file.is_none() {
            return Ok(());
        }
        Self::mark_committed_o1(&mut st, sequence, self.max_entry_len)?;
        if let Some(f) = st.file.as_mut() {
            f.sync_all()?;
        }
        self.uncommitted_count.fetch_sub(1, Ordering::Relaxed);
        Ok(())
    }

    pub fn uncommitted_count(&self) -> u64 {
        self.uncommitted_count.load(Ordering::Relaxed)
    }

    pub fn is_empty(&self) -> bool {
        self.uncommitted_count.load(Ordering::Relaxed) == 0
    }

    pub fn file_size(&self) -> u64 {
        std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0)
    }

    pub fn scan_committed_entries(&self) -> Result<Vec<JournalEntryMeta>> {
        let mut st = self
            .state
            .lock()
            .map_err(|e| anyhow!("Lock poisoned: {}", e))?;

        let file = match st.file.as_mut() {
            Some(f) => f,
            None => return Ok(Vec::new()),
        };
        file.seek(SeekFrom::Start(0))?;
        let mut hdr_buf = [0u8; 16];
        if file.read(&mut hdr_buf)? < 16 {
            return Ok(Vec::new());
        }

        let magic = u32::from_le_bytes([hdr_buf[0], hdr_buf[1], hdr_buf[2], hdr_buf[3]]);
        if magic != JOURNAL_MAGIC {
            return Ok(Vec::new());
        }

        let mut entries = Vec::new();

        loop {
            let mut entry_hdr_buf = [0u8; std::mem::size_of::<JournalEntryHeader>()];
            match file.read_exact(&mut entry_hdr_buf) {
                Ok(_) => {}
                Err(_) => break,
            }

            let entry_hdr =
                unsafe { std::ptr::read(entry_hdr_buf.as_ptr() as *const JournalEntryHeader) };

            if entry_hdr.magic != JOURNAL_MAGIC {
                break;
            }

            if entry_hdr.length > 0 && entry_hdr.length <= self.max_entry_len {
                if file.seek(SeekFrom::Current(entry_hdr.length as i64)).is_err() {
                    break;
                }
                if entry_hdr.committed != 0 {
                    entries.push(JournalEntryMeta {
                        block_id: entry_hdr.block_id,
                        volume_id: entry_hdr.volume_id,
                        offset: entry_hdr.offset,
                        length: entry_hdr.length,
                        slot_id: entry_hdr.slot_id,
                    });
                }
            } else {
                break;
            }
        }

        Ok(entries)
    }

    pub fn truncate(&self) -> Result<()> {
        let mut st = self
            .state
            .lock()
            .map_err(|e| anyhow!("Lock poisoned: {}", e))?;

        let JournalState {
            file: ref mut file_opt,
            ref mut offsets,
        } = *st;
        let file = match file_opt.as_mut() {
            Some(f) => f,
            None => return Ok(()),
        };
        file.seek(SeekFrom::Start(JOURNAL_HEADER_SIZE))?;
        let mut entries: Vec<(JournalEntryHeader, Vec<u8>)> = Vec::new();

        loop {
            let mut entry_hdr_buf = [0u8; std::mem::size_of::<JournalEntryHeader>()];
            match file.read_exact(&mut entry_hdr_buf) {
                Ok(_) => {}
                Err(_) => break,
            }

            let entry_hdr =
                unsafe { std::ptr::read(entry_hdr_buf.as_ptr() as *const JournalEntryHeader) };

            if entry_hdr.magic != JOURNAL_MAGIC {
                break;
            }

            if entry_hdr.length == 0 || entry_hdr.length > self.max_entry_len {
                break;
            }

            if entry_hdr.committed == 0 {
                let mut data = vec![0u8; entry_hdr.length as usize];
                if file.read_exact(&mut data).is_err() {
                    break;
                }
                entries.push((entry_hdr, data));
            } else if file.seek(SeekFrom::Current(entry_hdr.length as i64)).is_err() {
                break;
            }
        }

        file.seek(SeekFrom::Start(0))?;
        file.set_len(0)?;
        offsets.clear();

        file.write_all(&JOURNAL_MAGIC.to_le_bytes())?;
        file.write_all(&JOURNAL_VERSION.to_le_bytes())?;
        file.write_all(&[0u8; 8])?;

        for (hdr, data) in &entries {
            let pos = file.stream_position()?;
            let hdr_bytes = unsafe {
                std::slice::from_raw_parts(
                    hdr as *const JournalEntryHeader as *const u8,
                    JournalEntryHeader::size(),
                )
            };
            file.write_all(hdr_bytes)?;
            file.write_all(data)?;
            offsets.insert(hdr.sequence, pos);
        }

        file.sync_all()?;

        self.uncommitted_count
            .store(entries.len() as u64, Ordering::Relaxed);
        info!(
            "Journal truncated: {} uncommitted entries retained",
            entries.len()
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nova_cache_core::l2_pool::L2Pool;

    fn crc32_bit_by_bit(data: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFFFFFF;
        for &byte in data {
            crc ^= byte as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xEDB88320
                } else {
                    crc >> 1
                };
            }
        }
        crc ^ 0xFFFFFFFF
    }

    #[test]
    fn test_crc32_table_matches_reference() {
        for sample in [b"".as_slice(), b"NovaCache", b"123456789", &[0xAB; 4096]] {
            assert_eq!(crc32_ieee(sample), crc32_bit_by_bit(sample));
        }
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF43926);
    }

    #[test]
    fn test_journal_append_commit_o1_truncate_and_replay() -> Result<()> {
        let dir = std::env::temp_dir().join("novacache_journal_o1_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;

        let l2_path = dir.join("l2.dat");
        let j_path = dir.join("journal.bin");
        let pool = Arc::new(parking_lot::RwLock::new(L2Pool::new(
            &[l2_path],
            64 * 1024 * 4,
            64 * 1024,
        )?));

        let journal = Journal::open(j_path.clone(), pool.clone(), 64 * 1024)?;
        let data1 = vec![0x11u8; 64 * 1024];
        let data2 = vec![0x22u8; 64 * 1024];

        let s1 = journal.append(100, 4, 0, 0, &data1)?;
        let _s2 = journal.append(200, 4, 65536, 1, &data2)?;
        assert_eq!(journal.uncommitted_count(), 2);

        journal.commit_batch(&[s1])?;
        assert_eq!(journal.uncommitted_count(), 1);
        drop(journal);

        // Reopen: s2 should replay to slot 1
        let journal2 = Journal::open(j_path.clone(), pool.clone(), 64 * 1024)?;
        assert_eq!(journal2.uncommitted_count(), 0);
        let mut read_back = vec![0u8; 64 * 1024];
        pool.read()
            .read(
                &nova_cache_core::l2_pool::L2Slot::raw(0, 1),
                &mut read_back,
            )
            .map_err(|e| anyhow!(e))?;
        assert_eq!(read_back, data2);

        // Truncate leaves only the 16-byte header
        journal2.truncate()?;
        assert_eq!(journal2.file_size(), JOURNAL_HEADER_SIZE);

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
