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

#[test]
fn test_v160_true_redaction_stamps_bookmarks_and_feedback() {
    use std::path::Path;

    use crate::app::StampStudioTab;
    use crate::modals::{
        build_feedback_markdown, build_github_issue_url, FeedbackCategory, FeedbackSystemInfo,
    };
    use crate::pdf_engine::{
        add_stamp_png_to_library, apply_true_redaction, auto_generate_bookmarks_from_headings,
        embed_signature_or_stamp_to_file, extract_single_page_text_from_slice,
        format_local_timestamp_tr, format_signed_timestamp_label, load_stamp_library_from_dir,
        load_stamp_png_bytes, read_metadata_from_slice, read_pdf_bookmarks,
        remove_stamp_from_library, render_stamp_png, update_metadata_in_slice, write_pdf_bookmarks,
        PdfBookmarkItem, RedactionRect, StampEntryKind, StampPlacement,
    };
    use crate::settings::default_app_registry_entries;

    let dir = tempfile::tempdir().unwrap();

    // ─── 1) Hassas Veri Kalıcı Karartma (True Redaction) ───
    let raw_sensitive = create_sample_pdf(&[
        "Sozlesme No: 42\nTC Kimlik: 10000000146\nIBAN: TR330006100519786457841326\nGizli Musteri: ACME-SECRET-99\nAcik Bilgi: Herkese Acik",
        "Kutudaki Gizli Satir\nAlt Satir Korunmali",
    ])
    .unwrap();
    // /Info üst verisine hassas yazar/anahtar kelime ekle (karartmada silinmeli!)
    let with_meta = update_metadata_in_slice(
        &raw_sensitive,
        "Gizli Rapor",
        "Gizli Yazar",
        "Personel Dosyasi",
        "tc, iban, gizli",
    )
    .unwrap();
    let redact_src = dir.path().join("hassas_belge.pdf");
    let redact_dst = dir.path().join("karartilmis_belge.pdf");
    std::fs::write(&redact_src, &with_meta).unwrap();

    // Sayfa 2'nin ilk satırını (y=760pt -> top-left norm y ≈ 0.08..0.11) kaplayan karartma kutusu
    let rects = vec![RedactionRect {
        page_index: 1,
        norm_rect: [0.05, 0.075, 0.85, 0.105],
    }];
    let patterns = vec!["ACME-SECRET-99".to_string()];
    let rep = apply_true_redaction(&redact_src, &redact_dst, &rects, &patterns, true).unwrap();
    assert_eq!(rep.pages_modified, 2);
    assert!(
        rep.text_ops_removed >= 4,
        "En az 4 metin bloğu kalıcı silinmeli, bulunan: {}",
        rep.text_ops_removed
    );
    assert!(
        rep.rects_drawn >= 4,
        "En az 4 opak siyah kutu çizilmeli, bulunan: {}",
        rep.rects_drawn
    );

    // lopdf::Document::extract_text karartılan HİÇBİR hassas veriyi geri DÖNDÜRMEMELİ!
    let redacted_doc = lopdf::Document::load(&redact_dst).unwrap();
    let extracted_p1 = redacted_doc.extract_text(&[1]).unwrap_or_default();
    let extracted_p2 = redacted_doc.extract_text(&[2]).unwrap_or_default();
    let extracted_all = format!("{}\n{}", extracted_p1, extracted_p2);
    assert!(
        !extracted_all.contains("10000000146"),
        "TC Kimlik kalıcı olarak silinmedi: {}",
        extracted_all
    );
    assert!(
        !extracted_all.contains("TR330006100519786457841326"),
        "IBAN kalıcı olarak silinmedi: {}",
        extracted_all
    );
    assert!(
        !extracted_all.contains("ACME-SECRET-99"),
        "Özel hassas kalıp kalıcı olarak silinmedi: {}",
        extracted_all
    );
    assert!(
        !extracted_p2.contains("Kutudaki Gizli Satir"),
        "Kutu altındaki metin kalıcı olarak silinmedi: {}",
        extracted_p2
    );
    // Hassas olmayan metinler korunmalı!
    assert!(extracted_p1.contains("Acik Bilgi"), "Açık metin bozuldu: {}", extracted_p1);
    assert!(
        extracted_p2.contains("Alt Satir Korunmali"),
        "Kutu dışındaki satır bozuldu: {}",
        extracted_p2
    );

    // /Info yazar ve anahtar kelimeler temizlenmiş olmalı
    let redacted_bytes = std::fs::read(&redact_dst).unwrap();
    let meta_after = read_metadata_from_slice(&redacted_bytes).unwrap();
    assert!(meta_after.author.is_empty());
    assert!(meta_after.keywords.is_empty());

    // hayro ile sıfır hatayla çizilebilmeli
    let mut rws = PdfWorkspace::default();
    rws.open_bytes(redacted_bytes, Some(redact_dst)).unwrap();
    let (rw, rh, rgba) = rws.render_page_rgba(0, 600).unwrap();
    assert!(rw > 100 && rh > 100 && rgba.len() == rw * rh * 4);

    // ─── 2) İmza Çizim + Kalıcı Kitaplık + Ofis Kaşeleri + Tarih/Saat Damgası Gömme ───
    let stamps_dir = dir.path().join("stamps");
    let sig_png = rasterize_signature_png(
        &[
            vec![[0.10, 0.65], [0.30, 0.25], [0.55, 0.72], [0.85, 0.35]],
            vec![[0.15, 0.80], [0.80, 0.80]],
        ],
        [15, 23, 42],
        3.2,
    )
    .unwrap();
    let sig_img = image::load_from_memory(&sig_png).unwrap().to_rgba8();
    assert!(sig_img.pixels().any(|p| p[3] == 0), "İmza arka planı şeffaf olmalı");
    assert!(sig_img.pixels().any(|p| p[3] > 200), "İmza mürekkep pikselleri olmalı");

    let e1 = add_stamp_png_to_library(
        &stamps_dir,
        "Resmi Imzam",
        StampEntryKind::HandwrittenSignature,
        &sig_png,
    )
    .unwrap();
    let office_png = render_stamp_png("ASLI GİBİDİR", [29, 78, 216], "24.12.2026 14:30").unwrap();
    let e2 = add_stamp_png_to_library(
        &stamps_dir,
        "Asli Gibidir Kase",
        StampEntryKind::OfficeStamp,
        &office_png,
    )
    .unwrap();

    let loaded_lib = load_stamp_library_from_dir(&stamps_dir);
    assert_eq!(loaded_lib.len(), 2);
    assert!(stamps_dir.join("stamps.json").is_file());
    assert!(stamps_dir.join(&e1.file_name).is_file());
    let reloaded_png = load_stamp_png_bytes(&stamps_dir, &e1).unwrap();
    assert!(reloaded_png.starts_with(b"\x89PNG"));

    let ts_now = format_local_timestamp_tr();
    assert_eq!(ts_now.len(), 16, "GG.AA.YYYY HH:MM biçimi bekleniyor: {}", ts_now);
    let ts_lbl = format_signed_timestamp_label("24.12.2026 14:30");
    assert_eq!(ts_lbl, "İmzalandı: 24.12.2026 14:30");

    let signed_pdf = dir.path().join("imzali_belge.pdf");
    embed_signature_or_stamp_to_file(
        &redact_src,
        &signed_pdf,
        0,
        &reloaded_png,
        StampPlacement::BottomRight,
        0.26,
        Some(&ts_lbl),
    )
    .unwrap();
    let signed_bytes = std::fs::read(&signed_pdf).unwrap();
    let signed_text = extract_single_page_text_from_slice(&signed_bytes, 0).unwrap();
    assert!(
        signed_text.contains("24.12.2026 14:30"),
        "Tarih/saat damgası PDF sayfasında bulunamadı: {}",
        signed_text
    );
    let mut sws = PdfWorkspace::default();
    sws.open_bytes(signed_bytes, Some(signed_pdf)).unwrap();
    let (sw, sh, srgba) = sws.render_page_rgba(0, 600).unwrap();
    assert!(sw > 100 && sh > 100 && srgba.len() == sw * sh * 4);

    // Kitaplıktan silme doğrulaması
    remove_stamp_from_library(&stamps_dir, &e2.id).unwrap();
    assert_eq!(load_stamp_library_from_dir(&stamps_dir).len(), 1);
    assert!(!stamps_dir.join(&e2.file_name).exists());

    // ─── 3) PDF Yer İmleri (/Outlines) Yazma, Okuma & Otomatik İçindekiler ───
    let bm_src = dir.path().join("kitap_taslak.pdf");
    let bm_dst = dir.path().join("kitap_yerimleri.pdf");
    std::fs::write(
        &bm_src,
        create_sample_pdf(&[
            "1. GIRIS VE AMAC\nBu belge otomatik icindekiler testi icindir.",
            "1.1 Teknik Mimari\nSaf Native Rust PDF motoru ayrintilari.",
            "2. SONUC\nTum kontroller basariyla tamamlandi.",
        ])
        .unwrap(),
    )
    .unwrap();

    let auto_bm = auto_generate_bookmarks_from_headings(&bm_src).unwrap();
    assert_eq!(auto_bm.len(), 3);
    assert_eq!(auto_bm[0].page_index, 0);
    assert!(auto_bm[0].title.contains("GIRIS"));
    assert_eq!(auto_bm[1].page_index, 1);
    assert_eq!(auto_bm[1].level, 1);
    assert!(auto_bm[1].title.contains("1.1"));
    assert_eq!(auto_bm[2].page_index, 2);
    assert!(auto_bm[2].title.contains("SONUC"));

    let custom_bm = vec![
        PdfBookmarkItem {
            title: "Bölüm 1: Giriş".to_string(),
            page_index: 0,
            level: 0,
        },
        PdfBookmarkItem {
            title: "1.1 Şirket Özeti".to_string(),
            page_index: 1,
            level: 1,
        },
        PdfBookmarkItem {
            title: "Bölüm 2: Değerlendirme".to_string(),
            page_index: 2,
            level: 0,
        },
    ];
    write_pdf_bookmarks(&bm_src, &bm_dst, &custom_bm).unwrap();
    let roundtrip_bm = read_pdf_bookmarks(&bm_dst).unwrap();
    assert_eq!(roundtrip_bm, custom_bm);

    // /Catalog altında /Outlines kökü ve /Count doğrulaması
    let bm_doc = lopdf::Document::load(&bm_dst).unwrap();
    let root_id = bm_doc.trailer.get(b"Root").unwrap().as_reference().unwrap();
    let cat_dict = bm_doc.get_object(root_id).unwrap().as_dict().unwrap();
    let out_id = cat_dict.get(b"Outlines").unwrap().as_reference().unwrap();
    let out_dict = bm_doc.get_object(out_id).unwrap().as_dict().unwrap();
    assert!(out_dict.has(b"First") && out_dict.has(b"Last"));
    assert_eq!(out_dict.get(b"Count").unwrap().as_i64().unwrap(), 3);

    // ─── 4) Sorun Bildir / Geri Bildirim Yardımcıları ───
    let sys = FeedbackSystemInfo {
        app_version: crate::updater::CURRENT_VERSION.to_string(),
        os_info: "Windows".to_string(),
        theme_label: ThemeMode::Dark.label_tr().to_string(),
        ram_mb: 64.5,
        multisampling: 0,
    };
    assert_eq!(sys.app_version, "1.11.3");

    let md_with_sys = build_feedback_markdown(
        FeedbackCategory::Bug,
        "Karartma testi başlığı",
        "Türkçe karakterli açıklama: şğüöçıİ.",
        true,
        &sys,
    );
    assert!(md_with_sys.contains("AnvilPress v1.11.3"));
    assert!(md_with_sys.contains("Windows"));
    assert!(md_with_sys.contains("multisampling=0"));
    assert!(md_with_sys.contains("64.5 MB"));
    assert!(md_with_sys.contains("Hata Bildir"));
    for forbidden in ["Anvil Office Suite", "MS Word", "MS Excel", "MS Office", "Tugbay"] {
        assert!(!md_with_sys.contains(forbidden));
    }

    let md_no_sys = build_feedback_markdown(
        FeedbackCategory::Feature,
        "Yeni özellik",
        "Kısa öneri",
        false,
        &sys,
    );
    assert!(!md_no_sys.contains("multisampling=0"));
    assert!(md_no_sys.contains("Özellik Önerisi"));

    let gh_url = build_github_issue_url(
        FeedbackCategory::Performance,
        "Büyük PDF açılış hızı",
        "Detay metni",
        true,
        &sys,
    );
    assert!(gh_url.starts_with("https://github.com/mertdmrc8/AnvilPress/issues/new?title="));
    assert!(gh_url.contains("&body="));
    assert!(gh_url.ends_with("&labels=performance"));
    assert!(!gh_url.contains(' '), "URL boşluk içermemeli");

    // ─── 5) Varsayılan PDF Programı Kayıt Defteri Girdileri (Saf Test, Host Registry Değişmez) ───
    let reg_entries =
        default_app_registry_entries(Path::new(r"C:\Program Files\AnvilPress\AnvilPress.exe"));
    assert!(reg_entries.iter().any(|e| {
        e.subkey == r"Software\Classes\AnvilPress.PDF\shell\open\command"
            && e.value_data == r#""C:\Program Files\AnvilPress\AnvilPress.exe" "%1""#
    }));
    assert!(reg_entries.iter().any(|e| {
        e.subkey == r"Software\Classes\AnvilPress.PDF\DefaultIcon"
            && e.value_data == r#""C:\Program Files\AnvilPress\AnvilPress.exe",0"#
    }));
    assert!(reg_entries.iter().any(|e| {
        e.subkey == r"Software\Classes\.pdf\OpenWithProgids" && e.value_name == "AnvilPress.PDF"
    }));
    assert!(reg_entries.iter().any(|e| {
        e.subkey == r"Software\AnvilPress\Capabilities\FileAssociations"
            && e.value_name == ".pdf"
            && e.value_data == "AnvilPress.PDF"
    }));
    assert!(reg_entries.iter().any(|e| {
        e.subkey == r"Software\RegisteredApplications"
            && e.value_name == "AnvilPress"
            && e.value_data == r"Software\AnvilPress\Capabilities"
    }));

    // ─── 6) Başsız UI Render Testi (Tüm 4 Yeni Modal + Ayarlar + 5 Tema) ───
    let ui_ctx = egui::Context::default();
    let mut app = crate::app::AnvilPressApp::new(&ui_ctx, None);
    app.ws.open_file(&bm_dst).unwrap();
    app.redaction_state.open = true;
    app.redaction_state.rects.push(RedactionRect {
        page_index: 0,
        norm_rect: [0.1, 0.1, 0.5, 0.2],
    });
    app.signature_modal_open = true;
    app.bookmarks_state.open = true;
    app.bookmarks_state.items = custom_bm;
    app.feedback_state.open = true;
    app.settings_modal_open = true;

    for (ti, &mode) in ThemeMode::ALL.iter().enumerate() {
        app.settings.theme = mode;
        app.stamp_studio.tab = match ti % 3 {
            0 => StampStudioTab::DrawSignature,
            1 => StampStudioTab::Library,
            _ => StampStudioTab::OfficeStamps,
        };
        run_frame(&mut app, &ui_ctx, Vec2::new(1340.0, 820.0), Vec::new());
    }
}

#[test]
fn test_v170_bates_numbering_watermark_metadata_scrub_and_image_extract() {
    use crate::app::CommandModal;
    use crate::converter::export_images_to_pdf;
    use crate::pdf_engine::{
        apply_page_or_bates_numbering, apply_watermark_and_headers, create_sample_acroform_pdf,
        extract_embedded_images, extract_embedded_images_from_slice, fold_turkish,
        format_page_or_bates_label, inspect_pdf_metadata, inspect_pdf_metadata_from_slice,
        update_or_scrub_pdf_metadata_in_slice, write_pdf_bookmarks_to_slice, PageNumberConfig,
        PdfBookmarkItem, StampAnchor, WatermarkHeaderConfig,
    };

    let dir = tempfile::tempdir().unwrap();

    // ─── 1) Sayfa & Bates Numaralandırma (DAVA-2026-0001, DAVA-2026-0002) ───
    let base_src = dir.path().join("bates_src.pdf");
    let bates_dst = dir.path().join("bates_out.pdf");
    std::fs::write(
        &base_src,
        create_sample_pdf(&["Dava Dilekcesi Sayfa Bir", "Ek Belge Sayfa Iki"]).unwrap(),
    )
    .unwrap();

    let bates_cfg = PageNumberConfig {
        prefix: "DAVA-2026-".to_string(),
        suffix: String::new(),
        start_number: 1,
        zero_pad: 4,
        include_total: false,
        anchor: StampAnchor::BottomRight,
        font_size: 10.0,
        color_rgb: [0.15, 0.18, 0.25],
        margin_pt: 24.0,
        start_page: 0,
        end_page: 1,
    };
    assert_eq!(format_page_or_bates_label(&bates_cfg, 0, 2), "DAVA-2026-0001");
    assert_eq!(format_page_or_bates_label(&bates_cfg, 1, 2), "DAVA-2026-0002");

    let stamped_pages = apply_page_or_bates_numbering(&base_src, &bates_dst, &bates_cfg).unwrap();
    assert_eq!(stamped_pages, 2);

    let bates_doc = lopdf::Document::load(&bates_dst).unwrap();
    let p1_txt = bates_doc.extract_text(&[1]).unwrap_or_default();
    let p2_txt = bates_doc.extract_text(&[2]).unwrap_or_default();
    assert!(
        p1_txt.contains("DAVA-2026-0001"),
        "Sayfa 1 Bates numarası bulunamadı: {}",
        p1_txt
    );
    assert!(
        p2_txt.contains("DAVA-2026-0002"),
        "Sayfa 2 Bates numarası bulunamadı: {}",
        p2_txt
    );
    let mut bws = PdfWorkspace::default();
    bws.open_file(&bates_dst).unwrap();
    let (bw, bh, brgba) = bws.render_page_rgba(0, 600).unwrap();
    assert!(bw > 100 && bh > 100 && brgba.len() == bw * bh * 4);

    // ─── 2) Açılı Metin Filigranı (GİZLİ) & Üst/Alt Bilgi Yer Tutucuları ───
    let wm_dst = dir.path().join("watermark_hf_out.pdf");
    let wm_cfg = WatermarkHeaderConfig {
        watermark_text: "GİZLİ".to_string(),
        watermark_angle_deg: 45.0,
        watermark_font_size: 60.0,
        watermark_opacity: 0.25,
        watermark_color_rgb: [0.82, 0.16, 0.18],
        header_left: "AnvilPress Rapor".to_string(),
        header_center: String::new(),
        header_right: "Kod: 2026".to_string(),
        footer_left: "Gizli Belge".to_string(),
        footer_center: "Sayfa {{sayfa}} / {{toplam}}".to_string(),
        footer_right: "P{{page}}-{{total}}".to_string(),
        hf_font_size: 9.5,
    };
    let wm_pages = apply_watermark_and_headers(&base_src, &wm_dst, &wm_cfg).unwrap();
    assert_eq!(wm_pages, 2);

    let wm_doc = lopdf::Document::load(&wm_dst).unwrap();
    let wp1 = wm_doc.extract_text(&[1]).unwrap_or_default();
    let wp2 = wm_doc.extract_text(&[2]).unwrap_or_default();
    assert!(
        fold_turkish(&wp1).contains("gizli"),
        "Sayfa 1 açılı filigran metni bulunamadı: {}",
        wp1
    );
    assert!(
        wp1.contains("Sayfa 1 / 2") && wp1.contains("P1-2"),
        "Sayfa 1 alt bilgi yer tutucusu çözülemedi: {}",
        wp1
    );
    assert!(
        wp2.contains("Sayfa 2 / 2") && wp2.contains("P2-2"),
        "Sayfa 2 alt bilgi yer tutucusu çözülemedi: {}",
        wp2
    );
    assert!(wp1.contains("AnvilPress Rapor") && wp1.contains("Kod: 2026"));

    // hayro ile sorunsuz render doğrula
    let mut wws = PdfWorkspace::default();
    wws.open_file(&wm_dst).unwrap();
    let (ww, wh, wrgba) = wws.render_page_rgba(1, 600).unwrap();
    assert!(ww > 100 && wh > 100 && wrgba.len() == ww * wh * 4);

    // ─── 3) Meta Veri & Gizlilik Denetçisi (İncele, Düzenle, Tam Temizlik) ───
    let meta_src = dir.path().join("meta_form.pdf");
    create_sample_acroform_pdf(&meta_src).unwrap();
    let raw_form = std::fs::read(&meta_src).unwrap();
    let with_bm = write_pdf_bookmarks_to_slice(
        &raw_form,
        &[PdfBookmarkItem {
            title: "Form Sayfası".to_string(),
            page_index: 0,
            level: 0,
        }],
    )
    .unwrap();
    let with_meta = update_or_scrub_pdf_metadata_in_slice(
        &with_bm,
        "Gizli Denetim Dosyası",
        "Hukuk Birimi",
        "Gizlilik Kontrolü",
        "denetim, gizli, meta",
        false,
    )
    .unwrap();
    // Ayrıca sahte bir XMP /Metadata akışı ekleyip scrub_all=true ile silindiğini kanıtla
    let mut xmp_doc = lopdf::Document::load_mem(&with_meta).unwrap();
    let xmp_stream_id = xmp_doc.add_object(lopdf::Stream::new(
        lopdf::dictionary! { "Type" => "Metadata", "Subtype" => "XML" },
        b"<x:xmpmeta><dc:creator>GizliXmpYazar</dc:creator></x:xmpmeta>".to_vec(),
    ));
    let root_id = xmp_doc.trailer.get(b"Root").unwrap().as_reference().unwrap();
    xmp_doc
        .get_object_mut(root_id)
        .unwrap()
        .as_dict_mut()
        .unwrap()
        .set("Metadata", lopdf::Object::Reference(xmp_stream_id));
    let mut with_xmp = Vec::new();
    xmp_doc.save_to(&mut with_xmp).unwrap();
    let xmp_path = dir.path().join("meta_xmp.pdf");
    std::fs::write(&xmp_path, &with_xmp).unwrap();

    let info_before = inspect_pdf_metadata(&xmp_path).unwrap();
    assert_eq!(info_before.title, "Gizli Denetim Dosyası");
    assert_eq!(info_before.author, "Hukuk Birimi");
    assert_eq!(info_before.subject, "Gizlilik Kontrolü");
    assert_eq!(info_before.keywords, "denetim, gizli, meta");
    assert_eq!(info_before.producer, "AnvilPress");
    assert_eq!(info_before.page_count, 1);
    assert!(info_before.form_field_count >= 1);
    assert_eq!(info_before.bookmark_count, 1);
    assert!(info_before.file_size_bytes > 100);

    let scrubbed = update_or_scrub_pdf_metadata_in_slice(&with_xmp, "", "", "", "", true).unwrap();
    let info_after = inspect_pdf_metadata_from_slice(&scrubbed).unwrap();
    assert!(info_after.title.is_empty());
    assert!(info_after.author.is_empty());
    assert!(info_after.subject.is_empty());
    assert!(info_after.keywords.is_empty());
    assert!(info_after.creator.is_empty());
    assert!(info_after.producer.is_empty());

    let scrubbed_doc = lopdf::Document::load_mem(&scrubbed).unwrap();
    assert!(!scrubbed_doc.trailer.has(b"Info"));
    let s_root = scrubbed_doc.trailer.get(b"Root").unwrap().as_reference().unwrap();
    let s_cat = scrubbed_doc.get_object(s_root).unwrap().as_dict().unwrap();
    assert!(
        !s_cat.has(b"Metadata"),
        "XMP /Metadata akışı scrub_all=true ile tamamen silinmeli!"
    );

    // ─── 4) PDF'ten Gömülü Görselleri Toplu Çıkar (DCTDecode JPG + FlateDecode PNG) ───
    let img_src_1 = dir.path().join("sample_photo_1.png");
    let img_src_2 = dir.path().join("sample_photo_2.png");
    let mut r1 = image::RgbaImage::new(64, 48);
    for (x, y, px) in r1.enumerate_pixels_mut() {
        *px = image::Rgba([(x * 3) as u8, (y * 4) as u8, 180, 255]);
    }
    r1.save(&img_src_1).unwrap();
    let mut r2 = image::RgbaImage::new(40, 40);
    for px in r2.pixels_mut() {
        *px = image::Rgba([30, 190, 90, 255]);
    }
    r2.save(&img_src_2).unwrap();

    let imgs_pdf = dir.path().join("from_images.pdf");
    export_images_to_pdf(&[img_src_1.clone(), img_src_2.clone()], &imgs_pdf).unwrap();

    let img_meta = inspect_pdf_metadata(&imgs_pdf).unwrap();
    assert_eq!(img_meta.image_count, 2, "2 gömülü görsel sayılmalı!");

    let extract_dir = dir.path().join("extracted_imgs");
    let extracted = extract_embedded_images(&imgs_pdf, &extract_dir).unwrap();
    assert_eq!(extracted.len(), 2, "2 gömülü görsel çıkarılmalı!");
    assert_eq!(extracted[0].width, 64);
    assert_eq!(extracted[0].height, 48);
    assert_eq!(extracted[0].format, "jpg");
    assert_eq!(extracted[1].width, 40);
    assert_eq!(extracted[1].height, 40);
    for item in &extracted {
        assert!(item.file_path.is_file(), "Çıkarılan görsel dosyası diskte olmalı");
        let opened = image::open(&item.file_path).expect("Çıkarılan görsel geçerli okunabilir olmalı");
        assert_eq!(opened.width(), item.width);
        assert_eq!(opened.height(), item.height);
    }

    // FlateDecode + SMask şeffaf PNG gömülü görsel çıkarma doğrulaması
    let mut png_ws = PdfWorkspace::default();
    png_ws.open_bytes(create_sample_pdf(&["PNG Gömme Testi"]).unwrap(), None).unwrap();
    let sig_png = rasterize_signature_png(&[vec![[0.1, 0.5], [0.9, 0.5]]], [20, 48, 138], 3.0).unwrap();
    png_ws.add_image_overlay(0, [0.2, 0.2, 0.6, 0.4], &sig_png).unwrap();
    let flate_dir = dir.path().join("extracted_flate");
    let flate_imgs =
        extract_embedded_images_from_slice(png_ws.bytes.as_ref().unwrap(), &flate_dir).unwrap();
    assert_eq!(flate_imgs.len(), 1);
    assert_eq!(flate_imgs[0].format, "png");
    let decoded_png = image::open(&flate_imgs[0].file_path).unwrap();
    assert_eq!(decoded_png.width(), flate_imgs[0].width);
    assert_eq!(decoded_png.height(), flate_imgs[0].height);

    // ─── 5) 5 Tema Başsız UI Render & Yasaklı Marka Dizgesi Kontrolü ───
    let ui_ctx = egui::Context::default();
    let mut app = AnvilPressApp::new(&ui_ctx, None);
    app.ws.open_file(&bates_dst).unwrap();

    let modal_variants = [
        CommandModal::PageNumbers {
            config: bates_cfg,
            all_pages: true,
            start_page_1: 1,
            end_page_1: 2,
        },
        CommandModal::Watermark { config: wm_cfg },
        CommandModal::DocProperties {
            info: info_before.clone(),
            title: info_before.title.clone(),
            author: info_before.author.clone(),
            subject: info_before.subject.clone(),
            keywords: info_before.keywords.clone(),
            page_w_mm: 210.0,
            page_h_mm: 297.0,
        },
    ];

    for &mode in ThemeMode::ALL {
        app.settings.theme = mode;
        for mv in &modal_variants {
            app.command_modal = Some(mv.clone());
            run_frame(&mut app, &ui_ctx, Vec2::new(1340.0, 820.0), Vec::new());
        }
    }
    app.command_modal = None;

    // Tüm UI kaynak dosyalarında yasaklı marka metni olmadığını doğrula
    let src_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    for file_name in ["app.rs", "modals.rs", "theme.rs", "icons.rs", "quick_wheel.rs"] {
        let content = std::fs::read_to_string(src_dir.join(file_name)).unwrap();
        for forbidden in [
            "Anvil Office Suite",
            "MS Word",
            "MS Excel",
            "MS Office",
            "Tugbay",
        ] {
            assert!(
                !content.contains(forbidden),
                "Yasaklı marka dizgesi {} dosyasında bulundu: {}",
                file_name,
                forbidden
            );
        }
    }
}

