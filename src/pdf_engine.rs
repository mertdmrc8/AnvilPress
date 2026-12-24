//! AnvilPress saf Native Rust PDF motoru (`hayro 0.10` + `lopdf 0.48`).
//!
//! - Sıfır UI blokajı: açılışta yalnızca tembel `hayro` ayrıştırması yapılır; `lopdf` yalnızca düzenleme/arama anında çağrılır.
//! - Tüm harici ayrıştırma/render çağrıları `catch_unwind` ile panik korumalıdır.
//! - Bellek bütçeli `Arc<Vec<u8>>` geri al/yinele geçmişi (240+ MB kataloglarda OOM yapmaz).
//! - Gerçek kalıcı karartma (sayfa düzleştirme), miras alınan sayfa özniteliklerinin korunması,
//!   döndürülmüş sayfa desteği, CMYK-güvenli sıkıştırma ve atomik `MoveFileExW` kayıt.

use std::collections::{BTreeMap, HashMap};
use std::io::{Cursor, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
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
const HISTORY_MAX_BYTES: usize = 256 * 1024 * 1024;
const MAX_SAFE_IMAGE_PIXELS: u64 = 64_000_000;
const MAX_SAFE_IMAGE_ALLOC_BYTES: u64 = 512 * 1024 * 1024;
static PDF_ATOMIC_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub(crate) fn safe_image_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_SAFE_IMAGE_ALLOC_BYTES);
    limits.max_image_width = Some(32_768);
    limits.max_image_height = Some(32_768);
    limits
}

pub(crate) fn checked_rgb_len(iw: u32, ih: u32) -> Result<(usize, usize), String> {
    if iw == 0 || ih == 0 {
        return Err("Görsel boyutu geçersiz (0 piksel).".to_string());
    }
    let px = (iw as usize)
        .checked_mul(ih as usize)
        .ok_or_else(|| "Görsel boyutu bellek sınırını aşıyor.".to_string())?;
    if (px as u64) > MAX_SAFE_IMAGE_PIXELS {
        return Err("Görsel piksel sayısı güvenli sınırı (64 MP) aşıyor.".to_string());
    }
    let rgb = px
        .checked_mul(3)
        .ok_or_else(|| "Görsel boyutu bellek sınırını aşıyor.".to_string())?;
    Ok((px, rgb))
}

pub(crate) fn load_image_from_memory_safe(bytes: &[u8]) -> Result<image::DynamicImage, String> {
    let mut dim_reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("Görsel biçimi belirlenemedi: {}", e))?;
    dim_reader.limits(safe_image_limits());
    let (w, h) = dim_reader
        .into_dimensions()
        .map_err(|e| format!("Görsel boyutları okunamadı: {}", e))?;
    let _ = checked_rgb_len(w, h)?;

    let mut reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("Görsel biçimi belirlenemedi: {}", e))?;
    reader.limits(safe_image_limits());
    reader
        .decode()
        .map_err(|e| format!("Görsel çözümlenemedi: {}", e))
}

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

#[derive(Clone, Debug, PartialEq)]
pub struct PageImageInfo {
    pub index: usize,
    pub xobj_id: (u32, u16),
    pub xobj_name: String,
    pub owner_form_id: Option<(u32, u16)>,
    pub do_occurrence: usize,
    pub norm_rect: [f32; 4],
    pub pixel_size: (u32, u32),
    pub color_space: String,
}

#[derive(Clone, Debug)]
pub struct OutlineItem {
    pub title: String,
    pub page_index: usize,
    pub depth: usize,
}

#[allow(dead_code)]
#[derive(Clone, Debug, Default)]
pub struct PdfMetadata {
    pub title: String,
    pub author: String,
    pub subject: String,
    pub keywords: String,
    pub pdf_version: String,
    pub page_count: usize,
    pub page_w_mm: f32,
    pub page_h_mm: f32,
    pub file_bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShapeKind {
    Rect,
    Ellipse,
    Line,
    Arrow,
}

impl ShapeKind {
    pub fn label_tr(self) -> &'static str {
        match self {
            Self::Rect => "Dikdörtgen",
            Self::Ellipse => "Daire / Elips",
            Self::Line => "Çizgi",
            Self::Arrow => "Ok",
        }
    }
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeaderFooterPos {
    TopLeft,
    TopCenter,
    TopRight,
    BottomLeft,
    BottomCenter,
    BottomRight,
}

#[allow(dead_code)]
impl HeaderFooterPos {
    pub const ALL: &'static [HeaderFooterPos] = &[
        Self::TopLeft,
        Self::TopCenter,
        Self::TopRight,
        Self::BottomLeft,
        Self::BottomCenter,
        Self::BottomRight,
    ];

    pub fn label_tr(self) -> &'static str {
        match self {
            Self::TopLeft => "Üst Sol",
            Self::TopCenter => "Üst Orta",
            Self::TopRight => "Üst Sağ",
            Self::BottomLeft => "Alt Sol",
            Self::BottomCenter => "Alt Orta",
            Self::BottomRight => "Alt Sağ",
        }
    }
}

#[derive(Clone, Debug)]
pub struct SearchHit {
    pub page_index: usize,
    pub snippet: String,
    pub occurrence_in_line: usize,
    pub line_occurrences: usize,
    /// Sayfa içi normalleştirilmiş (`0.0..=1.0`, sol-üst köşe kaynaklı `[x0, y0, x1, y1]`) eşleşme kutusu.
    pub norm_rect: Option<[f32; 4]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SearchOptions {
    pub turkish_exact: bool,
    pub whole_word: bool,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            turkish_exact: true,
            whole_word: false,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct SearchResults {
    pub hits: Vec<SearchHit>,
    pub total_occurrences: usize,
    pub matching_lines: usize,
}

/// Arka plan işçi iş parçacığı için yeniden kullanılabilir `HayroPdf` + `RenderCache` tutucusu.
pub struct RenderEngine {
    revision: u64,
    pdf: Option<HayroPdf>,
}

impl Default for RenderEngine {
    fn default() -> Self {
        Self {
            revision: u64::MAX,
            pdf: None,
        }
    }
}

impl RenderEngine {
    pub fn ensure_loaded(&mut self, revision: u64, bytes: Arc<Vec<u8>>) -> Result<(), String> {
        if self.revision == revision && self.pdf.is_some() {
            return Ok(());
        }
        let parsed = catch_unwind(AssertUnwindSafe(|| HayroPdf::new(bytes)))
            .map_err(|_| "PDF motoru bu belgeyi ayrıştırırken beklenmeyen bir hata yakaladı.".to_string())?
            .map_err(|e| format!("PDF açılamadı (şifreli veya bozuk olabilir): {:?}", e))?;
        self.pdf = Some(parsed);
        self.revision = revision;
        Ok(())
    }

    pub fn render_rgba(
        &mut self,
        revision: u64,
        bytes: Arc<Vec<u8>>,
        page_idx: usize,
        max_dimension_px: u32,
    ) -> Result<(usize, usize, Vec<u8>), String> {
        self.ensure_loaded(revision, bytes)?;
        let hpdf = self
            .pdf
            .as_ref()
            .ok_or_else(|| "PDF belgesi bellekte hazır değil.".to_string())?;
        render_hayro_page_safe(hpdf, page_idx, max_dimension_px)
    }
}

pub fn render_hayro_page_safe(
    hpdf: &HayroPdf,
    page_idx: usize,
    max_dimension_px: u32,
) -> Result<(usize, usize, Vec<u8>), String> {
    let max_px = max_dimension_px.clamp(32, 3200);
    catch_unwind(AssertUnwindSafe(|| {
        let pages = hpdf.pages();
        let Some(page) = pages.get(page_idx) else {
            return Err(format!("Geçersiz sayfa indeksi: {}", page_idx + 1));
        };
        let (pw, ph) = page.render_dimensions();
        if !pw.is_finite() || !ph.is_finite() || pw <= 0.5 || ph <= 0.5 {
            return Err(format!("Sayfa {} boyutları geçersiz ({}×{}).", page_idx + 1, pw, ph));
        }
        let longest = pw.max(ph);
        let scale = (max_px as f32 / longest).clamp(0.005, 4.0);
        // Aşırı en-boy oranında 0-px veya devasa bellek taşmasını engelle
        let est_w = (pw * scale).round();
        let est_h = (ph * scale).round();
        if est_w < 1.0 || est_h < 1.0 || est_w > 4096.0 || est_h > 4096.0 {
            return Err(format!(
                "Sayfa {} uç en-boy oranı nedeniyle çizilemedi ({:.0}×{:.0}).",
                page_idx + 1,
                est_w,
                est_h
            ));
        }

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
        let w = pixmap.width() as usize;
        let h = pixmap.height() as usize;
        let data = pixmap.data_as_u8_slice().to_vec();
        if w == 0 || h == 0 || data.len() != w * h * 4 {
            return Err("Sayfa piksel çıktısı doğrulanamadı.".to_string());
        }
        Ok((w, h, data))
    }))
    .map_err(|_| format!("Sayfa {} çizilirken PDF motorunda hata yakalandı.", page_idx + 1))?
}

/// Yalnızca `hayro` ile hızlı ve panik-güvenli belge açma (UI bloklamaz, 240+ MB PDF'yi ms'ler içinde okur).
pub fn parse_pdf_metadata_only(data: Vec<u8>) -> Result<(Arc<Vec<u8>>, Vec<(f32, f32)>), String> {
    if data.len() < 16 {
        return Err("Dosya geçerli bir PDF değil (çok küçük).".to_string());
    }
    let arc = Arc::new(data);
    let hpdf = catch_unwind(AssertUnwindSafe(|| HayroPdf::new(Arc::clone(&arc))))
        .map_err(|_| "PDF dosyası ayrıştırılırken motor hatası yakalandı.".to_string())?
        .map_err(|e| format!("PDF açılamadı (şifreli veya bozuk olabilir): {:?}", e))?;
    let sizes: Vec<(f32, f32)> = hpdf
        .pages()
        .iter()
        .map(|p| {
            let (w, h) = p.render_dimensions();
            if w.is_finite() && h.is_finite() && w > 1.0 && h > 1.0 {
                (w, h)
            } else {
                (595.0, 842.0)
            }
        })
        .collect();
    if sizes.is_empty() {
        return Err("PDF belgesinde hiç sayfa bulunamadı.".to_string());
    }
    Ok((arc, sizes))
}

#[derive(Clone)]
struct HistorySnapshot {
    bytes: Arc<Vec<u8>>,
    selected_page: usize,
}

pub struct PdfWorkspace {
    pub bytes: Option<Arc<Vec<u8>>>,
    pub page_sizes: Vec<(f32, f32)>,
    pub source_path: Option<PathBuf>,
    pub dirty: bool,
    pub revision: u64,
    pub selected_page: usize,
    undo_stack: Vec<HistorySnapshot>,
    redo_stack: Vec<HistorySnapshot>,
    clean_undo_len: Option<usize>,
    notes_cache: HashMap<usize, Vec<PageNote>>,
    notes_cache_rev: u64,
}

impl Default for PdfWorkspace {
    fn default() -> Self {
        Self {
            bytes: None,
            page_sizes: Vec::new(),
            source_path: None,
            dirty: false,
            revision: 0,
            selected_page: 0,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            clean_undo_len: Some(0),
            notes_cache: HashMap::new(),
            notes_cache_rev: u64::MAX,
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

    #[allow(dead_code)]
    pub fn open_file(&mut self, path: &Path) -> Result<(), String> {
        if !path.is_file() {
            return Err(format!("Dosya bulunamadı: {}", path.display()));
        }
        let data = std::fs::read(path)
            .map_err(|e| format!("PDF dosyası okunamadı ({}): {}", path.display(), e))?;
        self.open_bytes(data, Some(path.to_path_buf()))
    }

    pub fn open_bytes(&mut self, data: Vec<u8>, source_path: Option<PathBuf>) -> Result<(), String> {
        let (arc, sizes) = parse_pdf_metadata_only(data)?;
        self.set_loaded_document(arc, sizes, source_path);
        Ok(())
    }

    pub fn set_loaded_document(
        &mut self,
        arc: Arc<Vec<u8>>,
        sizes: Vec<(f32, f32)>,
        source_path: Option<PathBuf>,
    ) {
        self.bytes = Some(arc);
        self.page_sizes = sizes;
        self.source_path = source_path;
        self.dirty = false;
        self.selected_page = 0;
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.clean_undo_len = Some(0);
        self.notes_cache.clear();
        self.notes_cache_rev = u64::MAX;
        self.revision = self.revision.wrapping_add(1);
    }

    fn trim_history_budget(&mut self) {
        while self.undo_stack.len() > HISTORY_LIMIT {
            self.undo_stack.remove(0);
            self.clean_undo_len = self.clean_undo_len.and_then(|c| c.checked_sub(1));
        }
        let mut total: usize = self.undo_stack.iter().map(|s| s.bytes.len()).sum();
        while total > HISTORY_MAX_BYTES && self.undo_stack.len() > 1 {
            let dropped = self.undo_stack.remove(0);
            total = total.saturating_sub(dropped.bytes.len());
            self.clean_undo_len = self.clean_undo_len.and_then(|c| c.checked_sub(1));
        }
    }

    pub fn commit_edited_bytes(&mut self, new_bytes: Vec<u8>) -> Result<(), String> {
        let (arc, sizes) = parse_pdf_metadata_only(new_bytes)?;
        if let Some(clean_len) = self.clean_undo_len {
            if clean_len > self.undo_stack.len() {
                self.clean_undo_len = None;
            }
        }
        if let Some(prev) = self.bytes.take() {
            self.undo_stack.push(HistorySnapshot {
                bytes: prev,
                selected_page: self.selected_page,
            });
            self.trim_history_budget();
        }
        self.redo_stack.clear();
        self.bytes = Some(arc);
        self.page_sizes = sizes;
        self.dirty = true;
        self.notes_cache.clear();
        self.notes_cache_rev = u64::MAX;
        self.revision = self.revision.wrapping_add(1);
        Ok(())
    }

    fn restore_snapshot(&mut self, snap: HistorySnapshot) -> Result<(), String> {
        let hpdf = catch_unwind(AssertUnwindSafe(|| HayroPdf::new(Arc::clone(&snap.bytes))))
            .map_err(|_| "Geçmiş durumu yüklenirken hata oluştu.".to_string())?
            .map_err(|e| format!("Geçmiş durumu geçersiz: {:?}", e))?;
        let sizes: Vec<(f32, f32)> = hpdf
            .pages()
            .iter()
            .map(|p| p.render_dimensions())
            .collect();
        self.selected_page = snap.selected_page.min(sizes.len().saturating_sub(1));
        self.bytes = Some(snap.bytes);
        self.page_sizes = sizes;
        self.dirty = self.clean_undo_len != Some(self.undo_stack.len());
        self.notes_cache.clear();
        self.notes_cache_rev = u64::MAX;
        self.revision = self.revision.wrapping_add(1);
        Ok(())
    }

    pub fn undo(&mut self) -> Result<(), String> {
        let Some(prev) = self.undo_stack.pop() else {
            return Err("Geri alınacak işlem yok.".to_string());
        };
        if let Some(cur) = self.bytes.clone() {
            self.redo_stack.push(HistorySnapshot {
                bytes: cur,
                selected_page: self.selected_page,
            });
        }
        self.restore_snapshot(prev)
    }

    pub fn redo(&mut self) -> Result<(), String> {
        let Some(next) = self.redo_stack.pop() else {
            return Err("Yinelenecek işlem yok.".to_string());
        };
        if let Some(cur) = self.bytes.clone() {
            self.undo_stack.push(HistorySnapshot {
                bytes: cur,
                selected_page: self.selected_page,
            });
        }
        self.restore_snapshot(next)
    }

    /// Gerçek atomik kayıt: Windows üzerinde `MoveFileExW(MOVEFILE_REPLACE_EXISTING)` ile
    /// asıl dosyayı ASLA önceden silmeden değiştirir!
    pub fn save_to(&mut self, path: &Path) -> Result<(), String> {
        let Some(ref data) = self.bytes else {
            return Err("Kaydedilecek açık PDF yok.".to_string());
        };
        write_bytes_atomic(path, data.as_slice())?;
        self.source_path = Some(path.to_path_buf());
        self.dirty = false;
        self.clean_undo_len = Some(self.undo_stack.len());
        Ok(())
    }

    fn load_lopdf(&self) -> Result<Document, String> {
        let Some(ref data) = self.bytes else {
            return Err("Önce bir PDF açın.".to_string());
        };
        load_lopdf_from_slice(data.as_slice())
    }

    /// Senkron tek sayfa çizimi (testler ve dışa aktarma için; UI bunu arka plan işçisinde çalıştırır).
    #[allow(dead_code)]
    pub fn render_page_rgba(
        &self,
        page_idx: usize,
        max_dimension_px: u32,
    ) -> Result<(usize, usize, Vec<u8>), String> {
        let Some(ref data) = self.bytes else {
            return Err("Açık PDF yok.".to_string());
        };
        let mut eng = RenderEngine::default();
        eng.render_rgba(self.revision, Arc::clone(data), page_idx, max_dimension_px)
    }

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

    /// Seçili sayfayı hemen arkasına birebir kopyalar (`Sayfayı çoğalt`).
    pub fn duplicate_page(&mut self, page_idx: usize) -> Result<usize, String> {
        let mut doc = self.load_lopdf()?;
        let page_ids = ordered_page_ids(&doc)?;
        if page_ids.is_empty() {
            return Err("Belgede sayfa yok.".to_string());
        }
        let src_idx = page_idx.min(page_ids.len() - 1);
        let src_pid = page_ids[src_idx];
        let pages_root = get_pages_root_id(&doc)?;

        let mut cloned_dict = doc
            .get_object(src_pid)
            .and_then(Object::as_dict)
            .cloned()
            .map_err(|_| "Kaynak sayfa okunamadı.".to_string())?;
        for attr in [b"MediaBox".as_slice(), b"CropBox", b"Resources", b"Rotate"] {
            if !cloned_dict.has(attr) {
                if let Some(val) = resolve_inherited_attr(&doc, src_pid, attr) {
                    cloned_dict.set(attr.to_vec(), val);
                }
            }
        }
        // Çoğaltılan sayfanın içeriğini bağımsız akışa kopyala (düzenlemeler orijinali etkilemesin)
        let content_bytes = doc.get_page_content(src_pid);
        let mut content_stream = Stream::new(dictionary! {}, content_bytes);
        let _ = content_stream.compress();
        let new_content_id = doc.add_object(content_stream);
        cloned_dict.set("Contents", Object::Reference(new_content_id));
        cloned_dict.set("Parent", Object::Reference(pages_root));
        cloned_dict.remove(b"Annots");

        let dup_pid = doc.add_object(Object::Dictionary(cloned_dict));
        let mut new_order = page_ids;
        let insert_pos = (src_idx + 1).min(new_order.len());
        new_order.insert(insert_pos, dup_pid);
        rebuild_flat_page_tree(&mut doc, pages_root, &new_order)?;

        let out = save_doc_to_bytes(&mut doc)?;
        self.commit_edited_bytes(out)?;
        Ok(insert_pos)
    }

    /// Sayfaya saf vektörel serbest çizim (kalem) ekler (`m`/`l`/`S`).
    pub fn add_freehand_stroke(
        &mut self,
        page_idx: usize,
        norm_points: &[[f32; 2]],
        rgb: [f32; 3],
        width_pt: f32,
    ) -> Result<(), String> {
        if norm_points.len() < 2 {
            return Err("Çizim en az 2 nokta içermeli.".to_string());
        }
        let mut doc = self.load_lopdf()?;
        let page_ids = ordered_page_ids(&doc)?;
        let pid = *page_ids
            .get(page_idx)
            .ok_or_else(|| "Geçersiz sayfa.".to_string())?;

        let mut ops = vec![
            Operation::new("q", vec![]),
            Operation::new("RG", vec![rgb[0].into(), rgb[1].into(), rgb[2].into()]),
            Operation::new("w", vec![width_pt.clamp(0.8, 16.0).into()]),
            Operation::new("J", vec![1.into()]), // Yuvarlak uç
            Operation::new("j", vec![1.into()]), // Yuvarlak birleşim
        ];
        for (i, pt) in norm_points.iter().enumerate() {
            let (px, py) = norm_point_to_pdf(&doc, pid, *pt);
            if i == 0 {
                ops.push(Operation::new("m", vec![px.into(), py.into()]));
            } else {
                ops.push(Operation::new("l", vec![px.into(), py.into()]));
            }
        }
        ops.push(Operation::new("S", vec![]));
        ops.push(Operation::new("Q", vec![]));

        append_page_operations(&mut doc, pid, ops)?;
        let out = save_doc_to_bytes(&mut doc)?;
        self.commit_edited_bytes(out)
    }

    /// Sayfaya saf vektörel şekil (Dikdörtgen, Elips, Çizgi veya Ok) ekler.
    pub fn add_vector_shape(
        &mut self,
        page_idx: usize,
        kind: ShapeKind,
        norm_rect: [f32; 4],
        rgb: [f32; 3],
        width_pt: f32,
    ) -> Result<(), String> {
        let mut doc = self.load_lopdf()?;
        let page_ids = ordered_page_ids(&doc)?;
        let pid = *page_ids
            .get(page_idx)
            .ok_or_else(|| "Geçersiz sayfa.".to_string())?;

        let (x0, y0) = norm_point_to_pdf(&doc, pid, [norm_rect[0], norm_rect[1]]);
        let (x1, y1) = norm_point_to_pdf(&doc, pid, [norm_rect[2], norm_rect[3]]);
        let min_x = x0.min(x1);
        let max_x = x0.max(x1);
        let min_y = y0.min(y1);
        let max_y = y0.max(y1);
        let w = max_x - min_x;
        let h = max_y - min_y;
        if w.hypot(h) < 4.0 {
            return Err("Şekil alanı çok küçük.".to_string());
        }

        let lw = width_pt.clamp(0.8, 14.0);
        let mut ops = vec![
            Operation::new("q", vec![]),
            Operation::new("RG", vec![rgb[0].into(), rgb[1].into(), rgb[2].into()]),
            Operation::new("rg", vec![rgb[0].into(), rgb[1].into(), rgb[2].into()]),
            Operation::new("w", vec![lw.into()]),
            Operation::new("J", vec![1.into()]),
            Operation::new("j", vec![1.into()]),
        ];

        match kind {
            ShapeKind::Rect => {
                ops.push(Operation::new(
                    "re",
                    vec![min_x.into(), min_y.into(), w.into(), h.into()],
                ));
                ops.push(Operation::new("S", vec![]));
            }
            ShapeKind::Ellipse => {
                let cx = (min_x + max_x) * 0.5;
                let cy = (min_y + max_y) * 0.5;
                let rx = w * 0.5;
                let ry = h * 0.5;
                let k = 0.552_284_75_f32;
                let ox = rx * k;
                let oy = ry * k;
                ops.push(Operation::new("m", vec![(cx + rx).into(), cy.into()]));
                ops.push(Operation::new(
                    "c",
                    vec![
                        (cx + rx).into(),
                        (cy + oy).into(),
                        (cx + ox).into(),
                        (cy + ry).into(),
                        cx.into(),
                        (cy + ry).into(),
                    ],
                ));
                ops.push(Operation::new(
                    "c",
                    vec![
                        (cx - ox).into(),
                        (cy + ry).into(),
                        (cx - rx).into(),
                        (cy + oy).into(),
                        (cx - rx).into(),
                        cy.into(),
                    ],
                ));
                ops.push(Operation::new(
                    "c",
                    vec![
                        (cx - rx).into(),
                        (cy - oy).into(),
                        (cx - ox).into(),
                        (cy - ry).into(),
                        cx.into(),
                        (cy - ry).into(),
                    ],
                ));
                ops.push(Operation::new(
                    "c",
                    vec![
                        (cx + ox).into(),
                        (cy - ry).into(),
                        (cx + rx).into(),
                        (cy - oy).into(),
                        (cx + rx).into(),
                        cy.into(),
                    ],
                ));
                ops.push(Operation::new("S", vec![]));
            }
            ShapeKind::Line => {
                ops.push(Operation::new("m", vec![x0.into(), y0.into()]));
                ops.push(Operation::new("l", vec![x1.into(), y1.into()]));
                ops.push(Operation::new("S", vec![]));
            }
            ShapeKind::Arrow => {
                ops.push(Operation::new("m", vec![x0.into(), y0.into()]));
                ops.push(Operation::new("l", vec![x1.into(), y1.into()]));
                ops.push(Operation::new("S", vec![]));
                let angle = (y1 - y0).atan2(x1 - x0);
                let head_len = (lw * 4.2).clamp(10.0, 26.0);
                let spread = 0.48_f32;
                let lx = x1 - head_len * (angle - spread).cos();
                let ly = y1 - head_len * (angle - spread).sin();
                let rx = x1 - head_len * (angle + spread).cos();
                let ry = y1 - head_len * (angle + spread).sin();
                ops.push(Operation::new("m", vec![x1.into(), y1.into()]));
                ops.push(Operation::new("l", vec![lx.into(), ly.into()]));
                ops.push(Operation::new("l", vec![rx.into(), ry.into()]));
                ops.push(Operation::new("f", vec![]));
            }
        }
        ops.push(Operation::new("Q", vec![]));

        append_page_operations(&mut doc, pid, ops)?;
        let out = save_doc_to_bytes(&mut doc)?;
        self.commit_edited_bytes(out)
    }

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
            if !p.is_file() {
                return Err(format!("Dosya bulunamadı: {}", p.display()));
            }
            let b = std::fs::read(p)
                .map_err(|e| format!("{} okunamadı: {}", p.display(), e))?;
            docs_bytes.push(b);
        }
        self.merge_pdf_byte_list(&docs_bytes, insert_after)
    }

    /// Yeni birleştirilmiş (henüz diske kaydedilmemiş) belgeyi kirli işaretler ve
    /// geri alma sonrası yanlışlıkla temiz sayılmasını önler.
    pub fn mark_unsaved_new(&mut self) {
        self.dirty = true;
        self.clean_undo_len = None;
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
            let mut base = load_lopdf_from_slice(&others[0])?;
            let mut total_added = ordered_page_ids(&base)?.len();
            for extra in others.iter().skip(1) {
                let extra_doc = load_lopdf_from_slice(extra)?;
                total_added += merge_document_pages(&mut base, extra_doc, None)?;
            }
            let out = save_doc_to_bytes(&mut base)?;
            self.open_bytes(out, None)?;
            self.mark_unsaved_new();
            return Ok(total_added);
        }

        let mut doc = self.load_lopdf()?;
        let mut cursor = insert_after;
        let mut added = 0usize;
        for extra in others {
            let extra_doc = load_lopdf_from_slice(extra)?;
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

    #[allow(dead_code)]
    pub fn extract_pages_bytes(&self, indices: &[usize]) -> Result<Vec<u8>, String> {
        let Some(ref data) = self.bytes else {
            return Err("Önce bir PDF açın.".to_string());
        };
        extract_pages_from_slice(data.as_slice(), indices)
    }

    /// Belgeyi tek sefer ayrıştırıp birden fazla sayfa grubuna böler (`O(1)` parse).
    #[allow(dead_code)]
    pub fn split_pages_zip(&self, groups: &[Vec<usize>]) -> Result<Vec<u8>, String> {
        if groups.is_empty() {
            return Err("Bölünecek sayfa grubu belirtin.".to_string());
        }
        let base_doc = self.load_lopdf()?;
        let mut buf = Cursor::new(Vec::new());
        {
            let mut zip = ZipWriter::new(&mut buf);
            let opts = SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            for (idx, group) in groups.iter().enumerate() {
                let mut cloned = base_doc.clone();
                let pdf_bytes = extract_from_loaded_doc(&mut cloned, group)?;
                zip.start_file(format!("Bolum-{}.pdf", idx + 1), opts)
                    .map_err(|e| format!("ZIP yazılamadı: {}", e))?;
                zip.write_all(&pdf_bytes)
                    .map_err(|e| format!("ZIP veri hatası: {}", e))?;
            }
            zip.finish().map_err(|e| format!("ZIP kapatılamadı: {}", e))?;
        }
        Ok(buf.into_inner())
    }

    /// Metin kutusu ekler veya mevcut bir alanı beyaz kutuyla örtüp yerine yeni metin yazar
    /// (döndürülmüş sayfalarda da dik ve okunaklı yazar!).
    #[allow(dead_code)]
    pub fn add_text_overlay(
        &mut self,
        page_idx: usize,
        norm_rect: [f32; 4],
        text: &str,
        font_size: f32,
        rgb: [f32; 3],
        fill_white_bg: bool,
    ) -> Result<(), String> {
        self.add_text_overlay_with_font(
            page_idx,
            norm_rect,
            text,
            font_size,
            PdfFontChoice::Helvetica,
            rgb,
            fill_white_bg,
        )
    }

    pub fn add_text_overlay_with_font(
        &mut self,
        page_idx: usize,
        norm_rect: [f32; 4],
        text: &str,
        font_size: f32,
        font: PdfFontChoice,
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
        let rot = ((get_page_rotation(&doc, pid) % 360) + 360) % 360;
        let font_res = ensure_pdf_font(&mut doc, pid, font.pdf_base_font())?;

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
            let (tx, ty, a, b, c, d) = upright_text_matrix(pdf_box, sz, rot);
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
            ops.push(Operation::new(
                "Tm",
                vec![a.into(), b.into(), c.into(), d.into(), tx.into(), ty.into()],
            ));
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
        let rot = ((get_page_rotation(&doc, pid) % 360) + 360) % 360;
        let w = (pdf_box[2] - pdf_box[0]).max(8.0);
        let h = (pdf_box[3] - pdf_box[1]).max(8.0);

        let dyn_img = load_image_from_memory_safe(image_bytes)?;
        let rgba = dyn_img.to_rgba8();
        let (iw, ih) = rgba.dimensions();
        let (px_count, rgb_len) = checked_rgb_len(iw, ih)?;
        let has_alpha = rgba.pixels().any(|p| p[3] < 250);

        let img_stream = if has_alpha {
            let mut rgb_raw = Vec::with_capacity(rgb_len);
            let mut alpha_raw = Vec::with_capacity(px_count);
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
        register_page_resource(
            &mut doc,
            pid,
            b"XObject",
            xobj_name.as_bytes(),
            Object::Reference(img_id),
        )?;

        let cm = upright_image_matrix(pdf_box, w, h, rot);
        let ops = vec![
            Operation::new("q", vec![]),
            Operation::new("cm", cm.into_iter().map(Object::from).collect()),
            Operation::new("Do", vec![Object::Name(xobj_name.into_bytes())]),
            Operation::new("Q", vec![]),
        ];
        append_page_operations(&mut doc, pid, ops)?;
        let out = save_doc_to_bytes(&mut doc)?;
        self.commit_edited_bytes(out)
    }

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
        register_page_resource(
            &mut doc,
            pid,
            b"ExtGState",
            gs_name.as_bytes(),
            Object::Reference(gs_id),
        )?;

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

    /// Seçilen görsel alanını sayfa arka plan rengiyle (beyaz) temizler (`Görseli düzenle` → `Kaldır`).
    pub fn erase_area(&mut self, page_idx: usize, norm_rect: [f32; 4]) -> Result<(), String> {
        let mut doc = self.load_lopdf()?;
        let page_ids = ordered_page_ids(&doc)?;
        let pid = *page_ids
            .get(page_idx)
            .ok_or_else(|| "Geçersiz sayfa.".to_string())?;
        let rect = norm_rect_to_pdf_box(&doc, pid, norm_rect)?;
        let rw = (rect[2] - rect[0]).abs();
        let rh = (rect[3] - rect[1]).abs();
        if rw < 2.0 || rh < 2.0 {
            return Err("Kaldırılacak görsel alanı çok küçük — daha geniş seçin.".to_string());
        }
        let ops = vec![
            Operation::new("q", vec![]),
            Operation::new("rg", vec![1.0.into(), 1.0.into(), 1.0.into()]),
            Operation::new(
                "re",
                vec![rect[0].into(), rect[1].into(), rw.into(), rh.into()],
            ),
            Operation::new("f", vec![]),
            Operation::new("Q", vec![]),
        ];
        append_page_operations(&mut doc, pid, ops)?;
        let out = save_doc_to_bytes(&mut doc)?;
        self.commit_edited_bytes(out)
    }

    /// Seçilen görsel alanını beyazla temizleyip aynı konuma yeni görseli tek işlemde yerleştirir (`Görseli düzenle` → `Değiştir`).
    pub fn replace_image_in_area(
        &mut self,
        page_idx: usize,
        norm_rect: [f32; 4],
        img_bytes: &[u8],
    ) -> Result<(), String> {
        let mut doc = self.load_lopdf()?;
        let page_ids = ordered_page_ids(&doc)?;
        let pid = *page_ids
            .get(page_idx)
            .ok_or_else(|| "Geçersiz sayfa.".to_string())?;
        let rect = norm_rect_to_pdf_box(&doc, pid, norm_rect)?;
        let rw = (rect[2] - rect[0]).abs();
        let rh = (rect[3] - rect[1]).abs();
        if rw < 4.0 || rh < 4.0 {
            return Err("Görsel alanı çok küçük.".to_string());
        }
        let dyn_img = load_image_from_memory_safe(img_bytes)?;
        let rgba = dyn_img.to_rgba8();
        let (iw, ih) = rgba.dimensions();
        let (_, rgb_len) = checked_rgb_len(iw, ih)?;
        let mut rgb = Vec::with_capacity(rgb_len);
        for px in rgba.pixels() {
            let a = px[3] as f32 / 255.0;
            let inv = 1.0 - a;
            rgb.push((px[0] as f32 * a + 255.0 * inv).round().clamp(0.0, 255.0) as u8);
            rgb.push((px[1] as f32 * a + 255.0 * inv).round().clamp(0.0, 255.0) as u8);
            rgb.push((px[2] as f32 * a + 255.0 * inv).round().clamp(0.0, 255.0) as u8);
        }
        let mut jpg_buf = Vec::new();
        let mut enc = JpegEncoder::new_with_quality(&mut jpg_buf, 90);
        enc.encode(&rgb, iw, ih, image::ExtendedColorType::Rgb8)
            .map_err(|e| format!("Görsel kodlanamadı: {}", e))?;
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
            jpg_buf,
        ));
        let xobj_name = format!("ApRep{}", img_id.0);
        register_page_resource(
            &mut doc,
            pid,
            b"XObject",
            xobj_name.as_bytes(),
            Object::Reference(img_id),
        )?;
        let rot = ((get_page_rotation(&doc, pid) % 360) + 360) % 360;
        let [a, b, c, d, e, f] = upright_image_matrix(rect, rw, rh, rot);
        let ops = vec![
            Operation::new("q", vec![]),
            Operation::new("rg", vec![1.0.into(), 1.0.into(), 1.0.into()]),
            Operation::new(
                "re",
                vec![rect[0].into(), rect[1].into(), rw.into(), rh.into()],
            ),
            Operation::new("f", vec![]),
            Operation::new(
                "cm",
                vec![a.into(), b.into(), c.into(), d.into(), e.into(), f.into()],
            ),
            Operation::new("Do", vec![Object::Name(xobj_name.into_bytes())]),
            Operation::new("Q", vec![]),
        ];
        append_page_operations(&mut doc, pid, ops)?;
        let out = save_doc_to_bytes(&mut doc)?;
        self.commit_edited_bytes(out)
    }

    /// Gerçek Kalıcı Karartma (True Redaction — KVKK/GDPR güvenli!):
    /// Sayfayı yüksek çözünürlükte düzleştirir, karartılan alanı piksel düzeyinde kalıcı siyaha boyar,
    /// altındaki TÜM seçilebilir metin/akış/XObject/notları tamamen kaldırır (asla kopyalanamaz!).
    #[allow(dead_code)]
    pub fn redact_area(&mut self, page_idx: usize, norm_rect: [f32; 4]) -> Result<(), String> {
        let (rw, rh, mut rgba) = self.render_page_rgba(page_idx, 1800)?;
        let x0 = norm_rect[0].min(norm_rect[2]).clamp(0.0, 1.0);
        let x1 = norm_rect[0].max(norm_rect[2]).clamp(0.0, 1.0);
        let y0 = norm_rect[1].min(norm_rect[3]).clamp(0.0, 1.0);
        let y1 = norm_rect[1].max(norm_rect[3]).clamp(0.0, 1.0);
        if (x1 - x0) < 0.005 || (y1 - y0) < 0.005 {
            return Err("Karartılacak alan çok küçük — daha geniş bir alan seçin.".to_string());
        }

        let px0 = ((x0 * rw as f32).floor() as usize).min(rw);
        let px1 = ((x1 * rw as f32).ceil() as usize).min(rw);
        let py0 = ((y0 * rh as f32).floor() as usize).min(rh);
        let py1 = ((y1 * rh as f32).ceil() as usize).min(rh);
        for py in py0..py1 {
            for px in px0..px1 {
                let off = (py * rw + px) * 4;
                rgba[off] = 0;
                rgba[off + 1] = 0;
                rgba[off + 2] = 0;
                rgba[off + 3] = 255;
            }
        }

        let mut rgb = Vec::with_capacity(rw * rh * 3);
        for px in rgba.chunks_exact(4) {
            rgb.push(px[0]);
            rgb.push(px[1]);
            rgb.push(px[2]);
        }
        let mut jpg = Vec::new();
        let mut enc = JpegEncoder::new_with_quality(&mut jpg, 92);
        enc.encode(&rgb, rw as u32, rh as u32, image::ExtendedColorType::Rgb8)
            .map_err(|e| format!("Karartma çıktısı kodlanamadı: {}", e))?;

        let mut doc = self.load_lopdf()?;
        let page_ids = ordered_page_ids(&doc)?;
        let pid = *page_ids
            .get(page_idx)
            .ok_or_else(|| "Geçersiz sayfa.".to_string())?;
        let pdf_box = norm_rect_to_pdf_box(&doc, pid, norm_rect)?;
        remove_intersecting_annots(&mut doc, pid, pdf_box);

        let (vis_w, vis_h) = self
            .page_sizes
            .get(page_idx)
            .copied()
            .unwrap_or((595.0, 842.0));

        let img_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => rw as i64,
                "Height" => rh as i64,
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
                vec![
                    vis_w.into(),
                    0.0.into(),
                    0.0.into(),
                    vis_h.into(),
                    0.0.into(),
                    0.0.into(),
                ],
            ),
            Operation::new("Do", vec![Object::Name(b"RedactedPage".to_vec())]),
            Operation::new("Q", vec![]),
        ];
        let content_bytes = Content { operations: ops }
            .encode()
            .map_err(|e| format!("İçerik kodlanamadı: {}", e))?;
        let content_id = doc.add_object(Stream::new(dictionary! {}, content_bytes));

        if let Ok(page_dict) = doc.get_object_mut(pid).and_then(Object::as_dict_mut) {
            page_dict.set("MediaBox", vec![0.0.into(), 0.0.into(), vis_w.into(), vis_h.into()]);
            page_dict.remove(b"CropBox");
            page_dict.set("Rotate", Object::Integer(0));
            page_dict.set("Contents", Object::Reference(content_id));
            page_dict.set(
                "Resources",
                dictionary! {
                    "XObject" => dictionary! { "RedactedPage" => img_id },
                },
            );
        }

        doc.prune_objects();
        let out = save_doc_to_bytes(&mut doc)?;
        self.commit_edited_bytes(out)
    }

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
        // Standart PDF UTF-16BE BOM — Adobe/Edge/Chrome'da tüm Türkçe karakterler 100% düzgün görünür!
        let mut utf16_bytes = Vec::with_capacity(2 + trimmed.len() * 2);
        utf16_bytes.extend_from_slice(&[0xFE, 0xFF]);
        for u in trimmed.encode_utf16() {
            utf16_bytes.extend_from_slice(&u.to_be_bytes());
        }
        let annot_id = doc.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Text",
            "Rect" => vec![
                box_rect[0].into(),
                box_rect[1].into(),
                (box_rect[0] + 18.0).into(),
                (box_rect[1] + 18.0).into(),
            ],
            "Contents" => Object::string_literal(utf16_bytes),
            "T" => Object::string_literal("AnvilPress Notu"),
            "C" => vec![1.0.into(), 0.85.into(), 0.2.into()],
            "Name" => "Comment",
        });
        append_page_annot(&mut doc, pid, annot_id)?;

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
        let prev_large_notes = if self.byte_len() > 32 * 1024 * 1024 {
            Some(self.notes_cache.clone())
        } else {
            None
        };
        self.commit_edited_bytes(out)?;
        if let Some(mut preserved) = prev_large_notes {
            preserved.entry(page_idx).or_default().push(PageNote {
                norm_pos: [norm_pt[0].clamp(0.0, 0.96), norm_pt[1].clamp(0.0, 0.96)],
                content: trimmed.to_string(),
            });
            self.notes_cache = preserved;
            self.notes_cache_rev = self.revision;
        }
        Ok(())
    }

    /// Önbellekli sayfa notları okuyucu — UI karesinde ASLA 32 MB+ PDF'yi senkron ayrıştırmaz!
    pub fn list_page_notes_cached(&mut self, page_idx: usize) -> Vec<PageNote> {
        if self.notes_cache_rev != self.revision {
            self.notes_cache.clear();
            self.notes_cache_rev = self.revision;
        }
        if let Some(cached) = self.notes_cache.get(&page_idx) {
            return cached.clone();
        }
        // Büyük belgelerde (32 MB+) UI iş parçacığında tam `lopdf` ayrıştırması YAPMA!
        if self.byte_len() > 32 * 1024 * 1024 {
            self.notes_cache.insert(page_idx, Vec::new());
            return Vec::new();
        }
        let notes = self.list_page_notes(page_idx);
        self.notes_cache.insert(page_idx, notes.clone());
        notes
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
        let rot = ((get_page_rotation(&doc, pid) % 360) + 360) % 360;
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
                .map(decode_pdf_text_string)
                .unwrap_or_default();
            if content.is_empty() {
                continue;
            }
            let rect = d
                .get(b"Rect")
                .ok()
                .and_then(parse_rect_array)
                .unwrap_or([page_box[0], page_box[1], page_box[0] + 16.0, page_box[1] + 16.0]);
            let rx = ((rect[0] - page_box[0]) / pw).clamp(0.0, 0.98);
            let ry = ((rect[3] - page_box[1]) / ph).clamp(0.0, 0.98);
            let (nx, ny) = match rot {
                90 => (ry, rx),
                180 => (1.0 - rx, ry),
                270 => (1.0 - ry, 1.0 - rx),
                _ => (rx, 1.0 - ry),
            };
            out.push(PageNote {
                norm_pos: [nx.clamp(0.0, 0.96), ny.clamp(0.0, 0.96)],
                content,
            });
        }
        out
    }

    #[allow(dead_code)]
    pub fn compress_pdf(&mut self, preset: CompressionPreset) -> Result<(usize, usize), String> {
        let Some(ref data) = self.bytes else {
            return Err("Önce bir PDF açın.".to_string());
        };
        let (out, before, after) = compress_pdf_bytes(data.as_slice(), preset)?;
        self.commit_edited_bytes(out)?;
        Ok((before, after))
    }

    /// Tek seferde tüm sayfaların metinlerini çıkarır (`O(1)` PDF ayrıştırma!).
    #[allow(dead_code)]
    pub fn extract_all_pages_text(&self) -> Result<Vec<String>, String> {
        let Some(ref data) = self.bytes else {
            return Err("Önce bir PDF açın.".to_string());
        };
        extract_all_pages_text_from_slice(data.as_slice(), self.page_count())
    }

    #[allow(dead_code)]
    pub fn search_text(&self, query: &str) -> Vec<SearchHit> {
        let Some(ref data) = self.bytes else {
            return Vec::new();
        };
        search_text_in_bytes(data.as_slice(), self.page_count(), query)
    }

    #[allow(dead_code)]
    pub fn run_windows_ocr(&mut self, indices: &[usize]) -> Result<usize, String> {
        let Some(ref data) = self.bytes else {
            return Err("Önce bir PDF açın.".to_string());
        };
        let (maybe_new, count) = run_windows_ocr_on_bytes(Arc::clone(data), indices)?;
        if let Some(new_bytes) = maybe_new {
            self.commit_edited_bytes(new_bytes)?;
        }
        Ok(count)
    }
}

