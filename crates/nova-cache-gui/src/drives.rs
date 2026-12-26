use std::ffi::c_void;

use eframe::egui::Color32;
use windows::core::PCWSTR;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Storage::FileSystem::{
    CreateFileW, GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
    FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;

use crate::theme::Palette;

const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x2D1400;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveKind {
    Nvme,
    Ssd,
    Hdd,
    Usb,
    Scsi,
    Optical,
    Network,
    RamDisk,
    Unknown,
}

#[derive(Debug, Clone)]
pub struct DriveInfo {
    pub letter: char,
    pub label: String,
    pub fs_type: String,
    pub total_gb: f64,
    pub free_gb: f64,
    pub kind: DriveKind,
}

impl DriveInfo {
    pub fn badge(&self, p: &Palette) -> (&'static str, Color32, Color32) {
        match self.kind {
            DriveKind::Nvme => ("NVMe", p.violet, p.tint_violet),
            DriveKind::Ssd => ("SSD", p.accent_cyan, p.tint_cyan),
            DriveKind::Hdd => ("HDD", p.text_secondary, p.tint_slate),
            DriveKind::Usb => ("USB", p.amber, p.tint_amber),
            DriveKind::Scsi => ("SCSI", p.violet, p.tint_violet),
            DriveKind::Optical => ("Optical", p.text_muted, p.tint_slate),
            DriveKind::Network => ("Network", p.accent_cyan, p.tint_blue),
            DriveKind::RamDisk => ("RAM", p.emerald, p.tint_emerald),
            DriveKind::Unknown => ("Drive", p.text_muted, p.tint_slate),
        }
    }

    pub fn used_fraction(&self) -> f32 {
        if self.total_gb <= 0.01 {
            0.0
        } else {
            ((self.total_gb - self.free_gb) / self.total_gb) as f32
        }
    }
}

fn query_storage_kind(letter: char) -> DriveKind {
    let path = format!("\\\\.\\{}:", letter);
    let path_wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();

    unsafe {
        let handle = match CreateFileW(
            PCWSTR(path_wide.as_ptr()),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        ) {
            Ok(h) if !h.is_invalid() => h,
            _ => return DriveKind::Unknown,
        };

        // STORAGE_PROPERTY_QUERY is 12 bytes: PropertyId (u32), QueryType (u32), AdditionalParameters[1] (padded to 4 bytes)
        let desc_query: [u32; 3] = [0, 0, 0]; // StorageDeviceProperty, PropertyStandardQuery
        let mut descriptor = [0u8; 1024];
        let mut bytes_returned = 0u32;

        let bus_type = DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            Some(desc_query.as_ptr() as *const c_void),
            std::mem::size_of_val(&desc_query) as u32,
            Some(descriptor.as_mut_ptr() as *mut c_void),
            descriptor.len() as u32,
            Some(&mut bytes_returned),
            None,
        )
        .ok()
        .filter(|_| bytes_returned >= 32)
        .map(|_| descriptor[28]);

        // StorageDeviceSeekPenaltyProperty = 7 (true => rotational HDD, false => SSD)
        let seek_query: [u32; 3] = [7, 0, 0];
        let mut seek_buf = [0u8; 16];
        let mut seek_ret = 0u32;
        let incurs_seek_penalty = DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            Some(seek_query.as_ptr() as *const c_void),
            std::mem::size_of_val(&seek_query) as u32,
            Some(seek_buf.as_mut_ptr() as *mut c_void),
            seek_buf.len() as u32,
            Some(&mut seek_ret),
            None,
        )
        .ok()
        .filter(|_| seek_ret >= 12)
        .map(|_| seek_buf[8] != 0);

        let _ = CloseHandle(handle);

        match bus_type {
            Some(0x11) => DriveKind::Nvme, // BusTypeNvme
            Some(0x07) => DriveKind::Usb,  // BusTypeUsb
            Some(0x0B) | Some(0x03) | Some(0x0A) => {
                // SATA / ATA / SAS
                match incurs_seek_penalty {
                    Some(true) => DriveKind::Hdd,
                    Some(false) => DriveKind::Ssd,
                    None => DriveKind::Ssd,
                }
            }
            Some(0x02) | Some(0x01) => DriveKind::Scsi, // BusTypeScsi / Atapi
            Some(_) => match incurs_seek_penalty {
                Some(true) => DriveKind::Hdd,
                Some(false) => DriveKind::Ssd,
                None => DriveKind::Unknown,
            },
            None => DriveKind::Unknown,
        }
    }
}

fn get_drive_kind_from_type(letter: char, drive_type: u32) -> DriveKind {
    match drive_type {
        2 => DriveKind::Usb,
        4 => DriveKind::Network,
        5 => DriveKind::Optical,
        6 => DriveKind::RamDisk,
        3 => query_storage_kind(letter),
        _ => DriveKind::Unknown,
    }
}

pub fn enumerate_drives() -> Vec<DriveInfo> {
    let mut drives = Vec::new();
    unsafe {
        let mask = GetLogicalDrives();
        for i in 0..26u32 {
            if mask & (1 << i) != 0 {
                let letter = (b'A' + i as u8) as char;
                let root = format!("{}:\\", letter);
                let root_wide: Vec<u16> = root.encode_utf16().chain(std::iter::once(0)).collect();
                let drive_type = GetDriveTypeW(PCWSTR(root_wide.as_ptr()));
                let kind = get_drive_kind_from_type(letter, drive_type);

                if matches!(kind, DriveKind::Network | DriveKind::Optical) {
                    drives.push(DriveInfo {
                        letter,
                        label: String::new(),
                        fs_type: String::new(),
                        total_gb: 0.0,
                        free_gb: 0.0,
                        kind,
                    });
                    continue;
                }

                let mut vol_name = [0u16; 256];
                let mut fs_name = [0u16; 256];
                let mut serial = 0u32;
                let mut max_comp = 0u32;
                let mut flags = 0u32;

                let vol_ok = GetVolumeInformationW(
                    PCWSTR(root_wide.as_ptr()),
                    Some(&mut vol_name),
                    Some(&mut serial),
                    Some(&mut max_comp),
                    Some(&mut flags),
                    Some(&mut fs_name),
                );

                let label = if vol_ok.is_ok() {
                    let len = vol_name.iter().position(|&c| c == 0).unwrap_or(256);
                    String::from_utf16_lossy(&vol_name[..len])
                } else {
                    String::new()
                };

                let fs_type = if vol_ok.is_ok() {
                    let len = fs_name.iter().position(|&c| c == 0).unwrap_or(256);
                    String::from_utf16_lossy(&fs_name[..len])
                } else {
                    String::new()
                };

                let mut free_bytes = 0u64;
                let mut total_bytes = 0u64;
                let mut total_free = 0u64;
                let _ = GetDiskFreeSpaceExW(
                    PCWSTR(root_wide.as_ptr()),
                    Some(&mut free_bytes),
                    Some(&mut total_bytes),
                    Some(&mut total_free),
                );

                drives.push(DriveInfo {
                    letter,
                    label,
                    fs_type,
                    total_gb: total_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
                    free_gb: free_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
                    kind,
                });
            }
        }
    }
    drives
}

pub fn format_gb(gb: f64) -> String {
    if gb >= 1024.0 {
        format!("{:.1} TB", gb / 1024.0)
    } else {
        format!("{:.0} GB", gb)
    }
}
