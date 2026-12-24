//! AnvilPress kapsamlı birim, PDF motoru, gerçek kalıcı karartma, 240+ MB katalog testi,
//! sürükle-bırak güvenliği, WCAG kontrast, duyarlı UI ve stres testleri.

use std::path::PathBuf;
use std::time::Instant;

use egui::{Color32, Event, Modifiers, Pos2, RawInput, Rect, Vec2};

use crate::app::{sanitize_norm_rect, AnvilPressApp};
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
    0.2126 * ch(c.r()) + 0.7152 * ch(c.g()) + 0.722 * 0.0 + 0.0722 * ch(c.b())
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
fn test_pdf_engine_full_page_edit_true_redaction_undo_redo() {
    let pdf1 = create_sample_pdf(&[
        "AnvilPress Sayfa Bir — Istanbul GizliBilgi123",
        "Ikinci Sayfa Metni",
    ])
    .expect("Örnek PDF üretilmeli");
    let pdf2 = create_sample_pdf(&["Eklenen Ucuncu Sayfa"]).expect("Ek PDF üretilmeli");

    let mut ws = PdfWorkspace::default();
    ws.open_bytes(pdf1, None).expect("PDF açılmalı");
    assert_eq!(ws.page_count(), 2);

    let (w, h, rgba) = ws.render_page_rgba(0, 600).expect("Sayfa render edilmeli");
    assert!(w >= 300 && h >= 400);
    assert_eq!(rgba.len(), w * h * 4);

    let new_idx = ws.insert_blank_page(0).expect("Boş sayfa eklenmeli");
    assert_eq!(new_idx, 1);
    assert_eq!(ws.page_count(), 3);

    let added = ws
        .merge_pdf_byte_list(&[pdf2], None)
        .expect("Birleştirme çalışmalı");
    assert_eq!(added, 1);
    assert_eq!(ws.page_count(), 4);

    ws.reorder_page(3, 0).expect("Sıralama çalışmalı");
    ws.rotate_pages(&[0], 90).expect("Döndürme çalışmalı");
    let (rw, rh) = ws.page_sizes[0];
    assert!(rw > rh, "90 derece dönen A4 yatay boyutlu olmalı!");

    ws.crop_page(1, [0.1, 0.1, 0.9, 0.9])
        .expect("Kırpma çalışmalı");

    // Metin ekleme, vurgulama, UTF-16BE Türkçe yapışkan not
    ws.add_text_overlay(
        1,
        [0.1, 0.2, 0.6, 0.3],
        "Yeni Not Metni",
        14.0,
        [0.1, 0.1, 0.1],
        true,
    )
    .expect("Metin eklenmeli");
    ws.add_highlight(1, [0.1, 0.35, 0.5, 0.42], [1.0, 0.9, 0.2])
        .expect("Vurgulama eklenmeli");
    ws.add_sticky_note(1, [0.2, 0.5], "Türkçe Öğe Şifre Kontrolü")
        .expect("Not eklenmeli");
    let notes = ws.list_page_notes(1);
    assert_eq!(notes.len(), 1);
    assert_eq!(
        notes[0].content, "Türkçe Öğe Şifre Kontrolü",
        "UTF-16BE Türkçe not birebir okunmalı!"
    );

    // Gerçek Kalıcı Karartma (C6): altındaki seçilebilir metin TAMAMEN silinmeli!
    assert!(!ws.search_text("GizliBilgi123").is_empty());
    ws.redact_area(1, [0.05, 0.05, 0.95, 0.6])
        .expect("Kalıcı karartma çalışmalı");
    assert!(
        ws.search_text("GizliBilgi123").is_empty(),
        "C6 GÜVENLİK: Karartılan sayfadaki metin asla arama/kopyalama ile sızmamalı!"
    );
    assert_eq!(ws.list_page_notes(1).len(), 0);

    let sig_png = rasterize_signature_png(&[vec![[0.1, 0.5], [0.9, 0.5]]], [15, 23, 42], 3.0)
        .expect("İmza PNG üretilmeli");
    ws.add_image_overlay(1, [0.55, 0.75, 0.85, 0.88], &sig_png)
        .expect("Şeffaf imza yerleştirilmeli");

    let extracted = ws.extract_pages_bytes(&[0, 1]).expect("Çıkarma çalışmalı");
    let mut check_ws = PdfWorkspace::default();
    check_ws.open_bytes(extracted, None).unwrap();
    assert_eq!(check_ws.page_count(), 2);

    let zip_bytes = ws
        .split_pages_zip(&[vec![0, 1], vec![2, 3]])
        .expect("Bölme ZIP çalışmalı");
    assert!(zip_bytes.len() > 100);

    ws.delete_pages(&[3]).expect("Sayfa silme çalışmalı");
    assert_eq!(ws.page_count(), 3);
    ws.undo().expect("Undo çalışmalı");
    assert_eq!(ws.page_count(), 4);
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

    // Şeffaf PNG -> PDF (beyaz arka planlı birleştirme)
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
fn test_audit_regressions_clamp_drop_unsaved_close_and_corrupt_pdf() {
    // C7: Aşırı veya ters PlaceImage dikdörtgeni ASLA paniklememeli
    let s = sanitize_norm_rect([0.99, 0.99, 1.5, 1.5]);
    assert!(s[0] <= s[2] && s[2] <= 1.0 && s[1] <= s[3] && s[3] <= 1.0);
    let s2 = sanitize_norm_rect([-0.5, 2.0, 0.1, -1.0]);
    assert!(s2[0] >= 0.0 && s2[2] <= 1.0 && s2[1] >= 0.0 && s2[3] <= 1.0);

    // Bozuk PDF çökmeden temiz hata dönmeli (C5)
    let mut ws = PdfWorkspace::default();
    assert!(ws.open_bytes(b"NOT_A_PDF_AT_ALL_1234567890".to_vec(), None).is_err());

    let ctx = egui::Context::default();
    let mut app = AnvilPressApp::new(&ctx, None);
    let pdf = create_sample_pdf(&["Test Sayfa"]).unwrap();
    app.ws.open_bytes(pdf, None).unwrap();
    app.ws.dirty = true;

    // H3: Kaydedilmemiş değişiklik varken kapatma isteği iptal edilip onay diyaloğu açılmalı
    let mut close_in = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 760.0))),
        ..Default::default()
    };
    close_in
        .viewports
        .entry(egui::ViewportId::ROOT)
        .or_default()
        .events
        .push(egui::ViewportEvent::Close);
    let out = ctx.run(close_in, |c| app.render_frame(c));
    assert!(app.confirm_close_open, "Kaydetme onayı açılmalı!");
    let cancelled = out
        .viewport_output
        .get(&egui::ViewportId::ROOT)
        .map(|vo| vo.commands.contains(&egui::ViewportCommand::CancelClose))
        .unwrap_or(false);
    assert!(cancelled, "CancelClose gönderilmeli!");
    app.confirm_close_open = false;

    // H1: Açık belge varken 1 PDF bırakılınca sessizce birleştirme yerine seçim diyaloğu açılmalı!
    let dir = tempfile::tempdir().unwrap();
    let p_pdf = dir.path().join("baska.pdf");
    std::fs::write(&p_pdf, create_sample_pdf(&["Baska"]).unwrap()).unwrap();
    let drop_in = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 760.0))),
        dropped_files: vec![egui::DroppedFile {
            path: Some(p_pdf),
            ..Default::default()
        }],
        ..Default::default()
    };
    let _ = ctx.run(drop_in, |c| app.render_frame(c));
    assert!(
        app.pending_drop_prompt.is_some(),
        "Açık belge varken PDF bırakınca Aç/Birleştir seçimi sunulmalı!"
    );
    app.pending_drop_prompt = None;

    // H1: PDF dışı dosya bırakılınca net Türkçe hata mesajı gösterilmeli
    let bad_file = dir.path().join("notlar.txt");
    std::fs::write(&bad_file, "merhaba").unwrap();
    let drop_bad = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 760.0))),
        dropped_files: vec![egui::DroppedFile {
            path: Some(bad_file),
            ..Default::default()
        }],
        ..Default::default()
    };
    let _ = ctx.run(drop_bad, |c| app.render_frame(c));
    assert!(app
        .status_msg
        .as_ref()
        .map(|(m, err)| *err && m.contains(".pdf"))
        .unwrap_or(false));
}

