//! AnvilPress yerel biçim dönüştürücü (`O(1)` tek ayrıştırma + şeffaf PNG beyaz arka planlı birleştirme):
//! `PDF → DOCX`, `PDF → TXT`, `PDF → PNG (.zip)`, `PDF → JPEG (.zip)` ve `PNG/JPEG → PDF`.

use std::collections::HashMap;
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::{ColorType, DynamicImage, ImageEncoder, ImageFormat};
use lopdf::content::{Content, Operation};
use lopdf::{dictionary, Document, Object, Stream};
use zip::result::ZipError;
use zip::write::SimpleFileOptions;
use zip::{ZipArchive, ZipWriter};

use crate::pdf_engine::{
    checked_rgb_len, commit_staged_file, compress_pdf_bytes, compress_pdf_bytes_batch,
    extract_all_pages_text_from_slice, merge_pdf_files_to_path, pdf_page_count_from_slice,
    run_windows_ocr_on_bytes, safe_image_limits, write_bytes_atomic, CompressionPreset,
    PdfWorkspace, RenderEngine,
};

const MAX_XML_BYTES: u64 = 32 * 1024 * 1024;
const MAX_XLSX_COLS: usize = 16_384;
const MAX_XLSX_CELLS: usize = 500_000;
const MAX_XLSX_SHEETS: usize = 128;
const MAX_EXPORT_PDF_PAGES: usize = 500;
static MERGE_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn open_image_safe(src: &Path) -> Result<DynamicImage, String> {
    let mut dim_reader = image::ImageReader::open(src)
        .map_err(|e| format!("Görsel açılamadı ({}): {}", src.display(), e))?
        .with_guessed_format()
        .map_err(|e| format!("Görsel biçimi belirlenemedi ({}): {}", src.display(), e))?;
    dim_reader.limits(safe_image_limits());
    let (w, h) = dim_reader
        .into_dimensions()
        .map_err(|e| format!("Görsel boyutları okunamadı ({}): {}", src.display(), e))?;
    let _ = checked_rgb_len(w, h)?;

    let mut reader = image::ImageReader::open(src)
        .map_err(|e| format!("Görsel açılamadı ({}): {}", src.display(), e))?
        .with_guessed_format()
        .map_err(|e| format!("Görsel biçimi belirlenemedi ({}): {}", src.display(), e))?;
    reader.limits(safe_image_limits());
    reader
        .decode()
        .map_err(|e| format!("Görsel çözümlenemedi ({}): {}", src.display(), e))
}

fn read_zip_entry_to_string_capped<R: Read>(mut reader: R, label: &str) -> Result<String, String> {
    let mut buf = Vec::new();
    reader
        .by_ref()
        .take(MAX_XML_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("{} okunamadı: {}", label, e))?;
    if buf.len() as u64 > MAX_XML_BYTES {
        return Err(format!(
            "{} maksimum güvenli boyutu (32 MiB) aşıyor.",
            label
        ));
    }
    String::from_utf8(buf).map_err(|e| format!("{} geçersiz UTF-8: {}", label, e))
}

fn cp1254_byte_to_char(b: u8) -> char {
    match b {
        0x00..=0x7F => b as char,
        0x80 => '\u{20AC}', // €
        0x82 => '\u{201A}', // ‚
        0x83 => '\u{0192}', // ƒ
        0x84 => '\u{201E}', // „
        0x85 => '\u{2026}', // …
        0x86 => '\u{2020}', // †
        0x87 => '\u{2021}', // ‡
        0x88 => '\u{02C6}', // ˆ
        0x89 => '\u{2030}', // ‰
        0x8A => '\u{0160}', // Š
        0x8B => '\u{2039}', // ‹
        0x8C => '\u{0152}', // Œ
        0x91 => '\u{2018}', // ‘
        0x92 => '\u{2019}', // ’
        0x93 => '\u{201C}', // “
        0x94 => '\u{201D}', // ”
        0x95 => '\u{2022}', // •
        0x96 => '\u{2013}', // –
        0x97 => '\u{2014}', // —
        0x98 => '\u{02DC}', // ˜
        0x99 => '\u{2122}', // ™
        0x9A => '\u{0161}', // š
        0x9B => '\u{203A}', // ›
        0x9C => '\u{0153}', // œ
        0x9F => '\u{0178}', // Ÿ
        0x81 | 0x8D | 0x8E | 0x8F | 0x90 | 0x9D | 0x9E => '\u{FFFD}',
        0xD0 => 'Ğ',
        0xDD => 'İ',
        0xDE => 'Ş',
        0xF0 => 'ğ',
        0xFD => 'ı',
        0xFE => 'ş',
        other => other as char,
    }
}

pub(crate) fn decode_text_bytes_turkish(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        if let Ok(s) = std::str::from_utf8(rest) {
            return s.to_string();
        }
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let u16s = rest
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]));
        return char::decode_utf16(u16s)
            .map(|r| r.unwrap_or('\u{FFFD}'))
            .collect();
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let u16s = rest
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]));
        return char::decode_utf16(u16s)
            .map(|r| r.unwrap_or('\u{FFFD}'))
            .collect();
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    bytes.iter().map(|&b| cp1254_byte_to_char(b)).collect()
}

const MAX_TEXT_BYTES: u64 = 32 * 1024 * 1024;

pub(crate) fn read_text_file_turkish(path: &Path) -> Result<String, String> {
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.len() > MAX_TEXT_BYTES {
            return Err(format!(
                "Metin dosyası maksimum güvenli boyutu (32 MiB) aşıyor ({:.1} MiB): {}",
                meta.len() as f64 / (1024.0 * 1024.0),
                path.display()
            ));
        }
    }
    let file = std::fs::File::open(path)
        .map_err(|e| format!("Metin dosyası okunamadı ({}): {}", path.display(), e))?;
    let mut bytes = Vec::new();
    file.take(MAX_TEXT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Metin dosyası okunamadı ({}): {}", path.display(), e))?;
    if bytes.len() as u64 > MAX_TEXT_BYTES {
        return Err(format!(
            "Metin dosyası maksimum güvenli boyutu (32 MiB) aşıyor: {}",
            path.display()
        ));
    }
    Ok(decode_text_bytes_turkish(&bytes))
}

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
    write_bytes_atomic(target, out.as_bytes())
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
    export_pdf_bytes_to_images_zip_with_quality(data, page_count, target, as_jpeg, 90)
}

