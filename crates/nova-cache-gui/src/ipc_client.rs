use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use windows::core::PCWSTR;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

pub const PIPE_NAME: &str = r"\\.\pipe\NovaCacheIpc";

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcRequest {
    GetStats,
    GetConfig,
    SetConfig {
        l1_size_mb: Option<u64>,
        l2_size_gb: Option<u64>,
    },
    SetL2Backends {
        paths: Vec<String>,
    },
    GetVolumes,
    AddVolume {
        volume: String,
        enabled: Option<bool>,
    },
    RemoveVolume {
        volume: String,
    },
    SetVolumeEnabled {
        volume: String,
        enabled: bool,
    },
    SetWriteBack {
        enabled: bool,
    },
    GetFlushStatus,
    FlushNow,
    FormatL2Drive {
        drive: String,
        confirm: bool,
    },
    AddL2Backend {
        path: String,
        size_gb: u32,
    },
    RemoveL2Backend {
        backend_id: u8,
        safe_drain: Option<bool>,
    },
    ResizeL2Backend {
        backend_id: u8,
        size_gb: u32,
    },
    DetachL2Backend {
        backend_id: u8,
    },
    ReattachL2Backend {
        backend_id: u8,
    },
    GetL2Topology,
    DetachL2,
    ReattachL2,
    Shutdown,
}

#[derive(Debug, Deserialize)]
pub struct IpcResponse {
    pub status: String,
    pub data: Option<serde_json::Value>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct AppStats {
    pub hits_t1: u64,
    pub hits_t2: u64,
    pub misses: u64,
    pub ghost_hits_b1: u64,
    pub ghost_hits_b2: u64,
    pub evictions: u64,
    pub perf_multiplier: f64,
    pub hdd_read_latency_us: f64,
    pub hdd_write_latency_us: f64,
    pub l1_read_latency_us: f64,
    pub driver_cache_hits: u64,
    pub driver_total_reads: u64,
    pub driver_total_writes: u64,
    pub l2_block_count: u64,
    pub l1_block_count: u64,
    pub l1_total_blocks: u64,
    pub l2_total_blocks: u64,
    pub l2_state: String,
    pub l2_media_kind: String,
    pub l2_compressed_blocks: u64,
    pub l2_bytes_saved: u64,
}

#[derive(Debug, Clone, Default)]
pub struct AppConfig {
    pub l1_size_mb: u32,
    pub l2_size_gb: u32,
    pub block_size_kb: u32,
    pub l2_path: String,
    pub l2_backends: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct AppFlushStatus {
    pub write_back_enabled: bool,
    pub dirty_blocks: u64,
    pub driver_dirty_count: u64,
    pub journal_uncommitted: u64,
}

#[derive(Debug, Clone, Default)]
pub struct L2BackendTelemetry {
    pub id: u8,
    pub path: String,
    pub size_gb: u32,
    pub media_kind: String,
    pub removable: bool,
    pub state: String,
    pub role: String,
    pub share_pct: f64,
    pub seq_read_mbps: f64,
    pub seq_write_mbps: f64,
    pub rand_read_latency_us: f64,
    pub live_read_latency_us: f64,
    pub free_slots: usize,
    pub total_slots: usize,
}

#[derive(Debug, Clone, Default)]
pub struct RebalanceStatus {
    pub active: bool,
    pub moved_blocks: u64,
    pub total_candidates: u64,
    pub reason: String,
}

#[derive(Debug, Clone, Default)]
pub struct VolumeInfo {
    pub volume: String,
    pub enabled: bool,
    pub reads: u64,
    pub hits: u64,
    pub hit_rate_pct: f64,
    pub seq_ratio_pct: f64,
    pub l2_blocks: u64,
    pub workload_profile: String,
}

pub enum IpcCommand {
    RetryLaunchService,
    SetConfig { l1: Option<u64>, l2: Option<u64> },
    SetL2Backends { paths: Vec<String> },
    AddL2Backend { path: String, size_gb: u32 },
    RemoveL2Backend { backend_id: u8, safe_drain: bool },
    ResizeL2Backend { backend_id: u8, size_gb: u32 },
    DetachL2Backend { backend_id: u8 },
    ReattachL2Backend { backend_id: u8 },
    AddVolume { volume: String },
    RemoveVolume { volume: String },
    SetVolumeEnabled { volume: String, enabled: bool },
    SetWriteBack { enabled: bool },
    FlushNow,
    FormatL2Drive { drive: String },
    DetachL2,
    ReattachL2,
    Disconnect,
    Shutdown,
}

pub struct SharedAppState {
    pub connected: bool,
    pub stats: AppStats,
    pub config: AppConfig,
    pub volumes: Vec<VolumeInfo>,
    pub flush_status: AppFlushStatus,
    pub l2_topology: Vec<L2BackendTelemetry>,
    pub estimated_makespan_us: f64,
    pub rebalance: RebalanceStatus,
    pub error_msg: Option<String>,
    pub status_msg: Option<(String, bool)>,
}

fn strip_verbatim(path: PathBuf) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(stripped) = s.strip_prefix(r"\\?\") {
        PathBuf::from(stripped)
    } else {
        path
    }
}

pub fn find_service_exe() -> Option<PathBuf> {
    let exe_path = std::env::current_exe().ok()?;
    let exe_dir = exe_path.parent()?;
    let local_svc = exe_dir.join("nova-cache-service.exe");
    if local_svc.exists() {
        return local_svc.canonicalize().ok().map(strip_verbatim);
    }
    let release_svc = exe_dir.join(r"..\..\target\release\nova-cache-service.exe");
    if release_svc.exists() {
        return release_svc.canonicalize().ok().map(strip_verbatim);
    }
    None
}

pub fn find_project_root() -> Option<PathBuf> {
    let exe_path = std::env::current_exe().ok()?;
    let exe_dir = exe_path.parent()?;
    for candidate in [
        exe_dir.to_path_buf(),
        exe_dir.join(".."),
        exe_dir.join(r"..\.."),
    ] {
        let root = candidate.canonicalize().unwrap_or(candidate);
        let root = strip_verbatim(root);
        if root.join("config").join("nova_cache.toml").exists() {
            return Some(root);
        }
    }
    std::env::current_dir().ok().map(strip_verbatim)
}

pub fn launch_service_elevated(service_path: &PathBuf) -> bool {
    let clean_svc = strip_verbatim(service_path.clone());
    let path_wide: Vec<u16> = OsStr::new(clean_svc.to_string_lossy().as_ref())
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let verb_wide: Vec<u16> = OsStr::new("runas")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let args_wide: Vec<u16> = OsStr::new("--console --hidden")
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
        result.0 as isize > 32
    }
}

