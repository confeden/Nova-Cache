use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const L1_MAGIC: &[u8; 8] = b"NOVAL1S!";
const L1_VERSION: u32 = 2;

const GHOST_MAGIC: &[u8; 8] = b"NOVAGHST";
const GHOST_VERSION: u32 = 1;

const MARKOV_MAGIC: &[u8; 8] = b"NOVAMRKV";
const MARKOV_VERSION: u32 = 1;

const MAGIC: &[u8; 8] = b"NOVACACH";
const VERSION: u32 = 7;

const WAL_MAGIC: u32 = 0x4C41_574E; // "NWAL"
const WAL_VERSION: u32 = 1;
pub const WAL_OP_PUT: u8 = 1;
pub const WAL_OP_DELETE: u8 = 2;
const WAL_RECORD_SIZE: usize = 48;

pub fn crc32_ieee(data: &[u8]) -> u32 {
    crc32fast::hash(data)
}

#[derive(Debug, Clone)]
pub struct CachedEntry {
    pub block_id: u64,
    pub backend_index: u32,
    pub slot_id: u32,
    pub in_t2: bool,
    pub volume_id: u32,
    pub offset: u64,
    pub file_object: u64,
    /// `0` = raw uncompressed; `1..=49152` = LZ4 compressed byte length.
    pub comp_len: u16,
    /// IEEE CRC32 of the stored on-disk payload (`0` for legacy v1..v5 entries).
    pub data_crc32: u32,
    /// Valid payload byte length (`0` for full `block_size` / legacy v1..v6 entries).
    pub valid_len: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BackendManifest {
    pub uuid: u64,
    pub cache_generation: u64,
    pub block_size: u32,
    pub size_bytes: u64,
    pub seq_read_mbps: f64,
    pub seq_write_mbps: f64,
    pub rand_read_latency_us: f64,
    pub clean_shutdown: bool,
}

pub fn save_backend_manifest(path: &Path, manifest: &BackendManifest) -> Result<()> {
    let tmp_path = path.with_extension("meta_tmp");
    let json = serde_json::to_vec_pretty(manifest)?;
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp_path)
        .context("Failed to create backend manifest tmp")?;
    f.write_all(&json)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp_path, path).context("Failed to rename backend manifest")?;
    Ok(())
}

