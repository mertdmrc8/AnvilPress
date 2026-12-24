//! AnvilPress yerel biçim dönüştürücü (`O(1)` tek ayrıştırma + şeffaf PNG beyaz arka planlı birleştirme):
//! `PDF → DOCX`, `PDF → TXT`, `PDF → PNG (.zip)`, `PDF → JPEG (.zip)` ve `PNG/JPEG → PDF`.

use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::{ColorType, ImageEncoder, ImageFormat};
use lopdf::content::{Content, Operation};
use lopdf::{dictionary, Document, Object, Stream};
use zip::write::SimpleFileOptions;
use zip::{ZipArchive, ZipWriter};

use crate::pdf_engine::{
    compress_pdf_bytes, extract_all_pages_text_from_slice, run_windows_ocr_on_bytes,
    CompressionPreset, PdfWorkspace, RenderEngine,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConversionKind {
    PdfToDocx,
    PdfToTxt,
    PdfToPngZip,
    PdfToJpegZip,
    ImagesToPdf,
}

impl ConversionKind {
    pub const ALL: &'static [ConversionKind] = &[
        ConversionKind::PdfToDocx,
        ConversionKind::PdfToTxt,
        ConversionKind::PdfToPngZip,
        ConversionKind::PdfToJpegZip,
        ConversionKind::ImagesToPdf,
    ];

    pub fn label_tr(self) -> &'static str {
        match self {
            Self::PdfToDocx => "PDF → Belge (.docx)",
            Self::PdfToTxt => "PDF → Düz Metin (.txt)",
            Self::PdfToPngZip => "PDF → PNG Görselleri (.zip)",
            Self::PdfToJpegZip => "PDF → JPEG Görselleri (.zip)",
            Self::ImagesToPdf => "PNG / JPEG Görselleri → PDF (.pdf)",
        }
    }

    pub fn output_ext(self) -> &'static str {
        match self {
            Self::PdfToDocx => "docx",
            Self::PdfToTxt => "txt",
            Self::PdfToPngZip | Self::PdfToJpegZip => "zip",
            Self::ImagesToPdf => "pdf",
        }
    }

    pub fn uses_open_pdf(self) -> bool {
        !matches!(self, Self::ImagesToPdf)
    }
}

#[allow(dead_code)]
pub fn export_pdf_to_txt(ws: &PdfWorkspace, target: &Path) -> Result<(), String> {
    let Some(ref data) = ws.bytes else {
        return Err("Önce bir PDF açın.".to_string());
    };
    export_pdf_bytes_to_txt(data.as_slice(), ws.page_count(), target)
}

pub fn export_pdf_bytes_to_txt(raw: &[u8], page_count: usize, target: &Path) -> Result<(), String> {
    let texts = extract_all_pages_text_from_slice(raw, page_count)?;
    let mut out = String::from("\u{FEFF}");
    for (idx, txt) in texts.iter().enumerate() {
        if idx > 0 {
            out.push_str("\n\x0C\n");
        }
        out.push_str(txt);
    }
    std::fs::write(target, out.as_bytes())
        .map_err(|e| format!("Metin dosyası yazılamadı: {}", e))
}

#[allow(dead_code)]
pub fn export_pdf_to_images_zip(
    ws: &PdfWorkspace,
    target: &Path,
    as_jpeg: bool,
) -> Result<(), String> {
    let Some(ref data) = ws.bytes else {
        return Err("Önce bir PDF açın.".to_string());
    };
    export_pdf_bytes_to_images_zip(Arc::clone(data), ws.page_count(), target, as_jpeg)
}

pub fn export_pdf_bytes_to_images_zip(
    data: Arc<Vec<u8>>,
    page_count: usize,
    target: &Path,
    as_jpeg: bool,
) -> Result<(), String> {
    let mut engine = RenderEngine::default();
    let file = std::fs::File::create(target)
        .map_err(|e| format!("ZIP dosyası oluşturulamadı: {}", e))?;
    let mut zip = ZipWriter::new(file);
    let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let ext = if as_jpeg { "jpg" } else { "png" };

    for idx in 0..page_count {
        let (w, h, rgba) = engine.render_rgba(1, Arc::clone(&data), idx, 1650)?;
        let encoded = if as_jpeg {
            let mut rgb = Vec::with_capacity(w * h * 3);
            for px in rgba.chunks_exact(4) {
                rgb.push(px[0]);
                rgb.push(px[1]);
                rgb.push(px[2]);
            }
            let mut jpg = Vec::new();
            let mut enc = JpegEncoder::new_with_quality(&mut jpg, 90);
            enc.encode(&rgb, w as u32, h as u32, image::ExtendedColorType::Rgb8)
                .map_err(|e| format!("JPEG kodlama hatası: {}", e))?;
            jpg
        } else {
            let mut png = Vec::new();
            let enc = PngEncoder::new(&mut png);
            enc.write_image(&rgba, w as u32, h as u32, ColorType::Rgba8.into())
                .map_err(|e| format!("PNG kodlama hatası: {}", e))?;
            png
        };
        zip.start_file(format!("Sayfa-{:04}.{}", idx + 1, ext), opts)
            .map_err(|e| format!("ZIP girişi oluşturulamadı: {}", e))?;
        zip.write_all(&encoded)
            .map_err(|e| format!("ZIP yazma hatası: {}", e))?;
    }
    zip.finish().map_err(|e| format!("ZIP kapatılamadı: {}", e))?;
    Ok(())
}