pub fn run_ipc_worker(
    state: Arc<Mutex<SharedAppState>>,
    command_rx: Receiver<IpcCommand>,
    auto_launch_service: bool,
) {
    let service_launched = Arc::new(AtomicBool::new(!auto_launch_service));
    let mut reconnect_pause_until: Option<Instant> = None;

    loop {
        loop {
            match command_rx.try_recv() {
                Ok(IpcCommand::RetryLaunchService) => {
                    reconnect_pause_until = None;
                    service_launched.store(false, Ordering::Relaxed);
                }
                Ok(IpcCommand::Disconnect) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    return;
                }
                Ok(_) => {}
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
            }
        }

        if reconnect_pause_until.is_some_and(|until| Instant::now() < until) {
            thread::sleep(Duration::from_millis(200));
            continue;
        }

        let mut pipe = match OpenOptions::new().read(true).write(true).open(PIPE_NAME) {
            Ok(p) => p,
            Err(_) => {
                {
                    let mut lock = state.lock().unwrap_or_else(|e| e.into_inner());
                    lock.connected = false;
                    if !service_launched.load(Ordering::Relaxed) {
                        lock.error_msg = Some("Starting Nova Cache service...".into());
                    } else {
                        lock.error_msg = Some(
                            "Could not connect to Nova Cache service. Start it or check temp/log.txt."
                                .into(),
                        );
                    }
                }

                if !service_launched.load(Ordering::Relaxed) {
                    if let Some(svc_path) = find_service_exe() {
                        tracing::info!("Attempting to launch service: {}", svc_path.display());
                        if launch_service_elevated(&svc_path) {
                            tracing::info!("Service launch requested. Waiting for IPC pipe...");
                            service_launched.store(true, Ordering::Relaxed);
                        } else {
                            tracing::error!("Failed to launch service");
                            let mut lock = state.lock().unwrap_or_else(|e| e.into_inner());
                            lock.error_msg =
                                Some("Failed to start service. Run as administrator.".into());
                            service_launched.store(true, Ordering::Relaxed);
                        }
                    } else {
                        let mut lock = state.lock().unwrap_or_else(|e| e.into_inner());
                        lock.error_msg = Some("Service executable not found.".into());
                        service_launched.store(true, Ordering::Relaxed);
                    }
                }

                thread::sleep(Duration::from_millis(300));
                continue;
            }
        };

        let pipe_clone = match pipe.try_clone() {
            Ok(c) => c,
            Err(e) => {
                tracing::error!("Failed to clone pipe handle: {:?}", e);
                thread::sleep(Duration::from_millis(200));
                continue;
            }
        };

        {
            let mut lock = state.lock().unwrap_or_else(|e| e.into_inner());
            lock.connected = true;
            lock.error_msg = None;
        }

        let mut reader = BufReader::new(pipe_clone);
        let mut response_line = String::new();

        if let Err(e) = query_config(&mut pipe, &mut reader, &mut response_line, &state) {
            tracing::error!("Failed to query initial config: {:?}", e);
            continue;
        }
        if let Err(e) = query_l2_backends(&mut pipe, &mut reader, &mut response_line, &state) {
            tracing::error!("Failed to query initial l2 backends: {:?}", e);
        }
        if let Err(e) = query_volumes(&mut pipe, &mut reader, &mut response_line, &state) {
            tracing::error!("Failed to query initial volumes: {:?}", e);
        }

        let mut last_query = Instant::now() - Duration::from_secs(1);
        let mut last_flush_query = Instant::now() - Duration::from_secs(3);

        'connected: loop {
            loop {
                let cmd = match command_rx.try_recv() {
                    Ok(cmd) => cmd,
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
                };
                match cmd {
                    IpcCommand::RetryLaunchService => {}
                    IpcCommand::SetConfig { l1, l2 } => {
                        let req = IpcRequest::SetConfig {
                            l1_size_mb: l1,
                            l2_size_gb: l2,
                        };
                        if send_and_handle(&mut pipe, &mut reader, &mut response_line, &req, &state)
                            .is_err()
                        {
                            break 'connected;
                        }
                        let _ = query_config(&mut pipe, &mut reader, &mut response_line, &state);
                    }
                    IpcCommand::SetL2Backends { paths } => {
                        let paths_for_local = paths.clone();
                        let req = IpcRequest::SetL2Backends { paths };
                        if send_and_handle(&mut pipe, &mut reader, &mut response_line, &req, &state)
                            .is_err()
                        {
                            break 'connected;
                        }
                        let _ = query_config(&mut pipe, &mut reader, &mut response_line, &state);
                        let mut lock = state.lock().unwrap_or_else(|e| e.into_inner());
                        lock.config.l2_backends = paths_for_local.clone();
                        lock.config.l2_path =
                            paths_for_local.first().cloned().unwrap_or_default();
                    }
                    IpcCommand::AddL2Backend { path, size_gb } => {
                        let req = IpcRequest::AddL2Backend { path, size_gb };
                        if send_and_handle(&mut pipe, &mut reader, &mut response_line, &req, &state)
                            .is_err()
                        {
                            break 'connected;
                        }
                        let _ = query_config(&mut pipe, &mut reader, &mut response_line, &state);
                        let _ = query_l2_backends(&mut pipe, &mut reader, &mut response_line, &state);
                    }
                    IpcCommand::RemoveL2Backend {
                        backend_id,
                        safe_drain,
                    } => {
                        let req = IpcRequest::RemoveL2Backend {
                            backend_id,
                            safe_drain: Some(safe_drain),
                        };
                        if send_and_handle(&mut pipe, &mut reader, &mut response_line, &req, &state)
                            .is_err()
                        {
                            break 'connected;
                        }
                        let _ = query_config(&mut pipe, &mut reader, &mut response_line, &state);
                        let _ = query_l2_backends(&mut pipe, &mut reader, &mut response_line, &state);
                    }
                    IpcCommand::ResizeL2Backend {
                        backend_id,
                        size_gb,
                    } => {
                        let req = IpcRequest::ResizeL2Backend {
                            backend_id,
                            size_gb,
                        };
                        if send_and_handle(&mut pipe, &mut reader, &mut response_line, &req, &state)
                            .is_err()
                        {
                            break 'connected;
                        }
                        let _ = query_config(&mut pipe, &mut reader, &mut response_line, &state);
                        let _ = query_l2_backends(&mut pipe, &mut reader, &mut response_line, &state);
                    }
                    IpcCommand::DetachL2Backend { backend_id } => {
                        let req = IpcRequest::DetachL2Backend { backend_id };
                        if send_and_handle(&mut pipe, &mut reader, &mut response_line, &req, &state)
                            .is_err()
                        {
                            break 'connected;
                        }
                        let _ = query_l2_backends(&mut pipe, &mut reader, &mut response_line, &state);
                    }
                    IpcCommand::ReattachL2Backend { backend_id } => {
                        let req = IpcRequest::ReattachL2Backend { backend_id };
                        if send_and_handle(&mut pipe, &mut reader, &mut response_line, &req, &state)
                            .is_err()
                        {
                            break 'connected;
                        }
                        let _ = query_l2_backends(&mut pipe, &mut reader, &mut response_line, &state);
                    }
                    IpcCommand::AddVolume { volume } => {
                        let req = IpcRequest::AddVolume {
                            volume,
                            enabled: Some(true),
                        };
                        if send_and_handle(&mut pipe, &mut reader, &mut response_line, &req, &state)
                            .is_err()
                        {
                            break 'connected;
                        }
                        let _ = query_volumes(&mut pipe, &mut reader, &mut response_line, &state);
                    }
                    IpcCommand::RemoveVolume { volume } => {
                        let req = IpcRequest::RemoveVolume { volume };
                        if send_and_handle(&mut pipe, &mut reader, &mut response_line, &req, &state)
                            .is_err()
                        {
                            break 'connected;
                        }
                        let _ = query_volumes(&mut pipe, &mut reader, &mut response_line, &state);
                    }
                    IpcCommand::SetVolumeEnabled { volume, enabled } => {
                        let req = IpcRequest::SetVolumeEnabled { volume, enabled };
                        if send_and_handle(&mut pipe, &mut reader, &mut response_line, &req, &state)
                            .is_err()
                        {
                            break 'connected;
                        }
                        let _ = query_volumes(&mut pipe, &mut reader, &mut response_line, &state);
                    }
                    IpcCommand::SetWriteBack { enabled } => {
                        let req = IpcRequest::SetWriteBack { enabled };
                        if send_and_handle(&mut pipe, &mut reader, &mut response_line, &req, &state)
                            .is_err()
                        {
                            break 'connected;
                        }
                        last_flush_query = Instant::now() - Duration::from_secs(3);
                    }
                    IpcCommand::FlushNow => {
                        let req = IpcRequest::FlushNow;
                        let _ = send_request(&mut pipe, &req);
                        response_line.clear();
                        if reader.read_line(&mut response_line).is_ok() {
                            if let Ok(resp) = serde_json::from_str::<IpcResponse>(&response_line) {
                                let mut lock = state.lock().unwrap_or_else(|e| e.into_inner());
                                if resp.status == "ok" {
                                    let flushed = resp
                                        .data
                                        .as_ref()
                                        .and_then(|d| d["flushed"].as_u64())
                                        .unwrap_or(0);
                                    lock.status_msg = Some((
                                        format!("Flushed {} dirty block(s) to L2.", flushed),
                                        false,
                                    ));
                                } else if let Some(err) = resp.error {
                                    lock.status_msg = Some((err, true));
                                }
                            }
                        }
                        last_flush_query = Instant::now() - Duration::from_secs(3);
                    }
                    IpcCommand::FormatL2Drive { drive } => {
                        let req = IpcRequest::FormatL2Drive {
                            drive,
                            confirm: true,
                        };
                        let _ = send_and_handle(
                            &mut pipe,
                            &mut reader,
                            &mut response_line,
                            &req,
                            &state,
                        );
                    }
                    IpcCommand::DetachL2 => {
                        let _ = send_request(&mut pipe, &IpcRequest::DetachL2);
                        response_line.clear();
                        if reader.read_line(&mut response_line).is_ok() {
                            let mut lock = state.lock().unwrap_or_else(|e| e.into_inner());
                            lock.status_msg =
                                Some(("L2 detached — running in L1-only mode.".into(), false));
                        }
                    }
                    IpcCommand::ReattachL2 => {
                        let _ = send_request(&mut pipe, &IpcRequest::ReattachL2);
                        response_line.clear();
                        if reader.read_line(&mut response_line).is_ok() {
                            let mut lock = state.lock().unwrap_or_else(|e| e.into_inner());
                            if let Ok(resp) = serde_json::from_str::<IpcResponse>(&response_line) {
                                if resp.status == "ok" {
                                    lock.status_msg = Some(("L2 reattached successfully.".into(), false));
                                } else if let Some(err) = resp.error {
                                    lock.status_msg = Some((err, true));
                                }
                            }
                        }
                    }
                    IpcCommand::Disconnect => {
                        return;
                    }
                    IpcCommand::Shutdown => {
                        tracing::info!("Sending explicit shutdown command to service");
                        let _ = send_request(&mut pipe, &IpcRequest::Shutdown);
                        response_line.clear();
                        let _ = reader.read_line(&mut response_line);
                        service_launched.store(true, Ordering::Relaxed);
                        reconnect_pause_until = Some(Instant::now() + Duration::from_secs(4));
                        let mut lock = state.lock().unwrap_or_else(|e| e.into_inner());
                        lock.connected = false;
                        lock.status_msg = Some((
                            "Service stop requested — flushing and stopping background service."
                                .into(),
                            false,
                        ));
                        lock.error_msg = Some(
                            "Service stopped. Click 'Start Service' to launch it again.".into(),
                        );
                        break 'connected;
                    }
                }
            }

            if last_query.elapsed() >= Duration::from_millis(500) {
                if send_request(&mut pipe, &IpcRequest::GetStats).is_err() {
                    break;
                }
                response_line.clear();
                match reader.read_line(&mut response_line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if let Ok(resp) = serde_json::from_str::<IpcResponse>(&response_line) {
                            if resp.status == "ok" {
                                if let Some(data) = resp.data {
                                    let stats = parse_stats(&data);
                                    let mut lock = state.lock().unwrap_or_else(|e| e.into_inner());
                                    lock.stats = stats;
                                }
                            }
                        }
                    }
                }
                let _ = query_l2_backends(&mut pipe, &mut reader, &mut response_line, &state);
                last_query = Instant::now();
            }

            if last_flush_query.elapsed() >= Duration::from_secs(2) {
                if send_request(&mut pipe, &IpcRequest::GetFlushStatus).is_ok() {
                    response_line.clear();
                    if reader.read_line(&mut response_line).is_ok() {
                        if let Ok(resp) = serde_json::from_str::<IpcResponse>(&response_line) {
                            if resp.status == "ok" {
                                if let Some(data) = resp.data {
                                    let mut lock = state.lock().unwrap_or_else(|e| e.into_inner());
                                    lock.flush_status = AppFlushStatus {
                                        write_back_enabled: data["write_back_enabled"]
                                            .as_bool()
                                            .unwrap_or(false),
                                        dirty_blocks: data["dirty_blocks"].as_u64().unwrap_or(0),
                                        driver_dirty_count: data["driver_dirty_count"]
                                            .as_u64()
                                            .unwrap_or(0),
                                        journal_uncommitted: data["journal_uncommitted"]
                                            .as_u64()
                                            .unwrap_or(0),
                                    };
                                }
                            }
                        }
                    }
                }
                let _ = query_volumes(&mut pipe, &mut reader, &mut response_line, &state);
                last_flush_query = Instant::now();
            }

            thread::sleep(Duration::from_millis(50));
        }

        {
            let mut lock = state.lock().unwrap_or_else(|e| e.into_inner());
            lock.connected = false;
        }
        thread::sleep(Duration::from_millis(800));
    }
}

