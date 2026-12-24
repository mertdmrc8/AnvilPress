//! AnvilPress modalları: İmza çizim tuvali, Dosya Dönüştürücü (Convert), Yazdır (`Ctrl+P`),
//! Ayarlar (5 ortak tema), Sürükle-Bırak Seçimi, Kaydetme Onayı ve PDF komut pencereleri.

use std::path::PathBuf;
use std::sync::Arc;

use egui::{Align2, Color32, CornerRadius, Frame, Margin, Pos2, Rect, Sense, Stroke, Vec2};
use image::codecs::png::PngEncoder;
use image::{ColorType, ImageEncoder};

use crate::app::{AnvilPressApp, CommandModal, ToolMode};
use crate::converter::ConversionKind;
use crate::pdf_engine::{
    parse_page_range, render_stamp_png, CompressionPreset, FormFieldKind, HeaderFooterPos,
};
use crate::print::{dispatch_print_job, PrintRangeMode};
use crate::theme::{
    bold_font, fluent_primary_btn, fluent_secondary_btn, paint_badge, regular_font, PressPalette,
    ThemeMode,
};
use crate::updater::{self, CURRENT_VERSION};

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
                if fluent_secondary_btn(ui, pal, "Vazgeç", 74.0).clicked() {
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
    egui::Window::new("Kaydedilmemiş Değişiklikler")
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            ui.set_width(380.0);
            ui.add(
                egui::Label::new(
                    egui::RichText::new(
                        "Bu PDF belgesinde kaydedilmemiş değişiklikler var. Kapatmadan önce kaydetmek ister misiniz?",
                    )
                    .font(regular_font(12.0))
                    .color(pal.text_primary),
                )
                .wrap(),
            );
            ui.add_space(12.0);
            ui.horizontal_wrapped(|ui| {
                if fluent_primary_btn(ui, pal.accent, "Kaydet ve Kapat", 124.0).clicked() {
                    app.save_pdf_smart();
                    if !app.ws.dirty {
                        app.allow_close_confirmed = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        close_now = true;
                    }
                }
                if fluent_secondary_btn(ui, pal, "Kaydetmeden Kapat", 136.0).clicked() {
                    app.allow_close_confirmed = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    close_now = true;
                }
                if fluent_secondary_btn(ui, pal, "Vazgeç", 76.0).clicked() {
                    close_now = true;
                }
            });
        });
    if !open || close_now {
        app.confirm_close_open = false;
    }
}

