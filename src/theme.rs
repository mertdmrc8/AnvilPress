//! AnvilPress Obsidian Bento Studio 5 tema motoru — Dark (Obsidian Bento) & Light (Alabaster Bento)
//! + Koyu Gri, Renkli ve Gece Mavisi ile tam uyumlu tasarım belirteçleri.

use egui::{Color32, CornerRadius, FontFamily, FontId, Sense, Stroke, Ui, Vec2, Visuals};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ThemeMode {
    Dark,
    DarkGray,
    Colorful,
    #[serde(alias = "Light")]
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
            Self::Dark => "Koyu",
            Self::DarkGray => "Koyu Gri",
            Self::Colorful => "Renkli",
            Self::White => "Açık",
            Self::Midnight => "Gece Mavisi",
        }
    }

    pub fn short_label_tr(self) -> &'static str {
        match self {
            Self::Dark => "Koyu",
            Self::DarkGray => "Koyu Gri",
            Self::Colorful => "Renkli",
            Self::White => "Açık",
            Self::Midnight => "Gece",
        }
    }

    pub fn desc_tr(self) -> &'static str {
        match self {
            Self::Dark => "Obsidian Bento karanlık oda tuvali ve ametist vurgular",
            Self::DarkGray => "Göz yormayan yumuşak kömür grisi Bento kartları",
            Self::Colorful => "AnvilPress mor üst şerit ve aydınlık Bento çalışma alanı",
            Self::White => "Alabaster Bento ferah açık yüzeyler ve net 1px kenarlıklar",
            Self::Midnight => "Derin lacivert gece teması ve ametist vurgular",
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
        let dark_accent = Color32::from_rgb(139, 92, 246); // #8B5CF6 Obsidian Amethyst
        let dark_accent_bright = Color32::from_rgb(167, 139, 250); // #A78BFA
        let light_accent = Color32::from_rgb(124, 58, 237); // #7C3AED Alabaster Amethyst
        let light_accent_bright = Color32::from_rgb(109, 40, 217); // #6D28D9
        let success = Color32::from_rgb(34, 197, 94);
        let danger = Color32::from_rgb(220, 38, 38);
        let warning = Color32::from_rgb(245, 158, 11);

        match mode {
            // Obsidian Bento Studio (Dark)
            ThemeMode::Dark => Self {
                dark: true,
                accent: dark_accent,
                accent_bright: dark_accent_bright,
                accent_soft: Color32::from_rgb(39, 36, 68),
                success,
                danger: Color32::from_rgb(239, 68, 68),
                warning,
                title_bg: Color32::from_rgb(18, 22, 32),      // #121620
                sidebar_bg: Color32::from_rgb(18, 22, 32),    // #121620
                canvas_bg: Color32::from_rgb(14, 17, 23),     // #0E1117
                card_bg: Color32::from_rgb(21, 26, 37),       // #151A25
                input_bg: Color32::from_rgb(26, 32, 46),      // #1A202E
                btn_hover_bg: Color32::from_rgb(34, 41, 58),  // #22293A
                btn_active_bg: Color32::from_rgb(39, 36, 68), // #151A25 + ~15% #8B5CF6
                border: Color32::from_rgb(38, 48, 68),        // #263044
                divider: Color32::from_rgb(30, 38, 54),       // #1E2636
                text_primary: Color32::from_rgb(241, 245, 249), // #F1F5F9
                text_muted: Color32::from_rgb(139, 149, 167),   // #8B95A7
                icon_stroke: Color32::from_rgb(154, 164, 184),  // #9AA4B8
            },
            ThemeMode::DarkGray => Self {
                dark: true,
                accent: dark_accent,
                accent_bright: dark_accent_bright,
                accent_soft: Color32::from_rgb(52, 46, 82),
                success,
                danger: Color32::from_rgb(239, 68, 68),
                warning,
                title_bg: Color32::from_rgb(30, 34, 42),
                sidebar_bg: Color32::from_rgb(30, 34, 42),
                canvas_bg: Color32::from_rgb(24, 27, 34),
                card_bg: Color32::from_rgb(36, 41, 51),
                input_bg: Color32::from_rgb(43, 49, 61),
                btn_hover_bg: Color32::from_rgb(52, 59, 74),
                btn_active_bg: Color32::from_rgb(52, 46, 82),
                border: Color32::from_rgb(62, 70, 86),
                divider: Color32::from_rgb(50, 57, 71),
                text_primary: Color32::from_rgb(243, 244, 246),
                text_muted: Color32::from_rgb(162, 171, 189),
                icon_stroke: Color32::from_rgb(168, 177, 194),
            },
            ThemeMode::Colorful => Self {
                dark: false,
                accent: light_accent,
                accent_bright: light_accent_bright,
                accent_soft: Color32::from_rgb(237, 233, 254),
                success: Color32::from_rgb(21, 128, 61),
                danger,
                warning: Color32::from_rgb(180, 83, 9),
                title_bg: Color32::from_rgb(109, 40, 217),    // Deep Amethyst (7.58:1 white contrast)
                sidebar_bg: Color32::from_rgb(248, 250, 252), // #F8FAFC
                canvas_bg: Color32::from_rgb(238, 242, 247),  // #EEF2F7
                card_bg: Color32::WHITE,                      // #FFFFFF
                input_bg: Color32::from_rgb(244, 247, 251),   // #F4F7FB
                btn_hover_bg: Color32::from_rgb(233, 239, 247), // #E9EFF7
                btn_active_bg: Color32::from_rgb(236, 226, 253),
                border: Color32::from_rgb(216, 224, 236),     // #D8E0EC
                divider: Color32::from_rgb(224, 231, 241),
                text_primary: Color32::from_rgb(15, 23, 42),  // #0F172A
                text_muted: Color32::from_rgb(71, 85, 105),   // #475569
                icon_stroke: Color32::from_rgb(71, 85, 105),  // #475569
            },
            // Alabaster Bento Studio (Light)
            ThemeMode::White => Self {
                dark: false,
                accent: light_accent,                         // #7C3AED
                accent_bright: light_accent_bright,
                accent_soft: Color32::from_rgb(237, 233, 254),
                success: Color32::from_rgb(21, 128, 61),
                danger,
                warning: Color32::from_rgb(180, 83, 9),
                title_bg: Color32::from_rgb(248, 250, 252),   // #F8FAFC
                sidebar_bg: Color32::from_rgb(248, 250, 252), // #F8FAFC
                canvas_bg: Color32::from_rgb(238, 242, 247),  // #EEF2F7
                card_bg: Color32::WHITE,                      // #FFFFFF
                input_bg: Color32::from_rgb(244, 247, 251),   // #F4F7FB
                btn_hover_bg: Color32::from_rgb(233, 239, 247), // #E9EFF7
                btn_active_bg: Color32::from_rgb(236, 226, 253), // White + ~15% #7C3AED
                border: Color32::from_rgb(216, 224, 236),     // #D8E0EC
                divider: Color32::from_rgb(224, 231, 241),
                text_primary: Color32::from_rgb(15, 23, 42),  // #0F172A
                text_muted: Color32::from_rgb(71, 85, 105),   // #475569
                icon_stroke: Color32::from_rgb(71, 85, 105),  // #475569
            },
            ThemeMode::Midnight => Self {
                dark: true,
                accent: dark_accent,
                accent_bright: dark_accent_bright,
                accent_soft: Color32::from_rgb(38, 36, 76),
                success,
                danger: Color32::from_rgb(239, 68, 68),
                warning,
                title_bg: Color32::from_rgb(13, 19, 33),
                sidebar_bg: Color32::from_rgb(13, 19, 33),
                canvas_bg: Color32::from_rgb(10, 14, 24),
                card_bg: Color32::from_rgb(18, 26, 44),
                input_bg: Color32::from_rgb(24, 34, 56),
                btn_hover_bg: Color32::from_rgb(32, 45, 72),
                btn_active_bg: Color32::from_rgb(38, 36, 76),
                border: Color32::from_rgb(42, 58, 90),
                divider: Color32::from_rgb(30, 44, 70),
                text_primary: Color32::from_rgb(241, 245, 249),
                text_muted: Color32::from_rgb(142, 155, 178),
                icon_stroke: Color32::from_rgb(154, 164, 184),
            },
        }
    }

    /// Amethyst-tinted active pill fill (~15% accent alpha).
    #[inline]
    pub fn active_pill_fill(&self) -> Color32 {
        Color32::from_rgba_unmultiplied(self.accent.r(), self.accent.g(), self.accent.b(), 38)
    }

    /// Amethyst-tinted active pill hairline border (~52% accent alpha).
    #[inline]
    pub fn active_pill_stroke(&self) -> Color32 {
        Color32::from_rgba_unmultiplied(self.accent.r(), self.accent.g(), self.accent.b(), 133)
    }

    /// WCAG AA (>= 4.5:1) beyaz metin kontrastlı katı vurgu düğmesi arka planı (#7C3AED -> 5.70:1).
    #[inline]
    pub fn solid_accent_bg(&self) -> Color32 {
        Color32::from_rgb(124, 58, 237)
    }

    /// WCAG AA (>= 4.5:1) beyaz metin kontrastlı katı tehlike/silme düğmesi arka planı (#DC2626 -> 4.83:1).
    #[inline]
    pub fn solid_danger_bg(&self) -> Color32 {
        Color32::from_rgb(220, 38, 38)
    }
}