/// Şeffaf PNG'leri beyaz arka plan üzerine harmanlayarak (siyah arka plan olmadan!) güvenli PDF üretir.
pub fn export_images_to_pdf(sources: &[PathBuf], target: &Path) -> Result<(), String> {
    if sources.is_empty() {
        return Err("Dönüştürülecek en az bir PNG/JPEG görseli seçin.".to_string());
    }
    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let mut kids: Vec<Object> = Vec::new();

    for src in sources {
        let dyn_img = image::open(src)
            .map_err(|e| format!("Görsel açılamadı ({}): {}", src.display(), e))?;
        let rgba = dyn_img.to_rgba8();
        let (iw, ih) = rgba.dimensions();
        let mut rgb_buf = Vec::with_capacity((iw * ih * 3) as usize);
        for px in rgba.pixels() {
            let a = px[3] as u16;
            let inv = 255 - a;
            rgb_buf.push(((px[0] as u16 * a + 255 * inv) / 255) as u8);
            rgb_buf.push(((px[1] as u16 * a + 255 * inv) / 255) as u8);
            rgb_buf.push(((px[2] as u16 * a + 255 * inv) / 255) as u8);
        }
        let mut jpg = Vec::new();
        let mut enc = JpegEncoder::new_with_quality(&mut jpg, 90);
        enc.encode(&rgb_buf, iw, ih, image::ExtendedColorType::Rgb8)
            .map_err(|e| format!("JPEG kodlanamadı: {}", e))?;

        // PDF 1.5 üst sınırı (14400 pt) içinde güvenli sayfa boyutu hesapla
        let mut pw = (iw as f32 * 72.0 / 144.0).clamp(120.0, 1200.0);
        let mut ph = pw * (ih as f32 / iw.max(1) as f32);
        if ph > 2400.0 {
            let k = 2400.0 / ph;
            pw *= k;
            ph = 2400.0;
        }
        ph = ph.max(72.0);
        pw = pw.max(72.0);

        let img_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => iw as i64,
                "Height" => ih as i64,
                "ColorSpace" => "DeviceRGB",
                "BitsPerComponent" => 8,
                "Filter" => "DCTDecode",
            },
            jpg,
        ));
        let ops = vec![
            Operation::new("q", vec![]),
            Operation::new(
                "cm",
                vec![pw.into(), 0.0.into(), 0.0.into(), ph.into(), 0.0.into(), 0.0.into()],
            ),
            Operation::new("Do", vec![Object::Name(b"Im0".to_vec())]),
            Operation::new("Q", vec![]),
        ];
        let content_bytes = Content { operations: ops }
            .encode()
            .map_err(|e| format!("Sayfa içeriği kodlanamadı: {}", e))?;
        let content_id = doc.add_object(Stream::new(dictionary! {}, content_bytes));
        let res_id = doc.add_object(dictionary! {
            "XObject" => dictionary! { "Im0" => img_id },
        });
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.0.into(), 0.0.into(), pw.into(), ph.into()],
            "Contents" => content_id,
            "Resources" => res_id,
        });
        kids.push(page_id.into());
    }

    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => kids,
            "Count" => sources.len() as i64,
        }),
    );
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);

    let mut out = Vec::new();
    doc.save_to(&mut out)
        .map_err(|e| format!("PDF oluşturulamadı: {}", e))?;
    std::fs::write(target, out).map_err(|e| format!("PDF yazılamadı: {}", e))
}

fn xml_escape(input: &str) -> String {
    let mut s = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => s.push_str("&amp;"),
            '<' => s.push_str("&lt;"),
            '>' => s.push_str("&gt;"),
            '"' => s.push_str("&quot;"),
            c if c == '\t' || c == '\n' || c == '\r' || c >= ' ' => s.push(c),
            _ => {}
        }
    }
    s
}

#[allow(dead_code)]
pub fn export_pdf_to_docx(ws: &PdfWorkspace, target: &Path) -> Result<(), String> {
    let Some(ref data) = ws.bytes else {
        return Err("Önce bir PDF açın.".to_string());
    };
    export_pdf_bytes_to_docx(data.as_slice(), ws.page_count(), target)
}

pub fn export_pdf_bytes_to_docx(
    raw: &[u8],
    page_count: usize,
    target: &Path,
) -> Result<(), String> {
    let texts = extract_all_pages_text_from_slice(raw, page_count)?;
    let mut body = String::new();
    for (idx, text) in texts.iter().enumerate() {
        if idx > 0 {
            body.push_str("<w:p><w:r><w:br w:type=\"page\"/></w:r></w:p>");
        }
        let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
        if lines.is_empty() {
            body.push_str(&format!(
                "<w:p><w:r><w:t>[Sayfa {} — Taranmış görsel içerik; metin için önce OCR çalıştırın]</w:t></w:r></w:p>",
                idx + 1
            ));
        } else {
            for line in lines {
                body.push_str("<w:p><w:r><w:t xml:space=\"preserve\">");
                body.push_str(&xml_escape(line));
                body.push_str("</w:t></w:r></w:p>");
            }
        }
    }

    let doc_xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
         <w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\">\
         <w:body>{}<w:sectPr><w:pgSz w:w=\"11906\" w:h=\"16838\"/></w:sectPr></w:body></w:document>",
        body
    );
    let types_xml = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
        <Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\
        <Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>\
        <Default Extension=\"xml\" ContentType=\"application/xml\"/>\
        <Override PartName=\"/word/document.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml\"/>\
        </Types>";
    let rels_xml = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
        <Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
        <Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"word/document.xml\"/>\
        </Relationships>";

    let mut buf = Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut buf);
        let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (name, data) in [
            ("[Content_Types].xml", types_xml.as_bytes()),
            ("_rels/.rels", rels_xml.as_bytes()),
            ("word/document.xml", doc_xml.as_bytes()),
        ] {
            zip.start_file(name, opts)
                .map_err(|e| format!("DOCX paketi hatası: {}", e))?;
            zip.write_all(data)
                .map_err(|e| format!("DOCX yazma hatası: {}", e))?;
        }
        zip.finish().map_err(|e| format!("DOCX kapatılamadı: {}", e))?;
    }
    std::fs::write(target, buf.into_inner())
        .map_err(|e| format!("DOCX dosyası kaydedilemedi: {}", e))
}

