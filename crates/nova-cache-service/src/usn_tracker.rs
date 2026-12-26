use anyhow::{bail, Result};
use rustc_hash::FxHashSet;
use std::collections::HashSet;

const FSCTL_QUERY_USN_JOURNAL: u32 = 0x0009_00F4;
const FSCTL_READ_USN_JOURNAL: u32 = 0x0009_00BB;

const USN_REASON_DATA_OVERWRITE: u32 = 0x0000_0001;
const USN_REASON_DATA_EXTEND: u32 = 0x0000_0002;
const USN_REASON_DATA_TRUNCATION: u32 = 0x0000_0004;
const USN_REASON_FILE_DELETE: u32 = 0x0000_0200;
const USN_REASON_RENAME_OLD_NAME: u32 = 0x0000_1000;
const USN_REASON_RENAME_NEW_NAME: u32 = 0x0000_2000;
const USN_REASON_BASIC_INFO_CHANGE: u32 = 0x0000_8000;
const USN_REASON_REPARSE_POINT_CHANGE: u32 = 0x0010_0000;

const MONITORED_REASON_MASK: u32 = USN_REASON_DATA_OVERWRITE
    | USN_REASON_DATA_EXTEND
    | USN_REASON_DATA_TRUNCATION
    | USN_REASON_FILE_DELETE
    | USN_REASON_RENAME_OLD_NAME
    | USN_REASON_RENAME_NEW_NAME
    | USN_REASON_BASIC_INFO_CHANGE
    | USN_REASON_REPARSE_POINT_CHANGE;

const MAX_USN_RECORDS_SCAN: usize = 250_000;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct UsnJournalDataV0 {
    usn_journal_id: u64,
    first_usn: i64,
    next_usn: i64,
    lowest_valid_usn: i64,
    max_usn: i64,
    maximum_size: u64,
    allocation_delta: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct ReadUsnJournalDataV0 {
    start_usn: i64,
    reason_mask: u32,
    return_only_on_close: u32,
    timeout: u64,
    bytes_to_wait_for: u64,
    usn_journal_id: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsnJournalInfo {
    pub journal_id: u64,
    pub first_usn: i64,
    pub next_usn: i64,
}

#[derive(Debug)]
pub enum UsnDeltaResult {
    Verified {
        modified_file_ids: HashSet<u64>,
        journal_id: u64,
        next_usn: i64,
    },
    Unverified(String),
}

pub fn parse_usn_v2_buffer(buf: &[u8], out_file_ids: &mut HashSet<u64>) -> Result<(i64, usize)> {
    let mut fx = FxHashSet::default();
    let res = parse_usn_v2_buffer_fx(buf, &mut fx)?;
    out_file_ids.extend(fx);
    Ok(res)
}

fn parse_usn_v2_buffer_fx(buf: &[u8], out_file_ids: &mut FxHashSet<u64>) -> Result<(i64, usize)> {
    if buf.len() < 8 {
        bail!("USN buffer too short ({} bytes)", buf.len());
    }
    let next_usn = i64::from_le_bytes(buf[0..8].try_into().unwrap());
    let mut off = 8usize;
    let mut count = 0usize;

    while off + 60 <= buf.len() {
        let rec_len = u32::from_le_bytes(buf[off..off + 4].try_into().unwrap()) as usize;
        if rec_len < 60 || off + rec_len > buf.len() {
            break;
        }
        let major = u16::from_le_bytes(buf[off + 4..off + 6].try_into().unwrap());
        if major == 2 || (major == 3 && rec_len >= 76) {
            let file_ref = u64::from_le_bytes(buf[off + 8..off + 16].try_into().unwrap());
            out_file_ids.insert(file_ref);
            out_file_ids.insert(file_ref & 0x0000_FFFF_FFFF_FFFF);
        }
        off += rec_len;
        count += 1;
    }

    Ok((next_usn, count))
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
fn open_volume_handle(drive_letter: char) -> Result<OwnedHandle> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_READ_ATTRIBUTES, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING,
    };

    let ch = drive_letter.to_ascii_uppercase();
    let path = format!("\\\\.\\{}:\0", ch);
    let wide: Vec<u16> = path.encode_utf16().collect();
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_READ_ATTRIBUTES.0 | 0x8000_0000,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
    }?;
    if handle.is_invalid() || handle == INVALID_HANDLE_VALUE {
        bail!("Failed to open volume {}:\\ for USN query", ch);
    }
    Ok(OwnedHandle(handle))
}

#[cfg(windows)]
fn query_usn_on_handle(
    handle: windows::Win32::Foundation::HANDLE,
    ch: char,
) -> Result<UsnJournalInfo> {
    use windows::Win32::System::IO::DeviceIoControl;

    let mut data = UsnJournalDataV0::default();
    let mut returned = 0u32;
    unsafe {
        DeviceIoControl(
            handle,
            FSCTL_QUERY_USN_JOURNAL,
            None,
            0,
            Some(&mut data as *mut _ as *mut _),
            std::mem::size_of::<UsnJournalDataV0>() as u32,
            Some(&mut returned),
            None,
        )
    }?;
    if (returned as usize) < std::mem::size_of::<UsnJournalDataV0>() {
        bail!(
            "Short FSCTL_QUERY_USN_JOURNAL response on {}:\\ ({} bytes)",
            ch,
            returned
        );
    }
    Ok(UsnJournalInfo {
        journal_id: data.usn_journal_id,
        first_usn: data.first_usn,
        next_usn: data.next_usn,
    })
}

