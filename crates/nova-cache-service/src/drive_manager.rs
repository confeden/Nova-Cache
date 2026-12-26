//! Smart drive inspection and optimal NTFS 64 KB formatter for L2 cache targets
//! (USB flash drives, SATA SSDs, and M.2 NVMe SSDs).
//!
//! Safety guarantees:
//! - Always refuses to format the system drive (`C:` / `%SystemDrive%`), any drive containing
//!   `\Windows`, or any volume currently enabled for caching.
//! - Requires explicit `confirm == true` before formatting.
//! - Recommends Read-Cache / Write-Through for removable USB drives (safe to unplug anytime)
//!   and Crash-Safe Journaled caching for fixed SATA/NVMe SSDs.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    NvmeSsd,
    SataSsd,
    UsbFlash,
    Hdd,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WritePolicyRecommendation {
    ReadCacheWriteThrough,
    CrashSafeJournaled,
    NotRecommended,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriveProfile {
    pub letter: char,
    pub label: String,
    pub fs_type: String,
    pub cluster_size_bytes: u32,
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub bus_type: String,
    pub removable: bool,
    pub incurs_seek_penalty: Option<bool>,
    pub media_kind: MediaKind,
    pub recommended_fs: String,
    pub recommended_cluster_bytes: u32,
    pub recommended_l2_gb: u64,
    pub recommended_policy: WritePolicyRecommendation,
    pub is_optimal: bool,
    pub can_format_safely: bool,
    pub format_block_reason: Option<String>,
}

fn system_drive_letter() -> char {
    std::env::var("SystemDrive")
        .ok()
        .and_then(|s| s.chars().next())
        .map(|c| c.to_ascii_uppercase())
        .unwrap_or('C')
}

fn check_format_safety(letter: char, active_cached_volumes: &[char]) -> (bool, Option<String>) {
    let ch = letter.to_ascii_uppercase();
    if !ch.is_ascii_uppercase() {
        return (false, Some("Invalid drive letter".to_string()));
    }
    if ch == 'C' || ch == system_drive_letter() {
        return (false, Some("Refused: system drive cannot be formatted".to_string()));
    }
    if Path::new(&format!("{}:\\Windows", ch)).exists() {
        return (
            false,
            Some("Refused: drive contains a Windows installation".to_string()),
        );
    }
    if active_cached_volumes
        .iter()
        .any(|v| v.to_ascii_uppercase() == ch)
    {
        return (
            false,
            Some(format!("Refused: volume {}:\\ is actively cached", ch)),
        );
    }
    (true, None)
}

#[cfg(windows)]
fn query_bus_and_seek_penalty(letter: char) -> (u32, bool, Option<bool>) {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::Win32::System::IO::DeviceIoControl;
    use windows::Win32::System::Ioctl::{
        PropertyStandardQuery, StorageDeviceProperty, StorageDeviceSeekPenaltyProperty,
        DEVICE_SEEK_PENALTY_DESCRIPTOR, IOCTL_STORAGE_QUERY_PROPERTY,
        STORAGE_DEVICE_DESCRIPTOR, STORAGE_PROPERTY_QUERY,
    };

    let path = format!("\\\\.\\{}:\0", letter);
    let wide: Vec<u16> = path.encode_utf16().collect();
    let handle = match unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
    } {
        Ok(h) if !h.is_invalid() && h != INVALID_HANDLE_VALUE => h,
        _ => return (0, false, None),
    };

    let mut bus_type: u32 = 0;
    let mut removable = false;
    let mut seek_penalty: Option<bool> = None;

    // 1. StorageDeviceProperty -> BusType & RemovableMedia
    let query_dev = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceProperty,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0],
    };
    let mut dev_buf = [0u8; 512];
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            Some(&query_dev as *const _ as *const _),
            std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            Some(dev_buf.as_mut_ptr() as *mut _),
            dev_buf.len() as u32,
            Some(&mut returned),
            None,
        )
    };
    if ok.is_ok() && returned as usize >= std::mem::size_of::<STORAGE_DEVICE_DESCRIPTOR>() {
        let desc = unsafe { &*(dev_buf.as_ptr() as *const STORAGE_DEVICE_DESCRIPTOR) };
        bus_type = desc.BusType.0 as u32;
        removable = desc.RemovableMedia.as_bool();
    }

    // 2. StorageDeviceSeekPenaltyProperty -> IncursSeekPenalty
    let query_seek = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceSeekPenaltyProperty,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0],
    };
    let mut seek_desc = DEVICE_SEEK_PENALTY_DESCRIPTOR::default();
    returned = 0;
    let ok_seek = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            Some(&query_seek as *const _ as *const _),
            std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            Some(&mut seek_desc as *mut _ as *mut _),
            std::mem::size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>() as u32,
            Some(&mut returned),
            None,
        )
    };
    if ok_seek.is_ok()
        && returned as usize >= std::mem::size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>()
    {
        seek_penalty = Some(seek_desc.IncursSeekPenalty.as_bool());
    }

    unsafe {
        let _ = CloseHandle(handle);
    }
    (bus_type, removable, seek_penalty)
}

