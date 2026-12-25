use eframe::egui::{
    self, Align, Color32, CornerRadius, FontId, Layout, Margin, Pos2, Rect, Sense, Stroke,
    StrokeKind, Vec2,
};

use crate::drives::{format_gb, DriveInfo};
use crate::ipc_client::{AppConfig, AppFlushStatus, AppStats, IpcCommand, VolumeInfo};
use crate::theme::{self, NavIconKind, Palette};
use crate::{NavTab, NovaCacheApp, TestMode, TestModeAction};

pub struct UiSnapshot {
    pub connected: bool,
    pub stats: AppStats,
    pub config: AppConfig,
    pub volumes: Vec<VolumeInfo>,
    pub flush_status: AppFlushStatus,
    pub l2_topology: Vec<crate::ipc_client::L2BackendTelemetry>,
    pub estimated_makespan_us: f64,
    pub rebalance: crate::ipc_client::RebalanceStatus,
    pub error_msg: Option<String>,
}

pub fn render_app(
    app: &mut NovaCacheApp,
    ctx: &egui::Context,
    p: &Palette,
    snapshot: &UiSnapshot,
) {
    render_top_bar(app, ctx, p, snapshot);
    render_nav_rail(app, ctx, p, snapshot);

    egui::CentralPanel::default()
        .frame(
            egui::Frame::NONE
                .fill(p.bg_canvas)
                .inner_margin(Margin::symmetric(24, 20)),
        )
        .show(ctx, |ui| {
            if let Some((msg, is_error, _)) = app.toast.clone() {
                let accent = if is_error { p.coral } else { p.emerald };
                theme::warning_card_frame(p, accent).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let (r, _) = ui.allocate_exact_size(Vec2::splat(9.0), Sense::hover());
                        ui.painter().circle_filled(r.center(), 4.5, accent);
                        ui.label(theme::semibold_text(&msg, 13.5, p.text_primary));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add(
                                    egui::Button::new(
                                        theme::bold_text("×", 16.0, p.text_secondary),
                                    )
                                    .frame(false),
                                )
                                .clicked()
                            {
                                app.toast = None;
                            }
                        });
                    });
                });
                ui.add_space(12.0);
            }

            if !app.system_mode.test_mode {
                render_test_mode_banner(app, ui, p);
                ui.add_space(14.0);
            }

            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| match app.active_tab {
                    NavTab::Overview => render_overview(app, ui, p, snapshot),
                    NavTab::Storage => render_storage(app, ui, p, snapshot),
                    NavTab::Volumes => render_volumes(app, ui, p, snapshot),
                    NavTab::Diagnostics => render_diagnostics(app, ui, p, snapshot),
                });
        });
}

fn render_top_bar(app: &mut NovaCacheApp, ctx: &egui::Context, p: &Palette, snap: &UiSnapshot) {
    egui::TopBottomPanel::top("top_header")
        .exact_height(58.0)
        .frame(
            egui::Frame::NONE
                .fill(p.bg_sidebar)
                .inner_margin(Margin::symmetric(18, 10))
                .stroke(Stroke::NONE),
        )
        .show(ctx, |ui| {
            let rect = ui.max_rect();
            ui.painter().line_segment(
                [
                    Pos2::new(rect.left() - 18.0, rect.bottom() + 10.0),
                    Pos2::new(rect.right() + 18.0, rect.bottom() + 10.0),
                ],
                Stroke::new(1.0, p.border_subtle),
            );

            ui.horizontal_centered(|ui| {
                // Brand mark + title + version capsule
                let (icon_rect, _) = ui.allocate_exact_size(Vec2::splat(30.0), Sense::hover());
                let icon_bg = if p.is_dark {
                    Color32::from_rgb(14, 21, 37)
                } else {
                    p.tint_cyan
                };
                ui.painter()
                    .rect_filled(icon_rect, CornerRadius::same(9), icon_bg);
                ui.painter().rect_stroke(
                    icon_rect,
                    CornerRadius::same(9),
                    Stroke::new(
                        1.0,
                        Color32::from_rgba_unmultiplied(
                            p.accent_cyan.r(),
                            p.accent_cyan.g(),
                            p.accent_cyan.b(),
                            95,
                        ),
                    ),
                    StrokeKind::Inside,
                );
                theme::paint_prism_icon(ui.painter(), icon_rect.shrink(4.0), p);

                ui.add_space(4.0);
                ui.label(theme::heading_text("Nova Cache", 18.0, p.text_primary));
                theme::pill_badge(ui, "v1.0", p.accent_cyan, p.tint_cyan);

                // Right controls: Theme Switcher + Status pills
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;

                    if theme::theme_switcher(ui, p, &mut app.theme_mode) {
                        app.applied_dark = None;
                    }

                    if snap.connected {
                        if snap.flush_status.dirty_blocks > 0 {
                            let label = format!("Flush ({})", snap.flush_status.dirty_blocks);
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
                                        .min_size(Vec2::new(0.0, 30.0)),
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
                            _ => ("L2 Online", p.accent_cyan, p.tint_cyan),
                        };
                        let l2_label = if snap.stats.l2_state == "online"
                            && !snap.stats.l2_media_kind.is_empty()
                        {
                            format!("{} · {}", l2_text, snap.stats.l2_media_kind)
                        } else {
                            l2_text.to_string()
                        };
                        theme::status_pill(ui, p, &l2_label, l2_dot, l2_bg);
                        theme::status_pill(ui, p, "Service Online", p.emerald, p.tint_emerald);
                    } else {
                        if ui.add(theme::primary_button(p, "Start Service")).clicked() {
                            let _ = app.command_tx.send(IpcCommand::RetryLaunchService);
                            app.show_toast("Requesting service startup (UAC)...", false);
                        }
                        let t = (ctx.input(|i| i.time) * 3.0).sin() as f32 * 0.5 + 0.5;
                        let pulse = Color32::from_rgba_unmultiplied(
                            p.coral.r(),
                            p.coral.g(),
                            p.coral.b(),
                            (155.0 + 100.0 * t) as u8,
                        );
                        theme::status_pill(ui, p, "Service Offline", pulse, p.tint_coral);
                    }
                });
            });
        });
}

