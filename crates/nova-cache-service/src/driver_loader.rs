//! Native Windows minifilter driver lifecycle and boot-integrity checks.
//!
//! Replaces the removed KDU/DSE-bypass crate with locale-independent Win32 SCM
//! and Registry APIs. Read-only system checks report Test Signing, DSE, VBS,
//! HVCI, and Windows build number without modifying kernel security state.

use anyhow::{anyhow, Context, Result};
use std::ffi::c_void;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
use tracing::{info, warn};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_MARKED_FOR_DELETE,
    WIN32_ERROR,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
    RegSetValueExW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE, REG_DWORD,
    REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE,
};
use windows::Win32::System::Services::{
    CloseServiceHandle, ControlService, CreateServiceW, DeleteService, OpenSCManagerW,
    OpenServiceW, QueryServiceStatus, StartServiceW, SC_MANAGER_ALL_ACCESS,
    SC_MANAGER_CONNECT, SERVICE_CONTROL_STOP, SERVICE_DEMAND_START, SERVICE_ERROR_NORMAL,
    SERVICE_FILE_SYSTEM_DRIVER, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START,
    SERVICE_STATUS, SERVICE_STOP, SERVICE_STOPPED,
};

const MINIFILTER_ALTITUDE: &str = "180100";
const INSTANCE_NAME: &str = "Novacache Instance";
const DELETE_ACCESS: u32 = 0x0001_0000; // DELETE
const NOVA_REG_KEY: &str = r"SOFTWARE\NovaCache";
const NOVA_TEST_MODE_MANAGED_VAL: &str = "TestModeManaged";
const NOVA_INSTALLED_CERT_VAL: &str = "InstalledCertThumbprint";
const RUN_ONCE_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\RunOnce";
const RUN_ONCE_VAL: &str = "NovaCacheResume";

#[allow(non_upper_case_globals)]
const SystemCodeIntegrityInformation: i32 = 103;

#[allow(non_snake_case)]
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct SYSTEM_CODEINTEGRITY_INFORMATION {
    Length: u32,
    CodeIntegrityOptions: u32,
}

const CODEINTEGRITY_OPTION_ENABLED: u32 = 0x01;
const CODEINTEGRITY_OPTION_TESTSIGN: u32 = 0x02;

type NtQuerySystemInformationFn = unsafe extern "system" fn(
    system_information_class: i32,
    system_information: *mut c_void,
    system_information_length: u32,
    return_length: *mut u32,
) -> i32;

// ─── Read-only boot / integrity environment queries ─────────────────

/// Query system code integrity options from `NtQuerySystemInformation`.
pub fn get_code_integrity_options() -> Option<u32> {
    unsafe {
        let ntdll = GetModuleHandleW(w!("ntdll.dll")).ok()?;
        let nt_query_sys_info_ptr =
            GetProcAddress(ntdll, windows::core::s!("NtQuerySystemInformation"))?;
        let nt_query_sys_info: NtQuerySystemInformationFn =
            std::mem::transmute(nt_query_sys_info_ptr);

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

/// Check if Test Signing Mode is present in `SystemStartOptions`.
pub fn is_test_mode_registry() -> bool {
    let mut hkey = HKEY::default();
    let subkey = w!("SYSTEM\\CurrentControlSet\\Control");

    unsafe {
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, subkey, 0, KEY_READ, &mut hkey).is_err() {
            return false;
        }

        let mut value_type = REG_VALUE_TYPE::default();
        let mut data_size = 0u32;
        let value_name = w!("SystemStartOptions");

        let res = RegQueryValueExW(
            hkey,
            value_name,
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
            value_name,
            None,
            None,
            Some(buffer.as_mut_ptr() as *mut u8),
            Some(&mut data_size),
        );

        let _ = RegCloseKey(hkey);

        if res.is_ok() {
            let options = String::from_utf16_lossy(&buffer);
            options.to_ascii_uppercase().contains("TESTSIGNING")
        } else {
            false
        }
    }
}

/// Return `true` when Driver Signature Enforcement (DSE) is enabled without Test Signing.
pub fn is_dse_enabled() -> bool {
    if let Some(options) = get_code_integrity_options() {
        let enabled = (options & CODEINTEGRITY_OPTION_ENABLED) != 0;
        let testsign = (options & CODEINTEGRITY_OPTION_TESTSIGN) != 0;
        enabled && !testsign
    } else {
        !is_test_mode_registry()
    }
}

/// Return `true` when the system is currently booted with Test Signing enabled.
pub fn is_test_mode() -> bool {
    if let Some(options) = get_code_integrity_options() {
        (options & CODEINTEGRITY_OPTION_TESTSIGN) != 0
    } else {
        is_test_mode_registry()
    }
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

/// Check if Hypervisor-protected Code Integrity (HVCI / Memory Integrity) is enabled.
pub fn is_hvci_enabled() -> bool {
    read_hklm_dword(
        w!("SYSTEM\\CurrentControlSet\\Control\\DeviceGuard\\Scenarios\\HypervisorEnforcedCodeIntegrity"),
        w!("Enabled"),
    ) == Some(1)
}

/// Check if Virtualization-Based Security (VBS) is configured/enabled.
pub fn is_vbs_enabled() -> bool {
    read_hklm_dword(
        w!("SYSTEM\\CurrentControlSet\\Control\\DeviceGuard"),
        w!("EnableVirtualizationBasedSecurity"),
    ) == Some(1)
}

/// Check if UEFI Secure Boot is enabled (blocks `bcdedit /set testsigning on`).
pub fn is_secure_boot_enabled() -> bool {
    read_hklm_dword(
        w!("SYSTEM\\CurrentControlSet\\Control\\SecureBoot\\State"),
        w!("UEFISecureBootEnabled"),
    ) == Some(1)
}

/// Check if Windows Test Mode was enabled and is managed by Nova Cache.
pub fn is_test_mode_managed() -> bool {
    read_hklm_dword(
        w!("SOFTWARE\\NovaCache"),
        w!("TestModeManaged"),
    ) == Some(1)
}

fn read_hklm_sz(subkey: PCWSTR, value_name: PCWSTR) -> Option<String> {
    let mut hkey = HKEY::default();
    unsafe {
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, subkey, 0, KEY_READ, &mut hkey).is_err() {
            return None;
        }
        let mut value_type = REG_VALUE_TYPE::default();
        let mut data_size = 0u32;
        let res = RegQueryValueExW(
            hkey,
            value_name,
            None,
            Some(&mut value_type),
            None,
            Some(&mut data_size),
        );
        if res.is_err() || value_type != REG_SZ || data_size == 0 {
            let _ = RegCloseKey(hkey);
            return None;
        }
        let mut buffer = vec![0u16; (data_size as usize).div_ceil(2)];
        let res = RegQueryValueExW(
            hkey,
            value_name,
            None,
            None,
            Some(buffer.as_mut_ptr() as *mut u8),
            Some(&mut data_size),
        );
        let _ = RegCloseKey(hkey);
        if res.is_ok() {
            let s = String::from_utf16_lossy(&buffer)
                .trim_matches('\0')
                .trim()
                .to_string();
            if s.is_empty() { None } else { Some(s) }
        } else {
            None
        }
    }
}

/// Read the thumbprint of the bundled Nova Cache signing certificate recorded in HKLM.
pub fn get_installed_cert_thumbprint() -> Option<String> {
    read_hklm_sz(
        w!("SOFTWARE\\NovaCache"),
        w!("InstalledCertThumbprint"),
    )
}

/// Query the Windows build number from registry.
pub fn get_windows_build_number() -> Option<u32> {
    let mut hkey = HKEY::default();
    let subkey = w!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion");

    unsafe {
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, subkey, 0, KEY_READ, &mut hkey).is_err() {
            return None;
        }

        let mut value_type = REG_VALUE_TYPE::default();
        let mut data_size = 0u32;
        let value_name = w!("CurrentBuild");

        let res = RegQueryValueExW(
            hkey,
            value_name,
            None,
            Some(&mut value_type),
            None,
            Some(&mut data_size),
        );

        if res.is_err() || value_type != REG_SZ || data_size == 0 {
            let _ = RegCloseKey(hkey);
            return None;
        }

        let mut buffer = vec![0u16; (data_size as usize).div_ceil(2)];
        let res = RegQueryValueExW(
            hkey,
            value_name,
            None,
            None,
            Some(buffer.as_mut_ptr() as *mut u8),
            Some(&mut data_size),
        );

        let _ = RegCloseKey(hkey);

        if res.is_ok() {
            let build_str = String::from_utf16_lossy(&buffer);
            build_str.trim_matches('\0').trim().parse::<u32>().ok()
        } else {
            None
        }
    }
}

