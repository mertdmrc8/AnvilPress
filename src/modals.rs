//! AnvilPress modalları: İmza çizim tuvali, Dosya Dönüştürücü (Convert), Yazdır (`Ctrl+P`),
//! Ayarlar (5 ortak tema), Sürükle-Bırak Seçimi, Kaydetme Onayı ve PDF komut pencereleri.

use std::path::PathBuf;
use std::sync::Arc;

use egui::{Align2, Color32, CornerRadius, Frame, Margin, Pos2, Rect, Sense, Stroke, Vec2};
use image::codecs::png::PngEncoder;
use image::{ColorType, ImageEncoder};

use crate::app::{AnvilPressApp, CommandModal, PendingDirtyAction, StampStudioTab, ToolMode};
use crate::converter::ConversionKind;
use crate::pdf_engine::{
    add_stamp_png_to_library, build_kvkk_audit_report_json, build_kvkk_audit_report_txt,
    default_stamps_dir, downscale_for_gpu_preview, format_local_timestamp_tr,
    format_page_or_bates_label, format_signed_timestamp_label, load_image_from_memory_safe,
    load_stamp_png_bytes, parse_page_range, parse_page_range_ordered, remove_stamp_from_library,
    render_stamp_png, zeroize_string, CompressionPreset, FormFieldKind, PdfBookmarkItem,
    PdfEncryptionAlg, PdfSecurityConfig, StampAnchor, StampEntryKind, StampPlacement,
};
use crate::print::PrintRangeMode;
use crate::theme::{
    bold_font, fluent_primary_btn, fluent_secondary_btn, paint_badge, regular_font, PressPalette,
    ThemeMode,
};
use crate::updater::{self, CURRENT_VERSION};

/// Geri bildirim kategorileri (`FeedbackModal`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum FeedbackCategory {
    #[default]
    Bug,
    Feature,
    Performance,
    General,
}

impl FeedbackCategory {
    pub const ALL: &'static [FeedbackCategory] = &[
        Self::Bug,
        Self::Feature,
        Self::Performance,
        Self::General,
    ];

    pub fn label_tr(self) -> &'static str {
        match self {
            Self::Bug => "Hata Bildir",
            Self::Feature => "Özellik Önerisi",
            Self::Performance => "Performans / Çökme",
            Self::General => "Genel Görüş",
        }
    }

    pub fn github_label(self) -> &'static str {
        match self {
            Self::Bug => "bug",
            Self::Feature => "enhancement",
            Self::Performance => "performance",
            Self::General => "feedback",
        }
    }
}

/// Geri bildirim raporuna eklenebilen sistem ortam özeti.
#[derive(Clone, Debug, PartialEq)]
pub struct FeedbackSystemInfo {
    pub app_version: String,
    pub os_info: String,
    pub theme_label: String,
    pub ram_mb: f64,
    pub multisampling: u16,
}

pub fn percent_encode_uri(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    for &b in input.as_bytes() {
        let is_unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if is_unreserved {
            out.push(b as char);
        } else {
            out.push('%');
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
}

/// Test edilebilir saf Markdown geri bildirim raporu üretici.
pub fn build_feedback_markdown(
    category: FeedbackCategory,
    title: &str,
    description: &str,
    include_system_info: bool,
    sys: &FeedbackSystemInfo,
) -> String {
    let clean_title = if title.trim().is_empty() {
        "(Başlık belirtilmedi)"
    } else {
        title.trim()
    };
    let clean_desc = if description.trim().is_empty() {
        "(Açıklama girilmedi)"
    } else {
        description.trim()
    };
    let mut md = format!(
        "# {}\n\n- **Kategori:** {}\n\n## Açıklama\n\n{}\n",
        clean_title,
        category.label_tr(),
        clean_desc
    );
    if include_system_info {
        md.push_str(&format!(
            "\n## Sistem Bilgileri\n\n- **Uygulama:** AnvilPress v{}\n- **İşletim Sistemi:** {}\n- **Tema:** {}\n- **Bellek (RAM):** {:.1} MB\n- **GPU Örnekleme:** multisampling={}\n",
            sys.app_version,
            sys.os_info,
            sys.theme_label,
            sys.ram_mb,
            sys.multisampling
        ));
    }
    md
}

const MAX_GITHUB_ISSUE_URL_BYTES: usize = 1900;

fn truncate_to_encoded_budget(input: &str, max_encoded_bytes: usize) -> String {
    let mut out = String::new();
    let mut used = 0usize;
    for ch in input.chars() {
        let mut buf = [0u8; 4];
        let s = ch.encode_utf8(&mut buf);
        let enc_len: usize = s
            .as_bytes()
            .iter()
            .map(|&b| {
                if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                    1
                } else {
                    3
                }
            })
            .sum();
        if used + enc_len > max_encoded_bytes {
            break;
        }
        out.push(ch);
        used += enc_len;
    }
    out
}

/// GitHub Issues yeni sorun bağlantısını (URL kodlanmış title, body, labels; <= 1900 bayt) üretir.
pub fn build_github_issue_url(
    category: FeedbackCategory,
    title: &str,
    description: &str,
    include_system_info: bool,
    sys: &FeedbackSystemInfo,
) -> String {
    let raw_title = if title.trim().is_empty() {
        format!("[{}] AnvilPress Geri Bildirim", category.label_tr())
    } else {
        title.trim().to_string()
    };
    let clean_title = truncate_to_encoded_budget(&raw_title, 240);
    let body = build_feedback_markdown(category, &clean_title, description, include_system_info, sys);
    let prefix = format!(
        "https://github.com/mertdmrc8/AnvilPress/issues/new?title={}&body=",
        percent_encode_uri(&clean_title)
    );
    let suffix = format!("&labels={}", percent_encode_uri(category.github_label()));
    let body_budget = MAX_GITHUB_ISSUE_URL_BYTES.saturating_sub(prefix.len() + suffix.len());
    let enc_body_full = percent_encode_uri(&body);
    let final_enc_body = if enc_body_full.len() <= body_budget {
        enc_body_full
    } else {
        let ellipsis = "\n...(kisaltildi)";
        let ell_enc = percent_encode_uri(ellipsis);
        if body_budget > ell_enc.len() {
            let trimmed = truncate_to_encoded_budget(&body, body_budget - ell_enc.len());
            format!("{}{}", percent_encode_uri(&trimmed), ell_enc)
        } else {
            let trimmed = truncate_to_encoded_budget(&body, body_budget);
            percent_encode_uri(&trimmed)
        }
    };
    format!("{}{}{}", prefix, final_enc_body, suffix)
}

pub fn draw_all_modals(app: &mut AnvilPressApp, ctx: &egui::Context, pal: &PressPalette) {
    if app.signature_modal_open {
        draw_signature_modal(app, ctx, pal);
    }
    if app.convert_modal_open {
        draw_convert_modal(app, ctx, pal);
    }
    if app.print_state.open {
        draw_print_modal(app, ctx, pal);
    }
    if app.settings_modal_open {
        draw_settings_modal(app, ctx, pal);
    }
    if app.command_modal.is_some() {
        draw_command_modal(app, ctx, pal);
    }
    if app.viewing_note.is_some() {
        draw_note_viewer_modal(app, ctx, pal);
    }
    if app.pending_drop_prompt.is_some() {
        draw_drop_choice_modal(app, ctx, pal);
    }
    if app.confirm_close_open {
        draw_confirm_close_modal(app, ctx, pal);
    }
    if app.compare_state.open {
        draw_compare_modal(app, ctx, pal);
    }
    if app.form_fill_state.open {
        draw_form_fill_modal(app, ctx, pal);
    }
    if app.redaction_state.open {
        draw_redaction_modal(app, ctx, pal);
    }
    if app.password_prompt.open {
        draw_password_prompt_modal(app, ctx, pal);
    }
    if app.security_modal.open {
        draw_security_modal(app, ctx, pal);
    }
    if app.bookmarks_state.open {
        draw_bookmarks_modal(app, ctx, pal);
    }
    if app.feedback_state.open {
        draw_feedback_modal(app, ctx, pal);
    }
}

fn draw_drop_choice_modal(app: &mut AnvilPressApp, ctx: &egui::Context, pal: &PressPalette) {
    let Some(paths) = app.pending_drop_prompt.clone() else {
        return;
    };
    let mut open = true;
    let mut close_now = false;
    let first_name = paths
        .first()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("PDF");

    egui::Window::new("PDF Dosyası Bırakıldı")
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            ui.set_width(390.0);
            let msg = if paths.len() == 1 {
                format!("'{}' dosyasını nasıl işlemek istersiniz?", first_name)
            } else {
                format!("{} adet PDF dosyasını nasıl işlemek istersiniz?", paths.len())
            };
            ui.add(
                egui::Label::new(
                    egui::RichText::new(msg)
                        .font(regular_font(12.0))
                        .color(pal.text_primary),
                )
                .wrap(),
            );
            ui.add_space(12.0);
            ui.horizontal_wrapped(|ui| {
                if paths.len() == 1
                    && fluent_primary_btn(ui, pal.accent, "Yeni PDF Olarak Aç", 138.0).clicked()
                {
                    app.request_open_pdf_async(paths[0].clone());
                    close_now = true;
                }
                if fluent_secondary_btn(ui, pal, "Mevcut Belgeyle Birleştir", 162.0).clicked() {
                    app.request_merge_pdfs_async(paths.clone(), None);
                    close_now = true;
                }
                if fluent_secondary_btn(ui, pal, "İptal", 74.0).clicked() {
                    close_now = true;
                }
            });
        });
    if !open || close_now {
        app.pending_drop_prompt = None;
    }
}

fn draw_confirm_close_modal(app: &mut AnvilPressApp, ctx: &egui::Context, pal: &PressPalette) {
    let mut open = true;
    let mut close_now = false;
    let pending = app
        .pending_dirty_action
        .clone()
        .unwrap_or(PendingDirtyAction::CloseApp);
    let is_close = matches!(pending, PendingDirtyAction::CloseApp);
    let prompt_msg = if is_close {
        "Bu PDF belgesinde kaydedilmemiş değişiklikler var. Kapatmadan önce kaydetmek ister misiniz?"
    } else {
        "Bu PDF belgesinde kaydedilmemiş değişiklikler var. Yeni belge açmadan önce kaydetmek ister misiniz?"
    };
    let save_lbl = if is_close {
        "Kaydet ve Kapat"
    } else {
        "Kaydet ve Devam Et"
    };
    let discard_lbl = if is_close {
        "Kaydetmeden Kapat"
    } else {
        "Kaydetmeden Devam Et"
    };

    let mut run_pending = false;
    egui::Window::new("Kaydedilmemiş Değişiklikler")
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            ui.set_width(390.0);
            ui.add(
                egui::Label::new(
                    egui::RichText::new(prompt_msg)
                        .font(regular_font(12.0))
                        .color(pal.text_primary),
                )
                .wrap(),
            );
            ui.add_space(12.0);
            ui.horizontal_wrapped(|ui| {
                if fluent_primary_btn(ui, pal.accent, save_lbl, 134.0).clicked() {
                    app.save_pdf_smart();
                    if !app.ws.dirty {
                        run_pending = true;
                        close_now = true;
                    }
                }
                if fluent_secondary_btn(ui, pal, discard_lbl, 148.0).clicked() {
                    run_pending = true;
                    close_now = true;
                }
                if fluent_secondary_btn(ui, pal, "İptal", 76.0).clicked() {
                    close_now = true;
                }
            });
        });
    if !open || close_now {
        app.confirm_close_open = false;
        app.pending_dirty_action = None;
    }
    if run_pending {
        match pending {
            PendingDirtyAction::CloseApp => {
                app.allow_close_confirmed = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            PendingDirtyAction::OpenPdfPath(path) => {
                app.request_open_pdf_async_now(path);
            }
            PendingDirtyAction::OpenPdfDialog => {
                app.open_pdf_dialog_now();
            }
        }
    }
}

const OFFICE_STAMP_PRESETS: &[(&str, [u8; 3], &str)] = &[
    ("ONAYLANDI", [22, 163, 74], "Onay mührü (Yeşil)"),
    ("GİZLİ", [220, 38, 38], "Gizlilik damgası (Kırmızı)"),
    ("ASLI GİBİDİR", [29, 78, 216], "Resmi onay kaşesi (Lacivert)"),
    ("TASLAK", [180, 83, 9], "Taslak uyarısı (Kehribar)"),
];

