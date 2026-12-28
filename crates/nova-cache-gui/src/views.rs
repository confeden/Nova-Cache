use eframe::egui::{
    self, Align, Color32, CornerRadius, FontId, Layout, Margin, Pos2, Rect, Sense, Stroke,
    StrokeKind, Vec2,
};

use crate::drives::{format_gb, DriveInfo};
use crate::ipc_client::{AppConfig, AppFlushStatus, AppStats, IpcCommand, VolumeInfo};
use crate::theme::{self, MetricIcon, NavIconKind, Palette};
use crate::{NavTab, NovaCacheApp, TestModeAction};

#[derive(Clone)]
pub struct UiSnapshot {
    pub connected: bool,
    pub stats: AppStats,
    pub config: AppConfig,
    pub volumes: Vec<VolumeInfo>,
    pub flush_status: AppFlushStatus,
    pub l2_topology: Vec<crate::ipc_client::L2BackendTelemetry>,
    pub estimated_makespan_us: f64,
    pub rebalance: crate::ipc_client::RebalanceStatus,
    pub defrag_status: Option<crate::ipc_client::DefragStatusUi>,
    pub defrag_config: Option<crate::ipc_client::DefragConfigUi>,
    pub error_msg: Option<String>,
}

impl UiSnapshot {
    fn volume_for(&self, letter: char) -> Option<&VolumeInfo> {
        self.volumes
            .iter()
            .find(|v| volume_letter(&v.volume) == Some(letter.to_ascii_uppercase()))
    }

    fn is_l2_drive(&self, letter: char) -> bool {
        self.l2_topology
            .iter()
            .any(|b| path_matches_drive(&b.path, letter))
            || self
                .config
                .l2_backends
                .iter()
                .any(|path| path_matches_drive(path, letter))
            || (self.config.l2_backends.is_empty() && path_matches_drive(&self.config.l2_path, letter))
    }

    fn can_offer_format(&self, letter: char) -> bool {
        self.connected && !letter.eq_ignore_ascii_case(&'C') && self.volume_for(letter).is_none()
    }
}

pub fn render_app(app: &mut NovaCacheApp, ctx: &egui::Context, p: &Palette, snapshot: &UiSnapshot) {
    egui::CentralPanel::default()
        .frame(
            egui::Frame::NONE
                .fill(p.bg_canvas)
                .inner_margin(Margin {
                    left: 20,
                    right: 20,
                    top: 12,
                    bottom: 6,
                }),
        )
        .show(ctx, |ui| {
            let rect = Rect::from_min_max(
                ui.max_rect().min - Vec2::new(20.0, 12.0),
                ui.max_rect().max + Vec2::new(20.0, 6.0),
            );
            let mut wash = egui::Mesh::default();
            wash.colored_vertex(rect.left_top(), p.bg_sidebar);
            wash.colored_vertex(
                rect.right_top(),
                if p.is_dark {
                    Color32::from_rgb(27, 45, 63)
                } else {
                    Color32::from_rgb(216, 238, 255)
                },
            );
            wash.colored_vertex(rect.left_bottom(), p.bg_canvas);
            wash.colored_vertex(rect.right_bottom(), p.bg_canvas);
            wash.add_triangle(0, 1, 2);
            wash.add_triangle(1, 3, 2);
            ui.painter().add(egui::Shape::mesh(wash));
            render_navigation(app, ui, p, snapshot);
            render_page_header(app, ui, p, snapshot);
            let toast_dismissed = if let Some((msg, is_error, _)) = app.toast.as_ref() {
                let accent = if *is_error { p.coral } else { p.emerald };
                let mut dismissed = false;
                theme::warning_card_frame(p, accent).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let (r, _) = ui.allocate_exact_size(Vec2::splat(9.0), Sense::hover());
                        ui.painter().circle_filled(r.center(), 4.5, accent);
                        ui.vertical(|ui| {
                            ui.set_max_width((ui.available_width() - 50.0).max(100.0));
                            ui.label(theme::body_text(msg, 13.0, p.text_primary));
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add(
                                    egui::Button::new(theme::bold_text("×", 16.0, p.text_secondary))
                                        .frame(false),
                                )
                                .clicked()
                            {
                                dismissed = true;
                            }
                        });
                    });
                });
                ui.add_space(12.0);
                dismissed
            } else {
                false
            };
            if toast_dismissed {
                app.toast = None;
            }

            let showing_full_setup =
                !snapshot.connected && !app.system_mode.test_mode && app.active_tab == NavTab::Overview;
            if !app.system_mode.test_mode && !showing_full_setup {
                render_test_mode_banner(app, ui, p);
                ui.add_space(14.0);
            }

            let footer_reserve = 22.0;
            let scroll_max_h = (ui.available_height() - footer_reserve).max(120.0);
            egui::ScrollArea::vertical()
                .id_salt(("page", app.active_tab as u8))
                .auto_shrink([false, false])
                .max_height(scroll_max_h)
                .show(ui, |ui| match app.active_tab {
                    NavTab::Overview => render_overview(app, ui, p, snapshot),
                    NavTab::Storage => render_storage(app, ui, p, snapshot),
                    NavTab::Volumes => render_volumes(app, ui, p, snapshot),
                    NavTab::Statistics => render_statistics(app, ui, p, snapshot),
                    NavTab::Settings => render_settings(app, ui, p, snapshot),
                });
            render_footer(ui, p);
        });
}

fn render_navigation(app: &mut NovaCacheApp, ui: &mut egui::Ui, p: &Palette, snap: &UiSnapshot) {
    let needs_volumes = snap.connected && snap.volumes.is_empty();
    let needs_l2 = snap.connected
        && ((snap.config.l2_backends.is_empty() && snap.config.l2_path.is_empty())
            || snap.config.l2_size_gb == 0);

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        let (logo, _) = ui.allocate_exact_size(Vec2::splat(34.0), Sense::hover());
        ui.painter().rect_filled(logo, 11, p.accent_blue);
        theme::paint_prism_icon(ui.painter(), logo.shrink(3.0));
        ui.label(theme::heading_text("Nova Cache", 19.0, p.text_primary));

        ui.add_space(12.0);
        ui.spacing_mut().item_spacing.x = 3.0;
        for (tab, label, icon, attention) in [
            (NavTab::Overview, "Overview", NavIconKind::Overview, false),
            (NavTab::Storage, "Storage & Cache", NavIconKind::Storage, needs_l2),
            (NavTab::Volumes, "Volumes", NavIconKind::Volumes, needs_volumes),
            (
                NavTab::Statistics,
                "Statistics",
                NavIconKind::Statistics,
                false,
            ),
            (NavTab::Settings, "Settings", NavIconKind::Settings, false),
        ] {
            let selected = app.active_tab == tab;
            let galley = ui
                .painter()
                .layout_no_wrap(label.into(), theme::bold_font(14.0), p.text_primary);
            let size = Vec2::new(galley.size().x.ceil() + 52.0, 38.0);
            let (r, resp) = ui.allocate_exact_size(size, Sense::click());
            resp.widget_info(|| {
                egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, true, selected, label)
            });
            let fg = if selected {
                ui.painter().rect_filled(r, 19, p.bg_card);
                p.violet
            } else if resp.hovered() {
                ui.painter().rect_filled(r, 19, p.bg_card.gamma_multiply(0.55));
                p.text_primary
            } else {
                p.text_secondary
            };
            if resp.has_focus() {
                ui.painter()
                    .rect_stroke(r, 19, Stroke::new(2.0, p.violet), StrokeKind::Inside);
            }
            let center = Pos2::new(r.left() + 21.0, r.center().y);
            theme::paint_nav_icon(
                ui.painter(),
                Rect::from_center_size(center, Vec2::splat(16.0)),
                icon,
                fg,
            );
            let pos = Pos2::new(r.left() + 37.0, r.center().y - galley.size().y * 0.5);
            ui.painter()
                .galley_with_override_text_color(theme::snap_pos(ui, pos), galley, fg);
            if attention {
                ui.painter()
                    .circle_filled(r.right_center() - Vec2::new(7.5, 6.0), 3.0, p.amber);
            }
            if resp.clicked() {
                app.active_tab = tab;
            }
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if theme::theme_switcher(ui, p, &mut app.theme_mode) {
                app.applied_dark = None;
            }
        });
    });
}

fn media_name(kind: &str) -> String {
    kind.replace('_', " ").to_ascii_uppercase()
}

fn render_page_header(app: &mut NovaCacheApp, ui: &mut egui::Ui, p: &Palette, snap: &UiSnapshot) {
    let title = match app.active_tab {
        NavTab::Overview if !snap.connected && !app.system_mode.test_mode => "System Setup Required",
        NavTab::Overview => "Overview",
        NavTab::Storage => "Storage & Cache",
        NavTab::Volumes => "Volumes",
        NavTab::Statistics => "Statistics",
        NavTab::Settings => "Settings",
    };
    ui.add_space(3.0);
    ui.horizontal(|ui| {
        ui.label(theme::heading_text(title, 25.0, p.text_primary));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            if matches!(app.active_tab, NavTab::Storage | NavTab::Volumes)
                && ui.add(theme::secondary_button(p, "Refresh Drives")).clicked()
            {
                app.system_drives = crate::drives::enumerate_drives();
                app.show_toast("Drive list refreshed.", false);
            }
            if snap.connected {
                if snap.flush_status.dirty_blocks > 0 {
                    let label = format!("Flush ({})", theme::format_count(snap.flush_status.dirty_blocks));
                    if ui
                        .add(
                            egui::Button::new(theme::bold_text(label, 12.5, p.amber))
                                .fill(p.tint_amber)
                                .stroke(Stroke::new(
                                    1.0,
                                    Color32::from_rgba_unmultiplied(
                                        p.amber.r(),
                                        p.amber.g(),
                                        p.amber.b(),
                                        110,
                                    ),
                                ))
                                .corner_radius(CornerRadius::same(15))
                                .min_size(Vec2::new(0.0, 26.0)),
                        )
                        .clicked()
                    {
                        let _ = app.command_tx.send(IpcCommand::FlushNow);
                    }
                }

                let (l2_text, l2_dot, l2_bg) = match snap.stats.l2_state.as_str() {
                    "offline_l1_only" => ("L1-Only Fallback", p.amber, p.tint_amber),
                    "reconnecting" => ("L2 Reconnecting", p.accent_cyan, p.tint_cyan),
                    "disabled" => ("L2 Disabled", p.text_muted, p.tint_slate),
                    "online" => ("L2 Online", p.accent_cyan, p.tint_cyan),
                    _ => ("L2 Unknown", p.text_muted, p.tint_slate),
                };
                let l2_label = if snap.stats.l2_state == "online" && snap.l2_topology.len() > 1 {
                    let online = snap.l2_topology.iter().filter(|b| b.state == "online").count();
                    format!("L2 · {online}/{} online", snap.l2_topology.len())
                } else if snap.stats.l2_state == "online" && !snap.stats.l2_media_kind.is_empty() {
                    format!("{} · {}", l2_text, media_name(&snap.stats.l2_media_kind))
                } else {
                    l2_text.to_string()
                };
                theme::status_pill(ui, p, &l2_label, l2_dot, l2_bg);
                theme::status_pill(ui, p, "Service Online", p.emerald, p.tint_emerald);
            } else if !app.system_mode.test_mode {
                theme::status_pill(ui, p, "Setup Required", p.amber, p.tint_amber);
            } else {
                if ui.add(theme::primary_button(p, "Start Service")).clicked() {
                    let _ = app.command_tx.send(IpcCommand::RetryLaunchService);
                    app.show_toast("Requesting service startup (UAC)...", false);
                }
                theme::status_pill(ui, p, "Service Offline", p.coral, p.tint_coral);
            }
        });
    });
    ui.add_space(3.0);
}

fn muted_link(ui: &mut egui::Ui, p: &Palette, text: &str) -> egui::Response {
    let id = ui.make_persistent_id(("footer_link", text));
    let was_hovered = ui.ctx().data(|d| d.get_temp::<bool>(id).unwrap_or(false));
    let color = if was_hovered { p.accent_cyan } else { p.text_muted };
    let resp = ui.add(
        egui::Label::new(theme::body_text(text, 12.0, color)).sense(Sense::click()),
    );
    ui.ctx().data_mut(|d| d.insert_temp(id, resp.hovered()));
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        let r = resp.rect;
        let y = (r.bottom() - 1.0).round();
        ui.painter().line_segment(
            [Pos2::new(r.left(), y), Pos2::new(r.right(), y)],
            Stroke::new(1.0, p.accent_cyan),
        );
    }
    resp
}

fn render_footer(ui: &mut egui::Ui, p: &Palette) {
    ui.allocate_ui_with_layout(
        Vec2::new(ui.available_width(), 20.0),
        Layout::right_to_left(Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            if muted_link(ui, p, "Telegram")
                .on_hover_text("Telegram group — https://t.me/nova_txt")
                .clicked()
            {
                crate::open_url("https://t.me/nova_txt");
            }
            ui.label(theme::body_text("·", 12.0, p.text_muted));
            if muted_link(ui, p, "nova.gratis")
                .on_hover_text("Support / Благодарности — https://nova.gratis")
                .clicked()
            {
                crate::open_url("https://nova.gratis");
            }
            ui.label(theme::body_text("Support:", 12.0, p.text_muted));
        },
    );
}

