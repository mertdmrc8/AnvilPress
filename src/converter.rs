//! AnvilPress yerel biçim dönüştürücü:
//! `PDF → DOCX`, `PDF → TXT`, `PDF → PNG (.zip)`, `PDF → JPEG (.zip)` ve `PNG/JPEG → PDF`.

use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};

use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::{ColorType, ImageEncoder};
use lopdf::content::{Content, Operation};
use lopdf::{dictionary, Document, Object, Stream};
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

use crate::pdf_engine::PdfWorkspace;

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

pub fn export_pdf_to_txt(ws: &PdfWorkspace, target: &Path) -> Result<(), String> {
    if !ws.is_open() {
        return Err("Önce bir PDF açın.".to_string());
    }
    let mut out = String::from("\u{FEFF}");
    for idx in 0..ws.page_count() {
        if idx > 0 {
            out.push_str("\n\x0C\n");
        }
        out.push_str(&ws.extract_page_text(idx));
    }
    std::fs::write(target, out.as_bytes())
        .map_err(|e| format!("Metin dosyası yazılamadı: {}", e))
}

pub fn export_pdf_to_images_zip(
    ws: &PdfWorkspace,
    target: &Path,
    as_jpeg: bool,
) -> Result<(), String> {
    if !ws.is_open() {
        return Err("Önce bir PDF açın.".to_string());
    }
    let mut buf = Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut buf);
        let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        let ext = if as_jpeg { "jpg" } else { "png" };

        for idx in 0..ws.page_count() {
            let (w, h, rgba) = ws.render_page_rgba(idx, 1650)?;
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
    }
    std::fs::write(target, buf.into_inner())
        .map_err(|e| format!("ZIP dosyası kaydedilemedi: {}", e))
}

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
        let rgb = dyn_img.to_rgb8();
        let (iw, ih) = rgb.dimensions();
        let mut jpg = Vec::new();
        let mut enc = JpegEncoder::new_with_quality(&mut jpg, 90);
        enc.encode_image(&rgb)
            .map_err(|e| format!("JPEG kodlanamadı: {}", e))?;

        let pw = (iw as f32 * 72.0 / 144.0).clamp(120.0, 1200.0);
        let ph = pw * (ih as f32 / iw.max(1) as f32);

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

/// Açık PDF sayfalarının metinlerini düzenlenebilir standart `.docx` belgesi olarak dışa aktarır.
pub fn export_pdf_to_docx(ws: &PdfWorkspace, target: &Path) -> Result<(), String> {
    if !ws.is_open() {
        return Err("Önce bir PDF açın.".to_string());
    }
    let mut body = String::new();
    for idx in 0..ws.page_count() {
        if idx > 0 {
            body.push_str("<w:p><w:r><w:br w:type=\"page\"/></w:r></w:p>");
        }
        let text = ws.extract_page_text(idx);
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