pub fn export_pdf_bytes_to_images_zip_with_quality(
    data: Arc<Vec<u8>>,
    page_count: usize,
    target: &Path,
    as_jpeg: bool,
    jpeg_quality: u8,
) -> Result<(), String> {
    let quality = jpeg_quality.clamp(40, 100);
    let mut engine = RenderEngine::default();
    let seq = MERGE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = target.with_file_name(format!(".apzip{}_{}.tmp", std::process::id(), seq));

    let write_res: Result<(), String> = (|| {
        let file = std::fs::File::create(&tmp)
            .map_err(|e| format!("ZIP dosyası oluşturulamadı: {}", e))?;
        let mut zip = ZipWriter::new(file);
        let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        let ext = if as_jpeg { "jpg" } else { "png" };

        for idx in 0..page_count {
            let (w, h, rgba) = engine.render_rgba(1, Arc::clone(&data), idx, 1650)?;
            let encoded = if as_jpeg {
                let rgb_len = w
                    .checked_mul(h)
                    .and_then(|px| px.checked_mul(3))
                    .ok_or_else(|| "Görsel boyutu bellek sınırını aşıyor.".to_string())?;
                let mut rgb = Vec::with_capacity(rgb_len);
                for px in rgba.chunks_exact(4) {
                    rgb.push(px[0]);
                    rgb.push(px[1]);
                    rgb.push(px[2]);
                }
                let mut jpg = Vec::new();
                let mut enc = JpegEncoder::new_with_quality(&mut jpg, quality);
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
        let finished_file = zip.finish().map_err(|e| format!("ZIP kapatılamadı: {}", e))?;
        finished_file
            .sync_all()
            .map_err(|e| format!("ZIP diske eşitlenemedi: {}", e))?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }

    // Geçici ZIP diske eşitlendi; hedefi önceden silmeden MoveFileExW ile atomik olarak taşı
    commit_staged_file(&tmp, target)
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
        let dyn_img = open_image_safe(src)?;
        let rgba = dyn_img.to_rgba8();
        let (iw, ih) = rgba.dimensions();
        let (_, rgb_len) = checked_rgb_len(iw, ih)?;
        let mut rgb_buf = Vec::with_capacity(rgb_len);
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
    write_bytes_atomic(target, &out).map_err(|e| format!("PDF yazılamadı: {}", e))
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
    write_bytes_atomic(target, &buf.into_inner())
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
    PdfToHtml,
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
    CsvToXlsx,
    DocxToPdf,
    DocxToTxt,
    DocxToHtml,
    XlsxToPdf,
    XlsxToCsv,
    XlsxToHtml,
    XlsxToDocx,
    XlsxToTxt,
    XlsxToJson,
    // Toplu (çoklu dosya) radyal çark işlemleri (v1.5.0)
    BatchMergePdfs,
    BatchCompressPdfs,
    BatchPdfsToPng,
    BatchPdfsToJpg,
    BatchPdfsToTxt,
    BatchPdfsToDocx,
    BatchPdfsToHtml,
    BatchImagesToPdf,
    BatchImagesToPng,
    BatchImagesToJpg,
    BatchImagesToWebp,
    BatchImagesToBmp,
    BatchConvertToPdf,
    BatchMergeAllToPdf,
    BatchToTxt,
    BatchToHtml,
}

impl QuickTargetKind {
    pub fn as_settings_key(self) -> &'static str {
        match self {
            Self::PdfToDocx => "PdfToDocx",
            Self::PdfToPng => "PdfToPng",
            Self::PdfToJpg => "PdfToJpg",
            Self::PdfToTxt => "PdfToTxt",
            Self::PdfToHtml => "PdfToHtml",
            Self::PdfCompress => "PdfCompress",
            Self::PdfOcr => "PdfOcr",
            Self::ImageToPdf => "ImageToPdf",
            Self::ImageToPng => "ImageToPng",
            Self::ImageToJpg => "ImageToJpg",
            Self::ImageToWebp => "ImageToWebp",
            Self::ImageToBmp => "ImageToBmp",
            Self::ImageToIco => "ImageToIco",
            Self::TextToPdf => "TextToPdf",
            Self::TextToDocx => "TextToDocx",
            Self::TextToTxt => "TextToTxt",
            Self::TextToHtml => "TextToHtml",
            Self::CsvToXlsx => "CsvToXlsx",
            Self::DocxToPdf => "DocxToPdf",
            Self::DocxToTxt => "DocxToTxt",
            Self::DocxToHtml => "DocxToHtml",
            Self::XlsxToPdf => "XlsxToPdf",
            Self::XlsxToCsv => "XlsxToCsv",
            Self::XlsxToHtml => "XlsxToHtml",
            Self::XlsxToDocx => "XlsxToDocx",
            Self::XlsxToTxt => "XlsxToTxt",
            Self::XlsxToJson => "XlsxToJson",
            Self::BatchMergePdfs => "BatchMergePdfs",
            Self::BatchCompressPdfs => "BatchCompressPdfs",
            Self::BatchPdfsToPng => "BatchPdfsToPng",
            Self::BatchPdfsToJpg => "BatchPdfsToJpg",
            Self::BatchPdfsToTxt => "BatchPdfsToTxt",
            Self::BatchPdfsToDocx => "BatchPdfsToDocx",
            Self::BatchPdfsToHtml => "BatchPdfsToHtml",
            Self::BatchImagesToPdf => "BatchImagesToPdf",
            Self::BatchImagesToPng => "BatchImagesToPng",
            Self::BatchImagesToJpg => "BatchImagesToJpg",
            Self::BatchImagesToWebp => "BatchImagesToWebp",
            Self::BatchImagesToBmp => "BatchImagesToBmp",
            Self::BatchConvertToPdf => "BatchConvertToPdf",
            Self::BatchMergeAllToPdf => "BatchMergeAllToPdf",
            Self::BatchToTxt => "BatchToTxt",
            Self::BatchToHtml => "BatchToHtml",
        }
    }

    pub fn from_settings_key(key: &str) -> Option<Self> {
        match key.trim() {
            "PdfToDocx" => Some(Self::PdfToDocx),
            "PdfToPng" => Some(Self::PdfToPng),
            "PdfToJpg" => Some(Self::PdfToJpg),
            "PdfToTxt" => Some(Self::PdfToTxt),
            "PdfToHtml" => Some(Self::PdfToHtml),
            "PdfCompress" => Some(Self::PdfCompress),
            "PdfOcr" => Some(Self::PdfOcr),
            "ImageToPdf" => Some(Self::ImageToPdf),
            "ImageToPng" => Some(Self::ImageToPng),
            "ImageToJpg" => Some(Self::ImageToJpg),
            "ImageToWebp" => Some(Self::ImageToWebp),
            "ImageToBmp" => Some(Self::ImageToBmp),
            "ImageToIco" => Some(Self::ImageToIco),
            "TextToPdf" => Some(Self::TextToPdf),
            "TextToDocx" => Some(Self::TextToDocx),
            "TextToTxt" => Some(Self::TextToTxt),
            "TextToHtml" => Some(Self::TextToHtml),
            "CsvToXlsx" => Some(Self::CsvToXlsx),
            "DocxToPdf" => Some(Self::DocxToPdf),
            "DocxToTxt" => Some(Self::DocxToTxt),
            "DocxToHtml" => Some(Self::DocxToHtml),
            "XlsxToPdf" => Some(Self::XlsxToPdf),
            "XlsxToCsv" => Some(Self::XlsxToCsv),
            "XlsxToHtml" => Some(Self::XlsxToHtml),
            "XlsxToDocx" => Some(Self::XlsxToDocx),
            "XlsxToTxt" => Some(Self::XlsxToTxt),
            "XlsxToJson" => Some(Self::XlsxToJson),
            "BatchMergePdfs" => Some(Self::BatchMergePdfs),
            "BatchCompressPdfs" => Some(Self::BatchCompressPdfs),
            "BatchPdfsToPng" => Some(Self::BatchPdfsToPng),
            "BatchPdfsToJpg" => Some(Self::BatchPdfsToJpg),
            "BatchPdfsToTxt" => Some(Self::BatchPdfsToTxt),
            "BatchPdfsToDocx" => Some(Self::BatchPdfsToDocx),
            "BatchPdfsToHtml" => Some(Self::BatchPdfsToHtml),
            "BatchImagesToPdf" => Some(Self::BatchImagesToPdf),
            "BatchImagesToPng" => Some(Self::BatchImagesToPng),
            "BatchImagesToJpg" => Some(Self::BatchImagesToJpg),
            "BatchImagesToWebp" => Some(Self::BatchImagesToWebp),
            "BatchImagesToBmp" => Some(Self::BatchImagesToBmp),
            "BatchConvertToPdf" => Some(Self::BatchConvertToPdf),
            "BatchMergeAllToPdf" => Some(Self::BatchMergeAllToPdf),
            "BatchToTxt" => Some(Self::BatchToTxt),
            "BatchToHtml" => Some(Self::BatchToHtml),
            _ => None,
        }
    }
}

/// Hızlı Dönüştürme Çarkı kalite ve hedef klasör profili (v1.11.0).
#[derive(Clone, Debug)]
pub struct QuickConvertOptions {
    pub jpeg_quality: u8,
    pub compress_preset: CompressionPreset,
    pub output_subfolder: Option<String>,
}

impl Default for QuickConvertOptions {
    fn default() -> Self {
        Self {
            jpeg_quality: 90,
            compress_preset: CompressionPreset::Medium,
            output_subfolder: None,
        }
    }
}

impl QuickConvertOptions {
    pub fn from_settings(settings: &crate::settings::PressSettings) -> Self {
        let compress_preset = match settings.quick_wheel_compress_preset {
            0 => CompressionPreset::Low,
            2 => CompressionPreset::High,
            _ => CompressionPreset::Medium,
        };
        let output_subfolder = if settings.quick_wheel_use_subfolder {
            Some(sanitize_subfolder_name(&settings.quick_wheel_subfolder_name))
        } else {
            None
        };
        Self {
            jpeg_quality: settings.quick_wheel_jpeg_quality.clamp(40, 100),
            compress_preset,
            output_subfolder,
        }
    }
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
    Table,
    Merge,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchFileCategory {
    AllPdfs,
    AllImages,
    MixedOrDocs,
}

#[derive(Clone, Debug)]
pub struct BatchConvertResult {
    pub primary_output: PathBuf,
    #[allow(dead_code)]
    pub outputs: Vec<PathBuf>,
    pub summary: String,
    pub failed_count: usize,
    pub error_details: Vec<String>,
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
        "xlsx" | "xlsm" => vec![
            QuickTarget {
                kind: QuickTargetKind::XlsxToPdf,
                short_label: "PDF",
                title_tr: "PDF Tablosuna",
                desc_tr: "Stilli A4 tablo PDF",
                accent_rgb: [124, 58, 237], // #7C3AED
                output_ext: "pdf",
                suffix: "",
                icon: QuickIconKind::Pdf,
            },
            QuickTarget {
                kind: QuickTargetKind::XlsxToCsv,
                short_label: "CSV",
                title_tr: "CSV Tablosuna",
                desc_tr: "UTF-8 virgüllü tablo",
                accent_rgb: [22, 163, 74], // #16A34A
                output_ext: "csv",
                suffix: "",
                icon: QuickIconKind::Table,
            },
            QuickTarget {
                kind: QuickTargetKind::XlsxToHtml,
                short_label: "HTML",
                title_tr: "HTML Tablosuna",
                desc_tr: "Tarayıcı uyumlu tablo",
                accent_rgb: [234, 88, 12], // #EA580C
                output_ext: "html",
                suffix: "",
                icon: QuickIconKind::Html,
            },
            QuickTarget {
                kind: QuickTargetKind::XlsxToDocx,
                short_label: "DOCX",
                title_tr: "Belge Tablosuna",
                desc_tr: "Tablolu .docx belgesi",
                accent_rgb: [37, 99, 235], // #2563EB
                output_ext: "docx",
                suffix: "",
                icon: QuickIconKind::Docx,
            },
            QuickTarget {
                kind: QuickTargetKind::XlsxToTxt,
                short_label: "TXT",
                title_tr: "Düz Metne",
                desc_tr: "Sekmeli UTF-8 metin",
                accent_rgb: [8, 145, 178], // #0891B2
                output_ext: "txt",
                suffix: "",
                icon: QuickIconKind::Text,
            },
            QuickTarget {
                kind: QuickTargetKind::XlsxToJson,
                short_label: "JSON",
                title_tr: "JSON Verisine",
                desc_tr: "Yapılandırılmış JSON",
                accent_rgb: [217, 119, 6], // #D97706
                output_ext: "json",
                suffix: "",
                icon: QuickIconKind::Html,
            },
        ],
        "csv" | "tsv" => vec![
            QuickTarget {
                kind: QuickTargetKind::CsvToXlsx,
                short_label: "XLSX",
                title_tr: "Çalışma Kitabına",
                desc_tr: "Standart .xlsx tablo",
                accent_rgb: [22, 163, 74], // #16A34A
                output_ext: "xlsx",
                suffix: "",
                icon: QuickIconKind::Table,
            },
            QuickTarget {
                kind: QuickTargetKind::TextToPdf,
                short_label: "PDF",
                title_tr: "PDF Tablosuna",
                desc_tr: "Stilli A4 tablo PDF",
                accent_rgb: [124, 58, 237],
                output_ext: "pdf",
                suffix: "",
                icon: QuickIconKind::Pdf,
            },
            QuickTarget {
                kind: QuickTargetKind::TextToDocx,
                short_label: "DOCX",
                title_tr: "Belgeye Dönüştür",
                desc_tr: "Düzenlenebilir .docx",
                accent_rgb: [37, 99, 235],
                output_ext: "docx",
                suffix: "",
                icon: QuickIconKind::Docx,
            },
            QuickTarget {
                kind: QuickTargetKind::TextToHtml,
                short_label: "HTML",
                title_tr: "Web Sayfasına",
                desc_tr: "Tarayıcı uyumlu HTML",
                accent_rgb: [234, 88, 12],
                output_ext: "html",
                suffix: "",
                icon: QuickIconKind::Html,
            },
        ],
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
        "txt" | "md" | "log" | "json" | "xml" | "ini" | "yaml" | "yml" | "toml"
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

fn file_ext_lower(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default()
}

fn is_image_ext(ext: &str) -> bool {
    matches!(ext, "png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif" | "ico")
}

/// Çoklu dosya listesini akıllı toplu işlem grubuna ayırır.
pub fn classify_batch_files(paths: &[PathBuf]) -> BatchFileCategory {
    if !paths.is_empty() && paths.iter().all(|p| file_ext_lower(p) == "pdf") {
        BatchFileCategory::AllPdfs
    } else if !paths.is_empty() && paths.iter().all(|p| is_image_ext(&file_ext_lower(p))) {
        BatchFileCategory::AllImages
    } else {
        BatchFileCategory::MixedOrDocs
    }
}

/// Merkez rozetinde gösterilecek tür özeti (ör. `"3 PDF"`, `"5 Görsel"`, `"4 Karma"`).
pub fn batch_summary_label(paths: &[PathBuf]) -> String {
    let n = paths.len();
    match classify_batch_files(paths) {
        BatchFileCategory::AllPdfs => format!("{} PDF", n),
        BatchFileCategory::AllImages => format!("{} Görsel", n),
        BatchFileCategory::MixedOrDocs => format!("{} Karma", n),
    }
}

/// Tek veya çoklu dosya listesi için radyal çark dilimlerini döndürür.
/// Tek dosyada mevcut hızlı tekli davranış birebir korunur; 2+ dosyada akıllı toplu işlemler açılır.
pub fn quick_convert_targets_for_paths(paths: &[PathBuf]) -> Vec<QuickTarget> {
    match paths.len() {
        0 => Vec::new(),
        1 => quick_convert_targets_for_path(&paths[0]),
        _ => match classify_batch_files(paths) {
            BatchFileCategory::AllPdfs => vec![
                QuickTarget {
                    kind: QuickTargetKind::BatchMergePdfs,
                    short_label: "Birleştir",
                    title_tr: "Tek PDF Birleştir",
                    desc_tr: "Tüm PDF'leri tek dosyada birleştir",
                    accent_rgb: [124, 58, 237], // #7C3AED
                    output_ext: "pdf",
                    suffix: "_birlestirilmis",
                    icon: QuickIconKind::Merge,
                },
                QuickTarget {
                    kind: QuickTargetKind::BatchCompressPdfs,
                    short_label: "Sıkıştır",
                    title_tr: "Toplu Sıkıştır",
                    desc_tr: "Her PDF'in boyutunu küçült",
                    accent_rgb: [147, 51, 234], // #9333EA
                    output_ext: "pdf",
                    suffix: "_sikistirilmis",
                    icon: QuickIconKind::Compress,
                },
                QuickTarget {
                    kind: QuickTargetKind::BatchPdfsToPng,
                    short_label: "PNG",
                    title_tr: "Toplu PNG",
                    desc_tr: "Tüm PDF'leri PNG görsele çevir",
                    accent_rgb: [13, 148, 136], // #0D9488
                    output_ext: "png",
                    suffix: "",
                    icon: QuickIconKind::Image,
                },
                QuickTarget {
                    kind: QuickTargetKind::BatchPdfsToJpg,
                    short_label: "JPG",
                    title_tr: "Toplu JPG",
                    desc_tr: "Tüm PDF'leri JPEG görsele çevir",
                    accent_rgb: [234, 88, 12], // #EA580C
                    output_ext: "jpg",
                    suffix: "",
                    icon: QuickIconKind::Image,
                },
                QuickTarget {
                    kind: QuickTargetKind::BatchPdfsToTxt,
                    short_label: "TXT",
                    title_tr: "Toplu TXT",
                    desc_tr: "Tüm PDF'lerden düz metin çıkar",
                    accent_rgb: [8, 145, 178], // #0891B2
                    output_ext: "txt",
                    suffix: "",
                    icon: QuickIconKind::Text,
                },
                QuickTarget {
                    kind: QuickTargetKind::BatchPdfsToDocx,
                    short_label: "DOCX",
                    title_tr: "Toplu DOCX",
                    desc_tr: "Tüm PDF'leri .docx belgesine çevir",
                    accent_rgb: [37, 99, 235], // #2563EB
                    output_ext: "docx",
                    suffix: "",
                    icon: QuickIconKind::Docx,
                },
                QuickTarget {
                    kind: QuickTargetKind::BatchPdfsToHtml,
                    short_label: "HTML",
                    title_tr: "Toplu HTML",
                    desc_tr: "Tüm PDF'leri HTML sayfasına çevir",
                    accent_rgb: [217, 119, 6], // #D97706
                    output_ext: "html",
                    suffix: "",
                    icon: QuickIconKind::Html,
                },
            ],
            BatchFileCategory::AllImages => vec![
                QuickTarget {
                    kind: QuickTargetKind::BatchImagesToPdf,
                    short_label: "Tek PDF",
                    title_tr: "Tek PDF Oluştur",
                    desc_tr: "Tüm görsellerden çok sayfalı PDF",
                    accent_rgb: [124, 58, 237], // #7C3AED
                    output_ext: "pdf",
                    suffix: "_gorseller",
                    icon: QuickIconKind::Pdf,
                },
                QuickTarget {
                    kind: QuickTargetKind::BatchImagesToPng,
                    short_label: "PNG",
                    title_tr: "Toplu PNG",
                    desc_tr: "Tüm görselleri kayıpsız PNG yap",
                    accent_rgb: [13, 148, 136], // #0D9488
                    output_ext: "png",
                    suffix: "",
                    icon: QuickIconKind::Image,
                },
                QuickTarget {
                    kind: QuickTargetKind::BatchImagesToJpg,
                    short_label: "JPG",
                    title_tr: "Toplu JPG",
                    desc_tr: "Tüm görselleri hafif JPEG yap",
                    accent_rgb: [234, 88, 12], // #EA580C
                    output_ext: "jpg",
                    suffix: "",
                    icon: QuickIconKind::Image,
                },
                QuickTarget {
                    kind: QuickTargetKind::BatchImagesToWebp,
                    short_label: "WebP",
                    title_tr: "Toplu WebP",
                    desc_tr: "Tüm görselleri modern WebP yap",
                    accent_rgb: [37, 99, 235], // #2563EB
                    output_ext: "webp",
                    suffix: "",
                    icon: QuickIconKind::Image,
                },
                QuickTarget {
                    kind: QuickTargetKind::BatchImagesToBmp,
                    short_label: "BMP",
                    title_tr: "Toplu BMP",
                    desc_tr: "Tüm görselleri BMP bitmap yap",
                    accent_rgb: [8, 145, 178], // #0891B2
                    output_ext: "bmp",
                    suffix: "",
                    icon: QuickIconKind::Image,
                },
            ],
            BatchFileCategory::MixedOrDocs => vec![
                QuickTarget {
                    kind: QuickTargetKind::BatchConvertToPdf,
                    short_label: "Toplu PDF",
                    title_tr: "Toplu PDF Dönüştür",
                    desc_tr: "Her dosyayı ayrı PDF'ye çevir",
                    accent_rgb: [37, 99, 235], // #2563EB
                    output_ext: "pdf",
                    suffix: "",
                    icon: QuickIconKind::Pdf,
                },
                QuickTarget {
                    kind: QuickTargetKind::BatchMergeAllToPdf,
                    short_label: "Birleştir",
                    title_tr: "Tek PDF Birleştir",
                    desc_tr: "Tüm dosyaları tek PDF'de topla",
                    accent_rgb: [124, 58, 237], // #7C3AED
                    output_ext: "pdf",
                    suffix: "_birlestirilmis",
                    icon: QuickIconKind::Merge,
                },
                QuickTarget {
                    kind: QuickTargetKind::BatchToTxt,
                    short_label: "TXT",
                    title_tr: "Toplu TXT",
                    desc_tr: "Tüm belgelerden metin çıkar",
                    accent_rgb: [13, 148, 136], // #0D9488
                    output_ext: "txt",
                    suffix: "",
                    icon: QuickIconKind::Text,
                },
                QuickTarget {
                    kind: QuickTargetKind::BatchToHtml,
                    short_label: "HTML",
                    title_tr: "Toplu HTML",
                    desc_tr: "Tüm belgeleri HTML'ye çevir",
                    accent_rgb: [234, 88, 12], // #EA580C
                    output_ext: "html",
                    suffix: "",
                    icon: QuickIconKind::Html,
                },
            ],
        },
    }
}

fn is_windows_reserved_device_name(name: &str) -> bool {
    let base = name.split('.').next().unwrap_or("").trim_end();
    let upper = base.to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") {
        return true;
    }
    let bytes = upper.as_bytes();
    bytes.len() == 4
        && (bytes.starts_with(b"COM") || bytes.starts_with(b"LPT"))
        && matches!(bytes[3], b'0'..=b'9')
}

/// Alt klasör adını yol geçişi (`..`, `/`, `\`), Windows ayrılmış aygıt adları ve geçersiz karakterlerden arındırır.
pub fn sanitize_subfolder_name(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_control()
            || matches!(
                ch,
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'
            )
        {
            continue;
        }
        cleaned.push(ch);
    }
    let cleaned = cleaned.replace("..", "");
    let trimmed = cleaned.trim_matches(|c: char| c.is_whitespace() || c == '.');
    let candidate: String = trimmed.chars().take(64).collect();
    let candidate = candidate.trim_matches(|c: char| c.is_whitespace() || c == '.');
    if candidate.is_empty() || is_windows_reserved_device_name(candidate) {
        "AnvilPress_Cikti".to_string()
    } else {
        candidate.to_string()
    }
}

/// Mevcut dosyaların üzerine yazmadan aynı klasörde (veya isteğe bağlı güvenli alt klasörde) benzersiz çıkış yolu üretir.
#[allow(dead_code)]
pub fn unique_output_path(source: &Path, suffix: &str, ext: &str) -> PathBuf {
    unique_output_path_in_dir(source, suffix, ext, None, false)
}

/// İsteğe bağlı alt klasörü oluşturarak benzersiz çıkış yolunu atomik (`create_new`) biçimde rezerve eder.
/// Eşzamanlı başlatılan dönüştürme süreçleri arasındaki `exists() -> write()` dosya ezme yarışını önler.
pub fn unique_output_path_with_subfolder(
    source: &Path,
    suffix: &str,
    ext: &str,
    subfolder: Option<&str>,
) -> Result<PathBuf, String> {
    let base_dir = source.parent().unwrap_or_else(|| Path::new("."));
    let safe_sub = if let Some(sub_raw) = subfolder {
        let s = sanitize_subfolder_name(sub_raw);
        let sub_dir = base_dir.join(&s);
        std::fs::create_dir_all(&sub_dir)
            .map_err(|e| format!("Çıktı alt klasörü oluşturulamadı ({}): {}", sub_dir.display(), e))?;
        Some(s)
    } else {
        None
    };
    Ok(unique_output_path_in_dir(
        source,
        suffix,
        ext,
        safe_sub.as_deref(),
        true,
    ))
}

/// Diskte klasör oluşturmadan önizleme için çıkış yolunu hesaplar (UI önizleme metni için).
pub fn preview_output_path_with_subfolder(
    source: &Path,
    suffix: &str,
    ext: &str,
    subfolder: Option<&str>,
) -> PathBuf {
    let safe_sub = subfolder.map(sanitize_subfolder_name);
    unique_output_path_in_dir(source, suffix, ext, safe_sub.as_deref(), false)
}

fn try_reserve_or_check(candidate: &Path, reserve: bool) -> bool {
    if !reserve {
        return !candidate.exists();
    }
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(candidate)
    {
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => false,
        Err(_) => !candidate.exists(),
    }
}

fn unique_output_path_in_dir(
    source: &Path,
    suffix: &str,
    ext: &str,
    safe_subfolder: Option<&str>,
    reserve: bool,
) -> PathBuf {
    let parent = source.parent().unwrap_or_else(|| Path::new("."));
    let dir = match safe_subfolder {
        Some(sub) => parent.join(sub),
        None => parent.to_path_buf(),
    };
    let stem = source
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("belge");
    let first = dir.join(format!("{}{}.{}", stem, suffix, ext));
    if try_reserve_or_check(&first, reserve) {
        return first;
    }
    for n in 2..=9999 {
        let candidate = dir.join(format!("{}{} ({}).{}", stem, suffix, n, ext));
        if try_reserve_or_check(&candidate, reserve) {
            return candidate;
        }
    }
    let fallback = dir.join(format!("{}{}_{}.{}", stem, suffix, std::process::id(), ext));
    let _ = try_reserve_or_check(&fallback, reserve);
    fallback
}

fn render_single_pdf_page_image(
    data: Arc<Vec<u8>>,
    target: &Path,
    as_jpeg: bool,
    jpeg_quality: u8,
) -> Result<(), String> {
    let quality = jpeg_quality.clamp(40, 100);
    let mut engine = RenderEngine::default();
    let (w, h, rgba) = engine.render_rgba(1, data, 0, 1800)?;
    if as_jpeg {
        let rgb_len = w
            .checked_mul(h)
            .and_then(|px| px.checked_mul(3))
            .ok_or_else(|| "Görsel boyutu bellek sınırını aşıyor.".to_string())?;
        let mut rgb = Vec::with_capacity(rgb_len);
        for px in rgba.chunks_exact(4) {
            rgb.push(px[0]);
            rgb.push(px[1]);
            rgb.push(px[2]);
        }
        let mut jpg = Vec::new();
        let mut enc = JpegEncoder::new_with_quality(&mut jpg, quality);
        enc.encode(&rgb, w as u32, h as u32, image::ExtendedColorType::Rgb8)
            .map_err(|e| format!("JPEG kodlama hatası: {}", e))?;
        write_bytes_atomic(target, &jpg).map_err(|e| format!("JPEG yazılamadı: {}", e))
    } else {
        let mut png = Vec::new();
        let enc = PngEncoder::new(&mut png);
        enc.write_image(&rgba, w as u32, h as u32, ColorType::Rgba8.into())
            .map_err(|e| format!("PNG kodlama hatası: {}", e))?;
        write_bytes_atomic(target, &png).map_err(|e| format!("PNG yazılamadı: {}", e))
    }
}

fn normalize_image_to_8bit(img: DynamicImage) -> DynamicImage {
    if img.color().has_alpha() {
        DynamicImage::ImageRgba8(img.to_rgba8())
    } else {
        DynamicImage::ImageRgb8(img.to_rgb8())
    }
}

fn convert_image_file(
    source: &Path,
    target: &Path,
    format: ImageFormat,
    jpeg_quality: u8,
) -> Result<(), String> {
    let quality = jpeg_quality.clamp(40, 100);
    let img = open_image_safe(source)?;
    match format {
        ImageFormat::Jpeg => {
            let rgba = img.to_rgba8();
            let (iw, ih) = rgba.dimensions();
            let (_, rgb_len) = checked_rgb_len(iw, ih)?;
            let mut rgb = Vec::with_capacity(rgb_len);
            for px in rgba.pixels() {
                let a = px[3] as u16;
                let inv = 255 - a;
                rgb.push(((px[0] as u16 * a + 255 * inv) / 255) as u8);
                rgb.push(((px[1] as u16 * a + 255 * inv) / 255) as u8);
                rgb.push(((px[2] as u16 * a + 255 * inv) / 255) as u8);
            }
            let mut jpg = Vec::new();
            let mut enc = JpegEncoder::new_with_quality(&mut jpg, quality);
            enc.encode(&rgb, iw, ih, image::ExtendedColorType::Rgb8)
                .map_err(|e| format!("JPEG kodlama hatası: {}", e))?;
            write_bytes_atomic(target, &jpg).map_err(|e| format!("JPEG yazılamadı: {}", e))
        }
        ImageFormat::Ico => {
            let resized = if img.width() > 256 || img.height() > 256 {
                img.resize(256, 256, image::imageops::FilterType::Lanczos3)
            } else {
                img
            };
            let mut buf = Cursor::new(Vec::new());
            DynamicImage::ImageRgba8(resized.to_rgba8())
                .write_to(&mut buf, ImageFormat::Ico)
                .map_err(|e| format!("ICO kodlanamadı: {}", e))?;
            write_bytes_atomic(target, &buf.into_inner())
                .map_err(|e| format!("ICO kaydedilemedi: {}", e))
        }
        ImageFormat::Bmp | ImageFormat::WebP => {
            let mut buf = Cursor::new(Vec::new());
            normalize_image_to_8bit(img)
                .write_to(&mut buf, format)
                .map_err(|e| format!("Görsel kodlanamadı: {}", e))?;
            write_bytes_atomic(target, &buf.into_inner())
                .map_err(|e| format!("Görsel kaydedilemedi: {}", e))
        }
        other => {
            let mut buf = Cursor::new(Vec::new());
            img.write_to(&mut buf, other)
                .map_err(|e| format!("Görsel kodlanamadı: {}", e))?;
            write_bytes_atomic(target, &buf.into_inner())
                .map_err(|e| format!("Görsel kaydedilemedi: {}", e))
        }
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
                    // Türkçe, Latin-1 ve yaygın tipografik HTML5 adlandırılmış varlıkları
                    "ccedil" => Some('ç'),
                    "Ccedil" => Some('Ç'),
                    "ouml" => Some('ö'),
                    "Ouml" => Some('Ö'),
                    "uuml" => Some('ü'),
                    "Uuml" => Some('Ü'),
                    "gbreve" => Some('ğ'),
                    "Gbreve" => Some('Ğ'),
                    "scedil" => Some('ş'),
                    "Scedil" => Some('Ş'),
                    "Idot" => Some('İ'),
                    "inodot" => Some('ı'),
                    "aacute" => Some('á'),
                    "Aacute" => Some('Á'),
                    "eacute" => Some('é'),
                    "Eacute" => Some('É'),
                    "iacute" => Some('í'),
                    "Iacute" => Some('Í'),
                    "oacute" => Some('ó'),
                    "Oacute" => Some('Ó'),
                    "uacute" => Some('ú'),
                    "Uacute" => Some('Ú'),
                    "acirc" => Some('â'),
                    "Acirc" => Some('Â'),
                    "icirc" => Some('î'),
                    "Icirc" => Some('Î'),
                    "ucirc" => Some('û'),
                    "Ucirc" => Some('Û'),
                    "rsquo" => Some('’'),
                    "lsquo" => Some('‘'),
                    "rdquo" => Some('”'),
                    "ldquo" => Some('“'),
                    "ndash" => Some('–'),
                    "mdash" => Some('—'),
                    "hellip" => Some('…'),
                    "bull" => Some('•'),
                    "euro" => Some('€'),
                    "copy" => Some('©'),
                    "reg" => Some('®'),
                    "trade" => Some('™'),
                    "deg" => Some('°'),
                    "plusmn" => Some('±'),
                    "times" => Some('×'),
                    "divide" => Some('÷'),
                    "laquo" => Some('«'),
                    "raquo" => Some('»'),
                    "sect" => Some('§'),
                    "para" => Some('¶'),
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

pub(crate) fn extract_text_from_docx(path: &Path) -> Result<String, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("DOCX açılamadı: {}", e))?;
    let mut archive =
        ZipArchive::new(file).map_err(|e| format!("Geçersiz DOCX arşivi: {}", e))?;
    let entry = archive
        .by_name("word/document.xml")
        .map_err(|_| "DOCX içinde word/document.xml bulunamadı.".to_string())?;
    let xml = read_zip_entry_to_string_capped(entry, "word/document.xml")?;

    let mut out = String::new();
    let mut in_tag = false;
    let mut tag = String::new();
    let mut buf = String::new();
    let mut in_t = false;
    let mut del_depth: usize = 0;
    let mut instr_depth: usize = 0;
    let mut ppr_depth: usize = 0;
    let mut tc_depth: usize = 0;
    let mut tc_in_row_count: usize = 0;
    let mut para_in_cell_count: usize = 0;

    for ch in xml.chars() {
        if ch == '<' {
            if !buf.is_empty() {
                if in_t && del_depth == 0 && instr_depth == 0 && ppr_depth == 0 {
                    out.push_str(&decode_xml_entities(&buf));
                }
                buf.clear();
            }
            in_tag = true;
            tag.clear();
        } else if ch == '>' {
            in_tag = false;
            let t = tag.trim();
            let is_closing = t.starts_with('/');
            let self_closing = !is_closing && t.ends_with('/');
            let name_raw = t.trim_start_matches('/');
            let tag_name = name_raw
                .split(|c: char| c.is_whitespace() || c == '/')
                .next()
                .unwrap_or("");
            match (is_closing, self_closing, tag_name) {
                (false, false, "w:t") => in_t = true,
                (true, _, "w:t") => in_t = false,
                (false, false, "w:del" | "w:delText") => del_depth += 1,
                (true, _, "w:del" | "w:delText") => del_depth = del_depth.saturating_sub(1),
                (false, false, "w:instrText") => instr_depth += 1,
                (true, _, "w:instrText") => instr_depth = instr_depth.saturating_sub(1),
                (false, false, "w:pPr" | "w:tabs") => ppr_depth += 1,
                (true, _, "w:pPr" | "w:tabs") => ppr_depth = ppr_depth.saturating_sub(1),
                (false, false, "w:tr") if del_depth == 0 && instr_depth == 0 => {
                    tc_in_row_count = 0;
                }
                (false, false, "w:tc") if del_depth == 0 && instr_depth == 0 => {
                    if tc_in_row_count > 0 && tc_depth == 0 {
                        out.push_str(" | ");
                    }
                    tc_depth += 1;
                    tc_in_row_count += 1;
                    para_in_cell_count = 0;
                }
                (true, _, "w:tc") if del_depth == 0 && instr_depth == 0 => {
                    tc_depth = tc_depth.saturating_sub(1);
                }
                (false, false, "w:p") if del_depth == 0 && instr_depth == 0 && tc_depth > 0 => {
                    if para_in_cell_count > 0 && !out.ends_with(' ') && !out.ends_with("| ") {
                        out.push(' ');
                    }
                    para_in_cell_count += 1;
                }
                (true, _, "w:p") if del_depth == 0 && instr_depth == 0 => {
                    if tc_depth == 0 {
                        out.push('\n');
                    }
                }
                (true, _, "w:tr") if del_depth == 0 && instr_depth == 0 => {
                    out.push('\n');
                }
                (false, _, "w:br") if del_depth == 0 && instr_depth == 0 && ppr_depth == 0 => {
                    if tc_depth == 0 {
                        out.push('\n');
                    } else {
                        out.push(' ');
                    }
                }
                (false, _, "w:tab") if del_depth == 0 && instr_depth == 0 && ppr_depth == 0 => {
                    out.push('\t');
                }
                _ => {}
            }
        } else if in_tag {
            tag.push(ch);
        } else {
            buf.push(ch);
        }
    }
    if !buf.is_empty() && in_t && del_depth == 0 && instr_depth == 0 {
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
        return parse_rtf_to_text_turkish(raw);
    }
    raw.to_string()
}

pub(crate) fn parse_rtf_to_text_turkish(raw: &str) -> String {
    #[derive(Clone, Copy)]
    struct RtfGroup {
        uc: usize,
        skip: bool,
    }
    let mut out = String::new();
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0usize;
    let mut stack: Vec<RtfGroup> = vec![RtfGroup { uc: 1, skip: false }];
    let mut skip_fallback_chars: usize = 0;
    let mut pending_high_surrogate: Option<u16> = None;

    let is_skip_dest = |w: &str| {
        matches!(
            w,
            "fonttbl"
                | "colortbl"
                | "stylesheet"
                | "info"
                | "pict"
                | "object"
                | "header"
                | "footer"
                | "headerl"
                | "headerr"
                | "headerf"
                | "footerl"
                | "footerr"
                | "footerf"
                | "listtable"
                | "listoverridetable"
                | "revtbl"
                | "rsidtbl"
                | "generator"
                | "themedata"
                | "colorschememapping"
                | "datastore"
                | "latentstyles"
                | "fldinst"
                | "xmlnstbl"
        )
    };

    while i < chars.len() {
        let cur = stack.last().copied().unwrap_or(RtfGroup { uc: 1, skip: false });
        match chars[i] {
            '{' => {
                stack.push(cur);
                pending_high_surrogate = None;
                i += 1;
            }
            '}' => {
                if stack.len() > 1 {
                    stack.pop();
                }
                skip_fallback_chars = 0;
                pending_high_surrogate = None;
                i += 1;
            }
            '\\' => {
                i += 1;
                if i >= chars.len() {
                    break;
                }
                let next_c = chars[i];
                if next_c == '*' {
                    // `{\*\destination ...}` ignorable destination group
                    if let Some(top) = stack.last_mut() {
                        top.skip = true;
                    }
                    i += 1;
                } else if matches!(next_c, '\\' | '{' | '}') {
                    if !cur.skip {
                        if skip_fallback_chars > 0 {
                            skip_fallback_chars -= 1;
                        } else {
                            out.push(next_c);
                        }
                    }
                    i += 1;
                } else if next_c == '~' {
                    if !cur.skip && skip_fallback_chars == 0 {
                        out.push(' ');
                    } else if skip_fallback_chars > 0 {
                        skip_fallback_chars -= 1;
                    }
                    i += 1;
                } else if next_c == '_' {
                    if !cur.skip && skip_fallback_chars == 0 {
                        out.push('-');
                    } else if skip_fallback_chars > 0 {
                        skip_fallback_chars -= 1;
                    }
                    i += 1;
                } else if next_c == '\r' || next_c == '\n' {
                    if !cur.skip {
                        out.push('\n');
                    }
                    i += 1;
                } else if next_c == '\'' && i + 2 < chars.len() {
                    let hex: String = chars[i + 1..i + 3].iter().collect();
                    i += 3;
                    if !cur.skip {
                        if skip_fallback_chars > 0 {
                            skip_fallback_chars -= 1;
                        } else if let Ok(b) = u8::from_str_radix(&hex, 16) {
                            out.push(cp1254_byte_to_char(b));
                        }
                    }
                } else if next_c.is_ascii_alphabetic() {
                    let mut word = String::new();
                    while i < chars.len() && chars[i].is_ascii_alphabetic() {
                        word.push(chars[i]);
                        i += 1;
                    }
                    let mut param: Option<i32> = None;
                    if i < chars.len() && (chars[i] == '-' || chars[i].is_ascii_digit()) {
                        let start_p = i;
                        i += 1;
                        while i < chars.len() && chars[i].is_ascii_digit() {
                            i += 1;
                        }
                        let num_s: String = chars[start_p..i].iter().collect();
                        param = num_s.parse::<i32>().ok();
                    }
                    if i < chars.len() && chars[i] == ' ' {
                        i += 1;
                    }

                    if is_skip_dest(&word) {
                        if let Some(top) = stack.last_mut() {
                            top.skip = true;
                        }
                        continue;
                    }
                    if word == "uc" {
                        if let Some(n) = param {
                            if let Some(top) = stack.last_mut() {
                                top.uc = n.clamp(0, 8) as usize;
                            }
                        }
                        continue;
                    }
                    if cur.skip {
                        continue;
                    }
                    match word.as_str() {
                        "u" => {
                            if let Some(n) = param {
                                let code_u16: u16 = if n < 0 {
                                    (n + 65536).clamp(0, 65535) as u16
                                } else {
                                    n.clamp(0, 65535) as u16
                                };
                                if (0xD800..=0xDBFF).contains(&code_u16) {
                                    pending_high_surrogate = Some(code_u16);
                                } else if (0xDC00..=0xDFFF).contains(&code_u16) {
                                    if let Some(hi) = pending_high_surrogate.take() {
                                        let combined = 0x10000
                                            + (((hi as u32 - 0xD800) << 10)
                                                | (code_u16 as u32 - 0xDC00));
                                        if let Some(ch) = char::from_u32(combined) {
                                            out.push(ch);
                                        }
                                    }
                                } else {
                                    pending_high_surrogate = None;
                                    if let Some(ch) = char::from_u32(code_u16 as u32) {
                                        out.push(ch);
                                    }
                                }
                                skip_fallback_chars = cur.uc;
                            }
                        }
                        "par" | "line" => {
                            pending_high_surrogate = None;
                            out.push('\n');
                        }
                        "tab" => {
                            pending_high_surrogate = None;
                            out.push('\t');
                        }
                        "emdash" => out.push('—'),
                        "endash" => out.push('–'),
                        "lquote" => out.push('‘'),
                        "rquote" => out.push('’'),
                        "ldblquote" => out.push('“'),
                        "rdblquote" => out.push('”'),
                        "bullet" => out.push('•'),
                        _ => {}
                    }
                } else {
                    i += 1;
                }
            }
            '\r' | '\n' => i += 1,
            c => {
                if !cur.skip {
                    if skip_fallback_chars > 0 {
                        skip_fallback_chars -= 1;
                    } else {
                        pending_high_surrogate = None;
                        out.push(c);
                    }
                }
                i += 1;
            }
        }
    }
    out.trim().to_string()
}

/// macOS/NFD birleşik Türkçe karakter dizilerini (`S`+U+0327 → `Ş`, `G`+U+0306 → `Ğ`, `I`+U+0307 → `İ` vb.) NFC'ye birleştirir.
pub(crate) fn normalize_turkish_nfc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        let combined = match (ch, chars.peek().copied()) {
            ('S', Some('\u{0327}')) => Some('Ş'),
            ('s', Some('\u{0327}')) => Some('ş'),
            ('C', Some('\u{0327}')) => Some('Ç'),
            ('c', Some('\u{0327}')) => Some('ç'),
            ('G', Some('\u{0306}')) => Some('Ğ'),
            ('g', Some('\u{0306}')) => Some('ğ'),
            ('I', Some('\u{0307}')) => Some('İ'),
            ('O', Some('\u{0308}')) => Some('Ö'),
            ('o', Some('\u{0308}')) => Some('ö'),
            ('U', Some('\u{0308}')) => Some('Ü'),
            ('u', Some('\u{0308}')) => Some('ü'),
            _ => None,
        };
        if let Some(c) = combined {
            chars.next();
            out.push(c);
        } else if !matches!(ch, '\u{0306}' | '\u{0307}' | '\u{0308}' | '\u{0327}') {
            out.push(ch);
        }
    }
    out
}