fn render_overview(
    app: &mut NovaCacheApp,
    ui: &mut egui::Ui,
    p: &Palette,
    snap: &UiSnapshot,
) {
    if !snap.connected {
        if !app.system_mode.test_mode {
            render_startup_setup_screen(app, ui, p);
            return;
        }
        let top_pad = ((ui.available_height() - 340.0) * 0.38).max(28.0);
        ui.add_space(top_pad);
        ui.vertical_centered(|ui| {
            let card_w = 500.0f32.min(ui.available_width());
            ui.allocate_ui_with_layout(
                Vec2::new(card_w, 300.0),
                Layout::top_down(Align::Center),
                |ui| {
                    theme::card_frame(p).show(ui, |ui| {
                        ui.set_min_width(card_w - 38.0);
                        ui.vertical_centered(|ui| {
                            ui.add_space(12.0);
                            theme::paint_spinner(ui, 20.0, p.accent_cyan);
                            ui.add_space(16.0);
                            ui.label(theme::bold_text(
                                "Connecting to Nova Cache Service",
                                20.0,
                                p.text_primary,
                            ));
                            ui.add_space(8.0);
                            let msg = snap
                                .error_msg
                                .as_deref()
                                .unwrap_or("Waiting for IPC named pipe to come online...");
                            ui.label(theme::body_text(msg, 14.0, p.text_secondary));
                            ui.add_space(20.0);
                            ui.horizontal(|ui| {
                                let inner_w = ui.available_width();
                                let btn1_w = 186.0;
                                let btn2_w = 136.0;
                                let gap = 12.0;
                                ui.add_space(((inner_w - (btn1_w + btn2_w + gap)) * 0.5).max(0.0));
                                ui.spacing_mut().item_spacing.x = gap;
                                if ui
                                    .add(
                                        theme::primary_button(p, "Start Service (Admin)")
                                            .min_size(Vec2::new(btn1_w, 36.0)),
                                    )
                                    .clicked()
                                {
                                    let _ = app.command_tx.send(IpcCommand::RetryLaunchService);
                                    app.show_toast("Launching elevated service...", false);
                                }
                                if ui
                                    .add(
                                        theme::secondary_button(p, "Inspect Drives")
                                            .min_size(Vec2::new(btn2_w, 36.0)),
                                    )
                                    .clicked()
                                {
                                    app.active_tab = NavTab::Storage;
                                }
                            });
                            ui.add_space(16.0);
                            ui.label(
                                egui::RichText::new(r"IPC Pipe: \\.\pipe\NovaCacheIpc")
                                    .monospace()
                                    .size(12.0)
                                    .color(p.text_muted),
                            );
                            ui.add_space(8.0);
                        });
                    });
                },
            );
        });
        return;
    }

    let stats = &snap.stats;
    let config = &snap.config;
    let total_reads = stats.driver_cache_hits.saturating_add(stats.driver_total_reads);
    let total_io = total_reads.saturating_add(stats.driver_total_writes);
    let hit_rate = if total_reads > 0 {
        (stats.driver_cache_hits as f64 / total_reads as f64) * 100.0
    } else {
        0.0
    };

    let compact = ui.ctx().screen_rect().height() <= 640.0;
    let chart_height = if compact { 76.0 } else { 104.0 };
    ui.spacing_mut().item_spacing = Vec2::new(12.0, if compact { 8.0 } else { 12.0 });
    let panel = theme::card_frame(p).inner_margin(Margin::symmetric(16, if compact { 9 } else { 11 }));
    let boost_col = if stats.perf_multiplier > 1.01 {
        p.emerald
    } else if stats.perf_multiplier < 0.99 {
        p.coral
    } else {
        p.text_primary
    };
    let (kpi4_label, kpi4_val, kpi4_col, kpi4_sub) = if stats.l2_compressed_blocks > 0 {
        (
            "LZ4 COMPRESSION",
            saved_space(stats.l2_bytes_saved),
            p.accent_cyan,
            format!(
                "{} blocks compressed",
                theme::format_count(stats.l2_compressed_blocks)
            ),
        )
    } else {
        (
            "MISSES / EVICTIONS",
            theme::format_count(stats.misses),
            p.text_primary,
            format!("{} evicted blocks", theme::format_count(stats.evictions)),
        )
    };
    let metrics = [
        (
            "CACHE HIT RATE",
            format!("{:.1}%", hit_rate),
            p.violet,
            format!(
                "Cache: {}  ·  HDD: {}",
                theme::format_count(stats.driver_cache_hits),
                theme::format_count(stats.driver_total_reads)
            ),
        ),
        (
            "SPEED BOOST",
            format_speed_boost(stats.perf_multiplier),
            boost_col,
            if stats.effective_read_mbps > 0.0 && stats.baseline_read_mbps > 0.0 {
                format!(
                    "{} vs {}",
                    format_throughput(stats.effective_read_mbps),
                    format_throughput(stats.baseline_read_mbps)
                )
            } else {
                format!(
                    "L1 {}  ·  HDD {}",
                    latency(stats.l1_read_latency_us),
                    latency(stats.hdd_read_latency_us)
                )
            },
        ),
        (
            "TOTAL I/O REQUESTS",
            theme::format_count(total_io),
            p.text_primary,
            format!(
                "Reads: {}  ·  Writes: {}",
                theme::format_count(total_reads),
                theme::format_count(stats.driver_total_writes)
            ),
        ),
        (kpi4_label, kpi4_val, kpi4_col, kpi4_sub),
    ];
    ui.columns(4, |cols| {
        let icons = [
            MetricIcon::HitRate(hit_rate as f32 / 100.0),
            MetricIcon::Boost,
            MetricIcon::Requests,
            if stats.l2_compressed_blocks > 0 {
                MetricIcon::Compression
            } else {
                MetricIcon::Misses
            },
        ];
        for ((col, (label, value, color, subtitle)), icon) in cols.iter_mut().zip(metrics).zip(icons) {
            panel.show(col, |ui| {
                ui.set_min_width(ui.available_width());
                theme::kpi_cell(ui, p, label, &value, color, &subtitle);
                theme::metric_icon(ui, p, icon, color);
            });
        }
    });

    ui.columns(2, |cols| {
        panel.show(&mut cols[0], |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 1.0;
            ui.horizontal(|ui| {
                ui.label(theme::heading_text("Hit Rate Trend", 15.0, p.text_primary));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(theme::bold_text(format!("{hit_rate:.1}%"), 14.0, p.violet));
                });
            });
            theme::history_chart(ui, p, &app.hit_rate_history, p.violet, None, chart_height);
        });
        panel.show(&mut cols[1], |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 1.0;
            ui.horizontal(|ui| {
                ui.label(theme::heading_text("Latency Comparison", 15.0, p.text_primary));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(theme::bold_text(
                        format!("L1  {}", latency(stats.l1_read_latency_us)),
                        12.0,
                        p.emerald,
                    ));
                    ui.label(theme::bold_text(
                        format!("HDD  {}", latency(stats.hdd_read_latency_us)),
                        12.0,
                        p.accent_cyan,
                    ));
                });
            });
            theme::history_chart(
                ui,
                p,
                &app.hdd_lat_history,
                p.accent_cyan,
                Some((&app.l1_lat_history, p.emerald)),
                chart_height,
            );
        });
    });

    panel.show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.spacing_mut().item_spacing = Vec2::new(32.0, 9.0);
        ui.label(theme::heading_text(
            "Three-Tier Cache Architecture",
            15.0,
            p.text_primary,
        ));
        ui.columns(3, |cols| {
            let active = snap.volumes.iter().filter(|v| v.enabled).count();
            let flush = &snap.flush_status;
            let mode = if flush.write_back_enabled {
                "Write-Back"
            } else {
                "Write-Through"
            };
            for (col, badge, name, size, color, tint) in [
                (
                    0,
                    "L1",
                    "RAM",
                    format!("{} MB", config.l1_size_mb),
                    p.emerald,
                    p.tint_emerald,
                ),
                (
                    1,
                    "L2",
                    "SSD / USB",
                    format!("{} GB", config.l2_size_gb),
                    p.accent_cyan,
                    p.tint_cyan,
                ),
                (
                    2,
                    "HDD",
                    "Volumes",
                    format!("{active} active"),
                    p.violet,
                    p.tint_violet,
                ),
            ] {
                let ui = &mut cols[col];
                ui.spacing_mut().item_spacing = Vec2::new(7.0, 6.0);
                ui.horizontal(|ui| {
                    theme::pill_badge(ui, badge, color, tint);
                    ui.label(theme::bold_text(name, 14.0, p.text_primary));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(theme::bold_text(size, 14.0, p.text_primary));
                    });
                });
                if col == 2 {
                    bounded_label(
                        ui,
                        &format!(
                            "{mode}  ·  {} dirty  ·  {} journal",
                            theme::format_count(flush.dirty_blocks),
                            theme::format_count(flush.journal_uncommitted)
                        ),
                        ui.available_width(),
                        12.0,
                        if flush.write_back_enabled {
                            p.amber
                        } else {
                            p.text_secondary
                        },
                    );
                    ui.label(theme::bold_text(
                        format!(
                            "Read {}  ·  Write {}",
                            latency(stats.hdd_read_latency_us),
                            latency(stats.hdd_write_latency_us)
                        ),
                        12.0,
                        p.text_secondary,
                    ));
                } else {
                    let (used, total) = if col == 0 {
                        (stats.l1_block_count, stats.l1_total_blocks)
                    } else {
                        (stats.l2_block_count, stats.l2_total_blocks)
                    };
                    let frac = used as f32 / total.max(1) as f32;
                    theme::progress_bar(
                        ui,
                        p,
                        frac,
                        if col == 1 && frac > 0.85 { p.amber } else { color },
                        7.0,
                    );
                    let usage = format!(
                        "{:.1}% full  ·  {} / {} blocks",
                        frac * 100.0,
                        theme::format_count(used),
                        theme::format_count(total)
                    );
                    bounded_label(ui, &usage, ui.available_width(), 12.0, p.text_secondary);
                }
            }
        });
    });

    panel.show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.spacing_mut().item_spacing = Vec2::new(48.0, if compact { 4.0 } else { 6.0 });
        ui.label(theme::heading_text("Detailed Counters", 15.0, p.text_primary));
        ui.columns(2, |cols| {
            counter_row(
                &mut cols[0],
                p,
                "ARC Hits (T1 / T2)",
                &format!("{} / {}", stats.hits_t1, stats.hits_t2),
            );
            counter_row(&mut cols[0], p, "Cache Misses", &stats.misses.to_string());
            counter_row(
                &mut cols[0],
                p,
                "HDD Misses / Writes",
                &format!("{} / {}", stats.driver_total_reads, stats.driver_total_writes),
            );
            counter_row(
                &mut cols[0],
                p,
                "Driver Dirty Count",
                &snap.flush_status.driver_dirty_count.to_string(),
            );

            counter_row(
                &mut cols[1],
                p,
                "Ghost Hits (B1 / B2)",
                &format!("{} / {}", stats.ghost_hits_b1, stats.ghost_hits_b2),
            );
            counter_row(&mut cols[1], p, "Evictions", &stats.evictions.to_string());
            counter_row(
                &mut cols[1],
                p,
                "Driver Cache Hits",
                &stats.driver_cache_hits.to_string(),
            );
            counter_row(
                &mut cols[1],
                p,
                "Journal Uncommitted",
                &snap.flush_status.journal_uncommitted.to_string(),
            );
        });
    });
}

fn saved_space(bytes: u64) -> String {
    let mb = bytes as f64 / 1_048_576.0;
    if mb < 1024.0 {
        format!("{mb:.1} MB")
    } else {
        format_gb(mb / 1024.0)
    }
}

fn format_speed_boost(mult: f64) -> String {
    if mult >= 10_000.0 {
        format!("{mult:.0}×")
    } else if mult >= 1_000.0 {
        format!("{mult:.1}×")
    } else {
        format!("{mult:.2}×")
    }
}

fn format_throughput(mbps: f64) -> String {
    if mbps >= 1000.0 {
        format!("{:.1} GB/s", mbps / 1000.0)
    } else if mbps >= 10.0 {
        format!("{mbps:.0} MB/s")
    } else {
        format!("{mbps:.1} MB/s")
    }
}

fn latency(us: f64) -> String {
    if us >= 1000.0 {
        format!("{:.2} ms", us / 1000.0)
    } else {
        format!("{us:.0} µs")
    }
}

fn counter_row(ui: &mut egui::Ui, p: &Palette, label: &str, value: &str) {
    let (row, response) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 17.0), Sense::hover());
    let painter = ui.painter();
    let value_galley = painter.layout_no_wrap(value.to_string(), theme::bold_font(13.0), p.text_primary);
    let value_width = value_galley.size().x.min(row.width() * 0.55);
    let label_rect = Rect::from_min_max(row.min, Pos2::new(row.right() - value_width - 8.0, row.bottom()));
    let value_rect = Rect::from_min_max(Pos2::new(row.right() - value_width, row.top()), row.max);
    painter.with_clip_rect(label_rect.intersect(ui.clip_rect())).text(
        theme::snap_pos(ui, Pos2::new(row.left(), row.center().y)), egui::Align2::LEFT_CENTER,
        label, theme::bold_font(12.0), p.text_secondary);
    painter.with_clip_rect(value_rect.intersect(ui.clip_rect())).galley(
        theme::snap_pos(
            ui,
            Pos2::new(row.right() - value_galley.size().x, row.center().y - value_galley.size().y * 0.5),
        ),
        value_galley,
        p.text_primary,
    );
    response.on_hover_text(format!("{}: {}", label, value));
}