fn draw_signature_modal(app: &mut AnvilPressApp, ctx: &egui::Context, pal: &PressPalette) {
    let mut open = true;
    let mut close_now = false;
    let mut apply_png_direct: Option<Vec<u8>> = None;
    let mut place_interactive_png: Option<(Vec<u8>, bool)> = None;
    let mut save_handwritten_to_lib = false;
    let mut import_png_to_lib = false;
    let mut delete_lib_id: Option<String> = None;

    let total_pages = app.ws.page_count().max(1);
    if app.stamp_studio.target_page >= total_pages {
        app.stamp_studio.target_page = total_pages.saturating_sub(1);
    }
    let live_ts = format_local_timestamp_tr();
    let live_ts_label = format_signed_timestamp_label(&live_ts);

    egui::Window::new("İmza & Kaşe Kitaplığı")
        .open(&mut open)
        .collapsible(false)
        .resizable(true)
        .default_size([590.0, 560.0])
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            ui.set_min_width(540.0);

            // Üst sekme çubuğu
            ui.horizontal(|ui| {
                for (tab, label) in [
                    (StampStudioTab::DrawSignature, "El Yazısı İmza"),
                    (StampStudioTab::Library, "Kitaplığım & PNG İçe Aktar"),
                    (StampStudioTab::OfficeStamps, "Hazır Ofis Kaşeleri"),
                ] {
                    let active = app.stamp_studio.tab == tab;
                    let r = ui.add(
                        egui::Button::new(
                            egui::RichText::new(label)
                                .font(if active {
                                    bold_font(11.3)
                                } else {
                                    regular_font(11.2)
                                })
                                .color(if active {
                                    Color32::WHITE
                                } else {
                                    pal.text_primary
                                }),
                        )
                        .fill(if active { pal.solid_accent_bg() } else { pal.input_bg })
                        .stroke(Stroke::new(
                            1.0_f32,
                            if active { pal.accent_bright } else { pal.border },
                        ))
                        .corner_radius(CornerRadius::same(6))
                        .min_size(Vec2::new(130.0, 28.0)),
                    );
                    if r.hovered() {
                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if r.clicked() {
                        app.stamp_studio.tab = tab;
                        app.stamp_studio.error = None;
                    }
                }
            });
            ui.add_space(8.0);

            if let Some(ref err) = app.stamp_studio.error {
                ui.label(
                    egui::RichText::new(err)
                        .font(regular_font(10.8))
                        .color(pal.danger),
                );
                ui.add_space(4.0);
            }

            let mut can_apply = false;

            match app.stamp_studio.tab {
                StampStudioTab::DrawSignature => {
                    ui.label(
                        egui::RichText::new(
                            "Fare veya kalem ile imzanızı çizin; şeffaf PNG olarak kitaplığınıza kaydedin veya doğrudan sayfaya uygulayın.",
                        )
                        .font(regular_font(11.0))
                        .color(pal.text_muted),
                    );
                    ui.add_space(6.0);

                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("Mürekkep:").font(bold_font(11.0)));
                        for (name, rgb) in [
                            ("Siyah", [15u8, 23, 42]),
                            ("Lacivert", [20, 48, 138]),
                            ("Kırmızı", [185, 28, 28]),
                        ] {
                            let selected = app.sig_color == rgb;
                            let col = Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
                            let (r, resp) =
                                ui.allocate_exact_size(Vec2::new(68.0, 24.0), Sense::click());
                            if resp.hovered() {
                                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            ui.painter().rect_filled(
                                r,
                                CornerRadius::same(6),
                                if selected {
                                    pal.btn_active_bg
                                } else {
                                    pal.input_bg
                                },
                            );
                            ui.painter().rect_stroke(
                                r,
                                CornerRadius::same(6),
                                Stroke::new(
                                    if selected { 1.5_f32 } else { 1.0_f32 },
                                    if selected {
                                        pal.accent_bright
                                    } else {
                                        pal.border
                                    },
                                ),
                                egui::StrokeKind::Inside,
                            );
                            ui.painter().circle_filled(
                                Pos2::new(r.min.x + 11.0, r.center().y),
                                4.5,
                                col,
                            );
                            ui.painter().text(
                                Pos2::new(r.min.x + 20.0, r.center().y),
                                Align2::LEFT_CENTER,
                                name,
                                regular_font(10.5),
                                pal.text_primary,
                            );
                            if resp.clicked() {
                                app.sig_color = rgb;
                            }
                        }
                        ui.add_space(8.0);
                        ui.label(egui::RichText::new("Kalınlık:").font(bold_font(11.0)));
                        ui.add(egui::Slider::new(&mut app.sig_width, 1.5..=6.0).show_value(false));
                    });
                    ui.add_space(6.0);

                    let pad_w = ui.available_width().clamp(420.0, 560.0);
                    let pad_size = Vec2::new(pad_w, 162.0);
                    let (pad_rect, pad_resp) = ui.allocate_exact_size(pad_size, Sense::drag());
                    if pad_resp.hovered() {
                        ctx.set_cursor_icon(egui::CursorIcon::Crosshair);
                    }
                    ui.painter()
                        .rect_filled(pad_rect, CornerRadius::same(8), Color32::WHITE);
                    ui.painter().rect_stroke(
                        pad_rect,
                        CornerRadius::same(8),
                        Stroke::new(1.0_f32, pal.border),
                        egui::StrokeKind::Inside,
                    );
                    let guide_y = pad_rect.max.y - 32.0;
                    ui.painter().line_segment(
                        [
                            Pos2::new(pad_rect.min.x + 24.0, guide_y),
                            Pos2::new(pad_rect.max.x - 24.0, guide_y),
                        ],
                        Stroke::new(1.0_f32, Color32::from_rgb(220, 226, 236)),
                    );

                    if pad_resp.drag_started() {
                        app.sig_strokes.push(Vec::new());
                    }
                    if pad_resp.dragged() {
                        if let Some(pos) = pad_resp.interact_pointer_pos() {
                            let nx = ((pos.x - pad_rect.min.x) / pad_rect.width()).clamp(0.0, 1.0);
                            let ny = ((pos.y - pad_rect.min.y) / pad_rect.height()).clamp(0.0, 1.0);
                            if let Some(last) = app.sig_strokes.last_mut() {
                                last.push([nx, ny]);
                            }
                        }
                    }

                    let ink_col =
                        Color32::from_rgb(app.sig_color[0], app.sig_color[1], app.sig_color[2]);
                    let stroke = Stroke::new(app.sig_width, ink_col);
                    for path in &app.sig_strokes {
                        let pts: Vec<Pos2> = path
                            .iter()
                            .map(|p| {
                                Pos2::new(
                                    pad_rect.min.x + p[0] * pad_rect.width(),
                                    pad_rect.min.y + p[1] * pad_rect.height(),
                                )
                            })
                            .collect();
                        for w in pts.windows(2) {
                            ui.painter().line_segment([w[0], w[1]], stroke);
                        }
                        if pts.len() == 1 {
                            ui.painter()
                                .circle_filled(pts[0], app.sig_width * 0.5, ink_col);
                        }
                    }

                    ui.add_space(6.0);
                    let has_ink = app.sig_strokes.iter().any(|s| !s.is_empty());
                    can_apply = has_ink;
                    ui.horizontal(|ui| {
                        if fluent_secondary_btn(ui, pal, "Temizle", 82.0).clicked() {
                            app.sig_strokes.clear();
                        }
                        ui.add_space(6.0);
                        ui.label(egui::RichText::new("Ad:").font(bold_font(10.8)));
                        ui.add(
                            egui::TextEdit::singleline(&mut app.stamp_studio.sig_name_buf)
                                .desired_width(150.0)
                                .hint_text("ör. Resmi İmzam"),
                        );
                        ui.add_enabled_ui(has_ink, |ui| {
                            if fluent_secondary_btn(ui, pal, "Kitaplığa Kaydet", 132.0).clicked() {
                                save_handwritten_to_lib = true;
                            }
                        });
                    });
                }
                StampStudioTab::Library => {
                    ui.horizontal(|ui| {
                        if fluent_primary_btn(
                            ui,
                            pal.accent,
                            "PNG İmza / Şirket Kaşesi İçe Aktar...",
                            240.0,
                        )
                        .clicked()
                        {
                            import_png_to_lib = true;
                        }
                        ui.label(
                            egui::RichText::new(format!(
                                "{} kayıtlı öğe",
                                app.stamp_studio.library.len()
                            ))
                            .font(regular_font(10.8))
                            .color(pal.text_muted),
                        );
                    });
                    ui.add_space(8.0);

                    if app.stamp_studio.library.is_empty() {
                        Frame::new()
                            .fill(pal.input_bg)
                            .stroke(Stroke::new(1.0_f32, pal.border))
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(Margin::same(14))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width() - 4.0);
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(
                                            "Henüz kayıtlı imza veya şirket kaşesi yok. El yazısı sekmesinden çizip 'Kitaplığa Kaydet' diyebilir veya şeffaf bir PNG kaşe dosyası içe aktarabilirsiniz.",
                                        )
                                        .font(regular_font(11.0))
                                        .color(pal.text_muted),
                                    )
                                    .wrap(),
                                );
                            });
                    } else {
                        let stamps_dir = default_stamps_dir();
                        let entries = app.stamp_studio.library.clone();
                        egui::ScrollArea::vertical()
                            .id_salt("ap_stamp_lib_scroll")
                            .max_height(195.0)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                for entry in &entries {
                                    let is_sel = app
                                        .stamp_studio
                                        .selected_entry_id
                                        .as_deref()
                                        == Some(entry.id.as_str());
                                    // Önizleme dokusu yükle (önbellekli)
                                    if !app.stamp_studio.thumb_cache.contains_key(&entry.id) {
                                        if let Ok(bytes) = load_stamp_png_bytes(&stamps_dir, entry) {
                                            if let Ok(img) = load_image_from_memory_safe(&bytes) {
                                                let preview = downscale_for_gpu_preview(img, 2048);
                                                let rgba = preview.to_rgba8();
                                                let (w, h) = rgba.dimensions();
                                                if w > 0 && h > 0 {
                                                    let ci = egui::ColorImage::from_rgba_unmultiplied(
                                                        [w as usize, h as usize],
                                                        &rgba,
                                                    );
                                                    let tex = ctx.load_texture(
                                                        format!("ap_st_{}", entry.id),
                                                        ci,
                                                        egui::TextureOptions::LINEAR,
                                                    );
                                                    app.stamp_studio
                                                        .thumb_cache
                                                        .insert(entry.id.clone(), tex);
                                                }
                                            }
                                        }
                                    }

                                    Frame::new()
                                        .fill(if is_sel {
                                            pal.btn_active_bg
                                        } else {
                                            pal.input_bg
                                        })
                                        .stroke(Stroke::new(
                                            if is_sel { 1.5_f32 } else { 1.0_f32 },
                                            if is_sel {
                                                pal.accent_bright
                                            } else {
                                                pal.border
                                            },
                                        ))
                                        .corner_radius(CornerRadius::same(7))
                                        .inner_margin(Margin::symmetric(10, 6))
                                        .show(ui, |ui| {
                                            ui.set_min_width(ui.available_width() - 4.0);
                                            ui.horizontal(|ui| {
                                                let (prev_r, prev_resp) = ui.allocate_exact_size(
                                                    Vec2::new(88.0, 38.0),
                                                    Sense::click(),
                                                );
                                                if prev_resp.hovered() {
                                                    ctx.set_cursor_icon(
                                                        egui::CursorIcon::PointingHand,
                                                    );
                                                }
                                                ui.painter().rect_filled(
                                                    prev_r,
                                                    CornerRadius::same(4),
                                                    Color32::WHITE,
                                                );
                                                if let Some(tex) =
                                                    app.stamp_studio.thumb_cache.get(&entry.id)
                                                {
                                                    let sz = tex.size_vec2();
                                                    let sc = ((prev_r.width() - 4.0)
                                                        / sz.x.max(1.0))
                                                    .min(
                                                        (prev_r.height() - 4.0) / sz.y.max(1.0),
                                                    );
                                                    let dr = Rect::from_center_size(
                                                        prev_r.center(),
                                                        sz * sc,
                                                    );
                                                    ui.painter().image(
                                                        tex.id(),
                                                        dr,
                                                        Rect::from_min_max(
                                                            Pos2::ZERO,
                                                            Pos2::new(1.0, 1.0),
                                                        ),
                                                        Color32::WHITE,
                                                    );
                                                }
                                                if prev_resp.clicked() {
                                                    app.stamp_studio.selected_entry_id =
                                                        Some(entry.id.clone());
                                                }

                                                ui.vertical(|ui| {
                                                    ui.label(
                                                        egui::RichText::new(&entry.name)
                                                            .font(bold_font(11.3))
                                                            .color(pal.text_primary),
                                                    );
                                                    ui.label(
                                                        egui::RichText::new(format!(
                                                            "{} • {}",
                                                            entry.kind.label_tr(),
                                                            entry.created_at
                                                        ))
                                                        .font(regular_font(9.8))
                                                        .color(pal.text_muted),
                                                    );
                                                });

                                                ui.with_layout(
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        if fluent_secondary_btn(ui, pal, "Sil", 44.0)
                                                            .clicked()
                                                        {
                                                            delete_lib_id = Some(entry.id.clone());
                                                        }
                                                        let sel_lbl =
                                                            if is_sel { "Seçili" } else { "Seç" };
                                                        if fluent_secondary_btn(
                                                            ui, pal, sel_lbl, 56.0,
                                                        )
                                                        .clicked()
                                                        {
                                                            app.stamp_studio.selected_entry_id =
                                                                Some(entry.id.clone());
                                                        }
                                                    },
                                                );
                                            });
                                        });
                                    ui.add_space(5.0);
                                }
                            });
                        can_apply = app.stamp_studio.selected_entry_id.is_some();
                    }
                }
                StampStudioTab::OfficeStamps => {
                    ui.label(
                        egui::RichText::new(
                            "Hazır vektörel ofis kaşelerinden birini seçin veya kendi özel kaşe metninizi yazın.",
                        )
                        .font(regular_font(11.0))
                        .color(pal.text_muted),
                    );
                    ui.add_space(6.0);

                    ui.horizontal_wrapped(|ui| {
                        for (idx, &(lbl, rgb, tip)) in OFFICE_STAMP_PRESETS.iter().enumerate() {
                            let active = app.stamp_studio.office_preset == idx
                                && app.stamp_studio.custom_stamp_label.trim().is_empty();
                            let col = if pal.dark {
                                Color32::from_rgb(
                                    ((rgb[0] as f32) * 0.50 + 255.0 * 0.50).round() as u8,
                                    ((rgb[1] as f32) * 0.50 + 255.0 * 0.50).round() as u8,
                                    ((rgb[2] as f32) * 0.50 + 255.0 * 0.50).round() as u8,
                                )
                            } else {
                                Color32::from_rgb(rgb[0], rgb[1], rgb[2])
                            };
                            let r = ui
                                .add(
                                    egui::Button::new(
                                        egui::RichText::new(lbl)
                                            .font(bold_font(11.5))
                                            .color(col),
                                    )
                                    .fill(if active {
                                        pal.btn_active_bg
                                    } else {
                                        pal.input_bg
                                    })
                                    .stroke(Stroke::new(
                                        if active { 2.0_f32 } else { 1.2_f32 },
                                        col,
                                    ))
                                    .corner_radius(CornerRadius::same(7))
                                    .min_size(Vec2::new(124.0, 38.0)),
                                )
                                .on_hover_text(tip);
                            if r.hovered() {
                                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            if r.clicked() {
                                app.stamp_studio.office_preset = idx;
                                app.stamp_studio.custom_stamp_label.clear();
                            }
                        }
                    });

                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("Özel kaşe metni:").font(bold_font(10.8)));
                        ui.add(
                            egui::TextEdit::singleline(&mut app.stamp_studio.custom_stamp_label)
                                .desired_width(220.0)
                                .hint_text("Boş bırakılırsa seçili kaşe kullanılır"),
                        );
                    });

                    let &(preset_lbl, preset_rgb, _) = OFFICE_STAMP_PRESETS
                        .get(app.stamp_studio.office_preset)
                        .unwrap_or(&OFFICE_STAMP_PRESETS[0]);
                    let eff_label = if app.stamp_studio.custom_stamp_label.trim().is_empty() {
                        preset_lbl
                    } else {
                        app.stamp_studio.custom_stamp_label.trim()
                    };
                    let col = Color32::from_rgb(preset_rgb[0], preset_rgb[1], preset_rgb[2]);
                    ui.add_space(6.0);
                    Frame::new()
                        .fill(Color32::WHITE)
                        .stroke(Stroke::new(2.0_f32, col))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::symmetric(16, 10))
                        .show(ui, |ui| {
                            ui.set_min_width(240.0);
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    egui::RichText::new(crate::pdf_engine::uppercase_turkish(eff_label))
                                        .font(bold_font(16.0))
                                        .color(col),
                                );
                                if app.stamp_studio.add_timestamp {
                                    ui.label(
                                        egui::RichText::new(&live_ts_label)
                                            .font(regular_font(10.2))
                                            .color(col),
                                    );
                                }
                            });
                        });
                    can_apply = true;
                }
            }

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(6.0);

            // Tarih/Saat damgası + Konum + Ölçek ayarları
            let ts_cb = ui.checkbox(
                &mut app.stamp_studio.add_timestamp,
                format!("Tarih/Saat Damgası Ekle ({})", live_ts_label),
            );
            if ts_cb.hovered() {
                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
            }

            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new("Konum:").font(bold_font(10.8)));
                let presets = [
                    StampPlacement::BottomRight,
                    StampPlacement::BottomLeft,
                    StampPlacement::BottomCenter,
                    StampPlacement::TopRight,
                    StampPlacement::Custom {
                        x: app.stamp_studio.custom_x,
                        y: app.stamp_studio.custom_y,
                    },
                ];
                for p in presets {
                    let is_active = std::mem::discriminant(&app.stamp_studio.placement)
                        == std::mem::discriminant(&p);
                    let r = ui.selectable_label(is_active, p.label_tr());
                    if r.hovered() {
                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if r.clicked() {
                        app.stamp_studio.placement = p;
                    }
                }
            });

            if matches!(app.stamp_studio.placement, StampPlacement::Custom { .. }) {
                ui.horizontal(|ui| {
                    ui.label("X (%):");
                    let mut xp = app.stamp_studio.custom_x * 100.0;
                    if ui
                        .add(egui::Slider::new(&mut xp, 2.0..=85.0).max_decimals(0))
                        .changed()
                    {
                        app.stamp_studio.custom_x = xp / 100.0;
                    }
                    ui.label("Y (%):");
                    let mut yp = app.stamp_studio.custom_y * 100.0;
                    if ui
                        .add(egui::Slider::new(&mut yp, 2.0..=88.0).max_decimals(0))
                        .changed()
                    {
                        app.stamp_studio.custom_y = yp / 100.0;
                    }
                    app.stamp_studio.placement = StampPlacement::Custom {
                        x: app.stamp_studio.custom_x,
                        y: app.stamp_studio.custom_y,
                    };
                });
            }

            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Ölçek:").font(bold_font(10.8)));
                let mut pct = app.stamp_studio.scale * 100.0;
                if ui
                    .add(
                        egui::Slider::new(&mut pct, 12.0..=55.0)
                            .suffix("%")
                            .max_decimals(0),
                    )
                    .changed()
                {
                    app.stamp_studio.scale = pct / 100.0;
                }
                ui.add_space(10.0);
                ui.label(egui::RichText::new("Sayfa:").font(bold_font(10.8)));
                let mut p1 = app.stamp_studio.target_page + 1;
                if ui
                    .add(egui::DragValue::new(&mut p1).range(1..=total_pages))
                    .changed()
                {
                    app.stamp_studio.target_page = p1.saturating_sub(1);
                }
            });

            ui.add_space(10.0);
            let doc_ready = app.ws.is_open() && can_apply;
            ui.horizontal(|ui| {
                ui.add_enabled_ui(doc_ready, |ui| {
                    if fluent_primary_btn(ui, pal.accent, "Sayfaya Uygula", 136.0).clicked() {
                        let resolved = resolve_current_stamp_png(app, &live_ts);
                        match resolved {
                            Ok(png) => apply_png_direct = Some(png),
                            Err(e) => app.stamp_studio.error = Some(e),
                        }
                    }
                    ui.add_space(4.0);
                    if fluent_secondary_btn(ui, pal, "Sürükleyerek Yerleştir", 152.0).clicked() {
                        let is_sig = app.stamp_studio.tab == StampStudioTab::DrawSignature;
                        match resolve_current_stamp_png(app, &live_ts) {
                            Ok(png) => place_interactive_png = Some((png, is_sig)),
                            Err(e) => app.stamp_studio.error = Some(e),
                        }
                    }
                });
                ui.add_space(4.0);
                if fluent_secondary_btn(ui, pal, "Kapat", 74.0).clicked() {
                    close_now = true;
                }
            });
        });

    if save_handwritten_to_lib {
        match rasterize_signature_png(&app.sig_strokes, app.sig_color, app.sig_width) {
            Ok(png) => {
                let dir = default_stamps_dir();
                match add_stamp_png_to_library(
                    &dir,
                    &app.stamp_studio.sig_name_buf,
                    StampEntryKind::HandwrittenSignature,
                    &png,
                ) {
                    Ok(entry) => {
                        app.refresh_stamp_library();
                        app.stamp_studio.selected_entry_id = Some(entry.id);
                        app.stamp_studio.error = None;
                        app.status_msg = Some((
                            format!("'{}' imza kitaplığına kaydedildi.", entry.name),
                            false,
                        ));
                    }
                    Err(e) => app.stamp_studio.error = Some(e),
                }
            }
            Err(e) => app.stamp_studio.error = Some(e),
        }
    }

    if import_png_to_lib {
        if let Some(path) = rfd::FileDialog::new()
            .set_title("PNG İmza veya Şirket Kaşesi Seçin")
            .add_filter("PNG Görseli (*.png)", &["png"])
            .pick_file()
        {
            match std::fs::read(&path) {
                Ok(bytes) => {
                    let name = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("İçe Aktarılan Kaşe");
                    let dir = default_stamps_dir();
                    match add_stamp_png_to_library(
                        &dir,
                        name,
                        StampEntryKind::ImportedImage,
                        &bytes,
                    ) {
                        Ok(entry) => {
                            app.refresh_stamp_library();
                            app.stamp_studio.selected_entry_id = Some(entry.id);
                            app.stamp_studio.error = None;
                            app.status_msg = Some((
                                format!("'{}' kitaplığa eklendi.", entry.name),
                                false,
                            ));
                        }
                        Err(e) => app.stamp_studio.error = Some(e),
                    }
                }
                Err(e) => app.stamp_studio.error = Some(format!("Dosya okunamadı: {}", e)),
            }
        }
    }

    if let Some(del_id) = delete_lib_id {
        let dir = default_stamps_dir();
        if let Err(e) = remove_stamp_from_library(&dir, &del_id) {
            app.stamp_studio.error = Some(e);
        } else {
            if app.stamp_studio.selected_entry_id.as_deref() == Some(del_id.as_str()) {
                app.stamp_studio.selected_entry_id = None;
            }
            app.refresh_stamp_library();
        }
    }

    if let Some(png) = apply_png_direct {
        // Ofis Kaşeleri sekmesinde tarih/saat zaten kaşe PNG'sinin içine işlendi; ikinci kez altına yazdırma!
        let ts_opt = if app.stamp_studio.add_timestamp
            && app.stamp_studio.tab != StampStudioTab::OfficeStamps
        {
            Some(live_ts_label.as_str())
        } else {
            None
        };
        let target_page = app.stamp_studio.target_page;
        let placement = app.stamp_studio.placement;
        let scale = app.stamp_studio.scale;
        match app.apply_stamp_png_to_page(target_page, &png, placement, scale, ts_opt) {
            Ok(()) => close_now = true,
            Err(e) => app.stamp_studio.error = Some(e),
        }
    } else if let Some((png, is_sig)) = place_interactive_png {
        app.set_pending_image_bytes(ctx, png, is_sig, [0.58, 0.74, 0.88, 0.86]);
        app.status_msg = Some((
            "İmza/kaşe hazır — sayfada sürükleyip boyutlandırın, yerleştirmek için Enter'a basın."
                .into(),
            false,
        ));
        close_now = true;
    }

    if !open || close_now {
        app.signature_modal_open = false;
    }
}

fn resolve_current_stamp_png(app: &AnvilPressApp, live_ts: &str) -> Result<Vec<u8>, String> {
    match app.stamp_studio.tab {
        StampStudioTab::DrawSignature => {
            rasterize_signature_png(&app.sig_strokes, app.sig_color, app.sig_width)
        }
        StampStudioTab::Library => {
            let sel_id = app
                .stamp_studio
                .selected_entry_id
                .as_deref()
                .ok_or_else(|| "Lütfen kitaplıktan bir imza veya kaşe seçin.".to_string())?;
            let entry = app
                .stamp_studio
                .library
                .iter()
                .find(|e| e.id == sel_id)
                .ok_or_else(|| "Seçili kitaplık öğesi bulunamadı.".to_string())?;
            load_stamp_png_bytes(&default_stamps_dir(), entry)
        }
        StampStudioTab::OfficeStamps => {
            let &(preset_lbl, preset_rgb, _) = OFFICE_STAMP_PRESETS
                .get(app.stamp_studio.office_preset)
                .unwrap_or(&OFFICE_STAMP_PRESETS[0]);
            let eff_label = if app.stamp_studio.custom_stamp_label.trim().is_empty() {
                preset_lbl
            } else {
                app.stamp_studio.custom_stamp_label.trim()
            };
            let sub = if app.stamp_studio.add_timestamp {
                live_ts
            } else {
                ""
            };
            render_stamp_png(eff_label, preset_rgb, sub)
        }
    }
}

pub fn rasterize_signature_png(
    strokes: &[Vec<[f32; 2]>],
    rgb: [u8; 3],
    thickness: f32,
) -> Result<Vec<u8>, String> {
    let w: usize = 600;
    let h: usize = 210;
    let mut rgba = vec![0u8; w * h * 4];
    let radius = (thickness * 1.4).clamp(1.5, 9.0);
    let r_i = radius.ceil() as i32;

    let mut plot = |cx: f32, cy: f32| {
        let ix = cx.round() as i32;
        let iy = cy.round() as i32;
        for dy in -r_i..=r_i {
            for dx in -r_i..=r_i {
                let d = ((dx * dx + dy * dy) as f32).sqrt();
                if d <= radius {
                    let px = ix + dx;
                    let py = iy + dy;
                    if px >= 0 && py >= 0 && (px as usize) < w && (py as usize) < h {
                        let alpha = ((radius - d + 0.7).clamp(0.0, 1.0) * 255.0) as u8;
                        let off = ((py as usize) * w + (px as usize)) * 4;
                        if alpha > rgba[off + 3] {
                            rgba[off] = rgb[0];
                            rgba[off + 1] = rgb[1];
                            rgba[off + 2] = rgb[2];
                            rgba[off + 3] = alpha;
                        }
                    }
                }
            }
        }
    };

    for stroke in strokes {
        for pair in stroke.windows(2) {
            let x0 = pair[0][0] * (w as f32 - 1.0);
            let y0 = pair[0][1] * (h as f32 - 1.0);
            let x1 = pair[1][0] * (w as f32 - 1.0);
            let y1 = pair[1][1] * (h as f32 - 1.0);
            let steps = ((x1 - x0).hypot(y1 - y0).ceil() as usize).max(1);
            for s in 0..=steps {
                let t = s as f32 / steps as f32;
                plot(x0 + (x1 - x0) * t, y0 + (y1 - y0) * t);
            }
        }
        if stroke.len() == 1 {
            plot(stroke[0][0] * (w as f32 - 1.0), stroke[0][1] * (h as f32 - 1.0));
        }
    }

    let mut out = Vec::new();
    let enc = PngEncoder::new(&mut out);
    enc.write_image(&rgba, w as u32, h as u32, ColorType::Rgba8.into())
        .map_err(|e| format!("İmza PNG kodlanamadı: {}", e))?;
    Ok(out)
}

