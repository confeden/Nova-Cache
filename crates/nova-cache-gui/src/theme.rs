use std::collections::VecDeque;
use std::f32::consts::TAU;
use std::sync::Arc;

use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin, Pos2,
    Rect, Sense, Stroke, StrokeKind, Vec2,
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ThemeMode {
    Light,
    System,
    Dark,
}

impl ThemeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ThemeMode::Light => "light",
            ThemeMode::System => "system",
            ThemeMode::Dark => "dark",
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "light" => ThemeMode::Light,
            "dark" => ThemeMode::Dark,
            _ => ThemeMode::System,
        }
    }
}

#[derive(Clone, Copy)]
pub struct Palette {
    pub is_dark: bool,
    pub bg_canvas: Color32,
    pub bg_sidebar: Color32,
    pub bg_card: Color32,
    pub bg_card_subtle: Color32,
    pub bg_input: Color32,
    pub bg_hover: Color32,
    pub bg_active: Color32,
    pub border_subtle: Color32,
    pub border_strong: Color32,
    pub text_primary: Color32,
    pub text_secondary: Color32,
    pub text_muted: Color32,
    pub accent_cyan: Color32,
    pub accent_blue: Color32,
    pub accent_blue_hover: Color32,
    pub emerald: Color32,
    pub violet: Color32,
    pub amber: Color32,
    pub coral: Color32,
    pub tint_emerald: Color32,
    pub tint_blue: Color32,
    pub tint_cyan: Color32,
    pub tint_violet: Color32,
    pub tint_amber: Color32,
    pub tint_coral: Color32,
    pub tint_slate: Color32,
}

impl Palette {
    pub fn for_dark(is_dark: bool) -> Self {
        if is_dark {
            Self::dark()
        } else {
            Self::light()
        }
    }

    pub fn dark() -> Self {
        Self {
            is_dark: true,
            bg_canvas: Color32::from_rgb(11, 15, 23),        // #0B0F17
            bg_sidebar: Color32::from_rgb(16, 21, 32),       // #101520
            bg_card: Color32::from_rgb(21, 28, 40),          // #151C28
            bg_card_subtle: Color32::from_rgb(26, 35, 51),   // #1A2333
            bg_input: Color32::from_rgb(13, 18, 27),         // #0D121B
            bg_hover: Color32::from_rgb(33, 44, 64),         // #212C40
            bg_active: Color32::from_rgb(40, 54, 78),        // #28364E
            border_subtle: Color32::from_rgb(38, 50, 72),    // #263248
            border_strong: Color32::from_rgb(56, 73, 102),   // #384966
            text_primary: Color32::from_rgb(241, 245, 249),  // #F1F5F9
            text_secondary: Color32::from_rgb(176, 192, 212),// #B0C0D4
            text_muted: Color32::from_rgb(123, 143, 168),    // #7B8FA8
            accent_cyan: Color32::from_rgb(56, 189, 248),    // #38BDF8
            accent_blue: Color32::from_rgb(37, 99, 235),     // #2563EB
            accent_blue_hover: Color32::from_rgb(59, 130, 246),
            emerald: Color32::from_rgb(52, 211, 153),        // #34D399
            violet: Color32::from_rgb(167, 139, 250),        // #A78BFA
            amber: Color32::from_rgb(251, 191, 36),          // #FBBF24
            coral: Color32::from_rgb(248, 113, 113),         // #F87171
            tint_emerald: Color32::from_rgb(18, 50, 44),
            tint_blue: Color32::from_rgb(20, 40, 72),
            tint_cyan: Color32::from_rgb(16, 46, 68),
            tint_violet: Color32::from_rgb(40, 30, 68),
            tint_amber: Color32::from_rgb(58, 44, 18),
            tint_coral: Color32::from_rgb(60, 24, 30),
            tint_slate: Color32::from_rgb(32, 43, 62),
        }
    }

    pub fn light() -> Self {
        Self {
            is_dark: false,
            bg_canvas: Color32::from_rgb(242, 245, 249),     // #F2F5F9
            bg_sidebar: Color32::from_rgb(248, 250, 252),    // #F8FAFC
            bg_card: Color32::from_rgb(255, 255, 255),       // #FFFFFF
            bg_card_subtle: Color32::from_rgb(241, 245, 249),// #F1F5F9
            bg_input: Color32::from_rgb(248, 250, 252),      // #F8FAFC
            bg_hover: Color32::from_rgb(226, 232, 240),      // #E2E8F0
            bg_active: Color32::from_rgb(203, 213, 225),     // #CBD5E1
            border_subtle: Color32::from_rgb(220, 227, 238), // #DCE3EE
            border_strong: Color32::from_rgb(184, 197, 216), // #B8C5D8
            text_primary: Color32::from_rgb(15, 23, 42),     // #0F172A
            text_secondary: Color32::from_rgb(30, 41, 59),   // #1E293B (crisper on white)
            text_muted: Color32::from_rgb(71, 85, 105),      // #475569 (crisper on white)
            accent_cyan: Color32::from_rgb(2, 132, 199),     // #0284C7
            accent_blue: Color32::from_rgb(37, 99, 235),     // #2563EB
            accent_blue_hover: Color32::from_rgb(29, 78, 216),
            emerald: Color32::from_rgb(5, 150, 105),         // #059669
            violet: Color32::from_rgb(124, 58, 237),         // #7C3AED
            amber: Color32::from_rgb(217, 119, 6),           // #D97706
            coral: Color32::from_rgb(220, 38, 38),           // #DC2626
            tint_emerald: Color32::from_rgb(209, 250, 229),
            tint_blue: Color32::from_rgb(219, 234, 254),
            tint_cyan: Color32::from_rgb(224, 242, 254),
            tint_violet: Color32::from_rgb(237, 233, 254),
            tint_amber: Color32::from_rgb(254, 243, 199),
            tint_coral: Color32::from_rgb(254, 226, 226),
            tint_slate: Color32::from_rgb(226, 232, 240),
        }
    }
}

