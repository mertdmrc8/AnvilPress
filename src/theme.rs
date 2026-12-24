//! AnvilPress birleşik 5 tema motoru — `AnvilForge`, `AnvilGrid` ve `AnvilWrite` ile %100 senkronize.

use egui::{Color32, CornerRadius, FontFamily, FontId, Sense, Stroke, Ui, Vec2, Visuals};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ThemeMode {
    Dark,
    DarkGray,
    #[serde(alias = "Light")]
    Colorful,
    White,
    Midnight,
}

impl Default for ThemeMode {
    fn default() -> Self {
        Self::Dark
    }
}

impl ThemeMode {
    pub const ALL: &'static [ThemeMode] = &[
        ThemeMode::Dark,
        ThemeMode::DarkGray,
        ThemeMode::Colorful,
        ThemeMode::White,
        ThemeMode::Midnight,
    ];

    pub fn is_dark(self) -> bool {
        matches!(self, Self::Dark | Self::DarkGray | Self::Midnight)
    }

    pub fn has_light_title_bar(self) -> bool {
        matches!(self, Self::White)
    }

    pub fn next(self) -> Self {
        match self {
            Self::Dark => Self::DarkGray,
            Self::DarkGray => Self::Colorful,
            Self::Colorful => Self::White,
            Self::White => Self::Midnight,
            Self::Midnight => Self::Dark,
        }
    }

    pub fn label_tr(self) -> &'static str {
        match self {
            Self::Dark => "Koyu (Siyah)",
            Self::DarkGray => "Koyu Gri",
            Self::Colorful => "Renkli (AnvilPress Mor)",
            Self::White => "Beyaz (Açık)",
            Self::Midnight => "Gece Mavisi",
        }
    }

    pub fn short_label_tr(self) -> &'static str {
        match self {
            Self::Dark => "Koyu",
            Self::DarkGray => "Koyu Gri",
            Self::Colorful => "Renkli",
            Self::White => "Beyaz",
            Self::Midnight => "Gece",
        }
    }

    pub fn desc_tr(self) -> &'static str {
        match self {
            Self::Dark => "Derin koyu arayüz ve yüksek okunabilirlik",
            Self::DarkGray => "Göz yormayan yumuşak kömür grisi tonlar",
            Self::Colorful => "AnvilPress mor üst şerit ve aydınlık çalışma alanı",
            Self::White => "Ferah, sade ve minimal açık tema",
            Self::Midnight => "Lacivert gece teması ve mor vurgular",
        }
    }

    pub fn window_titlebar_colors(self) -> ([u8; 3], [u8; 3], [u8; 3], bool) {
        let p = PressPalette::for_mode(self);
        let to_rgb = |c: Color32| [c.r(), c.g(), c.b()];
        let txt = if p.dark || self.has_light_title_bar() {
            to_rgb(p.text_primary)
        } else {
            [255, 255, 255]
        };
        (to_rgb(p.title_bg), txt, to_rgb(p.border), p.dark)
    }
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub struct PressPalette {
    pub dark: bool,
    pub accent: Color32,
    pub accent_bright: Color32,
    pub accent_soft: Color32,
    pub success: Color32,
    pub danger: Color32,
    pub warning: Color32,

    pub title_bg: Color32,
    pub sidebar_bg: Color32,
    pub canvas_bg: Color32,
    pub card_bg: Color32,
    pub input_bg: Color32,
    pub btn_hover_bg: Color32,
    pub btn_active_bg: Color32,

    pub border: Color32,
    pub divider: Color32,
    pub text_primary: Color32,
    pub text_muted: Color32,
    pub icon_stroke: Color32,
}

