//! AnvilPress Sağ Tık Hızlı Dönüştürme Çarkı (`--quick-convert <dosya>`) —
//! UI/UX Pro Max Flat-Fluent tasarım sistemi, 5 tema senkronizasyonu, sıfır boşta CPU
//! ve düşük GPU dostu (`multisampling: 0`) keskin dairesel radyal dönüştürücü.

use std::f32::consts::{PI, TAU};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::Instant;

use egui::{
    Align2, Color32, ColorImage, CornerRadius, CursorIcon, Key, Painter, Pos2, Rect, Sense, Shape,
    Stroke, TextureHandle, TextureOptions, Vec2,
};

use crate::converter::{
    batch_summary_label, execute_batch_quick_convert_with_options,
    preview_output_path_with_subfolder, quick_convert_targets_for_paths, BatchConvertResult,
    QuickConvertOptions, QuickIconKind, QuickTarget, QuickTargetKind,
};
use crate::fonts::init_system_fonts;
use crate::settings::PressSettings;
use crate::theme::{
    apply_press_theme, bold_font, fluent_primary_btn, fluent_secondary_btn, regular_font,
    PressPalette, ThemeMode,
};
use crate::win_chrome;

pub const WHEEL_WIN_W: f32 = 420.0;
pub const WHEEL_WIN_H: f32 = 484.0;
const WHEEL_CENTER_Y: f32 = 198.0;
const INNER_RADIUS: f32 = 70.0;
const OUTER_RADIUS: f32 = 158.0;
const HOVER_POP_PX: f32 = 8.0;
const HUB_RADIUS: f32 = 62.0;

#[derive(Debug)]
enum WheelState {
    Idle,
    Converting {
        target: QuickTarget,
        started_at: Instant,
        rx: Receiver<Result<BatchConvertResult, String>>,
    },
    Done {
        target: QuickTarget,
        output_path: PathBuf,
        summary: String,
        failed_count: usize,
        error_details: Vec<String>,
    },
    Error {
        message: String,
    },
}

#[allow(dead_code)]
pub type QuickWheelApp = QuickConvertWheelApp;

pub struct QuickConvertWheelApp {
    source_paths: Vec<PathBuf>,
    targets: Vec<QuickTarget>,
    theme: ThemeMode,
    settings: PressSettings,
    persist_settings: bool,
    state: WheelState,
    opened_at: Instant,
    hover_index: Option<usize>,
    kbd_index: Option<usize>,
    hover_anim: Vec<f32>,
    open_progress: f32,
    last_frame_time: Instant,
    transparent_chrome_applied: bool,
    had_focus_once: bool,
    auto_close_requested: bool,
    hub_icon_tex: Option<TextureHandle>,
}

impl QuickConvertWheelApp {
    pub fn new(ctx: &egui::Context, source_paths: Vec<PathBuf>) -> Self {
        let settings = PressSettings::load();
        Self::new_with_settings(ctx, source_paths, settings, true)
    }

    #[allow(dead_code)]
    pub fn new_with_theme(
        ctx: &egui::Context,
        source_paths: Vec<PathBuf>,
        theme: ThemeMode,
    ) -> Self {
        let mut settings = PressSettings::default();
        settings.theme = theme;
        Self::new_with_settings(ctx, source_paths, settings, false)
    }

    fn new_with_settings(
        ctx: &egui::Context,
        source_paths: Vec<PathBuf>,
        settings: PressSettings,
        persist_settings: bool,
    ) -> Self {
        let theme = settings.theme;
        init_system_fonts(ctx);
        apply_press_theme(ctx, theme);
        let targets = quick_convert_targets_for_paths(&source_paths);
        let n = targets.len();
        let now = Instant::now();
        let hub_icon_tex = image::load_from_memory(crate::PRESS_ICON_PNG).ok().map(|img| {
            let rgba = img.to_rgba8();
            let resized = image::imageops::resize(
                &rgba,
                48,
                48,
                image::imageops::FilterType::Lanczos3,
            );
            ctx.load_texture(
                "anvilpress_wheel_hub_emblem",
                ColorImage::from_rgba_unmultiplied([48, 48], resized.as_raw()),
                TextureOptions::LINEAR,
            )
        });
        let initial_kbd = settings
            .quick_wheel_pinned_target
            .as_deref()
            .and_then(QuickTargetKind::from_settings_key)
            .or_else(|| {
                settings
                    .quick_wheel_last_target
                    .as_deref()
                    .and_then(QuickTargetKind::from_settings_key)
            })
            .and_then(|k| targets.iter().position(|t| t.kind == k));
        Self {
            source_paths,
            targets,
            theme,
            settings,
            persist_settings,
            state: WheelState::Idle,
            opened_at: now,
            hover_index: None,
            kbd_index: initial_kbd,
            hover_anim: vec![0.0_f32; n],
            open_progress: 0.0,
            last_frame_time: now,
            transparent_chrome_applied: false,
            had_focus_once: false,
            auto_close_requested: false,
            hub_icon_tex,
        }
    }

    pub fn is_batch(&self) -> bool {
        self.source_paths.len() > 1
    }

    fn primary_source(&self) -> &Path {
        self.source_paths
            .first()
            .map(PathBuf::as_path)
            .unwrap_or_else(|| Path::new(""))
    }

    fn save_wheel_settings(&self) {
        if self.persist_settings {
            self.settings.save_wheel_settings();
        }
    }

    pub fn toggle_pin_target(&mut self, kind: QuickTargetKind) {
        let key = kind.as_settings_key().to_string();
        if self.settings.quick_wheel_pinned_target.as_deref() == Some(key.as_str()) {
            self.settings.quick_wheel_pinned_target = None;
        } else {
            self.settings.quick_wheel_pinned_target = Some(key);
        }
        self.save_wheel_settings();
    }

    pub fn cycle_jpeg_quality(&mut self) {
        self.settings.quick_wheel_jpeg_quality = match self.settings.quick_wheel_jpeg_quality {
            q if q < 80 => 85,
            q if q < 93 => 95,
            _ => 70,
        };
        self.save_wheel_settings();
    }

    pub fn cycle_compress_preset(&mut self) {
        self.settings.quick_wheel_compress_preset =
            (self.settings.quick_wheel_compress_preset + 1) % 3;
        self.save_wheel_settings();
    }

    pub fn toggle_output_subfolder(&mut self) {
        self.settings.quick_wheel_use_subfolder = !self.settings.quick_wheel_use_subfolder;
        self.save_wheel_settings();
    }

    pub fn current_options(&self) -> QuickConvertOptions {
        QuickConvertOptions::from_settings(&self.settings)
    }

    #[cfg(test)]
    pub fn settings(&self) -> &PressSettings {
        &self.settings
    }

    #[cfg(test)]
    pub fn target_count(&self) -> usize {
        self.targets.len()
    }

    #[cfg(test)]
    pub fn targets(&self) -> &[QuickTarget] {
        &self.targets
    }

    #[cfg(test)]
    pub fn hovered_index(&self) -> Option<usize> {
        self.hover_index
    }

    #[cfg(test)]
    pub fn close_requested(&self) -> bool {
        self.auto_close_requested
    }

    fn start_conversion(&mut self, ctx: &egui::Context, target: QuickTarget) {
        self.settings.quick_wheel_last_target = Some(target.kind.as_settings_key().to_string());
        self.save_wheel_settings();
        let srcs = self.source_paths.clone();
        let kind: QuickTargetKind = target.kind;
        let opts = self.current_options();
        let (tx, rx) = mpsc::channel();
        let ctx_clone = ctx.clone();
        std::thread::spawn(move || {
            let res = execute_batch_quick_convert_with_options(&srcs, kind, &opts);
            let _ = tx.send(res);
            ctx_clone.request_repaint();
        });
        self.state = WheelState::Converting {
            target,
            started_at: Instant::now(),
            rx,
        };
    }