#[cfg(windows)]
pub fn query_usn_journal(drive_letter: char) -> Result<UsnJournalInfo> {
    let ch = drive_letter.to_ascii_uppercase();
    let handle = open_volume_handle(ch)?;
    query_usn_on_handle(handle.0, ch)
}

#[cfg(not(windows))]
pub fn query_usn_journal(_drive_letter: char) -> Result<UsnJournalInfo> {
    bail!("USN journal only supported on Windows")
}

#[cfg(windows)]
pub fn collect_modified_files_since(
    drive_letter: char,
    saved_journal_id: u64,
    saved_usn: i64,
) -> UsnDeltaResult {
    use windows::Win32::System::IO::DeviceIoControl;

    let ch = drive_letter.to_ascii_uppercase();
    let handle = match open_volume_handle(ch) {
        Ok(h) => h,
        Err(e) => return UsnDeltaResult::Unverified(format!("Open {}:\\ failed: {}", ch, e)),
    };
    let current = match query_usn_on_handle(handle.0, ch) {
        Ok(info) => info,
        Err(e) => return UsnDeltaResult::Unverified(format!("USN query failed on {}:\\: {}", ch, e)),
    };

    if current.journal_id != saved_journal_id {
        return UsnDeltaResult::Unverified(format!(
            "USN journal ID changed on {}:\\ (saved={} current={})",
            ch, saved_journal_id, current.journal_id
        ));
    }
    if saved_usn < current.first_usn {
        return UsnDeltaResult::Unverified(format!(
            "USN journal wrapped on {}:\\ (saved={} < first={})",
            ch, saved_usn, current.first_usn
        ));
    }
    if saved_usn >= current.next_usn {
        return UsnDeltaResult::Verified {
            modified_file_ids: HashSet::new(),
            journal_id: current.journal_id,
            next_usn: current.next_usn,
        };
    }

    let mut modified_fx = FxHashSet::default();
    let mut cursor = saved_usn;
    let mut scanned = 0usize;
    let mut buf = vec![0u8; 64 * 1024];

    loop {
        let req = ReadUsnJournalDataV0 {
            start_usn: cursor,
            reason_mask: MONITORED_REASON_MASK,
            return_only_on_close: 0,
            timeout: 0,
            bytes_to_wait_for: 0,
            usn_journal_id: saved_journal_id,
        };
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                handle.0,
                FSCTL_READ_USN_JOURNAL,
                Some(&req as *const _ as *const _),
                std::mem::size_of::<ReadUsnJournalDataV0>() as u32,
                Some(buf.as_mut_ptr() as *mut _),
                buf.len() as u32,
                Some(&mut returned),
                None,
            )
        };
        if let Err(e) = ok {
            return UsnDeltaResult::Unverified(format!(
                "FSCTL_READ_USN_JOURNAL failed on {}:\\: {:?}",
                ch, e
            ));
        }

        let (next_cursor, count) =
            match parse_usn_v2_buffer_fx(&buf[..returned as usize], &mut modified_fx) {
                Ok(v) => v,
                Err(e) => return UsnDeltaResult::Unverified(format!("USN parse failed: {}", e)),
            };
        scanned += count;
        if scanned > MAX_USN_RECORDS_SCAN {
            return UsnDeltaResult::Unverified(format!(
                "Too many offline USN changes on {}:\\ (> {})",
                ch, MAX_USN_RECORDS_SCAN
            ));
        }
        if count == 0 || next_cursor >= current.next_usn || next_cursor <= cursor {
            break;
        }
        cursor = next_cursor;
    }

    UsnDeltaResult::Verified {
        modified_file_ids: modified_fx.into_iter().collect(),
        journal_id: current.journal_id,
        next_usn: current.next_usn,
    }
}

#[cfg(not(windows))]
pub fn collect_modified_files_since(
    _drive_letter: char,
    _saved_journal_id: u64,
    _saved_usn: i64,
) -> UsnDeltaResult {
    UsnDeltaResult::Unverified("USN journal only supported on Windows".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_usn_v2_synthetic_records() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&4096i64.to_le_bytes());

        let mut rec1 = [0u8; 64];
        rec1[0..4].copy_from_slice(&64u32.to_le_bytes());
        rec1[4..6].copy_from_slice(&2u16.to_le_bytes());
        rec1[8..16].copy_from_slice(&0x0002_0000_0001_2345u64.to_le_bytes());
        buf.extend_from_slice(&rec1);

        let mut rec2 = [0u8; 80];
        rec2[0..4].copy_from_slice(&80u32.to_le_bytes());
        rec2[4..6].copy_from_slice(&3u16.to_le_bytes());
        rec2[8..16].copy_from_slice(&0x0003_0000_0000_ABCDu64.to_le_bytes());
        buf.extend_from_slice(&rec2);

        let mut ids = HashSet::new();
        let (next, count) = parse_usn_v2_buffer(&buf, &mut ids).unwrap();
        assert_eq!(next, 4096);
        assert_eq!(count, 2);
        assert!(ids.contains(&0x0002_0000_0001_2345u64));
        assert!(ids.contains(&0x0000_0000_0001_2345u64));
        assert!(ids.contains(&0x0003_0000_0000_ABCDu64));
        assert!(ids.contains(&0x0000_0000_0000_ABCDu64));
    }

    #[test]
    fn test_parse_usn_short_buffer_errors() {
        let mut ids = HashSet::new();
        assert!(parse_usn_v2_buffer(&[0u8; 4], &mut ids).is_err());
    }
}