pub fn snap_pos(ui: &egui::Ui, pos: Pos2) -> Pos2 {
    let ppp = ui.ctx().pixels_per_point().max(0.5);
    Pos2::new((pos.x * ppp).round() / ppp, (pos.y * ppp).round() / ppp)
}

pub fn bold_font(size: f32) -> FontId {
    static BOLD_FAMILY: std::sync::OnceLock<FontFamily> = std::sync::OnceLock::new();
    let fam = BOLD_FAMILY.get_or_init(|| FontFamily::Name("bold".into()));
    FontId::new(size.round(), fam.clone())
}

fn heading_font(size: f32) -> FontId {
    static HEADING_FAMILY: std::sync::OnceLock<FontFamily> = std::sync::OnceLock::new();
    let fam = HEADING_FAMILY.get_or_init(|| FontFamily::Name("heading".into()));
    FontId::new(size.round(), fam.clone())
}

pub fn semibold_text(text: impl Into<String>, size: f32, color: Color32) -> egui::RichText {
    egui::RichText::new(text).size(size.round()).color(color)
}

pub fn bold_text(text: impl Into<String>, size: f32, color: Color32) -> egui::RichText {
    egui::RichText::new(text).font(bold_font(size)).color(color)
}

pub fn heading_text(text: impl Into<String>, size: f32, color: Color32) -> egui::RichText {
    egui::RichText::new(text).font(heading_font(size)).color(color)
}

pub fn init_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();

    // Native Segoe UI Semibold for consistent desktop labels; Regular is the fallback.
    for path in [
        r"C:\Windows\Fonts\seguisb.ttf",
        r"C:\Windows\Fonts\segoeui.ttf",
    ] {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert("win_regular".into(), Arc::new(FontData::from_owned(bytes)));
            if let Some(family) = fonts.families.get_mut(&FontFamily::Proportional) {
                family.insert(0, "win_regular".into());
            }
            break;
        }
    }

    let mut bold_chain = fonts
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    if !fonts.font_data.contains_key("win_regular") {
        for path in [
            r"C:\Windows\Fonts\seguisb.ttf",
            r"C:\Windows\Fonts\segoeui.ttf",
        ] {
            if let Ok(bytes) = std::fs::read(path) {
                fonts
                    .font_data
                    .insert("win_sb".into(), Arc::new(FontData::from_owned(bytes)));
                bold_chain.insert(0, "win_sb".into());
                break;
            }
        }
    }
    fonts
        .families
        .insert(FontFamily::Name("bold".into()), bold_chain.clone());

    // Heavy Bold reserved for large page headings and KPI numbers (>= 18px)
    let mut heading_chain = bold_chain;
    for path in [
        r"C:\Windows\Fonts\segoeuib.ttf",
        r"C:\Windows\Fonts\seguisb.ttf",
    ] {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert("win_bold".into(), Arc::new(FontData::from_owned(bytes)));
            heading_chain.insert(0, "win_bold".into());
            break;
        }
    }
    fonts
        .families
        .insert(FontFamily::Name("heading".into()), heading_chain);

    // Regular Consolas for crisp numeric/terminal monospace
    for path in [
        r"C:\Windows\Fonts\consola.ttf",
        r"C:\Windows\Fonts\consolab.ttf",
    ] {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert("win_mono".into(), Arc::new(FontData::from_owned(bytes)));
            if let Some(family) = fonts.families.get_mut(&FontFamily::Monospace) {
                family.insert(0, "win_mono".into());
            }
            break;
        }
    }

    ctx.set_fonts(fonts);
    ctx.tessellation_options_mut(|opts| {
        opts.round_text_to_pixels = true;
        opts.round_rects_to_pixels = true;
        opts.round_line_segments_to_pixels = true;
        opts.feathering_size_in_pixels = 1.0;
    });
}

pub fn resolve_is_dark(ctx: &egui::Context, mode: ThemeMode) -> bool {
    match mode {
        ThemeMode::Light => false,
        ThemeMode::Dark => true,
        ThemeMode::System => ctx
            .system_theme()
            .map(|t| t == egui::Theme::Dark)
            .unwrap_or(false),
    }
}