fn is_default_image_decode(doc: &Document, decode_obj: &Object, is_gray: bool) -> bool {
    let Ok(arr) = deref_obj(doc, decode_obj).as_array() else {
        return false;
    };
    let expected: &[f64] = if is_gray {
        &[0.0, 1.0]
    } else {
        &[0.0, 1.0, 0.0, 1.0, 0.0, 1.0]
    };
    if arr.len() != expected.len() {
        return false;
    }
    for (o, &exp) in arr.iter().zip(expected.iter()) {
        let val = match o {
            Object::Integer(i) => *i as f64,
            Object::Real(f) => *f as f64,
            _ => return false,
        };
        if (val - exp).abs() > 1e-5 {
            return false;
        }
    }
    true
}

pub fn compress_pdf_bytes(
    raw: &[u8],
    preset: CompressionPreset,
) -> Result<(Vec<u8>, usize, usize), String> {
    let before = raw.len();
    let mut doc = load_lopdf_from_slice(raw)?;
    let (max_dim, quality) = preset.params();

    // Herhangi bir nesne tarafından /SMask veya /Mask olarak başvurulan tüm ObjectId'leri topla ve koru!
    let mut referenced_mask_ids: std::collections::HashSet<ObjectId> =
        std::collections::HashSet::new();
    for obj in doc.objects.values() {
        let dict = match obj {
            Object::Dictionary(d) => Some(d),
            Object::Stream(s) => Some(&s.dict),
            _ => None,
        };
        if let Some(d) = dict {
            for key in [b"SMask".as_slice(), b"Mask".as_slice()] {
                if let Ok(Object::Reference(mid)) = d.get(key) {
                    referenced_mask_ids.insert(*mid);
                }
            }
        }
    }

    let obj_ids: Vec<ObjectId> = doc.objects.keys().copied().collect();
    for id in obj_ids {
        if referenced_mask_ids.contains(&id) {
            continue;
        }
        let meta = doc.objects.get(&id).and_then(|o| o.as_stream().ok()).map(|s| {
            let is_img = s
                .dict
                .get(b"Subtype")
                .ok()
                .and_then(|v| v.as_name().ok())
                .map(|n| n == b"Image")
                .unwrap_or(false);
            let has_mask = s.dict.has(b"SMask") || s.dict.has(b"Mask");
            let is_image_mask = s
                .dict
                .get(b"ImageMask")
                .ok()
                .and_then(|v| v.as_bool().ok())
                .unwrap_or(false);
            // CMYK veya Indexed renk uzaylarını ters/bozuk renklere çevirmemek için atla!
            let cs_name = s
                .dict
                .get(b"ColorSpace")
                .ok()
                .and_then(|v| v.as_name().ok());
            let is_gray = cs_name == Some(b"DeviceGray");
            let is_rgb = cs_name == Some(b"DeviceRGB");
            let has_non_default_decode = s
                .dict
                .get(b"Decode")
                .ok()
                .map(|d| !is_default_image_decode(&doc, d, is_gray))
                .unwrap_or(false);
            (
                is_img && !has_mask && !is_image_mask && !has_non_default_decode && (is_rgb || is_gray),
                is_gray,
                s.content.clone(),
            )
        });
        let Some((eligible, is_gray, bytes)) = meta else { continue };
        if !eligible {
            continue;
        }
        let Ok(img) = load_image_from_memory_safe(&bytes) else {
            continue;
        };
        let (iw, ih) = (img.width(), img.height());
        if iw == 0 || ih == 0 {
            continue;
        }
        let resized = if iw.max(ih) > max_dim {
            img.resize(max_dim, max_dim, image::imageops::FilterType::Triangle)
        } else {
            img
        };
        let mut jpg = Vec::new();
        let (out_w, out_h, encoded_ok) = if is_gray {
            let luma = resized.to_luma8();
            let (lw, lh) = luma.dimensions();
            let mut enc = JpegEncoder::new_with_quality(&mut jpg, quality);
            let ok = enc
                .encode(luma.as_raw(), lw, lh, image::ExtendedColorType::L8)
                .is_ok();
            (lw, lh, ok)
        } else {
            let rgb = resized.to_rgb8();
            let (rw, rh) = rgb.dimensions();
            let mut enc = JpegEncoder::new_with_quality(&mut jpg, quality);
            let ok = enc.encode_image(&rgb).is_ok();
            (rw, rh, ok)
        };
        if encoded_ok && jpg.len() < bytes.len() {
            if let Some(Object::Stream(ref mut st)) = doc.objects.get_mut(&id) {
                st.dict.set("Width", out_w as i64);
                st.dict.set("Height", out_h as i64);
                st.dict.set("ColorSpace", if is_gray { "DeviceGray" } else { "DeviceRGB" });
                st.dict.set("BitsPerComponent", 8);
                st.dict.set("Filter", "DCTDecode");
                st.dict.remove(b"DecodeParms");
                st.dict.remove(b"Decode");
                st.set_content(jpg);
            }
        }
    }

    doc.prune_objects();
    doc.compress();
    let out = save_doc_to_bytes(&mut doc)?;
    let after = out.len();
    if after >= before {
        return Err(
            "Bu kalite ayarıyla dosya boyutu daha fazla küçülmedi; daha düşük kalite deneyin."
                .to_string(),
        );
    }
    Ok((out, before, after))
}

pub fn extract_all_pages_text_from_slice(
    raw: &[u8],
    page_count: usize,
) -> Result<Vec<String>, String> {
    let doc = load_lopdf_from_slice(raw)?;
    let mut out = Vec::with_capacity(page_count);
    for idx in 0..page_count {
        out.push(doc.extract_text(&[(idx + 1) as u32]).unwrap_or_default());
    }
    Ok(out)
}

fn is_search_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

pub fn search_text_in_pages_with_options(
    texts: &[String],
    query: &str,
    opts: SearchOptions,
) -> SearchResults {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return SearchResults::default();
    }
    let norm_q = if opts.turkish_exact {
        lowercase_turkish_exact(trimmed)
    } else {
        fold_turkish(trimmed)
    };
    let q_chars: Vec<char> = norm_q.chars().collect();
    if q_chars.is_empty() {
        return SearchResults::default();
    }

    let mut hits = Vec::new();
    let mut matching_lines = 0usize;
    let q_len = q_chars.len();

    for (idx, txt) in texts.iter().enumerate() {
        if txt.trim().is_empty() {
            continue;
        }
        for line in txt.lines() {
            let l = line.trim();
            if l.is_empty() {
                continue;
            }
            let norm_l = if opts.turkish_exact {
                lowercase_turkish_exact(l)
            } else {
                fold_turkish(l)
            };
            let line_chars: Vec<char> = norm_l.chars().collect();
            if line_chars.len() < q_len {
                continue;
            }
            let mut match_count = 0usize;
            let mut pos = 0usize;
            while pos + q_len <= line_chars.len() {
                if line_chars[pos..pos + q_len] == q_chars[..] {
                    let word_ok = if opts.whole_word {
                        let left_ok = pos == 0 || !is_search_word_char(line_chars[pos - 1]);
                        let right_ok = pos + q_len == line_chars.len()
                            || !is_search_word_char(line_chars[pos + q_len]);
                        left_ok && right_ok
                    } else {
                        true
                    };
                    if word_ok {
                        match_count += 1;
                        pos += q_len;
                        continue;
                    }
                }
                pos += 1;
            }
            if match_count > 0 {
                matching_lines += 1;
                let snippet: String = l.chars().take(90).collect();
                for occ in 1..=match_count {
                    hits.push(SearchHit {
                        page_index: idx,
                        snippet: snippet.clone(),
                        occurrence_in_line: occ,
                        line_occurrences: match_count,
                        norm_rect: None,
                    });
                }
            }
        }
    }

    let total_occurrences = hits.len();
    SearchResults {
        hits,
        total_occurrences,
        matching_lines,
    }
}

fn normalize_chars_with_map(raw: &[char], turkish_exact: bool) -> (Vec<char>, Vec<usize>) {
    let mut norm = Vec::with_capacity(raw.len());
    let mut map = Vec::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        let ch = raw[i];
        if turkish_exact {
            match ch {
                'İ' => {
                    norm.push('i');
                    map.push(i);
                    if raw.get(i + 1) == Some(&'\u{0307}') {
                        i += 2;
                        continue;
                    }
                }
                'I' => {
                    if raw.get(i + 1) == Some(&'\u{0307}') {
                        norm.push('i');
                        map.push(i);
                        i += 2;
                        continue;
                    } else {
                        norm.push('ı');
                        map.push(i);
                    }
                }
                'ı' => {
                    norm.push('ı');
                    map.push(i);
                }
                'i' => {
                    norm.push('i');
                    map.push(i);
                    if raw.get(i + 1) == Some(&'\u{0307}') {
                        i += 2;
                        continue;
                    }
                }
                'Ş' | 'ş' => {
                    norm.push('ş');
                    map.push(i);
                }
                'Ğ' | 'ğ' => {
                    norm.push('ğ');
                    map.push(i);
                }
                'Ç' | 'ç' => {
                    norm.push('ç');
                    map.push(i);
                }
                'Ö' | 'ö' => {
                    norm.push('ö');
                    map.push(i);
                }
                'Ü' | 'ü' => {
                    norm.push('ü');
                    map.push(i);
                }
                '\u{0307}' => {}
                _ => {
                    for lc in ch.to_lowercase() {
                        if lc != '\u{0307}' {
                            norm.push(lc);
                            map.push(i);
                        }
                    }
                }
            }
        } else {
            match ch {
                'İ' | 'I' | 'ı' => {
                    norm.push('i');
                    map.push(i);
                }
                'Ş' | 'ş' => {
                    norm.push('s');
                    map.push(i);
                }
                'Ğ' | 'ğ' => {
                    norm.push('g');
                    map.push(i);
                }
                'Ç' | 'ç' => {
                    norm.push('c');
                    map.push(i);
                }
                'Ö' | 'ö' => {
                    norm.push('o');
                    map.push(i);
                }
                'Ü' | 'ü' => {
                    norm.push('u');
                    map.push(i);
                }
                '\u{0307}' => {}
                _ => {
                    for lc in ch.to_lowercase() {
                        if lc != '\u{0307}' {
                            norm.push(lc);
                            map.push(i);
                        }
                    }
                }
            }
        }
        i += 1;
    }
    (norm, map)
}

#[inline]
fn estimate_char_width_em(ch: char) -> f32 {
    match ch {
        ' ' | '\t' => 0.28,
        '.' | ',' | ':' | ';' | '!' | '|' | '\'' | '`' | 'i' | 'l' | 'ı' | 'I' | 'İ' | 'j'
        | 't' | 'f' | 'r' => 0.33,
        '(' | ')' | '[' | ']' | '{' | '}' | '/' | '\\' | '-' | '1' => 0.38,
        'm' | 'w' | 'M' | 'W' | '@' | '%' | '&' | '—' => 0.74,
        c if c.is_uppercase() => 0.64,
        c if c.is_ascii_digit() => 0.56,
        _ => 0.52,
    }
}

fn search_text_span_bbox(
    total_mat: [f32; 6],
    font_size: f32,
    x0_local: f32,
    x1_local: f32,
) -> [f32; 4] {
    let fs = font_size.abs().max(1e-3);
    let y0_local = -0.22 * fs;
    let y1_local = 0.88 * fs;
    let corners = [
        mat_apply(total_mat, x0_local, y0_local),
        mat_apply(total_mat, x1_local, y0_local),
        mat_apply(total_mat, x0_local, y1_local),
        mat_apply(total_mat, x1_local, y1_local),
    ];
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for (cx, cy) in corners {
        min_x = min_x.min(cx);
        min_y = min_y.min(cy);
        max_x = max_x.max(cx);
        max_y = max_y.max(cy);
    }
    [min_x, min_y, max_x.max(min_x + 1.0), max_y.max(min_y + 1.0)]
}

fn decode_text_bytes_for_search(bytes: &[u8], font_enc: Option<&lopdf::Encoding<'_>>) -> String {
    if let Some(enc) = font_enc {
        if let Ok(decoded) = Document::decode_text(enc, bytes) {
            return decoded;
        }
    }
    decode_content_text_bytes(bytes)
}

fn decode_text_op_for_search(
    op: &Operation,
    font_enc: Option<&lopdf::Encoding<'_>>,
    font_size: f32,
    horiz_scale: f32,
) -> (Vec<(char, f32, f32)>, f32) {
    let fs = font_size.abs().max(1e-3);
    let hs = horiz_scale.clamp(0.01, 100.0);
    let mut chars_out: Vec<(char, f32, f32)> = Vec::new();
    let mut cursor_x = 0.0_f32;

    let push_str = |s: &str, out: &mut Vec<(char, f32, f32)>, cx: &mut f32| {
        for ch in s.chars() {
            let cw = estimate_char_width_em(ch) * fs * hs;
            out.push((ch, *cx, *cx + cw));
            *cx += cw;
        }
    };

    match op.operator.as_str() {
        "Tj" | "'" => {
            if let Some(bytes) = op.operands.first().and_then(|o| o.as_str().ok()) {
                let txt = decode_text_bytes_for_search(bytes, font_enc);
                push_str(&txt, &mut chars_out, &mut cursor_x);
            }
        }
        "\"" => {
            if let Some(bytes) = op.operands.get(2).and_then(|o| o.as_str().ok()) {
                let txt = decode_text_bytes_for_search(bytes, font_enc);
                push_str(&txt, &mut chars_out, &mut cursor_x);
            }
        }
        "TJ" => {
            if let Some(Object::Array(arr)) = op.operands.first() {
                for item in arr {
                    match item {
                        Object::String(bytes, _) => {
                            let txt = decode_text_bytes_for_search(bytes, font_enc);
                            push_str(&txt, &mut chars_out, &mut cursor_x);
                        }
                        Object::Real(n) => {
                            let n_val = *n as f32;
                            let delta = -(n_val / 1000.0) * fs * hs;
                            if n_val <= -180.0
                                && chars_out
                                    .last()
                                    .map(|(c, _, _)| !c.is_whitespace())
                                    .unwrap_or(false)
                            {
                                chars_out.push((' ', cursor_x, cursor_x + delta));
                            }
                            cursor_x += delta;
                        }
                        Object::Integer(n) => {
                            let n_val = *n as f32;
                            let delta = -(n_val / 1000.0) * fs * hs;
                            if n_val <= -180.0
                                && chars_out
                                    .last()
                                    .map(|(c, _, _)| !c.is_whitespace())
                                    .unwrap_or(false)
                            {
                                chars_out.push((' ', cursor_x, cursor_x + delta));
                            }
                            cursor_x += delta;
                        }
                        _ => {}
                    }
                }
            }
        }
        _ => {}
    }

    (chars_out, cursor_x)
}

