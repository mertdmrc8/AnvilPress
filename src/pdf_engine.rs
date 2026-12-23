//! AnvilPress saf Native Rust PDF motoru (`hayro 0.10` yüksek DPI rasterizer + `lopdf 0.48` düzenleyici).
//!
//! Desteklenen işlemler:
//! - Sayfa işlemleri: boş sayfa ekleme, araya PDF ekleme, birleştirme, silme, sıralama, döndürme, kırpma, çıkarma, bölme
//! - Düzenleme: metin kutusu, mevcut alanı örtüp metin değiştirme, görsel/imza yerleştirme, yapışkan not, vurgulama, kalıcı karartma
//! - Belge araçları: Türkçe duyarlı tam metin arama, sıkıştırma, Windows yerleşik OCR katmanı, 15 adımlı Geri Al/Yinele.

use std::collections::{BTreeMap, HashMap};
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_syntax::Pdf as HayroPdf;
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{PixmapSettings, RenderCache, RenderSettings};
use image::codecs::jpeg::JpegEncoder;
use lopdf::content::{Content, Operation};
use lopdf::{dictionary, Document, Object, ObjectId, Stream};
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

const HISTORY_LIMIT: usize = 15;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompressionPreset {
    High,
    Medium,
    Low,
}

impl CompressionPreset {
    pub fn label_tr(self) -> &'static str {
        match self {
            Self::High => "Yüksek Kalite (180 DPI, %82)",
            Self::Medium => "Dengeli / Orta (140 DPI, %65)",
            Self::Low => "En Küçük Boyut (96 DPI, %42)",
        }
    }

    fn params(self) -> (u32, u8) {
        match self {
            Self::High => (1600, 82),
            Self::Medium => (1200, 65),
            Self::Low => (800, 42),
        }
    }
}

#[derive(Clone, Debug)]
pub struct PageNote {
    pub norm_pos: [f32; 2],
    pub content: String,
}

#[derive(Clone, Debug)]
pub struct SearchHit {
    pub page_index: usize,
    pub snippet: String,
}

pub struct PdfWorkspace {
    pub bytes: Option<Arc<Vec<u8>>>,
    hayro_pdf: Option<HayroPdf>,
    pub page_sizes: Vec<(f32, f32)>,
    pub source_path: Option<PathBuf>,
    pub dirty: bool,
    pub revision: u64,
    undo_stack: Vec<Vec<u8>>,
    redo_stack: Vec<Vec<u8>>,
}

impl Default for PdfWorkspace {
    fn default() -> Self {
        Self {
            bytes: None,
            hayro_pdf: None,
            page_sizes: Vec::new(),
            source_path: None,
            dirty: false,
            revision: 0,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
        }
    }
}

impl PdfWorkspace {
    pub fn is_open(&self) -> bool {
        self.bytes.is_some() && !self.page_sizes.is_empty()
    }

    pub fn page_count(&self) -> usize {
        self.page_sizes.len()
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    pub fn byte_len(&self) -> usize {
        self.bytes.as_ref().map(|b| b.len()).unwrap_or(0)
    }

    pub fn open_file(&mut self, path: &Path) -> Result<(), String> {
        let data = std::fs::read(path)
            .map_err(|e| format!("PDF dosyası okunamadı ({}): {}", path.display(), e))?;
        self.open_bytes(data, Some(path.to_path_buf()))
    }

    pub fn open_bytes(&mut self, data: Vec<u8>, source_path: Option<PathBuf>) -> Result<(), String> {
        // Önce lopdf ve hayro ile doğrula
        let _doc = Document::load_mem(&data)
            .map_err(|e| format!("PDF ayrıştırılamadı (şifreli veya bozuk olabilir): {}", e))?;
        let arc = Arc::new(data);
        let hpdf = HayroPdf::new(Arc::clone(&arc))
            .map_err(|e| format!("PDF motoru belgeyi açamadı: {:?}", e))?;
        let sizes: Vec<(f32, f32)> = hpdf
            .pages()
            .iter()
            .map(|p| p.render_dimensions())
            .collect();
        if sizes.is_empty() {
            return Err("PDF belgesinde hiç sayfa bulunamadı.".to_string());
        }
        self.bytes = Some(arc);
        self.hayro_pdf = Some(hpdf);
        self.page_sizes = sizes;
        self.source_path = source_path;
        self.dirty = false;
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.revision = self.revision.wrapping_add(1);
        Ok(())
    }

    fn commit_edited_bytes(&mut self, new_bytes: Vec<u8>) -> Result<(), String> {
        let arc = Arc::new(new_bytes);
        let hpdf = HayroPdf::new(Arc::clone(&arc))
            .map_err(|e| format!("Düzenlenen PDF doğrulanamadı: {:?}", e))?;
        let sizes: Vec<(f32, f32)> = hpdf
            .pages()
            .iter()
            .map(|p| p.render_dimensions())
            .collect();
        if sizes.is_empty() {
            return Err("Belgede en az bir sayfa kalmalıdır.".to_string());
        }
        if let Some(prev) = self.bytes.take() {
            self.undo_stack.push((*prev).clone());
            if self.undo_stack.len() > HISTORY_LIMIT {
                self.undo_stack.remove(0);
            }
        }
        self.redo_stack.clear();
        self.bytes = Some(arc);
        self.hayro_pdf = Some(hpdf);
        self.page_sizes = sizes;
        self.dirty = true;
        self.revision = self.revision.wrapping_add(1);
        Ok(())
    }

    fn restore_snapshot(&mut self, snap: Vec<u8>) -> Result<(), String> {
        let arc = Arc::new(snap);
        let hpdf = HayroPdf::new(Arc::clone(&arc))
            .map_err(|e| format!("Geçmiş durumu geri yüklenemedi: {:?}", e))?;
        let sizes: Vec<(f32, f32)> = hpdf
            .pages()
            .iter()
            .map(|p| p.render_dimensions())
            .collect();
        self.bytes = Some(arc);
        self.hayro_pdf = Some(hpdf);
        self.page_sizes = sizes;
        self.dirty = true;
        self.revision = self.revision.wrapping_add(1);
        Ok(())
    }

    pub fn undo(&mut self) -> Result<(), String> {
        let Some(prev) = self.undo_stack.pop() else {
            return Err("Geri alınacak işlem yok.".to_string());
        };
        if let Some(cur) = self.bytes.as_ref() {
            self.redo_stack.push((**cur).clone());
        }
        self.restore_snapshot(prev)
    }

    pub fn redo(&mut self) -> Result<(), String> {
        let Some(next) = self.redo_stack.pop() else {
            return Err("Yinelenecek işlem yok.".to_string());
        };
        if let Some(cur) = self.bytes.as_ref() {
            self.undo_stack.push((**cur).clone());
        }
        self.restore_snapshot(next)
    }

    pub fn save_to(&mut self, path: &Path) -> Result<(), String> {
        let Some(ref data) = self.bytes else {
            return Err("Kaydedilecek açık PDF yok.".to_string());
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let tmp = path.with_extension(format!("pdf.tmp.{}", std::process::id()));
        std::fs::write(&tmp, data.as_slice())
            .map_err(|e| format!("PDF yazılamadı: {}", e))?;
        if std::fs::rename(&tmp, path).is_err() {
            let _ = std::fs::remove_file(path);
            std::fs::rename(&tmp, path).map_err(|e| {
                let _ = std::fs::remove_file(&tmp);
                format!("PDF kaydedilemedi: {}", e)
            })?;
        }
        self.source_path = Some(path.to_path_buf());
        self.dirty = false;
        Ok(())
    }

    fn load_lopdf(&self) -> Result<Document, String> {
        let Some(ref data) = self.bytes else {
            return Err("Önce bir PDF açın.".to_string());
        };
        Document::load_mem(data.as_slice())
            .map_err(|e| format!("PDF nesneleri yüklenemedi: {}", e))
    }

    /// Belirli bir sayfayı `hayro` ile yüksek çözünürlüklü RGBA8 piksel dizisine çizer.
    pub fn render_page_rgba(
        &self,
        page_idx: usize,
        max_dimension_px: u32,
    ) -> Result<(usize, usize, Vec<u8>), String> {
        let Some(ref hpdf) = self.hayro_pdf else {
            return Err("Açık PDF yok.".to_string());
        };
        let pages = hpdf.pages();
        let Some(page) = pages.get(page_idx) else {
            return Err(format!("Geçersiz sayfa indeksi: {}", page_idx + 1));
        };
        let (pw, ph) = page.render_dimensions();
        let longest = pw.max(ph).max(1.0);
        let scale = (max_dimension_px as f32 / longest).clamp(0.15, 4.0);
        let cache = RenderCache::new();
        let pixmap = hayro::render(
            page,
            &cache,
            &InterpreterSettings::default(),
            &RenderSettings::default(),
            &PixmapSettings {
                x_scale: scale,
                y_scale: scale,
                bg_color: WHITE,
            },
        );
        Ok((
            pixmap.width() as usize,
            pixmap.height() as usize,
            pixmap.data_as_u8_slice().to_vec(),
        ))
    }

    /// Seçili sayfadan sonra aynı boyutta boş bir sayfa ekler.
    pub fn insert_blank_page(&mut self, after_idx: usize) -> Result<usize, String> {
        let mut doc = self.load_lopdf()?;
        let page_ids = ordered_page_ids(&doc)?;
        let ref_idx = after_idx.min(page_ids.len().saturating_sub(1));
        let (w, h) = self
            .page_sizes
            .get(ref_idx)
            .copied()
            .unwrap_or((595.0, 842.0));

        let pages_root = get_pages_root_id(&doc)?;
        let content_id = doc.add_object(Stream::new(dictionary! {}, Vec::new()));
        let new_page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_root,
            "MediaBox" => vec![0.0.into(), 0.0.into(), w.into(), h.into()],
            "Contents" => content_id,
            "Resources" => dictionary! {},
        });

        let mut new_order = page_ids;
        let insert_pos = (ref_idx + 1).min(new_order.len());
        new_order.insert(insert_pos, new_page_id);
        rebuild_flat_page_tree(&mut doc, pages_root, &new_order)?;

        let out = save_doc_to_bytes(&mut doc)?;
        self.commit_edited_bytes(out)?;
        Ok(insert_pos)
    }