#[test]
fn test_page_range_parser_and_print_range_modes() {
    assert_eq!(parse_page_range("1-3, 5", 6).unwrap(), vec![0, 1, 2, 4]);
    assert_eq!(parse_page_range("", 4).unwrap(), vec![0, 1, 2, 3]);
    assert!(parse_page_range("0-2", 5).is_err());
    assert!(parse_page_range("2-8", 5).is_err());

    let ctx = egui::Context::default();
    let mut ps = PrintState::default();
    ps.open_for_doc(2, &ctx);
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

    // M4: zoom_fit'ten Ctrl+Wheel ile çıkınca last_effective_scale'den pürüzsüz ±%10 adım atmalı!
    app.zoom_fit = true;
    app.last_effective_scale = 0.72;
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
    assert!(!app.zoom_fit);
    assert!(
        (app.zoom_scale - 0.82).abs() < 0.05,
        "Sığdır'dan çıkarken mevcut ölçekten +%10 artmalı, gerçek={}",
        app.zoom_scale
    );

    // Modallar çökmeden açılıp çizilmeli
    app.convert_modal_open = true;
    run_frame(&mut app, &ctx, Vec2::new(1280.0, 760.0), vec![]);
    app.convert_modal_open = false;

    app.signature_modal_open = true;
    run_frame(&mut app, &ctx, Vec2::new(1280.0, 760.0), vec![]);
    app.signature_modal_open = false;

    app.print_state.open_for_doc(0, &ctx);
    run_frame(&mut app, &ctx, Vec2::new(1280.0, 760.0), vec![]);
    app.print_state.open = false;

    app.settings_modal_open = true;
    run_frame(&mut app, &ctx, Vec2::new(1280.0, 760.0), vec![]);
    app.settings_modal_open = false;
}

