//! Opt-in smart seamless background HDD defragmentation & trace-driven layout engine.
//!
//! Safety guarantees:
//! - NTFS-only (`FSCTL_MOVE_FILE` relies on NTFS `$LogFile` transactional crash consistency).
//! - Never stages data on L2/USB drives (all cluster moves stay in-volume).
//! - Hard-blocks SSDs (`IncursSeekPenalty == false`) and suspected Drive-Managed SMR HDDs
//!   (`IncursSeekPenalty == true && TrimEnabled == true`).
//! - Dual VSS protection:
//!   1. `VssServiceGuard` pauses the Windows `VSS` service while defrag actively runs,
//!      strictly capped at `<= 24 hours`, then restores it for a mandatory grace window
//!      (persisted in `vss_guard.json` and recovered unconditionally on startup/Drop).
//!   2. `IOCTL_VOLSNAP_QUERY_NAMES_OF_SNAPSHOTS` detects *already existing* snapshots on
//!      each volume (which kernel `volsnap.sys` still tracks with Copy-on-Write even while
//!      `VSS` is stopped) and skips those volumes unless explicitly allowed.
//! - Skips any file with dirty/flushing write-back blocks or writes in the last 10 minutes.
//! - Micro-chunked (1..=8 MB, 64 KB / 16-cluster aligned) with `THREAD_MODE_BACKGROUND_BEGIN`
//!   + `IoPriorityVeryLow` and instant yield before every chunk on any external HDD I/O
//!   detected via `Novacache.sys` `ExternalDiskIoSeq` or physical `IOCTL_DISK_PERFORMANCE`.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use nova_cache_core::config::DefragConfig;
use nova_cache_core::defrag_planner::{
    classify_file_heat, is_in_quiet_hours, plan_colocation_pack_detailed,
    plan_file_defrag_detailed, safe_alignment_clusters, score_candidate, AdaptiveChunkController,
    BitmapRunAccumulator, ExtentRun, FileFragmentProfile, FileHeatClass, FileHeatTelemetry,
    FreeSpaceMap, MoveChunk, VssDecision, VssPauseStateMachine, ZoneLayout,
};

use crate::orchestrator::ServiceStateShared;

const VSS_GUARD_PATH: &str = r"C:\ProgramData\NovaCache\vss_guard.json";
const WINDEFRAG_GUARD_PATH: &str = r"C:\ProgramData\NovaCache\windefrag_guard.json";
const DEFRAG_STATS_PATH: &str = r"C:\ProgramData\NovaCache\defrag_stats.json";
const RECENT_WRITE_SUPPRESS_SECS: u64 = 600; // skip files written in the last 10 minutes
const BITMAP_WINDOW_BYTES: usize = 16 * 1024 * 1024; // 16 MB window = 512 GB per IOCTL @ 4 KB
const MAX_BITMAP_WINDOWS: usize = 256; // safety cap (128 TB @ 4 KB clusters)
const MAX_CANDIDATES_PER_PASS: usize = 2_048;
const CLEAN_CACHE_TTL_SECS: u64 = 1800; // skip already-clean unchanged files for 30 min
const CLEAN_CACHE_MAX_ENTRIES: usize = 16_384;
const MFT_FULL_RESCAN_COOLDOWN_SECS: u64 = 1800;
const SCAN_INTERVAL_IDLE_SECS: u64 = 60;
const SCAN_INTERVAL_ACTIVE_SECS: u64 = 10;
const WEEKLY_SSD_TRIM_SECS: u64 = 7 * 24 * 3600;

#[allow(dead_code)]
const SMART_RCV_DRIVE_DATA: u32 = 0x0007_C088;

#[allow(dead_code)]
const IOCTL_VOLSNAP_QUERY_NAMES_OF_SNAPSHOTS: u32 = 0x0053_0018;
#[allow(dead_code)]
const IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS_CODE: u32 = 0x0056_0000;
#[allow(dead_code)]
const IOCTL_DISK_PERFORMANCE: u32 = 0x0007_0020;
#[allow(dead_code)]
const FSCTL_GET_NTFS_VOLUME_DATA: u32 = 0x0009_0064;
#[allow(dead_code)]
const FSCTL_GET_VOLUME_BITMAP: u32 = 0x0009_006F;
#[allow(dead_code)]
const FSCTL_GET_RETRIEVAL_POINTERS: u32 = 0x0009_0073;
#[allow(dead_code)]
const FSCTL_MOVE_FILE: u32 = 0x0009_0074;
#[allow(dead_code)]
const FSCTL_ENUM_USN_DATA: u32 = 0x0009_00B3;
#[allow(dead_code)]
const STORAGE_DEVICE_TRIM_PROPERTY_ID: i32 = 8;
#[allow(dead_code)]
const STORAGE_DEVICE_TEMPERATURE_PROPERTY_ID: i32 = 49;

