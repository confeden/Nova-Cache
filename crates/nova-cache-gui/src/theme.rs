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
            bg_canvas: Color32::from_rgb(24, 24, 35),
            bg_sidebar: Color32::from_rgb(45, 41, 73),
            bg_card: Color32::from_rgb(37, 37, 50),
            bg_card_subtle: Color32::from_rgb(48, 48, 63),
            bg_input: Color32::from_rgb(28, 28, 41),
            bg_hover: Color32::from_rgb(61, 60, 84),
            bg_active: Color32::from_rgb(72, 68, 96),
            border_subtle: Color32::from_rgb(57, 57, 73),
            border_strong: Color32::from_rgb(87, 87, 111),
            text_primary: Color32::from_rgb(242, 244, 252),
            text_secondary: Color32::from_rgb(196, 201, 218),
            text_muted: Color32::from_rgb(150, 156, 178),
            accent_cyan: Color32::from_rgb(145, 199, 255),
            accent_blue: Color32::from_rgb(102, 80, 217),
            accent_blue_hover: Color32::from_rgb(141, 128, 250),
            emerald: Color32::from_rgb(95, 222, 192),
            violet: Color32::from_rgb(189, 167, 255),
            amber: Color32::from_rgb(255, 197, 121),
            coral: Color32::from_rgb(255, 144, 159),
            tint_emerald: Color32::from_rgb(28, 64, 62),
            tint_blue: Color32::from_rgb(48, 53, 89),
            tint_cyan: Color32::from_rgb(32, 57, 82),
            tint_violet: Color32::from_rgb(61, 52, 95),
            tint_amber: Color32::from_rgb(71, 55, 41),
            tint_coral: Color32::from_rgb(80, 41, 54),
            tint_slate: Color32::from_rgb(55, 55, 71),
        }
    }

    pub fn light() -> Self {
        Self {
            is_dark: false,
            bg_canvas: Color32::from_rgb(241, 242, 250),
            bg_sidebar: Color32::from_rgb(226, 222, 255),
            bg_card: Color32::from_rgb(255, 255, 255),
            bg_card_subtle: Color32::from_rgb(245, 245, 251),
            bg_input: Color32::from_rgb(250, 249, 255),
            bg_hover: Color32::from_rgb(235, 233, 251),
            bg_active: Color32::from_rgb(223, 217, 250),
            border_subtle: Color32::from_rgb(227, 227, 239),
            border_strong: Color32::from_rgb(199, 199, 218),
            text_primary: Color32::from_rgb(22, 24, 38),
            text_secondary: Color32::from_rgb(62, 66, 86),
            text_muted: Color32::from_rgb(92, 97, 118),
            accent_cyan: Color32::from_rgb(21, 95, 174),
            accent_blue: Color32::from_rgb(96, 70, 213),
            accent_blue_hover: Color32::from_rgb(80, 56, 190),
            emerald: Color32::from_rgb(0, 116, 97),
            violet: Color32::from_rgb(96, 64, 196),
            amber: Color32::from_rgb(145, 80, 0),
            coral: Color32::from_rgb(186, 37, 71),
            tint_emerald: Color32::from_rgb(217, 247, 239),
            tint_blue: Color32::from_rgb(230, 234, 255),
            tint_cyan: Color32::from_rgb(225, 240, 255),
            tint_violet: Color32::from_rgb(238, 232, 255),
            tint_amber: Color32::from_rgb(255, 240, 215),
            tint_coral: Color32::from_rgb(255, 230, 236),
            tint_slate: Color32::from_rgb(237, 237, 246),
        }
    }
}

pub fn snap_pos(ui: &egui::Ui, pos: Pos2) -> Pos2 {
    let ppp = ui.ctx().pixels_per_point().max(0.5);
    Pos2::new((pos.x * ppp).round() / ppp, (pos.y * ppp).round() / ppp)
}

pub fn body_font(size: f32) -> FontId {
    FontId::proportional(size.round())
}