pub(crate) fn encode_pdf_turkish_winansi(text: &str) -> Vec<u8> {
    let nfc = normalize_turkish_nfc(text);
    let mut out = Vec::with_capacity(nfc.len());
    for ch in nfc.chars() {
        match ch {
            '\t' => out.extend_from_slice(b"    "),
            '\r' | '\n' => out.push(b' '),
            '\u{0000}'..='\u{001F}' | '\u{007F}'..='\u{009F}' => {}
            '\u{0020}'..='\u{007E}' => out.push(ch as u8),
            'Ç' => out.push(0xC7),
            'ç' => out.push(0xE7),
            'Ö' => out.push(0xD6),
            'ö' => out.push(0xF6),
            'Ü' => out.push(0xDC),
            'ü' => out.push(0xFC),
            'Ğ' => out.push(0xD0),
            'ğ' => out.push(0xF0),
            'İ' => out.push(0xDD),
            'ı' => out.push(0xFD),
            'Ş' => out.push(0xDE),
            'ş' => out.push(0xFE),
            '₺' => out.extend_from_slice(b"TL"),
            '€' => out.push(0x80),
            '…' => out.push(0x85),
            '–' => out.push(0x96),
            '—' => out.push(0x97),
            '•' => out.push(0x95),
            '“' => out.push(0x93),
            '”' => out.push(0x94),
            '‘' => out.push(0x91),
            '’' => out.push(0x92),
            c if (c as u32) >= 0xA0 && (c as u32) <= 0xFF => {
                let b = c as u8;
                if matches!(b, 0xD0 | 0xDD | 0xDE | 0xF0 | 0xFD | 0xFE) {
                    out.push(b'?');
                } else {
                    out.push(b);
                }
            }
            _ => out.push(b'?'),
        }
    }
    out
}