/// Keep the action area reachable even for long paths and Unicode volume labels.
fn bounded_label(ui: &mut egui::Ui, value: &str, width: f32, size: f32, color: Color32) {
    ui.scope(|ui| {
        ui.set_max_width(width);
        ui.add(egui::Label::new(theme::bold_text(value, size, color)).truncate())
            .on_hover_text(value);
    });
}

fn render_storage(app: &mut NovaCacheApp, ui: &mut egui::Ui, p: &Palette, snap: &UiSnapshot) {
    let card_inner_h = 153.0;
    ui.columns(2, |cols| {
        // L1 Cache Card
        theme::card_frame(p).show(&mut cols[0], |ui| {
            ui.set_min_width(ui.available_width());
            ui.set_min_height(card_inner_h);
            ui.horizontal(|ui| {
                ui.label(theme::heading_text("L1 Cache (RAM)", 16.0, p.text_primary));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let active_lbl = if snap.config.l1_size_mb > 0 {
                        format!("Active: {} MB", snap.config.l1_size_mb)
                    } else {
                        "Active: —".into()
                    };
                    theme::pill_badge(ui, &active_lbl, p.emerald, p.tint_emerald);
                });
            });
            ui.add_space(5.0);
            ui.horizontal(|ui| {
                ui.label(theme::body_text("Size (MB)", 13.0, p.text_secondary));
                ui.add(
                    egui::TextEdit::singleline(&mut app.l1_input)
                        .desired_width(110.0)
                        .font(FontId::proportional(14.0))
                        .margin(Margin::symmetric(9, 4))
                        .background_color(p.bg_input)
                        .text_color(p.text_primary)
                        .hint_text("512"),
                );
                if ui
                    .add_enabled(
                        snap.connected,
                        theme::primary_button_enabled(p, "Apply L1", snap.connected),
                    )
                    .clicked()
                {
                    if let Ok(l1) = app.l1_input.trim().parse::<u64>() {
                        if l1 > 0 {
                            let _ = app
                                .command_tx
                                .send(IpcCommand::SetConfig { l1: Some(l1), l2: None });
                        } else {
                            app.show_toast("L1 size must be greater than 0 MB.", true);
                        }
                    } else {
                        app.show_toast("Enter a valid L1 size in MB.", true);
                    }
                }
            });
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                for preset in [256u32, 512, 1024, 2048, 4096] {
                    let label = if preset >= 1024 {
                        format!("{} GB", preset / 1024)
                    } else {
                        format!("{} MB", preset)
                    };
                    let selected = app.l1_input.trim() == preset.to_string();
                    let mut button = theme::chip_button(p, &label);
                    if selected {
                        button = button.fill(p.tint_violet).stroke(Stroke::new(1.0, p.violet));
                    }
                    if ui.add(button).clicked() {
                        app.l1_input = preset.to_string();
                    }
                }
            });
            ui.add_space(5.0);
            let l1_pct = if snap.stats.l1_total_blocks > 0 {
                (snap.stats.l1_block_count as f32 / snap.stats.l1_total_blocks as f32).min(1.0)
            } else {
                0.0
            };
            theme::progress_bar(ui, p, l1_pct, p.emerald, 8.0);
            ui.label(theme::body_text(
                format!(
                    "{:.1}% used  ·  {} / {} blocks",
                    l1_pct * 100.0,
                    theme::format_count(snap.stats.l1_block_count),
                    theme::format_count(snap.stats.l1_total_blocks)
                ),
                12.0,
                p.text_muted,
            ));
        });

        // Write-Back & Flush Card
        theme::card_frame(p).show(&mut cols[1], |ui| {
            ui.set_min_width(ui.available_width());
            ui.set_min_height(card_inner_h);
            ui.horizontal(|ui| {
                ui.label(theme::heading_text("Write-Back & Flush", 16.0, p.text_primary));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let mut wb = snap.flush_status.write_back_enabled;
                    ui.add_enabled_ui(snap.connected, |ui| {
                        if theme::toggle_switch(ui, p, &mut wb).changed() {
                            let _ = app
                                .command_tx
                                .send(IpcCommand::SetWriteBack { enabled: wb });
                        }
                    });
                });
            });
            ui.add_space(8.0);
            ui.label(theme::body_text(
                if snap.flush_status.write_back_enabled {
                    "Write-back active: writes buffer in RAM/L2 before periodic flush."
                } else {
                    "Write-through mode: writes commit directly to backend storage."
                }, 12.0,
                p.text_secondary,
            ));
            ui.add_space(5.0);
            ui.horizontal_wrapped(|ui| {
                kv_chip(
                    ui,
                    p,
                    "Dirty",
                    &snap.flush_status.dirty_blocks.to_string(),
                    p.amber,
                );
                kv_chip(
                    ui,
                    p,
                    "Driver",
                    &snap.flush_status.driver_dirty_count.to_string(),
                    p.text_primary,
                );
                kv_chip(
                    ui,
                    p,
                    "Journal",
                    &snap.flush_status.journal_uncommitted.to_string(),
                    p.text_secondary,
                );
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(
                        snap.connected,
                        theme::secondary_button_enabled(p, "Flush Now", snap.connected),
                    )
                    .clicked()
                {
                    let _ = app.command_tx.send(IpcCommand::FlushNow);
                }
            });
        });
    });

    ui.add_space(8.0);

    // Full-Width L2 Cache Card
    theme::card_frame(p).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(theme::heading_text("L2 Cache (SSD / USB)", 16.0, p.text_primary));
            let active_path = if !snap.config.l2_backends.is_empty() {
                snap.config.l2_backends.join(", ")
            } else {
                snap.config.l2_path.clone()
            };
            if !active_path.is_empty() {
                bounded_label(ui, &active_path, 470.0, 13.0, p.accent_cyan);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if snap.connected {
                    if snap.stats.l2_state == "offline_l1_only" {
                        if ui.add(theme::primary_button(p, "Reattach L2")).clicked() {
                            let _ = app.command_tx.send(IpcCommand::ReattachL2);
                        }
                    } else if ui.add(theme::secondary_button(p, "Safe Eject L2")).clicked() {
                        let _ = app.command_tx.send(IpcCommand::DetachL2);
                    }
                }
            });
        });

        ui.add_space(6.0);

        // Live smart rebalancer progress indicator (shown while promoting / re-striping)
        if snap.rebalance.active {
            theme::subtle_card_frame(p).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                let frac = if snap.rebalance.total_candidates > 0 {
                    (snap.rebalance.moved_blocks as f32 / snap.rebalance.total_candidates as f32)
                        .clamp(0.0, 1.0)
                } else {
                    0.0
                };
                ui.horizontal(|ui| {
                    ui.label(theme::bold_text("Rebalancing L2", 13.0, p.accent_cyan));
                    ui.label(theme::body_text(&snap.rebalance.reason, 12.0, p.text_secondary));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(theme::body_text(
                            format!(
                                "{} / {} blocks",
                                snap.rebalance.moved_blocks, snap.rebalance.total_candidates
                            ),
                            12.0,
                            p.text_muted,
                        ));
                    });
                });
                ui.add_space(4.0);
                theme::progress_bar(ui, p, frac, p.accent_cyan, 6.0);
            });
            ui.add_space(5.0);
        }

        // Per-backend heterogeneous L2 topology list (speed, latency, role, share %, actions)
        if !snap.l2_topology.is_empty() {
            ui.horizontal(|ui| {
                ui.label(theme::semibold_text(
                    format!("Active L2 Backends ({})", snap.l2_topology.len()),
                    13.0,
                    p.text_secondary,
                ));
                if snap.estimated_makespan_us > 0.0 {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(theme::body_text(
                            format!("16×64KB est. {:.2} ms", snap.estimated_makespan_us / 1000.0),
                            12.0,
                            p.text_muted,
                        ));
                    });
                }
            });
            ui.add_space(6.0);
            for b in &snap.l2_topology {
                theme::subtle_card_frame(p).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(theme::bold_text(format!("#{}", b.id), 13.0, p.text_muted));
                        bounded_label(ui, &b.path, 235.0, 14.0, p.text_primary);
                        let (st_txt, st_fg, st_bg) = match b.state.as_str() {
                            "online" => ("Online", p.emerald, p.tint_emerald),
                            "draining" => ("Draining", p.amber, p.tint_slate),
                            _ => ("Offline", p.coral, p.tint_slate),
                        };
                        theme::pill_badge(ui, st_txt, st_fg, st_bg);
                        let role_txt = match b.role.as_str() {
                            "hot_stripe" => format!("Stripe {:.0}%", b.share_pct),
                            "cold_overflow" => "Overflow".to_string(),
                            _ => "Idle".to_string(),
                        };
                        let role_fg = if b.role == "hot_stripe" {
                            p.accent_cyan
                        } else {
                            p.text_muted
                        };
                        theme::pill_badge(ui, &role_txt, role_fg, p.tint_cyan);
                        let lat_us = if b.live_read_latency_us > 0.0 {
                            b.live_read_latency_us
                        } else {
                            b.rand_read_latency_us
                        };
                        ui.label(theme::body_text(
                            format!("{:.0} MB/s · {:.2} ms", b.seq_read_mbps, lat_us / 1000.0),
                            12.0,
                            p.text_secondary,
                        ));

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if snap.connected {
                                if ui.add(theme::danger_outline_button_enabled(p, "Remove", true)).clicked() {
                                    let _ = app.command_tx.send(IpcCommand::RemoveL2Backend {
                                        backend_id: b.id,
                                        safe_drain: true,
                                    });
                                }
                                if b.state == "online" {
                                    if ui.add(theme::secondary_button(p, "Safe Eject")).clicked() {
                                        let _ = app.command_tx.send(IpcCommand::DetachL2Backend {
                                            backend_id: b.id,
                                        });
                                    }
                                } else if ui.add(theme::primary_button(p, "Reattach")).clicked() {
                                    let _ = app.command_tx.send(IpcCommand::ReattachL2Backend {
                                        backend_id: b.id,
                                    });
                                }
                            }
                        });
                    });
                    if b.total_slots > 0 {
                        let used = b.total_slots.saturating_sub(b.free_slots);
                        let pct = (used as f32 / b.total_slots as f32).clamp(0.0, 1.0);
                        ui.add_space(6.0);
                        theme::progress_bar(ui, p, pct, p.accent_cyan, 6.0);
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label(theme::body_text(
                                format!(
                                    "{} GB · {} / {} slots used · {}",
                                    b.size_gb, used, b.total_slots, media_name(&b.media_kind)
                                ), 12.0,
                                p.text_muted,
                            ));
                            if snap.connected {
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let entry = app
                                        .backend_size_inputs
                                        .entry(b.id)
                                        .or_insert_with(|| b.size_gb.to_string());
                                    let parsed = entry.trim().parse::<u32>().ok().filter(|&v| v > 0);
                                    if ui
                                        .add_enabled(
                                            parsed.is_some(),
                                            theme::secondary_button_enabled(
                                                p,
                                                "Resize",
                                                parsed.is_some(),
                                            ),
                                        )
                                        .clicked()
                                    {
                                        if let Some(size_gb) = parsed {
                                            let _ = app.command_tx.send(
                                                IpcCommand::ResizeL2Backend {
                                                    backend_id: b.id,
                                                    size_gb,
                                                },
                                            );
                                        }
                                    }
                                    ui.label(theme::body_text("GB", 12.0, p.text_muted));
                                    ui.add(
                                        egui::TextEdit::singleline(entry)
                                            .desired_width(54.0)
                                            .font(FontId::proportional(12.0))
                                            .margin(Margin::symmetric(8, 3))
                                            .background_color(p.bg_input)
                                            .text_color(p.text_primary),
                                    );
                                });
                            }
                        });
                    }
                });
                ui.add_space(6.0);
            }
            ui.add_space(6.0);
        }

        let mut seen_l2_letters = [false; 26];
        let max_l2_gb: u64 = app
            .system_drives
            .iter()
            .filter(|d| {
                let is_l2 = snap.is_l2_drive(d.letter);
                let idx = d.letter.to_ascii_uppercase() as usize;
                let fresh = if (b'A' as usize..=b'Z' as usize).contains(&idx) {
                    let slot = &mut seen_l2_letters[idx - b'A' as usize];
                    if *slot {
                        false
                    } else {
                        *slot = true;
                        true
                    }
                } else {
                    false
                };
                is_l2 && fresh
            })
            .map(|d| (d.total_gb * 0.90).floor().max(0.0) as u64)
            .sum();

        ui.horizontal(|ui| {
            ui.label(theme::body_text("L2 Size (GB)", 13.0, p.text_secondary));
            ui.add(
                egui::TextEdit::singleline(&mut app.l2_input)
                    .desired_width(105.0)
                    .font(FontId::proportional(14.0))
                    .margin(Margin::symmetric(9, 4))
                    .background_color(p.bg_input)
                    .text_color(p.text_primary)
                    .hint_text("20"),
            );
            let l2_parsed = app.l2_input.trim().parse::<u64>().ok();
            let l2_valid = snap.connected
                && matches!(l2_parsed, Some(v) if v > 0 && (max_l2_gb == 0 || v <= max_l2_gb));
            if ui
                .add_enabled(
                    l2_valid,
                    theme::primary_button_enabled(p, "Apply L2 Size", l2_valid),
                )
                .clicked()
            {
                if let Some(l2) = l2_parsed {
                    let _ = app.command_tx.send(IpcCommand::SetConfig {
                        l1: None,
                        l2: Some(l2),
                    });
                }
            }
            if max_l2_gb > 0 {
                ui.label(theme::body_text(
                    format!("Max available: {} GB", max_l2_gb), 12.0,
                    p.text_muted,
                ));
            }
        });

        ui.add_space(14.0);
        ui.label(theme::body_text(
            "Select L2 backend drives (NTFS 64 KB cluster recommended)",
            13.0,
            p.text_secondary,
        ));
        ui.add_space(8.0);

        let l2_default_gb = app
            .l2_input
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|&v| v > 0)
            .unwrap_or(10);

        for drive in &app.system_drives {
            let matching_backend_id = snap
                .l2_topology
                .iter()
                .find(|b| path_matches_drive(&b.path, drive.letter))
                .map(|b| b.id);
            let is_active = snap.is_l2_drive(drive.letter);
            let cached_volume = snap.volume_for(drive.letter);

            theme::subtle_card_frame(p).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    let mut checked = is_active;
                    let can_toggle = snap.connected
                        && if is_active {
                            matching_backend_id.is_some()
                        } else {
                            cached_volume.is_none()
                        };
                    ui.add_enabled_ui(can_toggle, |ui| {
                        if ui.checkbox(&mut checked, "").changed() {
                            let drive_path = format!("{}:\\l2_cache.dat", drive.letter);
                            if checked {
                                let max_fit = (drive.free_gb * 0.80).floor() as u32;
                                let chosen_gb = l2_default_gb.min(max_fit.max(1)).max(1);
                                let _ = app.command_tx.send(IpcCommand::AddL2Backend {
                                    path: drive_path,
                                    size_gb: chosen_gb,
                                });
                            } else if let Some(bid) = matching_backend_id {
                                let _ = app.command_tx.send(IpcCommand::RemoveL2Backend {
                                    backend_id: bid,
                                    safe_drain: true,
                                });
                            }
                        }
                    });

                    ui.label(theme::bold_text(
                        format!("{}:\\", drive.letter),
                        14.5,
                        p.text_primary,
                    ));

                    let (badge_txt, badge_fg, badge_bg) = drive.badge(p);
                    theme::pill_badge(ui, badge_txt, badge_fg, badge_bg);

                    let fs_txt = if drive.fs_type.is_empty() {
                        "—"
                    } else {
                        &drive.fs_type
                    };
                    let fs_fg = if drive.fs_type.eq_ignore_ascii_case("NTFS") {
                        p.text_secondary
                    } else {
                        p.amber
                    };
                    theme::pill_badge(ui, fs_txt, fs_fg, p.bg_input);

                    if !drive.label.is_empty() {
                        bounded_label(ui, &drive.label, 260.0, 14.0, p.text_secondary);
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if let Some(vol) = cached_volume {
                            if vol.enabled {
                                theme::pill_badge(ui, "Cached Volume", p.emerald, p.tint_emerald);
                            } else {
                                theme::pill_badge(ui, "Paused Volume", p.text_muted, p.tint_slate);
                            }
                        } else if drive.letter == 'C' {
                            theme::pill_badge(ui, "System", p.text_muted, p.tint_slate);
                        } else {
                            let format_action = |ui: &mut egui::Ui| {
                                ui.add_enabled(
                                    snap.can_offer_format(drive.letter),
                                    theme::danger_outline_button_enabled(
                                        p,
                                        "Format NTFS 64KB",
                                        snap.connected,
                                    ),
                                )
                                .clicked()
                            };
                            // Keep maintenance available without presenting it as the primary L2 action.
                            let requested = if is_active {
                                let response = ui.menu_button("Drive options", |ui| {
                                    let clicked = format_action(ui);
                                    if clicked {
                                        ui.close_menu();
                                    }
                                    clicked
                                });
                                theme::pill_badge(ui, "L2 Cache Drive", p.accent_cyan, p.tint_cyan);
                                response.inner.unwrap_or(false)
                            } else {
                                format_action(ui)
                            };
                            if requested {
                                app.confirm_format_drive = Some(drive.letter);
                            }
                        }
                    });
                });

                ui.add_space(8.0);

                ui.horizontal(|ui| {
                    let caption = format!(
                        "{} free  /  {}",
                        format_gb(drive.free_gb),
                        format_gb(drive.total_gb)
                    );
                    let bar_w = (ui.available_width() - 180.0).max(100.0);
                    ui.allocate_ui_with_layout(
                        Vec2::new(bar_w, 8.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            let bar_col = if is_active {
                                p.accent_cyan
                            } else {
                                p.border_strong
                            };
                            theme::progress_bar(ui, p, drive.used_fraction(), bar_col, 7.0);
                        },
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(theme::body_text(caption, 12.0, p.text_muted));
                    });
                });
            });
            ui.add_space(6.0);
        }

        // A refresh can change a drive's role while a confirmation is open.
        app.confirm_format_drive = app.confirm_format_drive.filter(|&letter| {
            snap.can_offer_format(letter) && app.system_drives.iter().any(|d| d.letter == letter)
        });
        if let Some(target_drive) = app.confirm_format_drive {
            ui.add_space(8.0);
            theme::warning_card_frame(p, p.coral).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(theme::bold_text(
                    format!(
                        "ERASE & FORMAT {}:\\ as NTFS 64KB for Nova Cache L2?",
                        target_drive
                    ),
                    14.5,
                    p.coral,
                ));
                ui.label(theme::body_text(
                    "All existing files on this drive will be permanently deleted.",
                    13.0,
                    p.text_secondary,
                ));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.add(theme::danger_button(p, "Confirm Format")).clicked() {
                        let _ = app.command_tx.send(IpcCommand::FormatL2Drive {
                            drive: target_drive.to_string(),
                        });
                        app.confirm_format_drive = None;
                    }
                    if ui.add(theme::secondary_button(p, "Cancel")).clicked() {
                        app.confirm_format_drive = None;
                    }
                });
            });
        }
    });
}