    fn open_in_full_anvilpress(&mut self, ctx: &egui::Context) {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(first) = self.source_paths.first() {
                let _ = std::process::Command::new(exe).arg(first).spawn();
            }
        }
        self.request_close(ctx);
    }

    fn request_close(&mut self, ctx: &egui::Context) {
        self.auto_close_requested = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn poll_conversion(&mut self) {
        let finished = if let WheelState::Converting { target, rx, .. } = &self.state {
            match rx.try_recv() {
                Ok(Ok(batch_res)) => Some(Ok((*target, batch_res))),
                Ok(Err(err)) => Some(Err(err)),
                Err(mpsc::TryRecvError::Disconnected) => {
                    Some(Err("Dönüştürme işlemi beklenmedik şekilde sonlandı.".to_string()))
                }
                Err(mpsc::TryRecvError::Empty) => None,
            }
        } else {
            None
        };
        if let Some(res) = finished {
            match res {
                Ok((target, batch_res)) => {
                    self.state = WheelState::Done {
                        target,
                        output_path: batch_res.primary_output,
                        summary: batch_res.summary,
                        failed_count: batch_res.failed_count,
                        error_details: batch_res.error_details,
                    };
                }
                Err(message) => {
                    self.state = WheelState::Error { message };
                }
            }
        }
    }

    /// Tek karede çarkı çizer (hem gerçek pencere hem başsız testlerde birebir çalışır).
    pub fn render_frame(&mut self, ctx: &egui::Context) {
        if !self.transparent_chrome_applied {
            win_chrome::prepare_transparent_wheel_window();
            self.transparent_chrome_applied = true;
        }
        self.poll_conversion();

        // Giriş ve hover animasyonu (tamamlanınca repaint durur — boşta %0 CPU!)
        let now = Instant::now();
        let dt = now.duration_since(self.last_frame_time).as_secs_f32().clamp(0.001, 0.05);
        self.last_frame_time = now;

        let mut needs_anim = false;
        if self.open_progress < 1.0 {
            self.open_progress = (self.open_progress + dt / 0.14).min(1.0);
            needs_anim = true;
        }
        let active_idx = self.hover_index.or(self.kbd_index);
        for (i, v) in self.hover_anim.iter_mut().enumerate() {
            let goal = if active_idx == Some(i) { 1.0_f32 } else { 0.0_f32 };
            let diff = goal - *v;
            if diff.abs() > 0.005 {
                let step = (dt / 0.12).min(1.0);
                *v += diff * (step * 2.2).min(1.0);
                if (goal - *v).abs() <= 0.008 {
                    *v = goal;
                } else {
                    needs_anim = true;
                }
            } else {
                *v = goal;
            }
        }
        if matches!(self.state, WheelState::Converting { .. }) {
            needs_anim = true;
        }
        if needs_anim {
            ctx.request_repaint();
        }

        // Klavye kısayolları (Esc, 1..8, Sol/Sağ ok + Enter)
        let esc_pressed = ctx.input(|i| i.key_pressed(Key::Escape));
        if esc_pressed && !matches!(self.state, WheelState::Converting { .. }) {
            self.request_close(ctx);
            return;
        }

        // Pencere odağını kaybederse (başka yere tıklandığında) yalnızca Idle durumunda kapat
        let focused = ctx.input(|i| i.viewport().focused.unwrap_or(true));
        if focused {
            self.had_focus_once = true;
        } else if self.had_focus_once
            && matches!(self.state, WheelState::Idle)
            && self.opened_at.elapsed().as_millis() > 450
        {
            self.request_close(ctx);
            return;
        }

        if matches!(self.state, WheelState::Idle) && !self.targets.is_empty() {
            let n = self.targets.len();
            let digit_keys = [
                Key::Num1,
                Key::Num2,
                Key::Num3,
                Key::Num4,
                Key::Num5,
                Key::Num6,
                Key::Num7,
                Key::Num8,
            ];
            let mut chosen_digit = None;
            ctx.input(|i| {
                if i.modifiers.is_none() {
                    for (idx, k) in digit_keys.iter().enumerate() {
                        if idx < n && i.key_pressed(*k) {
                            chosen_digit = Some(idx);
                        }
                    }
                }
                if i.key_pressed(Key::ArrowRight) || i.key_pressed(Key::ArrowDown) {
                    let cur = self.kbd_index.or(self.hover_index).map(|c| (c + 1) % n).unwrap_or(0);
                    self.kbd_index = Some(cur);
                }
                if i.key_pressed(Key::ArrowLeft) || i.key_pressed(Key::ArrowUp) {
                    let cur = self
                        .kbd_index
                        .or(self.hover_index)
                        .map(|c| (c + n - 1) % n)
                        .unwrap_or(n - 1);
                    self.kbd_index = Some(cur);
                }
            });
            if let Some(idx) = chosen_digit {
                let target = self.targets[idx];
                self.start_conversion(ctx, target);
                return;
            }
            if ctx.input(|i| i.modifiers.is_none() && i.key_pressed(Key::Enter)) {
                if let Some(idx) = self.hover_index.or(self.kbd_index) {
                    if let Some(&target) = self.targets.get(idx) {
                        self.start_conversion(ctx, target);
                        return;
                    }
                }
            }
        }

        let pal = PressPalette::for_mode(self.theme);
        let ease = ease_out_cubic(self.open_progress);

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(Color32::TRANSPARENT))
            .show(ctx, |ui| {
                let full_rect = ui.max_rect();
                let center = Pos2::new(
                    full_rect.center().x,
                    full_rect.min.y + WHEEL_CENTER_Y,
                );

                // Desteklenmeyen uzantı, tamamlandı veya hata ekranları: sade merkez kart
                if self.targets.is_empty() && matches!(self.state, WheelState::Idle) {
                    self.draw_unsupported_card(ui, ctx, &pal, center, ease);
                    return;
                }

                match &self.state {
                    WheelState::Done {
                        target,
                        output_path,
                        summary,
                        failed_count,
                        error_details,
                    } => {
                        let t = *target;
                        let out = output_path.clone();
                        let sum = summary.clone();
                        let fc = *failed_count;
                        let first_err = error_details.first().cloned();
                        self.draw_done_card(
                            ui,
                            ctx,
                            &pal,
                            center,
                            t,
                            &out,
                            &sum,
                            fc,
                            first_err.as_deref(),
                        );
                        return;
                    }
                    WheelState::Error { message } => {
                        let msg = message.clone();
                        self.draw_error_card(ui, ctx, &pal, center, &msg);
                        return;
                    }
                    _ => {}
                }

                let is_converting = matches!(self.state, WheelState::Converting { .. });
                let converting_target = match &self.state {
                    WheelState::Converting { target, .. } => Some(*target),
                    _ => None,
                };
                let spin_angle = match &self.state {
                    WheelState::Converting { started_at, .. } => {
                        started_at.elapsed().as_secs_f32() * 4.2
                    }
                    _ => 0.0,
                };

                // Etkileşim alanı (tüm tuval üzerinde hassas radyal isabet testi)
                let resp = ui.allocate_rect(full_rect, Sense::click());
                let pointer_pos = ui.input(|i| i.pointer.hover_pos());

                // Alt kontrol kapsülü koordinatları (çarkın dışında tıklama kontrolü için önce hesaplanır)
                let is_single_pdf = !self.is_batch()
                    && self
                        .primary_source()
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|s| s.eq_ignore_ascii_case("pdf"))
                        .unwrap_or(false);
                let pill_w = if is_single_pdf { 236.0_f32 } else { 116.0_f32 };
                let profile_rect = Rect::from_center_size(
                    Pos2::new(center.x, full_rect.min.y + WHEEL_WIN_H - 72.0),
                    Vec2::new(374.0, 28.0),
                );
                let pill_rect = Rect::from_center_size(
                    Pos2::new(center.x, full_rect.min.y + WHEEL_WIN_H - 32.0),
                    Vec2::new(pill_w, 30.0),
                );

                // Dilim isabet testi (sadece Idle durumunda)
                let mut new_hover = None;
                let mut pointer_in_wheel = false;
                if let Some(pos) = pointer_pos {
                    let delta = pos - center;
                    let dist = delta.length();
                    if dist <= OUTER_RADIUS + HOVER_POP_PX + 10.0 {
                        pointer_in_wheel = true;
                    }
                    if !is_converting
                        && dist >= INNER_RADIUS - 4.0
                        && dist <= OUTER_RADIUS + HOVER_POP_PX + 4.0
                    {
                        new_hover = hit_test_wedge(delta, self.targets.len());
                    }
                }
                if new_hover != self.hover_index {
                    self.hover_index = new_hover;
                    if new_hover.is_some() {
                        self.kbd_index = None;
                    }
                    ctx.request_repaint();
                }

                let painter = ui.painter();

                // 1) Dış yumuşak halo halkası (düz konsantrik halka, sıfır blur maliyeti)
                let scale = 0.86 + 0.14 * ease;
                let outer_halo_r = (OUTER_RADIUS + 10.0) * scale;
                let halo_col = if pal.dark {
                    Color32::from_rgba_unmultiplied(6, 9, 15, (125.0 * ease) as u8)
                } else {
                    Color32::from_rgba_unmultiplied(15, 23, 42, (36.0 * ease) as u8)
                };
                painter.circle_filled(center, outer_halo_r, halo_col);

                // İnce dış referans çemberi (Obsidian / Alabaster Bento)
                let track_bg = with_alpha(pal.canvas_bg, (242.0 * ease) as u8);
                painter.circle_filled(center, (OUTER_RADIUS + 3.0) * scale, track_bg);
                painter.circle_stroke(
                    center,
                    (OUTER_RADIUS + 3.0) * scale,
                    Stroke::new(1.0_f32, with_alpha(pal.border, (220.0 * ease) as u8)),
                );

                // 2) Radyal dönüştürme dilimleri
                let n = self.targets.len();
                let step_angle = TAU / n as f32;
                let start_offset = -PI * 0.5 - step_angle * 0.5;
                let gap_rad = 0.032_f32;
                let highlighted = self.hover_index.or(self.kbd_index);

                let pinned_kind = self
                    .settings
                    .quick_wheel_pinned_target
                    .as_deref()
                    .and_then(QuickTargetKind::from_settings_key);
                let last_kind = self
                    .settings
                    .quick_wheel_last_target
                    .as_deref()
                    .and_then(QuickTargetKind::from_settings_key);

                for (i, target) in self.targets.iter().enumerate() {
                    let is_pinned = pinned_kind == Some(target.kind);
                    let is_last_used = !is_pinned && last_kind == Some(target.kind);
                    let a0 = start_offset + i as f32 * step_angle + gap_rad * 0.5;
                    let a1 = start_offset + (i + 1) as f32 * step_angle - gap_rad * 0.5;
                    let mid_a = (a0 + a1) * 0.5;
                    let h_t = self.hover_anim.get(i).copied().unwrap_or(0.0);
                    let accent = Color32::from_rgb(
                        target.accent_rgb[0],
                        target.accent_rgb[1],
                        target.accent_rgb[2],
                    );
                    let fg_accent = if pal.dark {
                        blend_color(accent, Color32::WHITE, 0.32)
                    } else {
                        accent
                    };

                    let is_active_conv = converting_target
                        .map(|ct| ct.kind == target.kind)
                        .unwrap_or(false);
                    let dim_factor = if is_converting && !is_active_conv {
                        0.42_f32
                    } else {
                        1.0_f32
                    };

                    let r_in = INNER_RADIUS * scale;
                    let r_out = (OUTER_RADIUS + HOVER_POP_PX * h_t) * scale;

                    // Dilim dolgu rengi (Flat-Fluent yüksek kontrast)
                    let base_fill = if pal.dark {
                        pal.card_bg
                    } else {
                        Color32::WHITE
                    };
                    let hover_fill = if pal.dark {
                        blend_color(pal.card_bg, accent, 0.34)
                    } else {
                        blend_color(Color32::WHITE, accent, 0.16)
                    };
                    let fill = with_alpha(
                        blend_color(base_fill, hover_fill, if is_active_conv { 1.0 } else { h_t }),
                        (246.0 * ease * dim_factor) as u8,
                    );

                    let border_col = if h_t > 0.05 || is_active_conv {
                        with_alpha(accent, (235.0 * ease * dim_factor) as u8)
                    } else if is_pinned {
                        with_alpha(pal.accent, (215.0 * ease * dim_factor) as u8)
                    } else if is_last_used {
                        with_alpha(accent, (150.0 * ease * dim_factor) as u8)
                    } else {
                        with_alpha(pal.border, (195.0 * ease * dim_factor) as u8)
                    };

                    paint_annular_sector(
                        painter,
                        center,
                        r_in,
                        r_out,
                        a0,
                        a1,
                        fill,
                        Stroke::new(
                            if h_t > 0.1 || is_active_conv || is_pinned {
                                1.5_f32
                            } else {
                                1.0_f32
                            },
                            border_col,
                        ),
                    );

                    // Hover / aktif durumunda dış yay boyunca 3.5px parlak vurgu tacı
                    if h_t > 0.05 || is_active_conv {
                        let crown_alpha = if is_active_conv { 255 } else { (255.0 * h_t * ease) as u8 };
                        paint_arc_stroke(
                            painter,
                            center,
                            r_out - 2.2,
                            a0 + 0.03,
                            a1 - 0.03,
                            Stroke::new(3.5_f32, with_alpha(accent, crown_alpha)),
                        );
                    } else if is_pinned || is_last_used {
                        paint_arc_stroke(
                            painter,
                            center,
                            r_out - 2.2,
                            a0 + 0.05,
                            a1 - 0.05,
                            Stroke::new(
                                2.0_f32,
                                with_alpha(
                                    if is_pinned { pal.accent } else { accent },
                                    (160.0 * ease * dim_factor) as u8,
                                ),
                            ),
                        );
                    }

                    // Dilim içi ikon + etiket yerleşimi
                    let mid_r = (r_in + r_out) * 0.5 + 3.0 * h_t;
                    let anchor = Pos2::new(
                        center.x + mid_a.cos() * mid_r,
                        center.y + mid_a.sin() * mid_r,
                    );

                    let icon_col = if h_t > 0.35 || is_active_conv {
                        if pal.dark {
                            Color32::WHITE
                        } else {
                            accent
                        }
                    } else {
                        with_alpha(fg_accent, (245.0 * ease * dim_factor) as u8)
                    };

                    let icon_rect = Rect::from_center_size(
                        Pos2::new(anchor.x, anchor.y - 10.0),
                        Vec2::splat(20.0),
                    );
                    paint_quick_icon(painter, icon_rect, target.icon, icon_col);

                    let label_col = if h_t > 0.35 || is_active_conv {
                        if pal.dark {
                            Color32::WHITE
                        } else {
                            Color32::from_rgb(15, 23, 42)
                        }
                    } else {
                        with_alpha(pal.text_primary, (235.0 * ease * dim_factor) as u8)
                    };
                    painter.text(
                        Pos2::new(anchor.x, anchor.y + 11.0),
                        Align2::CENTER_CENTER,
                        target.short_label,
                        bold_font(11.5),
                        label_col,
                    );

                    // İç kenarda ince numara kısayolu (1..6) + sabitlenmiş hedef elmas rozeti
                    let num_r = r_in + 12.0;
                    let num_pos = Pos2::new(
                        center.x + mid_a.cos() * num_r,
                        center.y + mid_a.sin() * num_r,
                    );
                    let num_col = if highlighted == Some(i) {
                        with_alpha(fg_accent, (235.0 * ease) as u8)
                    } else {
                        with_alpha(pal.text_muted, (150.0 * ease * dim_factor) as u8)
                    };
                    painter.text(
                        num_pos,
                        Align2::CENTER_CENTER,
                        format!("{}", i + 1),
                        bold_font(9.0),
                        num_col,
                    );
                    if is_pinned {
                        let pin_r = r_out - 11.0;
                        let pin_c = Pos2::new(
                            center.x + mid_a.cos() * pin_r,
                            center.y + mid_a.sin() * pin_r,
                        );
                        let d = 4.2_f32;
                        let diamond = vec![
                            Pos2::new(pin_c.x, pin_c.y - d),
                            Pos2::new(pin_c.x + d, pin_c.y),
                            Pos2::new(pin_c.x, pin_c.y + d),
                            Pos2::new(pin_c.x - d, pin_c.y),
                        ];
                        painter.add(Shape::convex_polygon(
                            diamond,
                            with_alpha(pal.accent_bright, (240.0 * ease * dim_factor) as u8),
                            Stroke::NONE,
                        ));
                    }
                }

                // 3) Merkez Göbek (Obsidian Bento Hub + Geometric Fold Anvil Amblemi)
                let hub_r = HUB_RADIUS * scale;
                let active_target = converting_target
                    .or_else(|| highlighted.and_then(|idx| self.targets.get(idx).copied()));
                let hub_accent = active_target
                    .map(|t| Color32::from_rgb(t.accent_rgb[0], t.accent_rgb[1], t.accent_rgb[2]))
                    .unwrap_or(pal.accent);
                let hub_fg_accent = if pal.dark {
                    blend_color(hub_accent, Color32::WHITE, 0.32)
                } else {
                    hub_accent
                };

                let hub_fill = with_alpha(pal.card_bg, (252.0 * ease) as u8);
                painter.circle_filled(center, hub_r, hub_fill);
                painter.circle_stroke(
                    center,
                    hub_r,
                    Stroke::new(
                        if active_target.is_some() { 2.0_f32 } else { 1.25_f32 },
                        with_alpha(
                            if active_target.is_some() {
                                hub_accent
                            } else {
                                pal.border
                            },
                            (240.0 * ease) as u8,
                        ),
                    ),
                );

                if let Some(ct) = converting_target {
                    // Dönen ilerleme halkası
                    paint_arc_stroke(
                        painter,
                        center,
                        hub_r - 3.5,
                        spin_angle,
                        spin_angle + PI * 1.15,
                        Stroke::new(3.2_f32, hub_accent),
                    );
                    painter.text(
                        Pos2::new(center.x, center.y - 12.0),
                        Align2::CENTER_CENTER,
                        ct.short_label,
                        bold_font(15.0),
                        hub_fg_accent,
                    );
                    painter.text(
                        Pos2::new(center.x, center.y + 8.0),
                        Align2::CENTER_CENTER,
                        "Dönüştürülüyor",
                        regular_font(10.0),
                        pal.text_primary,
                    );
                    painter.text(
                        Pos2::new(center.x, center.y + 22.0),
                        Align2::CENTER_CENTER,
                        "Lütfen bekleyin...",
                        regular_font(9.0),
                        pal.text_muted,
                    );
                } else if let Some(t) = active_target {
                    // Hover edilen hedefin canlı önizlemesi
                    painter.text(
                        Pos2::new(center.x, center.y - 25.0),
                        Align2::CENTER_CENTER,
                        if self.is_batch() { "TOPLU İŞLEM" } else { "DÖNÜŞTÜR" },
                        bold_font(8.5),
                        hub_fg_accent,
                    );
                    painter.text(
                        Pos2::new(center.x, center.y - 6.0),
                        Align2::CENTER_CENTER,
                        format!("→ {}", truncate_chars(t.short_label, 12)),
                        bold_font(15.0),
                        pal.text_primary,
                    );
                    painter.text(
                        Pos2::new(center.x, center.y + 14.0),
                        Align2::CENTER_CENTER,
                        truncate_chars(if self.is_batch() { t.title_tr } else { t.desc_tr }, 22),
                        regular_font(9.5),
                        pal.text_muted,
                    );
                    let bottom_hint = if self.is_batch() {
                        format!("{} dosya işlenecek", self.source_paths.len())
                    } else {
                        let sub = if self.settings.quick_wheel_use_subfolder {
                            Some(self.settings.quick_wheel_subfolder_name.as_str())
                        } else {
                            None
                        };
                        let preview_out = preview_output_path_with_subfolder(
                            self.primary_source(),
                            t.suffix,
                            t.output_ext,
                            sub,
                        );
                        let fname = preview_out
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("");
                        if self.settings.quick_wheel_use_subfolder {
                            format!("Alt klasör/{}", fname)
                        } else {
                            fname.to_string()
                        }
                    };
                    painter.text(
                        Pos2::new(center.x, center.y + 29.0),
                        Align2::CENTER_CENTER,
                        truncate_chars(&bottom_hint, 19),
                        regular_font(8.5),
                        with_alpha(pal.text_muted, 200),
                    );
                } else if self.is_batch() {
                    // Çoklu dosya boşta merkez durumu: Geometric Fold Anvil amblemi + "N Dosya" rozeti
                    if let Some(ref tex) = self.hub_icon_tex {
                        let em_r = Rect::from_center_size(
                            Pos2::new(center.x, center.y - 31.0),
                            Vec2::splat(22.0),
                        );
                        painter.image(
                            tex.id(),
                            em_r,
                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    }
                    let badge_txt = format!("{} Dosya", self.source_paths.len());
                    let badge_rect = Rect::from_center_size(
                        Pos2::new(center.x, center.y - 8.0),
                        Vec2::new(66.0, 18.0),
                    );
                    painter.rect_filled(badge_rect, CornerRadius::same(9), pal.active_pill_fill());
                    painter.rect_stroke(
                        badge_rect,
                        CornerRadius::same(9),
                        Stroke::new(1.0_f32, pal.active_pill_stroke()),
                        egui::StrokeKind::Inside,
                    );
                    painter.text(
                        badge_rect.center(),
                        Align2::CENTER_CENTER,
                        truncate_chars(&badge_txt, 10),
                        bold_font(9.5),
                        pal.accent_bright,
                    );

                    let summary = batch_summary_label(&self.source_paths);
                    painter.text(
                        Pos2::new(center.x, center.y + 13.0),
                        Align2::CENTER_CENTER,
                        truncate_chars(&summary, 15),
                        bold_font(10.8),
                        pal.text_primary,
                    );
                    painter.text(
                        Pos2::new(center.x, center.y + 29.0),
                        Align2::CENTER_CENTER,
                        "Toplu işlem seçin",
                        regular_font(8.8),
                        pal.text_muted,
                    );
                } else {
                    // Tekli dosya boşta merkez durumu: Geometric Fold Anvil amblemi + kaynak uzantı rozeti
                    if let Some(ref tex) = self.hub_icon_tex {
                        let em_r = Rect::from_center_size(
                            Pos2::new(center.x, center.y - 31.0),
                            Vec2::splat(22.0),
                        );
                        painter.image(
                            tex.id(),
                            em_r,
                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    }
                    let ext_badge = self
                        .primary_source()
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|s| s.to_ascii_uppercase())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "DOSYA".to_string());
                    let badge_rect = Rect::from_center_size(
                        Pos2::new(center.x, center.y - 8.0),
                        Vec2::new(48.0, 17.0),
                    );
                    painter.rect_filled(badge_rect, CornerRadius::same(8), pal.active_pill_fill());
                    painter.rect_stroke(
                        badge_rect,
                        CornerRadius::same(8),
                        Stroke::new(1.0_f32, pal.active_pill_stroke()),
                        egui::StrokeKind::Inside,
                    );
                    painter.text(
                        badge_rect.center(),
                        Align2::CENTER_CENTER,
                        truncate_chars(&ext_badge, 6),
                        bold_font(9.2),
                        pal.accent_bright,
                    );

                    let fname = self
                        .primary_source()
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("Dosya");
                    painter.text(
                        Pos2::new(center.x, center.y + 13.0),
                        Align2::CENTER_CENTER,
                        truncate_chars(fname, 15),
                        bold_font(10.4),
                        pal.text_primary,
                    );
                    painter.text(
                        Pos2::new(center.x, center.y + 29.0),
                        Align2::CENTER_CENTER,
                        "Hedef seçin",
                        regular_font(9.0),
                        pal.text_muted,
                    );
                }

                // 3.5) Profil & Alt Klasör Kontrol Şeridi (v1.11.0 Obsidian Bento)
                let mut over_profile = false;
                if !is_converting {
                    let bar_fill = if pal.dark {
                        with_alpha(pal.card_bg, (244.0 * ease) as u8)
                    } else {
                        with_alpha(Color32::WHITE, (248.0 * ease) as u8)
                    };
                    painter.rect_filled(profile_rect, CornerRadius::same(14), bar_fill);
                    painter.rect_stroke(
                        profile_rect,
                        CornerRadius::same(14),
                        Stroke::new(1.0_f32, with_alpha(pal.border, (215.0 * ease) as u8)),
                        egui::StrokeKind::Inside,
                    );

                    let q_rect = Rect::from_min_max(
                        profile_rect.min,
                        Pos2::new(profile_rect.min.x + 92.0, profile_rect.max.y),
                    );
                    let comp_rect = Rect::from_min_max(
                        Pos2::new(q_rect.max.x + 1.0, profile_rect.min.y),
                        Pos2::new(q_rect.max.x + 124.0, profile_rect.max.y),
                    );
                    let sub_rect = Rect::from_min_max(
                        Pos2::new(comp_rect.max.x + 1.0, profile_rect.min.y),
                        profile_rect.max,
                    );

                    let hov_q = pointer_pos.map(|p| q_rect.contains(p)).unwrap_or(false);
                    let hov_c = pointer_pos.map(|p| comp_rect.contains(p)).unwrap_or(false);
                    let hov_s = pointer_pos.map(|p| sub_rect.contains(p)).unwrap_or(false);
                    over_profile = hov_q || hov_c || hov_s;

                    if hov_q {
                        painter.rect_filled(
                            q_rect.shrink(2.0),
                            CornerRadius::same(12),
                            pal.btn_hover_bg,
                        );
                    }
                    if hov_c {
                        painter.rect_filled(
                            comp_rect.shrink(2.0),
                            CornerRadius::same(12),
                            pal.btn_hover_bg,
                        );
                    }
                    if self.settings.quick_wheel_use_subfolder {
                        painter.rect_filled(
                            sub_rect.shrink(2.0),
                            CornerRadius::same(12),
                            pal.active_pill_fill(),
                        );
                        painter.rect_stroke(
                            sub_rect.shrink(2.0),
                            CornerRadius::same(12),
                            Stroke::new(1.0_f32, pal.active_pill_stroke()),
                            egui::StrokeKind::Inside,
                        );
                    } else if hov_s {
                        painter.rect_filled(
                            sub_rect.shrink(2.0),
                            CornerRadius::same(12),
                            pal.btn_hover_bg,
                        );
                    }

                    painter.text(
                        q_rect.center(),
                        Align2::CENTER_CENTER,
                        format!("JPG %{}", self.settings.quick_wheel_jpeg_quality),
                        bold_font(10.0),
                        if hov_q { pal.accent_bright } else { pal.text_primary },
                    );
                    painter.line_segment(
                        [
                            Pos2::new(q_rect.max.x + 0.5, profile_rect.min.y + 6.0),
                            Pos2::new(q_rect.max.x + 0.5, profile_rect.max.y - 6.0),
                        ],
                        Stroke::new(1.0_f32, pal.divider),
                    );

                    let comp_label = match self.settings.quick_wheel_compress_preset {
                        0 => "PDF: Yüksek",
                        2 => "PDF: Küçük",
                        _ => "PDF: Orta",
                    };
                    painter.text(
                        comp_rect.center(),
                        Align2::CENTER_CENTER,
                        comp_label,
                        bold_font(10.0),
                        if hov_c { pal.accent_bright } else { pal.text_primary },
                    );
                    painter.line_segment(
                        [
                            Pos2::new(comp_rect.max.x + 0.5, profile_rect.min.y + 6.0),
                            Pos2::new(comp_rect.max.x + 0.5, profile_rect.max.y - 6.0),
                        ],
                        Stroke::new(1.0_f32, pal.divider),
                    );

                    let sub_label = if self.settings.quick_wheel_use_subfolder {
                        "Alt Klasör: Açık"
                    } else {
                        "Alt Klasöre Çıkar"
                    };
                    painter.text(
                        sub_rect.center(),
                        Align2::CENTER_CENTER,
                        sub_label,
                        bold_font(10.0),
                        if self.settings.quick_wheel_use_subfolder {
                            pal.accent_bright
                        } else if hov_s {
                            pal.text_primary
                        } else {
                            pal.text_muted
                        },
                    );

                    if resp.clicked() {
                        if hov_q {
                            self.cycle_jpeg_quality();
                            ctx.request_repaint();
                            return;
                        }
                        if hov_c {
                            self.cycle_compress_preset();
                            ctx.request_repaint();
                            return;
                        }
                        if hov_s {
                            self.toggle_output_subfolder();
                            ctx.request_repaint();
                            return;
                        }
                    }
                }

                // 4) Alt kapsül: AnvilPress'te Aç (PDF) + Kapat (Esc)
                let mut over_pill = false;
                if !is_converting {
                    let pill_fill = if pal.dark {
                        with_alpha(pal.card_bg, (242.0 * ease) as u8)
                    } else {
                        with_alpha(Color32::WHITE, (246.0 * ease) as u8)
                    };
                    painter.rect_filled(pill_rect, CornerRadius::same(15), pill_fill);
                    painter.rect_stroke(
                        pill_rect,
                        CornerRadius::same(15),
                        Stroke::new(1.0_f32, with_alpha(pal.border, (215.0 * ease) as u8)),
                        egui::StrokeKind::Inside,
                    );

                    if is_single_pdf {
                        let open_rect = Rect::from_min_max(
                            pill_rect.min,
                            Pos2::new(pill_rect.min.x + 132.0, pill_rect.max.y),
                        );
                        let close_rect = Rect::from_min_max(
                            Pos2::new(pill_rect.min.x + 133.0, pill_rect.min.y),
                            pill_rect.max,
                        );
                        let hov_open = pointer_pos.map(|p| open_rect.contains(p)).unwrap_or(false);
                        let hov_close =
                            pointer_pos.map(|p| close_rect.contains(p)).unwrap_or(false);
                        over_pill = hov_open || hov_close;

                        if hov_open {
                            painter.rect_filled(
                                open_rect.shrink(2.0),
                                CornerRadius::same(13),
                                pal.btn_hover_bg,
                            );
                        }
                        if hov_close {
                            painter.rect_filled(
                                close_rect.shrink(2.0),
                                CornerRadius::same(13),
                                pal.btn_hover_bg,
                            );
                        }
                        painter.text(
                            open_rect.center(),
                            Align2::CENTER_CENTER,
                            "AnvilPress'te Aç",
                            bold_font(10.5),
                            if hov_open { pal.accent_bright } else { pal.text_primary },
                        );
                        painter.line_segment(
                            [
                                Pos2::new(pill_rect.min.x + 132.5, pill_rect.min.y + 7.0),
                                Pos2::new(pill_rect.min.x + 132.5, pill_rect.max.y - 7.0),
                            ],
                            Stroke::new(1.0_f32, pal.divider),
                        );
                        painter.text(
                            close_rect.center(),
                            Align2::CENTER_CENTER,
                            "Esc • Kapat",
                            regular_font(10.5),
                            pal.text_muted,
                        );

                        if resp.clicked() {
                            if hov_open {
                                self.open_in_full_anvilpress(ctx);
                                return;
                            }
                            if hov_close {
                                self.request_close(ctx);
                                return;
                            }
                        }
                    } else {
                        let hov_close = pointer_pos.map(|p| pill_rect.contains(p)).unwrap_or(false);
                        over_pill = hov_close;
                        if hov_close {
                            painter.rect_filled(
                                pill_rect.shrink(2.0),
                                CornerRadius::same(13),
                                pal.btn_hover_bg,
                            );
                        }
                        painter.text(
                            pill_rect.center(),
                            Align2::CENTER_CENTER,
                            "Esc • Kapat",
                            regular_font(10.5),
                            if hov_close { pal.text_primary } else { pal.text_muted },
                        );
                        if resp.clicked() && hov_close {
                            self.request_close(ctx);
                            return;
                        }
                    }
                }

                // İmleç geri bildirimi (UI/UX Pro Max: cursor-pointer on clickable elements)
                if self.hover_index.is_some() || over_pill || over_profile {
                    ctx.set_cursor_icon(CursorIcon::PointingHand);
                }

                // Sağ tık: seçili dilimi sabitle / sabitini kaldır (v1.11.0)
                if !is_converting && resp.secondary_clicked() {
                    if let Some(idx) = self.hover_index {
                        if let Some(&target) = self.targets.get(idx) {
                            self.toggle_pin_target(target.kind);
                            ctx.request_repaint();
                        }
                    }
                }

                // Tıklama işleme: dilime tıklandıysa dönüştür, dışarı tıklandıysa kapat!
                if !is_converting && resp.clicked() {
                    if let Some(idx) = self.hover_index {
                        if let Some(&target) = self.targets.get(idx) {
                            self.start_conversion(ctx, target);
                        }
                    } else if !pointer_in_wheel && !over_pill && !over_profile {
                        self.request_close(ctx);
                    }
                }
            });
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_done_card(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        pal: &PressPalette,
        center: Pos2,
        target: QuickTarget,
        output_path: &Path,
        summary: &str,
        failed_count: usize,
        first_error: Option<&str>,
    ) {
        let partial = failed_count > 0;
        let accent_col = if partial { pal.warning } else { pal.success };
        let primary_btn_fill = if partial {
            Color32::from_rgb(180, 83, 9) // Amber-700 (>= 5.0:1 with white text)
        } else {
            Color32::from_rgb(21, 128, 61) // Green-700 (>= 5.1:1 with white text)
        };
        let card = Rect::from_center_size(
            center,
            Vec2::new(330.0, if partial { 196.0 } else { 178.0 }),
        );
        let painter = ui.painter();
        painter.rect_filled(card, CornerRadius::same(16), pal.card_bg);
        painter.rect_stroke(
            card,
            CornerRadius::same(16),
            Stroke::new(1.5_f32, accent_col),
            egui::StrokeKind::Inside,
        );

        let icon_c = Pos2::new(card.center().x, card.min.y + 34.0);
        painter.circle_filled(icon_c, 18.0, with_alpha(accent_col, 36));
        painter.circle_stroke(icon_c, 18.0, Stroke::new(1.8_f32, accent_col));
        if partial {
            painter.text(
                icon_c,
                Align2::CENTER_CENTER,
                "!",
                bold_font(17.0),
                accent_col,
            );
        } else {
            painter.line_segment(
                [
                    Pos2::new(icon_c.x - 6.5, icon_c.y + 0.5),
                    Pos2::new(icon_c.x - 1.5, icon_c.y + 5.5),
                ],
                Stroke::new(2.2_f32, accent_col),
            );
            painter.line_segment(
                [
                    Pos2::new(icon_c.x - 1.5, icon_c.y + 5.5),
                    Pos2::new(icon_c.x + 7.5, icon_c.y - 5.0),
                ],
                Stroke::new(2.2_f32, accent_col),
            );
        }

        let heading = if partial {
            format!("{} — Kısmi Hata ({})", target.title_tr, failed_count)
        } else {
            format!("{} — Tamamlandı", target.title_tr)
        };
        painter.text(
            Pos2::new(card.center().x, card.min.y + 68.0),
            Align2::CENTER_CENTER,
            truncate_chars(&heading, 38),
            bold_font(13.0),
            pal.text_primary,
        );
        let subtitle = if self.is_batch() || partial {
            summary.to_string()
        } else {
            output_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("cikti")
                .to_string()
        };
        painter.text(
            Pos2::new(card.center().x, card.min.y + 90.0),
            Align2::CENTER_CENTER,
            truncate_chars(&subtitle, 40),
            regular_font(11.0),
            if partial { accent_col } else { pal.text_muted },
        );
        if partial {
            if let Some(err_txt) = first_error {
                painter.text(
                    Pos2::new(card.center().x, card.min.y + 111.0),
                    Align2::CENTER_CENTER,
                    truncate_chars(err_txt, 46),
                    regular_font(9.8),
                    pal.danger,
                );
            }
        }

        let btn_area = Rect::from_min_max(
            Pos2::new(card.min.x + 16.0, card.max.y - 56.0),
            Pos2::new(card.max.x - 16.0, card.max.y - 14.0),
        );
        let mut action = 0u8;
        ui.allocate_new_ui(egui::UiBuilder::new().max_rect(btn_area), |ui| {
            ui.horizontal_centered(|ui| {
                if fluent_primary_btn(ui, primary_btn_fill, "Aç", 76.0).clicked() {
                    action = 1;
                }
                if fluent_secondary_btn(ui, pal, "Klasörde Göster", 122.0).clicked() {
                    action = 2;
                }
                if fluent_secondary_btn(ui, pal, "Kapat", 74.0).clicked() {
                    action = 3;
                }
            });
        });
        match action {
            1 => {
                win_chrome::open_file_default(output_path);
                self.request_close(ctx);
            }
            2 => {
                win_chrome::reveal_in_explorer(output_path);
                self.request_close(ctx);
            }
            3 => self.request_close(ctx),
            _ => {}
        }
    }

    fn draw_error_card(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        pal: &PressPalette,
        center: Pos2,
        message: &str,
    ) {
        let card = Rect::from_center_size(center, Vec2::new(330.0, 176.0));
        let painter = ui.painter();
        painter.rect_filled(card, CornerRadius::same(16), pal.card_bg);
        painter.rect_stroke(
            card,
            CornerRadius::same(16),
            Stroke::new(1.5_f32, pal.danger),
            egui::StrokeKind::Inside,
        );

        let icon_c = Pos2::new(card.center().x, card.min.y + 30.0);
        painter.circle_filled(icon_c, 16.0, with_alpha(pal.danger, 34));
        painter.circle_stroke(icon_c, 16.0, Stroke::new(1.6_f32, pal.danger));
        painter.text(
            icon_c,
            Align2::CENTER_CENTER,
            "!",
            bold_font(16.0),
            pal.danger,
        );

        painter.text(
            Pos2::new(card.center().x, card.min.y + 62.0),
            Align2::CENTER_CENTER,
            "Dönüştürme Başarısız",
            bold_font(13.0),
            pal.text_primary,
        );

        let msg_area = Rect::from_min_max(
            Pos2::new(card.min.x + 18.0, card.min.y + 76.0),
            Pos2::new(card.max.x - 18.0, card.max.y - 52.0),
        );
        ui.allocate_new_ui(egui::UiBuilder::new().max_rect(msg_area), |ui| {
            ui.centered_and_justified(|ui| {
                ui.label(
                    egui::RichText::new(truncate_chars(message, 120))
                        .font(regular_font(10.5))
                        .color(pal.text_muted),
                );
            });
        });

        let btn_area = Rect::from_min_max(
            Pos2::new(card.min.x + 56.0, card.max.y - 46.0),
            Pos2::new(card.max.x - 56.0, card.max.y - 12.0),
        );
        let mut go_back = false;
        let mut do_close = false;
        ui.allocate_new_ui(egui::UiBuilder::new().max_rect(btn_area), |ui| {
            ui.horizontal_centered(|ui| {
                if fluent_primary_btn(ui, pal.accent, "Çarka Dön", 104.0).clicked() {
                    go_back = true;
                }
                if fluent_secondary_btn(ui, pal, "Kapat", 96.0).clicked() {
                    do_close = true;
                }
            });
        });
        if go_back {
            self.state = WheelState::Idle;
        } else if do_close {
            self.request_close(ctx);
        }
    }

    fn draw_unsupported_card(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        pal: &PressPalette,
        center: Pos2,
        ease: f32,
    ) {
        let card = Rect::from_center_size(center, Vec2::new(330.0, 174.0));
        let painter = ui.painter();
        painter.rect_filled(
            card,
            CornerRadius::same(16),
            with_alpha(pal.card_bg, (248.0 * ease) as u8),
        );
        painter.rect_stroke(
            card,
            CornerRadius::same(16),
            Stroke::new(1.5_f32, with_alpha(pal.border, (230.0 * ease) as u8)),
            egui::StrokeKind::Inside,
        );
        let ext = self
            .primary_source()
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| format!(".{}", s.to_ascii_lowercase()))
            .unwrap_or_else(|| "(uzantısız)".to_string());
        painter.text(
            Pos2::new(card.center().x, card.min.y + 32.0),
            Align2::CENTER_CENTER,
            "AnvilPress Hızlı Dönüştürücü",
            bold_font(13.0),
            pal.accent_bright,
        );
        painter.text(
            Pos2::new(card.center().x, card.min.y + 62.0),
            Align2::CENTER_CENTER,
            format!("{} dosyası dönüştürme listesinde değil.", ext),
            bold_font(11.5),
            pal.text_primary,
        );
        painter.text(
            Pos2::new(card.center().x, card.min.y + 88.0),
            Align2::CENTER_CENTER,
            "Desteklenenler: PDF, XLSX, XLSM, CSV, DOCX,",
            regular_font(10.0),
            pal.text_muted,
        );
        painter.text(
            Pos2::new(card.center().x, card.min.y + 104.0),
            Align2::CENTER_CENTER,
            "PNG, JPG, WEBP, BMP, GIF, ICO, TXT, MD, HTML, RTF",
            regular_font(10.0),
            pal.text_muted,
        );
        let btn_area = Rect::from_min_max(
            Pos2::new(card.center().x - 52.0, card.max.y - 46.0),
            Pos2::new(card.center().x + 52.0, card.max.y - 12.0),
        );
        let mut do_close = false;
        ui.allocate_new_ui(egui::UiBuilder::new().max_rect(btn_area), |ui| {
            ui.centered_and_justified(|ui| {
                if fluent_primary_btn(ui, pal.accent, "Kapat", 96.0).clicked() {
                    do_close = true;
                }
            });
        });
        if do_close {
            self.request_close(ctx);
        }
    }
}