fn draw_convert_modal(app: &mut AnvilPressApp, ctx: &egui::Context, pal: &PressPalette) {
    let mut open = true;
    let mut close_now = false;
    let busy = app.busy_label.is_some();

    egui::Window::new("Dosya Dönüştür (Convert)")
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            ui.set_width(440.0);
            ui.label(
                egui::RichText::new("Tüm dönüşümler arka planda ve cihazınızda tamamen yerel olarak yapılır.")
                    .font(regular_font(11.2))
                    .color(pal.text_muted),
            );
            ui.add_space(8.0);

            ui.label(egui::RichText::new("Dönüştürme Türü").font(bold_font(11.5)));
            ui.add_space(4.0);
            for &kind in ConversionKind::ALL {
                let sel = app.convert_kind == kind;
                let r = ui.selectable_label(sel, kind.label_tr());
                if r.hovered() {
                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                if r.clicked() {
                    app.convert_kind = kind;
                }
            }

            ui.add_space(10.0);
            if app.convert_kind.uses_open_pdf() {
                let hint = if app.ws.is_open() {
                    format!(
                        "Açık PDF ({} sayfa) arka planda dönüştürülecek.",
                        app.ws.page_count()
                    )
                } else {
                    "Açık PDF yok — dönüştür düğmesine basınca kaynak PDF seçeceksiniz.".to_string()
                };
                ui.label(egui::RichText::new(hint).font(regular_font(11.0)).color(pal.text_muted));
            } else {
                ui.label(
                    egui::RichText::new("Bir veya birden fazla PNG/JPEG seçerek çok sayfalı PDF oluşturun.")
                        .font(regular_font(11.0))
                        .color(pal.text_muted),
                );
            }

            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if fluent_secondary_btn(ui, pal, "Kapat", 88.0).clicked() {
                    close_now = true;
                }
                ui.add_space(8.0);
                ui.add_enabled_ui(!busy, |ui| {
                    if fluent_primary_btn(ui, pal.accent, "Dönüştür ve Kaydet...", 168.0).clicked() {
                        let ext = app.convert_kind.output_ext();
                        let default_name = format!("AnvilPress_Cikti.{}", ext);
                        let kind = app.convert_kind;
                        if kind == ConversionKind::ImagesToPdf {
                            if let Some(imgs) = rfd::FileDialog::new()
                                .set_title("PDF'e Dönüştürülecek Görselleri Seçin")
                                .add_filter("Görseller", &["png", "jpg", "jpeg"])
                                .pick_files()
                            {
                                if let Some(out) = rfd::FileDialog::new()
                                    .set_title("PDF Olarak Kaydet")
                                    .set_file_name(&default_name)
                                    .add_filter("PDF", &["pdf"])
                                    .save_file()
                                {
                                    app.request_convert_async(kind, None, 0, imgs, out);
                                    close_now = true;
                                }
                            }
                        } else {
                            let source_bytes_opt: Option<(Arc<Vec<u8>>, usize, Vec<PathBuf>)> =
                                if let Some(ref b) = app.ws.bytes {
                                    Some((Arc::clone(b), app.ws.page_count(), Vec::new()))
                                } else if let Some(src) = rfd::FileDialog::new()
                                    .set_title("Kaynak PDF Seçin")
                                    .add_filter("PDF", &["pdf"])
                                    .pick_file()
                                {
                                    Some((Arc::new(Vec::new()), 0, vec![src]))
                                } else {
                                    None
                                };
                            if let Some((b, pc, srcs)) = source_bytes_opt {
                                if let Some(out) = rfd::FileDialog::new()
                                    .set_title("Dönüştürülen Dosyayı Kaydet")
                                    .set_file_name(&default_name)
                                    .add_filter(ext.to_uppercase(), &[ext])
                                    .save_file()
                                {
                                    let opt_b = if b.is_empty() { None } else { Some(b) };
                                    app.request_convert_async(kind, opt_b, pc, srcs, out);
                                    close_now = true;
                                }
                            }
                        }
                    }
                });
            });
        });
    if !open || close_now {
        app.convert_modal_open = false;
    }
}

fn draw_print_modal(app: &mut AnvilPressApp, ctx: &egui::Context, pal: &PressPalette) {
    app.print_state.poll_printers();
    let mut open = true;
    let mut close_now = false;
    let total = app.ws.page_count();
    let resolved = app.print_state.resolved_pages(total, app.current_page);

    egui::Window::new("Yazdır — AnvilPress (Ctrl+P)")
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            ui.set_width(740.0);
            ui.horizontal_top(|ui| {
                ui.vertical(|ui| {
                    ui.set_width(290.0);
                    ui.label(
                        egui::RichText::new("Yazıcı ve Kopya")
                            .font(bold_font(12.5))
                            .color(pal.accent_bright),
                    );
                    ui.add_space(6.0);
                    egui::ComboBox::from_id_salt("press_printer_combo")
                        .width(276.0)
                        .selected_text(&app.print_state.selected_printer)
                        .show_ui(ui, |ui| {
                            for p in &app.print_state.printers {
                                ui.selectable_value(
                                    &mut app.print_state.selected_printer,
                                    p.clone(),
                                    p,
                                );
                            }
                        });
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.label("Kopya Sayısı:");
                        ui.add(egui::DragValue::new(&mut app.print_state.copies).range(1..=20));
                    });

                    ui.add_space(12.0);
                    ui.separator();
                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new("Sayfa Aralığı")
                            .font(bold_font(12.5))
                            .color(pal.accent_bright),
                    );
                    ui.add_space(4.0);
                    ui.radio_value(
                        &mut app.print_state.range_mode,
                        PrintRangeMode::All,
                        format!("Tüm Sayfalar (1–{})", total.max(1)),
                    );
                    ui.radio_value(
                        &mut app.print_state.range_mode,
                        PrintRangeMode::Current,
                        format!("Geçerli Sayfa ({})", app.current_page + 1),
                    );
                    ui.radio_value(
                        &mut app.print_state.range_mode,
                        PrintRangeMode::Custom,
                        "Özel Aralık (ör. 1-3, 5)",
                    );
                    if app.print_state.range_mode == PrintRangeMode::Custom {
                        ui.add(
                            egui::TextEdit::singleline(&mut app.print_state.custom_range)
                                .desired_width(260.0)
                                .hint_text("1-3, 5"),
                        );
                    }

                    ui.add_space(10.0);
                    match &resolved {
                        Ok(list) => {
                            ui.label(
                                egui::RichText::new(format!("Seçili: {} sayfa yazdırılacak", list.len()))
                                    .font(regular_font(11.0))
                                    .color(pal.text_muted),
                            );
                        }
                        Err(err) => {
                            ui.label(
                                egui::RichText::new(err)
                                    .font(regular_font(11.0))
                                    .color(pal.danger),
                            );
                        }
                    }

                    ui.add_space(16.0);
                    ui.horizontal(|ui| {
                        let ok_pages = resolved.as_ref().ok().cloned();
                        let can_print = ok_pages.is_some() && !app.print_state.printing && app.ws.bytes.is_some();
                        ui.add_enabled_ui(can_print, |ui| {
                            let lbl = if app.print_state.printing {
                                "Yazdırılıyor..."
                            } else {
                                "Yazdır"
                            };
                            if fluent_primary_btn(ui, pal.accent, lbl, 114.0).clicked() {
                                if let (Some(pages), Some(data)) = (ok_pages, app.ws.bytes.as_ref()) {
                                    app.print_state
                                        .start_print_job_async(Arc::clone(data), pages, ctx);
                                }
                            }
                        });
                        if fluent_secondary_btn(ui, pal, "Kapat", 82.0).clicked() {
                            close_now = true;
                        }
                    });
                    if let Some(ref st) = app.print_state.status_msg {
                        ui.add_space(6.0);
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(st)
                                    .color(pal.danger)
                                    .font(regular_font(10.8)),
                            )
                            .wrap(),
                        );
                    }
                });

                ui.add_space(12.0);
                Frame::new()
                    .fill(pal.canvas_bg)
                    .stroke(Stroke::new(1.0_f32, pal.border))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(400.0);
                        ui.set_height(430.0);
                        let pages_list = resolved.unwrap_or_else(|_| vec![app.current_page]);
                        if app.print_state.preview_page_pos >= pages_list.len() {
                            app.print_state.preview_page_pos = pages_list.len().saturating_sub(1);
                        }
                        let preview_idx = pages_list
                            .get(app.print_state.preview_page_pos)
                            .copied()
                            .unwrap_or(0);

                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new("Baskı Önizleme")
                                    .font(bold_font(12.0))
                                    .color(pal.text_primary),
                            );
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui
                                    .small_button("›")
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text("Sonraki sayfa")
                                    .clicked()
                                    && app.print_state.preview_page_pos + 1 < pages_list.len()
                                {
                                    app.print_state.preview_page_pos += 1;
                                }
                                ui.label(format!(
                                    "Sayfa {} ({}/{})",
                                    preview_idx + 1,
                                    app.print_state.preview_page_pos + 1,
                                    pages_list.len()
                                ));
                                if ui
                                    .small_button("‹")
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text("Önceki sayfa")
                                    .clicked()
                                    && app.print_state.preview_page_pos > 0
                                {
                                    app.print_state.preview_page_pos -= 1;
                                }
                            });
                        });
                        ui.add_space(8.0);

                        let (avail_r, _) =
                            ui.allocate_exact_size(Vec2::new(376.0, 382.0), Sense::hover());
                        if let Some(tex) = app.get_or_request_page_texture(preview_idx, 900) {
                            let sz = tex.size_vec2();
                            let scale = (avail_r.width() / sz.x.max(1.0))
                                .min(avail_r.height() / sz.y.max(1.0));
                            let draw_sz = sz * scale;
                            let draw_r = Rect::from_center_size(avail_r.center(), draw_sz);
                            ui.painter().image(
                                tex.id(),
                                draw_r,
                                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                Color32::WHITE,
                            );
                            ui.painter().rect_stroke(
                                draw_r,
                                0.0,
                                Stroke::new(1.0_f32, pal.border),
                                egui::StrokeKind::Inside,
                            );
                        } else {
                            ui.painter().text(
                                avail_r.center(),
                                Align2::CENTER_CENTER,
                                "Önizleme hazırlanıyor...",
                                regular_font(11.5),
                                pal.text_muted,
                            );
                        }
                    });
            });
        });
    if !open || close_now {
        app.print_state.open = false;
    }
}

fn draw_settings_modal(app: &mut AnvilPressApp, ctx: &egui::Context, pal: &PressPalette) {
    let mut open = true;
    egui::Window::new("Ayarlar — AnvilPress")
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            ui.set_width(470.0);
            egui::ScrollArea::vertical()
                .id_salt("ap_settings_scroll")
                .max_height((ctx.screen_rect().height() - 92.0).max(280.0))
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.label(
                        egui::RichText::new("Arayüz Teması — Obsidian Bento Studio (5 tema)")
                            .font(bold_font(12.5))
                            .color(pal.text_primary),
                    );
                    ui.add_space(6.0);
                    let card_w = (ui.available_width() - 4.0).clamp(320.0, 452.0);
                    for &mode in ThemeMode::ALL {
                        let sel = app.settings.theme == mode;
                        let (rect, resp) =
                            ui.allocate_exact_size(Vec2::new(card_w, 44.0), Sense::click());
                        if resp.hovered() {
                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        let prev = PressPalette::for_mode(mode);
                        ui.painter().rect_filled(
                            rect,
                            CornerRadius::same(8),
                            if sel {
                                pal.active_pill_fill()
                            } else if resp.hovered() {
                                pal.btn_hover_bg
                            } else {
                                pal.input_bg
                            },
                        );
                        ui.painter().rect_stroke(
                            rect,
                            CornerRadius::same(8),
                            Stroke::new(
                                if sel { 1.5_f32 } else { 1.0_f32 },
                                if sel { pal.accent } else { pal.border },
                            ),
                            egui::StrokeKind::Inside,
                        );
                        let sw = Rect::from_min_size(
                            Pos2::new(rect.min.x + 10.0, rect.center().y - 12.0),
                            Vec2::new(36.0, 24.0),
                        );
                        ui.painter().rect_filled(sw, CornerRadius::same(5), prev.canvas_bg);
                        ui.painter().rect_filled(
                            Rect::from_min_size(sw.min, Vec2::new(36.0, 7.0)),
                            CornerRadius::same(3),
                            prev.title_bg,
                        );
                        ui.painter().rect_filled(
                            Rect::from_min_size(
                                Pos2::new(sw.min.x + 4.0, sw.min.y + 10.0),
                                Vec2::new(17.0, 10.0),
                            ),
                            CornerRadius::same(2),
                            prev.card_bg,
                        );
                        ui.painter().circle_filled(
                            Pos2::new(sw.max.x - 6.0, sw.max.y - 6.0),
                            3.2,
                            prev.accent,
                        );
                        ui.painter().rect_stroke(
                            sw,
                            CornerRadius::same(5),
                            Stroke::new(1.0_f32, prev.border),
                            egui::StrokeKind::Inside,
                        );
                        ui.painter().text(
                            Pos2::new(sw.max.x + 10.0, rect.min.y + 15.0),
                            Align2::LEFT_CENTER,
                            mode.label_tr(),
                            bold_font(11.5),
                            if sel { pal.accent_bright } else { pal.text_primary },
                        );
                        ui.painter().text(
                            Pos2::new(sw.max.x + 10.0, rect.min.y + 30.0),
                            Align2::LEFT_CENTER,
                            mode.desc_tr(),
                            regular_font(10.0),
                            pal.text_muted,
                        );
                        if resp.clicked() {
                            app.set_theme(ctx, mode);
                        }
                        ui.add_space(4.0);
                    }

                    ui.add_space(8.0);
                    let cb = ui.checkbox(
                        &mut app.settings.auto_check_updates,
                        "Başlangıçta GitHub Releases güncellemelerini otomatik denetle",
                    );
                    if cb.changed() {
                        app.settings.save();
                    }

                    ui.add_space(6.0);
                    let mut ctx_menu_on = crate::win_chrome::is_desktop_context_menu_registered();
                    let cb_ctx = ui.checkbox(
                        &mut ctx_menu_on,
                        "Masaüstü sağ tık menüsünde \"AnvilPress ile Dönüştür\" çarkını göster",
                    );
                    if cb_ctx.changed() {
                        let res = if ctx_menu_on {
                            crate::win_chrome::register_desktop_context_menu()
                        } else {
                            crate::win_chrome::unregister_desktop_context_menu()
                        };
                        match res {
                            Ok(()) => {
                                app.status_msg = Some((
                                    if ctx_menu_on {
                                        "Sağ tık 'AnvilPress ile Dönüştür' menüsü etkinleştirildi.".into()
                                    } else {
                                        "Sağ tık 'AnvilPress ile Dönüştür' menüsü kaldırıldı.".into()
                                    },
                                    false,
                                ));
                            }
                            Err(err) => {
                                app.status_msg = Some((err, true));
                            }
                        }
                    }

                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        let mut classic_on = crate::win_chrome::is_win11_classic_context_menu_enabled();
                        let cb_w11 = ui
                            .checkbox(
                                &mut classic_on,
                                "Windows 11'de ana sağ tık menüsünde doğrudan göster",
                            )
                            .on_hover_text(
                                "Windows 11 masaüstü uygulamalarını varsayılan olarak 'Daha fazla seçenek göster' altına koyar. \
                                 Bunu açtığınızda 'AnvilPress ile Dönüştür' ilk sağ tıkta doğrudan görünür.",
                            );
                        if cb_w11.changed() {
                            match crate::win_chrome::set_win11_classic_context_menu(classic_on) {
                                Ok(()) => {
                                    crate::win_chrome::restart_explorer_shell();
                                    app.status_msg = Some((
                                        if classic_on {
                                            "Windows 11 ana sağ tık menüsü etkinleştirildi (Explorer yenilendi).".into()
                                        } else {
                                            "Windows 11 varsayılan sağ tık menüsüne dönüldü (Explorer yenilendi).".into()
                                        },
                                        false,
                                    ));
                                }
                                Err(err) => {
                                    app.status_msg = Some((err, true));
                                }
                            }
                        }
                    });

                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new("Varsayılan PDF Programı")
                            .font(bold_font(12.2))
                            .color(pal.text_primary),
                    );
                    ui.add_space(4.0);
                    Frame::new()
                        .fill(pal.input_bg)
                        .stroke(Stroke::new(1.0_f32, pal.border))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width() - 4.0);
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(
                                        "AnvilPress'i kullanıcı hesabınız için (.pdf) kayıtlı uygulamalar listesine ekler ve Windows Varsayılan Uygulamalar ekranını açar.",
                                    )
                                    .font(regular_font(10.5))
                                    .color(pal.text_muted),
                                )
                                .wrap(),
                            );
                            ui.add_space(6.0);
                            if fluent_primary_btn(
                                ui,
                                pal.accent,
                                "AnvilPress'i Varsayılan PDF Görüntüleyici Yap",
                                286.0,
                            )
                            .clicked()
                            {
                                match crate::settings::register_as_default_pdf_app() {
                                    Ok(()) => {
                                        let msg = "AnvilPress kaydedildi — açılan Windows Varsayılan Uygulamalar penceresinde .pdf için AnvilPress'i seçin.".to_string();
                                        app.default_app_status = Some((msg.clone(), false));
                                        app.status_msg = Some((msg, false));
                                    }
                                    Err(err) => {
                                        app.default_app_status = Some((err.clone(), true));
                                        app.status_msg = Some((err, true));
                                    }
                                }
                            }
                            if let Some((ref msg, is_err)) = app.default_app_status {
                                ui.add_space(5.0);
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(msg)
                                            .font(regular_font(10.3))
                                            .color(if is_err { pal.danger } else { pal.success }),
                                    )
                                    .wrap(),
                                );
                            }
                        });

                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            egui::RichText::new(format!("AnvilPress v{}", CURRENT_VERSION))
                                .font(bold_font(12.0))
                                .color(pal.accent_bright),
                        );
                        ui.add_space(6.0);
                        if fluent_secondary_btn(ui, pal, "Güncellemeleri Denetle", 148.0).clicked() {
                            app.trigger_update_check(ctx);
                        }
                        if fluent_secondary_btn(ui, pal, "Sorun Bildir", 96.0).clicked() {
                            app.open_feedback_modal();
                        }
                        if let Some(ref rel) = app.available_update.clone() {
                            if let Some(ref dl) = rel.download_url {
                                if fluent_primary_btn(
                                    ui,
                                    pal.accent,
                                    &format!("v{} Güncelle", rel.version),
                                    116.0,
                                )
                                .clicked()
                                {
                                    updater::download_and_install_async(
                                        dl.clone(),
                                        app.update_tx.clone(),
                                        ctx.clone(),
                                    );
                                    app.status_msg = Some(("Güncelleme indiriliyor...".into(), false));
                                }
                            }
                        }
                    });
                });
        });
    if !open {
        app.settings_modal_open = false;
    }
}