pub fn load_backend_manifest(path: &Path) -> Result<Option<BackendManifest>> {
    if !path.exists() {
        return Ok(None);
    }
    let bytes = std::fs::read(path).context("Failed to read backend manifest")?;
    match serde_json::from_slice(&bytes) {
        Ok(m) => Ok(Some(m)),
        Err(e) => {
            tracing::warn!("Backend manifest {} corrupt: {:?}", path.display(), e);
            Ok(None)
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VolumeUsnState {
    pub volume_letter: char,
    pub volume_id: u32,
    pub usn_journal_id: u64,
    pub next_usn: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct KnownBackendRecord {
    pub backend_id: u8,
    pub uuid: u64,
    pub path: PathBuf,
    pub size_gb: u32,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CoordinatorCheckpoint {
    pub cache_generation: u64,
    pub clean_shutdown: bool,
    pub volume_usn: Vec<VolumeUsnState>,
    pub known_backends: Vec<KnownBackendRecord>,
    #[serde(default)]
    pub written_files: Vec<(u32, u64)>,
    #[serde(default)]
    pub paused_volume_usn: Vec<VolumeUsnState>,
    #[serde(default)]
    pub written_files_overflow_vols: Vec<u32>,
}

pub fn save_coordinator_checkpoint(path: &Path, cp: &CoordinatorCheckpoint) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = path.with_extension("cp_tmp");
    let json = serde_json::to_vec_pretty(cp)?;
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp_path)
        .context("Failed to create coordinator checkpoint tmp")?;
    f.write_all(&json)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp_path, path).context("Failed to rename coordinator checkpoint")?;
    Ok(())
}

pub fn load_coordinator_checkpoint(path: &Path) -> Result<Option<CoordinatorCheckpoint>> {
    if !path.exists() {
        return Ok(None);
    }
    let bytes = std::fs::read(path).context("Failed to read coordinator checkpoint")?;
    match serde_json::from_slice(&bytes) {
        Ok(cp) => Ok(Some(cp)),
        Err(e) => {
            tracing::warn!("Coordinator checkpoint {} corrupt: {:?}", path.display(), e);
            Ok(None)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalRecord {
    pub op: u8,
    pub slot_id: u32,
    pub comp_len: u16,
    pub volume_id: u32,
    pub block_id: u64,
    pub offset: u64,
    pub file_object: u64,
    pub data_crc32: u32,
    pub valid_len: u32,
}

impl WalRecord {
    fn encode(&self) -> [u8; WAL_RECORD_SIZE] {
        let mut buf = [0u8; WAL_RECORD_SIZE];
        buf[0] = self.op;
        // buf[1] reserved
        buf[2..4].copy_from_slice(&self.comp_len.to_le_bytes());
        buf[4..8].copy_from_slice(&self.slot_id.to_le_bytes());
        buf[8..12].copy_from_slice(&self.volume_id.to_le_bytes());
        buf[12..16].copy_from_slice(&self.data_crc32.to_le_bytes());
        buf[16..24].copy_from_slice(&self.block_id.to_le_bytes());
        buf[24..32].copy_from_slice(&self.offset.to_le_bytes());
        buf[32..40].copy_from_slice(&self.file_object.to_le_bytes());
        buf[40..44].copy_from_slice(&self.valid_len.to_le_bytes());
        let crc = crc32_ieee(&buf[..44]);
        buf[44..48].copy_from_slice(&crc.to_le_bytes());
        buf
    }

    fn decode(buf: &[u8; WAL_RECORD_SIZE]) -> Option<Self> {
        let expected_crc = u32::from_le_bytes(buf[44..48].try_into().ok()?);
        if crc32_ieee(&buf[..44]) != expected_crc {
            return None;
        }
        let op = buf[0];
        if op != WAL_OP_PUT && op != WAL_OP_DELETE {
            return None;
        }
        Some(Self {
            op,
            comp_len: u16::from_le_bytes(buf[2..4].try_into().ok()?),
            slot_id: u32::from_le_bytes(buf[4..8].try_into().ok()?),
            volume_id: u32::from_le_bytes(buf[8..12].try_into().ok()?),
            data_crc32: u32::from_le_bytes(buf[12..16].try_into().ok()?),
            block_id: u64::from_le_bytes(buf[16..24].try_into().ok()?),
            offset: u64::from_le_bytes(buf[24..32].try_into().ok()?),
            file_object: u64::from_le_bytes(buf[32..40].try_into().ok()?),
            valid_len: u32::from_le_bytes(buf[40..44].try_into().ok()?),
        })
    }
}

/// Append-only per-backend metadata WAL (`nova_l2_wal.bin`) so crashes between
/// checkpoints preserve exact L2 slot mappings without losing warm cache data.
pub struct L2MetaWal {
    path: PathBuf,
    file: Mutex<Option<BufWriter<File>>>,
}

impl L2MetaWal {
    pub fn open(path: PathBuf, cache_generation: u64) -> Result<Self> {
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&path)
            .context("Failed to open L2 metadata WAL")?;
        let len = f.metadata()?.len();
        let mut needs_reset = len < 16;
        if !needs_reset {
            let mut hdr = [0u8; 16];
            f.seek(SeekFrom::Start(0))?;
            if f.read_exact(&mut hdr).is_err() {
                needs_reset = true;
            } else {
                let magic = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
                let ver = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
                let saved_gen = u64::from_le_bytes(hdr[8..16].try_into().unwrap());
                if magic != WAL_MAGIC || ver != WAL_VERSION || saved_gen != cache_generation {
                    needs_reset = true;
                }
            }
        }
        if needs_reset {
            f.set_len(0)?;
            f.seek(SeekFrom::Start(0))?;
            f.write_all(&WAL_MAGIC.to_le_bytes())?;
            f.write_all(&WAL_VERSION.to_le_bytes())?;
            f.write_all(&cache_generation.to_le_bytes())?;
            f.sync_all()?;
        } else {
            f.seek(SeekFrom::End(0))?;
        }
        Ok(Self {
            path,
            file: Mutex::new(Some(BufWriter::with_capacity(64 * 1024, f))),
        })
    }

    pub fn replay(path: &Path, expected_generation: u64) -> Result<Vec<WalRecord>> {
        if !path.exists() {
            return Ok(Vec::new());
        }
        let mut f = BufReader::with_capacity(64 * 1024, File::open(path)?);
        let mut hdr = [0u8; 16];
        if f.read_exact(&mut hdr).is_err() {
            return Ok(Vec::new());
        }
        let magic = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let ver = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
        let saved_gen = u64::from_le_bytes(hdr[8..16].try_into().unwrap());
        if magic != WAL_MAGIC || ver != WAL_VERSION || saved_gen != expected_generation {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        let mut rec_buf = [0u8; WAL_RECORD_SIZE];
        while f.read_exact(&mut rec_buf).is_ok() {
            match WalRecord::decode(&rec_buf) {
                Some(rec) => out.push(rec),
                None => break,
            }
        }
        Ok(out)
    }

    pub fn append_put(
        &self,
        slot_id: u32,
        comp_len: u16,
        volume_id: u32,
        block_id: u64,
        offset: u64,
        file_object: u64,
        data_crc32: u32,
        valid_len: u32,
    ) -> Result<()> {
        self.append(WalRecord {
            op: WAL_OP_PUT,
            slot_id,
            comp_len,
            volume_id,
            block_id,
            offset,
            file_object,
            data_crc32,
            valid_len,
        })
    }

    pub fn append_delete(&self, slot_id: u32, block_id: u64) -> Result<()> {
        self.append(WalRecord {
            op: WAL_OP_DELETE,
            slot_id,
            comp_len: 0,
            volume_id: 0,
            block_id,
            offset: 0,
            file_object: 0,
            data_crc32: 0,
            valid_len: 0,
        })
    }

    fn append(&self, rec: WalRecord) -> Result<()> {
        let mut guard = self.file.lock().unwrap_or_else(|e| e.into_inner());
        let Some(f) = guard.as_mut() else {
            return Ok(());
        };
        let encoded = rec.encode();
        f.write_all(&encoded)?;
        Ok(())
    }

    pub fn flush(&self) -> Result<()> {
        let mut guard = self.file.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(w) = guard.as_mut() {
            w.flush()?;
            w.get_ref().sync_data()?;
        }
        Ok(())
    }

    pub fn truncate(&self, cache_generation: u64) -> Result<()> {
        let mut guard = self.file.lock().unwrap_or_else(|e| e.into_inner());
        let Some(w) = guard.as_mut() else {
            return Ok(());
        };
        w.flush()?;
        let f = w.get_mut();
        f.set_len(0)?;
        f.seek(SeekFrom::Start(0))?;
        f.write_all(&WAL_MAGIC.to_le_bytes())?;
        f.write_all(&WAL_VERSION.to_le_bytes())?;
        f.write_all(&cache_generation.to_le_bytes())?;
        f.sync_all()?;
        Ok(())
    }

    pub fn close_handle(&self) {
        let mut guard = self.file.lock().unwrap_or_else(|e| e.into_inner());
        *guard = None;
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

fn read_u16(reader: &mut impl Read) -> std::io::Result<u16> {
    let mut buf = [0u8; 2];
    reader.read_exact(&mut buf)?;
    Ok(u16::from_le_bytes(buf))
}

fn write_u32(writer: &mut impl Write, v: u32) -> std::io::Result<()> {
    writer.write_all(&v.to_le_bytes())
}

fn write_u64(writer: &mut impl Write, v: u64) -> std::io::Result<()> {
    writer.write_all(&v.to_le_bytes())
}

fn write_u8(writer: &mut impl Write, v: u8) -> std::io::Result<()> {
    writer.write_all(&[v])
}

fn read_u32(reader: &mut impl Read) -> std::io::Result<u32> {
    let mut buf = [0u8; 4];
    reader.read_exact(&mut buf)?;
    Ok(u32::from_le_bytes(buf))
}

fn read_u64(reader: &mut impl Read) -> std::io::Result<u64> {
    let mut buf = [0u8; 8];
    reader.read_exact(&mut buf)?;
    Ok(u64::from_le_bytes(buf))
}

fn read_u8(reader: &mut impl Read) -> std::io::Result<u8> {
    let mut buf = [0u8; 1];
    reader.read_exact(&mut buf)?;
    Ok(buf[0])
}

pub fn save_cache_index(
    path: &Path,
    cache_generation: u64,
    block_size: u32,
    entries: &[CachedEntry],
) -> Result<()> {
    let tmp_path = path.with_extension("tmp");
    let bak_path = path.with_extension("bak");

    let mut payload = Vec::with_capacity(28 + entries.len() * 47 + 4);
    payload.extend_from_slice(MAGIC);
    payload.extend_from_slice(&VERSION.to_le_bytes());
    payload.extend_from_slice(&cache_generation.to_le_bytes());
    payload.extend_from_slice(&block_size.to_le_bytes());
    payload.extend_from_slice(&(entries.len() as u32).to_le_bytes());

    for entry in entries {
        payload.extend_from_slice(&entry.block_id.to_le_bytes());
        payload.extend_from_slice(&entry.backend_index.to_le_bytes());
        payload.extend_from_slice(&entry.slot_id.to_le_bytes());
        payload.push(if entry.in_t2 { 1 } else { 0 });
        payload.extend_from_slice(&entry.volume_id.to_le_bytes());
        payload.extend_from_slice(&entry.offset.to_le_bytes());
        payload.extend_from_slice(&entry.file_object.to_le_bytes());
        payload.extend_from_slice(&entry.comp_len.to_le_bytes());
        payload.extend_from_slice(&entry.data_crc32.to_le_bytes());
        payload.extend_from_slice(&entry.valid_len.to_le_bytes());
    }

    let file_crc = crc32_ieee(&payload);
    payload.extend_from_slice(&file_crc.to_le_bytes());

    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp_path)
        .context("Failed to create cache index file")?;
    file.write_all(&payload)?;
    file.sync_all()?;
    drop(file);

    if path.exists() {
        let _ = std::fs::copy(path, &bak_path);
    }
    std::fs::rename(&tmp_path, path).context("Failed to atomically rename cache index file")?;

    Ok(())
}

pub fn rebuild_cache_index(
    path: &Path,
    cache_generation: u64,
    block_size: u32,
    _l2_file_size: u64,
    journal_entries: &[(u64, u32, u64, u32, u32)],
) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    let mut entries = Vec::new();

    for &(block_id, volume_id, offset, _length, slot_id) in journal_entries {
        if !seen.insert(block_id) {
            continue;
        }
        entries.push(CachedEntry {
            block_id,
            backend_index: 0,
            slot_id,
            in_t2: false,
            volume_id,
            offset,
            file_object: 0,
            comp_len: 0,
            data_crc32: 0,
            valid_len: 0,
        });
    }

    save_cache_index(path, cache_generation, block_size, &entries)?;
    tracing::info!(
        "Rebuilt cache index from journal: {} entries from {} committed blocks",
        entries.len(),
        journal_entries.len()
    );
    Ok(())
}

fn load_cache_index_single(path: &Path) -> Result<Option<(u32, u64, Vec<CachedEntry>)>> {
    if !path.exists() {
        return Ok(None);
    }

    let raw = std::fs::read(path).context("Failed to read cache index file")?;
    if raw.len() < 12 || &raw[..8] != MAGIC {
        tracing::warn!("Cache index file has invalid magic, ignoring");
        return Ok(None);
    }

    let version = u32::from_le_bytes(raw[8..12].try_into().unwrap());
    if version < 1 || version > VERSION {
        tracing::warn!(
            "Cache index file version mismatch: expected 1-{}, got {}",
            VERSION,
            version
        );
        return Ok(None);
    }

    // Version 6 verifies trailing IEEE CRC32 over the entire file payload.
    let body = if version >= 6 {
        if raw.len() < 16 {
            tracing::warn!("Cache index v6 truncated");
            return Ok(None);
        }
        let split = raw.len() - 4;
        let expected_crc = u32::from_le_bytes(raw[split..].try_into().unwrap());
        if crc32_ieee(&raw[..split]) != expected_crc {
            tracing::warn!("Cache index v6 CRC32 mismatch for {}", path.display());
            return Ok(None);
        }
        &raw[..split]
    } else {
        &raw[..]
    };

    let mut reader = std::io::Cursor::new(&body[12..]);
    let cache_generation = if version >= 3 {
        read_u64(&mut reader)?
    } else {
        0 // version 1/2: unknown generation -> forces discard on generation-aware restore
    };

    let block_size = read_u32(&mut reader)?;
    let num_entries = read_u32(&mut reader)?;
    let min_entry_bytes: usize = match version {
        1 => 13,
        2 | 3 => 17,
        4 => 37,
        5 => 39,
        6 => 43,
        _ => 47,
    };
    let remaining = body.len().saturating_sub(reader.position() as usize);
    if (num_entries as usize) > remaining / min_entry_bytes {
        tracing::warn!(
            "Cache index v{} num_entries={} exceeds remaining {} bytes",
            version,
            num_entries,
            remaining
        );
        return Ok(None);
    }

    let mut entries = Vec::with_capacity((num_entries as usize).min(16_777_216));
    for _ in 0..num_entries {
        let block_id = read_u64(&mut reader)?;
        let backend_index = if version >= 2 {
            read_u32(&mut reader)?
        } else {
            0
        };
        let slot_id = read_u32(&mut reader)?;
        let in_t2 = read_u8(&mut reader)? != 0;
        let (volume_id, offset, file_object) = if version >= 4 {
            (
                read_u32(&mut reader)?,
                read_u64(&mut reader)?,
                read_u64(&mut reader)?,
            )
        } else {
            (0, 0, 0)
        };
        let comp_len = if version >= 5 {
            read_u16(&mut reader)?
        } else {
            0
        };
        let data_crc32 = if version >= 6 {
            read_u32(&mut reader)?
        } else {
            0
        };
        let valid_len = if version >= 7 {
            read_u32(&mut reader)?
        } else {
            0
        };
        entries.push(CachedEntry {
            block_id,
            backend_index,
            slot_id,
            in_t2,
            volume_id,
            offset,
            file_object,
            comp_len,
            data_crc32,
            valid_len,
        });
    }

    tracing::info!(
        "Loaded {} cached entries from index v{} (block_size={}, generation=0x{:016X})",
        entries.len(),
        version,
        block_size,
        cache_generation
    );
    Ok(Some((block_size, cache_generation, entries)))
}

pub fn load_cache_index(path: &Path) -> Result<Option<(u32, u64, Vec<CachedEntry>)>> {
    if let Ok(Some(res)) = load_cache_index_single(path) {
        return Ok(Some(res));
    }
    let bak_path = path.with_extension("bak");
    if bak_path.exists() {
        tracing::warn!("Falling back to backup cache index {}", bak_path.display());
        return load_cache_index_single(&bak_path);
    }
    Ok(None)
}

/// A single L1 cache entry in the snapshot.
#[derive(Debug, Clone)]
pub struct L1SnapshotEntry {
    pub block_id: u64,
    pub slot_id: u32,
    pub volume_id: u32,
    pub offset: u64,
    pub file_object: u64,
    pub data: Vec<u8>,
}

/// Save L1 cache snapshot to disk.
/// Writes only in-use pool slots (block_id + slot_id + block data).
pub fn save_l1_snapshot(
    path: &Path,
    cache_generation: u64,
    block_size: u32,
    entries: &[L1SnapshotEntry],
) -> Result<()> {
    if block_size == 0 {
        anyhow::bail!("L1 snapshot block_size must be non-zero");
    }
    for (idx, entry) in entries.iter().enumerate() {
        if entry.data.len() != block_size as usize {
            anyhow::bail!(
                "L1 snapshot entry {} (block 0x{:016X}) has length {} != block_size {}",
                idx,
                entry.block_id,
                entry.data.len(),
                block_size
            );
        }
    }

    let tmp_path = path.with_extension("l1_tmp");

    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp_path)
        .context("Failed to create L1 snapshot file")?;

    let mut writer = BufWriter::new(file);

    writer.write_all(L1_MAGIC)?;
    write_u32(&mut writer, L1_VERSION)?;
    write_u64(&mut writer, cache_generation)?;
    write_u32(&mut writer, block_size)?;
    write_u32(&mut writer, entries.len() as u32)?;

    for entry in entries {
        write_u64(&mut writer, entry.block_id)?;
        write_u32(&mut writer, entry.slot_id)?;
        write_u32(&mut writer, entry.volume_id)?;
        write_u64(&mut writer, entry.offset)?;
        write_u64(&mut writer, entry.file_object)?;
        writer.write_all(&entry.data)?;
    }

    writer.flush()?;
    drop(writer);

    std::fs::rename(&tmp_path, path).context("Failed to atomically rename L1 snapshot file")?;
    Ok(())
}

/// Load L1 cache snapshot from disk.
/// Returns `(cache_generation, block_size, entries)` or `None` if file missing/invalid.
pub fn load_l1_snapshot(path: &Path) -> Result<Option<(u64, u32, Vec<L1SnapshotEntry>)>> {
    if !path.exists() {
        return Ok(None);
    }

    let file = File::open(path).context("Failed to open L1 snapshot file")?;
    let mut reader = BufReader::new(file);

    let mut magic = [0u8; 8];
    reader.read_exact(&mut magic)?;
    if &magic != L1_MAGIC {
        tracing::warn!("L1 snapshot file has invalid magic, ignoring");
        return Ok(None);
    }

    let version = read_u32(&mut reader)?;
    if version < 1 || version > L1_VERSION {
        tracing::warn!(
            "L1 snapshot version mismatch: expected <= {}, got {}",
            L1_VERSION,
            version
        );
        return Ok(None);
    }

    let cache_generation = read_u64(&mut reader)?;
    let block_size = read_u32(&mut reader)?;
    if block_size == 0 || block_size > 16 * 1024 * 1024 {
        tracing::warn!(
            "L1 snapshot has invalid block_size={}, ignoring",
            block_size
        );
        return Ok(None);
    }
    let num_entries = read_u32(&mut reader)?;
    let file_len = reader.get_ref().metadata().map(|m| m.len()).unwrap_or(0);
    let header_len = if version >= 2 { 28u64 } else { 28u64 };
    let per_entry = (if version >= 2 { 32u64 } else { 12u64 }) + block_size as u64;
    let remaining = file_len.saturating_sub(header_len);
    if (num_entries as u64) > remaining / per_entry.max(1) {
        tracing::warn!(
            "L1 snapshot num_entries={} exceeds remaining {} bytes",
            num_entries,
            remaining
        );
        return Ok(None);
    }

    let mut entries = Vec::with_capacity(num_entries as usize);
    for _ in 0..num_entries {
        let block_id = read_u64(&mut reader)?;
        let slot_id = read_u32(&mut reader)?;
        let (volume_id, offset, file_object) = if version >= 2 {
            (
                read_u32(&mut reader)?,
                read_u64(&mut reader)?,
                read_u64(&mut reader)?,
            )
        } else {
            (0, 0, 0)
        };
        let mut data = vec![0u8; block_size as usize];
        reader.read_exact(&mut data)?;
        entries.push(L1SnapshotEntry {
            block_id,
            slot_id,
            volume_id,
            offset,
            file_object,
            data,
        });
    }

    tracing::info!(
        "Loaded {} L1 entries from snapshot (block_size={}, generation=0x{:016X})",
        entries.len(),
        block_size,
        cache_generation
    );
    Ok(Some((cache_generation, block_size, entries)))
}

/// Persist ARC adaptive parameter `p` and ghost lists `B1`/`B2` (MRU -> LRU) atomically.
pub fn save_ghost_lists(
    path: &Path,
    cache_generation: u64,
    p: usize,
    b1: &[u64],
    b2: &[u64],
) -> Result<()> {
    let tmp_path = path.with_extension("ghost_tmp");
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp_path)
        .context("Failed to create ghost list file")?;

    let mut writer = BufWriter::new(file);
    writer.write_all(GHOST_MAGIC)?;
    write_u32(&mut writer, GHOST_VERSION)?;
    write_u64(&mut writer, cache_generation)?;
    write_u64(&mut writer, p as u64)?;
    write_u32(&mut writer, b1.len() as u32)?;
    write_u32(&mut writer, b2.len() as u32)?;
    for &key in b1 {
        write_u64(&mut writer, key)?;
    }
    for &key in b2 {
        write_u64(&mut writer, key)?;
    }
    writer.flush()?;
    drop(writer);

    std::fs::rename(&tmp_path, path).context("Failed to atomically rename ghost list file")?;
    Ok(())
}

/// Load persisted ARC ghost lists from disk.
/// Returns `(cache_generation, p, b1, b2)` or `None` if absent/invalid.
pub fn load_ghost_lists(path: &Path) -> Result<Option<(u64, usize, Vec<u64>, Vec<u64>)>> {
    if !path.exists() {
        return Ok(None);
    }

    let file = File::open(path).context("Failed to open ghost list file")?;
    let mut reader = BufReader::new(file);

    let mut magic = [0u8; 8];
    if reader.read_exact(&mut magic).is_err() || &magic != GHOST_MAGIC {
        tracing::warn!("Ghost list file has invalid magic, ignoring");
        return Ok(None);
    }

    let version = read_u32(&mut reader)?;
    if version != GHOST_VERSION {
        tracing::warn!("Ghost list version mismatch: got {}", version);
        return Ok(None);
    }

    let cache_generation = read_u64(&mut reader)?;
    let p = read_u64(&mut reader)? as usize;
    let b1_len = read_u32(&mut reader)? as usize;
    let b2_len = read_u32(&mut reader)? as usize;

    if b1_len > 16 * 1024 * 1024 || b2_len > 16 * 1024 * 1024 {
        tracing::warn!("Ghost list exceeds sanity bound, ignoring");
        return Ok(None);
    }

    let mut b1 = Vec::with_capacity(b1_len);
    for _ in 0..b1_len {
        b1.push(read_u64(&mut reader)?);
    }
    let mut b2 = Vec::with_capacity(b2_len);
    for _ in 0..b2_len {
        b2.push(read_u64(&mut reader)?);
    }

    Ok(Some((cache_generation, p, b1, b2)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_save_and_load_empty() {
        let dir = std::env::temp_dir().join("novacache_persistence_test_empty");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cache_index.bin");

        save_cache_index(&path, 0xDEAD_BEEF_CAFE, 65536, &[]).unwrap();
        let result = load_cache_index(&path).unwrap();
        assert!(result.is_some());
        let (bs, gen, entries) = result.unwrap();
        assert_eq!(bs, 65536);
        assert_eq!(gen, 0xDEAD_BEEF_CAFE);
        assert!(entries.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_save_and_load_entries() {
        let dir = std::env::temp_dir().join("novacache_persistence_test_entries");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cache_index.bin");

        let entries = vec![
            CachedEntry {
                block_id: 0x0001_0000_0000,
                backend_index: 0,
                slot_id: 0,
                in_t2: true,
                volume_id: 4,
                offset: 65536,
                file_object: 0x1234,
                comp_len: 12_345,
                data_crc32: 0xAABB_CCDD,
                valid_len: 65_536,
            },
            CachedEntry {
                block_id: 0x0002_0000_1000,
                backend_index: 1,
                slot_id: 1,
                in_t2: false,
                volume_id: 4,
                offset: 131072,
                file_object: 0x5678,
                comp_len: 0,
                data_crc32: 0,
                valid_len: 14_321,
            },
            CachedEntry {
                block_id: 0x0003_FFFF_F000,
                backend_index: 2,
                slot_id: 42,
                in_t2: true,
                volume_id: 5,
                offset: 0,
                file_object: 0x9ABC,
                comp_len: 4096,
                data_crc32: 0x1122_3344,
                valid_len: 0,
            },
        ];

        save_cache_index(&path, 0x1234_5678_9ABC_DEF0, 65536, &entries).unwrap();
        let result = load_cache_index(&path).unwrap();
        let (bs, gen, loaded) = result.unwrap();
        assert_eq!(bs, 65536);
        assert_eq!(gen, 0x1234_5678_9ABC_DEF0);
        assert_eq!(loaded.len(), 3);
        assert_eq!(loaded[0].block_id, 0x0001_0000_0000);
        assert_eq!(loaded[0].backend_index, 0);
        assert_eq!(loaded[0].slot_id, 0);
        assert!(loaded[0].in_t2);
        assert_eq!(loaded[0].volume_id, 4);
        assert_eq!(loaded[0].offset, 65536);
        assert_eq!(loaded[0].file_object, 0x1234);
        assert_eq!(loaded[0].comp_len, 12_345);
        assert_eq!(loaded[0].valid_len, 65_536);
        assert_eq!(loaded[1].block_id, 0x0002_0000_1000);
        assert_eq!(loaded[1].backend_index, 1);
        assert!(!loaded[1].in_t2);
        assert_eq!(loaded[1].comp_len, 0);
        assert_eq!(loaded[1].valid_len, 14_321);
        assert_eq!(loaded[2].block_id, 0x0003_FFFF_F000);
        assert_eq!(loaded[2].backend_index, 2);
        assert_eq!(loaded[2].slot_id, 42);
        assert_eq!(loaded[2].volume_id, 5);
        assert_eq!(loaded[2].file_object, 0x9ABC);
        assert_eq!(loaded[2].comp_len, 4096);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_load_nonexistent() {
        let result = load_cache_index(Path::new("/nonexistent/path/cache_index.bin")).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_atomic_write() {
        let dir = std::env::temp_dir().join("novacache_persistence_test_atomic");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cache_index.bin");

        let entries = vec![CachedEntry {
            block_id: 123,
            backend_index: 0,
            slot_id: 5,
            in_t2: false,
            volume_id: 4,
            offset: 0,
            file_object: 77,
            comp_len: 0,
            data_crc32: 0,
            valid_len: 0,
        }];
        save_cache_index(&path, 0x4242, 4096, &entries).unwrap();

        let tmp_path = path.with_extension("tmp");
        assert!(
            !tmp_path.exists(),
            "tmp file should not remain after successful rename"
        );

        let (bs, gen, loaded) = load_cache_index(&path).unwrap().unwrap();
        assert_eq!(bs, 4096);
        assert_eq!(gen, 0x4242);
        assert_eq!(loaded.len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_l1_snapshot_roundtrip() {
        let dir = std::env::temp_dir().join("novacache_l1_snapshot_roundtrip");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("l1_snapshot.bin");

        let entries = vec![
            L1SnapshotEntry {
                block_id: 1,
                slot_id: 0,
                volume_id: 4,
                offset: 0,
                file_object: 0xAA01,
                data: vec![0xAAu8; 4096],
            },
            L1SnapshotEntry {
                block_id: 2,
                slot_id: 7,
                volume_id: 4,
                offset: 65536,
                file_object: 0x5502,
                data: vec![0x55u8; 4096],
            },
        ];

        save_l1_snapshot(&path, 0xCAFE_BABE, 4096, &entries).unwrap();
        let (gen, bs, loaded) = load_l1_snapshot(&path).unwrap().unwrap();
        assert_eq!(gen, 0xCAFE_BABE);
        assert_eq!(bs, 4096);
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].block_id, 1);
        assert_eq!(loaded[0].slot_id, 0);
        assert_eq!(loaded[0].volume_id, 4);
        assert_eq!(loaded[0].offset, 0);
        assert_eq!(loaded[0].file_object, 0xAA01);
        assert_eq!(loaded[0].data, vec![0xAAu8; 4096]);
        assert_eq!(loaded[1].block_id, 2);
        assert_eq!(loaded[1].slot_id, 7);
        assert_eq!(loaded[1].volume_id, 4);
        assert_eq!(loaded[1].offset, 65536);
        assert_eq!(loaded[1].file_object, 0x5502);
        assert_eq!(loaded[1].data, vec![0x55u8; 4096]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_l1_snapshot_empty() {
        let dir = std::env::temp_dir().join("novacache_l1_snapshot_empty");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("l1_snapshot.bin");

        save_l1_snapshot(&path, 42, 4096, &[]).unwrap();
        let (gen, bs, loaded) = load_l1_snapshot(&path).unwrap().unwrap();
        assert_eq!(gen, 42);
        assert_eq!(bs, 4096);
        assert!(loaded.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_l1_snapshot_nonexistent() {
        assert!(load_l1_snapshot(Path::new("/nonexistent/l1_snapshot.bin"))
            .unwrap()
            .is_none());
    }

    #[test]
    fn test_l1_snapshot_rejects_mismatched_data_len() {
        let dir = std::env::temp_dir().join("novacache_l1_snapshot_mismatch");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("l1_snapshot.bin");

        let entries = vec![L1SnapshotEntry {
            block_id: 1,
            slot_id: 0,
            volume_id: 0,
            offset: 0,
            file_object: 0,
            data: vec![0x11u8; 1024],
        }];

        assert!(save_l1_snapshot(&path, 1, 4096, &entries).is_err());
        assert!(!path.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_l1_snapshot_bad_magic_and_version() {
        let dir = std::env::temp_dir().join("novacache_l1_snapshot_bad");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("l1_snapshot.bin");

        std::fs::write(&path, b"BADMAGIC\x01\x00\x00\x00").unwrap();
        assert!(load_l1_snapshot(&path).unwrap().is_none());

        let mut bad_ver = Vec::new();
        bad_ver.extend_from_slice(L1_MAGIC);
        bad_ver.extend_from_slice(&99u32.to_le_bytes());
        std::fs::write(&path, &bad_ver).unwrap();
        assert!(load_l1_snapshot(&path).unwrap().is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_ghost_lists_roundtrip_and_invalid() {
        let dir = std::env::temp_dir().join("novacache_ghost_lists_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ghost_lists.bin");

        assert!(load_ghost_lists(&path).unwrap().is_none());

        save_ghost_lists(&path, 0xABCD, 12, &[1, 2, 3], &[9, 8]).unwrap();
        let (gen, p, b1, b2) = load_ghost_lists(&path).unwrap().unwrap();
        assert_eq!(gen, 0xABCD);
        assert_eq!(p, 12);
        assert_eq!(b1, vec![1, 2, 3]);
        assert_eq!(b2, vec![9, 8]);

        save_ghost_lists(&path, 1, 0, &[], &[]).unwrap();
        let (_, p2, b1_2, b2_2) = load_ghost_lists(&path).unwrap().unwrap();
        assert_eq!(p2, 0);
        assert!(b1_2.is_empty() && b2_2.is_empty());

        std::fs::write(&path, b"BADGHOST").unwrap();
        assert!(load_ghost_lists(&path).unwrap().is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_legacy_v3_index_and_v1_l1_snapshot_compat() {
        let dir = std::env::temp_dir().join("novacache_legacy_compat");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Legacy v3 cache_index.bin
        let idx_path = dir.join("cache_index.bin");
        let mut buf = Vec::new();
        buf.extend_from_slice(MAGIC);
        buf.extend_from_slice(&3u32.to_le_bytes());
        buf.extend_from_slice(&0x99u64.to_le_bytes());
        buf.extend_from_slice(&65536u32.to_le_bytes());
        buf.extend_from_slice(&1u32.to_le_bytes());
        buf.extend_from_slice(&7u64.to_le_bytes()); // block_id
        buf.extend_from_slice(&0u32.to_le_bytes()); // backend_index
        buf.extend_from_slice(&3u32.to_le_bytes()); // slot_id
        buf.push(1); // in_t2
        std::fs::write(&idx_path, &buf).unwrap();
        let (bs, gen, loaded) = load_cache_index(&idx_path).unwrap().unwrap();
        assert_eq!(bs, 65536);
        assert_eq!(gen, 0x99);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].block_id, 7);
        assert_eq!(loaded[0].slot_id, 3);
        assert!(loaded[0].in_t2);
        assert_eq!(loaded[0].volume_id, 0);
        assert_eq!(loaded[0].offset, 0);
        assert_eq!(loaded[0].file_object, 0);
        assert_eq!(loaded[0].comp_len, 0);

        // Legacy v4 cache_index.bin (no comp_len field)
        let idx4_path = dir.join("cache_index_v4.bin");
        let mut buf4 = Vec::new();
        buf4.extend_from_slice(MAGIC);
        buf4.extend_from_slice(&4u32.to_le_bytes());
        buf4.extend_from_slice(&0x77u64.to_le_bytes());
        buf4.extend_from_slice(&65536u32.to_le_bytes());
        buf4.extend_from_slice(&1u32.to_le_bytes());
        buf4.extend_from_slice(&99u64.to_le_bytes());
        buf4.extend_from_slice(&0u32.to_le_bytes());
        buf4.extend_from_slice(&5u32.to_le_bytes());
        buf4.push(0);
        buf4.extend_from_slice(&4u32.to_le_bytes());
        buf4.extend_from_slice(&65536u64.to_le_bytes());
        buf4.extend_from_slice(&0xABCDEu64.to_le_bytes());
        std::fs::write(&idx4_path, &buf4).unwrap();
        let (_, gen4, loaded4) = load_cache_index(&idx4_path).unwrap().unwrap();
        assert_eq!(gen4, 0x77);
        assert_eq!(loaded4[0].block_id, 99);
        assert_eq!(loaded4[0].file_object, 0xABCDE);
        assert_eq!(loaded4[0].comp_len, 0);

        // Legacy v1 l1_snapshot.bin
        let snap_path = dir.join("l1_snapshot.bin");
        let mut sbuf = Vec::new();
        sbuf.extend_from_slice(L1_MAGIC);
        sbuf.extend_from_slice(&1u32.to_le_bytes());
        sbuf.extend_from_slice(&0x88u64.to_le_bytes());
        sbuf.extend_from_slice(&16u32.to_le_bytes());
        sbuf.extend_from_slice(&1u32.to_le_bytes());
        sbuf.extend_from_slice(&42u64.to_le_bytes()); // block_id
        sbuf.extend_from_slice(&2u32.to_le_bytes());  // slot_id
        sbuf.extend_from_slice(&[0xABu8; 16]);
        std::fs::write(&snap_path, &sbuf).unwrap();
        let (sgen, sbs, sloaded) = load_l1_snapshot(&snap_path).unwrap().unwrap();
        assert_eq!(sgen, 0x88);
        assert_eq!(sbs, 16);
        assert_eq!(sloaded.len(), 1);
        assert_eq!(sloaded[0].block_id, 42);
        assert_eq!(sloaded[0].volume_id, 0);
        assert_eq!(sloaded[0].offset, 0);
        assert_eq!(sloaded[0].file_object, 0);
        assert_eq!(sloaded[0].data, vec![0xABu8; 16]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_markov_predictor_persistence_roundtrip() {
        let dir = std::env::temp_dir().join("novacache_markov_persist");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("markov_predictor.bin");

        assert!(load_markov_predictor(&path).unwrap().is_none());

        let entries = vec![(11u64, 22u64, 3u8), (33, 44, 10), (55, 66, 2)];
        save_markov_predictor(&path, 0x1234_5678, &entries).unwrap();
        let (gen, loaded) = load_markov_predictor(&path).unwrap().unwrap();
        assert_eq!(gen, 0x1234_5678);
        assert_eq!(loaded, entries);

        std::fs::write(&path, b"BADMAGIC12345678").unwrap();
        assert!(load_markov_predictor(&path).unwrap().is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_v6_crc_corruption_fallback_and_wal_torn_tail() {
        let dir = std::env::temp_dir().join("novacache_v6_wal_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let idx_path = dir.join("cache_index.bin");
        let entries = vec![CachedEntry {
            block_id: 55,
            backend_index: 1,
            slot_id: 9,
            in_t2: true,
            volume_id: 4,
            offset: 65536,
            file_object: 0x777,
            comp_len: 8192,
            data_crc32: 0xDEAD_BEEF,
            valid_len: 17_777,
        }];
        save_cache_index(&idx_path, 0xCAFE, 65536, &entries).unwrap();
        // Save a second time so .bak exists with valid data
        save_cache_index(&idx_path, 0xCAFE, 65536, &entries).unwrap();

        // Corrupt main index byte -> must fall back to .bak cleanly
        let mut raw = std::fs::read(&idx_path).unwrap();
        let last = raw.len() - 1;
        raw[last] ^= 0xFF;
        std::fs::write(&idx_path, &raw).unwrap();
        let (_, gen, loaded) = load_cache_index(&idx_path).unwrap().unwrap();
        assert_eq!(gen, 0xCAFE);
        assert_eq!(loaded[0].data_crc32, 0xDEAD_BEEF);
        assert_eq!(loaded[0].valid_len, 17_777);

        // Remove .bak -> corrupted v6 returns None
        let _ = std::fs::remove_file(idx_path.with_extension("bak"));
        assert!(load_cache_index(&idx_path).unwrap().is_none());

        // WAL torn-tail replay
        let wal_path = dir.join("nova_l2_wal.bin");
        let wal = L2MetaWal::open(wal_path.clone(), 0x1234).unwrap();
        wal.append_put(3, 1024, 4, 100, 0, 0xABC, 0x9988, 12_345).unwrap();
        wal.append_delete(3, 100).unwrap();
        wal.flush().unwrap();
        drop(wal);

        // Append torn garbage bytes
        let mut wal_bytes = std::fs::read(&wal_path).unwrap();
        wal_bytes.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02]);
        std::fs::write(&wal_path, &wal_bytes).unwrap();

        let replayed = L2MetaWal::replay(&wal_path, 0x1234).unwrap();
        assert_eq!(replayed.len(), 2);
        assert_eq!(replayed[0].op, WAL_OP_PUT);
        assert_eq!(replayed[0].data_crc32, 0x9988);
        assert_eq!(replayed[0].valid_len, 12_345);
        assert_eq!(replayed[1].op, WAL_OP_DELETE);

        // Manifest & checkpoint roundtrip
        let m_path = dir.join(".nova_l2_meta.json");
        let manifest = BackendManifest {
            uuid: 0xAA55,
            cache_generation: 0x1234,
            block_size: 65536,
            size_bytes: 1024 * 1024,
            seq_read_mbps: 500.0,
            seq_write_mbps: 400.0,
            rand_read_latency_us: 90.0,
            clean_shutdown: true,
        };
        save_backend_manifest(&m_path, &manifest).unwrap();
        assert_eq!(load_backend_manifest(&m_path).unwrap(), Some(manifest));

        let cp_path = dir.join("state_checkpoint.json");
        let cp = CoordinatorCheckpoint {
            cache_generation: 0x1234,
            clean_shutdown: true,
            volume_usn: vec![VolumeUsnState {
                volume_letter: 'E',
                volume_id: 4,
                usn_journal_id: 77,
                next_usn: 9999,
            }],
            known_backends: vec![KnownBackendRecord {
                backend_id: 0,
                uuid: 0xAA55,
                path: PathBuf::from(r"F:\l2_cache.dat"),
                size_gb: 20,
                enabled: true,
            }],
            written_files: vec![(4, 0xDEAD_BEEF)],
            paused_volume_usn: vec![VolumeUsnState {
                volume_letter: 'D',
                volume_id: 3,
                usn_journal_id: 88,
                next_usn: 12345,
            }],
            written_files_overflow_vols: vec![],
        };
        save_coordinator_checkpoint(&cp_path, &cp).unwrap();
        assert_eq!(load_coordinator_checkpoint(&cp_path).unwrap(), Some(cp));

        // Legacy JSON without written_files / paused_volume_usn must deserialize cleanly with empty Vecs
        let legacy_json = r#"{
            "cache_generation": 1,
            "clean_shutdown": true,
            "volume_usn": [],
            "known_backends": []
        }"#;
        let legacy: CoordinatorCheckpoint = serde_json::from_str(legacy_json).unwrap();
        assert!(legacy.written_files.is_empty());
        assert!(legacy.paused_volume_usn.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_wal_open_resets_mismatched_generation() {
        let dir = std::env::temp_dir().join("nova_wal_gen_mismatch_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let wal_path = dir.join("nova_l2_wal.bin");

        let wal1 = L2MetaWal::open(wal_path.clone(), 0x1111).unwrap();
        wal1.append_put(1, 0, 3, 100, 0, 10, 0xABCD, 65_536).unwrap();
        wal1.flush().unwrap();
        drop(wal1);

        let wal2 = L2MetaWal::open(wal_path.clone(), 0x2222).unwrap();
        wal2.append_put(2, 0, 3, 200, 0, 20, 0x1234, 65_536).unwrap();
        wal2.flush().unwrap();
        drop(wal2);

        let records = L2MetaWal::replay(&wal_path, 0x2222).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].block_id, 200);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

pub fn save_markov_predictor(
    path: &Path,
    cache_generation: u64,
    entries: &[(u64, u64, u8)],
) -> Result<()> {
    let tmp_path = path.with_extension("tmp");
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp_path)
        .context("Failed to create Markov predictor file")?;

    let mut writer = BufWriter::new(file);
    writer.write_all(MARKOV_MAGIC)?;
    write_u32(&mut writer, MARKOV_VERSION)?;
    write_u64(&mut writer, cache_generation)?;
    write_u32(&mut writer, entries.len() as u32)?;

    for &(block_a, block_b, confidence) in entries {
        write_u64(&mut writer, block_a)?;
        write_u64(&mut writer, block_b)?;
        write_u8(&mut writer, confidence)?;
    }

    writer.flush()?;
    drop(writer);

    std::fs::rename(&tmp_path, path)
        .context("Failed to atomically rename Markov predictor file")?;
    Ok(())
}

pub fn load_markov_predictor(path: &Path) -> Result<Option<(u64, Vec<(u64, u64, u8)>)>> {
    if !path.exists() {
        return Ok(None);
    }

    let file = File::open(path).context("Failed to open Markov predictor file")?;
    let mut reader = BufReader::new(file);

    let mut magic = [0u8; 8];
    if reader.read_exact(&mut magic).is_err() || &magic != MARKOV_MAGIC {
        tracing::warn!("Markov predictor file has invalid magic, ignoring");
        return Ok(None);
    }

    let version = read_u32(&mut reader)?;
    if version != MARKOV_VERSION {
        tracing::warn!(
            "Markov predictor file version mismatch: expected {}, got {}",
            MARKOV_VERSION,
            version
        );
        return Ok(None);
    }

    let cache_generation = read_u64(&mut reader)?;
    let count = read_u32(&mut reader)? as usize;
    let mut entries = Vec::with_capacity(count.min(1_048_576));

    for _ in 0..count {
        let block_a = read_u64(&mut reader)?;
        let block_b = read_u64(&mut reader)?;
        let confidence = read_u8(&mut reader)?;
        entries.push((block_a, block_b, confidence));
    }

    Ok(Some((cache_generation, entries)))
}