fn parse_stats(data: &serde_json::Value) -> AppStats {
    AppStats {
        hits_t1: data["hits_t1"].as_u64().unwrap_or(0),
        hits_t2: data["hits_t2"].as_u64().unwrap_or(0),
        misses: data["misses"].as_u64().unwrap_or(0),
        ghost_hits_b1: data["ghost_hits_b1"].as_u64().unwrap_or(0),
        ghost_hits_b2: data["ghost_hits_b2"].as_u64().unwrap_or(0),
        evictions: data["evictions"].as_u64().unwrap_or(0),
        perf_multiplier: data["perf_multiplier"]
            .as_str()
            .unwrap_or("1.00")
            .parse::<f64>()
            .unwrap_or(1.0),
        hdd_read_latency_us: data["hdd_read_latency_us"]
            .as_str()
            .unwrap_or("0")
            .parse::<f64>()
            .unwrap_or(0.0),
        hdd_write_latency_us: data["hdd_write_latency_us"]
            .as_str()
            .unwrap_or("0")
            .parse::<f64>()
            .unwrap_or(0.0),
        l1_read_latency_us: data["l1_read_latency_us"]
            .as_str()
            .unwrap_or("0")
            .parse::<f64>()
            .unwrap_or(0.0),
        driver_cache_hits: data["driver_cache_hits"].as_u64().unwrap_or(0),
        driver_total_reads: data["driver_total_reads"].as_u64().unwrap_or(0),
        driver_total_writes: data["driver_total_writes"].as_u64().unwrap_or(0),
        l2_block_count: data["l2_block_count"].as_u64().unwrap_or(0),
        l1_block_count: data["l1_block_count"].as_u64().unwrap_or(0),
        l1_total_blocks: data["l1_total_blocks"].as_u64().unwrap_or(0),
        l2_total_blocks: data["l2_total_blocks"].as_u64().unwrap_or(0),
        l2_state: data["l2_state"].as_str().unwrap_or("online").to_string(),
        l2_media_kind: data["l2_media_kind"].as_str().unwrap_or("").to_string(),
        l2_compressed_blocks: data["l2_compressed_blocks"].as_u64().unwrap_or(0),
        l2_bytes_saved: data["l2_bytes_saved"].as_u64().unwrap_or(0),
    }
}