fn draw_command_modal(app: &mut AnvilPressApp, ctx: &egui::Context, pal: &PressPalette) {
    let Some(mut modal) = app.command_modal.take() else {
        return;
    };
    let mut keep_open = true;
    let mut close_now = false;
    let total = app.ws.page_count();
    let busy = app.busy_label.is_some();

    let title = match &modal {
        CommandModal::Rotate { .. } => "Sayfa Döndür",
        CommandModal::Extract { .. } => "Sayfaları Çıkar (.pdf)",
        CommandModal::Split { .. } => "PDF Böl (2 Ayrı PDF)",
        CommandModal::Compress { .. } => "PDF Sıkıştır",
        CommandModal::Ocr { .. } => "Türkçe / İngilizce OCR",
        CommandModal::TextBox { fill_white, .. } => {
            if *fill_white {
                "Yazıyı Düzenle"
            } else {
                "Metin Kutusu Ekle"
            }
        }
        CommandModal::StickyNote { .. } => "Sayfa Notu Ekle",
        CommandModal::EditImage { .. } => "Görseli Düzenle",
        CommandModal::Watermark { .. } => "Filigran & Başlık",
        CommandModal::PageNumbers { .. } => "Sayfa / Bates Numaralandırma",
        CommandModal::DocProperties { .. } => "Belge Özellikleri & Gizlilik Denetçisi",
        CommandModal::PageTextViewer { .. } => "Sayfa Metni",
    };

    let modal_width = match &modal {
        CommandModal::Watermark { .. } => 530.0,
        CommandModal::PageNumbers { .. } => 520.0,
        CommandModal::DocProperties { .. } => 496.0,
        CommandModal::Extract { .. } => 456.0,
        _ => 390.0,
    };

    egui::Window::new(title)
        .open(&mut keep_open)
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            ui.set_width(modal_width);
            match &mut modal {
                CommandModal::Rotate { range, angle } => {
                    ui.label("Sayfa aralığı (boş bırakılırsa geçerli sayfa):");
                    ui.text_edit_singleline(range);
                    let valid_range = if range.trim().is_empty() {
                        Ok(vec![app.current_page])
                    } else {
                        parse_page_range(range, total)
                    };
                    if valid_range.is_ok() {
                        app.modal_error = None;
                    }
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.radio_value(angle, 90, "90° Saat Yönü");
                        ui.radio_value(angle, -90, "90° Ters");
                        ui.radio_value(angle, 180, "180°");
                    });
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if fluent_secondary_btn(ui, pal, "İptal", 80.0).clicked() {
                            close_now = true;
                        }
                        if fluent_primary_btn(ui, pal.accent, "Döndür", 96.0).clicked() {
                            let keep_page = app.current_page;
                            app.ws.selected_page = keep_page;
                            match valid_range.and_then(|p| app.ws.rotate_pages(&p, *angle)) {
                                Ok(()) => {
                                    app.clear_pending_redaction_state();
                                    app.invalidate_textures();
                                    app.lock_page_view(keep_page);
                                    app.modal_error = None;
                                    app.status_msg = Some(("Sayfalar döndürüldü.".into(), false));
                                    close_now = true;
                                }
                                Err(e) => app.modal_error = Some(e),
                            }
                        }
                    });
                }
                CommandModal::Extract {
                    range,
                    preserve_order,
                    deduplicate,
                    copy_bookmarks,
                    last_saved_path,
                    last_saved_count,
                } => {
                    ui.label(format!("Çıkarılacak sayfa aralığı (1–{}):", total));
                    let resp = ui.add(
                        egui::TextEdit::singleline(range)
                            .desired_width(ui.available_width())
                            .hint_text("ör. 28-29, 1, 24, 28"),
                    );
                    if resp.changed() {
                        *last_saved_path = None;
                    }
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        let c1 = ui.checkbox(preserve_order, "Yazdığım sırayı koru");
                        if c1.hovered() {
                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        let c2 = ui.checkbox(deduplicate, "Tekrarları kaldır");
                        if c2.hovered() {
                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        let c3 = ui.checkbox(copy_bookmarks, "İlgili yer imlerini taşı");
                        if c3.hovered() {
                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                    });
                    ui.add_space(6.0);

                    let parsed =
                        parse_page_range_ordered(range, total, *preserve_order, *deduplicate);
                    match &parsed {
                        Ok(pages) => {
                            // Girdi geçerli hale geldiğinde eski doğrulama hatasını anında temizle!
                            app.modal_error = None;
                            let preview_list = if pages.len() <= 16 {
                                pages
                                    .iter()
                                    .map(|&p| (p + 1).to_string())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            } else {
                                let head = pages[..12]
                                    .iter()
                                    .map(|&p| (p + 1).to_string())
                                    .collect::<Vec<_>>()
                                    .join(", ");
                                let tail = pages[pages.len() - 3..]
                                    .iter()
                                    .map(|&p| (p + 1).to_string())
                                    .collect::<Vec<_>>()
                                    .join(", ");
                                format!("{}, …, {}", head, tail)
                            };
                            Frame::new()
                                .fill(pal.card_bg)
                                .stroke(Stroke::new(1.0_f32, pal.border))
                                .corner_radius(CornerRadius::same(6))
                                .inner_margin(Margin::symmetric(8, 6))
                                .show(ui, |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(format!(
                                                "Çıktı: {} sayfa → {}",
                                                pages.len(),
                                                preview_list
                                            ))
                                            .font(bold_font(11.0))
                                            .color(pal.accent_bright),
                                        )
                                        .wrap(),
                                    );
                                });
                        }
                        Err(err) => {
                            app.modal_error = Some(err.clone());
                        }
                    }

                    if let Some(saved_path) = last_saved_path.clone() {
                        ui.add_space(8.0);
                        Frame::new()
                            .fill(pal.btn_active_bg)
                            .stroke(Stroke::new(1.0_f32, pal.accent_bright))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(Margin::symmetric(8, 6))
                            .show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    let fname = saved_path
                                        .file_name()
                                        .and_then(|s| s.to_str())
                                        .unwrap_or("PDF");
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "{} sayfa kaydedildi: {}",
                                            *last_saved_count, fname
                                        ))
                                        .font(regular_font(10.8))
                                        .color(pal.text_primary),
                                    );
                                    if fluent_primary_btn(
                                        ui,
                                        pal.accent,
                                        "Çıkarılan PDF'i Aç",
                                        146.0,
                                    )
                                    .clicked()
                                    {
                                        app.request_open_pdf_async(saved_path);
                                        close_now = true;
                                    }
                                });
                            });
                    }

                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if fluent_secondary_btn(ui, pal, "Kapat", 80.0).clicked() {
                            close_now = true;
                        }
                        ui.add_enabled_ui(!busy && parsed.is_ok(), |ui| {
                            if fluent_primary_btn(ui, pal.accent, "PDF Olarak Kaydet...", 156.0)
                                .clicked()
                            {
                                if let Ok(pages) = parsed {
                                    let mut dlg = rfd::FileDialog::new()
                                        .set_title("Çıkarılan Sayfaları Kaydet")
                                        .set_file_name("Cikarilan_Sayfalar.pdf")
                                        .add_filter("PDF", &["pdf"]);
                                    if let Some(dir) =
                                        app.ws.source_path.as_ref().and_then(|p| p.parent())
                                    {
                                        dlg = dlg.set_directory(dir);
                                    }
                                    if let Some(dst) = dlg.save_file() {
                                        app.request_extract_pages_async(
                                            pages,
                                            *copy_bookmarks,
                                            dst,
                                        );
                                        app.modal_error = None;
                                    }
                                }
                            }
                        });
                    });
                }
                CommandModal::Split { split_from_page } => {
                    if total < 2 {
                        ui.label(
                            egui::RichText::new(
                                "Bu PDF tek sayfalı olduğu için ikiye bölünemez (en az 2 sayfa gerekli).",
                            )
                            .font(regular_font(11.5))
                            .color(pal.danger),
                        );
                        ui.add_space(10.0);
                        if fluent_secondary_btn(ui, pal, "Kapat", 80.0).clicked() {
                            close_now = true;
                        }
                    } else {
                        *split_from_page = (*split_from_page).clamp(2, total);
                        ui.label(
                            egui::RichText::new("Hangi sayfadan itibaren 2. PDF başlasın?")
                                .font(bold_font(11.5))
                                .color(pal.text_primary),
                        );
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label(format!("Bölme sayfası (2 – {}):", total));
                            ui.add(egui::DragValue::new(split_from_page).range(2..=total));
                            if app.current_page >= 1
                                && ui
                                    .small_button(format!(
                                        "Geçerli Sayfa ({})",
                                        app.current_page + 1
                                    ))
                                    .on_hover_text("Şu an baktığınız sayfayı bölme noktası yap")
                                    .clicked()
                            {
                                *split_from_page = (app.current_page + 1).clamp(2, total);
                            }
                        });
                        ui.add_space(8.0);

                        let stem = app
                            .ws
                            .source_path
                            .as_ref()
                            .and_then(|p| p.file_stem())
                            .and_then(|s| s.to_str())
                            .unwrap_or("Belge")
                            .to_string();
                        let p1_end = *split_from_page - 1;
                        let p2_cnt = total - p1_end;

                        Frame::new()
                            .fill(pal.input_bg)
                            .stroke(Stroke::new(1.0_f32, pal.border))
                            .corner_radius(CornerRadius::same(7))
                            .inner_margin(Margin::symmetric(10, 8))
                            .show(ui, |ui| {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "1. PDF: {}_bolum1.pdf  →  Sayfa 1 – {} ({} sayfa)",
                                        stem, p1_end, p1_end
                                    ))
                                    .font(bold_font(11.0))
                                    .color(pal.text_primary),
                                );
                                ui.add_space(3.0);
                                ui.label(
                                    egui::RichText::new(format!(
                                        "2. PDF: {}_bolum2.pdf  →  Sayfa {} – {} ({} sayfa)",
                                        stem, *split_from_page, total, p2_cnt
                                    ))
                                    .font(bold_font(11.0))
                                    .color(pal.accent_bright),
                                );
                            });

                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            if fluent_secondary_btn(ui, pal, "İptal", 80.0).clicked() {
                                close_now = true;
                            }
                            ui.add_enabled_ui(!busy, |ui| {
                                if fluent_primary_btn(
                                    ui,
                                    pal.accent,
                                    "Klasör Seç ve 2 PDF'ye Böl...",
                                    198.0,
                                )
                                .clicked()
                                {
                                    let mut dlg = rfd::FileDialog::new()
                                        .set_title("2 PDF'nin Kaydedileceği Klasörü Seçin");
                                    if let Some(dir) =
                                        app.ws.source_path.as_ref().and_then(|p| p.parent())
                                    {
                                        dlg = dlg.set_directory(dir);
                                    }
                                    if let Some(folder) = dlg.pick_folder() {
                                        let out1 = folder.join(format!("{}_bolum1.pdf", stem));
                                        let out2 = folder.join(format!("{}_bolum2.pdf", stem));
                                        app.request_split_two_pdfs_async(
                                            *split_from_page,
                                            out1,
                                            out2,
                                        );
                                        app.modal_error = None;
                                        close_now = true;
                                    }
                                }
                            });
                        });
                    }
                }
                CommandModal::Compress { preset } => {
                    ui.label("Sıkıştırma kalitesi seçin (arka planda çalışır):");
                    ui.add_space(4.0);
                    for p in [
                        CompressionPreset::High,
                        CompressionPreset::Medium,
                        CompressionPreset::Low,
                    ] {
                        ui.radio_value(preset, p, p.label_tr());
                    }
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if fluent_secondary_btn(ui, pal, "İptal", 80.0).clicked() {
                            close_now = true;
                        }
                        ui.add_enabled_ui(!busy, |ui| {
                            if fluent_primary_btn(ui, pal.accent, "Sıkıştır", 100.0).clicked() {
                                app.request_compress_async(*preset);
                                close_now = true;
                            }
                        });
                    });
                }
                CommandModal::Ocr { all_pages } => {
                    ui.label(
                        egui::RichText::new(
                            "Windows yerleşik OCR motoru taranmış (metinsiz) sayfalara arka planda aranabilir Türkçe/İngilizce metin katmanı ekler.",
                        )
                        .font(regular_font(11.0))
                        .color(pal.text_muted),
                    );
                    ui.add_space(6.0);
                    ui.radio_value(
                        all_pages,
                        false,
                        format!("Yalnızca Geçerli Sayfa ({})", app.current_page + 1),
                    );
                    ui.radio_value(all_pages, true, format!("Tüm Sayfalar (1–{})", total));
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if fluent_secondary_btn(ui, pal, "İptal", 80.0).clicked() {
                            close_now = true;
                        }
                        ui.add_enabled_ui(!busy, |ui| {
                            if fluent_primary_btn(ui, pal.accent, "OCR Başlat", 112.0).clicked() {
                                let pages: Vec<usize> = if *all_pages {
                                    (0..total).collect()
                                } else {
                                    vec![app.current_page]
                                };
                                app.request_ocr_async(pages);
                                close_now = true;
                            }
                        });
                    });
                }
                CommandModal::TextBox {
                    page_idx,
                    norm_rect,
                    text,
                    font_size,
                    font,
                    fill_white,
                } => {
                    ui.label("Metin:");
                    ui.add(
                        egui::TextEdit::multiline(text)
                            .desired_rows(3)
                            .desired_width(366.0),
                    );
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label("Yazı Tipi:");
                        egui::ComboBox::from_id_salt("ap_textbox_font_combo")
                            .width(210.0)
                            .selected_text(
                                egui::RichText::new(font.label_tr()).font(font.preview_font(12.5)),
                            )
                            .show_ui(ui, |ui| {
                                for &choice in crate::pdf_engine::PdfFontChoice::ALL {
                                    ui.selectable_value(
                                        font,
                                        choice,
                                        egui::RichText::new(format!("{}  (AaBb)", choice.label_tr()))
                                            .font(choice.preview_font(13.0)),
                                    );
                                }
                            });
                    });
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label("Punto:");
                        ui.add(egui::DragValue::new(font_size).range(8.0..=72.0).speed(0.5));
                        ui.checkbox(fill_white, "Arka planı beyaz ört");
                    });
                    // Canlı yazı tipi önizleme kutusu
                    ui.add_space(6.0);
                    let sample = if text.trim().is_empty() {
                        "AaBbÇçĞğİıÖöŞşÜü — Örnek PDF Metni 0123"
                    } else {
                        text.trim()
                    };
                    egui::Frame::new()
                        .fill(if *fill_white { Color32::WHITE } else { pal.input_bg })
                        .stroke(Stroke::new(1.0_f32, pal.border))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::symmetric(10, 7))
                        .show(ui, |ui| {
                            ui.set_min_width(346.0);
                            ui.label(
                                egui::RichText::new(format!(
                                    "Canlı Önizleme — {} ({:.0} pt)",
                                    font.label_tr(),
                                    *font_size
                                ))
                                .font(regular_font(9.8))
                                .color(if *fill_white {
                                    Color32::from_rgb(90, 98, 112)
                                } else {
                                    pal.text_muted
                                }),
                            );
                            ui.add_space(2.0);
                            ui.label(
                                egui::RichText::new(sample)
                                    .font(font.preview_font(font_size.clamp(10.0, 24.0)))
                                    .color(if *fill_white {
                                        Color32::from_rgb(18, 24, 38)
                                    } else {
                                        pal.text_primary
                                    }),
                            );
                        });
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if fluent_secondary_btn(ui, pal, "İptal", 80.0).clicked() {
                            close_now = true;
                        }
                        if fluent_primary_btn(ui, pal.accent, "Uygula", 96.0).clicked() {
                            match app.ws.add_text_overlay_with_font(
                                *page_idx,
                                *norm_rect,
                                text,
                                *font_size,
                                *font,
                                [0.06, 0.09, 0.16],
                                *fill_white,
                            ) {
                                Ok(()) => {
                                    app.invalidate_textures();
                                    app.tool_mode = ToolMode::Browse;
                                    app.modal_error = None;
                                    app.status_msg = Some(("Metin sayfaya eklendi.".into(), false));
                                    close_now = true;
                                }
                                Err(e) => app.modal_error = Some(e),
                            }
                        }
                    });
                }
                CommandModal::StickyNote {
                    page_idx,
                    norm_pt,
                    content,
                } => {
                    ui.label("Sayfa notu:");
                    ui.add(
                        egui::TextEdit::multiline(content)
                            .desired_rows(3)
                            .desired_width(366.0),
                    );
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if fluent_secondary_btn(ui, pal, "İptal", 80.0).clicked() {
                            close_now = true;
                        }
                        if fluent_primary_btn(ui, pal.accent, "Notu Kaydet", 110.0).clicked() {
                            match app.ws.add_sticky_note(*page_idx, *norm_pt, content) {
                                Ok(()) => {
                                    app.invalidate_textures();
                                    app.tool_mode = ToolMode::Browse;
                                    app.modal_error = None;
                                    app.status_msg = Some(("Sayfa notu eklendi.".into(), false));
                                    close_now = true;
                                }
                                Err(e) => app.modal_error = Some(e),
                            }
                        }
                    });
                }
                CommandModal::EditImage {
                    page_idx,
                    norm_rect,
                } => {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format!(
                                "Sayfa {} üzerindeki seçili görsel alanı için işlem seçin (Kaldır: Delete):",
                                *page_idx + 1
                            ))
                            .font(regular_font(11.5))
                            .color(pal.text_primary),
                        )
                        .wrap(),
                    );
                    ui.add_space(12.0);
                    let delete_pressed = ctx.input(|i| i.key_pressed(egui::Key::Delete));
                    ui.horizontal_wrapped(|ui| {
                        if fluent_secondary_btn(ui, pal, "İptal", 80.0).clicked() {
                            close_now = true;
                        }
                        let rm_btn = egui::Button::new(
                            egui::RichText::new("Kaldır")
                                .font(bold_font(11.5))
                                .color(Color32::WHITE),
                        )
                        .fill(pal.solid_danger_bg())
                        .corner_radius(CornerRadius::same(6))
                        .min_size(Vec2::new(86.0, 28.0));
                        let rm_resp = ui
                            .add(rm_btn)
                            .on_hover_text("Seçili görsel alanını sayfadan kaldırır (Delete)");
                        if rm_resp.hovered() {
                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if rm_resp.clicked() || delete_pressed {
                            match app.ws.erase_area(*page_idx, *norm_rect) {
                                Ok(()) => {
                                    app.invalidate_textures();
                                    app.tool_mode = ToolMode::Browse;
                                    app.modal_error = None;
                                    app.status_msg = Some(("Seçili görsel alanı kaldırıldı.".into(), false));
                                    close_now = true;
                                }
                                Err(e) => app.modal_error = Some(e),
                            }
                        }
                        if fluent_primary_btn(ui, pal.accent, "Değiştir...", 108.0)
                            .on_hover_text("Yeni bir PNG/JPG görsel seçip seçili alanın yerine yerleştirir")
                            .clicked()
                        {
                            if let Some(p) = rfd::FileDialog::new()
                                .set_title("Yerine Koyulacak Görseli Seçin")
                                .add_filter("Görseller", &["png", "jpg", "jpeg"])
                                .pick_file()
                            {
                                match std::fs::read(&p).map_err(|e| e.to_string()).and_then(|b| {
                                    app.ws.replace_image_in_area(*page_idx, *norm_rect, &b)
                                }) {
                                    Ok(()) => {
                                        app.invalidate_textures();
                                        app.tool_mode = ToolMode::Browse;
                                        app.modal_error = None;
                                        app.status_msg = Some(("Görsel yenisiyle değiştirildi.".into(), false));
                                        close_now = true;
                                    }
                                    Err(e) => app.modal_error = Some(e),
                                }
                            }
                        }
                    });
                }
                CommandModal::Watermark { config } => {
                    ui.label(
                        egui::RichText::new("Hızlı Filigran Şablonları")
                            .font(bold_font(11.0))
                            .color(pal.text_primary),
                    );
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        for &(preset_txt, preset_rgb) in &[
                            ("GİZLİ", [0.82_f32, 0.16, 0.18]),
                            ("TASLAK", [0.45, 0.48, 0.54]),
                            ("KOPYA", [0.14, 0.28, 0.68]),
                            ("ONAYLANDI", [0.09, 0.54, 0.28]),
                        ] {
                            let active = config.watermark_text.trim().eq_ignore_ascii_case(preset_txt)
                                || config.watermark_text.trim() == preset_txt;
                            let r = ui.add(
                                egui::Button::new(
                                    egui::RichText::new(preset_txt)
                                        .font(bold_font(10.6))
                                        .color(if active { Color32::WHITE } else { pal.text_primary }),
                                )
                                .fill(if active { pal.solid_accent_bg() } else { pal.input_bg })
                                .stroke(Stroke::new(
                                    1.0_f32,
                                    if active { pal.accent_bright } else { pal.border },
                                ))
                                .corner_radius(CornerRadius::same(6))
                                .min_size(Vec2::new(78.0, 26.0)),
                            );
                            if r.hovered() {
                                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            if r.clicked() {
                                config.watermark_text = preset_txt.to_string();
                                config.watermark_color_rgb = preset_rgb;
                            }
                        }
                        let clear_r = ui.add(
                            egui::Button::new(
                                egui::RichText::new("Yalnızca Başlık")
                                    .font(regular_font(10.4))
                                    .color(pal.text_muted),
                            )
                            .fill(pal.input_bg)
                            .stroke(Stroke::new(1.0_f32, pal.border))
                            .corner_radius(CornerRadius::same(6))
                            .min_size(Vec2::new(96.0, 26.0)),
                        );
                        if clear_r.hovered() {
                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if clear_r.clicked() {
                            config.watermark_text.clear();
                        }
                    });
                    ui.add_space(6.0);

                    egui::Grid::new("ap_wm_grid")
                        .num_columns(2)
                        .spacing([10.0, 6.0])
                        .show(ui, |ui| {
                            ui.label("Filigran metni:");
                            ui.add(
                                egui::TextEdit::singleline(&mut config.watermark_text)
                                    .desired_width(355.0)
                                    .hint_text("Boş bırakılırsa yalnızca üst/alt bilgi eklenir"),
                            );
                            ui.end_row();

                            ui.label("Açı (°):");
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::Slider::new(&mut config.watermark_angle_deg, -90.0..=90.0)
                                        .step_by(1.0)
                                        .suffix("°"),
                                );
                                for &(lbl, deg) in &[("-45°", -45.0_f32), ("0°", 0.0), ("45°", 45.0)]
                                {
                                    let sel = (config.watermark_angle_deg - deg).abs() < 0.5;
                                    let b = ui.selectable_label(sel, lbl);
                                    if b.hovered() {
                                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }
                                    if b.clicked() {
                                        config.watermark_angle_deg = deg;
                                    }
                                }
                            });
                            ui.end_row();

                            ui.label("Saydamlık:");
                            ui.add(
                                egui::Slider::new(&mut config.watermark_opacity, 0.06..=0.80)
                                    .custom_formatter(|v, _| format!("{:.0}%", v * 100.0)),
                            );
                            ui.end_row();

                            ui.label("Punto:");
                            ui.add(
                                egui::Slider::new(&mut config.watermark_font_size, 18.0..=110.0)
                                    .step_by(1.0)
                                    .suffix(" pt"),
                            );
                            ui.end_row();

                            ui.label("Renk:");
                            ui.horizontal(|ui| {
                                for &(cname, cval) in &[
                                    ("Gri", [0.45_f32, 0.48, 0.54]),
                                    ("Kırmızı", [0.82, 0.16, 0.18]),
                                    ("Lacivert", [0.14, 0.28, 0.68]),
                                    ("Yeşil", [0.09, 0.54, 0.28]),
                                    ("Mor", [0.43, 0.16, 0.85]),
                                ] {
                                    let active = (config.watermark_color_rgb[0] - cval[0]).abs() < 0.05
                                        && (config.watermark_color_rgb[1] - cval[1]).abs() < 0.05;
                                    let b = ui.selectable_label(active, cname);
                                    if b.hovered() {
                                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }
                                    if b.clicked() {
                                        config.watermark_color_rgb = cval;
                                    }
                                }
                            });
                            ui.end_row();
                        });

                    ui.add_space(6.0);
                    ui.separator();
                    ui.add_space(6.0);

                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("Üst Bilgi & Alt Bilgi (3 Sütun)")
                                .font(bold_font(11.0))
                                .color(pal.text_primary),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.add(
                                egui::DragValue::new(&mut config.hf_font_size)
                                    .range(7.0..=22.0)
                                    .speed(0.5)
                                    .suffix(" pt"),
                            );
                            ui.label(
                                egui::RichText::new("Başlık puntosu:")
                                    .font(regular_font(10.4))
                                    .color(pal.text_muted),
                            );
                        });
                    });
                    ui.label(
                        egui::RichText::new(
                            "Dinamik yer tutucular: {{sayfa}} / {{toplam}} veya {{page}} / {{total}}",
                        )
                        .font(regular_font(10.2))
                        .color(pal.text_muted),
                    );
                    ui.add_space(4.0);

                    let col_w = 156.0;
                    egui::Grid::new("ap_wm_hf_grid")
                        .num_columns(3)
                        .spacing([8.0, 5.0])
                        .show(ui, |ui| {
                            ui.label(egui::RichText::new("Üst Sol").font(bold_font(10.0)).color(pal.text_muted));
                            ui.label(egui::RichText::new("Üst Orta").font(bold_font(10.0)).color(pal.text_muted));
                            ui.label(egui::RichText::new("Üst Sağ").font(bold_font(10.0)).color(pal.text_muted));
                            ui.end_row();

                            ui.add(egui::TextEdit::singleline(&mut config.header_left).desired_width(col_w).hint_text("Kurum / Başlık"));
                            ui.add(egui::TextEdit::singleline(&mut config.header_center).desired_width(col_w).hint_text("Belge Adı"));
                            ui.add(egui::TextEdit::singleline(&mut config.header_right).desired_width(col_w).hint_text("Tarih / Kod"));
                            ui.end_row();

                            ui.label(egui::RichText::new("Alt Sol").font(bold_font(10.0)).color(pal.text_muted));
                            ui.label(egui::RichText::new("Alt Orta").font(bold_font(10.0)).color(pal.text_muted));
                            ui.label(egui::RichText::new("Alt Sağ").font(bold_font(10.0)).color(pal.text_muted));
                            ui.end_row();

                            ui.add(egui::TextEdit::singleline(&mut config.footer_left).desired_width(col_w).hint_text("Gizlilik notu"));
                            ui.add(egui::TextEdit::singleline(&mut config.footer_center).desired_width(col_w).hint_text("Sayfa {{sayfa}} / {{toplam}}"));
                            ui.add(egui::TextEdit::singleline(&mut config.footer_right).desired_width(col_w).hint_text("Revizyon"));
                            ui.end_row();
                        });

                    ui.add_space(10.0);
                    let has_any = !config.watermark_text.trim().is_empty()
                        || !config.header_left.trim().is_empty()
                        || !config.header_center.trim().is_empty()
                        || !config.header_right.trim().is_empty()
                        || !config.footer_left.trim().is_empty()
                        || !config.footer_center.trim().is_empty()
                        || !config.footer_right.trim().is_empty();
                    ui.horizontal(|ui| {
                        if fluent_secondary_btn(ui, pal, "İptal", 80.0).clicked() {
                            close_now = true;
                        }
                        ui.add_enabled_ui(!busy && has_any, |ui| {
                            if fluent_secondary_btn(ui, pal, "Farklı Kaydet", 118.0).clicked() {
                                if let Some(dst) = rfd::FileDialog::new()
                                    .set_title("Filigranlı PDF'i Farklı Kaydet")
                                    .set_file_name("filigranli.pdf")
                                    .add_filter("PDF", &["pdf"])
                                    .save_file()
                                {
                                    app.request_apply_watermark_header_async(
                                        config.clone(),
                                        Some(dst),
                                    );
                                    close_now = true;
                                }
                            }
                            if fluent_primary_btn(ui, pal.accent, "Belgeye Uygula", 136.0)
                                .clicked()
                            {
                                app.request_apply_watermark_header_async(config.clone(), None);
                                close_now = true;
                            }
                        });
                    });
                }
                CommandModal::PageNumbers {
                    config,
                    all_pages,
                    start_page_1,
                    end_page_1,
                } => {
                    let doc_total = total.max(1);
                    *start_page_1 = (*start_page_1).clamp(1, doc_total);
                    *end_page_1 = (*end_page_1).clamp(*start_page_1, doc_total);

                    ui.label(
                        egui::RichText::new("Hızlı Şablonlar")
                            .font(bold_font(11.0))
                            .color(pal.text_primary),
                    );
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        let p1 = ui.add(
                            egui::Button::new(
                                egui::RichText::new("1 / N")
                                    .font(bold_font(10.6))
                                    .color(pal.text_primary),
                            )
                            .fill(pal.input_bg)
                            .stroke(Stroke::new(1.0_f32, pal.border))
                            .corner_radius(CornerRadius::same(6))
                            .min_size(Vec2::new(72.0, 26.0)),
                        );
                        if p1.hovered() {
                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if p1.clicked() {
                            config.prefix.clear();
                            config.suffix.clear();
                            config.start_number = 1;
                            config.zero_pad = 0;
                            config.include_total = true;
                            config.anchor = StampAnchor::BottomCenter;
                        }

                        let p2 = ui.add(
                            egui::Button::new(
                                egui::RichText::new("Sayfa 1")
                                    .font(bold_font(10.6))
                                    .color(pal.text_primary),
                            )
                            .fill(pal.input_bg)
                            .stroke(Stroke::new(1.0_f32, pal.border))
                            .corner_radius(CornerRadius::same(6))
                            .min_size(Vec2::new(84.0, 26.0)),
                        );
                        if p2.hovered() {
                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if p2.clicked() {
                            config.prefix = "Sayfa ".to_string();
                            config.suffix.clear();
                            config.start_number = 1;
                            config.zero_pad = 0;
                            config.include_total = false;
                            config.anchor = StampAnchor::BottomCenter;
                        }

                        let p3 = ui.add(
                            egui::Button::new(
                                egui::RichText::new("Bates: DAVA-2026-0001")
                                    .font(bold_font(10.6))
                                    .color(pal.accent_bright),
                            )
                            .fill(pal.btn_active_bg)
                            .stroke(Stroke::new(1.0_f32, pal.accent_bright))
                            .corner_radius(CornerRadius::same(6))
                            .min_size(Vec2::new(172.0, 26.0)),
                        );
                        if p3.hovered() {
                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if p3.clicked() {
                            config.prefix = "DAVA-2026-".to_string();
                            config.suffix.clear();
                            config.start_number = 1;
                            config.zero_pad = 4;
                            config.include_total = false;
                            config.anchor = StampAnchor::BottomRight;
                        }
                    });
                    ui.add_space(8.0);

                    ui.horizontal(|ui| {
                        // Sol sütun: biçim & aralık girişleri
                        ui.vertical(|ui| {
                            ui.set_width(305.0);
                            egui::Grid::new("ap_bates_grid")
                                .num_columns(2)
                                .spacing([8.0, 6.0])
                                .show(ui, |ui| {
                                    ui.label("Ön Ek (Prefix):");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut config.prefix)
                                            .desired_width(185.0)
                                            .hint_text("ör. Sayfa  veya DAVA-2026-"),
                                    );
                                    ui.end_row();

                                    ui.label("Son Ek (Suffix):");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut config.suffix)
                                            .desired_width(185.0)
                                            .hint_text("İsteğe bağlı"),
                                    );
                                    ui.end_row();

                                    ui.label("Başlangıç & Dolgu:");
                                    ui.horizontal(|ui| {
                                        ui.add(
                                            egui::DragValue::new(&mut config.start_number)
                                                .range(1..=999_999),
                                        );
                                        ui.add_space(6.0);
                                        ui.label("Hane:");
                                        ui.add(
                                            egui::DragValue::new(&mut config.zero_pad)
                                                .range(0..=8),
                                        );
                                    });
                                    ui.end_row();

                                    ui.label("Punto & Kenar:");
                                    ui.horizontal(|ui| {
                                        ui.add(
                                            egui::DragValue::new(&mut config.font_size)
                                                .range(7.0..=32.0)
                                                .speed(0.5)
                                                .suffix(" pt"),
                                        );
                                        ui.add_space(6.0);
                                        ui.add(
                                            egui::DragValue::new(&mut config.margin_pt)
                                                .range(8.0..=96.0)
                                                .speed(1.0)
                                                .suffix(" pt"),
                                        );
                                    });
                                    ui.end_row();
                                });

                            ui.add_space(4.0);
                            ui.checkbox(
                                &mut config.include_total,
                                "Toplam sayfa sayısını ekle (/ N)",
                            );
                            ui.checkbox(all_pages, format!("Tüm sayfalar (1–{})", doc_total));
                            if !*all_pages {
                                ui.horizontal(|ui| {
                                    ui.label("Sayfa aralığı:");
                                    ui.add(
                                        egui::DragValue::new(start_page_1).range(1..=doc_total),
                                    );
                                    ui.label("—");
                                    ui.add(
                                        egui::DragValue::new(end_page_1)
                                            .range(*start_page_1..=doc_total),
                                    );
                                });
                            }
                        });

                        ui.add_space(10.0);

                        // Sağ sütun: 6 konumlu görsel sayfa ızgara seçici
                        ui.vertical(|ui| {
                            ui.label(
                                egui::RichText::new("Konum Seçici (6 Bölge)")
                                    .font(bold_font(10.6))
                                    .color(pal.text_primary),
                            );
                            ui.add_space(4.0);
                            Frame::new()
                                .fill(pal.input_bg)
                                .stroke(Stroke::new(1.0_f32, pal.border))
                                .corner_radius(CornerRadius::same(8))
                                .inner_margin(Margin::same(8))
                                .show(ui, |ui| {
                                    let rows: [[(StampAnchor, &str); 3]; 2] = [
                                        [
                                            (StampAnchor::TopLeft, "Üst Sol"),
                                            (StampAnchor::TopCenter, "Üst Orta"),
                                            (StampAnchor::TopRight, "Üst Sağ"),
                                        ],
                                        [
                                            (StampAnchor::BottomLeft, "Alt Sol"),
                                            (StampAnchor::BottomCenter, "Alt Orta"),
                                            (StampAnchor::BottomRight, "Alt Sağ"),
                                        ],
                                    ];
                                    for (ri, row) in rows.iter().enumerate() {
                                        if ri == 1 {
                                            ui.add_space(28.0);
                                            ui.horizontal(|ui| {
                                                ui.add_space(34.0);
                                                ui.label(
                                                    egui::RichText::new("SAYFA ALANI")
                                                        .font(regular_font(9.2))
                                                        .color(pal.text_muted),
                                                );
                                            });
                                            ui.add_space(28.0);
                                        }
                                        ui.horizontal(|ui| {
                                            for &(anc, short_lbl) in row {
                                                let sel = config.anchor == anc;
                                                let btn = ui.add(
                                                    egui::Button::new(
                                                        egui::RichText::new(short_lbl)
                                                            .font(if sel {
                                                                bold_font(9.6)
                                                            } else {
                                                                regular_font(9.4)
                                                            })
                                                            .color(if sel {
                                                                Color32::WHITE
                                                            } else {
                                                                pal.text_primary
                                                            }),
                                                    )
                                                    .fill(if sel {
                                                        pal.solid_accent_bg()
                                                    } else {
                                                        pal.card_bg
                                                    })
                                                    .stroke(Stroke::new(
                                                        1.0_f32,
                                                        if sel {
                                                            pal.accent_bright
                                                        } else {
                                                            pal.border
                                                        },
                                                    ))
                                                    .corner_radius(CornerRadius::same(5))
                                                    .min_size(Vec2::new(54.0, 26.0)),
                                                );
                                                if btn.hovered() {
                                                    ctx.set_cursor_icon(
                                                        egui::CursorIcon::PointingHand,
                                                    );
                                                }
                                                if btn.clicked() {
                                                    config.anchor = anc;
                                                }
                                            }
                                        });
                                    }
                                });
                        });
                    });

                    // Canlı önizleme şeridi
                    ui.add_space(8.0);
                    let sample_1 = format_page_or_bates_label(config, 0, doc_total);
                    let sample_2 = format_page_or_bates_label(config, 1, doc_total);
                    Frame::new()
                        .fill(pal.input_bg)
                        .stroke(Stroke::new(1.0_f32, pal.border))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::symmetric(10, 7))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width() - 4.0);
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new("Canlı Önizleme:")
                                        .font(bold_font(10.6))
                                        .color(pal.text_muted),
                                );
                                ui.label(
                                    egui::RichText::new(format!(
                                        "{}   •   {}   ({})",
                                        sample_1,
                                        sample_2,
                                        config.anchor.label_tr()
                                    ))
                                    .font(bold_font(11.2))
                                    .color(pal.accent_bright),
                                );
                            });
                        });

                    ui.add_space(10.0);
                    let mut effective_cfg = config.clone();
                    if *all_pages {
                        effective_cfg.start_page = 0;
                        effective_cfg.end_page = doc_total.saturating_sub(1);
                    } else {
                        effective_cfg.start_page = start_page_1.saturating_sub(1);
                        effective_cfg.end_page = end_page_1.saturating_sub(1);
                    }
                    ui.horizontal(|ui| {
                        if fluent_secondary_btn(ui, pal, "İptal", 80.0).clicked() {
                            close_now = true;
                        }
                        ui.add_enabled_ui(!busy, |ui| {
                            if fluent_secondary_btn(ui, pal, "Farklı Kaydet", 118.0).clicked() {
                                if let Some(dst) = rfd::FileDialog::new()
                                    .set_title("Numaralandırılmış PDF'i Farklı Kaydet")
                                    .set_file_name("numarali.pdf")
                                    .add_filter("PDF", &["pdf"])
                                    .save_file()
                                {
                                    app.request_apply_page_numbers_async(
                                        effective_cfg.clone(),
                                        Some(dst),
                                    );
                                    close_now = true;
                                }
                            }
                            if fluent_primary_btn(ui, pal.accent, "Belgeye Uygula", 136.0)
                                .clicked()
                            {
                                app.request_apply_page_numbers_async(effective_cfg, None);
                                close_now = true;
                            }
                        });
                    });
                }
                CommandModal::DocProperties {
                    info,
                    title,
                    author,
                    subject,
                    keywords,
                    page_w_mm,
                    page_h_mm,
                } => {
                    let size_lbl = if info.file_size_bytes >= 1_048_576 {
                        format!("{:.2} MB", info.file_size_bytes as f64 / 1_048_576.0)
                    } else {
                        format!("{:.1} KB", info.file_size_bytes as f64 / 1024.0)
                    };

                    // 6 KPI rozeti (3×2 ızgara)
                    let kpis: [(&str, String); 6] = [
                        ("PDF Sürümü", info.pdf_version.clone()),
                        ("Sayfa", info.page_count.to_string()),
                        ("Görsel", info.image_count.to_string()),
                        ("Form Alanı", info.form_field_count.to_string()),
                        ("Yer İmi", info.bookmark_count.to_string()),
                        ("Boyut", size_lbl),
                    ];
                    egui::Grid::new("ap_meta_kpi_grid")
                        .num_columns(3)
                        .spacing([8.0, 8.0])
                        .show(ui, |ui| {
                            for (i, (k_lbl, k_val)) in kpis.iter().enumerate() {
                                Frame::new()
                                    .fill(pal.input_bg)
                                    .stroke(Stroke::new(1.0_f32, pal.border))
                                    .corner_radius(CornerRadius::same(7))
                                    .inner_margin(Margin::symmetric(10, 7))
                                    .show(ui, |ui| {
                                        ui.set_min_width(136.0);
                                        ui.label(
                                            egui::RichText::new(*k_lbl)
                                                .font(regular_font(9.8))
                                                .color(pal.text_muted),
                                        );
                                        ui.label(
                                            egui::RichText::new(k_val)
                                                .font(bold_font(13.0))
                                                .color(pal.text_primary),
                                        );
                                    });
                                if i % 3 == 2 {
                                    ui.end_row();
                                }
                            }
                        });

                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(format!(
                            "Sayfa Boyutu: {:.1} × {:.1} mm  •  Üretici: {}  •  Oluşturucu: {}",
                            page_w_mm,
                            page_h_mm,
                            if info.producer.is_empty() { "—" } else { info.producer.as_str() },
                            if info.creator.is_empty() { "—" } else { info.creator.as_str() }
                        ))
                        .font(regular_font(10.2))
                        .color(pal.text_muted),
                    );
                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(8.0);

                    egui::Grid::new("ap_meta_grid")
                        .num_columns(2)
                        .spacing([10.0, 6.0])
                        .show(ui, |ui| {
                            ui.label("Başlık:");
                            ui.add(egui::TextEdit::singleline(title).desired_width(345.0));
                            ui.end_row();
                            ui.label("Yazar:");
                            ui.add(egui::TextEdit::singleline(author).desired_width(345.0));
                            ui.end_row();
                            ui.label("Konu:");
                            ui.add(egui::TextEdit::singleline(subject).desired_width(345.0));
                            ui.end_row();
                            ui.label("Anahtar kelimeler:");
                            ui.add(egui::TextEdit::singleline(keywords).desired_width(345.0));
                            ui.end_row();
                        });

                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if fluent_secondary_btn(ui, pal, "Kapat", 74.0).clicked() {
                            close_now = true;
                        }
                        ui.add_enabled_ui(!busy, |ui| {
                            if fluent_primary_btn(ui, pal.accent, "Özellikleri Kaydet", 136.0)
                                .clicked()
                            {
                                app.request_update_metadata_async(
                                    title.clone(),
                                    author.clone(),
                                    subject.clone(),
                                    keywords.clone(),
                                    false,
                                );
                                close_now = true;
                            }
                            let scrub_btn = ui
                                .add(
                                    egui::Button::new(
                                        egui::RichText::new("Tüm Gizli Meta Verileri Temizle")
                                            .font(bold_font(11.0))
                                            .color(Color32::WHITE),
                                    )
                                    .fill(pal.solid_danger_bg())
                                    .corner_radius(CornerRadius::same(6))
                                    .min_size(Vec2::new(212.0, 30.0)),
                                )
                                .on_hover_text(
                                    "/Info alanlarını, XMP /Metadata akışını ve özel gizli izleri kalıcı olarak temizler.",
                                );
                            if scrub_btn.hovered() {
                                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            if scrub_btn.clicked() {
                                app.request_update_metadata_async(
                                    String::new(),
                                    String::new(),
                                    String::new(),
                                    String::new(),
                                    true,
                                );
                                close_now = true;
                            }
                        });
                    });
                }
                CommandModal::PageTextViewer { page_idx, text } => {
                    ui.label(
                        egui::RichText::new(format!(
                            "Sayfa {} çıkarılan metin (seçip kopyalayabilirsiniz):",
                            *page_idx + 1
                        ))
                        .font(bold_font(11.2))
                        .color(pal.text_primary),
                    );
                    ui.add_space(6.0);
                    egui::ScrollArea::vertical()
                        .max_height(260.0)
                        .show(ui, |ui| {
                            ui.add(
                                egui::TextEdit::multiline(text)
                                    .desired_width(366.0)
                                    .desired_rows(12),
                            );
                        });
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if fluent_primary_btn(ui, pal.accent, "Tümünü Panoya Kopyala", 164.0)
                            .clicked()
                        {
                            ctx.copy_text(text.clone());
                            app.status_msg = Some((
                                format!("Sayfa {} metni panoya kopyalandı.", *page_idx + 1),
                                false,
                            ));
                            close_now = true;
                        }
                        if fluent_secondary_btn(ui, pal, "Kapat", 80.0).clicked() {
                            close_now = true;
                        }
                    });
                }
            }

            // Modal içi hata gösterimi (pencere arkasında gizlenmez — M9)
            if let Some(ref err) = app.modal_error {
                ui.add_space(8.0);
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(err)
                            .font(regular_font(11.0))
                            .color(pal.danger),
                    )
                    .wrap(),
                );
            }
        });

    if keep_open && !close_now {
        app.command_modal = Some(modal);
    } else {
        app.modal_error = None;
    }
}

