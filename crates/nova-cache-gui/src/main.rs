#![windows_subsystem = "windows"]

mod drives;
mod ipc_client;
mod system_mode;
mod theme;
mod views;

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use eframe::egui;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{GetLastError, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use drives::{enumerate_drives, DriveInfo};
use ipc_client::{
    run_ipc_worker, AppConfig, AppFlushStatus, AppStats, IpcCommand, SharedAppState,
};
use theme::{Palette, ThemeMode};
use views::UiSnapshot;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const MAX_HISTORY_SAMPLES: usize = 60;
const MAX_BENCH_LINES: usize = 2_000;
const FIXED_WINDOW_WIDTH: f32 = 960.0;
const FIXED_WINDOW_HEIGHT: f32 = 672.0;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum NavTab {
    Overview,
    Storage,
    Volumes,
    Diagnostics,
    Settings,
}

#[derive(PartialEq)]
pub enum TestMode {
    None,
    Performance,
    Benchmark,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TestModeAction {
    EnableAndReboot,
    DisableAndReboot,
    RebootToBios,
    Uninstall,
    StopService,
}

pub struct NovaCacheApp {
    pub shared_state: Arc<Mutex<SharedAppState>>,
    pub command_tx: Sender<IpcCommand>,
    pub sys_action_tx: Sender<system_mode::SystemActionOutcome>,
    pub sys_action_rx: Receiver<system_mode::SystemActionOutcome>,
    pub sys_action_busy: bool,
    pub test_mode_pending_reboot: bool,
    pub active_tab: NavTab,
    pub theme_mode: ThemeMode,
    pub applied_dark: Option<bool>,
    pub l1_input: String,
    pub l2_input: String,
    pub backend_size_inputs: std::collections::HashMap<u8, String>,
    pub toast: Option<(String, bool, Instant)>,
    pub system_drives: Vec<DriveInfo>,
    pub system_mode: system_mode::SystemDriverMode,
    pub startup_enabled: bool,
    pub confirm_test_mode_action: Option<TestModeAction>,
    pub window_pos: (f32, f32),
    pub minimized: Arc<AtomicBool>,
    pub focused: Arc<AtomicBool>,
    pub bench_rx: Option<Receiver<String>>,
    pub bench_output: VecDeque<String>,
    pub test_mode: TestMode,
    pub corrupted_drives: Vec<char>,
    pub needs_reboot: bool,
    pub confirm_format_drive: Option<char>,
    pub hit_rate_history: VecDeque<f32>,
    pub hdd_lat_history: VecDeque<f32>,
    pub l1_lat_history: VecDeque<f32>,
    last_sample_at: Instant,
}

impl Drop for NovaCacheApp {
    fn drop(&mut self) {
        save_gui_state(self.window_pos.0, self.window_pos.1, self.theme_mode);
        let _ = self.command_tx.send(IpcCommand::Disconnect);
    }
}

impl NovaCacheApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        auto_launch_service: bool,
        window_pos: (f32, f32),
        theme_mode: ThemeMode,
    ) -> Self {
        theme::init_fonts(&cc.egui_ctx);
        let is_dark = theme::resolve_is_dark(&cc.egui_ctx, theme_mode);
        theme::apply_visuals(&cc.egui_ctx, &Palette::for_dark(is_dark));

        let shared_state = Arc::new(Mutex::new(SharedAppState {
            snapshot: Arc::new(UiSnapshot {
                connected: false,
                stats: AppStats::default(),
                config: AppConfig::default(),
                volumes: Vec::new(),
                flush_status: AppFlushStatus::default(),
                l2_topology: Vec::new(),
                estimated_makespan_us: 0.0,
                rebalance: crate::ipc_client::RebalanceStatus::default(),
                defrag_status: None,
                defrag_config: None,
                error_msg: None,
            }),
            status_msg: None,
        }));

        let (command_tx, command_rx) = mpsc::channel();
        let (sys_action_tx, sys_action_rx) = mpsc::channel();
        let state_clone = shared_state.clone();
        let system_mode = system_mode::query_system_driver_mode();
        let should_auto_launch = auto_launch_service && system_mode.test_mode;
        let minimized = Arc::new(AtomicBool::new(false));
        let min_clone = minimized.clone();
        let focused = Arc::new(AtomicBool::new(true));
        let foc_clone = focused.clone();
        let ctx_clone = cc.egui_ctx.clone();

        thread::spawn(move || {
            run_ipc_worker(
                state_clone,
                command_rx,
                should_auto_launch,
                ctx_clone,
                min_clone,
                foc_clone,
            );
        });

        Self {
            shared_state,
            command_tx,
            sys_action_tx,
            sys_action_rx,
            sys_action_busy: false,
            test_mode_pending_reboot: false,
            active_tab: NavTab::Overview,
            theme_mode,
            applied_dark: Some(is_dark),
            l1_input: String::new(),
            l2_input: String::new(),
            backend_size_inputs: std::collections::HashMap::new(),
            toast: None,
            system_drives: enumerate_drives(),
            system_mode,
            startup_enabled: system_mode::is_startup_shortcut_enabled(),
            confirm_test_mode_action: None,
            window_pos,
            minimized,
            focused,
            bench_rx: None,
            bench_output: VecDeque::new(),
            test_mode: TestMode::None,
            corrupted_drives: Vec::new(),
            needs_reboot: false,
            confirm_format_drive: None,
            hit_rate_history: VecDeque::with_capacity(MAX_HISTORY_SAMPLES),
            hdd_lat_history: VecDeque::with_capacity(MAX_HISTORY_SAMPLES),
            l1_lat_history: VecDeque::with_capacity(MAX_HISTORY_SAMPLES),
            last_sample_at: Instant::now() - Duration::from_secs(1),
        }
    }

    pub fn show_toast(&mut self, msg: impl Into<String>, is_error: bool) {
        self.toast = Some((msg.into(), is_error, Instant::now()));
    }

    pub fn launch_memtest(&mut self, ctx: &egui::Context) {
        if let Some(path) = find_tool_exe("memtest.exe") {
            match std::process::Command::new(path)
                .creation_flags(CREATE_NO_WINDOW)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                Ok(mut child) => {
                    self.bench_output.clear();
                    self.corrupted_drives.clear();
                    self.needs_reboot = false;
                    self.test_mode = TestMode::Performance;
                    let (tx, rx) = mpsc::channel();
                    self.bench_rx = Some(rx);
                    let ctx_wake = ctx.clone();
                    thread::spawn(move || {
                        if let Some(stdout) = child.stdout.take() {
                            use std::io::{BufRead, BufReader};
                            let reader = BufReader::new(stdout);
                            for line in reader.lines().map_while(Result::ok) {
                                if tx.send(line).is_err() {
                                    break;
                                }
                                ctx_wake.request_repaint();
                            }
                        }
                        let _ = child.wait();
                        ctx_wake.request_repaint();
                    });
                }
                Err(e) => {
                    self.show_toast(format!("Failed to launch memtest: {}", e), true);
                }
            }
        } else {
            self.show_toast(
                "memtest.exe not found. Run 'cargo build --release' in project root.",
                true,
            );
        }
    }

    pub fn launch_bench(&mut self, ctx: &egui::Context, config: &AppConfig) {
        let drive_opt = config
            .l2_backends
            .first()
            .and_then(|p| p.chars().next())
            .or_else(|| (!config.l2_path.is_empty()).then(|| config.l2_path.chars().next()).flatten())
            .filter(|c| c.is_ascii_alphabetic() && c.to_ascii_uppercase() != 'C');
        let Some(drive) = drive_opt else {
            self.show_toast("Configure a non-system L2 cache drive before benchmarking.", true);
            return;
        };
        if let Some(path) = find_tool_exe("nova-bench.exe") {
            let size = config.l2_size_gb.max(1);
            match std::process::Command::new(path)
                .creation_flags(CREATE_NO_WINDOW)
                .arg("--drive")
                .arg(drive.to_string())
                .arg("--size")
                .arg(size.to_string())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                Ok(mut child) => {
                    self.bench_output.clear();
                    self.test_mode = TestMode::Benchmark;
                    let (tx, rx) = mpsc::channel();
                    self.bench_rx = Some(rx);
                    let ctx_wake = ctx.clone();
                    thread::spawn(move || {
                        if let Some(stdout) = child.stdout.take() {
                            use std::io::{BufRead, BufReader};
                            let reader = BufReader::new(stdout);
                            for line in reader.lines().map_while(Result::ok) {
                                if tx.send(line).is_err() {
                                    break;
                                }
                                ctx_wake.request_repaint();
                            }
                        }
                        let _ = child.wait();
                        ctx_wake.request_repaint();
                    });
                }
                Err(e) => {
                    self.show_toast(format!("Failed to launch benchmark: {}", e), true);
                }
            }
        } else {
            self.show_toast(
                "nova-bench.exe not found. Run 'cargo build --release' in project root.",
                true,
            );
        }
    }
}