/// 120 sayfalık büyük PDF'de görünür-alan sanallaştırmalıUI akıcılığı + gerçek 241 MB masaüstü PDF testi!
#[test]
fn test_heavy_stress_120_page_virtualized_ui_and_real_large_pdf_if_present() {
    let ctx = egui::Context::default();
    let mut app = AnvilPressApp::new(&ctx, None);
    let pages: Vec<String> = (1..=120)
        .map(|i| format!("AnvilPress 120 Sayfa Stres Testi — Sayfa {}", i))
        .collect();
    let refs: Vec<&str> = pages.iter().map(|s| s.as_str()).collect();
    let pdf = create_sample_pdf(&refs).unwrap();
    app.ws.open_bytes(pdf, None).unwrap();

    let mut times_ms = Vec::with_capacity(60);
    for i in 0..60 {
        app.current_page = i % 120;
        let w = 840.0 + (i as f32) * 14.0;
        let t0 = Instant::now();
        run_frame(&mut app, &ctx, Vec2::new(w, 720.0), vec![]);
        times_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    times_ms.sort_by(|a, b| a.total_cmp(b));
    let p50 = times_ms[times_ms.len() / 2];
    let p95 = times_ms[(times_ms.len() * 95) / 100];
    println!(
        "[ANVILPRESS STRESS 120 PAGES × 60 UI FRAMES] p50={:.2}ms | p95={:.2}ms",
        p50, p95
    );
    assert!(p95 < 50.0, "UI karesi bloklandı! p95={:.2}ms", p95);

    // Kullanıcının masaüstündeki gerçek 241.8 MB katalog PDF varsa doğrudan aç + ilk sayfayı çiz + UI'yi ölç!
    let desktop_pdf = PathBuf::from(
        r"C:\Users\Bilgi_Islem_2\Desktop\Luvensara 26' 27' Sonbahar - Kış Katalog-duzenlendi.pdf",
    );
    if desktop_pdf.is_file() {
        let t_open = Instant::now();
        app.request_open_pdf_async(desktop_pdf.clone());
        let ui_kick_ms = t_open.elapsed().as_secs_f64() * 1000.0;
        assert!(ui_kick_ms < 20.0, "Async açılış UI'yi blokladı: {:.2}ms", ui_kick_ms);

        // Arka plan işçisi 241 MB PDF'yi açarken UI 60 FPS akıcı kalmalı!
        let deadline = Instant::now() + std::time::Duration::from_secs(15);
        let mut max_frame_ms = 0.0_f64;
        while app.busy_label.is_some() && Instant::now() < deadline {
            let tf = Instant::now();
            run_frame(&mut app, &ctx, Vec2::new(1340.0, 820.0), vec![]);
            max_frame_ms = max_frame_ms.max(tf.elapsed().as_secs_f64() * 1000.0);
            std::thread::sleep(std::time::Duration::from_millis(16));
        }
        assert!(
            app.ws.source_path.as_ref() == Some(&desktop_pdf),
            "241.8 MB gerçek PDF açılamadı! status={:?}",
            app.status_msg
        );
        let open_total_ms = t_open.elapsed().as_secs_f64() * 1000.0;

        // Açıldıktan sonra 20 UI karesi çalıştır — list_page_notes_cached + sanallaştırma sayesinde ZERO donma!
        let mut post_frames = Vec::new();
        for _ in 0..20 {
            let tf = Instant::now();
            run_frame(&mut app, &ctx, Vec2::new(1340.0, 820.0), vec![]);
            post_frames.push(tf.elapsed().as_secs_f64() * 1000.0);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        post_frames.sort_by(|a, b| a.total_cmp(b));
        let post_p95 = post_frames[(post_frames.len() * 95) / 100];
        let rss = memory_stats::memory_stats()
            .map(|m| m.physical_mem as f64 / (1024.0 * 1024.0))
            .unwrap_or(0.0);
        println!(
            "[REAL 241.8MB CATALOG PDF] pages={} | async_open={:.0}ms | ui_during_open_max={:.2}ms | post_open_p95={:.2}ms | RSS={:.1}MB",
            app.ws.page_count(),
            open_total_ms,
            max_frame_ms,
            post_p95,
            rss
        );
        assert!(
            post_p95 < 40.0,
            "241 MB PDF açıkken UI karesi dondu! p95={:.2}ms",
            post_p95
        );
    }
}

/// Fare tekerleğiyle sürekli sayfa kaydırma (`current_page` otomatik ilerler) + Görseli düzenle (Kaldır / Değiştir) testi.
#[test]
fn test_continuous_scroll_updates_page_and_edit_image_replace_remove() {
    let ctx = egui::Context::default();
    let mut app = AnvilPressApp::new(&ctx, None);
    let pdf = create_sample_pdf(&[
        "Sayfa 1 — Sürekli Kaydırma",
        "Sayfa 2 — Sürekli Kaydırma",
        "Sayfa 3 — Sürekli Kaydırma",
        "Sayfa 4 — Sürekli Kaydırma",
        "Sayfa 5 — Sürekli Kaydırma",
    ])
    .unwrap();
    app.ws.open_bytes(pdf, None).unwrap();
    run_frame(&mut app, &ctx, Vec2::new(1340.0, 820.0), vec![]);
    assert_eq!(app.current_page, 0);

    // Fare tuval üzerindeyken aşağı kaydır → sayfa numarası otomatik artmalı!
    let center = egui::Pos2::new(620.0, 420.0);
    for _ in 0..8 {
        run_frame(
            &mut app,
            &ctx,
            Vec2::new(1340.0, 820.0),
            vec![
                egui::Event::PointerMoved(center),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: Vec2::new(0.0, -320.0),
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
    }
    assert!(
        app.current_page >= 1,
        "Fare tekerleğiyle kaydırınca sayfa ilerlemeliydi! current_page={}",
        app.current_page
    );

    // Programatik atlama (sayfa 4'e git)
    app.jump_to_page(4);
    run_frame(&mut app, &ctx, Vec2::new(1340.0, 820.0), vec![]);
    assert_eq!(app.current_page, 4);

    // Görseli düzenle: Kaldır + Değiştir + Geri al
    let mut img = image::RgbaImage::new(24, 24);
    for px in img.pixels_mut() {
        *px = image::Rgba([40, 120, 220, 255]);
    }
    let mut png_bytes = Vec::new();
    let mut cur = std::io::Cursor::new(&mut png_bytes);
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut cur, image::ImageFormat::Png)
        .unwrap();

    app.ws
        .replace_image_in_area(0, [0.2, 0.2, 0.5, 0.4], &png_bytes)
        .unwrap();
    assert!(app.ws.dirty);
    app.ws.erase_area(0, [0.2, 0.2, 0.5, 0.4]).unwrap();
    assert!(app.ws.can_undo());
    app.ws.undo().unwrap();
    app.ws.redo().unwrap();
}

/// Gerçek gömülü PDF görsel algılama, kalite kayıpsız taşıma/döndürme/ayna, şeffaf değiştirme,
/// beyaz kutusuz gerçek kaldırma + gerçek 241.8 MB katalog sayfa 2 görsel algılama testi!
#[test]
fn test_real_pdf_image_inspect_transform_replace_remove_and_catalog_page2() {
    use crate::pdf_engine::{
        inspect_page_images_from_slice, remove_page_image_from_slice,
        replace_page_image_from_slice, transform_page_image_from_slice,
    };

    let mut ws = PdfWorkspace::default();
    let pdf = create_sample_pdf(&["Görsel Test Sayfası"]).unwrap();
    ws.open_bytes(pdf, None).unwrap();

    let mut img = image::RgbaImage::new(40, 20);
    for px in img.pixels_mut() {
        *px = image::Rgba([220, 40, 80, 255]);
    }
    let mut png1 = Vec::new();
    let mut c1 = std::io::Cursor::new(&mut png1);
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut c1, image::ImageFormat::Png)
        .unwrap();

    ws.add_image_overlay(0, [0.10, 0.15, 0.50, 0.35], &png1)
        .unwrap();
    let raw1 = ws.bytes.as_ref().unwrap().as_slice();
    let found1 = inspect_page_images_from_slice(raw1, 0).unwrap();
    assert_eq!(found1.len(), 1, "Gömülü görsel algılanmalıydı!");
    assert_eq!(found1[0].pixel_size, (40, 20));
    assert!((found1[0].norm_rect[0] - 0.10).abs() < 0.02);
    assert!((found1[0].norm_rect[2] - 0.50).abs() < 0.02);

    // Kalite kayıpsız taşı + 90° döndür + yatay/dikey ayna
    let moved_bytes = transform_page_image_from_slice(
        raw1,
        0,
        &found1[0],
        [0.40, 0.50, 0.70, 0.85],
        90,
        true,
        false,
    )
    .unwrap();
    let found_moved = inspect_page_images_from_slice(&moved_bytes, 0).unwrap();
    assert_eq!(found_moved.len(), 1, "Taşıma sonrası tek görsel kalmalıydı!");
    assert!((found_moved[0].norm_rect[0] - 0.40).abs() < 0.02);
    assert!((found_moved[0].norm_rect[1] - 0.50).abs() < 0.02);

    // Şeffaf PNG ile değiştir
    let mut img2 = image::RgbaImage::new(32, 32);
    for (x, y, px) in img2.enumerate_pixels_mut() {
        let a = if x < 16 && y < 16 { 0 } else { 255 };
        *px = image::Rgba([30, 140, 230, a]);
    }
    let mut png2 = Vec::new();
    let mut c2 = std::io::Cursor::new(&mut png2);
    image::DynamicImage::ImageRgba8(img2)
        .write_to(&mut c2, image::ImageFormat::Png)
        .unwrap();

    let replaced_bytes = replace_page_image_from_slice(
        &moved_bytes,
        0,
        Some(&found_moved[0]),
        [0.25, 0.25, 0.65, 0.65],
        &png2,
        0,
        false,
        false,
    )
    .unwrap();
    let found_rep = inspect_page_images_from_slice(&replaced_bytes, 0).unwrap();
    assert_eq!(found_rep.len(), 1, "Değiştirme sonrası eski görsel silinmiş, yeni görsel yerini almış olmalıydı!");
    assert_eq!(found_rep[0].pixel_size, (32, 32));

    // Gerçek kaldırma (beyaz kutu yok — Do akıştan silinir!)
    let removed_bytes = remove_page_image_from_slice(&replaced_bytes, 0, &found_rep[0]).unwrap();
    let found_after_rm = inspect_page_images_from_slice(&removed_bytes, 0).unwrap();
    assert_eq!(
        found_after_rm.len(),
        0,
        "Gerçek kaldırma sonrası sayfada 0 görsel kalmalıydı!"
    );

    // Masaüstündeki gerçek 241.8 MB Luvensara kataloğunun 2. sayfasında (idx=1) görselleri algıla!
    let desktop_pdf = PathBuf::from(
        r"C:\Users\Bilgi_Islem_2\Desktop\Luvensara 26' 27' Sonbahar - Kış Katalog-duzenlendi.pdf",
    );
    if desktop_pdf.is_file() {
        let raw = std::fs::read(&desktop_pdf).unwrap();
        let t0 = Instant::now();
        let imgs = inspect_page_images_from_slice(&raw, 1).unwrap();
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        println!(
            "[CATALOG PAGE 2 IMAGE DETECT] count={} | elapsed={:.0}ms | first={:?}",
            imgs.len(),
            ms,
            imgs.first().map(|i| (i.pixel_size, &i.color_space, i.norm_rect))
        );
        assert!(
            !imgs.is_empty(),
            "241.8 MB katalog sayfa 2'de en az 1 gömülü görsel algılanmalıydı!"
        );
    }
}

/// v1.3.0 tam kapsamlı okuma & düzenleme testi: çoğaltma, serbest kalem, 4 vektör şekil,
/// ofis damgası, filigran, sayfa numarası, Türkçe UTF-16BE metadata, çift sayfa & okuma tonları!
#[test]
fn test_v130_full_editor_and_reader_suite_duplicate_pen_shapes_stamp_watermark_metadata() {
    use crate::app::{LeftTab, ReadingTint, ViewLayout};
    use crate::pdf_engine::{
        add_page_numbers_to_slice, add_watermark_to_slice, extract_outlines_from_slice,
        extract_single_page_text_from_slice, read_metadata_from_slice, render_stamp_png,
        update_metadata_in_slice, HeaderFooterPos, ShapeKind,
    };

    let mut ws = PdfWorkspace::default();
    let pdf = create_sample_pdf(&["AnvilPress Kapak", "Bölüm Bir İçerik"]).unwrap();
    ws.open_bytes(pdf, None).unwrap();
    assert_eq!(ws.page_count(), 2);

    // 1. Sayfayı çoğalt
    let dup_idx = ws.duplicate_page(1).unwrap();
    assert_eq!(dup_idx, 2);
    assert_eq!(ws.page_count(), 3);

    // 2. Serbest çizim (kalem) + 4 vektör şekil
    ws.add_freehand_stroke(
        0,
        &[[0.1, 0.2], [0.25, 0.3], [0.4, 0.22]],
        [0.85, 0.12, 0.15],
        3.0,
    )
    .unwrap();
    for kind in [
        ShapeKind::Rect,
        ShapeKind::Ellipse,
        ShapeKind::Line,
        ShapeKind::Arrow,
    ] {
        ws.add_vector_shape(1, kind, [0.15, 0.2, 0.65, 0.55], [0.1, 0.3, 0.85], 2.2)
            .unwrap();
    }

    // 3. Şeffaf Türkçe ofis damgası PNG üret & doğrula
    let stamp_png = render_stamp_png("ONAYLANDI", [22, 163, 74], "23.12.2026").unwrap();
    let stamp_img = image::load_from_memory(&stamp_png).unwrap();
    assert!(stamp_img.width() >= 240 && stamp_img.height() >= 70);

    // 4. Filigran + Sayfa Numaraları + Metadata (UTF-16BE Türkçe)
    let raw = ws.bytes.as_ref().unwrap().as_slice();
    let with_wm =
        add_watermark_to_slice(raw, &[0, 1, 2], "GİZLİ TASLAK", 48.0, 0.22, [0.5, 0.5, 0.5], 45.0)
            .unwrap();
    let with_nums = add_page_numbers_to_slice(
        &with_wm,
        &[0, 1, 2],
        "Sayfa {n} / {total}",
        HeaderFooterPos::BottomCenter,
        10.0,
        1,
        true,
    )
    .unwrap();
    let with_meta = update_metadata_in_slice(
        &with_nums,
        "Yıllık Değerlendirme Raporu — Şube 3",
        "Mert Demirci",
        "Kurumsal PDF Düzenleme",
        "anvil, pdf, rapor, türkçe",
    )
    .unwrap();

    let meta = read_metadata_from_slice(&with_meta).unwrap();
    assert_eq!(meta.title, "Yıllık Değerlendirme Raporu — Şube 3");
    assert_eq!(meta.author, "Mert Demirci");
    assert_eq!(meta.page_count, 3);
    assert!(meta.page_w_mm > 150.0 && meta.page_h_mm > 200.0);

    let p_txt = extract_single_page_text_from_slice(&with_meta, 0).unwrap();
    assert!(!p_txt.is_empty());
    let _ = extract_outlines_from_slice(&with_meta);

    // 5. Çift Sayfa (Kitap) + Genişliğe Sığdır + Okuma Tonları + İçindekiler UI akıcılık testi
    let ctx = egui::Context::default();
    let mut app = AnvilPressApp::new(&ctx, None);
    app.ws.open_bytes(with_meta, None).unwrap();
    app.view_layout = ViewLayout::FacingPages;
    app.zoom_fit = false;
    app.zoom_fit_width = true;
    app.reading_tint = ReadingTint::Sepia;
    app.left_tab = LeftTab::Bookmarks;
    run_frame(&mut app, &ctx, Vec2::new(1340.0, 820.0), vec![]);
    app.reading_tint = ReadingTint::Night;
    app.left_tab = LeftTab::Pages;
    run_frame(&mut app, &ctx, Vec2::new(1340.0, 820.0), vec![]);
}

/// ZIP'siz 2 PDF bölme (seçilen sayfadan itibaren) + değişiklik yokken / Geri Al sonrası kapanış onayı çıkmama testi!
#[test]
fn test_split_into_two_pdfs_no_zip_and_clean_close_without_prompt() {
    use crate::pdf_engine::split_pdf_at_page_to_files;

    let pdf = create_sample_pdf(&["S1", "S2", "S3", "S4", "S5"]).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let out1 = dir.path().join("test_bolum1.pdf");
    let out2 = dir.path().join("test_bolum2.pdf");

    // 3. sayfadan itibaren böl → 1. PDF = S1..S2 (2 sayfa), 2. PDF = S3..S5 (3 sayfa)
    let (c1, c2) = split_pdf_at_page_to_files(&pdf, 3, &out1, &out2).unwrap();
    assert_eq!((c1, c2), (2, 3));
    let mut ws1 = PdfWorkspace::default();
    ws1.open_file(&out1).unwrap();
    assert_eq!(ws1.page_count(), 2);
    let mut ws2 = PdfWorkspace::default();
    ws2.open_file(&out2).unwrap();
    assert_eq!(ws2.page_count(), 3);

    // Değişiklik yapmadan kapatınca onay penceresi ASLA açılmamalı;
    // düzenleyip Ctrl+Z ile başa dönünce de `dirty == false` olmalı!
    let ctx = egui::Context::default();
    let mut app = AnvilPressApp::new(&ctx, None);
    app.ws.open_bytes(pdf, None).unwrap();
    assert!(!app.ws.dirty);

    let mut raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            Vec2::new(1280.0, 760.0),
        )),
        ..Default::default()
    };
    raw.viewports.entry(egui::ViewportId::ROOT).or_default().events.push(egui::ViewportEvent::Close);
    let out = ctx.run(raw, |c| app.render_frame(c));
    assert!(!app.confirm_close_open, "Değişiklik yokken kaydetme onayı açılmamalıydı!");
    let cancelled = out
        .viewport_output
        .get(&egui::ViewportId::ROOT)
        .map(|vo| vo.commands.contains(&egui::ViewportCommand::CancelClose))
        .unwrap_or(false);
    assert!(!cancelled, "Değişiklik yokken kapanış engellenmemeliydi!");

    // 1 değişiklik yap → kirli; Geri Al → tekrar temiz!
    app.ws.insert_blank_page(0).unwrap();
    assert!(app.ws.dirty);
    app.ws.undo().unwrap();
    assert!(!app.ws.dirty, "Tüm değişiklikler geri alınınca dirty=false olmalı!");

    // Gerçek 241.8 MB (277 sayfa) masaüstü kataloğunu 11. sayfadan itibaren 2 PDF'ye böl + budama boyutunu ölç!
    let desktop_pdf = PathBuf::from(
        r"C:\Users\Bilgi_Islem_2\Desktop\Luvensara 26' 27' Sonbahar - Kış Katalog-duzenlendi.pdf",
    );
    if desktop_pdf.is_file() {
        let raw_big = std::fs::read(&desktop_pdf).unwrap();
        let big1 = dir.path().join("katalog_bolum1.pdf");
        let big2 = dir.path().join("katalog_bolum2.pdf");
        let t0 = Instant::now();
        let (bc1, bc2) = split_pdf_at_page_to_files(&raw_big, 11, &big1, &big2).unwrap();
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let mb1 = std::fs::metadata(&big1).unwrap().len() as f64 / (1024.0 * 1024.0);
        let mb2 = std::fs::metadata(&big2).unwrap().len() as f64 / (1024.0 * 1024.0);
        println!(
            "[REAL 241.8MB 2-PDF SPLIT @ p.11] part1={}p ({:.1}MB) | part2={}p ({:.1}MB) | elapsed={:.0}ms",
            bc1, mb1, bc2, mb2, elapsed_ms
        );
        assert_eq!(bc1, 10);
        assert_eq!(bc2, 267);
        assert!(mb1 < 60.0, "10 sayfalık 1. bölüm budanmış olmalıydı! mb1={:.1}MB", mb1);
    }
}