fn draw_note_viewer_modal(app: &mut AnvilPressApp, ctx: &egui::Context, pal: &PressPalette) {
    let Some(content) = app.viewing_note.clone() else {
        return;
    };
    let mut open = true;
    let mut close_now = false;
    egui::Window::new("Sayfa Notu")
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            ui.set_width(340.0);
            ui.add(
                egui::Label::new(
                    egui::RichText::new(&content)
                        .font(regular_font(12.0))
                        .color(pal.text_primary),
                )
                .wrap(),
            );
            ui.add_space(10.0);
            if fluent_primary_btn(ui, pal.accent, "Kapat", 82.0).clicked() {
                close_now = true;
            }
        });
    if !open || close_now {
        app.viewing_note = None;
    }
}

/// İki PDF görsel (hayro) ve satır düzeyi metin (LCS) karşılaştırma penceresi (v1.5.0).
fn draw_compare_modal(app: &mut AnvilPressApp, ctx: &egui::Context, pal: &PressPalette) {
    let mut open = true;
    let mut close_now = false;
    let mut trigger_compare: Option<(PathBuf, PathBuf)> = None;
    let mut trigger_page: Option<usize> = None;

    let screen = ctx.screen_rect();
    let win_w = (screen.width() - 56.0).clamp(640.0, 980.0);
    let win_h = (screen.height() - 64.0).clamp(480.0, 680.0);

    egui::Window::new("PDF Karşılaştır — Görsel & Metin Farkı")
        .open(&mut open)
        .collapsible(false)
        .resizable(true)
        .default_size([win_w, win_h])
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            ui.set_min_width(600.0);
            ui.set_min_height(440.0);

            // 1) Kaynak PDF A / PDF B seçim çubuğu
            Frame::new()
                .fill(pal.input_bg)
                .stroke(Stroke::new(1.0_f32, pal.border))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        let name_a = app
                            .compare_state
                            .path_a
                            .as_ref()
                            .and_then(|p| p.file_name())
                            .and_then(|s| s.to_str())
                            .unwrap_or("Seçilmedi");
                        ui.label(
                            egui::RichText::new("PDF A:")
                                .font(bold_font(11.2))
                                .color(pal.accent_bright),
                        );
                        ui.label(
                            egui::RichText::new(name_a)
                                .font(regular_font(11.0))
                                .color(pal.text_primary),
                        );
                        if fluent_secondary_btn(ui, pal, "Seç...", 64.0).clicked() {
                            if let Some(p) = rfd::FileDialog::new()
                                .set_title("PDF A Seçin (Orijinal / Eski)")
                                .add_filter("PDF (*.pdf)", &["pdf"])
                                .pick_file()
                            {
                                app.compare_state.path_a = Some(p);
                            }
                        }

                        ui.add_space(12.0);
                        let name_b = app
                            .compare_state
                            .path_b
                            .as_ref()
                            .and_then(|p| p.file_name())
                            .and_then(|s| s.to_str())
                            .unwrap_or("Seçilmedi");
                        ui.label(
                            egui::RichText::new("PDF B:")
                                .font(bold_font(11.2))
                                .color(pal.accent_bright),
                        );
                        ui.label(
                            egui::RichText::new(name_b)
                                .font(regular_font(11.0))
                                .color(pal.text_primary),
                        );
                        if fluent_secondary_btn(ui, pal, "Seç...", 64.0).clicked() {
                            if let Some(p) = rfd::FileDialog::new()
                                .set_title("PDF B Seçin (Yeni / Güncel)")
                                .add_filter("PDF (*.pdf)", &["pdf"])
                                .pick_file()
                            {
                                app.compare_state.path_b = Some(p);
                            }
                        }

                        ui.add_space(12.0);
                        let ready = app.compare_state.path_a.is_some()
                            && app.compare_state.path_b.is_some()
                            && !app.compare_state.busy;
                        ui.add_enabled_ui(ready, |ui| {
                            if fluent_primary_btn(ui, pal.accent, "Karşılaştır", 108.0).clicked() {
                                if let (Some(a), Some(b)) = (
                                    app.compare_state.path_a.clone(),
                                    app.compare_state.path_b.clone(),
                                ) {
                                    trigger_compare = Some((a, b));
                                }
                            }
                        });
                    });
                });

            if app.compare_state.busy {
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        egui::RichText::new("PDF belgeleri karşılaştırılıyor...")
                            .font(bold_font(11.5))
                            .color(pal.text_primary),
                    );
                });
            }

            if let Some(ref err) = app.compare_state.error {
                ui.add_space(8.0);
                ui.label(
                    egui::RichText::new(err)
                        .font(regular_font(11.0))
                        .color(pal.danger),
                );
            }

            // 2) Karşılaştırma raporu + yan yana görsel önizleme + satır farkı
            if let Some(ref report) = app.compare_state.report {
                ui.add_space(8.0);
                // Özet KPI rozetleri
                let add_bg = if pal.dark {
                    Color32::from_rgb(20, 56, 36)
                } else {
                    Color32::from_rgb(220, 252, 231)
                };
                let add_fg = if pal.dark {
                    Color32::from_rgb(134, 239, 172)
                } else {
                    Color32::from_rgb(21, 128, 61)
                };
                let rem_bg = if pal.dark {
                    Color32::from_rgb(68, 24, 28)
                } else {
                    Color32::from_rgb(254, 226, 226)
                };
                let rem_fg = if pal.dark {
                    Color32::from_rgb(252, 165, 165)
                } else {
                    Color32::from_rgb(185, 28, 28)
                };
                ui.horizontal_wrapped(|ui| {
                    paint_badge(
                        ui,
                        &format!("+{} Eklenen", report.total_added),
                        add_bg,
                        add_fg,
                    );
                    ui.add_space(4.0);
                    paint_badge(
                        ui,
                        &format!("-{} Silinen", report.total_removed),
                        rem_bg,
                        rem_fg,
                    );
                    ui.add_space(4.0);
                    paint_badge(
                        ui,
                        &format!("{} Değişen Sayfa", report.changed_page_count()),
                        pal.btn_active_bg,
                        pal.accent_bright,
                    );
                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new(format!(
                            "Sayfa sayısı: A={}  •  B={}",
                            report.pages_a, report.pages_b
                        ))
                        .font(regular_font(10.8))
                        .color(pal.text_muted),
                    );
                });

                ui.add_space(8.0);
                let sel_page = app
                    .compare_state
                    .selected_page
                    .min(report.page_diffs.len().saturating_sub(1));
                let body_h = (ui.available_height() - 40.0).max(280.0);

                ui.horizontal_top(|ui| {
                    // Sol sütun: Tıklanabilir sayfa listesi
                    Frame::new()
                        .fill(pal.sidebar_bg)
                        .stroke(Stroke::new(1.0_f32, pal.border))
                        .corner_radius(CornerRadius::same(7))
                        .inner_margin(Margin::same(6))
                        .show(ui, |ui| {
                            ui.set_width(134.0);
                            ui.set_height(body_h);
                            ui.label(
                                egui::RichText::new("SAYFALAR")
                                    .font(bold_font(9.5))
                                    .color(pal.text_muted),
                            );
                            ui.add_space(4.0);
                            egui::ScrollArea::vertical()
                                .id_salt("ap_cmp_pages_scroll")
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    for (idx, pd) in report.page_diffs.iter().enumerate() {
                                        let active = idx == sel_page;
                                        let changed = !pd.added.is_empty() || !pd.removed.is_empty();
                                        let label = if changed {
                                            format!(
                                                "Sayfa {} (+{} -{})",
                                                pd.page,
                                                pd.added.len(),
                                                pd.removed.len()
                                            )
                                        } else {
                                            format!("Sayfa {} (Aynı)", pd.page)
                                        };
                                        let r = ui.selectable_label(
                                            active,
                                            egui::RichText::new(label)
                                                .font(if active {
                                                    bold_font(10.5)
                                                } else {
                                                    regular_font(10.3)
                                                })
                                                .color(if active {
                                                    Color32::WHITE
                                                } else if changed {
                                                    pal.text_primary
                                                } else {
                                                    pal.text_muted
                                                }),
                                        );
                                        if r.hovered() {
                                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                        }
                                        if r.clicked() && idx != sel_page {
                                            trigger_page = Some(idx);
                                        }
                                    }
                                });
                        });

                    ui.add_space(8.0);

                    // Sağ alan: Üstte yan yana hayro önizleme, altta renk kodlu satır farkı
                    let right_w = ui.available_width().max(420.0);
                    ui.vertical(|ui| {
                        ui.set_width(right_w);
                        let thumb_h = (body_h * 0.50).clamp(150.0, 260.0);
                        let half_w = ((right_w - 10.0) * 0.5).max(180.0);

                        ui.horizontal_top(|ui| {
                            let fname_a = report
                                .path_a
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("PDF A");
                            let fname_b = report
                                .path_b
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("PDF B");
                            for (is_b, title, tex_opt, exists) in [
                                (
                                    false,
                                    format!("PDF A ({}) — Sayfa {}", fname_a, sel_page + 1),
                                    app.compare_state.tex_a.as_ref(),
                                    sel_page < report.pages_a,
                                ),
                                (
                                    true,
                                    format!("PDF B ({}) — Sayfa {}", fname_b, sel_page + 1),
                                    app.compare_state.tex_b.as_ref(),
                                    sel_page < report.pages_b,
                                ),
                            ] {
                                let _ = is_b;
                                Frame::new()
                                    .fill(pal.canvas_bg)
                                    .stroke(Stroke::new(1.0_f32, pal.border))
                                    .corner_radius(CornerRadius::same(7))
                                    .inner_margin(Margin::same(6))
                                    .show(ui, |ui| {
                                        ui.set_width(half_w - 14.0);
                                        ui.set_height(thumb_h);
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(&title)
                                                    .font(bold_font(10.5))
                                                    .color(pal.text_muted),
                                            )
                                            .truncate(),
                                        )
                                        .on_hover_text(&title);
                                        let avail = Vec2::new(
                                            (half_w - 22.0).max(120.0),
                                            (thumb_h - 24.0).max(90.0),
                                        );
                                        let (img_box, _) =
                                            ui.allocate_exact_size(avail, Sense::hover());
                                        if !exists {
                                            ui.painter().text(
                                                img_box.center(),
                                                Align2::CENTER_CENTER,
                                                "Bu belgede sayfa yok",
                                                regular_font(10.8),
                                                pal.text_muted,
                                            );
                                        } else if let Some((p_idx, tex)) = tex_opt {
                                            if *p_idx == sel_page {
                                                let sz = tex.size_vec2();
                                                let sc = (img_box.width() / sz.x.max(1.0))
                                                    .min(img_box.height() / sz.y.max(1.0));
                                                let draw_r = Rect::from_center_size(
                                                    img_box.center(),
                                                    sz * sc,
                                                );
                                                ui.painter().image(
                                                    tex.id(),
                                                    draw_r,
                                                    Rect::from_min_max(
                                                        Pos2::ZERO,
                                                        Pos2::new(1.0, 1.0),
                                                    ),
                                                    Color32::WHITE,
                                                );
                                                ui.painter().rect_stroke(
                                                    draw_r,
                                                    0.0,
                                                    Stroke::new(1.0_f32, pal.border),
                                                    egui::StrokeKind::Inside,
                                                );
                                            } else {
                                                let fallback_msg = if app.compare_state.rendering_page {
                                                    "Sayfa hazırlanıyor..."
                                                } else {
                                                    "Önizleme oluşturulamadı"
                                                };
                                                ui.painter().text(
                                                    img_box.center(),
                                                    Align2::CENTER_CENTER,
                                                    fallback_msg,
                                                    regular_font(10.5),
                                                    pal.text_muted,
                                                );
                                            }
                                        } else {
                                            let fallback_msg = if app.compare_state.rendering_page {
                                                "Sayfa hazırlanıyor..."
                                            } else {
                                                "Önizleme oluşturulamadı"
                                            };
                                            ui.painter().text(
                                                img_box.center(),
                                                Align2::CENTER_CENTER,
                                                fallback_msg,
                                                regular_font(10.5),
                                                pal.text_muted,
                                            );
                                        }
                                    });
                                ui.add_space(6.0);
                            }
                        });

                        ui.add_space(8.0);

                        // Renk kodlu satır farkı görüntüleyici
                        let diff_h = (body_h - thumb_h - 14.0).max(110.0);
                        Frame::new()
                            .fill(pal.card_bg)
                            .stroke(Stroke::new(1.0_f32, pal.border))
                            .corner_radius(CornerRadius::same(7))
                            .inner_margin(Margin::same(8))
                            .show(ui, |ui| {
                                ui.set_width(right_w - 18.0);
                                ui.set_height(diff_h);
                                if let Some(pd) = report.page_diffs.get(sel_page) {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "Sayfa {} Metin Farkları",
                                                pd.page
                                            ))
                                            .font(bold_font(11.0))
                                            .color(pal.text_primary),
                                        );
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "(Değişmeyen satır: {})",
                                                pd.unchanged_count
                                            ))
                                            .font(regular_font(10.3))
                                            .color(pal.text_muted),
                                        );
                                    });
                                    ui.add_space(4.0);
                                    egui::ScrollArea::vertical()
                                        .id_salt("ap_cmp_diff_scroll")
                                        .auto_shrink([false, false])
                                        .show(ui, |ui| {
                                            if pd.removed.is_empty() && pd.added.is_empty() {
                                                ui.label(
                                                    egui::RichText::new(
                                                        "Bu sayfada metin farkı algılanmadı (birebir aynı veya yalnızca görsel sayfa).",
                                                    )
                                                    .font(regular_font(10.8))
                                                    .color(pal.text_muted),
                                                );
                                            } else {
                                                for line in &pd.removed {
                                                    Frame::new()
                                                        .fill(rem_bg)
                                                        .corner_radius(CornerRadius::same(4))
                                                        .inner_margin(Margin::symmetric(6, 3))
                                                        .show(ui, |ui| {
                                                            ui.set_min_width(
                                                                (right_w - 42.0).max(160.0),
                                                            );
                                                            ui.add(
                                                                egui::Label::new(
                                                                    egui::RichText::new(format!(
                                                                        "- {}",
                                                                        line
                                                                    ))
                                                                    .font(regular_font(10.8))
                                                                    .color(rem_fg),
                                                                )
                                                                .wrap(),
                                                            );
                                                        });
                                                    ui.add_space(2.0);
                                                }
                                                for line in &pd.added {
                                                    Frame::new()
                                                        .fill(add_bg)
                                                        .corner_radius(CornerRadius::same(4))
                                                        .inner_margin(Margin::symmetric(6, 3))
                                                        .show(ui, |ui| {
                                                            ui.set_min_width(
                                                                (right_w - 42.0).max(160.0),
                                                            );
                                                            ui.add(
                                                                egui::Label::new(
                                                                    egui::RichText::new(format!(
                                                                        "+ {}",
                                                                        line
                                                                    ))
                                                                    .font(regular_font(10.8))
                                                                    .color(add_fg),
                                                                )
                                                                .wrap(),
                                                            );
                                                        });
                                                    ui.add_space(2.0);
                                                }
                                            }
                                        });
                                }
                            });
                    });
                });
            } else if !app.compare_state.busy {
                ui.add_space(18.0);
                ui.label(
                    egui::RichText::new(
                        "Karşılaştırmak için PDF A ve PDF B belgelerini seçip \"Karşılaştır\" düğmesine tıklayın.",
                    )
                    .font(regular_font(11.5))
                    .color(pal.text_muted),
                );
            }

            ui.add_space(8.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if fluent_secondary_btn(ui, pal, "Kapat", 82.0).clicked() {
                    close_now = true;
                }
            });
        });

    if let Some((a, b)) = trigger_compare {
        app.request_compare_pdfs_async(a, b);
    } else if let Some(pg) = trigger_page {
        app.request_render_compare_page_async(pg);
    }
    if !open || close_now {
        app.compare_state.close_and_release();
    }
}