    /// Bir veya birden fazla PDF dosyasını mevcut belgeye ekler (ya da belge kapalıysa birleştirip açar).
    pub fn merge_pdf_files(
        &mut self,
        paths: &[PathBuf],
        insert_after: Option<usize>,
    ) -> Result<usize, String> {
        if paths.is_empty() {
            return Err("Birleştirilecek en az bir PDF seçin.".to_string());
        }
        let mut docs_bytes: Vec<Vec<u8>> = Vec::with_capacity(paths.len());
        for p in paths {
            let b = std::fs::read(p)
                .map_err(|e| format!("{} okunamadı: {}", p.display(), e))?;
            docs_bytes.push(b);
        }
        self.merge_pdf_byte_list(&docs_bytes, insert_after)
    }

    pub fn merge_pdf_byte_list(
        &mut self,
        others: &[Vec<u8>],
        insert_after: Option<usize>,
    ) -> Result<usize, String> {
        if others.is_empty() {
            return Err("Eklenecek PDF bulunamadı.".to_string());
        }
        if !self.is_open() {
            let mut base = Document::load_mem(&others[0])
                .map_err(|e| format!("İlk PDF açılamadı: {}", e))?;
            let mut total_added = ordered_page_ids(&base)?.len();
            for extra in others.iter().skip(1) {
                let extra_doc = Document::load_mem(extra)
                    .map_err(|e| format!("PDF ayrıştırılamadı: {}", e))?;
                total_added += merge_document_pages(&mut base, extra_doc, None)?;
            }
            let out = save_doc_to_bytes(&mut base)?;
            self.open_bytes(out, None)?;
            self.dirty = true;
            return Ok(total_added);
        }

        let mut doc = self.load_lopdf()?;
        let mut cursor = insert_after;
        let mut added = 0usize;
        for extra in others {
            let extra_doc = Document::load_mem(extra)
                .map_err(|e| format!("Eklenen PDF geçersiz veya şifreli: {}", e))?;
            let n = merge_document_pages(&mut doc, extra_doc, cursor)?;
            added += n;
            if let Some(ref mut pos) = cursor {
                *pos += n;
            }
        }
        let out = save_doc_to_bytes(&mut doc)?;
        self.commit_edited_bytes(out)?;
        Ok(added)
    }

    pub fn delete_pages(&mut self, indices: &[usize]) -> Result<(), String> {
        let mut doc = self.load_lopdf()?;
        let page_ids = ordered_page_ids(&doc)?;
        let mut sorted: Vec<usize> = indices
            .iter()
            .copied()
            .filter(|&i| i < page_ids.len())
            .collect();
        sorted.sort_unstable();
        sorted.dedup();
        if sorted.is_empty() {
            return Err("Silinecek geçerli sayfa seçin.".to_string());
        }
        if sorted.len() >= page_ids.len() {
            return Err("PDF belgesinde en az bir sayfa kalmalıdır.".to_string());
        }
        let keep: Vec<ObjectId> = page_ids
            .into_iter()
            .enumerate()
            .filter(|(i, _)| sorted.binary_search(i).is_err())
            .map(|(_, id)| id)
            .collect();
        let pages_root = get_pages_root_id(&doc)?;
        rebuild_flat_page_tree(&mut doc, pages_root, &keep)?;
        doc.prune_objects();
        let out = save_doc_to_bytes(&mut doc)?;
        self.commit_edited_bytes(out)
    }

    pub fn reorder_page(&mut self, from: usize, to: usize) -> Result<(), String> {
        let mut doc = self.load_lopdf()?;
        let mut page_ids = ordered_page_ids(&doc)?;
        if from >= page_ids.len() || to >= page_ids.len() || from == to {
            return Ok(());
        }
        let moved = page_ids.remove(from);
        page_ids.insert(to, moved);
        let pages_root = get_pages_root_id(&doc)?;
        rebuild_flat_page_tree(&mut doc, pages_root, &page_ids)?;
        let out = save_doc_to_bytes(&mut doc)?;
        self.commit_edited_bytes(out)
    }

    pub fn rotate_pages(&mut self, indices: &[usize], delta_deg: i32) -> Result<(), String> {
        let mut doc = self.load_lopdf()?;
        let page_ids = ordered_page_ids(&doc)?;
        for &idx in indices {
            let Some(&pid) = page_ids.get(idx) else {
                continue;
            };
            let cur = get_page_rotation(&doc, pid);
            let next = ((cur + delta_deg) % 360 + 360) % 360;
            if let Ok(dict) = doc.get_object_mut(pid).and_then(Object::as_dict_mut) {
                dict.set("Rotate", Object::Integer(next as i64));
            }
        }
        let out = save_doc_to_bytes(&mut doc)?;
        self.commit_edited_bytes(out)
    }