fn send_request(pipe: &mut std::fs::File, req: &IpcRequest) -> Result<()> {
    let mut req_str = serde_json::to_string(req)?;
    req_str.push('\n');
    pipe.write_all(req_str.as_bytes())?;
    pipe.flush()?;
    Ok(())
}

fn send_and_handle(
    pipe: &mut std::fs::File,
    reader: &mut BufReader<std::fs::File>,
    response_line: &mut String,
    req: &IpcRequest,
    state: &Arc<Mutex<SharedAppState>>,
) -> Result<()> {
    send_request(pipe, req)?;
    response_line.clear();
    reader.read_line(response_line)?;
    handle_status_response(response_line, state);
    Ok(())
}

fn query_config(
    pipe: &mut std::fs::File,
    reader: &mut BufReader<std::fs::File>,
    response_line: &mut String,
    state: &Arc<Mutex<SharedAppState>>,
) -> Result<()> {
    send_request(pipe, &IpcRequest::GetConfig)?;
    response_line.clear();
    reader.read_line(response_line)?;
    let resp: IpcResponse = serde_json::from_str(response_line)?;
    if resp.status == "ok" {
        if let Some(data) = resp.data {
            let mut lock = state.lock().unwrap_or_else(|e| e.into_inner());
            lock.config = AppConfig {
                l1_size_mb: data["l1_size_mb"].as_u64().unwrap_or(512) as u32,
                l2_size_gb: data["l2_size_gb"].as_u64().unwrap_or(0) as u32,
                block_size_kb: data["block_size_kb"].as_u64().unwrap_or(64) as u32,
                l2_path: data["l2_path"].as_str().unwrap_or("").to_string(),
                l2_backends: lock.config.l2_backends.clone(),
            };
        }
    }
    Ok(())
}