/// PDF AcroForm alan doldurma ve düzleştirme (salt-okunur) penceresi (v1.5.0).
fn draw_form_fill_modal(app: &mut AnvilPressApp, ctx: &egui::Context, pal: &PressPalette) {
    let mut open = true;
    let mut close_now = false;
    let mut apply_in_memory = false;
    let mut save_action: Option<bool> = None; // false = editable, true = flatten

    egui::Window::new("Form Doldur — AcroForm")
        .open(&mut open)
        .collapsible(false)
        .resizable(true)
        .default_size([490.0, 470.0])
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            ui.set_min_width(440.0);

            if app.form_fill_state.loading {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        egui::RichText::new("PDF içindeki AcroForm alanları taranıyor...")
                            .font(bold_font(11.3))
                            .color(pal.text_primary),
                    );
                });
                return;
            }

            let count = app.form_fill_state.fields.len();
            ui.horizontal(|ui| {
                paint_badge(
                    ui,
                    &format!("{} form alanı algılandı", count),
                    pal.btn_active_bg,
                    pal.accent_bright,
                );
                ui.label(
                    egui::RichText::new("Değerleri doldurup düzenlenebilir veya salt-okunur kaydedin.")
                        .font(regular_font(10.5))
                        .color(pal.text_muted),
                );
            });
            ui.add_space(8.0);

            if let Some(ref err) = app.form_fill_state.error {
                ui.label(
                    egui::RichText::new(err)
                        .font(regular_font(11.0))
                        .color(pal.danger),
                );
                ui.add_space(6.0);
            }

            if app.form_fill_state.fields.is_empty() {
                Frame::new()
                    .fill(pal.input_bg)
                    .stroke(Stroke::new(1.0_f32, pal.border))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(14))
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(
                                    "Bu PDF belgesinde doldurulabilir AcroForm alanı (/Tx veya /Btn) bulunamadı.",
                                )
                                .font(regular_font(11.5))
                                .color(pal.text_muted),
                            )
                            .wrap(),
                        );
                    });
            } else {
                let scroll_h = (ui.available_height() - 56.0).clamp(160.0, 360.0);
                egui::ScrollArea::vertical()
                    .id_salt("ap_form_fields_scroll")
                    .max_height(scroll_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let mut radio_selected: Option<(usize, String)> = None;
                        for (idx, field) in app.form_fill_state.fields.iter_mut().enumerate() {
                            Frame::new()
                                .fill(pal.input_bg)
                                .stroke(Stroke::new(1.0_f32, pal.border))
                                .corner_radius(CornerRadius::same(7))
                                .inner_margin(Margin::symmetric(10, 8))
                                .show(ui, |ui| {
                                    ui.set_min_width(ui.available_width() - 4.0);
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            egui::RichText::new(&field.name)
                                                .font(bold_font(11.2))
                                                .color(pal.text_primary),
                                        );
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                ui.label(
                                                    egui::RichText::new(format!(
                                                        "Sayfa {}",
                                                        field.page_index + 1
                                                    ))
                                                    .font(regular_font(9.8))
                                                    .color(pal.text_muted),
                                                );
                                            },
                                        );
                                    });
                                    ui.add_space(4.0);
                                    match field.kind {
                                        FormFieldKind::Text => {
                                            ui.push_id(("form_tx", idx), |ui| {
                                                ui.add(
                                                    egui::TextEdit::singleline(&mut field.value)
                                                        .desired_width(f32::INFINITY)
                                                        .hint_text("Değer girin..."),
                                                );
                                            });
                                        }
                                        FormFieldKind::Checkbox => {
                                            ui.push_id(("form_cb", idx), |ui| {
                                                let cb_lbl = if field.checked {
                                                    "İşaretli"
                                                } else {
                                                    "İşaretli değil"
                                                };
                                                let r = ui.checkbox(&mut field.checked, cb_lbl);
                                                if r.hovered() {
                                                    ctx.set_cursor_icon(
                                                        egui::CursorIcon::PointingHand,
                                                    );
                                                }
                                            });
                                        }
                                        FormFieldKind::Radio => {
                                            ui.push_id(("form_rb", idx), |ui| {
                                                let rb_lbl = if field.checked {
                                                    "Seçili (Radyo)"
                                                } else {
                                                    "Seçili değil (Radyo)"
                                                };
                                                let r = ui.radio(field.checked, rb_lbl);
                                                if r.hovered() {
                                                    ctx.set_cursor_icon(
                                                        egui::CursorIcon::PointingHand,
                                                    );
                                                }
                                                if r.clicked() {
                                                    field.checked = true;
                                                    radio_selected =
                                                        Some((idx, field.name.clone()));
                                                }
                                            });
                                        }
                                    }
                                });
                            ui.add_space(6.0);
                        }
                        if let Some((chosen_idx, group_name)) = radio_selected {
                            for (i, f) in app.form_fill_state.fields.iter_mut().enumerate() {
                                if f.kind == FormFieldKind::Radio && f.name == group_name {
                                    f.checked = i == chosen_idx;
                                }
                            }
                        }
                    });
            }

            ui.add_space(10.0);
            let can_save = !app.form_fill_state.fields.is_empty() && !app.form_fill_state.saving;
            ui.horizontal_wrapped(|ui| {
                ui.add_enabled_ui(can_save, |ui| {
                    if fluent_primary_btn(ui, pal.solid_accent_bg(), "Belgeye Uygula", 122.0)
                        .on_hover_text("Form değerlerini açık belgeye uygula (Ctrl+Z ile geri alınabilir)")
                        .clicked()
                    {
                        apply_in_memory = true;
                    }
                    ui.add_space(4.0);
                    if fluent_secondary_btn(ui, pal, "Doldurulmuş Kaydet", 142.0).clicked() {
                        save_action = Some(false);
                    }
                    ui.add_space(4.0);
                    if fluent_secondary_btn(
                        ui,
                        pal,
                        "Düzleştirerek Kaydet (Salt-Okunur)",
                        224.0,
                    )
                    .clicked()
                    {
                        save_action = Some(true);
                    }
                });
                ui.add_space(4.0);
                if fluent_secondary_btn(ui, pal, "Kapat", 74.0).clicked() {
                    close_now = true;
                }
            });
        });

    if apply_in_memory {
        if let Err(e) = app.apply_filled_form_in_memory(false) {
            app.form_fill_state.error = Some(e);
        }
    }

    if let Some(flatten) = save_action {
        let base_stem = app
            .ws
            .source_path
            .as_ref()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .unwrap_or("AnvilPress_Form");
        let default_name = if flatten {
            format!("{}_duzlestirilmis.pdf", base_stem)
        } else {
            format!("{}_doldurulmus.pdf", base_stem)
        };
        let mut dlg = rfd::FileDialog::new()
            .set_title(if flatten {
                "Düzleştirilmiş (Salt-Okunur) Form PDF Kaydet"
            } else {
                "Doldurulmuş Form PDF Kaydet"
            })
            .set_file_name(&default_name)
            .add_filter("PDF (*.pdf)", &["pdf"]);
        if let Some(dir) = app.ws.source_path.as_ref().and_then(|p| p.parent()) {
            dlg = dlg.set_directory(dir);
        }
        if let Some(target) = dlg.save_file() {
            app.request_save_filled_form_async(flatten, target);
        }
    }

    if !open || close_now {
        app.form_fill_state.open = false;
    }
}