/// 52 sayfalık Ofis QA Denetim Raporu v1.8.0 regresyon paketi (P01–P05):
/// - P01: Döndürme ve Geri Al (Undo/Redo) boyunca seçili sayfanın sabit kalması ve geri yüklenmesi
/// - P02: ISO 32000-1 PDFDocEncoding + UTF-16BE yer imi / üst veri çözme + uzun yer imi başlığı düzeni
/// - P03: Arama toplam eşleşme vs satır sayısı (`9 eşleşme (8 satır)`), Türkçe duyarlı (`FİŞ` != `OFİS`) ve Tam sözcük
/// - P04: Sayfaları Çıkar (`28-29,1,24,28`) sıra/tekrar koruma, ilgili yer imlerini taşıma, canlı önizleme & bayat hata temizliği
/// - P05: Çift Görünüm (Two-Page Spread) bağımsız sağ sayfa (47) seçimi, doğru sayfa çoğaltma ve Undo ile sayfa 47'ye dönüş
#[test]
fn test_v180_audit_p01_to_p05_encoding_search_extract_spread_and_undo() {
    use crate::app::{CommandModal, LeftTab, ViewLayout};
    use crate::pdf_engine::{
        decode_pdf_text_string, extract_all_pages_text_from_slice, extract_outlines_from_slice,
        extract_pages_with_options, inspect_pdf_metadata_from_slice, lowercase_turkish_exact,
        parse_page_range_ordered, read_metadata_from_slice, read_pdf_bookmarks_from_slice,
        search_text_in_bytes_with_options, write_pdf_bookmarks_to_slice, PdfBookmarkItem,
        SearchOptions,
    };
    use lopdf::content::{Content, Operation};
    use lopdf::{dictionary, Document, Object, Stream};

    let dir = tempfile::tempdir().unwrap();

    // ─── P01: Döndürme + Geri Al sırasında seçili sayfa ve yakınlaştırma kararlılığı ───
    {
        let pdf4 = create_sample_pdf(&["Sayfa 1", "Sayfa 2", "Sayfa 3", "Sayfa 4"]).unwrap();
        let ctx = egui::Context::default();
        let mut app = AnvilPressApp::new(&ctx, None);
        app.ws.open_bytes(pdf4, None).unwrap();
        app.zoom_fit = true;
        app.jump_to_page(2); // 3/4
        for _ in 0..5 {
            run_frame(&mut app, &ctx, Vec2::new(1340.0, 820.0), Vec::new());
        }
        assert_eq!(app.current_page, 2);
        let portrait_scale = app.last_effective_scale;

        // 3. sayfayı 90° döndür (modal/menü ile aynı yol)
        app.ws.selected_page = app.current_page;
        app.ws.rotate_pages(&[2], 90).unwrap();
        app.invalidate_textures();
        app.lock_page_view(2);

        // Düzen yeniden hesaplanırken HİÇBİR karede 2/4'e veya eski ölçeğe kaymamalı!
        let mut first_rot_scale = 0.0_f32;
        for frame_i in 0..6 {
            run_frame(&mut app, &ctx, Vec2::new(1340.0, 820.0), Vec::new());
            assert_eq!(
                app.current_page, 2,
                "P01: Döndürme sonrası {}. karede sayfa 3/4 dışına kaydı ({}/4)!",
                frame_i,
                app.current_page + 1
            );
            if frame_i == 0 {
                first_rot_scale = app.last_effective_scale;
            } else {
                assert!(
                    (app.last_effective_scale - first_rot_scale).abs() < 0.01,
                    "P01: Döndürme sonrası {}. karede yakınlaştırma titredi (ilk={:.3}, şimdi={:.3})",
                    frame_i,
                    first_rot_scale,
                    app.last_effective_scale
                );
            }
        }
        assert!(
            (first_rot_scale - portrait_scale).abs() > 0.05,
            "P01: İlk döndürme karesinde yatay ölçeğe anında geçilmeli (portre={:.3}, yatay={:.3})",
            portrait_scale,
            first_rot_scale
        );

        // Undo -> 3. sayfa yeniden dikey ve current_page == 2 kalmalı
        app.perform_undo().unwrap();
        for _ in 0..4 {
            run_frame(&mut app, &ctx, Vec2::new(1340.0, 820.0), Vec::new());
            assert_eq!(app.current_page, 2, "P01: Undo sonrası sayfa 3 korunmalı");
        }
        let (w3, h3) = app.ws.page_sizes[2];
        assert!(h3 > w3, "P01: Undo sonrası 3. sayfa yeniden dikey olmalı");
    }

    // ─── P02: ISO 32000-1 PDFDocEncoding & UTF-16BE yer imi / üst veri çözme ───
    {
        // PDFDocEncoding: 0xFC='ü', 0x9A='ı', 0x80='•', 0xD6='Ö', 0xE7='ç', 0xF6='ö', 0x84='—', 0x85='–', 0x83='…', 0x8A='−', 0xA0='€'
        let raw_pdfdoc = b"PDF d\xFCzenleme ve kay\x9At denetimi \x80 \xD6zet \x84 \xE7\xF6z\xFCm \x85 100\xA0 \x8A 1\x83";
        let decoded = decode_pdf_text_string(raw_pdfdoc);
        assert_eq!(
            decoded,
            "PDF düzenleme ve kayıt denetimi • Özet — çözüm – 100€ − 1…"
        );
        assert!(!decoded.contains('?') && !decoded.contains('\u{FFFD}'));

        // UTF-16BE BOM ile tam Türkçe metin
        let utf16_src = "Özet • PDF düzenleme ve kayıt denetimi — ŞĞÜÖÇıİ";
        let mut utf16_bytes = vec![0xFE, 0xFF];
        for u in utf16_src.encode_utf16() {
            utf16_bytes.extend_from_slice(&u.to_be_bytes());
        }
        assert_eq!(decode_pdf_text_string(&utf16_bytes), utf16_src);

        // UTF-8 BOM ve BOM'suz çok-baytlı UTF-8
        let mut utf8_bom = vec![0xEF, 0xBB, 0xBF];
        utf8_bom.extend_from_slice("Türkçe Başlık • Özet".as_bytes());
        assert_eq!(decode_pdf_text_string(&utf8_bom), "Türkçe Başlık • Özet");
        assert_eq!(
            decode_pdf_text_string("PDF düzenleme ve kayıt denetimi".as_bytes()),
            "PDF düzenleme ve kayıt denetimi"
        );

        // Gerçek PDF /Outlines + /Info içinde PDFDocEncoding baytlarını doğrudan test et
        let base_pdf = create_sample_pdf(&["Kapak", "Bölüm 2"]).unwrap();
        let mut doc = Document::load_mem(&base_pdf).unwrap();
        let pages: Vec<_> = doc.get_pages().into_values().collect();
        let bm_title_pdfdoc = b"PDF d\xFCzenleme ve kay\x9At denetimi \x80 \xD6zet".to_vec();
        let long_bm_title =
            "Çok uzun bölüm başlığı: Kurumsal finansal raporlama, PDF düzenleme ve kayıt denetimi özeti — Ek 2026";
        let mut long_utf16 = vec![0xFE, 0xFF];
        for u in long_bm_title.encode_utf16() {
            long_utf16.extend_from_slice(&u.to_be_bytes());
        }

        let outlines_id = doc.new_object_id();
        let item1_id = doc.new_object_id();
        let item2_id = doc.new_object_id();
        doc.objects.insert(
            item1_id,
            Object::Dictionary(dictionary! {
                "Title" => Object::string_literal(bm_title_pdfdoc.clone()),
                "Parent" => Object::Reference(outlines_id),
                "Next" => Object::Reference(item2_id),
                "Dest" => Object::Array(vec![Object::Reference(pages[0]), Object::Name(b"Fit".to_vec())]),
            }),
        );
        doc.objects.insert(
            item2_id,
            Object::Dictionary(dictionary! {
                "Title" => Object::string_literal(long_utf16),
                "Parent" => Object::Reference(outlines_id),
                "Prev" => Object::Reference(item1_id),
                "Dest" => Object::Array(vec![Object::Reference(pages[1]), Object::Name(b"Fit".to_vec())]),
            }),
        );
        doc.objects.insert(
            outlines_id,
            Object::Dictionary(dictionary! {
                "Type" => "Outlines",
                "First" => Object::Reference(item1_id),
                "Last" => Object::Reference(item2_id),
                "Count" => 2,
            }),
        );
        let root_id = doc.trailer.get(b"Root").unwrap().as_reference().unwrap();
        doc.get_object_mut(root_id)
            .unwrap()
            .as_dict_mut()
            .unwrap()
            .set("Outlines", Object::Reference(outlines_id));
        let info_id = doc.add_object(dictionary! {
            "Title" => Object::string_literal(bm_title_pdfdoc),
        });
        doc.trailer.set("Info", Object::Reference(info_id));
        let mut encoded_pdf = Vec::new();
        doc.save_to(&mut encoded_pdf).unwrap();

        let outlines = extract_outlines_from_slice(&encoded_pdf);
        assert_eq!(outlines.len(), 2);
        assert_eq!(outlines[0].title, "PDF düzenleme ve kayıt denetimi • Özet");
        assert_eq!(outlines[1].title, long_bm_title);

        let bms = read_pdf_bookmarks_from_slice(&encoded_pdf).unwrap();
        assert_eq!(bms[0].title, "PDF düzenleme ve kayıt denetimi • Özet");

        let meta1 = read_metadata_from_slice(&encoded_pdf).unwrap();
        assert_eq!(meta1.title, "PDF düzenleme ve kayıt denetimi • Özet");
        let meta2 = inspect_pdf_metadata_from_slice(&encoded_pdf).unwrap();
        assert_eq!(meta2.title, "PDF düzenleme ve kayıt denetimi • Özet");

        // Uzun yer imi başlığıyla İçindekiler sol panelini çiz — paniksiz ve sayfa sütunu sabit
        let ctx = egui::Context::default();
        let mut app = AnvilPressApp::new(&ctx, None);
        app.ws.open_bytes(encoded_pdf, None).unwrap();
        app.left_tab = LeftTab::Bookmarks;
        app.outlines = outlines;
        app.outlines_loaded_rev = Some(app.ws.revision);
        run_frame(&mut app, &ctx, Vec2::new(1340.0, 820.0), Vec::new());
    }

    // ─── P03: Toplam eşleşme vs satır sayısı + Türkçe duyarlı (`FİŞ` != `OFİS`) + Tam sözcük ───
    {
        // Gerçek ToUnicode CMap ile Türkçe `Ş/ş/İ/ı` barındıran PDF oluştur:
        // 0x01='Ş', 0x02='ş', 0x03='İ', 0x04='ı', 0x05='Ğ', 0x06='ğ'
        let encode_tr = |s: &str| -> Vec<u8> {
            s.chars()
                .map(|c| match c {
                    'Ş' => 0x01,
                    'ş' => 0x02,
                    'İ' => 0x03,
                    'ı' => 0x04,
                    'Ğ' => 0x05,
                    'ğ' => 0x06,
                    other => other as u8,
                })
                .collect()
        };
        let cmap = b"/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def
/CMapName /Adobe-Identity-UCS def
/CMapType 2 def
1 begincodespacerange
<00> <FF>
endcodespacerange
6 beginbfchar
<01> <015E>
<02> <015F>
<03> <0130>
<04> <0131>
<05> <011E>
<06> <011F>
endbfchar
endcmap
CMapName currentdict /CMap defineresource pop
end
end";
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let cmap_id = doc.add_object(Stream::new(dictionary! {}, cmap.to_vec()));
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => "WinAnsiEncoding",
            "ToUnicode" => Object::Reference(cmap_id),
        });
        let res_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        });
        let lines = [
            "Satir 1: 3.555 TL ve 3.555 TL cift tutar",
            "Satir 2: 3.555 TL",
            "Satir 3: 3.555 TL",
            "Satir 4: 3.555 TL",
            "Satir 5: 3.555 TL",
            "Satir 6: 3.555 TL",
            "Satir 7: 3.555 TL",
            "Satir 8: 3.555 TL",
            "F\u{0130}\u{015E} kesildi ve fi\u{015F} onaylandi",
            "Fi\u{015F} numarasi 42",
            "OF\u{0130}S malzemeleri ve ofis gideri",
            "Yeni afi\u{015F} tasarimi",
            "\u{0130}STANBUL ve istanbul",
            "I\u{011E}DIR ve \u{0131}\u{011F}d\u{0131}r",
        ];
        let mut ops = vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec![Object::Name(b"F1".to_vec()), 12.0.into()]),
            Operation::new("TL", vec![16.0.into()]),
            Operation::new("Td", vec![40.0.into(), 780.0.into()]),
        ];
        for (i, line) in lines.iter().enumerate() {
            let enc = encode_tr(line);
            if i == 0 {
                ops.push(Operation::new("Tj", vec![Object::string_literal(enc)]));
            } else {
                ops.push(Operation::new("'", vec![Object::string_literal(enc)]));
            }
        }
        ops.push(Operation::new("ET", vec![]));
        let content_bytes = Content { operations: ops }.encode().unwrap();
        let content_id = doc.add_object(Stream::new(dictionary! {}, content_bytes));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.0.into(), 0.0.into(), 595.0.into(), 842.0.into()],
            "Contents" => content_id,
            "Resources" => res_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let cat_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", cat_id);
        let mut search_pdf = Vec::new();
        doc.save_to(&mut search_pdf).unwrap();

        // 8 satırda 9 adet `3.555` eşleşmesi
        let r_num = search_text_in_bytes_with_options(&search_pdf, 1, "3.555", SearchOptions::default());
        assert_eq!(r_num.total_occurrences, 9, "P03: 9 eşleşme bulunmalı");
        assert_eq!(r_num.matching_lines, 8, "P03: 8 satır eşleşmeli");
        assert_eq!(r_num.hits.len(), 9);
        assert_eq!(r_num.hits[0].occurrence_in_line, 1);
        assert_eq!(r_num.hits[0].line_occurrences, 2);
        assert_eq!(r_num.hits[1].occurrence_in_line, 2);

        // Türkçe duyarlı=true, Tam sözcük=false: `FİŞ` -> FİŞ, fiş, Fiş, afiş (4) — OFİS/ofis EŞLEŞMEZ!
        let r_fis_tr = search_text_in_bytes_with_options(
            &search_pdf,
            1,
            "FİŞ",
            SearchOptions {
                turkish_exact: true,
                whole_word: false,
            },
        );
        assert_eq!(
            r_fis_tr.total_occurrences, 4,
            "P03: Türkçe duyarlı aramada FİŞ, OFİS ile eşleşmemeli!"
        );

        // Türkçe duyarlı=true, Tam sözcük=true: `FİŞ` -> yalnızca FİŞ, fiş, Fiş (3) — afiş de elenir!
        let r_fis_ww = search_text_in_bytes_with_options(
            &search_pdf,
            1,
            "FİŞ",
            SearchOptions {
                turkish_exact: true,
                whole_word: true,
            },
        );
        assert_eq!(
            r_fis_ww.total_occurrences, 3,
            "P03: Tam sözcük modunda afiş elenmeli"
        );

        // Türkçe duyarlı=false: OFİS ve ofis de katlanır (6 eşleşme)
        let r_fis_fold = search_text_in_bytes_with_options(
            &search_pdf,
            1,
            "FİŞ",
            SearchOptions {
                turkish_exact: false,
                whole_word: false,
            },
        );
        assert_eq!(r_fis_fold.total_occurrences, 6);

        // İ↔i ve I↔ı doğruluğu
        assert_eq!(lowercase_turkish_exact("İSTANBUL"), "istanbul");
        assert_eq!(lowercase_turkish_exact("IĞDIR"), "ığdır");
        assert_ne!(lowercase_turkish_exact("IŞIK"), lowercase_turkish_exact("ISIK"));
        let r_ist = search_text_in_bytes_with_options(&search_pdf, 1, "İSTANBUL", SearchOptions::default());
        assert_eq!(r_ist.total_occurrences, 2);
        let r_igd = search_text_in_bytes_with_options(&search_pdf, 1, "IĞDIR", SearchOptions::default());
        assert_eq!(r_igd.total_occurrences, 2);
    }

    // ─── P04: Sayfaları Çıkar sıra + tekrar koruma + yer imi taşıma + bayat hata temizliği ───
    {
        assert_eq!(
            parse_page_range_ordered("28-29,1,24,28", 30, true, false).unwrap(),
            vec![27, 28, 0, 23, 27]
        );
        assert_eq!(
            parse_page_range_ordered("28-29,1,24,28", 30, true, true).unwrap(),
            vec![27, 28, 0, 23]
        );
        assert_eq!(
            parse_page_range_ordered("28-29,1,24,28", 30, false, true).unwrap(),
            vec![0, 23, 27, 28]
        );

        let page_texts: Vec<String> = (1..=30).map(|n| format!("SAYFA_{:02}", n)).collect();
        let page_refs: Vec<&str> = page_texts.iter().map(String::as_str).collect();
        let raw30 = create_sample_pdf(&page_refs).unwrap();
        let raw30_bm = write_pdf_bookmarks_to_slice(
            &raw30,
            &[
                PdfBookmarkItem { title: "Kapak 01".into(), page_index: 0, level: 0 },
                PdfBookmarkItem { title: "Haric 15".into(), page_index: 14, level: 0 },
                PdfBookmarkItem { title: "Bolum 24".into(), page_index: 23, level: 0 },
                PdfBookmarkItem { title: "Ek 28".into(), page_index: 27, level: 0 },
                PdfBookmarkItem { title: "Ek 29".into(), page_index: 28, level: 1 },
            ],
        )
        .unwrap();

        let src_path = dir.path().join("src30.pdf");
        let dst_path = dir.path().join("extracted5.pdf");
        std::fs::write(&src_path, &raw30_bm).unwrap();

        let pages = parse_page_range_ordered("28-29,1,24,28", 30, true, false).unwrap();
        let extracted_cnt = extract_pages_with_options(&src_path, &dst_path, &pages, true).unwrap();
        assert_eq!(extracted_cnt, 5);

        let out_bytes = std::fs::read(&dst_path).unwrap();
        let out_texts = extract_all_pages_text_from_slice(&out_bytes, 5).unwrap();
        let trimmed: Vec<&str> = out_texts.iter().map(|s| s.trim()).collect();
        assert_eq!(
            trimmed,
            vec!["SAYFA_28", "SAYFA_29", "SAYFA_01", "SAYFA_24", "SAYFA_28"],
            "P04: Çıkarılan sayfalar tam kullanıcı sırasında ve tekrarı koruyarak gelmeli!"
        );

        let out_bms = read_pdf_bookmarks_from_slice(&out_bytes).unwrap();
        assert_eq!(out_bms.len(), 4, "P04: İlgili 4 yer imi taşınmalı, Hariç 15 elenmeli");
        assert!(out_bms.iter().any(|b| b.title == "Ek 28" && b.page_index == 0));
        assert!(out_bms.iter().any(|b| b.title == "Ek 29" && b.page_index == 1));
        assert!(out_bms.iter().any(|b| b.title == "Kapak 01" && b.page_index == 2));
        assert!(out_bms.iter().any(|b| b.title == "Bolum 24" && b.page_index == 3));

        // Modal canlı doğrulama: önce geçersiz `33-35` hatası, ardından `28-29,1,24,28` ile anında temizlenmeli
        let ctx = egui::Context::default();
        let mut app = AnvilPressApp::new(&ctx, None);
        app.ws.open_bytes(raw30_bm, Some(src_path)).unwrap();
        app.command_modal = Some(CommandModal::Extract {
            range: "33-35".to_string(),
            preserve_order: true,
            deduplicate: false,
            copy_bookmarks: true,
            last_saved_path: None,
            last_saved_count: 0,
        });
        run_frame(&mut app, &ctx, Vec2::new(1340.0, 820.0), Vec::new());
        assert!(app.modal_error.is_some(), "P04: Geçersiz 33-35 aralığı hata üretmeli");

        if let Some(CommandModal::Extract { ref mut range, .. }) = app.command_modal {
            *range = "28-29,1,24,28".to_string();
        }
        run_frame(&mut app, &ctx, Vec2::new(1340.0, 820.0), Vec::new());
        assert!(
            app.modal_error.is_none(),
            "P04: Geçerli aralığa dönüldüğünde bayat hata anında temizlenmeli!"
        );
    }

    // ─── P05: Çift Görünümde sağ sayfa (47) seçimi + doğru sayfa çoğaltma + Undo ile 47'ye dönüş ───
    {
        let pages48: Vec<String> = (1..=48)
            .map(|n| match n {
                46 => "G21_SAYFA_46".to_string(),
                47 => "W07_SAYFA_47".to_string(),
                other => format!("P{:02}", other),
            })
            .collect();
        let refs48: Vec<&str> = pages48.iter().map(String::as_str).collect();
        let raw48 = create_sample_pdf(&refs48).unwrap();

        let ctx = egui::Context::default();
        let mut app = AnvilPressApp::new(&ctx, None);
        app.ws.open_bytes(raw48, None).unwrap();
        app.view_layout = ViewLayout::FacingPages; // Çift Görünüm: [0], [1,2], ..., [45,46] (46-47), [47]

        // Yer iminden 47. sayfaya (0-tabanlı 46, çiftin SAĞ sayfası!) atla
        app.jump_to_page(46);
        for frame_i in 0..8 {
            run_frame(&mut app, &ctx, Vec2::new(1340.0, 820.0), Vec::new());
            assert_eq!(
                app.current_page, 46,
                "P05: Çift görünümde {}. karede sağ sayfa 47 sol sayfa 46'ya düşürülmemeli!",
                frame_i
            );
        }

        // Çoğaltma işlemini çalıştır (araç panelindeki `47. sayfayı çoğalt` ile aynı yol)
        let target_idx = app.current_page;
        assert_eq!(target_idx, 46);
        app.ws.selected_page = target_idx;
        let new_idx = app.ws.duplicate_page(target_idx).unwrap();
        app.invalidate_textures();
        app.lock_page_view(new_idx);
        assert_eq!(app.ws.page_count(), 49);
        assert_eq!(new_idx, 47); // Yeni kopya 48. sayfa (0-tabanlı 47)

        let bytes49 = app.ws.bytes.as_ref().unwrap();
        let texts49 = extract_all_pages_text_from_slice(bytes49, 49).unwrap();
        assert_eq!(
            texts49[47].trim(),
            "W07_SAYFA_47",
            "P05: Çoğaltılan sayfa 47 (W07) olmalı, 46 (G21) değil!"
        );

        // Undo -> 48 sayfa VE seçili sayfa yeniden 47 (0-tabanlı 46) olmalı!
        app.perform_undo().unwrap();
        assert_eq!(app.ws.page_count(), 48);
        for _ in 0..5 {
            run_frame(&mut app, &ctx, Vec2::new(1340.0, 820.0), Vec::new());
            assert_eq!(
                app.current_page, 46,
                "P01+P05: Undo sonrası seçili sayfa 48'de kalmamalı, işlem öncesi 47'ye dönmeli!"
            );
        }

        // Redo -> 49 sayfa VE seçili sayfa yeniden 48 (0-tabanlı 47) olmalı!
        app.perform_redo().unwrap();
        assert_eq!(app.ws.page_count(), 49);
        assert_eq!(app.current_page, 47);
    }
}

/// v1.9.0 — Sayfa Üzeri Görsel Sarı Arama Vurgulama Kutuları (P03 • Sayfa 32):
/// 1) Çok satırlı PDF'te aynı satırda 2 + farklı satırda 1 kez geçen `"3.555"` için 3 isabetin
///    tamamının `norm_rect: Some([x0, y0, x1, y1])` (0.0..=1.0 içinde, ayrı X ve ayrı Y aralıklarıyla)
///    üretildiğini doğrular.
/// 2) Döndürülmüş (`90°`, `180°`, `270°`) sayfalarda vurgulama kutularının hizasını doğrular.
/// 3) `AnvilPressApp` hem Tek Sayfa hem Çift Sayfa (FacingPages) görünümünde aktif arama eşleşmeleriyle
///    ve klavye/ileri-geri geçişiyle paniksiz ve yasaklı marka dizgesi olmadan çizilir.
#[test]
fn test_v190_visual_pdf_search_highlight_boxes() {
    use crate::app::{AnvilPressApp, ViewLayout};
    use crate::pdf_engine::{
        search_text_in_bytes_with_options, SearchOptions,
    };
    use lopdf::content::{Content, Operation};
    use lopdf::{dictionary, Document, Object, Stream};

    let build_pdf_with_rotation = |rotate_deg: i64, extra_second_page: bool| -> Vec<u8> {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => "WinAnsiEncoding",
        });
        let res_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        });
        let ops = vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec![Object::Name(b"F1".to_vec()), 12.0.into()]),
            Operation::new("TL", vec![18.0.into()]),
            Operation::new("Td", vec![50.0.into(), 760.0.into()]),
            Operation::new(
                "Tj",
                vec![Object::string_literal(b"Satir 1: 3.555 TL ve 3.555 TL toplam".to_vec())],
            ),
            Operation::new(
                "'",
                vec![Object::string_literal(b"Satir 2: Ara baslik metni".to_vec())],
            ),
            Operation::new(
                "'",
                vec![Object::string_literal(b"Satir 3: Son tutar 3.555 TL".to_vec())],
            ),
            Operation::new("ET", vec![]),
        ];
        let content_bytes = Content { operations: ops }.encode().unwrap();
        let content_id = doc.add_object(Stream::new(dictionary! {}, content_bytes));
        let mut p1_dict = dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.0.into(), 0.0.into(), 595.0.into(), 842.0.into()],
            "Contents" => content_id,
            "Resources" => res_id,
        };
        if rotate_deg != 0 {
            p1_dict.set("Rotate", Object::Integer(rotate_deg));
        }
        let p1_id = doc.add_object(p1_dict);

        let mut kids: Vec<Object> = vec![p1_id.into()];
        if extra_second_page {
            let ops2 = vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec![Object::Name(b"F1".to_vec()), 12.0.into()]),
                Operation::new("Td", vec![60.0.into(), 720.0.into()]),
                Operation::new(
                    "Tj",
                    vec![Object::string_literal(b"Ikinci sayfa 3.555 kaydi".to_vec())],
                ),
                Operation::new("ET", vec![]),
            ];
            let c2 = doc.add_object(Stream::new(
                dictionary! {},
                Content { operations: ops2 }.encode().unwrap(),
            ));
            let p2_id = doc.add_object(dictionary! {
                "Type" => "Page",
                "Parent" => pages_id,
                "MediaBox" => vec![0.0.into(), 0.0.into(), 595.0.into(), 842.0.into()],
                "Contents" => c2,
                "Resources" => res_id,
            });
            kids.push(p2_id.into());
        }
        let page_count = kids.len() as i64;
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => kids,
                "Count" => page_count,
            }),
        );
        let cat_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", cat_id);
        let mut out = Vec::new();
        doc.save_to(&mut out).unwrap();
        out
    };

    // 1) Normal (0°) çok satırlı PDF: 3 adet "3.555" eşleşmesi -> 3'ü de geçerli norm_rect!
    let raw = build_pdf_with_rotation(0, false);
    let res = search_text_in_bytes_with_options(&raw, 1, "3.555", SearchOptions::default());
    assert_eq!(res.total_occurrences, 3, "3 adet '3.555' eşleşmesi bulunmalı");
    assert_eq!(res.hits.len(), 3);

    let rects: Vec<[f32; 4]> = res
        .hits
        .iter()
        .enumerate()
        .map(|(i, h)| {
            let nr = h
                .norm_rect
                .unwrap_or_else(|| panic!("Eşleşme #{} için norm_rect Some olmalı!", i));
            for (ci, &v) in nr.iter().enumerate() {
                assert!(
                    v.is_finite() && (0.0..=1.0).contains(&v),
                    "Eşleşme #{} coord[{}]={} [0..=1] aralığında olmalı",
                    i,
                    ci,
                    v
                );
            }
            assert!(nr[2] > nr[0], "Eşleşme #{} x1 > x0 olmalı: {:?}", i, nr);
            assert!(nr[3] > nr[1], "Eşleşme #{} y1 > y0 olmalı: {:?}", i, nr);
            nr
        })
        .collect();

    // Aynı satırdaki 1. ve 2. eşleşmenin X aralıkları belirgin biçimde ayrık, Y aralıkları aynı olmalı
    assert!(
        rects[0][2] < rects[1][0],
        "Aynı satırdaki iki eşleşme ayrık X aralıklarına sahip olmalı: r0={:?}, r1={:?}",
        rects[0],
        rects[1]
    );
    assert!(
        (rects[0][1] - rects[1][1]).abs() < 0.005,
        "Aynı satırdaki iki eşleşme aynı Y bandında olmalı: r0={:?}, r1={:?}",
        rects[0],
        rects[1]
    );
    // 3. satırdaki 3. eşleşme, 1. satırdaki eşleşmelerden aşağıda (daha büyük Y) olmalı
    assert!(
        rects[2][1] > rects[0][3],
        "Farklı satırdaki eşleşme ayrık Y aralığında olmalı: r0={:?}, r2={:?}",
        rects[0],
        rects[2]
    );

    // 2) Döndürülmüş sayfalar (90°, 180°, 270°): tüm kutular geçerli [0..=1] ve yönelime uygun olmalı
    for rot in [90_i64, 180, 270] {
        let r_pdf = build_pdf_with_rotation(rot, false);
        let r_res = search_text_in_bytes_with_options(&r_pdf, 1, "3.555", SearchOptions::default());
        assert_eq!(r_res.hits.len(), 3, "Rotate={} için 3 eşleşme bulunmalı", rot);
        let r0 = r_res.hits[0].norm_rect.expect("rot hit 0 norm_rect");
        let r1 = r_res.hits[1].norm_rect.expect("rot hit 1 norm_rect");
        let r2 = r_res.hits[2].norm_rect.expect("rot hit 2 norm_rect");
        for nr in [r0, r1, r2] {
            assert!(nr.iter().all(|v| v.is_finite() && (0.0..=1.0).contains(v)));
            assert!(nr[2] > nr[0] && nr[3] > nr[1]);
        }
        // 90° ve 270° döndürülmüş sayfalarda aynı satır dikey eksene, farklı satır yatay eksene döner!
        if rot == 90 || rot == 270 {
            assert!(
                (r0[0] - r1[0]).abs() < 0.005 && (r0[1] - r1[1]).abs() > 0.02,
                "Rotate={} aynı satır eşleşmeleri dikey eksende ayrılmalı: r0={:?}, r1={:?}",
                rot,
                r0,
                r1
            );
            assert!(
                (r2[0] - r0[0]).abs() > 0.02,
                "Rotate={} farklı satır eşleşmeleri yatay eksende ayrılmalı: r0={:?}, r2={:?}",
                rot,
                r0,
                r2
            );
        } else {
            // 180°: 1. satırdaki ikinci eşleşme sola (daha küçük X), 3. satır yukarı (daha küçük Y) gider
            assert!(r1[2] < r0[0], "Rotate=180 r1 solda olmalı: r0={:?}, r1={:?}", r0, r1);
            assert!(r2[3] < r0[1], "Rotate=180 r2 yukarıda olmalı: r0={:?}, r2={:?}", r0, r2);
        }
    }

    // 3) Headless AnvilPressApp: Tek Sayfa + Çift Sayfa (FacingPages) + Next/Prev + yasaklı dizge kontrolü
    let raw_2p = build_pdf_with_rotation(0, true);
    let res_2p = search_text_in_bytes_with_options(&raw_2p, 2, "3.555", SearchOptions::default());
    assert_eq!(res_2p.hits.len(), 4);
    assert!(res_2p.hits.iter().all(|h| h.norm_rect.is_some()));

    let ctx = egui::Context::default();
    let mut app = AnvilPressApp::new(&ctx, None);
    app.ws.open_bytes(raw_2p, None).unwrap();
    app.search_open = true;
    app.search_query = "3.555".to_string();
    app.search_total_occurrences = res_2p.total_occurrences;
    app.search_matching_lines = res_2p.matching_lines;
    app.search_hits = res_2p.hits;
    app.search_idx = 0;

    // Tek Sayfa görünümünde çiz + Next/Prev geçişlerini test et
    app.view_layout = ViewLayout::SingleContinuous;
    run_frame(&mut app, &ctx, Vec2::new(1340.0, 820.0), Vec::new());
    app.navigate_search_hit(1);
    assert_eq!(app.search_idx, 1);
    assert_eq!(app.current_page, 0);
    run_frame(&mut app, &ctx, Vec2::new(1340.0, 820.0), Vec::new());

    // 4. eşleşmeye (Sayfa 2, idx=1) atla
    app.navigate_search_hit(2);
    assert_eq!(app.search_idx, 3);
    assert_eq!(app.current_page, 1);
    run_frame(&mut app, &ctx, Vec2::new(1340.0, 820.0), Vec::new());

    // Önceki eşleşmeye geri dön
    app.navigate_search_hit(-1);
    assert_eq!(app.search_idx, 2);
    assert_eq!(app.current_page, 0);

    // Çift Sayfa (Two-Page Spread / FacingPages) görünümünde paniksiz çiz
    app.view_layout = ViewLayout::FacingPages;
    run_frame(&mut app, &ctx, Vec2::new(1340.0, 820.0), Vec::new());
    app.navigate_search_hit(1);
    assert_eq!(app.search_idx, 3);
    assert_eq!(app.current_page, 1);
    let out = ctx.run(
        RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1340.0, 820.0))),
            ..Default::default()
        },
        |c| app.render_frame(c),
    );
    let _ = ctx.tessellate(out.shapes.clone(), out.pixels_per_point);

    // Hem sarı hem kehribar arama vurgusu + yasaklı marka dizgesi kontrolü
    let yellow_fill = Color32::from_rgba_unmultiplied(253, 224, 71, 105);
    let active_fill = Color32::from_rgba_unmultiplied(245, 158, 11, 150);
    let mut saw_yellow = false;
    let mut saw_active = false;
    let mut rendered_text = String::new();
    fn scan_shape(
        shape: &egui::epaint::Shape,
        yellow_fill: Color32,
        active_fill: Color32,
        saw_yellow: &mut bool,
        saw_active: &mut bool,
        rendered_text: &mut String,
    ) {
        match shape {
            egui::epaint::Shape::Rect(rs) => {
                if rs.fill == yellow_fill {
                    *saw_yellow = true;
                }
                if rs.fill == active_fill {
                    *saw_active = true;
                }
            }
            egui::epaint::Shape::Text(ts) => {
                rendered_text.push_str(ts.galley.text());
                rendered_text.push('\n');
            }
            egui::epaint::Shape::Vec(list) => {
                for s in list {
                    scan_shape(s, yellow_fill, active_fill, saw_yellow, saw_active, rendered_text);
                }
            }
            _ => {}
        }
    }
    for clipped in &out.shapes {
        scan_shape(
            &clipped.shape,
            yellow_fill,
            active_fill,
            &mut saw_yellow,
            &mut saw_active,
            &mut rendered_text,
        );
    }
    assert!(
        saw_yellow,
        "Sayfa tuvalinde pasif eşleşmeler için sarı vurgu kutusu çizilmeli!"
    );
    assert!(
        saw_active,
        "Sayfa tuvalinde aktif eşleşme için kehribar-turuncu vurgu kutusu çizilmeli!"
    );

    let forbidden = ["Anvil Office Suite", "MS Word", "MS Excel", "MS Office", "Tugbay"];
    for bad in forbidden {
        assert!(
            !rendered_text.contains(bad),
            "Yasaklı marka dizgesi kullanıcı arayüzünde görünmemeli: {}",
            bad
        );
    }
}