// ═══════════════════════════════════════════════════════════════════════════════
// Masaüstü Sağ Tık Hızlı Dönüştürme Çarkı Motoru (v1.4.0)
// ═══════════════════════════════════════════════════════════════════════════════

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuickTargetKind {
    PdfToDocx,
    PdfToPng,
    PdfToJpg,
    PdfToTxt,
    PdfCompress,
    PdfOcr,
    ImageToPdf,
    ImageToPng,
    ImageToJpg,
    ImageToWebp,
    ImageToBmp,
    ImageToIco,
    TextToPdf,
    TextToDocx,
    TextToTxt,
    TextToHtml,
    DocxToPdf,
    DocxToTxt,
    DocxToHtml,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuickIconKind {
    Docx,
    Pdf,
    Image,
    Text,
    Compress,
    Ocr,
    Html,
}

#[derive(Clone, Copy, Debug)]
pub struct QuickTarget {
    pub kind: QuickTargetKind,
    pub short_label: &'static str,
    pub title_tr: &'static str,
    pub desc_tr: &'static str,
    pub accent_rgb: [u8; 3],
    pub output_ext: &'static str,
    pub suffix: &'static str,
    pub icon: QuickIconKind,
}

/// Dosya uzantısına göre hızlı dönüştürme çarkında gösterilecek akıllı hedefleri döndürür.
pub fn quick_convert_targets_for_path(path: &Path) -> Vec<QuickTarget> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    match ext.as_str() {
        "pdf" => vec![
            QuickTarget {
                kind: QuickTargetKind::PdfToDocx,
                short_label: "DOCX",
                title_tr: "Belgeye Dönüştür",
                desc_tr: "Düzenlenebilir .docx belgesi",
                accent_rgb: [37, 99, 235], // #2563EB
                output_ext: "docx",
                suffix: "",
                icon: QuickIconKind::Docx,
            },
            QuickTarget {
                kind: QuickTargetKind::PdfToPng,
                short_label: "PNG",
                title_tr: "PNG Görsele",
                desc_tr: "Tek sayfa .png, çoklu .zip",
                accent_rgb: [13, 148, 136], // #0D9488
                output_ext: "png",
                suffix: "",
                icon: QuickIconKind::Image,
            },
            QuickTarget {
                kind: QuickTargetKind::PdfToJpg,
                short_label: "JPG",
                title_tr: "JPEG Fotoğrafa",
                desc_tr: "Hafif .jpg veya .zip paketi",
                accent_rgb: [234, 88, 12], // #EA580C
                output_ext: "jpg",
                suffix: "",
                icon: QuickIconKind::Image,
            },
            QuickTarget {
                kind: QuickTargetKind::PdfToTxt,
                short_label: "TXT",
                title_tr: "Düz Metne",
                desc_tr: "UTF-8 metin dışa aktarımı",
                accent_rgb: [8, 145, 178], // #0891B2
                output_ext: "txt",
                suffix: "",
                icon: QuickIconKind::Text,
            },
            QuickTarget {
                kind: QuickTargetKind::PdfCompress,
                short_label: "Sıkıştır",
                title_tr: "PDF Küçült",
                desc_tr: "Boyutu optimize edilmiş PDF",
                accent_rgb: [124, 58, 237], // #7C3AED
                output_ext: "pdf",
                suffix: "_sikistirilmis",
                icon: QuickIconKind::Compress,
            },
            QuickTarget {
                kind: QuickTargetKind::PdfOcr,
                short_label: "OCR",
                title_tr: "Metin Tanı (OCR)",
                desc_tr: "Taranmış PDF'i aranabilir yap",
                accent_rgb: [22, 163, 74], // #16A34A
                output_ext: "pdf",
                suffix: "_ocr",
                icon: QuickIconKind::Ocr,
            },
        ],
        "png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif" | "ico" => {
            let mut out = vec![QuickTarget {
                kind: QuickTargetKind::ImageToPdf,
                short_label: "PDF",
                title_tr: "PDF Belgesi",
                desc_tr: "Görseli tek sayfa PDF yap",
                accent_rgb: [124, 58, 237], // #7C3AED
                output_ext: "pdf",
                suffix: "",
                icon: QuickIconKind::Pdf,
            }];
            if ext != "png" {
                out.push(QuickTarget {
                    kind: QuickTargetKind::ImageToPng,
                    short_label: "PNG",
                    title_tr: "PNG Görsel",
                    desc_tr: "Kayıpsız şeffaf PNG",
                    accent_rgb: [13, 148, 136], // #0D9488
                    output_ext: "png",
                    suffix: "",
                    icon: QuickIconKind::Image,
                });
            }
            if ext != "jpg" && ext != "jpeg" {
                out.push(QuickTarget {
                    kind: QuickTargetKind::ImageToJpg,
                    short_label: "JPG",
                    title_tr: "JPEG Fotoğraf",
                    desc_tr: "Küçük boyutlu .jpg görsel",
                    accent_rgb: [234, 88, 12], // #EA580C
                    output_ext: "jpg",
                    suffix: "",
                    icon: QuickIconKind::Image,
                });
            }
            if ext != "webp" {
                out.push(QuickTarget {
                    kind: QuickTargetKind::ImageToWebp,
                    short_label: "WEBP",
                    title_tr: "WebP Görsel",
                    desc_tr: "Modern web uyumlu görsel",
                    accent_rgb: [37, 99, 235], // #2563EB
                    output_ext: "webp",
                    suffix: "",
                    icon: QuickIconKind::Image,
                });
            }
            if ext != "bmp" {
                out.push(QuickTarget {
                    kind: QuickTargetKind::ImageToBmp,
                    short_label: "BMP",
                    title_tr: "BMP Bitmap",
                    desc_tr: "Sıkıştırmasız Windows bitmap",
                    accent_rgb: [8, 145, 178], // #0891B2
                    output_ext: "bmp",
                    suffix: "",
                    icon: QuickIconKind::Image,
                });
            }
            if ext != "ico" && out.len() < 6 {
                out.push(QuickTarget {
                    kind: QuickTargetKind::ImageToIco,
                    short_label: "ICO",
                    title_tr: "Windows Simgesi",
                    desc_tr: "256×256 masaüstü ikonu",
                    accent_rgb: [217, 119, 6], // #D97706
                    output_ext: "ico",
                    suffix: "",
                    icon: QuickIconKind::Image,
                });
            }
            out.truncate(6);
            out
        }
        "docx" => vec![
            QuickTarget {
                kind: QuickTargetKind::DocxToPdf,
                short_label: "PDF",
                title_tr: "PDF Belgesine",
                desc_tr: "Paylaşıma hazır A4 PDF",
                accent_rgb: [124, 58, 237],
                output_ext: "pdf",
                suffix: "",
                icon: QuickIconKind::Pdf,
            },
            QuickTarget {
                kind: QuickTargetKind::DocxToTxt,
                short_label: "TXT",
                title_tr: "Düz Metne",
                desc_tr: "Biçimsiz UTF-8 metin",
                accent_rgb: [13, 148, 136],
                output_ext: "txt",
                suffix: "",
                icon: QuickIconKind::Text,
            },
            QuickTarget {
                kind: QuickTargetKind::DocxToHtml,
                short_label: "HTML",
                title_tr: "Web Sayfasına",
                desc_tr: "Temiz tarayıcı uyumlu HTML",
                accent_rgb: [234, 88, 12],
                output_ext: "html",
                suffix: "",
                icon: QuickIconKind::Html,
            },
        ],
        "txt" | "md" | "csv" | "log" | "json" | "xml" | "ini" | "yaml" | "yml" | "toml"
        | "html" | "htm" | "rtf" => {
            let mut out = vec![
                QuickTarget {
                    kind: QuickTargetKind::TextToPdf,
                    short_label: "PDF",
                    title_tr: "PDF Belgesine",
                    desc_tr: "Çok sayfalı temiz A4 PDF",
                    accent_rgb: [124, 58, 237],
                    output_ext: "pdf",
                    suffix: "",
                    icon: QuickIconKind::Pdf,
                },
                QuickTarget {
                    kind: QuickTargetKind::TextToDocx,
                    short_label: "DOCX",
                    title_tr: "Belgeye Dönüştür",
                    desc_tr: "Düzenlenebilir .docx dosyası",
                    accent_rgb: [37, 99, 235],
                    output_ext: "docx",
                    suffix: "",
                    icon: QuickIconKind::Docx,
                },
            ];
            if ext != "txt" {
                out.push(QuickTarget {
                    kind: QuickTargetKind::TextToTxt,
                    short_label: "TXT",
                    title_tr: "Düz Metne",
                    desc_tr: "Temiz UTF-8 metin dosyası",
                    accent_rgb: [13, 148, 136],
                    output_ext: "txt",
                    suffix: "",
                    icon: QuickIconKind::Text,
                });
            }
            if ext != "html" && ext != "htm" {
                out.push(QuickTarget {
                    kind: QuickTargetKind::TextToHtml,
                    short_label: "HTML",
                    title_tr: "Web Sayfasına",
                    desc_tr: "Okunabilir stilize HTML",
                    accent_rgb: [234, 88, 12],
                    output_ext: "html",
                    suffix: "",
                    icon: QuickIconKind::Html,
                });
            }
            out
        }
        _ => Vec::new(),
    }
}