/// Hassas Veri Kalıcı Karartma (True Redaction) + Canlı Önizleme & KVKK Denetim Raporu penceresi (v1.11.0).
fn draw_redaction_modal(app: &mut AnvilPressApp, ctx: &egui::Context, pal: &PressPalette) {
    let mut open = true;
    let mut close_now = false;
    let mut enter_canvas_drag = false;
    let mut do_scan_preview = false;
    let mut do_apply_memory = false;
    let mut do_apply_and_save = false;
    let mut do_export_kvkk_txt = false;
    let mut do_export_kvkk_json = false;
    let mut remove_rect_idx: Option<usize> = None;
    let mut jump_to_match_page: Option<usize> = None;

    let max_h = (ctx.screen_rect().height() - 56.0).clamp(380.0, 560.0);
    let body_max_h = (max_h - 104.0).max(200.0);

    egui::Window::new("Kalıcı Karartma (True Redaction)")
        .open(&mut open)
        .collapsible(false)
        .resizable(true)
        .default_size([560.0, max_h])
        .max_height(max_h)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            ui.set_min_width(480.0);
            egui::ScrollArea::vertical()
                .id_salt("ap_redact_modal_body_scroll")
                .max_height(body_max_h)
                .auto_shrink([false, true])
                .show(ui, |ui| {
            ui.add(
                egui::Label::new(
                    egui::RichText::new(
                        "Önce 'Canlı Önizleme Tara' ile T.C. Kimlik, IBAN, E-posta, Telefon ve özel kelimeleri sarı kutularla inceleyin; dilediğiniz eşleşmeleri hariç tutup kalıcı karartma uygulayın ve KVKK denetim raporu alın.",
                    )
                    .font(regular_font(11.0))
                    .color(pal.text_muted),
                )
                .wrap(),
            );
            ui.add_space(8.0);

            if let Some(ref err) = app.redaction_state.error {
                ui.label(
                    egui::RichText::new(err)
                        .font(regular_font(10.8))
                        .color(pal.danger),
                );
                ui.add_space(4.0);
            }

            // 1) Tuvalde karartma kutusu seçimi
            Frame::new()
                .fill(pal.input_bg)
                .stroke(Stroke::new(1.0_f32, pal.border))
                .corner_radius(CornerRadius::same(7))
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width() - 4.0);
                    ui.horizontal(|ui| {
                        paint_badge(
                            ui,
                            &format!("{} manuel kutu", app.redaction_state.rects.len()),
                            if app.redaction_state.rects.is_empty() {
                                pal.card_bg
                            } else {
                                Color32::from_rgb(127, 29, 29)
                            },
                            if app.redaction_state.rects.is_empty() {
                                pal.text_muted
                            } else {
                                Color32::from_rgb(254, 202, 202)
                            },
                        );
                        if fluent_secondary_btn(ui, pal, "Tuvalde Alan Seç (Sürükle)", 182.0)
                            .clicked()
                        {
                            enter_canvas_drag = true;
                        }
                        if !app.redaction_state.rects.is_empty()
                            && fluent_secondary_btn(ui, pal, "Temizle", 68.0).clicked()
                        {
                            app.redaction_state.rects.clear();
                        }
                    });
                    if !app.redaction_state.rects.is_empty() {
                        ui.add_space(6.0);
                        egui::ScrollArea::vertical()
                            .id_salt("ap_redact_rects_scroll")
                            .max_height(72.0)
                            .show(ui, |ui| {
                                for (i, r) in app.redaction_state.rects.iter().enumerate() {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "#{}: Sayfa {}  ({:.0}%, {:.0}% → {:.0}%, {:.0}%)",
                                                i + 1,
                                                r.page_index + 1,
                                                r.norm_rect[0] * 100.0,
                                                r.norm_rect[1] * 100.0,
                                                r.norm_rect[2] * 100.0,
                                                r.norm_rect[3] * 100.0,
                                            ))
                                            .font(regular_font(10.5))
                                            .color(pal.text_primary),
                                        );
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                let rb = ui.small_button("Kaldır");
                                                if rb.hovered() {
                                                    ctx.set_cursor_icon(
                                                        egui::CursorIcon::PointingHand,
                                                    );
                                                }
                                                if rb.clicked() {
                                                    remove_rect_idx = Some(i);
                                                }
                                            },
                                        );
                                    });
                                }
                            });
                    }
                });

            ui.add_space(8.0);

            // 2) Otomatik KVKK / Hassas Veri Tarama Seçenekleri
            ui.label(
                egui::RichText::new("Otomatik KVKK Hassas Veri Algılama")
                    .font(bold_font(11.3))
                    .color(pal.text_primary),
            );
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                let cb_tc = ui.checkbox(&mut app.redaction_state.redact_tc, "T.C. Kimlik No (11 hane)");
                if cb_tc.hovered() {
                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                let cb_iban = ui.checkbox(&mut app.redaction_state.redact_iban, "TR IBAN (26 hane)");
                if cb_iban.hovered() {
                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                let cb_email = ui.checkbox(&mut app.redaction_state.redact_email, "E-posta Adresi");
                if cb_email.hovered() {
                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                let cb_phone = ui.checkbox(&mut app.redaction_state.redact_phone, "Telefon Numarası");
                if cb_phone.hovered() {
                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                if cb_tc.changed() || cb_iban.changed() || cb_email.changed() || cb_phone.changed() {
                    app.redaction_state.invalidate_preview();
                }
            });
            let cb_meta = ui.checkbox(
                &mut app.redaction_state.scrub_metadata,
                "Belge Üst Verisini Temizle (/Info, XMP & gizli belge izleri)",
            );
            if cb_meta.hovered() {
                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
            }

            ui.add_space(6.0);
            ui.label(
                egui::RichText::new("Özel Hassas Kelimeler / İfadeler (her satıra veya virgülle ayırarak):")
                    .font(bold_font(10.8))
                    .color(pal.text_primary),
            );
            ui.add_space(2.0);
            let kw_resp = ui.add(
                egui::TextEdit::multiline(&mut app.redaction_state.custom_words_text)
                    .desired_rows(2)
                    .desired_width(f32::INFINITY)
                    .hint_text("ör. Gizli Proje Adı, Müşteri Soyadı, Şifre"),
            );
            if kw_resp.changed() {
                app.redaction_state.invalidate_preview();
            }

            ui.add_space(8.0);
            // 3) Canlı Önizleme Tarama & Eşleşme Onay Listesi (v1.11.0)
            Frame::new()
                .fill(pal.input_bg)
                .stroke(Stroke::new(1.0_f32, pal.border))
                .corner_radius(CornerRadius::same(7))
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width() - 4.0);
                    let total_m = app.redaction_state.preview_matches.len();
                    let approved_m = app
                        .redaction_state
                        .preview_matches
                        .iter()
                        .filter(|m| m.approved)
                        .count();
                    ui.horizontal_wrapped(|ui| {
                        ui.add_enabled_ui(app.ws.is_open(), |ui| {
                            if fluent_primary_btn(
                                ui,
                                pal.solid_accent_bg(),
                                "Canlı Önizleme Tara",
                                148.0,
                            )
                            .clicked()
                            {
                                do_scan_preview = true;
                            }
                        });
                        paint_badge(
                            ui,
                            &format!("{} eşleşme ({} onaylı)", total_m, approved_m),
                            if approved_m > 0 {
                                Color32::from_rgb(146, 64, 14)
                            } else {
                                pal.card_bg
                            },
                            if approved_m > 0 {
                                Color32::from_rgb(254, 243, 199)
                            } else {
                                pal.text_muted
                            },
                        );
                        if total_m > 0 {
                            let all_btn = ui.small_button("Tümünü Onayla");
                            if all_btn.hovered() {
                                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            if all_btn.clicked() {
                                for m in &mut app.redaction_state.preview_matches {
                                    m.approved = true;
                                }
                            }
                            let none_btn = ui.small_button("Hiçbirini Seçme");
                            if none_btn.hovered() {
                                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            if none_btn.clicked() {
                                for m in &mut app.redaction_state.preview_matches {
                                    m.approved = false;
                                }
                            }
                        }
                    });

                    if !app.redaction_state.preview_matches.is_empty() {
                        ui.add_space(6.0);
                        egui::ScrollArea::vertical()
                            .id_salt("ap_redact_preview_matches_scroll")
                            .max_height(138.0)
                            .show(ui, |ui| {
                                for m in &mut app.redaction_state.preview_matches {
                                    ui.horizontal(|ui| {
                                        let cb = ui.checkbox(&mut m.approved, "");
                                        if cb.hovered() {
                                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                        }
                                        paint_badge(
                                            ui,
                                            m.kind.label_tr(),
                                            if m.approved {
                                                pal.active_pill_fill()
                                            } else {
                                                pal.card_bg
                                            },
                                            if m.approved {
                                                pal.accent_bright
                                            } else {
                                                pal.text_muted
                                            },
                                        );
                                        ui.label(
                                            egui::RichText::new(format!("#{} {}", m.id, m.masked_preview))
                                                .font(bold_font(10.5))
                                                .color(if m.approved {
                                                    pal.text_primary
                                                } else {
                                                    pal.text_muted
                                                }),
                                        )
                                        .on_hover_text(&m.context_snippet);
                                        ui.label(
                                            egui::RichText::new(format!("S.{}", m.page_index + 1))
                                                .font(regular_font(10.0))
                                                .color(pal.text_muted),
                                        );
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                let go = ui.small_button("Git");
                                                if go.hovered() {
                                                    ctx.set_cursor_icon(
                                                        egui::CursorIcon::PointingHand,
                                                    );
                                                }
                                                if go.clicked() {
                                                    jump_to_match_page = Some(m.page_index);
                                                }
                                            },
                                        );
                                    });
                                }
                            });
                    }
                });

            if let Some(ref rep) = app.redaction_state.last_report {
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(format!(
                        "Son işlem: {} sayfa, {} metin bloğu silindi, {} siyah kutu çizildi.",
                        rep.pages_modified, rep.text_ops_removed, rep.rects_drawn
                    ))
                    .font(regular_font(10.5))
                    .color(pal.success),
                );
            }
            if let Some(ref audit) = app.redaction_state.last_audit_report {
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        egui::RichText::new(format!(
                            "KVKK Raporu hazır ({} karartıldı, {} hariç):",
                            audit.total_approved, audit.total_excluded
                        ))
                        .font(bold_font(10.5))
                        .color(pal.text_primary),
                    );
                    if fluent_secondary_btn(ui, pal, "KVKK Raporu (.txt)", 132.0).clicked() {
                        do_export_kvkk_txt = true;
                    }
                    if fluent_secondary_btn(ui, pal, "KVKK Raporu (.json)", 138.0).clicked() {
                        do_export_kvkk_json = true;
                    }
                });
            }
                });

            ui.add_space(6.0);
            ui.separator();
            ui.add_space(6.0);
            let can_run = app.ws.is_open();
            ui.horizontal_wrapped(|ui| {
                ui.add_enabled_ui(can_run, |ui| {
                    if fluent_primary_btn(ui, pal.solid_danger_bg(), "Kalıcı Karart ve Kaydet", 172.0)
                        .clicked()
                    {
                        do_apply_and_save = true;
                    }
                    ui.add_space(4.0);
                    if fluent_secondary_btn(ui, pal, "Belgeye Uygula", 118.0).clicked() {
                        do_apply_memory = true;
                    }
                });
                ui.add_space(4.0);
                if fluent_secondary_btn(ui, pal, "Kapat", 74.0).clicked() {
                    close_now = true;
                }
            });
        });

    if let Some(idx) = remove_rect_idx {
        if idx < app.redaction_state.rects.len() {
            app.redaction_state.rects.remove(idx);
        }
    }
    if let Some(pg) = jump_to_match_page {
        app.jump_to_page(pg);
    }

    if enter_canvas_drag {
        app.tool_mode = ToolMode::Redact;
        app.redaction_state.open = false;
        app.status_msg = Some((
            "Tuvalde karartmak istediğiniz alanların üzerine sürükleyerek kutu çizin.".into(),
            false,
        ));
        return;
    }

    if do_scan_preview {
        if let Err(e) = app.scan_redaction_preview_now() {
            app.redaction_state.error = Some(e);
        }
    }

    if do_export_kvkk_txt {
        if let Some(ref audit) = app.redaction_state.last_audit_report {
            let txt = build_kvkk_audit_report_txt(audit);
            let base_stem = app
                .ws
                .source_path
                .as_ref()
                .and_then(|p| p.file_stem())
                .and_then(|s| s.to_str())
                .unwrap_or("AnvilPress_Belge");
            if let Some(dst) = rfd::FileDialog::new()
                .set_title("KVKK Denetim Raporu (.txt) Kaydet")
                .set_file_name(&format!("{}_kvkk_raporu.txt", base_stem))
                .add_filter("Metin (*.txt)", &["txt"])
                .save_file()
            {
                match std::fs::write(&dst, txt.as_bytes()) {
                    Ok(()) => {
                        app.status_msg = Some((
                            format!("KVKK denetim raporu kaydedildi: {}", dst.display()),
                            false,
                        ));
                    }
                    Err(e) => {
                        app.redaction_state.error =
                            Some(format!("KVKK raporu yazılamadı: {}", e));
                    }
                }
            }
        }
    } else if do_export_kvkk_json {
        if let Some(ref audit) = app.redaction_state.last_audit_report {
            match build_kvkk_audit_report_json(audit) {
                Ok(json) => {
                    let base_stem = app
                        .ws
                        .source_path
                        .as_ref()
                        .and_then(|p| p.file_stem())
                        .and_then(|s| s.to_str())
                        .unwrap_or("AnvilPress_Belge");
                    if let Some(dst) = rfd::FileDialog::new()
                        .set_title("KVKK Denetim Raporu (.json) Kaydet")
                        .set_file_name(&format!("{}_kvkk_raporu.json", base_stem))
                        .add_filter("JSON (*.json)", &["json"])
                        .save_file()
                    {
                        match std::fs::write(&dst, json.as_bytes()) {
                            Ok(()) => {
                                app.status_msg = Some((
                                    format!("KVKK JSON raporu kaydedildi: {}", dst.display()),
                                    false,
                                ));
                            }
                            Err(e) => {
                                app.redaction_state.error =
                                    Some(format!("KVKK JSON raporu yazılamadı: {}", e));
                            }
                        }
                    }
                }
                Err(e) => app.redaction_state.error = Some(e),
            }
        }
    }

    if do_apply_memory {
        match app.apply_true_redaction_in_memory() {
            Ok(_) => {
                app.redaction_state.error = None;
            }
            Err(e) => app.redaction_state.error = Some(e),
        }
    } else if do_apply_and_save {
        let base_stem = app
            .ws
            .source_path
            .as_ref()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .unwrap_or("AnvilPress_Belge");
        let mut dlg = rfd::FileDialog::new()
            .set_title("Kalıcı Karartılmış PDF Kaydet")
            .set_file_name(&format!("{}_karartilmis.pdf", base_stem))
            .add_filter("PDF (*.pdf)", &["pdf"]);
        if let Some(dir) = app.ws.source_path.as_ref().and_then(|p| p.parent()) {
            dlg = dlg.set_directory(dir);
        }
        if let Some(dst) = dlg.save_file() {
            match app.apply_true_redaction_and_save(dst) {
                Ok(_) => {
                    app.redaction_state.error = None;
                }
                Err(e) => app.redaction_state.error = Some(e),
            }
        }
    }

    if !open || close_now {
        app.redaction_state.open = false;
    }
}

/// Şifreli PDF açma parola istemi modalı (v1.11.0).
fn draw_password_prompt_modal(app: &mut AnvilPressApp, ctx: &egui::Context, pal: &PressPalette) {
    let mut open = true;
    let mut submit = false;
    let mut cancel = false;
    let fname = app
        .password_prompt
        .path
        .as_ref()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("PDF Belgesi")
        .to_string();

    egui::Window::new("Parola Korumalı PDF")
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            ui.set_width(390.0);
            ui.add(
                egui::Label::new(
                    egui::RichText::new(format!(
                        "'{}' dosyası parola ile korunuyor. Açmak için belge parolasını girin.",
                        fname
                    ))
                    .font(regular_font(11.3))
                    .color(pal.text_primary),
                )
                .wrap(),
            );
            ui.add_space(8.0);
            if let Some(ref err) = app.password_prompt.error {
                ui.label(
                    egui::RichText::new(err)
                        .font(bold_font(10.8))
                        .color(pal.danger),
                );
                ui.add_space(4.0);
            }
            let resp = ui.add(
                egui::TextEdit::singleline(&mut app.password_prompt.password_input)
                    .password(!app.password_prompt.show_password)
                    .desired_width(f32::INFINITY)
                    .hint_text("Belge parolası..."),
            );
            if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                submit = true;
            }
            ui.add_space(4.0);
            let show_cb = ui.checkbox(&mut app.password_prompt.show_password, "Parolayı göster");
            if show_cb.hovered() {
                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                let can_unlock = !app.password_prompt.password_input.is_empty();
                ui.add_enabled_ui(can_unlock, |ui| {
                    if fluent_primary_btn(ui, pal.solid_accent_bg(), "Kilidi Aç", 110.0).clicked() {
                        submit = true;
                    }
                });
                ui.add_space(6.0);
                if fluent_secondary_btn(ui, pal, "İptal", 82.0).clicked() {
                    cancel = true;
                }
            });
        });

    if submit && !app.password_prompt.password_input.is_empty() {
        if let Some(path) = app.password_prompt.path.clone() {
            let pw = std::mem::take(&mut app.password_prompt.password_input);
            app.password_prompt.show_password = false;
            app.request_open_pdf_with_password_async(path, pw);
        }
    }
    if !open || cancel {
        app.password_prompt.close_and_clear();
    }
}