fn estimate_helvetica_char_pt(ch: char, font_pt: f32) -> f32 {
    let em = match ch {
        ' ' | '\t' => 0.28,
        'i' | 'l' | 'ı' | 'I' | 'İ' | 'j' | 't' | 'f' | 'r' | '.' | ',' | ':' | ';' | '!' | '|'
        | '\'' | '`' => 0.34,
        '(' | ')' | '[' | ']' | '{' | '}' | '/' | '\\' | '-' | '1' => 0.39,
        'm' | 'w' | 'M' | 'W' | '@' | '%' | '&' | '—' => 0.84,
        '₺' => 1.15, // "TL" yedeği 2 büyük harf genişliğindedir
        c if c.is_uppercase() => 0.72,
        c if c.is_ascii_digit() => 0.58,
        _ => 0.56,
    };
    em * font_pt
}

fn wrap_text_lines_pt(text: &str, max_width_pt: f32, font_pt: f32) -> Vec<String> {
    let mut lines = Vec::new();
    let normalized = normalize_turkish_nfc(text)
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\t', "    ");
    for raw_line in normalized.split('\n') {
        if raw_line.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut current = String::new();
        let mut cur_pt = 0.0_f32;
        for word in raw_line.split_inclusive(' ') {
            let w_pt: f32 = word
                .chars()
                .map(|c| estimate_helvetica_char_pt(c, font_pt))
                .sum();
            if cur_pt > 0.0 && cur_pt + w_pt > max_width_pt {
                lines.push(current.trim_end().to_string());
                current.clear();
                cur_pt = 0.0;
            }
            if w_pt > max_width_pt {
                for ch in word.chars() {
                    let ch_pt = estimate_helvetica_char_pt(ch, font_pt);
                    if cur_pt > 0.0 && cur_pt + ch_pt > max_width_pt {
                        lines.push(std::mem::take(&mut current));
                        cur_pt = 0.0;
                    }
                    current.push(ch);
                    cur_pt += ch_pt;
                }
            } else {
                current.push_str(word);
                cur_pt += w_pt;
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

    let page_w = 595.28_f32;
    let page_h = 841.89_f32;
    let margin_x = 54.0_f32;
    let margin_top = 58.0_f32;
    let margin_bottom = 52.0_f32;
    let line_h = 15.0_f32;
    let mut wrapped = wrap_text_lines_pt(text, page_w - margin_x * 2.0, 10.5);
    let lines_per_page = ((page_h - margin_top - margin_bottom - 24.0) / line_h).floor().max(1.0) as usize;
    let max_lines = lines_per_page.saturating_mul(MAX_EXPORT_PDF_PAGES);
    if wrapped.len() > max_lines {
        wrapped.truncate(max_lines.saturating_sub(1));
        wrapped.push(format!(
            "[Belge {} sayfa güvenlik sınırına ulaştı; devamı kırpıldı.]",
            MAX_EXPORT_PDF_PAGES
        ));
    }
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
    write_bytes_atomic(target, &out).map_err(|e| format!("PDF yazılamadı: {}", e))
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
    write_bytes_atomic(target, &buf.into_inner())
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
    write_bytes_atomic(target, html.as_bytes()).map_err(|e| format!("HTML yazılamadı: {}", e))
}

fn with_reserved_output<T, F>(
    source: &Path,
    suffix: &str,
    ext: &str,
    subfolder: Option<&str>,
    f: F,
) -> Result<(PathBuf, T), String>
where
    F: FnOnce(&Path) -> Result<T, String>,
{
    let out = unique_output_path_with_subfolder(source, suffix, ext, subfolder)?;
    match f(&out) {
        Ok(val) => Ok((out, val)),
        Err(e) => {
            let _ = std::fs::remove_file(&out);
            Err(e)
        }
    }
}

/// Seçilen çark hedefini kaynak dosyanın yanına yeni dosya olarak dönüştürür ve çıktı yolunu döndürür.
#[allow(dead_code)]
pub fn execute_quick_convert(source: &Path, kind: QuickTargetKind) -> Result<PathBuf, String> {
    execute_quick_convert_with_options(source, kind, &QuickConvertOptions::default())
}

/// Seçilen çark hedefini kalite profili ve isteğe bağlı alt klasör seçeneğiyle dönüştürür (v1.11.0).
pub fn execute_quick_convert_with_options(
    source: &Path,
    kind: QuickTargetKind,
    opts: &QuickConvertOptions,
) -> Result<PathBuf, String> {
    if !source.is_file() {
        return Err(format!("Kaynak dosya bulunamadı: {}", source.display()));
    }
    let title = source
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Belge");
    let sub = opts.output_subfolder.as_deref();

    match kind {
        QuickTargetKind::PdfToDocx => {
            let raw = std::fs::read(source).map_err(|e| format!("PDF okunamadı: {}", e))?;
            let page_count = pdf_page_count_from_slice(&raw)?;
            let (out, ()) = with_reserved_output(source, "", "docx", sub, |p| {
                export_pdf_bytes_to_docx(&raw, page_count, p)
            })?;
            Ok(out)
        }
        QuickTargetKind::PdfToTxt => {
            let raw = std::fs::read(source).map_err(|e| format!("PDF okunamadı: {}", e))?;
            let page_count = pdf_page_count_from_slice(&raw)?;
            let (out, ()) = with_reserved_output(source, "", "txt", sub, |p| {
                export_pdf_bytes_to_txt(&raw, page_count, p)
            })?;
            Ok(out)
        }
        QuickTargetKind::PdfToHtml => {
            let raw = std::fs::read(source).map_err(|e| format!("PDF okunamadı: {}", e))?;
            let page_count = pdf_page_count_from_slice(&raw)?;
            let texts = extract_all_pages_text_from_slice(&raw, page_count)?;
            let joined = texts.join("\n\n");
            let (out, ()) = with_reserved_output(source, "", "html", sub, |p| {
                export_plain_text_to_html(&joined, title, p)
            })?;
            Ok(out)
        }
        QuickTargetKind::PdfToPng | QuickTargetKind::PdfToJpg => {
            let as_jpeg = matches!(kind, QuickTargetKind::PdfToJpg);
            let raw = std::fs::read(source).map_err(|e| format!("PDF okunamadı: {}", e))?;
            let page_count = pdf_page_count_from_slice(&raw)?;
            let data = Arc::new(raw);
            if page_count == 1 {
                let ext = if as_jpeg { "jpg" } else { "png" };
                let (out, ()) = with_reserved_output(source, "", ext, sub, |p| {
                    render_single_pdf_page_image(data, p, as_jpeg, opts.jpeg_quality)
                })?;
                Ok(out)
            } else {
                let suffix = if as_jpeg { "_jpg" } else { "_png" };
                let (out, ()) = with_reserved_output(source, suffix, "zip", sub, |p| {
                    export_pdf_bytes_to_images_zip_with_quality(
                        data,
                        page_count,
                        p,
                        as_jpeg,
                        opts.jpeg_quality,
                    )
                })?;
                Ok(out)
            }
        }
        QuickTargetKind::PdfCompress => {
            let raw = std::fs::read(source).map_err(|e| format!("PDF okunamadı: {}", e))?;
            let compressed = compress_pdf_bytes(&raw, opts.compress_preset)
                .or_else(|_| compress_pdf_bytes(&raw, CompressionPreset::Low))?;
            let (out, ()) = with_reserved_output(source, "_sikistirilmis", "pdf", sub, |p| {
                write_bytes_atomic(p, &compressed.0)
                    .map_err(|e| format!("Sıkıştırılmış PDF kaydedilemedi: {}", e))
            })?;
            Ok(out)
        }
        QuickTargetKind::PdfOcr => {
            let raw = std::fs::read(source).map_err(|e| format!("PDF okunamadı: {}", e))?;
            let page_count = pdf_page_count_from_slice(&raw)?;
            let indices: Vec<usize> = (0..page_count).collect();
            let (maybe_bytes, count) = run_windows_ocr_on_bytes(Arc::new(raw), &indices)?;
            let Some(bytes) = maybe_bytes else {
                if count == 0 {
                    return Err("Bu PDF zaten seçilebilir metin içeriyor; ek OCR gerekmiyor.".to_string());
                }
                return Err("OCR çıktısı oluşturulamadı.".to_string());
            };
            let (out, ()) = with_reserved_output(source, "_ocr", "pdf", sub, |p| {
                write_bytes_atomic(p, &bytes).map_err(|e| format!("OCR PDF kaydedilemedi: {}", e))
            })?;
            Ok(out)
        }
        QuickTargetKind::ImageToPdf => {
            let (out, ()) = with_reserved_output(source, "", "pdf", sub, |p| {
                export_images_to_pdf(&[source.to_path_buf()], p)
            })?;
            Ok(out)
        }
        QuickTargetKind::ImageToPng => {
            let (out, ()) = with_reserved_output(source, "", "png", sub, |p| {
                convert_image_file(source, p, ImageFormat::Png, opts.jpeg_quality)
            })?;
            Ok(out)
        }
        QuickTargetKind::ImageToJpg => {
            let (out, ()) = with_reserved_output(source, "", "jpg", sub, |p| {
                convert_image_file(source, p, ImageFormat::Jpeg, opts.jpeg_quality)
            })?;
            Ok(out)
        }
        QuickTargetKind::ImageToWebp => {
            let (out, ()) = with_reserved_output(source, "", "webp", sub, |p| {
                convert_image_file(source, p, ImageFormat::WebP, opts.jpeg_quality)
            })?;
            Ok(out)
        }
        QuickTargetKind::ImageToBmp => {
            let (out, ()) = with_reserved_output(source, "", "bmp", sub, |p| {
                convert_image_file(source, p, ImageFormat::Bmp, opts.jpeg_quality)
            })?;
            Ok(out)
        }
        QuickTargetKind::ImageToIco => {
            let (out, ()) = with_reserved_output(source, "", "ico", sub, |p| {
                convert_image_file(source, p, ImageFormat::Ico, opts.jpeg_quality)
            })?;
            Ok(out)
        }
        QuickTargetKind::TextToPdf => {
            let raw = read_text_file_turkish(source)?;
            let clean = strip_html_or_rtf_to_text(source, &raw);
            let (out, ()) = with_reserved_output(source, "", "pdf", sub, |p| {
                export_plain_text_to_pdf(&clean, title, p)
            })?;
            Ok(out)
        }
        QuickTargetKind::TextToDocx => {
            let raw = read_text_file_turkish(source)?;
            let clean = strip_html_or_rtf_to_text(source, &raw);
            let (out, ()) = with_reserved_output(source, "", "docx", sub, |p| {
                export_plain_text_to_docx(&clean, p)
            })?;
            Ok(out)
        }
        QuickTargetKind::TextToTxt => {
            let raw = read_text_file_turkish(source)?;
            let clean = strip_html_or_rtf_to_text(source, &raw);
            let mut content = String::from("\u{FEFF}");
            content.push_str(&clean);
            let (out, ()) = with_reserved_output(source, "", "txt", sub, |p| {
                write_bytes_atomic(p, content.as_bytes())
                    .map_err(|e| format!("TXT kaydedilemedi: {}", e))
            })?;
            Ok(out)
        }
        QuickTargetKind::TextToHtml => {
            let raw = read_text_file_turkish(source)?;
            let clean = strip_html_or_rtf_to_text(source, &raw);
            let (out, ()) = with_reserved_output(source, "", "html", sub, |p| {
                export_plain_text_to_html(&clean, title, p)
            })?;
            Ok(out)
        }
        QuickTargetKind::DocxToPdf => {
            let text = extract_text_from_docx(source)?;
            let (out, ()) = with_reserved_output(source, "", "pdf", sub, |p| {
                export_plain_text_to_pdf(&text, title, p)
            })?;
            Ok(out)
        }
        QuickTargetKind::DocxToTxt => {
            let text = extract_text_from_docx(source)?;
            let mut content = String::from("\u{FEFF}");
            content.push_str(&text);
            let (out, ()) = with_reserved_output(source, "", "txt", sub, |p| {
                write_bytes_atomic(p, content.as_bytes())
                    .map_err(|e| format!("TXT kaydedilemedi: {}", e))
            })?;
            Ok(out)
        }
        QuickTargetKind::DocxToHtml => {
            let text = extract_text_from_docx(source)?;
            let (out, ()) = with_reserved_output(source, "", "html", sub, |p| {
                export_plain_text_to_html(&text, title, p)
            })?;
            Ok(out)
        }
        QuickTargetKind::CsvToXlsx => {
            let raw = read_text_file_turkish(source)?;
            let forced_sep = if file_ext_lower(source) == "tsv" {
                Some('\t')
            } else {
                None
            };
            let detected_sep = forced_sep.unwrap_or_else(|| {
                detect_delimiter_outside_quotes(raw.strip_prefix('\u{FEFF}').unwrap_or(&raw))
            });
            let rows = parse_delimited_text_with_sep(&raw, Some(detected_sep));
            let (out, ()) = with_reserved_output(source, "", "xlsx", sub, |p| {
                export_rows_to_xlsx_for_sep(title, &rows, p, detected_sep)
            })?;
            Ok(out)
        }
        QuickTargetKind::XlsxToPdf => {
            let sheets = read_xlsx_sheets(source)?;
            let (out, ()) = with_reserved_output(source, "", "pdf", sub, |p| {
                export_sheets_to_pdf(&sheets, title, p)
            })?;
            Ok(out)
        }
        QuickTargetKind::XlsxToCsv => {
            let sheets = read_xlsx_sheets(source)?;
            let (out, ()) = with_reserved_output(source, "", "csv", sub, |p| {
                export_sheets_to_csv(&sheets, p)
            })?;
            Ok(out)
        }
        QuickTargetKind::XlsxToHtml => {
            let sheets = read_xlsx_sheets(source)?;
            let (out, ()) = with_reserved_output(source, "", "html", sub, |p| {
                export_sheets_to_html(&sheets, title, p)
            })?;
            Ok(out)
        }
        QuickTargetKind::XlsxToDocx => {
            let sheets = read_xlsx_sheets(source)?;
            let (out, ()) = with_reserved_output(source, "", "docx", sub, |p| {
                export_sheets_to_docx(&sheets, p)
            })?;
            Ok(out)
        }
        QuickTargetKind::XlsxToTxt => {
            let sheets = read_xlsx_sheets(source)?;
            let (out, ()) = with_reserved_output(source, "", "txt", sub, |p| {
                export_sheets_to_txt(&sheets, p)
            })?;
            Ok(out)
        }
        QuickTargetKind::XlsxToJson => {
            let sheets = read_xlsx_sheets(source)?;
            let (out, ()) = with_reserved_output(source, "", "json", sub, |p| {
                export_sheets_to_json(&sheets, p)
            })?;
            Ok(out)
        }
        batch_kind => {
            let res =
                execute_batch_quick_convert_with_options(&[source.to_path_buf()], batch_kind, opts)?;
            Ok(res.primary_output)
        }
    }
}

struct TempFilesGuard(Vec<PathBuf>);

impl Drop for TempFilesGuard {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn convert_any_file_to_temp_pdf(source: &Path, target_pdf: &Path) -> Result<(), String> {
    if !source.is_file() {
        return Err(format!("Kaynak dosya bulunamadı: {}", source.display()));
    }
    let title = source
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Belge");
    let ext = file_ext_lower(source);
    match ext.as_str() {
        e if is_image_ext(e) => export_images_to_pdf(&[source.to_path_buf()], target_pdf),
        "docx" => {
            let text = extract_text_from_docx(source)?;
            export_plain_text_to_pdf(&text, title, target_pdf)
        }
        "xlsx" | "xlsm" => {
            let sheets = read_xlsx_sheets(source)?;
            export_sheets_to_pdf(&sheets, title, target_pdf)
        }
        "csv" | "tsv" | "txt" | "md" | "log" | "json" | "xml" | "ini" | "yaml" | "yml"
        | "toml" | "html" | "htm" | "rtf" => {
            let raw = read_text_file_turkish(source)?;
            let clean = strip_html_or_rtf_to_text(source, &raw);
            export_plain_text_to_pdf(&clean, title, target_pdf)
        }
        _ => Err(format!(
            "Desteklenmeyen dosya türü (.{}): {}",
            ext,
            source.display()
        )),
    }
}

fn convert_any_file_to_pdf_path(source: &Path, opts: &QuickConvertOptions) -> Result<PathBuf, String> {
    let ext = file_ext_lower(source);
    match ext.as_str() {
        "pdf" => Ok(source.to_path_buf()),
        e if is_image_ext(e) => execute_quick_convert_with_options(source, QuickTargetKind::ImageToPdf, opts),
        "docx" => execute_quick_convert_with_options(source, QuickTargetKind::DocxToPdf, opts),
        "xlsx" | "xlsm" => execute_quick_convert_with_options(source, QuickTargetKind::XlsxToPdf, opts),
        "csv" | "tsv" | "txt" | "md" | "log" | "json" | "xml" | "ini" | "yaml" | "yml"
        | "toml" | "html" | "htm" | "rtf" => {
            execute_quick_convert_with_options(source, QuickTargetKind::TextToPdf, opts)
        }
        _ => Err(format!(
            "Desteklenmeyen dosya türü (.{}): {}",
            ext,
            source.display()
        )),
    }
}

fn convert_any_file_to_txt_path(source: &Path, opts: &QuickConvertOptions) -> Result<PathBuf, String> {
    let ext = file_ext_lower(source);
    match ext.as_str() {
        "pdf" => execute_quick_convert_with_options(source, QuickTargetKind::PdfToTxt, opts),
        "docx" => execute_quick_convert_with_options(source, QuickTargetKind::DocxToTxt, opts),
        "xlsx" | "xlsm" => execute_quick_convert_with_options(source, QuickTargetKind::XlsxToTxt, opts),
        "csv" | "tsv" | "txt" | "md" | "log" | "json" | "xml" | "ini" | "yaml" | "yml"
        | "toml" | "html" | "htm" | "rtf" => {
            execute_quick_convert_with_options(source, QuickTargetKind::TextToTxt, opts)
        }
        _ => Err(format!("Metne dönüştürülemeyen dosya: {}", source.display())),
    }
}

fn convert_any_file_to_html_path(source: &Path, opts: &QuickConvertOptions) -> Result<PathBuf, String> {
    let ext = file_ext_lower(source);
    match ext.as_str() {
        "pdf" => execute_quick_convert_with_options(source, QuickTargetKind::PdfToHtml, opts),
        "docx" => execute_quick_convert_with_options(source, QuickTargetKind::DocxToHtml, opts),
        "xlsx" | "xlsm" => execute_quick_convert_with_options(source, QuickTargetKind::XlsxToHtml, opts),
        "csv" | "tsv" | "txt" | "md" | "log" | "json" | "xml" | "ini" | "yaml" | "yml"
        | "toml" | "html" | "htm" | "rtf" => {
            execute_quick_convert_with_options(source, QuickTargetKind::TextToHtml, opts)
        }
        _ => Err(format!("HTML'ye dönüştürülemeyen dosya: {}", source.display())),
    }
}

fn format_batch_err(src: &Path, err: &str) -> String {
    let name = src
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("dosya");
    format!("{}: {}", name, err)
}

/// Tek veya çoklu dosya listesinde seçilen radyal çark işlemini yürütür.
#[allow(dead_code)]
pub fn execute_batch_quick_convert(
    sources: &[PathBuf],
    kind: QuickTargetKind,
) -> Result<BatchConvertResult, String> {
    execute_batch_quick_convert_with_options(sources, kind, &QuickConvertOptions::default())
}

/// Tek veya çoklu dosya listesinde seçilen radyal çark işlemini kalite & klasör profiliyle yürütür (v1.11.0).
pub fn execute_batch_quick_convert_with_options(
    sources: &[PathBuf],
    kind: QuickTargetKind,
    opts: &QuickConvertOptions,
) -> Result<BatchConvertResult, String> {
    if sources.is_empty() {
        return Err("İşlenecek dosya bulunamadı.".to_string());
    }
    let sub = opts.output_subfolder.as_deref();
    if sources.len() == 1
        && !matches!(
            kind,
            QuickTargetKind::BatchMergePdfs
                | QuickTargetKind::BatchCompressPdfs
                | QuickTargetKind::BatchPdfsToPng
                | QuickTargetKind::BatchPdfsToJpg
                | QuickTargetKind::BatchPdfsToTxt
                | QuickTargetKind::BatchPdfsToDocx
                | QuickTargetKind::BatchPdfsToHtml
                | QuickTargetKind::BatchImagesToPdf
                | QuickTargetKind::BatchImagesToPng
                | QuickTargetKind::BatchImagesToJpg
                | QuickTargetKind::BatchImagesToWebp
                | QuickTargetKind::BatchImagesToBmp
                | QuickTargetKind::BatchConvertToPdf
                | QuickTargetKind::BatchMergeAllToPdf
                | QuickTargetKind::BatchToTxt
                | QuickTargetKind::BatchToHtml
        )
    {
        let out = execute_quick_convert_with_options(&sources[0], kind, opts)?;
        return Ok(BatchConvertResult {
            primary_output: out.clone(),
            outputs: vec![out],
            summary: "1 dosya dönüştürüldü".to_string(),
            failed_count: 0,
            error_details: Vec::new(),
        });
    }

    match kind {
        QuickTargetKind::BatchMergePdfs => {
            let (out, pages) =
                with_reserved_output(&sources[0], "_birlestirilmis", "pdf", sub, |p| {
                    merge_pdf_files_to_path(sources, p)
                })?;
            Ok(BatchConvertResult {
                primary_output: out.clone(),
                outputs: vec![out],
                summary: format!("{} PDF ({} sayfa) tek PDF'de birleştirildi", sources.len(), pages),
                failed_count: 0,
                error_details: Vec::new(),
            })
        }
        QuickTargetKind::BatchImagesToPdf => {
            let (out, ()) = with_reserved_output(&sources[0], "_gorseller", "pdf", sub, |p| {
                export_images_to_pdf(sources, p)
            })?;
            Ok(BatchConvertResult {
                primary_output: out.clone(),
                outputs: vec![out],
                summary: format!("{} görsel tek PDF'de birleştirildi", sources.len()),
                failed_count: 0,
                error_details: Vec::new(),
            })
        }
        QuickTargetKind::BatchMergeAllToPdf => {
            let mut pdf_bytes_list: Vec<Vec<u8>> = Vec::with_capacity(sources.len());
            let mut guard = TempFilesGuard(Vec::new());
            let tmp_root = std::env::temp_dir();
            for src in sources {
                if file_ext_lower(src) == "pdf" {
                    let b = std::fs::read(src)
                        .map_err(|e| format!("PDF okunamadı ({}): {}", src.display(), e))?;
                    pdf_bytes_list.push(b);
                } else {
                    let seq = MERGE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
                    let tmp_pdf = tmp_root.join(format!(
                        "anvilpress_merge_stage_{}_{}.pdf",
                        std::process::id(),
                        seq
                    ));
                    guard.0.push(tmp_pdf.clone());
                    convert_any_file_to_temp_pdf(src, &tmp_pdf)?;
                    let b = std::fs::read(&tmp_pdf)
                        .map_err(|e| format!("Geçici PDF okunamadı: {}", e))?;
                    pdf_bytes_list.push(b);
                }
            }
            drop(guard);
            let mut ws = PdfWorkspace::default();
            let pages = ws.merge_pdf_byte_list(&pdf_bytes_list, None)?;
            let (out, ()) =
                with_reserved_output(&sources[0], "_birlestirilmis", "pdf", sub, |p| ws.save_to(p))?;
            Ok(BatchConvertResult {
                primary_output: out.clone(),
                outputs: vec![out],
                summary: format!("{} dosya ({} sayfa) tek PDF'de birleştirildi", sources.len(), pages),
                failed_count: 0,
                error_details: Vec::new(),
            })
        }
        QuickTargetKind::BatchCompressPdfs => {
            let mut outputs = Vec::with_capacity(sources.len());
            let mut errors = Vec::new();
            for src in sources {
                match std::fs::read(src)
                    .map_err(|e| format!("PDF okunamadı: {}", e))
                    .and_then(|raw| {
                        compress_pdf_bytes(&raw, opts.compress_preset)
                            .map(|(b, _, _)| b)
                            .or_else(|_| compress_pdf_bytes_batch(&raw))
                    })
                    .and_then(|comp| {
                        let (out, ()) =
                            with_reserved_output(src, "_sikistirilmis", "pdf", sub, |p| {
                                write_bytes_atomic(p, &comp)
                                    .map_err(|e| format!("Sıkıştırılmış PDF kaydedilemedi: {}", e))
                            })?;
                        Ok(out)
                    }) {
                    Ok(out) => outputs.push(out),
                    Err(e) => errors.push(format_batch_err(src, &e)),
                }
            }
            if outputs.is_empty() {
                return Err(
                    errors
                        .into_iter()
                        .next()
                        .unwrap_or_else(|| "Hiçbir PDF sıkıştırılamadı.".to_string()),
                );
            }
            let primary = outputs[0].clone();
            let count = outputs.len();
            let failed_count = errors.len();
            let summary = if failed_count > 0 {
                format!("{} PDF sıkıştırıldı, {} başarısız", count, failed_count)
            } else {
                format!("{} PDF sıkıştırıldı", count)
            };
            Ok(BatchConvertResult {
                primary_output: primary,
                outputs,
                summary,
                failed_count,
                error_details: errors,
            })
        }
        QuickTargetKind::BatchPdfsToPng
        | QuickTargetKind::BatchPdfsToJpg
        | QuickTargetKind::BatchPdfsToTxt
        | QuickTargetKind::BatchPdfsToDocx
        | QuickTargetKind::BatchPdfsToHtml
        | QuickTargetKind::BatchImagesToPng
        | QuickTargetKind::BatchImagesToJpg
        | QuickTargetKind::BatchImagesToWebp
        | QuickTargetKind::BatchImagesToBmp => {
            let single_kind = match kind {
                QuickTargetKind::BatchPdfsToPng => QuickTargetKind::PdfToPng,
                QuickTargetKind::BatchPdfsToJpg => QuickTargetKind::PdfToJpg,
                QuickTargetKind::BatchPdfsToTxt => QuickTargetKind::PdfToTxt,
                QuickTargetKind::BatchPdfsToDocx => QuickTargetKind::PdfToDocx,
                QuickTargetKind::BatchPdfsToHtml => QuickTargetKind::PdfToHtml,
                QuickTargetKind::BatchImagesToPng => QuickTargetKind::ImageToPng,
                QuickTargetKind::BatchImagesToJpg => QuickTargetKind::ImageToJpg,
                QuickTargetKind::BatchImagesToWebp => QuickTargetKind::ImageToWebp,
                QuickTargetKind::BatchImagesToBmp => QuickTargetKind::ImageToBmp,
                _ => unreachable!(),
            };
            let mut outputs = Vec::with_capacity(sources.len());
            let mut errors = Vec::new();
            for src in sources {
                match execute_quick_convert_with_options(src, single_kind, opts) {
                    Ok(out) => outputs.push(out),
                    Err(e) => errors.push(format_batch_err(src, &e)),
                }
            }
            if outputs.is_empty() {
                return Err(
                    errors
                        .into_iter()
                        .next()
                        .unwrap_or_else(|| "Toplu dönüştürme başarısız oldu.".to_string()),
                );
            }
            let primary = outputs[0].clone();
            let count = outputs.len();
            let failed_count = errors.len();
            let summary = if failed_count > 0 {
                format!("{} dosya dönüştürüldü, {} başarısız", count, failed_count)
            } else {
                format!("{} dosya dönüştürüldü", count)
            };
            Ok(BatchConvertResult {
                primary_output: primary,
                outputs,
                summary,
                failed_count,
                error_details: errors,
            })
        }
        QuickTargetKind::BatchConvertToPdf => {
            let mut converted_outputs = Vec::with_capacity(sources.len());
            let mut passthrough_pdfs: Vec<PathBuf> = Vec::new();
            let mut errors = Vec::new();
            for src in sources {
                if file_ext_lower(src) == "pdf" {
                    passthrough_pdfs.push(src.clone());
                } else {
                    match convert_any_file_to_pdf_path(src, opts) {
                        Ok(out) => converted_outputs.push(out),
                        Err(e) => errors.push(format_batch_err(src, &e)),
                    }
                }
            }
            if converted_outputs.is_empty() {
                if !errors.is_empty() {
                    return Err(errors.join(" | "));
                }
                if let Some(first_pdf) = passthrough_pdfs.first().cloned() {
                    let n = passthrough_pdfs.len();
                    return Ok(BatchConvertResult {
                        primary_output: first_pdf,
                        outputs: passthrough_pdfs,
                        summary: format!("{} dosya zaten PDF biçiminde", n),
                        failed_count: 0,
                        error_details: Vec::new(),
                    });
                }
                return Err("Dosyalar PDF'ye dönüştürülemedi.".to_string());
            }
            let primary = converted_outputs[0].clone();
            let count = converted_outputs.len();
            let failed_count = errors.len();
            let summary = if failed_count > 0 {
                format!("{} dosya PDF'ye dönüştürüldü, {} başarısız", count, failed_count)
            } else if !passthrough_pdfs.is_empty() {
                format!(
                    "{} dosya PDF'ye dönüştürüldü ({} dosya zaten PDF)",
                    count,
                    passthrough_pdfs.len()
                )
            } else {
                format!("{} dosya PDF'ye dönüştürüldü", count)
            };
            Ok(BatchConvertResult {
                primary_output: primary,
                outputs: converted_outputs,
                summary,
                failed_count,
                error_details: errors,
            })
        }
        QuickTargetKind::BatchToTxt => {
            let mut outputs = Vec::with_capacity(sources.len());
            let mut errors = Vec::new();
            for src in sources {
                match convert_any_file_to_txt_path(src, opts) {
                    Ok(out) => outputs.push(out),
                    Err(e) => errors.push(format_batch_err(src, &e)),
                }
            }
            if outputs.is_empty() {
                return Err(
                    errors
                        .into_iter()
                        .next()
                        .unwrap_or_else(|| "Metin çıkarılabilecek dosya bulunamadı.".to_string()),
                );
            }
            let primary = outputs[0].clone();
            let count = outputs.len();
            let failed_count = errors.len();
            let summary = if failed_count > 0 {
                format!("{} dosya TXT'ye dönüştürüldü, {} başarısız", count, failed_count)
            } else {
                format!("{} dosya TXT'ye dönüştürüldü", count)
            };
            Ok(BatchConvertResult {
                primary_output: primary,
                outputs,
                summary,
                failed_count,
                error_details: errors,
            })
        }
        QuickTargetKind::BatchToHtml => {
            let mut outputs = Vec::with_capacity(sources.len());
            let mut errors = Vec::new();
            for src in sources {
                match convert_any_file_to_html_path(src, opts) {
                    Ok(out) => outputs.push(out),
                    Err(e) => errors.push(format_batch_err(src, &e)),
                }
            }
            if outputs.is_empty() {
                return Err(
                    errors
                        .into_iter()
                        .next()
                        .unwrap_or_else(|| "HTML'ye dönüştürülebilecek dosya bulunamadı.".to_string()),
                );
            }
            let primary = outputs[0].clone();
            let count = outputs.len();
            let failed_count = errors.len();
            let summary = if failed_count > 0 {
                format!("{} dosya HTML'ye dönüştürüldü, {} başarısız", count, failed_count)
            } else {
                format!("{} dosya HTML'ye dönüştürüldü", count)
            };
            Ok(BatchConvertResult {
                primary_output: primary,
                outputs,
                summary,
                failed_count,
                error_details: errors,
            })
        }
        other => {
            let mut outputs = Vec::with_capacity(sources.len());
            let mut errors = Vec::new();
            for src in sources {
                match execute_quick_convert_with_options(src, other, opts) {
                    Ok(out) => outputs.push(out),
                    Err(e) => errors.push(format_batch_err(src, &e)),
                }
            }
            if outputs.is_empty() {
                return Err(
                    errors
                        .into_iter()
                        .next()
                        .unwrap_or_else(|| "Dönüştürme başarısız oldu.".to_string()),
                );
            }
            let primary = outputs[0].clone();
            let count = outputs.len();
            let failed_count = errors.len();
            let summary = if failed_count > 0 {
                format!("{} dosya dönüştürüldü, {} başarısız", count, failed_count)
            } else {
                format!("{} dosya dönüştürüldü", count)
            };
            Ok(BatchConvertResult {
                primary_output: primary,
                outputs,
                summary,
                failed_count,
                error_details: errors,
            })
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// Saf Native Rust XLSX / XLSM Okuyucu & Çoklu Biçim Tablo Dönüştürücüsü (v1.4.1)
// ═══════════════════════════════════════════════════════════════════════════════

fn xml_attr<'a>(tag: &'a str, attr: &str) -> Option<&'a str> {
    for quote in ['"', '\''] {
        let needle = format!("{}={}", attr, quote);
        let mut search_from = 0usize;
        while let Some(rel_pos) = tag[search_from..].find(&needle) {
            let pos = search_from + rel_pos;
            let boundary_ok = pos > 0 && tag.as_bytes()[pos - 1].is_ascii_whitespace();
            if boundary_ok {
                let rest = &tag[pos + needle.len()..];
                if let Some(end) = rest.find(quote) {
                    return Some(&rest[..end]);
                }
            }
            search_from = pos + 1;
        }
    }
    None
}

fn parse_col_ref(cell_ref: &str) -> Option<usize> {
    let mut col: usize = 0;
    let mut found = false;
    for b in cell_ref.bytes() {
        if b.is_ascii_alphabetic() {
            let v = (b.to_ascii_uppercase() - b'A') as usize + 1;
            col = col.checked_mul(26)?.checked_add(v)?;
            found = true;
        } else {
            break;
        }
    }
    if found { Some(col - 1) } else { None }
}

fn col_index_to_excel_letters(mut col: usize) -> String {
    let mut chars = Vec::new();
    loop {
        chars.push((b'A' + (col % 26) as u8) as char);
        if col < 26 {
            break;
        }
        col = col / 26 - 1;
    }
    chars.into_iter().rev().collect()
}

fn strip_xml_tag_blocks(chunk: &str, tag_name: &str) -> String {
    let open_pat = format!("<{}", tag_name);
    let close_pat = format!("</{}>", tag_name);
    let mut out = String::with_capacity(chunk.len());
    let mut rest = chunk;
    while let Some(pos) = rest.find(&open_pat) {
        let after = &rest[pos + open_pat.len()..];
        let next_b = after.as_bytes().first().copied().unwrap_or(b' ');
        if next_b != b'>' && next_b != b' ' && next_b != b'/' && next_b != b'\t' && next_b != b'\r' && next_b != b'\n' {
            out.push_str(&rest[..pos + open_pat.len()]);
            rest = after;
            continue;
        }
        out.push_str(&rest[..pos]);
        let cand = &rest[pos..];
        let Some(gt) = cand.find('>') else {
            return out;
        };
        if cand[..gt].ends_with('/') {
            rest = &cand[gt + 1..];
            continue;
        }
        let body = &cand[gt + 1..];
        if let Some(close_pos) = body.find(&close_pat) {
            rest = &body[close_pos + close_pat.len()..];
        } else {
            return out;
        }
    }
    out.push_str(rest);
    out
}

pub(crate) fn parse_shared_strings_xml(xml: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(si_start) = rest.find("<si") {
        let after_si = &rest[si_start..];
        let nb = after_si.as_bytes().get(3).copied().unwrap_or(b' ');
        if nb != b'>' && nb != b' ' && nb != b'/' && nb != b'\t' && nb != b'\r' && nb != b'\n' {
            rest = &after_si[3..];
            continue;
        }
        let Some(tag_end) = after_si.find('>') else { break };
        if after_si[..tag_end].ends_with('/') {
            out.push(String::new());
            rest = &after_si[tag_end + 1..];
            continue;
        }
        let body = &after_si[tag_end + 1..];
        let Some(si_end) = body.find("</si>") else { break };
        let si_chunk = &body[..si_end];

        // <rPh>...</rPh> fonetik bloklarını tamamen çıkar, kalan tüm <t ...>...</t> parçalarını birleştir
        let cleaned = strip_xml_tag_blocks(si_chunk, "rPh");
        let mut item = String::new();
        let mut scan = cleaned.as_str();
        while let Some(t_pos) = scan.find("<t") {
            let candidate = &scan[t_pos..];
            let next_ch = candidate.as_bytes().get(2).copied().unwrap_or(b' ');
            if next_ch != b'>' && next_ch != b' ' && next_ch != b'/' {
                scan = &candidate[2..];
                continue;
            }
            let Some(gt) = candidate.find('>') else { break };
            if candidate[..gt].ends_with('/') {
                scan = &candidate[gt + 1..];
                continue;
            }
            let inner = &candidate[gt + 1..];
            let Some(t_close) = inner.find("</t>") else { break };
            item.push_str(&decode_xml_entities(&inner[..t_close]));
            scan = &inner[t_close + 4..];
        }
        out.push(item);
        rest = &body[si_end + 5..];
    }
    out
}

#[derive(Clone, Debug, Default)]
struct XlsxStyles {
    /// `cellXfs` index -> `numFmtId`
    xf_num_fmts: Vec<u32>,
    /// Custom `numFmtId` -> `formatCode`
    custom_fmts: HashMap<u32, String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum XlsxNumFmtKind {
    General,
    Date { with_time: bool },
    TimeOnly,
    Percent,
}

fn classify_xlsx_num_fmt(styles: &XlsxStyles, style_idx: Option<usize>) -> XlsxNumFmtKind {
    let Some(idx) = style_idx else {
        return XlsxNumFmtKind::General;
    };
    let Some(&fmt_id) = styles.xf_num_fmts.get(idx) else {
        return XlsxNumFmtKind::General;
    };
    match fmt_id {
        9 | 10 => return XlsxNumFmtKind::Percent,
        14..=17 => return XlsxNumFmtKind::Date { with_time: false },
        18..=21 | 45..=47 => return XlsxNumFmtKind::TimeOnly,
        22 => return XlsxNumFmtKind::Date { with_time: true },
        _ => {}
    }
    if let Some(code) = styles.custom_fmts.get(&fmt_id) {
        // İlk (pozitif) bölümdeki tırnak/köşeli parantez dışındaki biçim belirteçlerini incele
        let section = code.split(';').next().unwrap_or(code);
        let mut clean = String::new();
        let mut in_quotes = false;
        let mut in_bracket = false;
        let mut bracket_buf = String::new();
        let mut has_elapsed_time = false;
        let mut escaped = false;
        for ch in section.chars() {
            if escaped {
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
                continue;
            }
            if ch == '"' {
                in_quotes = !in_quotes;
                continue;
            }
            if in_quotes {
                continue;
            }
            if ch == '[' {
                in_bracket = true;
                bracket_buf.clear();
                continue;
            }
            if ch == ']' {
                in_bracket = false;
                let lb = bracket_buf.to_ascii_lowercase();
                if matches!(lb.as_str(), "h" | "hh" | "m" | "mm" | "s" | "ss") {
                    has_elapsed_time = true;
                }
                bracket_buf.clear();
                continue;
            }
            if in_bracket {
                bracket_buf.push(ch);
            } else {
                clean.push(ch.to_ascii_lowercase());
            }
        }
        if clean.contains('%') {
            return XlsxNumFmtKind::Percent;
        }
        // Sayı yer tutucusu (`#` veya `0`) içeren biçimler (ör. `#,##0.00 USD`, `#,##0 TRY`, `#,##0 adet`)
        // tarih değil sayısal biçimdir! Yalnızca `hh:mm:ss.00` gibi saniye kesirli saat biçimlerine izin ver.
        let has_numeric_placeholder = clean.contains('#')
            || (clean.contains('0') && !clean.contains(':'));
        if has_numeric_placeholder {
            return XlsxNumFmtKind::General;
        }
        let has_date = clean.contains('y') || clean.contains('d');
        let has_time = has_elapsed_time || clean.contains('h') || clean.contains('s');
        if has_date {
            return XlsxNumFmtKind::Date {
                with_time: has_time,
            };
        }
        if has_time {
            return XlsxNumFmtKind::TimeOnly;
        }
    }
    XlsxNumFmtKind::General
}

fn parse_xlsx_styles_xml(xml: &str) -> XlsxStyles {
    let mut styles = XlsxStyles::default();
    if let Some(nf_start) = xml.find("<numFmts") {
        let rest = &xml[nf_start..];
        let end = rest.find("</numFmts>").unwrap_or(rest.len());
        let mut scan = &rest[..end];
        while let Some(pos) = scan.find("<numFmt") {
            let cand = &scan[pos..];
            let nb = cand.as_bytes().get(7).copied().unwrap_or(b' ');
            if nb != b' ' && nb != b'>' && nb != b'/' {
                scan = &cand[7..];
                continue;
            }
            let Some(gt) = cand.find('>') else { break };
            let tag = &cand[..gt];
            if let (Some(id_s), Some(code)) = (xml_attr(tag, "numFmtId"), xml_attr(tag, "formatCode"))
            {
                if let Ok(id) = id_s.trim().parse::<u32>() {
                    styles.custom_fmts.insert(id, decode_xml_entities(code));
                }
            }
            scan = &cand[gt + 1..];
        }
    }
    if let Some(xfs_start) = xml.find("<cellXfs") {
        let rest = &xml[xfs_start..];
        let end = rest.find("</cellXfs>").unwrap_or(rest.len());
        let mut scan = &rest[..end];
        while let Some(pos) = scan.find("<xf") {
            let cand = &scan[pos..];
            let nb = cand.as_bytes().get(3).copied().unwrap_or(b' ');
            if nb != b' ' && nb != b'>' && nb != b'/' {
                scan = &cand[3..];
                continue;
            }
            let Some(gt) = cand.find('>') else { break };
            let tag = &cand[..gt];
            let fmt_id = xml_attr(tag, "numFmtId")
                .and_then(|s| s.trim().parse::<u32>().ok())
                .unwrap_or(0);
            styles.xf_num_fmts.push(fmt_id);
            scan = &cand[gt + 1..];
        }
    }
    styles
}

fn format_excel_serial_time(serial: f64) -> Option<String> {
    if !serial.is_finite() || serial < 0.0 || serial > 2_958_465.0 {
        return None;
    }
    let total_secs = ((serial.fract().max(0.0)) * 86400.0).round() as u32 % 86400;
    let hh = total_secs / 3600;
    let mm = (total_secs % 3600) / 60;
    let ss = total_secs % 60;
    if ss > 0 {
        Some(format!("{:02}:{:02}:{:02}", hh, mm, ss))
    } else {
        Some(format!("{:02}:{:02}", hh, mm))
    }
}

/// Excel 1900 seri tarih numarasını (1900 artık yıl hatası dahil) `GG.AA.YYYY` biçimine çevirir.
fn format_excel_serial_date(serial: f64, with_time: bool) -> Option<String> {
    if !serial.is_finite() || serial < 0.0 || serial > 2_958_465.0 {
        return None;
    }
    let mut whole_days = serial.floor() as i64;
    let frac = (serial - whole_days as f64).max(0.0);
    let mut total_secs = if with_time {
        (frac * 86400.0).round() as i64
    } else {
        0
    };
    if total_secs >= 86400 {
        whole_days += total_secs / 86400;
        total_secs %= 86400;
    }
    // Excel 1900 sisteminde 60. gün var olmayan 29.02.1900'dur; 61+ için 1 gün düşülür.
    // 1899-12-31 = Unix epoch - 25568 gün; 1900-01-01 (seri=1) = -25567.
    let adj_days = if whole_days >= 60 {
        whole_days - 1
    } else {
        whole_days
    };
    // Civil date from days since 1970-01-01 (Howard Hinnant algoritması)
    let z = (adj_days - 25568) + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let mut y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 {
        y += 1;
    }
    if with_time && (frac > 1e-6 || total_secs > 0) {
        let hh = (total_secs / 3600) % 24;
        let mm = (total_secs % 3600) / 60;
        Some(format!("{:02}.{:02}.{:04} {:02}:{:02}", d, m, y, hh, mm))
    } else {
        Some(format!("{:02}.{:02}.{:04}", d, m, y))
    }
}

fn format_xlsx_float_clean(n: f64) -> String {
    if !n.is_finite() {
        return String::new();
    }
    if n == 0.0 {
        return "0".to_string();
    }
    let abs = n.abs();
    if abs < 1e-6 || abs >= 1e15 {
        return format!("{:e}", n);
    }
    if n.fract() == 0.0 {
        return format!("{:.0}", n);
    }
    // 12 ondalık basamağa yuvarlayarak IEEE-754 gürültüsünü (`0.30000000000000004` → `0.3`) gider
    let s = format!("{:.12}", n);
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        s
    }
}

fn format_xlsx_numeric_value(raw_v: &str, styles: &XlsxStyles, style_idx: Option<usize>) -> String {
    let trimmed = raw_v.trim();
    let Ok(num) = trimmed.parse::<f64>() else {
        return trimmed.to_string();
    };
    if !num.is_finite() {
        return trimmed.to_string();
    }
    match classify_xlsx_num_fmt(styles, style_idx) {
        XlsxNumFmtKind::Date { with_time } => {
            format_excel_serial_date(num, with_time).unwrap_or_else(|| format_xlsx_float_clean(num))
        }
        XlsxNumFmtKind::TimeOnly => {
            format_excel_serial_time(num).unwrap_or_else(|| format_xlsx_float_clean(num))
        }
        XlsxNumFmtKind::Percent => {
            let pct = num * 100.0;
            let cleaned = if (pct - pct.round()).abs() < 1e-6 {
                format!("{:.0}", pct.round())
            } else {
                let s = format!("{:.2}", pct);
                s.trim_end_matches('0').trim_end_matches('.').to_string()
            };
            format!("%{}", cleaned)
        }
        XlsxNumFmtKind::General => format_xlsx_float_clean(num),
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn parse_xlsx_sheet_xml(
    xml: &str,
    shared: &[String],
) -> Result<Vec<Vec<String>>, String> {
    parse_xlsx_sheet_xml_with_styles(xml, shared, &XlsxStyles::default())
}

fn parse_xlsx_sheet_xml_with_styles(
    xml: &str,
    shared: &[String],
    styles: &XlsxStyles,
) -> Result<Vec<Vec<String>>, String> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut rest = xml;
    let mut max_cols_seen: usize = 0;

    while let Some(row_pos) = rest.find("<row") {
        let after_row = &rest[row_pos..];
        let next_b = after_row.as_bytes().get(4).copied().unwrap_or(b' ');
        if next_b != b'>' && next_b != b' ' && next_b != b'/' {
            rest = &after_row[4..];
            continue;
        }
        let Some(row_gt) = after_row.find('>') else { break };
        if after_row[..row_gt].ends_with('/') {
            rest = &after_row[row_gt + 1..];
            continue;
        }
        let row_body = &after_row[row_gt + 1..];
        let Some(row_end) = row_body.find("</row>") else { break };
        let row_chunk = &row_body[..row_end];

        let mut row_cells: Vec<String> = Vec::new();
        let mut c_scan = row_chunk;
        let mut seq_col = 0usize;

        while let Some(c_pos) = c_scan.find("<c") {
            let cand = &c_scan[c_pos..];
            let nb = cand.as_bytes().get(2).copied().unwrap_or(b' ');
            if nb != b'>' && nb != b' ' && nb != b'/' {
                c_scan = &cand[2..];
                continue;
            }
            let Some(c_gt) = cand.find('>') else { break };
            let c_tag = &cand[..c_gt];
            let self_closing = c_tag.ends_with('/');
            let col_idx = if let Some(r_attr) = xml_attr(c_tag, "r") {
                if r_attr
                    .bytes()
                    .next()
                    .map(|b| b.is_ascii_alphabetic())
                    .unwrap_or(false)
                {
                    let parsed = parse_col_ref(r_attr).ok_or_else(|| {
                        format!("Geçersiz veya çok büyük XLSX sütun başvurusu: {}", r_attr)
                    })?;
                    if parsed >= MAX_XLSX_COLS {
                        return Err(format!(
                            "XLSX sütun indeksi güvenli sınırı ({}) aşıyor: {}",
                            MAX_XLSX_COLS, r_attr
                        ));
                    }
                    parsed
                } else {
                    seq_col
                }
            } else {
                seq_col
            };
            if col_idx >= MAX_XLSX_COLS {
                return Err(format!(
                    "XLSX sütun sayısı güvenli sınırı ({}) aşıyor.",
                    MAX_XLSX_COLS
                ));
            }
            seq_col = col_idx + 1;
            let cell_type = xml_attr(c_tag, "t").unwrap_or("n");
            let style_idx = xml_attr(c_tag, "s").and_then(|s| s.trim().parse::<usize>().ok());

            if self_closing {
                c_scan = &cand[c_gt + 1..];
                continue;
            }
            let c_inner_all = &cand[c_gt + 1..];
            let Some(c_close) = c_inner_all.find("</c>") else { break };
            let c_inner = &c_inner_all[..c_close];

            let value = if cell_type == "inlineStr" {
                let cleaned_inner = strip_xml_tag_blocks(c_inner, "rPh");
                let mut text = String::new();
                let mut ts = cleaned_inner.as_str();
                while let Some(tp) = ts.find("<t") {
                    let tc = &ts[tp..];
                    let tb = tc.as_bytes().get(2).copied().unwrap_or(b' ');
                    if tb != b'>' && tb != b' ' && tb != b'/' {
                        ts = &tc[2..];
                        continue;
                    }
                    let Some(tgt) = tc.find('>') else { break };
                    if tc[..tgt].ends_with('/') {
                        ts = &tc[tgt + 1..];
                        continue;
                    }
                    let t_rest = &tc[tgt + 1..];
                    let Some(tend) = t_rest.find("</t>") else { break };
                    text.push_str(&decode_xml_entities(&t_rest[..tend]));
                    ts = &t_rest[tend + 4..];
                }
                text
            } else {
                let mut raw_v = None;
                let mut v_scan = c_inner;
                while let Some(vp) = v_scan.find("<v") {
                    let vc = &v_scan[vp..];
                    let vb = vc.as_bytes().get(2).copied().unwrap_or(b' ');
                    if vb != b'>' && vb != b' ' && vb != b'/' && vb != b'\t' && vb != b'\r' && vb != b'\n' {
                        v_scan = &vc[2..];
                        continue;
                    }
                    let Some(vgt) = vc.find('>') else { break };
                    if vc[..vgt].ends_with('/') {
                        raw_v = Some(String::new());
                        break;
                    }
                    let vrest = &vc[vgt + 1..];
                    if let Some(vend) = vrest.find("</v>") {
                        raw_v = Some(decode_xml_entities(&vrest[..vend]));
                    }
                    break;
                }
                match (cell_type, raw_v) {
                    ("s", Some(idx_s)) => idx_s
                        .trim()
                        .parse::<usize>()
                        .ok()
                        .and_then(|i| shared.get(i).cloned())
                        .unwrap_or_default(),
                    ("b", Some(b)) => {
                        if b.trim() == "1" {
                            "DOĞRU".to_string()
                        } else {
                            "YANLIŞ".to_string()
                        }
                    }
                    ("n", Some(v)) => format_xlsx_numeric_value(&v, styles, style_idx),
                    (_, Some(v)) => v,
                    _ => String::new(),
                }
            };

            if !value.is_empty() {
                let needed_cols = col_idx + 1;
                let projected_cols = max_cols_seen.max(needed_cols);
                let projected_cells = rows
                    .len()
                    .saturating_add(1)
                    .checked_mul(projected_cols)
                    .unwrap_or(usize::MAX);
                if projected_cells > MAX_XLSX_CELLS {
                    return Err(format!(
                        "XLSX sayfası güvenli hücre sınırını ({}) aşıyor.",
                        MAX_XLSX_CELLS
                    ));
                }
                if row_cells.len() <= col_idx {
                    row_cells.resize(needed_cols, String::new());
                }
                row_cells[col_idx] = value;
            }
            c_scan = &c_inner_all[c_close + 4..];
        }

        if row_cells.iter().any(|c| !c.is_empty()) {
            max_cols_seen = max_cols_seen.max(row_cells.len());
            let total_cells = rows
                .len()
                .saturating_add(1)
                .checked_mul(max_cols_seen)
                .unwrap_or(usize::MAX);
            if total_cells > MAX_XLSX_CELLS {
                return Err(format!(
                    "XLSX sayfası güvenli hücre sınırını ({}) aşıyor.",
                    MAX_XLSX_CELLS
                ));
            }
            rows.push(row_cells);
        }
        rest = &row_body[row_end + 6..];
    }

    let max_cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    if rows
        .len()
        .checked_mul(max_cols)
        .map(|t| t > MAX_XLSX_CELLS)
        .unwrap_or(true)
    {
        return Err(format!(
            "XLSX sayfası güvenli hücre sınırını ({}) aşıyor.",
            MAX_XLSX_CELLS
        ));
    }
    for r in &mut rows {
        if r.len() < max_cols {
            r.resize(max_cols, String::new());
        }
    }
    Ok(rows)
}

fn normalize_xlsx_rel_target(target: &str) -> String {
    let replaced = target.replace('\\', "/");
    let trimmed = replaced.trim();
    let is_abs = trimmed.starts_with('/');
    let raw_no_dot = trimmed.trim_start_matches("./");
    let mut parts: Vec<&str> = Vec::new();
    if !is_abs && !raw_no_dot.starts_with("xl/") {
        parts.push("xl");
    }
    for seg in trimmed.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    parts.join("/")
}

pub fn read_xlsx_sheets(path: &Path) -> Result<Vec<(String, Vec<Vec<String>>)>, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("XLSX açılamadı: {}", e))?;
    let mut archive =
        ZipArchive::new(file).map_err(|e| format!("Geçersiz XLSX arşivi: {}", e))?;

    let shared = match archive.by_name("xl/sharedStrings.xml") {
        Ok(f) => {
            let ss_xml = read_zip_entry_to_string_capped(f, "xl/sharedStrings.xml")?;
            parse_shared_strings_xml(&ss_xml)
        }
        Err(ZipError::FileNotFound) => Vec::new(),
        Err(e) => return Err(format!("XLSX sharedStrings.xml okunamadı: {}", e)),
    };

    let styles = match archive.by_name("xl/styles.xml") {
        Ok(f) => {
            let st_xml = read_zip_entry_to_string_capped(f, "xl/styles.xml")?;
            parse_xlsx_styles_xml(&st_xml)
        }
        Err(_) => XlsxStyles::default(),
    };

    // İlişki haritası (rId -> target path)
    let mut rel_map: HashMap<String, String> = HashMap::new();
    match archive.by_name("xl/_rels/workbook.xml.rels") {
        Ok(f) => {
            let rels_xml = read_zip_entry_to_string_capped(f, "xl/_rels/workbook.xml.rels")?;
            let mut scan = rels_xml.as_str();
            while let Some(pos) = scan.find("<Relationship") {
                let cand = &scan[pos..];
                let Some(gt) = cand.find('>') else { break };
                let tag = &cand[..gt];
                if let (Some(id), Some(target)) = (xml_attr(tag, "Id"), xml_attr(tag, "Target")) {
                    let full = normalize_xlsx_rel_target(target);
                    rel_map.insert(id.to_string(), full);
                }
                scan = &cand[gt + 1..];
            }
        }
        Err(ZipError::FileNotFound) => {}
        Err(e) => return Err(format!("XLSX workbook.xml.rels okunamadı: {}", e)),
    }

    // Çalışma sayfası sırası (xl/workbook.xml)
    let mut sheet_entries: Vec<(String, String)> = Vec::new();
    match archive.by_name("xl/workbook.xml") {
        Ok(f) => {
            let wb_xml = read_zip_entry_to_string_capped(f, "xl/workbook.xml")?;
            let mut scan = wb_xml.as_str();
            while let Some(pos) = scan.find("<sheet") {
                let cand = &scan[pos..];
                let nb = cand.as_bytes().get(6).copied().unwrap_or(b' ');
                if nb != b' ' && nb != b'>' && nb != b'/' {
                    scan = &cand[6..];
                    continue;
                }
                let Some(gt) = cand.find('>') else { break };
                let tag = &cand[..gt];
                if let Some(name) = xml_attr(tag, "name") {
                    let rid = xml_attr(tag, "r:id").or_else(|| xml_attr(tag, "id"));
                    if let Some(target) = rid.and_then(|r| rel_map.get(r)) {
                        sheet_entries.push((decode_xml_entities(name), target.clone()));
                    }
                }
                scan = &cand[gt + 1..];
            }
        }
        Err(ZipError::FileNotFound) => {}
        Err(e) => return Err(format!("XLSX workbook.xml okunamadı: {}", e)),
    }

    // Yedek: doğrudan xl/worksheets/sheet*.xml taraması
    if sheet_entries.is_empty() {
        let mut names: Vec<String> = (0..archive.len())
            .filter_map(|i| archive.by_index(i).ok().map(|f| f.name().to_string()))
            .filter(|n| n.starts_with("xl/worksheets/sheet") && n.ends_with(".xml"))
            .collect();
        names.sort();
        for (idx, p) in names.into_iter().enumerate() {
            sheet_entries.push((format!("Sayfa{}", idx + 1), p));
        }
    }

    if sheet_entries.is_empty() {
        return Err("XLSX içinde okunabilir çalışma sayfası bulunamadı.".to_string());
    }

    if sheet_entries.len() > MAX_XLSX_SHEETS {
        return Err(format!(
            "XLSX çalışma sayfası sayısı güvenlik sınırını aşıyor (en fazla {} sayfa).",
            MAX_XLSX_SHEETS
        ));
    }

    let mut out = Vec::with_capacity(sheet_entries.len());
    let mut cumulative_cells: usize = 0;
    for (sheet_name, zip_path) in sheet_entries {
        match archive.by_name(&zip_path) {
            Ok(f) => {
                let xml = read_zip_entry_to_string_capped(f, &sheet_name)?;
                let rows = parse_xlsx_sheet_xml_with_styles(&xml, &shared, &styles)?;
                let sheet_cells: usize = rows.iter().map(Vec::len).sum();
                cumulative_cells = cumulative_cells.saturating_add(sheet_cells);
                if cumulative_cells > MAX_XLSX_CELLS {
                    return Err(format!(
                        "XLSX toplam hücre sayısı güvenlik sınırını aşıyor (en fazla {} hücre).",
                        MAX_XLSX_CELLS
                    ));
                }
                out.push((sheet_name, rows));
            }
            Err(ZipError::FileNotFound) => {}
            Err(e) => return Err(format!("Sayfa okunamadı ({}): {}", sheet_name, e)),
        }
    }
    if out.is_empty() {
        return Err("XLSX sayfaları okunamadı.".to_string());
    }
    Ok(out)
}

fn escape_csv_cell(cell: &str) -> String {
    if cell.contains(',') || cell.contains('"') || cell.contains('\n') || cell.contains('\r') {
        format!("\"{}\"", cell.replace('"', "\"\""))
    } else {
        cell.to_string()
    }
}

fn export_sheets_to_csv(sheets: &[(String, Vec<Vec<String>>)], target: &Path) -> Result<(), String> {
    let mut out = String::from("\u{FEFF}");
    let multi = sheets.len() > 1;
    for (idx, (name, rows)) in sheets.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        if multi {
            out.push_str(&format!("# {}\n", name));
        }
        for row in rows {
            for (c, cell) in row.iter().enumerate() {
                if c > 0 {
                    out.push(',');
                }
                out.push_str(&escape_csv_cell(cell));
            }
            out.push_str("\r\n");
        }
    }
    write_bytes_atomic(target, out.as_bytes()).map_err(|e| format!("CSV kaydedilemedi: {}", e))
}

fn export_sheets_to_txt(sheets: &[(String, Vec<Vec<String>>)], target: &Path) -> Result<(), String> {
    let mut out = String::from("\u{FEFF}");
    let multi = sheets.len() > 1;
    for (idx, (name, rows)) in sheets.iter().enumerate() {
        if idx > 0 {
            out.push_str("\n\n");
        }
        if multi {
            out.push_str(&format!("=== {} ===\n", name));
        }
        for row in rows {
            out.push_str(&row.join("\t"));
            out.push('\n');
        }
    }
    write_bytes_atomic(target, out.as_bytes()).map_err(|e| format!("TXT kaydedilemedi: {}", e))
}

fn export_sheets_to_html(
    sheets: &[(String, Vec<Vec<String>>)],
    title: &str,
    target: &Path,
) -> Result<(), String> {
    let mut sections = String::new();
    for (name, rows) in sheets {
        sections.push_str(&format!("<h2>{}</h2>\n<div class=\"wrap\"><table>\n", xml_escape(name)));
        for (r_idx, row) in rows.iter().enumerate() {
            let tag = if r_idx == 0 { "th" } else { "td" };
            sections.push_str("<tr>");
            for cell in row {
                sections.push_str(&format!("<{}>{}</{}>", tag, xml_escape(cell), tag));
            }
            sections.push_str("</tr>\n");
        }
        sections.push_str("</table></div>\n");
    }
    let html = format!(
        "<!DOCTYPE html>\n<html lang=\"tr\">\n<head>\n<meta charset=\"utf-8\">\n<title>{}</title>\n\
         <style>body{{font-family:'Segoe UI',system-ui,sans-serif;margin:28px;background:#f8fafc;color:#0f172a;}}\
         h1{{font-size:1.35rem;margin:0 0 18px;}}h2{{font-size:1.05rem;margin:22px 0 8px;color:#334155;}}\
         .wrap{{overflow-x:auto;background:#fff;border:1px solid #e2e8f0;border-radius:10px;}}\
         table{{border-collapse:collapse;width:100%;font-size:0.9rem;}}\
         th,td{{border:1px solid #e2e8f0;padding:7px 11px;text-align:left;white-space:nowrap;}}\
         th{{background:#f1f5f9;font-weight:600;}}tr:nth-child(even) td{{background:#f8fafc;}}</style>\n\
         </head>\n<body><h1>{}</h1>\n{}</body>\n</html>\n",
        xml_escape(title),
        xml_escape(title),
        sections
    );
    write_bytes_atomic(target, html.as_bytes()).map_err(|e| format!("HTML kaydedilemedi: {}", e))
}

fn export_sheets_to_docx(
    sheets: &[(String, Vec<Vec<String>>)],
    target: &Path,
) -> Result<(), String> {
    let mut body = String::new();
    for (idx, (name, rows)) in sheets.iter().enumerate() {
        if idx > 0 {
            body.push_str("<w:p><w:r><w:br w:type=\"page\"/></w:r></w:p>");
        }
        body.push_str(&format!(
            "<w:p><w:r><w:rPr><w:b/><w:sz w:val=\"28\"/></w:rPr><w:t>{}</w:t></w:r></w:p>",
            xml_escape(name)
        ));
        if rows.is_empty() {
            continue;
        }
        body.push_str(
            "<w:tbl><w:tblPr><w:tblBorders>\
             <w:top w:val=\"single\" w:sz=\"4\" w:color=\"CBD5E1\"/>\
             <w:left w:val=\"single\" w:sz=\"4\" w:color=\"CBD5E1\"/>\
             <w:bottom w:val=\"single\" w:sz=\"4\" w:color=\"CBD5E1\"/>\
             <w:right w:val=\"single\" w:sz=\"4\" w:color=\"CBD5E1\"/>\
             <w:insideH w:val=\"single\" w:sz=\"4\" w:color=\"E2E8F0\"/>\
             <w:insideV w:val=\"single\" w:sz=\"4\" w:color=\"E2E8F0\"/>\
             </w:tblBorders></w:tblPr>",
        );
        for (r_idx, row) in rows.iter().enumerate() {
            body.push_str("<w:tr>");
            for cell in row {
                let shd = if r_idx == 0 {
                    "<w:tcPr><w:shd w:val=\"clear\" w:color=\"auto\" w:fill=\"F1F5F9\"/></w:tcPr>"
                } else {
                    ""
                };
                let bld = if r_idx == 0 { "<w:rPr><w:b/></w:rPr>" } else { "" };
                body.push_str(&format!(
                    "<w:tc>{}<w:p><w:r>{}<w:t xml:space=\"preserve\">{}</w:t></w:r></w:p></w:tc>",
                    shd,
                    bld,
                    xml_escape(cell)
                ));
            }
            body.push_str("</w:tr>");
        }
        body.push_str("</w:tbl>");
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
    write_bytes_atomic(target, &buf.into_inner()).map_err(|e| format!("DOCX kaydedilemedi: {}", e))
}

fn export_sheets_to_json(
    sheets: &[(String, Vec<Vec<String>>)],
    target: &Path,
) -> Result<(), String> {
    let sheet_to_val = |rows: &[Vec<String>]| -> serde_json::Value {
        if rows.is_empty() {
            return serde_json::Value::Array(Vec::new());
        }
        let mut seen_headers: HashMap<String, usize> = HashMap::new();
        let headers: Vec<String> = rows[0]
            .iter()
            .enumerate()
            .map(|(i, h)| {
                let t = h.trim();
                let base = if t.is_empty() {
                    format!("Sutun_{}", i + 1)
                } else {
                    t.to_string()
                };
                let count = seen_headers.entry(base.clone()).or_insert(0);
                *count += 1;
                if *count == 1 {
                    base
                } else {
                    format!("{}_{}", base, *count)
                }
            })
            .collect();
        let mut arr = Vec::new();
        for row in rows.iter().skip(1) {
            let mut obj = serde_json::Map::new();
            for (i, key) in headers.iter().enumerate() {
                let v = row.get(i).cloned().unwrap_or_default();
                obj.insert(key.clone(), serde_json::Value::String(v));
            }
            arr.push(serde_json::Value::Object(obj));
        }
        serde_json::Value::Array(arr)
    };

    let root = if sheets.len() == 1 {
        sheet_to_val(&sheets[0].1)
    } else {
        let mut map = serde_json::Map::new();
        for (name, rows) in sheets {
            map.insert(name.clone(), sheet_to_val(rows));
        }
        serde_json::Value::Object(map)
    };
    let pretty = serde_json::to_string_pretty(&root)
        .map_err(|e| format!("JSON oluşturulamadı: {}", e))?;
    write_bytes_atomic(target, pretty.as_bytes()).map_err(|e| format!("JSON kaydedilemedi: {}", e))
}

/// XLSX çalışma sayfalarını ızgara çizgili, başlıklı, otomatik dikey/yatay A4 PDF 1.4 olarak dışa aktarır.
fn export_sheets_to_pdf(
    sheets: &[(String, Vec<Vec<String>>)],
    title: &str,
    target: &Path,
) -> Result<(), String> {
    if sheets.is_empty() {
        return Err("Dışa aktarılacak çalışma sayfası bulunamadı.".to_string());
    }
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

    let mut page_specs: Vec<(f32, f32, Vec<Operation>)> = Vec::new();
    for (sheet_name, rows) in sheets {
        let ncols = rows.iter().map(Vec::len).max().unwrap_or(1).max(1);
        let landscape = ncols > 5;
        let (pw, ph) = if landscape {
            (841.89_f32, 595.28_f32)
        } else {
            (595.28_f32, 841.89_f32)
        };
        let margin = 36.0_f32;
        let usable_w = pw - margin * 2.0;

        // Sütun genişliklerini içerik uzunluğuna göre orantılı paylaştır
        let mut weights = vec![6.0_f32; ncols];
        for row in rows.iter().take(200) {
            for (c, cell) in row.iter().enumerate() {
                if c < ncols {
                    let len = cell.chars().count().clamp(4, 34) as f32;
                    if len > weights[c] {
                        weights[c] = len;
                    }
                }
            }
        }
        let sum_w: f32 = weights.iter().sum::<f32>().max(1.0);
        let col_widths: Vec<f32> = weights
            .iter()
            .map(|w| (w / sum_w) * usable_w)
            .collect();

        let row_h = 18.0_f32;
        let top_y = ph - margin - 24.0;
        let usable_h = top_y - (margin + 22.0);
        let rows_per_page = (usable_h / row_h).floor().max(1.0) as usize;
        let header_row = rows
            .first()
            .cloned()
            .unwrap_or_else(|| vec!["(Boş çalışma sayfası)".to_string()]);
        let data_rows: &[Vec<String>] = if rows.len() > 1 { &rows[1..] } else { &[] };
        let data_per_page = rows_per_page.saturating_sub(1).max(1);

        let chunks: Vec<&[Vec<String>]> = if data_rows.is_empty() {
            vec![&[][..]]
        } else {
            data_rows.chunks(data_per_page).collect()
        };

        for chunk in chunks {
            let mut ops = Vec::new();
            let heading = if sheets.len() > 1 {
                format!("{} — {}", title, sheet_name)
            } else {
                title.to_string()
            };
            ops.push(Operation::new("rg", vec![0.06_f32.into(), 0.09_f32.into(), 0.16_f32.into()]));
            ops.push(Operation::new("BT", vec![]));
            ops.push(Operation::new("Tf", vec![Object::Name(b"F2".to_vec()), 11.5_f32.into()]));
            ops.push(Operation::new("Td", vec![margin.into(), (ph - margin - 6.0).into()]));
            ops.push(Operation::new("Tj", vec![Object::string_literal(encode_pdf_turkish_winansi(&heading))]));
            ops.push(Operation::new("ET", vec![]));

            let mut all_page_rows: Vec<(&[String], bool)> = Vec::with_capacity(chunk.len() + 1);
            if !header_row.is_empty() {
                all_page_rows.push((&header_row, true));
            }
            for dr in chunk {
                all_page_rows.push((dr, false));
            }

            let font_sz = if ncols > 14 {
                6.4_f32
            } else if ncols > 10 {
                7.2_f32
            } else if ncols > 7 {
                8.0_f32
            } else {
                8.8_f32
            };
            let mut y = top_y;
            for (r_i, (cells, is_hdr)) in all_page_rows.iter().enumerate() {
                let y_bot = y - row_h;
                // Satır arka planı (başlık veya zebra)
                if *is_hdr {
                    ops.push(Operation::new("rg", vec![0.91_f32.into(), 0.94_f32.into(), 0.97_f32.into()]));
                    ops.push(Operation::new("re", vec![margin.into(), y_bot.into(), usable_w.into(), row_h.into()]));
                    ops.push(Operation::new("f", vec![]));
                } else if r_i % 2 == 0 {
                    ops.push(Operation::new("rg", vec![0.975_f32.into(), 0.985_f32.into(), 0.995_f32.into()]));
                    ops.push(Operation::new("re", vec![margin.into(), y_bot.into(), usable_w.into(), row_h.into()]));
                    ops.push(Operation::new("f", vec![]));
                }
                // Hücre metinleri + kenarlıklar
                ops.push(Operation::new("RG", vec![0.80_f32.into(), 0.84_f32.into(), 0.89_f32.into()]));
                ops.push(Operation::new("w", vec![0.5_f32.into()]));
                let mut x = margin;
                for (c, &cw) in col_widths.iter().enumerate() {
                    ops.push(Operation::new("re", vec![x.into(), y_bot.into(), cw.into(), row_h.into()]));
                    ops.push(Operation::new("S", vec![]));
                    if let Some(txt) = cells.get(c) {
                        if !txt.is_empty() {
                            let max_chars = ((cw - 5.0).max(2.0) / (font_sz * 0.54)).floor().max(1.0) as usize;
                            let clipped = if txt.chars().count() > max_chars {
                                if max_chars <= 1 {
                                    txt.chars().take(1).collect()
                                } else {
                                    let mut s: String = txt.chars().take(max_chars - 1).collect();
                                    s.push('…');
                                    s
                                }
                            } else {
                                txt.clone()
                            };
                            ops.push(Operation::new("rg", vec![0.08_f32.into(), 0.11_f32.into(), 0.18_f32.into()]));
                            ops.push(Operation::new("BT", vec![]));
                            ops.push(Operation::new(
                                "Tf",
                                vec![
                                    Object::Name(if *is_hdr { b"F2".to_vec() } else { b"F1".to_vec() }),
                                    font_sz.into(),
                                ],
                            ));
                            ops.push(Operation::new(
                                "Td",
                                vec![(x + 3.5).into(), (y_bot + 5.5).into()],
                            ));
                            ops.push(Operation::new(
                                "Tj",
                                vec![Object::string_literal(encode_pdf_turkish_winansi(&clipped))],
                            ));
                            ops.push(Operation::new("ET", vec![]));
                        }
                    }
                    x += cw;
                }
                y = y_bot;
            }
            page_specs.push((pw, ph, ops));
            if page_specs.len() >= MAX_EXPORT_PDF_PAGES {
                break;
            }
        }
        if page_specs.len() >= MAX_EXPORT_PDF_PAGES {
            break;
        }
    }

    let total_pages = page_specs.len().max(1);
    let mut kids: Vec<Object> = Vec::with_capacity(total_pages);
    for (p_idx, (pw, ph, mut ops)) in page_specs.into_iter().enumerate() {
        let footer = format!("Sayfa {} / {}", p_idx + 1, total_pages);
        ops.push(Operation::new("rg", vec![0.42_f32.into(), 0.46_f32.into(), 0.54_f32.into()]));
        ops.push(Operation::new("BT", vec![]));
        ops.push(Operation::new("Tf", vec![Object::Name(b"F1".to_vec()), 8.5_f32.into()]));
        ops.push(Operation::new("Td", vec![(pw * 0.5 - 24.0).into(), 18.0_f32.into()]));
        ops.push(Operation::new("Tj", vec![Object::string_literal(encode_pdf_turkish_winansi(&footer))]));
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
    write_bytes_atomic(target, &out).map_err(|e| format!("PDF yazılamadı: {}", e))
}

fn detect_delimiter_outside_quotes(text: &str) -> char {
    let mut tabs = 0usize;
    let mut semis = 0usize;
    let mut commas = 0usize;
    let mut in_quotes = false;
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0usize;
    let mut lines_checked = 0usize;

    while i < chars.len() && lines_checked < 5 {
        let ch = chars[i];
        if in_quotes {
            if ch == '"' {
                if i + 1 < chars.len() && chars[i + 1] == '"' {
                    i += 2;
                    continue;
                }
                in_quotes = false;
            }
        } else if ch == '"' {
            in_quotes = true;
        } else if ch == '\t' {
            tabs += 1;
        } else if ch == ';' {
            semis += 1;
        } else if ch == ',' {
            commas += 1;
        } else if ch == '\r' || ch == '\n' {
            if ch == '\r' && i + 1 < chars.len() && chars[i + 1] == '\n' {
                i += 1;
            }
            lines_checked += 1;
            if tabs > 0 || semis > 0 || commas > 0 {
                break;
            }
        }
        i += 1;
    }

    if tabs > semis && tabs > commas {
        '\t'
    } else if semis > commas {
        ';'
    } else {
        ','
    }
}

#[allow(dead_code)]
pub(crate) fn parse_delimited_text(raw: &str) -> Vec<Vec<String>> {
    parse_delimited_text_with_sep(raw, None)
}

pub(crate) fn parse_delimited_text_with_sep(raw: &str, forced_sep: Option<char>) -> Vec<Vec<String>> {
    let text = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
    let sep = forced_sep.unwrap_or_else(|| detect_delimiter_outside_quotes(text));

    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut cell = String::new();
    let mut in_quotes = false;
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if in_quotes {
            if ch == '"' {
                if i + 1 < chars.len() && chars[i + 1] == '"' {
                    cell.push('"');
                    i += 2;
                    continue;
                }
                in_quotes = false;
            } else {
                cell.push(ch);
            }
        } else if ch == '"' && cell.is_empty() {
            in_quotes = true;
        } else if ch == sep {
            row.push(std::mem::take(&mut cell));
        } else if ch == '\r' || ch == '\n' {
            if ch == '\r' && i + 1 < chars.len() && chars[i + 1] == '\n' {
                i += 1;
            }
            row.push(std::mem::take(&mut cell));
            if row.iter().any(|c| !c.is_empty()) {
                rows.push(std::mem::take(&mut row));
            } else {
                row.clear();
            }
        } else {
            cell.push(ch);
        }
        i += 1;
    }
    if !cell.is_empty() || !row.is_empty() {
        row.push(cell);
        if row.iter().any(|c| !c.is_empty()) {
            rows.push(row);
        }
    }
    rows
}

fn parse_xlsx_numeric_if_safe_for_sep(val: &str, sep: char) -> Option<f64> {
    let t = val.trim();
    if t.is_empty() || t.starts_with('+') {
        return None;
    }
    // Bilimsel gösterim gibi görünen ürün/parça kodlarını (`12E4`, `1e5`) metin olarak koru
    if t.contains('e') || t.contains('E') {
        return None;
    }
    let negative = t.starts_with('-');
    let unsigned = t.strip_prefix('-').unwrap_or(t);
    if unsigned.is_empty() {
        return None;
    }

    // Türkçe `;` ayırıcılı CSV'de `.` binlik ayracı, `,` ondalık ayracıdır (`1.250` -> 1250, `1.250,50` -> 1250.5)
    let normalized_unsigned = if sep == ';' {
        if unsigned.contains(',') {
            let mut parts = unsigned.split(',');
            let int_part = parts.next()?;
            let frac_part = parts.next()?;
            if parts.next().is_some()
                || int_part.is_empty()
                || frac_part.is_empty()
                || !frac_part.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            let clean_int = if int_part.contains('.') {
                let groups: Vec<&str> = int_part.split('.').collect();
                if groups.len() < 2
                    || groups[0].is_empty()
                    || groups[0].len() > 3
                    || groups[0].starts_with('0')
                    || !groups[0].bytes().all(|b| b.is_ascii_digit())
                    || !groups[1..]
                        .iter()
                        .all(|g| g.len() == 3 && g.bytes().all(|b| b.is_ascii_digit()))
                {
                    return None;
                }
                groups.concat()
            } else {
                if !int_part.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                int_part.to_string()
            };
            format!("{}.{}", clean_int, frac_part)
        } else if unsigned.contains('.') {
            let groups: Vec<&str> = unsigned.split('.').collect();
            if groups.len() >= 2
                && !groups[0].is_empty()
                && groups[0].len() <= 3
                && !groups[0].starts_with('0')
                && groups[0].bytes().all(|b| b.is_ascii_digit())
                && groups[1..]
                    .iter()
                    .all(|g| g.len() == 3 && g.bytes().all(|b| b.is_ascii_digit()))
            {
                // `1.250` veya `12.345.678` -> Türkçe binlik ayracı!
                groups.concat()
            } else {
                // Noktalı ondalık ama sonu 0 bitiyorsa (ör. `3.10`) metin bırak
                if unsigned.ends_with('0') {
                    return None;
                }
                unsigned.to_string()
            }
        } else {
            unsigned.to_string()
        }
    } else {
        if let Some((_, frac)) = unsigned.split_once('.') {
            if frac.ends_with('0') {
                return None;
            }
        }
        unsigned.to_string()
    };

    if normalized_unsigned.starts_with('0')
        && normalized_unsigned != "0"
        && !normalized_unsigned.starts_with("0.")
    {
        return None;
    }
    let digit_count = normalized_unsigned
        .bytes()
        .filter(|b| b.is_ascii_digit())
        .count();
    if digit_count > 15 {
        return None;
    }
    let signed = if negative {
        format!("-{}", normalized_unsigned)
    } else {
        normalized_unsigned
    };
    let num = signed.parse::<f64>().ok()?;
    if num.is_finite() {
        Some(num)
    } else {
        None
    }
}

fn export_rows_to_xlsx_for_sep(
    sheet_name: &str,
    rows: &[Vec<String>],
    target: &Path,
    sep: char,
) -> Result<(), String> {
    let safe_name: String = sheet_name
        .chars()
        .filter(|c| !matches!(c, ':' | '\\' | '/' | '?' | '*' | '[' | ']'))
        .take(31)
        .collect();
    let sname = if safe_name.is_empty() { "Sayfa1" } else { &safe_name };

    let mut shared_strings: Vec<String> = Vec::new();
    let mut shared_map: HashMap<String, usize> = HashMap::new();
    let mut sheet_data = String::new();
    for (r_idx, row) in rows.iter().enumerate() {
        let r_num = r_idx + 1;
        sheet_data.push_str(&format!("<row r=\"{}\">", r_num));
        for (c_idx, val) in row.iter().enumerate() {
            if val.is_empty() {
                continue;
            }
            let coord = format!("{}{}", col_index_to_excel_letters(c_idx), r_num);
            if let Some(num) = parse_xlsx_numeric_if_safe_for_sep(val, sep) {
                sheet_data.push_str(&format!("<c r=\"{}\"><v>{}</v></c>", coord, num));
                continue;
            }
            let ss_idx = if let Some(&existing) = shared_map.get(val) {
                existing
            } else {
                let idx = shared_strings.len();
                shared_strings.push(val.clone());
                shared_map.insert(val.clone(), idx);
                idx
            };
            sheet_data.push_str(&format!("<c r=\"{}\" t=\"s\"><v>{}</v></c>", coord, ss_idx));
        }
        sheet_data.push_str("</row>");
    }

    let mut ss_items = String::new();
    for s in &shared_strings {
        ss_items.push_str("<si><t xml:space=\"preserve\">");
        ss_items.push_str(&xml_escape(s));
        ss_items.push_str("</t></si>");
    }
    let shared_xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
         <sst xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" count=\"{}\" uniqueCount=\"{}\">{}</sst>",
        shared_strings.len(),
        shared_strings.len(),
        ss_items
    );

    let sheet_xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
         <worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">\
         <sheetData>{}</sheetData></worksheet>",
        sheet_data
    );
    let wb_xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
         <workbook xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" \
         xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\">\
         <sheets><sheet name=\"{}\" sheetId=\"1\" r:id=\"rId1\"/></sheets></workbook>",
        xml_escape(sname)
    );
    let wb_rels = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
        <Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
        <Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet1.xml\"/>\
        <Relationship Id=\"rId2\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings\" Target=\"sharedStrings.xml\"/>\
        </Relationships>";
    let root_rels = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
        <Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
        <Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"xl/workbook.xml\"/>\
        </Relationships>";
    let types_xml = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
        <Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\
        <Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>\
        <Default Extension=\"xml\" ContentType=\"application/xml\"/>\
        <Override PartName=\"/xl/workbook.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml\"/>\
        <Override PartName=\"/xl/worksheets/sheet1.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/>\
        <Override PartName=\"/xl/sharedStrings.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml\"/>\
        </Types>";

    let mut buf = Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut buf);
        let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (name, data) in [
            ("[Content_Types].xml", types_xml.as_bytes()),
            ("_rels/.rels", root_rels.as_bytes()),
            ("xl/workbook.xml", wb_xml.as_bytes()),
            ("xl/_rels/workbook.xml.rels", wb_rels.as_bytes()),
            ("xl/worksheets/sheet1.xml", sheet_xml.as_bytes()),
            ("xl/sharedStrings.xml", shared_xml.as_bytes()),
        ] {
            zip.start_file(name, opts)
                .map_err(|e| format!("XLSX paketi hatası: {}", e))?;
            zip.write_all(data)
                .map_err(|e| format!("XLSX yazma hatası: {}", e))?;
        }
        zip.finish().map_err(|e| format!("XLSX kapatılamadı: {}", e))?;
    }
    write_bytes_atomic(target, &buf.into_inner()).map_err(|e| format!("XLSX kaydedilemedi: {}", e))
}