/// v1.9.1 — Round-5 Audit 12 Düzeltme Kapsamlı Regresyon Testi:
/// 1) `decode_pdf_text_string` PDFDocEncoding Türkçe çakışma düzeltmesi (`Çıkar`, `Ö—`)
/// 2) Gerçek Karartma: `/F1 1 Tf` + `12 0 0 12 Tm` 6× şişmeme, bozuk akışta sayfayı silmeme (`Err`),
///    `TJ` boşluklu IBAN eşleşmesi ve paylaşımlı Form XObject (`Do`) güvenli klonlama
/// 3) AcroForm: `flatten = false` gerçek `/AP /N` görünüm akışı, Radyo buton kardeş koruması,
///    `flatten = true` `/Rotate` + çok satırlı `\n` + CP1254 Türkçe karakterler
/// 4) Birleşik Arama: `[(foo) -250.0 (bar)] TJ` eşleşmesi ve `norm_rect.is_some()`
/// 5) Türkçe-Q `AltGr+0` / `AltGr+S` (`ctrl+alt`) kısayol koruması + Çift Sayfa (FacingPages) PlaceImage/EditImage
#[test]
fn test_v191_round5_redaction_acroform_ap_search_encoding_and_spread() {
    use crate::app::{AnvilPressApp, ToolMode, ViewLayout};
    use crate::pdf_engine::{
        apply_true_redaction_to_slice_ex, decode_pdf_text_string, extract_form_fields_from_slice,
        extract_single_page_text_from_slice, fill_form_in_slice, search_text_in_bytes_with_options,
        FormFieldKind, PdfWorkspace, RedactionRect, SearchOptions,
    };
    use lopdf::content::{Content, Operation};
    use lopdf::{dictionary, Document, Object, Stream};

    // ─── 1) PDFDocEncoding Türkçe Çakışma Düzeltmesi ───
    assert_eq!(
        decode_pdf_text_string(&[0xC7, 0x9A, b'k', b'a', b'r']),
        "Çıkar"
    );
    assert_eq!(decode_pdf_text_string(&[0xD6, 0x84]), "Ö—");
    assert_eq!(
        decode_pdf_text_string("Şirket Ğüçlü Özet — €100".as_bytes()),
        "Şirket Ğüçlü Özet — €100"
    );

    // ─── 2a) True Redaction: /F1 1 Tf + 12 0 0 12 Tm (6× şişme yok!) + TJ boşluklu IBAN ───
    {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => "WinAnsiEncoding",
        });
        let res_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        });
        let ops = vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec![Object::Name(b"F1".to_vec()), 1.0_f32.into()]),
            Operation::new(
                "Tm",
                vec![
                    12.0_f32.into(),
                    0.0_f32.into(),
                    0.0_f32.into(),
                    12.0_f32.into(),
                    60.0_f32.into(),
                    700.0_f32.into(),
                ],
            ),
            Operation::new(
                "Tj",
                vec![Object::string_literal(b"TC: 10000000146 gizli".to_vec())],
            ),
            Operation::new(
                "Tm",
                vec![
                    12.0_f32.into(),
                    0.0_f32.into(),
                    0.0_f32.into(),
                    12.0_f32.into(),
                    60.0_f32.into(),
                    650.0_f32.into(),
                ],
            ),
            Operation::new(
                "TJ",
                vec![Object::Array(vec![
                    Object::string_literal(b"IBAN".to_vec()),
                    Object::Real(-250.0),
                    Object::string_literal(b"TR330006100519786457841326".to_vec()),
                ])],
            ),
            Operation::new("ET", vec![]),
        ];
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            Content { operations: ops }.encode().unwrap(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.0.into(), 0.0.into(), 595.0.into(), 842.0.into()],
            "Contents" => content_id,
            "Resources" => res_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let cat_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", cat_id);
        let mut raw = Vec::new();
        doc.save_to(&mut raw).unwrap();

        let (redacted, report) =
            apply_true_redaction_to_slice_ex(&raw, &[], &[], true, true, true).unwrap();
        assert_eq!(report.pages_modified, 1);
        assert_eq!(report.text_ops_removed, 2);
        assert_eq!(report.rects_drawn, 2);

        let after_txt = extract_single_page_text_from_slice(&redacted, 0).unwrap();
        assert!(!after_txt.contains("10000000146"));
        assert!(!after_txt.contains("TR330006100519786457841326"));

        // Siyah kutuların yüksekliği 72pt (6×) değil ~12-16pt civarında olmalı!
        let rdoc = Document::load_mem(&redacted).unwrap();
        let rpids: Vec<_> = rdoc.get_pages().values().copied().collect();
        let rcontent = Content::decode(&rdoc.get_page_content(rpids[0])).unwrap();
        let re_heights: Vec<f32> = rcontent
            .operations
            .iter()
            .filter(|op| op.operator == "re" && op.operands.len() >= 4)
            .filter_map(|op| match &op.operands[3] {
                Object::Real(v) => Some(*v as f32),
                Object::Integer(v) => Some(*v as f32),
                _ => None,
            })
            .collect();
        assert_eq!(re_heights.len(), 2);
        for h in re_heights {
            assert!(
                h >= 8.0 && h <= 20.0,
                "1 Tf + 12 Tm karartma kutusu 6× şişmemeli (beklenen ~13pt, gelen {}pt)",
                h
            );
        }
    }

    // ─── 2b) True Redaction: Çözümlenemeyen içerik akışı sayfayı silmemeli (Err dönmeli!) ───
    {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        // Geçersiz/kapatılmamış sözlük belirteci: Content::decode hata vermeli
        let bad_stream = doc.add_object(Stream::new(dictionary! {}, b"<<< broken [ (unclosed".to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.0.into(), 0.0.into(), 595.0.into(), 842.0.into()],
            "Contents" => bad_stream,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let cat_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", cat_id);
        let mut bad_raw = Vec::new();
        doc.save_to(&mut bad_raw).unwrap();

        let err_res = apply_true_redaction_to_slice_ex(
            &bad_raw,
            &[RedactionRect {
                page_index: 0,
                norm_rect: [0.1, 0.1, 0.5, 0.2],
            }],
            &[],
            false,
            false,
            false,
        );
        assert!(
            err_res.is_err(),
            "Content::decode hatasında sayfa silinmemeli, açık Err dönülmeli!"
        );
    }

    // ─── 2c) True Redaction: Paylaşımlı Form XObject (`Do`) klonlanarak yalnızca 1. sayfada karartılır ───
    {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => "WinAnsiEncoding",
        });
        let form_ops = vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec![Object::Name(b"F1".to_vec()), 12.0.into()]),
            Operation::new("Td", vec![50.0.into(), 700.0.into()]),
            Operation::new("Tj", vec![Object::string_literal(b"GIZLI_FORM_METNI".to_vec())]),
            Operation::new("ET", vec![]),
        ];
        let shared_form_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "FormType" => 1,
                "BBox" => vec![0.0.into(), 0.0.into(), 595.0.into(), 842.0.into()],
                "Resources" => dictionary! { "Font" => dictionary! { "F1" => font_id } },
            },
            Content { operations: form_ops }.encode().unwrap(),
        ));
        let do_ops = Content {
            operations: vec![Operation::new("Do", vec![Object::Name(b"Fm1".to_vec())])],
        }
        .encode()
        .unwrap();
        let c1 = doc.add_object(Stream::new(dictionary! {}, do_ops.clone()));
        let c2 = doc.add_object(Stream::new(dictionary! {}, do_ops));
        let res1 = doc.add_object(dictionary! { "XObject" => dictionary! { "Fm1" => shared_form_id } });
        let res2 = doc.add_object(dictionary! { "XObject" => dictionary! { "Fm1" => shared_form_id } });
        let p1 = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.0.into(), 0.0.into(), 595.0.into(), 842.0.into()],
            "Contents" => c1,
            "Resources" => res1,
        });
        let p2 = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.0.into(), 0.0.into(), 595.0.into(), 842.0.into()],
            "Contents" => c2,
            "Resources" => res2,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![p1.into(), p2.into()],
                "Count" => 2,
            }),
        );
        let cat_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", cat_id);
        let mut raw = Vec::new();
        doc.save_to(&mut raw).unwrap();

        // Yalnızca Sayfa 1'deki Form metnini manuel kutuyla karart -> Sayfa 2 etkilenmemeli!
        let (out, rep) = apply_true_redaction_to_slice_ex(
            &raw,
            &[RedactionRect {
                page_index: 0,
                norm_rect: [0.05, 0.12, 0.45, 0.22],
            }],
            &[],
            false,
            false,
            false,
        )
        .unwrap();
        assert_eq!(rep.pages_modified, 1);
        assert_eq!(rep.text_ops_removed, 1);
        let s_p1 = search_text_in_bytes_with_options(&out, 2, "GIZLI_FORM_METNI", SearchOptions::default());
        assert_eq!(s_p1.hits.len(), 1, "Paylaşımlı Form yalnızca Sayfa 1'de karartılmalı, Sayfa 2 korunmalı!");
        assert_eq!(s_p1.hits[0].page_index, 1);
    }

    // ─── 3) AcroForm: flatten=false gerçek `/AP /N` + Radio kardeşleri + flatten=true Rotate & `\n` & Türkçe ───
    {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let page_id = doc.new_object_id();

        let tx_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "FT" => "Tx",
            "T" => Object::string_literal(b"aciklama".to_vec()),
            "Rect" => vec![60.0.into(), 680.0.into(), 320.0.into(), 730.0.into()],
            "P" => page_id,
            "V" => Object::string_literal(b"".to_vec()),
        });

        let radio_parent_id = doc.new_object_id();
        let r1_on = doc.add_object(Stream::new(
            dictionary! { "Type" => "XObject", "Subtype" => "Form", "BBox" => vec![0.0.into(), 0.0.into(), 14.0.into(), 14.0.into()] },
            Vec::new(),
        ));
        let r1_off = doc.add_object(Stream::new(
            dictionary! { "Type" => "XObject", "Subtype" => "Form", "BBox" => vec![0.0.into(), 0.0.into(), 14.0.into(), 14.0.into()] },
            Vec::new(),
        ));
        let r2_on = doc.add_object(Stream::new(
            dictionary! { "Type" => "XObject", "Subtype" => "Form", "BBox" => vec![0.0.into(), 0.0.into(), 14.0.into(), 14.0.into()] },
            Vec::new(),
        ));
        let r2_off = doc.add_object(Stream::new(
            dictionary! { "Type" => "XObject", "Subtype" => "Form", "BBox" => vec![0.0.into(), 0.0.into(), 14.0.into(), 14.0.into()] },
            Vec::new(),
        ));
        let r1_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "Parent" => radio_parent_id,
            "Rect" => vec![60.0.into(), 620.0.into(), 76.0.into(), 636.0.into()],
            "P" => page_id,
            "AS" => "OptA",
            "AP" => dictionary! { "N" => dictionary! { "OptA" => r1_on, "Off" => r1_off } },
        });
        let r2_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "Parent" => radio_parent_id,
            "Rect" => vec![100.0.into(), 620.0.into(), 116.0.into(), 636.0.into()],
            "P" => page_id,
            "AS" => "Off",
            "AP" => dictionary! { "N" => dictionary! { "OptB" => r2_on, "Off" => r2_off } },
        });
        doc.objects.insert(
            radio_parent_id,
            Object::Dictionary(dictionary! {
                "FT" => "Btn",
                "Ff" => Object::Integer(1 << 15),
                "T" => Object::string_literal(b"secim".to_vec()),
                "V" => "OptA",
                "Kids" => vec![r1_id.into(), r2_id.into()],
            }),
        );

        let content_id = doc.add_object(Stream::new(dictionary! {}, Vec::new()));
        doc.objects.insert(
            page_id,
            Object::Dictionary(dictionary! {
                "Type" => "Page",
                "Parent" => pages_id,
                "MediaBox" => vec![0.0.into(), 0.0.into(), 595.0.into(), 842.0.into()],
                "Rotate" => Object::Integer(90),
                "Contents" => content_id,
                "Annots" => vec![tx_id.into(), r1_id.into(), r2_id.into()],
            }),
        );
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let acro_id = doc.add_object(dictionary! {
            "Fields" => vec![tx_id.into(), radio_parent_id.into()],
        });
        let cat_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "AcroForm" => acro_id,
        });
        doc.trailer.set("Root", cat_id);
        let mut form_raw = Vec::new();
        doc.save_to(&mut form_raw).unwrap();

        let mut fields = extract_form_fields_from_slice(&form_raw).unwrap();
        assert_eq!(fields.len(), 3);
        assert_eq!(fields[0].kind, FormFieldKind::Text);
        assert_eq!(fields[1].kind, FormFieldKind::Radio);
        assert_eq!(fields[2].kind, FormFieldKind::Radio);
        assert!(fields[1].checked, "Radyo 1 (/AS /OptA) seçili olmalı");
        assert!(!fields[2].checked, "Radyo 2 (/AS /Off) seçili olmamalı!");

        fields[0].value = "Şirket Ğüçlü\nİkinci satır".to_string();
        fields[1].checked = true;
        fields[2].checked = false;

        // 3a) flatten = false -> boş olmayan `/AP /N` akışı + radio parent `/V` korunumu
        let edited = fill_form_in_slice(&form_raw, &fields, false).unwrap();
        let edoc = Document::load_mem(&edited).unwrap();
        let tx_dict = edoc.get_object(tx_id).unwrap().as_dict().unwrap();
        let ap_dict = tx_dict.get(b"AP").unwrap().as_dict().unwrap();
        let ap_n_id = ap_dict.get(b"N").unwrap().as_reference().unwrap();
        let ap_stream = edoc.get_object(ap_n_id).unwrap().as_stream().unwrap();
        let ap_bytes = ap_stream.decompressed_content().unwrap();
        assert!(
            !ap_bytes.is_empty(),
            "flatten = false metin alanı boş olmayan /AP /N görünüm akışına sahip olmalı!"
        );
        let rp_dict = edoc.get_object(radio_parent_id).unwrap().as_dict().unwrap();
        assert_eq!(
            rp_dict.get(b"V").unwrap().as_name().unwrap(),
            b"OptA",
            "Seçili olmayan radyo kardeş parent /V değerini /Off yapmamalı!"
        );

        // 3b) flatten = true -> çok satırlı + CP1254 Türkçe karakter + /Rotate 90 ile sorunsuz render
        let flat = fill_form_in_slice(&form_raw, &fields, true).unwrap();
        let mut ws = PdfWorkspace::default();
        ws.open_bytes(flat.clone(), None).unwrap();
        let (rw, rh, rgba) = ws.render_page_rgba(0, 600).unwrap();
        assert!(rw > 100 && rh > 100 && rgba.len() == rw * rh * 4);
        let flat_txt = extract_single_page_text_from_slice(&flat, 0).unwrap();
        assert!(
            flat_txt.contains("Şirket") && flat_txt.contains("İkinci"),
            "Düzleştirilen form Türkçe karakterleri ve çok satırlı metni korumalı: {}",
            flat_txt
        );
    }

    // ─── 4) Birleşik Arama: `[(foo) -250.0 (bar)] TJ` + `norm_rect.is_some()` ───
    {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => "WinAnsiEncoding",
        });
        let res_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        });
        let ops = vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec![Object::Name(b"F1".to_vec()), 12.0.into()]),
            Operation::new("Td", vec![72.0.into(), 720.0.into()]),
            Operation::new(
                "TJ",
                vec![Object::Array(vec![
                    Object::string_literal(b"foo".to_vec()),
                    Object::Real(-250.0),
                    Object::string_literal(b"bar".to_vec()),
                ])],
            ),
            Operation::new("ET", vec![]),
        ];
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            Content { operations: ops }.encode().unwrap(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.0.into(), 0.0.into(), 595.0.into(), 842.0.into()],
            "Contents" => content_id,
            "Resources" => res_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let cat_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", cat_id);
        let mut tj_raw = Vec::new();
        doc.save_to(&mut tj_raw).unwrap();

        let sr = search_text_in_bytes_with_options(&tj_raw, 1, "foo bar", SearchOptions::default());
        assert_eq!(
            sr.hits.len(),
            1,
            "Birleşik arama [(foo) -250.0 (bar)] TJ içinde 'foo bar' bulmalı!"
        );
        assert!(
            sr.hits[0].norm_rect.is_some(),
            "Birleşik arama TJ eşleşmesinde norm_rect.is_some() olmalı!"
        );
    }

    // ─── 5) AltGr (ctrl+alt) Kısayol Koruması + FacingPages PlaceImage/EditImage ───
    {
        let raw_2p = create_sample_pdf(&["Sayfa 1", "Sayfa 2"]).unwrap();

        let ctx = egui::Context::default();
        let mut app = AnvilPressApp::new(&ctx, None);
        app.ws.open_bytes(raw_2p, None).unwrap();
        app.zoom_fit = false;
        app.zoom_fit_width = false;
        app.zoom_scale = 1.75;
        app.search_open = false;

        let altgr_mods = egui::Modifiers {
            alt: true,
            ctrl: true,
            shift: false,
            mac_cmd: false,
            command: true,
        };
        // AltGr+0 (Türkçe-Q '}') yakınlaştırmayı sıfırlamamalı; AltGr+S kaydet/diyalog tetiklememeli; AltGr+F aramayı açmamalı!
        run_frame(
            &mut app,
            &ctx,
            Vec2::new(1340.0, 820.0),
            vec![
                egui::Event::Key {
                    key: egui::Key::Num0,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: altgr_mods,
                },
                egui::Event::Key {
                    key: egui::Key::S,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: altgr_mods,
                },
                egui::Event::Key {
                    key: egui::Key::F,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: altgr_mods,
                },
            ],
        );
        assert!(
            (app.zoom_scale - 1.75).abs() < 1e-4 && !app.zoom_fit,
            "AltGr+0 (ctrl+alt) Ctrl+0 yakınlaştırma sıfırlamasını tetiklememeli!"
        );
        assert!(
            !app.search_open,
            "AltGr+F (ctrl+alt) Ctrl+F aramasını tetiklememeli!"
        );
        assert!(
            app.status_msg.is_none(),
            "AltGr+S (ctrl+alt) Ctrl+S kaydını tetiklememeli!"
        );

        // FacingPages (Çift Sayfa) görünümünde EditImage ve PlaceImage paniksiz çizilmeli
        app.view_layout = ViewLayout::FacingPages;
        app.tool_mode = ToolMode::EditImage;
        run_frame(&mut app, &ctx, Vec2::new(1340.0, 820.0), Vec::new());
        app.tool_mode = ToolMode::PlaceImage;
        run_frame(&mut app, &ctx, Vec2::new(1340.0, 820.0), Vec::new());
    }
}

/// v1.9.2 — Round-6 Audit 19 Düzeltme Kapsamlı Regresyon Testi:
/// 1) XLSX `<c r="ZZZZZZ1">` sütun OOM reddi + `<si/>` & `<rPh>` ayrıştırma
/// 2) `stamps.json` yol aşımı (`../../settings.json`) reddi
/// 3) DOCX metin çıkarmada `<w:delText>` ve `<w:instrText>` dışlaması
/// 4) Windows-1254 Türkçe CSV/TXT desteği + CSV→XLSX önde sıfır / uzun ID / tırnak içi ayırıcı koruması
/// 5) `compress_pdf_bytes`: `/SMask` `/DeviceGray` korunumu ve `/Decode [1 0]` atlanması
/// 6) `build_github_issue_url` <= 1900 bayt sınırı + `open_url` şema doğrulama + updater URL beyaz listesi
/// 7) PDF birleştirmede `/AcroForm /Fields` ve `/Outlines` korunumu + 16-bit PNG → BMP/WebP + toplu kısmi hata & geçici dosya temizliği
#[test]
fn test_v192_round6_security_converter_merge_compress_and_csv() {
    use std::io::{Read, Write};

    use crate::converter::{
        encode_pdf_turkish_winansi, execute_batch_quick_convert, execute_quick_convert,
        extract_text_from_docx, parse_delimited_text_with_sep, parse_shared_strings_xml,
        parse_xlsx_sheet_xml, read_text_file_turkish, read_xlsx_sheets, QuickTargetKind,
    };
    use crate::modals::{build_github_issue_url, FeedbackCategory, FeedbackSystemInfo};
    use crate::pdf_engine::{
        compress_pdf_bytes, create_sample_acroform_pdf, extract_form_fields_from_slice,
        load_stamp_library_from_dir, load_stamp_png_bytes, read_pdf_bookmarks_from_slice,
        split_pdf_at_page_to_files, write_pdf_bookmarks_to_slice, CompressionPreset,
        PdfBookmarkItem, PdfWorkspace, StampEntryKind, StampLibraryEntry,
    };
    use crate::updater::{is_allowed_download_input_url, is_allowed_redirect_url};
    use lopdf::{dictionary, Document, Object, Stream};
    use zip::write::SimpleFileOptions;
    use zip::{ZipArchive, ZipWriter};

    let dir = tempfile::tempdir().unwrap();

    // ─── 1) XLSX `<c r="ZZZZZZ1">` OOM reddi + `<si/>` ve `<rPh>` doğru ayrıştırma ───
    let evil_sheet = r#"<?xml version="1.0" encoding="UTF-8"?>
        <worksheet><sheetData>
            <row r="1"><c r="ZZZZZZ1" t="inlineStr"><is><t>boom</t></is></c></row>
        </sheetData></worksheet>"#;
    let err_oom = parse_xlsx_sheet_xml(evil_sheet, &[]);
    assert!(
        err_oom.is_err(),
        "XLSX <c r=\"ZZZZZZ1\"> sütun taşması OOM yapmadan Err ile reddedilmeli!"
    );

    let ss_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <sst count="3" uniqueCount="3">
            <si/>
            <si><t>Merhaba</t><rPh sb="0" eb="1"><t>FONETIK_ATLA</t></rPh></si>
            <si><r><t>İstanbul</t></r><rPh sb="0" eb="2"><t>YOKSAY</t></rPh></si>
        </sst>"#;
    let shared = parse_shared_strings_xml(ss_xml);
    assert_eq!(shared.len(), 3, "<si/> boş öğe olarak indeks hizasını korumalı!");
    assert_eq!(shared[0], "");
    assert_eq!(shared[1], "Merhaba");
    assert_eq!(shared[2], "İstanbul");

    // ─── 2) `stamps.json` yol aşımı (`../../settings.json`) reddi ───
    let stamps_dir = dir.path().join("nested").join("stamps");
    std::fs::create_dir_all(&stamps_dir).unwrap();
    let victim = dir.path().join("settings.json");
    std::fs::write(&victim, "{\"secret\":true}").unwrap();

    let evil_entry = StampLibraryEntry {
        id: "evil1".to_string(),
        name: "Traversal".to_string(),
        kind: StampEntryKind::OfficeStamp,
        file_name: "../../settings.json".to_string(),
        created_at: "01.01.2026".to_string(),
    };
    std::fs::write(
        stamps_dir.join("stamps.json"),
        serde_json::to_string(&[&evil_entry]).unwrap(),
    )
    .unwrap();
    let loaded = load_stamp_library_from_dir(&stamps_dir);
    assert!(
        loaded.is_empty(),
        "stamps.json içindeki ../../settings.json girdisi reddedilmeli!"
    );
    assert!(
        load_stamp_png_bytes(&stamps_dir, &evil_entry).is_err(),
        "load_stamp_png_bytes yol aşımını (../../settings.json) reddetmeli!"
    );
    assert!(victim.is_file(), "Hedef dosya asla silinmemeli!");

    // ─── 3) DOCX metin çıkarma: `<w:delText>` ve `<w:instrText>` hariç tutulur ───
    let docx_path = dir.path().join("tracked_changes.docx");
    {
        let f = std::fs::File::create(&docx_path).unwrap();
        let mut zip = ZipWriter::new(f);
        let opts = SimpleFileOptions::default();
        zip.start_file("word/document.xml", opts).unwrap();
        let doc_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
            <w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
                <w:body>
                    <w:p>
                        <w:r><w:t>Geçerli metin </w:t></w:r>
                        <w:del><w:r><w:delText>SİLİNEN_METİN</w:delText></w:r></w:del>
                        <w:r><w:instrText>HYPERLINK "https://evil.example"</w:instrText></w:r>
                        <w:r><w:t>devamı</w:t></w:r>
                    </w:p>
                </w:body>
            </w:document>"#;
        zip.write_all(doc_xml.as_bytes()).unwrap();
        zip.finish().unwrap();
    }
    let docx_txt = extract_text_from_docx(&docx_path).unwrap();
    assert!(
        docx_txt.contains("Geçerli metin") && docx_txt.contains("devamı"),
        "Normal <w:t> metni korunmalı: {}",
        docx_txt
    );
    assert!(
        !docx_txt.contains("SİLİNEN_METİN"),
        "<w:delText> çıkarılan metinde yer almamalı: {}",
        docx_txt
    );
    assert!(
        !docx_txt.contains("HYPERLINK"),
        "<w:instrText> çıkarılan metinde yer almamalı: {}",
        docx_txt
    );

    // ─── 4) CP1254 Türkçe CSV/TXT + Önde Sıfır / Uzun ID / Tırnak İçi Ayırıcı Koruması ───
    // CP1254: "Şehir;Telefon;PostaKodu;UzunID;Tutar\r\n" + "İstanbul;05321234567;06100;123456789012345678;0.5\r\n"
    let cp1254_csv = dir.path().join("turkish_cp1254.csv");
    let mut cp1254_bytes: Vec<u8> = Vec::new();
    // "Şehir;Telefon;PostaKodu;UzunID;Tutar\r\n" (Ş=0xDE)
    cp1254_bytes.push(0xDE);
    cp1254_bytes.extend_from_slice(b"ehir;Telefon;PostaKodu;UzunID;Tutar\r\n");
    // "İstanbul;05321234567;06100;123456789012345678;0.5\r\n" (İ=0xDD)
    cp1254_bytes.push(0xDD);
    cp1254_bytes.extend_from_slice(b"stanbul;05321234567;06100;123456789012345678;0.5\r\n");
    // "Ağrı;+905321112233;007;0;42\r\n" (ğ=0xF0, ı=0xFD)
    cp1254_bytes.extend_from_slice(&[b'A', 0xF0, b'r', 0xFD]);
    cp1254_bytes.extend_from_slice(b";+905321112233;007;0;42\r\n");
    std::fs::write(&cp1254_csv, &cp1254_bytes).unwrap();

    let decoded_cp1254 = read_text_file_turkish(&cp1254_csv).unwrap();
    assert!(decoded_cp1254.contains("Şehir") && decoded_cp1254.contains("İstanbul") && decoded_cp1254.contains("Ağrı"));

    let xlsx_from_csv = execute_quick_convert(&cp1254_csv, QuickTargetKind::CsvToXlsx).unwrap();
    let sheets = read_xlsx_sheets(&xlsx_from_csv).unwrap();
    assert_eq!(sheets[0].1[1][0], "İstanbul");
    assert_eq!(sheets[0].1[1][1], "05321234567");
    assert_eq!(sheets[0].1[1][2], "06100");
    assert_eq!(sheets[0].1[1][3], "123456789012345678");
    assert_eq!(sheets[0].1[2][0], "Ağrı");
    assert_eq!(sheets[0].1[2][1], "+905321112233");

    // Ham sheet1.xml içinde telefon, posta kodu, uzun ID ve +90 metin (t="s") olarak yazılmalı!
    {
        let xf = std::fs::File::open(&xlsx_from_csv).unwrap();
        let mut xzip = ZipArchive::new(xf).unwrap();
        let mut sxml = String::new();
        xzip.by_name("xl/worksheets/sheet1.xml")
            .unwrap()
            .read_to_string(&mut sxml)
            .unwrap();
        assert!(sxml.contains(r#"<c r="B2" t="s">"#), "05321234567 t=\"s\" olmalı: {}", sxml);
        assert!(sxml.contains(r#"<c r="C2" t="s">"#), "06100 t=\"s\" olmalı: {}", sxml);
        assert!(sxml.contains(r#"<c r="D2" t="s">"#), "123456789012345678 t=\"s\" olmalı: {}", sxml);
        assert!(sxml.contains(r#"<c r="E2"><v>0.5</v></c>"#), "0.5 sayı kalmalı: {}", sxml);
        assert!(sxml.contains(r#"<c r="B3" t="s">"#), "+905321112233 t=\"s\" olmalı: {}", sxml);
        assert!(sxml.contains(r#"<c r="D3"><v>0</v></c>"#), "0 sayı kalmalı: {}", sxml);
    }

    // Tırnak içindeki noktalı virgüller ayırıcı tespitini bozmamalı
    let quoted_csv = "\"a;b;c;d\",100,200\n\"x;y\",300,400\n";
    let q_rows = parse_delimited_text_with_sep(quoted_csv, None);
    assert_eq!(q_rows[0], vec!["a;b;c;d", "100", "200"]);

    // ─── 5) `compress_pdf_bytes`: `/SMask` `/DeviceGray` korunumu ve `/Decode [1 0]` atlanması ───
    {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();

        // Büyük sıkıştırılabilir RGB JPEG (dosya boyutunun gerçekten küçülmesi için)
        let mut big_img = image::RgbImage::new(600, 600);
        for (x, y, px) in big_img.enumerate_pixels_mut() {
            *px = image::Rgb([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8]);
        }
        let mut big_jpg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut big_jpg, 98)
            .encode_image(&big_img)
            .unwrap();
        let main_rgb_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 600,
                "Height" => 600,
                "ColorSpace" => "DeviceRGB",
                "BitsPerComponent" => 8,
                "Filter" => "DCTDecode",
            },
            big_jpg,
        ));

        // 256x256 gri görsel (SMask olarak başvurulan — ASLA dokunulmamalı ve DeviceGray kalmalı!)
        let mut gray_img = image::GrayImage::new(256, 256);
        for (x, y, px) in gray_img.enumerate_pixels_mut() {
            *px = image::Luma([((x ^ y) & 0xFF) as u8]);
        }
        let mut gray_jpg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut gray_jpg, 98)
            .encode(gray_img.as_raw(), 256, 256, image::ExtendedColorType::L8)
            .unwrap();
        let smask_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 256,
                "Height" => 256,
                "ColorSpace" => "DeviceGray",
                "BitsPerComponent" => 8,
                "Filter" => "DCTDecode",
            },
            gray_jpg.clone(),
        ));
        let masked_host_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 256,
                "Height" => 256,
                "ColorSpace" => "DeviceRGB",
                "BitsPerComponent" => 8,
                "Filter" => "DCTDecode",
                "SMask" => smask_id,
            },
            gray_jpg.clone(),
        ));

        // Non-default `/Decode [1 0]` (ters gri tonlama) — ASLA sıkıştırılmamalı!
        let inverted_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 256,
                "Height" => 256,
                "ColorSpace" => "DeviceGray",
                "BitsPerComponent" => 8,
                "Filter" => "DCTDecode",
                "Decode" => vec![Object::Integer(1), Object::Integer(0)],
            },
            gray_jpg.clone(),
        ));

        let res_id = doc.add_object(dictionary! {
            "XObject" => dictionary! {
                "ImBig" => main_rgb_id,
                "ImMasked" => masked_host_id,
                "ImInv" => inverted_id,
            },
        });
        let content_id = doc.add_object(Stream::new(dictionary! {}, b"q 200 0 0 200 0 0 cm /ImBig Do Q".to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.0.into(), 0.0.into(), 595.0.into(), 842.0.into()],
            "Contents" => content_id,
            "Resources" => res_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let cat_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", cat_id);
        let mut raw = Vec::new();
        doc.save_to(&mut raw).unwrap();

        let (comp_bytes, before, after) = compress_pdf_bytes(&raw, CompressionPreset::Low).unwrap();
        assert!(after < before);
        let cdoc = Document::load_mem(&comp_bytes).unwrap();

        // SMask nesnesi DeviceGray ve orijinal boyutunda korunmuş olmalı!
        let sm_stream = cdoc.get_object(smask_id).unwrap().as_stream().unwrap();
        assert_eq!(
            sm_stream.dict.get(b"ColorSpace").unwrap().as_name().unwrap(),
            b"DeviceGray",
            "/SMask hedefi /DeviceGray olarak korunmalı!"
        );
        assert_eq!(
            sm_stream.content.len(),
            gray_jpg.len(),
            "/SMask hedef akışı yeniden kodlanmamalı!"
        );

        // `/Decode [1 0]` akışı atlanmış olmalı!
        let inv_stream = cdoc.get_object(inverted_id).unwrap().as_stream().unwrap();
        assert!(
            inv_stream.dict.has(b"Decode"),
            "/Decode [1 0] içeren akış sıkıştırmada atlanmalı!"
        );
        assert_eq!(inv_stream.content.len(), gray_jpg.len());
    }

    // ─── 6) `build_github_issue_url` <= 1900 bayt sınırı + şema & updater kontrolleri ───
    let long_tr_desc = "Şirket değerlendirme raporu — ğüşıöçİ ".repeat(120);
    let sys = FeedbackSystemInfo {
        app_version: crate::updater::CURRENT_VERSION.to_string(),
        os_info: "Windows 11".to_string(),
        theme_label: "Koyu".to_string(),
        ram_mb: 58.2,
        multisampling: 0,
    };
    let gh_url = build_github_issue_url(
        FeedbackCategory::Bug,
        &"Çok uzun Türkçe başlık şğüöçıİ ".repeat(20),
        &long_tr_desc,
        true,
        &sys,
    );
    assert!(
        gh_url.len() <= 1900,
        "GitHub URL uzunluğu <= 1900 bayt olmalı, gelen: {}",
        gh_url.len()
    );
    assert!(gh_url.starts_with("https://github.com/mertdmrc8/AnvilPress/issues/new?"));
    assert!(gh_url.ends_with("&labels=bug"));

    assert!(crate::win_chrome::open_url("file:///C:/Windows/win.ini").is_err());
    assert!(crate::win_chrome::open_url("javascript:alert(1)").is_err());

    assert!(is_allowed_download_input_url(
        "https://github.com/mertdmrc8/AnvilPress/releases/download/v1.9.2/AnvilPress-Setup-v1.9.2.exe"
    ));
    assert!(!is_allowed_download_input_url(
        "https://evil.example/AnvilPress-Setup.exe"
    ));
    assert!(is_allowed_redirect_url(
        "https://objects.githubusercontent.com/github-production-release-asset/123"
    ));
    assert!(is_allowed_redirect_url(
        "https://release-assets.githubusercontent.com/asset.exe"
    ));
    assert!(!is_allowed_redirect_url("http://github.com/asset.exe"));
    assert!(!is_allowed_redirect_url("https://evil.com/asset.exe"));

    // ─── 7) PDF Merge `/AcroForm` + `/Outlines` + 16-bit PNG + WinAnsi ellipsis + Batch dürüstlük ───
    let base_raw = create_sample_pdf(&["Kapak"]).unwrap();
    let base_with_bm = write_pdf_bookmarks_to_slice(
        &base_raw,
        &[PdfBookmarkItem {
            title: "Bölüm 1".to_string(),
            page_index: 0,
            level: 0,
        }],
    )
    .unwrap();
    let form_pdf_path = dir.path().join("form_other.pdf");
    create_sample_acroform_pdf(&form_pdf_path).unwrap();
    let other_raw = std::fs::read(&form_pdf_path).unwrap();
    let other_with_bm = write_pdf_bookmarks_to_slice(
        &other_raw,
        &[PdfBookmarkItem {
            title: "Form Sayfası".to_string(),
            page_index: 0,
            level: 0,
        }],
    )
    .unwrap();

    let mut ws = PdfWorkspace::default();
    ws.open_bytes(base_with_bm, None).unwrap();
    ws.merge_pdf_byte_list(&[other_with_bm], None).unwrap();
    let merged_bytes = ws.bytes.as_ref().unwrap().as_slice();
    let merged_fields = extract_form_fields_from_slice(merged_bytes).unwrap();
    assert!(
        !merged_fields.is_empty(),
        "PDF birleştirme sonrası diğer belgedeki /AcroForm alanları korunmalı!"
    );
    let merged_bms = read_pdf_bookmarks_from_slice(merged_bytes).unwrap();
    assert_eq!(merged_bms.len(), 2, "Her iki belgenin /Outlines yer imleri korunmalı!");
    assert_eq!(merged_bms[0].page_index, 0);
    assert_eq!(merged_bms[1].page_index, 1);

    // 16-bit PNG -> BMP ve WebP sorunsuz 8-bit'e normalleştirilmeli
    let png16_path = dir.path().join("sample16.png");
    let img16 = image::ImageBuffer::<image::Rgba<u16>, Vec<u16>>::from_pixel(
        16,
        16,
        image::Rgba([40_000, 20_000, 60_000, 65_535]),
    );
    image::DynamicImage::ImageRgba16(img16)
        .save_with_format(&png16_path, image::ImageFormat::Png)
        .unwrap();
    let bmp_out = execute_quick_convert(&png16_path, QuickTargetKind::ImageToBmp).unwrap();
    assert!(bmp_out.is_file());
    let webp_out = execute_quick_convert(&png16_path, QuickTargetKind::ImageToWebp).unwrap();
    assert!(webp_out.is_file());

    // `encode_pdf_turkish_winansi`: ellipsis, kontrol karakterleri ve 0xD0..0xFE koruması
    let enc = encode_pdf_turkish_winansi("A…\r\n\x07ÐĞ");
    assert_eq!(enc, vec![b'A', 0x85, b' ', b' ', b'?', 0xD0]);

    // `BatchConvertToPdf`: passthrough PDF + bozuk dosya -> Err (sahte yeşil başarı yok!)
    let ok_pdf = dir.path().join("ok.pdf");
    std::fs::write(&ok_pdf, &base_raw).unwrap();
    let broken_docx = dir.path().join("broken.docx");
    std::fs::write(&broken_docx, b"not a zip").unwrap();
    let batch_err = execute_batch_quick_convert(
        &[ok_pdf.clone(), broken_docx.clone()],
        QuickTargetKind::BatchConvertToPdf,
    );
    assert!(
        batch_err.is_err(),
        "BatchConvertToPdf dönüştürmeler başarısızken passthrough PDF'yi başarı saymamalı!"
    );

    // `BatchMergeAllToPdf` hata durumunda kullanıcı klasörüne geçici dosya sızdırmamalı
    let merge_dir = dir.path().join("merge_clean_check");
    std::fs::create_dir_all(&merge_dir).unwrap();
    let good_txt = merge_dir.join("notlar.txt");
    std::fs::write(&good_txt, "Merhaba").unwrap();
    let bad_docx = merge_dir.join("bozuk.docx");
    std::fs::write(&bad_docx, b"invalid").unwrap();
    assert!(execute_batch_quick_convert(
        &[good_txt.clone(), bad_docx.clone()],
        QuickTargetKind::BatchMergeAllToPdf
    )
    .is_err());
    let left_files: Vec<_> = std::fs::read_dir(&merge_dir)
        .unwrap()
        .flatten()
        .collect();
    assert_eq!(
        left_files.len(),
        2,
        "BatchMergeAllToPdf hata sonrası kullanıcı klasöründe geçici dosya bırakmamalı!"
    );

    // Windows case-insensitive split aynı yol koruması
    if cfg!(windows) {
        let two_p = create_sample_pdf(&["S1", "S2"]).unwrap();
        let p_a = dir.path().join("Bolum.pdf");
        let p_b = dir.path().join("bolum.PDF");
        assert!(split_pdf_at_page_to_files(&two_p, 2, &p_a, &p_b).is_err());
    }
}

