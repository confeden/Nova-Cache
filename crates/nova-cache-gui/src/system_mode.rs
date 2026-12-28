use std::ffi::{c_void, OsStr};
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::thread;

use windows::core::{s, w, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_DWORD,
    REG_SZ, REG_VALUE_TYPE,
};
use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

use crate::ipc_client::{find_project_root, find_service_exe};

#[allow(non_upper_case_globals)]
const SystemCodeIntegrityInformation: i32 = 103;
const CODEINTEGRITY_OPTION_TESTSIGN: u32 = 0x02;

#[allow(non_snake_case)]
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct SYSTEM_CODEINTEGRITY_INFORMATION {
    Length: u32,
    CodeIntegrityOptions: u32,
}

type NtQuerySystemInformationFn = unsafe extern "system" fn(
    system_information_class: i32,
    system_information: *mut c_void,
    system_information_length: u32,
    return_length: *mut u32,
) -> i32;

static RESULT_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, Default)]
pub struct SystemDriverMode {
    pub test_mode: bool,
    pub secure_boot: bool,
    pub hvci_enabled: bool,
    pub managed_by_nova: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemActionKind {
    EnableTestMode { reboot: bool },
    DisableTestMode { reboot: bool },
    RebootToBios,
    Uninstall,
}

#[derive(Debug, Clone)]
pub struct SystemActionOutcome {
    pub kind: SystemActionKind,
    pub ok: bool,
    pub message: String,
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

fn get_code_integrity_options() -> Option<u32> {
    unsafe {
        let ntdll = GetModuleHandleW(w!("ntdll.dll")).ok()?;
        let proc_ptr = GetProcAddress(ntdll, s!("NtQuerySystemInformation"))?;
        let nt_query_sys_info: NtQuerySystemInformationFn = std::mem::transmute(proc_ptr);

        let mut info = SYSTEM_CODEINTEGRITY_INFORMATION {
            Length: std::mem::size_of::<SYSTEM_CODEINTEGRITY_INFORMATION>() as u32,
            CodeIntegrityOptions: 0,
        };
        let mut ret_len = 0u32;

        let status = nt_query_sys_info(
            SystemCodeIntegrityInformation,
            &mut info as *mut _ as *mut c_void,
            info.Length,
            &mut ret_len,
        );

        if status == 0 {
            Some(info.CodeIntegrityOptions)
        } else {
            None
        }
    }
}

fn is_test_mode_registry() -> bool {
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

fn is_test_mode_active() -> bool {
    if let Some(options) = get_code_integrity_options() {
        (options & CODEINTEGRITY_OPTION_TESTSIGN) != 0
    } else {
        is_test_mode_registry()
    }
}

pub fn query_system_driver_mode() -> SystemDriverMode {
    let test_mode = is_test_mode_active();
    let secure_boot = read_hklm_dword(
        w!("SYSTEM\\CurrentControlSet\\Control\\SecureBoot\\State"),
        w!("UEFISecureBootEnabled"),
    ) == Some(1);
    let hvci_enabled = read_hklm_dword(
        w!("SYSTEM\\CurrentControlSet\\Control\\DeviceGuard\\Scenarios\\HypervisorEnforcedCodeIntegrity"),
        w!("Enabled"),
    ) == Some(1);
    let managed_by_nova =
        read_hklm_dword(w!("SOFTWARE\\NovaCache"), w!("TestModeManaged")) == Some(1);
    SystemDriverMode {
        test_mode,
        secure_boot,
        hvci_enabled,
        managed_by_nova,
    }
}

fn parse_helper_result(raw: Option<&str>, exit_code: u32, default_ok: &str) -> (bool, String) {
    if let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(msg) = text.strip_prefix("OK:") {
            return (true, msg.trim().to_string());
        }
        if let Some(msg) = text.strip_prefix("ERR:") {
            return (false, msg.trim().to_string());
        }
        return (exit_code == 0, text.to_string());
    }
    if exit_code == 0 {
        (true, default_ok.to_string())
    } else {
        (
            false,
            format!("Elevated helper exited with code {}.", exit_code),
        )
    }
}

fn current_gui_exe_arg() -> Option<String> {
    std::env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().replace("\\\\?\\", ""))
}

fn launch_service_admin_args(
    args: &str,
    kind: SystemActionKind,
    default_ok: &str,
    tx: Sender<SystemActionOutcome>,
) -> Result<(), String> {
    let svc_path =
        find_service_exe().ok_or_else(|| "nova-cache-service.exe not found.".to_string())?;

    let seq = RESULT_COUNTER.fetch_add(1, Ordering::Relaxed);
    let result_path = std::env::temp_dir().join(format!(
        "nova_sysmode_{}_{}.txt",
        std::process::id(),
        seq
    ));
    let result_path_str = result_path.to_string_lossy().replace("\\\\?\\", "");
    let full_args = format!(
        "--hidden {} --result-file \"{}\"",
        args.trim(),
        result_path_str
    );

    let path_wide: Vec<u16> = OsStr::new(svc_path.to_string_lossy().as_ref())
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let verb_wide: Vec<u16> = OsStr::new("runas")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let args_wide: Vec<u16> = OsStr::new(&full_args)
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

    let mut sei = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: PCWSTR(verb_wide.as_ptr()),
        lpFile: PCWSTR(path_wide.as_ptr()),
        lpParameters: PCWSTR(args_wide.as_ptr()),
        lpDirectory: if work_dir.is_empty() {
            PCWSTR::null()
        } else {
            PCWSTR(dir_wide.as_ptr())
        },
        nShow: SW_HIDE.0,
        ..Default::default()
    };