pub fn bold_font(size: f32) -> FontId {
    static BOLD_FAMILY: std::sync::OnceLock<FontFamily> = std::sync::OnceLock::new();
    let fam = BOLD_FAMILY.get_or_init(|| FontFamily::Name("bold".into()));
    FontId::new(size.round(), fam.clone())
}

fn heading_font(size: f32) -> FontId {
    static HEADING_FAMILY: std::sync::OnceLock<FontFamily> = std::sync::OnceLock::new();
    if size < 20.0 {
        return bold_font(size);
    }
    let fam = HEADING_FAMILY.get_or_init(|| FontFamily::Name("heading".into()));
    FontId::new(size.round(), fam.clone())
}

pub fn body_text(text: impl Into<String>, size: f32, color: Color32) -> egui::RichText {
    egui::RichText::new(text).font(body_font(size)).color(color)
}

pub fn semibold_text(text: impl Into<String>, size: f32, color: Color32) -> egui::RichText {
    bold_text(text, size, color)
}

pub fn bold_text(text: impl Into<String>, size: f32, color: Color32) -> egui::RichText {
    egui::RichText::new(text).font(bold_font(size)).color(color)
}

pub fn heading_text(text: impl Into<String>, size: f32, color: Color32) -> egui::RichText {
    egui::RichText::new(text).font(heading_font(size)).color(color)
}

pub fn init_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();

    // Keep Windows glyph coverage (including Cyrillic) at each weight.
    let mut chain = fonts.families[&FontFamily::Proportional].clone();
    for (name, path, family) in [
        (
            "regular",
            r"C:\Windows\Fonts\segoeui.ttf",
            FontFamily::Proportional,
        ),
        (
            "semibold",
            r"C:\Windows\Fonts\seguisb.ttf",
            FontFamily::Name("bold".into()),
        ),
        (
            "bold",
            r"C:\Windows\Fonts\segoeuib.ttf",
            FontFamily::Name("heading".into()),
        ),
    ] {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert(name.into(), Arc::new(FontData::from_owned(bytes)));
            chain.insert(0, name.into());
        }
        fonts.families.insert(family, chain.clone());
    }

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
    style.spacing.item_spacing = Vec2::new(12.0, 6.0);
    style.spacing.button_padding = Vec2::new(12.0, 5.0);
    style.spacing.interact_size = Vec2::new(30.0, 26.0);
    style.spacing.scroll.bar_width = 7.0;
    style.spacing.scroll.bar_inner_margin = 3.0;
    style.spacing.scroll.floating = true;
    style.visuals.interact_cursor = Some(egui::CursorIcon::PointingHand);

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
        .corner_radius(CornerRadius::same(18))
        .inner_margin(Margin::symmetric(16, 14))
        .shadow(egui::epaint::Shadow {
            offset: [0, 2],
            blur: 6,
            spread: 0,
            color: Color32::from_black_alpha(if p.is_dark { 30 } else { 9 }),
        })
}

pub fn subtle_card_frame(p: &Palette) -> egui::Frame {
    egui::Frame::NONE
        .fill(p.bg_card_subtle)
        .stroke(Stroke::new(1.0, p.border_subtle))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(14, 11))
}

pub fn terminal_frame(p: &Palette) -> egui::Frame {
    egui::Frame::NONE
        .fill(p.bg_input)
        .stroke(Stroke::new(1.0, p.border_subtle))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(10))
}