/// PDF Şifreleme & İzin Yönetimi (AES-256 / AES-128) penceresi (v1.11.0).
fn draw_security_modal(app: &mut AnvilPressApp, ctx: &egui::Context, pal: &PressPalette) {
    let mut open = true;
    let mut close_now = false;
    let mut do_save_encrypted = false;

    egui::Window::new("PDF Şifreleme & İzin Yönetimi")
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            ui.set_width(450.0);
            ui.add(
                egui::Label::new(
                    egui::RichText::new(
                        "PDF belgesini açılış parolası, sahip parolası ve yazdırma/kopyalama/düzenleme kısıtlamalarıyla şifreli olarak kaydedin.",
                    )
                    .font(regular_font(11.0))
                    .color(pal.text_muted),
                )
                .wrap(),
            );
            if let Some(ref info) = app.security_modal.info {
                ui.add_space(6.0);
                paint_badge(
                    ui,
                    &format!("Mevcut Durum: {}", info.algorithm_label),
                    if info.is_encrypted {
                        pal.active_pill_fill()
                    } else {
                        pal.card_bg
                    },
                    if info.is_encrypted {
                        pal.accent_bright
                    } else {
                        pal.text_muted
                    },
                );
            }
            if let Some(ref err) = app.security_modal.error {
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(err)
                        .font(bold_font(10.8))
                        .color(pal.danger),
                );
            }

            ui.add_space(8.0);
            ui.label(
                egui::RichText::new("Şifreleme Algoritması")
                    .font(bold_font(11.0))
                    .color(pal.text_primary),
            );
            ui.add_space(3.0);
            ui.horizontal(|ui| {
                let r256 = ui.radio_value(
                    &mut app.security_modal.algorithm,
                    PdfEncryptionAlg::Aes256,
                    PdfEncryptionAlg::Aes256.label_tr(),
                );
                if r256.hovered() {
                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                let r128 = ui.radio_value(
                    &mut app.security_modal.algorithm,
                    PdfEncryptionAlg::Aes128,
                    PdfEncryptionAlg::Aes128.label_tr(),
                );
                if r128.hovered() {
                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                }
            });

            ui.add_space(8.0);
            Frame::new()
                .fill(pal.input_bg)
                .stroke(Stroke::new(1.0_f32, pal.border))
                .corner_radius(CornerRadius::same(7))
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.label(
                        egui::RichText::new("Açılış Parolası (Kullanıcı Parolası)")
                            .font(bold_font(10.8))
                            .color(pal.text_primary),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut app.security_modal.user_password)
                            .password(!app.security_modal.show_passwords)
                            .desired_width(f32::INFINITY)
                            .hint_text("Belgeyi açmak için istenecek parola"),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new("Açılış Parolası (Tekrar)")
                            .font(bold_font(10.8))
                            .color(pal.text_primary),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut app.security_modal.confirm_password)
                            .password(!app.security_modal.show_passwords)
                            .desired_width(f32::INFINITY)
                            .hint_text("Açılış parolasını doğrulayın"),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new("İzin / Sahip Parolası (İsteğe bağlı)")
                            .font(bold_font(10.8))
                            .color(pal.text_primary),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut app.security_modal.owner_password)
                            .password(!app.security_modal.show_passwords)
                            .desired_width(f32::INFINITY)
                            .hint_text("Boş bırakılırsa açılış parolası kullanılır"),
                    );
                    ui.add_space(4.0);
                    let show_cb = ui.checkbox(
                        &mut app.security_modal.show_passwords,
                        "Parolaları göster",
                    );
                    if show_cb.hovered() {
                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                });

            ui.add_space(8.0);
            ui.label(
                egui::RichText::new("Belge İzin Kısıtlamaları")
                    .font(bold_font(11.0))
                    .color(pal.text_primary),
            );
            ui.add_space(3.0);
            for (flag, label) in [
                (&mut app.security_modal.allow_print, "Yazdırmaya izin ver"),
                (
                    &mut app.security_modal.allow_copy,
                    "Metin ve görsel kopyalamaya izin ver",
                ),
                (
                    &mut app.security_modal.allow_modify,
                    "Belge içeriğini ve sayfaları değiştirmeye izin ver",
                ),
                (
                    &mut app.security_modal.allow_annotate,
                    "Not ekleme ve form doldurmaya izin ver",
                ),
            ] {
                let cb = ui.checkbox(flag, label);
                if cb.hovered() {
                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                }
            }

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.add_enabled_ui(app.ws.is_open() && app.busy_label.is_none(), |ui| {
                    if fluent_primary_btn(
                        ui,
                        pal.solid_accent_bg(),
                        "Şifreli PDF Olarak Kaydet",
                        196.0,
                    )
                    .clicked()
                    {
                        do_save_encrypted = true;
                    }
                });
                ui.add_space(6.0);
                if fluent_secondary_btn(ui, pal, "Kapat", 78.0).clicked() {
                    close_now = true;
                }
            });
        });

    if do_save_encrypted {
        let mut u_pw = app.security_modal.user_password.clone();
        let mut c_pw = app.security_modal.confirm_password.clone();
        let mut o_pw = app.security_modal.owner_password.clone();
        if u_pw.trim().is_empty() && o_pw.trim().is_empty() {
            app.security_modal.error =
                Some("En az bir açılış veya sahip parolası girmelisiniz (yalnızca boşluk olamaz).".to_string());
        } else if (!u_pw.is_empty() && u_pw.trim().is_empty())
            || (!o_pw.is_empty() && o_pw.trim().is_empty())
        {
            app.security_modal.error =
                Some("Parola yalnızca boşluk karakterlerinden oluşamaz.".to_string());
        } else if !u_pw.is_empty() && u_pw != c_pw {
            app.security_modal.error =
                Some("Açılış parolaları eşleşmiyor. Lütfen kontrol edin.".to_string());
        } else if app.security_modal.algorithm == PdfEncryptionAlg::Aes128
            && (!u_pw.is_ascii() || !o_pw.is_ascii())
        {
            app.security_modal.error = Some(
                "AES-128 (PDF 1.7) yalnızca ASCII karakterli parolaları destekler; Türkçe parola için AES-256 (PDF 2.0) seçin."
                    .to_string(),
            );
        } else {
            app.security_modal.error = None;
            let base_stem = app
                .ws
                .source_path
                .as_ref()
                .and_then(|p| p.file_stem())
                .and_then(|s| s.to_str())
                .unwrap_or("AnvilPress_Belge");
            let mut dlg = rfd::FileDialog::new()
                .set_title("Şifreli PDF Kaydet")
                .set_file_name(&format!("{}_sifreli.pdf", base_stem))
                .add_filter("PDF (*.pdf)", &["pdf"]);
            if let Some(dir) = app.ws.source_path.as_ref().and_then(|p| p.parent()) {
                dlg = dlg.set_directory(dir);
            }
            if let Some(target) = dlg.save_file() {
                let cfg = PdfSecurityConfig {
                    user_password: std::mem::take(&mut u_pw),
                    owner_password: std::mem::take(&mut o_pw),
                    algorithm: app.security_modal.algorithm,
                    allow_print: app.security_modal.allow_print,
                    allow_copy: app.security_modal.allow_copy,
                    allow_modify: app.security_modal.allow_modify,
                    allow_annotate: app.security_modal.allow_annotate,
                };
                app.request_encrypt_pdf_async(cfg, target);
            }
        }
        zeroize_string(&mut u_pw);
        zeroize_string(&mut c_pw);
        zeroize_string(&mut o_pw);
    }

    if !open || close_now {
        app.security_modal.close_and_clear();
    }
}

/// PDF Yer İmleri (/Outlines) Düzenleyici & Otomatik İçindekiler penceresi (v1.6.0).
fn draw_bookmarks_modal(app: &mut AnvilPressApp, ctx: &egui::Context, pal: &PressPalette) {
    let mut open = true;
    let mut close_now = false;
    let mut jump_target: Option<usize> = None;
    let mut move_up_idx: Option<usize> = None;
    let mut move_down_idx: Option<usize> = None;
    let mut delete_idx: Option<usize> = None;
    let mut do_auto_gen = false;
    let mut do_apply_ws = false;
    let mut do_save_pdf = false;

    let total_pages = app.ws.page_count().max(1);

    egui::Window::new("Yer İmleri Düzenleyici (/Outlines)")
        .open(&mut open)
        .collapsible(false)
        .resizable(true)
        .default_size([560.0, 520.0])
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            ui.set_min_width(500.0);

            ui.horizontal_wrapped(|ui| {
                paint_badge(
                    ui,
                    &format!("{} yer imi", app.bookmarks_state.items.len()),
                    pal.btn_active_bg,
                    pal.accent_bright,
                );
                if fluent_secondary_btn(ui, pal, "Otomatik İçindekiler Üret", 180.0).clicked() {
                    do_auto_gen = true;
                }
                if !app.bookmarks_state.items.is_empty()
                    && fluent_secondary_btn(ui, pal, "Tümünü Temizle", 118.0).clicked()
                {
                    app.bookmarks_state.items.clear();
                }
            });
            ui.add_space(8.0);

            if let Some(ref err) = app.bookmarks_state.error {
                ui.label(
                    egui::RichText::new(err)
                        .font(regular_font(10.8))
                        .color(pal.danger),
                );
                ui.add_space(4.0);
            }

            // Yeni yer imi ekleme satırı
            Frame::new()
                .fill(pal.input_bg)
                .stroke(Stroke::new(1.0_f32, pal.border))
                .corner_radius(CornerRadius::same(7))
                .inner_margin(Margin::symmetric(10, 7))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width() - 4.0);
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut app.bookmarks_state.new_title)
                                .desired_width(220.0)
                                .hint_text("Yeni yer imi başlığı..."),
                        );
                        ui.label("Sayfa:");
                        app.bookmarks_state.new_page_1based =
                            app.bookmarks_state.new_page_1based.clamp(1, total_pages);
                        ui.add(
                            egui::DragValue::new(&mut app.bookmarks_state.new_page_1based)
                                .range(1..=total_pages),
                        );
                        ui.label("Düzey:");
                        ui.add(
                            egui::DragValue::new(&mut app.bookmarks_state.new_level).range(0..=3),
                        );
                        let can_add = !app.bookmarks_state.new_title.trim().is_empty();
                        ui.add_enabled_ui(can_add, |ui| {
                            if fluent_primary_btn(ui, pal.accent, "Ekle", 58.0).clicked() {
                                let title = app.bookmarks_state.new_title.trim().to_string();
                                let pg = app
                                    .bookmarks_state
                                    .new_page_1based
                                    .saturating_sub(1)
                                    .min(total_pages.saturating_sub(1));
                                let lv = app.bookmarks_state.new_level;
                                app.bookmarks_state.items.push(PdfBookmarkItem {
                                    title,
                                    page_index: pg,
                                    level: lv,
                                });
                                app.bookmarks_state.new_title.clear();
                            }
                        });
                    });
                });

            ui.add_space(8.0);

            if app.bookmarks_state.items.is_empty() {
                Frame::new()
                    .fill(pal.input_bg)
                    .stroke(Stroke::new(1.0_f32, pal.border))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(14))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width() - 4.0);
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(
                                    "Henüz yer imi yok. Yukarıdan geçerli sayfaya yeni yer imi ekleyebilir veya 'Otomatik İçindekiler Üret' düğmesiyle sayfa başlıklarını tarayabilirsiniz.",
                                )
                                .font(regular_font(11.0))
                                .color(pal.text_muted),
                            )
                            .wrap(),
                        );
                    });
            } else {
                let len = app.bookmarks_state.items.len();
                let scroll_h = (ui.available_height() - 56.0).clamp(180.0, 320.0);
                egui::ScrollArea::vertical()
                    .id_salt("ap_bookmarks_editor_scroll")
                    .max_height(scroll_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for (idx, item) in app.bookmarks_state.items.iter_mut().enumerate() {
                            let indent = (item.level as f32 * 16.0).min(48.0);
                            Frame::new()
                                .fill(pal.input_bg)
                                .stroke(Stroke::new(1.0_f32, pal.border))
                                .corner_radius(CornerRadius::same(6))
                                .inner_margin(Margin::symmetric(8, 5))
                                .show(ui, |ui| {
                                    ui.set_min_width(ui.available_width() - 4.0);
                                    ui.horizontal(|ui| {
                                        if indent > 0.0 {
                                            ui.add_space(indent);
                                        }
                                        ui.push_id(("bm_title", idx), |ui| {
                                            ui.add(
                                                egui::TextEdit::singleline(&mut item.title)
                                                    .desired_width((220.0 - indent).max(120.0)),
                                            );
                                        });
                                        let mut pg1 = item.page_index + 1;
                                        ui.push_id(("bm_pg", idx), |ui| {
                                            if ui
                                                .add(
                                                    egui::DragValue::new(&mut pg1)
                                                        .prefix("s.")
                                                        .range(1..=total_pages),
                                                )
                                                .changed()
                                            {
                                                item.page_index = pg1.saturating_sub(1);
                                            }
                                        });

                                        let go_r = ui.small_button("Git");
                                        if go_r.hovered() {
                                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                        }
                                        if go_r.on_hover_text("Bu sayfaya atla").clicked() {
                                            jump_target = Some(item.page_index);
                                        }

                                        let out_r = ui.small_button("←");
                                        if out_r.hovered() {
                                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                        }
                                        if out_r.on_hover_text("Düzeyi azalt").clicked() {
                                            item.level = item.level.saturating_sub(1);
                                        }

                                        let ind_r = ui.small_button("→");
                                        if ind_r.hovered() {
                                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                        }
                                        if ind_r.on_hover_text("Alt başlık yap").clicked() {
                                            item.level = (item.level + 1).min(4);
                                        }

                                        let up_r = ui
                                            .add_enabled(idx > 0, egui::Button::new("↑").small());
                                        if up_r.hovered() {
                                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                        }
                                        if up_r.on_hover_text("Yukarı taşı").clicked() {
                                            move_up_idx = Some(idx);
                                        }

                                        let dn_r = ui.add_enabled(
                                            idx + 1 < len,
                                            egui::Button::new("↓").small(),
                                        );
                                        if dn_r.hovered() {
                                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                        }
                                        if dn_r.on_hover_text("Aşağı taşı").clicked() {
                                            move_down_idx = Some(idx);
                                        }

                                        let del_r = ui.small_button("Sil");
                                        if del_r.hovered() {
                                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                        }
                                        if del_r.clicked() {
                                            delete_idx = Some(idx);
                                        }
                                    });
                                });
                            ui.add_space(4.0);
                        }
                    });
            }

            ui.add_space(10.0);
            ui.horizontal_wrapped(|ui| {
                ui.add_enabled_ui(app.ws.is_open(), |ui| {
                    if fluent_primary_btn(ui, pal.accent, "Yer İmlerini PDF'e Kaydet", 184.0)
                        .clicked()
                    {
                        do_save_pdf = true;
                    }
                    ui.add_space(4.0);
                    if fluent_secondary_btn(ui, pal, "Belgeye Uygula", 118.0).clicked() {
                        do_apply_ws = true;
                    }
                });
                ui.add_space(4.0);
                if fluent_secondary_btn(ui, pal, "Kapat", 74.0).clicked() {
                    close_now = true;
                }
            });
        });

    if let Some(pg) = jump_target {
        app.jump_to_page(pg);
    }
    if let Some(i) = move_up_idx {
        if i > 0 && i < app.bookmarks_state.items.len() {
            app.bookmarks_state.items.swap(i - 1, i);
        }
    }
    if let Some(i) = move_down_idx {
        if i + 1 < app.bookmarks_state.items.len() {
            app.bookmarks_state.items.swap(i, i + 1);
        }
    }
    if let Some(i) = delete_idx {
        if i < app.bookmarks_state.items.len() {
            app.bookmarks_state.items.remove(i);
        }
    }
    if do_auto_gen {
        app.auto_generate_bookmarks();
    }
    if do_apply_ws {
        match app.apply_bookmarks_to_workspace() {
            Ok(()) => app.bookmarks_state.error = None,
            Err(e) => app.bookmarks_state.error = Some(e),
        }
    } else if do_save_pdf {
        let base_stem = app
            .ws
            .source_path
            .as_ref()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .unwrap_or("AnvilPress_Belge");
        let mut dlg = rfd::FileDialog::new()
            .set_title("Yer İmleri Eklenmiş PDF Kaydet")
            .set_file_name(&format!("{}_yerimleri.pdf", base_stem))
            .add_filter("PDF (*.pdf)", &["pdf"]);
        if let Some(dir) = app.ws.source_path.as_ref().and_then(|p| p.parent()) {
            dlg = dlg.set_directory(dir);
        }
        if let Some(dst) = dlg.save_file() {
            match app.save_bookmarks_to_file(dst) {
                Ok(()) => {
                    app.bookmarks_state.error = None;
                    close_now = true;
                }
                Err(e) => app.bookmarks_state.error = Some(e),
            }
        }
    }

    if !open || close_now {
        app.bookmarks_state.open = false;
    }
}

/// Sorun Bildir / Geri Bildirim penceresi (v1.6.0).
fn draw_feedback_modal(app: &mut AnvilPressApp, ctx: &egui::Context, pal: &PressPalette) {
    let mut open = true;
    let mut close_now = false;
    let mut open_github = false;
    let mut copy_report = false;
    let mut save_md = false;

    let sys_info = FeedbackSystemInfo {
        app_version: CURRENT_VERSION.to_string(),
        os_info: if cfg!(windows) {
            "Windows".to_string()
        } else {
            std::env::consts::OS.to_string()
        },
        theme_label: app.settings.theme.label_tr().to_string(),
        ram_mb: app.ram_mb,
        multisampling: 0,
    };

    egui::Window::new("Sorun Bildir / Geri Bildirim")
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            ui.set_width(500.0);
            ui.add(
                egui::Label::new(
                    egui::RichText::new(
                        "Karşılaştığınız hataları, performans gözlemlerinizi veya yeni özellik önerilerinizi paylaşın.",
                    )
                    .font(regular_font(11.0))
                    .color(pal.text_muted),
                )
                .wrap(),
            );
            ui.add_space(8.0);

            ui.label(egui::RichText::new("Kategori").font(bold_font(11.2)));
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                for &cat in FeedbackCategory::ALL {
                    let active = app.feedback_state.category == cat;
                    let r = ui.add(
                        egui::Button::new(
                            egui::RichText::new(cat.label_tr())
                                .font(if active {
                                    bold_font(10.8)
                                } else {
                                    regular_font(10.8)
                                })
                                .color(if active {
                                    Color32::WHITE
                                } else {
                                    pal.text_primary
                                }),
                        )
                        .fill(if active { pal.solid_accent_bg() } else { pal.input_bg })
                        .stroke(Stroke::new(
                            1.0_f32,
                            if active { pal.accent_bright } else { pal.border },
                        ))
                        .corner_radius(CornerRadius::same(14))
                        .min_size(Vec2::new(86.0, 26.0)),
                    );
                    if r.hovered() {
                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if r.clicked() {
                        app.feedback_state.category = cat;
                    }
                }
            });

            ui.add_space(8.0);
            ui.label(egui::RichText::new("Başlık").font(bold_font(11.2)));
            ui.add_space(2.0);
            ui.add(
                egui::TextEdit::singleline(&mut app.feedback_state.title)
                    .desired_width(f32::INFINITY)
                    .hint_text("Kısa ve açıklayıcı bir başlık yazın..."),
            );

            ui.add_space(8.0);
            ui.label(egui::RichText::new("Açıklama").font(bold_font(11.2)));
            ui.add_space(2.0);
            ui.add(
                egui::TextEdit::multiline(&mut app.feedback_state.description)
                    .desired_rows(5)
                    .desired_width(f32::INFINITY)
                    .hint_text("Adımları, beklenen davranışı veya önerinizi ayrıntılı açıklayın..."),
            );

            ui.add_space(8.0);
            let cb_sys = ui.checkbox(
                &mut app.feedback_state.include_system_info,
                "Sistem bilgilerini otomatik ekle",
            );
            if cb_sys.hovered() {
                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            if app.feedback_state.include_system_info {
                Frame::new()
                    .fill(pal.input_bg)
                    .stroke(Stroke::new(1.0_f32, pal.border))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width() - 4.0);
                        ui.label(
                            egui::RichText::new(format!(
                                "AnvilPress v{} • {} • {} • RAM: {:.1} MB • multisampling={}",
                                sys_info.app_version,
                                sys_info.os_info,
                                sys_info.theme_label,
                                sys_info.ram_mb,
                                sys_info.multisampling
                            ))
                            .font(regular_font(10.0))
                            .color(pal.text_muted),
                        );
                    });
            }

            if let Some((ref msg, is_err)) = app.feedback_state.status {
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(msg)
                        .font(regular_font(10.5))
                        .color(if is_err { pal.danger } else { pal.success }),
                );
            }

            ui.add_space(10.0);
            ui.horizontal_wrapped(|ui| {
                if fluent_primary_btn(ui, pal.accent, "GitHub'da Sorun Aç", 142.0).clicked() {
                    open_github = true;
                }
                if fluent_secondary_btn(ui, pal, "Raporu Kopyala", 118.0).clicked() {
                    copy_report = true;
                }
                if fluent_secondary_btn(ui, pal, "Dosyaya Kaydet (.md)", 142.0).clicked() {
                    save_md = true;
                }
                if fluent_secondary_btn(ui, pal, "Kapat", 68.0).clicked() {
                    close_now = true;
                }
            });
        });

    if open_github {
        let url = build_github_issue_url(
            app.feedback_state.category,
            &app.feedback_state.title,
            &app.feedback_state.description,
            app.feedback_state.include_system_info,
            &sys_info,
        );
        match crate::win_chrome::open_url(&url) {
            Ok(()) => {
                let msg = "GitHub sorun bildirim sayfası tarayıcıda açıldı.".to_string();
                app.feedback_state.status = Some((msg.clone(), false));
                app.status_msg = Some((msg, false));
            }
            Err(e) => {
                app.feedback_state.status = Some((e.clone(), true));
                app.status_msg = Some((e, true));
            }
        }
    } else if copy_report {
        let md = build_feedback_markdown(
            app.feedback_state.category,
            &app.feedback_state.title,
            &app.feedback_state.description,
            app.feedback_state.include_system_info,
            &sys_info,
        );
        ctx.copy_text(md);
        let msg = "Geri bildirim raporu panoya kopyalandı.".to_string();
        app.feedback_state.status = Some((msg.clone(), false));
        app.status_msg = Some((msg, false));
    } else if save_md {
        let md = build_feedback_markdown(
            app.feedback_state.category,
            &app.feedback_state.title,
            &app.feedback_state.description,
            app.feedback_state.include_system_info,
            &sys_info,
        );
        if let Some(dst) = rfd::FileDialog::new()
            .set_title("Geri Bildirim Raporunu Kaydet")
            .set_file_name("AnvilPress_GeriBildirim.md")
            .add_filter("Markdown (*.md)", &["md"])
            .save_file()
        {
            match std::fs::write(&dst, md) {
                Ok(()) => {
                    let msg = format!(
                        "Rapor kaydedildi: {}",
                        dst.file_name().and_then(|s| s.to_str()).unwrap_or("rapor.md")
                    );
                    app.feedback_state.status = Some((msg.clone(), false));
                    app.status_msg = Some((msg, false));
                }
                Err(e) => {
                    let msg = format!("Rapor kaydedilemedi: {}", e);
                    app.feedback_state.status = Some((msg.clone(), true));
                    app.status_msg = Some((msg, true));
                }
            }
        }
    }

    if !open || close_now {
        app.feedback_state.open = false;
    }
}