fn kv_chip(ui: &mut egui::Ui, p: &Palette, label: &str, value: &str, value_col: Color32) {
    egui::Frame::NONE
        .fill(p.bg_input)
        .stroke(Stroke::new(1.0, p.border_subtle))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::symmetric(12, 6))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(theme::body_text(label, 12.0, p.text_muted));
                ui.label(theme::bold_text(value, 13.0, value_col));
            });
        });
}

fn render_volumes(app: &mut NovaCacheApp, ui: &mut egui::Ui, p: &Palette, snap: &UiSnapshot) {
    theme::card_frame(p).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(theme::heading_text("Active Cached Volumes", 16.0, p.text_primary));
            theme::pill_badge(
                ui,
                &format!("{} configured", snap.volumes.len()),
                p.accent_cyan,
                p.tint_cyan,
            );
        });
        ui.add_space(6.0);

        if snap.volumes.is_empty() {
            theme::subtle_card_frame(p).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(theme::body_text(
                    "No volumes are currently configured for caching.", 13.0,
                    p.text_muted,
                ));
            });
        } else {
            for vol in &snap.volumes {
                let vol_ch = volume_letter(&vol.volume);
                let info = vol_ch.and_then(|ch| {
                    app.system_drives
                        .iter()
                        .find(|d| d.letter.eq_ignore_ascii_case(&ch))
                });
                theme::subtle_card_frame(p).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let dot_col = if vol.enabled { p.emerald } else { p.text_muted };
                        let (dot_r, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
                        ui.painter().circle_filled(dot_r.center(), 4.5, dot_col);

                        let letter_str = vol_ch
                            .map(|c| c.to_string())
                            .unwrap_or_else(|| vol.volume.clone());
                        let title = match info {
                            Some(d) if !d.label.is_empty() => {
                                format!("Drive {}:\\  —  {}", letter_str, d.label)
                            }
                            _ => format!("Drive {}:\\", letter_str),
                        };
                        bounded_label(ui, &title, 220.0, 15.0, p.text_primary);

                        if let Some(d) = info {
                            let (bt, bfg, bbg) = d.badge(p);
                            theme::pill_badge(ui, bt, bfg, bbg);
                            ui.label(theme::body_text(
                                format!(
                                    "{} free / {}",
                                    format_gb(d.free_gb),
                                    format_gb(d.total_gb)
                                ), 12.0,
                                p.text_muted,
                            ));
                        }

                        if vol.enabled && !vol.workload_profile.is_empty() {
                            let (wp_fg, wp_bg) = match vol.workload_profile.as_str() {
                                "Games / Hot Random" => (p.emerald, p.tint_emerald),
                                "Apps / Mixed" => (p.accent_cyan, p.tint_cyan),
                                "Media / Sequential" => (p.amber, p.tint_amber),
                                _ => (p.text_muted, p.tint_slate),
                            };
                            theme::pill_badge(ui, &vol.workload_profile, wp_fg, wp_bg);
                        }

                        if let Some(df) = &snap.defrag_status {
                            if df.enabled {
                                let key = format!("{}:", letter_str);
                                if let Some(dv) = df.volumes.iter().find(|v| v.volume.eq_ignore_ascii_case(&key)) {
                                    if dv.is_smr_suspected {
                                        theme::pill_badge(ui, "SMR Blocked", p.coral, p.tint_coral);
                                    } else if dv.existing_vss_snapshots > 0 && !dv.eligible {
                                        theme::pill_badge(ui, "VSS Snapshots", p.amber, p.tint_amber);
                                    } else if dv.eligible {
                                        let active = df.active_volume.as_deref() == Some(key.as_str())
                                            && df.phase == "defragmenting";
                                        if active {
                                            theme::pill_badge(ui, "Defragging", p.accent_cyan, p.tint_cyan);
                                        } else {
                                            theme::pill_badge(ui, "CMR Ready", p.emerald, p.tint_emerald);
                                        }
                                    }
                                }
                            }
                        }

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add_enabled(
                                    snap.connected,
                                    theme::danger_outline_button_enabled(
                                        p,
                                        "Remove",
                                        snap.connected,
                                    ),
                                )
                                .clicked()
                            {
                                let _ = app.command_tx.send(IpcCommand::RemoveVolume {
                                    volume: vol.volume.clone(),
                                });
                            }

                            let (pill_txt, pill_fg, pill_bg) = if vol.enabled {
                                ("Enabled", p.emerald, p.tint_emerald)
                            } else {
                                ("Paused", p.text_secondary, p.tint_slate)
                            };
                            if ui
                                .add_enabled(
                                    snap.connected,
                                    egui::Button::new(theme::bold_text(pill_txt, 12.5, pill_fg))
                                        .fill(pill_bg)
                                        .stroke(Stroke::new(
                                            1.0,
                                            Color32::from_rgba_unmultiplied(
                                                pill_fg.r(),
                                                pill_fg.g(),
                                                pill_fg.b(),
                                                90,
                                            ),
                                        ))
                                        .corner_radius(CornerRadius::same(14))
                                        .min_size(Vec2::new(78.0, 28.0)),
                                )
                                .clicked()
                            {
                                let _ = app.command_tx.send(IpcCommand::SetVolumeEnabled {
                                    volume: vol.volume.clone(),
                                    enabled: !vol.enabled,
                                });
                            }
                        });
                    });
                    if vol.enabled && (vol.hits > 0 || vol.reads > 0 || vol.l2_blocks > 0) {
                        // The service reports hits separately from reads that reached disk.
                        let total_reads = vol.hits.saturating_add(vol.reads);
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 14.0;
                            ui.label(theme::body_text(
                                format!(
                                    "Hit rate: {:.1}%  ·  {} / {} reads",
                                    vol.hit_rate_pct,
                                    theme::format_count(vol.hits),
                                    theme::format_count(total_reads)
                                ),
                                12.0,
                                p.text_secondary,
                            ));
                            ui.label(theme::body_text(
                                format!("Sequential: {:.0}%", vol.seq_ratio_pct),
                                12.0,
                                p.text_muted,
                            ));
                            ui.label(theme::semibold_text(
                                format!("L2 blocks: {}", theme::format_count(vol.l2_blocks)),
                                12.0,
                                p.accent_cyan,
                            ));
                        });
                    }
                });
                ui.add_space(6.0);
            }
        }
    });

    ui.add_space(8.0);

    theme::card_frame(p).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.label(theme::heading_text("Available System Drives", 16.0, p.text_primary));
        ui.add_space(6.0);

        let available: Vec<&DriveInfo> = app
            .system_drives
            .iter()
            .filter(|d| snap.volume_for(d.letter).is_none() && !snap.is_l2_drive(d.letter))
            .collect();

        if available.is_empty() {
            ui.label(theme::body_text(
                "All detected drives are already configured.", 13.0,
                p.text_muted,
            ));
        } else {
            for drive in available {
                theme::subtle_card_frame(p).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let title = if !drive.label.is_empty() {
                            format!("{}:\\  {}", drive.letter, drive.label)
                        } else {
                            format!("{}:\\", drive.letter)
                        };
                        bounded_label(ui, &title, 220.0, 15.0, p.text_primary);
                        let (bt, bfg, bbg) = drive.badge(p);
                        theme::pill_badge(ui, bt, bfg, bbg);
                        if !drive.fs_type.is_empty() {
                            theme::pill_badge(ui, &drive.fs_type, p.text_secondary, p.bg_input);
                        }
                        ui.label(theme::body_text(
                            format!(
                                "{} free / {}",
                                format_gb(drive.free_gb),
                                format_gb(drive.total_gb)
                            ), 12.0,
                            p.text_muted,
                        ));

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add_enabled(
                                    snap.connected,
                                    theme::primary_button_enabled(
                                        p,
                                        "+ Add Volume",
                                        snap.connected,
                                    ),
                                )
                                .clicked()
                            {
                                let _ = app.command_tx.send(IpcCommand::AddVolume {
                                    volume: drive.letter.to_string(),
                                });
                            }
                        });
                    });
                });
                ui.add_space(6.0);
            }
        }
    });

    ui.add_space(6.0);
    theme::warning_card_frame(p, p.accent_cyan).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.label(theme::body_text(
            "Volume changes take effect immediately. L2 adapts to the workload on each drive.",
            13.0,
            p.text_secondary,
        ));
    });
}