impl eframe::App for QuickConvertWheelApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.render_frame(ctx);
    }
}

/// İmleç vektörüne göre hangi radyal dilimin hedeflendiğini hesaplar.
pub fn hit_test_wedge(delta: Vec2, count: usize) -> Option<usize> {
    if count == 0 {
        return None;
    }
    let step = TAU / count as f32;
    let start_offset = -PI * 0.5 - step * 0.5;
    let mut ang = delta.y.atan2(delta.x) - start_offset;
    ang = ang.rem_euclid(TAU);
    let idx = (ang / step).floor() as usize;
    Some(idx.min(count - 1))
}

fn ease_out_cubic(t: f32) -> f32 {
    let u = 1.0 - t.clamp(0.0, 1.0);
    1.0 - u * u * u
}

fn with_alpha(c: Color32, a: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)
}

fn blend_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let inv = 1.0 - t;
    Color32::from_rgb(
        (a.r() as f32 * inv + b.r() as f32 * t).round() as u8,
        (a.g() as f32 * inv + b.g() as f32 * t).round() as u8,
        (a.b() as f32 * inv + b.b() as f32 * t).round() as u8,
    )
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else if max_chars <= 1 {
        "…".to_string()
    } else {
        let mut out: String = s.chars().take(max_chars - 1).collect();
        out.push('…');
        out
    }
}