fn draw_signature_modal(app: &mut AnvilPressApp, ctx: &egui::Context, pal: &PressPalette) {
    let mut open = true;
    let mut close_now = false;
    let mut apply_sig = false;

    egui::Window::new("İmzanızı Çizin")
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            ui.set_width(520.0);
            ui.label(
                egui::RichText::new("Fare veya kalem ile imzanızı çizin; ardından sayfada yerleştirmek istediğiniz noktaya sürükleyin.")
                    .font(regular_font(11.2))
                    .color(pal.text_muted),
            );
            ui.add_space(8.0);

            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Mürekkep:").font(bold_font(11.0)));
                for (name, rgb) in [
                    ("Siyah", [15u8, 23, 42]),
                    ("Lacivert", [20, 48, 138]),
                    ("Kırmızı", [185, 28, 28]),
                ] {
                    let selected = app.sig_color == rgb;
                    let col = Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
                    let (r, resp) = ui.allocate_exact_size(Vec2::new(66.0, 24.0), Sense::click());
                    if resp.hovered() {
                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    ui.painter().rect_filled(
                        r,
                        CornerRadius::same(6),
                        if selected { pal.btn_active_bg } else { pal.input_bg },
                    );
                    ui.painter().rect_stroke(
                        r,
                        CornerRadius::same(6),
                        Stroke::new(
                            if selected { 1.5_f32 } else { 1.0_f32 },
                            if selected { pal.accent_bright } else { pal.border },
                        ),
                        egui::StrokeKind::Inside,
                    );
                    ui.painter()
                        .circle_filled(Pos2::new(r.min.x + 11.0, r.center().y), 4.5, col);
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
                ui.add_space(10.0);
                ui.label(egui::RichText::new("Kalınlık:").font(bold_font(11.0)));
                ui.add(egui::Slider::new(&mut app.sig_width, 1.5..=6.0).show_value(false));
            });
            ui.add_space(8.0);

            let pad_size = Vec2::new(504.0, 176.0);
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
            let guide_y = pad_rect.max.y - 36.0;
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

            let ink_col = Color32::from_rgb(app.sig_color[0], app.sig_color[1], app.sig_color[2]);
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
                    ui.painter().circle_filled(pts[0], app.sig_width * 0.5, ink_col);
                }
            }

            ui.add_space(10.0);
            let has_ink = app.sig_strokes.iter().any(|s| !s.is_empty());
            ui.horizontal(|ui| {
                if fluent_secondary_btn(ui, pal, "Temizle", 88.0).clicked() {
                    app.sig_strokes.clear();
                }
                ui.add_space(6.0);
                if fluent_secondary_btn(ui, pal, "Vazgeç", 84.0).clicked() {
                    close_now = true;
                }
                ui.add_space(6.0);
                ui.add_enabled_ui(has_ink, |ui| {
                    if fluent_primary_btn(ui, pal.accent, "İmzayı Kullan", 122.0).clicked() {
                        apply_sig = true;
                    }
                });
            });
        });

    if apply_sig {
        if let Ok(png) = rasterize_signature_png(&app.sig_strokes, app.sig_color, app.sig_width) {
            app.set_pending_image_bytes(ctx, png, true, [0.62, 0.76, 0.88, 0.86]);
            app.status_msg = Some((
                "İmza hazır — sayfada sürükleyip boyutlandırın, yerleştirmek için Enter'a basın."
                    .into(),
                false,
            ));
        }
        close_now = true;
    }
    if !open || close_now {
        app.signature_modal_open = false;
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
                        ui.add_enabled_ui(ok_pages.is_some(), |ui| {
                            if fluent_primary_btn(ui, pal.accent, "Yazdır", 104.0).clicked() {
                                if let Some(pages) = ok_pages {
                                    match dispatch_print_job(
                                        &app.ws,
                                        &pages,
                                        &app.print_state.selected_printer,
                                        app.print_state.copies,
                                    ) {
                                        Ok(()) => {
                                            app.status_msg = Some((
                                                format!(
                                                    "Yazdırma işi gönderildi ({} sayfa).",
                                                    pages.len()
                                                ),
                                                false,
                                            ));
                                            close_now = true;
                                        }
                                        Err(e) => {
                                            app.print_state.status_msg = Some(e);
                                        }
                                    }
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
                                if ui.small_button("›").clicked()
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
                                if ui.small_button("‹").clicked()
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
            ui.label(
                egui::RichText::new("Arayüz Teması (Anvil ekosistemi ile uyumlu 5 tema)")
                    .font(bold_font(12.5))
                    .color(pal.text_primary),
            );
            ui.add_space(6.0);
            for &mode in ThemeMode::ALL {
                let sel = app.settings.theme == mode;
                let (rect, resp) = ui.allocate_exact_size(Vec2::new(452.0, 42.0), Sense::click());
                if resp.hovered() {
                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                let prev = PressPalette::for_mode(mode);
                ui.painter().rect_filled(
                    rect,
                    CornerRadius::same(7),
                    if sel {
                        pal.btn_active_bg
                    } else if resp.hovered() {
                        pal.btn_hover_bg
                    } else {
                        pal.input_bg
                    },
                );
                ui.painter().rect_stroke(
                    rect,
                    CornerRadius::same(7),
                    Stroke::new(
                        if sel { 1.5_f32 } else { 1.0_f32 },
                        if sel { pal.accent_bright } else { pal.border },
                    ),
                    egui::StrokeKind::Inside,
                );
                let sw = Rect::from_min_size(
                    Pos2::new(rect.min.x + 10.0, rect.center().y - 11.0),
                    Vec2::new(34.0, 22.0),
                );
                ui.painter().rect_filled(sw, CornerRadius::same(4), prev.canvas_bg);
                ui.painter().rect_filled(
                    Rect::from_min_size(sw.min, Vec2::new(34.0, 7.0)),
                    CornerRadius::same(2),
                    prev.title_bg,
                );
                ui.painter().text(
                    Pos2::new(sw.max.x + 10.0, rect.min.y + 14.0),
                    Align2::LEFT_CENTER,
                    mode.label_tr(),
                    bold_font(11.5),
                    pal.text_primary,
                );
                ui.painter().text(
                    Pos2::new(sw.max.x + 10.0, rect.min.y + 29.0),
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
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(format!("AnvilPress v{}", CURRENT_VERSION))
                        .font(bold_font(12.0))
                        .color(pal.accent_bright),
                );
                ui.add_space(8.0);
                if fluent_secondary_btn(ui, pal, "Güncellemeleri Denetle", 156.0).clicked() {
                    app.trigger_update_check(ctx);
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
        CommandModal::Stamp { .. } => "Damga Ekle",
        CommandModal::Watermark { .. } => "Filigran (Watermark) Ekle",
        CommandModal::PageNumbers { .. } => "Sayfa Numarası / Üst-Alt Bilgi",
        CommandModal::DocProperties { .. } => "Belge Özellikleri (Ctrl+D)",
        CommandModal::PageTextViewer { .. } => "Sayfa Metni",
    };

    egui::Window::new(title)
        .open(&mut keep_open)
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            ui.set_width(390.0);
            match &mut modal {
                CommandModal::Rotate { range, angle } => {
                    ui.label("Sayfa aralığı (boş bırakılırsa geçerli sayfa):");
                    ui.text_edit_singleline(range);
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.radio_value(angle, 90, "90° Saat Yönü");
                        ui.radio_value(angle, -90, "90° Ters");
                        ui.radio_value(angle, 180, "180°");
                    });
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if fluent_secondary_btn(ui, pal, "Vazgeç", 80.0).clicked() {
                            close_now = true;
                        }
                        if fluent_primary_btn(ui, pal.accent, "Döndür", 96.0).clicked() {
                            let pages = if range.trim().is_empty() {
                                Ok(vec![app.current_page])
                            } else {
                                parse_page_range(range, total)
                            };
                            match pages.and_then(|p| app.ws.rotate_pages(&p, *angle)) {
                                Ok(()) => {
                                    app.invalidate_textures();
                                    app.modal_error = None;
                                    app.status_msg = Some(("Sayfalar döndürüldü.".into(), false));
                                    close_now = true;
                                }
                                Err(e) => app.modal_error = Some(e),
                            }
                        }
                    });
                }
                CommandModal::Extract { range } => {
                    ui.label(format!("Çıkarılacak sayfa aralığı (1–{}):", total));
                    ui.add(egui::TextEdit::singleline(range).hint_text("ör. 1-3, 5"));
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if fluent_secondary_btn(ui, pal, "Vazgeç", 80.0).clicked() {
                            close_now = true;
                        }
                        ui.add_enabled_ui(!busy, |ui| {
                            if fluent_primary_btn(ui, pal.accent, "PDF Olarak Kaydet...", 152.0)
                                .clicked()
                            {
                                match parse_page_range(range, total) {
                                    Ok(pages) => {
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
                                            app.request_extract_pages_async(pages, dst);
                                            app.modal_error = None;
                                            close_now = true;
                                        }
                                    }
                                    Err(e) => app.modal_error = Some(e),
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
                            if fluent_secondary_btn(ui, pal, "Vazgeç", 80.0).clicked() {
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
                        if fluent_secondary_btn(ui, pal, "Vazgeç", 80.0).clicked() {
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
                        if fluent_secondary_btn(ui, pal, "Vazgeç", 80.0).clicked() {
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
                        if fluent_secondary_btn(ui, pal, "Vazgeç", 80.0).clicked() {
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
                        if fluent_secondary_btn(ui, pal, "Vazgeç", 80.0).clicked() {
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
                        if fluent_secondary_btn(ui, pal, "Vazgeç", 80.0).clicked() {
                            close_now = true;
                        }
                        let rm_btn = egui::Button::new(
                            egui::RichText::new("Kaldır")
                                .font(bold_font(11.5))
                                .color(Color32::WHITE),
                        )
                        .fill(pal.danger)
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
                CommandModal::Stamp {
                    label,
                    subtext,
                    color,
                } => {
                    ui.label("Hazır damga seçin veya kendi metninizi yazın:");
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        for (preset_txt, col) in [
                            ("ONAYLANDI", [22u8, 163, 74]),
                            ("TASLAK", [37, 99, 235]),
                            ("GİZLİ", [220, 38, 38]),
                            ("İNCELENDİ", [124, 58, 237]),
                            ("ACİL", [217, 119, 6]),
                            ("KOPYA", [71, 85, 105]),
                        ] {
                            let selected = label.eq_ignore_ascii_case(preset_txt);
                            let btn = egui::Button::new(
                                egui::RichText::new(preset_txt)
                                    .font(bold_font(10.5))
                                    .color(if selected { Color32::WHITE } else { pal.text_primary }),
                            )
                            .fill(if selected {
                                Color32::from_rgb(col[0], col[1], col[2])
                            } else {
                                pal.input_bg
                            })
                            .stroke(Stroke::new(
                                1.2_f32,
                                Color32::from_rgb(col[0], col[1], col[2]),
                            ))
                            .corner_radius(CornerRadius::same(5));
                            if ui.add(btn).clicked() {
                                *label = preset_txt.to_string();
                                *color = col;
                            }
                        }
                    });
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.label("Damga metni:");
                        ui.add(egui::TextEdit::singleline(label).desired_width(220.0));
                    });
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label("Alt yazı / Tarih:");
                        ui.add(
                            egui::TextEdit::singleline(subtext)
                                .desired_width(205.0)
                                .hint_text("ör. 23.12.2026 (isteğe bağlı)"),
                        );
                    });
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if fluent_secondary_btn(ui, pal, "Vazgeç", 80.0).clicked() {
                            close_now = true;
                        }
                        if fluent_primary_btn(ui, pal.accent, "Sayfaya Yerleştir", 136.0).clicked()
                        {
                            match render_stamp_png(label, *color, subtext) {
                                Ok(png) => {
                                    app.set_pending_image_bytes(
                                        ctx,
                                        png,
                                        false,
                                        [0.25, 0.25, 0.70, 0.40],
                                    );
                                    app.modal_error = None;
                                    close_now = true;
                                }
                                Err(e) => app.modal_error = Some(e),
                            }
                        }
                    });
                }
                CommandModal::Watermark {
                    text,
                    range,
                    opacity,
                    font_size,
                    angle,
                    color,
                } => {
                    ui.horizontal(|ui| {
                        ui.label("Filigran metni:");
                        ui.add(
                            egui::TextEdit::singleline(text)
                                .desired_width(240.0)
                                .hint_text("ör. GİZLİ, TASLAK veya Firma Adı"),
                        );
                    });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label(format!("Sayfalar (1–{}, boş=tümü):", total));
                        ui.add(egui::TextEdit::singleline(range).desired_width(145.0));
                    });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label("Saydamlık:");
                        ui.add(egui::Slider::new(opacity, 0.08..=0.65).show_value(true));
                    });
                    ui.horizontal(|ui| {
                        ui.label("Punto:");
                        ui.add(egui::Slider::new(font_size, 22.0..=96.0).show_value(true));
                    });
                    ui.horizontal(|ui| {
                        ui.label("Açı:");
                        ui.radio_value(angle, 45.0_f32, "45° Çapraz");
                        ui.radio_value(angle, -45.0_f32, "-45°");
                        ui.radio_value(angle, 0.0_f32, "Yatay");
                    });
                    ui.horizontal(|ui| {
                        ui.label("Renk:");
                        for (cname, cval) in [
                            ("Gri", [0.45_f32, 0.48, 0.54]),
                            ("Kırmızı", [0.82, 0.16, 0.18]),
                            ("Lacivert", [0.14, 0.28, 0.68]),
                        ] {
                            let active = (color[0] - cval[0]).abs() < 0.05;
                            if ui.selectable_label(active, cname).clicked() {
                                *color = cval;
                            }
                        }
                    });
                    ui.add_space(6.0);
                    let wm_preview = if text.trim().is_empty() { "TASLAK" } else { text.trim() };
                    let wm_col = Color32::from_rgba_unmultiplied(
                        (color[0] * 255.0) as u8,
                        (color[1] * 255.0) as u8,
                        (color[2] * 255.0) as u8,
                        ((*opacity * 255.0).clamp(40.0, 230.0)) as u8,
                    );
                    egui::Frame::new()
                        .fill(Color32::WHITE)
                        .stroke(Stroke::new(1.0_f32, pal.border))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.set_min_width(340.0);
                            ui.centered_and_justified(|ui| {
                                ui.label(
                                    egui::RichText::new(wm_preview)
                                        .font(crate::pdf_engine::PdfFontChoice::HelveticaBold.preview_font((*font_size * 0.45).clamp(14.0, 28.0)))
                                        .color(wm_col),
                                );
                            });
                        });
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if fluent_secondary_btn(ui, pal, "Vazgeç", 80.0).clicked() {
                            close_now = true;
                        }
                        ui.add_enabled_ui(!busy, |ui| {
                            if fluent_primary_btn(ui, pal.accent, "Filigran Uygula", 132.0)
                                .clicked()
                            {
                                let pages = if range.trim().is_empty() {
                                    Ok((0..total).collect())
                                } else {
                                    parse_page_range(range, total)
                                };
                                match pages {
                                    Ok(p) => {
                                        app.request_watermark_async(
                                            p,
                                            text.clone(),
                                            *font_size,
                                            *opacity,
                                            *color,
                                            *angle,
                                        );
                                        close_now = true;
                                    }
                                    Err(e) => app.modal_error = Some(e),
                                }
                            }
                        });
                    });
                }
                CommandModal::PageNumbers {
                    template,
                    pos,
                    font_size,
                    start_num,
                    skip_first,
                } => {
                    ui.horizontal(|ui| {
                        ui.label("Biçim:");
                        ui.add(
                            egui::TextEdit::singleline(template)
                                .desired_width(240.0)
                                .hint_text("Sayfa {n} / {total}"),
                        );
                    });
                    ui.label(
                        egui::RichText::new("İpucu: {n} geçerli sayfa numarası, {total} toplam sayfa sayısıdır.")
                            .font(regular_font(10.3))
                            .color(pal.text_muted),
                    );
                    ui.add_space(6.0);
                    ui.label("Konum:");
                    ui.horizontal_wrapped(|ui| {
                        for &p in HeaderFooterPos::ALL {
                            ui.radio_value(pos, p, p.label_tr());
                        }
                    });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label("Punto:");
                        ui.add(egui::DragValue::new(font_size).range(8.0..=24.0).speed(0.5));
                        ui.add_space(10.0);
                        ui.label("Başlangıç:");
                        ui.add(egui::DragValue::new(start_num).range(1..=9999));
                    });
                    ui.checkbox(skip_first, "İlk sayfayı (kapak sayfasını) atla");
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if fluent_secondary_btn(ui, pal, "Vazgeç", 80.0).clicked() {
                            close_now = true;
                        }
                        ui.add_enabled_ui(!busy, |ui| {
                            if fluent_primary_btn(ui, pal.accent, "Numaralandır", 120.0).clicked() {
                                app.request_page_numbers_async(
                                    (0..total).collect(),
                                    template.clone(),
                                    *pos,
                                    *font_size,
                                    *start_num,
                                    *skip_first,
                                );
                                close_now = true;
                            }
                        });
                    });
                }
                CommandModal::DocProperties {
                    title,
                    author,
                    subject,
                    keywords,
                    pdf_version,
                    page_count,
                    page_w_mm,
                    page_h_mm,
                    file_bytes,
                } => {
                    let size_lbl = if *file_bytes >= 1_048_576 {
                        format!("{:.2} MB", *file_bytes as f64 / 1_048_576.0)
                    } else {
                        format!("{:.1} KB", *file_bytes as f64 / 1024.0)
                    };
                    Frame::new()
                        .fill(pal.input_bg)
                        .stroke(Stroke::new(1.0_f32, pal.border))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new(format!(
                                    "PDF Sürümü: {}  •  {} sayfa  •  {}",
                                    pdf_version, page_count, size_lbl
                                ))
                                .font(bold_font(11.0))
                                .color(pal.text_primary),
                            );
                            ui.label(
                                egui::RichText::new(format!(
                                    "Sayfa Boyutu: {:.1} × {:.1} mm",
                                    page_w_mm, page_h_mm
                                ))
                                .font(regular_font(10.8))
                                .color(pal.text_muted),
                            );
                        });
                    ui.add_space(8.0);
                    egui::Grid::new("ap_meta_grid")
                        .num_columns(2)
                        .spacing([10.0, 6.0])
                        .show(ui, |ui| {
                            ui.label("Başlık:");
                            ui.add(egui::TextEdit::singleline(title).desired_width(248.0));
                            ui.end_row();
                            ui.label("Yazar:");
                            ui.add(egui::TextEdit::singleline(author).desired_width(248.0));
                            ui.end_row();
                            ui.label("Konu:");
                            ui.add(egui::TextEdit::singleline(subject).desired_width(248.0));
                            ui.end_row();
                            ui.label("Anahtar kelimeler:");
                            ui.add(egui::TextEdit::singleline(keywords).desired_width(248.0));
                            ui.end_row();
                        });
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if fluent_secondary_btn(ui, pal, "Kapat", 80.0).clicked() {
                            close_now = true;
                        }
                        ui.add_enabled_ui(!busy, |ui| {
                            if fluent_primary_btn(ui, pal.accent, "Üst Veriyi Kaydet", 136.0)
                                .clicked()
                            {
                                app.request_update_metadata_async(
                                    title.clone(),
                                    author.clone(),
                                    subject.clone(),
                                    keywords.clone(),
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
                                                .color(if changed {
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
                                        ui.label(
                                            egui::RichText::new(title)
                                                .font(bold_font(10.5))
                                                .color(pal.text_muted),
                                        );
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
                                                ui.painter().text(
                                                    img_box.center(),
                                                    Align2::CENTER_CENTER,
                                                    "Sayfa hazırlanıyor...",
                                                    regular_font(10.5),
                                                    pal.text_muted,
                                                );
                                            }
                                        } else {
                                            ui.painter().text(
                                                img_box.center(),
                                                Align2::CENTER_CENTER,
                                                "Sayfa hazırlanıyor...",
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
        app.compare_state.open = false;
    }
}

/// PDF AcroForm alan doldurma ve düzleştirme (salt-okunur) penceresi (v1.5.0).
fn draw_form_fill_modal(app: &mut AnvilPressApp, ctx: &egui::Context, pal: &PressPalette) {
    let mut open = true;
    let mut close_now = false;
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
                                    }
                                });
                            ui.add_space(6.0);
                        }
                    });
            }

            ui.add_space(10.0);
            let can_save = !app.form_fill_state.fields.is_empty() && !app.form_fill_state.saving;
            ui.horizontal_wrapped(|ui| {
                ui.add_enabled_ui(can_save, |ui| {
                    if fluent_primary_btn(ui, pal.accent, "Doldurulmuş Kaydet", 142.0).clicked() {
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
