//! AnvilPress kapsamlı birim, PDF motoru, dönüştürücü, WCAG kontrast, duyarlı UI ve stres testleri.

use std::time::Instant;

use egui::{Color32, Event, Modifiers, Pos2, RawInput, Rect, Vec2};

use crate::app::AnvilPressApp;
use crate::converter::{
    export_images_to_pdf, export_pdf_to_docx, export_pdf_to_images_zip, export_pdf_to_txt,
};
use crate::modals::rasterize_signature_png;
use crate::pdf_engine::{create_sample_pdf, parse_page_range, PdfWorkspace};
use crate::print::{PrintRangeMode, PrintState};
use crate::theme::{PressPalette, ThemeMode};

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

fn contrast(a: Color32, b: Color32) -> f64 {
    let l1 = rel_lum(a).max(rel_lum(b));
    let l2 = rel_lum(a).min(rel_lum(b));
    (l1 + 0.05) / (l2 + 0.05)
}

fn run_frame(app: &mut AnvilPressApp, ctx: &egui::Context, vp: Vec2, events: Vec<Event>) {
    let input = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vp)),
        events,
        ..Default::default()
    };
    let out = ctx.run(input, |c| app.render_frame(c));
    let _ = ctx.tessellate(out.shapes, out.pixels_per_point);
}

#[test]
fn test_embedded_icon_and_wcag_contrast_all_5_themes() {
    let img = image::load_from_memory(crate::PRESS_ICON_PNG).expect("PNG simge geçerli olmalı");
    assert_eq!(img.width(), 256);
    assert_eq!(img.height(), 256);

    for &mode in ThemeMode::ALL {
        let p = PressPalette::for_mode(mode);
        let c_card = contrast(p.text_primary, p.card_bg);
        assert!(
            c_card >= 4.5,
            "{:?} kart kontrastı WCAG AA (>=4.5) altında: {:.2}",
            mode,
            c_card
        );
        let top_fg = if p.dark || mode.has_light_title_bar() {
            p.text_primary
        } else {
            Color32::WHITE
        };
        let c_top = contrast(top_fg, p.title_bg);
        assert!(
            c_top >= 4.5,
            "{:?} başlık kontrastı WCAG AA (>=4.5) altında: {:.2}",
            mode,
            c_top
        );
    }
}

#[test]
fn test_pdf_engine_full_page_edit_annotate_undo_redo_lifecycle() {
    let pdf1 = create_sample_pdf(&["AnvilPress Sayfa Bir — Istanbul", "Ikinci Sayfa Metni"])
        .expect("Örnek PDF üretilmeli");
    let pdf2 = create_sample_pdf(&["Eklenen Ucuncu Sayfa"]).expect("Ek PDF üretilmeli");

    let mut ws = PdfWorkspace::default();
    ws.open_bytes(pdf1, None).expect("PDF açılmalı");
    assert_eq!(ws.page_count(), 2);

    // 1. Hayro ile gerçek piksel render
    let (w, h, rgba) = ws.render_page_rgba(0, 600).expect("Sayfa render edilmeli");
    assert!(w >= 300 && h >= 400);
    assert_eq!(rgba.len(), w * h * 4);

    // 2. Boş sayfa ekleme + PDF birleştirme + sıralama + döndürme + kırpma
    let new_idx = ws.insert_blank_page(0).expect("Boş sayfa eklenmeli");
    assert_eq!(new_idx, 1);
    assert_eq!(ws.page_count(), 3);

    let added = ws.merge_pdf_byte_list(&[pdf2], None).expect("Birleştirme çalışmalı");
    assert_eq!(added, 1);
    assert_eq!(ws.page_count(), 4);

    ws.reorder_page(3, 0).expect("Sıralama çalışmalı");
    ws.rotate_pages(&[0], 90).expect("Döndürme çalışmalı");
    let (rw, rh) = ws.page_sizes[0];
    assert!(rw > rh, "90 derece dönen A4 yatay boyutlu olmalı!");

    ws.crop_page(1, [0.1, 0.1, 0.9, 0.9]).expect("Kırpma çalışmalı");

    // 3. Metin ekleme, vurgulama, kalıcı karartma, yapışkan not, şeffaf imza ekleme
    ws.add_text_overlay(1, [0.1, 0.2, 0.6, 0.3], "Yeni Not Metni", 14.0, [0.1, 0.1, 0.1], true)
        .expect("Metin eklenmeli");
    ws.add_highlight(1, [0.1, 0.35, 0.5, 0.42], [1.0, 0.9, 0.2])
        .expect("Vurgulama eklenmeli");
    ws.add_sticky_note(1, [0.2, 0.5], "Kontrol edilecek paragraf")
        .expect("Not eklenmeli");
    assert_eq!(ws.list_page_notes(1).len(), 1);
    ws.redact_area(1, [0.18, 0.48, 0.3, 0.58])
        .expect("Kalıcı karartma çalışmalı");
    assert_eq!(
        ws.list_page_notes(1).len(),
        0,
        "Kalıcı karartma kesişen notu silmeli!"
    );

    let sig_png = rasterize_signature_png(&[vec![[0.1, 0.5], [0.9, 0.5]]], [15, 23, 42], 3.0)
        .expect("İmza PNG üretilmeli");
    ws.add_image_overlay(1, [0.55, 0.75, 0.85, 0.88], &sig_png)
        .expect("Şeffaf imza yerleştirilmeli");

    // 4. Arama, çıkarma, bölme ve sayfa silme + Undo/Redo
    let hits = ws.search_text("istanbul");
    assert!(!hits.is_empty(), "Türkçe büyük/küçük harf duyarsız arama eşleşmeli!");

    let extracted = ws.extract_pages_bytes(&[0, 1]).expect("Çıkarma çalışmalı");
    let mut check_ws = PdfWorkspace::default();
    check_ws.open_bytes(extracted, None).unwrap();
    assert_eq!(check_ws.page_count(), 2);

    let zip_bytes = ws.split_pages_zip(&[vec![0, 1], vec![2, 3]]).expect("Bölme ZIP çalışmalı");
    assert!(zip_bytes.len() > 100);

    ws.delete_pages(&[3]).expect("Sayfa silme çalışmalı");
    assert_eq!(ws.page_count(), 3);
    assert!(ws.can_undo());
    ws.undo().expect("Undo çalışmalı");
    assert_eq!(ws.page_count(), 4);
    assert!(ws.can_redo());
    ws.redo().expect("Redo çalışmalı");
    assert_eq!(ws.page_count(), 3);
}