/// Pürüzsüz halka dilimi (annular sector) üçgen ağı + kenar çizgisi — `multisampling: 0` altında bile jilet gibi!
fn paint_annular_sector(
    painter: &Painter,
    center: Pos2,
    r_in: f32,
    r_out: f32,
    a0: f32,
    a1: f32,
    fill: Color32,
    stroke: Stroke,
) {
    let segments = 24usize;
    let mut mesh = egui::Mesh::default();
    let mut outer_pts = Vec::with_capacity(segments + 1);
    let mut inner_pts = Vec::with_capacity(segments + 1);

    for i in 0..=segments {
        let t = i as f32 / segments as f32;
        let a = a0 + (a1 - a0) * t;
        let (sin, cos) = a.sin_cos();
        let p_in = Pos2::new(center.x + cos * r_in, center.y + sin * r_in);
        let p_out = Pos2::new(center.x + cos * r_out, center.y + sin * r_out);
        inner_pts.push(p_in);
        outer_pts.push(p_out);
        mesh.colored_vertex(p_in, fill);
        mesh.colored_vertex(p_out, fill);
    }
    for i in 0..segments {
        let base = (i * 2) as u32;
        mesh.add_triangle(base, base + 1, base + 3);
        mesh.add_triangle(base, base + 3, base + 2);
    }
    painter.add(Shape::mesh(mesh));

    if stroke.width > 0.0 {
        let mut outline = Vec::with_capacity(segments * 2 + 3);
        outline.extend_from_slice(&outer_pts);
        for p in inner_pts.iter().rev() {
            outline.push(*p);
        }
        painter.add(Shape::closed_line(outline, stroke));
    }
}