// ─── Win32 helpers ──────────────────────────────────────────────────

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn error_code_matches(err: &windows::core::Error, expected: WIN32_ERROR) -> bool {
    err.code() == expected.to_hresult()
}

fn enable_privilege(priv_name: &str) -> bool {
    use windows::Win32::Foundation::{CloseHandle, HANDLE, LUID};
    use windows::Win32::Security::{
        AdjustTokenPrivileges, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES,
        TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
        .is_err()
        {
            return false;
        }
        let name_w = to_wide_null(priv_name);
        let mut luid = LUID::default();
        let ok = LookupPrivilegeValueW(None, PCWSTR(name_w.as_ptr()), &mut luid).is_ok();
        let mut res = false;
        if ok {
            let tp = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [windows::Win32::Security::LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            res = AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None).is_ok();
        }
        let _ = CloseHandle(token);
        res
    }
}

fn try_fltmc_unload(service_name: &str) {
    use windows::Win32::Storage::InstallableFileSystems::FilterUnload;
    let _ = enable_privilege("SeLoadDriverPrivilege");
    let wide = to_wide_null(service_name);
    match unsafe { FilterUnload(PCWSTR(wide.as_ptr())) } {
        Ok(()) => info!("Minifilter '{}' unloaded via FilterUnload.", service_name),
        Err(e) => info!("FilterUnload '{}' returned: {:?}", service_name, e),
    }
}

fn reg_set_dword(subkey: &str, value_name: &str, value: u32) -> Result<()> {
    let subkey_w = to_wide_null(subkey);
    let value_w = to_wide_null(value_name);
    let mut hkey = HKEY::default();
    let bytes = value.to_le_bytes();

    unsafe {
        let status = RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey_w.as_ptr()),
            0,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        );
        if status.is_err() {
            return Err(anyhow!("RegCreateKeyExW failed for '{}': {:?}", subkey, status));
        }

        let set_status = RegSetValueExW(
            hkey,
            PCWSTR(value_w.as_ptr()),
            0,
            REG_DWORD,
            Some(&bytes),
        );
        let _ = RegCloseKey(hkey);

        if set_status.is_err() {
            return Err(anyhow!(
                "RegSetValueExW failed for '{}\\{}': {:?}",
                subkey,
                value_name,
                set_status
            ));
        }
    }
    Ok(())
}

fn reg_set_sz(subkey: &str, value_name: &str, value: &str) -> Result<()> {
    let subkey_w = to_wide_null(subkey);
    let value_w = to_wide_null(value_name);
    let data_w = to_wide_null(value);
    let mut hkey = HKEY::default();

    unsafe {
        let status = RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey_w.as_ptr()),
            0,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        );
        if status.is_err() {
            return Err(anyhow!("RegCreateKeyExW failed for '{}': {:?}", subkey, status));
        }

        let byte_slice = std::slice::from_raw_parts(
            data_w.as_ptr() as *const u8,
            data_w.len() * std::mem::size_of::<u16>(),
        );
        let set_status = RegSetValueExW(
            hkey,
            PCWSTR(value_w.as_ptr()),
            0,
            REG_SZ,
            Some(byte_slice),
        );
        let _ = RegCloseKey(hkey);

        if set_status.is_err() {
            return Err(anyhow!(
                "RegSetValueExW failed for '{}\\{}': {:?}",
                subkey,
                value_name,
                set_status
            ));
        }
    }
    Ok(())
}