#[test]
fn test_quick_convert_targets_and_end_to_end_formats() {
    use std::path::Path;
    use crate::converter::{
        execute_quick_convert, quick_convert_targets_for_path, unique_output_path, QuickTargetKind,
    };

    let pdf_t = quick_convert_targets_for_path(Path::new("rapor.pdf"));
    assert_eq!(pdf_t.len(), 6);
    assert_eq!(pdf_t[0].short_label, "DOCX");
    assert_eq!(pdf_t[1].short_label, "PNG");
    assert_eq!(pdf_t[2].short_label, "JPG");

    let png_t = quick_convert_targets_for_path(Path::new("logo.png"));
    assert!(png_t.iter().any(|t| t.kind == QuickTargetKind::ImageToPdf));
    assert!(png_t.iter().any(|t| t.kind == QuickTargetKind::ImageToJpg));
    assert!(!png_t.iter().any(|t| t.kind == QuickTargetKind::ImageToPng));

    let txt_t = quick_convert_targets_for_path(Path::new("notlar.txt"));
    assert!(txt_t.iter().any(|t| t.kind == QuickTargetKind::TextToPdf));
    assert!(txt_t.iter().any(|t| t.kind == QuickTargetKind::TextToDocx));

    let docx_t = quick_convert_targets_for_path(Path::new("makale.docx"));
    assert_eq!(docx_t.len(), 3);

    assert!(quick_convert_targets_for_path(Path::new("video.mp4")).is_empty());

    let dir = tempfile::tempdir().unwrap();

    // 1) TXT -> PDF & DOCX & HTML (Türkçe karakterli)
    let txt_src = dir.path().join("deneme.txt");
    std::fs::write(&txt_src, "Merhaba İstanbul!\nŞeker, ğümüş, çınar, özen, ümit.").unwrap();
    let pdf_out = execute_quick_convert(&txt_src, QuickTargetKind::TextToPdf).unwrap();
    assert!(pdf_out.is_file());
    assert!(std::fs::read(&pdf_out).unwrap().starts_with(b"%PDF-"));
    let docx_out = execute_quick_convert(&txt_src, QuickTargetKind::TextToDocx).unwrap();
    assert!(docx_out.is_file());
    let html_out = execute_quick_convert(&txt_src, QuickTargetKind::TextToHtml).unwrap();
    assert!(std::fs::read_to_string(&html_out).unwrap().contains("İstanbul"));

    // 2) Çakışmayan benzersiz dosya adı üretimi
    let next_pdf = unique_output_path(&txt_src, "", "pdf");
    assert_eq!(next_pdf.file_name().unwrap().to_string_lossy(), "deneme (2).pdf");

    // 3) DOCX -> PDF & TXT
    let docx_txt = execute_quick_convert(&docx_out, QuickTargetKind::DocxToTxt).unwrap();
    assert!(std::fs::read_to_string(&docx_txt).unwrap().contains("İstanbul"));
    let docx_pdf = execute_quick_convert(&docx_out, QuickTargetKind::DocxToPdf).unwrap();
    assert!(std::fs::read(&docx_pdf).unwrap().starts_with(b"%PDF-"));

    // 4) Tek sayfalık PDF -> PNG (doğrudan .png), JPG (doğrudan .jpg), DOCX, TXT
    let single_png = execute_quick_convert(&pdf_out, QuickTargetKind::PdfToPng).unwrap();
    assert_eq!(single_png.extension().unwrap(), "png");
    assert!(std::fs::read(&single_png).unwrap().starts_with(b"\x89PNG"));
    let single_jpg = execute_quick_convert(&pdf_out, QuickTargetKind::PdfToJpg).unwrap();
    assert_eq!(single_jpg.extension().unwrap(), "jpg");

    // 5) PNG -> JPG, WEBP, BMP, ICO, PDF
    let img_jpg = execute_quick_convert(&single_png, QuickTargetKind::ImageToJpg).unwrap();
    assert!(img_jpg.is_file());
    let img_webp = execute_quick_convert(&single_png, QuickTargetKind::ImageToWebp).unwrap();
    assert!(img_webp.is_file());
    let img_bmp = execute_quick_convert(&single_png, QuickTargetKind::ImageToBmp).unwrap();
    assert!(img_bmp.is_file());
    let img_ico = execute_quick_convert(&single_png, QuickTargetKind::ImageToIco).unwrap();
    assert!(img_ico.is_file());
    let img_pdf = execute_quick_convert(&single_png, QuickTargetKind::ImageToPdf).unwrap();
    assert!(std::fs::read(&img_pdf).unwrap().starts_with(b"%PDF-"));

    // 6) CSV -> XLSX -> PDF / CSV / HTML / DOCX / TXT / JSON tam gidiş-dönüş (Türkçe karakterli!)
    let csv_src = dir.path().join("satis_raporu.csv");
    std::fs::write(
        &csv_src,
        "Ürün;Şehir;Adet;Tutar\nEşarp İpek;İstanbul;12;4800\nŞal Kaşmir;İzmir;8;3200\n",
    )
    .unwrap();
    let csv_t = quick_convert_targets_for_path(&csv_src);
    assert!(csv_t.iter().any(|t| t.kind == QuickTargetKind::CsvToXlsx));
    let xlsx_out = execute_quick_convert(&csv_src, QuickTargetKind::CsvToXlsx).unwrap();
    assert!(xlsx_out.is_file());

    let xlsx_t = quick_convert_targets_for_path(&xlsx_out);
    assert_eq!(xlsx_t.len(), 6);
    assert_eq!(xlsx_t[0].short_label, "PDF");
    assert_eq!(xlsx_t[1].short_label, "CSV");

    let x_pdf = execute_quick_convert(&xlsx_out, QuickTargetKind::XlsxToPdf).unwrap();
    assert!(std::fs::read(&x_pdf).unwrap().starts_with(b"%PDF-"));
    let x_csv = execute_quick_convert(&xlsx_out, QuickTargetKind::XlsxToCsv).unwrap();
    let csv_back = std::fs::read_to_string(&x_csv).unwrap();
    assert!(csv_back.contains("İstanbul") && csv_back.contains("4800"));
    let x_html = execute_quick_convert(&xlsx_out, QuickTargetKind::XlsxToHtml).unwrap();
    assert!(std::fs::read_to_string(&x_html).unwrap().contains("<table>"));
    let x_docx = execute_quick_convert(&xlsx_out, QuickTargetKind::XlsxToDocx).unwrap();
    assert!(x_docx.is_file());
    let x_txt = execute_quick_convert(&xlsx_out, QuickTargetKind::XlsxToTxt).unwrap();
    assert!(std::fs::read_to_string(&x_txt).unwrap().contains("İzmir"));
    let x_json = execute_quick_convert(&xlsx_out, QuickTargetKind::XlsxToJson).unwrap();
    let json_txt = std::fs::read_to_string(&x_json).unwrap();
    assert!(json_txt.contains("Eşarp İpek") && json_txt.contains("4800"));
}