/// Commands sent over the channel to the background defrag worker.
#[derive(Debug, Clone)]
pub enum DefragCommand {
    ConfigUpdated,
    TriggerScan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DefragPhase {
    Disabled,
    Idle,
    Scanning,
    Defragmenting,
    YieldedBusy,
    VssGraceWindow,
    ThermalPause,
    QuietHours,
    BudgetReached,
}

impl Default for DefragPhase {
    fn default() -> Self {
        Self::Disabled
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct VolumeDefragInfo {
    pub volume: String,
    pub eligible: bool,
    pub block_reason: Option<String>,
    pub is_ntfs: bool,
    pub is_hdd: bool,
    pub is_smr_suspected: bool,
    pub existing_vss_snapshots: u32,
    pub temperature_c: Option<i32>,
    pub cluster_size_bytes: u32,
    pub free_pct: f32,
    pub files_optimized: u64,
    pub fragments_reduced: u64,
    pub bytes_moved: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DefragStatusSnapshot {
    pub enabled: bool,
    pub phase: DefragPhase,
    pub active_volume: Option<String>,
    pub vss_paused: bool,
    pub vss_paused_secs: u64,
    pub vss_max_pause_secs: u64,
    pub vss_grace_remaining_secs: u64,
    pub windows_defrag_disabled: bool,
    pub daily_moved_mb: u64,
    pub daily_budget_mb: u64,
    pub total_files_optimized: u64,
    pub total_fragments_reduced: u64,
    pub colocation_groups_packed: u64,
    pub last_yield_reason: Option<String>,
    pub volumes: Vec<VolumeDefragInfo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaDefragEligibility {
    EligibleCmrHdd,
    BlockedNotHdd,
    BlockedSmr,
    BlockedUnknownMedia,
}

/// Pure classifier combining `SeekPenalty` and `TRIM` property.
/// A spinning HDD (`incurs_seek_penalty == true`) that reports `TRIM` support is
/// strongly indicative of Drive-Managed SMR (DM-SMR), where defrag collapses throughput.
pub fn classify_hdd_media(
    incurs_seek_penalty: Option<bool>,
    trim_enabled: Option<bool>,
) -> MediaDefragEligibility {
    match incurs_seek_penalty {
        Some(false) => MediaDefragEligibility::BlockedNotHdd,
        None => MediaDefragEligibility::BlockedUnknownMedia,
        Some(true) => {
            if trim_enabled == Some(true) {
                MediaDefragEligibility::BlockedSmr
            } else {
                MediaDefragEligibility::EligibleCmrHdd
            }
        }
    }
}

/// Parses the output buffer of `IOCTL_VOLSNAP_QUERY_NAMES_OF_SNAPSHOTS`
/// (`ULONG MultiSzLength` followed by UTF-16LE `MULTI_SZ` snapshot device names).
pub fn parse_volsnap_multi_sz(buf: &[u8]) -> u32 {
    if buf.len() < 6 {
        return 0;
    }
    let byte_len = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    let payload_end = (4 + byte_len).min(buf.len());
    if payload_end <= 4 {
        return 0;
    }
    let bytes = &buf[4..payload_end];
    let mut u16_iter = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]));

    let mut count = 0u32;
    let mut cur_len = 0usize;
    while let Some(ch) = u16_iter.next() {
        if ch == 0 {
            if cur_len == 0 {
                break;
            }
            count += 1;
            cur_len = 0;
        } else {
            cur_len += 1;
        }
    }
    if cur_len > 0 {
        count += 1;
    }
    count
}

/// Parses an `FSCTL_ENUM_USN_DATA` output buffer (`next_frn: u64` followed by USN v2/v3 records)
/// and appends regular, non-compressed, non-sparse, non-system file reference IDs.
pub fn parse_mft_enum_v2_buffer(
    buf: &[u8],
    out_file_ids: &mut Vec<u64>,
    max_out: usize,
) -> Option<u64> {
    if buf.len() < 8 {
        return None;
    }
    let next_frn = u64::from_le_bytes(buf[0..8].try_into().unwrap());
    let mut off = 8usize;
    // DIR | REPARSE | ENCRYPTED | OFFLINE | SYSTEM | COMPRESSED | SPARSE
    const SKIP_ATTRS: u32 = 0x0010 | 0x0400 | 0x4000 | 0x1000 | 0x0004 | 0x0800 | 0x0200;

    while off + 60 <= buf.len() && out_file_ids.len() < max_out {
        let rec_len = u32::from_le_bytes(buf[off..off + 4].try_into().unwrap()) as usize;
        if rec_len < 60 || off + rec_len > buf.len() {
            break;
        }
        let major = u16::from_le_bytes(buf[off + 4..off + 6].try_into().unwrap());
        let (file_ref, attrs) = if major == 2 {
            let fr = u64::from_le_bytes(buf[off + 8..off + 16].try_into().unwrap());
            let at = u32::from_le_bytes(buf[off + 52..off + 56].try_into().unwrap());
            (fr, at)
        } else if major == 3 && rec_len >= 76 {
            let fr = u64::from_le_bytes(buf[off + 8..off + 16].try_into().unwrap());
            let at = u32::from_le_bytes(buf[off + 68..off + 72].try_into().unwrap());
            (fr, at)
        } else {
            off += rec_len;
            continue;
        };

        if (file_ref & 0x0000_FFFF_FFFF_FFFF) >= 32 && (attrs & SKIP_ATTRS) == 0 {
            out_file_ids.push(file_ref);
        }
        off += rec_len;
    }

    Some(next_frn)
}

/// Parses `RETRIEVAL_POINTERS_BUFFER` (x64 layout) into `ExtentRun`s.
pub fn parse_retrieval_pointers(buf: &[u8]) -> Vec<ExtentRun> {
    // x64 RETRIEVAL_POINTERS_BUFFER:
    //   0..4   ExtentCount: u32
    //   4..8   padding
    //   8..16  StartingVcn: i64
    //   16..   Extents[ExtentCount]: { NextVcn: i64, Lcn: i64 } (16 bytes each)
    if buf.len() < 16 {
        return Vec::new();
    }
    let extent_count = u32::from_le_bytes(buf[0..4].try_into().unwrap()) as usize;
    let mut cur_vcn = i64::from_le_bytes(buf[8..16].try_into().unwrap());
    if cur_vcn < 0 {
        cur_vcn = 0;
    }
    let max_in_buf = (buf.len() - 16) / 16;
    let n = extent_count.min(max_in_buf);
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let off = 16 + i * 16;
        let next_vcn = i64::from_le_bytes(buf[off..off + 8].try_into().unwrap());
        let lcn = i64::from_le_bytes(buf[off + 8..off + 16].try_into().unwrap());
        if next_vcn <= cur_vcn {
            continue;
        }
        let len = (next_vcn - cur_vcn) as u64;
        out.push(ExtentRun {
            vcn: cur_vcn as u64,
            lcn: if lcn >= 0 { Some(lcn as u64) } else { None },
            len_clusters: len,
        });
        cur_vcn = next_vcn;
    }
    out
}

/// Parses `STORAGE_TEMPERATURE_DATA_DESCRIPTOR` (`PropertyId = 49`) into Celsius.
pub fn parse_temperature_celsius(buf: &[u8]) -> Option<i32> {
    // Layout:
    //   0..4   Version: u32
    //   4..8   Size: u32
    //   8..10  CriticalTemperature: i16
    //   10..12 WarningTemperature: i16
    //   12..14 InfoCount: u16
    //   14..24 Reserved / padding
    //   24..   TemperatureInfo[InfoCount]: { Index: u16, Temperature: i16, OverThreshold: i16, UnderThreshold: i16, ... } (16 bytes each)
    if buf.len() < 28 {
        return None;
    }
    let info_count = u16::from_le_bytes([buf[12], buf[13]]) as usize;
    if info_count == 0 {
        return None;
    }
    let mut max_temp: Option<i32> = None;
    let avail = (buf.len() - 24) / 16;
    for i in 0..info_count.min(avail) {
        let off = 24 + i * 16;
        let temp = i16::from_le_bytes([buf[off + 2], buf[off + 3]]) as i32;
        if (0..=110).contains(&temp) {
            max_temp = Some(max_temp.map_or(temp, |m| m.max(temp)));
        }
    }
    max_temp
}

/// Parses SMART `READ_ATTRIBUTES` (`SMART_RCV_DRIVE_DATA` / `SENDCMDOUTPARAMS`) output.
/// Prefers attribute 194 (`Temperature_Celsius`) and falls back to 190 (`Airflow_Temperature_Cel`).
pub fn parse_smart_temperature_celsius(buf: &[u8]) -> Option<i32> {
    if buf.len() < 16 + 362 {
        return None;
    }
    let mut airflow: Option<i32> = None;
    for i in 0..30 {
        let off = 16 + 2 + i * 12;
        let id = buf[off];
        let temp = buf[off + 5] as i32;
        if !(0..=110).contains(&temp) {
            continue;
        }
        if id == 194 {
            return Some(temp);
        }
        if id == 190 {
            airflow = Some(temp);
        }
    }
    airflow
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct VssGuardRecord {
    original_start_type: u32,
    paused_at_unix_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct WinDefragGuardRecord {
    disabled_by_nova: bool,
    last_ssd_trim_unix_secs: u64,
}

fn unix_secs_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn atomic_write_json<T: Serialize>(path: &str, value: &T) -> std::io::Result<()> {
    let p = PathBuf::from(path);
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = p.with_extension("json.tmp");
    let data = serde_json::to_vec_pretty(value)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, &p)?;
    Ok(())
}

/// Crash-safe guard that pauses the Windows `VSS` service via Win32 SCM while defrag runs
/// and unconditionally restores its original `StartType` on idle, grace window, `Drop`, or
/// next service startup recovery.
pub struct VssServiceGuard {
    record: Option<VssGuardRecord>,
}

impl Default for VssServiceGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl VssServiceGuard {
    pub fn new() -> Self {
        Self { record: None }
    }

    pub fn is_paused(&self) -> bool {
        self.record.is_some()
    }

    /// Called unconditionally on service startup to recover from any crash/power loss that
    /// left the `VSS` service disabled with `vss_guard.json` on disk.
    pub fn recover_vss_from_crash() {
        let p = PathBuf::from(VSS_GUARD_PATH);
        let Ok(raw) = std::fs::read(&p) else {
            return;
        };
        let Ok(rec) = serde_json::from_slice::<VssGuardRecord>(&raw) else {
            warn!("Corrupt vss_guard.json found; removing file");
            let _ = std::fs::remove_file(&p);
            return;
        };
        info!(
            "Recovering VSS service StartType={} left behind by a previous session",
            rec.original_start_type
        );
        #[cfg(windows)]
        {
            if let Err(e) = win_set_vss_start_type(rec.original_start_type, false) {
                warn!("Failed to restore VSS service StartType on recovery: {}", e);
                return;
            }
        }
        let _ = std::fs::remove_file(&p);
    }

    pub fn pause(&mut self) -> Result<(), String> {
        if self.record.is_some() {
            return Ok(());
        }
        #[cfg(windows)]
        {
            let original = win_query_vss_start_type()?;
            let rec = VssGuardRecord {
                original_start_type: original,
                paused_at_unix_secs: unix_secs_now(),
            };
            atomic_write_json(VSS_GUARD_PATH, &rec)
                .map_err(|e| format!("Failed to persist VSS guard state: {}", e))?;
            // SERVICE_DISABLED = 4
            if let Err(e) = win_set_vss_start_type(4, true) {
                let _ = std::fs::remove_file(VSS_GUARD_PATH);
                return Err(e);
            }
            info!(
                "Paused Windows VSS service (original StartType={}) during HDD defrag",
                original
            );
            self.record = Some(rec);
            Ok(())
        }
        #[cfg(not(windows))]
        {
            self.record = Some(VssGuardRecord {
                original_start_type: 3,
                paused_at_unix_secs: unix_secs_now(),
            });
            Ok(())
        }
    }

    pub fn resume(&mut self) {
        let Some(rec) = self.record.take() else {
            return;
        };
        #[cfg(windows)]
        {
            if let Err(e) = win_set_vss_start_type(rec.original_start_type, false) {
                warn!("Failed to restore VSS service StartType: {}", e);
                self.record = Some(rec);
                return;
            }
            info!(
                "Restored Windows VSS service StartType={} after HDD defrag",
                rec.original_start_type
            );
        }
        let _ = std::fs::remove_file(VSS_GUARD_PATH);
    }
}

impl Drop for VssServiceGuard {
    fn drop(&mut self) {
        self.resume();
    }
}

/// Coordinates optional disabling of `\Microsoft\Windows\Defrag\ScheduledDefrag` while
/// ensuring fixed SSDs continue to receive weekly TRIM-only (`defrag.exe <SSD>: /L`).
pub struct WinDefragTaskGuard {
    record: WinDefragGuardRecord,
}

impl WinDefragTaskGuard {
    pub fn load() -> Self {
        let record = std::fs::read(WINDEFRAG_GUARD_PATH)
            .ok()
            .and_then(|b| serde_json::from_slice::<WinDefragGuardRecord>(&b).ok())
            .unwrap_or_default();
        Self { record }
    }

    pub fn is_disabled_by_nova(&self) -> bool {
        self.record.disabled_by_nova
    }

    pub fn sync(&mut self, want_disabled: bool) {
        if want_disabled && !self.record.disabled_by_nova {
            #[cfg(windows)]
            {
                if win_set_scheduled_defrag_enabled(false) {
                    self.record.disabled_by_nova = true;
                    let _ = atomic_write_json(WINDEFRAG_GUARD_PATH, &self.record);
                    info!("Disabled Windows ScheduledDefrag task (weekly SSD TRIM preserved)");
                }
            }
        } else if !want_disabled && self.record.disabled_by_nova {
            #[cfg(windows)]
            {
                if win_set_scheduled_defrag_enabled(true) {
                    self.record.disabled_by_nova = false;
                    let _ = atomic_write_json(WINDEFRAG_GUARD_PATH, &self.record);
                    info!("Re-enabled Windows ScheduledDefrag task");
                }
            }
        }
    }

    pub fn maybe_trim_fixed_ssds(&mut self) {
        if !self.record.disabled_by_nova {
            return;
        }
        let now = unix_secs_now();
        if now.saturating_sub(self.record.last_ssd_trim_unix_secs) < WEEKLY_SSD_TRIM_SECS {
            return;
        }
        #[cfg(windows)]
        {
            win_trim_fixed_ssds();
        }
        self.record.last_ssd_trim_unix_secs = now;
        let _ = atomic_write_json(WINDEFRAG_GUARD_PATH, &self.record);
    }
}

/// Rolling 24-hour moved-bytes budget tracker.
struct DailyBudget {
    window_start_secs: u64,
    moved_bytes: u64,
}

impl DailyBudget {
    fn maybe_roll(&mut self) {
        let now = unix_secs_now();
        if now.saturating_sub(self.window_start_secs) >= 24 * 3600 {
            self.window_start_secs = now;
            self.moved_bytes = 0;
        }
    }

    fn can_move(&mut self, budget_gb: u32) -> bool {
        self.maybe_roll();
        self.moved_bytes < (budget_gb as u64) * 1024 * 1024 * 1024
    }

    fn record_moved(&mut self, bytes: u64) {
        self.maybe_roll();
        self.moved_bytes = self.moved_bytes.saturating_add(bytes);
    }

    fn moved_mb(&mut self) -> u64 {
        self.maybe_roll();
        self.moved_bytes / (1024 * 1024)
    }

    fn from_persisted(window_start_secs: u64, moved_bytes: u64) -> Self {
        let mut b = Self {
            window_start_secs: if window_start_secs == 0 {
                unix_secs_now()
            } else {
                window_start_secs
            },
            moved_bytes,
        };
        b.maybe_roll();
        b
    }

    fn window_start_secs(&self) -> u64 {
        self.window_start_secs
    }

    fn moved_bytes(&self) -> u64 {
        self.moved_bytes
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
struct PersistedVolumeDefragStats {
    #[serde(default)]
    files_optimized: u64,
    #[serde(default)]
    fragments_reduced: u64,
    #[serde(default)]
    bytes_moved: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
struct PersistedDefragStats {
    #[serde(default)]
    budget_window_start_secs: u64,
    #[serde(default)]
    budget_moved_bytes: u64,
    #[serde(default)]
    total_files_optimized: u64,
    #[serde(default)]
    total_fragments_reduced: u64,
    #[serde(default)]
    colocation_groups_packed: u64,
    #[serde(default)]
    volumes: HashMap<String, PersistedVolumeDefragStats>,
}

fn count_completed_colocation_files(
    planned_chunks: &[MoveChunk],
    moved_counts: &HashMap<u64, usize>,
) -> u64 {
    let mut planned_counts: HashMap<u64, usize> = HashMap::new();
    for chunk in planned_chunks {
        *planned_counts.entry(chunk.file_id).or_insert(0) += 1;
    }
    planned_counts
        .into_iter()
        .filter(|&(fid, total)| total > 0 && moved_counts.get(&fid).copied().unwrap_or(0) == total)
        .count() as u64
}

fn count_completed_single_file(yielded: bool, chunk_failed: bool) -> u64 {
    if !yielded && !chunk_failed {
        1
    } else {
        0
    }
}

fn load_defrag_stats_from(path: &str) -> PersistedDefragStats {
    let Ok(raw) = std::fs::read(path) else {
        return PersistedDefragStats::default();
    };
    serde_json::from_slice(&raw).unwrap_or_default()
}

fn save_defrag_stats_to(
    path: &str,
    budget: &mut DailyBudget,
    vol_stats: &HashMap<char, (u64, u64, u64)>,
    total_files: u64,
    total_frags: u64,
    coloc: u64,
) {
    budget.maybe_roll();
    let volumes = vol_stats
        .iter()
        .map(|(&ch, &(fo, fr, bm))| {
            (
                format!("{}:", ch),
                PersistedVolumeDefragStats {
                    files_optimized: fo,
                    fragments_reduced: fr,
                    bytes_moved: bm,
                },
            )
        })
        .collect();
    let payload = PersistedDefragStats {
        budget_window_start_secs: budget.window_start_secs(),
        budget_moved_bytes: budget.moved_bytes(),
        total_files_optimized: total_files,
        total_fragments_reduced: total_frags,
        colocation_groups_packed: coloc,
        volumes,
    };
    if let Err(e) = atomic_write_json(path, &payload) {
        warn!("Failed to persist defrag stats to {}: {}", path, e);
    }
}

#[cfg(windows)]
struct OwnedHandle(windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }
}

#[cfg(windows)]
struct OwnedScHandle(windows::Win32::System::Services::SC_HANDLE);

#[cfg(windows)]
impl Drop for OwnedScHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = windows::Win32::System::Services::CloseServiceHandle(self.0);
            }
        }
    }
}

#[cfg(windows)]
fn win_query_vss_start_type() -> Result<u32, String> {
    use windows::core::PCWSTR;
    use windows::Win32::System::Services::{
        OpenSCManagerW, OpenServiceW, QueryServiceConfigW, QUERY_SERVICE_CONFIGW,
        SC_MANAGER_CONNECT, SERVICE_QUERY_CONFIG,
    };

    let scm = unsafe { OpenSCManagerW(None, None, SC_MANAGER_CONNECT) }
        .map_err(|e| format!("OpenSCManagerW failed: {}", e))?;
    let _scm_guard = OwnedScHandle(scm);

    let name: Vec<u16> = "VSS\0".encode_utf16().collect();
    let svc = unsafe { OpenServiceW(scm, PCWSTR(name.as_ptr()), SERVICE_QUERY_CONFIG) }
        .map_err(|e| format!("OpenServiceW(VSS) failed: {}", e))?;
    let _svc_guard = OwnedScHandle(svc);

    let mut needed = 0u32;
    let _ = unsafe { QueryServiceConfigW(svc, None, 0, &mut needed) };
    if needed == 0 {
        return Err("QueryServiceConfigW(VSS) returned size 0".to_string());
    }
    let mut buf = vec![0u8; needed as usize];
    unsafe {
        QueryServiceConfigW(
            svc,
            Some(buf.as_mut_ptr() as *mut QUERY_SERVICE_CONFIGW),
            needed,
            &mut needed,
        )
    }
    .map_err(|e| format!("QueryServiceConfigW(VSS) failed: {}", e))?;

    let cfg = unsafe { &*(buf.as_ptr() as *const QUERY_SERVICE_CONFIGW) };
    Ok(cfg.dwStartType.0)
}