fn format_bytes_compact(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn format_mb_compact(mb: u64) -> String {
    if mb >= 1024 {
        format!("{:.2} GB", mb as f64 / 1024.0)
    } else {
        format!("{mb} MB")
    }
}

fn defrag_phase_badge(enabled: bool, phase: &str, p: &Palette) -> (&'static str, Color32, Color32) {
    if !enabled {
        ("Disabled", p.text_secondary, p.tint_slate)
    } else {
        match phase {
            "defragmenting" => ("Active (Micro-Chunks)", p.emerald, p.tint_emerald),
            "scanning" => ("Scanning", p.accent_cyan, p.tint_cyan),
            "yielded_busy" => ("Yielded — HDD Busy", p.amber, p.tint_amber),
            "vss_grace_window" => ("VSS Grace Window", p.amber, p.tint_amber),
            "thermal_pause" => ("Thermal Pause", p.coral, p.tint_coral),
            "quiet_hours" => ("Quiet Hours", p.text_secondary, p.tint_slate),
            "budget_reached" => ("Daily Budget Reached", p.text_secondary, p.tint_slate),
            _ => ("Idle", p.accent_cyan, p.tint_cyan),
        }
    }
}

fn render_statistics(app: &mut NovaCacheApp, ui: &mut egui::Ui, p: &Palette, snap: &UiSnapshot) {
    let stats = &snap.stats;
    let df_cfg = snap.defrag_config.clone().unwrap_or_default();
    let df_st = snap.defrag_status.clone().unwrap_or_default();
    let compact = ui.ctx().screen_rect().height() <= 640.0;
    ui.spacing_mut().item_spacing = Vec2::new(12.0, if compact { 8.0 } else { 10.0 });
    let panel = theme::card_frame(p).inner_margin(Margin::symmetric(16, if compact { 9 } else { 11 }));

    let total_reads = stats.driver_cache_hits.saturating_add(stats.driver_total_reads);
    let hit_rate = if total_reads > 0 {
        (stats.driver_cache_hits as f64 / total_reads as f64) * 100.0
    } else {
        0.0
    };
    let paging_hits = stats
        .paging_l1_hit_irps
        .saturating_add(stats.paging_l2_hit_irps);
    let paging_hit_str = if stats.paging_read_irps > 0 {
        format!(
            "{:.1}%",
            (paging_hits as f64 / stats.paging_read_irps as f64) * 100.0
        )
    } else {
        "—".to_string()
    };
    let boost_col = if stats.perf_multiplier > 1.01 {
        p.emerald
    } else if stats.perf_multiplier < 0.99 {
        p.coral
    } else {
        p.text_primary
    };
    let boost_sub = if stats.effective_read_mbps > 0.0 && stats.baseline_read_mbps > 0.0 {
        format!(
            "{} vs {}",
            format_throughput(stats.effective_read_mbps),
            format_throughput(stats.baseline_read_mbps)
        )
    } else {
        format!(
            "L1 {}  ·  HDD {}",
            latency(stats.l1_read_latency_us),
            latency(stats.hdd_read_latency_us)
        )
    };

    // Top 4-column KPI strip
    let metrics = [
        (
            "SPEED BOOST",
            format_speed_boost(stats.perf_multiplier),
            boost_col,
            boost_sub,
            MetricIcon::Boost,
        ),
        (
            "CACHE HIT RATE",
            format!("{hit_rate:.1}%"),
            p.violet,
            format!(
                "Hits: {}  ·  HDD: {}",
                theme::format_count(stats.driver_cache_hits),
                theme::format_count(stats.driver_total_reads)
            ),
            MetricIcon::HitRate(hit_rate as f32 / 100.0),
        ),
        (
            "PAGING HIT RATE",
            paging_hit_str,
            p.accent_cyan,
            format!(
                "L1 {}  ·  L2 {}",
                format_bytes_compact(stats.paging_l1_hit_bytes),
                format_bytes_compact(stats.paging_l2_hit_bytes)
            ),
            MetricIcon::Requests,
        ),
        (
            "DEFRAG MOVED (TODAY)",
            format_mb_compact(df_st.daily_moved_mb),
            p.emerald,
            format!(
                "{} files  ·  -{} frags",
                theme::format_count(df_st.total_files_optimized),
                theme::format_count(df_st.total_fragments_reduced)
            ),
            MetricIcon::Compression,
        ),
    ];
    ui.columns(4, |cols| {
        for (col, (label, value, color, subtitle, icon)) in cols.iter_mut().zip(metrics) {
            panel.show(col, |ui| {
                ui.set_min_width(ui.available_width());
                theme::kpi_cell(ui, p, label, &value, color, &subtitle);
                theme::metric_icon(ui, p, icon, color);
            });
        }
    });

    // Card 1: Caching Acceleration
    panel.show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(theme::heading_text(
                "Caching Acceleration",
                16.0,
                p.text_primary,
            ));
            let (badge_txt, badge_fg, badge_bg) = if !snap.connected {
                ("Offline", p.text_secondary, p.tint_slate)
            } else if stats.l2_state.eq_ignore_ascii_case("online") {
                ("L2 Online", p.emerald, p.tint_emerald)
            } else if !stats.l2_state.is_empty() {
                ("L2 Degraded", p.amber, p.tint_amber)
            } else {
                ("Active", p.accent_cyan, p.tint_cyan)
            };
            theme::pill_badge(ui, badge_txt, badge_fg, badge_bg);
        });
        ui.add_space(6.0);

        ui.columns(2, |cols| {
            // Left: Paging & I/O Acceleration
            let ui_l = &mut cols[0];
            ui_l.label(theme::semibold_text(
                "Paging & I/O Acceleration",
                13.0,
                p.text_primary,
            ));
            ui_l.add_space(3.0);
            let throughput_str = if stats.effective_read_mbps > 0.0 || stats.baseline_read_mbps > 0.0 {
                format!(
                    "{} vs {}",
                    format_throughput(stats.effective_read_mbps),
                    format_throughput(stats.baseline_read_mbps)
                )
            } else {
                "—".to_string()
            };
            counter_row(ui_l, p, "Read Throughput", &throughput_str);
            counter_row(
                ui_l,
                p,
                "Latency (L1 / HDD R / W)",
                &format!(
                    "{} / {} / {}",
                    latency(stats.l1_read_latency_us),
                    latency(stats.hdd_read_latency_us),
                    latency(stats.hdd_write_latency_us)
                ),
            );
            counter_row(
                ui_l,
                p,
                "Paging Reads",
                &format!(
                    "{} ({})",
                    theme::format_count(stats.paging_read_irps),
                    format_bytes_compact(stats.paging_read_bytes)
                ),
            );
            counter_row(
                ui_l,
                p,
                "Paging L1 Hits",
                &format!(
                    "{} ({})",
                    theme::format_count(stats.paging_l1_hit_irps),
                    format_bytes_compact(stats.paging_l1_hit_bytes)
                ),
            );
            counter_row(
                ui_l,
                p,
                "Paging L2 Hits",
                &format!(
                    "{} ({})",
                    theme::format_count(stats.paging_l2_hit_irps),
                    format_bytes_compact(stats.paging_l2_hit_bytes)
                ),
            );
            counter_row(
                ui_l,
                p,
                "Paging Warmed Chunks",
                &theme::format_count(stats.paging_warm_chunks),
            );
            let bypass_pct = if stats.paging_read_irps > 0 {
                format!(
                    " ({:.1}%)",
                    (stats.paging_bypass_irps as f64 / stats.paging_read_irps as f64) * 100.0
                )
            } else {
                String::new()
            };
            counter_row(
                ui_l,
                p,
                "Paging Bypassed IRPs",
                &format!("{}{}", theme::format_count(stats.paging_bypass_irps), bypass_pct),
            );
            counter_row(
                ui_l,
                p,
                "Oversized Reads",
                &format!(
                    "{} ({})",
                    theme::format_count(stats.oversized_read_irps),
                    format_bytes_compact(stats.oversized_read_bytes)
                ),
            );

            // Right: Cache Tiers, Prefetch & Compression
            let ui_r = &mut cols[1];
            ui_r.label(theme::semibold_text(
                "Cache Tiers, Prefetch & Compression",
                13.0,
                p.text_primary,
            ));
            ui_r.add_space(3.0);

            let l1_ratio = if stats.l1_total_blocks > 0 {
                (stats.l1_block_count as f32 / stats.l1_total_blocks as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let l1_used_mb = (stats.l1_block_count.saturating_mul(64)) / 1024;
            let l1_tot_mb = (stats.l1_total_blocks.saturating_mul(64)) / 1024;
            counter_row(
                ui_r,
                p,
                "L1 RAM Usage",
                &format!(
                    "{} / {} ({:.0}%)",
                    format_mb_compact(l1_used_mb),
                    format_mb_compact(l1_tot_mb),
                    l1_ratio * 100.0
                ),
            );
            theme::progress_bar(ui_r, p, l1_ratio, p.violet, 5.0);
            ui_r.add_space(4.0);

            let l2_ratio = if stats.l2_total_blocks > 0 {
                (stats.l2_block_count as f32 / stats.l2_total_blocks as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let l2_used_mb = (stats.l2_block_count.saturating_mul(64)) / 1024;
            let l2_tot_mb = (stats.l2_total_blocks.saturating_mul(64)) / 1024;
            counter_row(
                ui_r,
                p,
                "L2 SSD Usage",
                &format!(
                    "{} / {} ({:.1}%)",
                    format_mb_compact(l2_used_mb),
                    format_mb_compact(l2_tot_mb),
                    l2_ratio * 100.0
                ),
            );
            theme::progress_bar(ui_r, p, l2_ratio, p.accent_cyan, 5.0);
            ui_r.add_space(4.0);

            let pf_total = stats.prefetch_useful.saturating_add(stats.prefetch_wasted);
            let pf_acc = if pf_total > 0 {
                format!("{:.1}%", (stats.prefetch_useful as f64 / pf_total as f64) * 100.0)
            } else {
                "—".to_string()
            };
            counter_row(
                ui_r,
                p,
                "Prefetch Ops / Useful / Wasted",
                &format!(
                    "{} / {} / {}",
                    theme::format_count(stats.prefetch_ops),
                    theme::format_count(stats.prefetch_useful),
                    theme::format_count(stats.prefetch_wasted)
                ),
            );
            counter_row(ui_r, p, "Prefetch Accuracy", &pf_acc);
            counter_row(
                ui_r,
                p,
                "LZ4 Compressed / Saved",
                &format!(
                    "{} ({})",
                    theme::format_count(stats.l2_compressed_blocks),
                    saved_space(stats.l2_bytes_saved)
                ),
            );
            counter_row(
                ui_r,
                p,
                "Ghost Hits (B1 / B2)",
                &format!(
                    "{} / {}",
                    theme::format_count(stats.ghost_hits_b1),
                    theme::format_count(stats.ghost_hits_b2)
                ),
            );
            counter_row(
                ui_r,
                p,
                "Evictions",
                &theme::format_count(stats.evictions),
            );
        });

        ui.add_space(6.0);
        ui.separator();
        ui.add_space(4.0);
        ui.label(theme::semibold_text(
            "Per-Volume Acceleration",
            13.0,
            p.text_primary,
        ));
        ui.add_space(3.0);
        if snap.volumes.is_empty() {
            ui.label(theme::body_text(
                "No cached volumes configured yet.",
                12.0,
                p.text_muted,
            ));
        } else {
            for vol in &snap.volumes {
                let vol_total = vol.hits.saturating_add(vol.reads);
                let l2_mb = (vol.l2_blocks.saturating_mul(64)) / 1024;
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    let letter = volume_letter(&vol.volume)
                        .map(|c| format!("{c}:"))
                        .unwrap_or_else(|| vol.volume.clone());
                    ui.label(theme::bold_text(letter, 13.0, p.text_primary));
                    if vol.enabled {
                        theme::pill_badge(ui, "Active", p.emerald, p.tint_emerald);
                    } else {
                        theme::pill_badge(ui, "Paused", p.amber, p.tint_amber);
                    }
                    if !vol.workload_profile.is_empty() {
                        ui.label(theme::body_text(&vol.workload_profile, 12.0, p.text_muted));
                    }
                    ui.label(theme::bold_text(
                        format!("Hit {:.1}%", vol.hit_rate_pct),
                        12.0,
                        p.violet,
                    ));
                    ui.label(theme::body_text(
                        format!(
                            "{} / {}",
                            theme::format_count(vol.hits),
                            theme::format_count(vol_total)
                        ),
                        12.0,
                        p.text_secondary,
                    ));
                    ui.label(theme::body_text(
                        format!("Seq {:.1}%", vol.seq_ratio_pct),
                        12.0,
                        p.text_secondary,
                    ));
                    ui.label(theme::body_text(
                        format!("L2 {}", format_mb_compact(l2_mb)),
                        12.0,
                        p.accent_cyan,
                    ));
                });
            }
        }
    });

    // Card 2: HDD Defragmentation Statistics
    panel.show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        let (phase_label, phase_fg, phase_bg) =
            defrag_phase_badge(df_cfg.enabled, &df_st.phase, p);
        ui.horizontal(|ui| {
            ui.label(theme::heading_text(
                "HDD Defragmentation Statistics",
                16.0,
                p.text_primary,
            ));
            theme::pill_badge(ui, phase_label, phase_fg, phase_bg);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let can_scan = snap.connected && df_cfg.enabled;
                if ui
                    .add_enabled(
                        can_scan,
                        theme::secondary_button_enabled(p, "Scan Now (Idle)", can_scan),
                    )
                    .clicked()
                {
                    let _ = app.command_tx.send(IpcCommand::TriggerDefragScan);
                }
            });
        });
        ui.add_space(6.0);

        let budget_mb = df_st
            .daily_budget_mb
            .max((df_cfg.daily_move_budget_gb as u64) * 1024);
        let budget_ratio = if budget_mb > 0 {
            (df_st.daily_moved_mb as f32 / budget_mb as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        counter_row(
            ui,
            p,
            "Daily Move Budget",
            &format!(
                "{} / {} ({:.1}%)",
                format_mb_compact(df_st.daily_moved_mb),
                format_mb_compact(budget_mb),
                budget_ratio * 100.0
            ),
        );
        theme::progress_bar(ui, p, budget_ratio, p.emerald, 5.0);
        ui.add_space(6.0);

        ui.columns(2, |cols| {
            let ui_l = &mut cols[0];
            counter_row(
                ui_l,
                p,
                "Files Optimized",
                &theme::format_count(df_st.total_files_optimized),
            );
            counter_row(
                ui_l,
                p,
                "Fragments Reduced",
                &theme::format_count(df_st.total_fragments_reduced),
            );
            counter_row(
                ui_l,
                p,
                "Co-location Groups Packed",
                &theme::format_count(df_st.colocation_groups_packed),
            );
            counter_row(
                ui_l,
                p,
                "Active Volume",
                df_st.active_volume.as_deref().unwrap_or("None"),
            );

            let ui_r = &mut cols[1];
            let vss_str = if df_st.vss_paused {
                format!(
                    "Paused ({}m / {}h max)",
                    df_st.vss_paused_secs / 60,
                    df_st.vss_max_pause_secs / 3600
                )
            } else if df_st.vss_grace_remaining_secs > 0 {
                format!("Grace ({}m left)", df_st.vss_grace_remaining_secs / 60)
            } else {
                "Normal".to_string()
            };
            counter_row(ui_r, p, "VSS Guard", &vss_str);
            counter_row(
                ui_r,
                p,
                "Windows ScheduledDefrag",
                if df_st.windows_defrag_disabled {
                    "Managed by Nova"
                } else {
                    "Default (Windows)"
                },
            );
            counter_row(
                ui_r,
                p,
                "Policy",
                &format!(
                    "{}s idle · {} MB chunk · ≤{}°C",
                    df_cfg.idle_cooldown_secs, df_cfg.chunk_size_mb, df_cfg.max_hdd_temp_c
                ),
            );
            counter_row(
                ui_r,
                p,
                "Features",
                &format!(
                    "ZBR {} · Co-loc {}",
                    if df_cfg.enable_zbr_zoning { "On" } else { "Off" },
                    if df_cfg.enable_colocation { "On" } else { "Off" }
                ),
            );
        });

        if let Some(reason) = &df_st.last_yield_reason {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(theme::semibold_text("Last Pause / Yield:", 12.0, p.amber));
                ui.label(theme::body_text(reason, 12.0, p.text_secondary));
            });
        }

        ui.add_space(6.0);
        ui.separator();
        ui.add_space(4.0);
        ui.label(theme::semibold_text(
            "Per-Volume HDD Defrag Status",
            13.0,
            p.text_primary,
        ));
        ui.add_space(3.0);
        if df_st.volumes.is_empty() {
            ui.label(theme::body_text(
                "No HDD defrag volume status reported yet.",
                12.0,
                p.text_muted,
            ));
        } else {
            for v in &df_st.volumes {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    ui.label(theme::bold_text(&v.volume, 13.0, p.text_primary));
                    if v.eligible {
                        theme::pill_badge(ui, "Eligible CMR HDD", p.emerald, p.tint_emerald);
                    } else {
                        theme::pill_badge(ui, "Blocked", p.coral, p.tint_coral);
                    }
                    let fs_media = format!(
                        "{} · {}",
                        if v.is_ntfs { "NTFS" } else { "Non-NTFS" },
                        if v.is_hdd { "HDD" } else { "SSD/Other" }
                    );
                    ui.label(theme::body_text(fs_media, 12.0, p.text_secondary));
                    if v.is_smr_suspected {
                        theme::pill_badge(ui, "SMR?", p.amber, p.tint_amber);
                    }
                    if let Some(temp) = v.temperature_c {
                        ui.label(theme::body_text(format!("{temp}°C"), 12.0, p.text_secondary));
                    }
                    if v.free_pct > 0.0 {
                        ui.label(theme::body_text(
                            format!("{:.1}% free", v.free_pct),
                            12.0,
                            p.text_secondary,
                        ));
                    }
                    ui.label(theme::body_text(
                        format!("VSS: {}", v.existing_vss_snapshots),
                        12.0,
                        p.text_secondary,
                    ));
                    ui.label(theme::body_text(
                        format!(
                            "Moved: {} ({} files, -{} frags)",
                            format_bytes_compact(v.bytes_moved),
                            theme::format_count(v.files_optimized),
                            theme::format_count(v.fragments_reduced)
                        ),
                        12.0,
                        p.text_primary,
                    ));
                    if let Some(reason) = &v.block_reason {
                        ui.label(theme::body_text(reason, 11.5, p.coral));
                    }
                });
            }
        }
    });
}