#[test]
fn test_converters_docx_txt_png_jpeg_and_images_to_pdf() {
    let dir = tempfile::tempdir().unwrap();
    let pdf_bytes = create_sample_pdf(&["AnvilPress Donusturucu Testi", "Ikinci Sayfa"]).unwrap();
    let mut ws = PdfWorkspace::default();
    ws.open_bytes(pdf_bytes, None).unwrap();

    let txt = dir.path().join("out.txt");
    export_pdf_to_txt(&ws, &txt).unwrap();
    assert!(std::fs::read_to_string(&txt).unwrap().contains("AnvilPress"));

    let docx = dir.path().join("out.docx");
    export_pdf_to_docx(&ws, &docx).unwrap();
    assert!(docx.metadata().unwrap().len() > 200);

    let png_zip = dir.path().join("out_png.zip");
    export_pdf_to_images_zip(&ws, &png_zip, false).unwrap();
    assert!(png_zip.metadata().unwrap().len() > 500);

    let jpg_zip = dir.path().join("out_jpg.zip");
    export_pdf_to_images_zip(&ws, &jpg_zip, true).unwrap();
    assert!(jpg_zip.metadata().unwrap().len() > 500);

    // Görseller -> PDF
    let img_path = dir.path().join("sig.png");
    let png = rasterize_signature_png(&[vec![[0.1, 0.2], [0.8, 0.8]]], [20, 48, 138], 3.0).unwrap();
    std::fs::write(&img_path, png).unwrap();
    let out_pdf = dir.path().join("from_img.pdf");
    export_images_to_pdf(&[img_path], &out_pdf).unwrap();
    let mut img_ws = PdfWorkspace::default();
    img_ws.open_file(&out_pdf).unwrap();
    assert_eq!(img_ws.page_count(), 1);
}

#[test]
fn test_page_range_parser_and_print_range_modes() {
    assert_eq!(parse_page_range("1-3, 5", 6).unwrap(), vec![0, 1, 2, 4]);
    assert_eq!(parse_page_range("", 4).unwrap(), vec![0, 1, 2, 3]);
    assert!(parse_page_range("0-2", 5).is_err());
    assert!(parse_page_range("2-8", 5).is_err());

    let mut ps = PrintState::default();
    ps.range_mode = PrintRangeMode::Current;
    assert_eq!(ps.resolved_pages(5, 2).unwrap(), vec![2]);
    ps.range_mode = PrintRangeMode::Custom;
    ps.custom_range = "2-4".into();
    assert_eq!(ps.resolved_pages(5, 0).unwrap(), vec![1, 2, 3]);
}