/// v1.9.3 — Round-7 Audit 18 Düzeltme Kapsamlı Regresyon Testi
#[test]
fn round7_audit_18_fixes_regression() {
    use crate::pdf_engine::{
        apply_true_redaction_to_slice_ex, embed_signature_or_stamp_in_slice,
        extract_embedded_images_from_slice, extract_form_fields_from_slice,
        extract_outlines_from_slice, fill_form_in_slice, read_pdf_bookmarks_from_slice,
        render_stamp_png, resolve_base_colorspace_stride, update_or_scrub_pdf_metadata_in_slice,
        write_pdf_bookmarks_to_slice, PdfBookmarkItem, RedactionRect, StampPlacement,
    };
    use lopdf::content::{Content, Operation};
    use lopdf::{dictionary, Document, Object, Stream};
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();

    // ─── [P0 #1] `win_chrome::open_url` çok baytlı UTF-8 panik koruması ───
    for bad in [
        "şşşşşşşş",
        "ğğğğ://ornek.com",
        "😀😀😀😀",
        "a😀😀😀😀",
        "aaaşşşşşş",
        "file:///C:/şğüöç.txt",
        "http://ornek\n.com",
    ] {
        assert!(
            crate::win_chrome::open_url(bad).is_err(),
            "Geçersiz/UTF-8 URL paniklemeden Err dönmeli: {:?}",
            bad
        );
    }

    // ─── [P0 #2] True Redaction gömülü Image XObject piksel sıfırlama + paylaşım güvenliği ───
    {
        let mut doc = Document::with_version("1.4");
        let pages_id = doc.new_object_id();
        // 40x40 saf kırmızı (255, 0, 0) gömülü görsel (iki sayfa arasında paylaşılıyor!)
        let (iw, ih) = (40u32, 40u32);
        let mut rgb = Vec::with_capacity((iw * ih * 3) as usize);
        for _ in 0..(iw * ih) {
            rgb.extend_from_slice(&[255, 0, 0]);
        }
        let mut img_st = Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => iw as i64,
                "Height" => ih as i64,
                "ColorSpace" => "DeviceRGB",
                "BitsPerComponent" => 8,
            },
            rgb,
        );
        let _ = img_st.compress();
        let shared_img_id = doc.add_object(img_st);
        let res_id = doc.add_object(dictionary! {
            "XObject" => dictionary! { "Im1" => Object::Reference(shared_img_id) },
        });
        let draw_ops = Content {
            operations: vec![
                Operation::new("q", vec![]),
                Operation::new(
                    "cm",
                    vec![
                        200.0_f32.into(),
                        0.0_f32.into(),
                        0.0_f32.into(),
                        200.0_f32.into(),
                        100.0_f32.into(),
                        400.0_f32.into(),
                    ],
                ),
                Operation::new("Do", vec![Object::Name(b"Im1".to_vec())]),
                Operation::new("Q", vec![]),
            ],
        }
        .encode()
        .unwrap();
        let c1 = doc.add_object(Stream::new(dictionary! {}, draw_ops.clone()));
        let c2 = doc.add_object(Stream::new(dictionary! {}, draw_ops));
        let p1 = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 600.into(), 800.into()],
            "Resources" => res_id,
            "Contents" => c1,
        });
        let p2 = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 600.into(), 800.into()],
            "Resources" => res_id,
            "Contents" => c2,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![p1.into(), p2.into()],
                "Count" => 2,
            }),
        );
        let cat_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", cat_id);
        let mut raw = Vec::new();
        doc.save_to(&mut raw).unwrap();

        // Sayfa 1'de görselin sol yarısını ([100..200, 400..600] -> norm x: 100/600..200/600, y: 200/800..400/800) karart
        let red_rect = RedactionRect {
            page_index: 0,
            norm_rect: [100.0 / 600.0, 200.0 / 800.0, 200.0 / 600.0, 400.0 / 800.0],
        };
        let (redacted_bytes, _rep) =
            apply_true_redaction_to_slice_ex(&raw, &[red_rect], &[], false, false, false).unwrap();

        let ext_dir = dir.path().join("redacted_imgs");
        let extracted = extract_embedded_images_from_slice(&redacted_bytes, &ext_dir).unwrap();
        assert_eq!(extracted.len(), 2, "Sayfa 1 klonlanmış, Sayfa 2 orijinal görsel ayrı olmalı!");
        let p1_img = image::open(&extracted[0].file_path).unwrap().to_rgb8();
        let p2_img = image::open(&extracted[1].file_path).unwrap().to_rgb8();
        // Sayfa 1 sol taraf (px=5, py=20) kalıcı siyah (0,0,0), sağ taraf (px=35, py=20) kırmızı korunmalı
        assert_eq!(
            p1_img.get_pixel(5, 20).0,
            [0, 0, 0],
            "Karartılan gömülü görsel pikselleri kalıcı sıfırlanmalı!"
        );
        assert_eq!(
            p1_img.get_pixel(35, 20).0,
            [255, 0, 0],
            "Karartılmayan görsel pikselleri korunmalı!"
        );
        // Paylaşılan Sayfa 2 görseli bozulmamalı
        assert_eq!(
            p2_img.get_pixel(5, 20).0,
            [255, 0, 0],
            "Diğer sayfadaki paylaşılan görsel bozulmamalı!"
        );
    }

    // ─── [P0 #3] Çapraz-op bölünmüş metin + Tc/Tw + AcroForm /V + XMP /Metadata temizliği ───
    {
        let mut doc = Document::with_version("1.4");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => "WinAnsiEncoding",
        });
        let content_ops = Content {
            operations: vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec![Object::Name(b"F1".to_vec()), 12.0_f32.into()]),
                Operation::new("Tm", vec![1.into(), 0.into(), 0.into(), 1.into(), 50.into(), 700.into()]),
                // Bölünmüş TC Kimlik (2 ayrı Tj operatörü — geçerli checksum: 12345678950)
                Operation::new("Tj", vec![Object::string_literal("TC: 12345")]),
                Operation::new("Tj", vec![Object::string_literal("678950")]),
                // Tc/Tw ile geniş aralıklı manuel karartma metni
                Operation::new("Tm", vec![1.into(), 0.into(), 0.into(), 1.into(), 50.into(), 600.into()]),
                Operation::new("Tc", vec![15.0_f32.into()]),
                Operation::new("Tw", vec![30.0_f32.into()]),
                Operation::new("Tj", vec![Object::string_literal("A B C D E")]),
                Operation::new("ET", vec![]),
            ],
        }
        .encode()
        .unwrap();
        let content_id = doc.add_object(Stream::new(dictionary! {}, content_ops));
        let widget_rect_id = doc.add_object(Object::Array(vec![
            50.into(),
            500.into(),
            200.into(),
            530.into(),
        ]));
        let widget_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "FT" => "Tx",
            "T" => Object::string_literal("SecretField"),
            "V" => Object::string_literal("GIZLI_FORM_DEGERI"),
            "Rect" => Object::Reference(widget_rect_id),
        });
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 600.into(), 800.into()],
            "Resources" => dictionary! { "Font" => dictionary! { "F1" => font_id } },
            "Contents" => content_id,
            "Annots" => vec![Object::Reference(widget_id)],
            "PieceInfo" => dictionary! { "App" => dictionary! { "Private" => Object::string_literal("LEAK") } },
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let xmp_id = doc.add_object(Stream::new(
            dictionary! { "Type" => "Metadata", "Subtype" => "XML" },
            b"<x:xmpmeta><dc:creator>GIZLI_YAZAR_XMP</dc:creator></x:xmpmeta>".to_vec(),
        ));
        let info_id = doc.add_object(dictionary! {
            "Title" => Object::string_literal("GIZLI_BASLIK"),
            "Author" => Object::string_literal("GIZLI_YAZAR"),
            "Producer" => Object::string_literal("GIZLI_URETICI"),
        });
        let acro_id = doc.add_object(dictionary! {
            "Fields" => vec![Object::Reference(widget_id)],
        });
        let cat_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "Metadata" => Object::Reference(xmp_id),
            "AcroForm" => Object::Reference(acro_id),
            "PieceInfo" => dictionary! { "Vendor" => Object::string_literal("LEAK") },
        });
        doc.trailer.set("Root", cat_id);
        doc.trailer.set("Info", info_id);
        let mut raw = Vec::new();
        doc.save_to(&mut raw).unwrap();

        // Manuel karartma:
        // 1) Tc/Tw yüzünden x~230'a uzanan "A B C D E" sağ ucuna kutu koy ([200..260, 590..620])
        // 2) Widget (/Rect [50, 500, 200, 530]) üzerine kutu koy
        let rects = vec![
            RedactionRect {
                page_index: 0,
                norm_rect: [200.0 / 600.0, (800.0 - 620.0) / 800.0, 260.0 / 600.0, (800.0 - 590.0) / 800.0],
            },
            RedactionRect {
                page_index: 0,
                norm_rect: [55.0 / 600.0, (800.0 - 525.0) / 800.0, 195.0 / 600.0, (800.0 - 505.0) / 800.0],
            },
        ];
        let (out, rep) =
            apply_true_redaction_to_slice_ex(&raw, &rects, &[], true, false, true).unwrap();
        assert!(rep.text_ops_removed >= 3);

        let out_str = String::from_utf8_lossy(&out);
        assert!(
            !out_str.contains("12345") && !out_str.contains("678950"),
            "Çapraz-op bölünmüş TC Kimlik tamamen silinmeli!"
        );
        assert!(
            !out_str.contains("A B C D E"),
            "Tc/Tw ile genişleyen metin kutusu yakalanıp silinmeli!"
        );
        assert!(
            !out_str.contains("GIZLI_FORM_DEGERI"),
            "Karartılan AcroForm widget'ı /AcroForm /Fields'tan temizlenip prune edilmeli!"
        );
        assert!(
            !out_str.contains("GIZLI_YAZAR_XMP") && !out_str.contains("GIZLI_BASLIK"),
            "scrub_metadata==true iken tüm /Info, XMP /Metadata ve /PieceInfo temizlenmeli!"
        );
        let out_doc = Document::load_mem(&out).unwrap();
        assert!(out_doc.trailer.get(b"Info").is_err());
        let root_id = out_doc.trailer.get(b"Root").unwrap().as_reference().unwrap();
        let cat = out_doc.get_object(root_id).unwrap().as_dict().unwrap();
        assert!(!cat.has(b"Metadata") && !cat.has(b"PieceInfo") && !cat.has(b"AcroForm"));
    }

    // ─── [P0 #4 & P1 #8] AcroForm flatten `/Ch` & `/Sig` koruması + `/Rotate 90` `/AP /N` ───
    {
        let mut doc = Document::with_version("1.4");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        // `/Sig` widget için hazır `/AP /N` Form XObject
        let sig_ap_bytes = Content {
            operations: vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec![Object::Name(b"F1".to_vec()), 10.0_f32.into()]),
                Operation::new("Td", vec![2.0_f32.into(), 4.0_f32.into()]),
                Operation::new("Tj", vec![Object::string_literal("IMZA_GORUNUMU")]),
                Operation::new("ET", vec![]),
            ],
        }
        .encode()
        .unwrap();
        let sig_ap_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "FormType" => 1,
                "BBox" => vec![0.into(), 0.into(), 120.into(), 30.into()],
                "Resources" => dictionary! { "Font" => dictionary! { "F1" => font_id } },
            },
            sig_ap_bytes,
        ));
        let tx_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "FT" => "Tx",
            "T" => Object::string_literal("AdSoyad"),
            "V" => Object::string_literal(""),
            "Rect" => vec![50.into(), 600.into(), 80.into(), 720.into()],
        });
        // `/AP /N` olmayan `/Ch` açılır liste
        let ch_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "FT" => "Ch",
            "T" => Object::string_literal("Sehir"),
            "V" => Object::string_literal("Ankara"),
            "Rect" => vec![100.into(), 400.into(), 260.into(), 424.into()],
        });
        let sig_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "FT" => "Sig",
            "T" => Object::string_literal("OnayImza"),
            "Rect" => vec![100.into(), 300.into(), 220.into(), 330.into()],
            "AP" => dictionary! { "N" => Object::Reference(sig_ap_id) },
        });
        let c_id = doc.add_object(Stream::new(dictionary! {}, Vec::new()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 600.into(), 800.into()],
            "Rotate" => 90,
            "Contents" => c_id,
            "Annots" => vec![
                Object::Reference(tx_id),
                Object::Reference(ch_id),
                Object::Reference(sig_id),
            ],
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let acro_id = doc.add_object(dictionary! {
            "Fields" => vec![
                Object::Reference(tx_id),
                Object::Reference(ch_id),
                Object::Reference(sig_id),
            ],
        });
        let cat_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "AcroForm" => Object::Reference(acro_id),
        });
        doc.trailer.set("Root", cat_id);
        let mut raw = Vec::new();
        doc.save_to(&mut raw).unwrap();

        let mut fields = extract_form_fields_from_slice(&raw).unwrap();
        assert_eq!(fields.len(), 1);
        fields[0].value = "Ali Veli".to_string();

        // Non-flattened: `/Rotate 90` üzerinde `/AP /N` `Tm` ile dikey dönüş matrisi içermeli
        let filled_editable = fill_form_in_slice(&raw, &fields, false).unwrap();
        let ed_doc = Document::load_mem(&filled_editable).unwrap();
        let tx_dict = ed_doc.get_object(tx_id).unwrap().as_dict().unwrap();
        let ap_dict = tx_dict.get(b"AP").unwrap().as_dict().unwrap();
        let ap_n_id = ap_dict.get(b"N").unwrap().as_reference().unwrap();
        let ap_n_stream = ed_doc.get_object(ap_n_id).unwrap().as_stream().unwrap();
        let ap_ops = Content::decode(&ap_n_stream.decompressed_content().unwrap())
            .unwrap()
            .operations;
        assert!(
            ap_ops.iter().any(|op| op.operator == "Tm"),
            "Döndürülmüş sayfadaki /AP /N akışı dik yönlendirme için Tm matrisi kullanmalı!"
        );

        // Flattened: `/Ch` ("Ankara") ve `/Sig` (`IMZA_GORUNUMU` Form XObject) korunmalı!
        let flattened = fill_form_in_slice(&raw, &fields, true).unwrap();
        let flat_doc = Document::load_mem(&flattened).unwrap();
        let flat_text = flat_doc.extract_text(&[1]).unwrap_or_default();
        assert!(
            flat_text.contains("Ankara"),
            "AcroForm düzleştirmede /Ch açılır liste metni korunmalı, gelen: {:?}",
            flat_text
        );
        let has_sig_ap = flat_doc.objects.values().any(|obj| {
            obj.as_stream()
                .ok()
                .and_then(|s| s.decompressed_content().ok())
                .map(|b| String::from_utf8_lossy(&b).contains("IMZA_GORUNUMU"))
                .unwrap_or(false)
        });
        assert!(
            has_sig_ap,
            "AcroForm düzleştirmede /Sig widget /AP /N görünümü XObject olarak korunmalı!"
        );
    }

    // ─── [P1 #6 & #7] Yapışkan Not & İmza Zaman Damgası `/Rotate` + non-zero `/CropBox` ───
    {
        for rot in [90, 180, 270] {
            let sample = create_sample_pdf(&["Dondurulmus"]).unwrap();
            let mut ws = PdfWorkspace::default();
            ws.open_bytes(sample, None).unwrap();
            ws.rotate_pages(&[0], rot).unwrap();
            ws.add_sticky_note(0, [0.22, 0.35], "Döndürülmüş Not").unwrap();
            let notes = ws.list_page_notes(0);
            assert_eq!(notes.len(), 1);
            assert!(
                (notes[0].norm_pos[0] - 0.22).abs() < 0.05
                    && (notes[0].norm_pos[1] - 0.35).abs() < 0.05,
                "/Rotate {} üzerinde yapışkan not konumu hizalı olmalı: {:?}",
                rot,
                notes[0].norm_pos
            );
        }

        // Non-zero `/CropBox [100, 100, 500, 700]` + `/Rotate 90` üzerinde zaman damgası CropBox içinde olmalı
        let sample = create_sample_pdf(&["Damga"]).unwrap();
        let mut doc = Document::load_mem(&sample).unwrap();
        let pid = *doc.get_pages().values().next().unwrap();
        {
            let pdict = doc.get_object_mut(pid).unwrap().as_dict_mut().unwrap();
            pdict.set(
                "CropBox",
                vec![100.into(), 100.into(), 500.into(), 700.into()],
            );
            pdict.set("Rotate", 90);
        }
        let mut raw = Vec::new();
        doc.save_to(&mut raw).unwrap();
        let stamp_png = render_stamp_png("ONAY", [22, 163, 74], "").unwrap();
        let stamped = embed_signature_or_stamp_in_slice(
            &raw,
            0,
            &stamp_png,
            StampPlacement::BottomRight,
            0.25,
            Some("Imzalandi: 2026"),
        )
        .unwrap();
        let st_doc = Document::load_mem(&stamped).unwrap();
        let st_pid = *st_doc.get_pages().values().next().unwrap();
        let ops = Content::decode(&st_doc.get_page_content(st_pid))
            .unwrap()
            .operations;
        let tm_op = ops
            .iter()
            .rev()
            .find(|op| op.operator == "Tm")
            .expect("Zaman damgası Tm matrisi içermeli");
        let tx = match tm_op.operands[4] {
            Object::Real(f) => f as f32,
            Object::Integer(i) => i as f32,
            _ => 0.0,
        };
        let ty = match tm_op.operands[5] {
            Object::Real(f) => f as f32,
            Object::Integer(i) => i as f32,
            _ => 0.0,
        };
        assert!(
            (100.0..=500.0).contains(&tx) && (100.0..=700.0).contains(&ty),
            "Zaman damgası CropBox [100..500, 100..700] içinde olmalı, gelen: ({}, {})",
            tx,
            ty
        );
    }

    // ─── [P1 #9] `delete_pages` /Outlines yeniden eşleme, /AcroForm, /StructTreeRoot & /PageLabels temizliği ───
    {
        let raw3 = create_sample_pdf(&["Sayfa1", "SilinecekGizliMetin", "Sayfa3"]).unwrap();
        let with_bm = write_pdf_bookmarks_to_slice(
            &raw3,
            &[
                PdfBookmarkItem { title: "BM1".into(), page_index: 0, level: 0 },
                PdfBookmarkItem { title: "BM2_Sil".into(), page_index: 1, level: 0 },
                PdfBookmarkItem { title: "BM3".into(), page_index: 2, level: 0 },
            ],
        )
        .unwrap();
        let mut doc = Document::load_mem(&with_bm).unwrap();
        let root_id = doc.trailer.get(b"Root").unwrap().as_reference().unwrap();
        let st_id = doc.add_object(dictionary! { "Type" => "StructTreeRoot" });
        let pl_id = doc.add_object(dictionary! { "Nums" => vec![0.into(), dictionary! { "S" => "D" }.into()] });
        {
            let cat = doc.get_object_mut(root_id).unwrap().as_dict_mut().unwrap();
            cat.set("StructTreeRoot", Object::Reference(st_id));
            cat.set("PageLabels", Object::Reference(pl_id));
        }
        let mut raw_prep = Vec::new();
        doc.save_to(&mut raw_prep).unwrap();

        let mut ws = PdfWorkspace::default();
        ws.open_bytes(raw_prep, None).unwrap();
        ws.selected_page = 2;
        ws.delete_pages(&[1]).unwrap();
        assert_eq!(ws.page_count(), 2);
        assert!(ws.selected_page < ws.page_count());

        let after_bytes = ws.bytes.as_ref().unwrap().as_slice();
        let bms = read_pdf_bookmarks_from_slice(after_bytes).unwrap();
        assert_eq!(bms.len(), 2);
        assert_eq!(bms[0].title, "BM1");
        assert_eq!(bms[0].page_index, 0);
        assert_eq!(bms[1].title, "BM3");
        assert_eq!(bms[1].page_index, 1);

        let after_doc = Document::load_mem(after_bytes).unwrap();
        let r_id = after_doc.trailer.get(b"Root").unwrap().as_reference().unwrap();
        let cat = after_doc.get_object(r_id).unwrap().as_dict().unwrap();
        assert!(!cat.has(b"StructTreeRoot") && !cat.has(b"PageLabels"));
    }

    // ─── [P1 #12] Metadata editörü eski XMP `/Catalog /Metadata` akışını temizler ───
    {
        let raw = create_sample_pdf(&["Meta"]).unwrap();
        let mut doc = Document::load_mem(&raw).unwrap();
        let xmp_id = doc.add_object(Stream::new(
            dictionary! { "Type" => "Metadata", "Subtype" => "XML" },
            b"<x:xmpmeta><dc:title>ESKI_XMP_BASLIK</dc:title></x:xmpmeta>".to_vec(),
        ));
        let root_id = doc.trailer.get(b"Root").unwrap().as_reference().unwrap();
        doc.get_object_mut(root_id)
            .unwrap()
            .as_dict_mut()
            .unwrap()
            .set("Metadata", Object::Reference(xmp_id));
        let mut with_xmp = Vec::new();
        doc.save_to(&mut with_xmp).unwrap();

        let updated = update_or_scrub_pdf_metadata_in_slice(
            &with_xmp,
            "Yeni Baslik",
            "Yeni Yazar",
            "",
            "",
            false,
        )
        .unwrap();
        let upd_doc = Document::load_mem(&updated).unwrap();
        let r_id = upd_doc.trailer.get(b"Root").unwrap().as_reference().unwrap();
        assert!(
            !upd_doc.get_object(r_id).unwrap().as_dict().unwrap().has(b"Metadata"),
            "Metadata güncellemesi eski XMP /Metadata akışını kaldırmalı!"
        );
        assert!(!String::from_utf8_lossy(&updated).contains("ESKI_XMP_BASLIK"));
    }

    // ─── [P1 #14] `resolve_base_colorspace_stride` dizi renk uzayları ───
    {
        let doc = Document::with_version("1.4");
        assert_eq!(
            resolve_base_colorspace_stride(&doc, &Object::Array(vec![Object::Name(b"DeviceGray".to_vec())])),
            Some(1)
        );
        assert_eq!(
            resolve_base_colorspace_stride(&doc, &Object::Array(vec![Object::Name(b"G".to_vec())])),
            Some(1)
        );
        assert_eq!(
            resolve_base_colorspace_stride(
                &doc,
                &Object::Array(vec![Object::Name(b"Separation".to_vec()), Object::Name(b"All".to_vec())])
            ),
            Some(1)
        );
        assert_eq!(
            resolve_base_colorspace_stride(&doc, &Object::Array(vec![Object::Name(b"DeviceRGB".to_vec())])),
            Some(3)
        );
        assert_eq!(
            resolve_base_colorspace_stride(&doc, &Object::Array(vec![Object::Name(b"RGB".to_vec())])),
            Some(3)
        );
        assert_eq!(
            resolve_base_colorspace_stride(&doc, &Object::Array(vec![Object::Name(b"DeviceCMYK".to_vec())])),
            Some(4)
        );
        assert_eq!(
            resolve_base_colorspace_stride(&doc, &Object::Array(vec![Object::Name(b"CMYK".to_vec())])),
            Some(4)
        );
        assert_eq!(
            resolve_base_colorspace_stride(
                &doc,
                &Object::Array(vec![Object::Name(b"DeviceN".to_vec())])
            ),
            None
        );
    }

    // ─── [P2 #17] İsimli hedefler (`/Catalog /Dests` & `/Catalog /Names /Dests`) ───
    {
        let raw = create_sample_pdf(&["P1", "P2", "P3"]).unwrap();
        let mut doc = Document::load_mem(&raw).unwrap();
        let pids: Vec<_> = doc.get_pages().values().copied().collect();
        let root_id = doc.trailer.get(b"Root").unwrap().as_reference().unwrap();

        let dests_dict_id = doc.add_object(dictionary! {
            "chap2" => vec![Object::Reference(pids[1]), Object::Name(b"Fit".to_vec())],
        });
        let dest_leaf_id = doc.add_object(dictionary! {
            "Limits" => vec![Object::string_literal("sec3"), Object::string_literal("sec3")],
            "Names" => vec![
                Object::string_literal("sec3"),
                dictionary! {
                    "D" => vec![Object::Reference(pids[2]), Object::Name(b"Fit".to_vec())],
                }
                .into(),
            ],
        });
        let names_dests_root = doc.add_object(dictionary! {
            "Kids" => vec![Object::Reference(dest_leaf_id)],
        });
        let names_id = doc.add_object(dictionary! {
            "Dests" => Object::Reference(names_dests_root),
        });
        let outlines_id = doc.new_object_id();
        let item1_id = doc.new_object_id();
        let item2_id = doc.new_object_id();
        doc.objects.insert(
            item1_id,
            Object::Dictionary(dictionary! {
                "Title" => Object::string_literal("Named Dict Target"),
                "Parent" => outlines_id,
                "Next" => item2_id,
                "Dest" => Object::Name(b"chap2".to_vec()),
            }),
        );
        doc.objects.insert(
            item2_id,
            Object::Dictionary(dictionary! {
                "Title" => Object::string_literal("Name Tree Target"),
                "Parent" => outlines_id,
                "Prev" => item1_id,
                "Dest" => Object::string_literal("sec3"),
            }),
        );
        doc.objects.insert(
            outlines_id,
            Object::Dictionary(dictionary! {
                "Type" => "Outlines",
                "First" => item1_id,
                "Last" => item2_id,
                "Count" => 2,
            }),
        );
        {
            let cat = doc.get_object_mut(root_id).unwrap().as_dict_mut().unwrap();
            cat.set("Dests", Object::Reference(dests_dict_id));
            cat.set("Names", Object::Reference(names_id));
            cat.set("Outlines", Object::Reference(outlines_id));
        }
        let mut out = Vec::new();
        doc.save_to(&mut out).unwrap();

        let outlines = extract_outlines_from_slice(&out);
        assert_eq!(outlines.len(), 2);
        assert_eq!(outlines[0].page_index, 1);
        assert_eq!(outlines[1].page_index, 2);
        let bms = read_pdf_bookmarks_from_slice(&out).unwrap();
        assert_eq!(bms.len(), 2);
        assert_eq!(bms[0].page_index, 1);
        assert_eq!(bms[1].page_index, 2);
    }

    // ─── [P1 #10, #11, #13] App dirty-open guard, redaction clear, save_to sync & compare release ───
    {
        let ctx = egui::Context::default();
        let mut app = AnvilPressApp::new(&ctx, None);
        let sample = create_sample_pdf(&["S1", "S2"]).unwrap();
        app.ws.open_bytes(sample.clone(), None).unwrap();
        app.redaction_state.rects.push(RedactionRect {
            page_index: 0,
            norm_rect: [0.1, 0.1, 0.4, 0.3],
        });
        let saved_red = dir.path().join("red_saved.pdf");
        app.apply_true_redaction_and_save(saved_red.clone()).unwrap();
        assert!(!app.ws.dirty);
        assert_eq!(app.ws.source_path.as_deref(), Some(saved_red.as_path()));

        // Değişiklik varken başka PDF açma isteği onay diyaloğunu açmalı (sessizce ezmemeli!)
        app.ws.dirty = true;
        let other_pdf = dir.path().join("other.pdf");
        std::fs::write(&other_pdf, &sample).unwrap();
        app.request_open_pdf_async(other_pdf.clone());
        assert!(app.confirm_close_open);
        assert_eq!(
            app.pending_dirty_action,
            Some(crate::app::PendingDirtyAction::OpenPdfPath(other_pdf))
        );

        // CompareState::close_and_release tüm PDF tamponlarını serbest bırakıp req_id'yi artırmalı
        app.compare_state.open = true;
        app.compare_state.bytes_a = Some(Arc::new(sample.clone()));
        app.compare_state.bytes_b = Some(Arc::new(sample));
        app.compare_state.rendering_page = true;
        let prev_req = app.compare_state.req_id;
        app.compare_state.close_and_release();
        assert!(!app.compare_state.open);
        assert!(!app.compare_state.rendering_page);
        assert!(app.compare_state.bytes_a.is_none());
        assert!(app.compare_state.bytes_b.is_none());
        assert_ne!(app.compare_state.req_id, prev_req);
    }
}