fn render_startup_setup_screen(app: &mut NovaCacheApp, ui: &mut egui::Ui, p: &Palette) {
    ui.label(theme::body_text(
        "Nova Cache loads a self-signed kernel minifilter (Novacache.sys) and needs Windows Test Mode.", 13.0,
        p.text_secondary,
    ));
    ui.add_space(10.0);

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        let (sb_txt, sb_col) = if app.system_mode.secure_boot {
            ("Enabled (Change in BIOS)", p.coral)
        } else {
            ("Disabled (Ready)", p.emerald)
        };
        kv_chip(ui, p, "Step 1 · Secure Boot", sb_txt, sb_col);

        let (tm_txt, tm_col) = if app.test_mode_pending_reboot {
            ("Configured — Restart Pending", p.accent_cyan)
        } else if app.system_mode.secure_boot {
            ("Blocked by Secure Boot", p.text_muted)
        } else {
            ("Ready to Enable", p.amber)
        };
        kv_chip(ui, p, "Step 2 · Test Mode", tm_txt, tm_col);

        if app.system_mode.hvci_enabled {
            kv_chip(ui, p, "Memory Integrity (HVCI)", "Enabled (Advisory)", p.amber);
        }
    });

    ui.add_space(12.0);

    if app.system_mode.secure_boot {
        theme::warning_card_frame(p, p.coral).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(theme::bold_text(
                "Step 1: Disable UEFI Secure Boot in BIOS / UEFI",
                17.0,
                p.text_primary,
            ));
            ui.add_space(4.0);
            ui.label(theme::body_text(
                "Software cannot disable Secure Boot automatically. Follow these steps once in BIOS/UEFI, then return to Windows:",
                13.0,
                p.text_secondary,
            ));
            ui.add_space(8.0);
            for step in [
                "1. Restart into BIOS/UEFI firmware setup (use the button below, or restart manually and press Del, F2, F10, or F12 during boot).",
                "2. Open Security or Boot → Secure Boot → set to Disabled (on some motherboards also set OS Type to Other OS).",
                "3. Press F10 (Save & Exit) to boot back into Windows. Nova Cache will reopen automatically for Step 2.",
            ] {
                ui.label(theme::semibold_text(step, 13.0, p.text_primary));
                ui.add_space(4.0);
            }
            ui.add_space(4.0);
            ui.label(theme::body_text(
                "Note: If BitLocker is enabled on your Windows drive, back up your recovery key before changing Secure Boot.", 12.0,
                p.text_muted,
            ));
            ui.add_space(8.0);
            ui.label(theme::bold_text(
                "Clicking 'Reboot into BIOS / UEFI Setup' will automatically restart your PC into firmware settings in 5 seconds. Save all open work first.",
                13.0,
                p.amber,
            ));
            ui.add_space(10.0);

            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                if ui
                    .add_enabled(
                        !app.sys_action_busy,
                        theme::primary_button_enabled(
                            p,
                            "Reboot into BIOS / UEFI Setup",
                            !app.sys_action_busy,
                        ),
                    )
                    .clicked()
                {
                    app.confirm_test_mode_action = Some(TestModeAction::RebootToBios);
                }
                if ui.add(theme::secondary_button(p, "Re-check System")).clicked() {
                    app.system_mode = crate::system_mode::query_system_driver_mode();
                }
            });

            if app.confirm_test_mode_action == Some(TestModeAction::RebootToBios) {
                ui.add_space(8.0);
                theme::subtle_card_frame(p).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(theme::bold_text(
                        "Your PC will automatically restart directly into BIOS/UEFI setup in 5 seconds. Save all open work first.",
                        13.0,
                        p.coral,
                    ));
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        if ui
                            .add_enabled(
                                !app.sys_action_busy,
                                theme::primary_button_enabled(
                                    p,
                                    "Confirm & Reboot to BIOS (5s)",
                                    !app.sys_action_busy,
                                ),
                            )
                            .clicked()
                        {
                            match crate::system_mode::request_reboot_to_bios(
                                app.sys_action_tx.clone(),
                            ) {
                                Ok(()) => {
                                    app.sys_action_busy = true;
                                    app.show_toast(
                                        "Requesting administrator approval (UAC)...",
                                        false,
                                    );
                                }
                                Err(e) => app.show_toast(e, true),
                            }
                            app.confirm_test_mode_action = None;
                        }
                        if ui.add(theme::secondary_button(p, "Cancel")).clicked() {
                            app.confirm_test_mode_action = None;
                        }
                    });
                });
            }
        });
    } else {
        theme::warning_card_frame(p, p.amber).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(theme::bold_text(
                "Enable Windows Test Mode",
                17.0,
                p.text_primary,
            ));
            ui.add_space(4.0);
            ui.label(theme::body_text(
                "Secure Boot is disabled. Nova Cache can automatically trust its signing certificate, enable Windows Test Mode (bcdedit /set testsigning on), and reopen itself after restart.",
                13.0,
                p.text_secondary,
            ));
            ui.add_space(8.0);
            ui.label(theme::bold_text(
                "Automatic PC restart: Enabling Test Mode requires restarting Windows. After you confirm, your PC will restart automatically in 5 seconds — save all open work first.",
                13.0,
                p.amber,
            ));

            if app.test_mode_pending_reboot {
                ui.add_space(6.0);
                ui.label(theme::bold_text(
                    "Test Mode has been written to BCD. Restart your PC now to finish activation.",
                    13.0,
                    p.accent_cyan,
                ));
            }
            if app.system_mode.hvci_enabled {
                ui.add_space(6.0);
                ui.label(theme::semibold_text(
                    "Advisory: Memory Integrity (HVCI) is enabled. If the driver still fails to load after entering Test Mode, turn off Memory Integrity in Windows Security → Device Security → Core Isolation.",
                    12.5,
                    p.amber,
                ));
            }
            ui.add_space(10.0);

            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                if ui
                    .add_enabled(
                        !app.sys_action_busy,
                        theme::primary_button_enabled(
                            p,
                            "Enable Test Mode & Restart PC",
                            !app.sys_action_busy,
                        ),
                    )
                    .clicked()
                {
                    app.confirm_test_mode_action = Some(TestModeAction::EnableAndReboot);
                }
                if ui.add(theme::secondary_button(p, "Re-check System")).clicked() {
                    app.system_mode = crate::system_mode::query_system_driver_mode();
                }
                if ui
                    .add(theme::secondary_button(p, "Start Service Anyway"))
                    .clicked()
                {
                    let _ = app.command_tx.send(IpcCommand::RetryLaunchService);
                    app.show_toast("Launching elevated service...", false);
                }
            });

            if app.confirm_test_mode_action == Some(TestModeAction::EnableAndReboot) {
                ui.add_space(8.0);
                theme::subtle_card_frame(p).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(theme::bold_text(
                        "Your PC will restart automatically in 5 seconds to enter Windows Test Mode. Save all open work first.",
                        13.0,
                        p.amber,
                    ));
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        if ui
                            .add_enabled(
                                !app.sys_action_busy,
                                theme::primary_button_enabled(
                                    p,
                                    "Confirm & Restart PC (5s)",
                                    !app.sys_action_busy,
                                ),
                            )
                            .clicked()
                        {
                            match crate::system_mode::request_enable_test_mode(
                                true,
                                app.sys_action_tx.clone(),
                            ) {
                                Ok(()) => {
                                    app.sys_action_busy = true;
                                    app.show_toast(
                                        "Requesting administrator approval (UAC)...",
                                        false,
                                    );
                                }
                                Err(e) => app.show_toast(e, true),
                            }
                            app.confirm_test_mode_action = None;
                        }
                        if ui
                            .add_enabled(
                                !app.sys_action_busy,
                                theme::secondary_button(p, "Enable Only (Restart Later)"),
                            )
                            .clicked()
                        {
                            match crate::system_mode::request_enable_test_mode(
                                false,
                                app.sys_action_tx.clone(),
                            ) {
                                Ok(()) => {
                                    app.sys_action_busy = true;
                                    app.show_toast(
                                        "Requesting administrator approval (UAC)...",
                                        false,
                                    );
                                }
                                Err(e) => app.show_toast(e, true),
                            }
                            app.confirm_test_mode_action = None;
                        }
                        if ui.add(theme::secondary_button(p, "Cancel")).clicked() {
                            app.confirm_test_mode_action = None;
                        }
                    });
                });
            }
        });
    }

    ui.add_space(10.0);
    ui.label(theme::body_text(
        "Note: Kernel anti-cheats (Vanguard, FACEIT, EAAC, etc.) block Test Mode. You can turn Test Mode off anytime in Settings.",
        12.0,
        p.text_muted,
    ));
}