pub fn apply_visuals(ctx: &egui::Context, p: &Palette) {
    let mut style = (*ctx.style()).clone();
    let mut visuals = if p.is_dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };

    visuals.panel_fill = p.bg_canvas;
    visuals.window_fill = p.bg_card;
    visuals.faint_bg_color = p.bg_card_subtle;
    visuals.extreme_bg_color = p.bg_input;
    visuals.override_text_color = Some(p.text_primary);
    visuals.hyperlink_color = p.accent_cyan;
    visuals.warn_fg_color = p.amber;
    visuals.error_fg_color = p.coral;

    visuals.window_corner_radius = CornerRadius::same(14);
    visuals.window_stroke = Stroke::new(1.0, p.border_subtle);
    visuals.menu_corner_radius = CornerRadius::same(12);

    visuals.selection.bg_fill =
        Color32::from_rgba_unmultiplied(p.accent_cyan.r(), p.accent_cyan.g(), p.accent_cyan.b(), 55);
    visuals.selection.stroke = Stroke::new(1.5, p.accent_cyan);

    visuals.widgets.noninteractive.bg_fill = p.bg_card;
    visuals.widgets.noninteractive.weak_bg_fill = p.bg_card;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.border_subtle);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, p.text_secondary);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(10);

    visuals.widgets.inactive.bg_fill = p.bg_input;
    visuals.widgets.inactive.weak_bg_fill = p.bg_card_subtle;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.2, p.border_strong);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.2, p.text_primary);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(14);

    visuals.widgets.hovered.bg_fill = p.bg_hover;
    visuals.widgets.hovered.weak_bg_fill = p.bg_hover;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.2, p.accent_cyan);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.5, p.text_primary);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(14);
    visuals.widgets.hovered.expansion = 0.0;

    visuals.widgets.active.bg_fill = p.bg_active;
    visuals.widgets.active.weak_bg_fill = p.bg_active;
    visuals.widgets.active.bg_stroke = Stroke::new(1.5, p.accent_cyan);
    visuals.widgets.active.fg_stroke = Stroke::new(1.5, p.text_primary);
    visuals.widgets.active.corner_radius = CornerRadius::same(14);
    visuals.widgets.active.expansion = 0.0;

    visuals.widgets.open.bg_fill = p.bg_card_subtle;
    visuals.widgets.open.weak_bg_fill = p.bg_card_subtle;
    visuals.widgets.open.bg_stroke = Stroke::new(1.2, p.accent_cyan);
    visuals.widgets.open.fg_stroke = Stroke::new(1.2, p.text_primary);
    visuals.widgets.open.corner_radius = CornerRadius::same(14);

    style.visuals = visuals;
    style.text_styles.insert(egui::TextStyle::Small, FontId::proportional(11.0));
    style.text_styles.insert(egui::TextStyle::Body, FontId::proportional(13.0));
    style.text_styles.insert(egui::TextStyle::Button, bold_font(13.0));
    style.text_styles.insert(egui::TextStyle::Monospace, FontId::monospace(13.0));
    style.text_styles.insert(egui::TextStyle::Heading, heading_font(20.0));
    style.spacing.item_spacing = Vec2::new(8.0, 5.0);
    style.spacing.button_padding = Vec2::new(10.0, 4.0);
    style.spacing.interact_size = Vec2::new(30.0, 26.0);
    style.spacing.scroll.bar_width = 7.0;
    style.spacing.scroll.bar_inner_margin = 3.0;
    style.spacing.scroll.floating = true;

    let egui_theme = if p.is_dark {
        egui::Theme::Dark
    } else {
        egui::Theme::Light
    };
    ctx.options_mut(|o| {
        o.theme_preference = if p.is_dark {
            egui::ThemePreference::Dark
        } else {
            egui::ThemePreference::Light
        };
    });
    ctx.set_theme(egui_theme);
    ctx.set_style_of(egui::Theme::Dark, style.clone());
    ctx.set_style_of(egui::Theme::Light, style);
}

pub fn card_frame(p: &Palette) -> egui::Frame {
    egui::Frame::NONE
        .fill(p.bg_card)
        .stroke(Stroke::new(1.0, p.border_subtle))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::symmetric(12, 9))
}

pub fn subtle_card_frame(p: &Palette) -> egui::Frame {
    egui::Frame::NONE
        .fill(p.bg_card_subtle)
        .stroke(Stroke::new(1.0, p.border_subtle))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(10, 8))
}

pub fn terminal_frame(p: &Palette) -> egui::Frame {
    egui::Frame::NONE
        .fill(p.bg_input)
        .stroke(Stroke::new(1.0, p.border_subtle))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(10))
}

pub fn warning_card_frame(p: &Palette, accent: Color32) -> egui::Frame {
    let alpha = if p.is_dark { 26 } else { 20 };
    let tint = Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), alpha);
    egui::Frame::NONE
        .fill(tint)
        .stroke(Stroke::new(
            1.2,
            Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 125),
        ))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(12, 8))
}

/// Align actual glyph geometry instead of the font line box (which includes ascenders/descenders).
fn ink_center(galley: &egui::Galley) -> Pos2 {
    let bounds = galley.mesh_bounds;
    if bounds.is_finite() && bounds.is_positive() {
        bounds.center()
    } else {
        Pos2::new(galley.size().x * 0.5, galley.size().y * 0.5)
    }
}

pub fn paint_pill_badge_galley(
    ui: &egui::Ui,
    rect: Rect,
    galley: Arc<egui::Galley>,
    fg: Color32,
    bg: Color32,
) {
    ui.painter()
        .rect_filled(rect, CornerRadius::same((rect.height() * 0.5) as u8), bg);
    let pos = rect.center() - ink_center(&galley).to_vec2();
    ui.painter().galley(snap_pos(ui, pos), galley, fg);
}