fn render_nav_rail(app: &mut NovaCacheApp, ctx: &egui::Context, p: &Palette, snap: &UiSnapshot) {
    let needs_volumes = snap.connected && snap.volumes.is_empty();
    let needs_l2 = snap.connected
        && ((snap.config.l2_backends.is_empty() && snap.config.l2_path.is_empty())
            || snap.config.l2_size_gb == 0);

    egui::SidePanel::left("nav_rail")
        .exact_width(226.0)
        .resizable(false)
        .frame(
            egui::Frame::NONE
                .fill(p.bg_sidebar)
                .inner_margin(Margin::symmetric(14, 16)),
        )
        .show(ctx, |ui| {
            let rect = ui.max_rect();
            ui.painter().line_segment(
                [
                    Pos2::new(rect.right() + 14.0, rect.top() - 16.0),
                    Pos2::new(rect.right() + 14.0, rect.bottom() + 16.0),
                ],
                Stroke::new(1.0, p.border_subtle),
            );

            ui.label(theme::bold_text("NAVIGATION", 11.5, p.text_muted));
            ui.add_space(6.0);

            let items = [
                (NavTab::Overview, "Overview", NavIconKind::Overview, false),
                (
                    NavTab::Storage,
                    "Storage & Cache",
                    NavIconKind::Storage,
                    needs_l2,
                ),
                (NavTab::Volumes, "Volumes", NavIconKind::Volumes, needs_volumes),
                (
                    NavTab::Diagnostics,
                    "Diagnostics",
                    NavIconKind::Diagnostics,
                    false,
                ),
            ];

            for (tab, label, icon_kind, show_dot) in items {
                let selected = app.active_tab == tab;
                let desired = Vec2::new(ui.available_width(), 40.0);
                let (btn_rect, resp) = ui.allocate_exact_size(desired, Sense::click());

                if resp.hovered() {
                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                }

                let pill_r = CornerRadius::same(20);
                if selected {
                    ui.painter().rect_filled(btn_rect, pill_r, p.tint_cyan);
                    ui.painter().rect_stroke(
                        btn_rect,
                        pill_r,
                        Stroke::new(
                            1.0,
                            Color32::from_rgba_unmultiplied(
                                p.accent_cyan.r(),
                                p.accent_cyan.g(),
                                p.accent_cyan.b(),
                                85,
                            ),
                        ),
                        StrokeKind::Inside,
                    );
                } else if resp.hovered() {
                    ui.painter().rect_filled(btn_rect, pill_r, p.bg_card_subtle);
                }

                let fg = if selected {
                    p.text_primary
                } else if resp.hovered() {
                    p.text_primary
                } else {
                    p.text_secondary
                };
                let icon_col = if selected { p.accent_cyan } else { fg };

                let icon_r = Rect::from_center_size(
                    Pos2::new(btn_rect.left() + 22.0, btn_rect.center().y),
                    Vec2::splat(17.0),
                );
                theme::paint_nav_icon(ui.painter(), icon_r, icon_kind, icon_col);

                ui.painter().text(
                    theme::snap_pos(ui, Pos2::new(btn_rect.left() + 42.0, btn_rect.center().y)),
                    egui::Align2::LEFT_CENTER,
                    label,
                    theme::bold_font(14.0),
                    fg,
                );

                if show_dot {
                    ui.painter().circle_filled(
                        Pos2::new(btn_rect.right() - 14.0, btn_rect.center().y),
                        4.0,
                        p.accent_cyan,
                    );
                }

                if resp.clicked() {
                    app.active_tab = tab;
                }
                ui.add_space(2.0);
            }

            // Pin footer links & ACTIVE CONFIG card cleanly to the bottom of the rail
            ui.with_layout(Layout::bottom_up(Align::LEFT), |ui| {
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    if muted_link(ui, p, "nova.gratis").clicked() {
                        crate::open_url("https://nova.gratis");
                    }
                    ui.label(theme::bold_text("·", 13.0, p.text_muted));
                    if muted_link(ui, p, "Telegram").clicked() {
                        crate::open_url("https://t.me/nova_txt");
                    }
                });
                ui.add_space(8.0);
                ui.allocate_ui_with_layout(
                    Vec2::new(ui.available_width(), 148.0),
                    Layout::top_down(Align::LEFT),
                    |ui| {
                        theme::subtle_card_frame(p).show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.label(theme::bold_text("ACTIVE CONFIG", 11.0, p.text_muted));
                            ui.add_space(6.0);
                            let l1_txt = if snap.config.l1_size_mb > 0 {
                                format!("{} MB", snap.config.l1_size_mb)
                            } else {
                                "—".into()
                            };
                            let l2_txt = if snap.config.l2_size_gb > 0 {
                                format!("{} GB", snap.config.l2_size_gb)
                            } else {
                                "—".into()
                            };
                            let blk_txt = if snap.config.block_size_kb > 0 {
                                format!("{} KB", snap.config.block_size_kb)
                            } else {
                                "64 KB".into()
                            };
                            kv_mini_row(ui, p, "L1 RAM", &l1_txt, p.emerald);
                            kv_mini_row(ui, p, "L2 Tier", &l2_txt, p.accent_cyan);
                            kv_mini_row(ui, p, "Block Size", &blk_txt, p.text_primary);
                        });
                    },
                );
            });
        });
}

fn kv_mini_row(ui: &mut egui::Ui, p: &Palette, label: &str, value: &str, value_col: Color32) {
    ui.horizontal(|ui| {
        ui.label(theme::semibold_text(label, 12.5, p.text_muted));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(theme::bold_text(value, 13.0, value_col));
        });
    });
}

fn muted_link(ui: &mut egui::Ui, p: &Palette, text: &str) -> egui::Response {
    let resp = ui.add(
        egui::Label::new(theme::bold_text(text, 12.5, p.text_secondary)).sense(Sense::click()),
    );
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        let r = resp.rect;
        ui.painter().line_segment(
            [Pos2::new(r.left(), r.bottom()), Pos2::new(r.right(), r.bottom())],
            Stroke::new(1.5, p.accent_cyan),
        );
    }
    resp
}