/// Mevcut dosyaların üzerine yazmadan aynı klasörde benzersiz çıkış yolu üretir.
pub fn unique_output_path(source: &Path, suffix: &str, ext: &str) -> PathBuf {
    let dir = source.parent().unwrap_or_else(|| Path::new("."));
    let stem = source
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("belge");
    let first = dir.join(format!("{}{}.{}", stem, suffix, ext));
    if !first.exists() {
        return first;
    }
    for n in 2..=9999 {
        let candidate = dir.join(format!("{}{} ({}).{}", stem, suffix, n, ext));
        if !candidate.exists() {
            return candidate;
        }
    }
    dir.join(format!("{}{}_{}.{}", stem, suffix, std::process::id(), ext))
}

fn render_single_pdf_page_image(
    data: Arc<Vec<u8>>,
    target: &Path,
    as_jpeg: bool,
) -> Result<(), String> {
    let mut engine = RenderEngine::default();
    let (w, h, rgba) = engine.render_rgba(1, data, 0, 1800)?;
    if as_jpeg {
        let mut rgb = Vec::with_capacity(w * h * 3);
        for px in rgba.chunks_exact(4) {
            rgb.push(px[0]);
            rgb.push(px[1]);
            rgb.push(px[2]);
        }
        let mut jpg = Vec::new();
        let mut enc = JpegEncoder::new_with_quality(&mut jpg, 92);
        enc.encode(&rgb, w as u32, h as u32, image::ExtendedColorType::Rgb8)
            .map_err(|e| format!("JPEG kodlama hatası: {}", e))?;
        std::fs::write(target, jpg).map_err(|e| format!("JPEG yazılamadı: {}", e))
    } else {
        let mut png = Vec::new();
        let enc = PngEncoder::new(&mut png);
        enc.write_image(&rgba, w as u32, h as u32, ColorType::Rgba8.into())
            .map_err(|e| format!("PNG kodlama hatası: {}", e))?;
        std::fs::write(target, png).map_err(|e| format!("PNG yazılamadı: {}", e))
    }
}