#[test]
fn test_quick_wheel_headless_all_themes_and_hit_testing() {
    use crate::quick_wheel::{hit_test_wedge, QuickConvertWheelApp, WHEEL_WIN_H, WHEEL_WIN_W};

    // Radyal isabet testi (6 dilimli çark: üst=0, sağ-üst=1, ...)
    assert_eq!(hit_test_wedge(egui::Vec2::new(0.0, -100.0), 6), Some(0));
    assert_eq!(hit_test_wedge(egui::Vec2::new(100.0, -40.0), 6), Some(1));
    assert_eq!(hit_test_wedge(egui::Vec2::new(0.0, 100.0), 6), Some(3));
    assert_eq!(hit_test_wedge(egui::Vec2::new(0.0, -100.0), 0), None);

    // 5 tema altında sıfır panik ile çark render + hover + Esc kapanış doğrulaması
    for &mode in ThemeMode::ALL {
        let ctx = egui::Context::default();
        let mut wheel = QuickConvertWheelApp::new_with_theme(
            &ctx,
            vec![PathBuf::from("ornek_rapor.pdf")],
            mode,
        );
        assert_eq!(wheel.target_count(), 6);

        let mut raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(WHEEL_WIN_W, WHEEL_WIN_H),
            )),
            ..Default::default()
        };
        // Üst dilimin (DOCX) üzerine fareyi getir
        raw.events
            .push(egui::Event::PointerMoved(egui::Pos2::new(210.0, 90.0)));
        let _ = ctx.run(raw, |c| wheel.render_frame(c));
        assert_eq!(wheel.hovered_index(), Some(0));
        assert!(!wheel.close_requested());

        // Esc ile anında kapanmalı
        let mut raw_esc = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(WHEEL_WIN_W, WHEEL_WIN_H),
            )),
            ..Default::default()
        };
        raw_esc.events.push(egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = ctx.run(raw_esc, |c| wheel.render_frame(c));
        assert!(wheel.close_requested());
    }

    // Desteklenmeyen dosya türünde temiz uyarı kartı (sıfır panik)
    let ctx = egui::Context::default();
    let mut unsup = QuickConvertWheelApp::new_with_theme(
        &ctx,
        vec![PathBuf::from("arsiv.mp4")],
        ThemeMode::Dark,
    );
    assert_eq!(unsup.target_count(), 0);
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::Vec2::new(WHEEL_WIN_W, WHEEL_WIN_H),
        )),
        ..Default::default()
    };
    let _ = ctx.run(raw, |c| unsup.render_frame(c));
}