fn paint_arc_stroke(
    painter: &Painter,
    center: Pos2,
    radius: f32,
    a0: f32,
    a1: f32,
    stroke: Stroke,
) {
    let segments = 28usize;
    let mut pts = Vec::with_capacity(segments + 1);
    for i in 0..=segments {
        let t = i as f32 / segments as f32;
        let a = a0 + (a1 - a0) * t;
        let (sin, cos) = a.sin_cos();
        pts.push(Pos2::new(center.x + cos * radius, center.y + sin * radius));
    }
    painter.add(Shape::line(pts, stroke));
}

/// Emoji kullanmadan keskin vektör dosya-biçimi simgeleri çizer.
fn paint_quick_icon(painter: &Painter, rect: Rect, kind: QuickIconKind, col: Color32) {
    let s = rect.width().min(rect.height());
    let c = rect.center();
    let st = Stroke::new(1.4_f32, col);
    let thin = Stroke::new(1.25_f32, col);

    match kind {
        QuickIconKind::Docx | QuickIconKind::Pdf => {
            let page = Rect::from_center_size(c, Vec2::new(s * 0.68, s * 0.84));
            painter.rect_stroke(page, CornerRadius::same(2), st, egui::StrokeKind::Inside);
            for dy in [-0.16_f32, 0.04, 0.24] {
                let y = c.y + s * dy;
                let right = if dy > 0.2 { page.max.x - 5.5 } else { page.max.x - 3.5 };
                painter.line_segment([Pos2::new(page.min.x + 3.5, y), Pos2::new(right, y)], thin);
            }
        }
        QuickIconKind::Image => {
            let frame = Rect::from_center_size(c, Vec2::new(s * 0.86, s * 0.72));
            painter.rect_stroke(frame, CornerRadius::same(2), st, egui::StrokeKind::Inside);
            painter.circle_filled(
                Pos2::new(frame.min.x + 5.0, frame.min.y + 4.5),
                1.6,
                col,
            );
            let pts = vec![
                Pos2::new(frame.min.x + 2.0, frame.max.y - 2.0),
                Pos2::new(c.x - 1.5, c.y - 0.5),
                Pos2::new(c.x + 1.5, c.y + 2.0),
                Pos2::new(c.x + 4.5, c.y - 2.0),
                Pos2::new(frame.max.x - 2.0, frame.max.y - 2.0),
            ];
            painter.add(Shape::line(pts, thin));
        }
        QuickIconKind::Text => {
            for (dy, w) in [(-0.28_f32, 0.76_f32), (-0.08, 0.62), (0.12, 0.76), (0.30, 0.48)] {
                let y = c.y + s * dy;
                painter.line_segment(
                    [Pos2::new(c.x - s * 0.38, y), Pos2::new(c.x - s * 0.38 + s * w, y)],
                    st,
                );
            }
        }
        QuickIconKind::Compress => {
            // İki içe bakan sıkıştırma oku
            painter.line_segment(
                [Pos2::new(c.x - 7.5, c.y), Pos2::new(c.x - 2.0, c.y)],
                st,
            );
            painter.line_segment(
                [Pos2::new(c.x - 4.5, c.y - 3.0), Pos2::new(c.x - 2.0, c.y)],
                st,
            );
            painter.line_segment(
                [Pos2::new(c.x - 4.5, c.y + 3.0), Pos2::new(c.x - 2.0, c.y)],
                st,
            );
            painter.line_segment(
                [Pos2::new(c.x + 7.5, c.y), Pos2::new(c.x + 2.0, c.y)],
                st,
            );
            painter.line_segment(
                [Pos2::new(c.x + 4.5, c.y - 3.0), Pos2::new(c.x + 2.0, c.y)],
                st,
            );
            painter.line_segment(
                [Pos2::new(c.x + 4.5, c.y + 3.0), Pos2::new(c.x + 2.0, c.y)],
                st,
            );
            painter.line_segment(
                [Pos2::new(c.x, c.y - 6.0), Pos2::new(c.x, c.y + 6.0)],
                thin,
            );
        }
        QuickIconKind::Ocr => {
            // Köşe tarayıcı çerçevesi + tarama çizgisi
            let r = s * 0.38;
            let k = 4.0_f32;
            for (sx, sy) in [(-1.0_f32, -1.0_f32), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
                let corner = Pos2::new(c.x + sx * r, c.y + sy * r);
                painter.line_segment([corner, Pos2::new(corner.x - sx * k, corner.y)], st);
                painter.line_segment([corner, Pos2::new(corner.x, corner.y - sy * k)], st);
            }
            painter.line_segment(
                [Pos2::new(c.x - r + 2.0, c.y), Pos2::new(c.x + r - 2.0, c.y)],
                thin,
            );
        }
        QuickIconKind::Html => {
            // `</>` kod parantezleri
            painter.line_segment([Pos2::new(c.x - 7.0, c.y), Pos2::new(c.x - 3.5, c.y - 4.0)], st);
            painter.line_segment([Pos2::new(c.x - 7.0, c.y), Pos2::new(c.x - 3.5, c.y + 4.0)], st);
            painter.line_segment([Pos2::new(c.x + 7.0, c.y), Pos2::new(c.x + 3.5, c.y - 4.0)], st);
            painter.line_segment([Pos2::new(c.x + 7.0, c.y), Pos2::new(c.x + 3.5, c.y + 4.0)], st);
            painter.line_segment([Pos2::new(c.x + 1.5, c.y - 5.0), Pos2::new(c.x - 1.5, c.y + 5.0)], thin);
        }
        QuickIconKind::Table => {
            let tbl = Rect::from_center_size(c, Vec2::new(s * 0.84, s * 0.72));
            painter.rect_stroke(tbl, CornerRadius::same(2), st, egui::StrokeKind::Inside);
            let y1 = tbl.min.y + tbl.height() * 0.36;
            let y2 = tbl.min.y + tbl.height() * 0.68;
            painter.line_segment([Pos2::new(tbl.min.x, y1), Pos2::new(tbl.max.x, y1)], thin);
            painter.line_segment([Pos2::new(tbl.min.x, y2), Pos2::new(tbl.max.x, y2)], thin);
            let x1 = tbl.min.x + tbl.width() * 0.38;
            painter.line_segment([Pos2::new(x1, tbl.min.y), Pos2::new(x1, tbl.max.y)], thin);
        }
        QuickIconKind::Merge => {
            let back = Rect::from_center_size(
                Pos2::new(c.x - 2.5, c.y - 2.0),
                Vec2::new(s * 0.56, s * 0.66),
            );
            let front = Rect::from_center_size(
                Pos2::new(c.x + 2.5, c.y + 2.0),
                Vec2::new(s * 0.56, s * 0.66),
            );
            painter.rect_stroke(back, CornerRadius::same(2), thin, egui::StrokeKind::Inside);
            painter.rect_stroke(front, CornerRadius::same(2), st, egui::StrokeKind::Inside);
        }
    }
}