pub fn paint_pill_badge(ui: &egui::Ui, rect: Rect, text: &str, fg: Color32, bg: Color32) {
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_string(), bold_font(11.0), fg);
    paint_pill_badge_galley(ui, rect, galley, fg, bg);
}

pub fn pill_badge(ui: &mut egui::Ui, text: &str, fg: Color32, bg: Color32) {
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_string(), bold_font(11.0), fg);
    let desired = Vec2::new((galley.size().x + 16.0).ceil().max(24.0), 22.0);
    let (rect, _) = ui.allocate_exact_size(desired, Sense::hover());
    paint_pill_badge_galley(ui, rect, galley, fg, bg);
}

pub fn status_pill(ui: &mut egui::Ui, p: &Palette, text: &str, dot_color: Color32, bg: Color32) {
    let galley = ui.painter().layout_no_wrap(text.to_string(), bold_font(12.0), p.text_primary);
    let ink_w = galley.mesh_bounds.width().max(0.0);
    let dot_w = 7.0;
    let gap = 6.0;
    let content_w = dot_w + gap + ink_w;
    let desired = Vec2::new((content_w + 18.0).ceil(), 26.0);
    let (rect, _) = ui.allocate_exact_size(desired, Sense::hover());
    let radius = CornerRadius::same(13);
    ui.painter().rect_filled(rect, radius, bg);
    ui.painter().rect_stroke(
        rect, radius,
        Stroke::new(1.0, Color32::from_rgba_unmultiplied(dot_color.r(), dot_color.g(), dot_color.b(), 90)),
        StrokeKind::Inside,
    );
    let left = rect.center().x - content_w * 0.5;
    ui.painter().circle_filled(Pos2::new(left + dot_w * 0.5, rect.center().y), dot_w * 0.5, dot_color);
    let text_center = Pos2::new(left + dot_w + gap + ink_w * 0.5, rect.center().y);
    let pos = text_center - ink_center(&galley).to_vec2();
    ui.painter().galley(snap_pos(ui, pos), galley, p.text_primary);
}

/// Compact vector icons avoid emoji font dependencies and remain legible in all themes.
fn paint_theme_icon(painter: &egui::Painter, center: Pos2, mode: ThemeMode, color: Color32, bg: Color32) {
    let stroke = Stroke::new(1.35, color);
    match mode {
        ThemeMode::Light => {
            painter.circle_stroke(center, 3.3, stroke);
            for i in 0..8 {
                let angle = TAU * i as f32 / 8.0;
                let dir = Vec2::new(angle.cos(), angle.sin());
                painter.line_segment([center + dir * 5.1, center + dir * 7.0], stroke);
            }
        }
        ThemeMode::System => {
            let monitor = Rect::from_center_size(center - Vec2::new(0.0, 1.5), Vec2::new(13.0, 9.0));
            painter.rect_stroke(monitor, CornerRadius::same(2), stroke, StrokeKind::Inside);
            painter.line_segment([center + Vec2::new(0.0, 3.0), center + Vec2::new(0.0, 6.0)], stroke);
            painter.line_segment([center + Vec2::new(-4.0, 6.0), center + Vec2::new(4.0, 6.0)], stroke);
        }
        ThemeMode::Dark => {
            let left = center - Vec2::new(1.5, 0.0);
            painter.circle_filled(left, 6.3, color);
            painter.circle_filled(left + Vec2::new(3.4, -2.7), 5.8, bg);
        }
    }
}

/// Icon-only segmented Light / System / Dark control with hover help.
pub fn theme_switcher(ui: &mut egui::Ui, p: &Palette, mode: &mut ThemeMode) -> bool {
    let mut changed = false;
    let outer = Vec2::new(90.0, 28.0);
    let (rect, _) = ui.allocate_exact_size(outer, Sense::hover());
    ui.painter().rect_filled(rect, CornerRadius::same(14), p.bg_input);
    ui.painter().rect_stroke(rect, CornerRadius::same(14), Stroke::new(1.0, p.border_subtle), StrokeKind::Inside);
    for (index, (item, tooltip)) in [
        (ThemeMode::Light, "Light theme"),
        (ThemeMode::System, "Follow Windows theme"),
        (ThemeMode::Dark, "Dark theme"),
    ].into_iter().enumerate() {
        let seg = Rect::from_min_size(rect.min + Vec2::new(3.0 + index as f32 * 28.0, 3.0), Vec2::new(28.0, 22.0));
        let response = ui.interact(seg, ui.id().with(("theme_seg", item.as_str())), Sense::click())
            .on_hover_text(tooltip);
        let active = *mode == item;
        let fill = if active { if p.is_dark { p.accent_blue } else { p.bg_card } }
                   else if response.hovered() { p.bg_hover } else { p.bg_input };
        if active || response.hovered() {
            ui.painter().rect_filled(seg, CornerRadius::same(11), fill);
            if active && !p.is_dark {
                ui.painter().rect_stroke(seg, CornerRadius::same(11), Stroke::new(1.0, p.border_subtle), StrokeKind::Inside);
            }
        }
        if response.hovered() { ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand); }
        let fg = if active && p.is_dark { Color32::WHITE } else if active { p.accent_cyan } else { p.text_secondary };
        paint_theme_icon(ui.painter(), seg.center(), item, fg, fill);
        if response.clicked() && !active { *mode = item; changed = true; }
    }
    changed
}