impl eframe::App for NovaCacheApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let is_minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        self.minimized.store(is_minimized, Ordering::Relaxed);
        let is_focused = ctx.input(|i| i.viewport().focused.unwrap_or(true));
        self.focused.store(is_focused, Ordering::Relaxed);
        if is_minimized {
            return;
        }

        let is_dark = theme::resolve_is_dark(ctx, self.theme_mode);
        let palette = Palette::for_dark(is_dark);
        if self.applied_dark != Some(is_dark) {
            theme::apply_visuals(ctx, &palette);
            self.applied_dark = Some(is_dark);
        }

        let (snapshot, incoming_status) = {
            let mut state = self.shared_state.lock().unwrap_or_else(|e| e.into_inner());
            (Arc::clone(&state.snapshot), state.status_msg.take())
        };

        if let Some((msg, is_error)) = incoming_status {
            self.show_toast(msg, is_error);
        }
        if let Some((_, _, created)) = &self.toast {
            let elapsed = created.elapsed();
            if elapsed >= Duration::from_secs(6) {
                self.toast = None;
            } else {
                ctx.request_repaint_after(Duration::from_secs(6) - elapsed);
            }
        }

        if self.l1_input.is_empty() && snapshot.config.l1_size_mb > 0 {
            self.l1_input = snapshot.config.l1_size_mb.to_string();
        }
        if self.l2_input.is_empty() && snapshot.config.l2_size_gb > 0 {
            self.l2_input = snapshot.config.l2_size_gb.to_string();
        }
        self.backend_size_inputs
            .retain(|id, _| snapshot.l2_topology.iter().any(|b| b.id == *id));

        ctx.input(|i| {
            if let Some(rect) = i.viewport().inner_rect {
                if rect.min.x > -10_000.0 && rect.min.y > -10_000.0 {
                    self.window_pos = (rect.min.x, rect.min.y);
                }
            }
        });

        while let Ok(outcome) = self.sys_action_rx.try_recv() {
            self.sys_action_busy = false;
            self.system_mode = system_mode::query_system_driver_mode();
            if outcome.ok
                && matches!(
                    outcome.kind,
                    system_mode::SystemActionKind::EnableTestMode { reboot: false }
                )
            {
                self.test_mode_pending_reboot = true;
            }
            self.show_toast(outcome.message, !outcome.ok);
        }

        if snapshot.connected && self.last_sample_at.elapsed() >= Duration::from_millis(500) {
            let total_reads = snapshot
                .stats
                .driver_cache_hits
                .saturating_add(snapshot.stats.driver_total_reads);
            let hit_rate = if total_reads > 0 {
                (snapshot.stats.driver_cache_hits as f32 / total_reads as f32) * 100.0
            } else {
                0.0
            };
            push_sample(&mut self.hit_rate_history, hit_rate);
            push_sample(
                &mut self.hdd_lat_history,
                snapshot.stats.hdd_read_latency_us as f32,
            );
            push_sample(
                &mut self.l1_lat_history,
                snapshot.stats.l1_read_latency_us as f32,
            );
            self.last_sample_at = Instant::now();
        }

        if let Some(rx) = &self.bench_rx {
            let mut done = false;
            loop {
                match rx.try_recv() {
                    Ok(line) => {
                        if self.test_mode == TestMode::Performance {
                            if let Some(stripped) = line.strip_prefix("  ") {
                                if let Some(drive_ch) = stripped.chars().next() {
                                    if drive_ch.is_ascii_alphabetic()
                                        && stripped.starts_with(&format!("{}:\\", drive_ch))
                                    {
                                        if line.contains("DATA CORRUPTED") {
                                            if !self.corrupted_drives.contains(&drive_ch) {
                                                self.corrupted_drives.push(drive_ch);
                                            }
                                        } else if line.contains("DATA OK") || line.contains("PASS")
                                        {
                                            self.corrupted_drives.retain(|&c| c != drive_ch);
                                        }
                                    }
                                }
                            }
                        }
                        if self.bench_output.len() >= MAX_BENCH_LINES {
                            self.bench_output.pop_front();
                        }
                        self.bench_output.push_back(line);
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        done = true;
                        break;
                    }
                }
            }
            if done {
                self.bench_rx = None;
                self.needs_reboot = self
                    .corrupted_drives
                    .iter()
                    .any(|&c| c.to_ascii_uppercase() == 'C');
            }
        }

        views::render_app(self, ctx, &palette, &snapshot);

        // Animate spinner only while actively connecting in Test Mode; otherwise event-driven via ctx.request_repaint().
        if !snapshot.connected && self.system_mode.test_mode {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
    }
}