/// Hızlı dönüştürme çarkı penceresi için Windows OLE drag-drop çökmesine karşı korumalı
/// (`with_drag_and_drop(false)`) viewport yapılandırmasını üretir.
pub(crate) fn build_quick_wheel_viewport(pos: Option<[f32; 2]>) -> egui::ViewportBuilder {
    let mut vp = egui::ViewportBuilder::default()
        .with_title("AnvilPress — Hızlı Dönüştür")
        .with_inner_size([WHEEL_WIN_W, WHEEL_WIN_H])
        .with_decorations(false)
        .with_transparent(true)
        .with_always_on_top()
        .with_resizable(false)
        .with_taskbar(false)
        .with_drag_and_drop(false);
    if let Some([x, y]) = pos {
        vp = vp.with_position([x, y]);
    }
    vp
}

/// Çark penceresini imlecin tam üzerinde, ekran dışına taşmayacak şekilde başlatır.
pub fn run_quick_convert_wheel(source_paths: Vec<PathBuf>) -> eframe::Result<()> {
    let pos = win_chrome::cursor_centered_window_pos(WHEEL_WIN_W, WHEEL_WIN_H);
    let vp = build_quick_wheel_viewport(pos);

    let options = eframe::NativeOptions {
        viewport: vp,
        multisampling: 0,
        depth_buffer: 0,
        stencil_buffer: 0,
        ..Default::default()
    };

    eframe::run_native(
        "AnvilPress Quick Convert",
        options,
        Box::new(move |cc| Ok(Box::new(QuickConvertWheelApp::new(&cc.egui_ctx, source_paths)))),
    )
}