fn convert_image_file(source: &Path, target: &Path, format: ImageFormat) -> Result<(), String> {
    let img = image::open(source)
        .map_err(|e| format!("Görsel açılamadı: {}", e))?;
    match format {
        ImageFormat::Jpeg => {
            let rgba = img.to_rgba8();
            let (iw, ih) = rgba.dimensions();
            let mut rgb = Vec::with_capacity((iw * ih * 3) as usize);
            for px in rgba.pixels() {
                let a = px[3] as u16;
                let inv = 255 - a;
                rgb.push(((px[0] as u16 * a + 255 * inv) / 255) as u8);
                rgb.push(((px[1] as u16 * a + 255 * inv) / 255) as u8);
                rgb.push(((px[2] as u16 * a + 255 * inv) / 255) as u8);
            }
            let mut jpg = Vec::new();
            let mut enc = JpegEncoder::new_with_quality(&mut jpg, 92);
            enc.encode(&rgb, iw, ih, image::ExtendedColorType::Rgb8)
                .map_err(|e| format!("JPEG kodlama hatası: {}", e))?;
            std::fs::write(target, jpg).map_err(|e| format!("JPEG yazılamadı: {}", e))
        }
        ImageFormat::Ico => {
            let resized = if img.width() > 256 || img.height() > 256 {
                img.resize(256, 256, image::imageops::FilterType::Lanczos3)
            } else {
                img
            };
            resized
                .save_with_format(target, ImageFormat::Ico)
                .map_err(|e| format!("ICO kaydedilemedi: {}", e))
        }
        other => img
            .save_with_format(target, other)
            .map_err(|e| format!("Görsel kaydedilemedi: {}", e)),
    }
}

fn decode_xml_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(semi) = s[i..].find(';') {
                let ent = &s[i + 1..i + semi];
                let decoded = match ent {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    "nbsp" => Some(' '),
                    _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                        u32::from_str_radix(&ent[2..], 16)
                            .ok()
                            .and_then(char::from_u32)
                    }
                    _ if ent.starts_with('#') => ent[1..]
                        .parse::<u32>()
                        .ok()
                        .and_then(char::from_u32),
                    _ => None,
                };
                if let Some(ch) = decoded {
                    out.push(ch);
                    i += semi + 1;
                    continue;
                }
            }
        }
        if let Some(ch) = s[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn extract_text_from_docx(path: &Path) -> Result<String, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("DOCX açılamadı: {}", e))?;
    let mut archive =
        ZipArchive::new(file).map_err(|e| format!("Geçersiz DOCX arşivi: {}", e))?;
    let mut xml = String::new();
    archive
        .by_name("word/document.xml")
        .map_err(|_| "DOCX içinde word/document.xml bulunamadı.".to_string())?
        .read_to_string(&mut xml)
        .map_err(|e| format!("DOCX okunamadı: {}", e))?;

    let mut out = String::new();
    let mut in_tag = false;
    let mut tag = String::new();
    let mut buf = String::new();
    for ch in xml.chars() {
        if ch == '<' {
            if !buf.is_empty() {
                out.push_str(&decode_xml_entities(&buf));
                buf.clear();
            }
            in_tag = true;
            tag.clear();
        } else if ch == '>' {
            in_tag = false;
            let t = tag.trim();
            if t == "/w:p" || t.starts_with("w:br") || t == "/w:tr" {
                out.push('\n');
            } else if t.starts_with("w:tab") || t == "/w:tc" {
                out.push('\t');
            }
        } else if in_tag {
            tag.push(ch);
        } else {
            buf.push(ch);
        }
    }
    if !buf.is_empty() {
        out.push_str(&decode_xml_entities(&buf));
    }
    Ok(out)
}

fn strip_html_or_rtf_to_text(path: &Path, raw: &str) -> String {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if ext == "html" || ext == "htm" {
        let mut out = String::with_capacity(raw.len());
        let mut in_tag = false;
        let mut tag = String::new();
        let mut buf = String::new();
        let mut skip_block = false;
        for ch in raw.chars() {
            if ch == '<' {
                if !skip_block && !buf.is_empty() {
                    out.push_str(&decode_xml_entities(&buf));
                }
                buf.clear();
                in_tag = true;
                tag.clear();
            } else if ch == '>' {
                in_tag = false;
                let low = tag.trim().to_ascii_lowercase();
                if low.starts_with("style") || low.starts_with("script") {
                    skip_block = true;
                } else if low.starts_with("/style") || low.starts_with("/script") {
                    skip_block = false;
                } else if matches!(
                    low.split_whitespace().next().unwrap_or(""),
                    "/p" | "br" | "br/" | "/div" | "/li" | "/h1" | "/h2" | "/h3" | "/tr"
                ) {
                    out.push('\n');
                }
            } else if in_tag {
                tag.push(ch);
            } else if !skip_block {
                buf.push(ch);
            }
        }
        if !skip_block && !buf.is_empty() {
            out.push_str(&decode_xml_entities(&buf));
        }
        return out;
    }
    if ext == "rtf" {
        let mut out = String::new();
        let chars: Vec<char> = raw.chars().collect();
        let mut i = 0;
        let mut depth = 0i32;
        while i < chars.len() {
            match chars[i] {
                '{' => {
                    depth += 1;
                    i += 1;
                }
                '}' => {
                    depth = (depth - 1).max(0);
                    i += 1;
                }
                '\\' => {
                    i += 1;
                    if i >= chars.len() {
                        break;
                    }
                    if matches!(chars[i], '\\' | '{' | '}') {
                        out.push(chars[i]);
                        i += 1;
                    } else if chars[i] == '\'' && i + 2 < chars.len() {
                        let hex: String = chars[i + 1..i + 3].iter().collect();
                        if let Ok(b) = u8::from_str_radix(&hex, 16) {
                            out.push(b as char);
                        }
                        i += 3;
                    } else {
                        let mut word = String::new();
                        while i < chars.len() && chars[i].is_ascii_alphabetic() {
                            word.push(chars[i]);
                            i += 1;
                        }
                        if i < chars.len() && (chars[i] == '-' || chars[i].is_ascii_digit()) {
                            i += 1;
                            while i < chars.len() && chars[i].is_ascii_digit() {
                                i += 1;
                            }
                        }
                        if i < chars.len() && chars[i] == ' ' {
                            i += 1;
                        }
                        if word == "par" || word == "line" {
                            out.push('\n');
                        } else if word == "tab" {
                            out.push('\t');
                        }
                    }
                }
                '\r' | '\n' => i += 1,
                c => {
                    if depth <= 2 {
                        out.push(c);
                    }
                    i += 1;
                }
            }
        }
        return out;
    }
    raw.to_string()
}