fn push_sample(buf: &mut VecDeque<f32>, value: f32) {
    if buf.len() >= MAX_HISTORY_SAMPLES {
        buf.pop_front();
    }
    buf.push_back(value);
}

pub fn open_url(url: &str) {
    let verb: Vec<u16> = OsStr::new("open")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let target: Vec<u16> = OsStr::new(url)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(target.as_ptr()),
            None,
            None,
            SW_SHOWNORMAL,
        );
    }
}

fn find_tool_exe(name: &str) -> Option<PathBuf> {
    let exe_path = std::env::current_exe().ok()?;
    let exe_dir = exe_path.parent()?;
    let candidates = [
        exe_dir.join(name),
        exe_dir.join(r"..\..\target\release").join(name),
        exe_dir.join(r"..\..\target\debug").join(name),
        exe_dir.join(r"..\..\..\target\release").join(name),
        exe_dir.join(r"..\..\..\target\debug").join(name),
    ];
    for c in candidates {
        if c.exists() {
            if let Ok(canon) = c.canonicalize() {
                let s = canon.to_string_lossy();
                return Some(if let Some(stripped) = s.strip_prefix(r"\\?\") {
                    PathBuf::from(stripped)
                } else {
                    canon
                });
            }
        }
    }
    None
}

fn gui_state_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("config").join("gui_state.json")))
        .unwrap_or_default()
}

fn load_gui_state() -> (f32, f32, ThemeMode) {
    let path = gui_state_path();
    if let Ok(content) = std::fs::read_to_string(&path) {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&content) {
            let x = val.get("x").and_then(|v| v.as_f64()).unwrap_or(100.0) as f32;
            let y = val.get("y").and_then(|v| v.as_f64()).unwrap_or(80.0) as f32;
            let theme = val
                .get("theme")
                .and_then(|v| v.as_str())
                .map(ThemeMode::from_str)
                .unwrap_or(ThemeMode::System);
            return (x, y, theme);
        }
    }
    (100.0, 80.0, ThemeMode::System)
}