/// v1.10.0 — Obsidian Bento Studio (Dark & Light) + Linear/SF Hairline Icons + Geometric Fold Anvil doğrulaması
#[test]
fn test_v1100_obsidian_bento_studio_palette_icons_and_quick_wheel() {
    use crate::icons::{paint_icon, Icon};
    use crate::quick_wheel::{QuickConvertWheelApp, WHEEL_WIN_H, WHEEL_WIN_W};

    assert_eq!(crate::updater::CURRENT_VERSION, "1.11.3");

    // 1) Obsidian Bento (Dark) kesin renk belirteçleri
    let dark = PressPalette::for_mode(ThemeMode::Dark);
    assert_eq!(dark.canvas_bg, Color32::from_rgb(14, 17, 23));
    assert_eq!(dark.title_bg, Color32::from_rgb(18, 22, 32));
    assert_eq!(dark.sidebar_bg, Color32::from_rgb(18, 22, 32));
    assert_eq!(dark.card_bg, Color32::from_rgb(21, 26, 37));
    assert_eq!(dark.input_bg, Color32::from_rgb(26, 32, 46));
    assert_eq!(dark.btn_hover_bg, Color32::from_rgb(34, 41, 58));
    assert_eq!(dark.border, Color32::from_rgb(38, 48, 68));
    assert_eq!(dark.text_primary, Color32::from_rgb(241, 245, 249));
    assert_eq!(dark.text_muted, Color32::from_rgb(139, 149, 167));
    assert_eq!(dark.accent, Color32::from_rgb(139, 92, 246));
    assert_eq!(dark.icon_stroke, Color32::from_rgb(154, 164, 184));

    // 2) Alabaster Bento (Light / White) kesin renk belirteçleri
    let light = PressPalette::for_mode(ThemeMode::White);
    assert_eq!(light.canvas_bg, Color32::from_rgb(238, 242, 247));
    assert_eq!(light.title_bg, Color32::from_rgb(248, 250, 252));
    assert_eq!(light.sidebar_bg, Color32::from_rgb(248, 250, 252));
    assert_eq!(light.card_bg, Color32::from_rgb(255, 255, 255));
    assert_eq!(light.input_bg, Color32::from_rgb(244, 247, 251));
    assert_eq!(light.btn_hover_bg, Color32::from_rgb(233, 239, 247));
    assert_eq!(light.border, Color32::from_rgb(216, 224, 236));
    assert_eq!(light.text_primary, Color32::from_rgb(15, 23, 42));
    assert_eq!(light.text_muted, Color32::from_rgb(71, 85, 105));
    assert_eq!(light.accent, Color32::from_rgb(124, 58, 237));
    assert_eq!(light.icon_stroke, Color32::from_rgb(71, 85, 105));

    // 3) Tüm 45 Linear/SF Hairline vektör simgesi sıfır panikle çizilmeli
    let all_icons = [
        Icon::Open, Icon::Save, Icon::Convert, Icon::Print, Icon::Undo, Icon::Redo,
        Icon::Search, Icon::Settings, Icon::ThemeSun, Icon::ThemeMoon, Icon::Plus,
        Icon::InsertPdf, Icon::MergePdf, Icon::Rotate, Icon::Crop, Icon::Extract,
        Icon::Split, Icon::TextEdit, Icon::TextBox, Icon::Image, Icon::EditImage,
        Icon::Signature, Icon::Note, Icon::Highlight, Icon::Redact, Icon::Ocr,
        Icon::Compress, Icon::Star, Icon::StarFilled, Icon::ChevronLeft, Icon::ChevronRight,
        Icon::Trash, Icon::Duplicate, Icon::Pen, Icon::Shape, Icon::Stamp,
        Icon::Watermark, Icon::PageNumber, Icon::Info, Icon::CopyText, Icon::Compare,
        Icon::FormFill, Icon::Bookmark, Icon::Feedback, Icon::ExtractImages,
        Icon::Lock, Icon::Grid,
    ];
    let ctx = egui::Context::default();
    let _ = ctx.run(
        RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 200.0))),
            ..Default::default()
        },
        |c| {
            egui::CentralPanel::default().show(c, |ui| {
                for (i, &ic) in all_icons.iter().enumerate() {
                    let r = Rect::from_min_size(
                        Pos2::new((i % 15) as f32 * 24.0, (i / 15) as f32 * 24.0),
                        Vec2::splat(16.0),
                    );
                    paint_icon(ui.painter(), r, ic, dark.icon_stroke);
                }
            });
        },
    );

    // 4) Quick Convert Radial Wheel — Obsidian Dark & Alabaster Light amblem render testi
    for mode in [ThemeMode::Dark, ThemeMode::White] {
        let wctx = egui::Context::default();
        let mut wheel = QuickConvertWheelApp::new_with_theme(
            &wctx,
            vec![PathBuf::from("ornek.pdf")],
            mode,
        );
        let raw = RawInput {
            screen_rect: Some(Rect::from_min_size(
                Pos2::ZERO,
                Vec2::new(WHEEL_WIN_W, WHEEL_WIN_H),
            )),
            ..Default::default()
        };
        let out = wctx.run(raw, |c| wheel.render_frame(c));
        let _ = wctx.tessellate(out.shapes, out.pixels_per_point);
    }
}

/// 8. Tur derin hata ayıklama regresyon testleri:
/// 1) Tüm 5 temada beyaz-metinli katı düğme ve seçim kontrastı (WCAG AA >= 4.5:1)
/// 2) Quick Convert Wheel penceresinde Win32 OLE drag-drop çökme koruması (`with_drag_and_drop(false)`)
/// 3) Türkçe RTF (`\uN` + CP1254 `\'xx` + `\fonttbl`/`\colortbl`/`\*` başlık sızıntısı önleme)
/// 4) XLSX `xml_attr` kelime sınırı (`format="1"` / `order="9"` yanlış eşleşmesi) ve `<v/>` güvenliği
/// 5) Metin katmanı, filigran, üst/alt bilgi, Bates/sayfa no ve imza tarih damgasında tam Türkçe (`ĞğİıŞş`) korunumu
/// 6) `uppercase_turkish` ve `render_stamp_png("Gizli")` noktalı `İ` korunumu
/// 7) 90° döndürülmüş sayfada `redact_area` sonrası hayatta kalan not koordinatlarının korunumu
/// 8) `Escape` ile arama çubuğu kapatıldığında bekleyen gecikmeli arama zamanlayıcısının temizlenmesi
#[test]
fn test_round8_adversarial_audit_fixes_regression() {
    use crate::converter::{parse_rtf_to_text_turkish, parse_xlsx_sheet_xml};
    use crate::pdf_engine::{
        apply_page_or_bates_numbering_to_slice, apply_watermark_and_headers_to_slice,
        embed_signature_or_stamp_in_slice, extract_all_pages_text_from_slice, render_stamp_png,
        uppercase_turkish, PageNumberConfig, PdfFontChoice, RenderEngine, StampPlacement,
        WatermarkHeaderConfig,
    };
    use crate::quick_wheel::build_quick_wheel_viewport;
    use crate::theme::{apply_press_theme, wcag_white_text_bg};
    use std::sync::Arc;

    // 1) WCAG AA >= 4.5:1 kontrast — tüm 5 temada katı vurgu/tehlike düğmeleri + egui selection bg
    for &mode in ThemeMode::ALL {
        let pal = PressPalette::for_mode(mode);
        let c_accent = contrast(Color32::WHITE, pal.solid_accent_bg());
        let c_danger = contrast(Color32::WHITE, pal.solid_danger_bg());
        let c_auto_accent = contrast(Color32::WHITE, wcag_white_text_bg(pal.accent));
        let c_auto_danger = contrast(Color32::WHITE, wcag_white_text_bg(pal.danger));
        assert!(
            c_accent >= 4.5 && c_danger >= 4.5 && c_auto_accent >= 4.5 && c_auto_danger >= 4.5,
            "{:?} katı düğme kontrastı WCAG AA (>=4.5) altında: accent={:.2}, danger={:.2}, auto_a={:.2}, auto_d={:.2}",
            mode,
            c_accent,
            c_danger,
            c_auto_accent,
            c_auto_danger
        );
        let ctx = egui::Context::default();
        apply_press_theme(&ctx, mode);
        let sel_bg = ctx.style().visuals.selection.bg_fill;
        let c_sel = contrast(Color32::WHITE, sel_bg);
        assert!(
            c_sel >= 4.5,
            "{:?} selection.bg_fill beyaz metin kontrastı WCAG AA (>=4.5) altında: {:.2}",
            mode,
            c_sel
        );
    }

    // 2) Quick Convert Wheel drag-and-drop FFI çökme koruması
    let wheel_vp = build_quick_wheel_viewport(Some([120.0, 140.0]));
    assert_eq!(
        wheel_vp.drag_and_drop,
        Some(false),
        "Quick Convert Wheel viewport'u winit OLE çökmesine karşı with_drag_and_drop(false) ayarlamalı!"
    );

    // 3) Türkçe RTF: \uN Unicode + CP1254 \'xx + başlık/destinasyon grupları sızmamalı
    let rtf_sample = concat!(
        r"{\rtf1\ansi\ansicpg1254\uc1",
        r"{\fonttbl{\f0\fnil Calibri;}{\f1\fnil Arial;}}",
        r"{\colortbl;\red0\green0\blue0;\red255\green0\blue0;}",
        r"{\*\generator AnvilTest 1.0;}",
        r"\pard \u304?stanbul \u199?a\u287?r\u305? \u350?eker\par ",
        r"CP1254: \'d0\'dd\'de\'f0\'fd\'fe}"
    );
    let rtf_txt = parse_rtf_to_text_turkish(rtf_sample);
    assert!(
        !rtf_txt.contains("Calibri") && !rtf_txt.contains("Arial") && !rtf_txt.contains("AnvilTest"),
        "RTF fonttbl/generator meta grupları çıktıya sızmamalı: {}",
        rtf_txt
    );
    assert!(
        rtf_txt.contains("İstanbul Çağrı Şeker"),
        "RTF \\uN Türkçe karakterleri '?' olmadan doğru çözülmeli: {}",
        rtf_txt
    );
    assert!(
        rtf_txt.contains("CP1254: ĞİŞğış"),
        "RTF CP1254 \\'xx Türkçe baytları doğru çözülmeli: {}",
        rtf_txt
    );

    // 4) XLSX xml_attr kelime sınırı + <v/> güvenliği
    let tricky_sheet = r#"<?xml version="1.0" encoding="UTF-8"?>
        <worksheet><sheetData>
            <row r="1">
                <c format="1" r="A1" customFormat="9" t="s"><v>0</v></c>
                <c order="5" r="B1" t="inlineStr"><is><t>İstanbul Şubesi</t></is></c>
                <c r="C1"><val>YANLIS</val><v/></c>
                <c r="D1"><v>42</v></c>
            </row>
        </sheetData></worksheet>"#;
    let shared = vec!["Paylaşılan Değer".to_string()];
    let parsed_rows = parse_xlsx_sheet_xml(tricky_sheet, &shared).unwrap();
    assert_eq!(parsed_rows.len(), 1);
    assert_eq!(parsed_rows[0][0], "Paylaşılan Değer");
    assert_eq!(parsed_rows[0][1], "İstanbul Şubesi");
    assert_eq!(parsed_rows[0][2], "");
    assert_eq!(parsed_rows[0][3], "42");

    // 5) PDF metin katmanı, Bates, filigran/üstbilgi ve imza tarih damgasında tam Türkçe (ĞğİıŞş) korunumu
    let mut ws = PdfWorkspace::default();
    let base_pdf = create_sample_pdf(&["Temel Sayfa"]).unwrap();
    ws.open_bytes(base_pdf, None).unwrap();
    ws.add_text_overlay_with_font(
        0,
        [0.08, 0.20, 0.85, 0.30],
        "Çağrı Şen — İstanbul Işık",
        12.0,
        PdfFontChoice::TimesBold,
        [0.0, 0.0, 0.0],
        false,
    )
    .unwrap();
    let after_overlay = ws.bytes.as_ref().unwrap().as_slice().to_vec();
    let overlay_txt = extract_all_pages_text_from_slice(&after_overlay, 1).unwrap();
    assert!(
        overlay_txt[0].contains("Çağrı")
            && overlay_txt[0].contains("Şen")
            && overlay_txt[0].contains("İstanbul")
            && overlay_txt[0].contains("Işık"),
        "Metin katmanı Türkçe karakterleri (ĞğİıŞş) bozmadan korumalı: {:?}",
        overlay_txt[0]
    );

    let mut bates_cfg = PageNumberConfig::default();
    bates_cfg.prefix = "Şube-İhale-".to_string();
    bates_cfg.zero_pad = 3;
    bates_cfg.include_total = false;
    let (after_bates, _) = apply_page_or_bates_numbering_to_slice(&after_overlay, &bates_cfg).unwrap();
    let bates_txt = extract_all_pages_text_from_slice(&after_bates, 1).unwrap();
    assert!(
        bates_txt[0].contains("Şube-İhale-001"),
        "Bates numarası Türkçe harfleri korumalı: {:?}",
        bates_txt[0]
    );

    let mut wm_cfg = WatermarkHeaderConfig::default();
    wm_cfg.watermark_text = "GİZLİ ŞİRKET".to_string();
    wm_cfg.header_center = "Çevre İl Müdürlüğü".to_string();
    let (after_wm, _) = apply_watermark_and_headers_to_slice(&after_bates, &wm_cfg).unwrap();
    let wm_txt = extract_all_pages_text_from_slice(&after_wm, 1).unwrap();
    assert!(
        wm_txt[0].contains("GİZLİ ŞİRKET") && wm_txt[0].contains("Çevre İl Müdürlüğü"),
        "Filigran ve üst bilgi Türkçe karakterleri korumalı: {:?}",
        wm_txt[0]
    );

    let stamp_png = render_stamp_png("Gizli", [220, 38, 38], "25.12.2026").unwrap();
    let stamp_png_upper = render_stamp_png("GİZLİ", [220, 38, 38], "25.12.2026").unwrap();
    assert_eq!(uppercase_turkish("gizli incelendi onaylandı şube ğ"), "GİZLİ İNCELENDİ ONAYLANDI ŞUBE Ğ");
    assert_eq!(
        stamp_png, stamp_png_upper,
        "render_stamp_png Türkçe küçük 'i' harfini noktalı 'İ' olarak büyütmeli!"
    );

    let after_stamp = embed_signature_or_stamp_in_slice(
        &after_wm,
        0,
        &stamp_png,
        StampPlacement::BottomRight,
        0.24,
        Some("İmzalandı: 25.12.2026 12:00"),
    )
    .unwrap();
    let stamp_txt = extract_all_pages_text_from_slice(&after_stamp, 1).unwrap();
    assert!(
        stamp_txt[0].contains("İmzalandı: 25.12.2026 12:00"),
        "İmza tarih damgası Türkçe 'İ/ı' harflerini korumalı: {:?}",
        stamp_txt[0]
    );
    let mut eng = RenderEngine::default();
    let (rw, rh, rgba) = eng
        .render_rgba(1, Arc::new(after_stamp), 0, 720)
        .expect("Türkçe karakterli PDF hayro ile paniksiz çizilmeli");
    assert!(rw > 100 && rh > 100 && rgba.len() == rw * rh * 4);

    // 6) 90° döndürülmüş sayfada redact_area sonrası hayatta kalan notun konumu korunmalı
    let mut rot_ws = PdfWorkspace::default();
    let rot_base = create_sample_pdf(&["Dondurulmus Sayfa"]).unwrap();
    rot_ws.open_bytes(rot_base, None).unwrap();
    rot_ws.rotate_pages(&[0], 90).unwrap();
    rot_ws.add_sticky_note(0, [0.80, 0.80], "Sağ Alt Not").unwrap();
    rot_ws.redact_area(0, [0.05, 0.05, 0.35, 0.25]).unwrap();
    let notes_after = rot_ws.list_page_notes(0);
    assert_eq!(notes_after.len(), 1, "Karartma dışındaki not korunmalı");
    assert!(
        (notes_after[0].norm_pos[0] - 0.80).abs() < 0.09
            && (notes_after[0].norm_pos[1] - 0.80).abs() < 0.09,
        "90° döndürülmüş sayfada redact_area sonrası not koordinatı kaymamalı: {:?}",
        notes_after[0].norm_pos
    );

    // 7) Escape ile arama kapatıldığında bekleyen gecikmeli arama zamanlayıcısı ve sayaçlar sıfırlanmalı
    let ctx = egui::Context::default();
    let mut app = AnvilPressApp::new(&ctx, None);
    let sample = create_sample_pdf(&["Arama Test Metni"]).unwrap();
    app.ws.open_bytes(sample, None).unwrap();
    app.search_open = true;
    app.search_query = "Arama".to_string();
    app.search_total_occurrences = 3;
    app.search_matching_lines = 2;
    app.search_idx = 1;
    app.search_busy = true;
    app.search_pending_since = Some(Instant::now());
    run_frame(
        &mut app,
        &ctx,
        Vec2::new(1280.0, 800.0),
        vec![Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }],
    );
    assert!(!app.search_open);
    assert!(app.search_pending_since.is_none());
    assert!(!app.search_busy);
    assert_eq!(app.search_total_occurrences, 0);
    assert_eq!(app.search_matching_lines, 0);
    assert_eq!(app.search_idx, 0);

    // 8) Güncelleyici URL yol geçişi (path traversal / %2e / \ / @) reddi
    use crate::updater::is_allowed_download_input_url;
    assert!(is_allowed_download_input_url(
        "https://github.com/mertdmrc8/AnvilPress/releases/download/v1.10.2/AnvilPress-Setup-v1.10.2.exe"
    ));
    for bad_url in [
        "https://github.com/mertdmrc8/AnvilPress/releases/download/../../evil/repo/releases/download/v1/x.exe",
        "https://github.com/mertdmrc8/AnvilPress/releases/download/%2e%2e/x.exe",
        "https://github.com/mertdmrc8/AnvilPress/releases/download/v1\\evil.exe",
        "https://github.com/mertdmrc8/AnvilPress/releases/download/v1/a.exe?redir=evil",
        "https://github.com/mertdmrc8/AnvilPress/releases/download/v1/a/b.exe",
    ] {
        assert!(
            !is_allowed_download_input_url(bad_url),
            "Güvenlik ihlali: geçersiz indirme URL'si reddedilmeli: {}",
            bad_url
        );
    }
}

