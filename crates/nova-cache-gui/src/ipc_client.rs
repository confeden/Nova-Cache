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

use anyhow::{anyhow, Result};
use eframe::egui;
use serde::{Deserialize, Serialize};
use windows::core::PCWSTR;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

pub const PIPE_NAME: &str = r"\\.\pipe\NovaCacheIpc";

const REQ_GET_STATS: &[u8] = b"{\"type\":\"get_stats\"}\n";
const REQ_GET_CONFIG: &[u8] = b"{\"type\":\"get_config\"}\n";
const REQ_GET_VOLUMES: &[u8] = b"{\"type\":\"get_volumes\"}\n";
const REQ_GET_FLUSH_STATUS: &[u8] = b"{\"type\":\"get_flush_status\"}\n";
const REQ_GET_L2_TOPOLOGY: &[u8] = b"{\"type\":\"get_l2_topology\"}\n";
const REQ_GET_DEFRAG_STATUS: &[u8] = b"{\"type\":\"get_defrag_status\"}\n";
const REQ_TRIGGER_DEFRAG_SCAN: &[u8] = b"{\"type\":\"trigger_defrag_scan\"}\n";
const REQ_FLUSH_NOW: &[u8] = b"{\"type\":\"flush_now\"}\n";
const REQ_DETACH_L2: &[u8] = b"{\"type\":\"detach_l2\"}\n";
const REQ_REATTACH_L2: &[u8] = b"{\"type\":\"reattach_l2\"}\n";
const REQ_SHUTDOWN: &[u8] = b"{\"type\":\"shutdown\"}\n";

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcRequest {
    SetConfig {
        l1_size_mb: Option<u64>,
        l2_size_gb: Option<u64>,
    },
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
    SetDefragConfig {
        #[serde(skip_serializing_if = "Option::is_none")]
        enabled: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pause_vss_during_defrag: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        enable_colocation: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        enable_zbr_zoning: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        disable_windows_scheduled_defrag: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        allow_with_existing_snapshots: Option<bool>,
    },
}