fn render_overview(
    app: &mut NovaCacheApp,
    ui: &mut egui::Ui,
    p: &Palette,
    snap: &UiSnapshot,
) {
    if !snap.connected {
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
                            ui.label(theme::semibold_text(msg, 14.0, p.text_secondary));
                            ui.add_space(20.0);
                            if !app.system_mode.test_mode {
                                ui.horizontal(|ui| {
                                    let inner_w = ui.available_width();
                                    let btn_w = 260.0;
                                    ui.add_space(((inner_w - btn_w) * 0.5).max(0.0));
                                    if ui
                                        .add_enabled(
                                            !app.system_mode.secure_boot,
                                            theme::primary_button_enabled(
                                                p,
                                                "Restart Windows in Test Mode",
                                                !app.system_mode.secure_boot,
                                            )
                                            .min_size(Vec2::new(btn_w, 36.0)),
                                        )
                                        .clicked()
                                    {
                                        app.confirm_test_mode_action =
                                            Some(TestModeAction::EnableAndReboot);
                                    }
                                });
                                ui.add_space(10.0);
                            }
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
    let total_requests = stats.hits_t1 + stats.hits_t2 + stats.misses;
    let hit_rate = if total_requests > 0 {
        ((stats.hits_t1 + stats.hits_t2) as f64 / total_requests as f64) * 100.0
    } else {
        0.0
    };

    ui.label(theme::heading_text("Overview", 26.0, p.text_primary));
    ui.add_space(2.0);
    ui.label(theme::semibold_text(
        "Live three-tier cache telemetry and acceleration metrics",
        13.5,
        p.text_secondary,
    ));
    ui.add_space(16.0);

    // Hero KPI Strip — ui.columns(4) eliminates staircase completely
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
            format!("{:.1} MB", stats.l2_bytes_saved as f64 / 1_048_576.0),
            p.violet,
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

    ui.columns(4, |cols| {
        theme::kpi_card(
            &mut cols[0],
            p,
            "CACHE HIT RATE",
            &format!("{:.1}%", hit_rate),
            p.emerald,
            &format!(
                "T1: {}  ·  T2: {}",
                theme::format_count(stats.hits_t1),
                theme::format_count(stats.hits_t2)
            ),
        );
        theme::kpi_card(
            &mut cols[1],
            p,
            "SPEED BOOST",
            &format!("x{:.2}", stats.perf_multiplier),
            boost_col,
            &format!(
                "L1 {} · HDD {} us",
                stats.l1_read_latency_us.round() as u64,
                stats.hdd_read_latency_us.round() as u64
            ),
        );
        theme::kpi_card(
            &mut cols[2],
            p,
            "TOTAL I/O REQUESTS",
            &theme::format_count(total_requests),
            p.text_primary,
            &format!(
                "Hits: {} / {}",
                theme::format_count(stats.driver_cache_hits),
                theme::format_count(stats.driver_total_reads)
            ),
        );
        theme::kpi_card(&mut cols[3], p, kpi4_label, &kpi4_val, kpi4_col, &kpi4_sub);
    });

    ui.add_space(16.0);

    // Three-Tier Cache Architecture Card — ui.columns(3) for razor alignment
    theme::card_frame(p).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(theme::bold_text(
                "Three-Tier Cache Architecture",
                16.0,
                p.text_primary,
            ));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(theme::semibold_text(
                    "L1 RAM  →  L2 SSD/USB  →  HDD",
                    12.5,
                    p.text_muted,
                ));
            });
        });
        ui.add_space(12.0);

        let l1_pct = if stats.l1_total_blocks > 0 {
            (stats.l1_block_count as f32 / stats.l1_total_blocks as f32).min(1.0)
        } else {
            0.0
        };
        let l2_pct = if stats.l2_total_blocks > 0 {
            (stats.l2_block_count as f32 / stats.l2_total_blocks as f32).min(1.0)
        } else {
            0.0
        };
        let active_vols = snap.volumes.iter().filter(|v| v.enabled).count();
        let tier_h = 122.0;

        ui.columns(3, |cols| {
            // L1 RAM Tier
            theme::subtle_card_frame(p).show(&mut cols[0], |ui| {
                ui.set_min_width(ui.available_width());
                ui.set_min_height(tier_h);
                ui.horizontal(|ui| {
                    theme::pill_badge(ui, "L1", p.emerald, p.tint_emerald);
                    ui.label(theme::bold_text("RAM", 14.0, p.text_primary));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(theme::bold_text(
                            format!("{} MB", config.l1_size_mb),
                            13.0,
                            p.emerald,
                        ));
                    });
                });
                ui.add_space(12.0);
                theme::progress_bar(ui, p, l1_pct, p.emerald, 9.0);
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label(theme::semibold_text(
                        format!("{:.1}% full", l1_pct * 100.0),
                        12.5,
                        p.text_secondary,
                    ));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(theme::semibold_text(
                            format!(
                                "{} / {} blk",
                                theme::format_count(stats.l1_block_count),
                                theme::format_count(stats.l1_total_blocks)
                            ),
                            12.0,
                            p.text_muted,
                        ));
                    });
                });
                ui.add_space(4.0);
                ui.label(theme::semibold_text(
                    format!("Read latency: {} us", stats.l1_read_latency_us.round() as u64),
                    12.0,
                    p.text_muted,
                ));
            });

            // L2 SSD/USB Tier
            theme::subtle_card_frame(p).show(&mut cols[1], |ui| {
                ui.set_min_width(ui.available_width());
                ui.set_min_height(tier_h);
                let l2_bar_col = if l2_pct > 0.85 {
                    p.amber
                } else {
                    p.accent_cyan
                };
                ui.horizontal(|ui| {
                    theme::pill_badge(ui, "L2", p.accent_cyan, p.tint_cyan);
                    ui.label(theme::bold_text("SSD / USB", 14.0, p.text_primary));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(theme::bold_text(
                            format!("{} GB", config.l2_size_gb),
                            13.0,
                            p.accent_cyan,
                        ));
                    });
                });
                ui.add_space(12.0);
                theme::progress_bar(ui, p, l2_pct, l2_bar_col, 9.0);
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label(theme::semibold_text(
                        format!("{:.1}% full", l2_pct * 100.0),
                        12.5,
                        p.text_secondary,
                    ));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(theme::semibold_text(
                            format!(
                                "{} / {} blk",
                                theme::format_count(stats.l2_block_count),
                                theme::format_count(stats.l2_total_blocks)
                            ),
                            12.0,
                            p.text_muted,
                        ));
                    });
                });
                ui.add_space(4.0);
                let l2_desc = if stats.l2_media_kind.is_empty() {
                    format!("State: {}", stats.l2_state)
                } else {
                    format!("{} · {}", stats.l2_media_kind, stats.l2_state)
                };
                ui.label(theme::semibold_text(l2_desc, 12.0, p.text_muted));
            });

            // Backend Volumes Tier (compact title prevents badge collision)
            theme::subtle_card_frame(p).show(&mut cols[2], |ui| {
                ui.set_min_width(ui.available_width());
                ui.set_min_height(tier_h);
                ui.horizontal(|ui| {
                    theme::pill_badge(ui, "HDD", p.text_secondary, p.tint_slate);
                    ui.label(theme::bold_text("Volumes", 14.0, p.text_primary));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        theme::pill_badge(
                            ui,
                            &format!("{} active", active_vols),
                            p.text_secondary,
                            p.bg_input,
                        );
                    });
                });
                ui.add_space(10.0);
                let (wb_txt, wb_col) = if snap.flush_status.write_back_enabled {
                    ("Write-Back: ON", p.amber)
                } else {
                    ("Write-Through", p.text_secondary)
                };
                ui.label(theme::bold_text(wb_txt, 13.0, wb_col));
                ui.add_space(6.0);
                ui.label(theme::semibold_text(
                    format!(
                        "Read: {} us  ·  Write: {} us",
                        stats.hdd_read_latency_us.round() as u64,
                        stats.hdd_write_latency_us.round() as u64
                    ),
                    12.5,
                    p.text_secondary,
                ));
                ui.add_space(4.0);
                ui.label(theme::semibold_text(
                    format!(
                        "Dirty: {}  ·  Journal: {}",
                        snap.flush_status.dirty_blocks, snap.flush_status.journal_uncommitted
                    ),
                    12.0,
                    p.text_muted,
                ));
            });
        });
    });

    ui.add_space(16.0);

    // Live Telemetry Charts — ui.columns(2) eliminates staircase
    let chart_card_h = 172.0;
    ui.columns(2, |cols| {
        theme::card_frame(p).show(&mut cols[0], |ui| {
            ui.set_min_width(ui.available_width());
            ui.set_min_height(chart_card_h);
            ui.horizontal(|ui| {
                ui.label(theme::bold_text("Hit Rate Trend", 15.0, p.text_primary));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(theme::bold_text(
                        format!("{:.1}%", hit_rate),
                        14.0,
                        p.emerald,
                    ));
                });
            });
            ui.add_space(8.0);
            theme::sparkline_chart(
                ui,
                p,
                &app.hit_rate_history,
                Some(100.0),
                p.emerald,
                130.0,
                "%",
            );
        });

        theme::card_frame(p).show(&mut cols[1], |ui| {
            ui.set_min_width(ui.available_width());
            ui.set_min_height(chart_card_h);
            ui.horizontal(|ui| {
                ui.label(theme::bold_text("Latency Comparison", 15.0, p.text_primary));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    theme::pill_badge(ui, "L1", p.emerald, p.tint_emerald);
                    theme::pill_badge(ui, "HDD", p.amber, p.tint_amber);
                });
            });
            ui.add_space(8.0);
            theme::dual_sparkline_chart(
                ui,
                p,
                &app.hdd_lat_history,
                p.amber,
                &app.l1_lat_history,
                p.emerald,
                130.0,
                "us",
            );
        });
    });

    ui.add_space(16.0);

    // Detailed Counters Card
    theme::card_frame(p).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.label(theme::bold_text("Detailed Counters", 16.0, p.text_primary));
        ui.add_space(10.0);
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
                "Driver Reads / Writes",
                &format!(
                    "{} / {}",
                    stats.driver_total_reads, stats.driver_total_writes
                ),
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