// ─── Native Win32 SCM minifilter lifecycle ──────────────────────────

/// Stop and unload a minifilter driver service via Win32 SCM APIs.
pub fn stop_driver_service(service_name: &str) -> bool {
    try_fltmc_unload(service_name);

    let scm = match unsafe { OpenSCManagerW(None, None, SC_MANAGER_CONNECT) } {
        Ok(h) => h,
        Err(e) => {
            warn!("OpenSCManagerW failed while stopping '{}': {:?}", service_name, e);
            return false;
        }
    };

    let name_w = to_wide_null(service_name);
    let service = match unsafe {
        OpenServiceW(
            scm,
            PCWSTR(name_w.as_ptr()),
            SERVICE_STOP | SERVICE_QUERY_STATUS,
        )
    } {
        Ok(h) => h,
        Err(e) => {
            unsafe {
                let _ = CloseServiceHandle(scm);
            }
            if error_code_matches(&e, ERROR_SERVICE_DOES_NOT_EXIST) {
                info!("Driver service '{}' not found.", service_name);
                return true;
            }
            warn!("OpenServiceW failed while stopping '{}': {:?}", service_name, e);
            return false;
        }
    };

    let mut status = SERVICE_STATUS::default();
    let queried = unsafe { QueryServiceStatus(service, &mut status) }.is_ok();
    if queried && status.dwCurrentState == SERVICE_STOPPED {
        info!("Driver service '{}' is already stopped.", service_name);
        unsafe {
            let _ = CloseServiceHandle(service);
            let _ = CloseServiceHandle(scm);
        }
        return true;
    }

    info!("Stopping driver service '{}'...", service_name);
    let mut stop_status = SERVICE_STATUS::default();
    if let Err(e) = unsafe { ControlService(service, SERVICE_CONTROL_STOP, &mut stop_status) } {
        let code = e.code();
        // ERROR_SERVICE_NOT_ACTIVE = 1062
        if code != WIN32_ERROR(1062).to_hresult() {
            warn!("ControlService(STOP) failed for '{}': {:?}", service_name, e);
        } else {
            info!("Service '{}' was not running.", service_name);
            unsafe {
                let _ = CloseServiceHandle(service);
                let _ = CloseServiceHandle(scm);
            }
            return true;
        }
    }

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut stopped = false;
    while Instant::now() < deadline {
        let mut cur = SERVICE_STATUS::default();
        if unsafe { QueryServiceStatus(service, &mut cur) }.is_ok()
            && cur.dwCurrentState == SERVICE_STOPPED
        {
            stopped = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }

    if !stopped {
        warn!("Timed out waiting for service '{}' to stop.", service_name);
    }

    unsafe {
        let _ = CloseServiceHandle(service);
        let _ = CloseServiceHandle(scm);
    }
    stopped
}

/// Delete (unregister) the driver service via Win32 SCM APIs.
pub fn delete_driver_service(service_name: &str) {
    let scm = match unsafe { OpenSCManagerW(None, None, SC_MANAGER_CONNECT) } {
        Ok(h) => h,
        Err(e) => {
            warn!("OpenSCManagerW failed while deleting '{}': {:?}", service_name, e);
            return;
        }
    };

    let name_w = to_wide_null(service_name);
    let service = match unsafe { OpenServiceW(scm, PCWSTR(name_w.as_ptr()), DELETE_ACCESS) } {
        Ok(h) => h,
        Err(e) => {
            unsafe {
                let _ = CloseServiceHandle(scm);
            }
            if error_code_matches(&e, ERROR_SERVICE_DOES_NOT_EXIST) {
                info!("Service '{}' already absent.", service_name);
            } else {
                warn!("OpenServiceW(DELETE) failed for '{}': {:?}", service_name, e);
            }
            return;
        }
    };

    info!("Deleting driver service '{}'...", service_name);
    if let Err(e) = unsafe { DeleteService(service) } {
        if error_code_matches(&e, ERROR_SERVICE_MARKED_FOR_DELETE) {
            info!("Service '{}' already marked for deletion.", service_name);
        } else {
            warn!("DeleteService failed for '{}': {:?}", service_name, e);
        }
    } else {
        info!("Service '{}' deleted.", service_name);
    }

    unsafe {
        let _ = CloseServiceHandle(service);
        let _ = CloseServiceHandle(scm);
    }
}

/// Register the Novacache minifilter service and its `Instances` registry keys.
pub fn register_minifilter_service(service_name: &str, driver_path: &Path) -> Result<()> {
    if !driver_path.exists() {
        return Err(anyhow!(
            "Driver binary not found: {}",
            driver_path.display()
        ));
    }

    let raw_path = driver_path.to_string_lossy();
    let clean_path = raw_path.strip_prefix(r"\\?\").unwrap_or(&raw_path);
    let image_path = format!(r"\??\{}", clean_path);
    info!(
        "Registering minifilter service '{}' with ImagePath: {}",
        service_name, image_path
    );

    stop_driver_service(service_name);
    delete_driver_service(service_name);

    let scm = unsafe { OpenSCManagerW(None, None, SC_MANAGER_ALL_ACCESS) }
        .context("Failed to open Service Control Manager (run as Administrator)")?;

    let name_w = to_wide_null(service_name);

    // Wait for any previous deleted instance to disappear from SCM (up to 15s)
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match unsafe { OpenServiceW(scm, PCWSTR(name_w.as_ptr()), SERVICE_QUERY_STATUS) } {
            Ok(h) => {
                unsafe {
                    let _ = CloseServiceHandle(h);
                }
                if Instant::now() >= deadline {
                    warn!(
                        "Service '{}' still exists after 15s; attempting CreateServiceW anyway.",
                        service_name
                    );
                    break;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            Err(e) if error_code_matches(&e, ERROR_SERVICE_DOES_NOT_EXIST) => break,
            Err(_) => break,
        }
    }

    let image_path_w = to_wide_null(&image_path);
    let group_w = to_wide_null("FSFilter Activity Monitor");
    let deps_w: Vec<u16> = "FltMgr\0\0".encode_utf16().collect();

    let service = unsafe {
        CreateServiceW(
            scm,
            PCWSTR(name_w.as_ptr()),
            PCWSTR(name_w.as_ptr()),
            SERVICE_QUERY_STATUS | SERVICE_START,
            SERVICE_FILE_SYSTEM_DRIVER,
            SERVICE_DEMAND_START,
            SERVICE_ERROR_NORMAL,
            PCWSTR(image_path_w.as_ptr()),
            PCWSTR(group_w.as_ptr()),
            None,
            PCWSTR(deps_w.as_ptr()),
            None,
            None,
        )
    };

    unsafe {
        let _ = CloseServiceHandle(scm);
    }

    let service = service.with_context(|| {
        format!(
            "CreateServiceW failed for '{}' (binary '{}')",
            service_name,
            driver_path.display()
        )
    })?;
    unsafe {
        let _ = CloseServiceHandle(service);
    }

    info!("Service entry created.");

    // Write minifilter registry keys
    let svc_key = format!(r"SYSTEM\CurrentControlSet\Services\{}", service_name);
    reg_set_dword(&svc_key, "SupportedFeatures", 3)?;

    let instances_key = format!(r"{}\Instances", svc_key);
    reg_set_sz(&instances_key, "DefaultInstance", INSTANCE_NAME)?;

    let instance_key = format!(r"{}\{}", instances_key, INSTANCE_NAME);
    reg_set_sz(&instance_key, "Altitude", MINIFILTER_ALTITUDE)?;
    reg_set_dword(&instance_key, "Flags", 0)?;

    info!(
        "Minifilter service '{}' fully registered (altitude {}).",
        service_name, MINIFILTER_ALTITUDE
    );
    Ok(())
}

/// Start the driver service via Win32 SCM APIs, preserving Win32 error codes on failure.
pub fn start_driver_service(service_name: &str) -> Result<()> {
    info!("Starting driver service '{}'...", service_name);

    let scm = unsafe { OpenSCManagerW(None, None, SC_MANAGER_CONNECT) }
        .context("Failed to open Service Control Manager (run as Administrator)")?;

    let name_w = to_wide_null(service_name);
    let service = unsafe {
        OpenServiceW(
            scm,
            PCWSTR(name_w.as_ptr()),
            SERVICE_START | SERVICE_QUERY_STATUS,
        )
    }
    .with_context(|| format!("OpenServiceW failed for '{}'", service_name))?;

    if let Err(e) = unsafe { StartServiceW(service, None) } {
        if error_code_matches(&e, ERROR_SERVICE_ALREADY_RUNNING) {
            info!("Service '{}' is already running.", service_name);
            unsafe {
                let _ = CloseServiceHandle(service);
                let _ = CloseServiceHandle(scm);
            }
            return Ok(());
        }
        let win32_code = e.code().0 as u32 & 0xFFFF;
        unsafe {
            let _ = CloseServiceHandle(service);
            let _ = CloseServiceHandle(scm);
        }
        return Err(anyhow!(
            "StartServiceW failed for '{}' (Win32 error {} / 0x{:08X}: {})",
            service_name,
            win32_code,
            e.code().0 as u32,
            e.message()
        ));
    }

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut running = false;
    while Instant::now() < deadline {
        let mut status = SERVICE_STATUS::default();
        if unsafe { QueryServiceStatus(service, &mut status) }.is_ok()
            && status.dwCurrentState == SERVICE_RUNNING
        {
            running = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }

    unsafe {
        let _ = CloseServiceHandle(service);
        let _ = CloseServiceHandle(scm);
    }

    if !running {
        warn!(
            "Service '{}' started but did not report SERVICE_RUNNING within 10s.",
            service_name
        );
    } else {
        info!("Driver service '{}' is running.", service_name);
    }
    Ok(())
}

// ─── Dynamic signtool lookup & test-mode signing ────────────────────

/// Find the newest x64 `signtool.exe` under Windows Kits 10 bin directory.
pub fn find_signtool() -> Option<PathBuf> {
    let bin_root = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let entries = std::fs::read_dir(bin_root).ok()?;

    let mut versions: Vec<(String, PathBuf)> = entries
        .filter_map(|e| e.ok())
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with("10.") {
                return None;
            }
            let candidate = entry.path().join("x64").join("signtool.exe");
            if candidate.exists() {
                Some((name, candidate))
            } else {
                None
            }
        })
        .collect();

    versions.sort_by(|a, b| parse_version_tuple(&b.0).cmp(&parse_version_tuple(&a.0)));
    versions.into_iter().next().map(|(_, p)| p)
}

fn parse_version_tuple(v: &str) -> Vec<u32> {
    v.split('.').map(|part| part.parse::<u32>().unwrap_or(0)).collect()
}

fn bytes_to_hex_upper(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0F) as usize] as char);
    }
    s
}