impl PressPalette {
    pub fn for_mode(mode: ThemeMode) -> Self {
        let accent = Color32::from_rgb(109, 40, 217); // #6D28D9 AnvilPress Violet
        let accent_bright = Color32::from_rgb(167, 139, 250); // #A78BFA
        let success = Color32::from_rgb(34, 197, 94);
        let danger = Color32::from_rgb(220, 38, 38);
        let warning = Color32::from_rgb(245, 158, 11);

        match mode {
            ThemeMode::Dark => Self {
                dark: true,
                accent,
                accent_bright,
                accent_soft: Color32::from_rgb(46, 26, 78),
                success,
                danger: Color32::from_rgb(239, 68, 68),
                warning,
                title_bg: Color32::from_rgb(18, 20, 25),
                sidebar_bg: Color32::from_rgb(22, 24, 30),
                canvas_bg: Color32::from_rgb(14, 16, 20),
                card_bg: Color32::from_rgb(26, 29, 36),
                input_bg: Color32::from_rgb(32, 36, 45),
                btn_hover_bg: Color32::from_rgb(42, 46, 58),
                btn_active_bg: Color32::from_rgb(56, 36, 94),
                border: Color32::from_rgb(48, 52, 64),
                divider: Color32::from_rgb(38, 42, 52),
                text_primary: Color32::from_rgb(241, 245, 249),
                text_muted: Color32::from_rgb(156, 163, 175),
                icon_stroke: Color32::from_rgb(226, 232, 240),
            },
            ThemeMode::DarkGray => Self {
                dark: true,
                accent,
                accent_bright,
                accent_soft: Color32::from_rgb(58, 42, 88),
                success,
                danger: Color32::from_rgb(239, 68, 68),
                warning,
                title_bg: Color32::from_rgb(34, 37, 42),
                sidebar_bg: Color32::from_rgb(40, 43, 50),
                canvas_bg: Color32::from_rgb(28, 31, 36),
                card_bg: Color32::from_rgb(46, 50, 58),
                input_bg: Color32::from_rgb(54, 58, 68),
                btn_hover_bg: Color32::from_rgb(64, 69, 80),
                btn_active_bg: Color32::from_rgb(68, 48, 106),
                border: Color32::from_rgb(72, 77, 89),
                divider: Color32::from_rgb(58, 62, 72),
                text_primary: Color32::from_rgb(243, 244, 246),
                text_muted: Color32::from_rgb(176, 182, 194),
                icon_stroke: Color32::from_rgb(229, 231, 235),
            },
            ThemeMode::Colorful => Self {
                dark: false,
                accent,
                accent_bright: Color32::from_rgb(91, 33, 182),
                accent_soft: Color32::from_rgb(237, 233, 254),
                success: Color32::from_rgb(21, 128, 61),
                danger,
                warning: Color32::from_rgb(180, 83, 9),
                title_bg: accent,
                sidebar_bg: Color32::from_rgb(245, 246, 250),
                canvas_bg: Color32::from_rgb(228, 232, 240),
                card_bg: Color32::WHITE,
                input_bg: Color32::from_rgb(248, 250, 252),
                btn_hover_bg: Color32::from_rgb(235, 239, 246),
                btn_active_bg: Color32::from_rgb(237, 233, 254),
                border: Color32::from_rgb(210, 217, 228),
                divider: Color32::from_rgb(222, 228, 238),
                text_primary: Color32::from_rgb(15, 23, 42),
                text_muted: Color32::from_rgb(71, 85, 105),
                icon_stroke: Color32::from_rgb(30, 41, 59),
            },
            ThemeMode::White => Self {
                dark: false,
                accent,
                accent_bright: Color32::from_rgb(91, 33, 182),
                accent_soft: Color32::from_rgb(243, 238, 255),
                success: Color32::from_rgb(21, 128, 61),
                danger,
                warning: Color32::from_rgb(180, 83, 9),
                title_bg: Color32::from_rgb(250, 251, 253),
                sidebar_bg: Color32::from_rgb(248, 249, 252),
                canvas_bg: Color32::from_rgb(235, 238, 244),
                card_bg: Color32::WHITE,
                input_bg: Color32::from_rgb(245, 247, 250),
                btn_hover_bg: Color32::from_rgb(238, 242, 248),
                btn_active_bg: Color32::from_rgb(237, 233, 254),
                border: Color32::from_rgb(218, 223, 232),
                divider: Color32::from_rgb(226, 231, 239),
                text_primary: Color32::from_rgb(15, 23, 42),
                text_muted: Color32::from_rgb(71, 85, 105),
                icon_stroke: Color32::from_rgb(30, 41, 59),
            },
            ThemeMode::Midnight => Self {
                dark: true,
                accent: Color32::from_rgb(124, 58, 237),
                accent_bright,
                accent_soft: Color32::from_rgb(42, 34, 86),
                success,
                danger: Color32::from_rgb(239, 68, 68),
                warning,
                title_bg: Color32::from_rgb(13, 20, 34),
                sidebar_bg: Color32::from_rgb(17, 26, 44),
                canvas_bg: Color32::from_rgb(10, 15, 27),
                card_bg: Color32::from_rgb(22, 33, 56),
                input_bg: Color32::from_rgb(28, 41, 68),
                btn_hover_bg: Color32::from_rgb(36, 52, 84),
                btn_active_bg: Color32::from_rgb(56, 42, 108),
                border: Color32::from_rgb(45, 62, 96),
                divider: Color32::from_rgb(32, 46, 74),
                text_primary: Color32::from_rgb(241, 245, 249),
                text_muted: Color32::from_rgb(148, 163, 184),
                icon_stroke: Color32::from_rgb(226, 232, 240),
            },
        }
    }
}