fn encode_pdf_turkish_winansi(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    for ch in text.chars() {
        let b = match ch {
            '\u{0020}'..='\u{007E}' => ch as u8,
            'Ç' => 0xC7,
            'ç' => 0xE7,
            'Ö' => 0xD6,
            'ö' => 0xF6,
            'Ü' => 0xDC,
            'ü' => 0xFC,
            'Ğ' => 0xD0,
            'ğ' => 0xF0,
            'İ' => 0xDD,
            'ı' => 0xFD,
            'Ş' => 0xDE,
            'ş' => 0xFE,
            '€' => 0x80,
            '–' => 0x96,
            '—' => 0x97,
            '•' => 0x95,
            '“' => 0x93,
            '”' => 0x94,
            '‘' => 0x91,
            '’' => 0x92,
            '\t' => {
                out.extend_from_slice(b"    ");
                continue;
            }
            c if (c as u32) <= 0xFF => c as u8,
            _ => b'?',
        };
        out.push(b);
    }
    out
}

fn wrap_text_lines(text: &str, max_chars: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for raw_line in text.replace("\r\n", "\n").split('\n') {
        if raw_line.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut current = String::new();
        let mut cur_len = 0usize;
        for word in raw_line.split_inclusive(' ') {
            let wlen = word.chars().count();
            if cur_len > 0 && cur_len + wlen > max_chars {
                lines.push(current.trim_end().to_string());
                current.clear();
                cur_len = 0;
            }
            if wlen > max_chars {
                for ch in word.chars() {
                    if cur_len >= max_chars {
                        lines.push(std::mem::take(&mut current));
                        cur_len = 0;
                    }
                    current.push(ch);
                    cur_len += 1;
                }
            } else {
                current.push_str(word);
                cur_len += wlen;
            }
        }
        if !current.is_empty() {
            lines.push(current.trim_end().to_string());
        }
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// Düz metni Türkçe karakter (WinAnsi + AGL /Differences) destekli çok sayfalı A4 PDF 1.4 olarak kaydeder.
pub fn export_plain_text_to_pdf(text: &str, title: &str, target: &Path) -> Result<(), String> {
    let mut doc = Document::with_version("1.4");
    let pages_id = doc.new_object_id();

    let encoding_id = doc.add_object(dictionary! {
        "Type" => "Encoding",
        "BaseEncoding" => "WinAnsiEncoding",
        "Differences" => vec![
            Object::Integer(0xD0), Object::Name(b"Gbreve".to_vec()),
            Object::Integer(0xDD), Object::Name(b"Idotaccent".to_vec()),
            Object::Integer(0xDE), Object::Name(b"Scedilla".to_vec()),
            Object::Integer(0xF0), Object::Name(b"gbreve".to_vec()),
            Object::Integer(0xFD), Object::Name(b"dotlessi".to_vec()),
            Object::Integer(0xFE), Object::Name(b"scedilla".to_vec()),
        ],
    });
    let font_id = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
        "Encoding" => encoding_id,
    });
    let font_bold_id = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica-Bold",
        "Encoding" => encoding_id,
    });

    let wrapped = wrap_text_lines(text, 84);
    let page_w = 595.28_f32;
    let page_h = 841.89_f32;
    let margin_x = 54.0_f32;
    let margin_top = 58.0_f32;
    let margin_bottom = 52.0_f32;
    let line_h = 15.0_f32;
    let lines_per_page = ((page_h - margin_top - margin_bottom - 24.0) / line_h).floor().max(1.0) as usize;
    let total_pages = wrapped.len().div_ceil(lines_per_page).max(1);

    let mut kids: Vec<Object> = Vec::with_capacity(total_pages);
    for (p_idx, chunk) in wrapped.chunks(lines_per_page).enumerate() {
        let mut ops = Vec::new();
        // Üst başlık (1. sayfada dosya adı)
        if p_idx == 0 && !title.is_empty() {
            ops.push(Operation::new("BT", vec![]));
            ops.push(Operation::new(
                "Tf",
                vec![Object::Name(b"F2".to_vec()), 12.5_f32.into()],
            ));
            ops.push(Operation::new(
                "Td",
                vec![margin_x.into(), (page_h - margin_top + 14.0).into()],
            ));
            ops.push(Operation::new(
                "Tj",
                vec![Object::string_literal(encode_pdf_turkish_winansi(title))],
            ));
            ops.push(Operation::new("ET", vec![]));
        }

        // Gövde satırları
        let start_y = if p_idx == 0 && !title.is_empty() {
            page_h - margin_top - 12.0
        } else {
            page_h - margin_top
        };
        ops.push(Operation::new("BT", vec![]));
        ops.push(Operation::new(
            "Tf",
            vec![Object::Name(b"F1".to_vec()), 10.5_f32.into()],
        ));
        ops.push(Operation::new("TL", vec![line_h.into()]));
        ops.push(Operation::new("Td", vec![margin_x.into(), start_y.into()]));
        for (i, line) in chunk.iter().enumerate() {
            if i > 0 {
                ops.push(Operation::new("T*", vec![]));
            }
            if !line.is_empty() {
                ops.push(Operation::new(
                    "Tj",
                    vec![Object::string_literal(encode_pdf_turkish_winansi(line))],
                ));
            }
        }
        ops.push(Operation::new("ET", vec![]));

        // Alt sayfa numarası
        let footer = format!("Sayfa {} / {}", p_idx + 1, total_pages);
        ops.push(Operation::new("BT", vec![]));
        ops.push(Operation::new(
            "Tf",
            vec![Object::Name(b"F1".to_vec()), 8.5_f32.into()],
        ));
        ops.push(Operation::new(
            "Td",
            vec![(page_w * 0.5 - 24.0).into(), 26.0_f32.into()],
        ));
        ops.push(Operation::new(
            "Tj",
            vec![Object::string_literal(encode_pdf_turkish_winansi(&footer))],
        ));
        ops.push(Operation::new("ET", vec![]));

        let content_bytes = Content { operations: ops }
            .encode()
            .map_err(|e| format!("PDF içeriği kodlanamadı: {}", e))?;
        let content_id = doc.add_object(Stream::new(dictionary! {}, content_bytes));
        let res_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id, "F2" => font_bold_id },
        });
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.0.into(), 0.0.into(), page_w.into(), page_h.into()],
            "Contents" => content_id,
            "Resources" => res_id,
        });
        kids.push(page_id.into());
    }

    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => kids,
            "Count" => total_pages as i64,
        }),
    );
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);

    let mut out = Vec::new();
    doc.save_to(&mut out)
        .map_err(|e| format!("PDF oluşturulamadı: {}", e))?;
    std::fs::write(target, out).map_err(|e| format!("PDF yazılamadı: {}", e))
}