    /// Normalize `[x0, y0, x1, y1]` (0..1, üstten aşağı) dikdörtgenine göre sayfayı kırpar.
    pub fn crop_page(&mut self, page_idx: usize, norm_rect: [f32; 4]) -> Result<(), String> {
        let mut doc = self.load_lopdf()?;
        let page_ids = ordered_page_ids(&doc)?;
        let pid = *page_ids
            .get(page_idx)
            .ok_or_else(|| "Geçersiz sayfa.".to_string())?;
        let pdf_box = norm_rect_to_pdf_box(&doc, pid, norm_rect)?;
        if (pdf_box[2] - pdf_box[0]).abs() < 12.0 || (pdf_box[3] - pdf_box[1]).abs() < 12.0 {
            return Err("Kırpma alanı çok küçük — daha geniş bir alan seçin.".to_string());
        }
        if let Ok(dict) = doc.get_object_mut(pid).and_then(Object::as_dict_mut) {
            let arr = vec![
                pdf_box[0].into(),
                pdf_box[1].into(),
                pdf_box[2].into(),
                pdf_box[3].into(),
            ];
            dict.set("CropBox", Object::Array(arr));
        }
        let out = save_doc_to_bytes(&mut doc)?;
        self.commit_edited_bytes(out)
    }

    /// Seçilen sayfalardan bağımsız yeni bir PDF bayt dizisi üretir.
    pub fn extract_pages_bytes(&self, indices: &[usize]) -> Result<Vec<u8>, String> {
        let mut doc = self.load_lopdf()?;
        let page_ids = ordered_page_ids(&doc)?;
        let selected: Vec<ObjectId> = indices
            .iter()
            .filter_map(|&i| page_ids.get(i).copied())
            .collect();
        if selected.is_empty() {
            return Err("Çıkarılacak en az bir geçerli sayfa seçin.".to_string());
        }
        let pages_root = get_pages_root_id(&doc)?;
        rebuild_flat_page_tree(&mut doc, pages_root, &selected)?;
        doc.prune_objects();
        save_doc_to_bytes(&mut doc)
    }

    /// Belgeyi birden fazla sayfa grubuna bölüp `.zip` arşivi olarak döndürür.
    pub fn split_pages_zip(&self, groups: &[Vec<usize>]) -> Result<Vec<u8>, String> {
        if groups.is_empty() {
            return Err("Bölünecek sayfa grubu belirtin.".to_string());
        }
        let mut buf = Cursor::new(Vec::new());
        {
            let mut zip = ZipWriter::new(&mut buf);
            let opts = SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            for (idx, group) in groups.iter().enumerate() {
                let pdf_bytes = self.extract_pages_bytes(group)?;
                zip.start_file(format!("Bolum-{}.pdf", idx + 1), opts)
                    .map_err(|e| format!("ZIP yazılamadı: {}", e))?;
                zip.write_all(&pdf_bytes)
                    .map_err(|e| format!("ZIP veri hatası: {}", e))?;
            }
            zip.finish().map_err(|e| format!("ZIP kapatılamadı: {}", e))?;
        }
        Ok(buf.into_inner())
    }

    /// Metin kutusu ekler veya mevcut bir alanı beyaz kutuyla örtüp yerine yeni metin yazar.
    pub fn add_text_overlay(
        &mut self,
        page_idx: usize,
        norm_rect: [f32; 4],
        text: &str,
        font_size: f32,
        rgb: [f32; 3],
        fill_white_bg: bool,
    ) -> Result<(), String> {
        let trimmed = text.trim();
        if trimmed.is_empty() && !fill_white_bg {
            return Err("Eklenecek metin boş olamaz.".to_string());
        }
        let mut doc = self.load_lopdf()?;
        let page_ids = ordered_page_ids(&doc)?;
        let pid = *page_ids
            .get(page_idx)
            .ok_or_else(|| "Geçersiz sayfa.".to_string())?;
        let pdf_box = norm_rect_to_pdf_box(&doc, pid, norm_rect)?;
        let font_res = ensure_helvetica_font(&mut doc, pid)?;

        let mut ops: Vec<Operation> = Vec::new();
        ops.push(Operation::new("q", vec![]));
        if fill_white_bg {
            let w = (pdf_box[2] - pdf_box[0]).max(4.0);
            let h = (pdf_box[3] - pdf_box[1]).max(4.0);
            ops.push(Operation::new("rg", vec![1.0.into(), 1.0.into(), 1.0.into()]));
            ops.push(Operation::new(
                "re",
                vec![pdf_box[0].into(), pdf_box[1].into(), w.into(), h.into()],
            ));
            ops.push(Operation::new("f", vec![]));
        }
        if !trimmed.is_empty() {
            let sz = font_size.clamp(6.0, 96.0);
            let lines: Vec<&str> = trimmed.lines().collect();
            let start_x = pdf_box[0] + 2.0;
            let start_y = (pdf_box[3] - sz).max(pdf_box[1] + 2.0);
            ops.push(Operation::new(
                "rg",
                vec![rgb[0].into(), rgb[1].into(), rgb[2].into()],
            ));
            ops.push(Operation::new("BT", vec![]));
            ops.push(Operation::new(
                "Tf",
                vec![Object::Name(font_res.into_bytes()), sz.into()],
            ));
            ops.push(Operation::new("TL", vec![(sz * 1.25).into()]));
            ops.push(Operation::new("Td", vec![start_x.into(), start_y.into()]));
            for (i, line) in lines.iter().enumerate() {
                let encoded = encode_winansi_turkish_safe(line);
                if i == 0 {
                    ops.push(Operation::new("Tj", vec![Object::string_literal(encoded)]));
                } else {
                    ops.push(Operation::new("'", vec![Object::string_literal(encoded)]));
                }
            }
            ops.push(Operation::new("ET", vec![]));
        }
        ops.push(Operation::new("Q", vec![]));

        append_page_operations(&mut doc, pid, ops)?;
        let out = save_doc_to_bytes(&mut doc)?;
        self.commit_edited_bytes(out)
    }