pub fn warning_card_frame(p: &Palette, accent: Color32) -> egui::Frame {
    let alpha = if p.is_dark { 22 } else { 14 };
    let tint = Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), alpha);
    egui::Frame::NONE
        .fill(p.bg_card.blend(tint))
        .stroke(Stroke::new(
            1.2,
            Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 125),
        ))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(16, 12))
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
    let outer = Vec2::new(102.0, 34.0);
    let (rect, _) = ui.allocate_exact_size(outer, Sense::hover());
    ui.painter().rect_filled(rect, CornerRadius::same(14), p.bg_input);
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(14),
        Stroke::new(1.0, p.border_subtle),
        StrokeKind::Inside,
    );
    for (index, (item, tooltip)) in [
        (ThemeMode::Light, "Light theme"),
        (ThemeMode::System, "Follow Windows theme"),
        (ThemeMode::Dark, "Dark theme"),
    ]
    .into_iter()
    .enumerate()
    {
        let seg = Rect::from_min_size(
            rect.min + Vec2::new(3.0 + index as f32 * 32.0, 3.0),
            Vec2::new(32.0, 28.0),
        );
        let response = ui
            .interact(seg, ui.id().with(("theme_seg", item.as_str())), Sense::click())
            .on_hover_text(tooltip);
        let active = *mode == item;
        response.widget_info(|| {
            egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, true, active, tooltip)
        });
        let fill = if active {
            p.accent_blue
        } else if response.hovered() {
            p.bg_hover
        } else {
            p.bg_input
        };
        if active || response.hovered() {
            ui.painter().rect_filled(seg, CornerRadius::same(14), fill);
        }
        if response.has_focus() {
            ui.painter().rect_stroke(
                seg.expand(1.0),
                15,
                Stroke::new(1.5, p.violet),
                StrokeKind::Outside,
            );
        }
        if response.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let fg = if active { Color32::WHITE } else { p.text_secondary };
        paint_theme_icon(ui.painter(), seg.center(), item, fg, fill);
        if response.clicked() && !active {
            *mode = item;
            changed = true;
        }
    }
    changed
}

pub enum MetricIcon {
    HitRate(f32),
    Boost,
    Requests,
    Compression,
    Misses,
}

pub fn metric_icon(ui: &egui::Ui, p: &Palette, kind: MetricIcon, color: Color32) {
    let center = ui.min_rect().right_center() - Vec2::new(20.0, 3.0);
    let painter = ui.painter();
    let stroke = Stroke::new(2.0, color);
    let at = |x, y| center + Vec2::new(x, y);
    let line = |points| painter.add(egui::Shape::line(points, stroke));
    if !matches!(kind, MetricIcon::HitRate(_)) {
        painter.circle_filled(center, 18.0, color.gamma_multiply(0.12));
    }
    match kind {
        MetricIcon::HitRate(fraction) => {
            painter.circle_stroke(center, 15.0, Stroke::new(5.0, p.tint_violet));
            if fraction > 0.0 {
                let arc = (0..=48)
                    .map(|i| {
                        let angle = TAU * (fraction * i as f32 / 48.0 - 0.25);
                        center + Vec2::angled(angle) * 15.0
                    })
                    .collect();
                painter.add(egui::Shape::line(arc, Stroke::new(5.0, p.violet)));
            }
        }
        MetricIcon::Boost => {
            line(vec![
                at(1., -10.),
                at(-7., 1.),
                at(0., 1.),
                at(-1., 10.),
                at(7., -1.),
                at(0., -1.),
                at(1., -10.),
            ]);
        }
        MetricIcon::Requests => {
            for sign in [-1., 1.] {
                line(vec![at(-8. * sign, -4. * sign), at(8. * sign, -4. * sign)]);
                line(vec![
                    at(4. * sign, -8. * sign),
                    at(8. * sign, -4. * sign),
                    at(4. * sign, 0.),
                ]);
            }
        }
        MetricIcon::Compression => {
            for sign in [-1., 1.] {
                line(vec![at(-7., 9. * sign), at(7., 9. * sign)]);
                line(vec![at(-5., 5. * sign), at(0., 1. * sign), at(5., 5. * sign)]);
            }
        }
        MetricIcon::Misses => {
            painter.circle_stroke(center, 9.0, stroke);
            line(vec![at(-6., 6.), at(6., -6.)]);
        }
    }
}