fn query_l2_backends(
    pipe: &mut std::fs::File,
    reader: &mut BufReader<std::fs::File>,
    response_line: &mut String,
    state: &Arc<Mutex<SharedAppState>>,
) -> Result<()> {
    send_request(pipe, &IpcRequest::GetL2Topology)?;
    response_line.clear();
    reader.read_line(response_line)?;
    let resp: IpcResponse = serde_json::from_str(response_line)?;
    if resp.status == "ok" {
        if let Some(data) = resp.data {
            let mut topology = Vec::new();
            let mut paths = Vec::new();
            if let Some(arr) = data["backends"].as_array() {
                for b in arr {
                    let path = b["path"].as_str().unwrap_or("").to_string();
                    if !path.is_empty() {
                        paths.push(path.clone());
                    }
                    topology.push(L2BackendTelemetry {
                        id: b["id"].as_u64().unwrap_or(0) as u8,
                        path,
                        size_gb: b["size_gb"].as_u64().unwrap_or(0) as u32,
                        media_kind: b["media_kind"].as_str().unwrap_or("unknown").to_string(),
                        removable: b["removable"].as_bool().unwrap_or(true),
                        state: b["state"].as_str().unwrap_or("offline").to_string(),
                        role: b["role"].as_str().unwrap_or("offline").to_string(),
                        share_pct: b["share_pct"].as_f64().unwrap_or(0.0),
                        seq_read_mbps: b["seq_read_mbps"].as_f64().unwrap_or(0.0),
                        seq_write_mbps: b["seq_write_mbps"].as_f64().unwrap_or(0.0),
                        rand_read_latency_us: b["rand_read_latency_us"].as_f64().unwrap_or(0.0),
                        live_read_latency_us: b["live_read_latency_us"].as_f64().unwrap_or(0.0),
                        free_slots: b["free_slots"].as_u64().unwrap_or(0) as usize,
                        total_slots: b["total_slots"].as_u64().unwrap_or(0) as usize,
                    });
                }
            }
            let makespan = data["estimated_makespan_us"].as_f64().unwrap_or(0.0);
            let reb = &data["rebalance"];
            let rebalance = RebalanceStatus {
                active: reb["active"].as_bool().unwrap_or(false),
                moved_blocks: reb["moved_blocks"].as_u64().unwrap_or(0),
                total_candidates: reb["total_candidates"].as_u64().unwrap_or(0),
                reason: reb["reason"].as_str().unwrap_or("").to_string(),
            };
            let mut lock = state.lock().unwrap_or_else(|e| e.into_inner());
            lock.config.l2_backends = paths;
            lock.l2_topology = topology;
            lock.estimated_makespan_us = makespan;
            lock.rebalance = rebalance;
        }
    }
    Ok(())
}