#[cfg(not(windows))]
fn query_bus_and_seek_penalty(_letter: char) -> (u32, bool, Option<bool>) {
    (0, false, None)
}

fn bus_type_name(bus_type: u32) -> String {
    match bus_type {
        1 => "SCSI".into(),
        2 => "ATAPI".into(),
        3 => "ATA".into(),
        7 => "USB".into(),
        8 => "RAID".into(),
        10 => "SAS".into(),
        11 => "SATA".into(),
        12 => "SD".into(),
        13 => "MMC".into(),
        17 => "NVMe".into(),
        0 => "Unknown".into(),
        other => format!("Bus{}", other),
    }
}

pub fn inspect_drive(letter: char, active_cached_volumes: &[char]) -> Result<DriveProfile> {
    let ch = letter.to_ascii_uppercase();
    if !ch.is_ascii_uppercase() {
        bail!("Invalid drive letter '{}'", letter);
    }

    let (can_format_safely, format_block_reason) = check_format_safety(ch, active_cached_volumes);

    #[cfg(windows)]
    {
        use windows::core::PCWSTR;
        use windows::Win32::Storage::FileSystem::{
            GetDiskFreeSpaceExW, GetDiskFreeSpaceW, GetDriveTypeW, GetVolumeInformationW,
        };

        let root = format!("{}:\\\0", ch);
        let root_w: Vec<u16> = root.encode_utf16().collect();
        let drive_type = unsafe { GetDriveTypeW(PCWSTR(root_w.as_ptr())) };
        // DRIVE_REMOVABLE == 2
        let win_removable = drive_type == 2;

        let mut label_buf = [0u16; 261];
        let mut fs_buf = [0u16; 64];
        let vol_ok = unsafe {
            GetVolumeInformationW(
                PCWSTR(root_w.as_ptr()),
                Some(&mut label_buf),
                None,
                None,
                None,
                Some(&mut fs_buf),
            )
            .is_ok()
        };

        let label = if vol_ok {
            let n = label_buf.iter().position(|&c| c == 0).unwrap_or(0);
            String::from_utf16_lossy(&label_buf[..n])
        } else {
            String::new()
        };
        let fs_type = if vol_ok {
            let n = fs_buf.iter().position(|&c| c == 0).unwrap_or(0);
            String::from_utf16_lossy(&fs_buf[..n])
        } else {
            String::new()
        };

        let mut sectors_per_cluster = 0u32;
        let mut bytes_per_sector = 0u32;
        let mut _free_clusters = 0u32;
        let mut _total_clusters = 0u32;
        let cluster_size_bytes = if unsafe {
            GetDiskFreeSpaceW(
                PCWSTR(root_w.as_ptr()),
                Some(&mut sectors_per_cluster),
                Some(&mut bytes_per_sector),
                Some(&mut _free_clusters),
                Some(&mut _total_clusters),
            )
            .is_ok()
        } {
            sectors_per_cluster.saturating_mul(bytes_per_sector)
        } else {
            0
        };

        let mut free_avail = 0u64;
        let mut total_bytes = 0u64;
        let mut _total_free = 0u64;
        let _ = unsafe {
            GetDiskFreeSpaceExW(
                PCWSTR(root_w.as_ptr()),
                Some(&mut free_avail),
                Some(&mut total_bytes),
                Some(&mut _total_free),
            )
        };

        let (bus_type_raw, dev_removable, seek_penalty) = query_bus_and_seek_penalty(ch);
        let removable = win_removable || dev_removable || bus_type_raw == 7;

        let media_kind = if bus_type_raw == 7 || win_removable {
            MediaKind::UsbFlash
        } else if bus_type_raw == 17 {
            MediaKind::NvmeSsd
        } else if seek_penalty == Some(false) {
            MediaKind::SataSsd
        } else if seek_penalty == Some(true) {
            MediaKind::Hdd
        } else {
            MediaKind::Unknown
        };

        let recommended_policy = match media_kind {
            MediaKind::UsbFlash => WritePolicyRecommendation::ReadCacheWriteThrough,
            MediaKind::NvmeSsd | MediaKind::SataSsd => WritePolicyRecommendation::CrashSafeJournaled,
            MediaKind::Hdd => WritePolicyRecommendation::NotRecommended,
            MediaKind::Unknown => {
                if removable {
                    WritePolicyRecommendation::ReadCacheWriteThrough
                } else {
                    WritePolicyRecommendation::CrashSafeJournaled
                }
            }
        };

        let recommended_l2_gb = ((total_bytes / (1024 * 1024 * 1024)) as f64 * 0.80)
            .floor()
            .max(if total_bytes >= 1024 * 1024 * 1024 {
                1.0
            } else {
                0.0
            }) as u64;

        let is_optimal = fs_type.eq_ignore_ascii_case("NTFS") && cluster_size_bytes == 65_536;

        return Ok(DriveProfile {
            letter: ch,
            label,
            fs_type,
            cluster_size_bytes,
            total_bytes,
            free_bytes: free_avail,
            bus_type: bus_type_name(bus_type_raw),
            removable,
            incurs_seek_penalty: seek_penalty,
            media_kind,
            recommended_fs: "NTFS".to_string(),
            recommended_cluster_bytes: 65_536,
            recommended_l2_gb,
            recommended_policy,
            is_optimal,
            can_format_safely,
            format_block_reason,
        });
    }

    #[cfg(not(windows))]
    {
        Ok(DriveProfile {
            letter: ch,
            label: String::new(),
            fs_type: String::new(),
            cluster_size_bytes: 0,
            total_bytes: 0,
            free_bytes: 0,
            bus_type: "Unknown".into(),
            removable: false,
            incurs_seek_penalty: None,
            media_kind: MediaKind::Unknown,
            recommended_fs: "NTFS".to_string(),
            recommended_cluster_bytes: 65_536,
            recommended_l2_gb: 0,
            recommended_policy: WritePolicyRecommendation::NotRecommended,
            is_optimal: false,
            can_format_safely,
            format_block_reason,
        })
    }
}