#[cfg(windows)]
fn win_set_vss_start_type(start_type: u32, stop_if_running: bool) -> Result<(), String> {
    use windows::core::PCWSTR;
    use windows::Win32::System::Services::{
        ChangeServiceConfigW, ControlService, OpenSCManagerW, OpenServiceW, ENUM_SERVICE_TYPE,
        SC_MANAGER_CONNECT, SERVICE_CHANGE_CONFIG, SERVICE_CONTROL_STOP, SERVICE_ERROR,
        SERVICE_NO_CHANGE, SERVICE_QUERY_STATUS, SERVICE_START_TYPE, SERVICE_STATUS, SERVICE_STOP,
    };

    let scm = unsafe { OpenSCManagerW(None, None, SC_MANAGER_CONNECT) }
        .map_err(|e| format!("OpenSCManagerW failed: {}", e))?;
    let _scm_guard = OwnedScHandle(scm);

    let name: Vec<u16> = "VSS\0".encode_utf16().collect();
    let access = SERVICE_CHANGE_CONFIG | SERVICE_STOP | SERVICE_QUERY_STATUS;
    let svc = unsafe { OpenServiceW(scm, PCWSTR(name.as_ptr()), access) }
        .map_err(|e| format!("OpenServiceW(VSS) failed: {}", e))?;
    let _svc_guard = OwnedScHandle(svc);

    unsafe {
        ChangeServiceConfigW(
            svc,
            ENUM_SERVICE_TYPE(SERVICE_NO_CHANGE),
            SERVICE_START_TYPE(start_type),
            SERVICE_ERROR(SERVICE_NO_CHANGE),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
    }
    .map_err(|e| format!("ChangeServiceConfigW(VSS, {}) failed: {}", start_type, e))?;

    if stop_if_running {
        let mut status = SERVICE_STATUS::default();
        let _ = unsafe { ControlService(svc, SERVICE_CONTROL_STOP, &mut status) };
    }
    Ok(())
}

#[cfg(windows)]
fn win_set_scheduled_defrag_enabled(enabled: bool) -> bool {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let flag = if enabled { "/enable" } else { "/disable" };
    std::process::Command::new("schtasks.exe")
        .args(["/change", "/tn", r"\Microsoft\Windows\Defrag\ScheduledDefrag", flag])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[cfg(windows)]
fn win_trim_fixed_ssds() {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    for ch in b'A'..=b'Z' {
        let letter = ch as char;
        let root = format!("{}:\\", letter);
        if !std::path::Path::new(&root).exists() {
            continue;
        }
        let Ok(probe) = probe_volume_media(letter) else {
            continue;
        };
        if probe.is_ntfs && probe.incurs_seek_penalty == Some(false) && !probe.is_removable {
            let arg = format!("{}:", letter);
            info!("Running scheduled TRIM-only optimization on SSD {}", arg);
            let _ = std::process::Command::new("defrag.exe")
                .args([&arg, "/L"])
                .creation_flags(CREATE_NO_WINDOW)
                .status();
        }
    }
}

#[cfg(windows)]
struct MediaProbe {
    is_ntfs: bool,
    is_removable: bool,
    incurs_seek_penalty: Option<bool>,
    trim_enabled: Option<bool>,
    temperature_c: Option<i32>,
    physical_drive_num: Option<u32>,
    bytes_per_cluster: u32,
    total_clusters: u64,
    free_clusters: u64,
    mft_zone_start: u64,
    mft_zone_end: u64,
    existing_vss_snapshots: u32,
}

#[cfg(windows)]
fn probe_volume_media(letter: char) -> Result<MediaProbe, String> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, GetDiskFreeSpaceW, GetDriveTypeW, GetVolumeInformationW,
        FILE_FLAGS_AND_ATTRIBUTES, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::Win32::System::Ioctl::{
        PropertyStandardQuery, StorageDeviceSeekPenaltyProperty,
        DEVICE_SEEK_PENALTY_DESCRIPTOR, IOCTL_STORAGE_QUERY_PROPERTY, STORAGE_PROPERTY_QUERY,
        VOLUME_DISK_EXTENTS,
    };
    use windows::Win32::System::IO::DeviceIoControl;

    let ch = letter.to_ascii_uppercase();
    let root_wide: Vec<u16> = format!("{}:\\\0", ch).encode_utf16().collect();
    let drive_type = unsafe { GetDriveTypeW(PCWSTR(root_wide.as_ptr())) };
    // DRIVE_FIXED = 3, DRIVE_REMOVABLE = 2
    let is_removable = drive_type == 2;
    if drive_type != 3 && drive_type != 2 {
        return Err(format!("Unsupported drive type {}", drive_type));
    }

    let mut fs_name = [0u16; 32];
    let mut serial = 0u32;
    let mut max_comp = 0u32;
    let mut flags = 0u32;
    unsafe {
        GetVolumeInformationW(
            PCWSTR(root_wide.as_ptr()),
            None,
            Some(&mut serial),
            Some(&mut max_comp),
            Some(&mut flags),
            Some(&mut fs_name),
        )
    }
    .map_err(|e| format!("GetVolumeInformationW failed: {}", e))?;
    let fs_len = fs_name.iter().position(|&c| c == 0).unwrap_or(fs_name.len());
    let fs_str = String::from_utf16_lossy(&fs_name[..fs_len]);
    let is_ntfs = fs_str.eq_ignore_ascii_case("NTFS");

    let mut spc = 0u32;
    let mut bps = 0u32;
    let mut free_cl = 0u32;
    let mut tot_cl = 0u32;
    let _ = unsafe {
        GetDiskFreeSpaceW(
            PCWSTR(root_wide.as_ptr()),
            Some(&mut spc),
            Some(&mut bps),
            Some(&mut free_cl),
            Some(&mut tot_cl),
        )
    };
    let mut bytes_per_cluster = spc.saturating_mul(bps).max(512);
    let mut total_clusters = tot_cl as u64;
    let mut free_clusters = free_cl as u64;
    let mut mft_zone_start = 0u64;
    let mut mft_zone_end = 0u64;

    let vol_wide: Vec<u16> = format!("\\\\.\\{}:\0", ch).encode_utf16().collect();
    let handle = unsafe {
        CreateFileW(
            PCWSTR(vol_wide.as_ptr()),
            FILE_READ_ATTRIBUTES.0 | 0x8000_0000, // GENERIC_READ
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
    }
    .map_err(|e| format!("CreateFileW(\\\\.\\{}:) failed: {}", ch, e))?;
    if handle.is_invalid() || handle == INVALID_HANDLE_VALUE {
        return Err(format!("Invalid handle for \\\\.\\{}:", ch));
    }
    let _h_guard = OwnedHandle(handle);

    let mut returned = 0u32;

    // 1. Seek penalty (HDD vs SSD)
    let mut sp_query = STORAGE_PROPERTY_QUERY::default();
    sp_query.PropertyId = StorageDeviceSeekPenaltyProperty;
    sp_query.QueryType = PropertyStandardQuery;
    let mut sp_desc = DEVICE_SEEK_PENALTY_DESCRIPTOR::default();
    let incurs_seek_penalty = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            Some(&sp_query as *const _ as *const _),
            std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            Some(&mut sp_desc as *mut _ as *mut _),
            std::mem::size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>() as u32,
            Some(&mut returned),
            None,
        )
    }
    .ok()
    .map(|_| sp_desc.IncursSeekPenalty.as_bool());

    // 2. TRIM property (spinning HDD + TRIM => DM-SMR)
    #[repr(C)]
    #[derive(Default)]
    struct DeviceTrimDescriptor {
        version: u32,
        size: u32,
        trim_enabled: u8,
    }
    let mut trim_query = STORAGE_PROPERTY_QUERY::default();
    trim_query.PropertyId =
        windows::Win32::System::Ioctl::STORAGE_PROPERTY_ID(STORAGE_DEVICE_TRIM_PROPERTY_ID);
    trim_query.QueryType = PropertyStandardQuery;
    let mut trim_desc = DeviceTrimDescriptor::default();
    let trim_enabled = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            Some(&trim_query as *const _ as *const _),
            std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            Some(&mut trim_desc as *mut _ as *mut _),
            std::mem::size_of::<DeviceTrimDescriptor>() as u32,
            Some(&mut returned),
            None,
        )
    }
    .ok()
    .map(|_| trim_desc.trim_enabled != 0);

    // 3. Physical drive number (needed for SMART temperature fallback & idle detector)
    let mut extents = VOLUME_DISK_EXTENTS::default();
    let physical_drive_num = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS_CODE,
            None,
            0,
            Some(&mut extents as *mut _ as *mut _),
            std::mem::size_of::<VOLUME_DISK_EXTENTS>() as u32,
            Some(&mut returned),
            None,
        )
    }
    .ok()
    .and_then(|_| {
        if extents.NumberOfDiskExtents > 0 {
            Some(extents.Extents[0].DiskNumber)
        } else {
            None
        }
    });

    // 4. Temperature (StorageDeviceTemperatureProperty, falling back to SATA SMART READ_ATTRIBUTES)
    let mut temp_query = STORAGE_PROPERTY_QUERY::default();
    temp_query.PropertyId =
        windows::Win32::System::Ioctl::STORAGE_PROPERTY_ID(STORAGE_DEVICE_TEMPERATURE_PROPERTY_ID);
    temp_query.QueryType = PropertyStandardQuery;
    let mut temp_buf = [0u8; 256];
    let temperature_c = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            Some(&temp_query as *const _ as *const _),
            std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            Some(temp_buf.as_mut_ptr() as *mut _),
            temp_buf.len() as u32,
            Some(&mut returned),
            None,
        )
    }
    .ok()
    .and_then(|_| parse_temperature_celsius(&temp_buf[..returned as usize]))
    .or_else(|| physical_drive_num.and_then(query_smart_temperature_celsius));

    // 5. NTFS volume data (exact cluster geometry & MFT zone)
    if is_ntfs {
        let mut ntfs_buf = [0u8; 128];
        if unsafe {
            DeviceIoControl(
                handle,
                FSCTL_GET_NTFS_VOLUME_DATA,
                None,
                0,
                Some(ntfs_buf.as_mut_ptr() as *mut _),
                ntfs_buf.len() as u32,
                Some(&mut returned),
                None,
            )
        }
        .is_ok()
            && returned >= 96
        {
            let tot = i64::from_le_bytes(ntfs_buf[16..24].try_into().unwrap());
            let free = i64::from_le_bytes(ntfs_buf[24..32].try_into().unwrap());
            let bpc = u32::from_le_bytes(ntfs_buf[44..48].try_into().unwrap());
            let mft_s = i64::from_le_bytes(ntfs_buf[80..88].try_into().unwrap());
            let mft_e = i64::from_le_bytes(ntfs_buf[88..96].try_into().unwrap());
            if tot > 0 {
                total_clusters = tot as u64;
            }
            if free >= 0 {
                free_clusters = free as u64;
            }
            if bpc >= 512 {
                bytes_per_cluster = bpc;
            }
            if mft_s >= 0 && mft_e > mft_s {
                mft_zone_start = mft_s as u64;
                mft_zone_end = mft_e as u64;
            }
        }
    }

    // 6. Existing VSS snapshots on this volume (volsnap.sys CoW check)
    let mut snap_buf = vec![0u8; 8192];
    let existing_vss_snapshots = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_VOLSNAP_QUERY_NAMES_OF_SNAPSHOTS,
            None,
            0,
            Some(snap_buf.as_mut_ptr() as *mut _),
            snap_buf.len() as u32,
            Some(&mut returned),
            None,
        )
    }
    .ok()
    .map(|_| parse_volsnap_multi_sz(&snap_buf[..returned as usize]))
    .unwrap_or(0);

    Ok(MediaProbe {
        is_ntfs,
        is_removable,
        incurs_seek_penalty,
        trim_enabled,
        temperature_c,
        physical_drive_num,
        bytes_per_cluster,
        total_clusters,
        free_clusters,
        mft_zone_start,
        mft_zone_end,
        existing_vss_snapshots,
    })
}

/// Instant HDD silence detector combining:
/// 1. Per-volume I/O timestamp & Nova Cache HDD prefetch lock awareness.
/// 2. Physical drive `IOCTL_DISK_PERFORMANCE` across all partitions on `PhysicalDriveN`.
/// 3. Fallback to kernel minifilter `ExternalDiskIoSeq` + `LastExternalIoTick` only when
///    no physical drive handle is available.
#[cfg(windows)]
struct HddIdleDetector {
    volume_id: u32,
    phys_handle: Option<OwnedHandle>,
    last_ext_seq: u64,
    last_phys_ops: u64,
    last_activity: Instant,
    perf_freq: u64,
}

#[cfg(windows)]
impl HddIdleDetector {
    fn open(volume_id: u32, physical_drive_num: Option<u32>, state: &ServiceStateShared) -> Self {
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows::Win32::Storage::FileSystem::{
            CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_READ_ATTRIBUTES, FILE_SHARE_READ,
            FILE_SHARE_WRITE, OPEN_EXISTING,
        };

        let phys_handle = physical_drive_num.and_then(|num| {
            let p: Vec<u16> = format!("\\\\.\\PhysicalDrive{}\0", num)
                .encode_utf16()
                .collect();
            let h = unsafe {
                CreateFileW(
                    PCWSTR(p.as_ptr()),
                    FILE_READ_ATTRIBUTES.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAGS_AND_ATTRIBUTES(0),
                    None,
                )
            }
            .ok()?;
            if h.is_invalid() || h == INVALID_HANDLE_VALUE {
                None
            } else {
                Some(OwnedHandle(h))
            }
        });

        let ring = state.shared_ring.read();
        let perf_freq = ring.get_perf_counter_freq();
        let last_ext_seq = ring
            .get_driver_telemetry()
            .map(|t| t.external_disk_io_seq)
            .unwrap_or(0);
        drop(ring);

        let mut det = Self {
            volume_id,
            phys_handle,
            last_ext_seq,
            last_phys_ops: 0,
            last_activity: Instant::now(),
            perf_freq,
        };
        if let Some((_, ops)) = det.query_phys_perf() {
            det.last_phys_ops = ops;
        }
        det
    }

    fn quiet_elapsed_secs(&self) -> u64 {
        self.last_activity.elapsed().as_secs()
    }

    fn query_phys_perf(&self) -> Option<(u32, u64)> {
        use windows::Win32::System::IO::DeviceIoControl;
        let h = self.phys_handle.as_ref()?;
        // DISK_PERFORMANCE layout:
        //   0..8   BytesRead
        //   8..16  BytesWritten
        //   16..24 ReadTime
        //   24..32 WriteTime
        //   32..40 IdleTime
        //   40..44 ReadCount
        //   44..48 WriteCount
        //   48..52 QueueDepth
        let mut buf = [0u8; 128];
        let mut returned = 0u32;
        unsafe {
            DeviceIoControl(
                h.0,
                IOCTL_DISK_PERFORMANCE,
                None,
                0,
                Some(buf.as_mut_ptr() as *mut _),
                buf.len() as u32,
                Some(&mut returned),
                None,
            )
        }
        .ok()?;
        if returned < 52 {
            return None;
        }
        let reads = u32::from_le_bytes(buf[40..44].try_into().unwrap()) as u64;
        let writes = u32::from_le_bytes(buf[44..48].try_into().unwrap()) as u64;
        let qdepth = u32::from_le_bytes(buf[48..52].try_into().unwrap());
        Some((qdepth, reads + writes))
    }