fn render_test_mode_banner(app: &mut NovaCacheApp, ui: &mut egui::Ui, p: &Palette) {
    let accent = if app.system_mode.secure_boot {
        p.coral
    } else {
        p.amber
    };
    theme::warning_card_frame(p, accent).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.set_max_width((ui.available_width() - 280.0).max(200.0));
                ui.label(theme::bold_text(
                    "Test Mode Required to Enable Nova Cache",
                    15.5,
                    p.text_primary,
                ));
                ui.add_space(2.0);
                if app.system_mode.secure_boot {
                    ui.label(theme::bold_text(
                        "UEFI Secure Boot is enabled — disable Secure Boot in BIOS/UEFI first (Security/Boot → Secure Boot → Disabled), then return to Windows.",
                        12.5,
                        p.coral,
                    ));
                } else {
                    ui.label(theme::body_text(
                        "Nova Cache can enable Test Mode automatically. Your PC will restart automatically in 5 seconds after confirmation.",
                        13.0,
                        p.text_secondary,
                    ));
                }
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if app.system_mode.secure_boot {
                    if ui
                        .add_enabled(
                            !app.sys_action_busy,
                            theme::primary_button_enabled(
                                p,
                                "Reboot into BIOS / UEFI Setup",
                                !app.sys_action_busy,
                            ),
                        )
                        .clicked()
                    {
                        app.confirm_test_mode_action = Some(TestModeAction::RebootToBios);
                    }
                } else if ui
                    .add_enabled(
                        !app.sys_action_busy,
                        theme::primary_button_enabled(
                            p,
                            "Enable Test Mode & Restart PC",
                            !app.sys_action_busy,
                        ),
                    )
                    .clicked()
                {
                    app.confirm_test_mode_action = Some(TestModeAction::EnableAndReboot);
                }
            });
        });

        if app.active_tab == NavTab::Settings {
            return;
        }
        match app.confirm_test_mode_action {
            Some(TestModeAction::RebootToBios) => {
                ui.add_space(5.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    ui.label(theme::semibold_text(
                        "Your PC will restart automatically into BIOS/UEFI setup in 5 seconds. Save open work:",
                        12.5,
                        p.coral,
                    ));
                    if ui
                        .add_enabled(
                            !app.sys_action_busy,
                            theme::primary_button_enabled(
                                p,
                                "Confirm & Reboot to BIOS (5s)",
                                !app.sys_action_busy,
                            ),
                        )
                        .clicked()
                    {
                        match crate::system_mode::request_reboot_to_bios(app.sys_action_tx.clone())
                        {
                            Ok(()) => {
                                app.sys_action_busy = true;
                                app.show_toast("Requesting administrator approval (UAC)...", false);
                            }
                            Err(e) => app.show_toast(e, true),
                        }
                        app.confirm_test_mode_action = None;
                    }
                    if ui.add(theme::secondary_button(p, "Cancel")).clicked() {
                        app.confirm_test_mode_action = None;
                    }
                });
            }
            Some(TestModeAction::EnableAndReboot) => {
                ui.add_space(5.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    ui.label(theme::semibold_text(
                        "Your PC will restart automatically in 5 seconds. Save open work:",
                        12.5,
                        p.amber,
                    ));
                    if ui
                        .add_enabled(
                            !app.sys_action_busy,
                            theme::primary_button_enabled(
                                p,
                                "Confirm & Restart PC (5s)",
                                !app.sys_action_busy,
                            ),
                        )
                        .clicked()
                    {
                        match crate::system_mode::request_enable_test_mode(
                            true,
                            app.sys_action_tx.clone(),
                        ) {
                            Ok(()) => {
                                app.sys_action_busy = true;
                                app.show_toast("Requesting administrator approval (UAC)...", false);
                            }
                            Err(e) => app.show_toast(e, true),
                        }
                        app.confirm_test_mode_action = None;
                    }
                    if ui
                        .add_enabled(
                            !app.sys_action_busy,
                            theme::secondary_button(p, "Enable Only (Restart Later)"),
                        )
                        .clicked()
                    {
                        match crate::system_mode::request_enable_test_mode(
                            false,
                            app.sys_action_tx.clone(),
                        ) {
                            Ok(()) => {
                                app.sys_action_busy = true;
                                app.show_toast("Requesting administrator approval (UAC)...", false);
                            }
                            Err(e) => app.show_toast(e, true),
                        }
                        app.confirm_test_mode_action = None;
                    }
                    if ui.add(theme::secondary_button(p, "Cancel")).clicked() {
                        app.confirm_test_mode_action = None;
                    }
                });
            }
            _ => {}
        }
    });
}

fn render_system_driver_mode_card(
    app: &mut NovaCacheApp,
    ui: &mut egui::Ui,
    p: &Palette,
    snap: &UiSnapshot,
) {
    if !snap.connected && app.confirm_test_mode_action == Some(TestModeAction::StopService) {
        app.confirm_test_mode_action = None;
    }

    theme::card_frame(p).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(theme::heading_text("System & Driver Mode", 16.0, p.text_primary));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.add(theme::secondary_button(p, "Refresh")).clicked() {
                    app.system_mode = crate::system_mode::query_system_driver_mode();
                }
            });
        });
        ui.add_space(5.0);

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            let (svc_txt, svc_col) = if snap.connected {
                ("Running", p.emerald)
            } else {
                ("Stopped", p.coral)
            };
            kv_chip(ui, p, "Service", svc_txt, svc_col);

            let (tm_txt, tm_col) = if app.system_mode.test_mode {
                ("Active (Persistent)", p.emerald)
            } else {
                ("Inactive", p.amber)
            };
            kv_chip(ui, p, "Test Mode", tm_txt, tm_col);

            let (sb_txt, sb_col) = if app.system_mode.secure_boot {
                ("Enabled (Blocks Test Mode)", p.coral)
            } else {
                ("Disabled", p.emerald)
            };
            kv_chip(ui, p, "Secure Boot", sb_txt, sb_col);

            let mg_txt = if app.system_mode.managed_by_nova {
                "Yes"
            } else {
                "External / No"
            };
            kv_chip(ui, p, "Managed by Nova Cache", mg_txt, p.text_secondary);

            if app.system_mode.hvci_enabled {
                kv_chip(ui, p, "Memory Integrity (HVCI)", "Enabled (Advisory)", p.amber);
            }
        });

        ui.add_space(6.0);
        ui.label(theme::body_text(
            "Windows stores Test Mode permanently in BCD until disabled here or uninstalled via Uninstall-NovaCache.cmd.", 12.0,
            p.text_muted,
        ));
        if !app.system_mode.test_mode && app.system_mode.secure_boot {
            ui.add_space(4.0);
            ui.label(theme::semibold_text(
                "To enable Test Mode, first disable Secure Boot in BIOS/UEFI (Security or Boot → Secure Boot → Disabled; press Del, F2, F10, or F12 during startup).",
                12.5,
                p.coral,
            ));
        }
        ui.add_space(5.0);

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            if snap.connected {
                if ui
                    .add(theme::danger_outline_button_enabled(p, "Stop Service", true))
                    .clicked()
                {
                    app.confirm_test_mode_action = Some(TestModeAction::StopService);
                }
            } else if ui.add(theme::primary_button(p, "Start Service")).clicked() {
                let _ = app.command_tx.send(IpcCommand::RetryLaunchService);
                app.show_toast("Requesting service startup (UAC)...", false);
            }
            if !app.system_mode.test_mode {
                if app.system_mode.secure_boot {
                    if ui
                        .add_enabled(
                            !app.sys_action_busy,
                            theme::primary_button_enabled(
                                p,
                                "Reboot into BIOS / UEFI Setup",
                                !app.sys_action_busy,
                            ),
                        )
                        .clicked()
                    {
                        app.confirm_test_mode_action = Some(TestModeAction::RebootToBios);
                    }
                } else if ui
                    .add_enabled(
                        !app.sys_action_busy,
                        theme::primary_button_enabled(
                            p,
                            "Enable Test Mode & Restart PC",
                            !app.sys_action_busy,
                        ),
                    )
                    .clicked()
                {
                    app.confirm_test_mode_action = Some(TestModeAction::EnableAndReboot);
                }
            } else {
                if ui
                    .add_enabled(
                        !app.sys_action_busy,
                        theme::secondary_button(p, "Disable Test Mode & Reboot"),
                    )
                    .clicked()
                {
                    app.confirm_test_mode_action = Some(TestModeAction::DisableAndReboot);
                }
                if ui
                    .add_enabled(
                        !app.sys_action_busy,
                        theme::danger_outline_button_enabled(
                            p,
                            "Uninstall Driver & Restore Normal Mode",
                            !app.sys_action_busy,
                        ),
                    )
                    .clicked()
                {
                    app.confirm_test_mode_action = Some(TestModeAction::Uninstall);
                }
            }
        });

        match app.confirm_test_mode_action {
            Some(TestModeAction::StopService) => {
                ui.add_space(5.0);
                theme::warning_card_frame(p, p.amber).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(theme::semibold_text(
                        "Stop the Nova Cache background service? Dirty write-back blocks will be flushed and checkpoints saved; caching pauses until started again. (Closing the GUI window alone leaves the service running.)",
                        13.0,
                        p.text_primary,
                    ));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add(theme::danger_button(p, "Confirm Stop Service"))
                            .clicked()
                        {
                            let _ = app.command_tx.send(IpcCommand::Shutdown);
                            app.confirm_test_mode_action = None;
                        }
                        if ui.add(theme::secondary_button(p, "Cancel")).clicked() {
                            app.confirm_test_mode_action = None;
                        }
                    });
                });
            }
            Some(TestModeAction::RebootToBios) => {
                ui.add_space(5.0);
                theme::warning_card_frame(p, p.coral).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(theme::semibold_text(
                        "Your PC will restart automatically directly into BIOS/UEFI setup in 5 seconds. Save all open work first.",
                        13.0,
                        p.text_primary,
                    ));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(
                                !app.sys_action_busy,
                                theme::primary_button_enabled(
                                    p,
                                    "Confirm & Reboot to BIOS (5s)",
                                    !app.sys_action_busy,
                                ),
                            )
                            .clicked()
                        {
                            match crate::system_mode::request_reboot_to_bios(
                                app.sys_action_tx.clone(),
                            ) {
                                Ok(()) => {
                                    app.sys_action_busy = true;
                                    app.show_toast(
                                        "Requesting administrator approval (UAC)...",
                                        false,
                                    );
                                }
                                Err(e) => app.show_toast(e, true),
                            }
                            app.confirm_test_mode_action = None;
                        }
                        if ui.add(theme::secondary_button(p, "Cancel")).clicked() {
                            app.confirm_test_mode_action = None;
                        }
                    });
                });
            }
            Some(TestModeAction::DisableAndReboot) => {
                ui.add_space(5.0);
                theme::warning_card_frame(p, p.amber).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(theme::semibold_text(
                        "Disable Windows Test Mode and restart automatically in 5 seconds? The Nova Cache driver will stop loading until Test Mode is re-enabled.",
                        13.0,
                        p.text_primary,
                    ));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(
                                !app.sys_action_busy,
                                theme::primary_button_enabled(
                                    p,
                                    "Confirm & Reboot (5s)",
                                    !app.sys_action_busy,
                                ),
                            )
                            .clicked()
                        {
                            match crate::system_mode::request_disable_test_mode(
                                true,
                                app.sys_action_tx.clone(),
                            ) {
                                Ok(()) => {
                                    app.sys_action_busy = true;
                                    app.show_toast(
                                        "Requesting administrator approval (UAC)...",
                                        false,
                                    );
                                }
                                Err(e) => app.show_toast(e, true),
                            }
                            app.confirm_test_mode_action = None;
                        }
                        if ui
                            .add_enabled(
                                !app.sys_action_busy,
                                theme::secondary_button(p, "Disable Without Rebooting"),
                            )
                            .clicked()
                        {
                            match crate::system_mode::request_disable_test_mode(
                                false,
                                app.sys_action_tx.clone(),
                            ) {
                                Ok(()) => {
                                    app.sys_action_busy = true;
                                    app.show_toast(
                                        "Requesting administrator approval (UAC)...",
                                        false,
                                    );
                                }
                                Err(e) => app.show_toast(e, true),
                            }
                            app.confirm_test_mode_action = None;
                        }
                        if ui.add(theme::secondary_button(p, "Cancel")).clicked() {
                            app.confirm_test_mode_action = None;
                        }
                    });
                });
            }
            Some(TestModeAction::Uninstall) => {
                ui.add_space(5.0);
                theme::warning_card_frame(p, p.coral).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(theme::semibold_text(
                        "Uninstall Nova Cache minifilter driver, remove its managed certificate, and disable Test Mode if Nova Cache enabled it?",
                        13.0,
                        p.coral,
                    ));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(
                                !app.sys_action_busy,
                                theme::danger_button(p, "Confirm Uninstall"),
                            )
                            .clicked()
                        {
                            match crate::system_mode::request_uninstall(app.sys_action_tx.clone()) {
                                Ok(()) => {
                                    app.sys_action_busy = true;
                                    app.show_toast(
                                        "Requesting administrator approval (UAC)...",
                                        false,
                                    );
                                }
                                Err(e) => app.show_toast(e, true),
                            }
                            app.confirm_test_mode_action = None;
                        }
                        if ui.add(theme::secondary_button(p, "Cancel")).clicked() {
                            app.confirm_test_mode_action = None;
                        }
                    });
                });
            }
            Some(TestModeAction::EnableAndReboot) => {
                ui.add_space(5.0);
                theme::warning_card_frame(p, p.amber).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(theme::semibold_text(
                        "Enable persistent Test Mode in BCD and restart your PC automatically in 5 seconds? Save all open work first.",
                        13.0,
                        p.text_primary,
                    ));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(
                                !app.sys_action_busy,
                                theme::primary_button_enabled(
                                    p,
                                    "Confirm & Restart PC (5s)",
                                    !app.sys_action_busy,
                                ),
                            )
                            .clicked()
                        {
                            match crate::system_mode::request_enable_test_mode(
                                true,
                                app.sys_action_tx.clone(),
                            ) {
                                Ok(()) => {
                                    app.sys_action_busy = true;
                                    app.show_toast(
                                        "Requesting administrator approval (UAC)...",
                                        false,
                                    );
                                }
                                Err(e) => app.show_toast(e, true),
                            }
                            app.confirm_test_mode_action = None;
                        }
                        if ui
                            .add_enabled(
                                !app.sys_action_busy,
                                theme::secondary_button(p, "Enable Only (Restart Later)"),
                            )
                            .clicked()
                        {
                            match crate::system_mode::request_enable_test_mode(
                                false,
                                app.sys_action_tx.clone(),
                            ) {
                                Ok(()) => {
                                    app.sys_action_busy = true;
                                    app.show_toast(
                                        "Requesting administrator approval (UAC)...",
                                        false,
                                    );
                                }
                                Err(e) => app.show_toast(e, true),
                            }
                            app.confirm_test_mode_action = None;
                        }
                        if ui.add(theme::secondary_button(p, "Cancel")).clicked() {
                            app.confirm_test_mode_action = None;
                        }
                    });
                });
            }
            None => {}
        }
    });
}