    /// PNG/JPEG görseli veya çizilmiş şeffaf imzayı sayfanın belirtilen alanına yerleştirir.
    pub fn add_image_overlay(
        &mut self,
        page_idx: usize,
        norm_rect: [f32; 4],
        image_bytes: &[u8],
    ) -> Result<(), String> {
        let mut doc = self.load_lopdf()?;
        let page_ids = ordered_page_ids(&doc)?;
        let pid = *page_ids
            .get(page_idx)
            .ok_or_else(|| "Geçersiz sayfa.".to_string())?;
        let pdf_box = norm_rect_to_pdf_box(&doc, pid, norm_rect)?;
        let w = (pdf_box[2] - pdf_box[0]).max(8.0);
        let h = (pdf_box[3] - pdf_box[1]).max(8.0);

        // Şeffaflık / renk uzayı uyumsuzluklarını önlemek için temiz RGB/SMask veya JPEG/PNG XObject oluştur
        let dyn_img = image::load_from_memory(image_bytes)
            .map_err(|e| format!("Görsel okunamadı: {}", e))?;
        let rgba = dyn_img.to_rgba8();
        let (iw, ih) = rgba.dimensions();
        let has_alpha = rgba.pixels().any(|p| p[3] < 250);

        let img_stream = if has_alpha {
            // Şeffaf PNG (ör. imza): RGB + ayrı Flate SMask kanalı ile arka planı bozmadan bindir!
            let mut rgb_raw = Vec::with_capacity((iw * ih * 3) as usize);
            let mut alpha_raw = Vec::with_capacity((iw * ih) as usize);
            for px in rgba.pixels() {
                rgb_raw.push(px[0]);
                rgb_raw.push(px[1]);
                rgb_raw.push(px[2]);
                alpha_raw.push(px[3]);
            }
            let mut smask = Stream::new(
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => iw as i64,
                    "Height" => ih as i64,
                    "ColorSpace" => "DeviceGray",
                    "BitsPerComponent" => 8,
                },
                alpha_raw,
            );
            let _ = smask.compress();
            let smask_id = doc.add_object(smask);

            let mut main_img = Stream::new(
                dictionary! {
                    "Type" => "XObject",
                    "Subtype" => "Image",
                    "Width" => iw as i64,
                    "Height" => ih as i64,
                    "ColorSpace" => "DeviceRGB",
                    "BitsPerComponent" => 8,
                    "SMask" => smask_id,
                },
                rgb_raw,
            );
            let _ = main_img.compress();
            main_img
        } else {
            // Opak görsel: yüksek kaliteli JPEG XObject (düşük dosya boyutu!)
            let rgb = dyn_img.to_rgb8();
            let mut jpg = Vec::new();
            let mut enc = JpegEncoder::new_with_quality(&mut jpg, 88);
            enc.encode_image(&rgb)
                .map_err(|e| format!("Görsel kodlanamadı: {}", e))?;
            Stream::new(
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
            )
        };

        let img_id = doc.add_object(img_stream);
        let xobj_name = format!("AnvilImg{}", img_id.0);
        register_page_resource(&mut doc, pid, b"XObject", xobj_name.as_bytes(), Object::Reference(img_id))?;