    /// Call after completing our own `FSCTL_MOVE_FILE` chunk so our own I/O does not reset cooldown.
    fn acknowledge_own_io(&mut self, state: &ServiceStateShared) {
        if let Some((_, ops)) = self.query_phys_perf() {
            self.last_phys_ops = ops;
        }
        let ring = state.shared_ring.read();
        if let Some(tel) = ring.get_driver_telemetry() {
            self.last_ext_seq = tel.external_disk_io_seq;
        }
    }

    /// Returns `Ok(())` iff this physical HDD has been quiet for at least `cooldown_secs`.
    fn is_hdd_quiet(
        &mut self,
        state: &ServiceStateShared,
        cooldown_secs: u64,
    ) -> Result<(), &'static str> {
        let now = Instant::now();
        let cooldown_ms = cooldown_secs.saturating_mul(1_000);
        let vid = self.volume_id as usize;

        // 1. Per-volume I/O timestamp (isolated from other HDDs).
        if vid < 26 {
            let vol_ts = state.last_volume_io_ms[vid].load(std::sync::atomic::Ordering::Relaxed);
            if vol_ts > 0 {
                let now_mono = crate::orchestrator::monotonic_ms();
                if now_mono.saturating_sub(vol_ts) < cooldown_ms {
                    self.last_activity = now;
                    return Err("Volume I/O cooldown active");
                }
            }
            // 2. Service's own HDD prefetch/read activity.
            if state.hdd_prefetch_locks[vid].try_lock().is_none() {
                self.last_activity = now;
                return Err("Nova Cache prefetch active on HDD");
            }
        }

        // 3. Exact per-physical-drive activity across all OS/external/partition I/O.
        if let Some((qdepth, ops)) = self.query_phys_perf() {
            if qdepth > 0 {
                self.last_phys_ops = ops;
                self.last_activity = now;
                return Err("Physical HDD queue busy");
            }
            if ops != self.last_phys_ops {
                self.last_phys_ops = ops;
                self.last_activity = now;
                return Err("Physical HDD activity detected");
            }
        } else {
            // 4. Fallback to global minifilter counter only when physical handle is unavailable.
            let ring = state.shared_ring.read();
            let tel = ring.get_driver_telemetry();
            drop(ring);

            if let Some(t) = tel {
                if t.external_disk_io_seq != self.last_ext_seq {
                    self.last_ext_seq = t.external_disk_io_seq;
                    self.last_activity = now;
                    return Err("External HDD I/O detected by minifilter");
                }
                if self.perf_freq > 0 && t.last_external_io_tick > 0 {
                    let mut cur_qpc = 0i64;
                    extern "system" {
                        fn QueryPerformanceCounter(lp_performance_count: *mut i64) -> i32;
                    }
                    let _ = unsafe { QueryPerformanceCounter(&mut cur_qpc) };
                    if cur_qpc > 0 && (cur_qpc as u64) > t.last_external_io_tick {
                        let age_secs =
                            (cur_qpc as u64 - t.last_external_io_tick) as f64 / self.perf_freq as f64;
                        if age_secs < cooldown_secs as f64 {
                            return Err("Minifilter cooldown active");
                        }
                    }
                }
            }
        }

        if !check_quiet_window(now.duration_since(self.last_activity).as_millis() as u64, cooldown_secs) {
            return Err("Waiting for idle cooldown");
        }
        Ok(())
    }

    /// Checks only *external* (non-defrag) I/O while defrag is issuing its own
    /// synchronous metadata IOCTLs (`FSCTL_GET_VOLUME_BITMAP`, `FSCTL_ENUM_USN_DATA`,
    /// `OpenFileById`, `FSCTL_GET_RETRIEVAL_POINTERS`).
    fn is_external_io_quiet(
        &mut self,
        state: &ServiceStateShared,
        cooldown_secs: u64,
    ) -> Result<(), &'static str> {
        let now = Instant::now();
        let cooldown_ms = cooldown_secs.saturating_mul(1_000);
        let vid = self.volume_id as usize;

        if vid < 26 {
            let vol_ts = state.last_volume_io_ms[vid].load(std::sync::atomic::Ordering::Relaxed);
            if vol_ts > 0 {
                let now_mono = crate::orchestrator::monotonic_ms();
                if now_mono.saturating_sub(vol_ts) < cooldown_ms {
                    self.last_activity = now;
                    return Err("Volume I/O cooldown active");
                }
            }
            if state.hdd_prefetch_locks[vid].try_lock().is_none() {
                self.last_activity = now;
                return Err("Nova Cache prefetch active on HDD");
            }
        }

        if let Some((qdepth, _ops)) = self.query_phys_perf() {
            if qdepth > 0 {
                self.last_activity = now;
                return Err("Physical HDD queue busy");
            }
        } else {
            let ring = state.shared_ring.read();
            let tel = ring.get_driver_telemetry();
            drop(ring);

            if let Some(t) = tel {
                if t.external_disk_io_seq != self.last_ext_seq {
                    self.last_ext_seq = t.external_disk_io_seq;
                    self.last_activity = now;
                    return Err("External HDD I/O detected by minifilter");
                }
                if self.perf_freq > 0 && t.last_external_io_tick > 0 {
                    let mut cur_qpc = 0i64;
                    extern "system" {
                        fn QueryPerformanceCounter(lp_performance_count: *mut i64) -> i32;
                    }
                    let _ = unsafe { QueryPerformanceCounter(&mut cur_qpc) };
                    if cur_qpc > 0 && (cur_qpc as u64) > t.last_external_io_tick {
                        let age_secs =
                            (cur_qpc as u64 - t.last_external_io_tick) as f64 / self.perf_freq as f64;
                        if age_secs < cooldown_secs as f64 {
                            return Err("Minifilter cooldown active");
                        }
                    }
                }
            }
        }

        Ok(())
    }
}

/// Pure helper returning `true` iff continuous silence has lasted >= `cooldown_secs`.
#[inline]
pub fn check_quiet_window(elapsed_since_activity_ms: u64, cooldown_secs: u64) -> bool {
    elapsed_since_activity_ms >= cooldown_secs.saturating_mul(1_000)
}

#[cfg(not(windows))]
struct HddIdleDetector;

#[cfg(windows)]
fn set_handle_very_low_io_priority(handle: windows::Win32::Foundation::HANDLE) {
    use windows::Win32::Storage::FileSystem::{
        FileIoPriorityHintInfo, SetFileInformationByHandle, FILE_IO_PRIORITY_HINT_INFO,
        PRIORITY_HINT,
    };
    let hint = FILE_IO_PRIORITY_HINT_INFO {
        PriorityHint: PRIORITY_HINT(0), // IoPriorityHintVeryLow
    };
    unsafe {
        let _ = SetFileInformationByHandle(
            handle,
            FileIoPriorityHintInfo,
            &hint as *const _ as *const _,
            std::mem::size_of::<FILE_IO_PRIORITY_HINT_INFO>() as u32,
        );
    }
}

#[cfg(windows)]
fn open_volume_rw(letter: char) -> Result<OwnedHandle, String> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    let path: Vec<u16> = format!("\\\\.\\{}:\0", letter.to_ascii_uppercase())
        .encode_utf16()
        .collect();
    let h = unsafe {
        CreateFileW(
            PCWSTR(path.as_ptr()),
            GENERIC_READ.0 | GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
    }
    .map_err(|e| format!("open_volume_rw({}:) failed: {}", letter, e))?;
    if h.is_invalid() || h == INVALID_HANDLE_VALUE {
        return Err(format!("open_volume_rw({}:) returned invalid handle", letter));
    }
    set_handle_very_low_io_priority(h);
    Ok(OwnedHandle(h))
}

#[cfg(windows)]
fn open_file_by_id_attrs(
    vol_handle: windows::Win32::Foundation::HANDLE,
    file_id: u64,
) -> Option<(OwnedHandle, bool, u64, u64)> {
    use windows::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows::Win32::Storage::FileSystem::{
        FileIdType, GetFileInformationByHandle, OpenFileById, BY_HANDLE_FILE_INFORMATION,
        FILE_ATTRIBUTE_COMPRESSED, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_ENCRYPTED,
        FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SPARSE_FILE,
        FILE_ATTRIBUTE_SYSTEM, FILE_FLAGS_AND_ATTRIBUTES, FILE_ID_DESCRIPTOR,
        FILE_ID_DESCRIPTOR_0, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE,
    };
    if (file_id & 0x0000_FFFF_FFFF_FFFF) < 32 {
        return None;
    }
    let desc = FILE_ID_DESCRIPTOR {
        dwSize: std::mem::size_of::<FILE_ID_DESCRIPTOR>() as u32,
        Type: FileIdType,
        Anonymous: FILE_ID_DESCRIPTOR_0 {
            FileId: file_id as i64,
        },
    };
    // SYNCHRONIZE = 0x0010_0000
    let h = unsafe {
        OpenFileById(
            vol_handle,
            &desc,
            FILE_READ_ATTRIBUTES.0 | 0x0010_0000,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            FILE_FLAGS_AND_ATTRIBUTES(0),
        )
    }
    .ok()?;
    if h.is_invalid() || h == INVALID_HANDLE_VALUE {
        return None;
    }
    let guard = OwnedHandle(h);
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(guard.0, &mut info) }.is_err() {
        return None;
    }
    let attrs = info.dwFileAttributes;
    let skip_mask = FILE_ATTRIBUTE_DIRECTORY.0
        | FILE_ATTRIBUTE_REPARSE_POINT.0
        | FILE_ATTRIBUTE_ENCRYPTED.0
        | FILE_ATTRIBUTE_OFFLINE.0
        | FILE_ATTRIBUTE_SYSTEM.0;
    if (attrs & skip_mask) != 0 {
        return None;
    }
    let size = ((info.nFileSizeHigh as u64) << 32) | (info.nFileSizeLow as u64);
    if size < 65_536 {
        return None;
    }
    let last_write_ft = ((info.ftLastWriteTime.dwHighDateTime as u64) << 32)
        | (info.ftLastWriteTime.dwLowDateTime as u64);
    let is_comp_or_sparse =
        (attrs & (FILE_ATTRIBUTE_COMPRESSED.0 | FILE_ATTRIBUTE_SPARSE_FILE.0)) != 0;
    set_handle_very_low_io_priority(guard.0);
    Some((guard, is_comp_or_sparse, size, last_write_ft))
}

#[cfg(windows)]
fn query_smart_temperature_celsius(disk_num: u32) -> Option<i32> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::Win32::System::IO::DeviceIoControl;

    let path: Vec<u16> = format!("\\\\.\\PhysicalDrive{}\0", disk_num)
        .encode_utf16()
        .collect();
    let h = unsafe {
        CreateFileW(
            PCWSTR(path.as_ptr()),
            GENERIC_READ.0 | GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
    }
    .ok()?;
    if h.is_invalid() || h == INVALID_HANDLE_VALUE {
        return None;
    }
    let _guard = OwnedHandle(h);

    // SENDCMDINPARAMS (32-byte header + 1-byte buffer)
    let mut in_buf = [0u8; 33];
    in_buf[0..4].copy_from_slice(&512u32.to_le_bytes()); // cBufferSize
    in_buf[4] = 0xD0; // bFeaturesReg = READ_ATTRIBUTES
    in_buf[5] = 1; // bSectorCountReg
    in_buf[6] = 1; // bSectorNumberReg
    in_buf[7] = 0x4F; // bCylLowReg = SMART_CYL_LOW
    in_buf[8] = 0xC2; // bCylHighReg = SMART_CYL_HI
    in_buf[9] = 0xA0; // bDriveHeadReg
    in_buf[10] = 0xB0; // bCommandReg = SMART_CMD
    in_buf[11] = disk_num as u8;

    let mut out_buf = [0u8; 16 + 512];
    let mut returned = 0u32;
    unsafe {
        DeviceIoControl(
            _guard.0,
            SMART_RCV_DRIVE_DATA,
            Some(in_buf.as_ptr() as *const _),
            in_buf.len() as u32,
            Some(out_buf.as_mut_ptr() as *mut _),
            out_buf.len() as u32,
            Some(&mut returned),
            None,
        )
    }
    .ok()?;
    parse_smart_temperature_celsius(&out_buf[..returned as usize])
}

#[cfg(windows)]
fn enum_mft_candidate_batch(
    vol_handle: windows::Win32::Foundation::HANDLE,
    next_frn: &mut u64,
    limit: usize,
) -> (Vec<u64>, bool) {
    use windows::Win32::System::IO::DeviceIoControl;

    #[repr(C)]
    struct MftEnumDataV0 {
        start_file_reference_number: u64,
        low_usn: i64,
        high_usn: i64,
    }

    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut eof = false;

    for _ in 0..32 {
        if out.len() >= limit {
            break;
        }
        let input = MftEnumDataV0 {
            start_file_reference_number: *next_frn,
            low_usn: 0,
            high_usn: i64::MAX,
        };
        let mut returned = 0u32;
        let res = unsafe {
            DeviceIoControl(
                vol_handle,
                FSCTL_ENUM_USN_DATA,
                Some(&input as *const _ as *const _),
                std::mem::size_of::<MftEnumDataV0>() as u32,
                Some(buf.as_mut_ptr() as *mut _),
                buf.len() as u32,
                Some(&mut returned),
                None,
            )
        };
        match res {
            Ok(()) => {
                if returned < 8 {
                    eof = true;
                    break;
                }
                let prev = *next_frn;
                if let Some(nxt) =
                    parse_mft_enum_v2_buffer(&buf[..returned as usize], &mut out, limit)
                {
                    if nxt == prev && returned == 8 {
                        eof = true;
                        break;
                    }
                    *next_frn = nxt;
                } else {
                    eof = true;
                    break;
                }
            }
            Err(e) if e.code().0 == 0x8007_0026u32 as i32 => {
                // ERROR_HANDLE_EOF
                eof = true;
                break;
            }
            Err(e) => {
                warn!(
                    "FSCTL_ENUM_USN_DATA failed (next_frn={}, err=0x{:08x})",
                    *next_frn,
                    e.code().0 as u32
                );
                break;
            }
        }
    }

    (out, eof)
}