fn export_plain_text_to_docx(text: &str, target: &Path) -> Result<(), String> {
    let mut body = String::new();
    for line in text.replace("\r\n", "\n").split('\n') {
        body.push_str("<w:p><w:r><w:t xml:space=\"preserve\">");
        body.push_str(&xml_escape(line));
        body.push_str("</w:t></w:r></w:p>");
    }
    let doc_xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
         <w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\">\
         <w:body>{}<w:sectPr><w:pgSz w:w=\"11906\" w:h=\"16838\"/></w:sectPr></w:body></w:document>",
        body
    );
    let types_xml = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
        <Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\
        <Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>\
        <Default Extension=\"xml\" ContentType=\"application/xml\"/>\
        <Override PartName=\"/word/document.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml\"/>\
        </Types>";
    let rels_xml = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
        <Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
        <Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"word/document.xml\"/>\
        </Relationships>";
    let mut buf = Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut buf);
        let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (name, data) in [
            ("[Content_Types].xml", types_xml.as_bytes()),
            ("_rels/.rels", rels_xml.as_bytes()),
            ("word/document.xml", doc_xml.as_bytes()),
        ] {
            zip.start_file(name, opts)
                .map_err(|e| format!("DOCX paketi hatası: {}", e))?;
            zip.write_all(data)
                .map_err(|e| format!("DOCX yazma hatası: {}", e))?;
        }
        zip.finish().map_err(|e| format!("DOCX kapatılamadı: {}", e))?;
    }
    std::fs::write(target, buf.into_inner())
        .map_err(|e| format!("DOCX kaydedilemedi: {}", e))
}

fn export_plain_text_to_html(text: &str, title: &str, target: &Path) -> Result<(), String> {
    let mut paras = String::new();
    for line in text.replace("\r\n", "\n").split('\n') {
        if line.trim().is_empty() {
            paras.push_str("<p>&nbsp;</p>\n");
        } else {
            paras.push_str("<p>");
            paras.push_str(&xml_escape(line));
            paras.push_str("</p>\n");
        }
    }
    let html = format!(
        "<!DOCTYPE html>\n<html lang=\"tr\">\n<head>\n<meta charset=\"utf-8\">\n<title>{}</title>\n\
         <style>body{{font-family:'Segoe UI',system-ui,sans-serif;max-width:820px;margin:40px auto;padding:0 24px;line-height:1.65;color:#1e293b;background:#f8fafc;}}\
         main{{background:#fff;padding:36px 44px;border-radius:12px;border:1px solid #e2e8f0;}}h1{{font-size:1.35rem;margin-top:0;color:#0f172a;}}p{{margin:0 0 0.7em 0;white-space:pre-wrap;}}</style>\n\
         </head>\n<body><main><h1>{}</h1>\n{}</main></body>\n</html>\n",
        xml_escape(title),
        xml_escape(title),
        paras
    );
    std::fs::write(target, html.as_bytes()).map_err(|e| format!("HTML yazılamadı: {}", e))
}