/// One cell within the shared KPI card. Keep all data visible via hover for narrow layouts.
pub fn kpi_cell(ui: &mut egui::Ui, p: &Palette, label: &str, value: &str, value_color: Color32, subtitle: &str) {
    ui.spacing_mut().item_spacing.y = 1.0;
    ui.add(egui::Label::new(bold_text(label, 11.0, p.text_muted)).truncate()).on_hover_text(label);
    ui.add(egui::Label::new(heading_text(value, 24.0, value_color)).truncate()).on_hover_text(value);
    ui.add(egui::Label::new(semibold_text(subtitle, 11.0, p.text_secondary)).truncate()).on_hover_text(subtitle);
}

pub fn progress_bar(ui: &mut egui::Ui, p: &Palette, fraction: f32, fill_color: Color32, height: f32) {
    let pct = fraction.clamp(0.0, 1.0);
    let desired = Vec2::new(ui.available_width().max(40.0), height);
    let (rect, _) = ui.allocate_exact_size(desired, Sense::hover());
    let radius = CornerRadius::same((height * 0.5).max(3.0) as u8);
    let track = if p.is_dark { p.bg_input } else { p.border_subtle };
    ui.painter().rect_filled(rect, radius, track);
    if pct > 0.005 {
        let mut fill_rect = rect;
        fill_rect.max.x = (rect.min.x + (rect.width() * pct).max(height)).min(rect.max.x);
        ui.painter().rect_filled(fill_rect, radius, fill_color);
    }
}