#[derive(Debug, Deserialize)]
pub struct IpcResponse {
    pub status: String,
    pub data: Option<serde_json::Value>,
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TypedResponse<T> {
    status: String,
    data: Option<T>,
}

#[derive(Debug, Deserialize)]
struct RawStats {
    #[serde(default)]
    hits_t1: u64,
    #[serde(default)]
    hits_t2: u64,
    #[serde(default)]
    misses: u64,
    #[serde(default)]
    ghost_hits_b1: u64,
    #[serde(default)]
    ghost_hits_b2: u64,
    #[serde(default)]
    evictions: u64,
    #[serde(default)]
    perf_multiplier: String,
    #[serde(default)]
    effective_read_mbps: String,
    #[serde(default)]
    baseline_read_mbps: String,
    #[serde(default)]
    hdd_read_latency_us: String,
    #[serde(default)]
    hdd_write_latency_us: String,
    #[serde(default)]
    l1_read_latency_us: String,
    #[serde(default)]
    driver_cache_hits: u64,
    #[serde(default)]
    driver_total_reads: u64,
    #[serde(default)]
    driver_total_writes: u64,
    #[serde(default)]
    l2_block_count: u64,
    #[serde(default)]
    l1_block_count: u64,
    #[serde(default)]
    l1_total_blocks: u64,
    #[serde(default)]
    l2_total_blocks: u64,
    #[serde(default)]
    l2_state: String,
    #[serde(default)]
    l2_media_kind: String,
    #[serde(default)]
    l2_compressed_blocks: u64,
    #[serde(default)]
    l2_bytes_saved: u64,
    #[serde(default)]
    prefetch_ops: u64,
    #[serde(default)]
    prefetch_useful: u64,
    #[serde(default)]
    prefetch_wasted: u64,
    #[serde(default)]
    paging_read_irps: u64,
    #[serde(default)]
    paging_read_bytes: u64,
    #[serde(default)]
    paging_l1_hit_irps: u64,
    #[serde(default)]
    paging_l1_hit_bytes: u64,
    #[serde(default)]
    paging_l2_hit_irps: u64,
    #[serde(default)]
    paging_l2_hit_bytes: u64,
    #[serde(default)]
    paging_warm_chunks: u64,
    #[serde(default)]
    paging_bypass_irps: u64,
    #[serde(default)]
    oversized_read_irps: u64,
    #[serde(default)]
    oversized_read_bytes: u64,
}

#[derive(Debug, Deserialize)]
struct RawConfig {
    #[serde(default = "default_l1_mb")]
    l1_size_mb: u32,
    #[serde(default)]
    l2_size_gb: u32,
    #[serde(default)]
    l2_path: String,
}

fn default_l1_mb() -> u32 {
    512
}

#[derive(Debug, Deserialize)]
struct RawFlushStatus {
    #[serde(default)]
    write_back_enabled: bool,
    #[serde(default)]
    dirty_blocks: u64,
    #[serde(default)]
    driver_dirty_count: u64,
    #[serde(default)]
    journal_uncommitted: u64,
}

#[derive(Debug, Deserialize)]
struct RawBackend {
    #[serde(default)]
    id: u8,
    #[serde(default)]
    path: String,
    #[serde(default)]
    size_gb: u32,
    #[serde(default)]
    media_kind: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    role: String,
    #[serde(default)]
    share_pct: f64,
    #[serde(default)]
    seq_read_mbps: f64,
    #[serde(default)]
    rand_read_latency_us: f64,
    #[serde(default)]
    live_read_latency_us: f64,
    #[serde(default)]
    free_slots: usize,
    #[serde(default)]
    total_slots: usize,
}

#[derive(Debug, Deserialize)]
struct RawRebalance {
    #[serde(default)]
    active: bool,
    #[serde(default)]
    moved_blocks: u64,
    #[serde(default)]
    total_candidates: u64,
    #[serde(default)]
    reason: String,
}

#[derive(Debug, Deserialize)]
struct RawTopology {
    #[serde(default)]
    backends: Vec<RawBackend>,
    #[serde(default)]
    estimated_makespan_us: f64,
    #[serde(default)]
    rebalance: Option<RawRebalance>,
}

#[derive(Debug, Deserialize)]
struct RawVolume {
    volume: String,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    reads: u64,
    #[serde(default)]
    hits: u64,
    #[serde(default)]
    hit_rate_pct: f64,
    #[serde(default)]
    seq_ratio_pct: f64,
    #[serde(default)]
    l2_blocks: u64,
    #[serde(default)]
    workload_profile: String,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
struct RawVolumes {
    #[serde(default)]
    volumes: Vec<RawVolume>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AppStats {
    pub hits_t1: u64,
    pub hits_t2: u64,
    pub misses: u64,
    pub ghost_hits_b1: u64,
    pub ghost_hits_b2: u64,
    pub evictions: u64,
    pub perf_multiplier: f64,
    pub effective_read_mbps: f64,
    pub baseline_read_mbps: f64,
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
    pub prefetch_ops: u64,
    pub prefetch_useful: u64,
    pub prefetch_wasted: u64,
    pub paging_read_irps: u64,
    pub paging_read_bytes: u64,
    pub paging_l1_hit_irps: u64,
    pub paging_l1_hit_bytes: u64,
    pub paging_l2_hit_irps: u64,
    pub paging_l2_hit_bytes: u64,
    pub paging_warm_chunks: u64,
    pub paging_bypass_irps: u64,
    pub oversized_read_irps: u64,
    pub oversized_read_bytes: u64,
}

#[derive(Debug, Clone, Default)]
pub struct AppConfig {
    pub l1_size_mb: u32,
    pub l2_size_gb: u32,
    pub l2_path: String,
    pub l2_backends: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AppFlushStatus {
    pub write_back_enabled: bool,
    pub dirty_blocks: u64,
    pub driver_dirty_count: u64,
    pub journal_uncommitted: u64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct L2BackendTelemetry {
    pub id: u8,
    pub path: String,
    pub size_gb: u32,
    pub media_kind: String,
    pub state: String,
    pub role: String,
    pub share_pct: f64,
    pub seq_read_mbps: f64,
    pub rand_read_latency_us: f64,
    pub live_read_latency_us: f64,
    pub free_slots: usize,
    pub total_slots: usize,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RebalanceStatus {
    pub active: bool,
    pub moved_blocks: u64,
    pub total_candidates: u64,
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct DefragVolumeUi {
    #[serde(default)]
    pub volume: String,
    #[serde(default)]
    pub eligible: bool,
    #[serde(default)]
    pub block_reason: Option<String>,
    #[serde(default)]
    pub is_ntfs: bool,
    #[serde(default)]
    pub is_hdd: bool,
    #[serde(default)]
    pub is_smr_suspected: bool,
    #[serde(default)]
    pub existing_vss_snapshots: u32,
    #[serde(default)]
    pub temperature_c: Option<i32>,
    #[serde(default)]
    pub cluster_size_bytes: u32,
    #[serde(default)]
    pub free_pct: f32,
    #[serde(default)]
    pub files_optimized: u64,
    #[serde(default)]
    pub fragments_reduced: u64,
    #[serde(default)]
    pub bytes_moved: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct DefragStatusUi {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub phase: String,
    #[serde(default)]
    pub active_volume: Option<String>,
    #[serde(default)]
    pub vss_paused: bool,
    #[serde(default)]
    pub vss_paused_secs: u64,
    #[serde(default)]
    pub vss_max_pause_secs: u64,
    #[serde(default)]
    pub vss_grace_remaining_secs: u64,
    #[serde(default)]
    pub windows_defrag_disabled: bool,
    #[serde(default)]
    pub daily_moved_mb: u64,
    #[serde(default)]
    pub daily_budget_mb: u64,
    #[serde(default)]
    pub total_files_optimized: u64,
    #[serde(default)]
    pub total_fragments_reduced: u64,
    #[serde(default)]
    pub colocation_groups_packed: u64,
    #[serde(default)]
    pub last_yield_reason: Option<String>,
    #[serde(default)]
    pub volumes: Vec<DefragVolumeUi>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct DefragConfigUi {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub idle_cooldown_secs: u64,
    #[serde(default)]
    pub chunk_size_mb: u32,
    #[serde(default)]
    pub daily_move_budget_gb: u32,
    #[serde(default)]
    pub max_hdd_temp_c: u32,
    #[serde(default)]
    pub enable_colocation: bool,
    #[serde(default)]
    pub enable_zbr_zoning: bool,
    #[serde(default)]
    pub pause_vss_during_defrag: bool,
    #[serde(default)]
    pub max_vss_pause_hours: u32,
    #[serde(default)]
    pub vss_resume_window_mins: u32,
    #[serde(default)]
    pub allow_with_existing_snapshots: bool,
    #[serde(default)]
    pub disable_windows_scheduled_defrag: bool,
}

#[derive(Debug, Deserialize)]
struct RawDefragPayload {
    status: Option<DefragStatusUi>,
    config: Option<DefragConfigUi>,
}

#[derive(Debug, Clone, Default, PartialEq)]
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
    AddL2Backend { path: String, size_gb: u32 },
    RemoveL2Backend { backend_id: u8, safe_drain: bool },
    ResizeL2Backend { backend_id: u8, size_gb: u32 },
    DetachL2Backend { backend_id: u8 },
    ReattachL2Backend { backend_id: u8 },
    AddVolume { volume: String },
    RemoveVolume { volume: String },
    SetVolumeEnabled { volume: String, enabled: bool },
    SetWriteBack { enabled: bool },
    SetDefragConfig {
        enabled: Option<bool>,
        pause_vss_during_defrag: Option<bool>,
        enable_colocation: Option<bool>,
        enable_zbr_zoning: Option<bool>,
        disable_windows_scheduled_defrag: Option<bool>,
        allow_with_existing_snapshots: Option<bool>,
    },
    TriggerDefragScan,
    FlushNow,
    FormatL2Drive { drive: String },
    DetachL2,
    ReattachL2,
    Disconnect,
    Shutdown,
}

pub struct SharedAppState {
    pub snapshot: Arc<crate::views::UiSnapshot>,
    pub status_msg: Option<(String, bool)>,
}

fn publish_snapshot(
    state: &Arc<Mutex<SharedAppState>>,
    ctx: &egui::Context,
    mutate: impl FnOnce(&mut crate::views::UiSnapshot),
) {
    let mut lock = state.lock().unwrap_or_else(|e| e.into_inner());
    let mut next = (*lock.snapshot).clone();
    mutate(&mut next);
    lock.snapshot = Arc::new(next);
    drop(lock);
    ctx.request_repaint();
}

fn set_status_msg(
    state: &Arc<Mutex<SharedAppState>>,
    ctx: &egui::Context,
    msg: String,
    is_error: bool,
) {
    let mut lock = state.lock().unwrap_or_else(|e| e.into_inner());
    lock.status_msg = Some((msg, is_error));
    drop(lock);
    ctx.request_repaint();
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
            if work_dir.is_empty() {
                PCWSTR::null()
            } else {
                PCWSTR(dir_wide.as_ptr())
            },
            SW_HIDE,
        );
        result.0 as isize > 32
    }
}

pub fn run_ipc_worker(
    state: Arc<Mutex<SharedAppState>>,
    command_rx: Receiver<IpcCommand>,
    auto_launch_service: bool,
    ctx: egui::Context,
    minimized: Arc<AtomicBool>,
    focused: Arc<AtomicBool>,
) {
    let mut service_launched = !auto_launch_service;
    let mut user_stopped = false;
    let mut reconnect_delay = Duration::from_millis(300);
    let mut req_buf = Vec::with_capacity(256);

    loop {
        if user_stopped {
            match command_rx.recv() {
                Ok(IpcCommand::RetryLaunchService) => {
                    user_stopped = false;
                    service_launched = false;
                    reconnect_delay = Duration::from_millis(300);
                }
                Ok(IpcCommand::Disconnect) | Err(_) => return,
                Ok(_) => continue,
            }
        } else {
            loop {
                match command_rx.try_recv() {
                    Ok(IpcCommand::RetryLaunchService) => {
                        user_stopped = false;
                        service_launched = false;
                        reconnect_delay = Duration::from_millis(300);
                    }
                    Ok(IpcCommand::Disconnect) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        return;
                    }
                    Ok(_) => {}
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                }
            }
        }

        let mut pipe = match OpenOptions::new().read(true).write(true).open(PIPE_NAME) {
            Ok(p) => {
                reconnect_delay = Duration::from_millis(300);
                p
            }
            Err(_) => {
                let target_msg = if !service_launched {
                    "Starting Nova Cache service..."
                } else {
                    "Could not connect to Nova Cache service. Start it or check temp/log.txt."
                };
                {
                    let lock = state.lock().unwrap_or_else(|e| e.into_inner());
                    let needs_update = lock.snapshot.connected
                        || lock.snapshot.error_msg.as_deref() != Some(target_msg);
                    drop(lock);
                    if needs_update {
                        publish_snapshot(&state, &ctx, |s| {
                            s.connected = false;
                            s.error_msg = Some(target_msg.to_string());
                        });
                    }
                }

                if !service_launched {
                    if let Some(svc_path) = find_service_exe() {
                        tracing::info!("Attempting to launch service: {}", svc_path.display());
                        if !launch_service_elevated(&svc_path) {
                            tracing::error!("Failed to launch service");
                            publish_snapshot(&state, &ctx, |s| {
                                s.error_msg = Some("Failed to start service. Run as administrator.".into());
                            });
                        }
                    } else {
                        publish_snapshot(&state, &ctx, |s| {
                            s.error_msg = Some("Service executable not found.".into());
                        });
                    }
                    service_launched = true;
                }

                thread::sleep(reconnect_delay);
                reconnect_delay = (reconnect_delay * 2).min(Duration::from_secs(2));
                continue;
            }
        };

        let pipe_clone = match pipe.try_clone() {
            Ok(c) => c,
            Err(e) => {
                tracing::error!("Failed to clone pipe handle: {:?}", e);
                thread::sleep(Duration::from_millis(300));
                continue;
            }
        };

        publish_snapshot(&state, &ctx, |s| {
            s.connected = true;
            s.error_msg = None;
        });

        let mut reader = BufReader::new(pipe_clone);
        let mut response_line = String::new();

        if let Err(e) = query_config(&mut pipe, &mut reader, &mut response_line, &state, &ctx) {
            tracing::error!("Failed to query initial config: {:?}", e);
            continue;
        }
        let _ = query_l2_backends(&mut pipe, &mut reader, &mut response_line, &state, &ctx);
        let _ = query_volumes(&mut pipe, &mut reader, &mut response_line, &state, &ctx);

        let mut next_fast_poll = Instant::now();
        let mut next_slow_poll = Instant::now();

        'connected: loop {
            let now = Instant::now();
            let next_deadline = next_fast_poll.min(next_slow_poll);
            let wait = next_deadline.saturating_duration_since(now);

            match command_rx.recv_timeout(wait) {
                Ok(cmd) => match cmd {
                    IpcCommand::RetryLaunchService => {}
                    IpcCommand::SetConfig { l1, l2 } => {
                        let req = IpcRequest::SetConfig {
                            l1_size_mb: l1,
                            l2_size_gb: l2,
                        };
                        if send_and_handle(&mut pipe, &mut reader, &mut req_buf, &mut response_line, &req, &state, &ctx).is_err() {
                            break 'connected;
                        }
                        if query_config(&mut pipe, &mut reader, &mut response_line, &state, &ctx).is_err() {
                            break 'connected;
                        }
                    }
                    IpcCommand::AddL2Backend { path, size_gb } => {
                        let req = IpcRequest::AddL2Backend { path, size_gb };
                        if send_and_handle(&mut pipe, &mut reader, &mut req_buf, &mut response_line, &req, &state, &ctx).is_err() {
                            break 'connected;
                        }
                        if query_config(&mut pipe, &mut reader, &mut response_line, &state, &ctx).is_err()
                            || query_l2_backends(&mut pipe, &mut reader, &mut response_line, &state, &ctx).is_err()
                        {
                            break 'connected;
                        }
                    }
                    IpcCommand::RemoveL2Backend { backend_id, safe_drain } => {
                        let req = IpcRequest::RemoveL2Backend {
                            backend_id,
                            safe_drain: Some(safe_drain),
                        };
                        if send_and_handle(&mut pipe, &mut reader, &mut req_buf, &mut response_line, &req, &state, &ctx).is_err() {
                            break 'connected;
                        }
                        if query_config(&mut pipe, &mut reader, &mut response_line, &state, &ctx).is_err()
                            || query_l2_backends(&mut pipe, &mut reader, &mut response_line, &state, &ctx).is_err()
                        {
                            break 'connected;
                        }
                    }
                    IpcCommand::ResizeL2Backend { backend_id, size_gb } => {
                        let req = IpcRequest::ResizeL2Backend { backend_id, size_gb };
                        if send_and_handle(&mut pipe, &mut reader, &mut req_buf, &mut response_line, &req, &state, &ctx).is_err() {
                            break 'connected;
                        }
                        if query_config(&mut pipe, &mut reader, &mut response_line, &state, &ctx).is_err()
                            || query_l2_backends(&mut pipe, &mut reader, &mut response_line, &state, &ctx).is_err()
                        {
                            break 'connected;
                        }
                    }
                    IpcCommand::DetachL2Backend { backend_id } => {
                        let req = IpcRequest::DetachL2Backend { backend_id };
                        if send_and_handle(&mut pipe, &mut reader, &mut req_buf, &mut response_line, &req, &state, &ctx).is_err()
                            || query_l2_backends(&mut pipe, &mut reader, &mut response_line, &state, &ctx).is_err()
                        {
                            break 'connected;
                        }
                    }
                    IpcCommand::ReattachL2Backend { backend_id } => {
                        let req = IpcRequest::ReattachL2Backend { backend_id };
                        if send_and_handle(&mut pipe, &mut reader, &mut req_buf, &mut response_line, &req, &state, &ctx).is_err()
                            || query_l2_backends(&mut pipe, &mut reader, &mut response_line, &state, &ctx).is_err()
                        {
                            break 'connected;
                        }
                    }
                    IpcCommand::AddVolume { volume } => {
                        let req = IpcRequest::AddVolume { volume, enabled: Some(true) };
                        if send_and_handle(&mut pipe, &mut reader, &mut req_buf, &mut response_line, &req, &state, &ctx).is_err()
                            || query_volumes(&mut pipe, &mut reader, &mut response_line, &state, &ctx).is_err()
                        {
                            break 'connected;
                        }
                    }
                    IpcCommand::RemoveVolume { volume } => {
                        let req = IpcRequest::RemoveVolume { volume };
                        if send_and_handle(&mut pipe, &mut reader, &mut req_buf, &mut response_line, &req, &state, &ctx).is_err()
                            || query_volumes(&mut pipe, &mut reader, &mut response_line, &state, &ctx).is_err()
                        {
                            break 'connected;
                        }
                    }
                    IpcCommand::SetVolumeEnabled { volume, enabled } => {
                        let req = IpcRequest::SetVolumeEnabled { volume, enabled };
                        if send_and_handle(&mut pipe, &mut reader, &mut req_buf, &mut response_line, &req, &state, &ctx).is_err()
                            || query_volumes(&mut pipe, &mut reader, &mut response_line, &state, &ctx).is_err()
                        {
                            break 'connected;
                        }
                    }
                    IpcCommand::SetWriteBack { enabled } => {
                        let req = IpcRequest::SetWriteBack { enabled };
                        if send_and_handle(&mut pipe, &mut reader, &mut req_buf, &mut response_line, &req, &state, &ctx).is_err() {
                            break 'connected;
                        }
                        next_slow_poll = Instant::now();
                    }
                    IpcCommand::SetDefragConfig {
                        enabled,
                        pause_vss_during_defrag,
                        enable_colocation,
                        enable_zbr_zoning,
                        disable_windows_scheduled_defrag,
                        allow_with_existing_snapshots,
                    } => {
                        let req = IpcRequest::SetDefragConfig {
                            enabled,
                            pause_vss_during_defrag,
                            enable_colocation,
                            enable_zbr_zoning,
                            disable_windows_scheduled_defrag,
                            allow_with_existing_snapshots,
                        };
                        if send_and_handle(&mut pipe, &mut reader, &mut req_buf, &mut response_line, &req, &state, &ctx).is_err() {
                            break 'connected;
                        }
                        next_slow_poll = Instant::now();
                    }
                    IpcCommand::TriggerDefragScan => {
                        if send_raw_and_read(&mut pipe, &mut reader, REQ_TRIGGER_DEFRAG_SCAN, &mut response_line).is_err() {
                            break 'connected;
                        }
                        if let Ok(resp) = serde_json::from_str::<IpcResponse>(&response_line) {
                            if resp.status == "ok" {
                                set_status_msg(&state, &ctx, "HDD defrag scan requested (runs only when HDD is idle).".into(), false);
                            } else if let Some(err) = resp.error {
                                set_status_msg(&state, &ctx, err, true);
                            }
                        }
                        next_slow_poll = Instant::now();
                    }
                    IpcCommand::FlushNow => {
                        if send_raw_and_read(&mut pipe, &mut reader, REQ_FLUSH_NOW, &mut response_line).is_err() {
                            break 'connected;
                        }
                        if let Ok(resp) = serde_json::from_str::<IpcResponse>(&response_line) {
                            if resp.status == "ok" {
                                let flushed = resp.data.as_ref().and_then(|d| d["flushed"].as_u64()).unwrap_or(0);
                                set_status_msg(&state, &ctx, format!("Flushed {} dirty block(s) to L2.", flushed), false);
                            } else if let Some(err) = resp.error {
                                set_status_msg(&state, &ctx, err, true);
                            }
                        }
                        next_slow_poll = Instant::now();
                    }
                    IpcCommand::FormatL2Drive { drive } => {
                        let req = IpcRequest::FormatL2Drive { drive, confirm: true };
                        if send_and_handle(&mut pipe, &mut reader, &mut req_buf, &mut response_line, &req, &state, &ctx).is_err() {
                            break 'connected;
                        }
                    }
                    IpcCommand::DetachL2 => {
                        if send_raw_and_read(&mut pipe, &mut reader, REQ_DETACH_L2, &mut response_line).is_err() {
                            break 'connected;
                        }
                        if let Ok(resp) = serde_json::from_str::<IpcResponse>(&response_line) {
                            if resp.status == "ok" {
                                set_status_msg(&state, &ctx, "L2 detached — running in L1-only mode.".into(), false);
                            } else {
                                set_status_msg(&state, &ctx, resp.error.unwrap_or_else(|| "Detach L2 failed.".into()), true);
                            }
                        }
                    }
                    IpcCommand::ReattachL2 => {
                        if send_raw_and_read(&mut pipe, &mut reader, REQ_REATTACH_L2, &mut response_line).is_err() {
                            break 'connected;
                        }
                        if let Ok(resp) = serde_json::from_str::<IpcResponse>(&response_line) {
                            if resp.status == "ok" {
                                set_status_msg(&state, &ctx, "L2 reattached successfully.".into(), false);
                            } else if let Some(err) = resp.error {
                                set_status_msg(&state, &ctx, err, true);
                            }
                        }
                    }
                    IpcCommand::Disconnect => return,
                    IpcCommand::Shutdown => {
                        tracing::info!("Sending explicit shutdown command to service");
                        let _ = send_raw_and_read(&mut pipe, &mut reader, REQ_SHUTDOWN, &mut response_line);
                        service_launched = true;
                        user_stopped = true;
                        {
                            let mut lock = state.lock().unwrap_or_else(|e| e.into_inner());
                            let mut next = (*lock.snapshot).clone();
                            next.connected = false;
                            next.error_msg = Some("Service stopped. Click 'Start Service' to launch it again.".into());
                            lock.snapshot = Arc::new(next);
                            lock.status_msg = Some(("Service stop requested — flushing and stopping background service.".into(), false));
                        }
                        ctx.request_repaint();
                        break 'connected;
                    }
                },
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }

            let is_min = minimized.load(Ordering::Relaxed);
            let is_foc = focused.load(Ordering::Relaxed);
            let now = Instant::now();
            if now >= next_fast_poll {
                if is_min {
                    next_fast_poll = now + Duration::from_secs(5);
                } else {
                    if send_raw_and_read(&mut pipe, &mut reader, REQ_GET_STATS, &mut response_line).is_err() {
                        break 'connected;
                    }
                    let new_stats = serde_json::from_str::<TypedResponse<RawStats>>(&response_line)
                        .ok()
                        .filter(|r| r.status == "ok")
                        .and_then(|r| r.data)
                        .map(|d| AppStats {
                            hits_t1: d.hits_t1,
                            hits_t2: d.hits_t2,
                            misses: d.misses,
                            ghost_hits_b1: d.ghost_hits_b1,
                            ghost_hits_b2: d.ghost_hits_b2,
                            evictions: d.evictions,
                            perf_multiplier: d.perf_multiplier.parse().unwrap_or(1.0),
                            effective_read_mbps: d.effective_read_mbps.parse().unwrap_or(0.0),
                            baseline_read_mbps: d.baseline_read_mbps.parse().unwrap_or(0.0),
                            hdd_read_latency_us: d.hdd_read_latency_us.parse().unwrap_or(0.0),
                            hdd_write_latency_us: d.hdd_write_latency_us.parse().unwrap_or(0.0),
                            l1_read_latency_us: d.l1_read_latency_us.parse().unwrap_or(0.0),
                            driver_cache_hits: d.driver_cache_hits,
                            driver_total_reads: d.driver_total_reads,
                            driver_total_writes: d.driver_total_writes,
                            l2_block_count: d.l2_block_count,
                            l1_block_count: d.l1_block_count,
                            l1_total_blocks: d.l1_total_blocks,
                            l2_total_blocks: d.l2_total_blocks,
                            l2_state: if d.l2_state.is_empty() { "online".into() } else { d.l2_state },
                            l2_media_kind: d.l2_media_kind,
                            l2_compressed_blocks: d.l2_compressed_blocks,
                            l2_bytes_saved: d.l2_bytes_saved,
                            prefetch_ops: d.prefetch_ops,
                            prefetch_useful: d.prefetch_useful,
                            prefetch_wasted: d.prefetch_wasted,
                            paging_read_irps: d.paging_read_irps,
                            paging_read_bytes: d.paging_read_bytes,
                            paging_l1_hit_irps: d.paging_l1_hit_irps,
                            paging_l1_hit_bytes: d.paging_l1_hit_bytes,
                            paging_l2_hit_irps: d.paging_l2_hit_irps,
                            paging_l2_hit_bytes: d.paging_l2_hit_bytes,
                            paging_warm_chunks: d.paging_warm_chunks,
                            paging_bypass_irps: d.paging_bypass_irps,
                            oversized_read_irps: d.oversized_read_irps,
                            oversized_read_bytes: d.oversized_read_bytes,
                        });
                    let new_topo = match fetch_l2_topology(&mut pipe, &mut reader, &mut response_line) {
                        Ok(t) => t,
                        Err(_) => break 'connected,
                    };
                    if new_stats.is_some() || new_topo.is_some() {
                        let mut changed = false;
                        {
                            let mut lock = state.lock().unwrap_or_else(|e| e.into_inner());
                            let cur = &lock.snapshot;
                            if let Some(ref st) = new_stats {
                                if cur.stats != *st {
                                    changed = true;
                                }
                            }
                            if let Some((ref paths, ref topo, makespan, ref rebal)) = new_topo {
                                if cur.config.l2_backends != *paths
                                    || cur.l2_topology != *topo
                                    || cur.estimated_makespan_us != makespan
                                    || cur.rebalance != *rebal
                                {
                                    changed = true;
                                }
                            }
                            if changed {
                                let mut next = (**cur).clone();
                                if let Some(st) = new_stats {
                                    next.stats = st;
                                }
                                if let Some((paths, topo, makespan, rebal)) = new_topo {
                                    next.config.l2_backends = paths;
                                    next.l2_topology = topo;
                                    next.estimated_makespan_us = makespan;
                                    next.rebalance = rebal;
                                }
                                lock.snapshot = Arc::new(next);
                            }
                        }
                        if changed {
                            ctx.request_repaint();
                        }
                    }
                    next_fast_poll = now
                        + if is_foc {
                            Duration::from_millis(500)
                        } else {
                            Duration::from_secs(2)
                        };
                }
            }

            if now >= next_slow_poll {
                if is_min {
                    next_slow_poll = now + Duration::from_secs(5);
                } else {
                    if send_raw_and_read(&mut pipe, &mut reader, REQ_GET_FLUSH_STATUS, &mut response_line).is_err() {
                        break 'connected;
                    }
                    let new_flush = serde_json::from_str::<TypedResponse<RawFlushStatus>>(&response_line)
                        .ok()
                        .filter(|r| r.status == "ok")
                        .and_then(|r| r.data)
                        .map(|d| AppFlushStatus {
                            write_back_enabled: d.write_back_enabled,
                            dirty_blocks: d.dirty_blocks,
                            driver_dirty_count: d.driver_dirty_count,
                            journal_uncommitted: d.journal_uncommitted,
                        });
                    let new_vols = match fetch_volumes(&mut pipe, &mut reader, &mut response_line) {
                        Ok(v) => v,
                        Err(_) => break 'connected,
                    };
                    let new_defrag = if send_raw_and_read(&mut pipe, &mut reader, REQ_GET_DEFRAG_STATUS, &mut response_line).is_ok() {
                        serde_json::from_str::<TypedResponse<RawDefragPayload>>(&response_line)
                            .ok()
                            .filter(|r| r.status == "ok")
                            .and_then(|r| r.data)
                    } else {
                        None
                    };
                    if new_flush.is_some() || new_vols.is_some() || new_defrag.is_some() {
                        let mut changed = false;
                        {
                            let mut lock = state.lock().unwrap_or_else(|e| e.into_inner());
                            let cur = &lock.snapshot;
                            if let Some(ref fl) = new_flush {
                                if cur.flush_status != *fl {
                                    changed = true;
                                }
                            }
                            if let Some(ref vols) = new_vols {
                                if cur.volumes != *vols {
                                    changed = true;
                                }
                            }
                            if let Some(ref df) = new_defrag {
                                if df.status.is_some() && cur.defrag_status != df.status {
                                    changed = true;
                                }
                                if df.config.is_some() && cur.defrag_config != df.config {
                                    changed = true;
                                }
                            }
                            if changed {
                                let mut next = (**cur).clone();
                                if let Some(fl) = new_flush {
                                    next.flush_status = fl;
                                }
                                if let Some(vols) = new_vols {
                                    next.volumes = vols;
                                }
                                if let Some(df) = new_defrag {
                                    if df.status.is_some() {
                                        next.defrag_status = df.status;
                                    }
                                    if df.config.is_some() {
                                        next.defrag_config = df.config;
                                    }
                                }
                                lock.snapshot = Arc::new(next);
                            }
                        }
                        if changed {
                            ctx.request_repaint();
                        }
                    }
                    next_slow_poll = now
                        + if is_foc {
                            Duration::from_secs(2)
                        } else {
                            Duration::from_secs(5)
                        };
                }
            }
        }

        if !user_stopped {
            publish_snapshot(&state, &ctx, |s| s.connected = false);
            thread::sleep(Duration::from_millis(800));
        }
    }
}

fn send_raw_and_read(
    pipe: &mut std::fs::File,
    reader: &mut BufReader<std::fs::File>,
    payload: &[u8],
    response_line: &mut String,
) -> Result<()> {
    pipe.write_all(payload)?;
    pipe.flush()?;
    response_line.clear();
    let n = reader.read_line(response_line)?;
    if n == 0 {
        return Err(anyhow!("IPC pipe EOF"));
    }
    Ok(())
}

fn send_and_handle(
    pipe: &mut std::fs::File,
    reader: &mut BufReader<std::fs::File>,
    req_buf: &mut Vec<u8>,
    response_line: &mut String,
    req: &IpcRequest,
    state: &Arc<Mutex<SharedAppState>>,
    ctx: &egui::Context,
) -> Result<()> {
    req_buf.clear();
    serde_json::to_writer(&mut *req_buf, req)?;
    req_buf.push(b'\n');
    send_raw_and_read(pipe, reader, req_buf, response_line)?;
    if let Ok(resp) = serde_json::from_str::<IpcResponse>(response_line) {
        if let Some(msg) = resp.data.as_ref().and_then(|d| d["message"].as_str()) {
            set_status_msg(state, ctx, msg.to_string(), resp.status != "ok");
        } else if let Some(err) = resp.error {
            set_status_msg(state, ctx, err, true);
        } else if resp.status == "ok" {
            set_status_msg(state, ctx, "Operation completed.".into(), false);
        }
    }
    Ok(())
}

fn query_config(
    pipe: &mut std::fs::File,
    reader: &mut BufReader<std::fs::File>,
    response_line: &mut String,
    state: &Arc<Mutex<SharedAppState>>,
    ctx: &egui::Context,
) -> Result<()> {
    send_raw_and_read(pipe, reader, REQ_GET_CONFIG, response_line)?;
    let resp: TypedResponse<RawConfig> = serde_json::from_str(response_line)?;
    if resp.status == "ok" {
        if let Some(d) = resp.data {
            publish_snapshot(state, ctx, |s| {
                s.config.l1_size_mb = d.l1_size_mb;
                s.config.l2_size_gb = d.l2_size_gb;
                s.config.l2_path = d.l2_path;
            });
        }
    }
    Ok(())
}

fn fetch_l2_topology(
    pipe: &mut std::fs::File,
    reader: &mut BufReader<std::fs::File>,
    response_line: &mut String,
) -> Result<Option<(Vec<String>, Vec<L2BackendTelemetry>, f64, RebalanceStatus)>> {
    send_raw_and_read(pipe, reader, REQ_GET_L2_TOPOLOGY, response_line)?;
    let resp: TypedResponse<RawTopology> = serde_json::from_str(response_line)?;
    if resp.status == "ok" {
        if let Some(d) = resp.data {
            let mut topology = Vec::with_capacity(d.backends.len());
            let mut paths = Vec::with_capacity(d.backends.len());
            for b in d.backends {
                if !b.path.is_empty() {
                    paths.push(b.path.clone());
                }
                topology.push(L2BackendTelemetry {
                    id: b.id,
                    path: b.path,
                    size_gb: b.size_gb,
                    media_kind: if b.media_kind.is_empty() { "unknown".into() } else { b.media_kind },
                    state: if b.state.is_empty() { "offline".into() } else { b.state },
                    role: if b.role.is_empty() { "offline".into() } else { b.role },
                    share_pct: b.share_pct,
                    seq_read_mbps: b.seq_read_mbps,
                    rand_read_latency_us: b.rand_read_latency_us,
                    live_read_latency_us: b.live_read_latency_us,
                    free_slots: b.free_slots,
                    total_slots: b.total_slots,
                });
            }
            let rebalance = d.rebalance.map(|r| RebalanceStatus {
                active: r.active,
                moved_blocks: r.moved_blocks,
                total_candidates: r.total_candidates,
                reason: r.reason,
            }).unwrap_or_default();
            return Ok(Some((paths, topology, d.estimated_makespan_us, rebalance)));
        }
    }
    Ok(None)
}

fn query_l2_backends(
    pipe: &mut std::fs::File,
    reader: &mut BufReader<std::fs::File>,
    response_line: &mut String,
    state: &Arc<Mutex<SharedAppState>>,
    ctx: &egui::Context,
) -> Result<()> {
    if let Some((paths, topology, makespan, rebalance)) =
        fetch_l2_topology(pipe, reader, response_line)?
    {
        publish_snapshot(state, ctx, |s| {
            s.config.l2_backends = paths;
            s.l2_topology = topology;
            s.estimated_makespan_us = makespan;
            s.rebalance = rebalance;
        });
    }
    Ok(())
}

fn fetch_volumes(
    pipe: &mut std::fs::File,
    reader: &mut BufReader<std::fs::File>,
    response_line: &mut String,
) -> Result<Option<Vec<VolumeInfo>>> {
    send_raw_and_read(pipe, reader, REQ_GET_VOLUMES, response_line)?;
    let resp: TypedResponse<RawVolumes> = serde_json::from_str(response_line)?;
    if resp.status == "ok" {
        if let Some(d) = resp.data {
            let volumes: Vec<VolumeInfo> = d
                .volumes
                .into_iter()
                .map(|v| VolumeInfo {
                    volume: v.volume,
                    enabled: v.enabled,
                    reads: v.reads,
                    hits: v.hits,
                    hit_rate_pct: v.hit_rate_pct,
                    seq_ratio_pct: v.seq_ratio_pct,
                    l2_blocks: v.l2_blocks,
                    workload_profile: if v.workload_profile.is_empty() {
                        "Idle".into()
                    } else {
                        v.workload_profile
                    },
                })
                .collect();
            return Ok(Some(volumes));
        }
    }
    Ok(None)
}

fn query_volumes(
    pipe: &mut std::fs::File,
    reader: &mut BufReader<std::fs::File>,
    response_line: &mut String,
    state: &Arc<Mutex<SharedAppState>>,
    ctx: &egui::Context,
) -> Result<()> {
    if let Some(volumes) = fetch_volumes(pipe, reader, response_line)? {
        publish_snapshot(state, ctx, |s| s.volumes = volumes);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_defrag_status_payload_deserializes() {
        let json = r#"{
            "status": "ok",
            "data": {
                "status": {
                    "enabled": true,
                    "phase": "yielded_busy",
                    "active_volume": "D:",
                    "vss_paused": true,
                    "vss_paused_secs": 3600,
                    "vss_max_pause_secs": 86400,
                    "vss_grace_remaining_secs": 0,
                    "windows_defrag_disabled": false,
                    "daily_moved_mb": 1024,
                    "daily_budget_mb": 32768,
                    "total_files_optimized": 12,
                    "total_fragments_reduced": 340,
                    "colocation_groups_packed": 2,
                    "last_yield_reason": "External HDD I/O detected by minifilter",
                    "volumes": [
                        {
                            "volume": "D:",
                            "eligible": true,
                            "block_reason": null,
                            "is_ntfs": true,
                            "is_hdd": true,
                            "is_smr_suspected": false,
                            "existing_vss_snapshots": 0,
                            "temperature_c": 37,
                            "files_optimized": 12,
                            "fragments_reduced": 340,
                            "bytes_moved": 1073741824
                        }
                    ]
                },
                "config": {
                    "enabled": true,
                    "idle_cooldown_secs": 12,
                    "chunk_size_mb": 2,
                    "daily_move_budget_gb": 32,
                    "max_hdd_temp_c": 48,
                    "enable_colocation": true,
                    "enable_zbr_zoning": true,
                    "pause_vss_during_defrag": true,
                    "max_vss_pause_hours": 24,
                    "vss_resume_window_mins": 30,
                    "allow_with_existing_snapshots": false,
                    "disable_windows_scheduled_defrag": false
                }
            }
        }"#;
        let parsed: TypedResponse<RawDefragPayload> = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.status, "ok");
        let payload = parsed.data.unwrap();
        let st = payload.status.unwrap();
        assert!(st.enabled);
        assert_eq!(st.phase, "yielded_busy");
        assert!(st.vss_paused);
        assert_eq!(st.volumes.len(), 1);
        assert_eq!(st.volumes[0].temperature_c, Some(37));
        let cfg = payload.config.unwrap();
        assert_eq!(cfg.max_vss_pause_hours, 24);
    }
}
