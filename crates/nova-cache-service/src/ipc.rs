use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::NamedPipeServer;
use tracing::{error, info, warn};

use windows::core::PCWSTR;
use windows::Win32::Foundation::BOOL;
use windows::Win32::Security::{
    InitializeSecurityDescriptor, SetSecurityDescriptorDacl, PSECURITY_DESCRIPTOR,
    SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR,
};
use windows::Win32::System::Pipes::{
    CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
};

use crate::orchestrator::ServiceStateShared;

const PIPE_NAME: &str = r"\\.\pipe\NovaCacheIpc";

fn create_pipe_with_dacl() -> Result<NamedPipeServer> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    let pipe_name_wide: Vec<u16> = OsStr::new(PIPE_NAME)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let mut sd: SECURITY_DESCRIPTOR = unsafe { std::mem::zeroed() };
    unsafe {
        let psd = PSECURITY_DESCRIPTOR(&mut sd as *mut _ as *mut _);
        InitializeSecurityDescriptor(psd, 1)?;
        SetSecurityDescriptorDacl(psd, BOOL::from(true), None, BOOL::from(false))?;
    }

    let mut sa: SECURITY_ATTRIBUTES = unsafe { std::mem::zeroed() };
    sa.nLength = std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32;
    sa.lpSecurityDescriptor = &mut sd as *mut _ as *mut _;

    // PIPE_ACCESS_DUPLEX (0x3) | FILE_FLAG_OVERLAPPED (0x40000000)
    let open_mode = windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES(0x40000003);

    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(pipe_name_wide.as_ptr()),
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            255,
            65536,
            65536,
            0,
            Some(&sa),
        )
    };

    if handle.is_invalid() {
        return Err(std::io::Error::last_os_error().into());
    }

    let server = unsafe { NamedPipeServer::from_raw_handle(handle.0 as *mut _) }?;
    Ok(server)
}