/// v1.11.0 — Özellik 1: PDF Şifreleme (AES-256 & AES-128), İzin Bayrakları, Yanlış Parola Reddi, Kilit Açma ve Modal Çizimi
#[test]
fn test_v1110_pdf_encryption_permissions_and_password_unlock() {
    use crate::pdf_engine::{
        decrypt_pdf_bytes_with_password, encrypt_pdf_bytes, extract_all_pages_text_from_slice,
        inspect_pdf_encryption_from_slice, parse_pdf_metadata_with_password, PdfEncryptionAlg,
        PdfOpenError, PdfSecurityConfig, RenderEngine,
    };
    use std::sync::Arc;

    let base_pdf = create_sample_pdf(&[
        "AnvilPress Gizli Rapor — Sayfa 1",
        "İkinci Sayfa İçeriği",
    ])
    .unwrap();
    let plain_info = inspect_pdf_encryption_from_slice(&base_pdf);
    assert!(!plain_info.is_encrypted);
    assert!(!plain_info.requires_open_password);

    for alg in [PdfEncryptionAlg::Aes256, PdfEncryptionAlg::Aes128] {
        let cfg = PdfSecurityConfig {
            user_password: "Acilis2026!".to_string(),
            owner_password: "Sahip2026!".to_string(),
            algorithm: alg,
            allow_print: true,
            allow_copy: false,
            allow_modify: false,
            allow_annotate: true,
        };
        let enc_bytes = encrypt_pdf_bytes(&base_pdf, &cfg)
            .unwrap_or_else(|e| panic!("{:?} şifreleme başarısız: {}", alg, e));

        let info = inspect_pdf_encryption_from_slice(&enc_bytes);
        assert!(info.is_encrypted, "{:?} şifreli olarak algılanmalı", alg);
        assert!(
            info.requires_open_password,
            "{:?} kullanıcı parolası istemeli",
            alg
        );
        match alg {
            PdfEncryptionAlg::Aes256 => {
                assert_eq!(info.version_code, 5);
                assert_eq!(info.algorithm_label, "AES-256");
            }
            PdfEncryptionAlg::Aes128 => {
                assert_eq!(info.version_code, 4);
                assert_eq!(info.algorithm_label, "AES-128");
            }
        }

        // Parolasız açma PasswordRequired dönmeli
        let no_pw = parse_pdf_metadata_with_password(enc_bytes.clone(), None);
        assert!(
            matches!(no_pw, Err(PdfOpenError::PasswordRequired)),
            "{:?} parolasız açıldığında PasswordRequired dönmeli",
            alg
        );

        // Yanlış parola WrongPassword dönmeli
        let bad_pw = parse_pdf_metadata_with_password(enc_bytes.clone(), Some("YanlisSifre"));
        assert!(
            matches!(bad_pw, Err(PdfOpenError::WrongPassword)),
            "{:?} yanlış parolada WrongPassword dönmeli",
            alg
        );

        // Doğru kullanıcı parolası ile açılıp render ve metin çıkarımı yapılabilmeli
        let (unlocked_arc, sizes) =
            parse_pdf_metadata_with_password(enc_bytes.clone(), Some("Acilis2026!"))
                .unwrap_or_else(|e| panic!("{:?} doğru parolayla açılamadı: {:?}", alg, e));
        assert_eq!(sizes.len(), 2);

        let mut eng = RenderEngine::default();
        let (w, h, rgba) = eng
            .render_rgba(1, Arc::clone(&unlocked_arc), 0, 600)
            .expect("Kilidi açılmış PDF render edilebilmeli");
        assert!(w > 80 && h > 80 && rgba.len() == w * h * 4);

        let texts = extract_all_pages_text_from_slice(unlocked_arc.as_slice(), 2).unwrap();
        assert!(
            texts[0].contains("AnvilPress Gizli Rapor"),
            "{:?} çözülmüş metin korunmalı: {:?}",
            alg,
            texts[0]
        );

        // Doğrudan decrypt_pdf_bytes_with_password sahip parolasıyla da çalışmalı
        let dec_owner = decrypt_pdf_bytes_with_password(&enc_bytes, "Sahip2026!").unwrap();
        assert!(!inspect_pdf_encryption_from_slice(&dec_owner).is_encrypted);
    }

    // Boş parola reddedilmeli
    assert!(encrypt_pdf_bytes(&base_pdf, &PdfSecurityConfig::default()).is_err());

    // Başsız UI: SecurityModal ve PasswordPromptModal Dark & Light temada paniksiz çizilmeli
    for mode in [ThemeMode::Dark, ThemeMode::White] {
        let ctx = egui::Context::default();
        let mut app = AnvilPressApp::new(&ctx, None);
        app.set_theme(&ctx, mode);
        app.ws.open_bytes(base_pdf.clone(), None).unwrap();
        app.open_security_modal();
        assert!(app.security_modal.open);
        app.security_modal.user_password = "GizliParola1!".to_string();
        app.security_modal.confirm_password = "GizliParola1!".to_string();
        app.security_modal.owner_password = "SahipParola1!".to_string();
        app.security_modal.show_passwords = true;
        run_frame(&mut app, &ctx, Vec2::new(1280.0, 800.0), vec![]);
        // Escape ile security_modal kapatıldığında tüm düz-metin parolalar temizlenmeli
        run_frame(
            &mut app,
            &ctx,
            Vec2::new(1280.0, 800.0),
            vec![Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
        );
        assert!(!app.security_modal.open);
        assert!(app.security_modal.user_password.is_empty());
        assert!(app.security_modal.confirm_password.is_empty());
        assert!(app.security_modal.owner_password.is_empty());
        assert!(!app.security_modal.show_passwords);

        app.password_prompt.open = true;
        app.password_prompt.path = Some(PathBuf::from("gizli.pdf"));
        app.password_prompt.password_input = "AcilisGizli!".to_string();
        app.password_prompt.show_password = true;
        app.password_prompt.error = Some("Girilen parola yanlış.".to_string());
        run_frame(&mut app, &ctx, Vec2::new(1280.0, 800.0), vec![]);
        // Escape ile password_prompt kapatıldığında parola tamponu temizlenmeli
        run_frame(
            &mut app,
            &ctx,
            Vec2::new(1280.0, 800.0),
            vec![Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
        );
        assert!(!app.password_prompt.open);
        assert!(app.password_prompt.password_input.is_empty());
        assert!(!app.password_prompt.show_password);
        assert!(app.password_prompt.error.is_none());
    }
}

/// v1.11.0 — Özellik 2: Sayfa Düzenleyici Izgara Görünümü (Çoklu Seçim, Toplu Döndürme/Silme, Sürükle-Bırak Sıralama)
#[test]
fn test_v1110_grid_organizer_multiselect_bulk_ops_and_reorder() {
    use crate::app::ViewLayout;
    use crate::pdf_engine::extract_all_pages_text_from_slice;

    let ctx = egui::Context::default();
    let mut app = AnvilPressApp::new(&ctx, None);
    let pdf = create_sample_pdf(&[
        "Sayfa Bir",
        "Sayfa Iki",
        "Sayfa Uc",
        "Sayfa Dort",
        "Sayfa Bes",
    ])
    .unwrap();
    app.ws.open_bytes(pdf, None).unwrap();
    app.view_layout = ViewLayout::GridOrganizer;

    // Tekli, Shift aralık ve Ctrl çoklu seçim doğrulaması
    app.grid_select_click(0, false, false);
    assert_eq!(app.grid_selected_range_string(), "1");
    app.grid_select_click(2, false, true); // Shift: 1..=3
    assert_eq!(app.grid_selected_pages.len(), 3);
    assert_eq!(app.grid_selected_range_string(), "1-3");
    app.grid_select_click(4, true, false); // Ctrl: +5
    assert_eq!(app.grid_selected_pages.len(), 4);
    assert_eq!(app.grid_selected_range_string(), "1-3, 5");
    app.grid_select_click(1, true, false); // Ctrl: -2
    assert_eq!(app.grid_selected_range_string(), "1, 3, 5");

    // Toplu döndürme (3 sayfa 90° döndürülünce genişlik > yükseklik olmalı)
    let rot_cnt = app.grid_bulk_rotate(90).unwrap();
    assert_eq!(rot_cnt, 3);
    assert!(app.ws.page_sizes[0].0 > app.ws.page_sizes[0].1);
    assert!(app.ws.page_sizes[1].1 > app.ws.page_sizes[1].0);
    assert!(app.ws.page_sizes[2].0 > app.ws.page_sizes[2].1);

    // Tüm sayfaları silmeye çalışınca güvenli hata dönmeli
    app.grid_selected_pages = (0..5).collect();
    assert!(app.grid_bulk_delete().is_err());
    assert_eq!(app.ws.page_count(), 5);

    // Sürükle-bırak yeniden sıralama: 5. sayfayı ("Sayfa Bes") 1. sıraya (indeks 0) taşı
    app.grid_reorder_page(4, 0).unwrap();
    let texts = extract_all_pages_text_from_slice(app.ws.bytes.as_ref().unwrap(), 5).unwrap();
    assert!(
        texts[0].contains("Sayfa Bes"),
        "Taşınan sayfa ilk sıraya gelmeli: {:?}",
        texts[0]
    );

    // Çoklu silme: son sayfalar (indeks 3 ve 4) silinirken current_page==4 ise yeni sınıra (2) kırpılmalı
    app.current_page = 4;
    app.ws.selected_page = 4;
    app.grid_selected_pages.clear();
    app.grid_selected_pages.insert(3);
    app.grid_selected_pages.insert(4);
    let del_cnt = app.grid_bulk_delete().unwrap();
    assert_eq!(del_cnt, 2);
    assert_eq!(app.ws.page_count(), 3);
    assert_eq!(app.current_page, 2);
    assert_eq!(app.ws.selected_page, 2);
    assert_eq!(app.grid_selected_range_string(), "3");
    assert_eq!(app.grid_bulk_rotate(90).unwrap(), 1);

    // Başsız UI: GridOrganizer Dark & Light temada paniksiz çizilmeli
    for mode in [ThemeMode::Dark, ThemeMode::White] {
        app.set_theme(&ctx, mode);
        app.view_layout = ViewLayout::GridOrganizer;
        run_frame(&mut app, &ctx, Vec2::new(1280.0, 800.0), vec![]);
    }
}

/// v1.11.0 — Özellik 3: Etkileşimli Tuval Metin Seçimi & Kayan Mini Eylem Kapsülü
#[test]
fn test_v1110_canvas_text_selection_and_mini_action_pill() {
    use crate::pdf_engine::{
        extract_page_text_spans_from_slice, select_text_in_norm_rect, PdfFontChoice,
    };

    let mut ws = PdfWorkspace::default();
    let base = create_sample_pdf(&["AnvilPress Metin Secimi Satiri"]).unwrap();
    ws.open_bytes(base, None).unwrap();
    ws.add_text_overlay_with_font(
        0,
        [0.10, 0.30, 0.85, 0.40],
        "Türkçe Şehir İstanbul Çağrı",
        14.0,
        PdfFontChoice::Helvetica,
        [0.0, 0.0, 0.0],
        false,
    )
    .unwrap();
    let bytes = ws.bytes.as_ref().unwrap().as_slice().to_vec();

    let spans = extract_page_text_spans_from_slice(&bytes, 0).unwrap();
    assert!(
        spans.len() >= 2,
        "Sayfadan en az 2 konumsal metin satırı çıkarılmalı: {}",
        spans.len()
    );

    // Tüm sayfayı kapsayan dikdörtgende her iki satır okuma sırasıyla seçilmeli
    let full_sel = select_text_in_norm_rect(&spans, [0.0, 0.0, 1.0, 1.0]);
    assert!(
        full_sel.text.contains("AnvilPress Metin Secimi Satiri"),
        "İlk satır seçilmeli: {:?}",
        full_sel.text
    );
    assert!(
        full_sel.text.contains("Türkçe Şehir İstanbul Çağrı"),
        "Türkçe katman metni seçilmeli: {:?}",
        full_sel.text
    );
    assert!(full_sel.highlight_rects.len() >= 2);

    // 90° döndürülmüş sayfada da koordinatlar geçerli [0..1] aralığında kalmalı
    ws.rotate_pages(&[0], 90).unwrap();
    let rot_spans = extract_page_text_spans_from_slice(ws.bytes.as_ref().unwrap(), 0).unwrap();
    assert!(!rot_spans.is_empty());
    for sp in &rot_spans {
        assert!(sp.norm_rect.iter().all(|v| v.is_finite() && *v >= 0.0 && *v <= 1.0));
    }

    // Başsız UI: Seçili metin + Mini Eylem Kapsülü Dark & Light temada paniksiz çizilmeli ve Escape ile kapanmalı
    let ctx = egui::Context::default();
    let mut app = AnvilPressApp::new(&ctx, None);
    app.ws.open_bytes(bytes, None).unwrap();
    let rev = app.ws.revision;
    app.page_text_spans_cache.insert((rev, 0), spans);
    app.text_sel_page = Some(0);
    app.text_sel_result = full_sel;
    for mode in [ThemeMode::Dark, ThemeMode::White] {
        app.set_theme(&ctx, mode);
        run_frame(&mut app, &ctx, Vec2::new(1280.0, 800.0), vec![]);
    }
    run_frame(
        &mut app,
        &ctx,
        Vec2::new(1280.0, 800.0),
        vec![Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }],
    );
    assert!(app.text_sel_result.text.is_empty());
    assert!(app.text_sel_page.is_none());
}

/// v1.11.0 — Özellik 4: Hızlı Dönüştürme Çarkı Özel Profil, Sabitleme, Kalite ve Alt Klasör Güvenliği
#[test]
fn test_v1110_quick_wheel_profiles_pin_and_subfolder() {
    use crate::converter::{
        execute_quick_convert_with_options, sanitize_subfolder_name, QuickConvertOptions,
        QuickTargetKind,
    };
    use crate::pdf_engine::CompressionPreset;
    use crate::quick_wheel::{QuickConvertWheelApp, WHEEL_WIN_H, WHEEL_WIN_W};
    use crate::settings::PressSettings;

    // 1) QuickTargetKind ayar anahtarı gidiş-dönüş doğrulaması
    for kind in [
        QuickTargetKind::PdfToDocx,
        QuickTargetKind::PdfToJpg,
        QuickTargetKind::PdfCompress,
        QuickTargetKind::ImageToPdf,
        QuickTargetKind::BatchMergePdfs,
    ] {
        let k = kind.as_settings_key();
        assert_eq!(QuickTargetKind::from_settings_key(k), Some(kind));
    }
    assert_eq!(QuickTargetKind::from_settings_key("BilinmeyenHedef"), None);

    // 2) Alt klasör yol geçişi (path traversal) ve Windows ayrılmış aygıt adı temizliği
    assert_eq!(sanitize_subfolder_name("..\\..\\Windows\\System32"), "WindowsSystem32");
    assert_eq!(sanitize_subfolder_name("..."), "AnvilPress_Cikti");
    assert_eq!(sanitize_subfolder_name("  Özel_Çıktı  "), "Özel_Çıktı");
    for reserved in [
        "CON", "prn", "AUX", "nul", "CON.dir", "nul.txt", "COM1", "com9.out", "LPT1", "lpt9.dir",
    ] {
        assert_eq!(
            sanitize_subfolder_name(reserved),
            "AnvilPress_Cikti",
            "Windows ayrılmış aygıt adı '{}' güvenli varsayılana düşmeli",
            reserved
        );
    }
    assert_eq!(sanitize_subfolder_name("CONSOLE"), "CONSOLE");

    // 3) Farklı JPEG kalitesi (%55 vs %96) ve alt klasöre çıkarma doğrulaması
    let dir = std::env::temp_dir().join(format!("anvilpress_v1110_qwheel_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pdf_path = dir.join("numune.pdf");
    let pdf_bytes = create_sample_pdf(&["AnvilPress Hızlı Dönüştürme Kalite Testi"]).unwrap();
    std::fs::write(&pdf_path, &pdf_bytes).unwrap();

    let low_opts = QuickConvertOptions {
        jpeg_quality: 55,
        compress_preset: CompressionPreset::Low,
        output_subfolder: Some("AltKlasor_Test".to_string()),
    };
    let out_low =
        execute_quick_convert_with_options(&pdf_path, QuickTargetKind::PdfToJpg, &low_opts)
            .unwrap();
    assert!(out_low.is_file());
    assert_eq!(
        out_low.parent().and_then(|p| p.file_name()).and_then(|s| s.to_str()),
        Some("AltKlasor_Test")
    );

    let high_opts = QuickConvertOptions {
        jpeg_quality: 96,
        compress_preset: CompressionPreset::High,
        output_subfolder: Some("AltKlasor_Test".to_string()),
    };
    let out_high =
        execute_quick_convert_with_options(&pdf_path, QuickTargetKind::PdfToJpg, &high_opts)
            .unwrap();
    assert!(out_high.is_file());
    let low_len = std::fs::metadata(&out_low).unwrap().len();
    let high_len = std::fs::metadata(&out_high).unwrap().len();
    assert!(
        high_len > low_len,
        "Yüksek JPEG kalitesi (%96 -> {} B) düşük kaliteden (%55 -> {} B) daha büyük olmalı",
        high_len,
        low_len
    );

    // 4) PressSettings v1.11.0 alanları geriye dönük serde varsayılanlarıyla uyumlu olmalı
    let parsed: PressSettings = serde_json::from_str("{}").unwrap();
    assert_eq!(parsed.quick_wheel_jpeg_quality, 90);
    assert_eq!(parsed.quick_wheel_compress_preset, 1);
    assert!(!parsed.quick_wheel_use_subfolder);
    assert_eq!(parsed.quick_wheel_subfolder_name, "AnvilPress_Cikti");

    // 5) QuickConvertWheelApp pin/kalite/sıkıştırma/alt-klasör durum geçişleri + başsız render
    for mode in [ThemeMode::Dark, ThemeMode::White] {
        let wctx = egui::Context::default();
        let mut wheel = QuickConvertWheelApp::new_with_theme(&wctx, vec![pdf_path.clone()], mode);
        wheel.toggle_pin_target(QuickTargetKind::PdfToJpg);
        assert_eq!(
            wheel.settings().quick_wheel_pinned_target.as_deref(),
            Some("PdfToJpg")
        );
        wheel.cycle_jpeg_quality();
        assert_eq!(wheel.settings().quick_wheel_jpeg_quality, 95);
        wheel.cycle_compress_preset();
        assert_eq!(wheel.settings().quick_wheel_compress_preset, 2);
        wheel.toggle_output_subfolder();
        assert!(wheel.settings().quick_wheel_use_subfolder);

        let raw = RawInput {
            screen_rect: Some(Rect::from_min_size(
                Pos2::ZERO,
                Vec2::new(WHEEL_WIN_W, WHEEL_WIN_H),
            )),
            ..Default::default()
        };
        let out = wctx.run(raw, |c| wheel.render_frame(c));
        let _ = wctx.tessellate(out.shapes, out.pixels_per_point);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// v1.11.0 — Özellik 5: Canlı Karartma Önizleme, Eşleşme Hariç Tutma ve Maskeli KVKK Denetim Raporu (.txt/.json)
#[test]
fn test_v1110_live_redaction_preview_and_kvkk_audit_report() {
    use crate::pdf_engine::{
        apply_true_redaction_selected_matches, build_kvkk_audit_report_json,
        build_kvkk_audit_report_txt, extract_all_pages_text_from_slice,
        scan_redaction_preview_matches, SensitiveMatchKind,
    };

    let sample_text = concat!(
        "TC: 10000000146\n",
        "IBAN: TR330006100519786457841326\n",
        "Eposta: ali.veli@ornek.com.tr\n",
        "Tel: 0532 123 45 67\n",
        "Kod: GIZLIPROJE"
    );
    let pdf = create_sample_pdf(&[sample_text]).unwrap();

    let mut matches = scan_redaction_preview_matches(
        &pdf,
        true,
        true,
        true,
        true,
        &["gizliproje".to_string()],
    )
    .unwrap();

    assert!(
        matches.iter().any(|m| m.kind == SensitiveMatchKind::TcKimlik),
        "TC Kimlik önizlemede tespit edilmeli"
    );
    assert!(
        matches.iter().any(|m| m.kind == SensitiveMatchKind::Iban),
        "TR IBAN önizlemede tespit edilmeli"
    );
    assert!(
        matches.iter().any(|m| m.kind == SensitiveMatchKind::Email),
        "E-posta önizlemede tespit edilmeli"
    );
    assert!(
        matches.iter().any(|m| m.kind == SensitiveMatchKind::Phone),
        "Telefon önizlemede tespit edilmeli"
    );
    assert!(
        matches.iter().any(|m| m.kind == SensitiveMatchKind::CustomPattern),
        "Özel kelime önizlemede tespit edilmeli"
    );

    // E-posta eşleşmesini hariç tut (approved = false) — karartma sonrası PDF'de SAĞLAM kalmalı!
    for m in &mut matches {
        if m.kind == SensitiveMatchKind::Email {
            m.approved = false;
        }
    }

    let (redacted_bytes, red_rep, audit) = apply_true_redaction_selected_matches(
        &pdf,
        &[],
        &matches,
        true,
        "kvkk_ornek.pdf",
    )
    .unwrap();

    assert_eq!(red_rep.pages_modified, 1);
    assert!(audit.total_approved >= 4);
    assert_eq!(audit.total_excluded, 1);
    assert!(audit.metadata_scrubbed);

    let after_txt = extract_all_pages_text_from_slice(&redacted_bytes, 1).unwrap();
    let p0 = &after_txt[0];
    assert!(!p0.contains("10000000146"), "Onaylı TC Kimlik kalıcı silinmeli: {}", p0);
    assert!(
        !p0.contains("TR330006100519786457841326"),
        "Onaylı IBAN kalıcı silinmeli: {}",
        p0
    );
    assert!(!p0.contains("0532 123 45 67"), "Onaylı telefon kalıcı silinmeli: {}", p0);
    assert!(!p0.contains("GIZLIPROJE"), "Onaylı özel kelime kalıcı silinmeli: {}", p0);
    assert!(
        p0.contains("ali.veli@ornek.com.tr"),
        "Hariç tutulan e-posta PDF'de korunmalı: {}",
        p0
    );

    // KVKK Denetim Raporu (.txt ve .json) ham kişisel veri SIZDIRMAMALI!
    let txt_report = build_kvkk_audit_report_txt(&audit);
    assert!(txt_report.contains("ANVILPRESS KVKK KALICI KARARTMA DENETİM RAPORU"));
    assert!(!txt_report.contains("10000000146"), "TXT raporu ham TC sızdırmamalı!");
    assert!(
        !txt_report.contains("TR330006100519786457841326"),
        "TXT raporu ham IBAN sızdırmamalı!"
    );

    let json_report = build_kvkk_audit_report_json(&audit).unwrap();
    let parsed_json: serde_json::Value = serde_json::from_str(&json_report).unwrap();
    assert_eq!(parsed_json["source_file"], "kvkk_ornek.pdf");
    assert_eq!(parsed_json["total_excluded"], 1);
    assert!(!json_report.contains("10000000146"), "JSON raporu ham TC sızdırmamalı!");

    // Başsız UI: Canlı önizleme eşleşmeleri + güncellenmiş Redaction Modal Dark & Light temada paniksiz çizilmeli
    let ctx = egui::Context::default();
    let mut app = AnvilPressApp::new(&ctx, None);
    app.ws.open_bytes(pdf, None).unwrap();
    app.redaction_state.custom_words_text = "gizliproje".to_string();
    let scanned = app.scan_redaction_preview_now().unwrap();
    assert!(scanned >= 5);
    app.redaction_state.open = true;
    app.redaction_state.last_audit_report = Some(audit);
    for mode in [ThemeMode::Dark, ThemeMode::White] {
        app.set_theme(&ctx, mode);
        run_frame(&mut app, &ctx, Vec2::new(1280.0, 800.0), vec![]);
    }
}

/// Round-9 (v1.11.1) — Adversarial Stability Audit Regresyon Testi:
/// 1) Şifreleme: boşluk-only parola reddi, Türkçe Unicode parola (AES-256/128), /P izin bitmask doğruluğu,
///    kilidi açılmış PDF'i yeniden şifreleme, bozuk/kesilmiş şifreli PDF çökme koruması, yeni dosya açılışında parola temizliği
/// 2) Grid Organizer: 1 sayfalık PDF silme engeli, sınır-dışı reorder güvenliği, stale anchor sonrası Shift+Click, Undo/Redo
/// 3) Metin Seçimi & Mini Kapsül: 90°/180°/270° döndürülmüş + kırpılmış sayfa, sıfır-alan sürükleme,
///    4 kenar + dar ekran kapsül kıstırma & ekran dışı gizleme, atomik çok satırlı Vurgula Undo/Redo, sayfa değişiminde temizlik
/// 4) Quick Wheel: bozuk/kötü niyetli settings.json sanitizasyonu, dosya adı çakışma koruması (üzerine yazmama), toplu alt-klasör dönüşüm
/// 5) KVKK Karartma: TC Kimlik sağlama (rastgele 11 hane reddi), TR IBAN mod-97 (geçersiz TR IBAN reddi),
///    tüm onayları kaldırma, 90° döndürülmüş sayfada canlı önizleme + karartma + Undo/Redo, ham veri sızıntısı = 0
#[test]
fn test_round9_adversarial_stability_audit_regression() {
    use crate::app::{compute_text_pill_pos, ViewLayout};
    use crate::converter::{
        execute_batch_quick_convert_with_options, execute_quick_convert_with_options,
        sanitize_subfolder_name, QuickConvertOptions, QuickTargetKind,
    };
    use crate::pdf_engine::{
        apply_true_redaction_selected_matches, build_kvkk_audit_report_json,
        build_kvkk_audit_report_txt, decrypt_pdf_bytes_with_password, encrypt_pdf_bytes,
        extract_all_pages_text_from_slice, extract_page_text_spans_from_slice,
        inspect_pdf_encryption_from_slice, is_valid_tc_kimlik, is_valid_tr_iban,
        parse_pdf_metadata_with_password, scan_redaction_preview_matches,
        select_text_in_norm_rect, zeroize_string, CompressionPreset, PdfEncryptionAlg,
        PdfSecurityConfig, SensitiveMatchKind,
    };
    use crate::settings::PressSettings;

    // ─── 1) PDF Şifreleme & İzinler ───
    let base_pdf = create_sample_pdf(&["AnvilPress R9 Güvenlik Testi", "Sayfa 2"]).unwrap();
    // Yalnızca boşluktan oluşan parola (hem birlikte hem tek başına) reddedilmeli
    let ws_cfg = PdfSecurityConfig {
        user_password: "   \t  ".to_string(),
        owner_password: "  ".to_string(),
        ..Default::default()
    };
    assert!(encrypt_pdf_bytes(&base_pdf, &ws_cfg).is_err());
    let ws_user_cfg = PdfSecurityConfig {
        user_password: "   ".to_string(),
        owner_password: "GecerliSahip1!".to_string(),
        ..Default::default()
    };
    assert!(encrypt_pdf_bytes(&base_pdf, &ws_user_cfg).is_err());

    // zeroize_string parola tamponunu sıfırlayıp serbest bırakmalı
    let mut secret = String::from("CokGizliParola2026!");
    zeroize_string(&mut secret);
    assert!(secret.is_empty() && secret.capacity() == 0);

    // AES-128 Türkçe/Unicode parolayı (PDF 1.7 kilitlenme riskine karşı) güvenli hata ile reddetmeli
    let aes128_unicode_cfg = PdfSecurityConfig {
        user_password: "ŞifreĞüİı2026!".to_string(),
        owner_password: "SahipÇağrı2026!".to_string(),
        algorithm: PdfEncryptionAlg::Aes128,
        allow_print: true,
        allow_copy: false,
        allow_modify: false,
        allow_annotate: true,
    };
    assert!(
        encrypt_pdf_bytes(&base_pdf, &aes128_unicode_cfg).is_err(),
        "AES-128 (PDF 1.7) non-ASCII Türkçe parolada kilitlenmeyi önlemek için açık hata dönmeli"
    );

    // AES-256 tam Türkçe Unicode parola + AES-128 ASCII parola: /P izin bitmask doğruluğu + yeniden şifreleme + bozuk PDF koruması
    for (alg, u_pw, o_pw) in [
        (PdfEncryptionAlg::Aes256, "ŞifreĞüİı2026!", "SahipÇağrı2026!"),
        (PdfEncryptionAlg::Aes128, "AsciiPass2026!", "OwnerPass2026!"),
    ] {
        let cfg = PdfSecurityConfig {
            user_password: u_pw.to_string(),
            owner_password: o_pw.to_string(),
            algorithm: alg,
            allow_print: true,
            allow_copy: false,
            allow_modify: false,
            allow_annotate: true,
        };
        let enc = encrypt_pdf_bytes(&base_pdf, &cfg)
            .unwrap_or_else(|e| panic!("{:?} şifreleme başarısız: {}", alg, e));
        let info = inspect_pdf_encryption_from_slice(&enc);
        assert!(info.is_encrypted);
        let p_bits = info.permissions_bits.expect("/P izin bitmask'i okunabilmeli");
        // PDF ISO 32000: bit 3 (0x0004) Print, bit 5 (0x0010) Copy, bit 4 (0x0008) Modify, bit 6 (0x0020) Annotate
        assert_ne!(p_bits & 0x0004, 0, "{:?} yazdırma izni aktif olmalı", alg);
        assert_eq!(p_bits & 0x0010, 0, "{:?} kopyalama izni kapalı olmalı", alg);
        assert_eq!(p_bits & 0x0008, 0, "{:?} değiştirme izni kapalı olmalı", alg);
        assert_ne!(p_bits & 0x0020, 0, "{:?} not ekleme izni aktif olmalı", alg);

        // Kilidi aç ve yeniden farklı parolayla şifrele (re-encrypt roundtrip)
        let (unlocked_arc, sizes) =
            parse_pdf_metadata_with_password(enc.clone(), Some(u_pw))
                .unwrap_or_else(|e| panic!("{:?} parolayla açılamadı: {:?}", alg, e));
        assert_eq!(sizes.len(), 2);
        let re_cfg = PdfSecurityConfig {
            user_password: "YeniParola99!".to_string(),
            owner_password: String::new(),
            algorithm: alg,
            allow_print: false,
            allow_copy: true,
            allow_modify: true,
            allow_annotate: false,
        };
        let re_enc = encrypt_pdf_bytes(unlocked_arc.as_slice(), &re_cfg).unwrap();
        let re_info = inspect_pdf_encryption_from_slice(&re_enc);
        let rp = re_info.permissions_bits.unwrap();
        assert_eq!(rp & 0x0004, 0);
        assert_ne!(rp & 0x0010, 0);
        assert_ne!(rp & 0x0008, 0);
        assert_eq!(rp & 0x0020, 0);
        assert!(parse_pdf_metadata_with_password(re_enc.clone(), Some("YeniParola99!")).is_ok());
        assert!(decrypt_pdf_bytes_with_password(&re_enc, "YeniParola99!").is_ok());

        // Bozuk/kesilmiş şifreli PDF çökme koruması (paniksiz hata)
        let truncated = enc[..enc.len() / 2].to_vec();
        let _ = inspect_pdf_encryption_from_slice(&truncated);
        assert!(parse_pdf_metadata_with_password(truncated.clone(), Some(u_pw)).is_err());
        assert!(decrypt_pdf_bytes_with_password(&truncated, u_pw).is_err());
    }

    // Yeni dosya açılış isteği eski parola tamponlarını anında temizlemeli
    let ctx = egui::Context::default();
    let mut app = AnvilPressApp::new(&ctx, None);
    app.password_prompt.open = true;
    app.password_prompt.password_input = "EskiGizli!".to_string();
    app.password_prompt.show_password = true;
    app.security_modal.open = true;
    app.security_modal.user_password = "EskiUser!".to_string();
    app.request_open_pdf_async_now(PathBuf::from("olmayan_r9_dosya.pdf"));
    assert!(!app.password_prompt.open);
    assert!(app.password_prompt.password_input.is_empty());
    assert!(!app.password_prompt.show_password);
    assert!(!app.security_modal.open);
    assert!(app.security_modal.user_password.is_empty());

    // ─── 2) Grid Organizer Edge Cases & Undo/Redo ───
    let one_pg = create_sample_pdf(&["Tek Sayfa"]).unwrap();
    app.ws.open_bytes(one_pg, None).unwrap();
    app.view_layout = ViewLayout::GridOrganizer;
    assert!(app.grid_bulk_delete().is_err(), "1 sayfalık PDF'de silme engellenmeli");

    let four_pg = create_sample_pdf(&["P1", "P2", "P3", "P4"]).unwrap();
    app.ws.open_bytes(four_pg, None).unwrap();
    app.current_page = 0;
    // Sınır dışı veya kendine reorder current_page'i bozmamalı
    app.grid_reorder_page(0, 0).unwrap();
    app.grid_reorder_page(0, 99).unwrap();
    app.grid_reorder_page(99, 1).unwrap();
    assert_eq!(app.current_page, 0);
    assert_eq!(app.ws.page_count(), 4);

    // Reorder (3 -> 0) + Undo/Redo + bulk delete + stale anchor sonrası Shift+Click
    app.grid_reorder_page(3, 0).unwrap();
    assert_eq!(app.current_page, 0);
    assert_eq!(app.page_jump_buf, "1");
    app.perform_undo().unwrap();
    let texts_after_undo = extract_all_pages_text_from_slice(app.ws.bytes.as_ref().unwrap(), 4).unwrap();
    assert!(texts_after_undo[0].contains("P1"));
    app.perform_redo().unwrap();
    let texts_after_redo = extract_all_pages_text_from_slice(app.ws.bytes.as_ref().unwrap(), 4).unwrap();
    assert!(texts_after_redo[0].contains("P4"));

    // Stale anchor temizliği + Shift+Click güvenliği
    app.grid_anchor_page = Some(3);
    app.grid_selected_pages.clear();
    app.grid_selected_pages.insert(2);
    app.grid_selected_pages.insert(3);
    app.grid_bulk_delete().unwrap();
    assert_eq!(app.ws.page_count(), 2);
    assert!(app.grid_anchor_page.is_none());
    app.grid_select_click(0, false, true);
    assert!(app.grid_selected_pages.iter().all(|&p| p < 2));

    // ─── 3) Browse Metin Seçimi, 90°/180°/270° + Kırpma, Mini Kapsül Kıstırma & Atomik Vurgula Undo ───
    let sel_pdf = create_sample_pdf(&["Satir Bir Metin\nSatir Iki Metin", "Ikinci Sayfa"]).unwrap();
    app.ws.open_bytes(sel_pdf, None).unwrap();
    let orig_spans = extract_page_text_spans_from_slice(app.ws.bytes.as_ref().unwrap(), 0).unwrap();
    // Sıfır alanlı sürükleme boş dönmeli
    let zero_sel = select_text_in_norm_rect(&orig_spans, [0.5, 0.5, 0.5, 0.5]);
    assert!(zero_sel.text.is_empty() && zero_sel.highlight_rects.is_empty());

    // 90°, 180°, 270° döndürülmüş + kırpılmış sayfalarda koordinatlar doğru dönüşmeli ve kırpılmış gizli metin hariç tutulmalı
    for angle in [90, 90, 90] {
        app.ws.rotate_pages(&[0], angle).unwrap();
        let rot_spans = extract_page_text_spans_from_slice(app.ws.bytes.as_ref().unwrap(), 0).unwrap();
        assert!(!rot_spans.is_empty());
        for sp in &rot_spans {
            assert!(sp.norm_rect.iter().all(|v| v.is_finite() && *v >= 0.0 && *v <= 1.0));
        }
        // Döndürülmüş sayfanın gerçek span kutusuyla seçim yapıldığında beklenen metin seçilmeli
        let target_nr = rot_spans[0].norm_rect;
        let rot_sel = select_text_in_norm_rect(&rot_spans, target_nr);
        assert!(
            rot_sel.text.contains("Satir"),
            "Döndürülmüş sayfada konumsal seçim çalışmalı: {:?}",
            rot_sel.text
        );
    }
    app.ws.rotate_pages(&[0], 90).unwrap(); // 360° -> 0°
    // Üst metni (y ~ 0.06..0.15) kırpıp dışarıda bırakan alt-yarı CropBox: dışarıdaki gizli metin seçilememeli!
    let mut crop_ws = PdfWorkspace::default();
    crop_ws
        .open_bytes(create_sample_pdf(&["UstGizliMetin"]).unwrap(), None)
        .unwrap();
    crop_ws.crop_page(0, [0.0, 0.55, 1.0, 1.0]).unwrap();
    let cropped_out_spans =
        extract_page_text_spans_from_slice(crop_ws.bytes.as_ref().unwrap(), 0).unwrap();
    assert!(
        cropped_out_spans.is_empty(),
        "CropBox dışında kalan görünmez metin seçim aralığına sızmamalı: {:?}",
        cropped_out_spans
    );
    app.ws.crop_page(0, [0.05, 0.05, 0.95, 0.95]).unwrap();
    let crop_spans = extract_page_text_spans_from_slice(app.ws.bytes.as_ref().unwrap(), 0).unwrap();
    assert!(!crop_spans.is_empty());

    // Atomik çok-satırlı Vurgula tek Undo adımıyla geri alınabilmeli
    let rev_before_hl = app.ws.revision;
    let bytes_before_hl = app.ws.bytes.as_ref().unwrap().as_slice().to_vec();
    app.ws
        .add_highlights_batch(
            0,
            &[[0.10, 0.10, 0.45, 0.14], [0.10, 0.16, 0.50, 0.20]],
            [1.0, 0.92, 0.23],
        )
        .unwrap();
    assert_ne!(app.ws.revision, rev_before_hl);
    app.perform_undo().unwrap();
    assert_eq!(app.ws.bytes.as_ref().unwrap().as_slice(), bytes_before_hl.as_slice());

    // Sayfa değişimi ve yakınlaştırma (Ctrl+0) eski metin seçimini temizlemeli
    app.text_sel_page = Some(0);
    app.text_sel_result = select_text_in_norm_rect(&orig_spans, [0.0, 0.0, 1.0, 1.0]);
    assert!(!app.text_sel_result.text.is_empty());
    app.jump_to_page(1);
    assert!(app.text_sel_page.is_none() && app.text_sel_result.text.is_empty());
    app.view_layout = ViewLayout::SingleContinuous;
    app.text_sel_page = Some(1);
    app.text_sel_result = select_text_in_norm_rect(&orig_spans, [0.0, 0.0, 1.0, 1.0]);
    let zoom_input = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
        modifiers: egui::Modifiers::CTRL,
        events: vec![egui::Event::Key {
            key: egui::Key::Num0,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::CTRL,
        }],
        ..Default::default()
    };
    let _ = ctx.run(zoom_input, |c| app.render_frame(c));
    assert!(
        app.text_sel_page.is_none() && app.text_sel_result.text.is_empty(),
        "Yakınlaştırma (Ctrl+0) eski metin seçimini temizlemeli"
    );

    // Mini Kapsül 4 ekran kenarı kıstırma + dar ekran + ekran dışı gizleme
    let vp = Rect::from_min_max(Pos2::new(100.0, 60.0), Pos2::new(900.0, 700.0));
    let scr = Rect::from_min_max(Pos2::ZERO, Pos2::new(1024.0, 768.0));
    let pill = Vec2::new(290.0, 34.0);
    // Ekran dışı seçim -> gizli (None)
    assert!(compute_text_pill_pos(
        vp,
        scr,
        Rect::from_min_max(Pos2::new(150.0, 800.0), Pos2::new(300.0, 820.0)),
        pill,
    )
    .is_none());
    // 4 köşe kıstırması
    for sel_r in [
        Rect::from_min_max(Pos2::new(101.0, 61.0), Pos2::new(120.0, 75.0)),
        Rect::from_min_max(Pos2::new(880.0, 61.0), Pos2::new(899.0, 75.0)),
        Rect::from_min_max(Pos2::new(101.0, 680.0), Pos2::new(120.0, 699.0)),
        Rect::from_min_max(Pos2::new(880.0, 680.0), Pos2::new(899.0, 699.0)),
    ] {
        let p = compute_text_pill_pos(vp, scr, sel_r, pill).unwrap();
        assert!(p.x >= vp.min.x + 8.0 && p.x + pill.x <= vp.max.x - 8.0 + 0.5);
        assert!(p.y >= vp.min.y + 8.0 && p.y + pill.y <= vp.max.y - 8.0 + 0.5);
    }
    // Dar viewport (240px) paniksiz ekran içi kıstırma
    let narrow_vp = Rect::from_min_max(Pos2::new(10.0, 40.0), Pos2::new(250.0, 400.0));
    let narrow_scr = Rect::from_min_max(Pos2::ZERO, Pos2::new(360.0, 500.0));
    let np = compute_text_pill_pos(
        narrow_vp,
        narrow_scr,
        Rect::from_min_max(Pos2::new(20.0, 50.0), Pos2::new(120.0, 70.0)),
        pill,
    )
    .unwrap();
    assert!(np.x >= 8.0 && np.x + pill.x <= narrow_scr.max.x - 8.0 + 0.5);

    // ─── 4) Quick Wheel Bozuk settings.json Sanitizasyonu & Dosya Çakışma Koruması ───
    let broken_settings = PressSettings::from_json_str("{bozuk json!!!");
    assert_eq!(broken_settings.quick_wheel_jpeg_quality, 90);
    assert_eq!(broken_settings.quick_wheel_compress_preset, 1);
    assert_eq!(broken_settings.quick_wheel_subfolder_name, "AnvilPress_Cikti");

    let hostile_settings = PressSettings::from_json_str(
        r#"{"quick_wheel_jpeg_quality":0,"quick_wheel_compress_preset":99,"quick_wheel_subfolder_name":"../../CON.dir"}"#,
    );
    assert_eq!(hostile_settings.quick_wheel_jpeg_quality, 90);
    assert_eq!(hostile_settings.quick_wheel_compress_preset, 1);
    assert_eq!(hostile_settings.quick_wheel_subfolder_name, "AnvilPress_Cikti");
    assert_eq!(sanitize_subfolder_name("rapor . ."), "rapor");
    assert_eq!(sanitize_subfolder_name("COM0"), "AnvilPress_Cikti");
    assert_eq!(sanitize_subfolder_name("LPT0.out"), "AnvilPress_Cikti");
    assert_eq!(sanitize_subfolder_name("...   ..."), "AnvilPress_Cikti");

    let dir = std::env::temp_dir().join(format!("anvilpress_r9_conv_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pdf1 = dir.join("rapor.pdf");
    let pdf2 = dir.join("ek.pdf");
    std::fs::write(&pdf1, &base_pdf).unwrap();
    std::fs::write(&pdf2, &base_pdf).unwrap();
    let sub_dir = dir.join("GuvenliCikti");
    std::fs::create_dir_all(&sub_dir).unwrap();
    let existing = sub_dir.join("rapor.txt");
    std::fs::write(&existing, b"MEVCUT_KULLANICI_VERISI").unwrap();
    let opts = QuickConvertOptions {
        jpeg_quality: 85,
        compress_preset: CompressionPreset::Medium,
        output_subfolder: Some("GuvenliCikti".to_string()),
    };
    let out1 = execute_quick_convert_with_options(&pdf1, QuickTargetKind::PdfToTxt, &opts).unwrap();
    assert_ne!(out1, existing, "Mevcut kullanıcı dosyasının üzerine yazılmamalı!");
    assert_eq!(std::fs::read(&existing).unwrap(), b"MEVCUT_KULLANICI_VERISI");
    let batch = execute_batch_quick_convert_with_options(
        &[pdf1.clone(), pdf2.clone()],
        QuickTargetKind::BatchPdfsToTxt,
        &opts,
    )
    .unwrap();
    assert_eq!(batch.outputs.len(), 2);
    assert_eq!(batch.failed_count, 0);
    let _ = std::fs::remove_dir_all(&dir);

    // ─── 5) KVKK TC Kimlik Checksum & TR IBAN Mod-97 & 90° Döndürülmüş Sayfa & Sıfır Onay ───
    assert!(is_valid_tc_kimlik(&"10000000146".chars().collect::<Vec<_>>()));
    assert!(is_valid_tc_kimlik(&"12345678950".chars().collect::<Vec<_>>()));
    assert!(!is_valid_tc_kimlik(&"12345678901".chars().collect::<Vec<_>>()));
    assert!(!is_valid_tc_kimlik(&"00000000146".chars().collect::<Vec<_>>()));
    assert!(is_valid_tr_iban(&"TR330006100519786457841326".chars().collect::<Vec<_>>()));
    assert!(is_valid_tr_iban(&"TR33 0006 1005 1978 6457 8413 26".chars().collect::<Vec<_>>()));
    assert!(!is_valid_tr_iban(&"TR000006100519786457841326".chars().collect::<Vec<_>>()));

    let kvkk_text = concat!(
        "FaturaNo: 12345678901\n",
        "SahteIBAN: TR000006100519786457841326\n",
        "GercekTC: 10000000146\n",
        "GercekIBAN: TR330006100519786457841326"
    );
    let kvkk_pdf = create_sample_pdf(&[kvkk_text]).unwrap();
    let mut kvkk_ws = PdfWorkspace::default();
    kvkk_ws.open_bytes(kvkk_pdf, None).unwrap();
    kvkk_ws.rotate_pages(&[0], 90).unwrap();
    let rot_kvkk_bytes = kvkk_ws.bytes.as_ref().unwrap().as_slice().to_vec();

    let mut preview = scan_redaction_preview_matches(&rot_kvkk_bytes, true, true, false, false, &[]).unwrap();
    assert_eq!(
        preview.iter().filter(|m| m.kind == SensitiveMatchKind::TcKimlik).count(),
        1,
        "Yalnızca geçerli TC Kimlik algılanmalı, sahte 12345678901 reddedilmeli"
    );
    assert_eq!(
        preview.iter().filter(|m| m.kind == SensitiveMatchKind::Iban).count(),
        1,
        "Yalnızca geçerli mod-97 TR IBAN algılanmalı, sahte TR00... reddedilmeli"
    );

    // Tüm onaylar kaldırıldığında belgeye dokunulmamalı
    for m in &mut preview {
        m.approved = false;
    }
    let (untouched, rep0, audit0) =
        apply_true_redaction_selected_matches(&rot_kvkk_bytes, &[], &preview, false, "test.pdf")
            .unwrap();
    assert_eq!(rep0.pages_modified, 0);
    assert_eq!(audit0.total_approved, 0);
    assert_eq!(audit0.total_excluded, 2);
    assert_eq!(untouched, rot_kvkk_bytes);

    // Onaylayıp 90° sayfada uygula + rapor ham veri sızdırmasın + sahte fatura no korunsun
    for m in &mut preview {
        m.approved = true;
    }
    let (redacted_rot, rep1, audit1) =
        apply_true_redaction_selected_matches(&rot_kvkk_bytes, &[], &preview, true, "rot90.pdf")
            .unwrap();
    assert_eq!(rep1.pages_modified, 1);
    let after_rot = extract_all_pages_text_from_slice(&redacted_rot, 1).unwrap();
    assert!(!after_rot[0].contains("10000000146"));
    assert!(!after_rot[0].contains("TR330006100519786457841326"));
    assert!(after_rot[0].contains("12345678901"), "Sahte 11 haneli fatura no korunmalı");
    assert!(after_rot[0].contains("TR000006100519786457841326"), "Geçersiz IBAN korunmalı");
    let txt_rep = build_kvkk_audit_report_txt(&audit1);
    let json_rep = build_kvkk_audit_report_json(&audit1).unwrap();
    assert!(!txt_rep.contains("10000000146") && !txt_rep.contains("TR330006100519786457841326"));
    assert!(!json_rep.contains("10000000146") && !json_rep.contains("TR330006100519786457841326"));
}

/// Round-10 (v1.11.2) — Deep Stability & Polish Audit Regresyon Testi:
/// 1) PDF 1.5+ sıkıştırılmış nesne akışı (`ObjStm` / `save_modern`) yükleme, merge, 2-PDF split (ZIP yok),
///    extract, rotate, crop ve compress kararlılığı
/// 2) AcroForm Türkçe `ĞğİıŞş` doldurma + bellek içi uygulama (`apply_filled_form_in_memory`) + Undo/Redo + flatten
/// 3) 90°/270° döndürülmüş sayfalarda imza/kaşe görsel en-boy oranı korunumu (`compute_stamp_norm_rect_for_page`)
/// 4) Türkçe büyük/küçük harf araması (`İ/i`, `I/ı`) + Temiz açılış/kaydırma/yakınlaştırma kirli bayrak üretmemesi
///    ve gerçek düzenlemelerin `dirty = true` + geri alınca temizlenme doğruluğu
/// 5) Çoklu sayfa + boş sayfa + 16 sütunlu geniş XLSX→PDF, DOCX tablo satır bütünlüğü, 0-bayt/bozuk dosya çökme koruması,
///    sürükle-bırak tekilleştirme & 0-bayt PDF reddi
#[test]
fn test_round10_deep_stability_and_polish_regression() {
    use crate::converter::{
        execute_quick_convert_with_options, export_pdf_bytes_to_docx, extract_text_from_docx,
        read_xlsx_sheets, QuickConvertOptions, QuickTargetKind,
    };
    use crate::pdf_engine::{
        compute_stamp_norm_rect_for_page, embed_signature_or_stamp_in_slice,
        extract_all_pages_text_from_slice, extract_form_fields_from_slice,
        extract_pages_from_slice_with_options, fill_form_in_slice,
        inspect_page_images_from_slice, search_text_in_bytes_with_options,
        split_pdf_at_page_to_files, CompressionPreset, SearchOptions, StampPlacement,
    };
    use lopdf::{dictionary, Document, Object, Stream};
    use std::io::Write;

    let tmp_dir = std::env::temp_dir().join(format!("anvilpress_r10_audit_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();

    // ─── 1) PDF 1.5+ Compressed Object Stream (ObjStm / save_modern) tam boru hattı ───
    let base_v14 = create_sample_pdf(&[
        "ObjStm Sayfa Bir: İstanbul ve IŞIK",
        "ObjStm Sayfa Iki: Şişli Çağrı",
        "ObjStm Sayfa Uc: Örnek Belge",
    ])
    .unwrap();
    let mut modern_doc = Document::load_mem(&base_v14).unwrap();
    let mut modern_bytes = Vec::new();
    modern_doc.save_modern(&mut modern_bytes).unwrap();
    assert!(
        modern_bytes.windows(7).any(|w| w == b"/ObjStm")
            || modern_bytes.windows(5).any(|w| w == b"/XRef"),
        "save_modern PDF 1.5+ ObjStm/XRef akışı üretmeli"
    );

    // ObjStm içeren PDF yüklenip bölünebilmeli (2 ayrı PDF, ZIP yok), çıkarılabilmeli, birleştirilebilmeli
    let p1 = tmp_dir.join("split_part1.pdf");
    let p2 = tmp_dir.join("split_part2.pdf");
    let (c1, c2) = split_pdf_at_page_to_files(&modern_bytes, 2, &p1, &p2).unwrap();
    assert_eq!((c1, c2), (1, 2));
    assert!(p1.is_file() && p2.is_file());
    let p1_bytes = std::fs::read(&p1).unwrap();
    let p2_bytes = std::fs::read(&p2).unwrap();
    assert!(p1_bytes.starts_with(b"%PDF-") && p2_bytes.starts_with(b"%PDF-"));

    let mut merge_ws = PdfWorkspace::default();
    merge_ws.open_bytes(p1_bytes, None).unwrap();
    let added = merge_ws.merge_pdf_byte_list(&[p2_bytes], None).unwrap();
    assert_eq!(added, 2);
    assert_eq!(merge_ws.page_count(), 3);
    assert!(merge_ws.dirty, "Birleştirme belgeyi kirli işaretlemeli");
    merge_ws.rotate_pages(&[0], 90).unwrap();
    merge_ws.crop_page(1, [0.05, 0.05, 0.95, 0.95]).unwrap();
    let extracted = extract_pages_from_slice_with_options(
        merge_ws.bytes.as_ref().unwrap(),
        &[0, 2],
        false,
    )
    .unwrap();
    let ext_texts = extract_all_pages_text_from_slice(&extracted, 2).unwrap();
    assert!(ext_texts[0].contains("ObjStm Sayfa Bir"));
    assert!(ext_texts[1].contains("ObjStm Sayfa Uc"));

    // ─── 2) AcroForm Türkçe ĞğİıŞş bellek içi uygulama + dirty + Undo/Redo + flatten ───
    let mut form_doc = Document::with_version("1.4");
    let pages_id = form_doc.new_object_id();
    let page_id = form_doc.new_object_id();
    let content_id = form_doc.add_object(Stream::new(dictionary! {}, Vec::new()));
    let field_id = form_doc.add_object(dictionary! {
        "Type" => "Annot",
        "Subtype" => "Widget",
        "FT" => "Tx",
        "T" => Object::string_literal("AdSoyad"),
        "Rect" => vec![50.into(), 700.into(), 300.into(), 730.into()],
        "P" => Object::Reference(page_id),
        "V" => Object::string_literal(""),
    });
    form_doc.objects.insert(
        page_id,
        Object::Dictionary(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            "Contents" => content_id,
            "Resources" => dictionary! {},
            "Annots" => vec![Object::Reference(field_id)],
        }),
    );
    form_doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => 1,
        }),
    );
    let acro_id = form_doc.add_object(dictionary! {
        "Fields" => vec![Object::Reference(field_id)],
    });
    let cat_id = form_doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
        "AcroForm" => acro_id,
    });
    form_doc.trailer.set("Root", cat_id);
    let mut form_pdf_bytes = Vec::new();
    form_doc.save_to(&mut form_pdf_bytes).unwrap();

    let ctx = egui::Context::default();
    let mut app = AnvilPressApp::new(&ctx, None);
    app.ws.open_bytes(form_pdf_bytes.clone(), None).unwrap();
    assert!(!app.ws.dirty, "Temiz açılış dirty=false olmalı");

    // Temiz belgede kaydırma + yakınlaştırma + kapatma isteği kirli uyarı penceresini AÇMAMALI!
    run_frame(&mut app, &ctx, Vec2::new(1280.0, 800.0), vec![]);
    let wheel_input = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
        modifiers: egui::Modifiers::CTRL,
        events: vec![egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: Vec2::new(0.0, 1.0),
            modifiers: egui::Modifiers::CTRL,
        }],
        ..Default::default()
    };
    let _ = ctx.run(wheel_input, |c| app.render_frame(c));
    assert!(!app.ws.dirty, "Yakınlaştırma belgeyi kirli işaretlememeli");
    assert!(!app.confirm_close_open);

    // AcroForm Türkçe değerlerle bellek içi uygulama -> dirty=true -> Undo -> dirty=false!
    let mut fields = extract_form_fields_from_slice(&form_pdf_bytes).unwrap();
    assert_eq!(fields.len(), 1);
    fields[0].value = "Çağrı Şahin Ğüİı".to_string();
    app.form_fill_state.fields = fields.clone();
    app.apply_filled_form_in_memory(false).unwrap();
    assert!(app.ws.dirty, "Bellek içi form uygulaması belgeyi kirli işaretlemeli");
    let reloaded_fields = extract_form_fields_from_slice(app.ws.bytes.as_ref().unwrap()).unwrap();
    assert_eq!(reloaded_fields[0].value, "Çağrı Şahin Ğüİı");
    app.perform_undo().unwrap();
    assert!(!app.ws.dirty, "Başlangıca geri alınınca dirty=false olmalı");
    app.perform_redo().unwrap();
    assert!(app.ws.dirty);

    // Düzleştirilmiş (flatten) formda Türkçe metin doğrudan sayfa akışına yazılmalı ve widget silinmeli
    let flat_bytes = fill_form_in_slice(&form_pdf_bytes, &fields, true).unwrap();
    assert!(extract_form_fields_from_slice(&flat_bytes).unwrap().is_empty());
    let flat_txt = extract_all_pages_text_from_slice(&flat_bytes, 1).unwrap();
    assert!(
        flat_txt[0].contains("Şahin") || flat_txt[0].contains("Sahin"),
        "Düzleştirilen Türkçe form değeri sayfada yer almalı: {}",
        flat_txt[0]
    );

    // ─── 3) 90°/270° Döndürülmüş Sayfada İmza/Kaşe En-Boy Oranı Korunumu ───
    let portrait_r = compute_stamp_norm_rect_for_page(
        StampPlacement::BottomRight,
        0.24,
        2.0,
        595.0 / 842.0,
    );
    let landscape_r = compute_stamp_norm_rect_for_page(
        StampPlacement::BottomRight,
        0.24,
        2.0,
        842.0 / 595.0,
    );
    // Yatay (90°/270°) sayfada normalize yükseklik, dikey sayfaya göre ~2x daha büyük olmalı ki görsel ezilmesin!
    assert!(
        (landscape_r[3] - landscape_r[1]) > (portrait_r[3] - portrait_r[1]) * 1.6,
        "90°/270° döndürülmüş sayfada imza dikey oranı korunmalı"
    );
    let mut stamp_img = image::RgbaImage::new(120, 60);
    for px in stamp_img.pixels_mut() {
        *px = image::Rgba([30, 64, 175, 255]);
    }
    let mut png_buf = Vec::new();
    {
        use image::ImageEncoder;
        let enc = image::codecs::png::PngEncoder::new(&mut png_buf);
        enc.write_image(&stamp_img, 120, 60, image::ColorType::Rgba8.into())
            .unwrap();
    }
    let mut rot_ws = PdfWorkspace::default();
    rot_ws.open_bytes(create_sample_pdf(&["Dondurulmus Imza"]).unwrap(), None).unwrap();
    rot_ws.rotate_pages(&[0], 90).unwrap();
    let stamped_rot = embed_signature_or_stamp_in_slice(
        rot_ws.bytes.as_ref().unwrap(),
        0,
        &png_buf,
        StampPlacement::BottomRight,
        0.22,
        Some("İmzalandı: Çağrı"),
    )
    .unwrap();
    let imgs_rot = inspect_page_images_from_slice(&stamped_rot, 0).unwrap();
    assert!(!imgs_rot.is_empty(), "90° döndürülmüş sayfaya gömülen imza algılanmalı");

    // ─── 4) Türkçe Büyük/Küçük Harf Araması (İ/i ve I/ı — gerçek Türkçe CP1254 PDF üzerinden) ───
    let tr_pdf_path = tmp_dir.join("turkce_arama.pdf");
    crate::converter::export_plain_text_to_pdf(
        "İSTANBUL ve IŞIK ile istanbul ışık",
        "Türkçe Arama",
        &tr_pdf_path,
    )
    .unwrap();
    let tr_pdf = std::fs::read(&tr_pdf_path).unwrap();
    let exact_i = search_text_in_bytes_with_options(
        &tr_pdf,
        1,
        "istanbul",
        SearchOptions {
            turkish_exact: true,
            whole_word: true,
        },
    );
    assert_eq!(exact_i.total_occurrences, 2, "İSTANBUL ve istanbul eşleşmeli");
    let exact_dotless = search_text_in_bytes_with_options(
        &tr_pdf,
        1,
        "ışık",
        SearchOptions {
            turkish_exact: true,
            whole_word: true,
        },
    );
    assert_eq!(exact_dotless.total_occurrences, 2, "IŞIK ve ışık eşleşmeli");
    let exact_mismatch = search_text_in_bytes_with_options(
        &tr_pdf,
        1,
        "isik",
        SearchOptions {
            turkish_exact: true,
            whole_word: true,
        },
    );
    assert_eq!(exact_mismatch.total_occurrences, 0, "Tam Türkçe modda 'isik' != 'IŞIK'");
    let folded_match = search_text_in_bytes_with_options(
        &tr_pdf,
        1,
        "isik",
        SearchOptions {
            turkish_exact: false,
            whole_word: true,
        },
    );
    assert_eq!(folded_match.total_occurrences, 2, "Katlamalı modda 'isik' 2 eşleşme bulmalı");

    // ─── 5) DOCX Tablo Satır Bütünlüğü, Çoklu+Geniş+Boş XLSX→PDF, 0-Bayt/Bozuk Dosya & Sürükle-Bırak ───
    let docx_path = tmp_dir.join("tablo_turkce.docx");
    {
        let f = std::fs::File::create(&docx_path).unwrap();
        let mut zip = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default();
        zip.start_file("word/document.xml", opts).unwrap();
        zip.write_all(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:r><w:t>Başlık: Şişli Raporu</w:t></w:r></w:p>
    <w:tbl>
      <w:tr>
        <w:tc><w:p><w:r><w:t>Ad</w:t></w:r></w:p></w:tc>
        <w:tc><w:p><w:r><w:t>Şehir</w:t></w:r></w:p></w:tc>
        <w:tc><w:r><w:t>Tutar</w:t></w:r></w:tc>
      </w:tr>
      <w:tr>
        <w:tc><w:p><w:r><w:t>Çağrı</w:t></w:r></w:p></w:tc>
        <w:tc><w:p><w:r><w:t>İstanbul</w:t></w:r></w:p></w:tc>
        <w:tc><w:p><w:r><w:t>1.250 TL</w:t></w:r></w:p></w:tc>
      </w:tr>
    </w:tbl>
  </w:body>
</w:document>"#
                .as_bytes(),
        )
        .unwrap();
        zip.finish().unwrap();
    }
    let docx_txt = extract_text_from_docx(&docx_path).unwrap();
    assert!(
        docx_txt.contains("Çağrı | İstanbul | 1.250 TL"),
        "DOCX tablo hücreleri tek satırda ' | ' ile birleştirilmeli, gelen: {:?}",
        docx_txt
    );
    let docx_pdf = execute_quick_convert_with_options(
        &docx_path,
        QuickTargetKind::DocxToPdf,
        &QuickConvertOptions::default(),
    )
    .unwrap();
    assert!(docx_pdf.is_file());

    // Çoklu sayfa + boş sayfa + 16 sütunlu geniş XLSX -> PDF
    let xlsx_path = tmp_dir.join("coklu_genis.xlsx");
    {
        let f = std::fs::File::create(&xlsx_path).unwrap();
        let mut zip = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default();
        zip.start_file("xl/workbook.xml", opts).unwrap();
        zip.write_all(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
    <sheet name="GenişTablo" sheetId="1" r:id="rId1"/>
    <sheet name="BoşSayfa" sheetId="2" r:id="rId2"/>
  </sheets>
</workbook>"#
                .as_bytes(),
        )
        .unwrap();
        zip.start_file("xl/_rels/workbook.xml.rels", opts).unwrap();
        zip.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/>
</Relationships>"#,
        )
        .unwrap();
        zip.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
        let mut row1 = String::from("<row r=\"1\">");
        for i in 0..16 {
            let col = (b'A' + i as u8) as char;
            row1.push_str(&format!("<c r=\"{}1\" t=\"inlineStr\"><is><t>Sütun{}</t></is></c>", col, i + 1));
        }
        row1.push_str("</row>");
        zip.write_all(
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?><worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\"><sheetData>{}</sheetData></worksheet>",
                row1
            )
            .as_bytes(),
        )
        .unwrap();
        zip.start_file("xl/worksheets/sheet2.xml", opts).unwrap();
        zip.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData/></worksheet>"#,
        )
        .unwrap();
        zip.finish().unwrap();
    }
    let sheets = read_xlsx_sheets(&xlsx_path).unwrap();
    assert_eq!(sheets.len(), 2);
    let xlsx_pdf = execute_quick_convert_with_options(
        &xlsx_path,
        QuickTargetKind::XlsxToPdf,
        &QuickConvertOptions::default(),
    )
    .unwrap();
    let xlsx_pdf_bytes = std::fs::read(&xlsx_pdf).unwrap();
    let mut xlsx_ws = PdfWorkspace::default();
    xlsx_ws.open_bytes(xlsx_pdf_bytes, None).unwrap();
    assert_eq!(xlsx_ws.page_count(), 2, "2 XLSX sayfası 2 geçerli PDF sayfası üretmeli");

    // 0-bayt ve bozuk giriş dosyalarında paniksiz hata güvenliği
    let zero_pdf = tmp_dir.join("empty.pdf");
    let zero_docx = tmp_dir.join("empty.docx");
    let zero_xlsx = tmp_dir.join("empty.xlsx");
    let corrupt_png = tmp_dir.join("bad.png");
    std::fs::write(&zero_pdf, b"").unwrap();
    std::fs::write(&zero_docx, b"").unwrap();
    std::fs::write(&zero_xlsx, b"").unwrap();
    std::fs::write(&corrupt_png, b"NOT_A_PNG").unwrap();
    assert!(export_pdf_bytes_to_docx(&[], 1, &tmp_dir.join("out.docx")).is_err());
    assert!(extract_text_from_docx(&zero_docx).is_err());
    assert!(read_xlsx_sheets(&zero_xlsx).is_err());
    assert!(execute_quick_convert_with_options(
        &corrupt_png,
        QuickTargetKind::ImageToPdf,
        &QuickConvertOptions::default()
    )
    .is_err());
    assert!(execute_quick_convert_with_options(
        &zero_pdf,
        QuickTargetKind::PdfToTxt,
        &QuickConvertOptions {
            compress_preset: CompressionPreset::Medium,
            ..Default::default()
        }
    )
    .is_err());

    // Sürükle-bırak: yinelemeli yolları tekilleştirmeli, 0-bayt PDF ve klasörleri reddetmeli
    let valid_drop_pdf = tmp_dir.join("valid_drop.pdf");
    std::fs::write(&valid_drop_pdf, &base_v14).unwrap();
    app.pending_drop_prompt = None;
    app.handle_dropped_paths(vec![
        valid_drop_pdf.clone(),
        valid_drop_pdf.clone(),
        zero_pdf.clone(),
        tmp_dir.clone(),
    ]);
    let prompt_list = app
        .pending_drop_prompt
        .as_ref()
        .expect("Açık belge varken geçerli PDF drop prompt açmalı");
    assert_eq!(
        prompt_list.len(),
        1,
        "Tekrarlanan geçerli PDF tekilleştirilmeli, 0-bayt PDF ve klasör elenmeli"
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn test_round11_fix_wave_p0_and_p1_regression() {
    use crate::converter::{
        execute_quick_convert_with_options, export_pdf_bytes_to_images_zip_with_quality,
        export_plain_text_to_pdf, extract_text_from_docx, read_xlsx_sheets, QuickConvertOptions,
        QuickTargetKind,
    };
    use crate::pdf_engine::{
        encrypt_pdf_bytes, extract_all_page_notes_from_slice, extract_single_page_text_from_slice,
        inspect_pdf_encryption_from_slice, parse_pdf_metadata_with_password_and_info,
        PdfEncryptionAlg, PdfSecurityConfig,
    };
    use crate::settings::PressSettings;
    use crate::updater;
    use std::io::Write;
    use std::sync::Arc;

    let tmp_dir = std::env::temp_dir().join(format!("anvilpress_r11_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();

    // 1. [P0-1] Şifreli PDF açılınca orijinal şifreleme bilgisi korunmalı ve Ctrl+S düz metin üzerine yazmamalı!
    let base_pdf = create_sample_pdf(&["Gizli Sozlesme Sayfa 1", "Sayfa 2"]).unwrap();
    let enc_cfg = PdfSecurityConfig {
        user_password: "Gizli2026".to_string(),
        owner_password: "Sahip2026".to_string(),
        algorithm: PdfEncryptionAlg::Aes256,
        allow_print: true,
        allow_copy: false,
        allow_modify: false,
        allow_annotate: false,
    };
    let enc_bytes = encrypt_pdf_bytes(&base_pdf, &enc_cfg).expect("AES-256 şifreleme başarılı olmalı");
    let enc_path = tmp_dir.join("gizli_sozlesme.pdf");
    std::fs::write(&enc_path, &enc_bytes).unwrap();

    let (dec_arc, dec_sizes, enc_info) =
        parse_pdf_metadata_with_password_and_info(enc_bytes.clone(), Some("Gizli2026"))
            .expect("Doğru şifre ile açılmalı");
    let enc_meta = enc_info
        .as_ref()
        .expect("Şifreli PDF'den orijinal PdfEncryptionInfo korunmalı");
    assert!(enc_meta.is_encrypted);
    assert!(
        enc_meta.algorithm_label.contains("AES-256"),
        "Algoritma AES-256 olarak görünmeli: {}",
        enc_meta.algorithm_label
    );

    let ctx = egui::Context::default();
    let mut app = AnvilPressApp::new(&ctx, None);
    app.ws
        .set_loaded_document_with_encryption(dec_arc, dec_sizes, Some(enc_path.clone()), enc_info);
    assert!(app.ws.is_source_encrypted());
    app.open_security_modal();
    let modal_enc = app
        .security_modal
        .info
        .as_ref()
        .expect("Güvenlik penceresinde şifreleme bilgisi dolu olmalı");
    assert!(
        modal_enc.is_encrypted && modal_enc.algorithm_label.contains("AES-256"),
        "Güvenlik penceresi şifreli belgeyi 'Şifresiz' göstermemeli!"
    );

    // Sahip şifreli (kullanıcı şifresiz) kısıtlı PDF de şifreli olarak tanınmalı
    let owner_only_cfg = PdfSecurityConfig {
        user_password: String::new(),
        owner_password: "SahipOnly2026".to_string(),
        algorithm: PdfEncryptionAlg::Aes128,
        allow_print: true,
        allow_copy: false,
        allow_modify: false,
        allow_annotate: false,
    };
    let owner_only_bytes = encrypt_pdf_bytes(&base_pdf, &owner_only_cfg).unwrap();
    let (_, _, owner_enc_info) =
        parse_pdf_metadata_with_password_and_info(owner_only_bytes, None).unwrap();
    assert!(
        owner_enc_info.as_ref().is_some_and(|i| i.is_encrypted),
        "Sadece sahip şifreli PDF'nin şifreleme bilgisi de korunmalı!"
    );

    // Belgeyi düzenle ve Ctrl+S (save_pdf_smart) çağır: şifreli dosya düz metinle ezilmemeli!
    app.security_modal.open = false;
    app.ws.rotate_pages(&[0], 90).unwrap();
    app.save_pdf_smart();
    assert!(
        app.security_modal.open,
        "Şifreli kaynakta Ctrl+S güvenlik penceresini açmalı!"
    );
    assert!(
        app.security_modal.error.is_some(),
        "Kullanıcıya şifreli kaydetme uyarısı gösterilmeli!"
    );
    let disk_after_save = std::fs::read(&enc_path).unwrap();
    assert!(
        inspect_pdf_encryption_from_slice(&disk_after_save).is_encrypted,
        "P0-1 GÜVENLİK: Şifreli PDF disk üzerinde asla düz metinle ezilmemeli!"
    );

    // 2. [P0-2] UI thread `list_page_notes_cached` senkron parse yapmamalı; tek geçişli arka plan önbelleği çalışmalı
    let mut note_ws = PdfWorkspace::default();
    let three_pg = create_sample_pdf(&["S1", "S2", "S3"]).unwrap();
    note_ws.open_bytes(three_pg, None).unwrap();
    note_ws.add_sticky_note(0, [0.2, 0.3], "Not Sayfa 1").unwrap();
    note_ws.add_sticky_note(2, [0.4, 0.5], "Not Sayfa 3").unwrap();
    // Yeni eklenen not hemen önbellekte olmalı
    assert_eq!(note_ws.list_page_notes_cached(0).len(), 1);
    assert_eq!(note_ws.list_page_notes_cached(2).len(), 1);
    // Soğuk yükleme sonrası UI önbelleği senkron lopdf parse YAPMAMALI
    let note_pdf_bytes = note_ws.bytes.as_ref().unwrap().as_slice().to_vec();
    let (arc_notes, sizes_notes, _) =
        parse_pdf_metadata_with_password_and_info(note_pdf_bytes.clone(), None).unwrap();
    let mut cold_ws = PdfWorkspace::default();
    cold_ws.set_loaded_document(arc_notes, sizes_notes, None);
    assert!(!cold_ws.has_notes_cache_for_current_rev());
    assert!(
        cold_ws.list_page_notes_cached(0).is_empty(),
        "Soğuk önbellekte list_page_notes_cached UI thread'de senkron parse yapmamalı!"
    );
    let extracted_map = extract_all_page_notes_from_slice(&note_pdf_bytes);
    cold_ws.set_all_page_notes_cache(cold_ws.revision, extracted_map);
    assert!(cold_ws.has_notes_cache_for_current_rev());
    assert_eq!(cold_ws.list_page_notes_cached(0).len(), 1);
    assert_eq!(cold_ws.list_page_notes_cached(2).len(), 1);

    // 3. [P1 #150] KVKK hedefli span karartma (aynı Tj içinde Hariç Tutulan korunmalı) + Undo denetim temizliği + bayat önizleme geçersizleştirme
    let kvkk_pdf = tmp_dir.join("kvkk_tek_satir.pdf");
    export_plain_text_to_pdf(
        "Ad: Ali Yilmaz | TC: 10000000146 | IBAN: TR330006100519786457841326",
        "KVKK Test",
        &kvkk_pdf,
    )
    .unwrap();
    let kvkk_bytes = std::fs::read(&kvkk_pdf).unwrap();
    let mut kvkk_app = AnvilPressApp::new(&ctx, None);
    kvkk_app.ws.open_bytes(kvkk_bytes.clone(), None).unwrap();
    kvkk_app.redaction_state.redact_tc = true;
    kvkk_app.redaction_state.redact_iban = true;
    kvkk_app.redaction_state.redact_email = false;
    kvkk_app.redaction_state.redact_phone = false;
    kvkk_app.scan_redaction_preview_now().unwrap();
    assert!(
        kvkk_app.redaction_state.preview_matches.len() >= 2,
        "TC ve IBAN eşleşmeleri bulunmalı: {:?}",
        kvkk_app.redaction_state.preview_matches
    );
    // IBAN'ı Hariç Tut (approved = false), TC onaylı kalsın
    for m in &mut kvkk_app.redaction_state.preview_matches {
        if m.kind == crate::pdf_engine::SensitiveMatchKind::Iban {
            m.approved = false;
        }
    }
    assert!(kvkk_app.apply_true_redaction_in_memory().is_ok());
    let after_targeted =
        extract_single_page_text_from_slice(kvkk_app.ws.bytes.as_ref().unwrap().as_slice(), 0)
            .unwrap();
    assert!(
        !after_targeted.contains("10000000146"),
        "Onaylı TC kalıcı olarak silinmeli: {}",
        after_targeted
    );
    assert!(
        after_targeted.contains("Ali") && after_targeted.contains("TR330006100519786457841326"),
        "Aynı satırdaki masum metin ve Hariç Tutulan IBAN korunmalı: {}",
        after_targeted
    );
    assert!(kvkk_app.redaction_state.last_audit_report.is_some());
    // Geri Al sonrası eski KVKK denetim raporu temizlenmeli
    kvkk_app.perform_undo().unwrap();
    assert!(
        kvkk_app.redaction_state.last_audit_report.is_none(),
        "Geri Al sonrası eski KVKK denetim raporu silinmeli!"
    );

    // Bayat önizleme testi: sadece TC ile tara, sonra IBAN'ı açıp tekrar taramadan uygula -> İKİSİ DE karartılmalı!
    kvkk_app.redaction_state.redact_tc = true;
    kvkk_app.redaction_state.redact_iban = false;
    kvkk_app.scan_redaction_preview_now().unwrap();
    kvkk_app.redaction_state.redact_iban = true;
    assert!(kvkk_app.apply_true_redaction_in_memory().is_ok());
    let after_rescan =
        extract_single_page_text_from_slice(kvkk_app.ws.bytes.as_ref().unwrap().as_slice(), 0)
            .unwrap();
    assert!(
        !after_rescan.contains("10000000146") && !after_rescan.contains("TR330006100519786457841326"),
        "Filtre değişince bayat önizleme otomatik yeniden taranmalı ve her iki PII silinmeli: {}",
        after_rescan
    );

    // 4. [P1 #157] CSV->XLSX Türkçe binlik ayraç, XLSX styles.xml (tarih/yüzde/float), JSON yinelenen başlık, DOCX tab, HTML entity, ₺ & NFD, bozuk ZIP temizliği
    let tr_csv = tmp_dir.join("turkce_fatura.csv");
    std::fs::write(&tr_csv, "Ad;Tutar;Ondalik;Kod;Surum\nAli;1.250;1.250,50;12E4;3.10\n").unwrap();
    let tr_xlsx = execute_quick_convert_with_options(
        &tr_csv,
        QuickTargetKind::CsvToXlsx,
        &QuickConvertOptions::default(),
    )
    .unwrap();
    let tr_sheets = read_xlsx_sheets(&tr_xlsx).unwrap();
    assert_eq!(tr_sheets[0].1[1][1], "1250", "TR ; CSV'de 1.250 -> 1250 olmalı");
    assert_eq!(tr_sheets[0].1[1][2], "1250.5", "TR ; CSV'de 1.250,50 -> 1250.5 olmalı");
    assert_eq!(tr_sheets[0].1[1][3], "12E4", "Bilimsel kod 12E4 metin olarak korunmalı");
    assert_eq!(tr_sheets[0].1[1][4], "3.10", "Sürüm numarası 3.10 metin olarak korunmalı");

    // XLSX xl/styles.xml tarih + yüzde + float temizliği + yinelenen JSON başlıkları
    let styled_xlsx = tmp_dir.join("styled_report.xlsx");
    {
        let f = std::fs::File::create(&styled_xlsx).unwrap();
        let mut zip = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default();
        zip.start_file("xl/workbook.xml", opts).unwrap();
        zip.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets><sheet name="Rapor" sheetId="1" r:id="rId1"/></sheets>
</workbook>"#,
        )
        .unwrap();
        zip.start_file("xl/_rels/workbook.xml.rels", opts).unwrap();
        zip.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
</Relationships>"#,
        )
        .unwrap();
        zip.start_file("xl/styles.xml", opts).unwrap();
        zip.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <cellXfs count="4">
    <xf numFmtId="0"/>
    <xf numFmtId="14"/>
    <xf numFmtId="9"/>
    <xf numFmtId="0"/>
  </cellXfs>
</styleSheet>"#,
        )
        .unwrap();
        zip.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
        zip.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1">
      <c r="A1" t="inlineStr"><is><t>Tarih</t></is></c>
      <c r="B1" t="inlineStr"><is><t>Tutar</t></is></c>
      <c r="C1" t="inlineStr"><is><t>Tutar</t></is></c>
    </row>
    <row r="2">
      <c r="A2" s="1"><v>45292</v></c>
      <c r="B2" s="2"><v>0.15</v></c>
      <c r="C2" s="3"><v>0.30000000000000004</v></c>
    </row>
  </sheetData>
</worksheet>"#,
        )
        .unwrap();
        zip.finish().unwrap();
    }
    let styled_sheets = read_xlsx_sheets(&styled_xlsx).unwrap();
    assert_eq!(styled_sheets[0].1[1][0], "01.01.2024", "Excel seri tarihi 45292 -> 01.01.2024");
    assert_eq!(styled_sheets[0].1[1][1], "%15", "Excel yüzde biçimi 0.15 -> %15");
    assert_eq!(styled_sheets[0].1[1][2], "0.3", "Float küsürat artefaktı temizlenmeli");

    let json_out = execute_quick_convert_with_options(
        &styled_xlsx,
        QuickTargetKind::XlsxToJson,
        &QuickConvertOptions::default(),
    )
    .unwrap();
    let json_txt = std::fs::read_to_string(&json_out).unwrap();
    assert!(
        json_txt.contains("\"Tutar\"") && json_txt.contains("\"Tutar_2\""),
        "Yinelenen sütun başlıkları JSON'da üzerine yazılmadan Tutar & Tutar_2 olarak ayrılmalı: {}",
        json_txt
    );

    // DOCX <w:pPr><w:tabs><w:tab/></w:tabs></w:pPr> sahte tab üretmemeli
    let docx_tabs = tmp_dir.join("tab_stops.docx");
    {
        let f = std::fs::File::create(&docx_tabs).unwrap();
        let mut zip = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default();
        zip.start_file("word/document.xml", opts).unwrap();
        zip.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p>
      <w:pPr><w:tabs><w:tab w:val="left" w:pos="720"/></w:tabs></w:pPr>
      <w:r><w:t>Baslik Metni</w:t></w:r>
    </w:p>
  </w:body>
</w:document>"#,
        )
        .unwrap();
        zip.finish().unwrap();
    }
    let docx_extracted = extract_text_from_docx(&docx_tabs).unwrap();
    assert!(
        !docx_extracted.contains('\t') && docx_extracted.trim() == "Baslik Metni",
        "DOCX <w:pPr><w:tabs><w:tab/> sekme tanımı sahte \\t üretmemeli: {:?}",
        docx_extracted
    );

    // HTML adlandırılmış entity + TXT->PDF (NFD Ş + ₺ + uzun ALL-CAPS satır sarma)
    let html_file = tmp_dir.join("entities.html");
    std::fs::write(&html_file, "<p>&ccedil;ok g&uuml;zel &ndash; 100 &euro; &rsquo;26</p>").unwrap();
    let html_txt = execute_quick_convert_with_options(
        &html_file,
        QuickTargetKind::TextToTxt,
        &QuickConvertOptions::default(),
    )
    .unwrap();
    let html_out_str = std::fs::read_to_string(&html_txt).unwrap();
    assert!(
        html_out_str.contains("çok güzel") && html_out_str.contains("€"),
        "HTML5 Türkçe & tipografik entity'ler çözümlenmeli: {}",
        html_out_str
    );

    let nfd_pdf = tmp_dir.join("nfd_tl.pdf");
    let wide_caps = "W".repeat(88);
    export_plain_text_to_pdf(
        &format!("S\u{0327}irket Tutar: 500 \u{20BA}\n{}", wide_caps),
        "NFD Test",
        &nfd_pdf,
    )
    .unwrap();
    let nfd_pdf_bytes = std::fs::read(&nfd_pdf).unwrap();
    let nfd_text = extract_single_page_text_from_slice(&nfd_pdf_bytes, 0).unwrap();
    assert!(
        nfd_text.contains("Şirket") && nfd_text.contains("TL"),
        "macOS NFD S+cedilla -> Ş ve ₺ -> TL olarak PDF'ye yazılmalı: {}",
        nfd_text
    );

    // Bozuk PDF'de ZIP export diskte yarım/bozuk .zip bırakmamalı
    let bad_zip_target = tmp_dir.join("broken_export.zip");
    assert!(export_pdf_bytes_to_images_zip_with_quality(
        Arc::new(b"NOT_A_PDF".to_vec()),
        2,
        &bad_zip_target,
        false,
        90
    )
    .is_err());
    assert!(
        !bad_zip_target.exists(),
        "Başarısız ZIP çıktısı diskte bozuk .zip bırakmamalı!"
    );

    // 5. [P1 #157] Dayanıklı settings.json (BOM + tek geçersiz alan) & çark/ana uygulama birleştirme
    let cfg_path = tmp_dir.join("settings.json");
    let bom_partial_json = "\u{FEFF}{\"theme\":\"SepiaBilinmeyen\",\"quick_wheel_jpeg_quality\":300,\"quick_wheel_compress_preset\":\"gecersiz\",\"recent_files\":[\"C:\\\\Docs\\\\rapor.pdf\"]}";
    let parsed_cfg = PressSettings::from_json_str(bom_partial_json);
    assert_eq!(parsed_cfg.recent_files.len(), 1, "Geçerli recent_files korunmalı");
    assert_eq!(parsed_cfg.theme, ThemeMode::Dark, "Geçersiz tema varsayılana düşmeli");
    assert_eq!(
        parsed_cfg.quick_wheel_jpeg_quality, 100,
        "Sınır dışı JPEG kalitesi 50..=100 aralığına sıkıştırılmalı"
    );
    assert_eq!(
        parsed_cfg.quick_wheel_compress_preset, 1,
        "Hatalı tipteki alan varsayılana düşmeli"
    );

    // Ana uygulama + çark çapraz yazma koruması
    let mut main_s = PressSettings::default();
    main_s.theme = ThemeMode::Midnight;
    main_s.recent_files = vec!["C:\\Docs\\a.pdf".to_string()];
    main_s.save_main_to_path(&cfg_path);

    let mut wheel_s = PressSettings::default(); // recent_files boş!
    wheel_s.quick_wheel_jpeg_quality = 75;
    wheel_s.quick_wheel_pinned_target = Some("pdf_to_png".to_string());
    wheel_s.save_wheel_only_to_path(&cfg_path);

    let merged = PressSettings::load_from_path(&cfg_path);
    assert_eq!(merged.theme, ThemeMode::Midnight, "Çark kaydı ana uygulama temasını ezmemeli");
    assert_eq!(
        merged.recent_files,
        vec!["C:\\Docs\\a.pdf".to_string()],
        "Çark kaydı recent_files listesini silmemeli!"
    );
    assert_eq!(merged.quick_wheel_jpeg_quality, 75);
    assert_eq!(merged.quick_wheel_pinned_target.as_deref(), Some("pdf_to_png"));

    // Tamamen bozuk JSON yedeklenmeli (.json.bak)
    let corrupt_cfg = tmp_dir.join("corrupt_settings.json");
    std::fs::write(&corrupt_cfg, "{bozuk json!!!").unwrap();
    let _ = PressSettings::load_from_path(&corrupt_cfg);
    assert!(
        corrupt_cfg.with_extension("json.bak").is_file(),
        "Bozuk settings.json üzerine yazılmadan .json.bak olarak yedeklenmeli!"
    );

    // 6. [P1 #162] Karartma modalı kompakt pencere (900x600 & 820x540) + küresel PointingHand imleci
    let ui_ctx = egui::Context::default();
    let mut ui_app = AnvilPressApp::new(&ui_ctx, None);
    ui_app.ws.open_bytes(base_pdf, None).unwrap();
    ui_app.redaction_state.open = true;
    run_frame(&mut ui_app, &ui_ctx, Vec2::new(900.0, 600.0), vec![]);
    run_frame(&mut ui_app, &ui_ctx, Vec2::new(820.0, 540.0), vec![]);
    assert_eq!(
        ui_ctx.style().visuals.interact_cursor,
        Some(egui::CursorIcon::PointingHand),
        "Tüm etkileşimli kontrollerde varsayılan PointingHand imleci aktif olmalı!"
    );

    // 7. [P1 #149] Güncelleyici CDN beyaz listesi ve indirme boyutu doğrulaması
    assert!(updater::is_allowed_redirect_url(
        "https://github-releases.githubusercontent.com/12345/AnvilPress-Setup.exe"
    ));
    assert!(updater::is_allowed_redirect_url(
        "https://objects.githubusercontent.com/github-production-release-asset/test.exe"
    ));
    assert!(!updater::is_allowed_redirect_url(
        "https://evil.example.com/AnvilPress-Setup.exe"
    ));
    assert!(updater::verify_downloaded_size(512 * 1024, Some(512 * 1024)).is_ok());
    assert!(updater::verify_downloaded_size(4096, Some(4096)).is_err());
    assert!(updater::verify_downloaded_size(256 * 1024, Some(512 * 1024)).is_err());
    assert!(updater::verify_downloaded_size(257 * 1024 * 1024, None).is_err());

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn test_round11_wave2_security_atomic_xlsx_and_ui_regression() {
    use crate::converter::{
        export_pdf_bytes_to_images_zip_with_quality, read_xlsx_sheets,
    };
    use crate::pdf_engine::{
        apply_true_redaction_selected_matches, encrypt_pdf_bytes, extract_form_fields_from_slice,
        extract_outlines_from_slice, extract_single_page_text_from_slice,
        inspect_pdf_encryption_from_slice, parse_pdf_metadata_with_password_and_info,
        pdf_page_count_from_slice, scan_redaction_preview_matches, PdfEncryptionAlg,
        PdfSecurityConfig,
    };
    use crate::settings::PressSettings;
    use lopdf::{dictionary, Document, Object, Stream};
    use std::io::Write;
    use std::sync::Arc;

    let tmp_dir = std::env::temp_dir().join(format!("anvilpress_r11_w2_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();

    // 1. [Wave-2 P0 #1 — #194] KVKK AcroForm /V + StickyNote /Contents + /StructTreeRoot + /Outlines temizliği
    {
        let base = create_sample_pdf(&["Genel Bilgilendirme Metni"]).unwrap();
        let mut doc = Document::load_mem(&base).unwrap();
        let pid = *doc.get_pages().values().next().unwrap();

        // AcroForm Text widget içinde hassas TC Kimlik + /AP görünüm akışı
        let ap_stream_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 200.into(), 24.into()],
            },
            b"BT /F1 11 Tf 2 6 Td (10000000146) Tj ET".to_vec(),
        ));
        let widget_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "FT" => "Tx",
            "T" => Object::string_literal("TCKimlikAlani"),
            "V" => Object::string_literal("10000000146"),
            "Rect" => vec![72.into(), 650.into(), 272.into(), 674.into()],
            "AP" => dictionary! { "N" => ap_stream_id },
            "P" => pid,
        });
        // Yapışkan not içinde hassas TR IBAN
        let note_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Text",
            "Rect" => vec![72.into(), 580.into(), 96.into(), 604.into()],
            "Contents" => Object::string_literal("IBAN: TR330006100519786457841326"),
        });
        if let Ok(pdict) = doc.get_object_mut(pid).and_then(Object::as_dict_mut) {
            pdict.set("Annots", vec![widget_id.into(), note_id.into()]);
        }
        // /StructTreeRoot + hassas başlıklı /Outlines yer imi
        let struct_id = doc.add_object(dictionary! {
            "Type" => "StructTreeRoot",
            "K" => dictionary! { "ActualText" => Object::string_literal("10000000146") },
        });
        let outline_item_id = doc.add_object(dictionary! {
            "Title" => Object::string_literal("Musteri TC 10000000146 Ozeti"),
            "Dest" => vec![pid.into(), Object::Name(b"Fit".to_vec())],
        });
        let outlines_root_id = doc.add_object(dictionary! {
            "Type" => "Outlines",
            "First" => outline_item_id,
            "Last" => outline_item_id,
            "Count" => 1,
        });
        if let Ok(root_id) = doc.trailer.get(b"Root").and_then(Object::as_reference) {
            if let Ok(cat) = doc.get_object_mut(root_id).and_then(Object::as_dict_mut) {
                cat.set("AcroForm", dictionary! { "Fields" => vec![widget_id.into()] });
                cat.set("StructTreeRoot", struct_id);
                cat.set("Outlines", outlines_root_id);
            }
        }
        let mut raw = Vec::new();
        doc.save_to(&mut raw).unwrap();

        let matches =
            scan_redaction_preview_matches(&raw, true, true, false, false, &[]).unwrap();
        assert!(
            matches
                .iter()
                .any(|m| m.kind == crate::pdf_engine::SensitiveMatchKind::TcKimlik),
            "AcroForm /V içindeki TC Kimlik önizlemede yakalanmalı: {:?}",
            matches
        );
        assert!(
            matches
                .iter()
                .any(|m| m.kind == crate::pdf_engine::SensitiveMatchKind::Iban),
            "Yapışkan not içindeki IBAN önizlemede yakalanmalı: {:?}",
            matches
        );

        let (redacted_bytes, _, _) =
            apply_true_redaction_selected_matches(&raw, &[], &matches, true, "kvkk.pdf").unwrap();

        // Form alanları, notlar, /StructTreeRoot ve /Outlines içinde ham PII kalmamalı!
        let fields_after = extract_form_fields_from_slice(&redacted_bytes).unwrap();
        assert!(
            fields_after.iter().all(|f| !f.value.contains("10000000146")),
            "Karartma sonrası AcroForm alanında TC sızıntısı olmamalı: {:?}",
            fields_after
        );
        let mut ws_after = PdfWorkspace::default();
        ws_after.open_bytes(redacted_bytes.clone(), None).unwrap();
        assert!(
            ws_after.list_page_notes(0).is_empty(),
            "Karartma sonrası hassas yapışkan not kaldırılmalı!"
        );
        let doc_after = Document::load_mem(&redacted_bytes).unwrap();
        let root_id_after = doc_after.trailer.get(b"Root").unwrap().as_reference().unwrap();
        let cat_after = doc_after.get_object(root_id_after).unwrap().as_dict().unwrap();
        assert!(
            cat_after.get(b"StructTreeRoot").is_err(),
            "/StructTreeRoot karartma sonrası kaldırılmalı!"
        );
        let outlines_after = extract_outlines_from_slice(&redacted_bytes);
        assert!(
            outlines_after.iter().all(|o| !o.title.contains("10000000146")),
            "/Outlines yer imi başlığındaki TC karartılmalı: {:?}",
            outlines_after
        );

        // scrub_metadata = false + özel anahtar kelime ile de UI yolu /Outlines başlığını temizlemeli!
        let ui_ctx = egui::Context::default();
        let mut ui_app = AnvilPressApp::new(&ui_ctx, None);
        ui_app.ws.open_bytes(raw.clone(), None).unwrap();
        ui_app.redaction_state.redact_tc = false;
        ui_app.redaction_state.redact_iban = false;
        ui_app.redaction_state.redact_email = false;
        ui_app.redaction_state.redact_phone = false;
        ui_app.redaction_state.scrub_metadata = false;
        ui_app.redaction_state.custom_words_text = "Musteri\nGenel".to_string();
        ui_app.scan_redaction_preview_now().unwrap();
        assert!(ui_app.apply_true_redaction_in_memory().is_ok());
        let outlines_ui = extract_outlines_from_slice(ui_app.ws.bytes.as_ref().unwrap().as_slice());
        assert!(
            outlines_ui.iter().all(|o| !o.title.contains("Musteri")),
            "scrub_metadata=false iken bile özel kelime eşleşen /Outlines başlığı temizlenmeli: {:?}",
            outlines_ui
        );
    }

    // 2. [Wave-2 P0 #1 — #189] Başarısız ZIP dönüştürme mevcut hedef dosyayı SİLMEMELİ!
    {
        let existing_zip = tmp_dir.join("mevcut_arsiv.zip");
        std::fs::write(&existing_zip, b"EXISTING_GOOD_ARCHIVE").unwrap();
        assert!(export_pdf_bytes_to_images_zip_with_quality(
            Arc::new(b"CORRUPT_PDF_BYTES".to_vec()),
            2,
            &existing_zip,
            false,
            90
        )
        .is_err());
        assert_eq!(
            std::fs::read(&existing_zip).unwrap(),
            b"EXISTING_GOOD_ARCHIVE",
            "Başarısız ZIP export mevcut hedef dosyayı asla silmemeli!"
        );
        let valid_2p = create_sample_pdf(&["Sayfa 1", "Sayfa 2"]).unwrap();
        export_pdf_bytes_to_images_zip_with_quality(
            Arc::new(valid_2p),
            2,
            &existing_zip,
            true,
            85,
        )
        .unwrap();
        let f = std::fs::File::open(&existing_zip).unwrap();
        let archive = zip::ZipArchive::new(f).unwrap();
        assert_eq!(archive.len(), 2, "Atomik ZIP çıktısı 2 sayfa içermeli");
    }

    // 3. [Wave-2 P1 #3 — #194] İki yana yaslı (Tw/Tc) PDF'de KVKK önizleme kutusu hizalı olmalı
    {
        let make_spaced_pdf = |tw: f32, tc: f32| -> Vec<u8> {
            let mut doc = Document::with_version("1.5");
            let pages_id = doc.new_object_id();
            let font_id = doc.add_object(dictionary! {
                "Type" => "Font",
                "Subtype" => "Type1",
                "BaseFont" => "Helvetica",
                "Encoding" => "WinAnsiEncoding",
            });
            let res_id = doc.add_object(dictionary! {
                "Font" => dictionary! { "F1" => font_id },
            });
            let stream_src = format!(
                "BT /F1 12 Tf {} Tw {} Tc 72 700 Td (A B C 10000000146) Tj ET",
                tw, tc
            );
            let content_id = doc.add_object(Stream::new(dictionary! {}, stream_src.into_bytes()));
            let page_id = doc.add_object(dictionary! {
                "Type" => "Page",
                "Parent" => pages_id,
                "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
                "Resources" => res_id,
                "Contents" => content_id,
            });
            doc.objects.insert(
                pages_id,
                Object::Dictionary(dictionary! {
                    "Type" => "Pages",
                    "Kids" => vec![page_id.into()],
                    "Count" => 1,
                }),
            );
            let cat_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
            doc.trailer.set("Root", cat_id);
            let mut out = Vec::new();
            doc.save_to(&mut out).unwrap();
            out
        };
        let pdf_normal = make_spaced_pdf(0.0, 0.0);
        let pdf_justified = make_spaced_pdf(24.0, 2.5);
        let m_norm =
            scan_redaction_preview_matches(&pdf_normal, true, false, false, false, &[]).unwrap();
        let m_just =
            scan_redaction_preview_matches(&pdf_justified, true, false, false, false, &[]).unwrap();
        assert_eq!(m_norm.len(), 1);
        assert_eq!(m_just.len(), 1);
        assert!(
            m_just[0].norm_rect[0] > m_norm[0].norm_rect[0] + 0.08,
            "Tw/Tc aralıklı PDF'de kutu sağa doğru doğru hizalanmalı: norm={:?}, just={:?}",
            m_norm[0].norm_rect,
            m_just[0].norm_rect
        );
        let (redacted_just, _, _) =
            apply_true_redaction_selected_matches(&pdf_justified, &[], &m_just, false, "j.pdf")
                .unwrap();
        let txt_after = extract_single_page_text_from_slice(&redacted_just, 0).unwrap();
        assert!(
            !txt_after.contains("10000000146") && txt_after.contains("A B C"),
            "Tw/Tc satırda TC silinmeli, masum 'A B C' korunmalı: {:?}",
            txt_after
        );
    }

    // 4. [Wave-2 P1 #4 — #194] XLSX TimeOnly, gece yarısı taşması, #,##0 USD/adet ve 1e-13
    {
        let xlsx_w2 = tmp_dir.join("wave2_styles.xlsx");
        let f = std::fs::File::create(&xlsx_w2).unwrap();
        let mut zip = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default();
        zip.start_file("xl/workbook.xml", opts).unwrap();
        zip.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets><sheet name="Test" sheetId="1" r:id="rId1"/></sheets>
</workbook>"#,
        )
        .unwrap();
        zip.start_file("xl/_rels/workbook.xml.rels", opts).unwrap();
        zip.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