fn hex_to_bytes(hex: &str) -> Option<Vec<u8>> {
    let clean: String = hex.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if clean.len() % 2 != 0 || clean.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(clean.len() / 2);
    let b = clean.as_bytes();
    for i in (0..b.len()).step_by(2) {
        let hi = (b[i] as char).to_digit(16)? as u8;
        let lo = (b[i + 1] as char).to_digit(16)? as u8;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn cert_ctx_sha1(ctx: *const windows::Win32::Security::Cryptography::CERT_CONTEXT) -> Option<[u8; 20]> {
    use windows::Win32::Security::Cryptography::{CertGetCertificateContextProperty, CERT_HASH_PROP_ID};
    let mut sha1 = [0u8; 20];
    let mut len = sha1.len() as u32;
    let ok = unsafe {
        CertGetCertificateContextProperty(
            ctx,
            CERT_HASH_PROP_ID,
            Some(sha1.as_mut_ptr() as *mut _),
            &mut len,
        )
    };
    if ok.is_ok() && len == 20 {
        Some(sha1)
    } else {
        None
    }
}

fn decode_cer_to_der(raw: &[u8]) -> Option<Vec<u8>> {
    use windows::Win32::Security::Cryptography::{CryptStringToBinaryA, CRYPT_STRING_BASE64HEADER};
    if raw.starts_with(b"-----BEGIN") {
        let mut der_len = 0u32;
        let ok = unsafe {
            CryptStringToBinaryA(
                raw,
                CRYPT_STRING_BASE64HEADER,
                None,
                &mut der_len,
                None,
                None,
            )
        };
        if ok.is_err() || der_len == 0 {
            return None;
        }
        let mut der = vec![0u8; der_len as usize];
        let ok2 = unsafe {
            CryptStringToBinaryA(
                raw,
                CRYPT_STRING_BASE64HEADER,
                Some(der.as_mut_ptr()),
                &mut der_len,
                None,
                None,
            )
        };
        if ok2.is_err() {
            return None;
        }
        der.truncate(der_len as usize);
        Some(der)
    } else {
        Some(raw.to_vec())
    }
}

fn find_nova_test_cert_thumbprint() -> Result<String> {
    use windows::Win32::Security::Cryptography::{
        CertCloseStore, CertEnumCertificatesInStore, CertFreeCertificateContext,
        CertGetCertificateContextProperty, CertGetNameStringW, CertOpenStore,
        CERT_KEY_PROV_INFO_PROP_ID, CERT_NAME_SIMPLE_DISPLAY_TYPE, CERT_QUERY_ENCODING_TYPE,
        CERT_STORE_OPEN_EXISTING_FLAG, CERT_STORE_PROV_SYSTEM_W, CERT_SYSTEM_STORE_CURRENT_USER_ID,
        CERT_SYSTEM_STORE_LOCATION_SHIFT, PKCS_7_ASN_ENCODING, X509_ASN_ENCODING,
    };

    let store_name = to_wide_null("My");
    let flags = CERT_STORE_OPEN_EXISTING_FLAG
        | windows::Win32::Security::Cryptography::CERT_OPEN_STORE_FLAGS(
            CERT_SYSTEM_STORE_CURRENT_USER_ID << CERT_SYSTEM_STORE_LOCATION_SHIFT,
        );
    let store = unsafe {
        CertOpenStore(
            CERT_STORE_PROV_SYSTEM_W,
            CERT_QUERY_ENCODING_TYPE(X509_ASN_ENCODING.0 | PKCS_7_ASN_ENCODING.0),
            None,
            flags,
            Some(store_name.as_ptr() as *const _),
        )
    }
    .context("Failed to open CurrentUser\\My certificate store")?;

    let mut best: Option<(i64, String)> = None;
    let mut prev: *const windows::Win32::Security::Cryptography::CERT_CONTEXT = std::ptr::null();
    loop {
        let ctx = unsafe { CertEnumCertificatesInStore(store, Some(prev)) };
        if ctx.is_null() {
            break;
        }
        prev = ctx;

        let mut name_buf = [0u16; 256];
        let name_len = unsafe {
            CertGetNameStringW(
                ctx,
                CERT_NAME_SIMPLE_DISPLAY_TYPE,
                0,
                None,
                Some(&mut name_buf),
            )
        };
        let subject = if name_len > 1 {
            String::from_utf16_lossy(&name_buf[..(name_len as usize - 1)])
        } else {
            String::new()
        };
        if !subject.contains("NovaCacheTest") {
            continue;
        }

        let mut prov_len = 0u32;
        let has_key = unsafe {
            CertGetCertificateContextProperty(ctx, CERT_KEY_PROV_INFO_PROP_ID, None, &mut prov_len)
        }
        .is_ok();
        if !has_key {
            continue;
        }

        if let Some(sha1) = cert_ctx_sha1(ctx) {
            let not_after = unsafe {
                let ft = (*(*ctx).pCertInfo).NotAfter;
                ((ft.dwHighDateTime as i64) << 32) | (ft.dwLowDateTime as u32 as i64)
            };
            if best.as_ref().map(|(t, _)| not_after > *t).unwrap_or(true) {
                best = Some((not_after, bytes_to_hex_upper(&sha1)));
            }
        }
    }
    if !prev.is_null() {
        unsafe {
            let _ = CertFreeCertificateContext(Some(prev));
        }
    }
    unsafe {
        let _ = CertCloseStore(store, 0);
    }

    best.map(|(_, tp)| tp).ok_or_else(|| {
        anyhow!(
            "No 'NovaCacheTest' code-signing certificate with a private key found in CurrentUser\\My"
        )
    })
}

pub fn find_bundled_cert(driver_path: &Path) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(dir) = driver_path.parent() {
        candidates.push(dir.join("NovaCache.cer"));
        candidates.push(dir.join("NovaCacheTest.cer"));
        if let Some(p1) = dir.parent() {
            candidates.push(p1.join("NovaCache.cer"));
            if let Some(p2) = p1.parent() {
                candidates.push(p2.join("NovaCache.cer"));
                if let Some(p3) = p2.parent() {
                    candidates.push(p3.join("NovaCache.cer"));
                }
            }
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("NovaCache.cer"));
            candidates.push(dir.join("NovaCacheTest.cer"));
            if let Some(p1) = dir.parent() {
                candidates.push(p1.join("NovaCache.cer"));
                if let Some(p2) = p1.parent() {
                    candidates.push(p2.join("NovaCache.cer"));
                }
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("NovaCache.cer"));
        candidates.push(cwd.join("NovaCacheTest.cer"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn read_cer_thumbprint(cer_path: &Path) -> Option<String> {
    use windows::Win32::Security::Cryptography::{
        CertCreateCertificateContext, CertFreeCertificateContext, PKCS_7_ASN_ENCODING,
        X509_ASN_ENCODING,
    };
    let raw = std::fs::read(cer_path).ok()?;
    let der = decode_cer_to_der(&raw)?;
    let ctx = unsafe {
        CertCreateCertificateContext(X509_ASN_ENCODING | PKCS_7_ASN_ENCODING, &der)
    };
    if ctx.is_null() {
        return None;
    }
    let sha1 = cert_ctx_sha1(ctx);
    unsafe {
        let _ = CertFreeCertificateContext(Some(ctx));
    }
    sha1.map(|s| bytes_to_hex_upper(&s))
}

pub fn install_cert_to_machine_stores(cer_path: &Path) -> Result<String> {
    use windows::Win32::Security::Cryptography::{
        CertAddEncodedCertificateToStore, CertCloseStore, CertOpenStore,
        CERT_QUERY_ENCODING_TYPE, CERT_STORE_ADD_REPLACE_EXISTING, CERT_STORE_PROV_SYSTEM_W,
        CERT_SYSTEM_STORE_LOCAL_MACHINE_ID, CERT_SYSTEM_STORE_LOCATION_SHIFT, PKCS_7_ASN_ENCODING,
        X509_ASN_ENCODING,
    };

    if !cer_path.is_file() {
        return Err(anyhow!("Certificate file not found: {}", cer_path.display()));
    }
    let raw = std::fs::read(cer_path)
        .with_context(|| format!("Failed to read certificate file {}", cer_path.display()))?;
    let der = decode_cer_to_der(&raw)
        .ok_or_else(|| anyhow!("Failed to decode certificate {}", cer_path.display()))?;
    let thumbprint = read_cer_thumbprint(cer_path)
        .ok_or_else(|| anyhow!("Failed to read thumbprint from {}", cer_path.display()))?;

    let enc = X509_ASN_ENCODING | PKCS_7_ASN_ENCODING;
    let flags = windows::Win32::Security::Cryptography::CERT_OPEN_STORE_FLAGS(
        CERT_SYSTEM_STORE_LOCAL_MACHINE_ID << CERT_SYSTEM_STORE_LOCATION_SHIFT,
    );
    for store_name in ["Root", "TrustedPublisher"] {
        let name_w = to_wide_null(store_name);
        let store = unsafe {
            CertOpenStore(
                CERT_STORE_PROV_SYSTEM_W,
                CERT_QUERY_ENCODING_TYPE(enc.0),
                None,
                flags,
                Some(name_w.as_ptr() as *const _),
            )
        }
        .with_context(|| format!("Failed to open LocalMachine\\{}", store_name))?;
        let add_res = unsafe {
            CertAddEncodedCertificateToStore(
                store,
                enc,
                &der,
                CERT_STORE_ADD_REPLACE_EXISTING,
                None,
            )
        };
        unsafe {
            let _ = CertCloseStore(store, 0);
        }
        add_res.with_context(|| format!("Failed to add certificate to LocalMachine\\{}", store_name))?;
    }
    let _ = reg_set_sz(NOVA_REG_KEY, NOVA_INSTALLED_CERT_VAL, &thumbprint);
    info!(
        "Installed Nova Cache certificate {} into LocalMachine\\Root and TrustedPublisher",
        thumbprint
    );
    Ok(thumbprint)
}

pub fn remove_managed_cert_from_machine_stores() -> Result<()> {
    use windows::Win32::Security::Cryptography::{
        CertCloseStore, CertDeleteCertificateFromStore, CertFindCertificateInStore, CertOpenStore,
        CERT_FIND_HASH, CERT_QUERY_ENCODING_TYPE, CERT_STORE_PROV_SYSTEM_W,
        CERT_SYSTEM_STORE_LOCAL_MACHINE_ID, CERT_SYSTEM_STORE_LOCATION_SHIFT, CRYPT_INTEGER_BLOB,
        PKCS_7_ASN_ENCODING, X509_ASN_ENCODING,
    };

    let Some(thumbprint) = get_installed_cert_thumbprint() else {
        info!("No managed Nova Cache certificate thumbprint recorded; skipping cert removal.");
        return Ok(());
    };
    let Some(mut sha1_bytes) = hex_to_bytes(&thumbprint) else {
        let _ = reg_delete_value_hklm(NOVA_REG_KEY, NOVA_INSTALLED_CERT_VAL);
        return Ok(());
    };
    let blob = CRYPT_INTEGER_BLOB {
        cbData: sha1_bytes.len() as u32,
        pbData: sha1_bytes.as_mut_ptr(),
    };
    let enc = X509_ASN_ENCODING | PKCS_7_ASN_ENCODING;
    let flags = windows::Win32::Security::Cryptography::CERT_OPEN_STORE_FLAGS(
        CERT_SYSTEM_STORE_LOCAL_MACHINE_ID << CERT_SYSTEM_STORE_LOCATION_SHIFT,
    );
    let mut errors = Vec::new();
    for store_name in ["Root", "TrustedPublisher"] {
        let name_w = to_wide_null(store_name);
        let store = match unsafe {
            CertOpenStore(
                CERT_STORE_PROV_SYSTEM_W,
                CERT_QUERY_ENCODING_TYPE(enc.0),
                None,
                flags,
                Some(name_w.as_ptr() as *const _),
            )
        } {
            Ok(s) => s,
            Err(e) => {
                errors.push(format!("{}: {:?}", store_name, e));
                continue;
            }
        };
        let found = unsafe {
            CertFindCertificateInStore(
                store,
                enc,
                0,
                CERT_FIND_HASH,
                Some(&blob as *const _ as *const _),
                None,
            )
        };
        if !found.is_null() {
            if let Err(e) = unsafe { CertDeleteCertificateFromStore(found) } {
                warn!(
                    "CertDeleteCertificateFromStore failed for {} in {}: {:?}",
                    thumbprint, store_name, e
                );
                errors.push(format!("{}: {:?}", store_name, e));
            } else {
                info!(
                    "Removed certificate {} from LocalMachine\\{}",
                    thumbprint, store_name
                );
            }
        }
        unsafe {
            let _ = CertCloseStore(store, 0);
        }
    }
    let _ = reg_delete_value_hklm(NOVA_REG_KEY, NOVA_INSTALLED_CERT_VAL);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(anyhow!("Certificate removal had warnings: {}", errors.join("; ")))
    }
}

fn reg_set_sz_hkcu(subkey: &str, value_name: &str, value: &str) -> Result<()> {
    let subkey_w = to_wide_null(subkey);
    let value_w = to_wide_null(value_name);
    let data_w = to_wide_null(value);
    let mut hkey = HKEY::default();
    unsafe {
        let status = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            0,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        );
        if status.is_err() {
            return Err(anyhow!("RegCreateKeyExW(HKCU) failed for '{}': {:?}", subkey, status));
        }
        let byte_slice = std::slice::from_raw_parts(
            data_w.as_ptr() as *const u8,
            data_w.len() * std::mem::size_of::<u16>(),
        );
        let set_status = RegSetValueExW(
            hkey,
            PCWSTR(value_w.as_ptr()),
            0,
            REG_SZ,
            Some(byte_slice),
        );
        let _ = RegCloseKey(hkey);
        if set_status.is_err() {
            return Err(anyhow!("RegSetValueExW(HKCU) failed for '{}\\{}': {:?}", subkey, value_name, set_status));
        }
    }
    Ok(())
}

fn reg_delete_value_hklm(subkey: &str, value_name: &str) -> Result<()> {
    let subkey_w = to_wide_null(subkey);
    let value_w = to_wide_null(value_name);
    let mut hkey = HKEY::default();
    unsafe {
        let status = RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey_w.as_ptr()),
            0,
            KEY_WRITE,
            &mut hkey,
        );
        if status.is_err() {
            return Ok(());
        }
        let _ = RegDeleteValueW(hkey, PCWSTR(value_w.as_ptr()));
        let _ = RegCloseKey(hkey);
    }
    Ok(())
}

fn is_authenticode_valid(path: &Path) -> bool {
    use windows::Win32::Security::WinTrust::{
        WinVerifyTrust, WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0,
        WINTRUST_FILE_INFO, WTD_CHOICE_FILE, WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE,
        WTD_STATEACTION_VERIFY, WTD_UI_NONE,
    };

    let wide = to_wide_null(&path.to_string_lossy());
    let mut file_info = WINTRUST_FILE_INFO {
        cbStruct: std::mem::size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: PCWSTR(wide.as_ptr()),
        ..Default::default()
    };
    let mut data = WINTRUST_DATA {
        cbStruct: std::mem::size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 {
            pFile: &mut file_info,
        },
        dwStateAction: WTD_STATEACTION_VERIFY,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    let status = unsafe {
        WinVerifyTrust(
            windows::Win32::Foundation::HWND::default(),
            &mut action,
            &mut data as *mut _ as *mut _,
        )
    };
    data.dwStateAction = WTD_STATEACTION_CLOSE;
    unsafe {
        let _ = WinVerifyTrust(
            windows::Win32::Foundation::HWND::default(),
            &mut action,
            &mut data as *mut _ as *mut _,
        );
    }
    status == 0
}

fn run_bcdedit_testsigning(enable: bool) -> Result<()> {
    let val = if enable { "on" } else { "off" };
    let out = Command::new("bcdedit.exe")
        .creation_flags(CREATE_NO_WINDOW)
        .args(["/set", "{current}", "testsigning", val])
        .output()
        .context("Failed to execute bcdedit.exe (run as Administrator)")?;
    if !out.status.success() {
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(anyhow!(
            "bcdedit /set {{current}} testsigning {} failed: {} {}",
            val,
            stdout.trim(),
            stderr.trim()
        ));
    }
    Ok(())
}

fn trigger_reboot(reason: &str) -> Result<()> {
    let out = Command::new("shutdown.exe")
        .creation_flags(CREATE_NO_WINDOW)
        .args(["/r", "/t", "5", "/c", reason])
        .output()
        .context("Failed to launch shutdown.exe")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(anyhow!("shutdown /r failed: {}", stderr.trim()));
    }
    Ok(())
}

fn trigger_reboot_to_uefi(reason: &str) -> Result<()> {
    let out = Command::new("shutdown.exe")
        .creation_flags(CREATE_NO_WINDOW)
        .args(["/r", "/fw", "/t", "5", "/c", reason])
        .output()
        .context("Failed to launch shutdown.exe")?;
    if !out.status.success() {
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let detail = format!("{} {}", stdout.trim(), stderr.trim()).trim().to_string();
        return Err(anyhow!(
            "Windows/firmware did not accept automatic reboot into BIOS/UEFI ({}). Restart manually and press Del, F2, F10, or F12 during startup to enter BIOS/UEFI setup.",
            detail
        ));
    }
    Ok(())
}

/// Schedule Nova Cache GUI to reopen once after booting back into Windows and reboot
/// directly into BIOS/UEFI firmware setup so the user can disable Secure Boot.
pub fn reboot_to_uefi_firmware(resume_gui_path: Option<&Path>) -> Result<()> {
    if let Some(gui) = resume_gui_path {
        if gui.is_file() {
            let cmd = format!("\"{}\"", gui.to_string_lossy());
            if let Err(e) = reg_set_sz_hkcu(RUN_ONCE_KEY, RUN_ONCE_VAL, &cmd) {
                warn!("Could not register RunOnce resume for GUI: {}", e);
            }
        }
    }
    trigger_reboot_to_uefi(
        "Nova Cache: Restarting into BIOS/UEFI firmware setup to disable Secure Boot",
    )
}

/// Persist Windows Test Mode in the BCD boot store (`HKLM\BCD00000000`) so it stays
/// active across reboots until explicitly disabled in Nova Cache or uninstalled.
/// Requires Administrator privileges and Secure Boot disabled in UEFI.
pub fn enable_persistent_test_mode(
    driver_path: Option<&Path>,
    resume_gui_path: Option<&Path>,
    reboot: bool,
) -> Result<()> {
    if is_secure_boot_enabled() {
        return Err(anyhow!(
            "UEFI Secure Boot is enabled. Disable Secure Boot in BIOS/UEFI first — Windows blocks Test Mode while Secure Boot is active."
        ));
    }

    let lookup_path = driver_path.unwrap_or_else(|| Path::new(r"driver\novacache\Release\Novacache.sys"));
    if let Some(cer_path) = find_bundled_cert(lookup_path) {
        if let Err(e) = install_cert_to_machine_stores(&cer_path) {
            warn!("Could not install bundled cert '{}': {}", cer_path.display(), e);
        }
    }

    run_bcdedit_testsigning(true)?;
    reg_set_dword(NOVA_REG_KEY, NOVA_TEST_MODE_MANAGED_VAL, 1)?;
    info!("Enabled persistent Windows Test Mode (BCD testsigning=on, TestModeManaged=1).");

    if let Some(gui) = resume_gui_path {
        if gui.is_file() {
            let cmd = format!("\"{}\"", gui.to_string_lossy());
            if let Err(e) = reg_set_sz_hkcu(RUN_ONCE_KEY, RUN_ONCE_VAL, &cmd) {
                warn!("Could not register RunOnce resume for GUI: {}", e);
            }
        }
    }

    if reboot {
        trigger_reboot("Nova Cache: Restarting Windows into Test Mode to enable the cache driver")?;
    }
    Ok(())
}

/// Disable Windows Test Mode in BCD, stop the driver, and clear `TestModeManaged`.
pub fn disable_persistent_test_mode(reboot: bool) -> Result<()> {
    let _ = stop_driver_service("Novacache");
    run_bcdedit_testsigning(false)?;
    reg_set_dword(NOVA_REG_KEY, NOVA_TEST_MODE_MANAGED_VAL, 0)?;
    info!("Disabled Windows Test Mode (BCD testsigning=off, TestModeManaged=0).");

    if reboot {
        trigger_reboot("Nova Cache: Restarting Windows to restore normal driver signature mode")?;
    }
    Ok(())
}

/// Stop and remove the minifilter driver, remove the managed certificate, and disable
/// Test Mode if Nova Cache originally enabled it. Returns `true` if Test Mode was turned off.
pub fn uninstall_nova_cache(reboot_if_test_mode_disabled: bool) -> Result<bool> {
    let _ = stop_driver_service("Novacache");
    delete_driver_service("Novacache");
    if let Err(e) = remove_managed_cert_from_machine_stores() {
        warn!("Cert cleanup warning during uninstall: {}", e);
    }

    let disabled_test_mode = if is_test_mode_managed() {
        run_bcdedit_testsigning(false)?;
        reg_set_dword(NOVA_REG_KEY, NOVA_TEST_MODE_MANAGED_VAL, 0)?;
        info!("Uninstall disabled managed Windows Test Mode (testsigning=off).");
        true
    } else {
        info!("Test Mode was not managed by Nova Cache; leaving BCD testsigning unchanged.");
        false
    };

    if disabled_test_mode && reboot_if_test_mode_disabled {
        trigger_reboot("Nova Cache: Restarting Windows after uninstall to disable Test Mode")?;
    }
    Ok(disabled_test_mode)
}

/// Ensure the driver binary carries a valid Authenticode signature.
///
/// 1. If a bundled public certificate (`NovaCache.cer`) exists, ensures it is trusted
///    in `LocalMachine\Root` and `LocalMachine\TrustedPublisher`.
/// 2. Verifies signature via PowerShell `Get-AuthenticodeSignature` (works on any
///    Windows installation without WDK `signtool.exe`).
/// 3. If not yet validly signed, falls back to dev-mode `signtool.exe` + `NovaCacheTest`.
pub fn ensure_driver_signed(driver_path: &Path) -> Result<()> {
    if !driver_path.exists() {
        return Err(anyhow!(
            "Driver binary not found: {}",
            driver_path.display()
        ));
    }

    if let Some(cer_path) = find_bundled_cert(driver_path) {
        if let Err(e) = install_cert_to_machine_stores(&cer_path) {
            warn!("Bundled cert trust installation warning ({}): {}", cer_path.display(), e);
        }
    }

    if is_authenticode_valid(driver_path) {
        info!(
            "Driver binary already has a valid Authenticode signature: {}",
            driver_path.display()
        );
        return Ok(());
    }

    let signtool = find_signtool()
        .ok_or_else(|| anyhow!("Driver is not validly signed and signtool.exe was not found under Windows Kits\\10\\bin\\*\\x64"))?;

    let thumbprint = find_nova_test_cert_thumbprint()?;
    info!(
        "Signing driver '{}' with thumbprint {} using {}...",
        driver_path.display(),
        thumbprint,
        signtool.display()
    );

    let sign = Command::new(&signtool)
        .creation_flags(CREATE_NO_WINDOW)
        .arg("sign")
        .arg("/fd")
        .arg("SHA256")
        .arg("/sha1")
        .arg(&thumbprint)
        .arg(driver_path)
        .output()
        .context("Failed to execute signtool sign")?;

    if !sign.status.success() {
        let stdout = String::from_utf8_lossy(&sign.stdout);
        let stderr = String::from_utf8_lossy(&sign.stderr);
        return Err(anyhow!(
            "signtool sign failed: {} {}",
            stdout.trim(),
            stderr.trim()
        ));
    }

    info!("Driver signed successfully with {}.", thumbprint);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_boot_and_integrity_queries_do_not_panic() {
        let _dse = is_dse_enabled();
        let _tm = is_test_mode();
        let _tm_reg = is_test_mode_registry();
        let _hvci = is_hvci_enabled();
        let _vbs = is_vbs_enabled();
        let _sb = is_secure_boot_enabled();
        let _managed = is_test_mode_managed();
        let _cer = find_bundled_cert(Path::new(r"driver\novacache\Release\Novacache.sys"));
        let build = get_windows_build_number();
        assert!(build.is_some());
    }

    #[test]
    fn test_find_signtool_returns_x64_binary_if_installed() {
        if let Some(path) = find_signtool() {
            assert!(path.exists());
            assert!(path
                .to_string_lossy()
                .to_ascii_lowercase()
                .ends_with(r"x64\signtool.exe"));
        }
    }

    #[test]
    fn test_version_tuple_ordering() {
        assert!(parse_version_tuple("10.0.28000.0") > parse_version_tuple("10.0.26100.0"));
        assert!(parse_version_tuple("10.0.26100.0") > parse_version_tuple("10.0.19041.0"));
    }
}
