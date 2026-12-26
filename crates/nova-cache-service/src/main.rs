pub mod driver_loader;
pub mod drive_manager;
pub mod flush_thread;
mod ipc;
pub mod journal;
mod migration;
mod orchestrator;
mod perf_tracker;
pub mod l2_rebalancer;
pub mod l2_writer;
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

#[tokio::main]
async fn main() -> Result<()> {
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
        let resume_gui = args
            .iter()
            .position(|a| a == "--resume-gui")
            .and_then(|pos| args.get(pos + 1))
            .map(std::path::PathBuf::from);
        driver_loader::enable_persistent_test_mode(None, resume_gui.as_deref(), reboot)?;
        println!("Persistent Windows Test Mode enabled.");
        return Ok(());
    }

    // CLI utility: disable Windows Test Mode in BCD and optionally reboot
    if args.iter().any(|a| a == "--disable-test-mode") {
        let reboot = args.iter().any(|a| a == "--reboot");
        driver_loader::disable_persistent_test_mode(reboot)?;
        println!("Windows Test Mode disabled.");
        return Ok(());
    }

    // CLI utility: uninstall minifilter, remove managed cert, and restore boot mode if managed
    if args.iter().any(|a| a == "--uninstall") {
        let reboot = args.iter().any(|a| a == "--reboot");
        let turned_off = driver_loader::uninstall_nova_cache(reboot)?;
        println!(
            "Nova Cache uninstalled. Managed Test Mode disabled: {}",
            turned_off
        );
        return Ok(());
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

    let log_file = open_service_log_file();
    let file_subscriber = FmtSubscriber::builder()
        .with_max_level(Level::INFO)
        .with_ansi(false)
        .with_writer(std::sync::Mutex::new(log_file))
        .finish();
    tracing::subscriber::set_global_default(file_subscriber)
        .expect("setting default subscriber failed");

    let console_mode = args.iter().any(|arg| arg == "--console");

    if console_mode {
        info!("Running Nova Cache Service in Console Mode...");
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
                            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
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
    } else {
        // Run as Windows Service
        if let Err(e) = service::run_service() {
            error!("Windows Service stopped with error: {:?}", e);
            std::process::exit(1);
        }
    }

    Ok(())
}