fn collect_font_encodings_from_res<'a>(
    doc: &'a Document,
    res_dict: &'a lopdf::Dictionary,
) -> HashMap<Vec<u8>, lopdf::Encoding<'a>> {
    let mut out = HashMap::new();
    let Ok(font_obj) = res_dict.get(b"Font") else {
        return out;
    };
    let Some(font_map) = (match font_obj {
        Object::Dictionary(d) => Some(d),
        Object::Reference(id) => doc.get_object(*id).and_then(Object::as_dict).ok(),
        _ => None,
    }) else {
        return out;
    };
    for (name, fobj) in font_map.iter() {
        let fdict_opt = match fobj {
            Object::Dictionary(d) => Some(d),
            Object::Reference(id) => doc.get_object(*id).and_then(Object::as_dict).ok(),
            _ => None,
        };
        if let Some(fdict) = fdict_opt {
            if let Ok(enc) = fdict.get_font_encoding(doc) {
                out.insert(name.clone(), enc);
            }
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn walk_content_lines_for_search(
    doc: &Document,
    decoded: &Content,
    res_dict: &lopdf::Dictionary,
    font_encodings: &HashMap<Vec<u8>, lopdf::Encoding<'_>>,
    initial_ctm: [f32; 6],
    depth: usize,
    visited_forms: &mut std::collections::HashSet<ObjectId>,
    lines: &mut Vec<(Vec<char>, Vec<[f32; 4]>)>,
) {
    let mut ctm = initial_ctm;
    let mut state_stack: Vec<([f32; 6], f32, f32, f32, Option<Vec<u8>>)> = Vec::new();
    let mut tm: [f32; 6] = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
    let mut tlm: [f32; 6] = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
    let mut font_size: f32 = 12.0;
    let mut leading: f32 = 14.4;
    let mut horiz_scale: f32 = 1.0;
    let mut cur_font: Option<Vec<u8>> = None;

    let mut cur_chars: Vec<char> = Vec::new();
    let mut cur_boxes: Vec<[f32; 4]> = Vec::new();
    let mut last_baseline: Option<(f32, f32, f32, f32, f32)> = None;

    let flush_line = |cc: &mut Vec<char>,
                      cb: &mut Vec<[f32; 4]>,
                      lb: &mut Option<(f32, f32, f32, f32, f32)>,
                      out: &mut Vec<(Vec<char>, Vec<[f32; 4]>)>| {
        if !cc.is_empty() {
            out.push((std::mem::take(cc), std::mem::take(cb)));
        }
        *lb = None;
    };

    for op in &decoded.operations {
        match op.operator.as_str() {
            "q" => {
                state_stack.push((ctm, font_size, leading, horiz_scale, cur_font.clone()));
            }
            "Q" => {
                if let Some((prev_ctm, prev_fs, prev_tl, prev_hs, prev_font)) = state_stack.pop() {
                    ctm = prev_ctm;
                    font_size = prev_fs;
                    leading = prev_tl;
                    horiz_scale = prev_hs;
                    cur_font = prev_font;
                }
            }
            "cm" => {
                if op.operands.len() >= 6 {
                    if let (Some(a), Some(b), Some(c), Some(d), Some(e), Some(f)) = (
                        obj_to_f32(&op.operands[0]),
                        obj_to_f32(&op.operands[1]),
                        obj_to_f32(&op.operands[2]),
                        obj_to_f32(&op.operands[3]),
                        obj_to_f32(&op.operands[4]),
                        obj_to_f32(&op.operands[5]),
                    ) {
                        ctm = mat_mul(ctm, [a, b, c, d, e, f]);
                    }
                }
            }
            "BT" => {
                flush_line(&mut cur_chars, &mut cur_boxes, &mut last_baseline, lines);
                tm = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
                tlm = tm;
            }
            "ET" => {
                flush_line(&mut cur_chars, &mut cur_boxes, &mut last_baseline, lines);
            }
            "Tf" => {
                if let Some(fname) = op.operands.first().and_then(|o| o.as_name().ok()) {
                    cur_font = Some(fname.to_vec());
                }
                if let Some(sz) = op.operands.get(1).and_then(obj_to_f32) {
                    if sz.abs() > 1e-4 {
                        font_size = sz.abs();
                        if leading <= 1e-3 {
                            leading = font_size * 1.2;
                        }
                    }
                }
            }
            "TL" => {
                if let Some(tl) = op.operands.first().and_then(obj_to_f32) {
                    leading = tl;
                }
            }
            "Tz" => {
                if let Some(tz) = op.operands.first().and_then(obj_to_f32) {
                    if tz.abs() > 1e-3 {
                        horiz_scale = (tz.abs() / 100.0).clamp(0.01, 100.0);
                    }
                }
            }
            "Tm" => {
                if op.operands.len() >= 6 {
                    if let (Some(a), Some(b), Some(c), Some(d), Some(e), Some(f)) = (
                        obj_to_f32(&op.operands[0]),
                        obj_to_f32(&op.operands[1]),
                        obj_to_f32(&op.operands[2]),
                        obj_to_f32(&op.operands[3]),
                        obj_to_f32(&op.operands[4]),
                        obj_to_f32(&op.operands[5]),
                    ) {
                        tm = [a, b, c, d, e, f];
                        tlm = tm;
                    }
                }
            }
            "Td" => {
                if op.operands.len() >= 2 {
                    if let (Some(tx), Some(ty)) =
                        (obj_to_f32(&op.operands[0]), obj_to_f32(&op.operands[1]))
                    {
                        if ty.abs() > 0.05 {
                            flush_line(&mut cur_chars, &mut cur_boxes, &mut last_baseline, lines);
                        }
                        tlm = mat_mul(tlm, [1.0, 0.0, 0.0, 1.0, tx, ty]);
                        tm = tlm;
                    }
                }
            }
            "TD" => {
                if op.operands.len() >= 2 {
                    if let (Some(tx), Some(ty)) =
                        (obj_to_f32(&op.operands[0]), obj_to_f32(&op.operands[1]))
                    {
                        if ty.abs() > 0.05 {
                            flush_line(&mut cur_chars, &mut cur_boxes, &mut last_baseline, lines);
                        }
                        leading = -ty;
                        tlm = mat_mul(tlm, [1.0, 0.0, 0.0, 1.0, tx, ty]);
                        tm = tlm;
                    }
                }
            }
            "T*" => {
                flush_line(&mut cur_chars, &mut cur_boxes, &mut last_baseline, lines);
                tlm = mat_mul(tlm, [1.0, 0.0, 0.0, 1.0, 0.0, -leading]);
                tm = tlm;
            }
            "Do" if depth < 8 => {
                if let Some(xname) = op.operands.first().and_then(|o| o.as_name().ok()) {
                    let target_opt = res_dict
                        .get(b"XObject")
                        .ok()
                        .and_then(|o| resolve_dict_from_obj(doc, o))
                        .and_then(|xd| xd.get(xname).ok().and_then(|o| o.as_reference().ok()));
                    if let Some(target_id) = target_opt {
                        if !visited_forms.contains(&target_id) {
                            if let Ok(stream) = doc.get_object(target_id).and_then(Object::as_stream) {
                                let is_form = stream
                                    .dict
                                    .get(b"Subtype")
                                    .ok()
                                    .and_then(|o| deref_obj(doc, o).as_name().ok())
                                    .map(|n| n == b"Form")
                                    .unwrap_or(false);
                                if is_form {
                                    let form_mat = stream
                                        .dict
                                        .get(b"Matrix")
                                        .ok()
                                        .and_then(|o| deref_obj(doc, o).as_array().ok())
                                        .and_then(|a| {
                                            if a.len() >= 6 {
                                                Some([
                                                    obj_to_f32(&a[0])?,
                                                    obj_to_f32(&a[1])?,
                                                    obj_to_f32(&a[2])?,
                                                    obj_to_f32(&a[3])?,
                                                    obj_to_f32(&a[4])?,
                                                    obj_to_f32(&a[5])?,
                                                ])
                                            } else {
                                                None
                                            }
                                        })
                                        .unwrap_or([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
                                    let child_res = stream
                                        .dict
                                        .get(b"Resources")
                                        .ok()
                                        .and_then(|o| resolve_dict_from_obj(doc, o))
                                        .unwrap_or_else(|| res_dict.clone());
                                    if let Ok(child_bytes) = stream
                                        .decompressed_content()
                                        .or_else(|_| Ok::<Vec<u8>, lopdf::Error>(stream.content.clone()))
                                    {
                                        if let Ok(child_decoded) = Content::decode(&child_bytes) {
                                            flush_line(
                                                &mut cur_chars,
                                                &mut cur_boxes,
                                                &mut last_baseline,
                                                lines,
                                            );
                                            let child_fonts =
                                                collect_font_encodings_from_res(doc, &child_res);
                                            let use_fonts = if child_fonts.is_empty() {
                                                font_encodings
                                            } else {
                                                &child_fonts
                                            };
                                            visited_forms.insert(target_id);
                                            walk_content_lines_for_search(
                                                doc,
                                                &child_decoded,
                                                &child_res,
                                                use_fonts,
                                                mat_mul(ctm, form_mat),
                                                depth + 1,
                                                visited_forms,
                                                lines,
                                            );
                                            visited_forms.remove(&target_id);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            "Tj" | "TJ" | "'" | "\"" => {
                let is_newline_op = op.operator == "'" || op.operator == "\"";
                if is_newline_op {
                    flush_line(&mut cur_chars, &mut cur_boxes, &mut last_baseline, lines);
                    tlm = mat_mul(tlm, [1.0, 0.0, 0.0, 1.0, 0.0, -leading]);
                    tm = tlm;
                }
                let total_mat = mat_mul(ctm, tm);
                let font_enc = cur_font.as_ref().and_then(|f| font_encodings.get(f));
                let (op_chars, adv_x) =
                    decode_text_op_for_search(op, font_enc, font_size, horiz_scale);

                if !op_chars.is_empty() {
                    let (orig_x, orig_y) = mat_apply(total_mat, 0.0, 0.0);
                    let (end_x, end_y) = mat_apply(total_mat, adv_x, 0.0);
                    let scale_x = total_mat[0].hypot(total_mat[1]).max(1e-3);
                    let scale_y = total_mat[2].hypot(total_mat[3]).max(1e-3);
                    let eff_fs = (font_size.abs().max(1e-3) * scale_y).max(2.0);
                    let dir_x = total_mat[0] / scale_x;
                    let dir_y = total_mat[1] / scale_x;

                    if let Some((prev_ex, prev_by, prev_dx, prev_dy, prev_efs)) = last_baseline {
                        let same_dir = (dir_x * prev_dx + dir_y * prev_dy) > 0.96;
                        let dx = orig_x - prev_ex;
                        let dy = orig_y - prev_by;
                        let perp = (-dir_y * dx + dir_x * dy).abs();
                        let along = dir_x * dx + dir_y * dy;
                        let tol = prev_efs.max(eff_fs) * 0.45;
                        if !same_dir || perp > tol || along < -tol {
                            flush_line(&mut cur_chars, &mut cur_boxes, &mut last_baseline, lines);
                        } else if along > eff_fs * 0.18
                            && cur_chars
                                .last()
                                .map(|c| !c.is_whitespace())
                                .unwrap_or(false)
                        {
                            let gap_box = [
                                prev_ex.min(orig_x),
                                prev_by.min(orig_y),
                                prev_ex.max(orig_x),
                                prev_by.max(orig_y) + eff_fs * 0.8,
                            ];
                            cur_chars.push(' ');
                            cur_boxes.push(gap_box);
                        }
                    }

                    for (ch, lx0, lx1) in op_chars {
                        let cb = search_text_span_bbox(total_mat, font_size, lx0, lx1);
                        cur_chars.push(ch);
                        cur_boxes.push(cb);
                    }
                    last_baseline = Some((end_x, end_y, dir_x, dir_y, eff_fs));
                }

                tm = mat_mul(tm, [1.0, 0.0, 0.0, 1.0, adv_x, 0.0]);
            }
            _ => {}
        }
    }
    flush_line(&mut cur_chars, &mut cur_boxes, &mut last_baseline, lines);
}

fn extract_page_lines_with_boxes(
    doc: &Document,
    pid: ObjectId,
) -> Option<Vec<(Vec<char>, Vec<[f32; 4]>)>> {
    let content_bytes = doc.get_page_content(pid);
    let Ok(decoded) = Content::decode(&content_bytes) else {
        return None;
    };

    let res_dict = resolve_inherited_attr(doc, pid, b"Resources")
        .and_then(|o| resolve_dict_from_obj(doc, &o))
        .unwrap_or_default();

    let mut font_encodings = collect_font_encodings_from_res(doc, &res_dict);
    if let Ok(fonts) = doc.get_page_fonts(pid) {
        for (name, dict) in fonts {
            if !font_encodings.contains_key(&name) {
                if let Ok(enc) = dict.get_font_encoding(doc) {
                    font_encodings.insert(name, enc);
                }
            }
        }
    }

    let mut lines = Vec::new();
    let mut visited_forms = std::collections::HashSet::new();
    walk_content_lines_for_search(
        doc,
        &decoded,
        &res_dict,
        &font_encodings,
        [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
        0,
        &mut visited_forms,
        &mut lines,
    );
    Some(lines)
}

pub fn search_text_in_bytes_with_options(
    raw: &[u8],
    page_count: usize,
    query: &str,
    opts: SearchOptions,
) -> SearchResults {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return SearchResults::default();
    }
    let Ok(doc) = load_lopdf_from_slice(raw) else {
        return SearchResults::default();
    };
    let norm_q = if opts.turkish_exact {
        lowercase_turkish_exact(trimmed)
    } else {
        fold_turkish(trimmed)
    };
    let q_chars: Vec<char> = norm_q.chars().collect();
    if q_chars.is_empty() {
        return SearchResults::default();
    }
    let q_len = q_chars.len();

    let page_ids = ordered_page_ids(&doc).unwrap_or_default();
    let mut hits: Vec<SearchHit> = Vec::new();
    let mut matching_lines = 0usize;

    for page_idx in 0..page_count {
        let unified_lines = page_ids
            .get(page_idx)
            .and_then(|&pid| extract_page_lines_with_boxes(&doc, pid).map(|ls| (pid, ls)));

        if let Some((pid, lines)) = unified_lines {
            let page_box = get_page_box(&doc, pid);
            let rot = ((get_page_rotation(&doc, pid) % 360) + 360) % 360;
            for (raw_chars, char_boxes) in lines {
                if raw_chars.len() != char_boxes.len() || raw_chars.is_empty() {
                    continue;
                }
                let raw_line: String = raw_chars.iter().collect();
                let trimmed_line = raw_line.trim();
                if trimmed_line.is_empty() {
                    continue;
                }
                let (norm_chars, norm_to_raw) =
                    normalize_chars_with_map(&raw_chars, opts.turkish_exact);
                if norm_chars.len() < q_len {
                    continue;
                }
                let mut line_rects: Vec<Option<[f32; 4]>> = Vec::new();
                let mut pos = 0usize;
                while pos + q_len <= norm_chars.len() {
                    if norm_chars[pos..pos + q_len] == q_chars[..] {
                        let word_ok = if opts.whole_word {
                            let left_ok = pos == 0 || !is_search_word_char(norm_chars[pos - 1]);
                            let right_ok = pos + q_len == norm_chars.len()
                                || !is_search_word_char(norm_chars[pos + q_len]);
                            left_ok && right_ok
                        } else {
                            true
                        };
                        if word_ok {
                            let mut pdf_box = [
                                f32::INFINITY,
                                f32::INFINITY,
                                f32::NEG_INFINITY,
                                f32::NEG_INFINITY,
                            ];
                            for &raw_idx in &norm_to_raw[pos..pos + q_len] {
                                if let Some(&b) = char_boxes.get(raw_idx) {
                                    pdf_box[0] = pdf_box[0].min(b[0]);
                                    pdf_box[1] = pdf_box[1].min(b[1]);
                                    pdf_box[2] = pdf_box[2].max(b[2]);
                                    pdf_box[3] = pdf_box[3].max(b[3]);
                                }
                            }
                            let nr_opt = if pdf_box.iter().all(|v| v.is_finite()) {
                                let nr = pdf_box_to_norm_rect(page_box, rot, pdf_box);
                                if nr.iter().all(|v| v.is_finite())
                                    && (nr[2] - nr[0]) > 1e-4
                                    && (nr[3] - nr[1]) > 1e-4
                                {
                                    Some(nr)
                                } else {
                                    None
                                }
                            } else {
                                None
                            };
                            line_rects.push(nr_opt);
                            pos += q_len;
                            continue;
                        }
                    }
                    pos += 1;
                }
                if !line_rects.is_empty() {
                    matching_lines += 1;
                    let snippet: String = trimmed_line.chars().take(90).collect();
                    let line_occurrences = line_rects.len();
                    for (occ_idx, nr_opt) in line_rects.into_iter().enumerate() {
                        hits.push(SearchHit {
                            page_index: page_idx,
                            snippet: snippet.clone(),
                            occurrence_in_line: occ_idx + 1,
                            line_occurrences,
                            norm_rect: nr_opt,
                        });
                    }
                }
            }
        } else {
            // Content::decode başarısız olduğunda metin çıkarım yedeği (norm_rect: None)
            let txt = doc.extract_text(&[(page_idx + 1) as u32]).unwrap_or_default();
            let fallback = search_text_in_pages_with_options(&[txt], trimmed, opts);
            matching_lines += fallback.matching_lines;
            for mut hit in fallback.hits {
                hit.page_index = page_idx;
                hits.push(hit);
            }
        }
    }

    let total_occurrences = hits.len();
    SearchResults {
        hits,
        total_occurrences,
        matching_lines,
    }
}

pub fn search_text_in_bytes(raw: &[u8], page_count: usize, query: &str) -> Vec<SearchHit> {
    search_text_in_bytes_with_options(raw, page_count, query, SearchOptions::default()).hits
}

pub fn run_windows_ocr_on_bytes(
    data: Arc<Vec<u8>>,
    indices: &[usize],
) -> Result<(Option<Vec<u8>>, usize), String> {
    #[cfg(not(windows))]
    {
        let _ = (data, indices);
        return Err("Yerleşik OCR yalnızca Windows 10/11 üzerinde desteklenir.".to_string());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let mut doc = load_lopdf_from_slice(data.as_slice())?;
        let page_ids = ordered_page_ids(&doc)?;
        let mut renderer = RenderEngine::default();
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
            let (w, h, rgba) = renderer.render_rgba(1, Arc::clone(&data), idx, 1800)?;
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

            let font_res = ensure_helvetica_font(&mut doc, pid)?;
            let pbox = get_page_box(&doc, pid);
            let mut ops = vec![
                Operation::new("q", vec![]),
                Operation::new("BT", vec![]),
                Operation::new("Tr", vec![3.into()]),
                Operation::new("Tf", vec![Object::Name(font_res.into_bytes()), 10.0.into()]),
                Operation::new("TL", vec![12.0.into()]),
                Operation::new("Td", vec![(pbox[0] + 12.0).into(), (pbox[3] - 18.0).into()]),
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
            Ok((Some(bytes), processed))
        } else {
            Ok((None, 0))
        }
    }
}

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

pub fn parse_page_range_ordered(
    input: &str,
    max_pages: usize,
    preserve_order: bool,
    deduplicate: bool,
) -> Result<Vec<usize>, String> {
    if max_pages == 0 {
        return Err("Belgede sayfa yok.".to_string());
    }
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok((0..max_pages).collect());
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
            if start == 0 || end == 0 || start > end || end > max_pages {
                return Err(format!(
                    "Sayfa aralığı 1–{} arasında olmalıdır: '{}'",
                    max_pages, p
                ));
            }
            for n in start..=end {
                out.push(n - 1);
            }
        } else {
            let n: usize = p
                .parse()
                .map_err(|_| format!("Geçersiz sayfa numarası: '{}'", p))?;
            if n == 0 || n > max_pages {
                return Err(format!(
                    "Sayfa numarası 1–{} arasında olmalıdır: {}",
                    max_pages, n
                ));
            }
            out.push(n - 1);
        }
    }
    if out.is_empty() {
        return Err("En az bir geçerli sayfa numarası girin.".to_string());
    }
    if !preserve_order {
        out.sort_unstable();
        if deduplicate {
            out.dedup();
        }
    } else if deduplicate {
        let mut seen = std::collections::HashSet::with_capacity(out.len());
        out.retain(|&p| seen.insert(p));
    }
    Ok(out)
}

pub fn parse_page_range(spec: &str, total: usize) -> Result<Vec<usize>, String> {
    parse_page_range_ordered(spec, total, false, true)
}

/// Türkçe büyük/küçük harf duyarlı ama diakritik koruyan normalizasyon (`İ↔i`, `I↔ı`, `Ş↔ş`, `Ç↔ç`, `Ğ↔ğ`, `Ö↔ö`, `Ü↔ü`).
pub fn lowercase_turkish_exact(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            'İ' => {
                out.push('i');
                if chars.peek() == Some(&'\u{0307}') {
                    chars.next();
                }
            }
            'I' => {
                if chars.peek() == Some(&'\u{0307}') {
                    chars.next();
                    out.push('i');
                } else {
                    out.push('ı');
                }
            }
            'ı' => out.push('ı'),
            'i' => {
                out.push('i');
                if chars.peek() == Some(&'\u{0307}') {
                    chars.next();
                }
            }
            'Ş' | 'ş' => out.push('ş'),
            'Ğ' | 'ğ' => out.push('ğ'),
            'Ç' | 'ç' => out.push('ç'),
            'Ö' | 'ö' => out.push('ö'),
            'Ü' | 'ü' => out.push('ü'),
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

pub fn fold_turkish(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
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

/// ISO 32000-1 Annex D.2 (Table D.2) PDFDocEncoding 256-girişli kodlama tablosu.
/// Tanımsız yuvalar (`0x7F`, `0x9F`, `0xAD`) `None` olarak işaretlenir.
const PDF_DOC_ENCODING: [Option<char>; 256] = {
    let mut t: [Option<char>; 256] = [None; 256];
    // 0x00..=0x17: kontrol karakterleri
    t[0x09] = Some('\t');
    t[0x0A] = Some('\n');
    t[0x0D] = Some('\r');
    // 0x18..=0x1F: PDFDocEncoding diakritik işaretleri
    t[0x18] = Some('\u{02D8}'); // breve
    t[0x19] = Some('\u{02C7}'); // caron
    t[0x1A] = Some('\u{02C6}'); // circumflex
    t[0x1B] = Some('\u{02D9}'); // dotaccent
    t[0x1C] = Some('\u{02DD}'); // hungarumlaut
    t[0x1D] = Some('\u{02DB}'); // ogonek
    t[0x1E] = Some('\u{02DA}'); // ring
    t[0x1F] = Some('\u{02DC}'); // tilde
    // 0x20..=0x7E: ASCII
    let mut i = 0x20usize;
    while i <= 0x7E {
        t[i] = Some(i as u8 as char);
        i += 1;
    }
    // 0x80..=0x9E: PDFDocEncoding özel tipografi & genişletilmiş Latin
    t[0x80] = Some('\u{2022}'); // • bullet
    t[0x81] = Some('\u{2020}'); // † dagger
    t[0x82] = Some('\u{2021}'); // ‡ daggerdbl
    t[0x83] = Some('\u{2026}'); // … ellipsis
    t[0x84] = Some('\u{2014}'); // — emdash
    t[0x85] = Some('\u{2013}'); // – endash
    t[0x86] = Some('\u{0192}'); // ƒ florin
    t[0x87] = Some('\u{2044}'); // ⁄ fraction
    t[0x88] = Some('\u{2039}'); // ‹ guilsinglleft
    t[0x89] = Some('\u{203A}'); // › guilsinglright
    t[0x8A] = Some('\u{2212}'); // − minus
    t[0x8B] = Some('\u{2030}'); // ‰ perthousand
    t[0x8C] = Some('\u{201E}'); // „ quotedblbase
    t[0x8D] = Some('\u{201C}'); // “ quotedblleft
    t[0x8E] = Some('\u{201D}'); // ” quotedblright
    t[0x8F] = Some('\u{2018}'); // ‘ quoteleft
    t[0x90] = Some('\u{2019}'); // ’ quoteright
    t[0x91] = Some('\u{201A}'); // ‚ quotesinglbase
    t[0x92] = Some('\u{2122}'); // ™ trademark
    t[0x93] = Some('\u{FB01}'); // ﬁ fi
    t[0x94] = Some('\u{FB02}'); // ﬂ fl
    t[0x95] = Some('\u{0141}'); // Ł Lslash
    t[0x96] = Some('\u{0152}'); // Œ OE
    t[0x97] = Some('\u{0160}'); // Š Scaron
    t[0x98] = Some('\u{0178}'); // Ÿ Ydieresis
    t[0x99] = Some('\u{017D}'); // Ž Zcaron
    t[0x9A] = Some('\u{0131}'); // ı dotlessi
    t[0x9B] = Some('\u{0142}'); // ł lslash
    t[0x9C] = Some('\u{0153}'); // œ oe
    t[0x9D] = Some('\u{0161}'); // š scaron
    t[0x9E] = Some('\u{017E}'); // ž zcaron
    // 0x9F: unassigned
    // 0xA0: Euro sign in PDFDocEncoding
    t[0xA0] = Some('\u{20AC}'); // € Euro
    // 0xA1..=0xFF: ISO-8859-1 / Latin-1 (0xAD unassigned per ISO 32000-1 Table D.2)
    let mut j = 0xA1usize;
    while j <= 0xFF {
        if j != 0xAD {
            t[j] = Some(j as u8 as char);
        }
        j += 1;
    }
    t
};

/// ISO 32000-1 uyumlu PDF metin dizgesi çözücü (UTF-16BE / UTF-16LE / UTF-8 BOM / çok-baytlı UTF-8 / PDFDocEncoding).
pub fn decode_pdf_text_string(bytes: &[u8]) -> String {
    if bytes.len() >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF {
        let u16s: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&u16s);
    }
    if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xFE {
        let u16s: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&u16s);
    }
    if bytes.len() >= 3 && bytes[0] == 0xEF && bytes[1] == 0xBB && bytes[2] == 0xBF {
        return String::from_utf8_lossy(&bytes[3..]).to_string();
    }
    if bytes.iter().any(|&b| b >= 0x80) {
        if let Ok(utf8_str) = std::str::from_utf8(bytes) {
            let all_safe_utf8 = utf8_str.chars().filter(|&c| !c.is_ascii()).all(|c| {
                let u = c as u32;
                (0x00C0..=0x017F).contains(&u)
                    || (0x2000..=0x206F).contains(&u)
                    || u == 0x20AC
            });
            if all_safe_utf8 {
                return utf8_str.to_string();
            }
        }
    }
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if let Some(ch) = PDF_DOC_ENCODING[b as usize] {
            out.push(ch);
        }
    }
    out
}

fn encode_cp1254_turkish(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            'Ğ' => out.push(0xD0),
            'ğ' => out.push(0xF0),
            'İ' => out.push(0xDD),
            'ı' => out.push(0xFD),
            'Ş' => out.push(0xDE),
            'ş' => out.push(0xFE),
            'Ç' => out.push(0xC7),
            'ç' => out.push(0xE7),
            'Ö' => out.push(0xD6),
            'ö' => out.push(0xF6),
            'Ü' => out.push(0xDC),
            'ü' => out.push(0xFC),
            '€' => out.push(0x80),
            '…' => out.push(0x85),
            '‘' => out.push(0x91),
            '’' => out.push(0x92),
            '“' => out.push(0x93),
            '”' => out.push(0x94),
            '•' => out.push(0x95),
            '–' => out.push(0x96),
            '—' => out.push(0x97),
            '™' => out.push(0x99),
            '\r' | '\n' => {}
            c if (c as u32) <= 0x7F
                || ((c as u32) >= 0xA0
                    && (c as u32) <= 0xFF
                    && !matches!(c as u32, 0xD0 | 0xDD | 0xDE | 0xF0 | 0xFD | 0xFE)) =>
            {
                out.push(c as u8);
            }
            _ => out.push(b'?'),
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
            '…' => out.push(0x85),
            '‘' => out.push(0x91),
            '’' => out.push(0x92),
            '“' => out.push(0x93),
            '”' => out.push(0x94),
            '•' => out.push(0x95),
            '–' => out.push(0x96),
            '—' => out.push(0x97),
            '™' => out.push(0x99),
            c if (c as u32) <= 0x7F || ((c as u32) >= 0xA0 && (c as u32) <= 0xFF) => {
                out.push(c as u8);
            }
            _ => out.push(b'?'),
        }
    }
    out
}

pub(crate) fn load_lopdf_from_slice(raw: &[u8]) -> Result<Document, String> {
    let mut doc = catch_unwind(AssertUnwindSafe(|| Document::load_mem(raw)))
        .map_err(|_| "PDF nesneleri ayrıştırılırken beklenmeyen bir hata yakalandı.".to_string())?
        .map_err(|e| format!("PDF ayrıştırılamadı: {}", e))?;
    if doc.is_encrypted() {
        if doc.decrypt("").is_err() {
            return Err("Bu PDF şifre korumalı olduğu için düzenlenemez.".to_string());
        }
    }
    Ok(doc)
}

pub(crate) fn pdf_page_count_from_slice(raw: &[u8]) -> Result<usize, String> {
    let doc = load_lopdf_from_slice(raw)?;
    Ok(doc.get_pages().len().max(1))
}

fn read_bookmarks_from_doc(doc: &Document, page_ids: &[ObjectId]) -> Vec<PdfBookmarkItem> {
    let page_map: HashMap<ObjectId, usize> = page_ids
        .iter()
        .enumerate()
        .map(|(i, &pid)| (pid, i))
        .collect();
    let Ok(cat_id) = doc.trailer.get(b"Root").and_then(Object::as_reference) else {
        return Vec::new();
    };
    let Ok(cat_dict) = doc.get_object(cat_id).and_then(Object::as_dict) else {
        return Vec::new();
    };
    let Ok(outlines_ref) = cat_dict.get(b"Outlines") else {
        return Vec::new();
    };
    let Some(outlines_dict) = resolve_dict_from_obj(doc, outlines_ref) else {
        return Vec::new();
    };
    let Ok(first_id) = outlines_dict.get(b"First").and_then(Object::as_reference) else {
        return Vec::new();
    };
    let mut visited = std::collections::HashSet::new();
    let mut out = Vec::new();
    walk_bookmarks_node(doc, first_id, 0, &page_map, &mut visited, &mut out);
    out
}

fn clone_page_object_for_extract(
    doc: &mut Document,
    src_pid: ObjectId,
    pages_root: ObjectId,
) -> Result<ObjectId, String> {
    let mut cloned_dict = doc
        .get_object(src_pid)
        .and_then(Object::as_dict)
        .cloned()
        .map_err(|_| "Kaynak sayfa okunamadı.".to_string())?;
    for attr in [b"MediaBox".as_slice(), b"CropBox", b"Resources", b"Rotate"] {
        if !cloned_dict.has(attr) {
            if let Some(val) = resolve_inherited_attr(doc, src_pid, attr) {
                cloned_dict.set(attr.to_vec(), val);
            }
        }
    }
    let content_bytes = doc.get_page_content(src_pid);
    let mut content_stream = Stream::new(dictionary! {}, content_bytes);
    let _ = content_stream.compress();
    let new_content_id = doc.add_object(content_stream);
    cloned_dict.set("Contents", Object::Reference(new_content_id));
    cloned_dict.set("Parent", Object::Reference(pages_root));
    cloned_dict.remove(b"Annots");
    Ok(doc.add_object(Object::Dictionary(cloned_dict)))
}

fn extract_from_loaded_doc_with_options(
    doc: &mut Document,
    indices: &[usize],
    copy_bookmarks: bool,
) -> Result<Vec<u8>, String> {
    let page_ids = ordered_page_ids(doc)?;
    let valid_indices: Vec<usize> = indices
        .iter()
        .copied()
        .filter(|&i| i < page_ids.len())
        .collect();
    if valid_indices.is_empty() {
        return Err("Çıkarılacak en az bir geçerli sayfa seçin.".to_string());
    }

    // Sayfa ağacı değiştirilmeden önce ilgili yer imlerini topla ve yeni sayfa indekslerine eşle
    let remapped_bookmarks: Vec<PdfBookmarkItem> = if copy_bookmarks {
        let existing = read_bookmarks_from_doc(doc, &page_ids);
        let mut orig_to_new: HashMap<usize, usize> = HashMap::new();
        for (new_idx, &orig_idx) in valid_indices.iter().enumerate() {
            orig_to_new.entry(orig_idx).or_insert(new_idx);
        }
        existing
            .into_iter()
            .filter_map(|bm| {
                orig_to_new
                    .get(&bm.page_index)
                    .map(|&new_pg| PdfBookmarkItem {
                        title: bm.title,
                        page_index: new_pg,
                        level: bm.level,
                    })
            })
            .collect()
    } else {
        Vec::new()
    };

    let pages_root = get_pages_root_id(doc)?;
    // Önce kullanılan orijinal sayfalarda miras alınan öznitelikleri somutlaştır
    let unique_orig_pids: Vec<ObjectId> = {
        let mut seen = std::collections::HashSet::new();
        valid_indices
            .iter()
            .map(|&i| page_ids[i])
            .filter(|pid| seen.insert(*pid))
            .collect()
    };
    materialize_inherited_page_attrs(doc, &unique_orig_pids);

    // Kullanıcının tam sırasını koru; tekrarlanan sayfa indekslerini bağımsız sayfa nesnesine klonla
    let mut used_pids = std::collections::HashSet::with_capacity(valid_indices.len());
    let mut selected: Vec<ObjectId> = Vec::with_capacity(valid_indices.len());
    for &orig_idx in &valid_indices {
        let src_pid = page_ids[orig_idx];
        if used_pids.insert(src_pid) {
            selected.push(src_pid);
        } else {
            let cloned_pid = clone_page_object_for_extract(doc, src_pid, pages_root)?;
            selected.push(cloned_pid);
        }
    }

    rebuild_flat_page_tree(doc, pages_root, &selected)?;
    // Çıkarılan belgede eski tüm sayfalara referans tutan katalog ağaçlarını temizle ki `prune_objects`
    // kullanılmayan 200+ MB görselleri gerçekten atabilsin!
    if let Ok(root_id) = doc.trailer.get(b"Root").and_then(Object::as_reference) {
        if let Ok(cat) = doc.get_object_mut(root_id).and_then(Object::as_dict_mut) {
            for key in [
                b"Outlines".as_slice(),
                b"StructTreeRoot",
                b"Dests",
                b"Names",
                b"PageLabels",
                b"AcroForm",
            ] {
                cat.remove(key);
            }
        }
    }
    doc.prune_objects();

    if copy_bookmarks && !remapped_bookmarks.is_empty() {
        write_bookmarks_into_doc(doc, &remapped_bookmarks)?;
    }
    save_doc_to_bytes(doc)
}

fn extract_from_loaded_doc(doc: &mut Document, indices: &[usize]) -> Result<Vec<u8>, String> {
    extract_from_loaded_doc_with_options(doc, indices, false)
}

/// Seçilen sayfa indekslerini (sıra ve tekrarları koruyarak, isteğe bağlı yer imleriyle) bağımsız PDF baytları olarak çıkarır.
pub fn extract_pages_from_slice_with_options(
    raw: &[u8],
    indices: &[usize],
    copy_bookmarks: bool,
) -> Result<Vec<u8>, String> {
    let mut doc = load_lopdf_from_slice(raw)?;
    extract_from_loaded_doc_with_options(&mut doc, indices, copy_bookmarks)
}

/// Kaynak PDF'ten belirtilen sayfa indekslerini tam sırada (ve isteğe bağlı ilgili yer imleriyle) hedef PDF'e çıkarır.
#[allow(dead_code)]
pub fn extract_pages_with_options(
    src: &Path,
    dst: &Path,
    pages: &[usize],
    copy_bookmarks: bool,
) -> Result<usize, String> {
    let raw = std::fs::read(src)
        .map_err(|e| format!("PDF okunamadı ({}): {}", src.display(), e))?;
    let out = extract_pages_from_slice_with_options(&raw, pages, copy_bookmarks)?;
    write_bytes_atomic(dst, &out)?;
    Ok(pages.len())
}

/// Seçilen sayfa indekslerini bağımsız PDF baytları olarak çıkarır (arka plan işçisi için).
#[allow(dead_code)]
pub fn extract_pages_from_slice(raw: &[u8], indices: &[usize]) -> Result<Vec<u8>, String> {
    extract_pages_from_slice_with_options(raw, indices, false)
}

/// PDF belgesini seçilen 1-tabanlı sayfadan itibaren (`1..split_from-1` ve `split_from..N`)
/// ZIP OLMADAN iki ayrı PDF dosyasına bellek-güvenli (sırayla + budayarak + önce sahneleyerek) böler!
pub fn split_pdf_at_page_to_files(
    raw: &[u8],
    split_from_page_1based: usize,
    out_part1: &Path,
    out_part2: &Path,
) -> Result<(usize, usize), String> {
    let same_path = if cfg!(windows) {
        out_part1
            .to_string_lossy()
            .replace('/', "\\")
            .eq_ignore_ascii_case(&out_part2.to_string_lossy().replace('/', "\\"))
    } else {
        out_part1 == out_part2
    };
    if same_path {
        return Err("1. ve 2. bölüm dosya yolları aynı olamaz.".to_string());
    }
    let (tmp1, p1_count, total) = {
        let mut doc1 = load_lopdf_from_slice(raw)?;
        let total = ordered_page_ids(&doc1)?.len();
        if total < 2 {
            return Err("Bölmek için belgede en az 2 sayfa olmalıdır.".to_string());
        }
        if split_from_page_1based < 2 || split_from_page_1based > total {
            return Err(format!(
                "Bölme sayfası 2 ile {} arasında olmalıdır.",
                total
            ));
        }
        let part1_indices: Vec<usize> = (0..(split_from_page_1based - 1)).collect();
        let bytes1 = extract_from_loaded_doc(&mut doc1, &part1_indices)?;
        let staged1 = stage_bytes_to_temp(out_part1, &bytes1)?;
        (staged1, part1_indices.len(), total)
    };

    let stage2_res: Result<(PathBuf, usize), String> = (|| {
        let mut doc2 = load_lopdf_from_slice(raw)?;
        let part2_indices: Vec<usize> = ((split_from_page_1based - 1)..total).collect();
        let bytes2 = extract_from_loaded_doc(&mut doc2, &part2_indices)?;
        let staged2 = stage_bytes_to_temp(out_part2, &bytes2)?;
        Ok((staged2, part2_indices.len()))
    })();

    let (tmp2, p2_count) = match stage2_res {
        Ok(v) => v,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp1);
            return Err(e);
        }
    };

    if let Err(e) = commit_staged_file(&tmp1, out_part1) {
        let _ = std::fs::remove_file(&tmp1);
        let _ = std::fs::remove_file(&tmp2);
        return Err(e);
    }
    if let Err(e) = commit_staged_file(&tmp2, out_part2) {
        let _ = std::fs::remove_file(&tmp2);
        return Err(e);
    }
    Ok((p1_count, p2_count))
}

fn save_doc_to_bytes(doc: &mut Document) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    doc.save_to(&mut out)
        .map_err(|e| format!("PDF kaydedilemedi: {}", e))?;
    Ok(out)
}

fn stage_bytes_to_temp(path: &Path, bytes: &[u8]) -> Result<PathBuf, String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("Hedef klasör oluşturulamadı ({}): {}", parent.display(), e))?;
        }
    }
    let seq = PDF_ATOMIC_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("output.pdf");
    let tmp = path.with_file_name(format!("{}.tmp.{}.{}", fname, std::process::id(), seq));
    let write_res: Result<(), String> = (|| {
        let mut f = std::fs::File::create(&tmp)
            .map_err(|e| format!("Geçici dosya oluşturulamadı: {}", e))?;
        f.write_all(bytes)
            .map_err(|e| format!("Geçici dosya yazılamadı: {}", e))?;
        f.sync_all()
            .map_err(|e| format!("Geçici dosya diske eşitlenemedi: {}", e))?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(tmp)
}

fn commit_staged_file(tmp: &Path, path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
        const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
        const ERROR_ACCESS_DENIED: u32 = 5;
        const ERROR_SHARING_VIOLATION: u32 = 32;
        #[link(name = "kernel32")]
        extern "system" {
            fn MoveFileExW(src: *const u16, dst: *const u16, flags: u32) -> i32;
            fn GetLastError() -> u32;
        }
        let to_w = |p: &Path| {
            OsStr::new(p)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect::<Vec<u16>>()
        };
        let src_w = to_w(tmp);
        let dst_w = to_w(path);
        for attempt in 0..4u32 {
            let ok = unsafe {
                MoveFileExW(
                    src_w.as_ptr(),
                    dst_w.as_ptr(),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                )
            };
            if ok != 0 {
                return Ok(());
            }
            let err = unsafe { GetLastError() };
            if attempt < 3 && (err == ERROR_SHARING_VIOLATION || err == ERROR_ACCESS_DENIED) {
                std::thread::sleep(std::time::Duration::from_millis(20 * (attempt as u64 + 1)));
                continue;
            }
            break;
        }
        let _ = std::fs::remove_file(tmp);
        Err(format!(
            "PDF kaydedilemedi (dosya başka bir programda açık olabilir): {}",
            path.display()
        ))
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(tmp, path).map_err(|e| {
            let _ = std::fs::remove_file(tmp);
            format!("PDF kaydedilemedi: {}", e)
        })
    }
}

pub fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = stage_bytes_to_temp(path, bytes)?;
    commit_staged_file(&tmp, path)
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

/// Düzleştirmeden önce ara `/Pages` düğümlerindeki miras alınan tüm öznitelikleri (`MediaBox`,
/// `CropBox`, `Resources`, `Rotate`) sayfa sözlüğüne kopyalar — böylece hiçbir sayfa boş kalmaz!
fn materialize_inherited_page_attrs(doc: &mut Document, page_ids: &[ObjectId]) {
    let mut resolved: Vec<(ObjectId, Vec<(&'static [u8], Object)>)> = Vec::with_capacity(page_ids.len());
    for &pid in page_ids {
        let mut attrs = Vec::new();
        for key in [
            b"MediaBox".as_slice(),
            b"CropBox".as_slice(),
            b"Resources".as_slice(),
            b"Rotate".as_slice(),
        ] {
            let has_own = doc
                .get_object(pid)
                .and_then(Object::as_dict)
                .map(|d| d.has(key))
                .unwrap_or(false);
            if !has_own {
                if let Some(val) = resolve_inherited_attr(doc, pid, key) {
                    attrs.push((key, val));
                }
            }
        }
        if !attrs.is_empty() {
            resolved.push((pid, attrs));
        }
    }
    for (pid, attrs) in resolved {
        if let Ok(d) = doc.get_object_mut(pid).and_then(Object::as_dict_mut) {
            for (k, v) in attrs {
                d.set(k.to_vec(), v);
            }
        }
    }
}

fn rebuild_flat_page_tree(
    doc: &mut Document,
    pages_root: ObjectId,
    ordered_pages: &[ObjectId],
) -> Result<(), String> {
    materialize_inherited_page_attrs(doc, ordered_pages);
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

fn extract_acroform_parts(doc: &Document) -> (Vec<Object>, Option<lopdf::Dictionary>, bool) {
    let Ok(root_id) = doc.trailer.get(b"Root").and_then(Object::as_reference) else {
        return (Vec::new(), None, false);
    };
    let Ok(cat) = doc.get_object(root_id).and_then(Object::as_dict) else {
        return (Vec::new(), None, false);
    };
    let Ok(af_obj) = cat.get(b"AcroForm") else {
        return (Vec::new(), None, false);
    };
    let Some(af_dict) = resolve_dict_from_obj(doc, af_obj) else {
        return (Vec::new(), None, false);
    };
    let fields = af_dict
        .get(b"Fields")
        .ok()
        .and_then(|o| deref_obj(doc, o).as_array().ok())
        .cloned()
        .unwrap_or_default();
    let dr = af_dict
        .get(b"DR")
        .ok()
        .and_then(|o| resolve_dict_from_obj(doc, o));
    let need_ap = af_dict
        .get(b"NeedAppearances")
        .ok()
        .and_then(|o| deref_obj(doc, o).as_bool().ok())
        .unwrap_or(false);
    (fields, dr, need_ap)
}

fn merge_dr_dicts(base: &mut Document, target_dr: &mut lopdf::Dictionary, other_dr: lopdf::Dictionary) {
    for (res_key, res_val) in other_dr.iter() {
        let other_sub = resolve_dict_from_obj(base, res_val);
        if let Some(other_sub_dict) = other_sub {
            if let Ok(existing_val) = target_dr.get(res_key).cloned() {
                match existing_val {
                    Object::Reference(sub_id) => {
                        if let Ok(base_sub) = base.get_object_mut(sub_id).and_then(Object::as_dict_mut) {
                            for (k, v) in other_sub_dict.iter() {
                                if !base_sub.has(k) {
                                    base_sub.set(k.clone(), v.clone());
                                }
                            }
                        }
                    }
                    Object::Dictionary(mut base_sub) => {
                        for (k, v) in other_sub_dict.iter() {
                            if !base_sub.has(k) {
                                base_sub.set(k.clone(), v.clone());
                            }
                        }
                        target_dr.set(res_key.clone(), Object::Dictionary(base_sub));
                    }
                    _ => {
                        target_dr.set(res_key.clone(), res_val.clone());
                    }
                }
            } else {
                target_dr.set(res_key.clone(), res_val.clone());
            }
        } else if !target_dr.has(res_key) {
            target_dr.set(res_key.clone(), res_val.clone());
        }
    }
}

fn merge_acroform_into_base(
    base: &mut Document,
    other_fields: Vec<Object>,
    other_dr: Option<lopdf::Dictionary>,
    other_need_ap: bool,
) {
    if other_fields.is_empty() && other_dr.is_none() {
        return;
    }
    let Ok(base_cat_id) = base.trailer.get(b"Root").and_then(Object::as_reference) else {
        return;
    };
    let existing_af = base
        .get_object(base_cat_id)
        .and_then(Object::as_dict)
        .ok()
        .and_then(|c| c.get(b"AcroForm").ok().cloned());

    match existing_af {
        Some(Object::Reference(af_id)) => {
            let fields_ref = base
                .get_object(af_id)
                .and_then(Object::as_dict)
                .ok()
                .and_then(|d| d.get(b"Fields").and_then(Object::as_reference).ok());
            if let Some(f_id) = fields_ref {
                if let Ok(Object::Array(ref mut arr)) = base.get_object_mut(f_id) {
                    arr.extend(other_fields);
                }
            } else if let Ok(af_dict) = base.get_object_mut(af_id).and_then(Object::as_dict_mut) {
                if let Ok(Object::Array(ref mut arr)) = af_dict.get_mut(b"Fields") {
                    arr.extend(other_fields);
                } else {
                    af_dict.set("Fields", Object::Array(other_fields));
                }
            }
            if let Some(odr) = other_dr {
                let dr_ref = base
                    .get_object(af_id)
                    .and_then(Object::as_dict)
                    .ok()
                    .and_then(|d| d.get(b"DR").and_then(Object::as_reference).ok());
                if let Some(dr_id) = dr_ref {
                    if let Some(mut cloned_dr) = base
                        .get_object(dr_id)
                        .and_then(Object::as_dict)
                        .ok()
                        .cloned()
                    {
                        merge_dr_dicts(base, &mut cloned_dr, odr);
                        base.objects.insert(dr_id, Object::Dictionary(cloned_dr));
                    }
                } else if let Some(mut cloned_af) = base
                    .get_object(af_id)
                    .and_then(Object::as_dict)
                    .ok()
                    .cloned()
                {
                    let mut target_dr = cloned_af
                        .get(b"DR")
                        .ok()
                        .and_then(|o| o.as_dict().ok())
                        .cloned()
                        .unwrap_or_default();
                    merge_dr_dicts(base, &mut target_dr, odr);
                    cloned_af.set("DR", Object::Dictionary(target_dr));
                    base.objects.insert(af_id, Object::Dictionary(cloned_af));
                }
            }
            if other_need_ap {
                if let Ok(af_dict) = base.get_object_mut(af_id).and_then(Object::as_dict_mut) {
                    af_dict.set("NeedAppearances", Object::Boolean(true));
                }
            }
        }
        Some(Object::Dictionary(mut af_dict)) => {
            if let Ok(Object::Reference(f_id)) = af_dict.get(b"Fields").cloned() {
                if let Ok(Object::Array(ref mut arr)) = base.get_object_mut(f_id) {
                    arr.extend(other_fields);
                }
            } else if let Ok(Object::Array(ref mut arr)) = af_dict.get_mut(b"Fields") {
                arr.extend(other_fields);
            } else {
                af_dict.set("Fields", Object::Array(other_fields));
            }
            if let Some(odr) = other_dr {
                let mut target_dr = af_dict
                    .get(b"DR")
                    .ok()
                    .and_then(|o| resolve_dict_from_obj(base, o))
                    .unwrap_or_default();
                merge_dr_dicts(base, &mut target_dr, odr);
                af_dict.set("DR", Object::Dictionary(target_dr));
            }
            if other_need_ap {
                af_dict.set("NeedAppearances", Object::Boolean(true));
            }
            if let Ok(cat) = base.get_object_mut(base_cat_id).and_then(Object::as_dict_mut) {
                cat.set("AcroForm", Object::Dictionary(af_dict));
            }
        }
        _ => {
            let mut new_af = dictionary! {
                "Fields" => Object::Array(other_fields),
            };
            if let Some(odr) = other_dr {
                new_af.set("DR", Object::Dictionary(odr));
            }
            if other_need_ap {
                new_af.set("NeedAppearances", Object::Boolean(true));
            }
            let new_af_id = base.add_object(new_af);
            if let Ok(cat) = base.get_object_mut(base_cat_id).and_then(Object::as_dict_mut) {
                cat.set("AcroForm", Object::Reference(new_af_id));
            }
        }
    }
}

fn merge_document_pages(
    base: &mut Document,
    mut other: Document,
    insert_after: Option<usize>,
) -> Result<usize, String> {
    let base_pages = ordered_page_ids(base)?;
    let base_root = get_pages_root_id(base)?;
    let mut base_bookmarks = read_bookmarks_from_doc(base, &base_pages);

    let true_max_id = base
        .objects
        .keys()
        .map(|id| id.0)
        .max()
        .unwrap_or(0)
        .max(base.max_id);
    other.renumber_objects_with(true_max_id + 1);
    let other_pages = ordered_page_ids(&other)?;
    materialize_inherited_page_attrs(&mut other, &other_pages);
    let added = other_pages.len();

    let mut other_bookmarks = read_bookmarks_from_doc(&other, &other_pages);
    let (other_af_fields, other_af_dr, other_af_need_ap) = extract_acroform_parts(&other);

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

    let mut combined = base_pages;
    let pos = match insert_after {
        Some(idx) => (idx + 1).min(combined.len()),
        None => combined.len(),
    };
    for (offset, pid) in other_pages.into_iter().enumerate() {
        combined.insert(pos + offset, pid);
    }
    rebuild_flat_page_tree(base, base_root, &combined)?;

    merge_acroform_into_base(base, other_af_fields, other_af_dr, other_af_need_ap);

    if !base_bookmarks.is_empty() || !other_bookmarks.is_empty() {
        for bm in &mut base_bookmarks {
            if bm.page_index >= pos {
                bm.page_index += added;
            }
        }
        for bm in &mut other_bookmarks {
            bm.page_index += pos;
        }
        base_bookmarks.extend(other_bookmarks);
        write_bookmarks_into_doc(base, &base_bookmarks)?;
    }

    base.prune_objects();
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

fn deref_obj<'a>(doc: &'a Document, obj: &'a Object) -> &'a Object {
    match obj {
        Object::Reference(id) => doc.get_object(*id).unwrap_or(obj),
        _ => obj,
    }
}

fn get_page_rotation(doc: &Document, pid: ObjectId) -> i32 {
    resolve_inherited_attr(doc, pid, b"Rotate")
        .and_then(|o| deref_obj(doc, &o).as_i64().ok())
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
    let (a, b, c, d) = (to_f(&arr[0])?, to_f(&arr[1])?, to_f(&arr[2])?, to_f(&arr[3])?);
    Some([a.min(c), b.min(d), a.max(c), b.max(d)])
}

fn parse_rect_array_doc(doc: &Document, obj: &Object) -> Option<[f32; 4]> {
    let arr = deref_obj(doc, obj).as_array().ok()?;
    if arr.len() < 4 {
        return None;
    }
    let to_f = |o: &Object| match deref_obj(doc, o) {
        Object::Real(f) => Some(*f as f32),
        Object::Integer(i) => Some(*i as f32),
        _ => None,
    };
    let (a, b, c, d) = (to_f(&arr[0])?, to_f(&arr[1])?, to_f(&arr[2])?, to_f(&arr[3])?);
    Some([a.min(c), b.min(d), a.max(c), b.max(d)])
}

fn get_page_box(doc: &Document, pid: ObjectId) -> [f32; 4] {
    for key in [b"CropBox".as_slice(), b"MediaBox".as_slice()] {
        if let Some(obj) = resolve_inherited_attr(doc, pid, key) {
            if let Some(r) = parse_rect_array_doc(doc, &obj) {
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

fn upright_text_matrix(pdf_box: [f32; 4], sz: f32, rot: i32) -> (f32, f32, f32, f32, f32, f32) {
    match rot {
        90 => (pdf_box[0] + sz, pdf_box[1] + 2.0, 0.0, 1.0, -1.0, 0.0),
        180 => (pdf_box[2] - 2.0, pdf_box[1] + sz, -1.0, 0.0, 0.0, -1.0),
        270 => (pdf_box[2] - sz, pdf_box[3] - 2.0, 0.0, -1.0, 1.0, 0.0),
        _ => (pdf_box[0] + 2.0, (pdf_box[3] - sz).max(pdf_box[1] + 2.0), 1.0, 0.0, 0.0, 1.0),
    }
}

fn upright_image_matrix(pdf_box: [f32; 4], w: f32, h: f32, rot: i32) -> [f32; 6] {
    match rot {
        90 => [0.0, h, -w, 0.0, pdf_box[2], pdf_box[1]],
        180 => [-w, 0.0, 0.0, -h, pdf_box[2], pdf_box[3]],
        270 => [0.0, -h, w, 0.0, pdf_box[0], pdf_box[3]],
        _ => [w, 0.0, 0.0, h, pdf_box[0], pdf_box[1]],
    }
}

/// PDF Standard-14 uyumlu yazı tipi seçenekleri (tüm PDF okuyucularda %100 uyumlu + canlı önizlemeli).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum PdfFontChoice {
    #[default]
    Helvetica,
    HelveticaBold,
    TimesRoman,
    TimesBold,
    Courier,
    CourierBold,
}

impl PdfFontChoice {
    pub const ALL: &'static [PdfFontChoice] = &[
        PdfFontChoice::Helvetica,
        PdfFontChoice::HelveticaBold,
        PdfFontChoice::TimesRoman,
        PdfFontChoice::TimesBold,
        PdfFontChoice::Courier,
        PdfFontChoice::CourierBold,
    ];

    pub fn pdf_base_font(self) -> &'static str {
        match self {
            Self::Helvetica => "Helvetica",
            Self::HelveticaBold => "Helvetica-Bold",
            Self::TimesRoman => "Times-Roman",
            Self::TimesBold => "Times-Bold",
            Self::Courier => "Courier",
            Self::CourierBold => "Courier-Bold",
        }
    }

    pub fn label_tr(self) -> &'static str {
        match self {
            Self::Helvetica => "Helvetica (Modern Sans)",
            Self::HelveticaBold => "Helvetica Kalın",
            Self::TimesRoman => "Times Roman (Klasik Serif)",
            Self::TimesBold => "Times Roman Kalın",
            Self::Courier => "Courier (Sabit Genişlik)",
            Self::CourierBold => "Courier Kalın",
        }
    }

    pub fn preview_font(self, size: f32) -> egui::FontId {
        let fam = match self {
            Self::Helvetica => "pdf_sans",
            Self::HelveticaBold => "pdf_sans_b",
            Self::TimesRoman => "pdf_serif",
            Self::TimesBold => "pdf_serif_b",
            Self::Courier => "pdf_mono",
            Self::CourierBold => "pdf_mono_b",
        };
        egui::FontId::new(size.round().clamp(8.0, 48.0), egui::FontFamily::Name(fam.into()))
    }
}

fn build_turkish_helvetica_font(doc: &mut Document) -> ObjectId {
    let enc_id = doc.add_object(dictionary! {
        "Type" => "Encoding",
        "BaseEncoding" => "WinAnsiEncoding",
        "Differences" => vec![
            Object::Integer(0xD0),
            Object::Name(b"Gbreve".to_vec()),
            Object::Integer(0xDD),
            Object::Name(b"Idotaccent".to_vec()),
            Object::Name(b"Scedilla".to_vec()),
            Object::Integer(0xF0),
            Object::Name(b"gbreve".to_vec()),
            Object::Integer(0xFD),
            Object::Name(b"dotlessi".to_vec()),
            Object::Name(b"scedilla".to_vec()),
        ],
    });
    doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
        "Encoding" => Object::Reference(enc_id),
    })
}

fn ensure_turkish_helvetica_font(doc: &mut Document, pid: ObjectId) -> Result<String, String> {
    let font_id = build_turkish_helvetica_font(doc);
    let name = format!("AnvilTF{}", font_id.0);
    register_page_resource(doc, pid, b"Font", name.as_bytes(), Object::Reference(font_id))?;
    Ok(name)
}

fn ensure_helvetica_font(doc: &mut Document, pid: ObjectId) -> Result<String, String> {
    ensure_pdf_font(doc, pid, "Helvetica")
}

fn ensure_pdf_font(doc: &mut Document, pid: ObjectId, base_font: &str) -> Result<String, String> {
    let font_id = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => base_font,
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
    // Miras alınan `/Resources` dahil mevcut tüm kaynakları koru!
    let mut res_dict = resolve_inherited_attr(doc, pid, b"Resources")
        .and_then(|r| match r {
            Object::Dictionary(d) => Some(d),
            Object::Reference(id) => doc.get_object(id).and_then(Object::as_dict).cloned().ok(),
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

    // Dolaylı `/Contents` dizisi (Reference -> Array) durumunu da güvenle düzleştir
    let existing = doc
        .get_object(pid)
        .and_then(Object::as_dict)
        .ok()
        .and_then(|d| d.get(b"Contents").ok())
        .cloned();

    let mut flat_refs: Vec<Object> = match existing {
        Some(Object::Reference(r)) => match doc.get_object(r) {
            Ok(Object::Array(a)) => a.clone(),
            _ => vec![Object::Reference(r)],
        },
        Some(Object::Array(a)) => a,
        _ => Vec::new(),
    };

    // Acrobat'ın 28 seviye `q/Q` limitine takılmadan güvenli ekleme:
    // yalnızca mevcut içerik zaten `q...Q` ile sarılı değilse 1 kez sar
    let already_wrapped = flat_refs.len() >= 2
        && flat_refs
            .first()
            .and_then(|o| o.as_reference().ok())
            .and_then(|id| doc.get_object(id).ok())
            .and_then(|o| o.as_stream().ok())
            .map(|s| s.content == b"q\n")
            .unwrap_or(false);

    if flat_refs.is_empty() {
        flat_refs.push(Object::Reference(new_stream_id));
    } else if already_wrapped {
        flat_refs.push(Object::Reference(new_stream_id));
    } else {
        let wrap_q = doc.add_object(Stream::new(dictionary! {}, b"q\n".to_vec()));
        let wrap_end = doc.add_object(Stream::new(dictionary! {}, b"\nQ\n".to_vec()));
        flat_refs.insert(0, Object::Reference(wrap_q));
        flat_refs.push(Object::Reference(wrap_end));
        flat_refs.push(Object::Reference(new_stream_id));
    }

    let page_dict = doc
        .get_object_mut(pid)
        .and_then(Object::as_dict_mut)
        .map_err(|_| "Sayfa içeriği güncellenemedi.".to_string())?;
    page_dict.set("Contents", Object::Array(flat_refs));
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
    let bx0 = box_rect[0].min(box_rect[2]);
    let by0 = box_rect[1].min(box_rect[3]);
    let bx1 = box_rect[0].max(box_rect[2]);
    let by1 = box_rect[1].max(box_rect[3]);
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
            .map(|r| r[0] < bx1 && r[2] > bx0 && r[1] < by1 && r[3] > by0)
            .unwrap_or(false);
        if !intersects {
            kept.push(item);
        }
    }
    if let Ok(d) = doc.get_object_mut(pid).and_then(Object::as_dict_mut) {
        d.set("Annots", Object::Array(kept));
    }
}

// ---------------------------------------------------------------------------
// Gerçek PDF Gömülü Görsel Algılama, Silme, Taşıma/Döndürme/Ayna ve Değiştirme
// ---------------------------------------------------------------------------

#[inline]
fn mat_mul(m1: [f32; 6], m2: [f32; 6]) -> [f32; 6] {
    [
        m1[0] * m2[0] + m1[2] * m2[1],
        m1[1] * m2[0] + m1[3] * m2[1],
        m1[0] * m2[2] + m1[2] * m2[3],
        m1[1] * m2[2] + m1[3] * m2[3],
        m1[0] * m2[4] + m1[2] * m2[5] + m1[4],
        m1[1] * m2[4] + m1[3] * m2[5] + m1[5],
    ]
}

#[inline]
fn mat_apply(m: [f32; 6], x: f32, y: f32) -> (f32, f32) {
    (m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5])
}

fn composed_image_matrix(
    pdf_box: [f32; 4],
    w: f32,
    h: f32,
    page_rot: i32,
    extra_rot_cw: i32,
    flip_h: bool,
    flip_v: bool,
) -> [f32; 6] {
    let base = upright_image_matrix(pdf_box, w, h, page_rot);
    let mut local = [1.0_f32, 0.0, 0.0, 1.0, 0.0, 0.0];
    if flip_h {
        local = mat_mul([-1.0, 0.0, 0.0, 1.0, 1.0, 0.0], local);
    }
    if flip_v {
        local = mat_mul([1.0, 0.0, 0.0, -1.0, 0.0, 1.0], local);
    }
    let rot_norm = ((extra_rot_cw % 360) + 360) % 360;
    let m_rot = match rot_norm {
        90 => [0.0, -1.0, 1.0, 0.0, 0.0, 1.0],
        180 => [-1.0, 0.0, 0.0, -1.0, 1.0, 1.0],
        270 => [0.0, 1.0, -1.0, 0.0, 1.0, 0.0],
        _ => [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
    };
    let combined_local = mat_mul(m_rot, local);
    mat_mul(base, combined_local)
}

fn pdf_box_to_norm_rect(page_box: [f32; 4], rot: i32, img_box: [f32; 4]) -> [f32; 4] {
    let pw = (page_box[2] - page_box[0]).max(1.0);
    let ph = (page_box[3] - page_box[1]).max(1.0);
    let pts = [
        (img_box[0], img_box[1]),
        (img_box[2], img_box[1]),
        (img_box[0], img_box[3]),
        (img_box[2], img_box[3]),
    ];
    let mut nx0 = 1.0_f32;
    let mut ny0 = 1.0_f32;
    let mut nx1 = 0.0_f32;
    let mut ny1 = 0.0_f32;
    for (px, py) in pts {
        let (nx, ny) = match rot {
            90 => ((py - page_box[1]) / ph, (px - page_box[0]) / pw),
            180 => ((page_box[2] - px) / pw, (py - page_box[1]) / ph),
            270 => ((page_box[3] - py) / ph, (page_box[2] - px) / pw),
            _ => ((px - page_box[0]) / pw, (page_box[3] - py) / ph),
        };
        nx0 = nx0.min(nx);
        ny0 = ny0.min(ny);
        nx1 = nx1.max(nx);
        ny1 = ny1.max(ny);
    }
    [
        nx0.clamp(0.0, 1.0),
        ny0.clamp(0.0, 1.0),
        nx1.clamp(0.0, 1.0),
        ny1.clamp(0.0, 1.0),
    ]
}

fn obj_to_f32(o: &Object) -> Option<f32> {
    match o {
        Object::Real(f) => Some(*f as f32),
        Object::Integer(i) => Some(*i as f32),
        _ => None,
    }
}

fn resolve_dict_from_obj(doc: &Document, obj: &Object) -> Option<lopdf::Dictionary> {
    match obj {
        Object::Dictionary(d) => Some(d.clone()),
        Object::Reference(id) => doc.get_object(*id).and_then(Object::as_dict).cloned().ok(),
        _ => None,
    }
}

fn xobject_map_from_resources(
    doc: &Document,
    res_dict: &lopdf::Dictionary,
) -> HashMap<Vec<u8>, ObjectId> {
    let mut map = HashMap::new();
    let Some(xobj_dict) = res_dict
        .get(b"XObject")
        .ok()
        .and_then(|o| resolve_dict_from_obj(doc, o))
    else {
        return map;
    };
    for (k, v) in xobj_dict.iter() {
        if let Ok(id) = v.as_reference() {
            map.insert(k.clone(), id);
        }
    }
    map
}

fn describe_color_space(doc: &Document, stream: &Stream) -> String {
    let cs = stream.dict.get(b"ColorSpace").ok();
    let resolved = cs.and_then(|o| match o {
        Object::Reference(id) => doc.get_object(*id).ok(),
        other => Some(other),
    });
    match resolved {
        Some(Object::Name(n)) => match n.as_slice() {
            b"DeviceRGB" => "RGB".into(),
            b"DeviceCMYK" => "CMYK".into(),
            b"DeviceGray" => "Gri".into(),
            _ => String::from_utf8_lossy(n).to_string(),
        },
        Some(Object::Array(arr)) => arr
            .first()
            .and_then(|o| o.as_name().ok())
            .map(|n| match n {
                b"ICCBased" => "ICC".into(),
                b"Indexed" => "İndeksli".into(),
                b"Separation" | b"DeviceN" => "Spot".into(),
                _ => String::from_utf8_lossy(n).to_string(),
            })
            .unwrap_or_else(|| "Görsel".into()),
        _ => "Görsel".into(),
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_content_for_images(
    doc: &Document,
    content_bytes: &[u8],
    res_dict: &lopdf::Dictionary,
    base_ctm: [f32; 6],
    page_box: [f32; 4],
    page_rot: i32,
    owner_form_id: Option<ObjectId>,
    depth: u8,
    out: &mut Vec<PageImageInfo>,
) {
    if depth > 6 || out.len() >= 120 {
        return;
    }
    let Ok(parsed) = Content::decode(content_bytes) else {
        return;
    };
    let xobjs = xobject_map_from_resources(doc, res_dict);
    let mut stack: Vec<[f32; 6]> = Vec::new();
    let mut ctm = base_ctm;
    let mut do_counts: HashMap<Vec<u8>, usize> = HashMap::new();

    for op in &parsed.operations {
        match op.operator.as_str() {
            "q" => {
                if stack.len() < 64 {
                    stack.push(ctm);
                }
            }
            "Q" => {
                if let Some(prev) = stack.pop() {
                    ctm = prev;
                }
            }
            "cm" if op.operands.len() >= 6 => {
                if let (Some(a), Some(b), Some(c), Some(d), Some(e), Some(f)) = (
                    obj_to_f32(&op.operands[0]),
                    obj_to_f32(&op.operands[1]),
                    obj_to_f32(&op.operands[2]),
                    obj_to_f32(&op.operands[3]),
                    obj_to_f32(&op.operands[4]),
                    obj_to_f32(&op.operands[5]),
                ) {
                    ctm = mat_mul(ctm, [a, b, c, d, e, f]);
                }
            }
            "Do" if !op.operands.is_empty() => {
                let Ok(name_bytes) = op.operands[0].as_name() else {
                    continue;
                };
                let occ = {
                    let entry = do_counts.entry(name_bytes.to_vec()).or_insert(0);
                    let cur = *entry;
                    *entry += 1;
                    cur
                };
                let Some(&target_id) = xobjs.get(name_bytes) else {
                    continue;
                };
                let Ok(stream) = doc.get_object(target_id).and_then(Object::as_stream) else {
                    continue;
                };
                let subtype = stream.dict.get(b"Subtype").and_then(Object::as_name).ok();
                if subtype == Some(b"Image") {
                    let (x0, y0) = mat_apply(ctm, 0.0, 0.0);
                    let (x1, y1) = mat_apply(ctm, 1.0, 0.0);
                    let (x2, y2) = mat_apply(ctm, 0.0, 1.0);
                    let (x3, y3) = mat_apply(ctm, 1.0, 1.0);
                    let img_box = [
                        x0.min(x1).min(x2).min(x3),
                        y0.min(y1).min(y2).min(y3),
                        x0.max(x1).max(x2).max(x3),
                        y0.max(y1).max(y2).max(y3),
                    ];
                    let norm = pdf_box_to_norm_rect(page_box, page_rot, img_box);
                    if (norm[2] - norm[0]) < 0.01 || (norm[3] - norm[1]) < 0.01 {
                        continue;
                    }
                    let pw = stream
                        .dict
                        .get(b"Width")
                        .and_then(Object::as_i64)
                        .unwrap_or(0)
                        .max(0) as u32;
                    let ph = stream
                        .dict
                        .get(b"Height")
                        .and_then(Object::as_i64)
                        .unwrap_or(0)
                        .max(0) as u32;
                    let cs = describe_color_space(doc, stream);
                    out.push(PageImageInfo {
                        index: out.len(),
                        xobj_id: target_id,
                        xobj_name: String::from_utf8_lossy(name_bytes).to_string(),
                        owner_form_id,
                        do_occurrence: occ,
                        norm_rect: norm,
                        pixel_size: (pw, ph),
                        color_space: cs,
                    });
                } else if subtype == Some(b"Form") {
                    let form_mat = stream
                        .dict
                        .get(b"Matrix")
                        .ok()
                        .and_then(|o| o.as_array().ok())
                        .and_then(|a| {
                            if a.len() >= 6 {
                                Some([
                                    obj_to_f32(&a[0])?,
                                    obj_to_f32(&a[1])?,
                                    obj_to_f32(&a[2])?,
                                    obj_to_f32(&a[3])?,
                                    obj_to_f32(&a[4])?,
                                    obj_to_f32(&a[5])?,
                                ])
                            } else {
                                None
                            }
                        })
                        .unwrap_or([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
                    let child_res = stream
                        .dict
                        .get(b"Resources")
                        .ok()
                        .and_then(|o| resolve_dict_from_obj(doc, o))
                        .unwrap_or_else(|| res_dict.clone());
                    let child_bytes = stream
                        .decompressed_content()
                        .unwrap_or_else(|_| stream.content.clone());
                    walk_content_for_images(
                        doc,
                        &child_bytes,
                        &child_res,
                        mat_mul(ctm, form_mat),
                        page_box,
                        page_rot,
                        Some(target_id),
                        depth + 1,
                        out,
                    );
                }
            }
            _ => {}
        }
    }
}

/// Sayfadaki tüm gömülü PDF görsellerini (`XObject /Image`, Form içindekiler dahil) koordinatlarıyla algılar.
pub fn inspect_page_images_from_slice(
    raw: &[u8],
    page_idx: usize,
) -> Result<Vec<PageImageInfo>, String> {
    let doc = load_lopdf_from_slice(raw)?;
    let page_ids = ordered_page_ids(&doc)?;
    let pid = *page_ids
        .get(page_idx)
        .ok_or_else(|| "Geçersiz sayfa.".to_string())?;
    let page_box = get_page_box(&doc, pid);
    let page_rot = ((get_page_rotation(&doc, pid) % 360) + 360) % 360;
    let res_dict = resolve_inherited_attr(&doc, pid, b"Resources")
        .and_then(|o| resolve_dict_from_obj(&doc, &o))
        .unwrap_or_default();
    let content_bytes = doc.get_page_content(pid);
    let mut found = Vec::new();
    walk_content_for_images(
        &doc,
        &content_bytes,
        &res_dict,
        [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
        page_box,
        page_rot,
        None,
        0,
        &mut found,
    );
    Ok(found)
}

fn strip_do_occurrence(content_bytes: &[u8], target_name: &[u8], occurrence: usize) -> Result<(Vec<u8>, bool), String> {
    let mut parsed = Content::decode(content_bytes)
        .map_err(|e| format!("Sayfa akışı çözümlenemedi: {}", e))?;
    let mut seen = 0usize;
    let mut removed = false;
    parsed.operations.retain(|op| {
        if !removed
            && op.operator == "Do"
            && op
                .operands
                .first()
                .and_then(|o| o.as_name().ok())
                == Some(target_name)
        {
            if seen == occurrence {
                removed = true;
                return false;
            }
            seen += 1;
        }
        true
    });
    let encoded = parsed
        .encode()
        .map_err(|e| format!("Sayfa akışı kodlanamadı: {}", e))?;
    Ok((encoded, removed))
}

fn replace_form_ref_in_dict(
    doc: &mut Document,
    dict_owner: ObjectId,
    old_id: ObjectId,
    new_id: ObjectId,
    depth: u8,
) {
    if depth > 6 {
        return;
    }
    let res_obj = doc
        .get_object(dict_owner)
        .ok()
        .and_then(|o| match o {
            Object::Dictionary(d) => d.get(b"Resources").ok().cloned(),
            Object::Stream(s) => s.dict.get(b"Resources").ok().cloned(),
            _ => None,
        });
    let Some(res_obj) = res_obj else { return };
    let mut res_dict = match resolve_dict_from_obj(doc, &res_obj) {
        Some(d) => d,
        None => return,
    };
    let Some(mut xobj_dict) = res_dict
        .get(b"XObject")
        .ok()
        .and_then(|o| resolve_dict_from_obj(doc, o))
    else {
        return;
    };
    let mut changed = false;
    let mut child_forms = Vec::new();
    for (k, v) in xobj_dict.iter() {
        if let Ok(r) = v.as_reference() {
            if r == old_id {
                changed = true;
            } else {
                child_forms.push((k.clone(), r));
            }
        }
    }
    if changed {
        let keys: Vec<Vec<u8>> = xobj_dict
            .iter()
            .filter_map(|(k, v)| {
                if v.as_reference().ok() == Some(old_id) {
                    Some(k.clone())
                } else {
                    None
                }
            })
            .collect();
        for k in keys {
            xobj_dict.set(k, Object::Reference(new_id));
        }
        res_dict.set("XObject", Object::Dictionary(xobj_dict));
        if let Ok(obj) = doc.get_object_mut(dict_owner) {
            match obj {
                Object::Dictionary(d) => d.set("Resources", Object::Dictionary(res_dict)),
                Object::Stream(s) => s.dict.set("Resources", Object::Dictionary(res_dict)),
                _ => {}
            }
        }
        return;
    }
    for (_, child_id) in child_forms {
        let is_form = doc
            .get_object(child_id)
            .and_then(Object::as_stream)
            .ok()
            .and_then(|s| s.dict.get(b"Subtype").and_then(Object::as_name).ok())
            == Some(b"Form");
        if is_form {
            replace_form_ref_in_dict(doc, child_id, old_id, new_id, depth + 1);
        }
    }
}

fn remove_image_draw_in_doc(
    doc: &mut Document,
    pid: ObjectId,
    info: &PageImageInfo,
) -> Result<bool, String> {
    let target_name = info.xobj_name.as_bytes();
    if let Some(form_id) = info.owner_form_id {
        let orig_stream = doc
            .get_object(form_id)
            .and_then(Object::as_stream)
            .cloned()
            .map_err(|_| "Form XObject bulunamadı.".to_string())?;
        let raw_bytes = orig_stream
            .decompressed_content()
            .unwrap_or_else(|_| orig_stream.content.clone());
        let (updated, removed) = strip_do_occurrence(&raw_bytes, target_name, info.do_occurrence)?;
        if !removed {
            return Ok(false);
        }
        let mut cloned = Stream::new(orig_stream.dict.clone(), updated);
        cloned.dict.remove(b"Filter");
        cloned.dict.remove(b"DecodeParms");
        let _ = cloned.compress();
        let new_form_id = doc.add_object(cloned);
        replace_form_ref_in_dict(doc, pid, form_id, new_form_id, 0);
        Ok(true)
    } else {
        let content_bytes = doc.get_page_content(pid);
        let (updated, removed) =
            strip_do_occurrence(&content_bytes, target_name, info.do_occurrence)?;
        if !removed {
            return Ok(false);
        }
        let mut new_stream = Stream::new(dictionary! {}, updated);
        let _ = new_stream.compress();
        let new_id = doc.add_object(new_stream);
        let page_dict = doc
            .get_object_mut(pid)
            .and_then(Object::as_dict_mut)
            .map_err(|_| "Sayfa sözlüğü bulunamadı.".to_string())?;
        page_dict.set("Contents", Object::Reference(new_id));
        Ok(true)
    }
}

/// Gerçek PDF görsel silme — beyaz kutu kapatmadan doğrudan `Do /XObject` çizimini kaldırır!
pub fn remove_page_image_from_slice(
    raw: &[u8],
    page_idx: usize,
    info: &PageImageInfo,
) -> Result<Vec<u8>, String> {
    let mut doc = load_lopdf_from_slice(raw)?;
    let page_ids = ordered_page_ids(&doc)?;
    let pid = *page_ids
        .get(page_idx)
        .ok_or_else(|| "Geçersiz sayfa.".to_string())?;
    let removed = remove_image_draw_in_doc(&mut doc, pid, info)?;
    if !removed {
        return Err("Görsel referansı sayfada bulunamadı.".to_string());
    }
    save_doc_to_bytes(&mut doc)
}

/// Kalite kayıpsız görsel taşıma / boyutlandırma / 90° döndürme / yatay-dikey ayna (orijinal `XObject` korunur!).
pub fn transform_page_image_from_slice(
    raw: &[u8],
    page_idx: usize,
    info: &PageImageInfo,
    new_norm_rect: [f32; 4],
    extra_rot_cw: i32,
    flip_h: bool,
    flip_v: bool,
) -> Result<Vec<u8>, String> {
    let mut doc = load_lopdf_from_slice(raw)?;
    let page_ids = ordered_page_ids(&doc)?;
    let pid = *page_ids
        .get(page_idx)
        .ok_or_else(|| "Geçersiz sayfa.".to_string())?;

    let removed = remove_image_draw_in_doc(&mut doc, pid, info)?;
    if !removed {
        return Err("Seçili görsel içerik akışında taşınmak üzere bulunamadı.".to_string());
    }

    let pdf_box = norm_rect_to_pdf_box(&doc, pid, new_norm_rect)?;
    let rot = ((get_page_rotation(&doc, pid) % 360) + 360) % 360;
    let w = (pdf_box[2] - pdf_box[0]).max(6.0);
    let h = (pdf_box[3] - pdf_box[1]).max(6.0);

    let xobj_name = format!("ApEd{}", info.xobj_id.0);
    register_page_resource(
        &mut doc,
        pid,
        b"XObject",
        xobj_name.as_bytes(),
        Object::Reference(info.xobj_id),
    )?;
    let cm = composed_image_matrix(pdf_box, w, h, rot, extra_rot_cw, flip_h, flip_v);
    let ops = vec![
        Operation::new("q", vec![]),
        Operation::new("cm", cm.into_iter().map(Object::from).collect()),
        Operation::new("Do", vec![Object::Name(xobj_name.into_bytes())]),
        Operation::new("Q", vec![]),
    ];
    append_page_operations(&mut doc, pid, ops)?;
    save_doc_to_bytes(&mut doc)
}

/// Şeffaflık (`SMask`) koruyarak görseli yenisiyle değiştirir; eski `XObject` çizimini gerçek olarak siler!
#[allow(clippy::too_many_arguments)]
pub fn replace_page_image_from_slice(
    raw: &[u8],
    page_idx: usize,
    info: Option<&PageImageInfo>,
    new_norm_rect: [f32; 4],
    img_bytes: &[u8],
    extra_rot_cw: i32,
    flip_h: bool,
    flip_v: bool,
) -> Result<Vec<u8>, String> {
    let mut doc = load_lopdf_from_slice(raw)?;
    let page_ids = ordered_page_ids(&doc)?;
    let pid = *page_ids
        .get(page_idx)
        .ok_or_else(|| "Geçersiz sayfa.".to_string())?;

    let mut had_real_removal = false;
    if let Some(img_info) = info {
        had_real_removal = remove_image_draw_in_doc(&mut doc, pid, img_info).unwrap_or(false);
    }

    let pdf_box = norm_rect_to_pdf_box(&doc, pid, new_norm_rect)?;
    let rot = ((get_page_rotation(&doc, pid) % 360) + 360) % 360;
    let w = (pdf_box[2] - pdf_box[0]).max(6.0);
    let h = (pdf_box[3] - pdf_box[1]).max(6.0);

    let transformed = apply_image_transforms_bytes(img_bytes, extra_rot_cw, flip_h, flip_v)?;
    let dyn_img = load_image_from_memory_safe(&transformed)?;
    let rgba = dyn_img.to_rgba8();
    let (iw, ih) = rgba.dimensions();
    let (px_count, rgb_len) = checked_rgb_len(iw, ih)?;
    let has_alpha = rgba.pixels().any(|p| p[3] < 250);

    let img_stream = if has_alpha {
        let mut rgb_raw = Vec::with_capacity(rgb_len);
        let mut alpha_raw = Vec::with_capacity(px_count);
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
        let rgb = dyn_img.to_rgb8();
        let mut jpg = Vec::new();
        let mut enc = JpegEncoder::new_with_quality(&mut jpg, 90);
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
    let xobj_name = format!("ApRep{}", img_id.0);
    register_page_resource(
        &mut doc,
        pid,
        b"XObject",
        xobj_name.as_bytes(),
        Object::Reference(img_id),
    )?;
    let cm = upright_image_matrix(pdf_box, w, h, rot);
    let mut ops = vec![Operation::new("q", vec![])];
    if !had_real_removal {
        // Eski XObject akıştan çıkarılamadıysa (ör. gömülü Form/manuel alan) alt bölgeyi temizle
        ops.push(Operation::new("rg", vec![1.0.into(), 1.0.into(), 1.0.into()]));
        ops.push(Operation::new(
            "re",
            vec![pdf_box[0].into(), pdf_box[1].into(), w.into(), h.into()],
        ));
        ops.push(Operation::new("f", vec![]));
    }
    ops.push(Operation::new(
        "cm",
        cm.into_iter().map(Object::from).collect(),
    ));
    ops.push(Operation::new("Do", vec![Object::Name(xobj_name.into_bytes())]));
    ops.push(Operation::new("Q", vec![]));

    append_page_operations(&mut doc, pid, ops)?;
    save_doc_to_bytes(&mut doc)
}

/// Görsele 90°/180°/270° döndürme ve yatay/dikey ayna uygular (PNG baytları döner).
pub fn apply_image_transforms_bytes(
    img_bytes: &[u8],
    rot_cw: i32,
    flip_h: bool,
    flip_v: bool,
) -> Result<Vec<u8>, String> {
    let rot_norm = ((rot_cw % 360) + 360) % 360;
    if rot_norm == 0 && !flip_h && !flip_v {
        return Ok(img_bytes.to_vec());
    }
    let mut img = load_image_from_memory_safe(img_bytes)?;
    if flip_h {
        img = img.fliph();
    }
    if flip_v {
        img = img.flipv();
    }
    img = match rot_norm {
        90 => img.rotate90(),
        180 => img.rotate180(),
        270 => img.rotate270(),
        _ => img,
    };
    let mut out = Vec::new();
    let mut cur = Cursor::new(&mut out);
    img.write_to(&mut cur, image::ImageFormat::Png)
        .map_err(|e| format!("Görsel dönüştürülemedi: {}", e))?;
    Ok(out)
}

/// Seçili görsel bölgesini renk yönetimli `hayro` motorundan kırpar (CMYK/ICC/SMask dahil %100 doğru renk!).
pub fn extract_image_preview_rgba(
    render_eng: &mut RenderEngine,
    rev: u64,
    bytes: Arc<Vec<u8>>,
    page_idx: usize,
    norm_rect: [f32; 4],
    max_page_px: u32,
) -> Result<(usize, usize, Vec<u8>), String> {
    let (pw, ph, rgba) = render_eng.render_rgba(rev, bytes, page_idx, max_page_px)?;
    let x0 = ((norm_rect[0].min(norm_rect[2]).clamp(0.0, 1.0) * pw as f32).floor() as usize)
        .min(pw.saturating_sub(1));
    let x1 = ((norm_rect[0].max(norm_rect[2]).clamp(0.0, 1.0) * pw as f32).ceil() as usize)
        .clamp(x0 + 1, pw);
    let y0 = ((norm_rect[1].min(norm_rect[3]).clamp(0.0, 1.0) * ph as f32).floor() as usize)
        .min(ph.saturating_sub(1));
    let y1 = ((norm_rect[1].max(norm_rect[3]).clamp(0.0, 1.0) * ph as f32).ceil() as usize)
        .clamp(y0 + 1, ph);
    let cw = x1 - x0;
    let ch = y1 - y0;
    let mut cropped = Vec::with_capacity(cw * ch * 4);
    for y in y0..y1 {
        let start = (y * pw + x0) * 4;
        let end = start + cw * 4;
        cropped.extend_from_slice(&rgba[start..end]);
    }
    Ok((cw, ch, cropped))
}

pub fn encode_rgba_to_png(w: usize, h: usize, rgba: &[u8]) -> Result<Vec<u8>, String> {
    let img = image::RgbaImage::from_raw(w as u32, h as u32, rgba.to_vec())
        .ok_or_else(|| "Görsel tamponu geçersiz.".to_string())?;
    let mut out = Vec::new();
    let mut cur = Cursor::new(&mut out);
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut cur, image::ImageFormat::Png)
        .map_err(|e| format!("PNG kaydedilemedi: {}", e))?;
    Ok(out)
}

// ---------------------------------------------------------------------------
// İçindekiler (Outlines), Metadata, Filigran, Sayfa Numarası, Damga ve Tek Sayfa Metin
// ---------------------------------------------------------------------------

fn norm_point_to_pdf(doc: &Document, pid: ObjectId, pt: [f32; 2]) -> (f32, f32) {
    let bx = get_page_box(doc, pid);
    let x = pt[0].clamp(0.0, 1.0);
    let y = pt[1].clamp(0.0, 1.0);
    let pw = (bx[2] - bx[0]).max(1.0);
    let ph = (bx[3] - bx[1]).max(1.0);
    let rot = ((get_page_rotation(doc, pid) % 360) + 360) % 360;
    match rot {
        90 => (bx[0] + y * pw, bx[1] + x * ph),
        180 => (bx[2] - x * pw, bx[1] + y * ph),
        270 => (bx[2] - y * pw, bx[3] - x * ph),
        _ => (bx[0] + x * pw, bx[3] - y * ph),
    }
}

fn encode_utf16be_pdf(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + text.len() * 2);
    out.extend_from_slice(&[0xFE, 0xFF]);
    for u in text.encode_utf16() {
        out.extend_from_slice(&u.to_be_bytes());
    }
    out
}

fn resolve_dest_page_idx(
    doc: &Document,
    dest_obj: &Object,
    page_id_to_idx: &HashMap<ObjectId, usize>,
) -> Option<usize> {
    let resolved = match dest_obj {
        Object::Reference(r) => doc.get_object(*r).ok()?,
        other => other,
    };
    if let Object::Array(arr) = resolved {
        if let Some(first) = arr.first() {
            if let Ok(pid) = first.as_reference() {
                return page_id_to_idx.get(&pid).copied();
            }
            if let Ok(idx) = first.as_i64() {
                if idx >= 0 {
                    return Some(idx as usize);
                }
            }
        }
    }
    None
}

fn walk_outline_node(
    doc: &Document,
    mut node_id: ObjectId,
    depth: usize,
    page_id_to_idx: &HashMap<ObjectId, usize>,
    visited: &mut std::collections::HashSet<ObjectId>,
    out: &mut Vec<OutlineItem>,
) {
    if depth > 8 || out.len() >= 500 {
        return;
    }
    while visited.insert(node_id) && out.len() < 500 {
        let Ok(dict) = doc.get_object(node_id).and_then(Object::as_dict) else {
            break;
        };
        if let Ok(title_raw) = dict.get(b"Title") {
            let title_obj = deref_obj(doc, title_raw);
            let title = title_obj
                .as_str()
                .ok()
                .map(decode_pdf_text_string)
                .unwrap_or_default()
                .trim()
                .to_string();
            if !title.is_empty() {
                let mut target_page = dict
                    .get(b"Dest")
                    .ok()
                    .and_then(|d| resolve_dest_page_idx(doc, d, page_id_to_idx));
                if target_page.is_none() {
                    if let Ok(act) = dict.get(b"A") {
                        if let Some(adict) = resolve_dict_from_obj(doc, act) {
                            target_page = adict
                                .get(b"D")
                                .ok()
                                .and_then(|d| resolve_dest_page_idx(doc, d, page_id_to_idx));
                        }
                    }
                }
                if let Some(pg) = target_page {
                    out.push(OutlineItem {
                        title,
                        page_index: pg,
                        depth,
                    });
                }
            }
        }
        if let Ok(first_child) = dict.get(b"First").and_then(Object::as_reference) {
            walk_outline_node(doc, first_child, depth + 1, page_id_to_idx, visited, out);
        }
        match dict.get(b"Next").and_then(Object::as_reference) {
            Ok(next_id) => node_id = next_id,
            Err(_) => break,
        }
    }
}

/// PDF'nin `/Outlines` (İçindekiler / Yer İmleri) ağacını okur.
pub fn extract_outlines_from_slice(raw: &[u8]) -> Vec<OutlineItem> {
    let Ok(doc) = load_lopdf_from_slice(raw) else {
        return Vec::new();
    };
    let Ok(page_ids) = ordered_page_ids(&doc) else {
        return Vec::new();
    };
    let page_map: HashMap<ObjectId, usize> = page_ids
        .iter()
        .enumerate()
        .map(|(i, &pid)| (pid, i))
        .collect();
    let Ok(cat_id) = doc.trailer.get(b"Root").and_then(Object::as_reference) else {
        return Vec::new();
    };
    let Ok(cat_dict) = doc.get_object(cat_id).and_then(Object::as_dict) else {
        return Vec::new();
    };
    let Ok(outlines_id) = cat_dict.get(b"Outlines").and_then(Object::as_reference) else {
        return Vec::new();
    };
    let Ok(outlines_dict) = doc.get_object(outlines_id).and_then(Object::as_dict) else {
        return Vec::new();
    };
    let Ok(first_id) = outlines_dict.get(b"First").and_then(Object::as_reference) else {
        return Vec::new();
    };
    let mut visited = std::collections::HashSet::new();
    let mut out = Vec::new();
    walk_outline_node(&doc, first_id, 0, &page_map, &mut visited, &mut out);
    out
}

/// Belge özelliklerini ve `/Info` üst verisini okur.
pub fn read_metadata_from_slice(raw: &[u8]) -> Result<PdfMetadata, String> {
    let doc = load_lopdf_from_slice(raw)?;
    let page_ids = ordered_page_ids(&doc).unwrap_or_default();
    let (w_mm, h_mm) = page_ids
        .first()
        .map(|&pid| {
            let b = get_page_box(&doc, pid);
            let rot = ((get_page_rotation(&doc, pid) % 360) + 360) % 360;
            let (pw, ph) = if rot == 90 || rot == 270 {
                (b[3] - b[1], b[2] - b[0])
            } else {
                (b[2] - b[0], b[3] - b[1])
            };
            (pw * 25.4 / 72.0, ph * 25.4 / 72.0)
        })
        .unwrap_or((210.0, 297.0));

    let info_dict = doc
        .trailer
        .get(b"Info")
        .ok()
        .and_then(|o| resolve_dict_from_obj(&doc, o));
    let get_str = |key: &[u8]| -> String {
        info_dict
            .as_ref()
            .and_then(|d| d.get(key).ok())
            .and_then(|o| deref_obj(&doc, o).as_str().ok())
            .map(decode_pdf_text_string)
            .unwrap_or_default()
    };
    Ok(PdfMetadata {
        title: get_str(b"Title"),
        author: get_str(b"Author"),
        subject: get_str(b"Subject"),
        keywords: get_str(b"Keywords"),
        pdf_version: doc.version.clone(),
        page_count: page_ids.len(),
        page_w_mm: w_mm,
        page_h_mm: h_mm,
        file_bytes: raw.len(),
    })
}

/// PDF `/Info` üst verilerini (Başlık, Yazar, Konu, Anahtar Kelimeler) UTF-16BE olarak günceller.
#[allow(dead_code)]
pub fn update_metadata_in_slice(
    raw: &[u8],
    title: &str,
    author: &str,
    subject: &str,
    keywords: &str,
) -> Result<Vec<u8>, String> {
    let mut doc = load_lopdf_from_slice(raw)?;
    let mut info = doc
        .trailer
        .get(b"Info")
        .ok()
        .and_then(|o| resolve_dict_from_obj(&doc, o))
        .unwrap_or_default();
    info.set("Title", Object::string_literal(encode_utf16be_pdf(title.trim())));
    info.set("Author", Object::string_literal(encode_utf16be_pdf(author.trim())));
    info.set("Subject", Object::string_literal(encode_utf16be_pdf(subject.trim())));
    info.set("Keywords", Object::string_literal(encode_utf16be_pdf(keywords.trim())));
    info.set("Producer", Object::string_literal("AnvilPress"));
    let info_id = doc.add_object(Object::Dictionary(info));
    doc.trailer.set("Info", Object::Reference(info_id));
    save_doc_to_bytes(&mut doc)
}

/// Tek sayfanın tüm seçilebilir metnini hızlıca çıkarır.
pub fn extract_single_page_text_from_slice(raw: &[u8], page_idx: usize) -> Result<String, String> {
    let doc = load_lopdf_from_slice(raw)?;
    let pnum = (page_idx + 1) as u32;
    Ok(doc.extract_text(&[pnum]).unwrap_or_default().trim().to_string())
}

/// Belirtilen sayfalara yarı saydam çapraz filigran (Watermark) ekler.
#[allow(dead_code, clippy::too_many_arguments)]
pub fn add_watermark_to_slice(
    raw: &[u8],
    pages: &[usize],
    text: &str,
    font_size: f32,
    opacity: f32,
    rgb: [f32; 3],
    angle_deg: f32,
) -> Result<Vec<u8>, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("Filigran metni boş olamaz.".to_string());
    }
    if pages.is_empty() {
        return Err("Filigran uygulanacak sayfa seçilmedi.".to_string());
    }
    let mut doc = load_lopdf_from_slice(raw)?;
    let page_ids = ordered_page_ids(&doc)?;
    let safe_txt = encode_winansi_turkish_safe(trimmed);
    let sz = font_size.clamp(14.0, 120.0);
    let alpha = opacity.clamp(0.06, 0.85);

    let gs_id = doc.add_object(dictionary! {
        "Type" => "ExtGState",
        "ca" => alpha,
        "CA" => alpha,
    });
    let gs_name = format!("ApWmGs{}", gs_id.0);

    for &idx in pages {
        let Some(&pid) = page_ids.get(idx) else { continue };
        let font_name = ensure_pdf_font(&mut doc, pid, "Helvetica-Bold")?;
        register_page_resource(
            &mut doc,
            pid,
            b"ExtGState",
            gs_name.as_bytes(),
            Object::Reference(gs_id),
        )?;
        let bx = get_page_box(&doc, pid);
        let rot = ((get_page_rotation(&doc, pid) % 360) + 360) % 360;
        let eff_rad = (angle_deg + rot as f32).to_radians();
        let cos_a = eff_rad.cos();
        let sin_a = eff_rad.sin();
        let cx = (bx[0] + bx[2]) * 0.5;
        let cy = (bx[1] + bx[3]) * 0.5;
        let est_w = safe_txt.len() as f32 * sz * 0.54;
        let tx = cx - (est_w * 0.5) * cos_a + (sz * 0.3) * sin_a;
        let ty = cy - (est_w * 0.5) * sin_a - (sz * 0.3) * cos_a;

        let ops = vec![
            Operation::new("q", vec![]),
            Operation::new("gs", vec![Object::Name(gs_name.as_bytes().to_vec())]),
            Operation::new("BT", vec![]),
            Operation::new("rg", vec![rgb[0].into(), rgb[1].into(), rgb[2].into()]),
            Operation::new("Tf", vec![Object::Name(font_name.into_bytes()), sz.into()]),
            Operation::new(
                "Tm",
                vec![
                    cos_a.into(),
                    sin_a.into(),
                    (-sin_a).into(),
                    cos_a.into(),
                    tx.into(),
                    ty.into(),
                ],
            ),
            Operation::new("Tj", vec![Object::string_literal(safe_txt.clone())]),
            Operation::new("ET", vec![]),
            Operation::new("Q", vec![]),
        ];
        append_page_operations(&mut doc, pid, ops)?;
    }
    save_doc_to_bytes(&mut doc)
}

/// Sayfalara otomatik sayfa numarası / üstbilgi-altbilgi damgalar (`{n}` = sayfa no, `{total}` = toplam).
#[allow(dead_code, clippy::too_many_arguments)]
pub fn add_page_numbers_to_slice(
    raw: &[u8],
    pages: &[usize],
    template: &str,
    pos: HeaderFooterPos,
    font_size: f32,
    start_num: usize,
    skip_first: bool,
) -> Result<Vec<u8>, String> {
    if pages.is_empty() {
        return Err("Sayfa numarası eklenecek sayfa seçilmedi.".to_string());
    }
    let mut doc = load_lopdf_from_slice(raw)?;
    let page_ids = ordered_page_ids(&doc)?;
    let total = page_ids.len();
    let sz = font_size.clamp(7.0, 32.0);
    let tpl = if template.trim().is_empty() {
        "Sayfa {n} / {total}"
    } else {
        template.trim()
    };

    for (seq, &idx) in pages.iter().enumerate() {
        if skip_first && idx == 0 {
            continue;
        }
        let Some(&pid) = page_ids.get(idx) else { continue };
        let font_name = ensure_helvetica_font(&mut doc, pid)?;
        let num = start_num + seq;
        let label = tpl
            .replace("{n}", &num.to_string())
            .replace("{total}", &total.to_string());
        let safe = encode_winansi_turkish_safe(&label);
        let bx = get_page_box(&doc, pid);
        let rot = ((get_page_rotation(&doc, pid) % 360) + 360) % 360;
        let (vis_w, vis_h) = if rot == 90 || rot == 270 {
            ((bx[3] - bx[1]).max(1.0), (bx[2] - bx[0]).max(1.0))
        } else {
            ((bx[2] - bx[0]).max(1.0), (bx[3] - bx[1]).max(1.0))
        };
        let est_w = safe.len() as f32 * sz * 0.52;
        let mx = (32.0 / vis_w).clamp(0.02, 0.12);
        let my = (22.0 / vis_h).clamp(0.015, 0.08);
        let nw = (est_w / vis_w).clamp(0.05, 0.85);
        let nh = ((sz * 1.4) / vis_h).clamp(0.02, 0.12);
        let nx0 = match pos {
            HeaderFooterPos::TopLeft | HeaderFooterPos::BottomLeft => mx,
            HeaderFooterPos::TopCenter | HeaderFooterPos::BottomCenter => ((1.0 - nw) * 0.5).max(0.02),
            HeaderFooterPos::TopRight | HeaderFooterPos::BottomRight => (1.0 - mx - nw).max(0.02),
        };
        let ny0 = match pos {
            HeaderFooterPos::TopLeft | HeaderFooterPos::TopCenter | HeaderFooterPos::TopRight => my,
            HeaderFooterPos::BottomLeft
            | HeaderFooterPos::BottomCenter
            | HeaderFooterPos::BottomRight => (1.0 - my - nh).max(0.02),
        };
        let pdf_box = norm_rect_to_pdf_box(&doc, pid, [nx0, ny0, (nx0 + nw).min(0.98), (ny0 + nh).min(0.98)])?;
        let (tx, ty, a, b, c, d) = upright_text_matrix(pdf_box, sz, rot);

        let ops = vec![
            Operation::new("q", vec![]),
            Operation::new("BT", vec![]),
            Operation::new("rg", vec![0.25_f32.into(), 0.28_f32.into(), 0.34_f32.into()]),
            Operation::new("Tf", vec![Object::Name(font_name.into_bytes()), sz.into()]),
            Operation::new(
                "Tm",
                vec![a.into(), b.into(), c.into(), d.into(), tx.into(), ty.into()],
            ),
            Operation::new("Tj", vec![Object::string_literal(safe)]),
            Operation::new("ET", vec![]),
            Operation::new("Q", vec![]),
        ];
        append_page_operations(&mut doc, pid, ops)?;
    }
    save_doc_to_bytes(&mut doc)
}

/// Yüksek çözünürlüklü şeffaf PNG ofis damgası üretir (`ONAYLANDI`, `TASLAK`, `GİZLİ` vb.).
pub fn render_stamp_png(label: &str, rgb: [u8; 3], subtext: &str) -> Result<Vec<u8>, String> {
    let text = label.trim().to_uppercase();
    if text.is_empty() {
        return Err("Damga metni boş olamaz.".to_string());
    }
    let sub = subtext.trim().to_uppercase();
    let char_count = text.chars().count().max(4);
    let scale: u32 = 5;
    let pad_x: u32 = 34;
    let pad_y: u32 = 24;
    let glyph_w = 6 * scale;
    let glyph_h = 7 * scale;
    let sub_h = if sub.is_empty() { 0 } else { 26 };
    let w = (char_count as u32 * glyph_w + pad_x * 2).clamp(240, 760);
    let h = glyph_h + pad_y * 2 + sub_h;

    let mut img = image::RgbaImage::from_pixel(w, h, image::Rgba([0, 0, 0, 0]));
    let stroke_col = image::Rgba([rgb[0], rgb[1], rgb[2], 230]);
    let fill_tint = image::Rgba([rgb[0], rgb[1], rgb[2], 22]);

    // Hafif şeffaf dolgu + çift mühür çerçevesi
    for y in 6..(h - 6) {
        for x in 6..(w - 6) {
            img.put_pixel(x, y, fill_tint);
        }
    }
    let draw_rect_border = |im: &mut image::RgbaImage, inset: u32, thick: u32| {
        for t in 0..thick {
            let x0 = inset + t;
            let y0 = inset + t;
            let x1 = w.saturating_sub(1 + inset + t);
            let y1 = h.saturating_sub(1 + inset + t);
            for x in x0..=x1 {
                im.put_pixel(x, y0, stroke_col);
                im.put_pixel(x, y1, stroke_col);
            }
            for y in y0..=y1 {
                im.put_pixel(x0, y, stroke_col);
                im.put_pixel(x1, y, stroke_col);
            }
        }
    };
    draw_rect_border(&mut img, 4, 5);
    draw_rect_border(&mut img, 12, 2);

    let text_w = char_count as u32 * glyph_w;
    let start_x = w.saturating_sub(text_w) / 2;
    let start_y = pad_y;
    for (ci, ch) in text.chars().enumerate() {
        draw_bitmap_char(
            &mut img,
            ch,
            start_x + ci as u32 * glyph_w,
            start_y,
            scale,
            stroke_col,
        );
    }
    if !sub.is_empty() {
        let s_scale: u32 = 2;
        let sgw = 6 * s_scale;
        let sw = sub.chars().count() as u32 * sgw;
        let sx = w.saturating_sub(sw) / 2;
        let sy = start_y + glyph_h + 10;
        for (ci, ch) in sub.chars().enumerate() {
            draw_bitmap_char(&mut img, ch, sx + ci as u32 * sgw, sy, s_scale, stroke_col);
        }
    }

    let mut out = Vec::new();
    let mut cur = Cursor::new(&mut out);
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut cur, image::ImageFormat::Png)
        .map_err(|e| format!("Damga oluşturulamadı: {}", e))?;
    Ok(out)
}

fn draw_bitmap_char(
    img: &mut image::RgbaImage,
    ch: char,
    ox: u32,
    oy: u32,
    scale: u32,
    col: image::Rgba<u8>,
) {
    let rows: [u8; 7] = match ch {
        'A' => [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'B' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
        'C' | 'Ç' => [0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110],
        'D' => [0b11100, 0b10010, 0b10001, 0b10001, 0b10001, 0b10010, 0b11100],
        'E' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
        'F' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
        'G' | 'Ğ' => [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110],
        'H' => [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'I' | 'İ' | 'ı' => [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        'J' => [0b00111, 0b00010, 0b00010, 0b00010, 0b10010, 0b10010, 0b01100],
        'K' => [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
        'L' => [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
        'M' => [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
        'N' => [0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001],
        'O' | 'Ö' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        'Q' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101],
        'R' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
        'S' | 'Ş' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
        'T' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        'U' | 'Ü' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'V' => [0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b01010, 0b00100],
        'W' => [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001],
        'X' => [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001],
        'Y' => [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
        'Z' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111],
        '0' => [0b01110, 0b10011, 0b10101, 0b10101, 0b11001, 0b10001, 0b01110],
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
        '3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        '6' => [0b01110, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100],
        '.' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b01100, 0b01100],
        '-' => [0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000],
        '/' => [0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000],
        ':' => [0b00000, 0b00100, 0b00100, 0b00000, 0b00100, 0b00100, 0b00000],
        _ => [0; 7],
    };
    let (iw, ih) = img.dimensions();
    for (ry, &bits) in rows.iter().enumerate() {
        for rx in 0..5u32 {
            if (bits & (1 << (4 - rx))) != 0 {
                for dy in 0..scale {
                    for dx in 0..scale {
                        let px = ox + rx * scale + dx;
                        let py = oy + ry as u32 * scale + dy;
                        if px < iw && py < ih {
                            img.put_pixel(px, py, col);
                        }
                    }
                }
            }
        }
    }
    // Türkçe diakritikler (İ/Ö/Ü noktaları, Ç/Ş çengeli, Ğ çizgisi)
    let plot = |im: &mut image::RgbaImage, x: u32, y: u32, sz: u32| {
        for dy in 0..sz {
            for dx in 0..sz {
                if x + dx < iw && y + dy < ih {
                    im.put_pixel(x + dx, y + dy, col);
                }
            }
        }
    };
    if matches!(ch, 'İ') && oy >= scale + 1 {
        plot(img, ox + 2 * scale, oy - scale - 1, scale);
    } else if matches!(ch, 'Ö' | 'Ü') && oy >= scale + 1 {
        plot(img, ox + scale, oy - scale - 1, scale);
        plot(img, ox + 3 * scale, oy - scale - 1, scale);
    } else if matches!(ch, 'Ğ') && oy >= scale + 1 {
        plot(img, ox + scale, oy - scale - 1, scale);
        plot(img, ox + 2 * scale, oy - scale - 1, scale);
        plot(img, ox + 3 * scale, oy - scale - 1, scale);
    } else if matches!(ch, 'Ç' | 'Ş') {
        plot(img, ox + 2 * scale, oy + 7 * scale, scale);
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// AnvilPress v1.5.0 — İki PDF Karşılaştırma, Toplu Yardımcılar ve AcroForm Motoru
// ═══════════════════════════════════════════════════════════════════════════════

/// Birden fazla PDF dosyasını tek PDF dosyasına atomik olarak birleştirir (toplu çark için).
pub fn merge_pdf_files_to_path(sources: &[PathBuf], dst: &Path) -> Result<usize, String> {
    if sources.is_empty() {
        return Err("Birleştirilecek en az bir PDF dosyası gerekli.".to_string());
    }
    let mut ws = PdfWorkspace::default();
    let total_pages = ws.merge_pdf_files(sources, None)?;
    ws.save_to(dst)?;
    Ok(total_pages)
}

/// Toplu sıkıştırma için her geçerli PDF'de güvenle çalışan sıkıştırma yardımcısı.
pub fn compress_pdf_bytes_batch(raw: &[u8]) -> Result<Vec<u8>, String> {
    if let Ok((out, _, _)) = compress_pdf_bytes(raw, CompressionPreset::Medium) {
        return Ok(out);
    }
    if let Ok((out, _, _)) = compress_pdf_bytes(raw, CompressionPreset::Low) {
        return Ok(out);
    }
    // Metin ağırlıklı / zaten küçük PDF: yine de gereksiz nesneleri temizleyip akışları sıkıştır.
    let mut doc = load_lopdf_from_slice(raw)?;
    doc.prune_objects();
    doc.compress();
    save_doc_to_bytes(&mut doc)
}

// ---------------------------------------------------------------------------
// 1. İki PDF Görsel & Metin Karşılaştırma Motoru (PDF Karşılaştır)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageDiff {
    pub page: usize,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub unchanged_count: usize,
}

#[derive(Clone, Debug)]
pub struct PdfDiffReport {
    pub path_a: PathBuf,
    pub path_b: PathBuf,
    pub pages_a: usize,
    pub pages_b: usize,
    pub page_diffs: Vec<PageDiff>,
    pub total_added: usize,
    pub total_removed: usize,
}

impl PdfDiffReport {
    pub fn changed_page_count(&self) -> usize {
        self.page_diffs
            .iter()
            .filter(|d| !d.added.is_empty() || !d.removed.is_empty())
            .count()
    }
}

fn normalize_diff_lines(text: &str) -> Vec<String> {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .map(|l| l.to_string())
        .collect()
}

/// LCS tabanlı satır düzeyi fark hesaplayıcı (çok büyük sayfalarda O(N) güvenli yedek ile).
fn diff_lines_lcs(a: &[String], b: &[String]) -> (Vec<String>, Vec<String>, usize) {
    let m = a.len();
    let n = b.len();
    if m == 0 && n == 0 {
        return (Vec::new(), Vec::new(), 0);
    }
    if m == 0 {
        return (b.to_vec(), Vec::new(), 0);
    }
    if n == 0 {
        return (Vec::new(), a.to_vec(), 0);
    }

    // Bellek güvenliği: tablo boyutu 2M hücreyi aşarsa hızlı frekans farkına düş
    if m.saturating_mul(n) > 2_000_000 {
        let mut counts_a: HashMap<&str, usize> = HashMap::new();
        for l in a {
            *counts_a.entry(l.as_str()).or_insert(0) += 1;
        }
        let mut counts_b: HashMap<&str, usize> = HashMap::new();
        for l in b {
            *counts_b.entry(l.as_str()).or_insert(0) += 1;
        }
        let mut unchanged = 0usize;
        let mut removed = Vec::new();
        let mut added = Vec::new();
        let mut rem_b = counts_b.clone();
        for l in a {
            if let Some(c) = rem_b.get_mut(l.as_str()) {
                if *c > 0 {
                    *c -= 1;
                    unchanged += 1;
                    continue;
                }
            }
            removed.push(l.clone());
        }
        let mut rem_a = counts_a;
        for l in b {
            if let Some(c) = rem_a.get_mut(l.as_str()) {
                if *c > 0 {
                    *c -= 1;
                    continue;
                }
            }
            added.push(l.clone());
        }
        return (added, removed, unchanged);
    }

    let cols = n + 1;
    let mut dp = vec![0u32; (m + 1) * cols];
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            dp[i * cols + j] = if a[i] == b[j] {
                dp[(i + 1) * cols + (j + 1)] + 1
            } else {
                dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
            };
        }
    }

    let mut added = Vec::new();
    let mut removed = Vec::new();
    let mut unchanged = 0usize;
    let mut i = 0usize;
    let mut j = 0usize;
    while i < m && j < n {
        if a[i] == b[j] {
            unchanged += 1;
            i += 1;
            j += 1;
        } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
            removed.push(a[i].clone());
            i += 1;
        } else {
            added.push(b[j].clone());
            j += 1;
        }
    }
    while i < m {
        removed.push(a[i].clone());
        i += 1;
    }
    while j < n {
        added.push(b[j].clone());
        j += 1;
    }
    (added, removed, unchanged)
}

/// İki PDF dosyasını sayfa sayfa metin farkları (LCS) ile karşılaştırır.
/// Görsel-tabanlı sayfaları ve farklı sayfa sayılarını panik olmadan zarifçe işler.
#[allow(dead_code)]
pub fn compare_pdfs(path_a: &Path, path_b: &Path) -> Result<PdfDiffReport, String> {
    if !path_a.is_file() {
        return Err(format!("PDF A bulunamadı: {}", path_a.display()));
    }
    if !path_b.is_file() {
        return Err(format!("PDF B bulunamadı: {}", path_b.display()));
    }
    let bytes_a = std::fs::read(path_a)
        .map_err(|e| format!("PDF A okunamadı ({}): {}", path_a.display(), e))?;
    let bytes_b = std::fs::read(path_b)
        .map_err(|e| format!("PDF B okunamadı ({}): {}", path_b.display(), e))?;
    compare_pdf_bytes(path_a.to_path_buf(), &bytes_a, path_b.to_path_buf(), &bytes_b)
}

pub fn compare_pdf_bytes(
    path_a: PathBuf,
    bytes_a: &[u8],
    path_b: PathBuf,
    bytes_b: &[u8],
) -> Result<PdfDiffReport, String> {
    let doc_a = load_lopdf_from_slice(bytes_a)?;
    let doc_b = load_lopdf_from_slice(bytes_b)?;
    let pages_a = ordered_page_ids(&doc_a)?.len();
    let pages_b = ordered_page_ids(&doc_b)?.len();
    let max_pages = pages_a.max(pages_b);

    let mut page_diffs = Vec::with_capacity(max_pages);
    let mut total_added = 0usize;
    let mut total_removed = 0usize;

    for idx in 0..max_pages {
        let text_a = if idx < pages_a {
            doc_a.extract_text(&[(idx + 1) as u32]).unwrap_or_default()
        } else {
            String::new()
        };
        let text_b = if idx < pages_b {
            doc_b.extract_text(&[(idx + 1) as u32]).unwrap_or_default()
        } else {
            String::new()
        };
        let lines_a = normalize_diff_lines(&text_a);
        let lines_b = normalize_diff_lines(&text_b);
        let (added, removed, unchanged_count) = diff_lines_lcs(&lines_a, &lines_b);
        total_added += added.len();
        total_removed += removed.len();
        page_diffs.push(PageDiff {
            page: idx + 1,
            added,
            removed,
            unchanged_count,
        });
    }

    Ok(PdfDiffReport {
        path_a,
        path_b,
        pages_a,
        pages_b,
        page_diffs,
        total_added,
        total_removed,
    })
}

// ---------------------------------------------------------------------------
// 2. PDF AcroForm Alan Okuma, Doldurma ve Düzleştirme (Form Doldur)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormFieldKind {
    Text,
    Checkbox,
    Radio,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PdfFormField {
    pub obj_id: (u32, u16),
    pub page_index: usize,
    pub name: String,
    pub kind: FormFieldKind,
    pub value: String,
    pub checked: bool,
    pub rect: [f32; 4],
}

fn resolve_field_attr<'a>(
    doc: &'a Document,
    start_dict: &'a lopdf::Dictionary,
    key: &[u8],
) -> Option<&'a Object> {
    if let Ok(v) = start_dict.get(key) {
        return Some(deref_obj(doc, v));
    }
    let mut visited = std::collections::HashSet::new();
    let mut cur_parent = start_dict.get(b"Parent").and_then(Object::as_reference).ok();
    for _ in 0..16 {
        let pid = cur_parent?;
        if !visited.insert(pid) {
            break;
        }
        let pdict = doc.get_object(pid).and_then(Object::as_dict).ok()?;
        if let Ok(v) = pdict.get(key) {
            return Some(deref_obj(doc, v));
        }
        cur_parent = pdict.get(b"Parent").and_then(Object::as_reference).ok();
    }
    None
}

fn resolve_full_field_name(doc: &Document, start_dict: &lopdf::Dictionary) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Ok(t_obj) = start_dict.get(b"T") {
        if let Ok(s) = deref_obj(doc, t_obj).as_str() {
            let decoded = decode_pdf_text_string(s).trim().to_string();
            if !decoded.is_empty() {
                parts.push(decoded);
            }
        }
    }
    let mut visited = std::collections::HashSet::new();
    let mut cur_parent = start_dict.get(b"Parent").and_then(Object::as_reference).ok();
    for _ in 0..16 {
        let Some(pid) = cur_parent else { break };
        if !visited.insert(pid) {
            break;
        }
        let Ok(pdict) = doc.get_object(pid).and_then(Object::as_dict) else {
            break;
        };
        if let Ok(t_obj) = pdict.get(b"T") {
            if let Ok(s) = deref_obj(doc, t_obj).as_str() {
                let decoded = decode_pdf_text_string(s).trim().to_string();
                if !decoded.is_empty() {
                    parts.push(decoded);
                }
            }
        }
        cur_parent = pdict.get(b"Parent").and_then(Object::as_reference).ok();
    }
    parts.reverse();
    parts.join(".")
}

fn find_field_parent_id(doc: &Document, start_oid: ObjectId) -> Option<ObjectId> {
    let start_dict = doc.get_object(start_oid).and_then(Object::as_dict).ok()?;
    let mut visited = std::collections::HashSet::new();
    visited.insert(start_oid);
    let mut cur_parent = start_dict.get(b"Parent").and_then(Object::as_reference).ok();
    for _ in 0..16 {
        let pid = cur_parent?;
        if !visited.insert(pid) {
            break;
        }
        let pdict = doc.get_object(pid).and_then(Object::as_dict).ok()?;
        if pdict.has(b"FT") || pdict.has(b"T") || pdict.has(b"V") {
            return Some(pid);
        }
        cur_parent = pdict.get(b"Parent").and_then(Object::as_reference).ok();
    }
    None
}

fn parse_acroform_widget(
    doc: &Document,
    oid: ObjectId,
    fallback_page: usize,
    page_map: &HashMap<ObjectId, usize>,
) -> Option<PdfFormField> {
    let dict = doc.get_object(oid).and_then(Object::as_dict).ok()?;
    let ft_name = resolve_field_attr(doc, dict, b"FT")?.as_name().ok()?;
    let kind = match ft_name {
        b"Tx" => FormFieldKind::Text,
        b"Btn" => {
            // Pushbutton (bit 17 -> 1 << 16) alanlarını atla; Radio (bit 16 -> 1 << 15) ve Checkbox ayır
            let ff = resolve_field_attr(doc, dict, b"Ff")
                .and_then(|o| o.as_i64().ok())
                .unwrap_or(0);
            if (ff & (1 << 16)) != 0 {
                return None;
            }
            if (ff & (1 << 15)) != 0 {
                FormFieldKind::Radio
            } else {
                FormFieldKind::Checkbox
            }
        }
        _ => return None,
    };

    let rect = dict
        .get(b"Rect")
        .ok()
        .and_then(|r| parse_rect_array_doc(doc, r))
        .unwrap_or([0.0, 0.0, 120.0, 20.0]);

    let page_index = dict
        .get(b"P")
        .ok()
        .and_then(|o| o.as_reference().ok())
        .and_then(|pid| page_map.get(&pid).copied())
        .unwrap_or(fallback_page);

    let mut name = resolve_full_field_name(doc, dict);
    if name.is_empty() {
        name = format!("Alan_{}", oid.0);
    }

    let (value, checked) = match kind {
        FormFieldKind::Text => {
            let v = resolve_field_attr(doc, dict, b"V")
                .and_then(|o| o.as_str().ok())
                .map(decode_pdf_text_string)
                .unwrap_or_default();
            (v, false)
        }
        FormFieldKind::Checkbox | FormFieldKind::Radio => {
            // Önce widget'ın kendi `/AS` durumuna bak; yalnızca yoksa miras `/V` değerini kullan
            let own_as = dict
                .get(b"AS")
                .ok()
                .and_then(|o| deref_obj(doc, o).as_name().ok())
                .map(|n| String::from_utf8_lossy(n).to_string());
            let state_name = if let Some(as_name) = own_as {
                as_name
            } else if kind == FormFieldKind::Radio {
                let on_name =
                    String::from_utf8_lossy(&detect_checkbox_on_name(doc, oid)).to_string();
                let parent_v = resolve_field_attr(doc, dict, b"V")
                    .and_then(|o| o.as_name().ok())
                    .map(|n| String::from_utf8_lossy(n).to_string())
                    .unwrap_or_else(|| "Off".to_string());
                if !parent_v.eq_ignore_ascii_case("Off") && parent_v == on_name {
                    on_name
                } else {
                    "Off".to_string()
                }
            } else {
                resolve_field_attr(doc, dict, b"V")
                    .and_then(|o| o.as_name().ok())
                    .map(|n| String::from_utf8_lossy(n).to_string())
                    .unwrap_or_else(|| "Off".to_string())
            };
            let is_checked = !state_name.is_empty() && !state_name.eq_ignore_ascii_case("Off");
            (state_name, is_checked)
        }
    };

    Some(PdfFormField {
        obj_id: oid,
        page_index,
        name,
        kind,
        value,
        checked,
        rect,
    })
}

fn collect_acroform_tree_fields(
    doc: &Document,
    field_ids: &[Object],
    depth: usize,
    page_map: &HashMap<ObjectId, usize>,
    seen: &mut std::collections::HashSet<ObjectId>,
    out: &mut Vec<PdfFormField>,
) {
    if depth > 16 {
        return;
    }
    for item in field_ids {
        let Ok(oid) = item.as_reference() else {
            continue;
        };
        let Ok(dict) = doc.get_object(oid).and_then(Object::as_dict) else {
            continue;
        };
        if let Ok(kids_obj) = dict.get(b"Kids") {
            if let Ok(kids) = deref_obj(doc, kids_obj).as_array() {
                if !kids.is_empty() {
                    collect_acroform_tree_fields(doc, kids, depth + 1, page_map, seen, out);
                    continue;
                }
            }
        }
        if !seen.contains(&oid) {
            if let Some(f) = parse_acroform_widget(doc, oid, 0, page_map) {
                seen.insert(oid);
                out.push(f);
            }
        }
    }
}

/// PDF dosyasındaki AcroForm metin (`/Tx`) ve onay kutusu (`/Btn`) alanlarını çıkarır.
#[allow(dead_code)]
pub fn extract_form_fields(path: &Path) -> Result<Vec<PdfFormField>, String> {
    if !path.is_file() {
        return Err(format!("PDF dosyası bulunamadı: {}", path.display()));
    }
    let raw = std::fs::read(path)
        .map_err(|e| format!("PDF dosyası okunamadı ({}): {}", path.display(), e))?;
    extract_form_fields_from_slice(&raw)
}

pub fn extract_form_fields_from_slice(raw: &[u8]) -> Result<Vec<PdfFormField>, String> {
    let doc = load_lopdf_from_slice(raw)?;
    let page_ids = ordered_page_ids(&doc)?;
    let page_map: HashMap<ObjectId, usize> = page_ids
        .iter()
        .enumerate()
        .map(|(i, &pid)| (pid, i))
        .collect();

    let mut seen = std::collections::HashSet::new();
    let mut fields = Vec::new();

    // 1) Sayfa `/Annots` dizilerini tara (kesin sayfa numarası + /Widget konumu için)
    for (page_idx, &pid) in page_ids.iter().enumerate() {
        let Ok(pdict) = doc.get_object(pid).and_then(Object::as_dict) else {
            continue;
        };
        let Ok(annots_obj) = pdict.get(b"Annots") else {
            continue;
        };
        let Ok(annots) = deref_obj(&doc, annots_obj).as_array() else {
            continue;
        };
        for item in annots {
            let Ok(aid) = item.as_reference() else {
                continue;
            };
            if seen.contains(&aid) {
                continue;
            }
            let Ok(adict) = doc.get_object(aid).and_then(Object::as_dict) else {
                continue;
            };
            let is_widget = adict
                .get(b"Subtype")
                .ok()
                .and_then(|o| deref_obj(&doc, o).as_name().ok())
                .map(|n| n == b"Widget")
                .unwrap_or(false);
            if !is_widget {
                continue;
            }
            if let Some(f) = parse_acroform_widget(&doc, aid, page_idx, &page_map) {
                seen.insert(aid);
                fields.push(f);
            }
        }
    }

    // 2) Katalog `/AcroForm /Fields` ağacındaki ek alanları tara
    if let Ok(root_id) = doc.trailer.get(b"Root").and_then(Object::as_reference) {
        if let Ok(cat) = doc.get_object(root_id).and_then(Object::as_dict) {
            if let Ok(af_obj) = cat.get(b"AcroForm") {
                if let Some(af_dict) = resolve_dict_from_obj(&doc, af_obj) {
                    if let Ok(f_obj) = af_dict.get(b"Fields") {
                        if let Ok(arr) = deref_obj(&doc, f_obj).as_array() {
                            collect_acroform_tree_fields(
                                &doc,
                                arr,
                                0,
                                &page_map,
                                &mut seen,
                                &mut fields,
                            );
                        }
                    }
                }
            }
        }
    }

    Ok(fields)
}

fn detect_checkbox_on_name(doc: &Document, oid: ObjectId) -> Vec<u8> {
    if let Ok(dict) = doc.get_object(oid).and_then(Object::as_dict) {
        if let Ok(ap_obj) = dict.get(b"AP") {
            if let Some(ap_dict) = resolve_dict_from_obj(doc, ap_obj) {
                if let Ok(n_obj) = ap_dict.get(b"N") {
                    if let Some(n_dict) = resolve_dict_from_obj(doc, n_obj) {
                        for (k, _) in n_dict.iter() {
                            if k != b"Off" {
                                return k.clone();
                            }
                        }
                    }
                }
            }
        }
    }
    b"Yes".to_vec()
}

fn map_box_uv(pdf_box: [f32; 4], rot: i32, u: f32, v: f32) -> (f32, f32) {
    let [x0, y0, x1, y1] = pdf_box;
    let rw = x1 - x0;
    let rh = y1 - y0;
    match rot {
        90 => (x1 - v * rw, y0 + u * rh),
        180 => (x1 - u * rw, y1 - v * rh),
        270 => (x0 + v * rw, y1 - u * rh),
        _ => (x0 + u * rw, y0 + v * rh),
    }
}

fn build_text_appearance_stream(
    doc: &mut Document,
    font_id: ObjectId,
    rect: [f32; 4],
    value: &str,
) -> Result<ObjectId, String> {
    let rw = (rect[2] - rect[0]).abs().max(8.0);
    let rh = (rect[3] - rect[1]).abs().max(8.0);
    let mut ops: Vec<Operation> = Vec::new();
    ops.push(Operation::new("BMC", vec![Object::Name(b"Tx".to_vec())]));
    ops.push(Operation::new("q", vec![]));
    ops.push(Operation::new(
        "re",
        vec![0.0_f32.into(), 0.0_f32.into(), rw.into(), rh.into()],
    ));
    ops.push(Operation::new("W", vec![]));
    ops.push(Operation::new("n", vec![]));

    let trimmed = value.trim_matches('\r');
    if !trimmed.is_empty() {
        let lines: Vec<&str> = trimmed.split('\n').collect();
        let font_sz = if lines.len() <= 1 {
            (rh * 0.60).clamp(7.0, 14.0)
        } else {
            ((rh / (lines.len() as f32 * 1.25)).min(12.0)).clamp(6.5, 12.0)
        };
        let leading = font_sz * 1.22;
        let tx = 2.5_f32;
        let ty = if lines.len() <= 1 {
            ((rh - font_sz) * 0.5).max(1.5) + font_sz * 0.14
        } else {
            (rh - font_sz - 2.0).max(1.5)
        };

        ops.push(Operation::new(
            "rg",
            vec![0.07_f32.into(), 0.09_f32.into(), 0.15_f32.into()],
        ));
        ops.push(Operation::new("BT", vec![]));
        ops.push(Operation::new(
            "Tf",
            vec![Object::Name(b"F1".to_vec()), font_sz.into()],
        ));
        ops.push(Operation::new("TL", vec![leading.into()]));
        ops.push(Operation::new("Td", vec![tx.into(), ty.into()]));
        for (i, line) in lines.iter().enumerate() {
            let encoded = encode_cp1254_turkish(line.trim_end_matches('\r'));
            if i == 0 {
                ops.push(Operation::new("Tj", vec![Object::string_literal(encoded)]));
            } else {
                ops.push(Operation::new("'", vec![Object::string_literal(encoded)]));
            }
        }
        ops.push(Operation::new("ET", vec![]));
    }
    ops.push(Operation::new("Q", vec![]));
    ops.push(Operation::new("EMC", vec![]));

    let bytes = Content { operations: ops }
        .encode()
        .map_err(|e| format!("Form görünüm akışı kodlanamadı: {}", e))?;
    let mut stream = Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "FormType" => 1,
            "BBox" => vec![0.0_f32.into(), 0.0_f32.into(), rw.into(), rh.into()],
            "Resources" => dictionary! {
                "Font" => dictionary! {
                    "F1" => Object::Reference(font_id),
                },
            },
        },
        bytes,
    );
    let _ = stream.compress();
    Ok(doc.add_object(stream))
}

fn build_button_appearance_stream(
    doc: &mut Document,
    rect: [f32; 4],
    is_radio: bool,
    checked: bool,
) -> Result<ObjectId, String> {
    let rw = (rect[2] - rect[0]).abs().max(8.0);
    let rh = (rect[3] - rect[1]).abs().max(8.0);
    let mut ops: Vec<Operation> = Vec::new();
    ops.push(Operation::new("q", vec![]));
    ops.push(Operation::new(
        "RG",
        vec![0.32_f32.into(), 0.37_f32.into(), 0.45_f32.into()],
    ));
    ops.push(Operation::new("w", vec![0.9_f32.into()]));
    ops.push(Operation::new(
        "re",
        vec![0.5_f32.into(), 0.5_f32.into(), (rw - 1.0).max(2.0).into(), (rh - 1.0).max(2.0).into()],
    ));
    ops.push(Operation::new("S", vec![]));
    if checked {
        if is_radio {
            ops.push(Operation::new(
                "rg",
                vec![0.06_f32.into(), 0.42_f32.into(), 0.22_f32.into()],
            ));
            ops.push(Operation::new(
                "re",
                vec![
                    (rw * 0.26).into(),
                    (rh * 0.26).into(),
                    (rw * 0.48).into(),
                    (rh * 0.48).into(),
                ],
            ));
            ops.push(Operation::new("f", vec![]));
        } else {
            let lw = (rw.min(rh) * 0.15).clamp(1.2, 2.8);
            ops.push(Operation::new(
                "RG",
                vec![0.06_f32.into(), 0.42_f32.into(), 0.22_f32.into()],
            ));
            ops.push(Operation::new("w", vec![lw.into()]));
            ops.push(Operation::new("J", vec![1.into()]));
            ops.push(Operation::new("j", vec![1.into()]));
            ops.push(Operation::new(
                "m",
                vec![(rw * 0.18).into(), (rh * 0.48).into()],
            ));
            ops.push(Operation::new(
                "l",
                vec![(rw * 0.42).into(), (rh * 0.22).into()],
            ));
            ops.push(Operation::new(
                "l",
                vec![(rw * 0.84).into(), (rh * 0.78).into()],
            ));
            ops.push(Operation::new("S", vec![]));
        }
    }
    ops.push(Operation::new("Q", vec![]));

    let bytes = Content { operations: ops }
        .encode()
        .map_err(|e| format!("Onay kutusu görünüm akışı kodlanamadı: {}", e))?;
    let mut stream = Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "FormType" => 1,
            "BBox" => vec![0.0_f32.into(), 0.0_f32.into(), rw.into(), rh.into()],
        },
        bytes,
    );
    let _ = stream.compress();
    Ok(doc.add_object(stream))
}