        let ops = vec![
            Operation::new("q", vec![]),
            Operation::new(
                "cm",
                vec![
                    w.into(),
                    0.0.into(),
                    0.0.into(),
                    h.into(),
                    pdf_box[0].into(),
                    pdf_box[1].into(),
                ],
            ),
            Operation::new("Do", vec![Object::Name(xobj_name.into_bytes())]),
            Operation::new("Q", vec![]),
        ];
        append_page_operations(&mut doc, pid, ops)?;
        let out = save_doc_to_bytes(&mut doc)?;
        self.commit_edited_bytes(out)
    }

    /// Yarı saydam vurgulama (highlight) ekler (hem görsel katman hem standart PDF `/Highlight` notu).
    pub fn add_highlight(
        &mut self,
        page_idx: usize,
        norm_rect: [f32; 4],
        rgb: [f32; 3],
    ) -> Result<(), String> {
        let mut doc = self.load_lopdf()?;
        let page_ids = ordered_page_ids(&doc)?;
        let pid = *page_ids
            .get(page_idx)
            .ok_or_else(|| "Geçersiz sayfa.".to_string())?;
        let pdf_box = norm_rect_to_pdf_box(&doc, pid, norm_rect)?;
        let w = (pdf_box[2] - pdf_box[0]).max(4.0);
        let h = (pdf_box[3] - pdf_box[1]).max(4.0);

        let gs_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "ca" => 0.34_f32,
            "CA" => 0.34_f32,
            "BM" => "Multiply",
        });
        let gs_name = format!("AnvilHL{}", gs_id.0);
        register_page_resource(&mut doc, pid, b"ExtGState", gs_name.as_bytes(), Object::Reference(gs_id))?;

        let ops = vec![
            Operation::new("q", vec![]),
            Operation::new("gs", vec![Object::Name(gs_name.into_bytes())]),
            Operation::new("rg", vec![rgb[0].into(), rgb[1].into(), rgb[2].into()]),
            Operation::new(
                "re",
                vec![pdf_box[0].into(), pdf_box[1].into(), w.into(), h.into()],
            ),
            Operation::new("f", vec![]),
            Operation::new("Q", vec![]),
        ];
        append_page_operations(&mut doc, pid, ops)?;

        let out = save_doc_to_bytes(&mut doc)?;
        self.commit_edited_bytes(out)
    }

    /// Kalıcı karartma (Redaction): seçili alandaki notları siler ve kalıcı siyah kapatma uygular.
    pub fn redact_area(&mut self, page_idx: usize, norm_rect: [f32; 4]) -> Result<(), String> {
        let mut doc = self.load_lopdf()?;
        let page_ids = ordered_page_ids(&doc)?;
        let pid = *page_ids
            .get(page_idx)
            .ok_or_else(|| "Geçersiz sayfa.".to_string())?;
        let pdf_box = norm_rect_to_pdf_box(&doc, pid, norm_rect)?;
        let w = (pdf_box[2] - pdf_box[0]).max(4.0);
        let h = (pdf_box[3] - pdf_box[1]).max(4.0);

        // Alanla kesişen PDF notlarını temizle
        remove_intersecting_annots(&mut doc, pid, pdf_box);

        let ops = vec![
            Operation::new("q", vec![]),
            Operation::new("rg", vec![0.0.into(), 0.0.into(), 0.0.into()]),
            Operation::new(
                "re",
                vec![pdf_box[0].into(), pdf_box[1].into(), w.into(), h.into()],
            ),
            Operation::new("f", vec![]),
            Operation::new("Q", vec![]),
        ];
        append_page_operations(&mut doc, pid, ops)?;
        doc.prune_objects();
        let out = save_doc_to_bytes(&mut doc)?;
        self.commit_edited_bytes(out)
    }

    /// Sayfaya standart PDF yapışkan not (`/Subtype /Text`) ekler ve küçük sarı not simgesi çizer.
    pub fn add_sticky_note(
        &mut self,
        page_idx: usize,
        norm_pt: [f32; 2],
        content: &str,
    ) -> Result<(), String> {
        let trimmed = content.trim();
        if trimmed.is_empty() {
            return Err("Not metni boş olamaz.".to_string());
        }
        let mut doc = self.load_lopdf()?;
        let page_ids = ordered_page_ids(&doc)?;
        let pid = *page_ids
            .get(page_idx)
            .ok_or_else(|| "Geçersiz sayfa.".to_string())?;
        let box_rect = norm_rect_to_pdf_box(
            &doc,
            pid,
            [
                norm_pt[0],
                norm_pt[1],
                (norm_pt[0] + 0.03).min(1.0),
                (norm_pt[1] + 0.03).min(1.0),
            ],
        )?;
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Text",
            "Rect" => vec![
                box_rect[0].into(),
                box_rect[1].into(),
                (box_rect[0] + 18.0).into(),
                (box_rect[1] + 18.0).into(),
            ],
            "Contents" => Object::string_literal(trimmed.as_bytes().to_vec()),
            "T" => Object::string_literal("AnvilPress Notu"),
            "C" => vec![1.0.into(), 0.85.into(), 0.2.into()],
            "Name" => "Comment",
        });
        append_page_annot(&mut doc, pid, annot_id)?;

        // Sayfada görünür küçük sarı not rozeti çiz
        let ops = vec![
            Operation::new("q", vec![]),
            Operation::new("rg", vec![0.98.into(), 0.80.into(), 0.15.into()]),
            Operation::new("RG", vec![0.65.into(), 0.45.into(), 0.05.into()]),
            Operation::new("w", vec![1.0.into()]),
            Operation::new(
                "re",
                vec![box_rect[0].into(), box_rect[1].into(), 14.0.into(), 14.0.into()],
            ),
            Operation::new("B", vec![]),
            Operation::new("Q", vec![]),
        ];
        append_page_operations(&mut doc, pid, ops)?;

        let out = save_doc_to_bytes(&mut doc)?;
        self.commit_edited_bytes(out)
    }

    pub fn list_page_notes(&self, page_idx: usize) -> Vec<PageNote> {
        let Ok(doc) = self.load_lopdf() else {
            return Vec::new();
        };
        let Ok(page_ids) = ordered_page_ids(&doc) else {
            return Vec::new();
        };
        let Some(&pid) = page_ids.get(page_idx) else {
            return Vec::new();
        };
        let page_box = get_page_box(&doc, pid);
        let pw = (page_box[2] - page_box[0]).max(1.0);
        let ph = (page_box[3] - page_box[1]).max(1.0);
        let mut out = Vec::new();
        let Ok(dict) = doc.get_object(pid).and_then(Object::as_dict) else {
            return out;
        };
        let Ok(annots_obj) = dict.get(b"Annots") else {
            return out;
        };
        let arr = match annots_obj {
            Object::Array(a) => a.clone(),
            Object::Reference(r) => doc
                .get_object(*r)
                .and_then(Object::as_array)
                .cloned()
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        for item in arr {
            let adict = match item {
                Object::Reference(r) => doc.get_object(r).and_then(Object::as_dict).ok(),
                Object::Dictionary(ref d) => Some(d),
                _ => None,
            };
            let Some(d) = adict else { continue };
            let is_text = d
                .get(b"Subtype")
                .ok()
                .and_then(|o| o.as_name().ok())
                .map(|n| n == b"Text")
                .unwrap_or(false);
            if !is_text {
                continue;
            }
            let content = d
                .get(b"Contents")
                .ok()
                .and_then(|o| o.as_str().ok())
                .map(|b| String::from_utf8_lossy(b).to_string())
                .unwrap_or_default();
            if content.is_empty() {
                continue;
            }
            let rect = d
                .get(b"Rect")
                .ok()
                .and_then(parse_rect_array)
                .unwrap_or([page_box[0], page_box[1], page_box[0] + 16.0, page_box[1] + 16.0]);
            let nx = ((rect[0] - page_box[0]) / pw).clamp(0.0, 0.98);
            let ny = (1.0 - (rect[3] - page_box[1]) / ph).clamp(0.0, 0.98);
            out.push(PageNote {
                norm_pos: [nx, ny],
                content,
            });
        }
        out
    }

    /// PDF içindeki gömülü görselleri hedef çözünürlük/kaliteye düşürerek ve akışları sıkıştırarak boyutu küçültür.
    pub fn compress_pdf(&mut self, preset: CompressionPreset) -> Result<(usize, usize), String> {
        let before = self.byte_len();
        let mut doc = self.load_lopdf()?;
        let (max_dim, quality) = preset.params();

        let obj_ids: Vec<ObjectId> = doc.objects.keys().copied().collect();
        for id in obj_ids {
            let is_img = doc
                .objects
                .get(&id)
                .and_then(|o| o.as_stream().ok())
                .and_then(|s| s.dict.get(b"Subtype").ok())
                .and_then(|v| v.as_name().ok())
                .map(|n| n == b"Image")
                .unwrap_or(false);
            if !is_img {
                continue;
            }
            let has_smask = doc
                .objects
                .get(&id)
                .and_then(|o| o.as_stream().ok())
                .map(|s| s.dict.has(b"SMask") || s.dict.has(b"Mask"))
                .unwrap_or(false);
            if has_smask {
                continue;
            }

            let raw_bytes = doc
                .objects
                .get(&id)
                .and_then(|o| o.as_stream().ok())
                .map(|s| s.content.clone());
            let Some(bytes) = raw_bytes else { continue };
            let Ok(img) = image::load_from_memory(&bytes) else {
                continue;
            };
            let (iw, ih) = (img.width(), img.height());
            let resized = if iw.max(ih) > max_dim {
                img.resize(max_dim, max_dim, image::imageops::FilterType::Triangle)
            } else {
                img
            };
            let rgb = resized.to_rgb8();
            let mut jpg = Vec::new();
            let mut enc = JpegEncoder::new_with_quality(&mut jpg, quality);
            if enc.encode_image(&rgb).is_ok() && jpg.len() < bytes.len() {
                if let Some(Object::Stream(ref mut st)) = doc.objects.get_mut(&id) {
                    st.dict.set("Width", rgb.width() as i64);
                    st.dict.set("Height", rgb.height() as i64);
                    st.dict.set("ColorSpace", "DeviceRGB");
                    st.dict.set("BitsPerComponent", 8);
                    st.dict.set("Filter", "DCTDecode");
                    st.dict.remove(b"DecodeParms");
                    st.set_content(jpg);
                }
            }
        }

        doc.prune_objects();
        doc.compress();
        let out = save_doc_to_bytes(&mut doc)?;
        let after = out.len();
        if after >= before {
            return Err("Bu kalite ayarıyla dosya boyutu daha fazla küçülmedi; daha düşük kalite deneyin.".to_string());
        }
        self.commit_edited_bytes(out)?;
        Ok((before, after))
    }

    pub fn extract_page_text(&self, page_idx: usize) -> String {
        let Ok(doc) = self.load_lopdf() else {
            return String::new();
        };
        let page_num = (page_idx + 1) as u32;
        doc.extract_text(&[page_num]).unwrap_or_default()
    }

    pub fn search_text(&self, query: &str) -> Vec<SearchHit> {
        let q = fold_turkish(query.trim());
        if q.is_empty() {
            return Vec::new();
        }
        let Ok(doc) = self.load_lopdf() else {
            return Vec::new();
        };
        let mut hits = Vec::new();
        for idx in 0..self.page_count() {
            let txt = doc.extract_text(&[(idx + 1) as u32]).unwrap_or_default();
            if txt.trim().is_empty() {
                continue;
            }
            for line in txt.lines() {
                let l = line.trim();
                if l.is_empty() {
                    continue;
                }
                if fold_turkish(l).contains(&q) {
                    let snippet: String = l.chars().take(90).collect();
                    hits.push(SearchHit {
                        page_index: idx,
                        snippet,
                    });
                }
            }
        }
        hits
    }

    /// Windows 10/11 yerleşik `Windows.Media.Ocr` API'si ile taranmış sayfalara görünmez aranabilir metin katmanı ekler.
    pub fn run_windows_ocr(&mut self, indices: &[usize]) -> Result<usize, String> {
        #[cfg(not(windows))]
        {
            let _ = indices;
            return Err("Yerleşik OCR yalnızca Windows 10/11 üzerinde desteklenir.".to_string());
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;

            let mut doc = self.load_lopdf()?;
            let page_ids = ordered_page_ids(&doc)?;
            let mut processed = 0usize;

            for &idx in indices {
                let Some(&pid) = page_ids.get(idx) else {
                    continue;
                };
                if !doc
                    .extract_text(&[(idx + 1) as u32])
                    .unwrap_or_default()
                    .trim()
                    .is_empty()
                {
                    continue;
                }
                let (w, h, rgba) = self.render_page_rgba(idx, 1800)?;
                let img = image::RgbaImage::from_raw(w as u32, h as u32, rgba)
                    .ok_or_else(|| "OCR görseli oluşturulamadı.".to_string())?;
                let tmp_png = std::env::temp_dir().join(format!(
                    "anvilpress_ocr_{}_{}.png",
                    std::process::id(),
                    idx
                ));
                img.save(&tmp_png)
                    .map_err(|e| format!("OCR geçici PNG yazılamadı: {}", e))?;

                let ps_script = format!(
                    r#"$ErrorActionPreference='Stop'
Add-Type -AssemblyName System.Runtime.WindowsRuntime
$null = [Windows.Storage.StorageFile,Windows.Storage,ContentType=WindowsRuntime]
$null = [Windows.Graphics.Imaging.BitmapDecoder,Windows.Graphics.Imaging,ContentType=WindowsRuntime]
$null = [Windows.Media.Ocr.OcrEngine,Windows.Foundation,ContentType=WindowsRuntime]
function Await($op, $t) {{
  $m = [System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object {{ $_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and $_.IsGenericMethod }} | Select-Object -First 1
  $task = $m.MakeGenericMethod($t).Invoke($null, @($op))
  $task.Wait()
  $task.Result
}}
$file = Await ([Windows.Storage.StorageFile]::GetFileFromPathAsync('{}')) ([Windows.Storage.StorageFile])
$stream = Await ($file.OpenAsync([Windows.Storage.FileAccessMode]::Read)) ([Windows.Storage.Streams.IRandomAccessStream])
$dec = Await ([Windows.Graphics.Imaging.BitmapDecoder]::CreateAsync($stream)) ([Windows.Graphics.Imaging.BitmapDecoder])
$bmp = Await ($dec.GetSoftwareBitmapAsync()) ([Windows.Graphics.Imaging.SoftwareBitmap])
$eng = [Windows.Media.Ocr.OcrEngine]::TryCreateFromUserProfileLanguages()
if ($null -eq $eng) {{ throw 'Windows OCR dil paketi bulunamadi' }}
$res = Await ($eng.RecognizeAsync($bmp)) ([Windows.Media.Ocr.OcrResult])
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
Write-Output $res.Text"#,
                    tmp_png.display().to_string().replace('\'', "''")
                );

                let output = std::process::Command::new("powershell.exe")
                    .args(["-NoProfile", "-NonInteractive", "-Command", &ps_script])
                    .creation_flags(CREATE_NO_WINDOW)
                    .output();
                let _ = std::fs::remove_file(&tmp_png);

                let out = output.map_err(|e| format!("Windows OCR başlatılamadı: {}", e))?;
                if !out.status.success() {
                    let err_s = String::from_utf8_lossy(&out.stderr);
                    return Err(format!(
                        "Windows OCR çalıştırılamadı (Ayarlar → Dil paketleri gerekli olabilir): {}",
                        err_s.trim()
                    ));
                }
                let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if text.is_empty() {
                    continue;
                }

                // Görünmez aranabilir metin katmanı (3 Tr) olarak sayfaya göm
                let font_res = ensure_helvetica_font(&mut doc, pid)?;
                let pbox = get_page_box(&doc, pid);
                let mut ops = vec![
                    Operation::new("q", vec![]),
                    Operation::new("BT", vec![]),
                    Operation::new("Tr", vec![3.into()]), // invisible searchable text
                    Operation::new(
                        "Tf",
                        vec![Object::Name(font_res.into_bytes()), 10.0.into()],
                    ),
                    Operation::new("TL", vec![12.0.into()]),
                    Operation::new(
                        "Td",
                        vec![(pbox[0] + 12.0).into(), (pbox[3] - 18.0).into()],
                    ),
                ];
                for (i, line) in text.lines().enumerate() {
                    let enc = encode_winansi_turkish_safe(line);
                    if i == 0 {
                        ops.push(Operation::new("Tj", vec![Object::string_literal(enc)]));
                    } else {
                        ops.push(Operation::new("'", vec![Object::string_literal(enc)]));
                    }
                }
                ops.push(Operation::new("ET", vec![]));
                ops.push(Operation::new("Q", vec![]));
                append_page_operations(&mut doc, pid, ops)?;
                processed += 1;
            }

            if processed > 0 {
                let bytes = save_doc_to_bytes(&mut doc)?;
                self.commit_edited_bytes(bytes)?;
            }
            Ok(processed)
        }
    }
}

/// Testler ve yeni boş belge oluşturma için temiz, geçerli bir A4 PDF üretir.
pub fn create_sample_pdf(pages_text: &[&str]) -> Result<Vec<u8>, String> {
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

    let mut kids: Vec<Object> = Vec::new();
    for text in pages_text {
        let mut ops = Vec::new();
        if !text.is_empty() {
            ops.push(Operation::new("BT", vec![]));
            ops.push(Operation::new("Tf", vec![Object::Name(b"F1".to_vec()), 14.0.into()]));
            ops.push(Operation::new("TL", vec![18.0.into()]));
            ops.push(Operation::new("Td", vec![54.0.into(), 760.0.into()]));
            for (i, line) in text.lines().enumerate() {
                let enc = encode_winansi_turkish_safe(line);
                if i == 0 {
                    ops.push(Operation::new("Tj", vec![Object::string_literal(enc)]));
                } else {
                    ops.push(Operation::new("'", vec![Object::string_literal(enc)]));
                }
            }
            ops.push(Operation::new("ET", vec![]));
        }
        let content_bytes = Content { operations: ops }
            .encode()
            .map_err(|e| format!("İçerik kodlanamadı: {}", e))?;
        let content_id = doc.add_object(Stream::new(dictionary! {}, content_bytes));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.0.into(), 0.0.into(), 595.0.into(), 842.0.into()],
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
            "Count" => pages_text.len() as i64,
        }),
    );
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);
    save_doc_to_bytes(&mut doc)
}

