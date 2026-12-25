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
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use eframe::egui;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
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

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum NavTab {
    Overview,
    Storage,
    Volumes,
    Diagnostics,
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
    Uninstall,
}

pub struct NovaCacheApp {
    pub shared_state: Arc<Mutex<SharedAppState>>,
    pub command_tx: Sender<IpcCommand>,
    pub active_tab: NavTab,
    pub theme_mode: ThemeMode,
    pub applied_dark: Option<bool>,
    pub l1_input: String,
    pub l2_input: String,
    pub backend_size_inputs: std::collections::HashMap<u8, String>,
    pub toast: Option<(String, bool, Instant)>,
    pub system_drives: Vec<DriveInfo>,
    pub system_mode: system_mode::SystemDriverMode,
    pub confirm_test_mode_action: Option<TestModeAction>,
    pub window_rect: (f32, f32, f32, f32),
    pub bench_rx: Option<Receiver<String>>,
    pub bench_output: Vec<String>,
    pub test_mode: TestMode,
    pub corrupted_drives: Vec<char>,
    pub needs_reboot: bool,
    pub confirm_format_drive: Option<char>,
    pub hit_rate_history: VecDeque<f32>,
    pub hdd_lat_history: VecDeque<f32>,
    pub l1_lat_history: VecDeque<f32>,
    last_sample_at: Instant,
    last_sys_mode_check: Instant,
}

impl Drop for NovaCacheApp {
    fn drop(&mut self) {
        save_gui_state(
            self.window_rect.0,
            self.window_rect.1,
            self.window_rect.2,
            self.window_rect.3,
            self.theme_mode,
        );
        let _ = self.command_tx.send(IpcCommand::FlushNow);
        thread::sleep(Duration::from_millis(100));
        let _ = self.command_tx.send(IpcCommand::Shutdown);
        thread::sleep(Duration::from_millis(50));
    }
}

