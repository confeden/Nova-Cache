use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;

use windows::core::{w, PCWSTR};
use windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_DWORD,
    REG_SZ, REG_VALUE_TYPE,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

use crate::ipc_client::{find_project_root, find_service_exe};

#[derive(Debug, Clone, Copy, Default)]
pub struct SystemDriverMode {
    pub test_mode: bool,
    pub secure_boot: bool,
    pub managed_by_nova: bool,
}

fn read_hklm_dword(subkey: PCWSTR, value_name: PCWSTR) -> Option<u32> {
    let mut hkey = HKEY::default();
    unsafe {
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, subkey, 0, KEY_READ, &mut hkey).is_err() {
            return None;
        }
        let mut value_type = REG_VALUE_TYPE::default();
        let mut data = 0u32;
        let mut data_size = std::mem::size_of::<u32>() as u32;
        let res = RegQueryValueExW(
            hkey,
            value_name,
            None,
            Some(&mut value_type),
            Some(&mut data as *mut u32 as *mut u8),
            Some(&mut data_size),
        );
        let _ = RegCloseKey(hkey);
        if res.is_ok() && value_type == REG_DWORD {
            Some(data)
        } else {
            None
        }
    }
}

fn is_test_mode_active() -> bool {
    let mut hkey = HKEY::default();
    unsafe {
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            w!("SYSTEM\\CurrentControlSet\\Control"),
            0,
            KEY_READ,
            &mut hkey,
        )
        .is_err()
        {
            return false;
        }
        let mut value_type = REG_VALUE_TYPE::default();
        let mut data_size = 0u32;
        let res = RegQueryValueExW(
            hkey,
            w!("SystemStartOptions"),
            None,
            Some(&mut value_type),
            None,
            Some(&mut data_size),
        );
        if res.is_err() || value_type != REG_SZ || data_size == 0 {
            let _ = RegCloseKey(hkey);
            return false;
        }
        let mut buffer = vec![0u16; (data_size as usize).div_ceil(2)];
        let res = RegQueryValueExW(
            hkey,
            w!("SystemStartOptions"),
            None,
            None,
            Some(buffer.as_mut_ptr() as *mut u8),
            Some(&mut data_size),
        );
        let _ = RegCloseKey(hkey);
        if res.is_ok() {
            String::from_utf16_lossy(&buffer)
                .to_ascii_uppercase()
                .contains("TESTSIGNING")
        } else {
            false
        }
    }
}

pub fn query_system_driver_mode() -> SystemDriverMode {
    let test_mode = is_test_mode_active();
    let secure_boot = read_hklm_dword(
        w!("SYSTEM\\CurrentControlSet\\Control\\SecureBoot\\State"),
        w!("UEFISecureBootEnabled"),
    ) == Some(1);
    let managed_by_nova =
        read_hklm_dword(w!("SOFTWARE\\NovaCache"), w!("TestModeManaged")) == Some(1);
    SystemDriverMode {
        test_mode,
        secure_boot,
        managed_by_nova,
    }
}

fn launch_service_admin_args(args: &str) -> Result<(), String> {
    let svc_path =
        find_service_exe().ok_or_else(|| "nova-cache-service.exe not found.".to_string())?;
    let path_wide: Vec<u16> = OsStr::new(svc_path.to_string_lossy().as_ref())
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let verb_wide: Vec<u16> = OsStr::new("runas")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let args_wide: Vec<u16> = OsStr::new(args)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let work_dir = find_project_root()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let dir_wide: Vec<u16> = OsStr::new(&work_dir)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    unsafe {
        let result = ShellExecuteW(
            None,
            PCWSTR(verb_wide.as_ptr()),
            PCWSTR(path_wide.as_ptr()),
            PCWSTR(args_wide.as_ptr()),
            PCWSTR(dir_wide.as_ptr()),
            SW_HIDE,
        );
        if result.0 as isize > 32 {
            Ok(())
        } else {
            Err("UAC prompt was cancelled or failed to launch elevated service.".to_string())
        }
    }
}

pub fn request_enable_test_mode(reboot: bool) -> Result<(), String> {
    let mut args = String::from("--enable-test-mode");
    if let Ok(gui_exe) = std::env::current_exe() {
        let clean = gui_exe.to_string_lossy().replace("\\\\?\\", "");
        args.push_str(&format!(" --resume-gui \"{}\"", clean));
    }
    if reboot {
        args.push_str(" --reboot");
    }
    launch_service_admin_args(&args)
}

pub fn request_disable_test_mode(reboot: bool) -> Result<(), String> {
    let args = if reboot {
        "--disable-test-mode --reboot"
    } else {
        "--disable-test-mode"
    };
    launch_service_admin_args(args)
}

pub fn request_uninstall() -> Result<(), String> {
    launch_service_admin_args("--uninstall")
}
