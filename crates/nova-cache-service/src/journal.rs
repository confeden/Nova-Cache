use anyhow::{anyhow, Result};
use nova_cache_core::persistence::crc32_ieee;
use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tracing::{info, warn};

const JOURNAL_MAGIC: u32 = 0x4E4F5641;
const JOURNAL_VERSION: u32 = 2;
const JOURNAL_HEADER_SIZE: u64 = 16;
const ENTRY_HDR_V1_SIZE: usize = 56;
const ENTRY_HDR_V2_SIZE: usize = 64;
const COMMITTED_FIELD_OFFSET: u64 = 48;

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
    fn encode(&self) -> [u8; ENTRY_HDR_V2_SIZE] {
        let mut b = [0u8; ENTRY_HDR_V2_SIZE];
        b[0..4].copy_from_slice(&self.magic.to_le_bytes());
        b[8..16].copy_from_slice(&self.sequence.to_le_bytes());
        b[16..24].copy_from_slice(&self.block_id.to_le_bytes());
        b[24..28].copy_from_slice(&self.volume_id.to_le_bytes());
        b[32..40].copy_from_slice(&self.offset.to_le_bytes());
        b[40..44].copy_from_slice(&self.length.to_le_bytes());
        b[44..48].copy_from_slice(&self.checksum.to_le_bytes());
        b[48..52].copy_from_slice(&self.committed.to_le_bytes());
        b[52..56].copy_from_slice(&self.slot_id.to_le_bytes());
        b[56..60].copy_from_slice(&self.backend_id.to_le_bytes());
        b
    }

    fn decode(b: &[u8], file_version: u32) -> Self {
        let backend_id = if file_version >= 2 && b.len() >= 60 {
            u32::from_le_bytes(b[56..60].try_into().unwrap())
        } else {
            0
        };
        Self {
            magic: u32::from_le_bytes(b[0..4].try_into().unwrap()),
            sequence: u64::from_le_bytes(b[8..16].try_into().unwrap()),
            block_id: u64::from_le_bytes(b[16..24].try_into().unwrap()),
            volume_id: u32::from_le_bytes(b[24..28].try_into().unwrap()),
            offset: u64::from_le_bytes(b[32..40].try_into().unwrap()),
            length: u32::from_le_bytes(b[40..44].try_into().unwrap()),
            checksum: u32::from_le_bytes(b[44..48].try_into().unwrap()),
            committed: u32::from_le_bytes(b[48..52].try_into().unwrap()),
            slot_id: u32::from_le_bytes(b[52..56].try_into().unwrap()),
            backend_id,
        }
    }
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
    offsets: FxHashMap<u64, u64>,
}

pub struct Journal {
    state: Mutex<JournalState>,
    path: PathBuf,
    l2_pool: Arc<parking_lot::RwLock<nova_cache_core::l2_pool::L2Pool>>,
    max_entry_len: u32,
    next_sequence: AtomicU64,
    uncommitted_count: AtomicU64,
    file_size_bytes: AtomicU64,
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
        let initial_size = file.metadata().map(|m| m.len()).unwrap_or(0);

        let journal = Self {
            state: Mutex::new(JournalState {
                file: Some(file),
                offsets: FxHashMap::default(),
            }),
            path,
            l2_pool,
            max_entry_len: block_size.max(65536) as u32,
            next_sequence: AtomicU64::new(1),
            uncommitted_count: AtomicU64::new(0),
            file_size_bytes: AtomicU64::new(initial_size),
        };