fn save_gui_state(x: f32, y: f32, theme: ThemeMode) {
    let path = gui_state_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let json = serde_json::json!({
        "x": x,
        "y": y,
        "theme": theme.as_str(),
    });
    let _ = std::fs::write(
        &path,
        serde_json::to_string_pretty(&json).unwrap_or_default(),
    );
}

fn main() -> Result<()> {
    let log_dir = PathBuf::from("temp");
    let _ = std::fs::create_dir_all(&log_dir);

    if let Ok(log_file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_dir.join("log.txt"))
    {
        let file_subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_writer(Mutex::new(log_file))
            .finish();
        let _ = tracing::subscriber::set_global_default(file_subscriber);
    }
    tracing::info!("Nova Cache v1.2.0 GUI starting...");

    {
        let name: Vec<u16> = "Global\\NovaCacheGuiSingleInstance\0"
            .encode_utf16()
            .collect();
        unsafe {
            let _handle = CreateMutexW(None, true, PCWSTR(name.as_ptr()));
            let err = GetLastError();
            if err == ERROR_ALREADY_EXISTS || err == ERROR_ACCESS_DENIED {
                std::process::exit(0);
            }
        }
    }

    let auto_launch = !std::env::args().any(|a| a == "--no-launch");
    let (pos_x, pos_y, theme_mode) = load_gui_state();
    let app_icon = Arc::new(theme::create_app_icon());

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Nova Cache v1.2.0")
            .with_icon(app_icon)
            .with_inner_size([FIXED_WINDOW_WIDTH, FIXED_WINDOW_HEIGHT])
            .with_min_inner_size([FIXED_WINDOW_WIDTH, FIXED_WINDOW_HEIGHT])
            .with_max_inner_size([FIXED_WINDOW_WIDTH, FIXED_WINDOW_HEIGHT])
            .with_resizable(false)
            .with_maximize_button(false)
            .with_position([pos_x, pos_y]),
        multisampling: 0,
        ..Default::default()
    };

    let pos = (pos_x, pos_y);
    eframe::run_native(
        "Nova Cache v1.2.0",
        native_options,
        Box::new(move |cc| {
            Ok(Box::new(NovaCacheApp::new(
                cc,
                auto_launch,
                pos,
                theme_mode,
            )))
        }),
    )
    .map_err(|e| anyhow!("Eframe running error: {:?}", e))?;

    Ok(())
}


#[cfg(test)]
mod gui_layout_tests {
    use super::*;

    /// No IPC worker, system queries, command execution, or GUI-state writes.
    /// This fixture exercises the actual render path using sample telemetry only.
    fn fixture(ctx: &egui::Context, mode: ThemeMode) -> std::mem::ManuallyDrop<NovaCacheApp> {
        theme::init_fonts(ctx);
        let (command_tx, _command_rx) = mpsc::channel();
        let (sys_action_tx, sys_action_rx) = mpsc::channel();
        std::mem::ManuallyDrop::new(NovaCacheApp {
            shared_state: Arc::new(Mutex::new(SharedAppState {
                snapshot: Arc::new(UiSnapshot {
                    connected: true,
                    stats: AppStats::default(),
                    config: AppConfig::default(),
                    volumes: Vec::new(),
                    flush_status: AppFlushStatus::default(),
                    l2_topology: Vec::new(),
                    estimated_makespan_us: 0.0,
                    rebalance: ipc_client::RebalanceStatus::default(),
                    defrag_status: None,
                    defrag_config: None,
                    error_msg: None,
                }),
                status_msg: None,
            })),
            command_tx,
            sys_action_tx,
            sys_action_rx,
            sys_action_busy: false,
            test_mode_pending_reboot: false,
            active_tab: NavTab::Overview,
            theme_mode: mode,
            applied_dark: None,
            l1_input: "2048".to_owned(),
            l2_input: "337".to_owned(),
            backend_size_inputs: std::collections::HashMap::new(),
            toast: None,
            system_drives: Vec::new(),
            system_mode: system_mode::SystemDriverMode { test_mode: true, ..Default::default() },
            startup_enabled: false,
            confirm_test_mode_action: None,
            window_pos: (0.0, 0.0),
            minimized: Arc::new(AtomicBool::new(false)),
            focused: Arc::new(AtomicBool::new(true)),
            bench_rx: None,
            bench_output: VecDeque::new(),
            test_mode: TestMode::None,
            corrupted_drives: Vec::new(),
            needs_reboot: false,
            confirm_format_drive: None,
            hit_rate_history: [2.0, 3.5, 3.1].into_iter().collect(),
            hdd_lat_history: [52000.0, 53000.0, 52684.0].into_iter().collect(),
            l1_lat_history: [1.0, 2.0, 1.0].into_iter().collect(),
            last_sample_at: Instant::now(),
        })
    }

