//! Linear / SF Hairline Precision vektör simge motoru (`egui::Painter`).
//! Tüm 45 simge tek tip 1.35px–1.45px optik çizgi kalınlığıyla, sıfır emoji ve sıfır font uyuşmazlığıyla çizilir.

use egui::{Color32, CornerRadius, Painter, Pos2, Rect, Shape, Stroke, StrokeKind};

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
    Lock,
    Grid,
}

pub fn paint_icon(painter: &Painter, rect: Rect, icon: Icon, color: Color32) {
    let c = Pos2::new(rect.center().x.round(), rect.center().y.round());
    let s = rect.width().min(rect.height()).max(10.0);
    let u = s / 16.0;
    // Linear / SF Hairline Precision optik çizgi kalınlığı (1.35px–1.45px)
    let sw = (1.40 * u).clamp(1.35, 1.45);
    let st = Stroke::new(sw, color);
    let fine = Stroke::new((sw - 0.12).max(1.25), color);
    let p = |dx: f32, dy: f32| Pos2::new(c.x + dx * u, c.y + dy * u);

    match icon {
        Icon::Open => {
            // Yuvarlatılmış klasör silüeti
            let pts = vec![
                p(-6.0, -3.5),
                p(-6.0, -4.8),
                p(-1.4, -4.8),
                p(0.2, -3.0),
                p(5.8, -3.0),
                p(5.8, 4.8),
                p(-6.0, 4.8),
            ];
            painter.add(Shape::closed_line(pts, st));
            painter.line_segment([p(-6.0, -1.5), p(5.8, -1.5)], fine);
        }
        Icon::Save => {
            // Disket simgesi (kesik sağ üst köşe + temiz iç kayıt bölgeleri)
            let outline = vec![
                p(-5.5, -5.5),
                p(3.2, -5.5),
                p(5.5, -3.2),
                p(5.5, 5.5),
                p(-5.5, 5.5),
            ];
            painter.add(Shape::closed_line(outline, st));
            painter.rect_stroke(
                Rect::from_min_max(p(-2.8, -5.5), p(2.0, -1.8)),
                CornerRadius::same(1),
                fine,
                StrokeKind::Inside,
            );
            painter.rect_stroke(
                Rect::from_min_max(p(-3.2, 1.2), p(3.2, 5.5)),
                CornerRadius::same(1),
                fine,
                StrokeKind::Inside,
            );
        }
        Icon::Convert => {
            // Karşılıklı çift dönüşüm okları
            painter.line_segment([p(-5.4, -2.6), p(4.6, -2.6)], st);
            painter.add(Shape::line(vec![p(2.2, -5.0), p(4.8, -2.6), p(2.2, -0.2)], st));
            painter.line_segment([p(5.4, 2.6), p(-4.6, 2.6)], st);
            painter.add(Shape::line(vec![p(-2.2, 0.2), p(-4.8, 2.6), p(-2.2, 5.0)], st));
        }
        Icon::Print => {
            painter.rect_stroke(
                Rect::from_min_max(p(-3.4, -5.8), p(3.4, -1.8)),
                CornerRadius::same(1),
                st,
                StrokeKind::Inside,
            );
            painter.rect_stroke(
                Rect::from_min_max(p(-5.8, -1.8), p(5.8, 3.0)),
                CornerRadius::same(2),
                st,
                StrokeKind::Inside,
            );
            painter.rect_stroke(
                Rect::from_min_max(p(-3.2, 1.4), p(3.2, 5.8)),
                CornerRadius::same(1),
                st,
                StrokeKind::Inside,
            );
            painter.circle_filled(p(3.4, 0.2), 0.75 * u, color);
        }
        Icon::Undo => {
            // Akıcı yaylı geri alma oku
            painter.add(Shape::line(vec![p(-2.0, -4.8), p(-5.2, -1.8), p(-2.0, 1.2)], st));
            let mut pts = vec![p(-4.8, -1.8), p(1.4, -1.8)];
            for i in 0..=8 {
                let a = -std::f32::consts::FRAC_PI_2 + (i as f32 / 8.0) * std::f32::consts::PI;
                pts.push(p(1.4 + a.cos() * 3.4, 1.6 + a.sin() * 3.4));
            }
            pts.push(p(-1.2, 5.0));
            painter.add(Shape::line(pts, st));
        }
        Icon::Redo => {
            // Akıcı yaylı yineleme oku
            painter.add(Shape::line(vec![p(2.0, -4.8), p(5.2, -1.8), p(2.0, 1.2)], st));
            let mut pts = vec![p(4.8, -1.8), p(-1.4, -1.8)];
            for i in 0..=8 {
                let a = -std::f32::consts::FRAC_PI_2 - (i as f32 / 8.0) * std::f32::consts::PI;
                pts.push(p(-1.4 + a.cos() * 3.4, 1.6 + a.sin() * 3.4));
            }
            pts.push(p(1.2, 5.0));
            painter.add(Shape::line(pts, st));
        }
        Icon::Search => {
            painter.circle_stroke(p(-1.1, -1.1), 4.3 * u, st);
            painter.line_segment([p(2.0, 2.0), p(5.6, 5.6)], st);
        }
        Icon::Rotate => {
            let r = 4.9 * u;
            let pts: Vec<Pos2> = (0..=20)
                .map(|i| {
                    let a = -0.35 + (i as f32 / 20.0) * (std::f32::consts::TAU * 0.78);
                    Pos2::new(c.x + a.cos() * r, c.y + a.sin() * r)
                })
                .collect();
            painter.add(Shape::line(pts.clone(), st));
            if let Some(&end) = pts.last() {
                painter.add(Shape::line(
                    vec![
                        Pos2::new(end.x - 2.4 * u, end.y - 1.9 * u),
                        end,
                        Pos2::new(end.x - 1.7 * u, end.y + 2.4 * u),
                    ],
                    st,
                ));
            }
        }
        Icon::Settings => {
            painter.circle_stroke(c, 2.2 * u, st);
            painter.circle_stroke(c, 4.7 * u, fine);
            for i in 0..8 {
                let ang = (i as f32) * std::f32::consts::FRAC_PI_4;
                let (sn, cs) = ang.sin_cos();
                painter.line_segment([p(cs * 4.5, sn * 4.5), p(cs * 6.3, sn * 6.3)], st);
            }
        }
        Icon::ThemeSun => {
            painter.circle_stroke(c, 2.8 * u, st);
            for i in 0..8 {
                let ang = (i as f32) * std::f32::consts::FRAC_PI_4;
                let (sn, cs) = ang.sin_cos();
                painter.line_segment([p(cs * 4.6, sn * 4.6), p(cs * 6.2, sn * 6.2)], st);
            }
        }
        Icon::ThemeMoon => {
            // İki kesişen çemberden kesin kesişim noktalarıyla saf hilal vektörü (0.00u boşluk, sıfır kırık)
            let r_out = 5.3_f32;
            let cx_in = 2.3_f32;
            let cy_in = -1.9_f32;
            let r_in = 4.2_f32;
            let d = cx_in.hypot(cy_in);
            let phi = cy_in.atan2(cx_in);
            let cos_alpha =
                ((r_out * r_out + d * d - r_in * r_in) / (2.0 * r_out * d)).clamp(-1.0, 1.0);
            let alpha = cos_alpha.acos();
            let a0 = phi + alpha;
            let a1 = phi - alpha + std::f32::consts::TAU;

            let p0x = a0.cos() * r_out;
            let p0y = a0.sin() * r_out;
            let p1x = a1.cos() * r_out;
            let p1y = a1.sin() * r_out;

            let b0 = (p1y - cy_in)
                .atan2(p1x - cx_in)
                .rem_euclid(std::f32::consts::TAU);
            let b1 = (p0y - cy_in)
                .atan2(p0x - cx_in)
                .rem_euclid(std::f32::consts::TAU);

            let mut pts = Vec::with_capacity(28);
            for i in 0..=16 {
                let a = a0 + (i as f32 / 16.0) * (a1 - a0);
                pts.push(p(a.cos() * r_out, a.sin() * r_out));
            }
            for i in 1..12 {
                let b = b0 - (i as f32 / 12.0) * (b0 - b1);
                pts.push(p(cx_in + b.cos() * r_in, cy_in + b.sin() * r_in));
            }
            painter.add(Shape::closed_line(pts, st));
        }
        Icon::Plus => {
            painter.line_segment([p(-4.8, 0.0), p(4.8, 0.0)], st);
            painter.line_segment([p(0.0, -4.8), p(0.0, 4.8)], st);
        }
        Icon::InsertPdf => {
            // Kıvrık köşeli belge + artı işareti
            let page = vec![
                p(-5.2, -5.6),
                p(0.8, -5.6),
                p(3.4, -3.0),
                p(3.4, 0.2),
                p(-5.2, 0.2),
            ];
            painter.add(Shape::line(
                vec![p(3.4, -0.4), p(3.4, -3.0), p(0.8, -5.6), p(-5.2, -5.6), p(-5.2, 5.4), p(0.2, 5.4)],
                st,
            ));
            let _ = page;
            painter.add(Shape::line(vec![p(0.8, -5.6), p(0.8, -3.0), p(3.4, -3.0)], fine));
            painter.line_segment([p(1.4, 3.2), p(6.0, 3.2)], st);
            painter.line_segment([p(3.7, 0.9), p(3.7, 5.5)], st);
        }
        Icon::MergePdf => {
            painter.rect_stroke(
                Rect::from_min_max(p(-5.6, -5.4), p(1.4, 2.6)),
                CornerRadius::same(2),
                st,
                StrokeKind::Inside,
            );
            painter.rect_stroke(
                Rect::from_min_max(p(-1.4, -2.4), p(5.6, 5.6)),
                CornerRadius::same(2),
                st,
                StrokeKind::Inside,
            );
        }
        Icon::Crop => {
            painter.add(Shape::line(vec![p(-3.4, -6.0), p(-3.4, 3.4), p(6.0, 3.4)], st));
            painter.add(Shape::line(vec![p(-6.0, -3.4), p(3.4, -3.4), p(3.4, 6.0)], st));
        }
        Icon::Extract => {
            painter.add(Shape::line(
                vec![p(-5.4, 1.0), p(-5.4, 5.4), p(5.4, 5.4), p(5.4, 1.0)],
                st,
            ));
            painter.line_segment([p(0.0, 2.2), p(0.0, -5.4)], st);
            painter.add(Shape::line(vec![p(-2.8, -2.6), p(0.0, -5.4), p(2.8, -2.6)], st));
        }
        Icon::Split => {
            painter.rect_stroke(
                Rect::from_min_max(p(-6.0, -4.8), p(-1.6, 4.8)),
                CornerRadius::same(2),
                st,
                StrokeKind::Inside,
            );
            painter.rect_stroke(
                Rect::from_min_max(p(1.6, -4.8), p(6.0, 4.8)),
                CornerRadius::same(2),
                st,
                StrokeKind::Inside,
            );
            for dy in [-4.5_f32, -1.5, 1.5] {
                painter.line_segment([p(0.0, dy), p(0.0, dy + 1.6)], fine);
            }
        }
        Icon::TextEdit => {
            painter.line_segment([p(-5.0, -4.8), p(5.0, -4.8)], st);
            painter.line_segment([p(0.0, -4.8), p(0.0, 5.2)], st);
            painter.line_segment([p(-2.4, 5.2), p(2.4, 5.2)], st);
            painter.line_segment([p(-5.0, -4.8), p(-5.0, -3.2)], fine);
            painter.line_segment([p(5.0, -4.8), p(5.0, -3.2)], fine);
        }
        Icon::TextBox => {
            painter.rect_stroke(
                Rect::from_min_max(p(-5.8, -4.6), p(5.8, 4.6)),
                CornerRadius::same(2),
                st,
                StrokeKind::Inside,
            );
            painter.line_segment([p(-2.5, -1.8), p(2.5, -1.8)], st);
            painter.line_segment([p(0.0, -1.8), p(0.0, 2.4)], st);
        }
        Icon::Image => {
            painter.rect_stroke(
                Rect::from_min_max(p(-5.8, -4.6), p(5.8, 4.6)),
                CornerRadius::same(2),
                st,
                StrokeKind::Inside,
            );
            painter.circle_filled(p(-2.6, -1.8), 1.05 * u, color);
            painter.add(Shape::line(
                vec![p(-5.0, 3.8), p(-1.4, -0.2), p(1.2, 2.0), p(3.2, -0.4), p(5.0, 3.8)],
                fine,
            ));
        }
        Icon::EditImage => {
            painter.rect_stroke(
                Rect::from_min_max(p(-5.6, -4.8), p(3.6, 4.2)),
                CornerRadius::same(2),
                st,
                StrokeKind::Inside,
            );
            painter.circle_filled(p(-2.8, -2.0), 0.95 * u, color);
            painter.add(Shape::line(vec![p(-4.8, 3.2), p(-1.6, 0.2), p(0.6, 2.0)], fine));
            painter.line_segment([p(1.0, 5.2), p(5.6, 0.6)], st);
            painter.line_segment([p(0.4, 5.6), p(1.4, 4.8)], st);
        }
        Icon::Signature => {
            painter.line_segment([p(-5.6, 4.4), p(5.6, 4.4)], fine);
            painter.add(Shape::line(
                vec![
                    p(-4.8, 1.6),
                    p(-3.2, -3.4),
                    p(-1.6, -3.6),
                    p(-0.4, 1.6),
                    p(1.2, -1.4),
                    p(2.6, -2.0),
                    p(3.8, 0.8),
                    p(5.2, 0.4),
                ],
                st,
            ));
        }
        Icon::Note => {
            let outline = vec![
                p(-5.2, -5.2),
                p(5.2, -5.2),
                p(5.2, 1.8),
                p(1.8, 5.2),
                p(-5.2, 5.2),
            ];
            painter.add(Shape::closed_line(outline, st));
            painter.add(Shape::line(vec![p(1.8, 5.2), p(1.8, 1.8), p(5.2, 1.8)], fine));
            painter.line_segment([p(-2.8, -1.8), p(2.6, -1.8)], fine);
            painter.line_segment([p(-2.8, 0.8), p(0.8, 0.8)], fine);
        }
        Icon::Highlight => {
            let hl = Rect::from_min_max(p(-5.6, -0.6), p(5.6, 4.4));
            painter.rect_filled(hl, CornerRadius::same(2), color.gamma_multiply(0.24));
            painter.rect_stroke(hl, CornerRadius::same(2), st, StrokeKind::Inside);
            painter.add(Shape::line(vec![p(-1.8, -5.2), p(2.4, -0.6)], st));
            painter.line_segment([p(0.4, -5.2), p(3.8, -1.6)], fine);
        }
        Icon::Redact => {
            let box_r = Rect::from_min_max(p(-5.6, -3.6), p(5.6, 3.6));
            painter.rect_filled(box_r, CornerRadius::same(2), color.gamma_multiply(0.25));
            painter.rect_stroke(box_r, CornerRadius::same(2), st, StrokeKind::Inside);
            painter.line_segment([p(-3.4, 0.0), p(3.4, 0.0)], st);
            painter.line_segment([p(-4.0, 2.2), p(4.0, -2.2)], fine);
        }
        Icon::Ocr => {
            for (sx, sy) in [(-1.0_f32, -1.0_f32), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
                painter.add(Shape::line(
                    vec![p(sx * 2.4, sy * 5.6), p(sx * 5.6, sy * 5.6), p(sx * 5.6, sy * 2.4)],
                    st,
                ));
            }
            painter.line_segment([p(-3.0, -1.4), p(3.0, -1.4)], fine);
            painter.line_segment([p(-3.0, 1.4), p(2.0, 1.4)], fine);
        }
        Icon::Compress => {
            painter.line_segment([p(-5.5, -5.5), p(-1.5, -1.5)], st);
            painter.add(Shape::line(vec![p(-1.5, -4.4), p(-1.5, -1.5), p(-4.4, -1.5)], st));
            painter.line_segment([p(5.5, 5.5), p(1.5, 1.5)], st);
            painter.add(Shape::line(vec![p(1.5, 4.4), p(1.5, 1.5), p(4.4, 1.5)], st));
        }
        Icon::Star => {
            let pts: Vec<Pos2> = (0..10)
                .map(|i| {
                    let r = if i % 2 == 0 { 5.7 } else { 2.5 };
                    let a = -std::f32::consts::FRAC_PI_2 + (i as f32) * std::f32::consts::TAU / 10.0;
                    p(a.cos() * r, a.sin() * r)
                })
                .collect();
            painter.add(Shape::closed_line(pts, st));
        }
        Icon::StarFilled => {
            // Gerçek 5 köşeli dolgulu yıldız (üçgen ağı ile kusursuz anti-aliased çizim)
            let pts: Vec<Pos2> = (0..10)
                .map(|i| {
                    let r = if i % 2 == 0 { 5.8 } else { 2.55 };
                    let a = -std::f32::consts::FRAC_PI_2 + (i as f32) * std::f32::consts::TAU / 10.0;
                    p(a.cos() * r, a.sin() * r)
                })
                .collect();
            let mut mesh = egui::Mesh::default();
            mesh.colored_vertex(c, color);
            for pt in &pts {
                mesh.colored_vertex(*pt, color);
            }
            for i in 0..10u32 {
                mesh.add_triangle(0, 1 + i, 1 + ((i + 1) % 10));
            }
            painter.add(Shape::mesh(mesh));
        }
        Icon::ChevronLeft => {
            painter.add(Shape::line(vec![p(2.2, -4.4), p(-2.4, 0.0), p(2.2, 4.4)], st));
        }
        Icon::ChevronRight => {
            painter.add(Shape::line(vec![p(-2.2, -4.4), p(2.4, 0.0), p(-2.2, 4.4)], st));
        }
        Icon::Trash => {
            painter.line_segment([p(-5.0, -3.4), p(5.0, -3.4)], st);
            painter.add(Shape::line(
                vec![p(-2.0, -3.4), p(-2.0, -5.2), p(2.0, -5.2), p(2.0, -3.4)],
                st,
            ));
            painter.rect_stroke(
                Rect::from_min_max(p(-3.8, -3.4), p(3.8, 5.4)),
                CornerRadius::same(2),
                st,
                StrokeKind::Inside,
            );
            painter.line_segment([p(-1.3, -1.2), p(-1.3, 3.2)], fine);
            painter.line_segment([p(1.3, -1.2), p(1.3, 3.2)], fine);
        }
        Icon::Duplicate => {
            painter.rect_stroke(
                Rect::from_min_max(p(-5.2, -5.2), p(2.0, 2.4)),
                CornerRadius::same(2),
                st,
                StrokeKind::Inside,
            );
            painter.rect_stroke(
                Rect::from_min_max(p(-2.0, -2.0), p(5.2, 5.4)),
                CornerRadius::same(2),
                st,
                StrokeKind::Inside,
            );
        }
        Icon::Pen => {
            let body = vec![
                p(-4.6, 4.6),
                p(3.2, -3.2),
                p(5.2, -1.2),
                p(-2.6, 5.6),
                p(-5.4, 5.8),
            ];
            painter.add(Shape::closed_line(body, st));
            painter.line_segment([p(1.6, -1.6), p(3.6, 0.4)], fine);
        }
        Icon::Shape => {
            painter.rect_stroke(
                Rect::from_min_max(p(-5.4, -4.8), p(1.4, 2.0)),
                CornerRadius::same(2),
                st,
                StrokeKind::Inside,
            );
            painter.circle_stroke(p(2.4, 2.4), 3.3 * u, st);
        }
        Icon::Stamp => {
            painter.circle_stroke(p(0.0, -3.2), 2.3 * u, st);
            painter.line_segment([p(0.0, -0.9), p(0.0, 2.0)], st);
            painter.rect_stroke(
                Rect::from_min_max(p(-5.4, 2.0), p(5.4, 5.0)),
                CornerRadius::same(2),
                st,
                StrokeKind::Inside,
            );
        }
        Icon::Watermark => {
            painter.rect_stroke(
                Rect::from_min_max(p(-5.4, -5.4), p(5.4, 5.4)),
                CornerRadius::same(2),
                st,
                StrokeKind::Inside,
            );
            painter.line_segment([p(-3.6, 3.0), p(3.6, -3.0)], st);
            painter.line_segment([p(-0.8, 3.6), p(3.6, -0.4)], fine);
        }
        Icon::PageNumber => {
            painter.rect_stroke(
                Rect::from_min_max(p(-4.8, -5.5), p(4.8, 5.5)),
                CornerRadius::same(2),
                st,
                StrokeKind::Inside,
            );
            painter.line_segment([p(-2.4, -2.2), p(2.4, -2.2)], fine);
            painter.line_segment([p(-2.4, 0.2), p(2.4, 0.2)], fine);
            painter.line_segment([p(-0.6, 3.2), p(2.4, 3.2)], st);
        }
        Icon::Info => {
            painter.circle_stroke(c, 5.6 * u, st);
            painter.circle_filled(p(0.0, -2.4), 0.85 * u, color);
            painter.line_segment([p(0.0, -0.4), p(0.0, 3.2)], st);
        }
        Icon::CopyText => {
            painter.rect_stroke(
                Rect::from_min_max(p(-5.0, -5.2), p(3.6, 4.8)),
                CornerRadius::same(2),
                st,
                StrokeKind::Inside,
            );
            painter.line_segment([p(-2.6, -2.2), p(1.4, -2.2)], fine);
            painter.line_segment([p(-2.6, 0.2), p(1.4, 0.2)], fine);
            painter.line_segment([p(-2.6, 2.6), p(0.2, 2.6)], fine);
        }
        Icon::Compare => {
            painter.rect_stroke(
                Rect::from_min_max(p(-6.0, -5.0), p(-1.2, 5.0)),
                CornerRadius::same(2),
                st,
                StrokeKind::Inside,
            );
            painter.rect_stroke(
                Rect::from_min_max(p(1.2, -5.0), p(6.0, 5.0)),
                CornerRadius::same(2),
                st,
                StrokeKind::Inside,
            );
            painter.line_segment([p(-4.4, -1.8), p(-2.6, -1.8)], fine);
            painter.line_segment([p(-4.4, 1.0), p(-2.6, 1.0)], fine);
            painter.line_segment([p(2.6, -1.8), p(4.4, -1.8)], fine);
            painter.line_segment([p(2.6, 1.0), p(4.4, 1.0)], fine);
        }
        Icon::FormFill => {
            painter.rect_stroke(
                Rect::from_min_max(p(-5.6, -5.6), p(5.6, 5.6)),
                CornerRadius::same(2),
                st,
                StrokeKind::Inside,
            );
            painter.line_segment([p(-3.4, -2.6), p(3.4, -2.6)], fine);
            painter.line_segment([p(-3.4, 0.0), p(3.4, 0.0)], fine);
            painter.rect_stroke(
                Rect::from_min_max(p(-3.4, 2.0), p(-1.0, 4.2)),
                CornerRadius::same(1),
                fine,
                StrokeKind::Inside,
            );
            painter.line_segment([p(0.6, 3.1), p(3.4, 3.1)], fine);
        }
        Icon::Bookmark => {
            let pts = vec![
                p(-4.0, -5.6),
                p(4.0, -5.6),
                p(4.0, 5.4),
                p(0.0, 2.2),
                p(-4.0, 5.4),
            ];
            painter.add(Shape::closed_line(pts, st));
        }
        Icon::Feedback => {
            let bubble = vec![
                p(-5.6, -5.0),
                p(5.6, -5.0),
                p(5.6, 2.6),
                p(0.4, 2.6),
                p(-3.6, 5.4),
                p(-2.6, 2.6),
                p(-5.6, 2.6),
            ];
            painter.add(Shape::closed_line(bubble, st));
            painter.line_segment([p(0.0, -3.0), p(0.0, -0.4)], st);
            painter.circle_filled(p(0.0, 1.1), 0.8 * u, color);
        }
        Icon::ExtractImages => {
            painter.rect_stroke(
                Rect::from_min_max(p(-5.6, -5.4), p(3.8, 2.2)),
                CornerRadius::same(2),
                st,
                StrokeKind::Inside,
            );
            painter.circle_filled(p(-2.8, -2.8), 0.9 * u, color);
            painter.add(Shape::line(vec![p(-4.8, 1.4), p(-1.5, -1.2), p(0.8, 0.8)], fine));
            painter.line_segment([p(3.4, -0.4), p(3.4, 5.4)], st);
            painter.add(Shape::line(vec![p(1.2, 3.2), p(3.4, 5.4), p(5.6, 3.2)], st));
        }
        Icon::Lock => {
            // Asma kilit gövdesi + üst yay (PDF Şifreleme & İzinler)
            painter.rect_stroke(
                Rect::from_min_max(p(-4.8, -0.8), p(4.8, 5.6)),
                CornerRadius::same(2),
                st,
                StrokeKind::Inside,
            );
            let mut shackle = Vec::with_capacity(11);
            shackle.push(p(-2.8, -0.8));
            for i in 0..=8 {
                let a = std::f32::consts::PI + (i as f32 / 8.0) * std::f32::consts::PI;
                shackle.push(p(a.cos() * 2.8, -2.6 + a.sin() * 2.8));
            }
            shackle.push(p(2.8, -0.8));
            painter.add(Shape::line(shackle, st));
            painter.circle_filled(p(0.0, 2.2), 0.9 * u, color);
        }
        Icon::Grid => {
            // 2×2 Sayfa Düzenleyici Izgara simgesi
            for &(x0, y0, x1, y1) in &[
                (-5.4_f32, -5.4_f32, -0.8_f32, -0.8_f32),
                (0.8, -5.4, 5.4, -0.8),
                (-5.4, 0.8, -0.8, 5.4),
                (0.8, 0.8, 5.4, 5.4),
            ] {
                painter.rect_stroke(
                    Rect::from_min_max(p(x0, y0), p(x1, y1)),
                    CornerRadius::same(1),
                    st,
                    StrokeKind::Inside,
                );
            }
        }
    }
}
