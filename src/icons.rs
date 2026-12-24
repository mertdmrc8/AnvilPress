//! Saf anti-aliased vektör PDF düzenleyici simgeleri (emoji / soru işareti yok — UI/UX Pro Max).

use egui::{Color32, CornerRadius, Painter, Pos2, Rect, Stroke, Vec2};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    Open,
    Save,
    Convert,
    Print,
    Undo,
    Redo,
    Search,
    Settings,
    ThemeSun,
    ThemeMoon,
    Plus,
    InsertPdf,
    MergePdf,
    Rotate,
    Crop,
    Extract,
    Split,
    TextEdit,
    TextBox,
    Image,
    EditImage,
    Signature,
    Note,
    Highlight,
    Redact,
    Ocr,
    Compress,
    Star,
    StarFilled,
    ChevronLeft,
    ChevronRight,
    Trash,
    Duplicate,
    Pen,
    Shape,
    Stamp,
    Watermark,
    PageNumber,
    Info,
    CopyText,
    Compare,
    FormFill,
    Bookmark,
    Feedback,
    ExtractImages,
}

fn fluent_glyph(icon: Icon) -> Option<&'static str> {
    match icon {
        Icon::Open => Some("\u{E8B7}"),
        Icon::Save => Some("\u{E74E}"),
        Icon::Print => Some("\u{E749}"),
        Icon::Undo => Some("\u{E7A7}"),
        Icon::Redo => Some("\u{E7A6}"),
        Icon::Search => Some("\u{E721}"),
        Icon::Settings => Some("\u{E713}"),
        Icon::ThemeSun => Some("\u{E706}"),
        Icon::ThemeMoon => Some("\u{E708}"),
        Icon::Plus => Some("\u{E710}"),
        Icon::Rotate => Some("\u{E7AD}"),
        Icon::Crop => Some("\u{E7A8}"),
        Icon::Image => Some("\u{EB9F}"),
        Icon::Note => Some("\u{E70B}"),
        Icon::Highlight => Some("\u{E7E6}"),
        Icon::Star => Some("\u{E734}"),
        Icon::StarFilled => Some("\u{E735}"),
        Icon::ChevronLeft => Some("\u{E76B}"),
        Icon::ChevronRight => Some("\u{E76C}"),
        Icon::Trash => Some("\u{E74D}"),
        Icon::Pen => Some("\u{E70F}"),
        Icon::Info => Some("\u{E946}"),
        Icon::CopyText => Some("\u{E8C8}"),
        _ => None,
    }
}