    fn sample() -> UiSnapshot {
        UiSnapshot {
            connected: true,
            stats: AppStats {
                hits_t1: 11282, hits_t2: 7866, misses: 599542, evictions: 75413,
                ghost_hits_b1: 28359, perf_multiplier: 2.48,
                hdd_read_latency_us: 52684.0, hdd_write_latency_us: 22029.0,
                l1_read_latency_us: 1.0, driver_cache_hits: 259261,
                driver_total_reads: 178824, driver_total_writes: 73808,
                l1_total_blocks: 32768, l1_block_count: 32768,
                l2_total_blocks: 5521408, l2_block_count: 185800,
                l2_state: "online".into(), l2_media_kind: "sata_ssd".into(),
                l2_compressed_blocks: 1856, l2_bytes_saved: 63858278,
                ..Default::default()
            },
            config: AppConfig { l1_size_mb: 2048, l2_size_gb: 337, ..Default::default() },
            volumes: vec![ipc_client::VolumeInfo { volume: "D:".into(), enabled: true, ..Default::default() }],
            flush_status: AppFlushStatus { write_back_enabled: true, ..Default::default() },
            l2_topology: Vec::new(),
            estimated_makespan_us: 0.0,
            rebalance: ipc_client::RebalanceStatus::default(),
            defrag_status: None,
            defrag_config: None,
            error_msg: None,
        }
    }