fn widget_has_ap_n_dict(doc: &Document, oid: ObjectId) -> bool {
    let Ok(d) = doc.get_object(oid).and_then(Object::as_dict) else {
        return false;
    };
    let Ok(ap_obj) = d.get(b"AP") else {
        return false;
    };
    let Some(ap) = resolve_dict_from_obj(doc, ap_obj) else {
        return false;
    };
    let Ok(n_obj) = ap.get(b"N") else {
        return false;
    };
    resolve_dict_from_obj(doc, n_obj)
        .map(|n| !n.is_empty())
        .unwrap_or(false)
}

/// AcroForm alanlarını bellek içi PDF baytlarına yazar.
/// - `flatten == false`: `/V`, `/AS`, gerçek `/AP /N` Form XObject görünüm akışı ve
///   `/AcroForm /NeedAppearances true` güncellenir (düzenlenebilir + tüm görüntüleyicilerde görünür).
/// - `flatten == true`: Metin/onay işareti doğrudan sayfa içerik akışına (`BT ... Tj ET` + vektör tik)
///   sayfa dönüşüne (`/Rotate`) ve çok satırlı `\n` metne duyarlı biçimde çizilir;
///   tüm `/Widget` ek açıklamaları ve `/AcroForm` sözlüğü kaldırılır (salt-okunur!).
pub fn fill_form_in_slice(
    raw: &[u8],
    fields: &[PdfFormField],
    flatten: bool,
) -> Result<Vec<u8>, String> {
    let mut doc = load_lopdf_from_slice(raw)?;
    let page_ids = ordered_page_ids(&doc)?;

    if !flatten {
        let mut ap_font_id: Option<ObjectId> = None;

        // Radyo buton gruplarında seçili kardeşi önceden topla ki seçili olmayan kardeş parent `/V`'yi ezemesin!
        let mut radio_parent_selected: HashMap<ObjectId, Option<Vec<u8>>> = HashMap::new();
        for field in fields {
            if field.kind == FormFieldKind::Radio {
                if let Some(pid) = find_field_parent_id(&doc, field.obj_id) {
                    let entry = radio_parent_selected.entry(pid).or_insert(None);
                    if field.checked {
                        *entry = Some(detect_checkbox_on_name(&doc, field.obj_id));
                    }
                }
            }
        }

        for field in fields {
            let oid: ObjectId = field.obj_id;
            let parent_id = find_field_parent_id(&doc, oid);

            match field.kind {
                FormFieldKind::Text => {
                    let font_id = *ap_font_id.get_or_insert_with(|| build_turkish_helvetica_font(&mut doc));
                    let val_obj = if field.value.is_ascii() {
                        Object::string_literal(field.value.as_bytes().to_vec())
                    } else {
                        Object::string_literal(encode_utf16be_pdf(&field.value))
                    };
                    let ap_id = build_text_appearance_stream(&mut doc, font_id, field.rect, &field.value)?;
                    if let Ok(d) = doc.get_object_mut(oid).and_then(Object::as_dict_mut) {
                        d.set("V", val_obj.clone());
                        d.set(
                            "AP",
                            dictionary! {
                                "N" => Object::Reference(ap_id),
                            },
                        );
                    }
                    if let Some(pid) = parent_id {
                        if let Ok(pd) = doc.get_object_mut(pid).and_then(Object::as_dict_mut) {
                            pd.set("V", val_obj);
                        }
                    }
                }
                FormFieldKind::Checkbox => {
                    let on_name = detect_checkbox_on_name(&doc, oid);
                    let state = if field.checked {
                        on_name.clone()
                    } else {
                        b"Off".to_vec()
                    };
                    if !widget_has_ap_n_dict(&doc, oid) {
                        let on_ap =
                            build_button_appearance_stream(&mut doc, field.rect, false, true)?;
                        let off_ap =
                            build_button_appearance_stream(&mut doc, field.rect, false, false)?;
                        let mut n_dict = lopdf::Dictionary::new();
                        n_dict.set(on_name.clone(), Object::Reference(on_ap));
                        n_dict.set(b"Off".to_vec(), Object::Reference(off_ap));
                        if let Ok(d) = doc.get_object_mut(oid).and_then(Object::as_dict_mut) {
                            d.set("AP", dictionary! { "N" => Object::Dictionary(n_dict) });
                        }
                    }
                    if let Ok(d) = doc.get_object_mut(oid).and_then(Object::as_dict_mut) {
                        d.set("V", Object::Name(state.clone()));
                        d.set("AS", Object::Name(state.clone()));
                    }
                    if let Some(pid) = parent_id {
                        if let Ok(pd) = doc.get_object_mut(pid).and_then(Object::as_dict_mut) {
                            pd.set("V", Object::Name(state));
                        }
                    }
                }
                FormFieldKind::Radio => {
                    let on_name = detect_checkbox_on_name(&doc, oid);
                    let state = if field.checked {
                        on_name.clone()
                    } else {
                        b"Off".to_vec()
                    };
                    if !widget_has_ap_n_dict(&doc, oid) {
                        let on_ap =
                            build_button_appearance_stream(&mut doc, field.rect, true, true)?;
                        let off_ap =
                            build_button_appearance_stream(&mut doc, field.rect, true, false)?;
                        let mut n_dict = lopdf::Dictionary::new();
                        n_dict.set(on_name.clone(), Object::Reference(on_ap));
                        n_dict.set(b"Off".to_vec(), Object::Reference(off_ap));
                        if let Ok(d) = doc.get_object_mut(oid).and_then(Object::as_dict_mut) {
                            d.set("AP", dictionary! { "N" => Object::Dictionary(n_dict) });
                        }
                    }
                    if let Ok(d) = doc.get_object_mut(oid).and_then(Object::as_dict_mut) {
                        d.set("AS", Object::Name(state.clone()));
                        if parent_id.is_none() {
                            d.set("V", Object::Name(state));
                        }
                    }
                }
            }
        }

        // Radyo buton gruplarının üst `/V` değerini tek seferde (kardeş ezmesi olmadan) yaz
        for (pid, chosen) in radio_parent_selected {
            let parent_state = chosen.unwrap_or_else(|| b"Off".to_vec());
            if let Ok(pd) = doc.get_object_mut(pid).and_then(Object::as_dict_mut) {
                pd.set("V", Object::Name(parent_state));
            }
        }

        // `/AcroForm /NeedAppearances true` ayarla (hem dolaylı referans hem doğrudan sözlük desteği)
        if let Ok(root_id) = doc.trailer.get(b"Root").and_then(Object::as_reference) {
            let af_ref = doc
                .get_object(root_id)
                .and_then(Object::as_dict)
                .ok()
                .and_then(|c| c.get(b"AcroForm").and_then(Object::as_reference).ok());
            if let Some(af_id) = af_ref {
                if let Ok(af_dict) = doc.get_object_mut(af_id).and_then(Object::as_dict_mut) {
                    af_dict.set("NeedAppearances", Object::Boolean(true));
                }
            } else if let Ok(cat) = doc.get_object_mut(root_id).and_then(Object::as_dict_mut) {
                if let Ok(Object::Dictionary(ref mut af_dict)) = cat.get_mut(b"AcroForm") {
                    af_dict.set("NeedAppearances", Object::Boolean(true));
                }
            }
        }

        return save_doc_to_bytes(&mut doc);
    }

    // Düzleştirme (`flatten == true`): alan değerlerini doğrudan sayfa içerik akışına işle!
    let mut by_page: BTreeMap<usize, Vec<&PdfFormField>> = BTreeMap::new();
    for field in fields {
        by_page.entry(field.page_index).or_default().push(field);
    }

    for (page_idx, page_fields) in by_page {
        let Some(&pid) = page_ids.get(page_idx) else {
            continue;
        };
        let font_name = ensure_turkish_helvetica_font(&mut doc, pid)?;
        let rot = ((get_page_rotation(&doc, pid) % 360) + 360) % 360;
        let mut ops: Vec<Operation> = Vec::new();

        for field in page_fields {
            let [x0, y0, x1, y1] = field.rect;
            let min_x = x0.min(x1);
            let max_x = x0.max(x1);
            let min_y = y0.min(y1);
            let max_y = y0.max(y1);
            let rw = (max_x - min_x).max(8.0);
            let rh = (max_y - min_y).max(8.0);
            let pdf_box = [min_x, min_y, min_x + rw, min_y + rh];

            match field.kind {
                FormFieldKind::Text => {
                    let trimmed = field.value.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let lines: Vec<&str> = trimmed.split('\n').collect();
                    let vis_h = if rot == 90 || rot == 270 { rw } else { rh };
                    let font_sz = if lines.len() <= 1 {
                        (vis_h * 0.62).clamp(7.0, 14.0)
                    } else {
                        ((vis_h / (lines.len() as f32 * 1.25)).min(12.0)).clamp(6.5, 12.0)
                    };
                    let leading = font_sz * 1.22;
                    let (tx, ty, a, b, c, d) = upright_text_matrix(pdf_box, font_sz, rot);

                    ops.push(Operation::new("q", vec![]));
                    ops.push(Operation::new(
                        "rg",
                        vec![0.07_f32.into(), 0.09_f32.into(), 0.15_f32.into()],
                    ));
                    ops.push(Operation::new("BT", vec![]));
                    ops.push(Operation::new(
                        "Tf",
                        vec![Object::Name(font_name.as_bytes().to_vec()), font_sz.into()],
                    ));
                    ops.push(Operation::new("TL", vec![leading.into()]));
                    ops.push(Operation::new(
                        "Tm",
                        vec![a.into(), b.into(), c.into(), d.into(), tx.into(), ty.into()],
                    ));
                    for (li, line) in lines.iter().enumerate() {
                        let encoded = encode_cp1254_turkish(line.trim_end_matches('\r'));
                        if li == 0 {
                            ops.push(Operation::new("Tj", vec![Object::string_literal(encoded)]));
                        } else {
                            ops.push(Operation::new("'", vec![Object::string_literal(encoded)]));
                        }
                    }
                    ops.push(Operation::new("ET", vec![]));
                    ops.push(Operation::new("Q", vec![]));
                }
                FormFieldKind::Checkbox => {
                    // Temiz onay kutusu çerçevesi + seçiliyse sayfa dönüşüne duyarlı vektör tik işareti
                    ops.push(Operation::new("q", vec![]));
                    ops.push(Operation::new(
                        "RG",
                        vec![0.32_f32.into(), 0.37_f32.into(), 0.45_f32.into()],
                    ));
                    ops.push(Operation::new("w", vec![0.9_f32.into()]));
                    ops.push(Operation::new(
                        "re",
                        vec![min_x.into(), min_y.into(), rw.into(), rh.into()],
                    ));
                    ops.push(Operation::new("S", vec![]));
                    if field.checked {
                        let lw = (rw.min(rh) * 0.15).clamp(1.2, 2.8);
                        let p0 = map_box_uv(pdf_box, rot, 0.18, 0.48);
                        let p1 = map_box_uv(pdf_box, rot, 0.42, 0.22);
                        let p2 = map_box_uv(pdf_box, rot, 0.84, 0.78);
                        ops.push(Operation::new(
                            "RG",
                            vec![0.06_f32.into(), 0.42_f32.into(), 0.22_f32.into()],
                        ));
                        ops.push(Operation::new("w", vec![lw.into()]));
                        ops.push(Operation::new("J", vec![1.into()]));
                        ops.push(Operation::new("j", vec![1.into()]));
                        ops.push(Operation::new("m", vec![p0.0.into(), p0.1.into()]));
                        ops.push(Operation::new("l", vec![p1.0.into(), p1.1.into()]));
                        ops.push(Operation::new("l", vec![p2.0.into(), p2.1.into()]));
                        ops.push(Operation::new("S", vec![]));
                    }
                    ops.push(Operation::new("Q", vec![]));
                }
                FormFieldKind::Radio => {
                    ops.push(Operation::new("q", vec![]));
                    ops.push(Operation::new(
                        "RG",
                        vec![0.32_f32.into(), 0.37_f32.into(), 0.45_f32.into()],
                    ));
                    ops.push(Operation::new("w", vec![0.9_f32.into()]));
                    ops.push(Operation::new(
                        "re",
                        vec![min_x.into(), min_y.into(), rw.into(), rh.into()],
                    ));
                    ops.push(Operation::new("S", vec![]));
                    if field.checked {
                        let c0 = map_box_uv(pdf_box, rot, 0.26, 0.26);
                        let c1 = map_box_uv(pdf_box, rot, 0.74, 0.74);
                        let ix = c0.0.min(c1.0);
                        let iy = c0.1.min(c1.1);
                        let iw = (c1.0 - c0.0).abs().max(2.0);
                        let ih = (c1.1 - c0.1).abs().max(2.0);
                        ops.push(Operation::new(
                            "rg",
                            vec![0.06_f32.into(), 0.42_f32.into(), 0.22_f32.into()],
                        ));
                        ops.push(Operation::new(
                            "re",
                            vec![ix.into(), iy.into(), iw.into(), ih.into()],
                        ));
                        ops.push(Operation::new("f", vec![]));
                    }
                    ops.push(Operation::new("Q", vec![]));
                }
            }
        }

        if !ops.is_empty() {
            append_page_operations(&mut doc, pid, ops)?;
        }
    }

    // Tüm sayfalardan `/Widget` ek açıklamalarını temizle (yapışkan notlar korunur)
    for &pid in &page_ids {
        let kept_annots: Option<Vec<Object>> = {
            let Ok(pdict) = doc.get_object(pid).and_then(Object::as_dict) else {
                continue;
            };
            let Ok(annots_obj) = pdict.get(b"Annots") else {
                continue;
            };
            let Ok(arr) = deref_obj(&doc, annots_obj).as_array() else {
                continue;
            };
            let mut kept = Vec::new();
            for item in arr {
                let is_widget = match item {
                    Object::Reference(aid) => doc
                        .get_object(*aid)
                        .and_then(Object::as_dict)
                        .ok()
                        .and_then(|d| d.get(b"Subtype").ok())
                        .and_then(|o| deref_obj(&doc, o).as_name().ok())
                        .map(|n| n == b"Widget")
                        .unwrap_or(false),
                    Object::Dictionary(d) => d
                        .get(b"Subtype")
                        .ok()
                        .and_then(|o| deref_obj(&doc, o).as_name().ok())
                        .map(|n| n == b"Widget")
                        .unwrap_or(false),
                    _ => false,
                };
                if !is_widget {
                    kept.push(item.clone());
                }
            }
            Some(kept)
        };
        if let Some(kept) = kept_annots {
            if let Ok(pdict) = doc.get_object_mut(pid).and_then(Object::as_dict_mut) {
                if kept.is_empty() {
                    pdict.remove(b"Annots");
                } else {
                    pdict.set("Annots", Object::Array(kept));
                }
            }
        }
    }

    // Katalogdan `/AcroForm` sözlüğünü tamamen kaldır
    if let Ok(root_id) = doc.trailer.get(b"Root").and_then(Object::as_reference) {
        if let Ok(cat) = doc.get_object_mut(root_id).and_then(Object::as_dict_mut) {
            cat.remove(b"AcroForm");
        }
    }
    doc.prune_objects();

    save_doc_to_bytes(&mut doc)
}