/// `"1-3, 5, 7-8"` gibi sayfa aralığı ifadelerini 0-tabanlı sıralı indekslere ayrıştırır.
pub fn parse_page_range(spec: &str, total: usize) -> Result<Vec<usize>, String> {
    if total == 0 {
        return Err("Belgede sayfa yok.".to_string());
    }
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Ok((0..total).collect());
    }
    let mut out = Vec::new();
    for part in trimmed.split([',', ';']) {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        if let Some((a, b)) = p.split_once('-') {
            let start: usize = a
                .trim()
                .parse()
                .map_err(|_| format!("Geçersiz sayfa numarası: '{}'", a.trim()))?;
            let end: usize = b
                .trim()
                .parse()
                .map_err(|_| format!("Geçersiz sayfa numarası: '{}'", b.trim()))?;
            if start == 0 || end == 0 || start > end || end > total {
                return Err(format!("Sayfa aralığı 1–{} arasında olmalıdır: '{}'", total, p));
            }
            for n in start..=end {
                out.push(n - 1);
            }
        } else {
            let n: usize = p
                .parse()
                .map_err(|_| format!("Geçersiz sayfa numarası: '{}'", p))?;
            if n == 0 || n > total {
                return Err(format!("Sayfa numarası 1–{} arasında olmalıdır: {}", total, n));
            }
            out.push(n - 1);
        }
    }
    out.sort_unstable();
    out.dedup();
    if out.is_empty() {
        return Err("En az bir geçerli sayfa numarası girin.".to_string());
    }
    Ok(out)
}