    #[test]
    fn compact_overview_renders_all_key_sections_at_supported_sizes() {
        for mode in [ThemeMode::Light, ThemeMode::System, ThemeMode::Dark] {
            for [width,height] in [[FIXED_WINDOW_WIDTH, FIXED_WINDOW_HEIGHT], [960.0, 620.0]] {
                let ctx = egui::Context::default();
                let mut app = fixture(&ctx, mode);
                let p = Palette::for_dark(theme::resolve_is_dark(&ctx, mode));
                theme::apply_visuals(&ctx, &p);
                let snap = sample();
                let input = || egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width,height))),
                    ..Default::default()
                };
                // First frame settles panel and scroll area allocations.
                let _ = ctx.run(input(), |ctx| views::render_app(&mut app, ctx, &p, &snap));
                let output = ctx.run(input(), |ctx| views::render_app(&mut app, ctx, &p, &snap));
                let mut labels = Vec::new();
                for shape in &output.shapes {
                    if let egui::Shape::Text(text) = &shape.shape {
                        labels.push((text.galley.job.text.as_str(), text.galley.mesh_bounds.translate(text.pos.to_vec2()), shape.clip_rect));
                    }
                }
                for label in [
                    "Overview", "CACHE HIT RATE", "SPEED BOOST", "TOTAL I/O REQUESTS",
                    "LZ4 COMPRESSION", "Three-Tier Cache Architecture", "RAM", "SSD / USB",
                    "Volumes", "Hit Rate Trend", "Latency Comparison", "Detailed Counters",
                    "Journal Uncommitted",
                ] {
                    assert!(labels.iter().any(|(t,bounds,clip)| *t == label &&
                        clip.expand(1.5).contains_rect(*bounds)),
                        "missing or clipped {label} in {mode:?} {width}x{height}: {labels:?}");
                }
                assert!(!labels.iter().any(|(label,_,_)| *label == "v1.0" || *label == "v1.1" || *label == "v1.1.0" || *label == "v1.2" || *label == "v1.2.0"));
                assert!(!labels.iter().any(|(label,_,_)| *label == "ACTIVE CONFIG"));
                let meshes = ctx.tessellate(output.shapes, output.pixels_per_point);
                assert!(!meshes.is_empty());
            }
        }
    }

    #[test]
    fn dashboard_and_navigation_fit_at_windows_display_scales() {
        for scale in [1.0, 1.25, 1.5] {
            let ctx = egui::Context::default();
            let mut app = fixture(&ctx, ThemeMode::Dark);
            let p = Palette::dark();
            theme::apply_visuals(&ctx, &p);
            let mut snap = sample();
            snap.flush_status.dirty_blocks = 123456;
            snap.config.l2_path = format!(r"E:\{}\cache.bin", "Long folder name ".repeat(12));
            snap.l2_topology.push(ipc_client::L2BackendTelemetry {
                path: snap.config.l2_path.clone(),
                state: "online".into(),
                role: "hot_stripe".into(),
                total_slots: 10000,
                ..Default::default()
            });
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(960.0, 620.0));
            let frame = |app: &mut NovaCacheApp, events| {
                let mut input = egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                };
                input
                    .viewports
                    .get_mut(&egui::ViewportId::ROOT)
                    .unwrap()
                    .native_pixels_per_point = Some(scale);
                ctx.run(input, |ctx| views::render_app(app, ctx, &p, &snap))
            };
            let _ = frame(&mut app, vec![]);
            let mut out = frame(&mut app, vec![]);
            assert_eq!(out.pixels_per_point, scale);
            for (label, tab, required) in [
                ("Storage & Cache", NavTab::Storage, "Safe Eject"),
                ("Volumes", NavTab::Volumes, "Active Cached Volumes"),
                ("Diagnostics", NavTab::Diagnostics, "Benchmark L2 Speed"),
                ("Settings", NavTab::Settings, "System & Driver Mode"),
                ("Overview", NavTab::Overview, "Journal Uncommitted"),
            ] {
                let find = |output: &egui::FullOutput, name: &str| {
                    output
                        .shapes
                        .iter()
                        .find_map(|s| {
                            let egui::Shape::Text(t) = &s.shape else {
                                return None;
                            };
                            let bounds = t.galley.mesh_bounds.translate(t.pos.to_vec2());
                            (t.galley.job.text == name
                                && screen.intersect(s.clip_rect).expand(1.5).contains_rect(bounds))
                            .then_some(bounds)
                        })
                        .unwrap_or_else(|| panic!("missing or clipped {name} at {scale}x"))
                };
                let pos = find(&out, label).center();
                assert!(pos.y < 52.0);
                let pointer = |pressed| egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                };
                let _ = frame(&mut app, vec![egui::Event::PointerMoved(pos), pointer(true)]);
                let _ = frame(&mut app, vec![pointer(false)]);
                out = frame(&mut app, vec![]);
                assert!(app.active_tab == tab, "{label} at {scale}x");
                find(&out, required);
                find(&out, "Service Online");
                let ng = find(&out, "nova.gratis");
                let tg = find(&out, "Telegram");
                assert!(
                    ng.center().y > 580.0 && tg.center().y > 580.0,
                    "footer links should sit at bottom on {label} at {scale}x"
                );
                assert!(
                    tg.right() > 800.0 && ng.right() < tg.left(),
                    "footer links should be right-aligned on {label} at {scale}x"
                );
            }
        }
    }

    #[test]
    fn live_drive_roles_and_hit_counts_match_the_service_snapshot() {
        let ctx = egui::Context::default();
        let mut app = fixture(&ctx, ThemeMode::Light);
        let p = Palette::light();
        theme::apply_visuals(&ctx, &p);
        let mut snap = sample();
        snap.volumes = vec![
            ipc_client::VolumeInfo {
                volume: "e".into(),
                enabled: true,
                hits: 4358,
                reads: 277,
                hit_rate_pct: 94.0,
                workload_profile: "Apps / Mixed".into(),
                ..Default::default()
            },
            ipc_client::VolumeInfo {
                volume: "D".into(),
                enabled: false,
                ..Default::default()
            },
        ];
        snap.config.l2_path = r"F:\l2_cache.dat".into();
        for letter in ['E', 'D', 'F', 'G'] {
            app.system_drives.push(drives::DriveInfo {
                letter,
                label: format!("Test {letter}"),
                fs_type: "NTFS".into(),
                total_gb: 932.0,
                free_gb: 180.0,
                kind: drives::DriveKind::Hdd,
            });
        }
        let render = |app: &mut NovaCacheApp| {
            let frame = || egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(960.0, 1700.0),
                )),
                ..Default::default()
            };
            let _ = ctx.run(frame(), |ctx| views::render_app(app, ctx, &p, &snap));
            let out = ctx.run(frame(), |ctx| views::render_app(app, ctx, &p, &snap));
            out.shapes
                .into_iter()
                .filter_map(|s| match s.shape {
                    egui::Shape::Text(t) => Some(t.galley.job.text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        app.active_tab = NavTab::Volumes;
        let labels = render(&mut app);
        assert_eq!(labels.iter().filter(|s| *s == "+ Add Volume").count(), 1);
        assert!(labels
            .iter()
            .any(|s| s.contains("Test E") && s.starts_with("Drive E:")));
        assert!(labels.iter().any(|s| s.contains("4 358 / 4 635")));
        app.active_tab = NavTab::Storage;
        app.confirm_format_drive = Some('E');
        let labels = render(&mut app);
        assert!(labels.iter().any(|s| s == "Cached Volume"));
        assert!(labels.iter().any(|s| s == "Paused Volume"));
        assert_eq!(labels.iter().filter(|s| *s == "Format NTFS 64KB").count(), 1);
        assert!(!labels.iter().any(|s| s == "Confirm Format"));
        assert_eq!(app.confirm_format_drive, None);
    }

    #[test]
    fn keyboard_can_activate_the_second_tab() {
        let ctx = egui::Context::default();
        let mut app = fixture(&ctx, ThemeMode::Light);
        let p = Palette::light();
        theme::apply_visuals(&ctx, &p);
        let snap = sample();
        for key in [
            None,
            Some(egui::Key::Tab),
            Some(egui::Key::Tab),
            Some(egui::Key::Enter),
        ] {
            let events = key
                .into_iter()
                .flat_map(|key| {
                    [true, false].map(|pressed| egui::Event::Key {
                        key,
                        physical_key: None,
                        pressed,
                        repeat: false,
                        modifiers: egui::Modifiers::NONE,
                    })
                })
                .collect();
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(960.0, 672.0),
                )),
                events,
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| views::render_app(&mut app, ctx, &p, &snap));
        }
        assert!(app.active_tab == NavTab::Storage);
    }

    #[test]
    fn overview_hit_rate_uses_driver_counters() {
        let ctx = egui::Context::default();
        let mut app = fixture(&ctx, ThemeMode::Dark);
        let p = Palette::dark();
        theme::apply_visuals(&ctx, &p);
        let snap = sample(); // driver_cache_hits=259261, driver_total_reads=178824 -> 59.2%
        let input = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(FIXED_WINDOW_WIDTH, FIXED_WINDOW_HEIGHT),
            )),
            ..Default::default()
        };
        let _ = ctx.run(input(), |ctx| views::render_app(&mut app, ctx, &p, &snap));
        let output = ctx.run(input(), |ctx| views::render_app(&mut app, ctx, &p, &snap));
        let texts: Vec<&str> = output
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(t) => Some(t.galley.job.text.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            texts.contains(&"59.2%"),
            "expected driver-based hit rate 59.2%, got texts: {texts:?}"
        );
        assert!(
            !texts.contains(&"3.1%"),
            "overview must not show stale user-mode ARC hit rate 3.1%"
        );
    }

    #[test]
    fn all_pages_and_offline_overview_render_without_ipc() {
        let ctx = egui::Context::default();
        let mut app = fixture(&ctx, ThemeMode::Light);
        let p = Palette::light();
        theme::apply_visuals(&ctx, &p);
        let mut snap = sample();
        for tab in [NavTab::Storage, NavTab::Volumes, NavTab::Diagnostics, NavTab::Overview] {
            app.active_tab = tab;
            if tab == NavTab::Overview { snap.connected = false; }
            let out = ctx.run(egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(960.0,620.0))),
                ..Default::default()
            }, |ctx| views::render_app(&mut app, ctx, &p, &snap));
            assert!(!ctx.tessellate(out.shapes, out.pixels_per_point).is_empty());
        }
    }

    #[test]
    fn closing_gui_disconnects_without_stopping_service() {
        let (command_tx, command_rx) = mpsc::channel();
        let (sys_action_tx, sys_action_rx) = mpsc::channel();
        let app = NovaCacheApp {
            shared_state: Arc::new(Mutex::new(SharedAppState {
                snapshot: Arc::new(UiSnapshot {
                    connected: true,
                    stats: AppStats::default(),
                    config: AppConfig::default(),
                    volumes: Vec::new(),
                    flush_status: AppFlushStatus::default(),
                    l2_topology: Vec::new(),
                    estimated_makespan_us: 0.0,
                    rebalance: ipc_client::RebalanceStatus::default(),
                    defrag_status: None,
                    defrag_config: None,
                    error_msg: None,
                }),
                status_msg: None,
            })),
            command_tx,
            sys_action_tx,
            sys_action_rx,
            sys_action_busy: false,
            test_mode_pending_reboot: false,
            active_tab: NavTab::Overview,
            theme_mode: ThemeMode::System,
            applied_dark: None,
            l1_input: String::new(),
            l2_input: String::new(),
            backend_size_inputs: std::collections::HashMap::new(),
            toast: None,
            system_drives: Vec::new(),
            system_mode: system_mode::SystemDriverMode::default(),
            startup_enabled: false,
            confirm_test_mode_action: None,
            window_pos: (0.0, 0.0),
            minimized: Arc::new(AtomicBool::new(false)),
            focused: Arc::new(AtomicBool::new(true)),
            bench_rx: None,
            bench_output: VecDeque::new(),
            test_mode: TestMode::None,
            corrupted_drives: Vec::new(),
            needs_reboot: false,
            confirm_format_drive: None,
            hit_rate_history: VecDeque::new(),
            hdd_lat_history: VecDeque::new(),
            l1_lat_history: VecDeque::new(),
            last_sample_at: Instant::now(),
        };
        drop(app);
        let sent: Vec<IpcCommand> = command_rx.try_iter().collect();
        assert!(sent.iter().any(|c| matches!(c, IpcCommand::Disconnect)));
        assert!(!sent.iter().any(|c| matches!(c, IpcCommand::Shutdown | IpcCommand::FlushNow)));
    }

    #[test]
    fn settings_tab_renders_startup_and_driver_controls() {
        let ctx = egui::Context::default();
        let mut app = fixture(&ctx, ThemeMode::Dark);
        app.active_tab = NavTab::Settings;
        let p = Palette::dark();
        theme::apply_visuals(&ctx, &p);
        let snap = sample();
        let input = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(FIXED_WINDOW_WIDTH, FIXED_WINDOW_HEIGHT),
            )),
            ..Default::default()
        };
        let _ = ctx.run(input(), |ctx| views::render_app(&mut app, ctx, &p, &snap));
        let output = ctx.run(input(), |ctx| views::render_app(&mut app, ctx, &p, &snap));
        let mut labels = Vec::new();
        for shape in &output.shapes {
            if let egui::Shape::Text(text) = &shape.shape {
                labels.push((
                    text.galley.job.text.as_str(),
                    text.galley.mesh_bounds.translate(text.pos.to_vec2()),
                    shape.clip_rect,
                ));
            }
        }
        for required in [
            "Settings",
            "Launch Nova Cache on Windows startup",
            "System & Driver Mode",
        ] {
            assert!(
                labels.iter().any(|(t, bounds, clip)| *t == required
                    && clip.expand(1.5).contains_rect(*bounds)),
                "missing or clipped '{required}' in Settings tab"
            );
        }
    }

    #[test]
    fn startup_setup_shows_bios_instructions_when_secure_boot_enabled() {
        let ctx = egui::Context::default();
        let mut app = fixture(&ctx, ThemeMode::Dark);
        app.system_mode = system_mode::SystemDriverMode {
            test_mode: false,
            secure_boot: true,
            hvci_enabled: false,
            managed_by_nova: false,
        };
        let mut snap = sample();
        snap.connected = false;
        let p = Palette::dark();
        theme::apply_visuals(&ctx, &p);
        let input = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(FIXED_WINDOW_WIDTH, FIXED_WINDOW_HEIGHT),
            )),
            ..Default::default()
        };
        let _ = ctx.run(input(), |ctx| views::render_app(&mut app, ctx, &p, &snap));
        let output = ctx.run(input(), |ctx| views::render_app(&mut app, ctx, &p, &snap));
        let labels: Vec<(&str, egui::Rect, egui::Rect)> = output
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(text) => Some((
                    text.galley.job.text.as_str(),
                    text.galley.mesh_bounds.translate(text.pos.to_vec2()),
                    s.clip_rect,
                )),
                _ => None,
            })
            .collect();
        for required in [
            "System Setup Required",
            "Step 1: Disable UEFI Secure Boot in BIOS / UEFI",
            "Reboot into BIOS / UEFI Setup",
        ] {
            assert!(
                labels.iter().any(|(t, bounds, clip)| *t == required
                    && clip.expand(1.5).contains_rect(*bounds)),
                "missing or clipped '{required}' in BIOS setup screen"
            );
        }
        assert!(
            labels.iter().any(|(t, bounds, clip)| t.contains("Del, F2, F10, or F12")
                && clip.expand(1.5).contains_rect(*bounds)),
            "missing BIOS key hint instructions"
        );
    }

    #[test]
    fn startup_setup_shows_test_mode_button_with_auto_restart_warning_when_secure_boot_off() {
        let ctx = egui::Context::default();
        let mut app = fixture(&ctx, ThemeMode::Dark);
        app.system_mode = system_mode::SystemDriverMode {
            test_mode: false,
            secure_boot: false,
            hvci_enabled: false,
            managed_by_nova: false,
        };
        let mut snap = sample();
        snap.connected = false;
        let p = Palette::dark();
        theme::apply_visuals(&ctx, &p);
        let input = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(FIXED_WINDOW_WIDTH, FIXED_WINDOW_HEIGHT),
            )),
            ..Default::default()
        };
        let _ = ctx.run(input(), |ctx| views::render_app(&mut app, ctx, &p, &snap));
        let output = ctx.run(input(), |ctx| views::render_app(&mut app, ctx, &p, &snap));
        let labels: Vec<(&str, egui::Rect, egui::Rect)> = output
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(text) => Some((
                    text.galley.job.text.as_str(),
                    text.galley.mesh_bounds.translate(text.pos.to_vec2()),
                    s.clip_rect,
                )),
                _ => None,
            })
            .collect();
        for required in [
            "Enable Windows Test Mode",
            "Enable Test Mode & Restart PC",
        ] {
            assert!(
                labels.iter().any(|(t, bounds, clip)| *t == required
                    && clip.expand(1.5).contains_rect(*bounds)),
                "missing or clipped '{required}' in Test Mode setup screen"
            );
        }
        assert!(
            labels.iter().any(|(t, bounds, clip)| t.contains("restart automatically in 5 seconds")
                && clip.expand(1.5).contains_rect(*bounds)),
            "missing explicit auto-restart warning text"
        );
    }

    #[test]
    fn startup_setup_inline_confirmations_render_cleanly() {
        for (secure_boot, action, expected_btn) in [
            (
                true,
                TestModeAction::RebootToBios,
                "Confirm & Reboot to BIOS (5s)",
            ),
            (
                false,
                TestModeAction::EnableAndReboot,
                "Confirm & Restart PC (5s)",
            ),
        ] {
            let ctx = egui::Context::default();
            let mut app = fixture(&ctx, ThemeMode::Dark);
            app.system_mode = system_mode::SystemDriverMode {
                test_mode: false,
                secure_boot,
                hvci_enabled: false,
                managed_by_nova: false,
            };
            app.confirm_test_mode_action = Some(action);
            let mut snap = sample();
            snap.connected = false;
            let p = Palette::dark();
            theme::apply_visuals(&ctx, &p);
            let input = || egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(FIXED_WINDOW_WIDTH, FIXED_WINDOW_HEIGHT),
                )),
                ..Default::default()
            };
            let _ = ctx.run(input(), |ctx| views::render_app(&mut app, ctx, &p, &snap));
            let output = ctx.run(input(), |ctx| views::render_app(&mut app, ctx, &p, &snap));
            let found = output.shapes.iter().any(|s| match &s.shape {
                egui::Shape::Text(text) => {
                    text.galley.job.text.as_str() == expected_btn
                        && s.clip_rect.expand(1.5).contains_rect(
                            text.galley.mesh_bounds.translate(text.pos.to_vec2()),
                        )
                }
                _ => false,
            });
            assert!(found, "missing or clipped '{expected_btn}' confirmation button");
        }
    }
}