/// AcroForm alanlarını doldurup `dst` yoluna atomik olarak kaydeder.
#[allow(dead_code)]
pub fn fill_and_save_form(
    src: &Path,
    dst: &Path,
    fields: &[PdfFormField],
    flatten: bool,
) -> Result<(), String> {
    if !src.is_file() {
        return Err(format!("Kaynak PDF bulunamadı: {}", src.display()));
    }
    let raw = std::fs::read(src)
        .map_err(|e| format!("Kaynak PDF okunamadı ({}): {}", src.display(), e))?;
    let out = fill_form_in_slice(&raw, fields, flatten)?;
    write_bytes_atomic(dst, &out)
}

/// Uçtan uca testler ve hızlı doğrulama için geçerli AcroForm metin & onay kutusu alanlı örnek PDF üretir.
#[allow(dead_code)]
pub fn create_sample_acroform_pdf(dst: &Path) -> Result<(), String> {
    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let page_id = doc.new_object_id();
    let font_id = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
        "Encoding" => "WinAnsiEncoding",
    });
    let res_id = doc.add_object(dictionary! {
        "Font" => dictionary! { "F1" => font_id },
    });

    // Etiketler ve form çerçeveleri
    let ops = vec![
        Operation::new("BT", vec![]),
        Operation::new("Tf", vec![Object::Name(b"F1".to_vec()), 15.0_f32.into()]),
        Operation::new("Td", vec![54.0_f32.into(), 770.0_f32.into()]),
        Operation::new(
            "Tj",
            vec![Object::string_literal(b"AnvilPress Basvuru Formu".to_vec())],
        ),
        Operation::new("ET", vec![]),
        Operation::new("BT", vec![]),
        Operation::new("Tf", vec![Object::Name(b"F1".to_vec()), 11.0_f32.into()]),
        Operation::new("Td", vec![54.0_f32.into(), 724.0_f32.into()]),
        Operation::new("Tj", vec![Object::string_literal(b"Ad Soyad:".to_vec())]),
        Operation::new("ET", vec![]),
        Operation::new("BT", vec![]),
        Operation::new("Tf", vec![Object::Name(b"F1".to_vec()), 11.0_f32.into()]),
        Operation::new("Td", vec![54.0_f32.into(), 684.0_f32.into()]),
        Operation::new("Tj", vec![Object::string_literal(b"E-posta:".to_vec())]),
        Operation::new("ET", vec![]),
        Operation::new("BT", vec![]),
        Operation::new("Tf", vec![Object::Name(b"F1".to_vec()), 11.0_f32.into()]),
        Operation::new("Td", vec![82.0_f32.into(), 644.0_f32.into()]),
        Operation::new(
            "Tj",
            vec![Object::string_literal(b"Kosullari onayliyorum".to_vec())],
        ),
        Operation::new("ET", vec![]),
        Operation::new("RG", vec![0.6_f32.into(), 0.64_f32.into(), 0.72_f32.into()]),
        Operation::new("w", vec![0.8_f32.into()]),
        Operation::new("re", vec![140.0_f32.into(), 716.0_f32.into(), 260.0_f32.into(), 22.0_f32.into()]),
        Operation::new("re", vec![140.0_f32.into(), 676.0_f32.into(), 260.0_f32.into(), 22.0_f32.into()]),
        Operation::new("re", vec![54.0_f32.into(), 640.0_f32.into(), 18.0_f32.into(), 18.0_f32.into()]),
        Operation::new("S", vec![]),
    ];
    let content_bytes = Content { operations: ops }
        .encode()
        .map_err(|e| format!("Form içeriği kodlanamadı: {}", e))?;
    let content_id = doc.add_object(Stream::new(dictionary! {}, content_bytes));

    let name_field_id = doc.add_object(dictionary! {
        "Type" => "Annot",
        "Subtype" => "Widget",
        "FT" => "Tx",
        "T" => Object::string_literal("ad_soyad"),
        "V" => Object::string_literal(""),
        "DA" => Object::string_literal("/F1 11 Tf 0 g"),
        "Rect" => vec![140.0_f32.into(), 716.0_f32.into(), 400.0_f32.into(), 738.0_f32.into()],
        "P" => page_id,
    });
    let email_field_id = doc.add_object(dictionary! {
        "Type" => "Annot",
        "Subtype" => "Widget",
        "FT" => "Tx",
        "T" => Object::string_literal("eposta"),
        "V" => Object::string_literal(""),
        "DA" => Object::string_literal("/F1 11 Tf 0 g"),
        "Rect" => vec![140.0_f32.into(), 676.0_f32.into(), 400.0_f32.into(), 698.0_f32.into()],
        "P" => page_id,
    });
    let check_field_id = doc.add_object(dictionary! {
        "Type" => "Annot",
        "Subtype" => "Widget",
        "FT" => "Btn",
        "T" => Object::string_literal("onay_kutusu"),
        "V" => Object::Name(b"Off".to_vec()),
        "AS" => Object::Name(b"Off".to_vec()),
        "Rect" => vec![54.0_f32.into(), 640.0_f32.into(), 72.0_f32.into(), 658.0_f32.into()],
        "P" => page_id,
    });

    doc.objects.insert(
        page_id,
        Object::Dictionary(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.0_f32.into(), 0.0_f32.into(), 595.0_f32.into(), 842.0_f32.into()],
            "Contents" => content_id,
            "Resources" => res_id,
            "Annots" => vec![
                Object::Reference(name_field_id),
                Object::Reference(email_field_id),
                Object::Reference(check_field_id),
            ],
        }),
    );
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => 1_i64,
        }),
    );
    let acroform_id = doc.add_object(dictionary! {
        "Fields" => vec![
            Object::Reference(name_field_id),
            Object::Reference(email_field_id),
            Object::Reference(check_field_id),
        ],
        "NeedAppearances" => Object::Boolean(true),
        "DR" => dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        },
        "DA" => Object::string_literal("/F1 11 Tf 0 g"),
    });
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
        "AcroForm" => acroform_id,
    });
    doc.trailer.set("Root", catalog_id);

    let out = save_doc_to_bytes(&mut doc)?;
    write_bytes_atomic(dst, &out)
}