    let launched = unsafe { ShellExecuteExW(&mut sei) };
    if launched.is_err() {
        let _ = std::fs::remove_file(&result_path);
        return Err("UAC prompt was cancelled or failed to launch elevated helper.".to_string());
    }

    let raw_handle = sei.hProcess.0 as usize;
    let default_ok_owned = default_ok.to_string();
    if raw_handle != 0 {
        thread::spawn(move || {
            let h_proc = HANDLE(raw_handle as *mut c_void);
            let wait = unsafe { WaitForSingleObject(h_proc, 30_000) };
            let mut exit_code = 1u32;
            let outcome = if wait == WAIT_OBJECT_0 {
                unsafe {
                    let _ = GetExitCodeProcess(h_proc, &mut exit_code);
                    let _ = CloseHandle(h_proc);
                }
                let raw = std::fs::read_to_string(&result_path).ok();
                let _ = std::fs::remove_file(&result_path);
                let (ok, message) =
                    parse_helper_result(raw.as_deref(), exit_code, &default_ok_owned);
                SystemActionOutcome { kind, ok, message }
            } else {
                unsafe {
                    let _ = CloseHandle(h_proc);
                }
                SystemActionOutcome {
                    kind,
                    ok: false,
                    message: "Timed out waiting for elevated helper (it may still be running).".to_string(),
                }
            };
            let _ = tx.send(outcome);
        });
    } else {
        let _ = std::fs::remove_file(&result_path);
        let _ = tx.send(SystemActionOutcome {
            kind,
            ok: false,
            message: "Elevated helper launched without a process handle; verify result manually."
                .to_string(),
        });
    }

    Ok(())
}

pub fn request_enable_test_mode(
    reboot: bool,
    tx: Sender<SystemActionOutcome>,
) -> Result<(), String> {
    let mut args = String::from("--enable-test-mode");
    if let Some(clean) = current_gui_exe_arg() {
        args.push_str(&format!(" --resume-gui \"{}\"", clean));
    }
    if reboot {
        args.push_str(" --reboot");
    }
    let default_ok = if reboot {
        "Test Mode enabled. Your PC will restart automatically in 5 seconds."
    } else {
        "Test Mode enabled in BCD. Restart your PC when ready to finish activation."
    };
    launch_service_admin_args(
        &args,
        SystemActionKind::EnableTestMode { reboot },
        default_ok,
        tx,
    )
}