#[cfg(windows)]
fn query_file_extents(file_handle: windows::Win32::Foundation::HANDLE) -> Option<Vec<ExtentRun>> {
    use windows::Win32::System::IO::DeviceIoControl;
    let start_vcn = 0i64;
    let mut buf_size = 64 * 1024usize;
    let mut out = Vec::new();
    let mut cur_vcn = start_vcn;

    for _ in 0..16 {
        let mut buf = vec![0u8; buf_size];
        let mut returned = 0u32;
        let res = unsafe {
            DeviceIoControl(
                file_handle,
                FSCTL_GET_RETRIEVAL_POINTERS,
                Some(&cur_vcn as *const _ as *const _),
                std::mem::size_of::<i64>() as u32,
                Some(buf.as_mut_ptr() as *mut _),
                buf.len() as u32,
                Some(&mut returned),
                None,
            )
        };
        let chunk = parse_retrieval_pointers(&buf[..returned as usize]);
        let last_end = chunk.last().map(|e| e.vcn + e.len_clusters);
        out.extend(chunk);

        match res {
            Ok(()) => return Some(out),
            Err(e) if e.code().0 == 0x8007_00EAu32 as i32 => {
                // ERROR_MORE_DATA
                if let Some(next) = last_end {
                    cur_vcn = next as i64;
                    buf_size = (buf_size * 2).min(4 * 1024 * 1024);
                    continue;
                }
                return None;
            }
            Err(_) => return None,
        }
    }
    Some(out)
}

#[cfg(windows)]
fn query_volume_free_map(
    vol_handle: windows::Win32::Foundation::HANDLE,
    total_clusters: u64,
    reserved_ranges: &[(u64, u64)],
    min_run_clusters: u64,
) -> Option<FreeSpaceMap> {
    use windows::Win32::System::IO::DeviceIoControl;
    let full_bitmap_bytes = ((total_clusters + 7) / 8) as usize;
    let alloc_bytes = 16 + full_bitmap_bytes.min(BITMAP_WINDOW_BYTES).max(64);
    let mut buf = vec![0u8; alloc_bytes];
    let mut acc = BitmapRunAccumulator::new(reserved_ranges, min_run_clusters);
    let mut start_lcn = 0i64;
    let mut got_any = false;

    for _ in 0..MAX_BITMAP_WINDOWS {
        if (start_lcn as u64) >= total_clusters {
            break;
        }
        let mut returned = 0u32;
        let res = unsafe {
            DeviceIoControl(
                vol_handle,
                FSCTL_GET_VOLUME_BITMAP,
                Some(&start_lcn as *const _ as *const _),
                std::mem::size_of::<i64>() as u32,
                Some(buf.as_mut_ptr() as *mut _),
                buf.len() as u32,
                Some(&mut returned),
                None,
            )
        };
        let is_more = match res {
            Ok(()) => false,
            Err(e) if e.code().0 == 0x8007_00EAu32 as i32 => true,
            Err(_) => break,
        };
        if returned < 16 {
            break;
        }
        let out_start_lcn = i64::from_le_bytes(buf[0..8].try_into().unwrap()).max(0) as u64;
        let remaining_bits = i64::from_le_bytes(buf[8..16].try_into().unwrap()).max(0) as u64;
        let payload_end = (returned as usize).min(buf.len());
        let bitmap = &buf[16..payload_end];
        let bits_delivered = remaining_bits.min((bitmap.len() as u64).saturating_mul(8));
        if bits_delivered == 0 {
            break;
        }
        acc.push_chunk(out_start_lcn, bits_delivered, bitmap);
        got_any = true;

        if !is_more {
            break;
        }
        let next_lcn = out_start_lcn.saturating_add(bits_delivered);
        if next_lcn <= (start_lcn as u64) {
            break;
        }
        start_lcn = next_lcn as i64;
    }

    if !got_any {
        return None;
    }
    Some(acc.finish())
}

#[cfg(windows)]
fn execute_move_chunk(
    vol_handle: windows::Win32::Foundation::HANDLE,
    file_handle: windows::Win32::Foundation::HANDLE,
    chunk: &MoveChunk,
) -> Result<(), u32> {
    use windows::Win32::System::Ioctl::MOVE_FILE_DATA;
    use windows::Win32::System::IO::DeviceIoControl;

    let move_data = MOVE_FILE_DATA {
        FileHandle: file_handle,
        StartingVcn: chunk.start_vcn as i64,
        StartingLcn: chunk.target_lcn as i64,
        ClusterCount: chunk.cluster_count,
    };
    let mut returned = 0u32;
    unsafe {
        DeviceIoControl(
            vol_handle,
            FSCTL_MOVE_FILE,
            Some(&move_data as *const _ as *const _),
            std::mem::size_of::<MOVE_FILE_DATA>() as u32,
            None,
            0,
            Some(&mut returned),
            None,
        )
    }
    .map_err(|e| e.code().0 as u32)
}

#[cfg(windows)]
fn current_local_hour() -> u8 {
    use windows::Win32::System::SystemInformation::GetLocalTime;
    let st = unsafe { GetLocalTime() };
    (st.wHour as u8).min(23)
}

#[cfg(not(windows))]
fn current_local_hour() -> u8 {
    12
}

fn volume_id_from_letter(letter: char) -> u32 {
    let ch = letter.to_ascii_uppercase();
    if ch.is_ascii_uppercase() {
        (ch as u8 - b'A') as u32
    } else {
        0
    }
}

fn parse_drive_letter(s: &str) -> Option<char> {
    s.chars()
        .find(|c| c.is_ascii_alphabetic())
        .map(|c| c.to_ascii_uppercase())
}

fn file_has_dirty_blocks(state: &ServiceStateShared, volume_id: u32, file_id: u64) -> bool {
    // Never race an active write-back flush batch writing to HDD.
    if !state.flushing_dirty_blocks.is_empty() {
        return true;
    }
    let dirty_map = state.dirty_blocks.lock();
    if dirty_map.is_empty() {
        return false;
    }
    // Check inverted file_blocks index first (O(K))
    if let Some(blk_set) = state.file_blocks.get(&(volume_id, file_id)) {
        let guard = blk_set.lock();
        for &bid in guard.iter() {
            if dirty_map.contains_key(&bid) {
                return true;
            }
        }
    }
    // Conservative fallback: match DirtyBlock metadata directly
    dirty_map
        .values()
        .any(|d| d.volume_id == volume_id && d.file_object == file_id as usize)
}

struct VolumeScanState {
    next_mft_frn: u64,
    mft_eof_at: Option<Instant>,
    clean_cache: HashMap<u64, (u64, u64)>, // file_id -> (last_write_ft, checked_unix_secs)
    pending_candidates: std::collections::VecDeque<u64>,
    chunk_ctrl: AdaptiveChunkController,
}

impl VolumeScanState {
    fn new(base_chunk_mb: u32) -> Self {
        Self {
            next_mft_frn: 0,
            mft_eof_at: None,
            clean_cache: HashMap::new(),
            pending_candidates: std::collections::VecDeque::new(),
            chunk_ctrl: AdaptiveChunkController::new(base_chunk_mb),
        }
    }

    fn drain_pending(&mut self, max: usize) -> Vec<u64> {
        let take = self.pending_candidates.len().min(max);
        self.pending_candidates.drain(..take).collect()
    }

    fn save_remaining(&mut self, remaining: impl IntoIterator<Item = u64>) {
        let mut next = std::collections::VecDeque::new();
        for fid in remaining {
            if next.len() >= MAX_CANDIDATES_PER_PASS {
                break;
            }
            next.push_back(fid);
        }
        self.pending_candidates = next;
    }

    fn is_clean_cached(&self, file_id: u64, now_unix: u64) -> bool {
        self.clean_cache
            .get(&file_id)
            .is_some_and(|&(_, ts)| now_unix.saturating_sub(ts) < CLEAN_CACHE_TTL_SECS)
    }

    fn mark_clean(&mut self, file_id: u64, last_write_ft: u64, now_unix: u64) {
        if self.clean_cache.len() >= CLEAN_CACHE_MAX_ENTRIES {
            let cutoff = now_unix.saturating_sub(CLEAN_CACHE_TTL_SECS);
            self.clean_cache.retain(|_, &mut (_, ts)| ts >= cutoff);
            if self.clean_cache.len() >= CLEAN_CACHE_MAX_ENTRIES {
                if let Some(oldest_k) = self
                    .clean_cache
                    .iter()
                    .min_by_key(|(_, &(_, ts))| ts)
                    .map(|(&k, _)| k)
                {
                    self.clean_cache.remove(&oldest_k);
                }
            }
        }
        self.clean_cache.insert(file_id, (last_write_ft, now_unix));
    }
}

fn collect_candidate_file_ids(
    state: &ServiceStateShared,
    volume_id: u32,
    scan_state: &VolumeScanState,
    now_unix: u64,
) -> Vec<u64> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut push_fid = |fid: u64| -> bool {
        if (fid & 0x0000_FFFF_FFFF_FFFF) < 32 || !seen.insert(fid) {
            return false;
        }
        let recently_written = state.recent_write_files.contains_key(&(volume_id, fid));
        if !recently_written && scan_state.is_clean_cached(fid, now_unix) {
            return false;
        }
        out.push(fid);
        out.len() >= MAX_CANDIDATES_PER_PASS
    };

    // 1. Files with real HDD misses (highest speedup payoff)
    let mut hot_miss: Vec<(u64, u32)> = state
        .file_access_profiles
        .iter()
        .filter(|e| e.key().0 == volume_id && e.value().hdd_misses > 0)
        .map(|e| (e.key().1, e.value().hdd_misses))
        .collect();
    hot_miss.sort_unstable_by(|a, b| b.1.cmp(&a.1));
    for (fid, _) in hot_miss.into_iter().take(128) {
        if push_fid(fid) {
            return out;
        }
    }

    // 2. Files written during this session (highest chance of torrent/write fragmentation)
    for entry in state.written_files_session.iter() {
        let (vid, fid) = *entry.key();
        if vid == volume_id && push_fid(fid) {
            return out;
        }
    }

    // 3. Files currently tracked in L1/L2 inverted index
    for entry in state.file_blocks.iter() {
        let (vid, fid) = *entry.key();
        if vid == volume_id && push_fid(fid) {
            return out;
        }
    }
    out
}

fn update_status(state: &ServiceStateShared, f: impl FnOnce(&mut DefragStatusSnapshot)) {
    let mut guard = state.defrag_status.write();
    f(&mut guard);
}