pub struct IpcServer {
    #[allow(dead_code)]
    state: Arc<ServiceStateShared>,
    task_handle: Option<tokio::task::JoinHandle<()>>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcRequest {
    Ping,
    GetStats,
    GetConfig,
    SetConfig {
        l1_size_mb: Option<u64>,
        l2_size_gb: Option<u64>,
    },
    SetL2Path {
        path: String,
    },
    SetL2Backends {
        paths: Vec<String>,
    },
    ApplyL2Changes {
        l2_size_gb: Option<u64>,
    },
    GetMigrationProgress,
    GetL2Backends,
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
    SetFlushInterval {
        interval_ms: u64,
    },
    GetFlushStatus,
    FlushNow,
    InspectL2Drive {
        drive: String,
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
    GetL2Topology,
    GetPrefetchTelemetry,
    DetachL2,
    ReattachL2,
    Shutdown,
}

#[derive(Debug, Serialize)]
pub struct IpcResponse {
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl IpcResponse {
    fn ok(data: serde_json::Value) -> Self {
        Self {
            status: "ok".into(),
            data: Some(data),
            error: None,
        }
    }

    fn error<E: Into<String>>(msg: E) -> Self {
        Self {
            status: "error".into(),
            data: None,
            error: Some(msg.into()),
        }
    }
}

impl IpcServer {
    pub fn start(state: Arc<ServiceStateShared>) -> Self {
        let state_clone = state.clone();
        let task_handle = tokio::spawn(async move {
            if let Err(e) = Self::run_server(state_clone).await {
                error!("IPC Server stopped with error: {:?}", e);
            }
        });

        Self {
            state,
            task_handle: Some(task_handle),
        }
    }

    pub async fn stop(&mut self) -> Result<()> {
        if let Some(handle) = self.task_handle.take() {
            handle.abort();
            let _ = handle.await;
        }
        Ok(())
    }

    async fn run_server(state: Arc<ServiceStateShared>) -> Result<()> {
        info!("IPC Named Pipe Server starting...");

        loop {
            let server = match create_pipe_with_dacl() {
                Ok(s) => s,
                Err(e) => {
                    error!("IPC pipe create failed ({}), retrying in 2s...", e);
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    continue;
                }
            };

            info!("IPC pipe created, waiting for client...");

            // Wait for client to connect
            if let Err(e) = server.connect().await {
                error!("IPC pipe connect failed ({}), retrying...", e);
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                continue;
            }

            let state_clone = state.clone();
            // Handle each client concurrently so GUI and CLI/diagnostic tools never block each other.
            tokio::spawn(async move {
                if let Err(e) = Self::handle_client(server, state_clone).await {
                    error!("Error handling IPC client: {:?}", e);
                }
            });
        }
    }

    async fn handle_client(server: NamedPipeServer, state: Arc<ServiceStateShared>) -> Result<()> {
        let (reader, mut writer) = tokio::io::split(server);
        let mut reader = BufReader::new(reader);
        let mut line = String::new();

        loop {
            line.clear();
            let len = reader.read_line(&mut line).await?;
            if len == 0 {
                break; // Connection closed
            }

            let req: IpcRequest = match serde_json::from_str(&line) {
                Ok(r) => r,
                Err(e) => {
                    let resp = IpcResponse::error(format!("Invalid request: {:?}", e));
                    let resp_str = serde_json::to_string(&resp)? + "\n";
                    writer.write_all(resp_str.as_bytes()).await?;
                    continue;
                }
            };

            let resp = Self::dispatch(req, &state).await;
            let resp_str = serde_json::to_string(&resp)? + "\n";
            writer.write_all(resp_str.as_bytes()).await?;
        }

        Ok(())
    }

    #[allow(dead_code)]
    fn compute_volume_bitmap(conf: &nova_cache_core::config::NovaCacheConfig) -> u32 {
        let mut bitmap: u32 = 0;
        for vol in &conf.volumes {
            if vol.enabled {
                let ch = vol.volume.chars().next().unwrap_or('\0');
                let idx = if ch >= 'A' && ch <= 'Z' {
                    (ch as u32) - ('A' as u32)
                } else if ch >= 'a' && ch <= 'z' {
                    (ch as u32) - ('a' as u32)
                } else {
                    continue;
                };
                bitmap |= 1u32 << idx;
            }
        }
        bitmap
    }

    async fn dispatch(req: IpcRequest, state: &Arc<ServiceStateShared>) -> IpcResponse {
        match req {
            IpcRequest::Ping => IpcResponse::ok(json!({ "message": "pong" })),
            IpcRequest::GetStats => {
                // Sync live driver-side counters directly from shared memory so IPC
                // stays real-time even while the ring consumer is draining large batches.
                {
                    let l2_lat_us = state.weighted_hot_l2_latency_us();
                    let ring_ref = state.shared_ring.read();
                    let freq = ring_ref.get_perf_counter_freq();
                    let (hits, reads, writes) = ring_ref.get_driver_counters();
                    drop(ring_ref);
                    let pt = state.perf_tracker.lock();
                    if freq > 0 {
                        pt.set_perf_counter_freq(freq);
                    }
                    pt.set_l2_read_latency_us(l2_lat_us);
                    pt.update_driver_counters(hits, reads, writes);
                }
                let core_stats = state.arc_cache.read().stats();
                let pt = state.perf_tracker.lock();
                let snapshot = pt.get_snapshot();
                drop(pt);
                let conf = state.config.read();
                let block_size_bytes = conf.cache.block_size_kb as u64 * 1024;
                let l1_total_blocks = if block_size_bytes > 0 {
                    (conf.cache.l1_size_mb as u64 * 1024 * 1024) / block_size_bytes
                } else {
                    0
                };
                let pool_total_l2 = state.l2_pool.read().total_slots() as u64;
                let l2_total_blocks = if pool_total_l2 > 0 {
                    pool_total_l2
                } else if block_size_bytes > 0 {
                    std::fs::metadata(&conf.cache.l2.path)
                        .map(|m| m.len() / block_size_bytes)
                        .unwrap_or(0)
                } else {
                    0
                };
                drop(conf);
                IpcResponse::ok(json!({
                    "hits_t1": core_stats.hits_t1,
                    "hits_t2": core_stats.hits_t2,
                    "misses": core_stats.misses,
                    "ghost_hits_b1": core_stats.ghost_hits_b1,
                    "ghost_hits_b2": core_stats.ghost_hits_b2,
                    "evictions": core_stats.evictions,
                    "perf_multiplier": format!("{:.2}", snapshot.perf_multiplier),
                    "hdd_read_latency_us": format!("{}", snapshot.hdd_read_latency_us.round() as u64),
                    "hdd_write_latency_us": format!("{}", snapshot.hdd_write_latency_us.round() as u64),
                    "l1_read_latency_us": format!("{}", snapshot.l1_read_latency_us.round() as u64),
                    "driver_cache_hits": snapshot.driver_cache_hits,
                    "driver_total_reads": snapshot.driver_total_reads,
                    "driver_total_writes": snapshot.driver_total_writes,
                    "l2_block_count": state.stats.l2_block_count.load(std::sync::atomic::Ordering::Relaxed),
                    "l1_block_count": state.stats.l1_block_count.load(std::sync::atomic::Ordering::Relaxed),
                    "l1_total_blocks": l1_total_blocks,
                    "l2_total_blocks": l2_total_blocks,
                    "prefetch_ops": state.stats.prefetch_ops.load(std::sync::atomic::Ordering::Relaxed),
                    "prefetch_useful": state.stats.prefetch_useful.load(std::sync::atomic::Ordering::Relaxed),
                    "prefetch_wasted": state.stats.prefetch_wasted.load(std::sync::atomic::Ordering::Relaxed),
                    "l2_compressed_blocks": state.stats.l2_compressed_blocks.load(std::sync::atomic::Ordering::Relaxed),
                    "l2_bytes_saved": state.stats.l2_bytes_saved.load(std::sync::atomic::Ordering::Relaxed),
                    "l2_state": state.l2_state_name(),
                    "l2_media_kind": state.l2_media_kind.read().clone(),
                    "l2_removable": state.l2_removable.load(std::sync::atomic::Ordering::Relaxed),
                }))
            }
            IpcRequest::GetConfig => {
                let conf = state.config.read();
                IpcResponse::ok(json!({
                    "l1_size_mb": conf.cache.l1_size_mb,
                    "l2_size_gb": conf.cache.l2.size_gb,
                    "block_size_kb": conf.cache.block_size_kb,
                    "l2_path": conf.cache.l2.path.to_string_lossy(),
                }))
            }
            IpcRequest::SetConfig {
                l1_size_mb,
                l2_size_gb,
            } => {
                let mut l1_changed = false;
                let mut l2_changed = false;
                let mut new_l1 = 0u32;
                let mut requested_l2 = 0u32;

                {
                    let mut conf = state.config.write();
                    if let Some(l1) = l1_size_mb {
                        if conf.cache.l1_size_mb != l1 as u32 {
                            conf.cache.l1_size_mb = l1 as u32;
                            new_l1 = l1 as u32;
                            l1_changed = true;
                        }
                    }
                    if let Some(l2) = l2_size_gb {
                        if conf.cache.l2.size_gb != l2 as u32 {
                            requested_l2 = l2 as u32;
                            l2_changed = true;
                        }
                    }
                    if l1_changed {
                        let _ = conf.save(&state.config_path);
                    }
                }

                let mut messages = Vec::new();

                if l1_changed {
                    let block_size = state.config.read().cache.block_size_kb as usize * 1024;
                    let new_capacity = (new_l1 as u64 * 1024 * 1024) / block_size as u64;

                    state.arc_cache.read().resize(new_capacity as usize);
                    info!(
                        "L1 metadata index resized to {} blocks ({} MB; kernel shared-mem updates on restart)",
                        new_capacity, new_l1
                    );
                    messages.push(format!("L1 resized to {} MB", new_l1));
                }

                if l2_changed {
                    if requested_l2 > 0 && !state.backend_paths.is_empty() {
                        match state.resize_all_l2_backends_proportional(requested_l2) {
                            Ok(results) => {
                                let actual_total: u32 = results.iter().map(|(_, _, g)| *g).sum();
                                let breakdown: Vec<String> = results
                                    .iter()
                                    .map(|(_, p, g)| {
                                        let ch = p
                                            .to_string_lossy()
                                            .chars()
                                            .next()
                                            .unwrap_or('?')
                                            .to_ascii_uppercase();
                                        format!("{}: {} GB", ch, g)
                                    })
                                    .collect();
                                let msg = format!(
                                    "Resized L2 to {} GB ({})",
                                    actual_total,
                                    breakdown.join(", ")
                                );
                                info!("{}", msg);
                                messages.push(msg);
                            }
                            Err(e) => {
                                return IpcResponse::error(format!("L2 resize failed: {}", e));
                            }
                        }
                    } else {
                        let mut conf = state.config.write();
                        conf.cache.l2.size_gb = requested_l2;
                        if requested_l2 == 0 {
                            conf.cache.l2.enable = false;
                        }
                        if let Err(e) = conf.save(&state.config_path) {
                            error!("Failed to save config: {:?}", e);
                        }
                        messages.push(format!("L2 target size set to {} GB", requested_l2));
                    }
                }

                IpcResponse::ok(json!({ "message": messages.join(". ") }))
            }
            IpcRequest::SetL2Path { path } => {
                let new_path = std::path::PathBuf::from(&path);
                {
                    let mut conf = state.config.write();
                    conf.cache.l2.path = new_path.clone();
                    let config_path = std::env::current_dir()
                        .map(|d| d.join("config").join("nova_cache.toml"))
                        .unwrap_or_default();
                    if config_path.exists() {
                        if let Err(e) = conf.save(&config_path) {
                            error!("Failed to save config: {:?}", e);
                        } else {
                            info!("Config saved to {}", config_path.display());
                        }
                    }
                }
                info!(
                    "L2 path changed to {}. Click Apply to activate.",
                    new_path.display()
                );
                IpcResponse::ok(json!({
                    "message": format!("L2 path set to {}. Click Apply to activate.", new_path.display()),
                }))
            }
            IpcRequest::SetL2Backends { paths } => {
                let new_paths: Vec<std::path::PathBuf> =
                    paths.iter().map(std::path::PathBuf::from).collect();
                let current_ids: Vec<(u8, std::path::PathBuf)> = state
                    .backend_paths
                    .iter()
                    .map(|e| (*e.key(), e.value().clone()))
                    .collect();
                let default_gb = {
                    let conf = state.config.read();
                    (conf.cache.l2.size_gb / new_paths.len().max(1) as u32).max(1)
                };

                // Remove backends no longer requested
                for (id, cur_path) in &current_ids {
                    let keep = new_paths.iter().any(|np| {
                        np.to_string_lossy()
                            .eq_ignore_ascii_case(&cur_path.to_string_lossy())
                    });
                    if !keep {
                        if let Err(e) = state.remove_l2_backend(*id, true) {
                            warn!("Failed removing backend {}: {:?}", id, e);
                        }
                    }
                }
                // Hot-add any newly requested backends
                for np in &new_paths {
                    let exists = current_ids.iter().any(|(_, cp)| {
                        cp.to_string_lossy()
                            .eq_ignore_ascii_case(&np.to_string_lossy())
                    });
                    if !exists {
                        if let Err(e) = state.add_l2_backend(np.clone(), default_gb) {
                            warn!("Failed adding backend {}: {:?}", np.display(), e);
                        }
                    }
                }

                IpcResponse::ok(json!({
                    "message": format!("{} L2 backends active.", state.l2_pool.read().backend_count()),
                }))
            }
            IpcRequest::AddL2Backend { path, size_gb } => {
                let p = std::path::PathBuf::from(&path);
                match state.add_l2_backend(p, size_gb) {
                    Ok(id) => IpcResponse::ok(json!({
                        "backend_id": id,
                        "message": format!("Hot-added L2 backend {} ({}, {} GB).", id, path, size_gb),
                    })),
                    Err(e) => IpcResponse::error(format!("Add L2 backend failed: {}", e)),
                }
            }
            IpcRequest::RemoveL2Backend {
                backend_id,
                safe_drain,
            } => match state.remove_l2_backend(backend_id, safe_drain.unwrap_or(true)) {
                Ok(()) => IpcResponse::ok(json!({
                    "message": format!("Removed L2 backend {} safely.", backend_id),
                })),
                Err(e) => IpcResponse::error(format!("Remove L2 backend failed: {}", e)),
            },
            IpcRequest::ResizeL2Backend {
                backend_id,
                size_gb,
            } => match state.resize_l2_backend(backend_id, size_gb) {
                Ok(()) => IpcResponse::ok(json!({
                    "message": format!("Resized L2 backend {} to {} GB.", backend_id, size_gb),
                })),
                Err(e) => IpcResponse::error(format!("Resize L2 backend failed: {}", e)),
            },
            IpcRequest::DetachL2Backend { backend_id } => {
                match state.detach_l2_backend(backend_id) {
                    Ok(()) => IpcResponse::ok(json!({
                        "l2_state": state.l2_state_name(),
                        "message": format!("L2 backend {} safely ejected.", backend_id),
                    })),
                    Err(e) => IpcResponse::error(format!("Detach L2 backend failed: {}", e)),
                }
            }
            IpcRequest::ReattachL2Backend { backend_id } => {
                match state.reattach_l2_backend(backend_id) {
                    Ok(resynced) => IpcResponse::ok(json!({
                        "l2_state": state.l2_state_name(),
                        "resynced_blocks": resynced,
                        "message": format!("L2 backend {} reattached ({} blocks resynced).", backend_id, resynced),
                    })),
                    Err(e) => IpcResponse::error(format!("Reattach L2 backend failed: {}", e)),
                }
            }
            IpcRequest::GetL2Topology => IpcResponse::ok(state.topology_snapshot()),
            IpcRequest::GetL2Backends => {
                let mut snap = state.topology_snapshot();
                let pool_guard = state.l2_pool.read();
                snap["total_free"] = json!(pool_guard.total_free_slots());
                snap["total_slots"] = json!(pool_guard.total_slots());
                snap["healthy"] = json!(pool_guard.is_healthy());
                IpcResponse::ok(snap)
            }
            IpcRequest::ApplyL2Changes { l2_size_gb } => {
                let progress = state.l2_migration_progress.clone();
                if progress.load(std::sync::atomic::Ordering::Acquire) >= 0 {
                    return IpcResponse::error(String::from("Migration already in progress"));
                }
                {
                    let mut conf = state.config.write();
                    if let Some(size) = l2_size_gb {
                        conf.cache.l2.size_gb = size as u32;
                    }
                    let config_path = std::env::current_dir()
                        .map(|d| d.join("config").join("nova_cache.toml"))
                        .unwrap_or_default();
                    if config_path.exists() {
                        if let Err(e) = conf.save(&config_path) {
                            error!("Failed to save config: {:?}", e);
                        }
                    }
                }

                let new_config = {
                    let conf = state.config.read();
                    let mut paths = Vec::new();
                    if !conf.cache.l2.path.as_os_str().is_empty() {
                        paths.push(conf.cache.l2.path.clone());
                    }
                    paths.extend(conf.cache.l2.backends.iter().cloned());
                    (paths, conf.cache.l2.size_gb, conf.cache.block_size_kb)
                };

                let l2_pool = state.l2_pool.clone();
                let arc_cache = state.arc_cache.clone();
                let stats = state.stats.clone();
                let progress_clone = progress.clone();

                std::thread::spawn(move || {
                    crate::migration::migrate_l2(
                        &l2_pool,
                        &arc_cache,
                        &stats,
                        &new_config.0,
                        new_config.1,
                        new_config.2,
                        &progress_clone,
                    );
                });

                IpcResponse::ok(json!({
                    "message": "L2 migration started",
                }))
            }
            IpcRequest::GetMigrationProgress => {
                let progress = state
                    .l2_migration_progress
                    .load(std::sync::atomic::Ordering::Acquire);
                IpcResponse::ok(json!({
                    "progress": progress,
                }))
            }
            IpcRequest::GetVolumes => IpcResponse::ok(state.volumes_telemetry_snapshot()),
            IpcRequest::AddVolume { volume, enabled } => {
                let Some(ch) = volume.chars().next() else {
                    return IpcResponse::error("Invalid volume letter");
                };
                match state.add_cached_volume(ch, enabled.unwrap_or(true)) {
                    Ok(bitmap) => IpcResponse::ok(json!({
                        "message": format!("Volume {}:\\ added live (no restart needed).", ch.to_ascii_uppercase()),
                        "volume_bitmap": bitmap,
                    })),
                    Err(e) => IpcResponse::error(e.to_string()),
                }
            }
            IpcRequest::RemoveVolume { volume } => {
                let Some(ch) = volume.chars().next() else {
                    return IpcResponse::error("Invalid volume letter");
                };
                match state.remove_cached_volume(ch) {
                    Ok(bitmap) => IpcResponse::ok(json!({
                        "message": format!("Volume {}:\\ removed live and purged from cache.", ch.to_ascii_uppercase()),
                        "volume_bitmap": bitmap,
                    })),
                    Err(e) => IpcResponse::error(e.to_string()),
                }
            }
            IpcRequest::SetVolumeEnabled { volume, enabled } => {
                let Some(ch) = volume.chars().next() else {
                    return IpcResponse::error("Invalid volume letter");
                };
                match state.set_cached_volume_enabled(ch, enabled) {
                    Ok(bitmap) => IpcResponse::ok(json!({
                        "message": format!(
                            "Volume {}:\\ {} live (no restart needed).",
                            ch.to_ascii_uppercase(),
                            if enabled { "enabled (warm L2 resumed)" } else { "paused (L2 kept warm)" }
                        ),
                        "volume_bitmap": bitmap,
                    })),
                    Err(e) => IpcResponse::error(e.to_string()),
                }
            }
            IpcRequest::InspectL2Drive { drive } => {
                let letter = match drive.chars().next() {
                    Some(c) if c.is_ascii_alphabetic() => c.to_ascii_uppercase(),
                    _ => return IpcResponse::error("Invalid drive letter"),
                };
                let cached_vols: Vec<char> = state
                    .config
                    .read()
                    .volumes
                    .iter()
                    .filter(|v| v.enabled)
                    .filter_map(|v| v.volume.chars().next())
                    .collect();
                match crate::drive_manager::inspect_drive(letter, &cached_vols) {
                    Ok(profile) => IpcResponse::ok(serde_json::to_value(profile).unwrap_or_default()),
                    Err(e) => IpcResponse::error(format!("Inspect failed: {}", e)),
                }
            }
            IpcRequest::FormatL2Drive { drive, confirm } => {
                let letter = match drive.chars().next() {
                    Some(c) if c.is_ascii_alphabetic() => c.to_ascii_uppercase(),
                    _ => return IpcResponse::error("Invalid drive letter"),
                };
                let (cached_vols, is_active_l2) = {
                    let conf = state.config.read();
                    let vols: Vec<char> = conf
                        .volumes
                        .iter()
                        .filter(|v| v.enabled)
                        .filter_map(|v| v.volume.chars().next())
                        .collect();
                    let active_ch = conf
                        .cache
                        .l2
                        .path
                        .to_string_lossy()
                        .chars()
                        .next()
                        .map(|c| c.to_ascii_uppercase());
                    (vols, active_ch == Some(letter))
                };
                let target_backend_id = state
                    .backend_paths
                    .iter()
                    .find(|e| {
                        e.value()
                            .to_string_lossy()
                            .chars()
                            .next()
                            .map(|c| c.to_ascii_uppercase())
                            == Some(letter)
                    })
                    .map(|e| *e.key());
                if !confirm {
                    return IpcResponse::error("Confirmation required to format drive");
                }
                if let Some(bid) = target_backend_id {
                    let _ = state.detach_l2_backend(bid);
                } else if is_active_l2 {
                    state
                        .manual_l2_detach
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    state.enter_l1_only_fallback("formatting active L2 drive");
                }
                match crate::drive_manager::format_l2_drive(letter, None, true, &cached_vols) {
                    Ok(profile) => {
                        if let Some(bid) = target_backend_id {
                            if let Err(e) = state.reattach_l2_backend(bid) {
                                warn!("Post-format L2 backend {} reconnect failed: {:?}", bid, e);
                            }
                        } else if is_active_l2 {
                            state
                                .manual_l2_detach
                                .store(false, std::sync::atomic::Ordering::SeqCst);
                            if let Err(e) = state.try_reconnect_l2() {
                                warn!("Post-format L2 reconnect failed: {:?}", e);
                            }
                        }
                        IpcResponse::ok(serde_json::to_value(profile).unwrap_or_default())
                    }
                    Err(e) => IpcResponse::error(format!("Format failed: {}", e)),
                }
            }
            IpcRequest::DetachL2 => {
                state
                    .manual_l2_detach
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                state.enter_l1_only_fallback("manual detach / safe eject");
                IpcResponse::ok(json!({
                    "l2_state": state.l2_state_name(),
                }))
            }
            IpcRequest::ReattachL2 => {
                state
                    .manual_l2_detach
                    .store(false, std::sync::atomic::Ordering::SeqCst);
                match state.try_reconnect_l2() {
                    Ok(resynced) => IpcResponse::ok(json!({
                        "l2_state": state.l2_state_name(),
                        "resynced_blocks": resynced,
                    })),
                    Err(e) => IpcResponse::error(format!("Reattach L2 failed: {}", e)),
                }
            }
            IpcRequest::Shutdown => {
                info!("Shutdown requested by GUI client");
                state
                    .shutdown_requested
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                IpcResponse::ok(json!({ "message": "Shutdown initiated" }))
            }
            IpcRequest::SetWriteBack { enabled } => {
                if enabled && state.online_fixed_backend_ids().is_empty() {
                    return IpcResponse::error(
                        "Cannot enable write-back: no fixed (non-removable) L2 SSD backend is online. Removable USB drives stay in unplug-safe write-through mode.",
                    );
                }
                let ring = state.shared_ring.read();
                ring.set_write_back_enabled(enabled);
                drop(ring);

                info!(
                    "Write-back {} via IPC (driver-level, pinned to fixed SSD backends only)",
                    if enabled { "enabled" } else { "disabled" }
                );
                IpcResponse::ok(json!({
                    "message": format!("Write-back {} (fixed SSD backends only)", if enabled { "enabled" } else { "disabled" }),
                    "write_back_enabled": enabled,
                }))
            }
            IpcRequest::SetFlushInterval { interval_ms } => {
                if interval_ms < 50 || interval_ms > 60000 {
                    return IpcResponse::error("interval_ms must be between 50 and 60000");
                }
                let mut conf = state.config.write();
                conf.cache.flush_interval_ms = interval_ms;
                let config_path = std::env::current_dir()
                    .map(|d| d.join("config").join("nova_cache.toml"))
                    .unwrap_or_default();
                if config_path.exists() {
                    if let Err(e) = conf.save(&config_path) {
                        error!("Failed to save config: {:?}", e);
                    }
                }
                drop(conf);

                info!(
                    "Flush interval set to {}ms. Restart service to apply.",
                    interval_ms
                );
                IpcResponse::ok(json!({
                    "message": format!("Flush interval set to {}ms. Restart service to apply.", interval_ms),
                    "flush_interval_ms": interval_ms,
                }))
            }
            IpcRequest::GetFlushStatus => {
                let dirty_count = state.dirty_blocks.lock().len();
                let journal_uncommitted = state.journal.uncommitted_count();
                let journal_size_kb = state.journal.file_size() / 1024;
                let ring = state.shared_ring.read();
                let write_back_enabled = ring.get_write_back_enabled();
                let driver_dirty_count = ring.get_dirty_count();
                drop(ring);
                IpcResponse::ok(json!({
                    "write_back_enabled": write_back_enabled,
                    "dirty_blocks": dirty_count,
                    "driver_dirty_count": driver_dirty_count,
                    "journal_uncommitted": journal_uncommitted,
                    "journal_size_kb": journal_size_kb,
                }))
            }
            IpcRequest::FlushNow => {
                let dirty_count = state.dirty_blocks.lock().len();
                if dirty_count == 0 {
                    info!("FlushNow: no dirty blocks to flush");
                    return IpcResponse::ok(json!({ "flushed": 0, "remaining": 0 }));
                }

                info!("FlushNow: flushing {} dirty blocks to L2...", dirty_count);
                let batch: Vec<crate::flush_thread::DirtyBlock> = {
                    let mut map = state.dirty_blocks.lock();
                    map.drain().map(|(_, b)| b).collect()
                };

                let total = batch.len();
                let (flushed_sequences, failed_ids) =
                    crate::flush_thread::flush_batch_to_disk(&state.l2_pool, &batch);

                if !flushed_sequences.is_empty() {
                    if let Err(e) = state.journal.commit_batch(&flushed_sequences) {
                        error!(
                            "FlushNow: failed to commit {} journal entries: {:?}",
                            flushed_sequences.len(),
                            e
                        );
                    }
                }

                if !failed_ids.is_empty() {
                    let mut map = state.dirty_blocks.lock();
                    for block in &batch {
                        if failed_ids.contains(&block.block_id) {
                            map.insert(block.block_id, block.clone());
                        }
                    }
                    warn!("FlushNow: {} blocks failed, re-queued", failed_ids.len());
                }

                let remaining = state.dirty_blocks.lock().len();
                info!(
                    "FlushNow: flushed {}, remaining {}",
                    total - failed_ids.len(),
                    remaining
                );
                IpcResponse::ok(json!({
                    "flushed": total - failed_ids.len(),
                    "remaining": remaining,
                }))
            }
            IpcRequest::GetPrefetchTelemetry => {
                IpcResponse::ok(state.prefetch_telemetry.snapshot_json())
            }
        }
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        if let Some(handle) = self.task_handle.take() {
            handle.abort();
        }
    }
}