impl NovaCacheApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        auto_launch_service: bool,
        window_rect: (f32, f32, f32, f32),
        theme_mode: ThemeMode,
    ) -> Self {
        theme::init_fonts(&cc.egui_ctx);
        let is_dark = theme::resolve_is_dark(&cc.egui_ctx, theme_mode);
        theme::apply_visuals(&cc.egui_ctx, &Palette::for_dark(is_dark));

        let shared_state = Arc::new(Mutex::new(SharedAppState {
            connected: false,
            stats: AppStats::default(),
            config: AppConfig::default(),
            volumes: Vec::new(),
            flush_status: AppFlushStatus::default(),
            l2_topology: Vec::new(),
            estimated_makespan_us: 0.0,
            rebalance: crate::ipc_client::RebalanceStatus::default(),
            error_msg: None,
            status_msg: None,
        }));

        let (command_tx, command_rx) = mpsc::channel();
        let state_clone = shared_state.clone();

        thread::spawn(move || {
            run_ipc_worker(state_clone, command_rx, auto_launch_service);
        });

        Self {
            shared_state,
            command_tx,
            active_tab: NavTab::Overview,
            theme_mode,
            applied_dark: Some(is_dark),
            l1_input: String::new(),
            l2_input: String::new(),
            backend_size_inputs: std::collections::HashMap::new(),
            toast: None,
            system_drives: enumerate_drives(),
            system_mode: system_mode::query_system_driver_mode(),
            confirm_test_mode_action: None,
            window_rect,
            bench_rx: None,
            bench_output: Vec::new(),
            test_mode: TestMode::None,
            corrupted_drives: Vec::new(),
            needs_reboot: false,
            confirm_format_drive: None,
            hit_rate_history: VecDeque::with_capacity(MAX_HISTORY_SAMPLES),
            hdd_lat_history: VecDeque::with_capacity(MAX_HISTORY_SAMPLES),
            l1_lat_history: VecDeque::with_capacity(MAX_HISTORY_SAMPLES),
            last_sample_at: Instant::now() - Duration::from_secs(1),
            last_sys_mode_check: Instant::now(),
        }
    }

    pub fn show_toast(&mut self, msg: impl Into<String>, is_error: bool) {
        self.toast = Some((msg.into(), is_error, Instant::now()));
    }

    pub fn launch_memtest(&mut self) {
        if let Some(path) = find_tool_exe("memtest.exe") {
            match std::process::Command::new(path)
                .creation_flags(CREATE_NO_WINDOW)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
            {
                Ok(mut child) => {
                    self.bench_output.clear();
                    self.test_mode = TestMode::Performance;
                    let (tx, rx) = mpsc::channel();
                    self.bench_rx = Some(rx);
                    if let Some(stdout) = child.stdout.take() {
                        thread::spawn(move || {
                            use std::io::{BufRead, BufReader};
                            let reader = BufReader::new(stdout);
                            for line in reader.lines().map_while(Result::ok) {
                                let _ = tx.send(line);
                            }
                        });
                    }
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

    pub fn launch_bench(&mut self, config: &AppConfig) {
        if let Some(path) = find_tool_exe("nova-bench.exe") {
            let drive = config.l2_path.chars().next().unwrap_or('C');
            let size = config.l2_size_gb;
            match std::process::Command::new(path)
                .creation_flags(CREATE_NO_WINDOW)
                .arg("--drive")
                .arg(drive.to_string())
                .arg("--size")
                .arg(size.to_string())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
            {
                Ok(mut child) => {
                    self.bench_output.clear();
                    self.test_mode = TestMode::Benchmark;
                    let (tx, rx) = mpsc::channel();
                    self.bench_rx = Some(rx);
                    if let Some(stdout) = child.stdout.take() {
                        thread::spawn(move || {
                            use std::io::{BufRead, BufReader};
                            let reader = BufReader::new(stdout);
                            for line in reader.lines().map_while(Result::ok) {
                                let _ = tx.send(line);
                            }
                        });
                    }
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
        // Resolve theme mode (Light / System / Dark) and apply visuals when changed
        let is_dark = theme::resolve_is_dark(ctx, self.theme_mode);
        let palette = Palette::for_dark(is_dark);
        if self.applied_dark != Some(is_dark) {
            theme::apply_visuals(ctx, &palette);
            self.applied_dark = Some(is_dark);
        }

        let (snapshot, incoming_status) = {
            let mut state = self.shared_state.lock().unwrap_or_else(|e| e.into_inner());
            let snap = UiSnapshot {
                connected: state.connected,
                stats: state.stats.clone(),
                config: state.config.clone(),
                volumes: state.volumes.clone(),
                flush_status: state.flush_status.clone(),
                l2_topology: state.l2_topology.clone(),
                estimated_makespan_us: state.estimated_makespan_us,
                rebalance: state.rebalance.clone(),
                error_msg: state.error_msg.clone(),
            };
            (snap, state.status_msg.take())
        };

        if let Some((msg, is_error)) = incoming_status {
            self.show_toast(msg, is_error);
        }
        if let Some((_, _, created)) = &self.toast {
            if created.elapsed() >= Duration::from_secs(6) {
                self.toast = None;
            }
        }

        if self.l1_input.is_empty() && snapshot.config.l1_size_mb > 0 {
            self.l1_input = snapshot.config.l1_size_mb.to_string();
        }
        if self.l2_input.is_empty() && snapshot.config.l2_size_gb > 0 {
            self.l2_input = snapshot.config.l2_size_gb.to_string();
        }

        ctx.input(|i| {
            if let Some(rect) = i.viewport().inner_rect {
                self.window_rect = (rect.min.x, rect.min.y, rect.width(), rect.height());
            }
        });

        if self.last_sys_mode_check.elapsed() >= Duration::from_secs(5) {
            self.system_mode = system_mode::query_system_driver_mode();
            self.last_sys_mode_check = Instant::now();
        }

        if snapshot.connected && self.last_sample_at.elapsed() >= Duration::from_millis(500) {
            let total = snapshot.stats.hits_t1 + snapshot.stats.hits_t2 + snapshot.stats.misses;
            let hit_rate = if total > 0 {
                ((snapshot.stats.hits_t1 + snapshot.stats.hits_t2) as f32 / total as f32) * 100.0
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
                        self.bench_output.push(line);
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

        let repaint_ms = if !snapshot.connected || self.bench_rx.is_some() {
            33
        } else {
            250
        };
        ctx.request_repaint_after(Duration::from_millis(repaint_ms));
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
        exe_dir.join(r"..\..\..\target\release").join(name),
        exe_dir.join(r"..\..\..\target\debug").join(name),
    ];
    for c in candidates {
        if c.exists() {
            return c.canonicalize().ok();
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

fn load_gui_state() -> (f32, f32, f32, f32, ThemeMode) {
    let path = gui_state_path();
    if let Ok(content) = std::fs::read_to_string(&path) {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&content) {
            let x = val.get("x").and_then(|v| v.as_f64()).unwrap_or(100.0) as f32;
            let y = val.get("y").and_then(|v| v.as_f64()).unwrap_or(80.0) as f32;
            let w = val.get("width").and_then(|v| v.as_f64()).unwrap_or(1200.0) as f32;
            let h = val.get("height").and_then(|v| v.as_f64()).unwrap_or(780.0) as f32;
            let theme = val
                .get("theme")
                .and_then(|v| v.as_str())
                .map(ThemeMode::from_str)
                .unwrap_or(ThemeMode::System);
            return (
                x.max(0.0),
                y.max(0.0),
                w.clamp(960.0, 3000.0),
                h.clamp(620.0, 2000.0),
                theme,
            );
        }
    }
    (100.0, 80.0, 1200.0, 780.0, ThemeMode::System)
}

fn save_gui_state(x: f32, y: f32, width: f32, height: f32, theme: ThemeMode) {
    let path = gui_state_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let json = serde_json::json!({
        "x": x.max(0.0),
        "y": y.max(0.0),
        "width": width.clamp(960.0, 3000.0),
        "height": height.clamp(620.0, 2000.0),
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
    tracing::info!("Nova Cache v1.0 GUI starting...");

    {
        let name: Vec<u16> = "Global\\NovaCacheGuiSingleInstance\0"
            .encode_utf16()
            .collect();
        unsafe {
            let _handle = CreateMutexW(None, true, PCWSTR(name.as_ptr()));
            if GetLastError() == ERROR_ALREADY_EXISTS {
                std::process::exit(0);
            }
        }
    }

    let auto_launch = !std::env::args().any(|a| a == "--no-launch");
    let (pos_x, pos_y, win_w, win_h, theme_mode) = load_gui_state();
    let app_icon = Arc::new(theme::create_app_icon());

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Nova Cache v1.0")
            .with_icon(app_icon)
            .with_inner_size([win_w, win_h])
            .with_min_inner_size([960.0, 620.0])
            .with_resizable(true)
            .with_position([pos_x, pos_y]),
        ..Default::default()
    };

    let rect = (pos_x, pos_y, win_w, win_h);
    eframe::run_native(
        "Nova Cache v1.0",
        native_options,
        Box::new(move |cc| {
            Ok(Box::new(NovaCacheApp::new(
                cc,
                auto_launch,
                rect,
                theme_mode,
            )))
        }),
    )
    .map_err(|e| anyhow!("Eframe running error: {:?}", e))?;

    Ok(())
}