// ═══════════════════════════════════════════════════════════════════════════════
// AnvilPress v1.6.0 — Gerçek Kalıcı Karartma (True Redaction), İmza & Kaşe
// Kitaplığı ve PDF Yer İmleri (/Outlines) Düzenleyici Motoru
// ═══════════════════════════════════════════════════════════════════════════════

/// Normalleştirilmiş (`0.0..=1.0`, sol-üst köşe kaynaklı `[x0, y0, x1, y1]`) karartma kutusu.
#[derive(Clone, Debug, PartialEq)]
pub struct RedactionRect {
    pub page_index: usize,
    pub norm_rect: [f32; 4],
}

/// Kalıcı karartma işlemi özet raporu.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RedactionReport {
    pub pages_modified: usize,
    pub text_ops_removed: usize,
    pub rects_drawn: usize,
}

fn boxes_intersect(a: [f32; 4], b: [f32; 4]) -> bool {
    a[0] <= b[2] && a[2] >= b[0] && a[1] <= b[3] && a[3] >= b[1]
}

fn decode_content_text_bytes(bytes: &[u8]) -> String {
    if bytes.len() >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF {
        let u16s: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&u16s);
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    bytes
        .iter()
        .map(|&b| match b {
            0x80 => '€',
            0x85 => '…',
            0x91 => '‘',
            0x92 => '’',
            0x93 => '“',
            0x94 => '”',
            0x95 => '•',
            0x96 => '–',
            0x97 => '—',
            0x99 => '™',
            other => other as char,
        })
        .collect()
}

fn fold_single_turkish_char(ch: char) -> char {
    match ch {
        'İ' | 'I' | 'ı' => 'i',
        'Ş' | 'ş' => 's',
        'Ğ' | 'ğ' => 'g',
        'Ç' | 'ç' => 'c',
        'Ö' | 'ö' => 'o',
        'Ü' | 'ü' => 'u',
        other => other.to_ascii_lowercase(),
    }
}

/// Metin içerisindeki hassas veri aralıklarını (karakter indeksleri `[start, end)`) tespit eder:
/// - 11 haneli Türk T.C. Kimlik Numaraları (`redact_tc`)
/// - `TR` ile başlayan 26 karakterlik IBAN numaraları (boşluklu veya bitişik, `redact_iban`)
/// - Kullanıcının belirttiği özel hassas kelime/kalıplar (`sensitive_patterns`)
fn find_sensitive_char_spans(
    chars: &[char],
    sensitive_patterns: &[String],
    redact_tc: bool,
    redact_iban: bool,
) -> Vec<(usize, usize)> {
    let n = chars.len();
    let mut spans: Vec<(usize, usize)> = Vec::new();

    if redact_tc {
        let mut i = 0;
        while i < n {
            if chars[i].is_ascii_digit() {
                let start = i;
                while i < n && chars[i].is_ascii_digit() {
                    i += 1;
                }
                let len = i - start;
                if len == 11 && chars[start] != '0' {
                    spans.push((start, i));
                }
            } else {
                i += 1;
            }
        }
    }

    if redact_iban {
        let mut i = 0;
        while i + 2 <= n {
            let is_tr = matches!(chars[i], 'T' | 't') && matches!(chars[i + 1], 'R' | 'r');
            let boundary_before = i == 0 || !chars[i - 1].is_ascii_alphanumeric();
            if is_tr && boundary_before {
                let mut j = i + 2;
                let mut digits = 0usize;
                let mut last_sep = false;
                while j < n && digits < 24 {
                    if chars[j].is_ascii_digit() {
                        digits += 1;
                        last_sep = false;
                        j += 1;
                    } else if (chars[j] == ' ' || chars[j] == '-') && !last_sep {
                        last_sep = true;
                        j += 1;
                    } else {
                        break;
                    }
                }
                let boundary_after = j >= n || !chars[j].is_ascii_alphanumeric();
                if digits == 24 && boundary_after {
                    spans.push((i, j));
                    i = j;
                    continue;
                }
            }
            i += 1;
        }
    }

    if !sensitive_patterns.is_empty() && n > 0 {
        let folded_text: Vec<char> = chars.iter().map(|&c| fold_single_turkish_char(c)).collect();
        for pat in sensitive_patterns {
            let trimmed = pat.trim();
            if trimmed.is_empty() {
                continue;
            }
            let folded_pat: Vec<char> = trimmed
                .chars()
                .filter(|&c| c != '\u{0307}')
                .map(fold_single_turkish_char)
                .collect();
            let plen = folded_pat.len();
            if plen == 0 || plen > folded_text.len() {
                continue;
            }
            let mut idx = 0;
            while idx + plen <= folded_text.len() {
                if folded_text[idx..idx + plen] == folded_pat[..] {
                    spans.push((idx, idx + plen));
                    idx += plen;
                } else {
                    idx += 1;
                }
            }
        }
    }

    if spans.is_empty() {
        return spans;
    }
    spans.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
    for (s, e) in spans {
        if let Some(last) = merged.last_mut() {
            if s <= last.1 {
                last.1 = last.1.max(e);
                continue;
            }
        }
        merged.push((s, e));
    }
    merged
}

fn text_span_bbox(total_mat: [f32; 6], font_size: f32, x0_local: f32, x1_local: f32) -> [f32; 4] {
    let fs = font_size.abs().max(1e-3);
    let y0_local = -0.20 * fs;
    let y1_local = 0.80 * fs;
    let corners = [
        mat_apply(total_mat, x0_local, y0_local),
        mat_apply(total_mat, x1_local, y0_local),
        mat_apply(total_mat, x0_local, y1_local),
        mat_apply(total_mat, x1_local, y1_local),
    ];
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for (cx, cy) in corners {
        min_x = min_x.min(cx);
        min_y = min_y.min(cy);
        max_x = max_x.max(cx);
        max_y = max_y.max(cy);
    }
    [min_x, min_y, max_x.max(min_x + 1.0), max_y.max(min_y + 1.0)]
}

fn is_font_winansi_writable(doc: &Document, font_dict: &lopdf::Dictionary) -> bool {
    let subtype = font_dict
        .get(b"Subtype")
        .ok()
        .and_then(|o| deref_obj(doc, o).as_name().ok());
    if !matches!(subtype, Some(b"Type1") | Some(b"TrueType") | Some(b"MMType1")) {
        return false;
    }
    if font_dict.has(b"ToUnicode") {
        return false;
    }
    match font_dict.get(b"Encoding") {
        Ok(enc_obj) => deref_obj(doc, enc_obj)
            .as_name()
            .ok()
            .map(|n| n == b"WinAnsiEncoding")
            .unwrap_or(false),
        Err(_) => !font_dict.has(b"FontDescriptor"),
    }
}

fn collect_winansi_writable_fonts(
    doc: &Document,
    res_dict: &lopdf::Dictionary,
    pid_opt: Option<ObjectId>,
) -> std::collections::HashSet<Vec<u8>> {
    let mut writable = std::collections::HashSet::new();
    if let Ok(font_obj) = res_dict.get(b"Font") {
        if let Some(font_map) = resolve_dict_from_obj(doc, font_obj) {
            for (name, fobj) in font_map.iter() {
                let fdict_opt = match fobj {
                    Object::Dictionary(d) => Some(d),
                    Object::Reference(id) => doc.get_object(*id).and_then(Object::as_dict).ok(),
                    _ => None,
                };
                if let Some(fdict) = fdict_opt {
                    if is_font_winansi_writable(doc, fdict) {
                        writable.insert(name.clone());
                    }
                }
            }
        }
    }
    if let Some(pid) = pid_opt {
        if let Ok(fonts) = doc.get_page_fonts(pid) {
            for (name, fdict) in fonts {
                if is_font_winansi_writable(doc, fdict) {
                    writable.insert(name);
                }
            }
        }
    }
    writable
}

struct DecodedRedactionOp {
    chars: Vec<(char, f32, f32)>,
    adv_x: f32,
    /// For `TJ` arrays: `(array_elem_index, char_start, char_end, x0_local, x1_local)`
    tj_elem_ranges: Vec<(usize, usize, usize, f32, f32)>,
}

fn extract_op_text_and_advance(
    op: &Operation,
    font_enc: Option<&lopdf::Encoding<'_>>,
    font_size: f32,
    horiz_scale: f32,
) -> DecodedRedactionOp {
    let fs = font_size.abs().max(1e-3);
    let hs = horiz_scale.clamp(0.01, 100.0);
    let mut chars_out: Vec<(char, f32, f32)> = Vec::new();
    let mut tj_elem_ranges: Vec<(usize, usize, usize, f32, f32)> = Vec::new();
    let mut cursor_x = 0.0_f32;

    let push_str = |s: &str, out: &mut Vec<(char, f32, f32)>, cx: &mut f32| {
        for ch in s.chars() {
            let cw = estimate_char_width_em(ch) * fs * hs;
            out.push((ch, *cx, *cx + cw));
            *cx += cw;
        }
    };

    match op.operator.as_str() {
        "Tj" | "'" => {
            if let Some(bytes) = op.operands.first().and_then(|o| o.as_str().ok()) {
                let txt = decode_text_bytes_for_search(bytes, font_enc);
                push_str(&txt, &mut chars_out, &mut cursor_x);
            }
        }
        "\"" => {
            if let Some(bytes) = op.operands.get(2).and_then(|o| o.as_str().ok()) {
                let txt = decode_text_bytes_for_search(bytes, font_enc);
                push_str(&txt, &mut chars_out, &mut cursor_x);
            }
        }
        "TJ" => {
            if let Some(Object::Array(arr)) = op.operands.first() {
                for (elem_idx, item) in arr.iter().enumerate() {
                    match item {
                        Object::String(bytes, _) => {
                            let c_start = chars_out.len();
                            let x0 = cursor_x;
                            let txt = decode_text_bytes_for_search(bytes, font_enc);
                            push_str(&txt, &mut chars_out, &mut cursor_x);
                            let c_end = chars_out.len();
                            tj_elem_ranges.push((elem_idx, c_start, c_end, x0, cursor_x));
                        }
                        Object::Real(n) => {
                            let n_val = *n as f32;
                            let delta = -(n_val / 1000.0) * fs * hs;
                            if n_val < -180.0
                                && chars_out
                                    .last()
                                    .map(|(c, _, _)| !c.is_whitespace())
                                    .unwrap_or(false)
                            {
                                chars_out.push((' ', cursor_x, cursor_x + delta));
                            }
                            cursor_x += delta;
                        }
                        Object::Integer(n) => {
                            let n_val = *n as f32;
                            let delta = -(n_val / 1000.0) * fs * hs;
                            if n_val < -180.0
                                && chars_out
                                    .last()
                                    .map(|(c, _, _)| !c.is_whitespace())
                                    .unwrap_or(false)
                            {
                                chars_out.push((' ', cursor_x, cursor_x + delta));
                            }
                            cursor_x += delta;
                        }
                        _ => {}
                    }
                }
            }
        }
        _ => {}
    }

    let adv_x = if chars_out.is_empty() {
        cursor_x
    } else {
        cursor_x.max(fs * hs * 0.25)
    };

    DecodedRedactionOp {
        chars: chars_out,
        adv_x,
        tj_elem_ranges,
    }
}