fn query_volumes(
    pipe: &mut std::fs::File,
    reader: &mut BufReader<std::fs::File>,
    response_line: &mut String,
    state: &Arc<Mutex<SharedAppState>>,
) -> Result<()> {
    send_request(pipe, &IpcRequest::GetVolumes)?;
    response_line.clear();
    reader.read_line(response_line)?;
    let resp: IpcResponse = serde_json::from_str(response_line)?;
    if resp.status == "ok" {
        if let Some(data) = resp.data {
            if let Some(vols) = data["volumes"].as_array() {
                let volumes: Vec<VolumeInfo> = vols
                    .iter()
                    .filter_map(|v| {
                        Some(VolumeInfo {
                            volume: v["volume"].as_str()?.to_string(),
                            enabled: v["enabled"].as_bool().unwrap_or(true),
                            reads: v["reads"].as_u64().unwrap_or(0),
                            hits: v["hits"].as_u64().unwrap_or(0),
                            hit_rate_pct: v["hit_rate_pct"].as_f64().unwrap_or(0.0),
                            seq_ratio_pct: v["seq_ratio_pct"].as_f64().unwrap_or(0.0),
                            l2_blocks: v["l2_blocks"].as_u64().unwrap_or(0),
                            workload_profile: v["workload_profile"]
                                .as_str()
                                .unwrap_or("Idle")
                                .to_string(),
                        })
                    })
                    .collect();
                let mut lock = state.lock().unwrap_or_else(|e| e.into_inner());
                lock.volumes = volumes;
            }
        }
    }
    Ok(())
}

fn handle_status_response(response_line: &str, state: &Arc<Mutex<SharedAppState>>) {
    if let Ok(resp) = serde_json::from_str::<IpcResponse>(response_line) {
        let mut lock = state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(data) = resp.data {
            if let Some(msg) = data["message"].as_str() {
                lock.status_msg = Some((msg.to_string(), resp.status != "ok"));
                return;
            }
        }
        if let Some(err) = resp.error {
            lock.status_msg = Some((err, true));
        } else if resp.status == "ok" {
            lock.status_msg = Some(("Operation completed.".into(), false));
        }
    }
}