</Relationships>"#,
        )
        .unwrap();
        zip.start_file("xl/styles.xml", opts).unwrap();
        zip.write_all(
            br##"<?xml version="1.0" encoding="UTF-8"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <numFmts count="3">
    <numFmt numFmtId="164" formatCode="#,##0.00\ USD"/>
    <numFmt numFmtId="165" formatCode="#,##0\ adet"/>
    <numFmt numFmtId="166" formatCode="[h]:mm"/>
  </numFmts>
  <cellXfs count="7">
    <xf numFmtId="0"/>
    <xf numFmtId="20"/>
    <xf numFmtId="22"/>
    <xf numFmtId="164"/>
    <xf numFmtId="165"/>
    <xf numFmtId="0"/>
    <xf numFmtId="166"/>
  </cellXfs>
</styleSheet>"##,
        )
        .unwrap();
        zip.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
        zip.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1">
      <c r="A1" s="1"><v>0.5</v></c>
      <c r="B1" s="1"><v>0</v></c>
      <c r="C1" s="2"><v>45292.999995</v></c>
      <c r="D1" s="3"><v>45000</v></c>
      <c r="E1" s="4"><v>45000</v></c>
      <c r="F1" s="5"><v>1e-13</v></c>
      <c r="G1" s="6"><v>0.25</v></c>
    </row>
  </sheetData>