pub fn kpi_cell(
    ui: &mut egui::Ui,
    p: &Palette,
    label: &str,
    value: &str,
    value_color: Color32,
    subtitle: &str,
) {
    ui.spacing_mut().item_spacing.y = 1.0;
    ui.add(egui::Label::new(bold_text(label, 11.0, p.text_muted)).truncate())
        .on_hover_text(label);
    ui.scope(|ui| {
        ui.set_min_height(ui.fonts(|f| f.row_height(&heading_font(28.0))));
        ui.set_max_width(ui.available_width() - 43.0);
        let width = ui
            .painter()
            .layout_no_wrap(value.into(), heading_font(28.0), value_color)
            .size()
            .x;
        let size = (28.0 * ui.max_rect().width() / width.max(1.0))
            .clamp(18.0, 28.0)
            .floor();
        ui.add(egui::Label::new(heading_text(value, size, value_color)).truncate())
            .on_hover_text(value);
    });
    ui.add(egui::Label::new(egui::RichText::new(subtitle).size(12.0).color(p.text_secondary)).truncate())
        .on_hover_text(subtitle);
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

/// A shared scale for both latency series. Keep axis text outside the data area.
pub fn history_chart(
    ui: &mut egui::Ui,
    p: &Palette,
    primary: &VecDeque<f32>,
    color: Color32,
    comparison: Option<(&VecDeque<f32>, Color32)>,
    height: f32,
) {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(ui.available_width(), height), Sense::hover());
    let painter = ui.painter();
    if primary.len() < 2 {
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "Collecting telemetry…",
            bold_font(13.0),
            p.text_muted,
        );
        return;
    }
    let peak = if let Some((other, _)) = comparison {
        let max = primary.iter().chain(other).copied().fold(1.0, f32::max);
        let step = 10_f32.powf(max.log10().floor());
        (max / step).ceil() * step
    } else {
        100.0
    };
    let format_value = |v: f32| {
        if comparison.is_none() {
            format!("{v:.1}%")
        } else if v >= 1000.0 {
            format!("{:.1} ms", v / 1000.0)
        } else {
            format!("{v:.0} µs")
        }
    };
    let plot = Rect::from_min_max(
        rect.min + Vec2::new(4.0, 10.0),
        rect.max - Vec2::new(if comparison.is_some() { 68.0 } else { 45.0 }, 9.0),
    );
    for i in 0..=2 {
        let t = i as f32 * 0.5;
        let y = plot.bottom() - t * plot.height();
        painter.hline(plot.x_range(), y, Stroke::new(1.0, p.border_subtle));
        let label = if comparison.is_none() {
            format!("{:.0}%", t * peak)
        } else {
            format_value(t * peak)
        };
        painter.text(
            Pos2::new(rect.right(), y),
            egui::Align2::RIGHT_CENTER,
            label,
            bold_font(11.0),
            p.text_muted,
        );
    }

    let hover = response
        .hover_pos()
        .filter(|pos| plot.contains(*pos))
        .map(|pos| (pos.x - plot.left()) / plot.width());
    let draw = |values: &VecDeque<f32>, stroke: Color32, fill: bool| {
        if values.len() < 2 {
            return None;
        }
        let last = values.len() - 1;
        let points: Vec<_> = values
            .iter()
            .enumerate()
            .map(|(i, v)| {
                Pos2::new(
                    plot.left() + plot.width() * i as f32 / last as f32,
                    plot.bottom() - plot.height() * (v / peak).clamp(0.0, 1.0),
                )
            })
            .collect();
        if fill {
            let mut mesh = egui::Mesh::default();
            for (i, &point) in points.iter().enumerate() {
                mesh.colored_vertex(point, stroke.gamma_multiply(0.26));
                mesh.colored_vertex(Pos2::new(point.x, plot.bottom()), Color32::TRANSPARENT);
                if i > 0 {
                    let k = 2 * i as u32;
                    mesh.add_triangle(k - 2, k - 1, k);
                    mesh.add_triangle(k, k - 1, k + 1);
                }
            }
            painter.add(egui::Shape::mesh(mesh));
        }
        let index = hover
            .map_or(last, |t| (t * last as f32).round() as usize)
            .min(last);
        let point = points[index];
        painter.add(egui::Shape::line(points, Stroke::new(2.2, stroke)));
        if hover.is_some() && fill {
            painter.vline(point.x, plot.y_range(), Stroke::new(1.0, p.text_muted));
        }
        painter.circle(point, 4.0, stroke, Stroke::new(1.5, p.bg_card));
        hover.map(|_| format_value(values[index]))
    };
    let first = draw(primary, color, true);
    let second = comparison.and_then(|(values, col)| draw(values, col, false));
    if let (Some(_), Some(value)) = (hover, first) {
        let text = match second {
            Some(other) => format!("HDD  {value}    L1  {other}"),
            None if comparison.is_some() => format!("HDD  {value}"),
            None => format!("Hit rate  {value}"),
        };
        response.on_hover_text_at_pointer(text);
    }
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