#[test]
fn test_responsive_ui_all_widths_themes_ctrl_wheel_zoom_and_modals() {
    let ctx = egui::Context::default();
    let mut app = AnvilPressApp::new(&ctx, None);
    let pdf = create_sample_pdf(&["Sayfa 1 — AnvilPress UI Testi", "Sayfa 2"]).unwrap();
    app.ws.open_bytes(pdf, None).unwrap();
    app.status_msg = Some(("Uzun bildirim şeridi testi — tüm genişliklerde sabit kalmalı.".into(), false));

    for w in [820.0_f32, 1024.0, 1280.0, 1440.0] {
        for &tm in ThemeMode::ALL {
            app.settings.theme = tm;
            run_frame(&mut app, &ctx, Vec2::new(w, 700.0), vec![]);
            let (l, r) = app.last_top_bar_bounds;
            assert!(l <= r + 1.0, "Üst çubuk çakıştı! w={}, theme={:?}", w, tm);
            if let Some(br) = app.last_banner_rect {
                assert!(
                    (22.0..=92.0).contains(&br.height()),
                    "Bildirim şeridi yüksekliği bozuldu: {}",
                    br.height()
                );
            }
        }
    }

    // Ctrl + MouseWheel: kesin ±%10 ayrık yakınlaştırma
    app.zoom_fit = false;
    app.zoom_scale = 1.0;
    let wheel_up = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 760.0))),
        modifiers: Modifiers::CTRL,
        events: vec![Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: Vec2::new(0.0, 1.0),
            modifiers: Modifiers::CTRL,
        }],
        ..Default::default()
    };
    let _ = ctx.run(wheel_up, |c| app.render_frame(c));
    assert!(
        (app.zoom_scale - 1.10).abs() < 0.001,
        "Ctrl+Wheel tek tık +%10 olmalı, gerçek={}",
        app.zoom_scale
    );

    // Modallar çökmeden açılıp çizilmeli
    app.convert_modal_open = true;
    run_frame(&mut app, &ctx, Vec2::new(1280.0, 760.0), vec![]);
    app.convert_modal_open = false;

    app.signature_modal_open = true;
    run_frame(&mut app, &ctx, Vec2::new(1280.0, 760.0), vec![]);
    app.signature_modal_open = false;

    app.print_state.open_for_doc(0);
    run_frame(&mut app, &ctx, Vec2::new(1280.0, 760.0), vec![]);
    app.print_state.open = false;

    app.settings_modal_open = true;
    run_frame(&mut app, &ctx, Vec2::new(1280.0, 760.0), vec![]);
    app.settings_modal_open = false;
}

#[test]
fn test_stress_30_page_pdf_render_and_resize_sweep() {
    let ctx = egui::Context::default();
    let mut app = AnvilPressApp::new(&ctx, None);
    let pages: Vec<String> = (1..=30)
        .map(|i| format!("AnvilPress Stres Sayfa {} — Istanbul Raporu 2026", i))
        .collect();
    let refs: Vec<&str> = pages.iter().map(|s| s.as_str()).collect();
    let pdf = create_sample_pdf(&refs).unwrap();
    app.ws.open_bytes(pdf, None).unwrap();

    let mut times_ms = Vec::with_capacity(40);
    for i in 0..40 {
        app.current_page = i % 30;
        let w = 840.0 + (i as f32) * 20.0;
        let t0 = Instant::now();
        run_frame(&mut app, &ctx, Vec2::new(w, 720.0), vec![]);
        times_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    times_ms.sort_by(|a, b| a.total_cmp(b));
    let p50 = times_ms[times_ms.len() / 2];
    let p95 = times_ms[(times_ms.len() * 95) / 100];
    let rss_mb = memory_stats::memory_stats()
        .map(|m| m.physical_mem as f64 / (1024.0 * 1024.0))
        .unwrap_or(0.0);
    println!(
        "[ANVILPRESS STRESS 30 PAGES × 40 FRAMES] p50={:.2}ms | p95={:.2}ms | RSS={:.1}MB",
        p50, p95, rss_mb
    );
    assert!(rss_mb < 400.0, "RAM tüketimi yüksek: {:.1} MB", rss_mb);
}