</worksheet>"#,
        )
        .unwrap();
        zip.finish().unwrap();

        let sheets = read_xlsx_sheets(&xlsx_w2).unwrap();
        let row = &sheets[0].1[0];
        assert_eq!(row[0], "12:00", "Saf saat 0.5 -> 12:00 (31.12.1899 olmamalı)");
        assert_eq!(row[1], "00:00", "Saf saat 0 -> 00:00");
        assert_eq!(
            row[2], "02.01.2024 00:00",
            "Gece yarısına yuvarlanan tarih bir sonraki güne taşınmalı!"
        );
        assert_eq!(row[3], "45000", "#,##0.00 USD tarihe dönüşmemeli!");
        assert_eq!(row[4], "45000", "#,##0 adet tarihe dönüşmemeli!");
        assert!(
            row[5].contains("1e-13"),
            "Küçük bilimsel sayı 1e-13 sıfıra yuvarlanmamalı: {}",
            row[5]
        );
        assert_eq!(row[6], "06:00", "[h]:mm geçen süre saat biçimi olarak tanınmalı!");
    }

    // 5. [Wave-2 P1 #6 — #194] Save As & Redact & Form şifreli kaynağı ezememeli
    {
        let base_pdf = create_sample_pdf(&["Sifreli Kaynak"]).unwrap();
        let enc_cfg = PdfSecurityConfig {
            user_password: "U2026".to_string(),
            owner_password: "O2026".to_string(),
            algorithm: PdfEncryptionAlg::Aes256,
            allow_print: true,
            allow_copy: false,
            allow_modify: false,
            allow_annotate: false,
        };
        let enc_bytes = encrypt_pdf_bytes(&base_pdf, &enc_cfg).unwrap();
        let enc_path = tmp_dir.join("gizli.pdf");
        std::fs::write(&enc_path, &enc_bytes).unwrap();

        let (dec_arc, dec_sizes, enc_info) =
            parse_pdf_metadata_with_password_and_info(enc_bytes, Some("U2026")).unwrap();
        let ctx = egui::Context::default();
        let mut app = AnvilPressApp::new(&ctx, None);
        app.ws.set_loaded_document_with_encryption(
            dec_arc,
            dec_sizes,
            Some(enc_path.clone()),
            enc_info,
        );
        assert_eq!(app.default_save_as_filename(), "gizli_acik.pdf");
        assert!(
            app.save_pdf_to_path_checked(enc_path.clone()).is_err(),
            "Farklı Kaydet şifreli kaynak dosyanın üzerine düz metin yazamamalı!"
        );
        assert!(
            app.apply_true_redaction_and_save(enc_path.clone()).is_err(),
            "Karart ve Kaydet şifreli kaynak dosyanın üzerine düz metin yazamamalı!"
        );
        assert!(
            inspect_pdf_encryption_from_slice(&std::fs::read(&enc_path).unwrap()).is_encrypted,
            "Diskteki şifreli kaynak sağlam kalmalı!"
        );
        let alt_path = tmp_dir.join("gizli_acik.pdf");
        assert!(app.save_pdf_to_path_checked(alt_path.clone()).is_ok());
        assert!(alt_path.is_file());
    }

    // 6. [Wave-2 P2 #9 — #194] Sınır dışı /Dest reddedilmeli ve 0-sayfalık PDF hata vermeli
    {
        let base = create_sample_pdf(&["Tek Sayfa"]).unwrap();
        let mut doc = Document::load_mem(&base).unwrap();
        let bad_item = doc.add_object(dictionary! {
            "Title" => Object::string_literal("Bozuk Hedef"),
            "Dest" => vec![9_999_999_i64.into(), Object::Name(b"Fit".to_vec())],
        });
        let outlines_id = doc.add_object(dictionary! {
            "Type" => "Outlines",
            "First" => bad_item,
            "Last" => bad_item,
            "Count" => 1,
        });
        let root_id = doc.trailer.get(b"Root").unwrap().as_reference().unwrap();
        doc.get_object_mut(root_id)
            .unwrap()
            .as_dict_mut()
            .unwrap()
            .set("Outlines", outlines_id);
        let mut bad_dest_bytes = Vec::new();
        doc.save_to(&mut bad_dest_bytes).unwrap();
        let outlines = extract_outlines_from_slice(&bad_dest_bytes);
        assert!(
            outlines.iter().all(|o| o.page_index < 1),
            "Sınır dışı /Dest [9999999 /Fit] sahte sayfa indeksi üretmemeli: {:?}",
            outlines
        );

        let mut zero_doc = Document::with_version("1.5");
        let zp_id = zero_doc.add_object(dictionary! {
            "Type" => "Pages",
            "Kids" => Vec::<Object>::new(),
            "Count" => 0,
        });
        let zc_id = zero_doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => zp_id });
        zero_doc.trailer.set("Root", zc_id);
        let mut zero_bytes = Vec::new();
        zero_doc.save_to(&mut zero_bytes).unwrap();
        assert!(
            pdf_page_count_from_slice(&zero_bytes).is_err(),
            "0-sayfalık PDF 1 sayfa gibi maskelenmemeli!"
        );
    }

    // 7. [Wave-2 P1 #2 & P2 #8 — #190] Çoklu modalda tek Esc yalnızca en üstteki modalı kapatmalı + Light -> White (Açık)
    {
        let ctx = egui::Context::default();
        let mut app = AnvilPressApp::new(&ctx, None);
        app.settings_modal_open = true;
        app.security_modal.open = true;
        run_frame(
            &mut app,
            &ctx,
            Vec2::new(1200.0, 800.0),
            vec![Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
        );
        assert!(
            !app.security_modal.open && app.settings_modal_open,
            "Tek Esc yalnızca en üstteki modalı kapatmalı (alttaki Ayarlar açık kalmalı)!"
        );
        run_frame(
            &mut app,
            &ctx,
            Vec2::new(1200.0, 800.0),
            vec![Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
        );
        assert!(
            !app.settings_modal_open,
            "İkinci Esc alttaki modalı kapatmalı!"
        );

        let light_cfg = PressSettings::from_json_str(r#"{"theme":"Light"}"#);
        assert_eq!(
            light_cfg.theme,
            ThemeMode::White,
            "Forge 'Light' senkronizasyonu mor Renkli yerine nötr Açık (White) temaya eşlenmeli!"
        );
        assert_eq!(ThemeMode::White.label_tr(), "Açık");
        assert_eq!(ThemeMode::Colorful.label_tr(), "Renkli");
        assert_eq!(ThemeMode::Dark.label_tr(), "Koyu");
        assert_eq!(ThemeMode::DarkGray.label_tr(), "Koyu Gri");
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
}