pub fn paint_icon(painter: &Painter, rect: Rect, icon: Icon, color: Color32) {
    let c = Pos2::new(rect.center().x.round(), rect.center().y.round());
    let s = rect.width().min(rect.height());
    if crate::fonts::has_fluent_icons(painter.ctx()) {
        if let Some(glyph) = fluent_glyph(icon) {
            let glyph_px = (s * 0.86).round().clamp(11.0, 24.0);
            painter.text(
                c,
                egui::Align2::CENTER_CENTER,
                glyph,
                egui::FontId::new(glyph_px, egui::FontFamily::Name("fluent_icons".into())),
                color,
            );
            return;
        }
    }
    let u = s / 16.0;
    let st = Stroke::new((1.4 * u).clamp(1.2, 2.0), color);
    let p = |dx: f32, dy: f32| Pos2::new((c.x + dx * u).round() + 0.5, (c.y + dy * u).round() + 0.5);

    match icon {
        Icon::Open => {
            let body = Rect::from_min_max(p(-6.0, -2.5), p(6.0, 5.2));
            painter.rect_stroke(body, CornerRadius::same(1), st, egui::StrokeKind::Inside);
            painter.line_segment([p(-6.0, -2.5), p(-6.0, -4.8)], st);
            painter.line_segment([p(-6.0, -4.8), p(-1.2, -4.8)], st);
            painter.line_segment([p(-1.2, -4.8), p(0.5, -2.5)], st);
        }
        Icon::Save => {
            let body = Rect::from_min_max(p(-5.5, -5.5), p(5.5, 5.5));
            painter.rect_stroke(body, CornerRadius::same(1), st, egui::StrokeKind::Inside);
            painter.rect_stroke(
                Rect::from_min_max(p(-3.0, -5.5), p(2.4, -1.5)),
                0.0,
                st,
                egui::StrokeKind::Inside,
            );
            painter.rect_stroke(
                Rect::from_min_max(p(-3.2, 1.0), p(3.2, 5.5)),
                0.0,
                st,
                egui::StrokeKind::Inside,
            );
        }
        Icon::Convert => {
            painter.line_segment([p(-5.5, -2.5), p(4.5, -2.5)], st);
            painter.line_segment([p(2.2, -5.0), p(4.8, -2.5)], st);
            painter.line_segment([p(2.2, 0.0), p(4.8, -2.5)], st);
            painter.line_segment([p(5.5, 2.5), p(-4.5, 2.5)], st);
            painter.line_segment([p(-2.2, 0.0), p(-4.8, 2.5)], st);
            painter.line_segment([p(-2.2, 5.0), p(-4.8, 2.5)], st);
        }
        Icon::Print => {
            painter.rect_stroke(
                Rect::from_min_max(p(-3.5, -5.8), p(3.5, -1.8)),
                0.0,
                st,
                egui::StrokeKind::Inside,
            );
            painter.rect_stroke(
                Rect::from_min_max(p(-5.8, -1.8), p(5.8, 3.0)),
                CornerRadius::same(1),
                st,
                egui::StrokeKind::Inside,
            );
            painter.rect_stroke(
                Rect::from_min_max(p(-3.2, 1.4), p(3.2, 5.8)),
                0.0,
                st,
                egui::StrokeKind::Inside,
            );
        }
        Icon::Undo => {
            painter.line_segment([p(-5.0, -1.2), p(-1.5, -4.5)], st);
            painter.line_segment([p(-5.0, -1.2), p(-1.5, 2.1)], st);
            painter.line_segment([p(-4.5, -1.2), p(3.0, -1.2)], st);
            painter.line_segment([p(3.0, -1.2), p(5.0, 0.8)], st);
            painter.line_segment([p(5.0, 0.8), p(5.0, 3.8)], st);
            painter.line_segment([p(5.0, 3.8), p(2.0, 4.5)], st);
        }
        Icon::Redo => {
            painter.line_segment([p(5.0, -1.2), p(1.5, -4.5)], st);
            painter.line_segment([p(5.0, -1.2), p(1.5, 2.1)], st);
            painter.line_segment([p(4.5, -1.2), p(-3.0, -1.2)], st);
            painter.line_segment([p(-3.0, -1.2), p(-5.0, 0.8)], st);
            painter.line_segment([p(-5.0, 0.8), p(-5.0, 3.8)], st);
            painter.line_segment([p(-5.0, 3.8), p(-2.0, 4.5)], st);
        }
        Icon::Search => {
            painter.circle_stroke(p(-1.2, -1.2), 4.2 * u, st);
            painter.line_segment(
                [p(2.0, 2.0), p(5.6, 5.6)],
                Stroke::new((1.7 * u).clamp(1.3, 2.2), color),
            );
        }
        Icon::Rotate => {
            let r = 4.8 * u;
            let pts: Vec<Pos2> = (0..=18)
                .map(|i| {
                    let a = -0.35 + (i as f32 / 18.0) * (std::f32::consts::TAU * 0.78);
                    Pos2::new(c.x + a.cos() * r, c.y + a.sin() * r)
                })
                .collect();
            for w in pts.windows(2) {
                painter.line_segment([w[0], w[1]], st);
            }
            if let Some(&end) = pts.last() {
                painter.line_segment([end, Pos2::new(end.x - 3.2 * u, end.y - 1.2 * u)], st);
                painter.line_segment([end, Pos2::new(end.x + 1.2 * u, end.y - 3.2 * u)], st);
            }
        }
        Icon::Settings => {
            painter.circle_stroke(c, 2.4 * u, st);
            painter.circle_stroke(c, 5.0 * u, Stroke::new((1.2 * u).clamp(1.0, 1.6), color));
            for i in 0..8 {
                let ang = (i as f32) * std::f32::consts::FRAC_PI_4;
                let (sn, cs) = ang.sin_cos();
                painter.line_segment([p(cs * 4.8, sn * 4.8), p(cs * 6.4, sn * 6.4)], st);
            }
        }
        Icon::ThemeSun => {
            painter.circle_stroke(c, 2.8 * u, st);
            for i in 0..8 {
                let ang = (i as f32) * std::f32::consts::FRAC_PI_4;
                let (sn, cs) = ang.sin_cos();
                painter.line_segment([p(cs * 4.5, sn * 4.5), p(cs * 6.2, sn * 6.2)], st);
            }
        }
        Icon::ThemeMoon => {
            painter.circle_stroke(p(-0.5, 0.0), 4.8 * u, st);
            painter.line_segment([p(1.5, -3.5), p(0.0, 0.0)], st);
            painter.line_segment([p(0.0, 0.0), p(2.2, 3.6)], st);
        }
        Icon::Plus => {
            painter.line_segment([p(-4.8, 0.0), p(4.8, 0.0)], st);
            painter.line_segment([p(0.0, -4.8), p(0.0, 4.8)], st);
        }
        Icon::InsertPdf => {
            painter.rect_stroke(
                Rect::from_min_max(p(-5.0, -5.5), p(3.5, 5.5)),
                CornerRadius::same(1),
                st,
                egui::StrokeKind::Inside,
            );
            painter.line_segment([p(1.5, 2.5), p(6.0, 2.5)], st);
            painter.line_segment([p(3.75, 0.2), p(3.75, 4.8)], st);
        }
        Icon::MergePdf => {
            painter.rect_stroke(
                Rect::from_min_max(p(-5.8, -5.2), p(1.4, 2.5)),
                CornerRadius::same(1),
                st,
                egui::StrokeKind::Inside,
            );
            painter.rect_stroke(
                Rect::from_min_max(p(-1.4, -2.2), p(5.8, 5.5)),
                CornerRadius::same(1),
                st,
                egui::StrokeKind::Inside,
            );
        }
        Icon::Crop => {
            painter.line_segment([p(-3.5, -6.0), p(-3.5, 3.5)], st);
            painter.line_segment([p(-3.5, 3.5), p(6.0, 3.5)], st);
            painter.line_segment([p(-6.0, -3.5), p(3.5, -3.5)], st);
            painter.line_segment([p(3.5, -3.5), p(3.5, 6.0)], st);
        }
        Icon::Extract => {
            painter.rect_stroke(
                Rect::from_min_max(p(-5.5, -1.0), p(5.5, 5.5)),
                CornerRadius::same(1),
                st,
                egui::StrokeKind::Inside,
            );
            painter.line_segment([p(0.0, -5.8), p(0.0, 2.5)], st);
            painter.line_segment([p(-2.8, -0.2), p(0.0, 2.8)], st);
            painter.line_segment([p(2.8, -0.2), p(0.0, 2.8)], st);
        }
        Icon::Split => {
            painter.rect_stroke(
                Rect::from_min_max(p(-6.0, -4.8), p(-1.2, 4.8)),
                CornerRadius::same(1),
                st,
                egui::StrokeKind::Inside,
            );
            painter.rect_stroke(
                Rect::from_min_max(p(1.2, -4.8), p(6.0, 4.8)),
                CornerRadius::same(1),
                st,
                egui::StrokeKind::Inside,
            );
        }
        Icon::TextEdit => {
            painter.line_segment([p(-4.8, -4.8), p(4.8, -4.8)], st);
            painter.line_segment([p(0.0, -4.8), p(0.0, 5.2)], st);
            painter.line_segment([p(-2.2, 5.2), p(2.2, 5.2)], st);
        }
        Icon::TextBox => {
            painter.rect_stroke(
                Rect::from_min_max(p(-5.8, -4.5), p(5.8, 4.5)),
                CornerRadius::same(1),
                st,
                egui::StrokeKind::Inside,
            );
            painter.line_segment([p(-2.5, -1.8), p(2.5, -1.8)], st);
            painter.line_segment([p(0.0, -1.8), p(0.0, 2.4)], st);
        }
        Icon::Image => {
            painter.rect_stroke(
                Rect::from_min_max(p(-5.8, -4.5), p(5.8, 4.5)),
                CornerRadius::same(1),
                st,
                egui::StrokeKind::Inside,
            );
            painter.circle_filled(p(-2.5, -1.8), 1.2 * u, color);
            painter.line_segment([p(-5.2, 3.8), p(-1.2, -0.2)], st);
            painter.line_segment([p(-1.2, -0.2), p(1.4, 2.2)], st);
            painter.line_segment([p(0.8, 1.6), p(3.2, -0.6)], st);
            painter.line_segment([p(3.2, -0.6), p(5.2, 3.8)], st);
        }
        Icon::EditImage => {
            painter.rect_stroke(
                Rect::from_min_max(p(-5.6, -4.8), p(3.6, 4.2)),
                CornerRadius::same(1),
                st,
                egui::StrokeKind::Inside,
            );
            painter.circle_filled(p(-2.8, -2.0), 1.0 * u, color);
            painter.line_segment([p(-4.8, 3.2), p(-1.4, 0.2)], st);
            painter.line_segment([p(-1.4, 0.2), p(0.8, 2.0)], st);
            painter.line_segment(
                [p(1.2, 5.2), p(5.6, 0.8)],
                Stroke::new((1.7 * u).clamp(1.3, 2.2), color),
            );
            painter.line_segment([p(0.5, 5.6), p(1.6, 4.8)], st);
        }
        Icon::Signature => {
            painter.line_segment([p(-5.5, 4.2), p(5.5, 4.2)], st);
            painter.line_segment([p(-4.5, 1.8), p(-2.0, -3.5)], st);
            painter.line_segment([p(-2.0, -3.5), p(0.2, 1.5)], st);
            painter.line_segment([p(0.2, 1.5), p(2.6, -2.0)], st);
            painter.line_segment([p(2.6, -2.0), p(4.8, 1.2)], st);
        }
        Icon::Note => {
            painter.rect_stroke(
                Rect::from_min_max(p(-5.2, -5.2), p(5.2, 5.2)),
                CornerRadius::same(1),
                st,
                egui::StrokeKind::Inside,
            );
            painter.line_segment([p(-3.0, -1.8), p(3.0, -1.8)], st);
            painter.line_segment([p(-3.0, 1.4), p(1.6, 1.4)], st);
        }
        Icon::Highlight => {
            let hl = Rect::from_min_max(p(-5.5, -1.5), p(5.5, 4.2));
            painter.rect_filled(hl, CornerRadius::same(1), color.gamma_multiply(0.35));
            painter.rect_stroke(hl, CornerRadius::same(1), st, egui::StrokeKind::Inside);
            painter.line_segment([p(-2.0, -5.2), p(2.8, -1.5)], st);
        }
        Icon::Redact => {
            painter.rect_filled(
                Rect::from_min_max(p(-5.5, -3.5), p(5.5, 3.5)),
                CornerRadius::same(1),
                color,
            );
        }
        Icon::Ocr => {
            // Köşe tarama çerçevesi + metin satırları
            for (sx, sy) in [(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
                painter.line_segment([p(sx * 5.8, sy * 5.8), p(sx * 2.5, sy * 5.8)], st);
                painter.line_segment([p(sx * 5.8, sy * 5.8), p(sx * 5.8, sy * 2.5)], st);
            }
            painter.line_segment([p(-3.0, -1.5), p(3.0, -1.5)], st);
            painter.line_segment([p(-3.0, 1.5), p(2.0, 1.5)], st);
        }
        Icon::Compress => {
            painter.line_segment([p(-5.5, -5.5), p(-1.5, -1.5)], st);
            painter.line_segment([p(5.5, 5.5), p(1.5, 1.5)], st);
            painter.line_segment([p(-1.5, -4.5), p(-1.5, -1.5)], st);
            painter.line_segment([p(-4.5, -1.5), p(-1.5, -1.5)], st);
            painter.line_segment([p(1.5, 4.5), p(1.5, 1.5)], st);
            painter.line_segment([p(4.5, 1.5), p(1.5, 1.5)], st);
        }
        Icon::Star => {
            let pts: Vec<Pos2> = (0..10)
                .map(|i| {
                    let r = if i % 2 == 0 { 5.8 } else { 2.5 };
                    let a = -std::f32::consts::FRAC_PI_2 + (i as f32) * std::f32::consts::TAU / 10.0;
                    p(a.cos() * r, a.sin() * r)
                })
                .collect();
            for i in 0..10 {
                painter.line_segment([pts[i], pts[(i + 1) % 10]], st);
            }
        }
        Icon::StarFilled => {
            painter.circle_filled(c, 4.2 * u, color);
        }
        Icon::ChevronLeft => {
            painter.line_segment([p(2.2, -4.5), p(-2.5, 0.0)], st);
            painter.line_segment([p(-2.5, 0.0), p(2.2, 4.5)], st);
        }
        Icon::ChevronRight => {
            painter.line_segment([p(-2.2, -4.5), p(2.5, 0.0)], st);
            painter.line_segment([p(2.5, 0.0), p(-2.2, 4.5)], st);
        }
        Icon::Trash => {
            painter.line_segment([p(-5.0, -3.5), p(5.0, -3.5)], st);
            painter.line_segment([p(-2.0, -5.5), p(2.0, -5.5)], st);
            painter.rect_stroke(
                Rect::from_min_max(p(-3.8, -3.5), p(3.8, 5.5)),
                CornerRadius::same(1),
                st,
                egui::StrokeKind::Inside,
            );
            painter.line_segment([p(-1.2, -1.5), p(-1.2, 3.5)], st);
            painter.line_segment([p(1.2, -1.5), p(1.2, 3.5)], st);
        }
        Icon::Duplicate => {
            painter.rect_stroke(
                Rect::from_min_max(p(-5.2, -5.2), p(2.2, 2.5)),
                CornerRadius::same(1),
                st,
                egui::StrokeKind::Inside,
            );
            painter.rect_stroke(
                Rect::from_min_max(p(-2.2, -2.2), p(5.2, 5.5)),
                CornerRadius::same(1),
                st,
                egui::StrokeKind::Inside,
            );
        }
        Icon::Pen => {
            painter.line_segment([p(-4.8, 4.8), p(3.8, -3.8)], st);
            painter.line_segment([p(3.8, -3.8), p(5.4, -2.2)], st);
            painter.line_segment([p(5.4, -2.2), p(-3.2, 6.0)], st);
            painter.line_segment([p(-4.8, 4.8), p(-5.5, 5.8)], st);
        }
        Icon::Shape => {
            painter.rect_stroke(
                Rect::from_min_max(p(-5.5, -4.8), p(1.5, 2.2)),
                0.0,
                st,
                egui::StrokeKind::Inside,
            );
            painter.circle_stroke(p(2.5, 2.5), 3.3 * u, st);
        }
        Icon::Stamp => {
            painter.circle_stroke(p(0.0, -3.2), 2.3 * u, st);
            painter.line_segment([p(0.0, -0.9), p(0.0, 2.2)], st);
            painter.rect_stroke(
                Rect::from_min_max(p(-5.5, 2.2), p(5.5, 5.2)),
                CornerRadius::same(1),
                st,
                egui::StrokeKind::Inside,
            );
        }
        Icon::Watermark => {
            painter.rect_stroke(
                Rect::from_min_max(p(-5.5, -5.5), p(5.5, 5.5)),
                CornerRadius::same(1),
                st,
                egui::StrokeKind::Inside,
            );
            painter.line_segment([p(-3.8, 3.2), p(3.8, -3.2)], st);
            painter.line_segment([p(-1.2, 3.8), p(3.8, -0.5)], st);
        }
        Icon::PageNumber => {
            painter.rect_stroke(
                Rect::from_min_max(p(-4.8, -5.5), p(4.8, 5.5)),
                CornerRadius::same(1),
                st,
                egui::StrokeKind::Inside,
            );
            painter.line_segment([p(-2.5, -2.2), p(2.5, -2.2)], st);
            painter.line_segment([p(-2.5, 0.2), p(2.5, 0.2)], st);
            painter.line_segment([p(-0.8, 3.2), p(1.8, 3.2)], Stroke::new((1.8 * u).clamp(1.4, 2.4), color));
        }
        Icon::Info => {
            painter.circle_stroke(c, 5.6 * u, st);
            painter.circle_filled(p(0.0, -2.5), 0.9 * u, color);
            painter.line_segment([p(0.0, -0.4), p(0.0, 3.2)], st);
        }
        Icon::CopyText => {
            painter.rect_stroke(
                Rect::from_min_max(p(-5.0, -5.2), p(3.5, 4.8)),
                CornerRadius::same(1),
                st,
                egui::StrokeKind::Inside,
            );
            painter.line_segment([p(-2.8, -2.4), p(1.6, -2.4)], st);
            painter.line_segment([p(-2.8, 0.0), p(1.6, 0.0)], st);
            painter.line_segment([p(-2.8, 2.4), p(0.4, 2.4)], st);
        }
        Icon::Compare => {
            // İki yan yana belge + ortada karşılaştırma ayırıcı çizgisi
            painter.rect_stroke(
                Rect::from_min_max(p(-6.2, -5.0), p(-1.2, 5.0)),
                CornerRadius::same(1),
                st,
                egui::StrokeKind::Inside,
            );
            painter.rect_stroke(
                Rect::from_min_max(p(1.2, -5.0), p(6.2, 5.0)),
                CornerRadius::same(1),
                st,
                egui::StrokeKind::Inside,
            );
            painter.line_segment([p(-4.6, -2.0), p(-2.6, -2.0)], st);
            painter.line_segment([p(-4.6, 1.0), p(-2.6, 1.0)], st);
            painter.line_segment([p(2.6, -2.0), p(4.6, -2.0)], st);
            painter.line_segment([p(2.6, 1.0), p(4.6, 1.0)], st);
        }
        Icon::FormFill => {
            // Form çerçevesi + iki metin giriş çubuğu + onay kutusu
            painter.rect_stroke(
                Rect::from_min_max(p(-5.8, -5.6), p(5.8, 5.6)),
                CornerRadius::same(1),
                st,
                egui::StrokeKind::Inside,
            );
            painter.line_segment([p(-3.5, -2.6), p(3.5, -2.6)], st);
            painter.line_segment([p(-3.5, 0.2), p(3.5, 0.2)], st);
            painter.rect_stroke(
                Rect::from_min_max(p(-3.5, 2.0), p(-1.0, 4.2)),
                0.0,
                st,
                egui::StrokeKind::Inside,
            );
            painter.line_segment([p(0.6, 3.1), p(3.5, 3.1)], st);
        }
        Icon::Bookmark => {
            // Şerit yer imi vektör simgesi
            painter.line_segment([p(-4.0, -5.6), p(4.0, -5.6)], st);
            painter.line_segment([p(-4.0, -5.6), p(-4.0, 5.4)], st);
            painter.line_segment([p(4.0, -5.6), p(4.0, 5.4)], st);
            painter.line_segment([p(-4.0, 5.4), p(0.0, 2.2)], st);
            painter.line_segment([p(4.0, 5.4), p(0.0, 2.2)], st);
        }
        Icon::Feedback => {
            // Konuşma balonu + ünlem/geri bildirim vektör simgesi
            painter.rect_stroke(
                Rect::from_min_max(p(-5.8, -5.2), p(5.8, 2.6)),
                CornerRadius::same(2),
                st,
                egui::StrokeKind::Inside,
            );
            painter.line_segment([p(-2.4, 2.6), p(-4.0, 5.6)], st);
            painter.line_segment([p(-4.0, 5.6), p(0.4, 2.6)], st);
            painter.line_segment([p(0.0, -3.2), p(0.0, -0.4)], st);
            painter.circle_filled(p(0.0, 1.1), 0.85 * u, color);
        }
        Icon::ExtractImages => {
            // Görsel çerçevesi + dışa çıkarma aşağı oku
            painter.rect_stroke(
                Rect::from_min_max(p(-5.8, -5.4), p(4.0, 2.2)),
                CornerRadius::same(1),
                st,
                egui::StrokeKind::Inside,
            );
            painter.circle_filled(p(-3.0, -2.8), 0.95 * u, color);
            painter.line_segment([p(-5.0, 1.4), p(-1.5, -1.2)], st);
            painter.line_segment([p(-1.5, -1.2), p(1.0, 0.8)], st);
            painter.line_segment([p(3.2, -0.5), p(3.2, 5.4)], st);
            painter.line_segment([p(0.8, 3.0), p(3.2, 5.4)], st);
            painter.line_segment([p(5.6, 3.0), p(3.2, 5.4)], st);
        }
    }
    let _ = Vec2::ZERO;
}