pub fn sparkline_chart(
    ui: &mut egui::Ui,
    p: &Palette,
    values: &VecDeque<f32>,
    max_override: Option<f32>,
    stroke_color: Color32,
    height: f32,
    unit: &str,
) {
    let width = ui.available_width().max(80.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let painter = ui.painter();

    painter.rect_filled(rect, CornerRadius::same(12), p.bg_input);
    painter.rect_stroke(
        rect,
        CornerRadius::same(12),
        Stroke::new(1.0, p.border_subtle),
        StrokeKind::Inside,
    );

    let plot = Rect::from_min_max(
        Pos2::new(rect.left() + 12.0, rect.top() + 14.0),
        Pos2::new(rect.right() - 12.0, rect.bottom() - 14.0),
    );

    let grid_col = if p.is_dark {
        Color32::from_rgba_unmultiplied(148, 163, 184, 28)
    } else {
        Color32::from_rgba_unmultiplied(100, 116, 139, 36)
    };
    for i in 0..=2 {
        let t = i as f32 / 2.0;
        let y = plot.top() + plot.height() * t;
        painter.line_segment(
            [Pos2::new(plot.left(), y), Pos2::new(plot.right(), y)],
            Stroke::new(1.0, grid_col),
        );
    }

    if values.len() < 2 {
        painter.text(
            plot.center(),
            egui::Align2::CENTER_CENTER,
            "Collecting telemetry...",
            FontId::proportional(13.0),
            p.text_muted,
        );
        return;
    }

    let max_val = max_override.unwrap_or_else(|| {
        values.iter().copied().fold(1.0f32, f32::max).max(1.0) * 1.15
    });

    let n = values.len();
    let pts: Vec<Pos2> = values
        .iter()
        .enumerate()
        .map(|(i, &v)| {
            let x = plot.left() + plot.width() * (i as f32 / (n - 1) as f32);
            let norm = (v / max_val).clamp(0.0, 1.0);
            let y = plot.bottom() - plot.height() * norm;
            Pos2::new(x, y)
        })
        .collect();

    let fill_col = Color32::from_rgba_unmultiplied(
        stroke_color.r(),
        stroke_color.g(),
        stroke_color.b(),
        if p.is_dark { 34 } else { 28 },
    );
    let mut mesh = egui::Mesh::default();
    for i in 0..pts.len() - 1 {
        let p0 = pts[i];
        let p1 = pts[i + 1];
        let base_idx = mesh.vertices.len() as u32;
        mesh.colored_vertex(p0, fill_col);
        mesh.colored_vertex(p1, fill_col);
        mesh.colored_vertex(
            Pos2::new(p1.x, plot.bottom()),
            Color32::from_rgba_unmultiplied(stroke_color.r(), stroke_color.g(), stroke_color.b(), 3),
        );
        mesh.colored_vertex(
            Pos2::new(p0.x, plot.bottom()),
            Color32::from_rgba_unmultiplied(stroke_color.r(), stroke_color.g(), stroke_color.b(), 3),
        );
        mesh.add_triangle(base_idx, base_idx + 1, base_idx + 2);
        mesh.add_triangle(base_idx, base_idx + 2, base_idx + 3);
    }
    painter.add(egui::Shape::mesh(mesh));
    let last_pt = pts.last().copied();
    painter.add(egui::Shape::line(pts, Stroke::new(2.4, stroke_color)));

    if let Some(last) = last_pt {
        painter.circle_filled(last, 4.0, stroke_color);
        painter.circle_stroke(
            last,
            6.5,
            Stroke::new(
                1.5,
                Color32::from_rgba_unmultiplied(
                    stroke_color.r(),
                    stroke_color.g(),
                    stroke_color.b(),
                    90,
                ),
            ),
        );
    }

    painter.text(
        snap_pos(ui, Pos2::new(plot.left(), plot.top() - 4.0)),
        egui::Align2::LEFT_TOP,
        format!("{:.0}{}", max_val, unit),
        bold_font(12.0),
        p.text_muted,
    );
}

pub fn dual_sparkline_chart(
    ui: &mut egui::Ui,
    p: &Palette,
    series_a: &VecDeque<f32>,
    color_a: Color32,
    series_b: &VecDeque<f32>,
    color_b: Color32,
    height: f32,
    unit: &str,
) {
    let width = ui.available_width().max(80.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let painter = ui.painter();

    painter.rect_filled(rect, CornerRadius::same(12), p.bg_input);
    painter.rect_stroke(
        rect,
        CornerRadius::same(12),
        Stroke::new(1.0, p.border_subtle),
        StrokeKind::Inside,
    );

    let plot = Rect::from_min_max(
        Pos2::new(rect.left() + 12.0, rect.top() + 14.0),
        Pos2::new(rect.right() - 12.0, rect.bottom() - 14.0),
    );

    let grid_col = if p.is_dark {
        Color32::from_rgba_unmultiplied(148, 163, 184, 28)
    } else {
        Color32::from_rgba_unmultiplied(100, 116, 139, 36)
    };
    for i in 0..=2 {
        let t = i as f32 / 2.0;
        let y = plot.top() + plot.height() * t;
        painter.line_segment(
            [Pos2::new(plot.left(), y), Pos2::new(plot.right(), y)],
            Stroke::new(1.0, grid_col),
        );
    }

    if series_a.len() < 2 && series_b.len() < 2 {
        painter.text(
            plot.center(),
            egui::Align2::CENTER_CENTER,
            "Collecting telemetry...",
            FontId::proportional(13.0),
            p.text_muted,
        );
        return;
    }

    let max_val = series_a
        .iter()
        .chain(series_b.iter())
        .copied()
        .fold(10.0f32, f32::max)
        * 1.2;

    let draw_series = |vals: &VecDeque<f32>, col: Color32| {
        if vals.len() < 2 {
            return;
        }
        let n = vals.len();
        let pts: Vec<Pos2> = vals
            .iter()
            .enumerate()
            .map(|(i, &v)| {
                let x = plot.left() + plot.width() * (i as f32 / (n - 1) as f32);
                let norm = (v / max_val).clamp(0.0, 1.0);
                let y = plot.bottom() - plot.height() * norm;
                Pos2::new(x, y)
            })
            .collect();
        let last_pt = pts.last().copied();
        painter.add(egui::Shape::line(pts, Stroke::new(2.4, col)));
        if let Some(last) = last_pt {
            painter.circle_filled(last, 3.5, col);
        }
    };

    draw_series(series_a, color_a);
    draw_series(series_b, color_b);

    painter.text(
        snap_pos(ui, Pos2::new(plot.left(), plot.top() - 4.0)),
        egui::Align2::LEFT_TOP,
        format!("{:.0} {}", max_val, unit),
        bold_font(12.0),
        p.text_muted,
    );
}

pub fn paint_spinner(ui: &mut egui::Ui, radius: f32, color: Color32) {
    let time = ui.input(|i| i.time) as f32;
    let size = Vec2::splat(radius * 2.0 + 8.0);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let center = rect.center();
    let painter = ui.painter();

    painter.circle_stroke(
        center,
        radius,
        Stroke::new(
            3.5,
            Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 40),
        ),
    );

    let start_angle = time * 4.2;
    let sweep = TAU * 0.28;
    let segs = 22;
    let pts: Vec<Pos2> = (0..=segs)
        .map(|i| {
            let a = start_angle + sweep * (i as f32 / segs as f32);
            Pos2::new(center.x + a.cos() * radius, center.y + a.sin() * radius)
        })
        .collect();
    painter.add(egui::Shape::line(pts, Stroke::new(3.5, color)));
}

pub fn paint_prism_icon(painter: &egui::Painter, rect: Rect, p: &Palette) {
    let cx = rect.center().x;
    let cy = rect.center().y;
    let w = rect.width() * 0.40;
    let h = rect.height() * 0.14;

    let layers = [
        (cy + rect.height() * 0.19, p.text_muted),
        (cy, p.accent_cyan),
        (cy - rect.height() * 0.19, p.emerald),
    ];

    for (ly, color) in layers {
        let pts = vec![
            Pos2::new(cx, ly - h),
            Pos2::new(cx + w, ly),
            Pos2::new(cx, ly + h),
            Pos2::new(cx - w, ly),
        ];
        painter.add(egui::Shape::convex_polygon(
            pts,
            color,
            Stroke::new(0.8, p.bg_sidebar),
        ));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum NavIconKind {
    Overview,
    Storage,
    Volumes,
    Diagnostics,
    Settings,
}

pub fn paint_nav_icon(painter: &egui::Painter, rect: Rect, kind: NavIconKind, color: Color32) {
    let stroke = Stroke::new(1.8, color);
    let c = rect.center();
    match kind {
        NavIconKind::Overview => {
            let s = 5.5;
            let gap = 1.8;
            for dx in [-1.0, 1.0] {
                for dy in [-1.0, 1.0] {
                    let rx = c.x + dx * (s * 0.5 + gap * 0.5);
                    let ry = c.y + dy * (s * 0.5 + gap * 0.5);
                    let r = Rect::from_center_size(Pos2::new(rx, ry), Vec2::splat(s));
                    painter.rect_stroke(r, CornerRadius::same(2), stroke, StrokeKind::Inside);
                }
            }
        }
        NavIconKind::Storage => {
            for dy in [-5.0f32, 0.0, 5.0] {
                let l = Pos2::new(c.x - 6.5, c.y + dy);
                let r = Pos2::new(c.x + 6.5, c.y + dy);
                painter.line_segment([l, r], Stroke::new(2.0, color));
            }
        }
        NavIconKind::Volumes => {
            let body = Rect::from_center_size(c, Vec2::new(14.0, 10.5));
            painter.rect_stroke(body, CornerRadius::same(3), stroke, StrokeKind::Inside);
            painter.line_segment(
                [
                    Pos2::new(body.left() + 2.5, body.bottom() - 3.2),
                    Pos2::new(body.right() - 5.0, body.bottom() - 3.2),
                ],
                Stroke::new(1.4, color),
            );
            painter.circle_filled(Pos2::new(body.right() - 3.0, body.bottom() - 3.2), 1.3, color);
        }
        NavIconKind::Diagnostics => {
            let pts = vec![
                Pos2::new(c.x - 7.0, c.y + 0.5),
                Pos2::new(c.x - 3.2, c.y + 0.5),
                Pos2::new(c.x - 1.3, c.y - 5.5),
                Pos2::new(c.x + 1.5, c.y + 5.5),
                Pos2::new(c.x + 3.4, c.y + 0.5),
                Pos2::new(c.x + 7.0, c.y + 0.5),
            ];
            painter.add(egui::Shape::line(pts, Stroke::new(1.9, color)));
        }
        NavIconKind::Settings => {
            let r_outer = 6.8f32;
            let r_inner = 4.9f32;
            for i in 0..8 {
                let ang = (i as f32) * std::f32::consts::FRAC_PI_4;
                let p0 = Pos2::new(c.x + ang.cos() * r_inner, c.y + ang.sin() * r_inner);
                let p1 = Pos2::new(c.x + ang.cos() * r_outer, c.y + ang.sin() * r_outer);
                painter.line_segment([p0, p1], Stroke::new(2.0, color));
            }
            painter.circle_stroke(c, r_inner - 0.3, Stroke::new(1.7, color));
            painter.circle_stroke(c, 2.0, Stroke::new(1.5, color));
        }
    }
}

pub fn primary_button<'a>(p: &Palette, text: &str) -> egui::Button<'a> {
    primary_button_enabled(p, text, true)
}

pub fn primary_button_enabled<'a>(p: &Palette, text: &str, enabled: bool) -> egui::Button<'a> {
    if enabled {
        egui::Button::new(bold_text(text, 14.0, Color32::WHITE))
            .fill(p.accent_blue)
            .stroke(Stroke::new(1.0, p.accent_blue_hover))
            .corner_radius(CornerRadius::same(18))
            .min_size(Vec2::new(0.0, 34.0))
    } else {
        egui::Button::new(bold_text(text, 14.0, p.text_muted))
            .fill(p.bg_card_subtle)
            .stroke(Stroke::new(1.0, p.border_subtle))
            .corner_radius(CornerRadius::same(18))
            .min_size(Vec2::new(0.0, 34.0))
    }
}

pub fn secondary_button<'a>(p: &Palette, text: &str) -> egui::Button<'a> {
    secondary_button_enabled(p, text, true)
}

pub fn secondary_button_enabled<'a>(p: &Palette, text: &str, enabled: bool) -> egui::Button<'a> {
    if enabled {
        egui::Button::new(bold_text(text, 14.0, p.text_primary))
            .fill(p.bg_card_subtle)
            .stroke(Stroke::new(1.0, p.border_strong))
            .corner_radius(CornerRadius::same(18))
            .min_size(Vec2::new(0.0, 34.0))
    } else {
        egui::Button::new(bold_text(text, 14.0, p.text_muted))
            .fill(p.bg_input)
            .stroke(Stroke::new(1.0, p.border_subtle))
            .corner_radius(CornerRadius::same(18))
            .min_size(Vec2::new(0.0, 34.0))
    }
}

pub fn chip_button<'a>(p: &Palette, text: &str) -> egui::Button<'a> {
    egui::Button::new(bold_text(text, 12.0, p.text_secondary))
        .fill(p.bg_input)
        .stroke(Stroke::new(1.0, p.border_subtle))
        .corner_radius(CornerRadius::same(14))
        .min_size(Vec2::new(0.0, 26.0))
}

pub fn danger_outline_button_enabled<'a>(
    p: &Palette,
    text: &str,
    enabled: bool,
) -> egui::Button<'a> {
    if enabled {
        egui::Button::new(bold_text(text, 13.0, p.coral))
            .fill(p.tint_coral)
            .stroke(Stroke::new(
                1.0,
                Color32::from_rgba_unmultiplied(p.coral.r(), p.coral.g(), p.coral.b(), 110),
            ))
            .corner_radius(CornerRadius::same(14))
            .min_size(Vec2::new(0.0, 28.0))
    } else {
        egui::Button::new(bold_text(text, 13.0, p.text_muted))
            .fill(p.bg_input)
            .stroke(Stroke::new(1.0, p.border_subtle))
            .corner_radius(CornerRadius::same(14))
            .min_size(Vec2::new(0.0, 28.0))
    }
}

pub fn danger_button<'a>(p: &Palette, text: &str) -> egui::Button<'a> {
    egui::Button::new(bold_text(text, 14.0, Color32::WHITE))
        .fill(p.coral)
        .stroke(Stroke::new(1.0, p.coral))
        .corner_radius(CornerRadius::same(18))
        .min_size(Vec2::new(0.0, 34.0))
}

pub fn toggle_switch(ui: &mut egui::Ui, p: &Palette, on: &mut bool) -> egui::Response {
    let desired = Vec2::new(46.0, 26.0);
    let (rect, mut response) = ui.allocate_exact_size(desired, Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    let how_on = ui.ctx().animate_bool_responsive(response.id, *on);
    let bg = if *on { p.emerald } else { p.border_strong };
    ui.painter().rect_filled(
        rect,
        CornerRadius::same(13),
        Color32::from_rgba_unmultiplied(bg.r(), bg.g(), bg.b(), if *on { 220 } else { 255 }),
    );
    let knob_x = egui::lerp((rect.left() + 13.0)..=(rect.right() - 13.0), how_on);
    ui.painter()
        .circle_filled(Pos2::new(knob_x, rect.center().y), 9.5, Color32::WHITE);
    response
}

pub fn format_count(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.2}M", n as f64 / 1_000_000.0)
    } else if n >= 10_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else {
        let s = n.to_string();
        let mut out = String::with_capacity(s.len() + 4);
        for (i, ch) in s.chars().rev().enumerate() {
            if i > 0 && i % 3 == 0 {
                out.push(' ');
            }
            out.push(ch);
        }
        out.chars().rev().collect()
    }
}