pub fn request_reboot_to_bios(tx: Sender<SystemActionOutcome>) -> Result<(), String> {
    let mut args = String::from("--reboot-uefi");
    if let Some(clean) = current_gui_exe_arg() {
        args.push_str(&format!(" --resume-gui \"{}\"", clean));
    }
    launch_service_admin_args(
        &args,
        SystemActionKind::RebootToBios,
        "Restarting into BIOS/UEFI setup in 5 seconds. Disable Secure Boot, then Save & Exit.",
        tx,
    )
}

pub fn request_disable_test_mode(
    reboot: bool,
    tx: Sender<SystemActionOutcome>,
) -> Result<(), String> {
    let args = if reboot {
        "--disable-test-mode --reboot"
    } else {
        "--disable-test-mode"
    };
    let default_ok = if reboot {
        "Test Mode disabled. Your PC will restart automatically in 5 seconds."
    } else {
        "Test Mode disabled in BCD. Restart your PC to return to normal mode."
    };
    launch_service_admin_args(
        args,
        SystemActionKind::DisableTestMode { reboot },
        default_ok,
        tx,
    )
}

pub fn request_uninstall(tx: Sender<SystemActionOutcome>) -> Result<(), String> {
    launch_service_admin_args(
        "--uninstall",
        SystemActionKind::Uninstall,
        "Nova Cache driver uninstalled.",
        tx,
    )
}

pub fn startup_shortcut_path() -> Option<std::path::PathBuf> {
    let appdata = std::env::var_os("APPDATA")?;
    Some(
        std::path::PathBuf::from(appdata)
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs")
            .join("Startup")
            .join("Nova Cache.lnk"),
    )
}

pub fn is_startup_shortcut_enabled() -> bool {
    startup_shortcut_path().map(|p| p.exists()).unwrap_or(false)
}

pub fn set_startup_shortcut_at(
    lnk_path: &std::path::Path,
    target_exe: &std::path::Path,
    work_dir: &std::path::Path,
    enable: bool,
) -> Result<(), String> {
    if !enable {
        if lnk_path.exists() {
            std::fs::remove_file(lnk_path)
                .map_err(|e| format!("Failed to remove startup shortcut: {}", e))?;
        }
        return Ok(());
    }

    if let Some(parent) = lnk_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create Startup folder: {}", e))?;
    }

    use windows::core::{Interface, HSTRING};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistFile, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};

    let lnk = lnk_path.to_string_lossy().replace("\\\\?\\", "");
    let tgt = target_exe.to_string_lossy().replace("\\\\?\\", "");
    let cwd = work_dir.to_string_lossy().replace("\\\\?\\", "");

    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let need_uninit = hr.is_ok();
        let res = (|| -> Result<(), String> {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("CoCreateInstance(ShellLink) failed: {:?}", e))?;
            link.SetPath(&HSTRING::from(tgt.as_str()))
                .map_err(|e| format!("IShellLinkW::SetPath failed: {:?}", e))?;
            link.SetWorkingDirectory(&HSTRING::from(cwd.as_str()))
                .map_err(|e| format!("IShellLinkW::SetWorkingDirectory failed: {:?}", e))?;
            link.SetIconLocation(&HSTRING::from(tgt.as_str()), 0)
                .map_err(|e| format!("IShellLinkW::SetIconLocation failed: {:?}", e))?;
            link.SetDescription(&HSTRING::from("Nova Cache"))
                .map_err(|e| format!("IShellLinkW::SetDescription failed: {:?}", e))?;
            let persist: IPersistFile = link
                .cast()
                .map_err(|e| format!("QueryInterface(IPersistFile) failed: {:?}", e))?;
            persist
                .Save(&HSTRING::from(lnk.as_str()), true)
                .map_err(|e| format!("IPersistFile::Save failed: {:?}", e))?;
            Ok(())
        })();
        if need_uninit {
            CoUninitialize();
        }
        res?;
    }

    if !lnk_path.exists() {
        return Err("Failed to create Windows startup shortcut.".to_string());
    }
    Ok(())
}