/// Spawns the opt-in background smart HDD defragmentation worker thread.
pub fn start_hdd_defrag_worker(
    rx: crossbeam::channel::Receiver<DefragCommand>,
    shutdown_rx: crossbeam::channel::Receiver<()>,
    state: Arc<ServiceStateShared>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("nova-hdd-defrag".to_string())
        .spawn(move || {
            crate::orchestrator::set_thread_background_priority();
            info!("Smart HDD defragmentation worker started");

            let start_instant = Instant::now();
            let mut vss_guard = VssServiceGuard::new();
            let mut vss_sm = VssPauseStateMachine::new();
            let mut windefrag_guard = WinDefragTaskGuard::load();
            let persisted = load_defrag_stats_from(DEFRAG_STATS_PATH);
            let mut budget = DailyBudget::from_persisted(
                persisted.budget_window_start_secs,
                persisted.budget_moved_bytes,
            );
            let mut vol_stats: HashMap<char, (u64, u64, u64)> = persisted
                .volumes
                .iter()
                .filter_map(|(k, v)| {
                    parse_drive_letter(k).map(|ch| {
                        (ch, (v.files_optimized, v.fragments_reduced, v.bytes_moved))
                    })
                })
                .collect();
            {
                let moved_mb = budget.moved_mb();
                update_status(&state, |s| {
                    s.total_files_optimized = persisted.total_files_optimized;
                    s.total_fragments_reduced = persisted.total_fragments_reduced;
                    s.colocation_groups_packed = persisted.colocation_groups_packed;
                    s.daily_moved_mb = moved_mb;
                });
            }
            let mut idle_detectors: HashMap<char, HddIdleDetector> = HashMap::new();
            let mut scan_states: HashMap<char, VolumeScanState> = HashMap::new();
            let mut last_scan = Instant::now() - Duration::from_secs(SCAN_INTERVAL_IDLE_SECS);
            let mut force_scan = false;
            let mut fast_rescan = false;

            loop {
                let now_ms = start_instant.elapsed().as_millis() as u64;
                let cfg = state.config.read().defrag.clone();

                windefrag_guard.sync(cfg.enabled && cfg.disable_windows_scheduled_defrag);
                if cfg.enabled {
                    windefrag_guard.maybe_trim_fixed_ssds();
                }

                if !cfg.enabled {
                    if vss_sm.on_defrag_idle() {
                        vss_guard.resume();
                    }
                    let max_pause_secs = (cfg.max_vss_pause_hours as u64) * 3600;
                    update_status(&state, |s| {
                        s.enabled = false;
                        s.phase = DefragPhase::Disabled;
                        s.active_volume = None;
                        s.vss_paused = false;
                        s.vss_paused_secs = 0;
                        s.vss_max_pause_secs = max_pause_secs;
                        s.vss_grace_remaining_secs = 0;
                        s.windows_defrag_disabled = windefrag_guard.is_disabled_by_nova();
                        s.daily_moved_mb = budget.moved_mb();
                        s.daily_budget_mb = (cfg.daily_move_budget_gb as u64) * 1024;
                    });
                } else {
                    let vss_st = vss_sm.status(now_ms);
                    update_status(&state, |s| {
                        s.enabled = true;
                        s.vss_paused = vss_guard.is_paused();
                        s.vss_paused_secs = vss_st.paused_ms / 1_000;
                        s.vss_max_pause_secs = (cfg.max_vss_pause_hours as u64) * 3600;
                        s.vss_grace_remaining_secs = vss_st.grace_remaining_ms / 1_000;
                        s.windows_defrag_disabled = windefrag_guard.is_disabled_by_nova();
                        s.daily_moved_mb = budget.moved_mb();
                        s.daily_budget_mb = (cfg.daily_move_budget_gb as u64) * 1024;
                    });

                    // Poll persistent idle detectors every tick so last_activity stays fresh
                    // between scans and ages cleanly past cooldown_secs during silence.
                    #[cfg(windows)]
                    for det in idle_detectors.values_mut() {
                        let _ = det.is_hdd_quiet(&state, cfg.idle_cooldown_secs);
                    }

                    let scan_interval = if fast_rescan {
                        SCAN_INTERVAL_ACTIVE_SECS
                    } else {
                        SCAN_INTERVAL_IDLE_SECS
                    };
                    let should_scan = force_scan
                        || last_scan.elapsed() >= Duration::from_secs(scan_interval);
                    if should_scan {
                        force_scan = false;
                        last_scan = Instant::now();
                        fast_rescan = run_defrag_pass(
                            &state,
                            &cfg,
                            start_instant,
                            &shutdown_rx,
                            &rx,
                            &mut vss_guard,
                            &mut vss_sm,
                            &mut budget,
                            &mut vol_stats,
                            &mut idle_detectors,
                            &mut scan_states,
                        );
                    }
                }

                crossbeam::select! {
                    recv(shutdown_rx) -> _ => break,
                    recv(rx) -> msg => match msg {
                        Ok(DefragCommand::ConfigUpdated) => {
                            last_scan = Instant::now() - Duration::from_secs(SCAN_INTERVAL_IDLE_SECS);
                        }
                        Ok(DefragCommand::TriggerScan) => {
                            force_scan = true;
                        }
                        Err(_) => break,
                    },
                    default(Duration::from_secs(5)) => {}
                }
            }

            // Explicit VSS restore before exiting worker thread (Drop also guarantees this).
            if budget.moved_bytes() > 0 || !vol_stats.is_empty() {
                let (tf, tfr, cp) = {
                    let s = state.defrag_status.read();
                    (
                        s.total_files_optimized,
                        s.total_fragments_reduced,
                        s.colocation_groups_packed,
                    )
                };
                save_defrag_stats_to(DEFRAG_STATS_PATH, &mut budget, &vol_stats, tf, tfr, cp);
            }
            if vss_sm.on_defrag_idle() {
                vss_guard.resume();
            }
            vss_guard.resume();
            info!("Smart HDD defragmentation worker exiting (VSS state verified)");
        })
        .expect("Failed to spawn HDD defrag worker thread")
}