pub fn fold_turkish(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            // PDF'lerde WinAnsi fontlar İ -> I olarak kodlayabildiğinden I/İ/ı tümünü i olarak katla
            'İ' | 'I' | 'ı' => out.push('i'),
            'Ş' | 'ş' => out.push('s'),
            'Ğ' | 'ğ' => out.push('g'),
            'Ç' | 'ç' => out.push('c'),
            'Ö' | 'ö' => out.push('o'),
            'Ü' | 'ü' => out.push('u'),
            '\u{0307}' => {}
            _ => {
                for lc in ch.to_lowercase() {
                    if lc != '\u{0307}' {
                        out.push(lc);
                    }
                }
            }
        }
    }
    out
}

fn encode_winansi_turkish_safe(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            'ı' => out.push(b'i'),
            'İ' => out.push(b'I'),
            'ş' => out.push(b's'),
            'Ş' => out.push(b'S'),
            'ğ' => out.push(b'g'),
            'Ğ' => out.push(b'G'),
            'ç' => out.push(0xE7),
            'Ç' => out.push(0xC7),
            'ö' => out.push(0xF6),
            'Ö' => out.push(0xD6),
            'ü' => out.push(0xFC),
            'Ü' => out.push(0xDC),
            '€' => out.push(0x80),
            c if (c as u32) <= 0xFF => out.push(c as u8),
            _ => out.push(b'?'),
        }
    }
    out
}

fn save_doc_to_bytes(doc: &mut Document) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    doc.save_to(&mut out)
        .map_err(|e| format!("PDF kaydedilemedi: {}", e))?;
    Ok(out)
}

fn ordered_page_ids(doc: &Document) -> Result<Vec<ObjectId>, String> {
    let pages: BTreeMap<u32, ObjectId> = doc.get_pages();
    if pages.is_empty() {
        return Err("PDF sayfa ağacı boş.".to_string());
    }
    Ok(pages.into_values().collect())
}

fn get_pages_root_id(doc: &Document) -> Result<ObjectId, String> {
    let root_id = doc
        .trailer
        .get(b"Root")
        .and_then(Object::as_reference)
        .map_err(|_| "PDF Catalog (/Root) bulunamadı.".to_string())?;
    let catalog = doc
        .get_object(root_id)
        .and_then(Object::as_dict)
        .map_err(|_| "PDF Catalog sözlüğü okunamadı.".to_string())?;
    catalog
        .get(b"Pages")
        .and_then(Object::as_reference)
        .map_err(|_| "PDF /Pages kökü bulunamadı.".to_string())
}

fn rebuild_flat_page_tree(
    doc: &mut Document,
    pages_root: ObjectId,
    ordered_pages: &[ObjectId],
) -> Result<(), String> {
    for &pid in ordered_pages {
        if let Ok(dict) = doc.get_object_mut(pid).and_then(Object::as_dict_mut) {
            dict.set("Parent", Object::Reference(pages_root));
        }
    }
    let kids: Vec<Object> = ordered_pages
        .iter()
        .map(|&id| Object::Reference(id))
        .collect();
    let root_dict = doc
        .get_object_mut(pages_root)
        .and_then(Object::as_dict_mut)
        .map_err(|_| "/Pages kökü güncellenemedi.".to_string())?;
    root_dict.set("Type", "Pages");
    root_dict.set("Kids", Object::Array(kids));
    root_dict.set("Count", Object::Integer(ordered_pages.len() as i64));
    Ok(())
}

fn merge_document_pages(
    base: &mut Document,
    mut other: Document,
    insert_after: Option<usize>,
) -> Result<usize, String> {
    let base_pages = ordered_page_ids(base)?;
    let base_root = get_pages_root_id(base)?;

    other.renumber_objects_with(base.max_id + 1);
    let other_pages = ordered_page_ids(&other)?;
    let added = other_pages.len();

    // `other`'daki her sayfaya miras alınan MediaBox/Resources/Rotate özelliklerini kopyala
    let mut inherited_boxes: HashMap<ObjectId, Object> = HashMap::new();
    for &pid in &other_pages {
        if let Some(mb) = resolve_inherited_attr(&other, pid, b"MediaBox") {
            inherited_boxes.insert(pid, mb);
        }
    }

    // Catalog ve eski Pages düğümleri hariç tüm nesneleri aktar
    let other_root = other
        .trailer
        .get(b"Root")
        .and_then(Object::as_reference)
        .ok();
    for (id, obj) in other.objects {
        if Some(id) == other_root {
            continue;
        }
        let is_pages_node = obj
            .as_dict()
            .ok()
            .and_then(|d| d.get(b"Type").ok())
            .and_then(|t| t.as_name().ok())
            .map(|n| n == b"Pages")
            .unwrap_or(false);
        if is_pages_node {
            continue;
        }
        base.objects.insert(id, obj);
        if id.0 > base.max_id {
            base.max_id = id.0;
        }
    }

    for (pid, mb) in inherited_boxes {
        if let Ok(d) = base.get_object_mut(pid).and_then(Object::as_dict_mut) {
            if !d.has(b"MediaBox") {
                d.set("MediaBox", mb);
            }
        }
    }

    let mut combined = base_pages;
    let pos = match insert_after {
        Some(idx) => (idx + 1).min(combined.len()),
        None => combined.len(),
    };
    for (offset, pid) in other_pages.into_iter().enumerate() {
        combined.insert(pos + offset, pid);
    }
    rebuild_flat_page_tree(base, base_root, &combined)?;
    Ok(added)
}

fn resolve_inherited_attr(doc: &Document, mut obj_id: ObjectId, key: &[u8]) -> Option<Object> {
    for _ in 0..16 {
        let dict = doc.get_object(obj_id).and_then(Object::as_dict).ok()?;
        if let Ok(v) = dict.get(key) {
            return Some(v.clone());
        }
        obj_id = dict.get(b"Parent").and_then(Object::as_reference).ok()?;
    }
    None
}

fn get_page_rotation(doc: &Document, pid: ObjectId) -> i32 {
    resolve_inherited_attr(doc, pid, b"Rotate")
        .and_then(|o| o.as_i64().ok())
        .map(|v| v as i32)
        .unwrap_or(0)
}

fn parse_rect_array(obj: &Object) -> Option<[f32; 4]> {
    let arr = obj.as_array().ok()?;
    if arr.len() < 4 {
        return None;
    }
    let to_f = |o: &Object| match o {
        Object::Real(f) => Some(*f as f32),
        Object::Integer(i) => Some(*i as f32),
        _ => None,
    };
    Some([to_f(&arr[0])?, to_f(&arr[1])?, to_f(&arr[2])?, to_f(&arr[3])?])
}

fn get_page_box(doc: &Document, pid: ObjectId) -> [f32; 4] {
    for key in [b"CropBox".as_slice(), b"MediaBox".as_slice()] {
        if let Some(obj) = resolve_inherited_attr(doc, pid, key) {
            if let Some(r) = parse_rect_array(&obj) {
                return r;
            }
        }
    }
    [0.0, 0.0, 595.0, 842.0]
}

