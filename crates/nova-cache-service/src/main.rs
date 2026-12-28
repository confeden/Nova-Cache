pub mod driver_loader;
pub mod drive_manager;
pub mod flush_thread;
pub mod hdd_defrag;
mod ipc;
pub mod journal;
mod orchestrator;
mod perf_tracker;
pub mod l2_rebalancer;
pub mod l2_writer;
pub mod launch_replay;
pub mod memory_balloon;
pub mod prefetch;
pub mod prefetch_telemetry;
mod service;
pub mod usn_tracker;

use anyhow::Result;
use std::env;
use tracing::{error, info, Level};
use tracing_subscriber::FmtSubscriber;

fn set_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let msg = format!("{}", info);
        if std::fs::write("panic.txt", &msg).is_err() {
            let pd = std::path::PathBuf::from(r"C:\ProgramData\NovaCache");
            let _ = std::fs::create_dir_all(&pd);
            let _ = std::fs::write(pd.join("panic.txt"), msg);
        }
    }));
}

fn open_service_log_file() -> std::fs::File {
    let local_dir = std::path::PathBuf::from("temp");
    if std::fs::create_dir_all(&local_dir).is_ok() {
        if let Ok(f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(local_dir.join("log.txt"))
        {
            return f;
        }
    }
    let pd_dir = std::path::PathBuf::from(r"C:\ProgramData\NovaCache");
    let _ = std::fs::create_dir_all(&pd_dir);
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(pd_dir.join("nova_cache.log"))
        .expect("Failed to open log file in temp/ or ProgramData")
}

#[derive(Clone)]
struct NonBlockingLogWriter {
    tx: std::sync::mpsc::SyncSender<Vec<u8>>,
}

struct LineLogBuffer {
    buf: Vec<u8>,
    tx: std::sync::mpsc::SyncSender<Vec<u8>>,
}

impl std::io::Write for LineLogBuffer {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for LineLogBuffer {
    fn drop(&mut self) {
        if !self.buf.is_empty() {
            let chunk = std::mem::take(&mut self.buf);
            let _ = self.tx.try_send(chunk);
        }
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for NonBlockingLogWriter {
    type Writer = LineLogBuffer;

    fn make_writer(&'a self) -> Self::Writer {
        LineLogBuffer {
            buf: Vec::with_capacity(256),
            tx: self.tx.clone(),
        }
    }
}

struct LogGuard {
    tx: Option<std::sync::mpsc::SyncSender<Vec<u8>>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for LogGuard {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn spawn_non_blocking_logger(file: std::fs::File, capacity: usize) -> (NonBlockingLogWriter, LogGuard) {
    use std::io::Write;
    let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(capacity);
    let handle = std::thread::Builder::new()
        .name("nova-logger".to_string())
        .spawn(move || {
            #[cfg(windows)]
            unsafe {
                use windows::Win32::System::Threading::{
                    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
                };
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
            }
            let mut writer = std::io::BufWriter::with_capacity(64 * 1024, file);
            while let Ok(chunk) = rx.recv() {
                let _ = writer.write_all(&chunk);
                while let Ok(more) = rx.try_recv() {
                    let _ = writer.write_all(&more);
                }
                let _ = writer.flush();
            }
            let _ = writer.flush();
        })
        .ok();
    (
        NonBlockingLogWriter { tx: tx.clone() },
        LogGuard {
            tx: Some(tx),
            handle,
        },
    )
}

fn load_configured_cached_volumes() -> Vec<char> {
    let config_path = std::env::current_dir()
        .map(|d| d.join("config").join("nova_cache.toml"))
        .unwrap_or_default();
    if let Ok(cfg) = nova_cache_core::config::NovaCacheConfig::load(&config_path) {
        return cfg
            .volumes
            .iter()
            .filter(|v| v.enabled)
            .filter_map(|v| v.volume.chars().next())
            .collect();
    }
    Vec::new()
}

fn parse_arg_value(args: &[String], flag: &str) -> Option<std::path::PathBuf> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|pos| args.get(pos + 1))
        .map(std::path::PathBuf::from)
}

fn write_cli_result(result_file: Option<&std::path::Path>, res: &Result<String>) {
    let Some(path) = result_file else {
        return;
    };
    let payload = match res {
        Ok(msg) => format!("OK:{}", msg),
        Err(e) => format!("ERR:{}", e),
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, payload);
}

fn main() -> Result<()> {
    set_panic_hook();
    let args: Vec<String> = env::args().collect();

    if args.iter().any(|a| a == "--hidden") {
        #[cfg(windows)]
        {
            extern "system" {
                fn FreeConsole() -> i32;
            }
            unsafe {
                FreeConsole();
            }
        }
    }

    // CLI utility: enable persistent Windows Test Mode in BCD and optionally reboot
    if args.iter().any(|a| a == "--enable-test-mode") {
        let reboot = args.iter().any(|a| a == "--reboot");
        let resume_gui = parse_arg_value(&args, "--resume-gui");
        let result_file = parse_arg_value(&args, "--result-file");
        let res = driver_loader::enable_persistent_test_mode(None, resume_gui.as_deref(), reboot)
            .map(|()| {
                if reboot {
                    "Test Mode enabled. Your PC will restart automatically in 5 seconds."
                        .to_string()
                } else {
                    "Test Mode enabled in BCD. Restart your PC when ready to finish activation."
                        .to_string()
                }
            });
        write_cli_result(result_file.as_deref(), &res);
        match res {
            Ok(msg) => {
                println!("{}", msg);
                return Ok(());
            }
            Err(e) => {
                eprintln!("{}", e);
                std::process::exit(1);
            }
        }
    }

    // CLI utility: reboot directly into BIOS/UEFI firmware setup
    if args.iter().any(|a| a == "--reboot-uefi") {
        let resume_gui = parse_arg_value(&args, "--resume-gui");
        let result_file = parse_arg_value(&args, "--result-file");
        let res = driver_loader::reboot_to_uefi_firmware(resume_gui.as_deref()).map(|()| {
            "Restarting into BIOS/UEFI setup in 5 seconds. Disable Secure Boot, then Save & Exit."
                .to_string()
        });
        write_cli_result(result_file.as_deref(), &res);
        match res {
            Ok(msg) => {
                println!("{}", msg);
                return Ok(());
            }
            Err(e) => {
                eprintln!("{}", e);
                std::process::exit(1);
            }
        }
    }

    // CLI utility: disable Windows Test Mode in BCD and optionally reboot
    if args.iter().any(|a| a == "--disable-test-mode") {
        let reboot = args.iter().any(|a| a == "--reboot");
        let result_file = parse_arg_value(&args, "--result-file");
        let res = driver_loader::disable_persistent_test_mode(reboot).map(|()| {
            if reboot {
                "Test Mode disabled. Your PC will restart automatically in 5 seconds.".to_string()
            } else {
                "Test Mode disabled in BCD. Restart your PC to return to normal mode.".to_string()
            }
        });
        write_cli_result(result_file.as_deref(), &res);
        match res {
            Ok(msg) => {
                println!("{}", msg);
                return Ok(());
            }
            Err(e) => {
                eprintln!("{}", e);
                std::process::exit(1);
            }
        }
    }

    // CLI utility: uninstall minifilter, remove managed cert, and restore boot mode if managed
    if args.iter().any(|a| a == "--uninstall") {
        let reboot = args.iter().any(|a| a == "--reboot");
        let result_file = parse_arg_value(&args, "--result-file");
        let res = driver_loader::uninstall_nova_cache(reboot).map(|turned_off| {
            format!(
                "Nova Cache uninstalled. Managed Test Mode disabled: {}",
                turned_off
            )
        });
        write_cli_result(result_file.as_deref(), &res);
        match res {
            Ok(msg) => {
                println!("{}", msg);
                return Ok(());
            }
            Err(e) => {
                eprintln!("{}", e);
                std::process::exit(1);
            }
        }
    }

    // CLI utility: inspect a drive's media type, filesystem, cluster size & L2 suitability
    if let Some(pos) = args.iter().position(|a| a == "--inspect-drive") {
        let letter = args
            .get(pos + 1)
            .and_then(|s| s.chars().next())
            .ok_or_else(|| anyhow::anyhow!("Usage: --inspect-drive <Letter>"))?;
        let cached = load_configured_cached_volumes();
        let profile = drive_manager::inspect_drive(letter, &cached)?;
        println!("{}", serde_json::to_string_pretty(&profile)?);
        return Ok(());
    }

    // CLI utility: safely format a non-system, non-cached drive as NTFS 64 KB for Nova Cache L2
    if let Some(pos) = args.iter().position(|a| a == "--format-l2") {
        let letter = args
            .get(pos + 1)
            .and_then(|s| s.chars().next())
            .ok_or_else(|| anyhow::anyhow!("Usage: --format-l2 <Letter> --yes"))?;
        let confirmed = args.iter().any(|a| a == "--yes" || a == "-y");
        let cached = load_configured_cached_volumes();
        let profile = drive_manager::format_l2_drive(letter, None, confirmed, &cached)?;
        println!("{}", serde_json::to_string_pretty(&profile)?);
        return Ok(());
    }

    #[cfg(windows)]
    let _single_instance_mutex = {
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
        use windows::Win32::System::Threading::CreateMutexW;
        let name: Vec<u16> = "Global\\NovaCacheServiceSingleInstance\0"
            .encode_utf16()
            .collect();
        let handle = unsafe { CreateMutexW(None, true, PCWSTR(name.as_ptr())) };
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            return Ok(());
        }
        handle.ok()
    };

    let log_file = open_service_log_file();
    let (log_writer, _log_guard) = spawn_non_blocking_logger(log_file, 2048);
    let file_subscriber = FmtSubscriber::builder()
        .with_max_level(Level::INFO)
        .with_ansi(false)
        .with_writer(log_writer)
        .finish();
    tracing::subscriber::set_global_default(file_subscriber)
        .expect("setting default subscriber failed");

    let console_mode = args.iter().any(|arg| arg == "--console");

    if console_mode {
        info!("Running Nova Cache Service in Console Mode...");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        rt.block_on(async {
            match orchestrator::ServiceOrchestrator::new().await {
                Ok(mut orchestrator) => {
                    info!("Orchestrator initialised. Press Ctrl+C to exit.");
                    let is_test_run = args.iter().any(|arg| arg == "--test-run");
                    let shutdown_flag = orchestrator.shutdown_flag();
                    tokio::select! {
                        _ = tokio::signal::ctrl_c() => {
                            info!("Ctrl+C received, shutting down gracefully...");
                        }
                        _ = async {
                            loop {
                                if shutdown_flag.load(std::sync::atomic::Ordering::Relaxed) {
                                    info!("IPC shutdown requested, shutting down gracefully...");
                                    break;
                                }
                                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                            }
                        } => {}
                        _ = async {
                            if is_test_run {
                                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                                info!("Test run complete. Auto-shutting down...");
                            } else {
                                std::future::pending::<()>().await;
                            }
                        } => {}
                    }
                    if let Err(e) = orchestrator.shutdown().await {
                        error!("Error during orchestrator shutdown: {:?}", e);
                    }
                }
                Err(e) => {
                    error!("Failed to initialise orchestrator: {:?}", e);
                    std::process::exit(1);
                }
            }
        });
        // Prevent a blocked IPC ConnectNamedPipe worker thread from stalling process exit.
        rt.shutdown_timeout(std::time::Duration::from_secs(2));
    } else {
        // Run as Windows Service
        if let Err(e) = service::run_service() {
            error!("Windows Service stopped with error: {:?}", e);
            std::process::exit(1);
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_arg_value_and_write_cli_result() {
        let args = vec![
            "nova-cache-service.exe".to_string(),
            "--reboot-uefi".to_string(),
            "--resume-gui".to_string(),
            r"C:\Nova\nova-cache-gui.exe".to_string(),
            "--result-file".to_string(),
            r"C:\Temp\res.txt".to_string(),
        ];
        assert_eq!(
            parse_arg_value(&args, "--resume-gui"),
            Some(std::path::PathBuf::from(r"C:\Nova\nova-cache-gui.exe"))
        );
        assert_eq!(
            parse_arg_value(&args, "--result-file"),
            Some(std::path::PathBuf::from(r"C:\Temp\res.txt"))
        );
        assert_eq!(parse_arg_value(&args, "--missing"), None);

        let dir = std::env::temp_dir().join("nova_svc_cli_result_test");
        let _ = std::fs::remove_dir_all(&dir);
        let ok_file = dir.join("ok.txt");
        let err_file = dir.join("err.txt");

        write_cli_result(Some(&ok_file), &Ok("done".to_string()));
        assert_eq!(std::fs::read_to_string(&ok_file).unwrap(), "OK:done");

        write_cli_result(Some(&err_file), &Err(anyhow::anyhow!("boom")));
        assert_eq!(std::fs::read_to_string(&err_file).unwrap(), "ERR:boom");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_non_blocking_log_writer_writes_and_never_blocks() {
        use std::io::Write;
        use tracing_subscriber::fmt::MakeWriter;

        let dir = std::env::temp_dir().join("nova_nb_logger_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.log");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&path)
            .unwrap();

        let (writer, guard) = spawn_non_blocking_logger(file, 64);
        {
            let mut w1 = writer.make_writer();
            w1.write_all(b"line-one\n").unwrap();
        }
        {
            let mut w2 = writer.make_writer();
            w2.write_all(b"line-two\n").unwrap();
        }
        drop(writer);
        drop(guard);

        let contents = std::fs::read_to_string(&path).unwrap();
        assert_eq!(contents, "line-one\nline-two\n");
        let _ = std::fs::remove_dir_all(&dir);

        // Full channel with no consumer must never block
        let (tx, _rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(4);
        let full_writer = NonBlockingLogWriter { tx };
        for i in 0..32 {
            let mut w = full_writer.make_writer();
            writeln!(w, "msg-{}", i).unwrap();
        }
    }
}