pub fn paint_prism_icon(painter: &egui::Painter, rect: Rect) {
    let cx = rect.center().x;
    let cy = rect.center().y;
    let w = rect.width() * 0.40;
    let h = rect.height() * 0.14;

    let layers = [
        (cy + rect.height() * 0.19, Color32::from_rgb(110, 213, 253)),
        (cy, Color32::from_rgb(184, 175, 255)),
        (cy - rect.height() * 0.19, Color32::WHITE),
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
            Stroke::new(0.8, Color32::from_rgb(93, 73, 210)),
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
            let s = 6.6;
            let gap = 2.0;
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
            for dy in [-4.0, 4.0] {
                let body = Rect::from_center_size(c + Vec2::new(0.0, dy), Vec2::new(16.0, 6.5));
                painter.rect_stroke(body, 2, Stroke::new(1.5, color), StrokeKind::Inside);
                painter.circle_filled(body.center() + Vec2::new(4.0, 0.0), 1.0, color);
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
            .corner_radius(CornerRadius::same(16))
            .min_size(Vec2::new(0.0, 34.0))
    } else {
        egui::Button::new(bold_text(text, 14.0, p.text_muted))
            .fill(p.bg_card_subtle)
            .stroke(Stroke::new(1.0, p.border_subtle))
            .corner_radius(CornerRadius::same(16))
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
            .corner_radius(CornerRadius::same(16))
            .min_size(Vec2::new(0.0, 34.0))
    } else {
        egui::Button::new(bold_text(text, 14.0, p.text_muted))
            .fill(p.bg_input)
            .stroke(Stroke::new(1.0, p.border_subtle))
            .corner_radius(CornerRadius::same(16))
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

pub fn danger_button<'a>(_p: &Palette, text: &str) -> egui::Button<'a> {
    egui::Button::new(bold_text(text, 14.0, Color32::WHITE))
        .fill(Color32::from_rgb(183, 34, 65))
        .stroke(Stroke::NONE)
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
    if response.has_focus() {
        ui.painter().rect_stroke(rect.expand(2.0), 15, Stroke::new(1.5, p.violet), StrokeKind::Outside);
    }
    let bg = if *on { p.accent_blue } else { p.text_muted };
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
    if n >= 1_000_000_000_000 {
        format!("{:.2}T", n as f64 / 1_000_000_000_000.0)
    } else if n >= 1_000_000_000 {
        format!("{:.2}B", n as f64 / 1_000_000_000.0)
    } else if n >= 1_000_000 {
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

/// Procedural 64x64 RGBA icon: rounded indigo badge with 3-tier prism emblem.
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
                    110.0 - grad * 42.0,
                    86.0 - grad * 34.0,
                    233.0 - grad * 50.0,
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
                blend(pixel, 110.0, 213.0, 253.0, (0.5 - d_hdd).clamp(0.0, 1.0));
            }
            let d_l2 = sd_diamond(px, py, 20.0, 7.2);
            if d_l2 < 1.0 {
                blend(pixel, 184.0, 175.0, 255.0, (0.5 - d_l2).clamp(0.0, 1.0));
            }
            let d_l1 = sd_diamond(px, py + 11.5, 20.0, 7.2);
            if d_l1 < 1.0 {
                blend(pixel, 255.0, 255.0, 255.0, (0.5 - d_l1).clamp(0.0, 1.0));
            }
        }
    }

    egui::IconData {
        rgba,
        width: size as u32,
        height: size as u32,
    }
}