        journal.scan_and_replay()?;
        Ok(journal)
    }

    pub fn close_handle(&self) {
        let mut st = self.state.lock();
        st.file = None;
        st.offsets.clear();
        self.uncommitted_count.store(0, Ordering::Relaxed);
    }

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
        let sz = file.metadata().map(|m| m.len()).unwrap_or(0);
        {
            let mut st = self.state.lock();
            st.file = Some(file);
            st.offsets.clear();
        }
        self.file_size_bytes.store(sz, Ordering::Relaxed);
        self.scan_and_replay()
    }

    fn scan_and_replay(&self) -> Result<()> {
        let mut st = self.state.lock();
        let JournalState {
            file: ref mut file_opt,
            ref mut offsets,
        } = *st;
        offsets.clear();
        let Some(file) = file_opt.as_mut() else {
            return Ok(());
        };
        file.seek(SeekFrom::Start(0))?;
        let mut reader = BufReader::with_capacity(64 * 1024, &mut *file);
        let mut hdr_buf = [0u8; 16];
        if reader.read(&mut hdr_buf)? < 16 {
            info!("Journal empty or corrupt header, starting fresh");
            return Ok(());
        }

        let magic = u32::from_le_bytes(hdr_buf[0..4].try_into().unwrap());
        let file_version = u32::from_le_bytes(hdr_buf[4..8].try_into().unwrap());
        drop(reader);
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
            self.file_size_bytes.store(JOURNAL_HEADER_SIZE, Ordering::Relaxed);
            return Ok(());
        }

        let hdr_read_size = if file_version == 1 {
            ENTRY_HDR_V1_SIZE
        } else {
            ENTRY_HDR_V2_SIZE
        };
        let mut max_seq: u64 = 0;
        let mut uncommitted: Vec<(JournalEntryHeader, Vec<u8>)> = Vec::new();
        let mut pos = JOURNAL_HEADER_SIZE;
        file.seek(SeekFrom::Start(pos))?;
        let mut reader = BufReader::with_capacity(64 * 1024, &mut *file);

        loop {
            let mut entry_hdr_buf = [0u8; ENTRY_HDR_V2_SIZE];
            if reader.read_exact(&mut entry_hdr_buf[..hdr_read_size]).is_err() {
                break;
            }
            let entry_hdr = JournalEntryHeader::decode(&entry_hdr_buf[..hdr_read_size], file_version);
            if entry_hdr.magic != JOURNAL_MAGIC {
                break;
            }
            if entry_hdr.sequence > max_seq {
                max_seq = entry_hdr.sequence;
            }
            if entry_hdr.length > 0 && entry_hdr.length <= self.max_entry_len {
                if entry_hdr.committed == 0 {
                    offsets.insert(entry_hdr.sequence, pos);
                    let mut data = vec![0u8; entry_hdr.length as usize];
                    if reader.read_exact(&mut data).is_err() {
                        break;
                    }
                    uncommitted.push((entry_hdr, data));
                } else if reader.seek_relative(entry_hdr.length as i64).is_err() {
                    break;
                }
                pos += hdr_read_size as u64 + entry_hdr.length as u64;
            } else {
                break;
            }
        }
        drop(reader);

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
            if let Some(f) = st.file.as_mut() {
                f.set_len(0)?;
                f.seek(SeekFrom::Start(0))?;
                f.write_all(&JOURNAL_MAGIC.to_le_bytes())?;
                f.write_all(&JOURNAL_VERSION.to_le_bytes())?;
                f.write_all(&[0u8; 8])?;
                f.sync_all()?;
            }
            st.offsets.clear();
            self.file_size_bytes.store(JOURNAL_HEADER_SIZE, Ordering::Relaxed);
            info!("Journal upgraded from v1 to v{}", JOURNAL_VERSION);
        }

        self.uncommitted_count.store(0, Ordering::Relaxed);
        Ok(())
    }

    fn mark_committed_o1(st: &mut JournalState, sequence: u64, max_entry_len: u32) -> Result<()> {
        let Some(file) = st.file.as_mut() else {
            return Ok(());
        };
        if let Some(pos) = st.offsets.remove(&sequence) {
            file.seek(SeekFrom::Start(pos + COMMITTED_FIELD_OFFSET))?;
            file.write_all(&1u32.to_le_bytes())?;
            return Ok(());
        }

        let mut pos = JOURNAL_HEADER_SIZE;
        file.seek(SeekFrom::Start(pos))?;
        let mut reader = BufReader::with_capacity(64 * 1024, &mut *file);
        loop {
            let mut entry_hdr_buf = [0u8; ENTRY_HDR_V2_SIZE];
            if reader.read_exact(&mut entry_hdr_buf).is_err() {
                break;
            }
            let entry_hdr = JournalEntryHeader::decode(&entry_hdr_buf, JOURNAL_VERSION);
            if entry_hdr.magic != JOURNAL_MAGIC {
                break;
            }
            if entry_hdr.sequence == sequence {
                drop(reader);
                file.seek(SeekFrom::Start(pos + COMMITTED_FIELD_OFFSET))?;
                file.write_all(&1u32.to_le_bytes())?;
                return Ok(());
            }
            if entry_hdr.length > 0 && entry_hdr.length <= max_entry_len {
                if reader.seek_relative(entry_hdr.length as i64).is_err() {
                    break;
                }
                pos += ENTRY_HDR_V2_SIZE as u64 + entry_hdr.length as u64;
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
        let mut st = self.state.lock();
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
        let hdr_bytes = entry.encode();
        file.write_all(&hdr_bytes)?;
        file.write_all(data)?;
        st.offsets.insert(sequence, pos);
        let new_end = pos + ENTRY_HDR_V2_SIZE as u64 + data.len() as u64;
        self.file_size_bytes.store(new_end, Ordering::Relaxed);
        self.uncommitted_count.fetch_add(1, Ordering::Relaxed);
        Ok(sequence)
    }

    pub fn commit_batch(&self, sequences: &[u64]) -> Result<()> {
        if sequences.is_empty() {
            return Ok(());
        }
        let mut st = self.state.lock();
        if st.file.is_none() {
            return Ok(());
        }
        for &seq in sequences {
            Self::mark_committed_o1(&mut st, seq, self.max_entry_len)?;
        }
        if let Some(f) = st.file.as_mut() {
            f.sync_all()?;
        }
        let dec = sequences.len() as u64;
        let _ = self
            .uncommitted_count
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                Some(v.saturating_sub(dec))
            });
        Ok(())
    }

    pub fn commit(&self, sequence: u64) -> Result<()> {
        self.commit_batch(&[sequence])
    }

    pub fn uncommitted_count(&self) -> u64 {
        self.uncommitted_count.load(Ordering::Relaxed)
    }

    pub fn is_empty(&self) -> bool {
        self.uncommitted_count.load(Ordering::Relaxed) == 0
    }

    pub fn file_size(&self) -> u64 {
        self.file_size_bytes.load(Ordering::Relaxed)
    }

    pub fn scan_committed_entries(&self) -> Result<Vec<JournalEntryMeta>> {
        let mut st = self.state.lock();
        let Some(file) = st.file.as_mut() else {
            return Ok(Vec::new());
        };
        file.seek(SeekFrom::Start(0))?;
        let mut reader = BufReader::with_capacity(64 * 1024, &mut *file);
        let mut hdr_buf = [0u8; 16];
        if reader.read(&mut hdr_buf)? < 16 {
            return Ok(Vec::new());
        }
        let magic = u32::from_le_bytes(hdr_buf[0..4].try_into().unwrap());
        let ver = u32::from_le_bytes(hdr_buf[4..8].try_into().unwrap());
        if magic != JOURNAL_MAGIC || (ver != 1 && ver != JOURNAL_VERSION) {
            return Ok(Vec::new());
        }
        let hdr_read_size = if ver == 1 {
            ENTRY_HDR_V1_SIZE
        } else {
            ENTRY_HDR_V2_SIZE
        };
        let mut entries = Vec::new();
        loop {
            let mut entry_hdr_buf = [0u8; ENTRY_HDR_V2_SIZE];
            if reader.read_exact(&mut entry_hdr_buf[..hdr_read_size]).is_err() {
                break;
            }
            let entry_hdr = JournalEntryHeader::decode(&entry_hdr_buf[..hdr_read_size], ver);
            if entry_hdr.magic != JOURNAL_MAGIC {
                break;
            }
            if entry_hdr.length > 0 && entry_hdr.length <= self.max_entry_len {
                if reader.seek_relative(entry_hdr.length as i64).is_err() {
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
        let mut st = self.state.lock();
        let JournalState {
            file: ref mut file_opt,
            ref mut offsets,
        } = *st;
        let Some(file) = file_opt.as_mut() else {
            return Ok(());
        };
        file.seek(SeekFrom::Start(JOURNAL_HEADER_SIZE))?;
        let mut reader = BufReader::with_capacity(64 * 1024, &mut *file);
        let mut entries: Vec<(JournalEntryHeader, Vec<u8>)> = Vec::new();

        loop {
            let mut entry_hdr_buf = [0u8; ENTRY_HDR_V2_SIZE];
            if reader.read_exact(&mut entry_hdr_buf).is_err() {
                break;
            }
            let entry_hdr = JournalEntryHeader::decode(&entry_hdr_buf, JOURNAL_VERSION);
            if entry_hdr.magic != JOURNAL_MAGIC
                || entry_hdr.length == 0
                || entry_hdr.length > self.max_entry_len
            {
                break;
            }
            if entry_hdr.committed == 0 {
                let mut data = vec![0u8; entry_hdr.length as usize];
                if reader.read_exact(&mut data).is_err() {
                    break;
                }
                entries.push((entry_hdr, data));
            } else if reader.seek_relative(entry_hdr.length as i64).is_err() {
                break;
            }
        }
        drop(reader);

        file.seek(SeekFrom::Start(0))?;
        file.set_len(0)?;
        offsets.clear();

        file.write_all(&JOURNAL_MAGIC.to_le_bytes())?;
        file.write_all(&JOURNAL_VERSION.to_le_bytes())?;
        file.write_all(&[0u8; 8])?;

        let mut pos = JOURNAL_HEADER_SIZE;
        for (hdr, data) in &entries {
            let hdr_bytes = hdr.encode();
            file.write_all(&hdr_bytes)?;
            file.write_all(data)?;
            offsets.insert(hdr.sequence, pos);
            pos += ENTRY_HDR_V2_SIZE as u64 + data.len() as u64;
        }
        file.sync_all()?;

        self.file_size_bytes.store(pos, Ordering::Relaxed);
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

    #[test]
    fn test_journal_entry_header_roundtrip_layout() {
        let h = JournalEntryHeader {
            magic: JOURNAL_MAGIC,
            sequence: 7,
            block_id: 0x0102_0304_0506_0708,
            volume_id: 4,
            offset: 65536,
            length: 65536,
            checksum: 0xDEADBEEF,
            committed: 1,
            slot_id: 42,
            backend_id: 3,
        };
        let raw = h.encode();
        assert_eq!(raw.len(), ENTRY_HDR_V2_SIZE);
        let dec = JournalEntryHeader::decode(&raw, JOURNAL_VERSION);
        assert_eq!(dec.magic, h.magic);
        assert_eq!(dec.sequence, h.sequence);
        assert_eq!(dec.block_id, h.block_id);
        assert_eq!(dec.volume_id, h.volume_id);
        assert_eq!(dec.offset, h.offset);
        assert_eq!(dec.length, h.length);
        assert_eq!(dec.checksum, h.checksum);
        assert_eq!(dec.committed, h.committed);
        assert_eq!(dec.slot_id, h.slot_id);
        assert_eq!(dec.backend_id, h.backend_id);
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

        journal2.truncate()?;
        assert_eq!(journal2.file_size(), JOURNAL_HEADER_SIZE);

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