#[test]
fn test_v150_batch_wheel_pdf_compare_and_acroform_fill_flatten() {
    use crate::converter::{
        batch_summary_label, execute_batch_quick_convert, quick_convert_targets_for_paths,
        QuickTargetKind,
    };
    use crate::pdf_engine::{
        compare_pdfs, create_sample_acroform_pdf, create_sample_pdf, extract_form_fields,
        extract_single_page_text_from_slice, fill_and_save_form, FormFieldKind, PdfWorkspace,
    };
    use crate::quick_wheel::{QuickWheelApp, WHEEL_WIN_H, WHEEL_WIN_W};

    let dir = tempfile::tempdir().unwrap();

    // ─── 1) Çoklu Dosya Radyal Çark (Batch Operations) ───
    let pdf1 = dir.path().join("rapor_1.pdf");
    let pdf2 = dir.path().join("rapor_2.pdf");
    let pdf3 = dir.path().join("rapor_3.pdf");
    std::fs::write(&pdf1, create_sample_pdf(&["Birinci Rapor Satir A\nOrtak Satir"]).unwrap())
        .unwrap();
    std::fs::write(&pdf2, create_sample_pdf(&["Ikinci Rapor Satir B"]).unwrap()).unwrap();
    std::fs::write(&pdf3, create_sample_pdf(&["Ucuncu Rapor Satir C"]).unwrap()).unwrap();

    let pdf_batch = vec![pdf1.clone(), pdf2.clone(), pdf3.clone()];
    assert_eq!(batch_summary_label(&pdf_batch), "3 PDF");
    let pdf_targets = quick_convert_targets_for_paths(&pdf_batch);
    assert_eq!(pdf_targets.len(), 7);
    assert_eq!(pdf_targets[0].kind, QuickTargetKind::BatchMergePdfs);
    assert_eq!(pdf_targets[0].title_tr, "Tek PDF Birleştir");
    assert!(pdf_targets.iter().any(|t| t.kind == QuickTargetKind::BatchCompressPdfs));
    assert!(pdf_targets.iter().any(|t| t.kind == QuickTargetKind::BatchPdfsToPng));
    assert!(pdf_targets.iter().any(|t| t.kind == QuickTargetKind::BatchPdfsToJpg));
    assert!(pdf_targets.iter().any(|t| t.kind == QuickTargetKind::BatchPdfsToTxt));
    assert!(pdf_targets.iter().any(|t| t.kind == QuickTargetKind::BatchPdfsToDocx));
    assert!(pdf_targets.iter().any(|t| t.kind == QuickTargetKind::BatchPdfsToHtml));

    // Gerçek toplu PDF birleştirme ve toplu TXT/HTML/Sıkıştırma yürütmesi
    let merged = execute_batch_quick_convert(&pdf_batch, QuickTargetKind::BatchMergePdfs).unwrap();
    assert!(merged.primary_output.is_file());
    let mut merged_ws = PdfWorkspace::default();
    merged_ws.open_file(&merged.primary_output).unwrap();
    assert_eq!(merged_ws.page_count(), 3);

    let batch_txt = execute_batch_quick_convert(&pdf_batch, QuickTargetKind::BatchPdfsToTxt).unwrap();
    assert_eq!(batch_txt.outputs.len(), 3);
    assert!(batch_txt.outputs.iter().all(|p| p.is_file()));

    let batch_html = execute_batch_quick_convert(&pdf_batch, QuickTargetKind::BatchPdfsToHtml).unwrap();
    assert_eq!(batch_html.outputs.len(), 3);
    assert!(std::fs::read_to_string(&batch_html.outputs[0])
        .unwrap()
        .contains("Birinci Rapor"));

    let batch_comp = execute_batch_quick_convert(&pdf_batch, QuickTargetKind::BatchCompressPdfs).unwrap();
    assert_eq!(batch_comp.outputs.len(), 3);

    // Çoklu görsel dilimleri + Tek PDF Oluştur + Toplu WebP
    let img1 = dir.path().join("foto_1.png");
    let img2 = dir.path().join("foto_2.png");
    let sample_img = image::RgbaImage::from_pixel(32, 24, image::Rgba([40, 120, 220, 255]));
    sample_img.save(&img1).unwrap();
    sample_img.save(&img2).unwrap();
    let img_batch = vec![img1.clone(), img2.clone()];
    assert_eq!(batch_summary_label(&img_batch), "2 Görsel");
    let img_targets = quick_convert_targets_for_paths(&img_batch);
    assert_eq!(img_targets.len(), 5);
    assert_eq!(img_targets[0].kind, QuickTargetKind::BatchImagesToPdf);
    assert_eq!(img_targets[0].title_tr, "Tek PDF Oluştur");
    let imgs_pdf = execute_batch_quick_convert(&img_batch, QuickTargetKind::BatchImagesToPdf).unwrap();
    let mut imgs_ws = PdfWorkspace::default();
    imgs_ws.open_file(&imgs_pdf.primary_output).unwrap();
    assert_eq!(imgs_ws.page_count(), 2);

    // Karma dosyalar dilimleri + Tek PDF Birleştir
    let txt_doc = dir.path().join("notlar.txt");
    std::fs::write(&txt_doc, "AnvilPress v1.5.0 karma belge testi").unwrap();
    let mixed_batch = vec![pdf1.clone(), txt_doc.clone()];
    assert_eq!(batch_summary_label(&mixed_batch), "2 Karma");
    let mixed_targets = quick_convert_targets_for_paths(&mixed_batch);
    assert_eq!(mixed_targets.len(), 4);
    assert_eq!(mixed_targets[0].kind, QuickTargetKind::BatchConvertToPdf);
    assert_eq!(mixed_targets[1].kind, QuickTargetKind::BatchMergeAllToPdf);
    let mixed_merged =
        execute_batch_quick_convert(&mixed_batch, QuickTargetKind::BatchMergeAllToPdf).unwrap();
    let mut mixed_ws = PdfWorkspace::default();
    mixed_ws.open_file(&mixed_merged.primary_output).unwrap();
    assert_eq!(mixed_ws.page_count(), 2);

    // Başsız QuickWheelApp çoklu dosya render + hover testi (5 tema altında 0 panik)
    for &mode in ThemeMode::ALL {
        let ctx = egui::Context::default();
        let mut wheel = QuickWheelApp::new_with_theme(&ctx, pdf_batch.clone(), mode);
        assert!(wheel.is_batch());
        assert_eq!(wheel.target_count(), 7);
        assert_eq!(wheel.targets()[0].kind, QuickTargetKind::BatchMergePdfs);
        let mut raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(WHEEL_WIN_W, WHEEL_WIN_H),
            )),
            ..Default::default()
        };
        raw.events
            .push(egui::Event::PointerMoved(egui::Pos2::new(210.0, 90.0)));
        let _ = ctx.run(raw, |c| wheel.render_frame(c));
        assert_eq!(wheel.hovered_index(), Some(0));
    }

    // ─── 2) İki PDF Karşılaştırma (PDF Karşılaştır) ───
    let cmp_a = dir.path().join("sozlesme_v1.pdf");
    let cmp_b = dir.path().join("sozlesme_v2.pdf");
    std::fs::write(
        &cmp_a,
        create_sample_pdf(&[
            "Madde 1: Genel Hukumler\nMadde 2: Eski Odeme Kosulu\nMadde 3: Gizlilik",
            "Sayfa 2 Ayni Metin",
        ])
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        &cmp_b,
        create_sample_pdf(&[
            "Madde 1: Genel Hukumler\nMadde 2: Yeni Odeme Kosulu 2026\nMadde 3: Gizlilik\nMadde 4: Ek Madde",
            "Sayfa 2 Ayni Metin",
            "Sayfa 3 Yeni Eklenen Sayfa",
        ])
        .unwrap(),
    )
    .unwrap();

    let report = compare_pdfs(&cmp_a, &cmp_b).unwrap();
    assert_eq!(report.pages_a, 2);
    assert_eq!(report.pages_b, 3);
    assert_eq!(report.page_diffs.len(), 3);
    // Sayfa 1: 1 silinen, 2 eklenen, 2 değişmeyen
    let p1 = &report.page_diffs[0];
    assert_eq!(p1.page, 1);
    assert_eq!(p1.unchanged_count, 2);
    assert!(p1.removed.iter().any(|l| l.contains("Eski Odeme")));
    assert!(p1.added.iter().any(|l| l.contains("Yeni Odeme")));
    assert!(p1.added.iter().any(|l| l.contains("Madde 4")));
    // Sayfa 2: birebir aynı
    let p2 = &report.page_diffs[1];
    assert!(p2.added.is_empty() && p2.removed.is_empty());
    assert_eq!(p2.unchanged_count, 1);
    // Sayfa 3: yalnızca PDF B'de var
    let p3 = &report.page_diffs[2];
    assert!(p3.removed.is_empty());
    assert!(p3.added.iter().any(|l| l.contains("Sayfa 3")));
    assert_eq!(report.changed_page_count(), 2);
    assert_eq!(report.total_removed, 1);
    assert_eq!(report.total_added, 3);

    // ─── 3) PDF AcroForm Doldurma & Düzleştirme (Form Doldur) ───
    let form_src = dir.path().join("basvuru_formu.pdf");
    create_sample_acroform_pdf(&form_src).unwrap();

    let mut fields = extract_form_fields(&form_src).unwrap();
    assert_eq!(fields.len(), 3);
    assert_eq!(fields[0].name, "ad_soyad");
    assert_eq!(fields[0].kind, FormFieldKind::Text);
    assert_eq!(fields[1].name, "eposta");
    assert_eq!(fields[1].kind, FormFieldKind::Text);
    assert_eq!(fields[2].name, "onay_kutusu");
    assert_eq!(fields[2].kind, FormFieldKind::Checkbox);
    assert!(!fields[2].checked);

    fields[0].value = "Mert Demirci".to_string();
    fields[1].value = "mert@example.com".to_string();
    fields[2].checked = true;

    // 3a) Düzenlenebilir kayıt (flatten = false)
    let form_editable = dir.path().join("basvuru_doldurulmus.pdf");
    fill_and_save_form(&form_src, &form_editable, &fields, false).unwrap();
    let reloaded = extract_form_fields(&form_editable).unwrap();
    assert_eq!(reloaded.len(), 3);
    assert_eq!(reloaded[0].value, "Mert Demirci");
    assert_eq!(reloaded[1].value, "mert@example.com");
    assert!(reloaded[2].checked);

    // /NeedAppearances true doğrulaması
    let editable_doc = lopdf::Document::load(&form_editable).unwrap();
    let root_id = editable_doc
        .trailer
        .get(b"Root")
        .unwrap()
        .as_reference()
        .unwrap();
    let cat = editable_doc.get_object(root_id).unwrap().as_dict().unwrap();
    assert!(cat.has(b"AcroForm"));

    // 3b) Salt-okunur düzleştirilmiş kayıt (flatten = true)
    let form_flat = dir.path().join("basvuru_duzlestirilmis.pdf");
    fill_and_save_form(&form_src, &form_flat, &fields, true).unwrap();

    // /AcroForm tamamen kaldırılmış ve düzenlenebilir alan kalmamış olmalı
    let flat_fields = extract_form_fields(&form_flat).unwrap();
    assert!(flat_fields.is_empty());
    let flat_doc = lopdf::Document::load(&form_flat).unwrap();
    let flat_root = flat_doc
        .trailer
        .get(b"Root")
        .unwrap()
        .as_reference()
        .unwrap();
    let flat_cat = flat_doc.get_object(flat_root).unwrap().as_dict().unwrap();
    assert!(!flat_cat.has(b"AcroForm"));

    // Metin sayfa içerik akışına gömülmüş ve hayro ile sorunsuz çizilebilir olmalı
    let flat_bytes = std::fs::read(&form_flat).unwrap();
    let baked_text = extract_single_page_text_from_slice(&flat_bytes, 0).unwrap();
    assert!(
        baked_text.contains("Mert Demirci"),
        "Düzleştirilen metin içerik akışında bulunamadı: {}",
        baked_text
    );
    assert!(baked_text.contains("mert@example.com"));
    let mut flat_ws = PdfWorkspace::default();
    flat_ws.open_bytes(flat_bytes, Some(form_flat)).unwrap();
    let (rw, rh, rgba) = flat_ws.render_page_rgba(0, 600).unwrap();
    assert!(rw > 100 && rh > 100 && rgba.len() == rw * rh * 4);

    // ─── 4) UI Başsız Render Doğrulaması (Karşılaştır & Form Doldur Modalları) ───
    let ui_ctx = egui::Context::default();
    let mut app = crate::app::AnvilPressApp::new(&ui_ctx, None);
    app.ws.open_file(&form_src).unwrap();
    app.compare_state.open = true;
    app.compare_state.path_a = Some(cmp_a);
    app.compare_state.path_b = Some(cmp_b);
    app.compare_state.report = Some(report);
    app.form_fill_state.open = true;
    app.form_fill_state.fields = fields;
    run_frame(&mut app, &ui_ctx, Vec2::new(1340.0, 820.0), Vec::new());
}