#[allow(clippy::too_many_arguments)]
fn run_defrag_pass(
    state: &Arc<ServiceStateShared>,
    cfg: &DefragConfig,
    start_instant: Instant,
    shutdown_rx: &crossbeam::channel::Receiver<()>,
    cmd_rx: &crossbeam::channel::Receiver<DefragCommand>,
    vss_guard: &mut VssServiceGuard,
    vss_sm: &mut VssPauseStateMachine,
    budget: &mut DailyBudget,
    vol_stats: &mut HashMap<char, (u64, u64, u64)>,
    idle_detectors: &mut HashMap<char, HddIdleDetector>,
    scan_states: &mut HashMap<char, VolumeScanState>,
) -> bool {
    let local_hour = current_local_hour();
    if is_in_quiet_hours(local_hour, cfg.quiet_hours_start, cfg.quiet_hours_end) {
        if vss_sm.on_defrag_idle() {
            vss_guard.resume();
        }
        update_status(state, |s| {
            s.phase = DefragPhase::QuietHours;
            s.active_volume = None;
            s.last_yield_reason = Some("Quiet hours active".to_string());
        });
        return false;
    }

    if !budget.can_move(cfg.daily_move_budget_gb) {
        if vss_sm.on_defrag_idle() {
            vss_guard.resume();
        }
        update_status(state, |s| {
            s.phase = DefragPhase::BudgetReached;
            s.active_volume = None;
            s.last_yield_reason = Some("Daily move budget reached".to_string());
        });
        return false;
    }

    // Enumerate target cached volumes
    let target_letters: Vec<char> = {
        let conf = state.config.read();
        let filter: HashSet<char> = cfg
            .volumes
            .iter()
            .filter_map(|v| parse_drive_letter(v))
            .collect();
        conf.volumes
            .iter()
            .filter(|v| v.enabled)
            .filter_map(|v| parse_drive_letter(&v.volume))
            .filter(|ch| filter.is_empty() || filter.contains(ch))
            .collect()
    };

    #[cfg(not(windows))]
    {
        let _ = (target_letters, start_instant, shutdown_rx, cmd_rx, vss_guard, vss_sm, budget, vol_stats, idle_detectors, scan_states);
        update_status(state, |s| s.phase = DefragPhase::Idle);
        return false;
    }

    #[cfg(windows)]
    {
        let mut probed_infos = Vec::with_capacity(target_letters.len());
        let mut eligible_targets = Vec::new();

        update_status(state, |s| s.phase = DefragPhase::Scanning);

        for ch in target_letters {
            let (fo, fr, bm) = vol_stats.get(&ch).copied().unwrap_or((0, 0, 0));
            let probe = match probe_volume_media(ch) {
                Ok(p) => p,
                Err(e) => {
                    probed_infos.push(VolumeDefragInfo {
                        volume: format!("{}:", ch),
                        eligible: false,
                        block_reason: Some(format!("Probe failed: {}", e)),
                        files_optimized: fo,
                        fragments_reduced: fr,
                        bytes_moved: bm,
                        ..VolumeDefragInfo::default()
                    });
                    continue;
                }
            };
            if let Some(det) = idle_detectors.get_mut(&ch) {
                det.acknowledge_own_io(state);
            }

            let media_elig = classify_hdd_media(probe.incurs_seek_penalty, probe.trim_enabled);
            let free_pct = if probe.total_clusters > 0 {
                (probe.free_clusters as f64 / probe.total_clusters as f64 * 100.0) as f32
            } else {
                0.0
            };

            let block_reason = if !probe.is_ntfs {
                Some("Non-NTFS volume (NTFS $LogFile required for crash-safe defrag)".to_string())
            } else {
                match media_elig {
                    MediaDefragEligibility::BlockedNotHdd => {
                        Some("SSD / non-rotational drive (defrag disabled)".to_string())
                    }
                    MediaDefragEligibility::BlockedSmr => {
                        Some("SMR HDD suspected (TRIM reported on HDD — blocked for safety)".to_string())
                    }
                    MediaDefragEligibility::BlockedUnknownMedia => {
                        Some("Unable to verify HDD media type".to_string())
                    }
                    MediaDefragEligibility::EligibleCmrHdd => {
                        if probe.existing_vss_snapshots > 0 && !cfg.allow_with_existing_snapshots {
                            Some(format!(
                                "{} active VSS snapshot(s) present (prevents volsnap CoW bloat)",
                                probe.existing_vss_snapshots
                            ))
                        } else if free_pct < 3.0 {
                            Some(format!("Low free space ({:.1}% < 3%)", free_pct))
                        } else if let Some(temp) = probe.temperature_c {
                            if temp >= cfg.max_hdd_temp_c as i32 {
                                Some(format!("HDD temperature {}°C >= {}°C limit", temp, cfg.max_hdd_temp_c))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    }
                }
            };

            let eligible = block_reason.is_none();
            probed_infos.push(VolumeDefragInfo {
                volume: format!("{}:", ch),
                eligible,
                block_reason,
                is_ntfs: probe.is_ntfs,
                is_hdd: probe.incurs_seek_penalty == Some(true),
                is_smr_suspected: media_elig == MediaDefragEligibility::BlockedSmr,
                existing_vss_snapshots: probe.existing_vss_snapshots,
                temperature_c: probe.temperature_c,
                cluster_size_bytes: probe.bytes_per_cluster,
                free_pct,
                files_optimized: fo,
                fragments_reduced: fr,
                bytes_moved: bm,
            });

            if eligible {
                eligible_targets.push((ch, probe));
            }
        }

        update_status(state, |s| {
            s.volumes = probed_infos;
        });

        if eligible_targets.is_empty() {
            if vss_sm.on_defrag_idle() {
                vss_guard.resume();
            }
            update_status(state, |s| {
                s.phase = DefragPhase::Idle;
                s.active_volume = None;
            });
            return false;
        }

        let mut moved_any = false;
        let mut any_yielded_busy = false;
        let mut wants_fast_rescan = false;

        for (ch, probe) in eligible_targets {
            if !shutdown_rx.is_empty() || !cmd_rx.is_empty() {
                break;
            }
            if !budget.can_move(cfg.daily_move_budget_gb) {
                break;
            }
            if let Some(temp) = probe.temperature_c {
                if temp >= cfg.max_hdd_temp_c as i32 {
                    update_status(state, |s| {
                        s.phase = DefragPhase::ThermalPause;
                        s.last_yield_reason = Some(format!("HDD {}: {}°C", ch, temp));
                    });
                    continue;
                }
            }

            let vol_id = volume_id_from_letter(ch);
            let det_was_new = !idle_detectors.contains_key(&ch);
            let idle_det = idle_detectors
                .entry(ch)
                .or_insert_with(|| HddIdleDetector::open(vol_id, probe.physical_drive_num, state));
            if let Err(reason) = idle_det.is_hdd_quiet(state, cfg.idle_cooldown_secs) {
                any_yielded_busy = true;
                if det_was_new {
                    wants_fast_rescan = true;
                }
                update_status(state, |s| {
                    s.phase = DefragPhase::YieldedBusy;
                    s.active_volume = Some(format!("{}:", ch));
                    s.last_yield_reason = Some(reason.to_string());
                });
                continue;
            }

            let vol_scan = scan_states
                .entry(ch)
                .or_insert_with(|| VolumeScanState::new(cfg.chunk_size_mb));
            vol_scan.chunk_ctrl.set_base_mb(cfg.chunk_size_mb);

            let Ok(vol_handle) = open_volume_rw(ch) else {
                continue;
            };
            let layout = ZoneLayout::new(
                probe.total_clusters,
                probe.mft_zone_start,
                probe.mft_zone_end,
            );
            let reserved = layout.reserved_ranges();
            let align = safe_alignment_clusters(probe.bytes_per_cluster);
            let Some(mut free_map) =
                query_volume_free_map(vol_handle.0, probe.total_clusters, &reserved, align)
            else {
                continue;
            };
            idle_det.acknowledge_own_io(state);

            let now_ms = crate::orchestrator::monotonic_ms();
            let now_unix = unix_secs_now();

            // Helper closure for VSS pause check before moving clusters.
            let ensure_vss_allowed = |vss_guard: &mut VssServiceGuard,
                                          vss_sm: &mut VssPauseStateMachine|
             -> bool {
                if !cfg.pause_vss_during_defrag {
                    return true;
                }
                let decision = vss_sm.on_defrag_wants_work(
                    start_instant.elapsed().as_millis() as u64,
                    (cfg.max_vss_pause_hours as u64) * 3600 * 1_000,
                    (cfg.vss_resume_window_mins as u64) * 60 * 1_000,
                );
                match decision {
                    VssDecision::AllowWork { should_pause_vss } => {
                        if should_pause_vss {
                            if let Err(e) = vss_guard.pause() {
                                warn!("Could not pause VSS service (proceeding cautiously): {}", e);
                            }
                        }
                        true
                    }
                    VssDecision::WaitForGrace {
                        remaining_ms,
                        should_resume_vss,
                    } => {
                        if should_resume_vss {
                            vss_guard.resume();
                        }
                        update_status(state, |s| {
                            s.phase = DefragPhase::VssGraceWindow;
                            s.vss_paused = false;
                            s.vss_grace_remaining_secs = remaining_ms / 1_000;
                            s.last_yield_reason = Some(
                                "24h VSS pause cap reached — allowing scheduled shadow copies"
                                    .to_string(),
                            );
                        });
                        false
                    }
                }
            };

            let mut vol_files_moved = 0u64;
            let mut vol_frags_reduced = 0u64;
            let mut vol_bytes_moved = 0u64;
            let mut vol_yielded = false;
            let mut colocation_fids = HashSet::new();

            // Phase 1: Trace-driven cold-start co-location groups (just-in-time planning)
            if cfg.enable_colocation {
                for group in state.launch_replay.snapshot_volume_burst_file_ids(vol_id) {
                    if !shutdown_rx.is_empty() || !cmd_rx.is_empty() || !budget.can_move(cfg.daily_move_budget_gb) {
                        vol_yielded = true;
                        break;
                    }
                    let mut profiles = Vec::new();
                    for fid in group {
                        if file_has_dirty_blocks(state, vol_id, fid)
                            || state.is_file_recently_written(
                                vol_id,
                                fid,
                                now_ms,
                                RECENT_WRITE_SUPPRESS_SECS * 1_000,
                            )
                        {
                            continue;
                        }
                        let Some((fh, is_cs, _size, _mtime)) = open_file_by_id_attrs(vol_handle.0, fid)
                        else {
                            continue;
                        };
                        let Some(exts) = query_file_extents(fh.0) else {
                            continue;
                        };
                        let tot: u64 = exts.iter().map(|e| e.len_clusters).sum();
                        let hdd_misses = state
                            .file_access_profiles
                            .get(&(vol_id, fid))
                            .map(|p| p.hdd_misses)
                            .unwrap_or(0);
                        profiles.push(FileFragmentProfile {
                            file_id: fid,
                            volume_id: vol_id,
                            bytes_per_cluster: probe.bytes_per_cluster,
                            total_clusters: tot,
                            extents: exts,
                            heat: FileHeatClass::LaunchBurst,
                            is_compressed_or_sparse: is_cs,
                            hdd_misses,
                        });
                    }
                    let eff_chunk_mb = vol_scan
                        .chunk_ctrl
                        .effective_chunk_mb(idle_det.quiet_elapsed_secs());
                    let planned = plan_colocation_pack_detailed(
                        &profiles,
                        &mut free_map,
                        &layout,
                        cfg,
                        eff_chunk_mb,
                    );
                    if planned.chunks.is_empty() {
                        continue;
                    }
                    for p in &profiles {
                        colocation_fids.insert(p.file_id);
                    }
                    if !ensure_vss_allowed(vss_guard, vss_sm) {
                        return false;
                    }

                    let mut open_handles: HashMap<u64, OwnedHandle> = HashMap::new();
                    let mut moved_chunks_per_file: HashMap<u64, usize> = HashMap::new();
                    let mut batch_bytes = 0u64;
                    let mut yielded = false;
                    let mut chunk_failed = false;

                    update_status(state, |s| {
                        s.phase = DefragPhase::Defragmenting;
                        s.active_volume = Some(format!("{}:", ch));
                        s.vss_paused = vss_guard.is_paused();
                    });

                    for chunk in &planned.chunks {
                        if !shutdown_rx.is_empty() || !cmd_rx.is_empty() || !budget.can_move(cfg.daily_move_budget_gb) {
                            yielded = true;
                            break;
                        }
                        if let Err(reason) = idle_det.is_hdd_quiet(state, cfg.idle_cooldown_secs) {
                            vol_scan.chunk_ctrl.record_yield();
                            update_status(state, |s| {
                                s.phase = DefragPhase::YieldedBusy;
                                s.last_yield_reason = Some(reason.to_string());
                            });
                            yielded = true;
                            break;
                        }
                        if !ensure_vss_allowed(vss_guard, vss_sm) {
                            return false;
                        }

                        let fh = if let Some(h) = open_handles.get(&chunk.file_id) {
                            h.0
                        } else if let Some((h, _, _, _)) =
                            open_file_by_id_attrs(vol_handle.0, chunk.file_id)
                        {
                            let raw = h.0;
                            open_handles.insert(chunk.file_id, h);
                            raw
                        } else {
                            chunk_failed = true;
                            continue;
                        };

                        let t0 = Instant::now();
                        match execute_move_chunk(vol_handle.0, fh, chunk) {
                            Ok(()) => {
                                vol_scan
                                    .chunk_ctrl
                                    .record_chunk_latency(t0.elapsed().as_secs_f64() * 1_000.0);
                                let bytes = (chunk.cluster_count as u64)
                                    .saturating_mul(probe.bytes_per_cluster as u64);
                                batch_bytes += bytes;
                                budget.record_moved(bytes);
                                *moved_chunks_per_file.entry(chunk.file_id).or_insert(0) += 1;
                                moved_any = true;
                                idle_det.acknowledge_own_io(state);
                            }
                            Err(code) => {
                                debug!(
                                    "FSCTL_MOVE_FILE skipped (coloc vol {}:, file {}, vcn {}, err 0x{:08x})",
                                    ch, chunk.file_id, chunk.start_vcn, code
                                );
                                idle_det.acknowledge_own_io(state);
                                chunk_failed = true;
                                break;
                            }
                        }
                    }

                    if !yielded && !chunk_failed {
                        for &(lcn, len) in &planned.moved_source_extents {
                            free_map.mark_freed_filtered(lcn, len, &reserved);
                        }
                    }

                    if batch_bytes > 0 {
                        let entry = vol_stats.entry(ch).or_insert((0, 0, 0));
                        let f_count =
                            count_completed_colocation_files(&planned.chunks, &moved_chunks_per_file);
                        let frags = if !yielded && !chunk_failed {
                            planned.est_fragments_reduced
                        } else {
                            0
                        };
                        entry.0 += f_count;
                        entry.1 += frags;
                        entry.2 += batch_bytes;
                        vol_files_moved += f_count;
                        vol_frags_reduced += frags;
                        vol_bytes_moved += batch_bytes;
                        update_status(state, |s| {
                            s.total_files_optimized += f_count;
                            if !yielded && !chunk_failed {
                                s.total_fragments_reduced += frags;
                                s.colocation_groups_packed += 1;
                            }
                            s.daily_moved_mb = budget.moved_mb();
                            if let Some(vi) =
                                s.volumes.iter_mut().find(|v| v.volume == format!("{}:", ch))
                            {
                                vi.files_optimized = entry.0;
                                vi.fragments_reduced = entry.1;
                                vi.bytes_moved = entry.2;
                            }
                        });
                    }

                    if yielded {
                        vol_yielded = true;
                        break;
                    }
                }
            }

            if vol_yielded {
                continue;
            }

            // Phase 2: Candidate discovery (pending yield -> hot HDD misses -> session writes -> cached -> incremental MFT)
            let mut candidate_ids = vol_scan.drain_pending(MAX_CANDIDATES_PER_PASS);
            let mut seen: HashSet<u64> = candidate_ids.iter().copied().collect();
            for fid in collect_candidate_file_ids(state, vol_id, vol_scan, now_unix) {
                if candidate_ids.len() >= MAX_CANDIDATES_PER_PASS {
                    break;
                }
                if seen.insert(fid) {
                    candidate_ids.push(fid);
                }
            }
            let mut mft_eof_just_hit = false;
            if candidate_ids.len() < MAX_CANDIDATES_PER_PASS {
                let mft_ready = match vol_scan.mft_eof_at {
                    None => true,
                    Some(t) if t.elapsed() >= Duration::from_secs(MFT_FULL_RESCAN_COOLDOWN_SECS) => {
                        vol_scan.next_mft_frn = 0;
                        vol_scan.mft_eof_at = None;
                        true
                    }
                    Some(_) => false,
                };
                if mft_ready {
                    let rem = MAX_CANDIDATES_PER_PASS - candidate_ids.len();
                    let (batch, eof) =
                        enum_mft_candidate_batch(vol_handle.0, &mut vol_scan.next_mft_frn, rem);
                    idle_det.acknowledge_own_io(state);
                    if eof {
                        vol_scan.mft_eof_at = Some(Instant::now());
                        mft_eof_just_hit = true;
                    } else {
                        wants_fast_rescan = true;
                    }
                    for fid in batch {
                        let recently_written =
                            state.recent_write_files.contains_key(&(vol_id, fid));
                        if (recently_written || !vol_scan.is_clean_cached(fid, now_unix))
                            && seen.insert(fid)
                        {
                            candidate_ids.push(fid);
                        }
                    }
                }
            }

            let mut scored = Vec::new();
            let mut probe_count = 0usize;
            let mut cand_iter = candidate_ids.into_iter();
            while let Some(fid) = cand_iter.next() {
                if !shutdown_rx.is_empty() || !cmd_rx.is_empty() {
                    vol_scan.save_remaining(std::iter::once(fid).chain(cand_iter));
                    vol_yielded = true;
                    break;
                }
                if probe_count > 0 && (probe_count % 64) == 0 {
                    if let Err(reason) = idle_det.is_external_io_quiet(state, cfg.idle_cooldown_secs) {
                        any_yielded_busy = true;
                        update_status(state, |s| {
                            s.phase = DefragPhase::YieldedBusy;
                            s.last_yield_reason = Some(reason.to_string());
                        });
                        vol_scan.save_remaining(std::iter::once(fid).chain(cand_iter));
                        vol_yielded = true;
                        break;
                    }
                }
                probe_count += 1;

                if colocation_fids.contains(&fid)
                    || file_has_dirty_blocks(state, vol_id, fid)
                    || state.is_file_recently_written(
                        vol_id,
                        fid,
                        now_ms,
                        RECENT_WRITE_SUPPRESS_SECS * 1_000,
                    )
                {
                    continue;
                }
                let Some((fh, is_cs, file_size, last_write_ft)) =
                    open_file_by_id_attrs(vol_handle.0, fid)
                else {
                    continue;
                };
                if let Some(&(cached_ft, cached_ts)) = vol_scan.clean_cache.get(&fid) {
                    if cached_ft == last_write_ft
                        && now_unix.saturating_sub(cached_ts) < CLEAN_CACHE_TTL_SECS
                    {
                        continue;
                    }
                }
                let Some(exts) = query_file_extents(fh.0) else {
                    continue;
                };
                let tot: u64 = exts.iter().map(|e| e.len_clusters).sum();
                let access = state.file_access_profiles.get(&(vol_id, fid)).map(|p| *p);
                let tel = match access {
                    Some(p) => FileHeatTelemetry {
                        file_size_bytes: file_size,
                        hdd_misses: p.hdd_misses,
                        read_hits: p.read_hits,
                        seq_reads: p.seq_reads,
                        rand_reads: p.rand_reads,
                        io_class_code: p.last_io_class,
                        is_in_launch_burst: false,
                    },
                    None => FileHeatTelemetry {
                        file_size_bytes: file_size,
                        ..FileHeatTelemetry::default()
                    },
                };
                let heat = classify_file_heat(&tel);
                let profile = FileFragmentProfile {
                    file_id: fid,
                    volume_id: vol_id,
                    bytes_per_cluster: probe.bytes_per_cluster,
                    total_clusters: tot,
                    extents: exts,
                    heat,
                    is_compressed_or_sparse: is_cs,
                    hdd_misses: tel.hdd_misses,
                };
                if let Some(sc) = score_candidate(&profile, &layout, cfg) {
                    scored.push((sc, profile, last_write_ft));
                } else {
                    vol_scan.mark_clean(fid, last_write_ft, now_unix);
                }
            }

            if vol_yielded {
                continue;
            }
            idle_det.acknowledge_own_io(state);

            scored.sort_by(|a, b| {
                b.0.priority
                    .partial_cmp(&a.0.priority)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            let scored_count = scored.len();

            // Phase 3: Just-in-time per-file planning, execution & FreeSpaceMap reclamation
            for (_sc, profile, last_write_ft) in scored.into_iter().take(16) {
                if !shutdown_rx.is_empty()
                    || !cmd_rx.is_empty()
                    || !budget.can_move(cfg.daily_move_budget_gb)
                {
                    break;
                }
                if file_has_dirty_blocks(state, vol_id, profile.file_id)
                    || state.is_file_recently_written(
                        vol_id,
                        profile.file_id,
                        crate::orchestrator::monotonic_ms(),
                        RECENT_WRITE_SUPPRESS_SECS * 1_000,
                    )
                {
                    continue;
                }

                let eff_chunk_mb = vol_scan
                    .chunk_ctrl
                    .effective_chunk_mb(idle_det.quiet_elapsed_secs());
                let planned = plan_file_defrag_detailed(
                    &profile,
                    &mut free_map,
                    &layout,
                    cfg,
                    eff_chunk_mb,
                );
                if planned.chunks.is_empty() {
                    continue;
                }
                if !ensure_vss_allowed(vss_guard, vss_sm) {
                    return false;
                }

                let Some((fh_guard, _, _, _)) = open_file_by_id_attrs(vol_handle.0, profile.file_id)
                else {
                    continue;
                };
                let mut batch_bytes = 0u64;
                let mut yielded = false;
                let mut chunk_failed = false;

                update_status(state, |s| {
                    s.phase = DefragPhase::Defragmenting;
                    s.active_volume = Some(format!("{}:", ch));
                    s.vss_paused = vss_guard.is_paused();
                });

                for chunk in &planned.chunks {
                    if !shutdown_rx.is_empty()
                        || !cmd_rx.is_empty()
                        || !budget.can_move(cfg.daily_move_budget_gb)
                    {
                        yielded = true;
                        break;
                    }
                    if let Err(reason) = idle_det.is_hdd_quiet(state, cfg.idle_cooldown_secs) {
                        vol_scan.chunk_ctrl.record_yield();
                        update_status(state, |s| {
                            s.phase = DefragPhase::YieldedBusy;
                            s.last_yield_reason = Some(reason.to_string());
                        });
                        yielded = true;
                        break;
                    }
                    if !ensure_vss_allowed(vss_guard, vss_sm) {
                        return false;
                    }

                    let t0 = Instant::now();
                    match execute_move_chunk(vol_handle.0, fh_guard.0, chunk) {
                        Ok(()) => {
                            vol_scan
                                .chunk_ctrl
                                .record_chunk_latency(t0.elapsed().as_secs_f64() * 1_000.0);
                            let bytes = (chunk.cluster_count as u64)
                                .saturating_mul(probe.bytes_per_cluster as u64);
                            batch_bytes += bytes;
                            budget.record_moved(bytes);
                            moved_any = true;
                            idle_det.acknowledge_own_io(state);
                        }
                        Err(code) => {
                            debug!(
                                "FSCTL_MOVE_FILE skipped (vol {}:, file {}, vcn {}, err 0x{:08x})",
                                ch, chunk.file_id, chunk.start_vcn, code
                            );
                            idle_det.acknowledge_own_io(state);
                            chunk_failed = true;
                            break;
                        }
                    }
                }

                if !yielded && !chunk_failed {
                    for &(lcn, len) in &planned.moved_source_extents {
                        free_map.mark_freed_filtered(lcn, len, &reserved);
                    }
                    vol_scan.mark_clean(profile.file_id, last_write_ft, now_unix);
                }

                if batch_bytes > 0 {
                    let entry = vol_stats.entry(ch).or_insert((0, 0, 0));
                    let f_count = count_completed_single_file(yielded, chunk_failed);
                    let frags = if !yielded && !chunk_failed {
                        planned.est_fragments_reduced
                    } else {
                        0
                    };
                    entry.0 += f_count;
                    entry.1 += frags;
                    entry.2 += batch_bytes;
                    vol_files_moved += f_count;
                    vol_frags_reduced += frags;
                    vol_bytes_moved += batch_bytes;
                    update_status(state, |s| {
                        s.total_files_optimized += f_count;
                        if !yielded && !chunk_failed {
                            s.total_fragments_reduced += frags;
                        }
                        s.daily_moved_mb = budget.moved_mb();
                        if let Some(vi) =
                            s.volumes.iter_mut().find(|v| v.volume == format!("{}:", ch))
                        {
                            vi.files_optimized = entry.0;
                            vi.fragments_reduced = entry.1;
                            vi.bytes_moved = entry.2;
                        }
                    });
                }

                if yielded {
                    break;
                }
            }

            if vol_bytes_moved > 0 {
                let eff_mb = vol_scan
                    .chunk_ctrl
                    .effective_chunk_mb(idle_det.quiet_elapsed_secs());
                info!(
                    "HDD defrag pass on {}:: files={}, frags_reduced={}, moved_mb={}, chunk_mb={}, ewma_ms={:.1}, probed={}, candidates={}",
                    ch,
                    vol_files_moved,
                    vol_frags_reduced,
                    vol_bytes_moved / (1024 * 1024),
                    eff_mb,
                    vol_scan.chunk_ctrl.ewma_ms(),
                    probe_count,
                    scored_count
                );
            } else if scored_count > 0 || mft_eof_just_hit {
                info!(
                    "HDD defrag scan on {}:: probed={}, candidates={}, mft_eof={}, next_frn={}",
                    ch, probe_count, scored_count, mft_eof_just_hit, vol_scan.next_mft_frn
                );
            } else if probe_count > 0 {
                debug!(
                    "HDD defrag scan on {}:: probed={}, candidates=0, next_frn={}",
                    ch, probe_count, vol_scan.next_mft_frn
                );
            }
        }

        if !moved_any {
            if vss_sm.on_defrag_idle() {
                vss_guard.resume();
            }
            update_status(state, |s| {
                if !any_yielded_busy
                    && (s.phase == DefragPhase::Scanning || s.phase == DefragPhase::Defragmenting)
                {
                    s.phase = DefragPhase::Idle;
                    s.last_yield_reason = None;
                }
                s.vss_paused = vss_guard.is_paused();
                s.active_volume = None;
            });
        } else {
            let vss_st = vss_sm.status(start_instant.elapsed().as_millis() as u64);
            let (tf, tfr, cp) = {
                let mut s = state.defrag_status.write();
                s.vss_paused = vss_guard.is_paused();
                s.vss_paused_secs = vss_st.paused_ms / 1_000;
                s.vss_max_pause_secs = (cfg.max_vss_pause_hours as u64) * 3600;
                s.vss_grace_remaining_secs = vss_st.grace_remaining_ms / 1_000;
                (
                    s.total_files_optimized,
                    s.total_fragments_reduced,
                    s.colocation_groups_packed,
                )
            };
            save_defrag_stats_to(DEFRAG_STATS_PATH, budget, vol_stats, tf, tfr, cp);
        }

        wants_fast_rescan
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_hdd_blocks_ssd_and_smr() {
        assert_eq!(
            classify_hdd_media(Some(true), Some(false)),
            MediaDefragEligibility::EligibleCmrHdd
        );
        assert_eq!(
            classify_hdd_media(Some(true), None),
            MediaDefragEligibility::EligibleCmrHdd
        );
        assert_eq!(
            classify_hdd_media(Some(true), Some(true)),
            MediaDefragEligibility::BlockedSmr
        );
        assert_eq!(
            classify_hdd_media(Some(false), Some(true)),
            MediaDefragEligibility::BlockedNotHdd
        );
        assert_eq!(
            classify_hdd_media(None, None),
            MediaDefragEligibility::BlockedUnknownMedia
        );
    }

    #[test]
    fn parses_volsnap_multi_sz_snapshot_names() {
        // Two UTF-16LE strings separated by NUL, terminated by double NUL
        let s1: Vec<u16> = "\\Device\\HarddiskVolumeShadowCopy1\0".encode_utf16().collect();
        let s2: Vec<u16> = "\\Device\\HarddiskVolumeShadowCopy2\0\0".encode_utf16().collect();
        let mut payload = Vec::new();
        for u in s1.into_iter().chain(s2) {
            payload.extend_from_slice(&u.to_le_bytes());
        }
        let mut buf = (payload.len() as u32).to_le_bytes().to_vec();
        buf.extend_from_slice(&payload);
        assert_eq!(parse_volsnap_multi_sz(&buf), 2);

        // Empty list
        let empty = [0u8, 0, 0, 0, 0, 0];
        assert_eq!(parse_volsnap_multi_sz(&empty), 0);
    }

    #[test]
    fn parses_retrieval_pointers_and_sparse_hole() {
        let mut buf = vec![0u8; 16 + 2 * 16];
        buf[0..4].copy_from_slice(&2u32.to_le_bytes()); // ExtentCount = 2
        buf[8..16].copy_from_slice(&0i64.to_le_bytes()); // StartingVcn = 0
        // Extent 0: VCN 0..100 -> LCN 500
        buf[16..24].copy_from_slice(&100i64.to_le_bytes());
        buf[24..32].copy_from_slice(&500i64.to_le_bytes());
        // Extent 1: VCN 100..250 -> sparse hole (-1)
        buf[32..40].copy_from_slice(&250i64.to_le_bytes());
        buf[40..48].copy_from_slice(&(-1i64).to_le_bytes());

        let exts = parse_retrieval_pointers(&buf);
        assert_eq!(exts.len(), 2);
        assert_eq!(exts[0], ExtentRun { vcn: 0, lcn: Some(500), len_clusters: 100 });
        assert_eq!(exts[1], ExtentRun { vcn: 100, lcn: None, len_clusters: 150 });
    }

    #[test]
    fn parses_storage_temperature_descriptor() {
        let mut buf = vec![0u8; 24 + 16];
        buf[12..14].copy_from_slice(&1u16.to_le_bytes()); // InfoCount = 1
        buf[26..28].copy_from_slice(&38i16.to_le_bytes()); // 38°C
        assert_eq!(parse_temperature_celsius(&buf), Some(38));

        buf[26..28].copy_from_slice(&(-5i16).to_le_bytes()); // invalid
        assert_eq!(parse_temperature_celsius(&buf), None);
    }

    #[test]
    fn parses_smart_temperature_attr_194_and_190() {
        let mut buf = vec![0u8; 16 + 512];
        // Slot 0: attribute 190 (airflow) = 41°C
        buf[16 + 2] = 190;
        buf[16 + 2 + 5] = 41;
        assert_eq!(parse_smart_temperature_celsius(&buf), Some(41));

        // Slot 1: attribute 194 (HDD temperature) = 43°C -> preferred over 190
        buf[16 + 2 + 12] = 194;
        buf[16 + 2 + 12 + 5] = 43;
        assert_eq!(parse_smart_temperature_celsius(&buf), Some(43));

        // Too-short buffer returns None
        assert_eq!(parse_smart_temperature_celsius(&[0u8; 32]), None);
    }

    #[test]
    fn vss_pause_cap_matches_24h_constant() {
        assert_eq!(nova_cache_core::defrag_planner::HARD_MAX_VSS_PAUSE_MS, 86_400_000);
    }

    #[test]
    fn parses_mft_enum_v2_buffer_and_filters_dirs_and_special_attrs() {
        // Header next_frn = 500, followed by 3 USN_RECORD_V2 entries (64 bytes each):
        //   0: regular file FRN 100 (attrs = 0x20 ARCHIVE) -> KEEP
        //   1: directory FRN 101 (attrs = 0x10 DIRECTORY) -> SKIP
        //   2: compressed file FRN 102 (attrs = 0x820) -> SKIP
        let mut buf = Vec::new();
        buf.extend_from_slice(&500u64.to_le_bytes());

        let push_rec = |b: &mut Vec<u8>, frn: u64, attrs: u32| {
            let mut r = vec![0u8; 64];
            r[0..4].copy_from_slice(&64u32.to_le_bytes()); // RecordLength
            r[4..6].copy_from_slice(&2u16.to_le_bytes()); // MajorVersion = 2
            r[8..16].copy_from_slice(&frn.to_le_bytes()); // FileReferenceNumber
            r[52..56].copy_from_slice(&attrs.to_le_bytes()); // FileAttributes
            b.extend_from_slice(&r);
        };
        push_rec(&mut buf, 100, 0x0020);
        push_rec(&mut buf, 101, 0x0010);
        push_rec(&mut buf, 102, 0x0820);

        let mut ids = Vec::new();
        let next = parse_mft_enum_v2_buffer(&buf, &mut ids, 16);
        assert_eq!(next, Some(500));
        assert_eq!(ids, vec![100]);
    }

    #[test]
    fn quiet_window_requires_full_cooldown_and_resets_on_activity() {
        assert!(!check_quiet_window(0, 12));
        assert!(!check_quiet_window(11_999, 12));
        assert!(check_quiet_window(12_000, 12));
        assert!(check_quiet_window(60_000, 12));
        // Activity resets elapsed back to 0
        assert!(!check_quiet_window(500, 12));
    }

    #[test]
    fn test_defrag_stats_persistence_roundtrip_and_budget_roll() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "nova_defrag_stats_test_{}_{}",
            std::process::id(),
            unix_secs_now()
        ));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let path = tmp_dir.join("defrag_stats.json");
        let path_str = path.to_string_lossy().to_string();

        let now = unix_secs_now();
        let mut budget = DailyBudget::from_persisted(now, 128 * 1024 * 1024);
        let mut vol_stats = HashMap::new();
        vol_stats.insert('E', (3u64, 11u64, 128 * 1024 * 1024));
        save_defrag_stats_to(&path_str, &mut budget, &vol_stats, 3, 11, 1);

        let loaded = load_defrag_stats_from(&path_str);
        assert_eq!(loaded.total_files_optimized, 3);
        assert_eq!(loaded.total_fragments_reduced, 11);
        assert_eq!(loaded.colocation_groups_packed, 1);
        assert_eq!(loaded.budget_moved_bytes, 128 * 1024 * 1024);
        let e = loaded.volumes.get("E:").expect("missing E: stats");
        assert_eq!(e.files_optimized, 3);
        assert_eq!(e.fragments_reduced, 11);
        assert_eq!(e.bytes_moved, 128 * 1024 * 1024);

        // Stale window (>24h old) rolls budget back to 0
        let mut rolled =
            DailyBudget::from_persisted(now.saturating_sub(25 * 3600), 128 * 1024 * 1024);
        assert_eq!(rolled.moved_bytes(), 0);
        assert!(rolled.can_move(1));

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_volume_scan_state_preserves_pending_candidates_on_yield() {
        let mut st = VolumeScanState::new(2);
        st.save_remaining((0..(MAX_CANDIDATES_PER_PASS + 25) as u64).map(|i| i + 100));
        let first = st.drain_pending(10);
        assert_eq!(first, (100u64..110u64).collect::<Vec<_>>());
        let rest = st.drain_pending(MAX_CANDIDATES_PER_PASS * 2);
        assert_eq!(rest.len(), MAX_CANDIDATES_PER_PASS - 10);
        assert_eq!(rest.first(), Some(&110));
        assert_eq!(rest.last(), Some(&(100 + MAX_CANDIDATES_PER_PASS as u64 - 1)));
    }

    #[test]
    fn test_completed_file_accounting_excludes_interrupted_files() {
        let chunks = vec![
            MoveChunk {
                file_id: 1,
                start_vcn: 0,
                target_lcn: 10,
                cluster_count: 4,
            },
            MoveChunk {
                file_id: 1,
                start_vcn: 4,
                target_lcn: 14,
                cluster_count: 4,
            },
            MoveChunk {
                file_id: 2,
                start_vcn: 0,
                target_lcn: 20,
                cluster_count: 4,
            },
            MoveChunk {
                file_id: 2,
                start_vcn: 4,
                target_lcn: 24,
                cluster_count: 4,
            },
        ];

        // Full colocation completion counts both files
        let mut moved = HashMap::new();
        moved.insert(1, 2);
        moved.insert(2, 2);
        assert_eq!(count_completed_colocation_files(&chunks, &moved), 2);

        // Mid-file yield/failure counts file 1 only, not interrupted file 2
        moved.insert(2, 1);
        assert_eq!(count_completed_colocation_files(&chunks, &moved), 1);

        // Nothing completed counts 0
        assert_eq!(count_completed_colocation_files(&chunks, &HashMap::new()), 0);
        assert_eq!(count_completed_colocation_files(&[], &moved), 0);

        // Single-file pass counts 1 only when neither yielded nor failed
        assert_eq!(count_completed_single_file(false, false), 1);
        assert_eq!(count_completed_single_file(true, false), 0);
        assert_eq!(count_completed_single_file(false, true), 0);
        assert_eq!(count_completed_single_file(true, true), 0);
    }
}