#[allow(clippy::too_many_arguments)]
fn redact_content_stream(
    doc: &mut Document,
    content_bytes: &[u8],
    res_dict: &lopdf::Dictionary,
    pid_opt: Option<ObjectId>,
    initial_ctm: [f32; 6],
    manual_boxes: &[[f32; 4]],
    sensitive_patterns: &[String],
    redact_tc: bool,
    redact_iban: bool,
    depth: usize,
    visited_forms: &mut std::collections::HashSet<ObjectId>,
    auto_boxes_out: &mut Vec<[f32; 4]>,
    report: &mut RedactionReport,
) -> Result<(Vec<Operation>, bool, Vec<(Vec<u8>, ObjectId)>), String> {
    let decoded = Content::decode_strict(content_bytes)
        .map_err(|e| format!("İçerik akışı çözümlenemedi: {}", e))?;

    let has_patterns = redact_tc
        || redact_iban
        || sensitive_patterns.iter().any(|p| !p.trim().is_empty());

    let mut new_ops: Vec<Operation> = Vec::with_capacity(decoded.operations.len() + 16);
    let mut stream_modified = false;
    let mut do_targets: Vec<(usize, ObjectId, [f32; 6], lopdf::Dictionary)> = Vec::new();

    // Pass 1: Immutable `&Document` ile yazı tipi kodlamaları + metin karartma + Form XObject tespiti
    {
        let mut font_encodings = collect_font_encodings_from_res(doc, res_dict);
        if let Some(pid) = pid_opt {
            if let Ok(fonts) = doc.get_page_fonts(pid) {
                for (name, dict) in fonts {
                    if !font_encodings.contains_key(&name) {
                        if let Ok(enc) = dict.get_font_encoding(doc) {
                            font_encodings.insert(name, enc);
                        }
                    }
                }
            }
        }
        let winansi_writable = collect_winansi_writable_fonts(doc, res_dict, pid_opt);

        let mut ctm = initial_ctm;
        let mut state_stack: Vec<([f32; 6], f32, f32, f32, Option<Vec<u8>>)> = Vec::new();
        let mut tm: [f32; 6] = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
        let mut tlm: [f32; 6] = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
        let mut font_size: f32 = 12.0;
        let mut leading: f32 = 14.4;
        let mut horiz_scale: f32 = 1.0;
        let mut cur_font: Option<Vec<u8>> = None;

        for op in decoded.operations {
            match op.operator.as_str() {
                "q" => {
                    state_stack.push((ctm, font_size, leading, horiz_scale, cur_font.clone()));
                    new_ops.push(op);
                }
                "Q" => {
                    if let Some((prev_ctm, prev_fs, prev_tl, prev_hs, prev_font)) =
                        state_stack.pop()
                    {
                        ctm = prev_ctm;
                        font_size = prev_fs;
                        leading = prev_tl;
                        horiz_scale = prev_hs;
                        cur_font = prev_font;
                    }
                    new_ops.push(op);
                }
                "cm" => {
                    if op.operands.len() >= 6 {
                        if let (Some(a), Some(b), Some(c), Some(d), Some(e), Some(f)) = (
                            obj_to_f32(&op.operands[0]),
                            obj_to_f32(&op.operands[1]),
                            obj_to_f32(&op.operands[2]),
                            obj_to_f32(&op.operands[3]),
                            obj_to_f32(&op.operands[4]),
                            obj_to_f32(&op.operands[5]),
                        ) {
                            ctm = mat_mul(ctm, [a, b, c, d, e, f]);
                        }
                    }
                    new_ops.push(op);
                }
                "BT" => {
                    tm = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
                    tlm = tm;
                    new_ops.push(op);
                }
                "ET" => {
                    new_ops.push(op);
                }
                "Tf" => {
                    if let Some(fname) = op.operands.first().and_then(|o| o.as_name().ok()) {
                        cur_font = Some(fname.to_vec());
                    }
                    if let Some(sz) = op.operands.get(1).and_then(obj_to_f32) {
                        if sz.abs() > 1e-4 {
                            font_size = sz.abs();
                            if leading <= 1e-3 {
                                leading = font_size * 1.2;
                            }
                        }
                    }
                    new_ops.push(op);
                }
                "TL" => {
                    if let Some(tl) = op.operands.first().and_then(obj_to_f32) {
                        leading = tl;
                    }
                    new_ops.push(op);
                }
                "Tz" => {
                    if let Some(tz) = op.operands.first().and_then(obj_to_f32) {
                        if tz.abs() > 1e-3 {
                            horiz_scale = (tz.abs() / 100.0).clamp(0.01, 100.0);
                        }
                    }
                    new_ops.push(op);
                }
                "Tm" => {
                    if op.operands.len() >= 6 {
                        if let (Some(a), Some(b), Some(c), Some(d), Some(e), Some(f)) = (
                            obj_to_f32(&op.operands[0]),
                            obj_to_f32(&op.operands[1]),
                            obj_to_f32(&op.operands[2]),
                            obj_to_f32(&op.operands[3]),
                            obj_to_f32(&op.operands[4]),
                            obj_to_f32(&op.operands[5]),
                        ) {
                            tm = [a, b, c, d, e, f];
                            tlm = tm;
                        }
                    }
                    new_ops.push(op);
                }
                "Td" => {
                    if op.operands.len() >= 2 {
                        if let (Some(tx), Some(ty)) =
                            (obj_to_f32(&op.operands[0]), obj_to_f32(&op.operands[1]))
                        {
                            tlm = mat_mul(tlm, [1.0, 0.0, 0.0, 1.0, tx, ty]);
                            tm = tlm;
                        }
                    }
                    new_ops.push(op);
                }
                "TD" => {
                    if op.operands.len() >= 2 {
                        if let (Some(tx), Some(ty)) =
                            (obj_to_f32(&op.operands[0]), obj_to_f32(&op.operands[1]))
                        {
                            leading = -ty;
                            tlm = mat_mul(tlm, [1.0, 0.0, 0.0, 1.0, tx, ty]);
                            tm = tlm;
                        }
                    }
                    new_ops.push(op);
                }
                "T*" => {
                    tlm = mat_mul(tlm, [1.0, 0.0, 0.0, 1.0, 0.0, -leading]);
                    tm = tlm;
                    new_ops.push(op);
                }
                "Do" if depth < 8 => {
                    if let Some(xname) = op.operands.first().and_then(|o| o.as_name().ok()) {
                        let target_opt = res_dict
                            .get(b"XObject")
                            .ok()
                            .and_then(|o| resolve_dict_from_obj(doc, o))
                            .and_then(|xd| xd.get(xname).ok().and_then(|o| o.as_reference().ok()));
                        if let Some(target_id) = target_opt {
                            if let Ok(stream) = doc.get_object(target_id).and_then(Object::as_stream) {
                                let is_form = stream
                                    .dict
                                    .get(b"Subtype")
                                    .ok()
                                    .and_then(|o| deref_obj(doc, o).as_name().ok())
                                    .map(|n| n == b"Form")
                                    .unwrap_or(false);
                                if is_form {
                                    let form_mat = stream
                                        .dict
                                        .get(b"Matrix")
                                        .ok()
                                        .and_then(|o| deref_obj(doc, o).as_array().ok())
                                        .and_then(|a| {
                                            if a.len() >= 6 {
                                                Some([
                                                    obj_to_f32(&a[0])?,
                                                    obj_to_f32(&a[1])?,
                                                    obj_to_f32(&a[2])?,
                                                    obj_to_f32(&a[3])?,
                                                    obj_to_f32(&a[4])?,
                                                    obj_to_f32(&a[5])?,
                                                ])
                                            } else {
                                                None
                                            }
                                        })
                                        .unwrap_or([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
                                    let child_res = stream
                                        .dict
                                        .get(b"Resources")
                                        .ok()
                                        .and_then(|o| resolve_dict_from_obj(doc, o))
                                        .unwrap_or_else(|| res_dict.clone());
                                    do_targets.push((
                                        new_ops.len(),
                                        target_id,
                                        mat_mul(ctm, form_mat),
                                        child_res,
                                    ));
                                }
                            }
                        }
                    }
                    new_ops.push(op);
                }
                "Tj" | "TJ" | "'" | "\"" => {
                    let is_newline_op = op.operator == "'" || op.operator == "\"";
                    if is_newline_op {
                        tlm = mat_mul(tlm, [1.0, 0.0, 0.0, 1.0, 0.0, -leading]);
                        tm = tlm;
                    }
                    let total_mat = mat_mul(ctm, tm);
                    let font_enc = cur_font.as_ref().and_then(|f| font_encodings.get(f));
                    let dec = extract_op_text_and_advance(&op, font_enc, font_size, horiz_scale);
                    let chars: Vec<char> = dec.chars.iter().map(|(c, _, _)| *c).collect();
                    let full_bbox = text_span_bbox(total_mat, font_size, 0.0, dec.adv_x);

                    let hits_manual = manual_boxes.iter().any(|&mb| boxes_intersect(full_bbox, mb));
                    if hits_manual {
                        if is_newline_op {
                            new_ops.push(Operation::new("T*", vec![]));
                        }
                        report.text_ops_removed += 1;
                        stream_modified = true;
                        tm = mat_mul(tm, [1.0, 0.0, 0.0, 1.0, dec.adv_x, 0.0]);
                        continue;
                    }

                    let spans = if has_patterns && !chars.is_empty() {
                        find_sensitive_char_spans(&chars, sensitive_patterns, redact_tc, redact_iban)
                    } else {
                        Vec::new()
                    };

                    if !spans.is_empty() {
                        let pad_local = font_size.abs().max(1e-3) * 0.08;
                        for &(s, e) in &spans {
                            let x0 = dec
                                .chars
                                .get(s)
                                .map(|(_, lx0, _)| *lx0)
                                .unwrap_or(0.0)
                                - pad_local;
                            let x1 = dec
                                .chars
                                .get(e.saturating_sub(1))
                                .map(|(_, _, lx1)| *lx1)
                                .unwrap_or(dec.adv_x)
                                + pad_local;
                            let mut sb = text_span_bbox(total_mat, font_size, x0, x1);
                            sb[1] -= 0.5;
                            sb[3] += 0.5;
                            auto_boxes_out.push(sb);
                        }

                        let is_winansi = cur_font
                            .as_ref()
                            .map(|f| winansi_writable.contains(f))
                            .unwrap_or(false);

                        report.text_ops_removed += 1;
                        stream_modified = true;

                        if is_winansi {
                            let mut cleaned: Vec<char> = chars.clone();
                            for &(s, e) in &spans {
                                for ch in cleaned.iter_mut().take(e).skip(s) {
                                    *ch = ' ';
                                }
                            }
                            let cleaned_str: String = cleaned.into_iter().collect();
                            if is_newline_op {
                                new_ops.push(Operation::new("T*", vec![]));
                            }
                            if !cleaned_str.trim().is_empty() {
                                let enc = encode_winansi_turkish_safe(&cleaned_str);
                                new_ops.push(Operation::new("Tj", vec![Object::string_literal(enc)]));
                            }
                        } else if op.operator == "TJ" {
                            // Özel kodlamalı / Identity-H yazı tipinde WinAnsi yazmadan yalnızca eşleşen TJ parçalarını güvenli düşür
                            let fs = font_size.abs().max(1e-3);
                            let hs = horiz_scale.clamp(0.01, 100.0);
                            let mut kept_arr: Vec<Object> = Vec::new();
                            let mut has_remaining_str = false;
                            if let Some(Object::Array(arr)) = op.operands.first() {
                                for (elem_idx, item) in arr.iter().enumerate() {
                                    if let Some(&(_, cs, ce, ex0, ex1)) = dec
                                        .tj_elem_ranges
                                        .iter()
                                        .find(|(idx, _, _, _, _)| *idx == elem_idx)
                                    {
                                        let overlaps = spans.iter().any(|&(s, e)| cs < e && ce > s);
                                        if overlaps {
                                            let drop_w = (ex1 - ex0).max(0.0);
                                            if drop_w > 0.0 {
                                                let kern = -(drop_w / (fs * hs)) * 1000.0;
                                                kept_arr.push(Object::Real(kern as f64));
                                                let mut eb =
                                                    text_span_bbox(total_mat, font_size, ex0, ex1);
                                                eb[1] -= 0.5;
                                                eb[3] += 0.5;
                                                auto_boxes_out.push(eb);
                                            }
                                        } else {
                                            has_remaining_str = true;
                                            kept_arr.push(item.clone());
                                        }
                                    } else {
                                        kept_arr.push(item.clone());
                                    }
                                }
                            }
                            if has_remaining_str {
                                new_ops.push(Operation::new("TJ", vec![Object::Array(kept_arr)]));
                            }
                        } else {
                            // Identity-H / özel kodlamalı tekil Tj/'/" op: bozuk WinAnsi yazmak yerine tüm op'u güvenle düşür
                            if is_newline_op {
                                new_ops.push(Operation::new("T*", vec![]));
                            }
                            auto_boxes_out.push(full_bbox);
                        }

                        tm = mat_mul(tm, [1.0, 0.0, 0.0, 1.0, dec.adv_x, 0.0]);
                        continue;
                    }

                    tm = mat_mul(tm, [1.0, 0.0, 0.0, 1.0, dec.adv_x, 0.0]);
                    new_ops.push(op);
                }
                _ => {
                    new_ops.push(op);
                }
            }
        }
    }

    // Pass 2: Form XObject (`Do`) özyinelemeli inceleme ve paylaşım güvenli klonlama
    let mut new_xobj_resources: Vec<(Vec<u8>, ObjectId)> = Vec::new();
    for (op_idx, target_id, form_ctm, child_res) in do_targets {
        if visited_forms.contains(&target_id) {
            continue;
        }
        let (orig_dict, child_bytes) = {
            let Ok(st) = doc.get_object(target_id).and_then(Object::as_stream) else {
                continue;
            };
            let bytes = st
                .decompressed_content()
                .map_err(|e| format!("Form XObject akışı açılamadı: {}", e))?;
            (st.dict.clone(), bytes)
        };

        visited_forms.insert(target_id);
        let child_res_tuple = redact_content_stream(
            doc,
            &child_bytes,
            &child_res,
            None,
            form_ctm,
            manual_boxes,
            sensitive_patterns,
            redact_tc,
            redact_iban,
            depth + 1,
            visited_forms,
            auto_boxes_out,
            report,
        );
        visited_forms.remove(&target_id);
        let (child_ops, child_modified, child_new_xobjs) = child_res_tuple?;

        if child_modified {
            let mut cloned_dict = orig_dict;
            cloned_dict.remove(b"Filter");
            cloned_dict.remove(b"DecodeParms");
            cloned_dict.remove(b"Length");
            if !child_new_xobjs.is_empty() {
                let mut res_mut = child_res.clone();
                let mut xobj_mut = res_mut
                    .get(b"XObject")
                    .ok()
                    .and_then(|o| resolve_dict_from_obj(doc, o))
                    .unwrap_or_default();
                for (cname, cid) in child_new_xobjs {
                    xobj_mut.set(cname, Object::Reference(cid));
                }
                res_mut.set("XObject", Object::Dictionary(xobj_mut));
                cloned_dict.set("Resources", Object::Dictionary(res_mut));
            }
            let encoded_child = Content {
                operations: child_ops,
            }
            .encode()
            .map_err(|e| format!("Karartılmış Form XObject kodlanamadı: {}", e))?;
            let mut cloned_stream = Stream::new(cloned_dict, encoded_child);
            let _ = cloned_stream.compress();
            let cloned_id = doc.add_object(cloned_stream);
            let unique_name = format!("AnvilRF{}", cloned_id.0).into_bytes();
            new_ops[op_idx] = Operation::new("Do", vec![Object::Name(unique_name.clone())]);
            new_xobj_resources.push((unique_name, cloned_id));
            stream_modified = true;
        }
    }

    Ok((new_ops, stream_modified, new_xobj_resources))
}

/// PDF içeriğinde gerçek kalıcı karartma uygular (ayrıntılı seçenekli bellek içi yardımcı):
/// - Sayfa içerik akışlarını ve iç içe Form XObject (`Do`) akışlarını `Content::decode` ile çözümler;
///   çözümlenemeyen akışlarda sayfayı silmek yerine açık hata döner.
/// - Yazı tipi kodlamalarını (`ToUnicode`/Encoding), tam `q/Q` + `Tz` grafik/metin durumunu ve `TJ` boşluklarını izler.
/// - `RedactionRect` ile kesişen veya `sensitive_patterns` / TC Kimlik / IBAN eşleşen metinleri
///   içerik akışından **kalıcı olarak siler/temizler** ve dengeli `q ... Q` sonrasında opak siyah kutu çizer.
/// - İstenirse `/Info` sözlüğündeki yazar/anahtar kelime üst verilerini temizler.
pub fn apply_true_redaction_to_slice_ex(
    raw: &[u8],
    rects: &[RedactionRect],
    sensitive_patterns: &[String],
    redact_tc: bool,
    redact_iban: bool,
    scrub_metadata: bool,
) -> Result<(Vec<u8>, RedactionReport), String> {
    let mut doc = load_lopdf_from_slice(raw)?;
    let page_ids = ordered_page_ids(&doc)?;
    let mut report = RedactionReport::default();

    let has_patterns = redact_tc
        || redact_iban
        || sensitive_patterns.iter().any(|p| !p.trim().is_empty());

    let mut rects_by_page: HashMap<usize, Vec<[f32; 4]>> = HashMap::new();
    for r in rects {
        if let Some(&pid) = page_ids.get(r.page_index) {
            if let Ok(pdf_box) = norm_rect_to_pdf_box(&doc, pid, r.norm_rect) {
                let rw = (pdf_box[2] - pdf_box[0]).abs();
                let rh = (pdf_box[3] - pdf_box[1]).abs();
                if rw >= 1.0 && rh >= 1.0 {
                    rects_by_page.entry(r.page_index).or_default().push(pdf_box);
                }
            }
        }
    }

    for (page_idx, &pid) in page_ids.iter().enumerate() {
        let manual_boxes = rects_by_page.get(&page_idx).cloned().unwrap_or_default();
        if manual_boxes.is_empty() && !has_patterns {
            continue;
        }

        let mut content_bytes = Vec::new();
        for cid in doc.get_page_contents(pid) {
            let stream = doc
                .get_object(cid)
                .and_then(Object::as_stream)
                .map_err(|e| {
                    format!(
                        "Sayfa {} içerik akışı okunamadı (sayfa bütünlüğü korundu): {}",
                        page_idx + 1,
                        e
                    )
                })?;
            let decoded_part = stream.decompressed_content().map_err(|e| {
                format!(
                    "Sayfa {} içerik akışı açılamadı (sayfa bütünlüğü korundu): {}",
                    page_idx + 1,
                    e
                )
            })?;
            if !content_bytes.is_empty() {
                content_bytes.push(b'\n');
            }
            content_bytes.extend_from_slice(&decoded_part);
        }
        let page_res = resolve_inherited_attr(&doc, pid, b"Resources")
            .and_then(|o| resolve_dict_from_obj(&doc, &o))
            .unwrap_or_default();

        let mut auto_boxes: Vec<[f32; 4]> = Vec::new();
        let mut visited_forms = std::collections::HashSet::new();
        let (mut new_ops, mut page_modified, new_xobjs) = redact_content_stream(
            &mut doc,
            &content_bytes,
            &page_res,
            Some(pid),
            [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            &manual_boxes,
            sensitive_patterns,
            redact_tc,
            redact_iban,
            0,
            &mut visited_forms,
            &mut auto_boxes,
            &mut report,
        )
        .map_err(|e| {
            format!(
                "Sayfa {} içerik akışı çözümlenemedi (sayfa bütünlüğü korundu): {}",
                page_idx + 1,
                e
            )
        })?;

        for (xname, xid) in new_xobjs {
            register_page_resource(&mut doc, pid, b"XObject", &xname, Object::Reference(xid))?;
        }

        let mut all_black_boxes = manual_boxes;
        all_black_boxes.extend(auto_boxes);

        if !all_black_boxes.is_empty() {
            // Orijinal akışı dengeli `q ... Q` içine al ki sızan dönüşüm/kırpma yolları karartma kutularını kaydırmasın!
            let mut wrapped_ops: Vec<Operation> =
                Vec::with_capacity(new_ops.len() + all_black_boxes.len() * 2 + 12);
            wrapped_ops.push(Operation::new("q", vec![]));
            let mut orig_q_depth: usize = 0;
            for op in new_ops {
                match op.operator.as_str() {
                    "q" => {
                        orig_q_depth += 1;
                        wrapped_ops.push(op);
                    }
                    "Q" => {
                        if orig_q_depth > 0 {
                            orig_q_depth -= 1;
                            wrapped_ops.push(op);
                        }
                    }
                    _ => wrapped_ops.push(op),
                }
            }
            for _ in 0..orig_q_depth {
                wrapped_ops.push(Operation::new("Q", vec![]));
            }
            wrapped_ops.push(Operation::new("Q", vec![]));

            wrapped_ops.push(Operation::new("q", vec![]));
            wrapped_ops.push(Operation::new(
                "rg",
                vec![0.0_f32.into(), 0.0_f32.into(), 0.0_f32.into()],
            ));
            for b in &all_black_boxes {
                let x = b[0].min(b[2]);
                let y = b[1].min(b[3]);
                let w = (b[2] - b[0]).abs().max(2.0);
                let h = (b[3] - b[1]).abs().max(2.0);
                wrapped_ops.push(Operation::new(
                    "re",
                    vec![x.into(), y.into(), w.into(), h.into()],
                ));
                wrapped_ops.push(Operation::new("f", vec![]));
                report.rects_drawn += 1;
                remove_intersecting_annots(&mut doc, pid, *b);
            }
            wrapped_ops.push(Operation::new("Q", vec![]));
            new_ops = wrapped_ops;
            page_modified = true;
        }

        if page_modified {
            let encoded = Content {
                operations: new_ops,
            }
            .encode()
            .map_err(|e| format!("Karartılmış sayfa içeriği kodlanamadı: {}", e))?;
            let mut stream = Stream::new(dictionary! {}, encoded);
            let _ = stream.compress();
            let stream_id = doc.add_object(stream);
            if let Ok(page_dict) = doc.get_object_mut(pid).and_then(Object::as_dict_mut) {
                page_dict.set("Contents", Object::Reference(stream_id));
            }
            report.pages_modified += 1;
        }
    }

    if scrub_metadata {
        if let Ok(info_obj) = doc.trailer.get(b"Info").cloned() {
            if let Some(mut info_dict) = resolve_dict_from_obj(&doc, &info_obj) {
                info_dict.remove(b"Author");
                info_dict.remove(b"Keywords");
                info_dict.remove(b"Subject");
                info_dict.remove(b"Creator");
                let info_id = doc.add_object(Object::Dictionary(info_dict));
                doc.trailer.set("Info", Object::Reference(info_id));
            }
        }
    }

    doc.prune_objects();
    let out = save_doc_to_bytes(&mut doc)?;
    Ok((out, report))
}

/// Bellek içi PDF bayt dilimi üzerinde gerçek kalıcı karartma (True Redaction) uygular.
#[allow(dead_code)]
pub fn apply_true_redaction_to_slice(
    raw: &[u8],
    rects: &[RedactionRect],
    sensitive_patterns: &[String],
    redact_tc_iban: bool,
) -> Result<(Vec<u8>, RedactionReport), String> {
    apply_true_redaction_to_slice_ex(
        raw,
        rects,
        sensitive_patterns,
        redact_tc_iban,
        redact_tc_iban,
        true,
    )
}

/// Disk üzerindeki kaynak PDF'e gerçek kalıcı karartma uygular ve hedef PDF olarak atomik kaydeder.
#[allow(dead_code)]
pub fn apply_true_redaction(
    src: &Path,
    dst: &Path,
    rects: &[RedactionRect],
    sensitive_patterns: &[String],
    redact_tc_iban: bool,
) -> Result<RedactionReport, String> {
    let raw = std::fs::read(src)
        .map_err(|e| format!("PDF okunamadı ({}): {}", src.display(), e))?;
    let (out, report) = apply_true_redaction_to_slice(&raw, rects, sensitive_patterns, redact_tc_iban)?;
    write_bytes_atomic(dst, &out)?;
    Ok(report)
}

// ─── İmza & Kaşe Kitaplığı + Tarih/Saat Damgası Motoru ───

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum StampEntryKind {
    HandwrittenSignature,
    ImportedImage,
    OfficeStamp,
}

impl StampEntryKind {
    pub fn label_tr(self) -> &'static str {
        match self {
            Self::HandwrittenSignature => "El Yazısı İmza",
            Self::ImportedImage => "İçe Aktarılan PNG",
            Self::OfficeStamp => "Ofis Kaşesi",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StampLibraryEntry {
    pub id: String,
    pub name: String,
    pub kind: StampEntryKind,
    pub file_name: String,
    pub created_at: String,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum StampPlacement {
    BottomRight,
    BottomLeft,
    BottomCenter,
    TopRight,
    Custom { x: f32, y: f32 },
}

impl StampPlacement {
    pub fn label_tr(self) -> &'static str {
        match self {
            Self::BottomRight => "Sağ Alt",
            Self::BottomLeft => "Sol Alt",
            Self::BottomCenter => "Orta Alt",
            Self::TopRight => "Sağ Üst",
            Self::Custom { .. } => "Özel X/Y",
        }
    }
}

/// Kullanıcının kalıcı imza ve kaşe kitaplığı klasörü (`%LOCALAPPDATA%\AnvilPress\stamps\`).
pub fn default_stamps_dir() -> PathBuf {
    crate::settings::local_app_data_root()
        .join("AnvilPress")
        .join("stamps")
}

/// Yerel tarih ve saati `GG.AA.YYYY HH:MM` biçiminde döndürür.
pub fn format_local_timestamp_tr() -> String {
    #[cfg(windows)]
    {
        #[repr(C)]
        struct SystemTimeWin {
            year: u16,
            month: u16,
            day_of_week: u16,
            day: u16,
            hour: u16,
            minute: u16,
            second: u16,
            milliseconds: u16,
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn GetLocalTime(lp_system_time: *mut SystemTimeWin);
        }
        let mut st = SystemTimeWin {
            year: 2026,
            month: 1,
            day_of_week: 0,
            day: 1,
            hour: 0,
            minute: 0,
            second: 0,
            milliseconds: 0,
        };
        unsafe {
            GetLocalTime(&mut st);
        }
        format!(
            "{:02}.{:02}.{:04} {:02}:{:02}",
            st.day, st.month, st.year, st.hour, st.minute
        )
    }
    #[cfg(not(windows))]
    {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let days = secs.div_euclid(86_400);
        let sod = secs.rem_euclid(86_400);
        let hour = sod / 3600;
        let minute = (sod % 3600) / 60;
        // Howard Hinnant civil_from_days
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = if m <= 2 { y + 1 } else { y };
        format!("{:02}.{:02}.{:04} {:02}:{:02}", d, m, year, hour, minute)
    }
}

pub fn format_signed_timestamp_label(ts: &str) -> String {
    format!("İmzalandı: {}", ts.trim())
}

fn is_safe_stamp_file_name(file_name: &str) -> bool {
    if file_name.is_empty()
        || file_name.contains('/')
        || file_name.contains('\\')
        || file_name.contains("..")
    {
        return false;
    }
    if !file_name.to_ascii_lowercase().ends_with(".png") {
        return false;
    }
    let mut comps = Path::new(file_name).components();
    matches!(
        (comps.next(), comps.next()),
        (Some(std::path::Component::Normal(_)), None)
    )
}

pub fn load_stamp_library_from_dir(dir: &Path) -> Vec<StampLibraryEntry> {
    let manifest = dir.join("stamps.json");
    let Ok(raw) = std::fs::read_to_string(&manifest) else {
        return Vec::new();
    };
    let mut entries: Vec<StampLibraryEntry> = serde_json::from_str(&raw).unwrap_or_default();
    entries.retain(|e| is_safe_stamp_file_name(&e.file_name) && dir.join(&e.file_name).is_file());
    entries
}

pub fn save_stamp_library_to_dir(dir: &Path, entries: &[StampLibraryEntry]) -> Result<(), String> {
    std::fs::create_dir_all(dir)
        .map_err(|e| format!("İmza kitaplığı klasörü oluşturulamadı: {}", e))?;
    let json = serde_json::to_string_pretty(entries)
        .map_err(|e| format!("İmza kitaplığı serileştirilemedi: {}", e))?;
    crate::settings::write_file_atomic(&dir.join("stamps.json"), &json)
}

pub fn add_stamp_png_to_library(
    dir: &Path,
    name: &str,
    kind: StampEntryKind,
    png_bytes: &[u8],
) -> Result<StampLibraryEntry, String> {
    let dyn_img = load_image_from_memory_safe(png_bytes)?;
    let mut normalized_png = Vec::new();
    {
        let mut cur = Cursor::new(&mut normalized_png);
        dyn_img
            .write_to(&mut cur, image::ImageFormat::Png)
            .map_err(|e| format!("PNG kaydedilemedi: {}", e))?;
    }

    std::fs::create_dir_all(dir)
        .map_err(|e| format!("İmza kitaplığı klasörü oluşturulamadı: {}", e))?;

    static STAMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let ts_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = STAMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let id = format!("stamp_{}_{}", ts_ms, seq);
    let file_name = format!("{}.png", id);
    let png_path = dir.join(&file_name);
    write_bytes_atomic(&png_path, &normalized_png)?;

    let clean_name = if name.trim().is_empty() {
        kind.label_tr().to_string()
    } else {
        name.trim().to_string()
    };
    let entry = StampLibraryEntry {
        id,
        name: clean_name,
        kind,
        file_name,
        created_at: format_local_timestamp_tr(),
    };
    let mut entries = load_stamp_library_from_dir(dir);
    entries.insert(0, entry.clone());
    if let Err(e) = save_stamp_library_to_dir(dir, &entries) {
        let _ = std::fs::remove_file(&png_path);
        return Err(e);
    }
    Ok(entry)
}

pub fn remove_stamp_from_library(dir: &Path, id: &str) -> Result<(), String> {
    let mut entries = load_stamp_library_from_dir(dir);
    let removed: Vec<StampLibraryEntry> = entries
        .iter()
        .filter(|e| e.id == id)
        .cloned()
        .collect();
    entries.retain(|e| e.id != id);
    for r in removed {
        if is_safe_stamp_file_name(&r.file_name) {
            let _ = std::fs::remove_file(dir.join(&r.file_name));
        }
    }
    save_stamp_library_to_dir(dir, &entries)
}

pub fn load_stamp_png_bytes(dir: &Path, entry: &StampLibraryEntry) -> Result<Vec<u8>, String> {
    if !is_safe_stamp_file_name(&entry.file_name) {
        return Err(format!(
            "Güvenlik ihlali: geçersiz imza dosya adı ({}).",
            entry.file_name
        ));
    }
    let p = dir.join(&entry.file_name);
    std::fs::read(&p).map_err(|e| format!("İmza görseli okunamadı ({}): {}", p.display(), e))
}

/// Seçilen konum, ölçek ve en-boy oranından normalleştirilmiş sayfa dikdörtgeni hesaplar.
pub fn compute_stamp_norm_rect(
    placement: StampPlacement,
    scale: f32,
    aspect_ratio: f32,
) -> [f32; 4] {
    let w = scale.clamp(0.08, 0.70);
    let ar = aspect_ratio.clamp(0.4, 5.0);
    // Standart A4 oranı (~0.707) hesaba katılarak görsel oran korunur
    let h = (w / ar * 0.72).clamp(0.04, 0.40);
    let margin_x = 0.055_f32;
    let margin_y = 0.065_f32;
    let (x0, y0) = match placement {
        StampPlacement::BottomRight => (1.0 - margin_x - w, 1.0 - margin_y - h),
        StampPlacement::BottomLeft => (margin_x, 1.0 - margin_y - h),
        StampPlacement::BottomCenter => ((1.0 - w) * 0.5, 1.0 - margin_y - h),
        StampPlacement::TopRight => (1.0 - margin_x - w, margin_y),
        StampPlacement::Custom { x, y } => (
            x.clamp(0.02, (0.98 - w).max(0.02)),
            y.clamp(0.02, (0.98 - h).max(0.02)),
        ),
    };
    [
        x0.clamp(0.01, 0.95),
        y0.clamp(0.01, 0.95),
        (x0 + w).clamp(0.05, 0.99),
        (y0 + h).clamp(0.05, 0.99),
    ]
}

/// İmza/kaşe PNG görselini (şeffaf alfa maskeli) ve isteğe bağlı tarih/saat damgasını doğrudan PDF sayfasına gömer.
pub fn embed_signature_or_stamp_in_slice(
    raw: &[u8],
    page_idx: usize,
    png_bytes: &[u8],
    placement: StampPlacement,
    scale: f32,
    timestamp_text: Option<&str>,
) -> Result<Vec<u8>, String> {
    let dyn_img = load_image_from_memory_safe(png_bytes)?;
    let rgba = dyn_img.to_rgba8();
    let (iw, ih) = rgba.dimensions();
    let (px_count, rgb_len) = checked_rgb_len(iw, ih)?;
    let aspect = iw as f32 / ih as f32;
    let norm_rect = compute_stamp_norm_rect(placement, scale, aspect);

    let mut doc = load_lopdf_from_slice(raw)?;
    let page_ids = ordered_page_ids(&doc)?;
    let pid = *page_ids
        .get(page_idx)
        .ok_or_else(|| format!("Geçersiz sayfa indeksi: {}", page_idx + 1))?;
    let pdf_box = norm_rect_to_pdf_box(&doc, pid, norm_rect)?;
    let rot = ((get_page_rotation(&doc, pid) % 360) + 360) % 360;
    let w = (pdf_box[2] - pdf_box[0]).max(12.0);
    let h = (pdf_box[3] - pdf_box[1]).max(8.0);

    let mut rgb_raw = Vec::with_capacity(rgb_len);
    let mut alpha_raw = Vec::with_capacity(px_count);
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
    let img_id = doc.add_object(main_img);
    let xobj_name = format!("ApStamp{}", img_id.0);
    register_page_resource(
        &mut doc,
        pid,
        b"XObject",
        xobj_name.as_bytes(),
        Object::Reference(img_id),
    )?;

    let cm = upright_image_matrix(pdf_box, w, h, rot);
    let mut ops = vec![
        Operation::new("q", vec![]),
        Operation::new("cm", cm.into_iter().map(Object::from).collect()),
        Operation::new("Do", vec![Object::Name(xobj_name.into_bytes())]),
        Operation::new("Q", vec![]),
    ];

    if let Some(ts_raw) = timestamp_text {
        let ts_clean = ts_raw.trim();
        if !ts_clean.is_empty() {
            let font_name = ensure_helvetica_font(&mut doc, pid)?;
            let enc = encode_winansi_turkish_safe(ts_clean);
            let ts_box = [
                pdf_box[0],
                (pdf_box[1] - 13.0).max(8.0),
                pdf_box[2].max(pdf_box[0] + 150.0),
                pdf_box[1].max(20.0),
            ];
            let (tx, ty, a, b, c, d) = upright_text_matrix(ts_box, 8.5, rot);
            ops.push(Operation::new("q", vec![]));
            ops.push(Operation::new("BT", vec![]));
            ops.push(Operation::new(
                "rg",
                vec![0.18_f32.into(), 0.22_f32.into(), 0.30_f32.into()],
            ));
            ops.push(Operation::new(
                "Tf",
                vec![Object::Name(font_name.into_bytes()), 8.5_f32.into()],
            ));
            ops.push(Operation::new(
                "Tm",
                vec![a.into(), b.into(), c.into(), d.into(), tx.into(), ty.into()],
            ));
            ops.push(Operation::new("Tj", vec![Object::string_literal(enc)]));
            ops.push(Operation::new("ET", vec![]));
            ops.push(Operation::new("Q", vec![]));
        }
    }

    append_page_operations(&mut doc, pid, ops)?;
    save_doc_to_bytes(&mut doc)
}

#[allow(dead_code)]
pub fn embed_signature_or_stamp_to_file(
    src: &Path,
    dst: &Path,
    page_idx: usize,
    png_bytes: &[u8],
    placement: StampPlacement,
    scale: f32,
    timestamp_text: Option<&str>,
) -> Result<(), String> {
    let raw = std::fs::read(src)
        .map_err(|e| format!("PDF okunamadı ({}): {}", src.display(), e))?;
    let out =
        embed_signature_or_stamp_in_slice(&raw, page_idx, png_bytes, placement, scale, timestamp_text)?;
    write_bytes_atomic(dst, &out)
}

// ─── PDF Yer İmleri (Bookmarks / /Outlines) Düzenleyici & Otomatik İçindekiler ───

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PdfBookmarkItem {
    pub title: String,
    pub page_index: usize,
    pub level: u8,
}

fn walk_bookmarks_node(
    doc: &Document,
    mut node_id: ObjectId,
    level: u8,
    page_id_to_idx: &HashMap<ObjectId, usize>,
    visited: &mut std::collections::HashSet<ObjectId>,
    out: &mut Vec<PdfBookmarkItem>,
) {
    if level > 8 || out.len() >= 1000 {
        return;
    }
    while visited.insert(node_id) && out.len() < 1000 {
        let Ok(dict) = doc.get_object(node_id).and_then(Object::as_dict) else {
            break;
        };
        if let Ok(title_raw) = dict.get(b"Title") {
            let title_obj = deref_obj(doc, title_raw);
            let title = title_obj
                .as_str()
                .ok()
                .map(decode_pdf_text_string)
                .unwrap_or_default()
                .trim()
                .to_string();
            if !title.is_empty() {
                let mut target_page = dict
                    .get(b"Dest")
                    .ok()
                    .and_then(|d| resolve_dest_page_idx(doc, d, page_id_to_idx));
                if target_page.is_none() {
                    if let Ok(act) = dict.get(b"A") {
                        if let Some(adict) = resolve_dict_from_obj(doc, act) {
                            target_page = adict
                                .get(b"D")
                                .ok()
                                .and_then(|d| resolve_dest_page_idx(doc, d, page_id_to_idx));
                        }
                    }
                }
                if let Some(pg) = target_page {
                    out.push(PdfBookmarkItem {
                        title,
                        page_index: pg,
                        level,
                    });
                }
            }
        }
        if let Ok(first_child) = dict.get(b"First").and_then(Object::as_reference) {
            walk_bookmarks_node(
                doc,
                first_child,
                level.saturating_add(1),
                page_id_to_idx,
                visited,
                out,
            );
        }
        match dict.get(b"Next").and_then(Object::as_reference) {
            Ok(next_id) => node_id = next_id,
            Err(_) => break,
        }
    }
}

/// Bellek içi PDF bayt diliminden `/Outlines` yer imi ağacını okur.
pub fn read_pdf_bookmarks_from_slice(raw: &[u8]) -> Result<Vec<PdfBookmarkItem>, String> {
    let doc = load_lopdf_from_slice(raw)?;
    let page_ids = ordered_page_ids(&doc)?;
    let page_map: HashMap<ObjectId, usize> = page_ids
        .iter()
        .enumerate()
        .map(|(i, &pid)| (pid, i))
        .collect();
    let Ok(cat_id) = doc.trailer.get(b"Root").and_then(Object::as_reference) else {
        return Ok(Vec::new());
    };
    let Ok(cat_dict) = doc.get_object(cat_id).and_then(Object::as_dict) else {
        return Ok(Vec::new());
    };
    let Ok(outlines_ref) = cat_dict.get(b"Outlines") else {
        return Ok(Vec::new());
    };
    let Some(outlines_dict) = resolve_dict_from_obj(&doc, outlines_ref) else {
        return Ok(Vec::new());
    };
    let Ok(first_id) = outlines_dict.get(b"First").and_then(Object::as_reference) else {
        return Ok(Vec::new());
    };
    let mut visited = std::collections::HashSet::new();
    let mut out = Vec::new();
    walk_bookmarks_node(&doc, first_id, 0, &page_map, &mut visited, &mut out);
    Ok(out)
}

/// PDF dosyasındaki `/Outlines` (yer imleri) ağacını okur.
#[allow(dead_code)]
pub fn read_pdf_bookmarks(path: &Path) -> Result<Vec<PdfBookmarkItem>, String> {
    let raw = std::fs::read(path)
        .map_err(|e| format!("PDF okunamadı ({}): {}", path.display(), e))?;
    read_pdf_bookmarks_from_slice(&raw)
}

fn write_bookmarks_into_doc(
    doc: &mut Document,
    items: &[PdfBookmarkItem],
) -> Result<(), String> {
    let page_ids = ordered_page_ids(doc)?;
    if page_ids.is_empty() {
        return Err("Belgede sayfa bulunamadı.".to_string());
    }
    let cat_id = doc
        .trailer
        .get(b"Root")
        .and_then(Object::as_reference)
        .map_err(|_| "PDF /Catalog kökü bulunamadı.".to_string())?;

    let valid_items: Vec<&PdfBookmarkItem> = items
        .iter()
        .filter(|it| !it.title.trim().is_empty())
        .collect();

    if valid_items.is_empty() {
        if let Ok(cat) = doc.get_object_mut(cat_id).and_then(Object::as_dict_mut) {
            cat.remove(b"Outlines");
        }
        doc.prune_objects();
        return Ok(());
    }

    struct OutlineNode {
        id: ObjectId,
        title: String,
        page_id: ObjectId,
        children: Vec<usize>,
    }

    let outlines_root_id = doc.new_object_id();
    let mut nodes: Vec<OutlineNode> = Vec::with_capacity(valid_items.len());
    let mut root_children: Vec<usize> = Vec::new();
    // (node_idx, effective_level)
    let mut stack: Vec<(usize, u8)> = Vec::new();

    for it in valid_items {
        let clamped_page = it.page_index.min(page_ids.len() - 1);
        let max_allowed_level = stack
            .last()
            .map(|&(_, lv)| lv.saturating_add(1).min(6))
            .unwrap_or(0);
        let eff_level = it.level.min(max_allowed_level);

        while let Some(&(_, top_lv)) = stack.last() {
            if top_lv >= eff_level {
                stack.pop();
            } else {
                break;
            }
        }

        let node_idx = nodes.len();
        let node_id = doc.new_object_id();
        nodes.push(OutlineNode {
            id: node_id,
            title: it.title.trim().to_string(),
            page_id: page_ids[clamped_page],
            children: Vec::new(),
        });

        if let Some(&(parent_idx, _)) = stack.last() {
            nodes[parent_idx].children.push(node_idx);
        } else {
            root_children.push(node_idx);
        }
        stack.push((node_idx, eff_level));
    }

    fn count_descendants(nodes: &[OutlineNode], idx: usize) -> usize {
        let mut total = 0;
        for &ch in &nodes[idx].children {
            total += 1 + count_descendants(nodes, ch);
        }
        total
    }

    fn emit_siblings(
        doc: &mut Document,
        nodes: &[OutlineNode],
        parent_id: ObjectId,
        siblings: &[usize],
    ) {
        for (pos, &idx) in siblings.iter().enumerate() {
            let node = &nodes[idx];
            let mut dict = lopdf::Dictionary::new();
            dict.set(
                "Title",
                Object::string_literal(encode_utf16be_pdf(&node.title)),
            );
            dict.set("Parent", Object::Reference(parent_id));
            if pos > 0 {
                dict.set("Prev", Object::Reference(nodes[siblings[pos - 1]].id));
            }
            if pos + 1 < siblings.len() {
                dict.set("Next", Object::Reference(nodes[siblings[pos + 1]].id));
            }
            if !node.children.is_empty() {
                let first_child_id = nodes[*node.children.first().unwrap()].id;
                let last_child_id = nodes[*node.children.last().unwrap()].id;
                let desc = count_descendants(nodes, idx);
                dict.set("First", Object::Reference(first_child_id));
                dict.set("Last", Object::Reference(last_child_id));
                dict.set("Count", Object::Integer(desc as i64));
            }
            dict.set(
                "Dest",
                Object::Array(vec![
                    Object::Reference(node.page_id),
                    Object::Name(b"Fit".to_vec()),
                ]),
            );
            doc.objects.insert(node.id, Object::Dictionary(dict));

            if !node.children.is_empty() {
                emit_siblings(doc, nodes, node.id, &node.children);
            }
        }
    }

    emit_siblings(doc, &nodes, outlines_root_id, &root_children);

    let first_root_id = nodes[*root_children.first().unwrap()].id;
    let last_root_id = nodes[*root_children.last().unwrap()].id;
    let root_dict = dictionary! {
        "Type" => "Outlines",
        "First" => Object::Reference(first_root_id),
        "Last" => Object::Reference(last_root_id),
        "Count" => Object::Integer(nodes.len() as i64),
    };
    doc.objects
        .insert(outlines_root_id, Object::Dictionary(root_dict));

    if let Ok(cat) = doc.get_object_mut(cat_id).and_then(Object::as_dict_mut) {
        cat.set("Outlines", Object::Reference(outlines_root_id));
    }
    Ok(())
}

/// Verilen yer imlerini standart uyumlu `/Outlines` ağacı olarak PDF `/Catalog` köküne yazar.
pub fn write_pdf_bookmarks_to_slice(
    raw: &[u8],
    items: &[PdfBookmarkItem],
) -> Result<Vec<u8>, String> {
    let mut doc = load_lopdf_from_slice(raw)?;
    write_bookmarks_into_doc(&mut doc, items)?;
    save_doc_to_bytes(&mut doc)
}

/// Yer imlerini kaynak PDF'e gömüp hedef PDF dosyasına atomik olarak yazar.
#[allow(dead_code)]
pub fn write_pdf_bookmarks(
    src: &Path,
    dst: &Path,
    items: &[PdfBookmarkItem],
) -> Result<(), String> {
    let raw = std::fs::read(src)
        .map_err(|e| format!("PDF okunamadı ({}): {}", src.display(), e))?;
    let out = write_pdf_bookmarks_to_slice(&raw, items)?;
    write_bytes_atomic(dst, &out)
}

fn is_page_number_noise(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() {
        return true;
    }
    let stripped: String = t
        .chars()
        .filter(|c| !matches!(c, '-' | '–' | '—' | '/' | '|' | ' ' | '.'))
        .collect();
    if stripped.chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    let low = fold_turkish(t);
    (low.starts_with("sayfa ") || low.starts_with("page ")) && t.len() <= 20
}

fn detect_heading_level(line: &str) -> Option<u8> {
    let t = line.trim();
    let char_len = t.chars().count();
    if !(3..=90).contains(&char_len) || is_page_number_noise(t) {
        return None;
    }
    // Alt başlık kalıbı: "1.1 ...", "2.3.1 ..."
    let bytes = t.as_bytes();
    if bytes.first().map(|b| b.is_ascii_digit()).unwrap_or(false) {
        let mut i = 0;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i + 2 < bytes.len() && bytes[i] == b'.' && bytes[i + 1].is_ascii_digit() {
            return Some(1);
        }
        if i < bytes.len() && (bytes[i] == b'.' || bytes[i] == b')' || bytes[i] == b':') {
            return Some(0);
        }
    }
    let low = fold_turkish(t);
    for kw in [
        "bolum ", "kisim ", "madde ", "ek ", "chapter ", "section ", "appendix ",
    ] {
        if low.starts_with(kw) {
            return Some(0);
        }
    }
    // Çoğunlukla büyük harfli veya kısa noktasız açılış başlığı
    let letters: Vec<char> = t.chars().filter(|c| c.is_alphabetic()).collect();
    if letters.len() >= 3 {
        let upper = letters.iter().filter(|c| c.is_uppercase()).count();
        if upper * 100 / letters.len() >= 75 && !t.ends_with(',') {
            return Some(0);
        }
    }
    if char_len <= 64 && !t.ends_with('.') && !t.ends_with(',') && !t.ends_with(';') {
        return Some(0);
    }
    None
}

/// Bellek içi PDF'in her sayfasının açılış metinlerini tarayarak otomatik yer imleri üretir.
pub fn auto_generate_bookmarks_from_slice(raw: &[u8]) -> Result<Vec<PdfBookmarkItem>, String> {
    let doc = load_lopdf_from_slice(raw)?;
    let page_ids = ordered_page_ids(&doc)?;
    let mut out = Vec::new();
    for page_idx in 0..page_ids.len() {
        let text = doc
            .extract_text(&[(page_idx + 1) as u32])
            .unwrap_or_default();
        let lines: Vec<String> = text
            .lines()
            .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|l| !l.is_empty())
            .take(8)
            .collect();
        let mut chosen: Option<(String, u8)> = None;
        for line in &lines {
            if let Some(lv) = detect_heading_level(line) {
                chosen = Some((line.clone(), lv));
                break;
            }
        }
        if chosen.is_none() {
            if let Some(first) = lines.into_iter().find(|l| !is_page_number_noise(l)) {
                let truncated: String = first.chars().take(72).collect();
                chosen = Some((truncated, 0));
            }
        }
        if let Some((title, level)) = chosen {
            out.push(PdfBookmarkItem {
                title,
                page_index: page_idx,
                level,
            });
        }
    }
    Ok(out)
}

/// Disk üzerindeki PDF'ten başlık benzeri açılış satırlarını tarayarak otomatik içindekiler üretir.
#[allow(dead_code)]
pub fn auto_generate_bookmarks_from_headings(path: &Path) -> Result<Vec<PdfBookmarkItem>, String> {
    let raw = std::fs::read(path)
        .map_err(|e| format!("PDF okunamadı ({}): {}", path.display(), e))?;
    auto_generate_bookmarks_from_slice(&raw)
}

// ═══════════════════════════════════════════════════════════════════════════════
// AnvilPress v1.7.0 — Sayfa/Bates Numaralandırma, Filigran & Üst/Alt Bilgi,
// Meta Veri & Gizlilik Denetçisi, Gömülü Görsel Toplu Çıkarma
// ═══════════════════════════════════════════════════════════════════════════════

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StampAnchor {
    TopLeft,
    TopCenter,
    TopRight,
    BottomLeft,
    BottomCenter,
    BottomRight,
}

impl StampAnchor {
    #[allow(dead_code)]
    pub const ALL: &'static [StampAnchor] = &[
        Self::TopLeft,
        Self::TopCenter,
        Self::TopRight,
        Self::BottomLeft,
        Self::BottomCenter,
        Self::BottomRight,
    ];

    pub fn label_tr(self) -> &'static str {
        match self {
            Self::TopLeft => "Üst Sol",
            Self::TopCenter => "Üst Orta",
            Self::TopRight => "Üst Sağ",
            Self::BottomLeft => "Alt Sol",
            Self::BottomCenter => "Alt Orta",
            Self::BottomRight => "Alt Sağ",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PageNumberConfig {
    pub prefix: String,
    pub suffix: String,
    pub start_number: u32,
    pub zero_pad: u8,
    pub include_total: bool,
    pub anchor: StampAnchor,
    pub font_size: f32,
    pub color_rgb: [f32; 3],
    pub margin_pt: f32,
    pub start_page: usize,
    pub end_page: usize,
}

impl Default for PageNumberConfig {
    fn default() -> Self {
        Self {
            prefix: "Sayfa ".to_string(),
            suffix: String::new(),
            start_number: 1,
            zero_pad: 0,
            include_total: true,
            anchor: StampAnchor::BottomCenter,
            font_size: 10.0,
            color_rgb: [0.22, 0.25, 0.31],
            margin_pt: 24.0,
            start_page: 0,
            end_page: usize::MAX,
        }
    }
}

/// Sayfa veya Bates etiketi üretir (`"1 / 5"`, `"Sayfa 1"`, `"DAVA-2026-0001"` vb.).
pub fn format_page_or_bates_label(
    cfg: &PageNumberConfig,
    seq_offset: usize,
    total_pages: usize,
) -> String {
    let num = cfg.start_number.saturating_add(seq_offset as u32);
    let num_str = if cfg.zero_pad > 1 {
        let width = (cfg.zero_pad as usize).min(12);
        format!("{:0width$}", num, width = width)
    } else {
        num.to_string()
    };
    if cfg.include_total {
        format!("{}{} / {}{}", cfg.prefix, num_str, total_pages, cfg.suffix)
    } else {
        format!("{}{}{}", cfg.prefix, num_str, cfg.suffix)
    }
}

fn stamp_anchor_text_ops(
    doc: &mut Document,
    pid: ObjectId,
    font_name: &str,
    safe_bytes: Vec<u8>,
    anchor: StampAnchor,
    sz: f32,
    margin_pt: f32,
    rgb: [f32; 3],
) -> Result<Vec<Operation>, String> {
    let bx = get_page_box(doc, pid);
    let rot = ((get_page_rotation(doc, pid) % 360) + 360) % 360;
    let margin = margin_pt.clamp(6.0, 180.0);
    let est_w = safe_bytes.len() as f32 * sz * 0.52;

    if rot == 0 {
        let page_w = (bx[2] - bx[0]).max(1.0);
        let x = match anchor {
            StampAnchor::TopLeft | StampAnchor::BottomLeft => bx[0] + margin,
            StampAnchor::TopCenter | StampAnchor::BottomCenter => {
                bx[0] + ((page_w - est_w) * 0.5).max(margin)
            }
            StampAnchor::TopRight | StampAnchor::BottomRight => {
                (bx[2] - margin - est_w).max(bx[0] + margin)
            }
        };
        let y = match anchor {
            StampAnchor::TopLeft | StampAnchor::TopCenter | StampAnchor::TopRight => {
                (bx[3] - margin - sz).max(bx[1] + margin)
            }
            StampAnchor::BottomLeft | StampAnchor::BottomCenter | StampAnchor::BottomRight => {
                bx[1] + margin
            }
        };
        return Ok(vec![
            Operation::new("q", vec![]),
            Operation::new("BT", vec![]),
            Operation::new(
                "Tf",
                vec![Object::Name(font_name.as_bytes().to_vec()), sz.into()],
            ),
            Operation::new("rg", vec![rgb[0].into(), rgb[1].into(), rgb[2].into()]),
            Operation::new("Td", vec![x.into(), y.into()]),
            Operation::new("Tj", vec![Object::string_literal(safe_bytes)]),
            Operation::new("ET", vec![]),
            Operation::new("Q", vec![]),
        ]);
    }

    let (vis_w, vis_h) = if rot == 90 || rot == 270 {
        ((bx[3] - bx[1]).max(1.0), (bx[2] - bx[0]).max(1.0))
    } else {
        ((bx[2] - bx[0]).max(1.0), (bx[3] - bx[1]).max(1.0))
    };
    let mx = (margin / vis_w).clamp(0.01, 0.30);
    let my = (margin / vis_h).clamp(0.01, 0.30);
    let nw = (est_w / vis_w).clamp(0.04, 0.90);
    let nh = ((sz * 1.4) / vis_h).clamp(0.018, 0.14);
    let nx0 = match anchor {
        StampAnchor::TopLeft | StampAnchor::BottomLeft => mx,
        StampAnchor::TopCenter | StampAnchor::BottomCenter => ((1.0 - nw) * 0.5).max(0.01),
        StampAnchor::TopRight | StampAnchor::BottomRight => (1.0 - mx - nw).max(0.01),
    };
    let ny0 = match anchor {
        StampAnchor::TopLeft | StampAnchor::TopCenter | StampAnchor::TopRight => my,
        StampAnchor::BottomLeft | StampAnchor::BottomCenter | StampAnchor::BottomRight => {
            (1.0 - my - nh).max(0.01)
        }
    };
    let pdf_box =
        norm_rect_to_pdf_box(doc, pid, [nx0, ny0, (nx0 + nw).min(0.99), (ny0 + nh).min(0.99)])?;
    let (tx, ty, a, b, c, d) = upright_text_matrix(pdf_box, sz, rot);
    Ok(vec![
        Operation::new("q", vec![]),
        Operation::new("BT", vec![]),
        Operation::new(
            "Tf",
            vec![Object::Name(font_name.as_bytes().to_vec()), sz.into()],
        ),
        Operation::new("rg", vec![rgb[0].into(), rgb[1].into(), rgb[2].into()]),
        Operation::new(
            "Tm",
            vec![a.into(), b.into(), c.into(), d.into(), tx.into(), ty.into()],
        ),
        Operation::new("Tj", vec![Object::string_literal(safe_bytes)]),
        Operation::new("ET", vec![]),
        Operation::new("Q", vec![]),
    ])
}

/// Bellek içi PDF'e sayfa numarası veya Bates numarası (`DAVA-2026-0001` vb.) işler.
pub fn apply_page_or_bates_numbering_to_slice(
    bytes: &[u8],
    cfg: &PageNumberConfig,
) -> Result<(Vec<u8>, usize), String> {
    let mut doc = load_lopdf_from_slice(bytes)?;
    let page_ids = ordered_page_ids(&doc)?;
    let total = page_ids.len();
    if total == 0 {
        return Err("PDF belgesinde hiç sayfa bulunamadı.".to_string());
    }
    let start_idx = cfg.start_page.min(total.saturating_sub(1));
    let end_idx = cfg.end_page.min(total.saturating_sub(1));
    if cfg.start_page >= total || start_idx > end_idx {
        return Err("Geçersiz sayfa aralığı: başlangıç sayfası bitiş sayfasından büyük olamaz.".to_string());
    }

    let sz = cfg.font_size.clamp(6.0, 48.0);
    let rgb = [
        cfg.color_rgb[0].clamp(0.0, 1.0),
        cfg.color_rgb[1].clamp(0.0, 1.0),
        cfg.color_rgb[2].clamp(0.0, 1.0),
    ];

    let mut stamped = 0usize;
    for (seq, page_idx) in (start_idx..=end_idx).enumerate() {
        let pid = page_ids[page_idx];
        let font_name = ensure_helvetica_font(&mut doc, pid)?;
        let label = format_page_or_bates_label(cfg, seq, total);
        let safe = encode_winansi_turkish_safe(&label);
        let ops = stamp_anchor_text_ops(
            &mut doc,
            pid,
            &font_name,
            safe,
            cfg.anchor,
            sz,
            cfg.margin_pt,
            rgb,
        )?;
        append_page_operations(&mut doc, pid, ops)?;
        stamped += 1;
    }

    let out = save_doc_to_bytes(&mut doc)?;
    Ok((out, stamped))
}

/// Disk üzerindeki kaynak PDF'e sayfa/Bates numarası ekleyip hedef dosyaya atomik yazar.
#[allow(dead_code)]
pub fn apply_page_or_bates_numbering(
    src: &Path,
    dst: &Path,
    cfg: &PageNumberConfig,
) -> Result<usize, String> {
    let raw = std::fs::read(src)
        .map_err(|e| format!("PDF okunamadı ({}): {}", src.display(), e))?;
    let (out, count) = apply_page_or_bates_numbering_to_slice(&raw, cfg)?;
    write_bytes_atomic(dst, &out)?;
    Ok(count)
}

#[derive(Clone, Debug, PartialEq)]
pub struct WatermarkHeaderConfig {
    pub watermark_text: String,
    pub watermark_angle_deg: f32,
    pub watermark_font_size: f32,
    pub watermark_opacity: f32,
    pub watermark_color_rgb: [f32; 3],
    pub header_left: String,
    pub header_center: String,
    pub header_right: String,
    pub footer_left: String,
    pub footer_center: String,
    pub footer_right: String,
    pub hf_font_size: f32,
}

impl Default for WatermarkHeaderConfig {
    fn default() -> Self {
        Self {
            watermark_text: "TASLAK".to_string(),
            watermark_angle_deg: 45.0,
            watermark_font_size: 56.0,
            watermark_opacity: 0.22,
            watermark_color_rgb: [0.45, 0.48, 0.54],
            header_left: String::new(),
            header_center: String::new(),
            header_right: String::new(),
            footer_left: String::new(),
            footer_center: String::new(),
            footer_right: String::new(),
            hf_font_size: 9.5,
        }
    }
}

fn substitute_hf_tokens(template: &str, page_num: usize, total_pages: usize) -> String {
    let p_str = page_num.to_string();
    let t_str = total_pages.to_string();
    template
        .replace("{{page}}", &p_str)
        .replace("{{sayfa}}", &p_str)
        .replace("{{PAGE}}", &p_str)
        .replace("{{SAYFA}}", &p_str)
        .replace("{{total}}", &t_str)
        .replace("{{toplam}}", &t_str)
        .replace("{{TOTAL}}", &t_str)
        .replace("{{TOPLAM}}", &t_str)
        .replace("{n}", &p_str)
        .replace("{total}", &t_str)
}

/// Bellek içi PDF'in tüm sayfalarına açılı/saydam metin filigranı ve/veya 6 bölgeli üst-alt bilgi uygular.
pub fn apply_watermark_and_headers_to_slice(
    bytes: &[u8],
    cfg: &WatermarkHeaderConfig,
) -> Result<(Vec<u8>, usize), String> {
    let wm_text = cfg.watermark_text.trim();
    let hf_slots: [(StampAnchor, &str); 6] = [
        (StampAnchor::TopLeft, cfg.header_left.trim()),
        (StampAnchor::TopCenter, cfg.header_center.trim()),
        (StampAnchor::TopRight, cfg.header_right.trim()),
        (StampAnchor::BottomLeft, cfg.footer_left.trim()),
        (StampAnchor::BottomCenter, cfg.footer_center.trim()),
        (StampAnchor::BottomRight, cfg.footer_right.trim()),
    ];
    let has_hf = hf_slots.iter().any(|(_, s)| !s.is_empty());
    if wm_text.is_empty() && !has_hf {
        return Err("En az bir filigran metni veya üst/alt bilgi alanı doldurun.".to_string());
    }

    let mut doc = load_lopdf_from_slice(bytes)?;
    let page_ids = ordered_page_ids(&doc)?;
    let total = page_ids.len();
    if total == 0 {
        return Err("PDF belgesinde hiç sayfa bulunamadı.".to_string());
    }

    let wm_gs = if !wm_text.is_empty() {
        let alpha = cfg.watermark_opacity.clamp(0.05, 0.90);
        let gs_id = doc.add_object(dictionary! {
            "Type" => "ExtGState",
            "ca" => alpha,
            "CA" => alpha,
        });
        let gs_name = format!("ApWmGs{}", gs_id.0);
        Some((gs_id, gs_name))
    } else {
        None
    };

    let wm_safe = encode_winansi_turkish_safe(wm_text);
    let wm_sz = cfg.watermark_font_size.clamp(14.0, 140.0);
    let wm_rgb = [
        cfg.watermark_color_rgb[0].clamp(0.0, 1.0),
        cfg.watermark_color_rgb[1].clamp(0.0, 1.0),
        cfg.watermark_color_rgb[2].clamp(0.0, 1.0),
    ];
    let hf_sz = cfg.hf_font_size.clamp(6.5, 28.0);
    let hf_rgb = [0.24_f32, 0.27_f32, 0.33_f32];

    for (page_idx, &pid) in page_ids.iter().enumerate() {
        let mut combined_ops: Vec<Operation> = Vec::new();

        if let Some((gs_id, ref gs_name)) = wm_gs {
            let wm_font = ensure_pdf_font(&mut doc, pid, "Helvetica-Bold")?;
            register_page_resource(
                &mut doc,
                pid,
                b"ExtGState",
                gs_name.as_bytes(),
                Object::Reference(gs_id),
            )?;
            let bx = get_page_box(&doc, pid);
            let rot = ((get_page_rotation(&doc, pid) % 360) + 360) % 360;
            let eff_rad = (cfg.watermark_angle_deg + rot as f32).to_radians();
            let cos_a = eff_rad.cos();
            let sin_a = eff_rad.sin();
            let cx = (bx[0] + bx[2]) * 0.5;
            let cy = (bx[1] + bx[3]) * 0.5;
            let est_w = wm_safe.len() as f32 * wm_sz * 0.54;
            let tx = cx - (est_w * 0.5) * cos_a + (wm_sz * 0.3) * sin_a;
            let ty = cy - (est_w * 0.5) * sin_a - (wm_sz * 0.3) * cos_a;

            combined_ops.extend([
                Operation::new("q", vec![]),
                Operation::new("gs", vec![Object::Name(gs_name.as_bytes().to_vec())]),
                Operation::new("BT", vec![]),
                Operation::new("rg", vec![wm_rgb[0].into(), wm_rgb[1].into(), wm_rgb[2].into()]),
                Operation::new("Tf", vec![Object::Name(wm_font.into_bytes()), wm_sz.into()]),
                Operation::new(
                    "Tm",
                    vec![
                        cos_a.into(),
                        sin_a.into(),
                        (-sin_a).into(),
                        cos_a.into(),
                        tx.into(),
                        ty.into(),
                    ],
                ),
                Operation::new("Tj", vec![Object::string_literal(wm_safe.clone())]),
                Operation::new("ET", vec![]),
                Operation::new("Q", vec![]),
            ]);
        }

        if has_hf {
            let hf_font = ensure_helvetica_font(&mut doc, pid)?;
            for &(anchor, tpl) in &hf_slots {
                if tpl.is_empty() {
                    continue;
                }
                let resolved = substitute_hf_tokens(tpl, page_idx + 1, total);
                let safe = encode_winansi_turkish_safe(&resolved);
                let slot_ops = stamp_anchor_text_ops(
                    &mut doc,
                    pid,
                    &hf_font,
                    safe,
                    anchor,
                    hf_sz,
                    22.0,
                    hf_rgb,
                )?;
                combined_ops.extend(slot_ops);
            }
        }

        if !combined_ops.is_empty() {
            append_page_operations(&mut doc, pid, combined_ops)?;
        }
    }

    let out = save_doc_to_bytes(&mut doc)?;
    Ok((out, total))
}

/// Disk üzerindeki kaynak PDF'e açılı filigran ve üst/alt bilgi uygulayıp hedef dosyaya atomik yazar.
#[allow(dead_code)]
pub fn apply_watermark_and_headers(
    src: &Path,
    dst: &Path,
    cfg: &WatermarkHeaderConfig,
) -> Result<usize, String> {
    let raw = std::fs::read(src)
        .map_err(|e| format!("PDF okunamadı ({}): {}", src.display(), e))?;
    let (out, count) = apply_watermark_and_headers_to_slice(&raw, cfg)?;
    write_bytes_atomic(dst, &out)?;
    Ok(count)
}

/// PDF'in ayrıntılı meta veri ve yapısal denetim özeti (v1.7.0 Gizlilik Denetçisi).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PdfMetadataInfo {
    pub title: String,
    pub author: String,
    pub subject: String,
    pub keywords: String,
    pub creator: String,
    pub producer: String,
    pub pdf_version: String,
    pub page_count: usize,
    pub file_size_bytes: u64,
    pub image_count: usize,
    pub form_field_count: usize,
    pub bookmark_count: usize,
}

fn collect_xobject_images_recursive(
    doc: &Document,
    resources_dict: &lopdf::Dictionary,
    visited_forms: &mut std::collections::HashSet<ObjectId>,
    seen_images: &mut std::collections::HashSet<ObjectId>,
    out_images: &mut Vec<ObjectId>,
) {
    let Ok(xobj_entry) = resources_dict.get(b"XObject") else {
        return;
    };
    let Some(xobj_dict) = resolve_dict_from_obj(doc, xobj_entry) else {
        return;
    };
    for (_, val) in xobj_dict.iter() {
        let Ok(obj_id) = val.as_reference() else {
            continue;
        };
        let Ok(stream) = doc.get_object(obj_id).and_then(Object::as_stream) else {
            continue;
        };
        let subtype = stream
            .dict
            .get(b"Subtype")
            .ok()
            .and_then(|o| deref_obj(doc, o).as_name().ok())
            .unwrap_or(b"");
        if subtype == b"Image" {
            let is_mask = stream
                .dict
                .get(b"ImageMask")
                .ok()
                .and_then(|o| deref_obj(doc, o).as_bool().ok())
                .unwrap_or(false);
            let w = stream
                .dict
                .get(b"Width")
                .ok()
                .and_then(|o| deref_obj(doc, o).as_i64().ok())
                .unwrap_or(0);
            let h = stream
                .dict
                .get(b"Height")
                .ok()
                .and_then(|o| deref_obj(doc, o).as_i64().ok())
                .unwrap_or(0);
            if !is_mask && w > 2 && h > 2 && seen_images.insert(obj_id) {
                out_images.push(obj_id);
            }
        } else if subtype == b"Form" && visited_forms.insert(obj_id) {
            if let Ok(sub_res_obj) = stream.dict.get(b"Resources") {
                if let Some(sub_res) = resolve_dict_from_obj(doc, sub_res_obj) {
                    collect_xobject_images_recursive(
                        doc,
                        &sub_res,
                        visited_forms,
                        seen_images,
                        out_images,
                    );
                }
            }
        }
    }
}

fn collect_page_image_ids(
    doc: &Document,
    pid: ObjectId,
    seen_images: &mut std::collections::HashSet<ObjectId>,
) -> Vec<ObjectId> {
    let mut out = Vec::new();
    let Some(res_obj) = resolve_inherited_attr(doc, pid, b"Resources") else {
        return out;
    };
    let Some(res_dict) = resolve_dict_from_obj(doc, &res_obj) else {
        return out;
    };
    let mut visited_forms = std::collections::HashSet::new();
    collect_xobject_images_recursive(doc, &res_dict, &mut visited_forms, seen_images, &mut out);
    out
}

fn count_bookmarks_in_doc(doc: &Document, page_ids: &[ObjectId]) -> usize {
    let page_map: HashMap<ObjectId, usize> = page_ids
        .iter()
        .enumerate()
        .map(|(i, &pid)| (pid, i))
        .collect();
    let Ok(cat_id) = doc.trailer.get(b"Root").and_then(Object::as_reference) else {
        return 0;
    };
    let Ok(cat_dict) = doc.get_object(cat_id).and_then(Object::as_dict) else {
        return 0;
    };
    let Ok(outlines_id) = cat_dict.get(b"Outlines").and_then(Object::as_reference) else {
        return 0;
    };
    let Ok(outlines_dict) = doc.get_object(outlines_id).and_then(Object::as_dict) else {
        return 0;
    };
    let Ok(first_id) = outlines_dict.get(b"First").and_then(Object::as_reference) else {
        return 0;
    };
    let mut visited = std::collections::HashSet::new();
    let mut out = Vec::new();
    walk_outline_node(doc, first_id, 0, &page_map, &mut visited, &mut out);
    out.len()
}

fn count_form_fields_in_doc(doc: &Document, page_ids: &[ObjectId]) -> usize {
    let page_map: HashMap<ObjectId, usize> = page_ids
        .iter()
        .enumerate()
        .map(|(i, &pid)| (pid, i))
        .collect();
    let mut seen = std::collections::HashSet::new();
    let mut fields = Vec::new();

    for (page_idx, &pid) in page_ids.iter().enumerate() {
        let Ok(pdict) = doc.get_object(pid).and_then(Object::as_dict) else {
            continue;
        };
        let Ok(annots_obj) = pdict.get(b"Annots") else {
            continue;
        };
        let Ok(annots) = deref_obj(doc, annots_obj).as_array() else {
            continue;
        };
        for item in annots {
            let Ok(aid) = item.as_reference() else {
                continue;
            };
            if seen.contains(&aid) {
                continue;
            }
            let Ok(adict) = doc.get_object(aid).and_then(Object::as_dict) else {
                continue;
            };
            let is_widget = adict
                .get(b"Subtype")
                .ok()
                .and_then(|o| deref_obj(doc, o).as_name().ok())
                .map(|n| n == b"Widget")
                .unwrap_or(false);
            if !is_widget {
                continue;
            }
            if let Some(f) = parse_acroform_widget(doc, aid, page_idx, &page_map) {
                seen.insert(aid);
                fields.push(f);
            }
        }
    }

    if let Ok(root_id) = doc.trailer.get(b"Root").and_then(Object::as_reference) {
        if let Ok(cat) = doc.get_object(root_id).and_then(Object::as_dict) {
            if let Ok(af_obj) = cat.get(b"AcroForm") {
                if let Some(af_dict) = resolve_dict_from_obj(doc, af_obj) {
                    if let Ok(f_obj) = af_dict.get(b"Fields") {
                        if let Ok(arr) = deref_obj(doc, f_obj).as_array() {
                            collect_acroform_tree_fields(
                                doc,
                                arr,
                                0,
                                &page_map,
                                &mut seen,
                                &mut fields,
                            );
                        }
                    }
                }
            }
        }
    }
    fields.len()
}

/// PDF belgesinin meta verilerini (`/Info`) ve yapısal KPI istatistiklerini (görsel, form, yer imi) denetler.
pub fn inspect_pdf_metadata_from_slice(bytes: &[u8]) -> Result<PdfMetadataInfo, String> {
    let doc = load_lopdf_from_slice(bytes)?;
    let page_ids = ordered_page_ids(&doc).unwrap_or_default();
    let info_dict = doc
        .trailer
        .get(b"Info")
        .ok()
        .and_then(|o| resolve_dict_from_obj(&doc, o));
    let get_str = |key: &[u8]| -> String {
        info_dict
            .as_ref()
            .and_then(|d| d.get(key).ok())
            .and_then(|o| deref_obj(&doc, o).as_str().ok())
            .map(decode_pdf_text_string)
            .unwrap_or_default()
    };

    let mut seen_images = std::collections::HashSet::new();
    let mut image_count = 0usize;
    for &pid in &page_ids {
        image_count += collect_page_image_ids(&doc, pid, &mut seen_images).len();
    }
    let form_field_count = count_form_fields_in_doc(&doc, &page_ids);
    let bookmark_count = count_bookmarks_in_doc(&doc, &page_ids);

    Ok(PdfMetadataInfo {
        title: get_str(b"Title"),
        author: get_str(b"Author"),
        subject: get_str(b"Subject"),
        keywords: get_str(b"Keywords"),
        creator: get_str(b"Creator"),
        producer: get_str(b"Producer"),
        pdf_version: doc.version.clone(),
        page_count: page_ids.len(),
        file_size_bytes: bytes.len() as u64,
        image_count,
        form_field_count,
        bookmark_count,
    })
}

/// Disk üzerindeki PDF belgesinin meta verilerini ve yapısal KPI istatistiklerini denetler.
#[allow(dead_code)]
pub fn inspect_pdf_metadata(path: &Path) -> Result<PdfMetadataInfo, String> {
    let raw = std::fs::read(path)
        .map_err(|e| format!("PDF okunamadı ({}): {}", path.display(), e))?;
    inspect_pdf_metadata_from_slice(&raw)
}

/// PDF `/Info` üst verilerini düzenler veya `scrub_all == true` iken `/Info`, XMP `/Metadata` ve `/PieceInfo` izlerini tamamen siler.
pub fn update_or_scrub_pdf_metadata_in_slice(
    bytes: &[u8],
    title: &str,
    author: &str,
    subject: &str,
    keywords: &str,
    scrub_all: bool,
) -> Result<Vec<u8>, String> {
    let mut doc = load_lopdf_from_slice(bytes)?;

    if scrub_all {
        if let Ok(info_ref) = doc.trailer.get(b"Info").and_then(Object::as_reference) {
            doc.objects.remove(&info_ref);
        }
        doc.trailer.remove(b"Info");

        let mut remove_ids: Vec<ObjectId> = Vec::new();
        if let Ok(root_id) = doc.trailer.get(b"Root").and_then(Object::as_reference) {
            if let Ok(cat) = doc.get_object_mut(root_id).and_then(Object::as_dict_mut) {
                if let Ok(m_ref) = cat.get(b"Metadata").and_then(Object::as_reference) {
                    remove_ids.push(m_ref);
                }
                if let Ok(p_ref) = cat.get(b"PieceInfo").and_then(Object::as_reference) {
                    remove_ids.push(p_ref);
                }
                cat.remove(b"Metadata");
                cat.remove(b"PieceInfo");
            }
        }
        let page_ids = ordered_page_ids(&doc).unwrap_or_default();
        for pid in page_ids {
            if let Ok(pdict) = doc.get_object_mut(pid).and_then(Object::as_dict_mut) {
                if let Ok(m_ref) = pdict.get(b"Metadata").and_then(Object::as_reference) {
                    remove_ids.push(m_ref);
                }
                if let Ok(p_ref) = pdict.get(b"PieceInfo").and_then(Object::as_reference) {
                    remove_ids.push(p_ref);
                }
                pdict.remove(b"Metadata");
                pdict.remove(b"PieceInfo");
            }
        }
        for oid in remove_ids {
            doc.objects.remove(&oid);
        }
        doc.prune_objects();
        return save_doc_to_bytes(&mut doc);
    }

    let mut info = doc
        .trailer
        .get(b"Info")
        .ok()
        .and_then(|o| resolve_dict_from_obj(&doc, o))
        .unwrap_or_default();
    for (k, val) in [
        ("Title", title.trim()),
        ("Author", author.trim()),
        ("Subject", subject.trim()),
        ("Keywords", keywords.trim()),
    ] {
        if val.is_empty() {
            info.remove(k.as_bytes());
        } else {
            info.set(k, Object::string_literal(encode_utf16be_pdf(val)));
        }
    }
    info.set("Producer", Object::string_literal("AnvilPress"));
    let info_id = doc.add_object(Object::Dictionary(info));
    doc.trailer.set("Info", Object::Reference(info_id));
    save_doc_to_bytes(&mut doc)
}

/// PDF'ten çıkarılan gömülü görsel bilgisi.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtractedImageInfo {
    pub file_path: PathBuf,
    pub page_index: usize,
    pub width: u32,
    pub height: u32,
    pub format: String,
}

fn extract_filter_names(doc: &Document, dict: &lopdf::Dictionary) -> Vec<Vec<u8>> {
    let Ok(f_obj) = dict.get(b"Filter") else {
        return Vec::new();
    };
    match deref_obj(doc, f_obj) {
        Object::Name(n) => vec![n.clone()],
        Object::Array(arr) => arr
            .iter()
            .filter_map(|item| deref_obj(doc, item).as_name().ok().map(|n| n.to_vec()))
            .collect(),
        _ => Vec::new(),
    }
}

const MAX_EXTRACTED_IMAGE_PIXELS: usize = 100_000_000;
const MAX_DECOMPRESSED_PASSTHROUGH_BYTES: usize = 64 * 1024 * 1024;
const MAX_DECOMPRESSED_PALETTE_BYTES: usize = 1024 * 1024;

fn resolve_base_colorspace_stride(doc: &Document, cs_obj: &Object) -> u8 {
    match deref_obj(doc, cs_obj) {
        Object::Name(n) => match n.as_slice() {
            b"DeviceGray" | b"G" | b"CalGray" => 1,
            b"DeviceCMYK" | b"CMYK" => 4,
            _ => 3,
        },
        Object::Array(arr) => {
            let first = arr
                .first()
                .and_then(|o| deref_obj(doc, o).as_name().ok())
                .unwrap_or(b"");
            match first {
                b"ICCBased" => {
                    let n = arr
                        .get(1)
                        .and_then(|o| o.as_reference().ok())
                        .and_then(|id| doc.get_object(id).ok())
                        .and_then(|o| o.as_stream().ok())
                        .and_then(|st| st.dict.get(b"N").ok())
                        .and_then(|o| deref_obj(doc, o).as_i64().ok())
                        .unwrap_or(3);
                    n.clamp(1, 4) as u8
                }
                b"CalGray" => 1,
                b"CalRGB" => 3,
                _ => 3,
            }
        }
        _ => 3,
    }
}

fn resolve_colorspace_channels(
    doc: &Document,
    dict: &lopdf::Dictionary,
) -> (u8, Option<(u8, Vec<u8>)>) {
    let Ok(cs_obj) = dict.get(b"ColorSpace") else {
        return (3, None);
    };
    match deref_obj(doc, cs_obj) {
        Object::Array(arr) => {
            let first = arr
                .first()
                .and_then(|o| deref_obj(doc, o).as_name().ok())
                .unwrap_or(b"");
            if first == b"Indexed" || first == b"I" {
                let base_stride = arr
                    .get(1)
                    .map(|o| resolve_base_colorspace_stride(doc, o))
                    .unwrap_or(3);
                let palette = arr.get(3).and_then(|o| match deref_obj(doc, o) {
                    Object::String(bytes, _) => {
                        if bytes.len() <= MAX_DECOMPRESSED_PALETTE_BYTES {
                            Some(bytes.clone())
                        } else {
                            None
                        }
                    }
                    Object::Stream(st) => st
                        .decompressed_content_with_limit(MAX_DECOMPRESSED_PALETTE_BYTES)
                        .ok()
                        .or_else(|| {
                            if st.content.len() <= MAX_DECOMPRESSED_PALETTE_BYTES {
                                Some(st.content.clone())
                            } else {
                                None
                            }
                        }),
                    _ => None,
                });
                (1, palette.map(|p| (base_stride, p)))
            } else {
                (resolve_base_colorspace_stride(doc, cs_obj), None)
            }
        }
        _ => (resolve_base_colorspace_stride(doc, cs_obj), None),
    }
}

fn decode_preceding_filters_bounded(
    doc: &Document,
    stream: &Stream,
    filters: &[Vec<u8>],
    max_output: usize,
) -> Option<Vec<u8>> {
    if filters.len() <= 1 {
        return if stream.content.len() <= max_output {
            Some(stream.content.clone())
        } else {
            None
        };
    }
    let preceding = &filters[..filters.len() - 1];
    let mut temp = stream.clone();
    if preceding.len() == 1 {
        temp.dict.set("Filter", Object::Name(preceding[0].clone()));
    } else {
        temp.dict.set(
            "Filter",
            Object::Array(preceding.iter().cloned().map(Object::Name).collect()),
        );
    }
    if let Ok(dp_obj) = stream.dict.get(b"DecodeParms") {
        match deref_obj(doc, dp_obj) {
            Object::Array(arr) if arr.len() >= preceding.len() => {
                if preceding.len() == 1 {
                    temp.dict.set("DecodeParms", arr[0].clone());
                } else {
                    temp.dict
                        .set("DecodeParms", Object::Array(arr[..preceding.len()].to_vec()));
                }
            }
            _ => {
                temp.dict.remove(b"DecodeParms");
            }
        }
    }
    temp.decompressed_content_with_limit(max_output).ok()
}

fn decode_smask_alpha(
    doc: &Document,
    dict: &lopdf::Dictionary,
    w: u32,
    h: u32,
) -> Option<Vec<u8>> {
    let smask_id = dict.get(b"SMask").ok()?.as_reference().ok()?;
    let sm_stream = doc.get_object(smask_id).ok()?.as_stream().ok()?;
    let sw = sm_stream
        .dict
        .get(b"Width")
        .ok()
        .and_then(|o| deref_obj(doc, o).as_i64().ok())? as u32;
    let sh = sm_stream
        .dict
        .get(b"Height")
        .ok()
        .and_then(|o| deref_obj(doc, o).as_i64().ok())? as u32;
    if sw != w || sh != h {
        return None;
    }
    let sm_bpc = sm_stream
        .dict
        .get(b"BitsPerComponent")
        .ok()
        .and_then(|o| deref_obj(doc, o).as_i64().ok())
        .unwrap_or(8);
    if sm_bpc != 8 {
        return None;
    }
    let expected = (w as usize).checked_mul(h as usize)?;
    if expected > MAX_EXTRACTED_IMAGE_PIXELS {
        return None;
    }
    let max_bytes = expected.saturating_add(4096);
    let sm_filters = extract_filter_names(doc, &sm_stream.dict);
    let alpha = if sm_filters.is_empty() {
        if sm_stream.content.len() > max_bytes {
            return None;
        }
        sm_stream.content.clone()
    } else if sm_filters.iter().all(|f| f.as_slice() == b"FlateDecode") {
        sm_stream.decompressed_content_with_limit(max_bytes).ok()?
    } else {
        return None;
    };
    if alpha.len() >= expected {
        Some(alpha[..expected].to_vec())
    } else {
        None
    }
}

/// PDF içindeki tüm gömülü `/Subtype /Image` XObject görsellerini (`DCTDecode` -> `.jpg`,
/// `FlateDecode`/ham RGB/Grayscale/CMYK -> `.png`) belirtilen klasöre toplu çıkarır.
pub fn extract_embedded_images_from_slice(
    bytes: &[u8],
    out_dir: &Path,
) -> Result<Vec<ExtractedImageInfo>, String> {
    std::fs::create_dir_all(out_dir)
        .map_err(|e| format!("Çıkış klasörü oluşturulamadı ({}): {}", out_dir.display(), e))?;
    let doc = load_lopdf_from_slice(bytes)?;
    let page_ids = ordered_page_ids(&doc)?;

    let mut seen_images = std::collections::HashSet::new();
    let mut extracted = Vec::new();
    let mut global_seq = 0usize;

    for (page_idx, &pid) in page_ids.iter().enumerate() {
        let img_ids = collect_page_image_ids(&doc, pid, &mut seen_images);
        for img_id in img_ids {
            let Ok(stream) = doc.get_object(img_id).and_then(Object::as_stream) else {
                continue;
            };
            let w = stream
                .dict
                .get(b"Width")
                .ok()
                .and_then(|o| deref_obj(&doc, o).as_i64().ok())
                .unwrap_or(0) as u32;
            let h = stream
                .dict
                .get(b"Height")
                .ok()
                .and_then(|o| deref_obj(&doc, o).as_i64().ok())
                .unwrap_or(0) as u32;
            if w <= 2 || h <= 2 {
                continue;
            }
            let Some(px_count) = (w as usize).checked_mul(h as usize) else {
                continue;
            };
            if px_count > MAX_EXTRACTED_IMAGE_PIXELS {
                continue;
            }

            let filters = extract_filter_names(&doc, &stream.dict);
            let is_dct = filters.last().map(|f| f.as_slice() == b"DCTDecode").unwrap_or(false);
            let is_jpx = filters.last().map(|f| f.as_slice() == b"JPXDecode").unwrap_or(false);

            if is_dct {
                let Some(raw_jpg) = decode_preceding_filters_bounded(
                    &doc,
                    stream,
                    &filters,
                    MAX_DECOMPRESSED_PASSTHROUGH_BYTES,
                ) else {
                    continue;
                };
                if raw_jpg.len() < 16 {
                    continue;
                }
                global_seq += 1;
                let file_path = out_dir.join(format!(
                    "sayfa_{:03}_gorsel_{:03}.jpg",
                    page_idx + 1,
                    global_seq
                ));
                std::fs::write(&file_path, &raw_jpg)
                    .map_err(|e| format!("Görsel yazılamadı ({}): {}", file_path.display(), e))?;
                extracted.push(ExtractedImageInfo {
                    file_path,
                    page_index: page_idx,
                    width: w,
                    height: h,
                    format: "jpg".to_string(),
                });
                continue;
            }

            if is_jpx {
                let Some(raw_jpx) = decode_preceding_filters_bounded(
                    &doc,
                    stream,
                    &filters,
                    MAX_DECOMPRESSED_PASSTHROUGH_BYTES,
                ) else {
                    continue;
                };
                if raw_jpx.len() < 16 {
                    continue;
                }
                global_seq += 1;
                let file_path = out_dir.join(format!(
                    "sayfa_{:03}_gorsel_{:03}.jp2",
                    page_idx + 1,
                    global_seq
                ));
                std::fs::write(&file_path, &raw_jpx)
                    .map_err(|e| format!("Görsel yazılamadı ({}): {}", file_path.display(), e))?;
                extracted.push(ExtractedImageInfo {
                    file_path,
                    page_index: page_idx,
                    width: w,
                    height: h,
                    format: "jp2".to_string(),
                });
                continue;
            }

            // FlateDecode veya ham pikseller -> gerçek PNG olarak kodla
            let bpc = stream
                .dict
                .get(b"BitsPerComponent")
                .ok()
                .and_then(|o| deref_obj(&doc, o).as_i64().ok())
                .unwrap_or(8);
            if bpc != 8 {
                continue;
            }

            let (channels, palette) = resolve_colorspace_channels(&doc, &stream.dict);
            let Some(expected) = px_count.checked_mul(channels as usize) else {
                continue;
            };
            let max_raw_bytes = expected.saturating_add(65_536);

            let raw_pixels = if filters.is_empty() {
                if stream.content.len() > max_raw_bytes {
                    continue;
                }
                stream.content.clone()
            } else if filters.iter().all(|f| f.as_slice() == b"FlateDecode") {
                match stream.decompressed_content_with_limit(max_raw_bytes) {
                    Ok(buf) => buf,
                    Err(_) => continue,
                }
            } else {
                continue;
            };

            if raw_pixels.len() < expected {
                continue;
            }

            let smask_alpha = decode_smask_alpha(&doc, &stream.dict, w, h);
            let mut png_bytes = Vec::new();
            let encode_res = if let Some((pal_stride, pal)) = palette {
                // Indexed palette (Gray=1, RGB=3, CMYK=4) -> RGBA
                let mut rgba = Vec::with_capacity(px_count * 4);
                for (i, &idx) in raw_pixels[..px_count].iter().enumerate() {
                    let base = (idx as usize) * (pal_stride as usize);
                    let (r, g, b) = match pal_stride {
                        1 => {
                            let v = pal.get(base).copied().unwrap_or(0);
                            (v, v, v)
                        }
                        4 => {
                            if base + 3 < pal.len() {
                                let c = pal[base] as u16;
                                let m = pal[base + 1] as u16;
                                let y = pal[base + 2] as u16;
                                let k = pal[base + 3] as u16;
                                (
                                    ((255 - c) * (255 - k) / 255) as u8,
                                    ((255 - m) * (255 - k) / 255) as u8,
                                    ((255 - y) * (255 - k) / 255) as u8,
                                )
                            } else {
                                (0, 0, 0)
                            }
                        }
                        _ => {
                            if base + 2 < pal.len() {
                                (pal[base], pal[base + 1], pal[base + 2])
                            } else {
                                (0, 0, 0)
                            }
                        }
                    };
                    let a = smask_alpha.as_ref().map(|al| al[i]).unwrap_or(255);
                    rgba.extend_from_slice(&[r, g, b, a]);
                }
                encode_rgba_to_png(w as usize, h as usize, &rgba)
                    .map(|b| png_bytes = b)
            } else if let Some(alpha) = smask_alpha {
                let mut rgba = Vec::with_capacity(px_count * 4);
                match channels {
                    1 => {
                        for i in 0..px_count {
                            let g = raw_pixels[i];
                            rgba.extend_from_slice(&[g, g, g, alpha[i]]);
                        }
                    }
                    3 => {
                        for i in 0..px_count {
                            rgba.extend_from_slice(&[
                                raw_pixels[i * 3],
                                raw_pixels[i * 3 + 1],
                                raw_pixels[i * 3 + 2],
                                alpha[i],
                            ]);
                        }
                    }
                    4 => {
                        for i in 0..px_count {
                            let c = raw_pixels[i * 4] as u16;
                            let m = raw_pixels[i * 4 + 1] as u16;
                            let y = raw_pixels[i * 4 + 2] as u16;
                            let k = raw_pixels[i * 4 + 3] as u16;
                            let r = ((255 - c) * (255 - k) / 255) as u8;
                            let g = ((255 - m) * (255 - k) / 255) as u8;
                            let b = ((255 - y) * (255 - k) / 255) as u8;
                            rgba.extend_from_slice(&[r, g, b, alpha[i]]);
                        }
                    }
                    _ => continue,
                }
                encode_rgba_to_png(w as usize, h as usize, &rgba)
                    .map(|b| png_bytes = b)
            } else {
                use image::codecs::png::PngEncoder;
                use image::{ColorType, ImageEncoder};
                match channels {
                    1 => PngEncoder::new(&mut png_bytes)
                        .write_image(&raw_pixels[..expected], w, h, ColorType::L8.into())
                        .map_err(|e| format!("PNG kodlama hatası: {}", e)),
                    3 => PngEncoder::new(&mut png_bytes)
                        .write_image(&raw_pixels[..expected], w, h, ColorType::Rgb8.into())
                        .map_err(|e| format!("PNG kodlama hatası: {}", e)),
                    4 => {
                        let mut rgb = Vec::with_capacity(px_count * 3);
                        for i in 0..px_count {
                            let c = raw_pixels[i * 4] as u16;
                            let m = raw_pixels[i * 4 + 1] as u16;
                            let y = raw_pixels[i * 4 + 2] as u16;
                            let k = raw_pixels[i * 4 + 3] as u16;
                            rgb.push(((255 - c) * (255 - k) / 255) as u8);
                            rgb.push(((255 - m) * (255 - k) / 255) as u8);
                            rgb.push(((255 - y) * (255 - k) / 255) as u8);
                        }
                        PngEncoder::new(&mut png_bytes)
                            .write_image(&rgb, w, h, ColorType::Rgb8.into())
                            .map_err(|e| format!("PNG kodlama hatası: {}", e))
                    }
                    _ => continue,
                }
            };

            if encode_res.is_ok() && !png_bytes.is_empty() {
                global_seq += 1;
                let file_path = out_dir.join(format!(
                    "sayfa_{:03}_gorsel_{:03}.png",
                    page_idx + 1,
                    global_seq
                ));
                std::fs::write(&file_path, &png_bytes)
                    .map_err(|e| format!("Görsel yazılamadı ({}): {}", file_path.display(), e))?;
                extracted.push(ExtractedImageInfo {
                    file_path,
                    page_index: page_idx,
                    width: w,
                    height: h,
                    format: "png".to_string(),
                });
            }
        }
    }

    Ok(extracted)
}

/// Disk üzerindeki PDF'ten tüm gömülü görselleri belirtilen çıkış klasörüne toplu çıkarır.
#[allow(dead_code)]
pub fn extract_embedded_images(
    pdf_path: &Path,
    out_dir: &Path,
) -> Result<Vec<ExtractedImageInfo>, String> {
    let raw = std::fs::read(pdf_path)
        .map_err(|e| format!("PDF okunamadı ({}): {}", pdf_path.display(), e))?;
    extract_embedded_images_from_slice(&raw, out_dir)
}