fn sanitize_label(raw: Option<&str>) -> String {
    let base = raw.unwrap_or("NovaCacheL2");
    let clean: String = base
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(32)
        .collect();
    if clean.is_empty() {
        "NovaCacheL2".to_string()
    } else {
        clean
    }
}

/// Safely format a non-system, non-cached drive as **NTFS with 64 KB clusters**
/// (matches Nova Cache's 64 KB block size and NTFS sparse/journal guarantees for
/// maximum performance and power-loss metadata safety).
pub fn format_l2_drive(
    letter: char,
    label: Option<&str>,
    confirm: bool,
    active_cached_volumes: &[char],
) -> Result<DriveProfile> {
    if !confirm {
        bail!("Format aborted: explicit confirmation (confirm=true) is required");
    }

    let ch = letter.to_ascii_uppercase();
    let (safe, reason) = check_format_safety(ch, active_cached_volumes);
    if !safe {
        bail!("{}", reason.unwrap_or_else(|| "Format refused by safety guard".into()));
    }

    let vol_label = sanitize_label(label);

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::Command;
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::Storage::FileSystem::{
            CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
            OPEN_EXISTING,
        };
        use windows::Win32::System::IO::DeviceIoControl;

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const FSCTL_SET_PERSISTENT_VOLUME_STATE: u32 = 0x0009_0238;
        const PERSISTENT_VOLUME_STATE_SHORT_NAME_CREATION_DISABLED: u32 = 0x0000_0001;

        let drive_arg = format!("{}:", ch);
        let label_arg = format!("/V:{}", vol_label);
        let status = Command::new("format.com")
            .creation_flags(CREATE_NO_WINDOW)
            .args([&drive_arg, "/FS:NTFS", "/A:64K", &label_arg, "/Q", "/Y"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .status()?;

        if !status.success() {
            bail!(
                "format.com failed for {}:\\ with exit code {:?}",
                ch,
                status.code()
            );
        }

        // Disable 8.3 short-name generation natively via FSCTL_SET_PERSISTENT_VOLUME_STATE
        let vol_path = format!("\\\\.\\{}:\0", ch);
        let wide: Vec<u16> = vol_path.encode_utf16().collect();
        unsafe {
            if let Ok(handle) = CreateFileW(
                PCWSTR(wide.as_ptr()),
                0xC000_0000, // GENERIC_READ | GENERIC_WRITE
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            ) {
                #[repr(C)]
                struct PersistentVolumeStateBuf {
                    version: u32,
                    mask: u32,
                    flags: u32,
                    reserved: u32,
                }
                let state = PersistentVolumeStateBuf {
                    version: 1,
                    mask: PERSISTENT_VOLUME_STATE_SHORT_NAME_CREATION_DISABLED,
                    flags: PERSISTENT_VOLUME_STATE_SHORT_NAME_CREATION_DISABLED,
                    reserved: 0,
                };
                let mut returned = 0u32;
                let _ = DeviceIoControl(
                    handle,
                    FSCTL_SET_PERSISTENT_VOLUME_STATE,
                    Some(&state as *const _ as *const _),
                    std::mem::size_of::<PersistentVolumeStateBuf>() as u32,
                    None,
                    0,
                    Some(&mut returned),
                    None,
                );
                let _ = CloseHandle(handle);
            }
        }

        let _ = set_not_content_indexed(Path::new(&format!("{}:\\", ch)));
    }

    let profile = inspect_drive(ch, active_cached_volumes)?;
    if !profile.is_optimal {
        bail!(
            "Post-format verification failed for {}:\\ (fs={}, cluster={}B)",
            ch,
            profile.fs_type,
            profile.cluster_size_bytes
        );
    }

    Ok(profile)
}

#[cfg(windows)]
pub fn set_not_content_indexed(path: &Path) -> Result<()> {
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        GetFileAttributesW, SetFileAttributesW, FILE_ATTRIBUTE_NOT_CONTENT_INDEXED,
        FILE_FLAGS_AND_ATTRIBUTES, INVALID_FILE_ATTRIBUTES,
    };

    let wide: Vec<u16> = path
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let attrs = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        return Ok(());
    }
    let next = attrs | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED.0;
    unsafe {
        SetFileAttributesW(PCWSTR(wide.as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(next))?;
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn set_not_content_indexed(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_refuses_system_drive_and_cached_volume() {
        assert!(format_l2_drive('C', None, true, &[]).is_err());
        assert!(format_l2_drive('E', None, true, &['E']).is_err());
        assert!(format_l2_drive('F', None, false, &['E']).is_err());
        assert!(format_l2_drive('f', None, false, &['e']).is_err());
    }

    #[test]
    fn test_sanitize_label() {
        assert_eq!(sanitize_label(None), "NovaCacheL2");
        assert_eq!(sanitize_label(Some("My_L2-SSD'!;")), "My_L2-SSD");
        assert_eq!(sanitize_label(Some("!!!")), "NovaCacheL2");
    }

    #[cfg(windows)]
    #[test]
    fn test_inspect_system_drive_blocked() {
        let profile = inspect_drive('C', &[]).expect("inspect C: should succeed");
        assert!(!profile.can_format_safely);
        assert!(profile.format_block_reason.is_some());
        assert_eq!(profile.recommended_fs, "NTFS");
        assert_eq!(profile.recommended_cluster_bytes, 65_536);
    }
}