fn render_settings(
    app: &mut NovaCacheApp,
    ui: &mut egui::Ui,
    p: &Palette,
    snap: &UiSnapshot,
) {
    theme::card_frame(p).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.label(theme::heading_text("Startup & Appearance", 16.0, p.text_primary));
        ui.add_space(8.0);

        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    ui.label(theme::semibold_text(
                        "Launch Nova Cache on Windows startup",
                        14.0,
                        p.text_primary,
                    ));
                    if app.startup_enabled {
                        theme::pill_badge(ui, "Enabled", p.emerald, p.tint_emerald);
                    } else {
                        theme::pill_badge(ui, "Disabled", p.text_secondary, p.tint_slate);
                    }
                });
                ui.add_space(2.0);
                ui.label(theme::body_text(
                    "Opens the dashboard when you sign in to Windows.", 12.0,
                    p.text_muted,
                ));
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let target_state = !app.startup_enabled;
                let btn = if app.startup_enabled {
                    theme::secondary_button(p, "Disable Auto-Start")
                } else {
                    theme::primary_button(p, "Enable Auto-Start")
                };
                if ui.add(btn).clicked() {
                    match crate::system_mode::set_startup_shortcut_enabled(target_state) {
                        Ok(()) => {
                            app.startup_enabled = target_state;
                            if target_state {
                                app.show_toast(
                                    "Added Nova Cache.lnk to Windows Startup folder.",
                                    false,
                                );
                            } else {
                                app.show_toast(
                                    "Removed Nova Cache.lnk from Windows Startup folder.",
                                    false,
                                );
                            }
                        }
                        Err(e) => app.show_toast(e, true),
                    }
                }
            });
        });

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(8.0);

        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(theme::semibold_text("Color Theme", 14.0, p.text_primary));
                ui.add_space(2.0);
                ui.label(theme::body_text(
                    "Choose Light, follow Windows, or use Dark.", 12.0,
                    p.text_muted,
                ));
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if theme::theme_switcher(ui, p, &mut app.theme_mode) {
                    app.applied_dark = None;
                }
            });
        });
    });

    ui.add_space(8.0);
    render_system_driver_mode_card(app, ui, p, snap);
    ui.add_space(8.0);
    render_defrag_settings_card(app, ui, p, snap);
}

fn render_defrag_settings_card(
    app: &mut NovaCacheApp,
    ui: &mut egui::Ui,
    p: &Palette,
    snap: &UiSnapshot,
) {
    let df_cfg = snap.defrag_config.clone().unwrap_or_default();
    let df_st = snap.defrag_status.clone().unwrap_or_default();
    let connected = snap.connected;

    let (phase_label, phase_fg, phase_bg) = if !df_cfg.enabled {
        ("Disabled", p.text_secondary, p.tint_slate)
    } else {
        match df_st.phase.as_str() {
            "defragmenting" => ("Active (Micro-Chunks)", p.emerald, p.tint_emerald),
            "scanning" => ("Scanning", p.accent_cyan, p.tint_cyan),
            "yielded_busy" => ("Yielded — HDD Busy", p.amber, p.tint_amber),
            "vss_grace_window" => ("VSS Grace Window", p.amber, p.tint_amber),
            "thermal_pause" => ("Thermal Pause", p.coral, p.tint_coral),
            "quiet_hours" => ("Quiet Hours", p.text_secondary, p.tint_slate),
            "budget_reached" => ("Daily Budget Reached", p.text_secondary, p.tint_slate),
            _ => ("Idle", p.accent_cyan, p.tint_cyan),
        }
    };

    theme::card_frame(p).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(theme::heading_text(
                "Smart HDD Defragmentation (Opt-In)",
                16.0,
                p.text_primary,
            ));
            theme::pill_badge(ui, phase_label, phase_fg, phase_bg);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let target = !df_cfg.enabled;
                let btn = if df_cfg.enabled {
                    theme::secondary_button_enabled(p, "Disable", connected)
                } else {
                    theme::primary_button_enabled(p, "Enable", connected)
                };
                if ui.add_enabled(connected, btn).clicked() {
                    let _ = app.command_tx.send(IpcCommand::SetDefragConfig {
                        enabled: Some(target),
                        pause_vss_during_defrag: None,
                        enable_colocation: None,
                        enable_zbr_zoning: None,
                        disable_windows_scheduled_defrag: None,
                        allow_with_existing_snapshots: None,
                    });
                }
                if df_cfg.enabled {
                    if ui
                        .add_enabled(
                            connected,
                            theme::secondary_button_enabled(p, "Scan Now (Idle)", connected),
                        )
                        .clicked()
                    {
                        let _ = app.command_tx.send(IpcCommand::TriggerDefragScan);
                    }
                }
            });
        });
        ui.add_space(4.0);
        ui.label(theme::body_text(
            "CMR NTFS HDDs only. Uses crash-safe in-volume FSCTL_MOVE_FILE micro-chunks with instant pause on any external HDD I/O. SSDs and suspected SMR drives are automatically blocked.", 12.0,
            p.text_muted,
        ));

        ui.add_space(8.0);
        ui.separator();
        ui.add_space(6.0);

        let mut row = |title: &str, desc: &str, value: bool, on_toggle: &mut dyn FnMut(bool)| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(theme::semibold_text(title, 13.5, p.text_primary));
                    ui.label(theme::body_text(desc, 12.0, p.text_muted));
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let label = if value { "On" } else { "Off" };
                    let btn = if value {
                        theme::primary_button_enabled(p, label, connected)
                    } else {
                        theme::secondary_button_enabled(p, label, connected)
                    };
                    if ui.add_enabled(connected, btn).clicked() {
                        on_toggle(!value);
                    }
                });
            });
            ui.add_space(4.0);
        };

        let tx = app.command_tx.clone();
        row(
            "Trace-Driven Cold-Start Co-Location",
            "Packs LaunchReplay boot/game sequences contiguously on outer HDD tracks.",
            df_cfg.enable_colocation,
            &mut |v| {
                let _ = tx.send(IpcCommand::SetDefragConfig {
                    enabled: None,
                    pause_vss_during_defrag: None,
                    enable_colocation: Some(v),
                    enable_zbr_zoning: None,
                    disable_windows_scheduled_defrag: None,
                    allow_with_existing_snapshots: None,
                });
            },
        );
        let tx = app.command_tx.clone();
        row(
            "ZBR Hot/Cold Track Zoning",
            "Keeps hot data on faster outer tracks and moves large cold/torrent files inward.",
            df_cfg.enable_zbr_zoning,
            &mut |v| {
                let _ = tx.send(IpcCommand::SetDefragConfig {
                    enabled: None,
                    pause_vss_during_defrag: None,
                    enable_colocation: None,
                    enable_zbr_zoning: Some(v),
                    disable_windows_scheduled_defrag: None,
                    allow_with_existing_snapshots: None,
                });
            },
        );
        let tx = app.command_tx.clone();
        row(
            "Pause New VSS Shadow Copies (Max 24h)",
            "Pauses VSS while defrag runs, then restores it for a 30m grace window so shadow copies run. Volumes with pre-existing snapshots are still skipped by default.",
            df_cfg.pause_vss_during_defrag,
            &mut |v| {
                let _ = tx.send(IpcCommand::SetDefragConfig {
                    enabled: None,
                    pause_vss_during_defrag: Some(v),
                    enable_colocation: None,
                    enable_zbr_zoning: None,
                    disable_windows_scheduled_defrag: None,
                    allow_with_existing_snapshots: None,
                });
            },
        );
        let tx = app.command_tx.clone();
        row(
            "Disable Windows ScheduledDefrag",
            "Replaces Windows HDD scheduled defrag while preserving weekly TRIM-only on fixed SSDs.",
            df_cfg.disable_windows_scheduled_defrag,
            &mut |v| {
                let _ = tx.send(IpcCommand::SetDefragConfig {
                    enabled: None,
                    pause_vss_during_defrag: None,
                    enable_colocation: None,
                    enable_zbr_zoning: None,
                    disable_windows_scheduled_defrag: Some(v),
                    allow_with_existing_snapshots: None,
                });
            },
        );

        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 14.0;
            ui.label(theme::body_text(
                format!(
                    "Daily budget: {} / {} MB",
                    df_st.daily_moved_mb,
                    df_st.daily_budget_mb.max((df_cfg.daily_move_budget_gb as u64) * 1024)
                ), 12.0,
                p.text_secondary,
            ));
            ui.label(theme::body_text(
                format!("Files optimized: {}", df_st.total_files_optimized), 12.0,
                p.text_secondary,
            ));
            ui.label(theme::body_text(
                format!("Fragments reduced: {}", df_st.total_fragments_reduced), 12.0,
                p.text_secondary,
            ));
            if df_st.vss_paused {
                ui.label(theme::semibold_text(
                    format!(
                        "VSS paused: {}m / {}h max",
                        df_st.vss_paused_secs / 60,
                        df_st.vss_max_pause_secs / 3600
                    ),
                    12.5,
                    p.amber,
                ));
            } else if df_st.vss_grace_remaining_secs > 0 {
                ui.label(theme::semibold_text(
                    format!("VSS grace: {}m left", df_st.vss_grace_remaining_secs / 60),
                    12.5,
                    p.amber,
                ));
            }
            if let Some(reason) = &df_st.last_yield_reason {
                if df_cfg.enabled {
                    ui.label(theme::body_text(
                        format!("Last pause: {}", reason),
                        12.0,
                        p.text_muted,
                    ));
                }
            }
        });
    });
}

fn volume_letter(s: &str) -> Option<char> {
    // IPC uses bare letters. Older configurations can contain Windows roots or paths.
    let trimmed = s.trim();
    let stripped = trimmed.strip_prefix(r"\\?\").unwrap_or(trimmed);
    match stripped.as_bytes() {
        [letter] | [letter, b':', ..] if letter.is_ascii_alphabetic() => {
            Some(letter.to_ascii_uppercase() as char)
        }
        _ => None,
    }
}

fn path_matches_drive(path: &str, letter: char) -> bool {
    volume_letter(path) == Some(letter.to_ascii_uppercase())
}