/// Seçilen çark hedefini kaynak dosyanın yanına yeni dosya olarak dönüştürür ve çıktı yolunu döndürür.
pub fn execute_quick_convert(source: &Path, kind: QuickTargetKind) -> Result<PathBuf, String> {
    if !source.is_file() {
        return Err(format!("Kaynak dosya bulunamadı: {}", source.display()));
    }
    let title = source
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Belge");

    match kind {
        QuickTargetKind::PdfToDocx => {
            let raw = std::fs::read(source).map_err(|e| format!("PDF okunamadı: {}", e))?;
            let page_count = Document::load_mem(&raw)
                .map_err(|e| format!("PDF ayrıştırılamadı: {}", e))?
                .get_pages()
                .len()
                .max(1);
            let out = unique_output_path(source, "", "docx");
            export_pdf_bytes_to_docx(&raw, page_count, &out)?;
            Ok(out)
        }
        QuickTargetKind::PdfToTxt => {
            let raw = std::fs::read(source).map_err(|e| format!("PDF okunamadı: {}", e))?;
            let page_count = Document::load_mem(&raw)
                .map_err(|e| format!("PDF ayrıştırılamadı: {}", e))?
                .get_pages()
                .len()
                .max(1);
            let out = unique_output_path(source, "", "txt");
            export_pdf_bytes_to_txt(&raw, page_count, &out)?;
            Ok(out)
        }
        QuickTargetKind::PdfToPng | QuickTargetKind::PdfToJpg => {
            let as_jpeg = matches!(kind, QuickTargetKind::PdfToJpg);
            let raw = std::fs::read(source).map_err(|e| format!("PDF okunamadı: {}", e))?;
            let page_count = Document::load_mem(&raw)
                .map_err(|e| format!("PDF ayrıştırılamadı: {}", e))?
                .get_pages()
                .len()
                .max(1);
            let data = Arc::new(raw);
            if page_count == 1 {
                let ext = if as_jpeg { "jpg" } else { "png" };
                let out = unique_output_path(source, "", ext);
                render_single_pdf_page_image(data, &out, as_jpeg)?;
                Ok(out)
            } else {
                let suffix = if as_jpeg { "_jpg" } else { "_png" };
                let out = unique_output_path(source, suffix, "zip");
                export_pdf_bytes_to_images_zip(data, page_count, &out, as_jpeg)?;
                Ok(out)
            }
        }
        QuickTargetKind::PdfCompress => {
            let raw = std::fs::read(source).map_err(|e| format!("PDF okunamadı: {}", e))?;
            let compressed = compress_pdf_bytes(&raw, CompressionPreset::Medium)
                .or_else(|_| compress_pdf_bytes(&raw, CompressionPreset::Low))?;
            let out = unique_output_path(source, "_sikistirilmis", "pdf");
            std::fs::write(&out, compressed.0)
                .map_err(|e| format!("Sıkıştırılmış PDF kaydedilemedi: {}", e))?;
            Ok(out)
        }
        QuickTargetKind::PdfOcr => {
            let raw = std::fs::read(source).map_err(|e| format!("PDF okunamadı: {}", e))?;
            let page_count = Document::load_mem(&raw)
                .map_err(|e| format!("PDF ayrıştırılamadı: {}", e))?
                .get_pages()
                .len()
                .max(1);
            let indices: Vec<usize> = (0..page_count).collect();
            let (maybe_bytes, count) = run_windows_ocr_on_bytes(Arc::new(raw), &indices)?;
            let Some(bytes) = maybe_bytes else {
                if count == 0 {
                    return Err("Bu PDF zaten seçilebilir metin içeriyor; ek OCR gerekmiyor.".to_string());
                }
                return Err("OCR çıktısı oluşturulamadı.".to_string());
            };
            let out = unique_output_path(source, "_ocr", "pdf");
            std::fs::write(&out, bytes)
                .map_err(|e| format!("OCR PDF kaydedilemedi: {}", e))?;
            Ok(out)
        }
        QuickTargetKind::ImageToPdf => {
            let out = unique_output_path(source, "", "pdf");
            export_images_to_pdf(&[source.to_path_buf()], &out)?;
            Ok(out)
        }
        QuickTargetKind::ImageToPng => {
            let out = unique_output_path(source, "", "png");
            convert_image_file(source, &out, ImageFormat::Png)?;
            Ok(out)
        }
        QuickTargetKind::ImageToJpg => {
            let out = unique_output_path(source, "", "jpg");
            convert_image_file(source, &out, ImageFormat::Jpeg)?;
            Ok(out)
        }
        QuickTargetKind::ImageToWebp => {
            let out = unique_output_path(source, "", "webp");
            convert_image_file(source, &out, ImageFormat::WebP)?;
            Ok(out)
        }
        QuickTargetKind::ImageToBmp => {
            let out = unique_output_path(source, "", "bmp");
            convert_image_file(source, &out, ImageFormat::Bmp)?;
            Ok(out)
        }
        QuickTargetKind::ImageToIco => {
            let out = unique_output_path(source, "", "ico");
            convert_image_file(source, &out, ImageFormat::Ico)?;
            Ok(out)
        }
        QuickTargetKind::TextToPdf => {
            let raw = std::fs::read_to_string(source)
                .map_err(|e| format!("Metin dosyası okunamadı: {}", e))?;
            let clean = strip_html_or_rtf_to_text(source, &raw);
            let out = unique_output_path(source, "", "pdf");
            export_plain_text_to_pdf(&clean, title, &out)?;
            Ok(out)
        }
        QuickTargetKind::TextToDocx => {
            let raw = std::fs::read_to_string(source)
                .map_err(|e| format!("Metin dosyası okunamadı: {}", e))?;
            let clean = strip_html_or_rtf_to_text(source, &raw);
            let out = unique_output_path(source, "", "docx");
            export_plain_text_to_docx(&clean, &out)?;
            Ok(out)
        }
        QuickTargetKind::TextToTxt => {
            let raw = std::fs::read_to_string(source)
                .map_err(|e| format!("Dosya okunamadı: {}", e))?;
            let clean = strip_html_or_rtf_to_text(source, &raw);
            let out = unique_output_path(source, "", "txt");
            let mut content = String::from("\u{FEFF}");
            content.push_str(&clean);
            std::fs::write(&out, content.as_bytes())
                .map_err(|e| format!("TXT kaydedilemedi: {}", e))?;
            Ok(out)
        }
        QuickTargetKind::TextToHtml => {
            let raw = std::fs::read_to_string(source)
                .map_err(|e| format!("Dosya okunamadı: {}", e))?;
            let clean = strip_html_or_rtf_to_text(source, &raw);
            let out = unique_output_path(source, "", "html");
            export_plain_text_to_html(&clean, title, &out)?;
            Ok(out)
        }
        QuickTargetKind::DocxToPdf => {
            let text = extract_text_from_docx(source)?;
            let out = unique_output_path(source, "", "pdf");
            export_plain_text_to_pdf(&text, title, &out)?;
            Ok(out)
        }
        QuickTargetKind::DocxToTxt => {
            let text = extract_text_from_docx(source)?;
            let out = unique_output_path(source, "", "txt");
            let mut content = String::from("\u{FEFF}");
            content.push_str(&text);
            std::fs::write(&out, content.as_bytes())
                .map_err(|e| format!("TXT kaydedilemedi: {}", e))?;
            Ok(out)
        }
        QuickTargetKind::DocxToHtml => {
            let text = extract_text_from_docx(source)?;
            let out = unique_output_path(source, "", "html");
            export_plain_text_to_html(&text, title, &out)?;
            Ok(out)
        }
    }
}