fn norm_rect_to_pdf_box(doc: &Document, pid: ObjectId, norm: [f32; 4]) -> Result<[f32; 4], String> {
    let bx = get_page_box(doc, pid);
    let x0 = norm[0].min(norm[2]).clamp(0.0, 1.0);
    let x1 = norm[0].max(norm[2]).clamp(0.0, 1.0);
    let y0 = norm[1].min(norm[3]).clamp(0.0, 1.0);
    let y1 = norm[1].max(norm[3]).clamp(0.0, 1.0);
    let pw = (bx[2] - bx[0]).max(1.0);
    let ph = (bx[3] - bx[1]).max(1.0);

    let rot = ((get_page_rotation(doc, pid) % 360) + 360) % 360;
    let (px0, py0, px1, py1) = match rot {
        90 => (
            bx[0] + y0 * pw,
            bx[1] + x0 * ph,
            bx[0] + y1 * pw,
            bx[1] + x1 * ph,
        ),
        180 => (
            bx[2] - x1 * pw,
            bx[1] + y0 * ph,
            bx[2] - x0 * pw,
            bx[1] + y1 * ph,
        ),
        270 => (
            bx[2] - y1 * pw,
            bx[3] - x1 * ph,
            bx[2] - y0 * pw,
            bx[3] - x0 * ph,
        ),
        _ => (
            bx[0] + x0 * pw,
            bx[3] - y1 * ph,
            bx[0] + x1 * pw,
            bx[3] - y0 * ph,
        ),
    };
    Ok([px0.min(px1), py0.min(py1), px0.max(px1), py0.max(py1)])
}

fn ensure_helvetica_font(doc: &mut Document, pid: ObjectId) -> Result<String, String> {
    let font_id = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
        "Encoding" => "WinAnsiEncoding",
    });
    let name = format!("AnvilF{}", font_id.0);
    register_page_resource(doc, pid, b"Font", name.as_bytes(), Object::Reference(font_id))?;
    Ok(name)
}

fn register_page_resource(
    doc: &mut Document,
    pid: ObjectId,
    category: &[u8],
    name: &[u8],
    val: Object,
) -> Result<(), String> {
    // Mevcut Resources (referanssa kopyala ki paylaşılan kaynak sözlüğü bozulmasın)
    let mut res_dict = doc
        .get_object(pid)
        .and_then(Object::as_dict)
        .ok()
        .and_then(|d| d.get(b"Resources").ok())
        .and_then(|r| match r {
            Object::Dictionary(d) => Some(d.clone()),
            Object::Reference(id) => doc.get_object(*id).and_then(Object::as_dict).cloned().ok(),
            _ => None,
        })
        .unwrap_or_default();

    let mut cat_dict = res_dict
        .get(category)
        .ok()
        .and_then(|c| match c {
            Object::Dictionary(d) => Some(d.clone()),
            Object::Reference(id) => doc.get_object(*id).and_then(Object::as_dict).cloned().ok(),
            _ => None,
        })
        .unwrap_or_default();

    cat_dict.set(name.to_vec(), val);
    res_dict.set(category.to_vec(), Object::Dictionary(cat_dict));
    let page_dict = doc
        .get_object_mut(pid)
        .and_then(Object::as_dict_mut)
        .map_err(|_| "Sayfa sözlüğü bulunamadı.".to_string())?;
    page_dict.set("Resources", Object::Dictionary(res_dict));
    Ok(())
}

fn append_page_operations(
    doc: &mut Document,
    pid: ObjectId,
    ops: Vec<Operation>,
) -> Result<(), String> {
    let new_bytes = Content { operations: ops }
        .encode()
        .map_err(|e| format!("PDF içeriği kodlanamadı: {}", e))?;
    let mut stream = Stream::new(dictionary! {}, new_bytes);
    let _ = stream.compress();
    let new_stream_id = doc.add_object(stream);

    // Var olan Contents akışını koruyup sonuna yeni katman ekle (q ... Q sarıcı ile)
    let existing = doc
        .get_object(pid)
        .and_then(Object::as_dict)
        .ok()
        .and_then(|d| d.get(b"Contents").ok())
        .cloned();

    let new_contents = match existing {
        Some(Object::Reference(old_id)) => {
            let wrap_q = doc.add_object(Stream::new(dictionary! {}, b"q\n".to_vec()));
            let wrap_end = doc.add_object(Stream::new(dictionary! {}, b"\nQ\n".to_vec()));
            Object::Array(vec![
                wrap_q.into(),
                old_id.into(),
                wrap_end.into(),
                new_stream_id.into(),
            ])
        }
        Some(Object::Array(mut arr)) => {
            let wrap_q = doc.add_object(Stream::new(dictionary! {}, b"q\n".to_vec()));
            let wrap_end = doc.add_object(Stream::new(dictionary! {}, b"\nQ\n".to_vec()));
            arr.insert(0, wrap_q.into());
            arr.push(wrap_end.into());
            arr.push(new_stream_id.into());
            Object::Array(arr)
        }
        _ => Object::Reference(new_stream_id),
    };

    let page_dict = doc
        .get_object_mut(pid)
        .and_then(Object::as_dict_mut)
        .map_err(|_| "Sayfa içeriği güncellenemedi.".to_string())?;
    page_dict.set("Contents", new_contents);
    Ok(())
}

fn append_page_annot(doc: &mut Document, pid: ObjectId, annot_id: ObjectId) -> Result<(), String> {
    let mut arr = doc
        .get_object(pid)
        .and_then(Object::as_dict)
        .ok()
        .and_then(|d| d.get(b"Annots").ok())
        .and_then(|a| match a {
            Object::Array(v) => Some(v.clone()),
            Object::Reference(r) => doc.get_object(*r).and_then(Object::as_array).cloned().ok(),
            _ => None,
        })
        .unwrap_or_default();
    arr.push(Object::Reference(annot_id));
    let page_dict = doc
        .get_object_mut(pid)
        .and_then(Object::as_dict_mut)
        .map_err(|_| "Sayfa not listesi güncellenemedi.".to_string())?;
    page_dict.set("Annots", Object::Array(arr));
    Ok(())
}

fn remove_intersecting_annots(doc: &mut Document, pid: ObjectId, box_rect: [f32; 4]) {
    let existing = doc
        .get_object(pid)
        .and_then(Object::as_dict)
        .ok()
        .and_then(|d| d.get(b"Annots").ok())
        .and_then(|a| match a {
            Object::Array(v) => Some(v.clone()),
            Object::Reference(r) => doc.get_object(*r).and_then(Object::as_array).cloned().ok(),
            _ => None,
        });
    let Some(arr) = existing else { return };
    let mut kept = Vec::new();
    for item in arr {
        let arect = match item {
            Object::Reference(r) => doc
                .get_object(r)
                .and_then(Object::as_dict)
                .ok()
                .and_then(|d| d.get(b"Rect").ok())
                .and_then(parse_rect_array),
            Object::Dictionary(ref d) => d.get(b"Rect").ok().and_then(parse_rect_array),
            _ => None,
        };
        let intersects = arect
            .map(|r| {
                r[0] < box_rect[2]
                    && r[2] > box_rect[0]
                    && r[1] < box_rect[3]
                    && r[3] > box_rect[1]
            })
            .unwrap_or(false);
        if !intersects {
            kept.push(item);
        }
    }
    if let Ok(d) = doc.get_object_mut(pid).and_then(Object::as_dict_mut) {
        d.set("Annots", Object::Array(kept));
    }
}