/// Beyaz metin (`#FFFFFF`) ile en az WCAG AA 4.5:1 kontrast sağlayan dolgu rengi döndürür.
pub fn wcag_white_text_bg(fill: Color32) -> Color32 {
    fn rel_lum(c: Color32) -> f64 {
        let ch = |v: u8| {
            let s = v as f64 / 255.0;
            if s <= 0.03928 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * ch(c.r()) + 0.7152 * ch(c.g()) + 0.0722 * ch(c.b())
    }
    let contrast_white = |c: Color32| 1.05 / (rel_lum(c) + 0.05);
    if contrast_white(fill) >= 4.5 {
        return fill;
    }
    // Bilinen koyu tema vurgu/tehlike renklerini doğrudan net WCAG AA eşdeğerlerine eşle
    if fill == Color32::from_rgb(139, 92, 246) {
        return Color32::from_rgb(124, 58, 237); // 5.70:1
    }
    if fill == Color32::from_rgb(239, 68, 68) {
        return Color32::from_rgb(220, 38, 38); // 4.83:1
    }
    let mut scale = 0.94_f32;
    while scale > 0.20 {
        let cand = Color32::from_rgb(
            (fill.r() as f32 * scale).round() as u8,
            (fill.g() as f32 * scale).round() as u8,
            (fill.b() as f32 * scale).round() as u8,
        );
        if contrast_white(cand) >= 4.6 {
            return cand;
        }
        scale -= 0.05;
    }
    Color32::from_rgb(76, 29, 149)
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
    visuals.override_text_color = None;
    visuals.selection.bg_fill = pal.solid_accent_bg();
    visuals.selection.stroke = Stroke::new(1.0_f32, Color32::WHITE);
    visuals.widgets.noninteractive.bg_fill = pal.card_bg;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, pal.border);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, pal.text_primary);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(7);
    visuals.widgets.inactive.bg_fill = pal.input_bg;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, pal.border);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, pal.text_primary);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(7);
    visuals.widgets.hovered.bg_fill = pal.btn_hover_bg;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, pal.active_pill_stroke());
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, pal.text_primary);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(7);
    visuals.widgets.active.bg_fill = pal.btn_active_bg;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, pal.accent);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, pal.text_primary);
    visuals.widgets.active.corner_radius = CornerRadius::same(7);
    visuals.widgets.open.bg_fill = pal.btn_active_bg;
    visuals.widgets.open.bg_stroke = Stroke::new(1.0_f32, pal.accent);
    visuals.widgets.open.fg_stroke = Stroke::new(1.0_f32, pal.text_primary);
    visuals.widgets.open.corner_radius = CornerRadius::same(7);
    visuals.window_corner_radius = CornerRadius::same(10);
    visuals.window_stroke = Stroke::new(1.0_f32, pal.border);
    visuals.menu_corner_radius = CornerRadius::same(8);
    visuals.interact_cursor = Some(egui::CursorIcon::PointingHand);
    ctx.set_visuals(visuals);
}

pub fn fluent_primary_btn(ui: &mut Ui, fill: Color32, label: &str, min_w: f32) -> egui::Response {
    let safe_fill = wcag_white_text_bg(fill);
    let btn = egui::Button::new(
        egui::RichText::new(label)
            .font(bold_font(11.5))
            .color(Color32::WHITE),
    )
    .fill(safe_fill)
    .stroke(Stroke::NONE)
    .corner_radius(CornerRadius::same(7))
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
    .corner_radius(CornerRadius::same(7))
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