fn counter_row(ui: &mut egui::Ui, p: &Palette, label: &str, value: &str) {
    ui.horizontal(|ui| {
        ui.label(theme::semibold_text(label, 13.0, p.text_secondary));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(
                egui::RichText::new(value)
                    .size(14.0)
                    .color(p.text_primary)
                    .monospace(),
            );
        });
    });
    ui.add_space(4.0);
}

fn render_storage(app: &mut NovaCacheApp, ui: &mut egui::Ui, p: &Palette, snap: &UiSnapshot) {
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.label(theme::heading_text("Storage & Cache", 26.0, p.text_primary));
            ui.label(theme::semibold_text(
                "Configure L1 RAM pool, write-back flushing, and L2 SSD/USB backends",
                13.5,
                p.text_secondary,
            ));
        });
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui.add(theme::secondary_button(p, "Refresh Drives")).clicked() {
                app.system_drives = crate::drives::enumerate_drives();
                app.show_toast("Drive list refreshed.", false);
            }
        });
    });
    ui.add_space(16.0);

    let card_inner_h = 200.0;
    ui.columns(2, |cols| {
        // L1 Cache Card
        theme::card_frame(p).show(&mut cols[0], |ui| {
            ui.set_min_width(ui.available_width());
            ui.set_min_height(card_inner_h);
            ui.horizontal(|ui| {
                ui.label(theme::bold_text("L1 Cache (RAM)", 16.0, p.text_primary));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let active_lbl = if snap.config.l1_size_mb > 0 {
                        format!("Active: {} MB", snap.config.l1_size_mb)
                    } else {
                        "Active: —".into()
                    };
                    theme::pill_badge(ui, &active_lbl, p.emerald, p.tint_emerald);
                });
            });
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.label(theme::semibold_text("Size (MB)", 13.0, p.text_secondary));
                ui.add(
                    egui::TextEdit::singleline(&mut app.l1_input)
                        .desired_width(110.0)
                        .font(FontId::proportional(14.0))
                        .margin(Margin::symmetric(12, 6))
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
                    if ui.add(theme::chip_button(p, &label)).clicked() {
                        app.l1_input = preset.to_string();
                    }
                }
            });
            ui.add_space(10.0);
            let l1_pct = if snap.stats.l1_total_blocks > 0 {
                (snap.stats.l1_block_count as f32 / snap.stats.l1_total_blocks as f32).min(1.0)
            } else {
                0.0
            };
            theme::progress_bar(ui, p, l1_pct, p.emerald, 8.0);
            ui.label(theme::semibold_text(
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
                ui.label(theme::bold_text("Write-Back & Flush", 16.0, p.text_primary));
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
            ui.label(theme::semibold_text(
                if snap.flush_status.write_back_enabled {
                    "Write-back active: writes buffer in RAM/L2 before periodic flush."
                } else {
                    "Write-through mode: writes commit directly to backend storage."
                },
                12.5,
                p.text_secondary,
            ));
            ui.add_space(10.0);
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
            ui.add_space(12.0);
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

    ui.add_space(16.0);

    // Full-Width L2 Cache Card
    theme::card_frame(p).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(theme::bold_text("L2 Cache (SSD / USB)", 16.0, p.text_primary));
            let active_path = if !snap.config.l2_backends.is_empty() {
                snap.config.l2_backends.join(", ")
            } else {
                snap.config.l2_path.clone()
            };
            if !active_path.is_empty() {
                theme::pill_badge(ui, &active_path, p.accent_cyan, p.tint_cyan);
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

        ui.add_space(12.0);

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
                    ui.label(theme::semibold_text(&snap.rebalance.reason, 12.5, p.text_secondary));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(theme::semibold_text(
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
            ui.add_space(10.0);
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
                        ui.label(theme::semibold_text(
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
                        ui.label(theme::bold_text(&b.path, 13.5, p.text_primary));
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
                        ui.label(theme::semibold_text(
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
                            ui.label(theme::semibold_text(
                                format!(
                                    "{} GB · {} / {} slots used · {}",
                                    b.size_gb, used, b.total_slots, b.media_kind
                                ),
                                11.5,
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
                                    ui.label(theme::semibold_text("GB", 11.5, p.text_muted));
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

        let mut seen_l2_letters = std::collections::HashSet::new();
        let max_l2_gb: u64 = app
            .system_drives
            .iter()
            .filter(|d| {
                let is_l2 = snap
                    .l2_topology
                    .iter()
                    .any(|b| b.path.to_ascii_uppercase().starts_with(&format!("{}:\\", d.letter.to_ascii_uppercase())))
                    || snap
                        .config
                        .l2_backends
                        .iter()
                        .any(|path| path.to_ascii_uppercase().starts_with(&format!("{}:\\", d.letter.to_ascii_uppercase())))
                    || snap
                        .config
                        .l2_path
                        .to_ascii_uppercase()
                        .starts_with(&format!("{}:\\", d.letter.to_ascii_uppercase()));
                is_l2 && seen_l2_letters.insert(d.letter.to_ascii_uppercase())
            })
            .map(|d| (d.total_gb * 0.90).floor().max(0.0) as u64)
            .sum();

        ui.horizontal(|ui| {
            ui.label(theme::semibold_text("L2 Size (GB)", 13.0, p.text_secondary));
            ui.add(
                egui::TextEdit::singleline(&mut app.l2_input)
                    .desired_width(105.0)
                    .font(FontId::proportional(14.0))
                    .margin(Margin::symmetric(12, 6))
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
                ui.label(theme::semibold_text(
                    format!("Max available: {} GB", max_l2_gb),
                    12.5,
                    p.text_muted,
                ));
            }
        });

        ui.add_space(14.0);
        ui.label(theme::semibold_text(
            "Select L2 backend drives (NTFS 64 KB cluster recommended)",
            13.0,
            p.text_secondary,
        ));
        ui.add_space(8.0);

        let drives_clone = app.system_drives.clone();
        let l2_default_gb = app
            .l2_input
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|&v| v > 0)
            .unwrap_or(10);

        for drive in &drives_clone {
            let matching_backend_id = snap
                .l2_topology
                .iter()
                .find(|b| b.path.starts_with(&format!("{}:\\", drive.letter)))
                .map(|b| b.id);
            let is_active = matching_backend_id.is_some()
                || snap
                    .config
                    .l2_backends
                    .iter()
                    .any(|path| path.starts_with(&format!("{}:\\", drive.letter)))
                || (snap.config.l2_backends.is_empty()
                    && snap
                        .config
                        .l2_path
                        .starts_with(&format!("{}:\\", drive.letter)));
            let is_cached_vol = snap
                .volumes
                .iter()
                .any(|v| v.enabled && v.volume.starts_with(drive.letter));

            theme::subtle_card_frame(p).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    let mut checked = is_active;
                    ui.add_enabled_ui(snap.connected, |ui| {
                        if ui.checkbox(&mut checked, "").changed() {
                            let drive_path = format!("{}:\\l2_cache.dat", drive.letter);
                            if checked {
                                let max_fit = ((drive.free_gb as f64) * 0.80).floor() as u32;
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
                        let shown = if drive.label.chars().count() > 26 {
                            let s: String = drive.label.chars().take(24).collect();
                            format!("{}…", s)
                        } else {
                            drive.label.clone()
                        };
                        ui.label(theme::semibold_text(shown, 13.5, p.text_secondary));
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if drive.letter != 'C' && !is_cached_vol {
                            if ui
                                .add_enabled(
                                    snap.connected,
                                    theme::danger_outline_button_enabled(
                                        p,
                                        "Format NTFS 64KB",
                                        snap.connected,
                                    ),
                                )
                                .clicked()
                            {
                                app.confirm_format_drive = Some(drive.letter);
                            }
                        } else if is_cached_vol {
                            theme::pill_badge(ui, "Cached Volume", p.emerald, p.tint_emerald);
                        } else {
                            theme::pill_badge(ui, "System", p.text_muted, p.tint_slate);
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
                        ui.label(theme::semibold_text(caption, 12.5, p.text_muted));
                    });
                });
            });
            ui.add_space(6.0);
        }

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
                ui.label(theme::semibold_text(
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
                ui.label(theme::semibold_text(label, 12.0, p.text_muted));
                ui.label(theme::bold_text(value, 13.0, value_col));
            });
        });
}

fn render_volumes(app: &mut NovaCacheApp, ui: &mut egui::Ui, p: &Palette, snap: &UiSnapshot) {
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.label(theme::heading_text("Volumes", 26.0, p.text_primary));
            ui.label(theme::semibold_text(
                "Select which disk volumes are accelerated by Nova Cache",
                13.5,
                p.text_secondary,
            ));
        });
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui.add(theme::secondary_button(p, "Refresh Drives")).clicked() {
                app.system_drives = crate::drives::enumerate_drives();
                app.show_toast("Drive list refreshed.", false);
            }
        });
    });
    ui.add_space(16.0);

    theme::card_frame(p).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(theme::bold_text("Active Cached Volumes", 16.0, p.text_primary));
            theme::pill_badge(
                ui,
                &format!("{} configured", snap.volumes.len()),
                p.accent_cyan,
                p.tint_cyan,
            );
        });
        ui.add_space(12.0);

        if snap.volumes.is_empty() {
            theme::subtle_card_frame(p).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(theme::semibold_text(
                    "No volumes are currently configured for caching.",
                    13.5,
                    p.text_muted,
                ));
            });
        } else {
            for vol in &snap.volumes {
                let info = app
                    .system_drives
                    .iter()
                    .find(|d| d.letter.to_string().eq_ignore_ascii_case(&vol.volume));
                theme::subtle_card_frame(p).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let dot_col = if vol.enabled { p.emerald } else { p.text_muted };
                        let (dot_r, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
                        ui.painter().circle_filled(dot_r.center(), 4.5, dot_col);

                        let title = match info {
                            Some(d) if !d.label.is_empty() => {
                                format!("Drive {}:\\  —  {}", vol.volume, d.label)
                            }
                            _ => format!("Drive {}:\\", vol.volume),
                        };
                        ui.label(theme::bold_text(title, 14.5, p.text_primary));

                        if let Some(d) = info {
                            let (bt, bfg, bbg) = d.badge(p);
                            theme::pill_badge(ui, bt, bfg, bbg);
                            ui.label(theme::semibold_text(
                                format!(
                                    "{} free / {}",
                                    format_gb(d.free_gb),
                                    format_gb(d.total_gb)
                                ),
                                12.5,
                                p.text_muted,
                            ));
                        }

                        if vol.enabled {
                            let (wp_fg, wp_bg) = match vol.workload_profile.as_str() {
                                "Games / Hot Random" => (p.emerald, p.tint_emerald),
                                "Apps / Mixed" => (p.accent_cyan, p.tint_cyan),
                                "Media / Sequential" => (p.amber, p.tint_amber),
                                _ => (p.text_muted, p.tint_slate),
                            };
                            theme::pill_badge(ui, &vol.workload_profile, wp_fg, wp_bg);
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
                    if vol.enabled && (vol.reads > 0 || vol.l2_blocks > 0) {
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 14.0;
                            ui.label(theme::semibold_text(
                                format!(
                                    "Hit rate: {:.1}% ({} / {})",
                                    vol.hit_rate_pct,
                                    theme::format_count(vol.hits),
                                    theme::format_count(vol.reads)
                                ),
                                12.0,
                                p.text_secondary,
                            ));
                            ui.label(theme::semibold_text(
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

    ui.add_space(16.0);

    theme::card_frame(p).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.label(theme::bold_text("Available System Drives", 16.0, p.text_primary));
        ui.add_space(12.0);

        let configured: Vec<String> = snap
            .volumes
            .iter()
            .map(|v| v.volume.to_uppercase())
            .collect();
        let available: Vec<&DriveInfo> = app
            .system_drives
            .iter()
            .filter(|d| !configured.contains(&d.letter.to_string().to_uppercase()))
            .collect();

        if available.is_empty() {
            ui.label(theme::semibold_text(
                "All detected drives are already configured.",
                13.5,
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
                        ui.label(theme::bold_text(title, 14.5, p.text_primary));
                        let (bt, bfg, bbg) = drive.badge(p);
                        theme::pill_badge(ui, bt, bfg, bbg);
                        if !drive.fs_type.is_empty() {
                            theme::pill_badge(ui, &drive.fs_type, p.text_secondary, p.bg_input);
                        }
                        ui.label(theme::semibold_text(
                            format!(
                                "{} free / {}",
                                format_gb(drive.free_gb),
                                format_gb(drive.total_gb)
                            ),
                            12.5,
                            p.text_muted,
                        ));

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let is_l2_drive = snap.l2_topology.iter().any(|b| {
                                b.path
                                    .to_ascii_uppercase()
                                    .starts_with(&format!("{}:\\", drive.letter.to_ascii_uppercase()))
                            }) || snap.config.l2_backends.iter().any(|bp| {
                                bp.to_ascii_uppercase()
                                    .starts_with(&format!("{}:\\", drive.letter.to_ascii_uppercase()))
                            });
                            if is_l2_drive {
                                theme::pill_badge(ui, "L2 Cache Drive", p.accent_cyan, p.tint_cyan);
                            } else if ui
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

    ui.add_space(12.0);
    theme::warning_card_frame(p, p.accent_cyan).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.label(theme::semibold_text(
            "Seamless live volume switching: adding, pausing, or removing a drive applies immediately without restarting Nova Cache. L2 admission automatically adapts to each HDD's workload (games/random vs media/downloads).",
            13.0,
            p.text_secondary,
        ));
    });
}

fn render_diagnostics(
    app: &mut NovaCacheApp,
    ui: &mut egui::Ui,
    p: &Palette,
    snap: &UiSnapshot,
) {
    ui.label(theme::heading_text(
        "Diagnostics & Benchmarks",
        26.0,
        p.text_primary,
    ));
    ui.label(theme::semibold_text(
        "Verify data integrity across drives and measure L2 tier throughput",
        13.5,
        p.text_secondary,
    ));
    ui.add_space(16.0);

    let running = app.bench_rx.is_some();
    let diag_h = 122.0;

    ui.columns(2, |cols| {
        theme::card_frame(p).show(&mut cols[0], |ui| {
            ui.set_min_width(ui.available_width());
            ui.set_min_height(diag_h);
            ui.label(theme::bold_text("Drive Integrity Check", 16.0, p.text_primary));
            ui.add_space(6.0);
            ui.label(theme::semibold_text(
                "Runs memtest.exe to validate read/write integrity across all mounted drives.",
                13.0,
                p.text_secondary,
            ));
            ui.add_space(12.0);
            let btn_label = if running && app.test_mode == TestMode::Performance {
                "Checking Drives..."
            } else {
                "Check All Drives"
            };
            if ui
                .add_enabled(!running, theme::primary_button(p, btn_label))
                .clicked()
            {
                app.launch_memtest();
            }
        });

        theme::card_frame(p).show(&mut cols[1], |ui| {
            ui.set_min_width(ui.available_width());
            ui.set_min_height(diag_h);
            ui.label(theme::bold_text("L2 Speed Benchmark", 16.0, p.text_primary));
            ui.add_space(6.0);
            ui.label(theme::semibold_text(
                "Runs nova-bench.exe against your active L2 backend to measure real throughput.",
                13.0,
                p.text_secondary,
            ));
            ui.add_space(12.0);
            let btn_label = if running && app.test_mode == TestMode::Benchmark {
                "Benchmark Running..."
            } else {
                "Benchmark L2 Speed"
            };
            if ui
                .add_enabled(!running, theme::secondary_button(p, btn_label))
                .clicked()
            {
                app.launch_bench(&snap.config);
            }
        });
    });

    ui.add_space(16.0);

    theme::card_frame(p).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.horizontal(|ui| {
            let title = match app.test_mode {
                TestMode::Performance => "Drive Check Output",
                TestMode::Benchmark => "L2 Benchmark Output",
                TestMode::None => "Console Output",
            };
            ui.label(theme::bold_text(title, 16.0, p.text_primary));
            if running {
                theme::pill_badge(ui, "Running", p.accent_cyan, p.tint_cyan);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if !app.bench_output.is_empty() && !running {
                    if ui.add(theme::secondary_button(p, "Clear")).clicked() {
                        app.bench_output.clear();
                    }
                    if ui.add(theme::secondary_button(p, "Copy Results")).clicked() {
                        ui.ctx().copy_text(app.bench_output.join("\n"));
                        app.show_toast("Results copied to clipboard.", false);
                    }
                }
            });
        });
        ui.add_space(10.0);

        theme::terminal_frame(p).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.set_min_height(260.0);
            if app.bench_output.is_empty() {
                ui.vertical_centered(|ui| {
                    ui.add_space(100.0);
                    ui.label(theme::semibold_text(
                        "Select 'Check All Drives' or 'Benchmark L2 Speed' above to start.",
                        13.5,
                        p.text_muted,
                    ));
                });
            } else {
                egui::ScrollArea::vertical()
                    .max_height(340.0)
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        for line in &app.bench_output {
                            let color = if line.contains("DATA CORRUPTED") || line.contains("FAIL")
                            {
                                p.coral
                            } else if line.contains("DATA OK")
                                || line.contains("PASS")
                                || line.contains("complete")
                            {
                                p.emerald
                            } else if line.contains("MB/s")
                                || line.contains("GB/s")
                                || line.contains("IOPS")
                            {
                                p.accent_cyan
                            } else if line.contains("===") || line.contains("NovaCache") {
                                p.text_primary
                            } else {
                                p.text_secondary
                            };
                            ui.label(
                                egui::RichText::new(line)
                                    .color(color)
                                    .monospace()
                                    .size(13.0),
                            );
                        }
                    });
            }
        });
    });

    ui.add_space(16.0);
    render_system_driver_mode_card(app, ui, p);

    if !app.corrupted_drives.is_empty() {
        ui.add_space(16.0);
        theme::warning_card_frame(p, p.coral).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            let list = app
                .corrupted_drives
                .iter()
                .map(|c| format!("{}:\\", c))
                .collect::<Vec<_>>()
                .join(", ");
            ui.label(theme::bold_text(
                format!("Data corruption detected on: {}", list),
                15.0,
                p.coral,
            ));
            ui.label(theme::semibold_text(
                "Run chkdsk to repair filesystem errors.",
                13.0,
                p.text_secondary,
            ));
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                for &drive in &app.corrupted_drives.clone() {
                    if ui
                        .add(theme::danger_button(
                            p,
                            &format!("Repair {}:\\ (chkdsk)", drive),
                        ))
                        .clicked()
                    {
                        let _ = std::process::Command::new("chkdsk")
                            .arg(format!("{}:", drive))
                            .arg("/f")
                            .arg("/r")
                            .spawn();
                        app.show_toast(format!("chkdsk {}:\\ /f /r launched.", drive), false);
                    }
                }
                if app.needs_reboot
                    && ui
                        .add(theme::danger_button(p, "Reboot for Repair"))
                        .clicked()
                {
                    let _ = std::process::Command::new("shutdown")
                        .args([
                            "/r",
                            "/t",
                            "10",
                            "/c",
                            "NovaCache: Rebooting to repair disk errors",
                        ])
                        .spawn();
                    app.show_toast("System will reboot in 10 seconds...", false);
                }
            });
        });
    }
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
                ui.label(theme::bold_text(
                    "Test Mode Required to Enable Nova Cache",
                    15.5,
                    p.text_primary,
                ));
                ui.add_space(2.0);
                ui.label(theme::semibold_text(
                    "Restart Windows into Test Mode to load the Nova Cache kernel driver. Test Mode persists across reboots until you disable it here or uninstall Nova Cache.",
                    13.0,
                    p.text_secondary,
                ));
                if app.system_mode.secure_boot {
                    ui.add_space(4.0);
                    ui.label(theme::bold_text(
                        "UEFI Secure Boot is enabled — disable Secure Boot in BIOS/UEFI first, otherwise Windows blocks Test Mode.",
                        12.5,
                        p.coral,
                    ));
                }
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .add_enabled(
                        !app.system_mode.secure_boot,
                        theme::primary_button_enabled(
                            p,
                            "Restart Windows in Test Mode",
                            !app.system_mode.secure_boot,
                        ),
                    )
                    .clicked()
                {
                    app.confirm_test_mode_action = Some(TestModeAction::EnableAndReboot);
                }
            });
        });

        if app.confirm_test_mode_action == Some(TestModeAction::EnableAndReboot) {
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(theme::semibold_text(
                    "Save your open work before restarting:",
                    12.5,
                    p.amber,
                ));
                if ui
                    .add(theme::primary_button(p, "Confirm & Reboot (5s)"))
                    .clicked()
                {
                    match crate::system_mode::request_enable_test_mode(true) {
                        Ok(()) => {
                            app.show_toast("Enabling Test Mode and restarting Windows in 5s...", false);
                        }
                        Err(e) => app.show_toast(e, true),
                    }
                    app.confirm_test_mode_action = None;
                }
                if ui
                    .add(theme::secondary_button(p, "Enable Without Rebooting"))
                    .clicked()
                {
                    match crate::system_mode::request_enable_test_mode(false) {
                        Ok(()) => {
                            app.show_toast("Test Mode enabled in BCD. Reboot when ready.", false);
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
    });
}

fn render_system_driver_mode_card(app: &mut NovaCacheApp, ui: &mut egui::Ui, p: &Palette) {
    theme::card_frame(p).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(theme::bold_text("System & Driver Mode", 16.0, p.text_primary));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.add(theme::secondary_button(p, "Refresh")).clicked() {
                    app.system_mode = crate::system_mode::query_system_driver_mode();
                }
            });
        });
        ui.add_space(10.0);

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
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
        });

        ui.add_space(12.0);
        ui.label(theme::semibold_text(
            "Windows stores Test Mode permanently in BCD until disabled here or uninstalled via Uninstall-NovaCache.cmd.",
            12.5,
            p.text_muted,
        ));
        ui.add_space(10.0);

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            if !app.system_mode.test_mode {
                if ui
                    .add_enabled(
                        !app.system_mode.secure_boot,
                        theme::primary_button_enabled(
                            p,
                            "Enable Test Mode & Reboot",
                            !app.system_mode.secure_boot,
                        ),
                    )
                    .clicked()
                {
                    app.confirm_test_mode_action = Some(TestModeAction::EnableAndReboot);
                }
            } else {
                if ui
                    .add(theme::secondary_button(p, "Disable Test Mode & Reboot"))
                    .clicked()
                {
                    app.confirm_test_mode_action = Some(TestModeAction::DisableAndReboot);
                }
                if ui
                    .add(theme::danger_outline_button_enabled(
                        p,
                        "Uninstall Driver & Restore Normal Mode",
                        true,
                    ))
                    .clicked()
                {
                    app.confirm_test_mode_action = Some(TestModeAction::Uninstall);
                }
            }
        });

        match app.confirm_test_mode_action {
            Some(TestModeAction::DisableAndReboot) => {
                ui.add_space(10.0);
                theme::warning_card_frame(p, p.amber).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(theme::semibold_text(
                        "Disable Windows Test Mode and restart? The Nova Cache driver will stop loading until Test Mode is re-enabled.",
                        13.0,
                        p.text_primary,
                    ));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add(theme::primary_button(p, "Confirm & Reboot (5s)"))
                            .clicked()
                        {
                            match crate::system_mode::request_disable_test_mode(true) {
                                Ok(()) => app.show_toast("Disabling Test Mode and restarting in 5s...", false),
                                Err(e) => app.show_toast(e, true),
                            }
                            app.confirm_test_mode_action = None;
                        }
                        if ui
                            .add(theme::secondary_button(p, "Disable Without Rebooting"))
                            .clicked()
                        {
                            match crate::system_mode::request_disable_test_mode(false) {
                                Ok(()) => app.show_toast("Test Mode disabled in BCD.", false),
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
                ui.add_space(10.0);
                theme::warning_card_frame(p, p.coral).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(theme::semibold_text(
                        "Uninstall Nova Cache minifilter driver, remove its managed certificate, and disable Test Mode if Nova Cache enabled it?",
                        13.0,
                        p.coral,
                    ));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.add(theme::danger_button(p, "Confirm Uninstall")).clicked() {
                            match crate::system_mode::request_uninstall() {
                                Ok(()) => app.show_toast("Uninstalling Nova Cache driver...", false),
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
                ui.add_space(10.0);
                theme::warning_card_frame(p, p.amber).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(theme::semibold_text(
                        "Enable persistent Test Mode in BCD and reboot Windows in 5 seconds?",
                        13.0,
                        p.text_primary,
                    ));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add(theme::primary_button(p, "Confirm & Reboot (5s)"))
                            .clicked()
                        {
                            match crate::system_mode::request_enable_test_mode(true) {
                                Ok(()) => app.show_toast("Enabling Test Mode and restarting in 5s...", false),
                                Err(e) => app.show_toast(e, true),
                            }
                            app.confirm_test_mode_action = None;
                        }
                        if ui
                            .add(theme::secondary_button(p, "Enable Without Rebooting"))
                            .clicked()
                        {
                            match crate::system_mode::request_enable_test_mode(false) {
                                Ok(()) => app.show_toast("Test Mode enabled in BCD.", false),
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