#[allow(dead_code)]
pub fn reboot_system_now(reason: &str) -> Result<(), String> {
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{CloseHandle, HANDLE, LUID};
    use windows::Win32::Security::{
        AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED,
        TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows::Win32::System::Shutdown::{
        InitiateSystemShutdownExW, SHTDN_REASON_MAJOR_OPERATINGSYSTEM,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
        .map_err(|e| format!("OpenProcessToken failed: {:?}", e))?;
        let priv_w: Vec<u16> = "SeShutdownPrivilege\0".encode_utf16().collect();
        let mut luid = LUID::default();
        let ok = LookupPrivilegeValueW(None, PCWSTR(priv_w.as_ptr()), &mut luid);
        if ok.is_ok() {
            let tp = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            let _ = AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None);
        }
        let _ = CloseHandle(token);

        let mut msg_w: Vec<u16> = reason.encode_utf16().chain(std::iter::once(0)).collect();
        InitiateSystemShutdownExW(
            PCWSTR::null(),
            PWSTR(msg_w.as_mut_ptr()),
            10,
            false,
            true,
            SHTDN_REASON_MAJOR_OPERATINGSYSTEM,
        )
        .map_err(|e| format!("InitiateSystemShutdownExW failed: {:?}", e))
    }
}

pub fn set_startup_shortcut_enabled(enable: bool) -> Result<(), String> {
    let lnk_path = startup_shortcut_path()
        .ok_or_else(|| "APPDATA environment variable is not set.".to_string())?;
    let exe_path = std::env::current_exe()
        .map_err(|e| format!("Failed to determine GUI executable path: {}", e))?;
    let clean_exe = std::path::PathBuf::from(exe_path.to_string_lossy().replace("\\\\?\\", ""));
    let work_dir = find_project_root()
        .or_else(|| clean_exe.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    set_startup_shortcut_at(&lnk_path, &clean_exe, &work_dir, enable)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_startup_shortcut_create_and_remove_in_temp() {
        let dir = std::env::temp_dir().join("nova_cache_startup_lnk_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let lnk = dir.join("Nova Cache.lnk");
        let target = std::env::current_exe().unwrap();

        set_startup_shortcut_at(&lnk, &target, &dir, true).unwrap();
        assert!(lnk.exists(), "startup shortcut should be created");

        set_startup_shortcut_at(&lnk, &target, &dir, false).unwrap();
        assert!(!lnk.exists(), "startup shortcut should be removed");

        // Removing again when already absent must stay Ok
        set_startup_shortcut_at(&lnk, &target, &dir, false).unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_parse_helper_result_variants() {
        assert_eq!(
            parse_helper_result(Some("OK:Test Mode enabled.\n"), 0, "default"),
            (true, "Test Mode enabled.".to_string())
        );
        assert_eq!(
            parse_helper_result(Some("ERR:Secure Boot active"), 1, "default"),
            (false, "Secure Boot active".to_string())
        );
        assert_eq!(
            parse_helper_result(Some("plain output"), 0, "default"),
            (true, "plain output".to_string())
        );
        assert_eq!(
            parse_helper_result(Some("plain error"), 5, "default"),
            (false, "plain error".to_string())
        );
        assert_eq!(
            parse_helper_result(None, 0, "fallback ok"),
            (true, "fallback ok".to_string())
        );
        assert_eq!(
            parse_helper_result(None, 7, "fallback ok"),
            (false, "Elevated helper exited with code 7.".to_string())
        );
    }

    #[test]
    fn test_query_system_driver_mode_does_not_panic() {
        let _mode = query_system_driver_mode();
    }
}