/// Procedural 64x64 RGBA icon: rounded dark obsidian badge with 3-tier prism emblem.
pub fn create_app_icon() -> egui::IconData {
    let size: usize = 64;
    let mut rgba = vec![0u8; size * size * 4];

    let blend = |dst: &mut [u8], r: f32, g: f32, b: f32, a: f32| {
        let sa = a.clamp(0.0, 1.0);
        let da = dst[3] as f32 / 255.0;
        let out_a = sa + da * (1.0 - sa);
        if out_a <= 0.0001 {
            return;
        }
        let blend_ch = |sc: f32, dc: u8| -> u8 {
            ((sc * sa + (dc as f32 / 255.0) * da * (1.0 - sa)) / out_a * 255.0).round() as u8
        };
        dst[0] = blend_ch(r / 255.0, dst[0]);
        dst[1] = blend_ch(g / 255.0, dst[1]);
        dst[2] = blend_ch(b / 255.0, dst[2]);
        dst[3] = (out_a * 255.0).round() as u8;
    };

    let sd_rounded_box = |px: f32, py: f32, bx: f32, by: f32, r: f32| -> f32 {
        let dx = px.abs() - bx + r;
        let dy = py.abs() - by + r;
        let mx = dx.max(0.0);
        let my = dy.max(0.0);
        (mx * mx + my * my).sqrt() + dx.max(dy).min(0.0) - r
    };

    let sd_diamond = |px: f32, py: f32, wx: f32, wy: f32| -> f32 {
        let ax = px.abs() / wx;
        let ay = py.abs() / wy;
        (ax + ay - 1.0) * wx.min(wy)
    };

    for y in 0..size {
        for x in 0..size {
            let px = x as f32 - 31.5;
            let py = y as f32 - 31.5;
            let idx = (y * size + x) * 4;
            let pixel = &mut rgba[idx..idx + 4];

            let d_bg = sd_rounded_box(px, py, 29.0, 29.0, 12.0);
            if d_bg < 1.0 {
                let alpha = (0.5 - d_bg).clamp(0.0, 1.0);
                let grad = ((y as f32) / 63.0).clamp(0.0, 1.0);
                blend(
                    pixel,
                    14.0 + grad * 5.0,
                    21.0 + grad * 7.0,
                    37.0 + grad * 10.0,
                    alpha,
                );

                let d_rim = (d_bg + 1.0).abs();
                if d_rim < 1.4 {
                    blend(
                        pixel,
                        56.0,
                        189.0,
                        248.0,
                        (1.0 - d_rim / 1.4) * 0.65 * alpha,
                    );
                }
            }

            let d_hdd = sd_diamond(px, py - 11.5, 20.0, 7.2);
            if d_hdd < 1.0 {
                blend(pixel, 100.0, 116.0, 139.0, (0.5 - d_hdd).clamp(0.0, 1.0));
            }
            let d_l2 = sd_diamond(px, py, 20.0, 7.2);
            if d_l2 < 1.0 {
                blend(pixel, 56.0, 189.0, 248.0, (0.5 - d_l2).clamp(0.0, 1.0));
            }
            let d_l1 = sd_diamond(px, py + 11.5, 20.0, 7.2);
            if d_l1 < 1.0 {
                blend(pixel, 52.0, 211.0, 153.0, (0.5 - d_l1).clamp(0.0, 1.0));
            }
        }
    }

    egui::IconData {
        rgba,
        width: size as u32,
        height: size as u32,
    }
}