pub fn regular_font(size: f32) -> FontId {
    FontId::new(size, FontFamily::Proportional)
}

pub fn bold_font(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("bold".into()))
}

pub fn apply_press_theme(ctx: &egui::Context, mode: ThemeMode) {
    let pal = PressPalette::for_mode(mode);
    let mut visuals = if pal.dark {
        Visuals::dark()
    } else {
        Visuals::light()
    };
    visuals.window_fill = pal.card_bg;
    visuals.panel_fill = pal.canvas_bg;
    visuals.extreme_bg_color = pal.input_bg;
    visuals.faint_bg_color = pal.sidebar_bg;
    visuals.override_text_color = Some(pal.text_primary);
    visuals.selection.bg_fill = pal.accent;
    visuals.selection.stroke = Stroke::new(1.0_f32, Color32::WHITE);
    visuals.widgets.noninteractive.bg_fill = pal.card_bg;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, pal.border);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, pal.text_primary);
    visuals.widgets.inactive.bg_fill = pal.input_bg;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, pal.border);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, pal.text_primary);
    visuals.widgets.hovered.bg_fill = pal.btn_hover_bg;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, pal.accent_bright);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, pal.text_primary);
    visuals.widgets.active.bg_fill = pal.btn_active_bg;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, pal.accent);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, pal.text_primary);
    visuals.window_corner_radius = CornerRadius::same(10);
    visuals.window_stroke = Stroke::new(1.0_f32, pal.border);
    ctx.set_visuals(visuals);
}

pub fn fluent_primary_btn(ui: &mut Ui, fill: Color32, label: &str, min_w: f32) -> egui::Response {
    let btn = egui::Button::new(
        egui::RichText::new(label)
            .font(bold_font(11.5))
            .color(Color32::WHITE),
    )
    .fill(fill)
    .stroke(Stroke::NONE)
    .corner_radius(CornerRadius::same(6))
    .min_size(Vec2::new(min_w, 28.0));
    let r = ui.add(btn);
    if r.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    r
}

pub fn fluent_secondary_btn(
    ui: &mut Ui,
    pal: &PressPalette,
    label: &str,
    min_w: f32,
) -> egui::Response {
    let btn = egui::Button::new(
        egui::RichText::new(label)
            .font(regular_font(11.5))
            .color(pal.text_primary),
    )
    .fill(pal.input_bg)
    .stroke(Stroke::new(1.0_f32, pal.border))
    .corner_radius(CornerRadius::same(6))
    .min_size(Vec2::new(min_w, 28.0));
    let r = ui.add(btn);
    if r.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    r
}

pub fn paint_badge(ui: &mut Ui, text: &str, bg: Color32, fg: Color32) {
    let g = ui
        .painter()
        .layout_no_wrap(text.to_string(), bold_font(10.0), fg);
    let sz = Vec2::new(g.size().x + 14.0, 20.0);
    let (rect, _) = ui.allocate_exact_size(sz, Sense::hover());
    ui.painter().rect_filled(rect, CornerRadius::same(10), bg);
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        text,
        bold_font(10.0),
        fg,
    );
}
