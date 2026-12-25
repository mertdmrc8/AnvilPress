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
use hayro::hayro_syntax::{LoadPdfError, Pdf as HayroPdf};
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{PixmapSettings, RenderCache, RenderSettings};
use image::codecs::jpeg::JpegEncoder;
use lopdf::content::{Content, Operation};
use lopdf::encryption::crypt_filters::{Aes128CryptFilter, Aes256CryptFilter, CryptFilter};
use lopdf::encryption::{EncryptionState, EncryptionVersion, Permissions};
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

pub(crate) fn downscale_for_gpu_preview(
    img: image::DynamicImage,
    max_dim: u32,
) -> image::DynamicImage {
    let longest = img.width().max(img.height());
    if max_dim > 0 && longest > max_dim {
        img.resize(max_dim, max_dim, image::imageops::FilterType::Triangle)
    } else {
        img
    }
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

/// Arka plan işçi iş parçacığı için yeniden kullanılabilir `HayroPdf` tutucusu.
pub type LoadedHayroPdf = HayroPdf;
pub type PdfRenderCache<'a> = RenderCache<'a>;

pub fn new_render_cache<'a>() -> PdfRenderCache<'a> {
    RenderCache::new()
}

pub fn load_hayro_pdf(bytes: Arc<Vec<u8>>) -> Result<HayroPdf, String> {
    catch_unwind(AssertUnwindSafe(|| HayroPdf::new(bytes)))
        .map_err(|_| "PDF motoru bu belgeyi ayrıştırırken beklenmeyen bir hata yakaladı.".to_string())?
        .map_err(|e| format!("PDF açılamadı (şifreli veya bozuk olabilir): {:?}", e))
}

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
        let parsed = load_hayro_pdf(bytes)?;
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
    let cache = RenderCache::new();
    render_hayro_page_with_cache(hpdf, &cache, page_idx, max_dimension_px)
}

pub fn render_hayro_page_with_cache<'a>(
    hpdf: &'a HayroPdf,
    cache: &RenderCache<'a>,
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

        let pixmap = hayro::render(
            page,
            cache,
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
    parse_pdf_metadata_with_password(data, None).map_err(|e| e.to_user_message())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PdfOpenError {
    PasswordRequired,
    WrongPassword,
    Other(String),
}

impl PdfOpenError {
    pub fn to_user_message(&self) -> String {
        match self {
            Self::PasswordRequired => {
                "Bu PDF parola korumalıdır. Açmak için parolayı girin.".to_string()
            }
            Self::WrongPassword => {
                "Girilen parola yanlış. Lütfen parolayı kontrol edip tekrar deneyin.".to_string()
            }
            Self::Other(msg) => msg.clone(),
        }
    }
}

/// Parolalı veya parolasız PDF açıcı (v1.11.0):
/// - Şifreli PDF açılışında parola yoksa `PdfOpenError::PasswordRequired`, parola hatalıysa `PdfOpenError::WrongPassword` döner.
/// - Doğru parola verildiğinde belgeyi bellek içinde `lopdf` ile şifresiz çalışma kopyasına çözer ki tüm düzenleme/arama/karartma araçları kesintisiz çalışsın.
pub fn parse_pdf_metadata_with_password(
    data: Vec<u8>,
    password: Option<&str>,
) -> Result<(Arc<Vec<u8>>, Vec<(f32, f32)>), PdfOpenError> {
    parse_pdf_metadata_with_password_and_info(data, password).map(|(arc, sizes, _)| (arc, sizes))
}

/// Şifreli ve şifresiz PDF'leri paniksiz ayrıştırır; kaynak PDF başlangıçta şifreliyse
/// şifre çözülmeden önceki özgün `PdfEncryptionInfo` bilgisini de döndürür (P0-1).
/// Şifresiz PDF'lerde (`/Encrypt` yoksa) ikinci tam `lopdf` ayrıştırmasını atlar (P1-perf).
pub fn parse_pdf_metadata_with_password_and_info(
    data: Vec<u8>,
    password: Option<&str>,
) -> Result<(Arc<Vec<u8>>, Vec<(f32, f32)>, Option<PdfEncryptionInfo>), PdfOpenError> {
    if data.len() < 16 {
        return Err(PdfOpenError::Other(
            "Dosya geçerli bir PDF değil (çok küçük).".to_string(),
        ));
    }
    let pw_str = password.unwrap_or("");
    let raw_arc = Arc::new(data);
    let hpdf = catch_unwind(AssertUnwindSafe(|| {
        HayroPdf::new_with_password(Arc::clone(&raw_arc), pw_str)
    }))
    .map_err(|_| {
        PdfOpenError::Other("PDF dosyası ayrıştırılırken motor hatası yakalandı.".to_string())
    })?
    .map_err(|e| match e {
        LoadPdfError::Decryption(_) => {
            if password.is_some() && !pw_str.is_empty() {
                PdfOpenError::WrongPassword
            } else {
                PdfOpenError::PasswordRequired
            }
        }
        other => PdfOpenError::Other(format!("PDF açılamadı (bozuk olabilir): {:?}", other)),
    })?;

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
        return Err(PdfOpenError::Other(
            "PDF belgesinde hiç sayfa bulunamadı.".to_string(),
        ));
    }

    let has_encrypt_marker = raw_arc.windows(8).any(|w| w == b"/Encrypt");
    let source_enc_info = if has_encrypt_marker || password.is_some() {
        let info = inspect_pdf_encryption_from_slice(raw_arc.as_slice());
        if info.is_encrypted {
            Some(info)
        } else {
            None
        }
    } else {
        None
    };

    // Parolalı belge başarıyla açıldıysa çalışma oturumu için şifresiz bellek kopyasına çöz
    if let Some(pw) = password {
        if !pw.is_empty() {
            if let Ok(decrypted) = decrypt_pdf_bytes_with_password(raw_arc.as_slice(), pw) {
                let dec_arc = Arc::new(decrypted);
                if let Ok(Ok(dec_pdf)) = catch_unwind(AssertUnwindSafe(|| {
                    HayroPdf::new(Arc::clone(&dec_arc))
                })) {
                    let dec_sizes: Vec<(f32, f32)> = dec_pdf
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
                    if !dec_sizes.is_empty() {
                        return Ok((dec_arc, dec_sizes, source_enc_info));
                    }
                }
            }
        }
    } else if has_encrypt_marker {
        // Yalnızca `/Encrypt` içeren (sahip parolasıyla kısıtlı ama kullanıcı parolasız) PDF'lerde
        // lopdf yükle; şifresiz PDF'lerde çift ayrıştırma YAPMA!
        if let Ok(Ok(mut doc)) = catch_unwind(AssertUnwindSafe(|| {
            Document::load_mem(raw_arc.as_slice())
        })) {
            let decrypted_ok = if doc.is_encrypted() {
                doc.decrypt("").is_ok()
            } else {
                doc.was_encrypted() || doc.encryption_state.is_some()
            };
            if decrypted_ok {
                if let Ok(enc_id) = doc.trailer.get(b"Encrypt").and_then(Object::as_reference) {
                    doc.objects.remove(&enc_id);
                }
                doc.trailer.remove(b"Encrypt");
                doc.encryption_state = None;
                if let Ok(clean) = save_doc_to_bytes(&mut doc) {
                    let clean_arc = Arc::new(clean);
                    if let Ok(Ok(_)) = catch_unwind(AssertUnwindSafe(|| {
                        HayroPdf::new(Arc::clone(&clean_arc))
                    })) {
                        return Ok((clean_arc, sizes, source_enc_info));
                    }
                }
            }
        }
    }

    Ok((raw_arc, sizes, source_enc_info))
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
    /// Belge diskten açılırken şifreli/izin korumalıysa özgün şifreleme bilgisi korunur (P0-1).
    pub source_encryption_info: Option<PdfEncryptionInfo>,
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
            source_encryption_info: None,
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
        let (arc, sizes, enc_info) = parse_pdf_metadata_with_password_and_info(data, None)
            .map_err(|e| e.to_user_message())?;
        self.set_loaded_document_with_encryption(arc, sizes, source_path, enc_info);
        Ok(())
    }

    pub fn set_loaded_document(
        &mut self,
        arc: Arc<Vec<u8>>,
        sizes: Vec<(f32, f32)>,
        source_path: Option<PathBuf>,
    ) {
        self.set_loaded_document_with_encryption(arc, sizes, source_path, None);
    }

    pub fn set_loaded_document_with_encryption(
        &mut self,
        arc: Arc<Vec<u8>>,
        sizes: Vec<(f32, f32)>,
        source_path: Option<PathBuf>,
        source_encryption_info: Option<PdfEncryptionInfo>,
    ) {
        self.bytes = Some(arc);
        self.page_sizes = sizes;
        self.source_path = source_path;
        self.source_encryption_info = source_encryption_info;
        self.dirty = false;
        self.selected_page = 0;
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.clean_undo_len = Some(0);
        self.notes_cache.clear();
        self.notes_cache_rev = u64::MAX;
        self.revision = self.revision.wrapping_add(1);
    }

    /// Belgenin diskteki orijinal kaynağının şifreli/izin korumalı olup olmadığını döndürür.
    pub fn is_source_encrypted(&self) -> bool {
        self.source_encryption_info
            .as_ref()
            .map(|i| i.is_encrypted)
            .unwrap_or(false)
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
        self.selected_page = self
            .selected_page
            .min(self.page_sizes.len().saturating_sub(1));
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
            .map(|p| {
                let (w, h) = p.render_dimensions();
                if w.is_finite() && h.is_finite() && w > 1.0 && h > 1.0 {
                    (w, h)
                } else {
                    (595.0, 842.0)
                }
            })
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
        let content_bytes = get_page_content_bounded(&doc, src_pid, MAX_CONTENT_STREAM_BYTES)?;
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
        let mut deleted_pids = std::collections::HashSet::new();
        let mut old_to_new_idx: HashMap<usize, usize> = HashMap::new();
        let mut keep: Vec<ObjectId> = Vec::with_capacity(page_ids.len() - sorted.len());
        for (i, &pid) in page_ids.iter().enumerate() {
            if sorted.binary_search(&i).is_ok() {
                deleted_pids.insert(pid);
            } else {
                old_to_new_idx.insert(i, keep.len());
                keep.push(pid);
            }
        }

        // Silinecek sayfalara ait ek açıklama / widget nesne kimliklerini topla
        let mut deleted_annot_ids = std::collections::HashSet::new();
        for &dpid in &deleted_pids {
            if let Ok(pdict) = doc.get_object(dpid).and_then(Object::as_dict) {
                if let Ok(annots_obj) = pdict.get(b"Annots") {
                    if let Ok(arr) = deref_obj(&doc, annots_obj).as_array() {
                        for item in arr {
                            if let Ok(aid) = item.as_reference() {
                                deleted_annot_ids.insert(aid);
                            }
                        }
                    }
                }
            }
        }

        // Mevcut `/Outlines` yer imlerini hayatta kalan sayfalara yeniden eşle
        let had_outlines = doc
            .trailer
            .get(b"Root")
            .and_then(Object::as_reference)
            .ok()
            .and_then(|rid| doc.get_object(rid).and_then(Object::as_dict).ok())
            .map(|cat| cat.has(b"Outlines"))
            .unwrap_or(false);
        let remapped_bookmarks: Vec<PdfBookmarkItem> = if had_outlines {
            read_bookmarks_from_doc(&doc, &page_ids)
                .into_iter()
                .filter_map(|mut bm| {
                    old_to_new_idx.get(&bm.page_index).map(|&new_idx| {
                        bm.page_index = new_idx;
                        bm
                    })
                })
                .collect()
        } else {
            Vec::new()
        };

        let pages_root = get_pages_root_id(&doc)?;
        rebuild_flat_page_tree(&mut doc, pages_root, &keep)?;

        if had_outlines {
            let _ = write_bookmarks_into_doc(&mut doc, &remapped_bookmarks);
        }
        purge_acroform_fields_by_ids_or_pages(&mut doc, &deleted_annot_ids, &deleted_pids);
        if let Ok(cat_id) = doc.trailer.get(b"Root").and_then(Object::as_reference) {
            if let Ok(cat) = doc.get_object_mut(cat_id).and_then(Object::as_dict_mut) {
                cat.remove(b"StructTreeRoot");
                cat.remove(b"PageLabels");
            }
        }
        strip_struct_tree_in_doc(&mut doc);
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
        let font_res = ensure_turkish_pdf_font(&mut doc, pid, font.pdf_base_font())?;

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
                let encoded = encode_cp1254_turkish(line);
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
        self.add_highlights_batch(page_idx, &[norm_rect], rgb)
    }

    /// Birden fazla vurgu kutusunu tek atomik Geri Al (Undo) adımıyla sayfaya ekler (v1.11.1).
    pub fn add_highlights_batch(
        &mut self,
        page_idx: usize,
        norm_rects: &[[f32; 4]],
        rgb: [f32; 3],
    ) -> Result<(), String> {
        if norm_rects.is_empty() {
            return Ok(());
        }
        let mut doc = self.load_lopdf()?;
        let page_ids = ordered_page_ids(&doc)?;
        let pid = *page_ids
            .get(page_idx)
            .ok_or_else(|| "Geçersiz sayfa.".to_string())?;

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

        let mut ops = Vec::with_capacity(norm_rects.len() * 2 + 4);
        ops.push(Operation::new("q", vec![]));
        ops.push(Operation::new("gs", vec![Object::Name(gs_name.into_bytes())]));
        ops.push(Operation::new(
            "rg",
            vec![rgb[0].into(), rgb[1].into(), rgb[2].into()],
        ));
        for &norm_rect in norm_rects {
            let pdf_box = norm_rect_to_pdf_box(&doc, pid, norm_rect)?;
            let w = (pdf_box[2] - pdf_box[0]).max(4.0);
            let h = (pdf_box[3] - pdf_box[1]).max(4.0);
            ops.push(Operation::new(
                "re",
                vec![pdf_box[0].into(), pdf_box[1].into(), w.into(), h.into()],
            ));
            ops.push(Operation::new("f", vec![]));
        }
        ops.push(Operation::new("Q", vec![]));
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
        let old_page_box = get_page_box(&doc, pid);
        let old_rot = ((get_page_rotation(&doc, pid) % 360) + 360) % 360;
        let pdf_box = norm_rect_to_pdf_box(&doc, pid, norm_rect)?;
        remove_intersecting_annots(&mut doc, pid, pdf_box);

        let (vis_w, vis_h) = self
            .page_sizes
            .get(page_idx)
            .copied()
            .unwrap_or((595.0, 842.0));
        remap_page_annots_to_upright(&mut doc, pid, old_page_box, old_rot, vis_w, vis_h);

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

        strip_struct_tree_in_doc(&mut doc);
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
        let updated_notes = if self.byte_len() > 32 * 1024 * 1024 {
            let mut preserved = self.notes_cache.clone();
            preserved.entry(page_idx).or_default().push(PageNote {
                norm_pos: [norm_pt[0].clamp(0.0, 0.96), norm_pt[1].clamp(0.0, 0.96)],
                content: trimmed.to_string(),
            });
            preserved
        } else {
            extract_all_page_notes_from_doc(&doc)
        };
        self.commit_edited_bytes(out)?;
        self.notes_cache = updated_notes;
        self.notes_cache_rev = self.revision;
        Ok(())
    }

    /// Önbellekli sayfa notları okuyucu — UI iş parçacığında ASLA senkron `lopdf::Document::load_mem` çağırmaz (P0-2)!
    /// Notlar arka plan PDF işçisinden revizyon başına tek bir `lopdf` geçişiyle `set_all_page_notes_cache` üzerinden doldurulur.
    pub fn list_page_notes_cached(&mut self, page_idx: usize) -> Vec<PageNote> {
        if self.notes_cache_rev != self.revision {
            return Vec::new();
        }
        self.notes_cache.get(&page_idx).cloned().unwrap_or_default()
    }

    pub fn has_notes_cache_for_current_rev(&self) -> bool {
        self.notes_cache_rev == self.revision
    }

    pub fn set_all_page_notes_cache(&mut self, rev: u64, map: HashMap<usize, Vec<PageNote>>) {
        if rev == self.revision {
            self.notes_cache = map;
            self.notes_cache_rev = rev;
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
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
        extract_page_notes_for_pid(&doc, pid)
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

fn extract_page_notes_for_pid(doc: &Document, pid: ObjectId) -> Vec<PageNote> {
    let page_box = get_page_box(doc, pid);
    let rot = ((get_page_rotation(doc, pid) % 360) + 360) % 360;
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
            .and_then(|o| deref_obj(doc, o).as_name().ok())
            .map(|n| n == b"Text")
            .unwrap_or(false);
        if !is_text {
            continue;
        }
        let content = d
            .get(b"Contents")
            .ok()
            .and_then(|o| deref_obj(doc, o).as_str().ok())
            .map(decode_pdf_text_string)
            .unwrap_or_default();
        if content.is_empty() {
            continue;
        }
        let rect = d
            .get(b"Rect")
            .ok()
            .and_then(|o| parse_rect_array_doc(doc, o))
            .unwrap_or([page_box[0], page_box[1], page_box[0] + 16.0, page_box[1] + 16.0]);
        let nr = pdf_box_to_norm_rect(page_box, rot, rect);
        out.push(PageNote {
            norm_pos: [nr[0].clamp(0.0, 0.96), nr[1].clamp(0.0, 0.96)],
            content,
        });
    }
    out
}

/// Önceden ayrıştırılmış tek bir `lopdf::Document` üzerinden tüm sayfaların yapışkan notlarını O(P) tek geçişte çıkarır.
pub(crate) fn extract_all_page_notes_from_doc(doc: &Document) -> HashMap<usize, Vec<PageNote>> {
    let mut map = HashMap::new();
    let Ok(page_ids) = ordered_page_ids(doc) else {
        return map;
    };
    for (idx, &pid) in page_ids.iter().enumerate() {
        let notes = extract_page_notes_for_pid(doc, pid);
        if !notes.is_empty() {
            map.insert(idx, notes);
        }
    }
    map
}

/// Tek `lopdf` geçişiyle belgedeki tüm sayfaların yapışkan notlarını arka plan işçisi için çıkarır (P0-2).
#[allow(dead_code)]
pub fn extract_all_page_notes_from_slice(raw: &[u8]) -> HashMap<usize, Vec<PageNote>> {
    let Ok(doc) = load_lopdf_from_slice(raw) else {
        return HashMap::new();
    };
    extract_all_page_notes_from_doc(&doc)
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

const MAX_CONTENT_STREAM_BYTES: usize = 32 * 1024 * 1024;

fn decompress_stream_bounded(stream: &Stream, max_bytes: usize) -> Result<Vec<u8>, String> {
    if stream.dict.get(b"Filter").is_err() {
        if stream.content.len() > max_bytes {
            return Err("PDF içerik akışı 32 MiB güvenlik sınırını aşıyor.".to_string());
        }
        return Ok(stream.content.clone());
    }
    stream
        .decompressed_content_with_limit(max_bytes)
        .map_err(|e| format!("PDF içerik akışı açılamadı veya güvenlik sınırını aştı: {}", e))
}

fn get_page_content_bounded(
    doc: &Document,
    pid: ObjectId,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let Ok(page_dict) = doc.get_object(pid).and_then(Object::as_dict) else {
        return Ok(Vec::new());
    };
    let Ok(contents_obj) = page_dict.get(b"Contents") else {
        return Ok(Vec::new());
    };
    let stream_ids: Vec<ObjectId> = match contents_obj {
        Object::Reference(id) => match doc.get_object(*id) {
            Ok(Object::Stream(_)) => vec![*id],
            Ok(Object::Array(arr)) => arr
                .iter()
                .filter_map(|o| o.as_reference().ok())
                .collect(),
            _ => Vec::new(),
        },
        Object::Array(arr) => arr
            .iter()
            .filter_map(|o| o.as_reference().ok())
            .collect(),
        _ => Vec::new(),
    };
    let mut out = Vec::new();
    for sid in stream_ids {
        let Ok(st) = doc.get_object(sid).and_then(Object::as_stream) else {
            continue;
        };
        let remaining = max_bytes.saturating_sub(out.len());
        if remaining == 0 {
            return Err("Sayfa içerik akışı 32 MiB güvenlik sınırını aşıyor.".to_string());
        }
        let chunk = match decompress_stream_bounded(st, remaining) {
            Ok(b) => b,
            Err(_) if st.content.len() <= remaining => st.content.clone(),
            Err(e) => return Err(e),
        };
        if !out.is_empty() {
            out.push(b'\n');
        }
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err("Sayfa içerik akışı 32 MiB güvenlik sınırını aşıyor.".to_string());
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn decode_text_op_for_search(
    op: &Operation,
    font_enc: Option<&lopdf::Encoding<'_>>,
    font_size: f32,
    horiz_scale: f32,
    char_space: f32,
    word_space: f32,
) -> (Vec<(char, f32, f32)>, f32) {
    let fs = font_size.abs().max(1e-3);
    let hs = horiz_scale.clamp(0.01, 100.0);
    let mut chars_out: Vec<(char, f32, f32)> = Vec::new();
    let mut cursor_x = 0.0_f32;

    let push_str = |s: &str, out: &mut Vec<(char, f32, f32)>, cx: &mut f32| {
        for ch in s.chars() {
            let extra = (char_space + if ch == ' ' { word_space } else { 0.0 }) * hs;
            let cw = (estimate_char_width_em(ch) * fs * hs + extra).max(0.0);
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
    let mut state_stack: Vec<([f32; 6], f32, f32, f32, f32, f32, Option<Vec<u8>>)> = Vec::new();
    let mut tm: [f32; 6] = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
    let mut tlm: [f32; 6] = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
    let mut font_size: f32 = 12.0;
    let mut leading: f32 = 14.4;
    let mut horiz_scale: f32 = 1.0;
    let mut char_space: f32 = 0.0;
    let mut word_space: f32 = 0.0;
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
                state_stack.push((
                    ctm,
                    font_size,
                    leading,
                    horiz_scale,
                    char_space,
                    word_space,
                    cur_font.clone(),
                ));
            }
            "Q" => {
                if let Some((prev_ctm, prev_fs, prev_tl, prev_hs, prev_tc, prev_tw, prev_font)) =
                    state_stack.pop()
                {
                    ctm = prev_ctm;
                    font_size = prev_fs;
                    leading = prev_tl;
                    horiz_scale = prev_hs;
                    char_space = prev_tc;
                    word_space = prev_tw;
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
            "Tc" => {
                if let Some(tc) = op.operands.first().and_then(obj_to_f32) {
                    char_space = tc;
                }
            }
            "Tw" => {
                if let Some(tw) = op.operands.first().and_then(obj_to_f32) {
                    word_space = tw;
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
                                    if let Ok(child_bytes) = decompress_stream_bounded(
                                        stream,
                                        MAX_CONTENT_STREAM_BYTES,
                                    )
                                    .or_else(|_| {
                                        if stream.content.len() <= MAX_CONTENT_STREAM_BYTES {
                                            Ok(stream.content.clone())
                                        } else {
                                            Err(String::new())
                                        }
                                    }) {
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
                if op.operator == "\"" {
                    if let Some(aw) = op.operands.first().and_then(obj_to_f32) {
                        word_space = aw;
                    }
                    if let Some(ac) = op.operands.get(1).and_then(obj_to_f32) {
                        char_space = ac;
                    }
                }
                let is_newline_op = op.operator == "'" || op.operator == "\"";
                if is_newline_op {
                    flush_line(&mut cur_chars, &mut cur_boxes, &mut last_baseline, lines);
                    tlm = mat_mul(tlm, [1.0, 0.0, 0.0, 1.0, 0.0, -leading]);
                    tm = tlm;
                }
                let total_mat = mat_mul(ctm, tm);
                let font_enc = cur_font.as_ref().and_then(|f| font_encodings.get(f));
                let (op_chars, adv_x) = decode_text_op_for_search(
                    op,
                    font_enc,
                    font_size,
                    horiz_scale,
                    char_space,
                    word_space,
                );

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
    let Ok(content_bytes) = get_page_content_bounded(doc, pid, MAX_CONTENT_STREAM_BYTES) else {
        return None;
    };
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
$pw = [double][Math]::Max(1, $bmp.PixelWidth)
$ph = [double][Math]::Max(1, $bmp.PixelHeight)
$ci = [System.Globalization.CultureInfo]::InvariantCulture
foreach ($ln in $res.Lines) {{
  $t = ($ln.Text -replace "[\r\n\t]+", " ").Trim()
  if ([string]::IsNullOrEmpty($t)) {{ continue }}
  $minX = 1e9; $minY = 1e9; $maxX = 0.0; $maxY = 0.0
  foreach ($w in $ln.Words) {{
    $r = $w.BoundingRect
    if ($r.X -lt $minX) {{ $minX = $r.X }}
    if ($r.Y -lt $minY) {{ $minY = $r.Y }}
    if (($r.X + $r.Width) -gt $maxX) {{ $maxX = $r.X + $r.Width }}
    if (($r.Y + $r.Height) -gt $maxY) {{ $maxY = $r.Y + $r.Height }}
  }}
  if ($maxX -gt $minX -and $maxY -gt $minY) {{
    $nx0 = ($minX / $pw).ToString('F4', $ci)
    $ny0 = ($minY / $ph).ToString('F4', $ci)
    $nx1 = ($maxX / $pw).ToString('F4', $ci)
    $ny1 = ($maxY / $ph).ToString('F4', $ci)
    Write-Output "$nx0,$ny0,$nx1,$ny1`t$t"
  }} else {{
    Write-Output "`t$t"
  }}
}}"#,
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
            let raw_out = String::from_utf8_lossy(&out.stdout).to_string();
            let ocr_lines: Vec<(Option<[f32; 4]>, String)> = raw_out
                .lines()
                .filter_map(|line| {
                    let (coords_part, txt_part) = match line.split_once('\t') {
                        Some((c, t)) => (Some(c.trim()), t.trim()),
                        None => (None, line.trim()),
                    };
                    if txt_part.is_empty() {
                        return None;
                    }
                    let rect = coords_part.and_then(|cs| {
                        let nums: Vec<f32> = cs
                            .split(',')
                            .filter_map(|p| p.trim().parse::<f32>().ok())
                            .collect();
                        if nums.len() == 4 && nums.iter().all(|v| v.is_finite()) {
                            Some([
                                nums[0].clamp(0.0, 1.0),
                                nums[1].clamp(0.0, 1.0),
                                nums[2].clamp(0.0, 1.0),
                                nums[3].clamp(0.0, 1.0),
                            ])
                        } else {
                            None
                        }
                    });
                    Some((rect, txt_part.to_string()))
                })
                .collect();
            if ocr_lines.is_empty() {
                continue;
            }

            let font_res = ensure_turkish_helvetica_font(&mut doc, pid)?;
            let pbox = get_page_box(&doc, pid);
            let rot = ((get_page_rotation(&doc, pid) % 360) + 360) % 360;
            let mut ops = vec![
                Operation::new("q", vec![]),
                Operation::new("BT", vec![]),
                Operation::new("Tr", vec![3.into()]),
            ];
            let mut fallback_idx = 0usize;
            for (rect_opt, line_txt) in &ocr_lines {
                let target_box = if let Some(nr) = rect_opt {
                    norm_rect_to_pdf_box(&doc, pid, *nr).unwrap_or(pbox)
                } else {
                    let y_off = (fallback_idx as f32) * 14.0;
                    fallback_idx += 1;
                    [
                        pbox[0] + 12.0,
                        (pbox[3] - 24.0 - y_off).max(pbox[1] + 6.0),
                        (pbox[2] - 12.0).max(pbox[0] + 24.0),
                        (pbox[3] - 12.0 - y_off).max(pbox[1] + 18.0),
                    ]
                };
                let box_h = (target_box[3] - target_box[1]).abs();
                let fs = (box_h * 0.82).clamp(6.0, 36.0);
                let (tx, ty, a, b, c, d) = upright_text_matrix(target_box, fs, rot);
                let enc = encode_cp1254_turkish(line_txt);
                ops.push(Operation::new(
                    "Tf",
                    vec![Object::Name(font_res.as_bytes().to_vec()), fs.into()],
                ));
                ops.push(Operation::new(
                    "Tm",
                    vec![a.into(), b.into(), c.into(), d.into(), tx.into(), ty.into()],
                ));
                ops.push(Operation::new("Tj", vec![Object::string_literal(enc)]));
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

/// Türkçe uyumlu büyük harfe çevirme (`i` → `İ`, `ı` → `I`, `ş` → `Ş`, `ğ` → `Ğ`, `ç` → `Ç`, `ö` → `Ö`, `ü` → `Ü`).
pub fn uppercase_turkish(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            'i' => out.push('İ'),
            'ı' => out.push('I'),
            'ş' => out.push('Ş'),
            'ğ' => out.push('Ğ'),
            'ç' => out.push('Ç'),
            'ö' => out.push('Ö'),
            'ü' => out.push('Ü'),
            other => {
                for uc in other.to_uppercase() {
                    out.push(uc);
                }
            }
        }
    }
    out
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
    if raw.is_empty() {
        return Err("PDF dosyası boş (0 bayt).".to_string());
    }
    let mut doc = catch_unwind(AssertUnwindSafe(|| Document::load_mem(raw)))
        .map_err(|_| "PDF nesneleri ayrıştırılırken beklenmeyen bir hata yakalandı.".to_string())?
        .map_err(|e| format!("PDF ayrıştırılamadı: {}", e))?;
    if doc.is_encrypted() {
        if doc.decrypt("").is_err() {
            return Err("Bu PDF şifre korumalı olduğu için düzenlenemez.".to_string());
        }
    }
    // PDF 1.5+ sıkıştırılmış nesne akışları (/ObjStm) ve çapraz başvuru akışları (/XRef)
    // `Document::load_mem` tarafından zaten `doc.objects` içine açılmıştır; artıkları temizle.
    doc.objects.retain(|_, obj| {
        !obj.as_stream()
            .ok()
            .and_then(|s| s.dict.get(b"Type").ok())
            .and_then(|t| t.as_name().ok())
            .map(|n| n == b"ObjStm" || n == b"XRef")
            .unwrap_or(false)
    });
    Ok(doc)
}

pub(crate) fn pdf_page_count_from_slice(raw: &[u8]) -> Result<usize, String> {
    let doc = load_lopdf_from_slice(raw)?;
    let count = doc.get_pages().len();
    if count == 0 {
        return Err("PDF belgesinde geçerli sayfa bulunamadı.".to_string());
    }
    Ok(count)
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
    let content_bytes = get_page_content_bounded(doc, src_pid, MAX_CONTENT_STREAM_BYTES)?;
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

#[cfg(windows)]
fn to_win32_long_path_wide(p: &Path) -> Vec<u16> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().map(|d| d.join(p)).unwrap_or_else(|_| p.to_path_buf())
    };
    let s = abs.to_string_lossy();
    let normalized = s.replace('/', "\\");
    let final_str = if normalized.len() >= 240 && !normalized.starts_with(r"\\?\") {
        if let Some(unc) = normalized.strip_prefix(r"\\") {
            format!(r"\\?\UNC\{}", unc)
        } else {
            format!(r"\\?\{}", normalized)
        }
    } else {
        normalized
    };
    OsStr::new(&final_str)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn to_fs_long_path(p: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let abs = if p.is_absolute() {
            p.to_path_buf()
        } else {
            std::env::current_dir().map(|d| d.join(p)).unwrap_or_else(|_| p.to_path_buf())
        };
        let s = abs.to_string_lossy();
        let normalized = s.replace('/', "\\");
        if normalized.len() >= 240 && !normalized.starts_with(r"\\?\") {
            if let Some(unc) = normalized.strip_prefix(r"\\") {
                return PathBuf::from(format!(r"\\?\UNC\{}", unc));
            }
            return PathBuf::from(format!(r"\\?\{}", normalized));
        }
        PathBuf::from(normalized)
    }
    #[cfg(not(windows))]
    {
        p.to_path_buf()
    }
}

fn stage_bytes_to_temp(path: &Path, bytes: &[u8]) -> Result<PathBuf, String> {
    let target_fs = to_fs_long_path(path);
    if let Some(parent) = target_fs.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("Hedef klasör oluşturulamadı ({}): {}", parent.display(), e))?;
        }
    }
    let seq = PDF_ATOMIC_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = target_fs.with_file_name(format!(".ap{}_{}.tmp", std::process::id(), seq));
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

pub fn commit_staged_file(tmp: &Path, path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
        const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
        const ERROR_ACCESS_DENIED: u32 = 5;
        const ERROR_SHARING_VIOLATION: u32 = 32;
        #[link(name = "kernel32")]
        extern "system" {
            fn MoveFileExW(src: *const u16, dst: *const u16, flags: u32) -> i32;
            fn GetLastError() -> u32;
        }
        let src_w = to_win32_long_path_wide(tmp);
        let dst_w = to_win32_long_path_wide(path);
        let mut last_err: u32 = 0;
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
            last_err = unsafe { GetLastError() };
            if attempt < 3 && (last_err == ERROR_SHARING_VIOLATION || last_err == ERROR_ACCESS_DENIED) {
                std::thread::sleep(std::time::Duration::from_millis(25 * (attempt as u64 + 1)));
                continue;
            }
            break;
        }
        let _ = std::fs::remove_file(tmp);
        if last_err == ERROR_SHARING_VIOLATION || last_err == ERROR_ACCESS_DENIED {
            Err(format!(
                "Dosya kaydedilemedi (hedef dosya başka bir programda açık veya kilitli olabilir): {}",
                path.display()
            ))
        } else {
            Err(format!(
                "Dosya kaydedilemedi (Windows hata kodu {}): {}",
                last_err,
                path.display()
            ))
        }
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(tmp, path).map_err(|e| {
            let _ = std::fs::remove_file(tmp);
            format!("Dosya kaydedilemedi: {}", e)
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
        let is_skip_node = obj
            .as_dict()
            .ok()
            .and_then(|d| d.get(b"Type").ok())
            .and_then(|t| t.as_name().ok())
            .map(|n| n == b"Pages")
            .unwrap_or(false)
            || obj
                .as_stream()
                .ok()
                .and_then(|s| s.dict.get(b"Type").ok())
                .and_then(|t| t.as_name().ok())
                .map(|n| n == b"ObjStm" || n == b"XRef")
                .unwrap_or(false);
        if is_skip_node {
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

fn build_turkish_pdf_font(doc: &mut Document, base_font: &str) -> ObjectId {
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
        "BaseFont" => base_font,
        "Encoding" => Object::Reference(enc_id),
    })
}

fn build_turkish_helvetica_font(doc: &mut Document) -> ObjectId {
    build_turkish_pdf_font(doc, "Helvetica")
}

fn ensure_turkish_pdf_font(
    doc: &mut Document,
    pid: ObjectId,
    base_font: &str,
) -> Result<String, String> {
    let font_id = build_turkish_pdf_font(doc, base_font);
    let name = format!("AnvilTF{}", font_id.0);
    register_page_resource(doc, pid, b"Font", name.as_bytes(), Object::Reference(font_id))?;
    Ok(name)
}

fn ensure_turkish_helvetica_font(doc: &mut Document, pid: ObjectId) -> Result<String, String> {
    ensure_turkish_pdf_font(doc, pid, "Helvetica")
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

fn purge_acroform_field_array(
    doc: &mut Document,
    arr: Vec<Object>,
    removed_ids: &std::collections::HashSet<ObjectId>,
    deleted_pages: &std::collections::HashSet<ObjectId>,
    depth: usize,
) -> Vec<Object> {
    if depth > 12 {
        return arr;
    }
    let mut kept = Vec::with_capacity(arr.len());
    for item in arr {
        let Ok(fid) = item.as_reference() else {
            kept.push(item);
            continue;
        };
        if removed_ids.contains(&fid) {
            if let Ok(fd) = doc.get_object_mut(fid).and_then(Object::as_dict_mut) {
                fd.remove(b"V");
                fd.remove(b"DV");
                fd.remove(b"RV");
                fd.remove(b"AP");
            }
            continue;
        }
        let owned_by_deleted_page = doc
            .get_object(fid)
            .and_then(Object::as_dict)
            .ok()
            .and_then(|d| d.get(b"P").and_then(Object::as_reference).ok())
            .map(|p| deleted_pages.contains(&p))
            .unwrap_or(false);
        if owned_by_deleted_page {
            if let Ok(fd) = doc.get_object_mut(fid).and_then(Object::as_dict_mut) {
                fd.remove(b"V");
                fd.remove(b"DV");
                fd.remove(b"RV");
                fd.remove(b"AP");
            }
            continue;
        }
        let kids_opt = doc
            .get_object(fid)
            .and_then(Object::as_dict)
            .ok()
            .and_then(|d| d.get(b"Kids").ok())
            .and_then(|k| deref_obj(doc, k).as_array().cloned().ok());
        if let Some(kids) = kids_opt {
            let had_kids = !kids.is_empty();
            let new_kids =
                purge_acroform_field_array(doc, kids, removed_ids, deleted_pages, depth + 1);
            if had_kids && new_kids.is_empty() {
                if let Ok(fd) = doc.get_object_mut(fid).and_then(Object::as_dict_mut) {
                    fd.remove(b"V");
                    fd.remove(b"DV");
                    fd.remove(b"RV");
                    fd.remove(b"Kids");
                }
                continue;
            }
            if let Ok(fd) = doc.get_object_mut(fid).and_then(Object::as_dict_mut) {
                fd.set("Kids", Object::Array(new_kids));
            }
        }
        kept.push(item);
    }
    kept
}

fn purge_acroform_fields_by_ids_or_pages(
    doc: &mut Document,
    removed_ids: &std::collections::HashSet<ObjectId>,
    deleted_pages: &std::collections::HashSet<ObjectId>,
) {
    if removed_ids.is_empty() && deleted_pages.is_empty() {
        return;
    }
    let Ok(root_id) = doc.trailer.get(b"Root").and_then(Object::as_reference) else {
        return;
    };
    let af_obj_opt = doc
        .get_object(root_id)
        .and_then(Object::as_dict)
        .ok()
        .and_then(|cat| cat.get(b"AcroForm").cloned().ok());
    let Some(af_obj) = af_obj_opt else { return };

    match af_obj {
        Object::Reference(af_id) => {
            let fields_opt = doc
                .get_object(af_id)
                .and_then(Object::as_dict)
                .ok()
                .and_then(|d| d.get(b"Fields").ok())
                .and_then(|f| deref_obj(doc, f).as_array().cloned().ok());
            if let Some(fields) = fields_opt {
                let new_fields =
                    purge_acroform_field_array(doc, fields, removed_ids, deleted_pages, 0);
                if new_fields.is_empty() {
                    if let Ok(cat) = doc.get_object_mut(root_id).and_then(Object::as_dict_mut) {
                        cat.remove(b"AcroForm");
                    }
                } else if let Ok(af_dict) = doc.get_object_mut(af_id).and_then(Object::as_dict_mut)
                {
                    af_dict.set("Fields", Object::Array(new_fields));
                }
            }
        }
        Object::Dictionary(mut af_dict) => {
            let fields_opt = af_dict
                .get(b"Fields")
                .ok()
                .and_then(|f| deref_obj(doc, f).as_array().cloned().ok());
            if let Some(fields) = fields_opt {
                let new_fields =
                    purge_acroform_field_array(doc, fields, removed_ids, deleted_pages, 0);
                if new_fields.is_empty() {
                    if let Ok(cat) = doc.get_object_mut(root_id).and_then(Object::as_dict_mut) {
                        cat.remove(b"AcroForm");
                    }
                } else {
                    af_dict.set("Fields", Object::Array(new_fields));
                    if let Ok(cat) = doc.get_object_mut(root_id).and_then(Object::as_dict_mut) {
                        cat.set("AcroForm", Object::Dictionary(af_dict));
                    }
                }
            }
        }
        _ => {}
    }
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
    let mut removed_ids = std::collections::HashSet::new();
    for item in arr {
        let arect = match item {
            Object::Reference(r) => doc
                .get_object(r)
                .and_then(Object::as_dict)
                .ok()
                .and_then(|d| d.get(b"Rect").ok())
                .and_then(|o| parse_rect_array_doc(doc, o)),
            Object::Dictionary(ref d) => d
                .get(b"Rect")
                .ok()
                .and_then(|o| parse_rect_array_doc(doc, o)),
            _ => None,
        };
        let intersects = arect
            .map(|r| r[0] < bx1 && r[2] > bx0 && r[1] < by1 && r[3] > by0)
            .unwrap_or(false);
        if intersects {
            if let Object::Reference(r) = item {
                removed_ids.insert(r);
            }
        } else {
            kept.push(item);
        }
    }
    if let Ok(d) = doc.get_object_mut(pid).and_then(Object::as_dict_mut) {
        if kept.is_empty() {
            d.remove(b"Annots");
        } else {
            d.set("Annots", Object::Array(kept));
        }
    }
    if !removed_ids.is_empty() {
        // Kaldırılan widget/not ek açıklamalarının /AP görünüm akışlarını ve /Parent alan değerlerini de temizle!
        let mut ap_stream_ids: Vec<ObjectId> = Vec::new();
        let mut parent_field_ids: Vec<ObjectId> = Vec::new();
        for &rid in &removed_ids {
            if let Ok(adict) = doc.get_object(rid).and_then(Object::as_dict) {
                if let Ok(ap_obj) = adict.get(b"AP") {
                    if let Some(ap_dict) = resolve_dict_from_obj(doc, ap_obj) {
                        for key in [b"N".as_slice(), b"R".as_slice(), b"D".as_slice()] {
                            if let Ok(Object::Reference(sid)) = ap_dict.get(key) {
                                ap_stream_ids.push(*sid);
                            }
                        }
                    }
                }
                if let Ok(Object::Reference(parent_id)) = adict.get(b"Parent") {
                    parent_field_ids.push(*parent_id);
                }
            }
        }
        for pid_field in parent_field_ids {
            if let Ok(pdict) = doc.get_object_mut(pid_field).and_then(Object::as_dict_mut) {
                pdict.remove(b"V");
                pdict.remove(b"DV");
                pdict.remove(b"RV");
                pdict.remove(b"AP");
            }
        }
        for sid in ap_stream_ids {
            doc.objects.remove(&sid);
        }
        for &rid in &removed_ids {
            doc.objects.remove(&rid);
        }
        let empty_pages = std::collections::HashSet::new();
        purge_acroform_fields_by_ids_or_pages(doc, &removed_ids, &empty_pages);
    }
}

/// Düzleştirme (`redact_area`) sonrasında sayfanın `Rotate`/`CropBox` sıfırlanmasından önce,
/// hayatta kalan ek açıklamaların `/Rect` koordinatlarını yeni dik `[0, 0, vis_w, vis_h]` alanına eşler.
fn remap_page_annots_to_upright(
    doc: &mut Document,
    pid: ObjectId,
    old_page_box: [f32; 4],
    old_rot: i32,
    vis_w: f32,
    vis_h: f32,
) {
    let box_unchanged = old_rot == 0
        && old_page_box[0].abs() < 0.5
        && old_page_box[1].abs() < 0.5
        && (old_page_box[2] - vis_w).abs() < 0.5
        && (old_page_box[3] - vis_h).abs() < 0.5;
    if box_unchanged {
        return;
    }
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
    let Some(mut arr) = existing else { return };
    let mut inline_changed = false;
    for item in &mut arr {
        match item {
            Object::Reference(r) => {
                let new_rect = doc
                    .get_object(*r)
                    .and_then(Object::as_dict)
                    .ok()
                    .and_then(|d| d.get(b"Rect").ok())
                    .and_then(|o| parse_rect_array_doc(doc, o))
                    .map(|old_r| {
                        let nr = pdf_box_to_norm_rect(old_page_box, old_rot, old_r);
                        let nx0 = nr[0] * vis_w;
                        let nx1 = nr[2] * vis_w;
                        let ny0 = (1.0 - nr[3]) * vis_h;
                        let ny1 = (1.0 - nr[1]) * vis_h;
                        vec![nx0.into(), ny0.into(), nx1.into(), ny1.into()]
                    });
                if let Some(nr_arr) = new_rect {
                    if let Ok(ad) = doc.get_object_mut(*r).and_then(Object::as_dict_mut) {
                        ad.set("Rect", Object::Array(nr_arr));
                    }
                }
            }
            Object::Dictionary(ref mut d) => {
                if let Some(old_r) = d
                    .get(b"Rect")
                    .ok()
                    .and_then(|o| parse_rect_array_doc(doc, o))
                {
                    let nr = pdf_box_to_norm_rect(old_page_box, old_rot, old_r);
                    let nx0 = nr[0] * vis_w;
                    let nx1 = nr[2] * vis_w;
                    let ny0 = (1.0 - nr[3]) * vis_h;
                    let ny1 = (1.0 - nr[1]) * vis_h;
                    d.set(
                        "Rect",
                        Object::Array(vec![nx0.into(), ny0.into(), nx1.into(), ny1.into()]),
                    );
                    inline_changed = true;
                }
            }
            _ => {}
        }
    }
    if inline_changed {
        if let Ok(pd) = doc.get_object_mut(pid).and_then(Object::as_dict_mut) {
            pd.set("Annots", Object::Array(arr));
        }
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
    let mut nx0 = f32::INFINITY;
    let mut ny0 = f32::INFINITY;
    let mut nx1 = f32::NEG_INFINITY;
    let mut ny1 = f32::NEG_INFINITY;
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
                    let child_bytes = decompress_stream_bounded(stream, MAX_CONTENT_STREAM_BYTES)
                        .unwrap_or_else(|_| {
                            if stream.content.len() <= MAX_CONTENT_STREAM_BYTES {
                                stream.content.clone()
                            } else {
                                Vec::new()
                            }
                        });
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
    let content_bytes = get_page_content_bounded(&doc, pid, MAX_CONTENT_STREAM_BYTES)?;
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
        let raw_bytes = decompress_stream_bounded(&orig_stream, MAX_CONTENT_STREAM_BYTES)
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
        let content_bytes = get_page_content_bounded(doc, pid, MAX_CONTENT_STREAM_BYTES)?;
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

fn lookup_name_tree<'a>(
    doc: &'a Document,
    node_obj: &'a Object,
    key: &[u8],
    depth: usize,
    visited: &mut std::collections::HashSet<ObjectId>,
) -> Option<&'a Object> {
    if depth > 16 {
        return None;
    }
    let dict = match node_obj {
        Object::Reference(id) => {
            if !visited.insert(*id) {
                return None;
            }
            doc.get_object(*id).and_then(Object::as_dict).ok()?
        }
        Object::Dictionary(d) => d,
        _ => return None,
    };
    if let Ok(limits_obj) = dict.get(b"Limits") {
        if let Ok(limits) = deref_obj(doc, limits_obj).as_array() {
            if limits.len() >= 2 {
                if let (Ok(lo), Ok(hi)) = (
                    deref_obj(doc, &limits[0]).as_str(),
                    deref_obj(doc, &limits[1]).as_str(),
                ) {
                    if key < lo || key > hi {
                        return None;
                    }
                }
            }
        }
    }
    if let Ok(names_obj) = dict.get(b"Names") {
        if let Ok(names) = deref_obj(doc, names_obj).as_array() {
            let mut i = 0;
            while i + 1 < names.len() {
                if let Ok(k) = deref_obj(doc, &names[i]).as_str() {
                    if k == key {
                        return Some(&names[i + 1]);
                    }
                }
                i += 2;
            }
        }
    }
    if let Ok(kids_obj) = dict.get(b"Kids") {
        if let Ok(kids) = deref_obj(doc, kids_obj).as_array() {
            for kid in kids {
                if let Some(found) = lookup_name_tree(doc, kid, key, depth + 1, visited) {
                    return Some(found);
                }
            }
        }
    }
    None
}

fn resolve_dest_page_idx_inner(
    doc: &Document,
    dest_obj: &Object,
    page_id_to_idx: &HashMap<ObjectId, usize>,
    depth: usize,
    visited_refs: &mut std::collections::HashSet<ObjectId>,
) -> Option<usize> {
    if depth > 8 {
        return None;
    }
    let resolved = match dest_obj {
        Object::Reference(r) => {
            if !visited_refs.insert(*r) {
                return None;
            }
            doc.get_object(*r).ok()?
        }
        other => other,
    };
    match resolved {
        Object::Array(arr) => {
            if let Some(first) = arr.first() {
                if let Ok(pid) = first.as_reference() {
                    return page_id_to_idx.get(&pid).copied();
                }
                if let Ok(idx) = first.as_i64() {
                    if idx >= 0 && (idx as usize) < page_id_to_idx.len() {
                        return Some(idx as usize);
                    }
                }
            }
            None
        }
        Object::Dictionary(d) => {
            let inner = d.get(b"D").ok()?;
            resolve_dest_page_idx_inner(doc, inner, page_id_to_idx, depth + 1, visited_refs)
        }
        Object::String(key, _) | Object::Name(key) => {
            let cat_id = doc.trailer.get(b"Root").and_then(Object::as_reference).ok()?;
            let cat_dict = doc.get_object(cat_id).and_then(Object::as_dict).ok()?;
            // 1) PDF 1.1 `/Catalog /Dests` sözlüğü
            if let Ok(dests_obj) = cat_dict.get(b"Dests") {
                let dests_dict_opt = match dests_obj {
                    Object::Reference(id) => doc.get_object(*id).and_then(Object::as_dict).ok(),
                    Object::Dictionary(d) => Some(d),
                    _ => None,
                };
                if let Some(dests_dict) = dests_dict_opt {
                    if let Ok(target) = dests_dict.get(key.as_slice()) {
                        if let Some(pg) = resolve_dest_page_idx_inner(
                            doc,
                            target,
                            page_id_to_idx,
                            depth + 1,
                            visited_refs,
                        ) {
                            return Some(pg);
                        }
                    }
                }
            }
            // 2) PDF 1.2+ `/Catalog /Names /Dests` isim ağacı (Name Tree)
            if let Ok(names_obj) = cat_dict.get(b"Names") {
                let names_dict_opt = match names_obj {
                    Object::Reference(id) => doc.get_object(*id).and_then(Object::as_dict).ok(),
                    Object::Dictionary(d) => Some(d),
                    _ => None,
                };
                if let Some(names_dict) = names_dict_opt {
                    if let Ok(dests_tree) = names_dict.get(b"Dests") {
                        let mut tree_visited = std::collections::HashSet::new();
                        if let Some(target) =
                            lookup_name_tree(doc, dests_tree, key.as_slice(), 0, &mut tree_visited)
                        {
                            return resolve_dest_page_idx_inner(
                                doc,
                                target,
                                page_id_to_idx,
                                depth + 1,
                                visited_refs,
                            );
                        }
                    }
                }
            }
            None
        }
        _ => None,
    }
}

fn resolve_dest_page_idx(
    doc: &Document,
    dest_obj: &Object,
    page_id_to_idx: &HashMap<ObjectId, usize>,
) -> Option<usize> {
    let mut visited = std::collections::HashSet::new();
    resolve_dest_page_idx_inner(doc, dest_obj, page_id_to_idx, 0, &mut visited)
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
    clear_catalog_xmp_metadata(&mut doc);
    doc.prune_objects();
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
    let safe_txt = encode_cp1254_turkish(trimmed);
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
        let font_name = ensure_turkish_pdf_font(&mut doc, pid, "Helvetica-Bold")?;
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
        let font_name = ensure_turkish_helvetica_font(&mut doc, pid)?;
        let num = start_num + seq;
        let label = tpl
            .replace("{n}", &num.to_string())
            .replace("{total}", &total.to_string());
        let safe = encode_cp1254_turkish(&label);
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
    let text = uppercase_turkish(label.trim());
    if text.is_empty() {
        return Err("Damga metni boş olamaz.".to_string());
    }
    let sub = uppercase_turkish(subtext.trim());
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

fn widget_mk_rotation(doc: &Document, oid: ObjectId) -> Option<i32> {
    let d = doc.get_object(oid).and_then(Object::as_dict).ok()?;
    let mk_obj = d.get(b"MK").ok()?;
    let mk = resolve_dict_from_obj(doc, mk_obj)?;
    let r = mk
        .get(b"R")
        .ok()
        .and_then(|o| deref_obj(doc, o).as_i64().ok())? as i32;
    Some(((r % 360) + 360) % 360)
}

fn effective_widget_rotation(doc: &Document, oid: ObjectId, page_rot: i32) -> i32 {
    let p_rot = ((page_rot % 360) + 360) % 360;
    match widget_mk_rotation(doc, oid) {
        Some(r) if r != 0 => r,
        _ => p_rot,
    }
}

fn resolve_widget_ap_n_stream_id(doc: &Document, wdict: &lopdf::Dictionary) -> Option<ObjectId> {
    let ap_obj = wdict.get(b"AP").ok()?;
    let ap = resolve_dict_from_obj(doc, ap_obj)?;
    let n_obj = ap.get(b"N").ok()?;
    match n_obj {
        Object::Reference(id) => match doc.get_object(*id).ok()? {
            Object::Stream(_) => Some(*id),
            Object::Dictionary(nd) => pick_ap_state_stream_id(doc, wdict, nd),
            _ => None,
        },
        Object::Dictionary(nd) => pick_ap_state_stream_id(doc, wdict, nd),
        _ => None,
    }
}

fn pick_ap_state_stream_id(
    doc: &Document,
    wdict: &lopdf::Dictionary,
    nd: &lopdf::Dictionary,
) -> Option<ObjectId> {
    let state_name = wdict
        .get(b"AS")
        .ok()
        .and_then(|o| deref_obj(doc, o).as_name().ok())
        .or_else(|| {
            wdict
                .get(b"V")
                .ok()
                .and_then(|o| deref_obj(doc, o).as_name().ok())
        });
    if let Some(sname) = state_name {
        if let Ok(Object::Reference(sid)) = nd.get(sname) {
            if matches!(doc.get_object(*sid), Ok(Object::Stream(_))) {
                return Some(*sid);
            }
        }
    }
    for (k, v) in nd.iter() {
        if k.as_slice() != b"Off" {
            if let Object::Reference(sid) = v {
                if matches!(doc.get_object(*sid), Ok(Object::Stream(_))) {
                    return Some(*sid);
                }
            }
        }
    }
    None
}

fn resolve_inherited_widget_attr<'a>(
    doc: &'a Document,
    wdict: &'a lopdf::Dictionary,
    key: &[u8],
) -> Option<Object> {
    if let Ok(v) = wdict.get(key) {
        return Some(v.clone());
    }
    let mut cur_parent = wdict.get(b"Parent").and_then(Object::as_reference).ok();
    let mut visited = std::collections::HashSet::new();
    while let Some(pid) = cur_parent {
        if !visited.insert(pid) {
            break;
        }
        let Ok(pd) = doc.get_object(pid).and_then(Object::as_dict) else {
            break;
        };
        if let Ok(v) = pd.get(key) {
            return Some(v.clone());
        }
        cur_parent = pd.get(b"Parent").and_then(Object::as_reference).ok();
    }
    None
}

fn build_text_appearance_stream(
    doc: &mut Document,
    font_id: ObjectId,
    rect: [f32; 4],
    value: &str,
    effective_rot: i32,
) -> Result<ObjectId, String> {
    let eff_rot = ((effective_rot % 360) + 360) % 360;
    let rw = (rect[2] - rect[0]).abs().max(8.0);
    let rh = (rect[3] - rect[1]).abs().max(8.0);
    let vis_h = if eff_rot == 90 || eff_rot == 270 {
        rw
    } else {
        rh
    };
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
            (vis_h * 0.60).clamp(7.0, 14.0)
        } else {
            ((vis_h / (lines.len() as f32 * 1.25)).min(12.0)).clamp(6.5, 12.0)
        };
        let leading = font_sz * 1.22;
        let (tx, ty, a, b, c, d) = upright_text_matrix([0.0, 0.0, rw, rh], font_sz, eff_rot);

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
        ops.push(Operation::new(
            "Tm",
            vec![a.into(), b.into(), c.into(), d.into(), tx.into(), ty.into()],
        ));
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
    effective_rot: i32,
) -> Result<ObjectId, String> {
    let eff_rot = ((effective_rot % 360) + 360) % 360;
    let rw = (rect[2] - rect[0]).abs().max(8.0);
    let rh = (rect[3] - rect[1]).abs().max(8.0);
    let local_box = [0.0, 0.0, rw, rh];
    let mut ops: Vec<Operation> = Vec::new();
    ops.push(Operation::new("q", vec![]));
    ops.push(Operation::new(
        "RG",
        vec![0.32_f32.into(), 0.37_f32.into(), 0.45_f32.into()],
    ));
    ops.push(Operation::new("w", vec![0.9_f32.into()]));
    ops.push(Operation::new(
        "re",
        vec![
            0.5_f32.into(),
            0.5_f32.into(),
            (rw - 1.0).max(2.0).into(),
            (rh - 1.0).max(2.0).into(),
        ],
    ));
    ops.push(Operation::new("S", vec![]));
    if checked {
        if is_radio {
            let c0 = map_box_uv(local_box, eff_rot, 0.26, 0.26);
            let c1 = map_box_uv(local_box, eff_rot, 0.74, 0.74);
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
        } else {
            let lw = (rw.min(rh) * 0.15).clamp(1.2, 2.8);
            let p0 = map_box_uv(local_box, eff_rot, 0.18, 0.48);
            let p1 = map_box_uv(local_box, eff_rot, 0.42, 0.22);
            let p2 = map_box_uv(local_box, eff_rot, 0.84, 0.78);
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
            let page_rot = page_ids
                .get(field.page_index)
                .map(|&pid| get_page_rotation(&doc, pid))
                .unwrap_or(0);
            let eff_rot = effective_widget_rotation(&doc, oid, page_rot);

            match field.kind {
                FormFieldKind::Text => {
                    let font_id = *ap_font_id.get_or_insert_with(|| build_turkish_helvetica_font(&mut doc));
                    let val_obj = if field.value.is_ascii() {
                        Object::string_literal(field.value.as_bytes().to_vec())
                    } else {
                        Object::string_literal(encode_utf16be_pdf(&field.value))
                    };
                    let ap_id =
                        build_text_appearance_stream(&mut doc, font_id, field.rect, &field.value, eff_rot)?;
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
                            build_button_appearance_stream(&mut doc, field.rect, false, true, eff_rot)?;
                        let off_ap =
                            build_button_appearance_stream(&mut doc, field.rect, false, false, eff_rot)?;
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
                            build_button_appearance_stream(&mut doc, field.rect, true, true, eff_rot)?;
                        let off_ap =
                            build_button_appearance_stream(&mut doc, field.rect, true, false, eff_rot)?;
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

    // Tüm sayfalardan `/Widget` ek açıklamalarını temizlemeden önce, `fields` listesinde
    // işlenmemiş (`/Ch`, `/Sig`, düğme vb.) widget'ların `/AP /N` görünümlerini veya `/Ch` değerlerini koru!
    let handled_widget_ids: std::collections::HashSet<ObjectId> =
        fields.iter().map(|f| f.obj_id).collect();

    for &pid in &page_ids {
        let rot = ((get_page_rotation(&doc, pid) % 360) + 360) % 360;
        enum PreservedWidget {
            ApStream {
                rect: [f32; 4],
                ap_id: ObjectId,
                bbox: [f32; 4],
            },
            ChoiceText {
                rect: [f32; 4],
                text: String,
            },
        }
        let mut preserved_items: Vec<PreservedWidget> = Vec::new();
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
                let (aid_opt, wdict_opt) = match item {
                    Object::Reference(aid) => {
                        (Some(*aid), doc.get_object(*aid).and_then(Object::as_dict).ok())
                    }
                    Object::Dictionary(d) => (None, Some(d)),
                    _ => (None, None),
                };
                let is_widget = wdict_opt
                    .and_then(|d| d.get(b"Subtype").ok())
                    .and_then(|o| deref_obj(&doc, o).as_name().ok())
                    .map(|n| n == b"Widget")
                    .unwrap_or(false);
                if !is_widget {
                    kept.push(item.clone());
                    continue;
                }
                let already_handled = aid_opt
                    .map(|id| handled_widget_ids.contains(&id))
                    .unwrap_or(false);
                if already_handled {
                    continue;
                }
                let Some(wdict) = wdict_opt else { continue };
                let Some(rect) = wdict
                    .get(b"Rect")
                    .ok()
                    .and_then(|o| parse_rect_array_doc(&doc, o))
                else {
                    continue;
                };
                if (rect[2] - rect[0]).abs() < 1.0 || (rect[3] - rect[1]).abs() < 1.0 {
                    continue;
                }
                if let Some(ap_id) = resolve_widget_ap_n_stream_id(&doc, wdict) {
                    if let Ok(ap_st) = doc.get_object(ap_id).and_then(Object::as_stream) {
                        let raw_bbox = ap_st
                            .dict
                            .get(b"BBox")
                            .ok()
                            .and_then(|o| parse_rect_array_doc(&doc, o))
                            .unwrap_or([0.0, 0.0, (rect[2] - rect[0]).max(1.0), (rect[3] - rect[1]).max(1.0)]);
                        let mat = ap_st
                            .dict
                            .get(b"Matrix")
                            .ok()
                            .and_then(|o| deref_obj(&doc, o).as_array().ok())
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
                        let c0 = mat_apply(mat, raw_bbox[0], raw_bbox[1]);
                        let c1 = mat_apply(mat, raw_bbox[2], raw_bbox[1]);
                        let c2 = mat_apply(mat, raw_bbox[0], raw_bbox[3]);
                        let c3 = mat_apply(mat, raw_bbox[2], raw_bbox[3]);
                        let tb = [
                            c0.0.min(c1.0).min(c2.0).min(c3.0),
                            c0.1.min(c1.1).min(c2.1).min(c3.1),
                            c0.0.max(c1.0).max(c2.0).max(c3.0),
                            c0.1.max(c1.1).max(c2.1).max(c3.1),
                        ];
                        preserved_items.push(PreservedWidget::ApStream {
                            rect,
                            ap_id,
                            bbox: tb,
                        });
                        continue;
                    }
                }
                // `/AP /N` yoksa `/Ch` (açılır liste / liste kutusu) değerini dik olarak yazdır
                let ft_is_ch = resolve_inherited_widget_attr(&doc, wdict, b"FT")
                    .and_then(|o| deref_obj(&doc, &o).as_name().ok().map(|n| n == b"Ch"))
                    .unwrap_or(false);
                if ft_is_ch {
                    if let Some(v_obj) = resolve_inherited_widget_attr(&doc, wdict, b"V") {
                        let text = match deref_obj(&doc, &v_obj) {
                            Object::String(b, _) => decode_pdf_text_string(b),
                            Object::Array(a) => a
                                .iter()
                                .filter_map(|el| {
                                    deref_obj(&doc, el)
                                        .as_str()
                                        .ok()
                                        .map(decode_pdf_text_string)
                                })
                                .filter(|s| !s.trim().is_empty())
                                .collect::<Vec<_>>()
                                .join(", "),
                            _ => String::new(),
                        };
                        if !text.trim().is_empty() {
                            preserved_items.push(PreservedWidget::ChoiceText { rect, text });
                        }
                    }
                }
            }
            Some(kept)
        };

        if !preserved_items.is_empty() {
            let mut preserve_ops: Vec<Operation> = Vec::new();
            let mut cached_font_name: Option<String> = None;
            for item in preserved_items {
                match item {
                    PreservedWidget::ApStream { rect, ap_id, bbox } => {
                        let rw = (rect[2] - rect[0]).abs().max(1.0);
                        let rh = (rect[3] - rect[1]).abs().max(1.0);
                        let bw = (bbox[2] - bbox[0]).abs().max(1e-3);
                        let bh = (bbox[3] - bbox[1]).abs().max(1e-3);
                        let sx = rw / bw;
                        let sy = rh / bh;
                        let tx = rect[0] - bbox[0] * sx;
                        let ty = rect[1] - bbox[1] * sy;
                        let xname = format!("AnvilFlAp{}", ap_id.0);
                        register_page_resource(
                            &mut doc,
                            pid,
                            b"XObject",
                            xname.as_bytes(),
                            Object::Reference(ap_id),
                        )?;
                        preserve_ops.push(Operation::new("q", vec![]));
                        preserve_ops.push(Operation::new(
                            "re",
                            vec![rect[0].into(), rect[1].into(), rw.into(), rh.into()],
                        ));
                        preserve_ops.push(Operation::new("W", vec![]));
                        preserve_ops.push(Operation::new("n", vec![]));
                        preserve_ops.push(Operation::new(
                            "cm",
                            vec![
                                sx.into(),
                                0.0_f32.into(),
                                0.0_f32.into(),
                                sy.into(),
                                tx.into(),
                                ty.into(),
                            ],
                        ));
                        preserve_ops
                            .push(Operation::new("Do", vec![Object::Name(xname.into_bytes())]));
                        preserve_ops.push(Operation::new("Q", vec![]));
                    }
                    PreservedWidget::ChoiceText { rect, text } => {
                        let font_name = if let Some(ref f) = cached_font_name {
                            f.clone()
                        } else {
                            let f = ensure_turkish_helvetica_font(&mut doc, pid)?;
                            cached_font_name = Some(f.clone());
                            f
                        };
                        let rw = (rect[2] - rect[0]).abs().max(8.0);
                        let rh = (rect[3] - rect[1]).abs().max(8.0);
                        let vis_h = if rot == 90 || rot == 270 { rw } else { rh };
                        let font_sz = (vis_h * 0.62).clamp(7.0, 14.0);
                        let (tx, ty, a, b, c, d) = upright_text_matrix(rect, font_sz, rot);
                        let encoded = encode_cp1254_turkish(text.trim());
                        preserve_ops.push(Operation::new("q", vec![]));
                        preserve_ops.push(Operation::new(
                            "rg",
                            vec![0.07_f32.into(), 0.09_f32.into(), 0.15_f32.into()],
                        ));
                        preserve_ops.push(Operation::new("BT", vec![]));
                        preserve_ops.push(Operation::new(
                            "Tf",
                            vec![Object::Name(font_name.into_bytes()), font_sz.into()],
                        ));
                        preserve_ops.push(Operation::new(
                            "Tm",
                            vec![a.into(), b.into(), c.into(), d.into(), tx.into(), ty.into()],
                        ));
                        preserve_ops
                            .push(Operation::new("Tj", vec![Object::string_literal(encoded)]));
                        preserve_ops.push(Operation::new("ET", vec![]));
                        preserve_ops.push(Operation::new("Q", vec![]));
                    }
                }
            }
            if !preserve_ops.is_empty() {
                append_page_operations(&mut doc, pid, preserve_ops)?;
            }
        }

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
/// 11 haneli T.C. Kimlik Numarası resmi sağlama (checksum) doğrulaması.
/// Rastgele 11 haneli fatura/sipariş/barkod sayılarında yanlış pozitifleri engeller.
pub fn is_valid_tc_kimlik(digits: &[char]) -> bool {
    if digits.len() != 11 {
        return false;
    }
    let mut d = [0i32; 11];
    for (idx, &ch) in digits.iter().enumerate() {
        let Some(v) = ch.to_digit(10) else {
            return false;
        };
        d[idx] = v as i32;
    }
    if d[0] == 0 {
        return false;
    }
    let odd_sum = d[0] + d[2] + d[4] + d[6] + d[8];
    let even_sum = d[1] + d[3] + d[5] + d[7];
    let d10 = (odd_sum * 7 - even_sum).rem_euclid(10);
    if d10 != d[9] {
        return false;
    }
    let total_first_10: i32 = d[..10].iter().sum();
    (total_first_10 % 10) == d[10]
}

/// 26 karakterlik Türk IBAN (TR + 24 rakam) ISO-7064 mod-97 sağlama doğrulaması.
pub fn is_valid_tr_iban(chars: &[char]) -> bool {
    let mut compact = Vec::with_capacity(26);
    for &c in chars {
        if c == ' ' || c == '-' {
            continue;
        }
        compact.push(c);
    }
    if compact.len() != 26 {
        return false;
    }
    if !matches!(compact[0], 'T' | 't') || !matches!(compact[1], 'R' | 'r') {
        return false;
    }
    if !compact[2..].iter().all(|c| c.is_ascii_digit()) {
        return false;
    }
    // ISO-7064 mod-97: [4..26] + "2927" (T=29, R=27) + [2..4] % 97 == 1
    let mut rem: u32 = 0;
    let feed_digit = |r: &mut u32, digit: u32| {
        *r = (*r * 10 + digit) % 97;
    };
    for &ch in &compact[4..26] {
        feed_digit(&mut rem, (ch as u8 - b'0') as u32);
    }
    for digit in [2u32, 9, 2, 7] {
        feed_digit(&mut rem, digit);
    }
    for &ch in &compact[2..4] {
        feed_digit(&mut rem, (ch as u8 - b'0') as u32);
    }
    rem == 1
}

/// - `TR` ile başlayan 26 karakterlik IBAN numaraları (boşluklu veya bitişik, mod-97 doğrulamalı, `redact_iban`)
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
                if len == 11 && is_valid_tc_kimlik(&chars[start..i]) {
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
                if digits == 24 && boundary_after && is_valid_tr_iban(&chars[i..j]) {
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

fn is_font_cp1254_turkish_writable(doc: &Document, font_dict: &lopdf::Dictionary) -> bool {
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
    let Ok(enc_obj) = font_dict.get(b"Encoding") else {
        return false;
    };
    let Some(enc_dict) = resolve_dict_from_obj(doc, enc_obj) else {
        return false;
    };
    let base_ok = enc_dict
        .get(b"BaseEncoding")
        .ok()
        .and_then(|o| deref_obj(doc, o).as_name().ok())
        .map(|n| n == b"WinAnsiEncoding")
        .unwrap_or(false);
    if !base_ok {
        return false;
    }
    let Some(diffs) = enc_dict
        .get(b"Differences")
        .ok()
        .and_then(|o| deref_obj(doc, o).as_array().ok())
    else {
        return false;
    };
    diffs.iter().any(|item| {
        matches!(
            deref_obj(doc, item).as_name().ok(),
            Some(b"Gbreve") | Some(b"Idotaccent") | Some(b"Scedilla") | Some(b"dotlessi")
        )
    })
}

fn collect_cp1254_writable_fonts(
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
                    if is_font_cp1254_turkish_writable(doc, fdict) {
                        writable.insert(name.clone());
                    }
                }
            }
        }
    }
    if let Some(pid) = pid_opt {
        if let Ok(fonts) = doc.get_page_fonts(pid) {
            for (name, fdict) in fonts {
                if is_font_cp1254_turkish_writable(doc, fdict) {
                    writable.insert(name);
                }
            }
        }
    }
    writable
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
    char_spacing: f32,
    word_spacing: f32,
) -> DecodedRedactionOp {
    let fs = font_size.abs().max(1e-3);
    let hs = horiz_scale.clamp(0.01, 100.0);
    let mut chars_out: Vec<(char, f32, f32)> = Vec::new();
    let mut tj_elem_ranges: Vec<(usize, usize, usize, f32, f32)> = Vec::new();
    let mut cursor_x = 0.0_f32;

    let push_str = |s: &str, out: &mut Vec<(char, f32, f32)>, cx: &mut f32| {
        for ch in s.chars() {
            let base_w = estimate_char_width_em(ch) * fs;
            let extra = char_spacing + if ch == ' ' { word_spacing } else { 0.0 };
            let cw = ((base_w + extra) * hs).max(0.0);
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

fn mat_invert(m: [f32; 6]) -> Option<[f32; 6]> {
    let det = m[0] * m[3] - m[1] * m[2];
    if !det.is_finite() || det.abs() < 1e-9 {
        return None;
    }
    let inv = 1.0 / det;
    let ia = m[3] * inv;
    let ib = -m[1] * inv;
    let ic = -m[2] * inv;
    let id = m[0] * inv;
    let ie = -(ia * m[4] + ic * m[5]);
    let if_ = -(ib * m[4] + id * m[5]);
    Some([ia, ib, ic, id, ie, if_])
}

fn decode_pdf_image_xobject_to_rgb_and_alpha(
    doc: &Document,
    img_id: ObjectId,
) -> Option<(u32, u32, Vec<u8>, Option<Vec<u8>>)> {
    let stream = doc.get_object(img_id).and_then(Object::as_stream).ok()?;
    let w = stream
        .dict
        .get(b"Width")
        .ok()
        .and_then(|o| deref_obj(doc, o).as_i64().ok())? as u32;
    let h = stream
        .dict
        .get(b"Height")
        .ok()
        .and_then(|o| deref_obj(doc, o).as_i64().ok())? as u32;
    if w == 0 || h == 0 {
        return None;
    }
    let px_count = (w as usize).checked_mul(h as usize)?;
    if px_count > MAX_EXTRACTED_IMAGE_PIXELS || (px_count as u64) > MAX_SAFE_IMAGE_PIXELS {
        return None;
    }

    let filters = extract_filter_names(doc, &stream.dict);
    let smask_alpha = decode_smask_alpha(doc, &stream.dict, w, h);

    if filters.last().map(|f| f.as_slice() == b"DCTDecode").unwrap_or(false) {
        let raw_jpg = decode_preceding_filters_bounded(
            doc,
            stream,
            &filters,
            MAX_DECOMPRESSED_PASSTHROUGH_BYTES,
        )?;
        let dyn_img = load_image_from_memory_safe(&raw_jpg).ok()?;
        let rgb = dyn_img.to_rgb8();
        let (dw, dh) = rgb.dimensions();
        if dw != w || dh != h {
            return None;
        }
        return Some((w, h, rgb.into_raw(), smask_alpha));
    }

    let bpc = stream
        .dict
        .get(b"BitsPerComponent")
        .ok()
        .and_then(|o| deref_obj(doc, o).as_i64().ok())
        .unwrap_or(8);
    if bpc != 8 {
        return None;
    }
    let (channels, palette) = resolve_colorspace_channels(doc, &stream.dict)?;
    let expected = px_count.checked_mul(channels as usize)?;
    let max_raw = expected.saturating_add(65_536);

    let raw_pixels = if filters.is_empty() {
        if stream.content.len() > max_raw {
            return None;
        }
        stream.content.clone()
    } else if filters.iter().all(|f| f.as_slice() == b"FlateDecode") {
        stream.decompressed_content_with_limit(max_raw).ok()?
    } else {
        return None;
    };
    if raw_pixels.len() < expected {
        return None;
    }

    let mut rgb = Vec::with_capacity(px_count * 3);
    if let Some((pal_stride, pal)) = palette {
        for &idx in &raw_pixels[..px_count] {
            let base = (idx as usize) * (pal_stride as usize);
            match pal_stride {
                1 => {
                    let v = pal.get(base).copied().unwrap_or(0);
                    rgb.extend_from_slice(&[v, v, v]);
                }
                4 => {
                    if base + 3 < pal.len() {
                        let c = pal[base] as u16;
                        let m = pal[base + 1] as u16;
                        let y = pal[base + 2] as u16;
                        let k = pal[base + 3] as u16;
                        rgb.push(((255 - c) * (255 - k) / 255) as u8);
                        rgb.push(((255 - m) * (255 - k) / 255) as u8);
                        rgb.push(((255 - y) * (255 - k) / 255) as u8);
                    } else {
                        rgb.extend_from_slice(&[0, 0, 0]);
                    }
                }
                _ => {
                    if base + 2 < pal.len() {
                        rgb.extend_from_slice(&[pal[base], pal[base + 1], pal[base + 2]]);
                    } else {
                        rgb.extend_from_slice(&[0, 0, 0]);
                    }
                }
            }
        }
    } else {
        match channels {
            1 => {
                for &v in &raw_pixels[..px_count] {
                    rgb.extend_from_slice(&[v, v, v]);
                }
            }
            3 => {
                rgb.extend_from_slice(&raw_pixels[..expected]);
            }
            4 => {
                for i in 0..px_count {
                    let c = raw_pixels[i * 4] as u16;
                    let m = raw_pixels[i * 4 + 1] as u16;
                    let y = raw_pixels[i * 4 + 2] as u16;
                    let k = raw_pixels[i * 4 + 3] as u16;
                    rgb.push(((255 - c) * (255 - k) / 255) as u8);
                    rgb.push(((255 - m) * (255 - k) / 255) as u8);
                    rgb.push(((255 - y) * (255 - k) / 255) as u8);
                }
            }
            _ => return None,
        }
    }
    Some((w, h, rgb, smask_alpha))
}

fn redact_image_xobject_pixels(
    doc: &mut Document,
    img_id: ObjectId,
    img_ctm: [f32; 6],
    hit_boxes: &[[f32; 4]],
) -> Option<ObjectId> {
    let (iw, ih, mut rgb, mut alpha_opt) = decode_pdf_image_xobject_to_rgb_and_alpha(doc, img_id)?;
    let w_usize = iw as usize;
    let h_usize = ih as usize;
    let inv_opt = mat_invert(img_ctm);
    let axis_aligned = (img_ctm[1].abs() < 1e-4 && img_ctm[2].abs() < 1e-4)
        || (img_ctm[0].abs() < 1e-4 && img_ctm[3].abs() < 1e-4);

    if let Some(inv) = inv_opt {
        for &hb in hit_boxes {
            let bx0 = hb[0].min(hb[2]);
            let by0 = hb[1].min(hb[3]);
            let bx1 = hb[0].max(hb[2]);
            let by1 = hb[1].max(hb[3]);
            let corners = [
                mat_apply(inv, bx0, by0),
                mat_apply(inv, bx1, by0),
                mat_apply(inv, bx0, by1),
                mat_apply(inv, bx1, by1),
            ];
            let mut u_min = 1.0_f32;
            let mut u_max = 0.0_f32;
            let mut v_min = 1.0_f32;
            let mut v_max = 0.0_f32;
            for (u, v) in corners {
                u_min = u_min.min(u);
                u_max = u_max.max(u);
                v_min = v_min.min(v);
                v_max = v_max.max(v);
            }
            if u_max < 0.0 || u_min > 1.0 || v_max < 0.0 || v_min > 1.0 {
                continue;
            }
            let px0 = ((u_min.clamp(0.0, 1.0) * iw as f32).floor() as isize - 1)
                .clamp(0, w_usize.saturating_sub(1) as isize) as usize;
            let px1 = ((u_max.clamp(0.0, 1.0) * iw as f32).ceil() as isize + 1)
                .clamp(0, w_usize.saturating_sub(1) as isize) as usize;
            // PDF görselinde satır 0 üst kenar (v = 1.0), satır h-1 alt kenar (v = 0.0)
            let py0 = (((1.0 - v_max.clamp(0.0, 1.0)) * ih as f32).floor() as isize - 1)
                .clamp(0, h_usize.saturating_sub(1) as isize) as usize;
            let py1 = (((1.0 - v_min.clamp(0.0, 1.0)) * ih as f32).ceil() as isize + 1)
                .clamp(0, h_usize.saturating_sub(1) as isize) as usize;

            let step_x = (img_ctm[0].hypot(img_ctm[1]) / iw.max(1) as f32).max(0.5);
            let step_y = (img_ctm[2].hypot(img_ctm[3]) / ih.max(1) as f32).max(0.5);
            let tol = step_x.max(step_y) * 0.75;

            for py in py0..=py1 {
                let v_center = 1.0 - (py as f32 + 0.5) / ih as f32;
                for px in px0..=px1 {
                    let inside = if axis_aligned {
                        true
                    } else {
                        let u_center = (px as f32 + 0.5) / iw as f32;
                        let (wx, wy) = mat_apply(img_ctm, u_center, v_center);
                        wx >= bx0 - tol && wx <= bx1 + tol && wy >= by0 - tol && wy <= by1 + tol
                    };
                    if inside {
                        let idx = py * w_usize + px;
                        let base = idx * 3;
                        rgb[base] = 0;
                        rgb[base + 1] = 0;
                        rgb[base + 2] = 0;
                        if let Some(ref mut al) = alpha_opt {
                            if idx < al.len() {
                                al[idx] = 255;
                            }
                        }
                    }
                }
            }
        }
    } else {
        rgb.fill(0);
        if let Some(ref mut al) = alpha_opt {
            al.fill(255);
        }
    }

    let mut dict = dictionary! {
        "Type" => "XObject",
        "Subtype" => "Image",
        "Width" => iw as i64,
        "Height" => ih as i64,
        "ColorSpace" => "DeviceRGB",
        "BitsPerComponent" => 8,
    };
    if let Some(alpha_raw) = alpha_opt {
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
        dict.set("SMask", Object::Reference(smask_id));
    }
    let mut new_stream = Stream::new(dict, rgb);
    let _ = new_stream.compress();
    Some(doc.add_object(new_stream))
}

fn unregister_page_xobjects(
    doc: &mut Document,
    pid: ObjectId,
    remove_names: &[Vec<u8>],
) -> Result<(), String> {
    if remove_names.is_empty() {
        return Ok(());
    }
    let mut res_dict = resolve_inherited_attr(doc, pid, b"Resources")
        .and_then(|r| match r {
            Object::Dictionary(d) => Some(d),
            Object::Reference(id) => doc.get_object(id).and_then(Object::as_dict).cloned().ok(),
            _ => None,
        })
        .unwrap_or_default();
    let mut xobj_dict = res_dict
        .get(b"XObject")
        .ok()
        .and_then(|c| match c {
            Object::Dictionary(d) => Some(d.clone()),
            Object::Reference(id) => doc.get_object(*id).and_then(Object::as_dict).cloned().ok(),
            _ => None,
        })
        .unwrap_or_default();
    for name in remove_names {
        xobj_dict.remove(name);
    }
    res_dict.set("XObject", Object::Dictionary(xobj_dict));
    let page_dict = doc
        .get_object_mut(pid)
        .and_then(Object::as_dict_mut)
        .map_err(|_| "Sayfa sözlüğü bulunamadı.".to_string())?;
    page_dict.set("Resources", Object::Dictionary(res_dict));
    Ok(())
}

fn merge_spans_vec(mut spans: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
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
    needs_raster_fallback: &mut bool,
    report: &mut RedactionReport,
) -> Result<(Vec<Operation>, bool, Vec<(Vec<u8>, ObjectId)>, Vec<Vec<u8>>), String> {
    let decoded = Content::decode_strict(content_bytes)
        .map_err(|e| format!("İçerik akışı çözümlenemedi: {}", e))?;

    let has_patterns = redact_tc
        || redact_iban
        || sensitive_patterns.iter().any(|p| !p.trim().is_empty());

    let orig_ops = decoded.operations;
    let mut new_ops: Vec<Operation> = Vec::with_capacity(orig_ops.len() + 16);
    let mut stream_modified = false;
    let mut form_targets: Vec<(usize, Vec<u8>, ObjectId, [f32; 6], lopdf::Dictionary)> = Vec::new();
    let mut image_targets: Vec<(usize, Vec<u8>, ObjectId, [f32; 6], [f32; 4])> = Vec::new();

    // Pass 1: Immutable `&Document` ile yazı tipi kodlamaları + tam `Tc`/`Tw`/`Tz`/`q`/`Q` +
    // satır bazlı çapraz-op birleştirme + Form/Image XObject tespiti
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
        let cp1254_writable = collect_cp1254_writable_fonts(doc, res_dict, pid_opt);

        struct TextOpRec {
            is_newline_op: bool,
            is_quote_spacing_op: bool,
            quote_aw: Option<f32>,
            quote_ac: Option<f32>,
            total_mat: [f32; 6],
            font_size: f32,
            horiz_scale: f32,
            cur_font: Option<Vec<u8>>,
            dec: DecodedRedactionOp,
            full_bbox: [f32; 4],
            baseline_start: (f32, f32),
            baseline_end: (f32, f32),
            baseline_dir: (f32, f32),
            eff_fs: f32,
            hits_manual: bool,
            matched_spans: Vec<(usize, usize)>,
            /// `manual_boxes` tarafından karakter düzeyinde eşleşen aralıklar (ek kara kutu çizimini çiftlemez)
            manual_char_spans: Vec<(usize, usize)>,
        }

        let mut text_recs: Vec<TextOpRec> = Vec::new();
        let mut text_rec_by_orig: HashMap<usize, usize> = HashMap::new();
        let mut raw_form_targets: Vec<(usize, Vec<u8>, ObjectId, [f32; 6], lopdf::Dictionary)> =
            Vec::new();
        let mut raw_image_targets: Vec<(usize, Vec<u8>, ObjectId, [f32; 6], [f32; 4])> = Vec::new();

        let mut ctm = initial_ctm;
        let mut state_stack: Vec<([f32; 6], f32, f32, f32, f32, f32, Option<Vec<u8>>)> = Vec::new();
        let mut tm: [f32; 6] = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
        let mut tlm: [f32; 6] = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
        let mut font_size: f32 = 12.0;
        let mut leading: f32 = 14.4;
        let mut horiz_scale: f32 = 1.0;
        let mut char_spacing: f32 = 0.0;
        let mut word_spacing: f32 = 0.0;
        let mut cur_font: Option<Vec<u8>> = None;

        for (orig_idx, op) in orig_ops.iter().enumerate() {
            match op.operator.as_str() {
                "q" => {
                    state_stack.push((
                        ctm,
                        font_size,
                        leading,
                        horiz_scale,
                        char_spacing,
                        word_spacing,
                        cur_font.clone(),
                    ));
                }
                "Q" => {
                    if let Some((
                        prev_ctm,
                        prev_fs,
                        prev_tl,
                        prev_hs,
                        prev_tc,
                        prev_tw,
                        prev_font,
                    )) = state_stack.pop()
                    {
                        ctm = prev_ctm;
                        font_size = prev_fs;
                        leading = prev_tl;
                        horiz_scale = prev_hs;
                        char_spacing = prev_tc;
                        word_spacing = prev_tw;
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
                    tm = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
                    tlm = tm;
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
                "Tc" => {
                    if let Some(tc) = op.operands.first().and_then(obj_to_f32) {
                        char_spacing = tc;
                    }
                }
                "Tw" => {
                    if let Some(tw) = op.operands.first().and_then(obj_to_f32) {
                        word_spacing = tw;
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
                            leading = -ty;
                            tlm = mat_mul(tlm, [1.0, 0.0, 0.0, 1.0, tx, ty]);
                            tm = tlm;
                        }
                    }
                }
                "T*" => {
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
                            if let Ok(stream) = doc.get_object(target_id).and_then(Object::as_stream)
                            {
                                let subtype = stream
                                    .dict
                                    .get(b"Subtype")
                                    .ok()
                                    .and_then(|o| deref_obj(doc, o).as_name().ok());
                                if subtype == Some(b"Form") {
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
                                    raw_form_targets.push((
                                        orig_idx,
                                        xname.to_vec(),
                                        target_id,
                                        mat_mul(ctm, form_mat),
                                        child_res,
                                    ));
                                } else if subtype == Some(b"Image") {
                                    let c0 = mat_apply(ctm, 0.0, 0.0);
                                    let c1 = mat_apply(ctm, 1.0, 0.0);
                                    let c2 = mat_apply(ctm, 0.0, 1.0);
                                    let c3 = mat_apply(ctm, 1.0, 1.0);
                                    let img_bbox = [
                                        c0.0.min(c1.0).min(c2.0).min(c3.0),
                                        c0.1.min(c1.1).min(c2.1).min(c3.1),
                                        c0.0.max(c1.0).max(c2.0).max(c3.0),
                                        c0.1.max(c1.1).max(c2.1).max(c3.1),
                                    ];
                                    raw_image_targets.push((
                                        orig_idx,
                                        xname.to_vec(),
                                        target_id,
                                        ctm,
                                        img_bbox,
                                    ));
                                }
                            }
                        }
                    }
                }
                "Tj" | "TJ" | "'" | "\"" => {
                    let is_newline_op = op.operator == "'" || op.operator == "\"";
                    let is_quote_spacing_op = op.operator == "\"";
                    let mut quote_aw = None;
                    let mut quote_ac = None;
                    if is_quote_spacing_op && op.operands.len() >= 3 {
                        if let Some(aw) = obj_to_f32(&op.operands[0]) {
                            word_spacing = aw;
                            quote_aw = Some(aw);
                        }
                        if let Some(ac) = obj_to_f32(&op.operands[1]) {
                            char_spacing = ac;
                            quote_ac = Some(ac);
                        }
                    }
                    if is_newline_op {
                        tlm = mat_mul(tlm, [1.0, 0.0, 0.0, 1.0, 0.0, -leading]);
                        tm = tlm;
                    }
                    let total_mat = mat_mul(ctm, tm);
                    let font_enc = cur_font.as_ref().and_then(|f| font_encodings.get(f));
                    let dec = extract_op_text_and_advance(
                        op,
                        font_enc,
                        font_size,
                        horiz_scale,
                        char_spacing,
                        word_spacing,
                    );
                    let full_bbox = text_span_bbox(total_mat, font_size, 0.0, dec.adv_x);
                    let mut hits_manual = false;
                    let mut manual_char_spans: Vec<(usize, usize)> = Vec::new();
                    if manual_boxes.iter().any(|&mb| boxes_intersect(full_bbox, mb)) {
                        if dec.chars.is_empty() {
                            hits_manual = true;
                        } else {
                            let mut non_ws_total = 0usize;
                            let mut non_ws_hit = 0usize;
                            let mut run_start: Option<usize> = None;
                            for (ci, &(ch, lx0, lx1)) in dec.chars.iter().enumerate() {
                                let ch_box = text_span_bbox(total_mat, font_size, lx0, lx1);
                                let ch_hit = manual_boxes.iter().any(|&mb| boxes_intersect(ch_box, mb));
                                if !ch.is_whitespace() {
                                    non_ws_total += 1;
                                    if ch_hit {
                                        non_ws_hit += 1;
                                    }
                                }
                                if ch_hit {
                                    if run_start.is_none() {
                                        run_start = Some(ci);
                                    }
                                } else if let Some(s) = run_start.take() {
                                    manual_char_spans.push((s, ci));
                                }
                            }
                            if let Some(s) = run_start {
                                manual_char_spans.push((s, dec.chars.len()));
                            }
                            if non_ws_total == 0 || non_ws_hit >= non_ws_total {
                                hits_manual = true;
                                manual_char_spans.clear();
                            }
                        }
                    }

                    let baseline_start = mat_apply(total_mat, 0.0, 0.0);
                    let baseline_end = mat_apply(total_mat, dec.adv_x, 0.0);
                    let dir_len = total_mat[0].hypot(total_mat[1]).max(1e-5);
                    let baseline_dir = (total_mat[0] / dir_len, total_mat[1] / dir_len);
                    let eff_fs = (font_size * total_mat[2].hypot(total_mat[3]).max(1e-3)).max(1.0);

                    let rec_idx = text_recs.len();
                    text_recs.push(TextOpRec {
                        is_newline_op,
                        is_quote_spacing_op,
                        quote_aw,
                        quote_ac,
                        total_mat,
                        font_size,
                        horiz_scale,
                        cur_font: cur_font.clone(),
                        dec,
                        full_bbox,
                        baseline_start,
                        baseline_end,
                        baseline_dir,
                        eff_fs,
                        hits_manual,
                        matched_spans: Vec::new(),
                        manual_char_spans,
                    });
                    text_rec_by_orig.insert(orig_idx, rec_idx);

                    tm = mat_mul(tm, [1.0, 0.0, 0.0, 1.0, text_recs[rec_idx].dec.adv_x, 0.0]);
                }
                _ => {}
            }
        }

        // Pass 1B: Aynı görsel satırdaki ardışık metin operatörlerini mantıksal satırlarda grupla
        // ve çapraz-op bölünmüş hassas metinleri (TC Kimlik, IBAN, özel kelimeler) yakala
        if has_patterns && !text_recs.is_empty() {
            let mut groups: Vec<Vec<usize>> = Vec::new();
            for (idx, rec) in text_recs.iter().enumerate() {
                if rec.hits_manual || rec.dec.chars.is_empty() {
                    continue;
                }
                let can_join = groups
                    .last()
                    .and_then(|g| g.last().copied())
                    .map(|prev_idx| {
                        let prev = &text_recs[prev_idx];
                        let dot = prev.baseline_dir.0 * rec.baseline_dir.0
                            + prev.baseline_dir.1 * rec.baseline_dir.1;
                        if dot < 0.98 {
                            return false;
                        }
                        let dx = rec.baseline_start.0 - prev.baseline_end.0;
                        let dy = rec.baseline_start.1 - prev.baseline_end.1;
                        let along = dx * prev.baseline_dir.0 + dy * prev.baseline_dir.1;
                        let perp = (-dx * prev.baseline_dir.1 + dy * prev.baseline_dir.0).abs();
                        let ref_fs = prev.eff_fs.max(rec.eff_fs);
                        perp <= ref_fs * 0.45 && along >= -ref_fs * 0.5 && along <= ref_fs * 4.0
                    })
                    .unwrap_or(false);
                if can_join {
                    if let Some(last) = groups.last_mut() {
                        last.push(idx);
                    }
                } else {
                    groups.push(vec![idx]);
                }
            }

            for grp in groups {
                let mut line_chars: Vec<char> = Vec::new();
                let mut char_origin: Vec<Option<(usize, usize)>> = Vec::new();
                let mut prev_rec_opt: Option<usize> = None;

                for rec_idx in grp {
                    let rec = &text_recs[rec_idx];
                    if let Some(prev_idx) = prev_rec_opt {
                        let prev = &text_recs[prev_idx];
                        let dx = rec.baseline_start.0 - prev.baseline_end.0;
                        let dy = rec.baseline_start.1 - prev.baseline_end.1;
                        let along = dx * prev.baseline_dir.0 + dy * prev.baseline_dir.1;
                        let ref_fs = prev.eff_fs.max(rec.eff_fs);
                        let prev_ends_ws = line_chars
                            .last()
                            .map(|c| c.is_whitespace())
                            .unwrap_or(true);
                        let cur_starts_ws = rec
                            .dec
                            .chars
                            .first()
                            .map(|(c, _, _)| c.is_whitespace())
                            .unwrap_or(true);
                        if along > ref_fs * 0.18 && !prev_ends_ws && !cur_starts_ws {
                            line_chars.push(' ');
                            char_origin.push(None);
                        }
                    }
                    for (ci, &(ch, _, _)) in rec.dec.chars.iter().enumerate() {
                        line_chars.push(ch);
                        char_origin.push(Some((rec_idx, ci)));
                    }
                    prev_rec_opt = Some(rec_idx);
                }

                let spans = find_sensitive_char_spans(
                    &line_chars,
                    sensitive_patterns,
                    redact_tc,
                    redact_iban,
                );
                for (span_s, span_e) in spans {
                    let mut per_rec: BTreeMap<usize, (usize, usize)> = BTreeMap::new();
                    for k in span_s..span_e {
                        if let Some(Some((r_idx, local_ci))) = char_origin.get(k) {
                            per_rec
                                .entry(*r_idx)
                                .and_modify(|(mn, mx)| {
                                    *mn = (*mn).min(*local_ci);
                                    *mx = (*mx).max(*local_ci + 1);
                                })
                                .or_insert((*local_ci, *local_ci + 1));
                        }
                    }
                    for (r_idx, (ls, le)) in per_rec {
                        text_recs[r_idx].matched_spans.push((ls, le));
                    }
                }
            }

            for rec in &mut text_recs {
                if !rec.matched_spans.is_empty() {
                    rec.matched_spans = merge_spans_vec(std::mem::take(&mut rec.matched_spans));
                }
            }
        }

        // Pass 1C: Operatör akışını yeniden inşa et ve `Do` hedeflerinin yeni indekslerini haritala
        let mut orig_to_new_idx: HashMap<usize, usize> = HashMap::new();
        for (orig_idx, op) in orig_ops.into_iter().enumerate() {
            if let Some(&rec_idx) = text_rec_by_orig.get(&orig_idx) {
                let rec = &text_recs[rec_idx];
                if rec.hits_manual {
                    if rec.is_quote_spacing_op {
                        if let Some(aw) = rec.quote_aw {
                            new_ops.push(Operation::new("Tw", vec![aw.into()]));
                        }
                        if let Some(ac) = rec.quote_ac {
                            new_ops.push(Operation::new("Tc", vec![ac.into()]));
                        }
                    }
                    if rec.is_newline_op {
                        new_ops.push(Operation::new("T*", vec![]));
                    }
                    if rec.dec.adv_x.abs() > 1e-3 {
                        new_ops.push(Operation::new(
                            "Td",
                            vec![rec.dec.adv_x.into(), 0.0_f32.into()],
                        ));
                    }
                    report.text_ops_removed += 1;
                    stream_modified = true;
                    continue;
                }

                if !rec.matched_spans.is_empty() || !rec.manual_char_spans.is_empty() {
                    let pad_local = rec.font_size.abs().max(1e-3) * 0.08;
                    for &(s, e) in &rec.matched_spans {
                        let x0 = rec
                            .dec
                            .chars
                            .get(s)
                            .map(|(_, lx0, _)| *lx0)
                            .unwrap_or(0.0)
                            - pad_local;
                        let x1 = rec
                            .dec
                            .chars
                            .get(e.saturating_sub(1))
                            .map(|(_, _, lx1)| *lx1)
                            .unwrap_or(rec.dec.adv_x)
                            + pad_local;
                        let mut sb = text_span_bbox(rec.total_mat, rec.font_size, x0, x1);
                        sb[1] -= 0.5;
                        sb[3] += 0.5;
                        auto_boxes_out.push(sb);
                    }

                    let combined_spans = if rec.manual_char_spans.is_empty() {
                        rec.matched_spans.clone()
                    } else if rec.matched_spans.is_empty() {
                        rec.manual_char_spans.clone()
                    } else {
                        let mut all = rec.matched_spans.clone();
                        all.extend_from_slice(&rec.manual_char_spans);
                        merge_spans_vec(all)
                    };

                    let is_cp1254 = rec
                        .cur_font
                        .as_ref()
                        .map(|f| cp1254_writable.contains(f))
                        .unwrap_or(false);
                    let is_winansi = rec
                        .cur_font
                        .as_ref()
                        .map(|f| winansi_writable.contains(f))
                        .unwrap_or(false);

                    report.text_ops_removed += 1;
                    stream_modified = true;

                    if rec.is_quote_spacing_op {
                        if let Some(aw) = rec.quote_aw {
                            new_ops.push(Operation::new("Tw", vec![aw.into()]));
                        }
                        if let Some(ac) = rec.quote_ac {
                            new_ops.push(Operation::new("Tc", vec![ac.into()]));
                        }
                    }

                    if is_winansi || is_cp1254 {
                        let mut cleaned: Vec<char> =
                            rec.dec.chars.iter().map(|(c, _, _)| *c).collect();
                        for &(s, e) in &combined_spans {
                            for ch in cleaned.iter_mut().take(e).skip(s) {
                                *ch = ' ';
                            }
                        }
                        let cleaned_str: String = cleaned.into_iter().collect();
                        if rec.is_newline_op {
                            new_ops.push(Operation::new("T*", vec![]));
                        }
                        if !cleaned_str.trim().is_empty() {
                            let enc = if is_cp1254 {
                                encode_cp1254_turkish(&cleaned_str)
                            } else {
                                encode_winansi_turkish_safe(&cleaned_str)
                            };
                            new_ops.push(Operation::new("Tj", vec![Object::string_literal(enc)]));
                        } else if rec.dec.adv_x.abs() > 1e-3 {
                            new_ops.push(Operation::new(
                                "Td",
                                vec![rec.dec.adv_x.into(), 0.0_f32.into()],
                            ));
                        }
                    } else if op.operator == "TJ" {
                        let fs = rec.font_size.abs().max(1e-3);
                        let hs = rec.horiz_scale.clamp(0.01, 100.0);
                        let mut kept_arr: Vec<Object> = Vec::new();
                        let mut has_remaining_str = false;
                        if let Some(Object::Array(arr)) = op.operands.first() {
                            for (elem_idx, item) in arr.iter().enumerate() {
                                if let Some(&(_, cs, ce, ex0, ex1)) = rec
                                    .dec
                                    .tj_elem_ranges
                                    .iter()
                                    .find(|(idx, _, _, _, _)| *idx == elem_idx)
                                {
                                    let overlaps =
                                        combined_spans.iter().any(|&(s, e)| cs < e && ce > s);
                                    if overlaps {
                                        let drop_w = (ex1 - ex0).max(0.0);
                                        if drop_w > 0.0 {
                                            let kern = -(drop_w / (fs * hs)) * 1000.0;
                                            kept_arr.push(Object::Real(kern as f64));
                                            let mut eb = text_span_bbox(
                                                rec.total_mat,
                                                rec.font_size,
                                                ex0,
                                                ex1,
                                            );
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
                        } else if rec.dec.adv_x.abs() > 1e-3 {
                            new_ops.push(Operation::new(
                                "Td",
                                vec![rec.dec.adv_x.into(), 0.0_f32.into()],
                            ));
                        }
                    } else {
                        if rec.is_newline_op {
                            new_ops.push(Operation::new("T*", vec![]));
                        }
                        if rec.dec.adv_x.abs() > 1e-3 {
                            new_ops.push(Operation::new(
                                "Td",
                                vec![rec.dec.adv_x.into(), 0.0_f32.into()],
                            ));
                        }
                        auto_boxes_out.push(rec.full_bbox);
                    }
                    continue;
                }
            }
            orig_to_new_idx.insert(orig_idx, new_ops.len());
            new_ops.push(op);
        }

        for (oi, xname, tid, fmat, cres) in raw_form_targets {
            if let Some(&ni) = orig_to_new_idx.get(&oi) {
                form_targets.push((ni, xname, tid, fmat, cres));
            }
        }
        for (oi, xname, tid, imat, ibbox) in raw_image_targets {
            if let Some(&ni) = orig_to_new_idx.get(&oi) {
                image_targets.push((ni, xname, tid, imat, ibbox));
            }
        }
    }

    // Pass 2: Form XObject (`Do`) özyinelemeli inceleme ve paylaşım güvenli klonlama
    let mut new_xobj_resources: Vec<(Vec<u8>, ObjectId)> = Vec::new();
    let mut replaced_old_xnames: Vec<Vec<u8>> = Vec::new();

    for (op_idx, old_xname, target_id, form_ctm, child_res) in form_targets {
        if visited_forms.contains(&target_id) {
            continue;
        }
        let (orig_dict, child_bytes) = {
            let Ok(st) = doc.get_object(target_id).and_then(Object::as_stream) else {
                continue;
            };
            let bytes = decompress_stream_bounded(st, MAX_CONTENT_STREAM_BYTES)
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
            needs_raster_fallback,
            report,
        );
        visited_forms.remove(&target_id);
        let (child_ops, child_modified, child_new_xobjs, child_removed_xnames) = child_res_tuple?;

        if child_modified {
            let mut cloned_dict = orig_dict;
            cloned_dict.remove(b"Filter");
            cloned_dict.remove(b"DecodeParms");
            cloned_dict.remove(b"Length");
            if !child_new_xobjs.is_empty() || !child_removed_xnames.is_empty() {
                let mut res_mut = child_res.clone();
                let mut xobj_mut = res_mut
                    .get(b"XObject")
                    .ok()
                    .and_then(|o| resolve_dict_from_obj(doc, o))
                    .unwrap_or_default();
                for rem in &child_removed_xnames {
                    xobj_mut.remove(rem);
                }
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
            replaced_old_xnames.push(old_xname);
            stream_modified = true;
        }
    }

    // Pass 3: Kesişen Gömülü Görsel (Image XObject) piksellerini kalıcı olarak karart/sıfırla
    for (op_idx, old_xname, target_id, img_ctm, img_bbox) in image_targets {
        let hit_boxes: Vec<[f32; 4]> = manual_boxes
            .iter()
            .chain(auto_boxes_out.iter())
            .copied()
            .filter(|&b| boxes_intersect(img_bbox, b))
            .collect();
        if hit_boxes.is_empty() {
            continue;
        }
        if let Some(new_img_id) = redact_image_xobject_pixels(doc, target_id, img_ctm, &hit_boxes) {
            let unique_name = format!("AnvilRI{}", new_img_id.0).into_bytes();
            new_ops[op_idx] = Operation::new("Do", vec![Object::Name(unique_name.clone())]);
            new_xobj_resources.push((unique_name, new_img_id));
            replaced_old_xnames.push(old_xname);
            stream_modified = true;
        } else {
            // Doğrudan çözümlenemeyen görsel (JPX/JBIG2/CCITT/DeviceN/1-bpc): sayfa düzeyinde raster yedeği
            *needs_raster_fallback = true;
            stream_modified = true;
        }
    }

    // Hâlâ başka bir `Do` operatörü tarafından kullanılan eski XObject adlarını koru, kullanılmayanları temizle
    let mut still_used_xnames: std::collections::HashSet<Vec<u8>> =
        std::collections::HashSet::new();
    for op in &new_ops {
        if op.operator == "Do" {
            if let Some(n) = op.operands.first().and_then(|o| o.as_name().ok()) {
                still_used_xnames.insert(n.to_vec());
            }
        }
    }
    let mut removable_old_xnames: Vec<Vec<u8>> = Vec::new();
    for old_n in replaced_old_xnames {
        if !still_used_xnames.contains(&old_n) && !removable_old_xnames.contains(&old_n) {
            removable_old_xnames.push(old_n);
        }
    }

    Ok((new_ops, stream_modified, new_xobj_resources, removable_old_xnames))
}

/// PDF içeriğinde gerçek kalıcı karartma uygular (ayrıntılı seçenekli bellek içi yardımcı):
/// - Sayfa içerik akışlarını ve iç içe Form XObject (`Do`) akışlarını `Content::decode` ile çözümler;
///   çözümlenemeyen akışlarda sayfayı silmek yerine açık hata döner.
/// - Yazı tipi kodlamalarını (`ToUnicode`/Encoding), tam `q/Q` + `Tz` + `Tc`/`Tw` grafik/metin durumunu,
///   satır bazlı çapraz-op bölünmüş metinleri ve `TJ` boşluklarını izler.
/// - `RedactionRect` ile kesişen gömülü görsellerin (Image XObject) piksellerini kalıcı sıfırlar (veya
///   çözümlenemeyen görsellerde sayfayı `hayro` ile piksel düzeyinde karartarak düzleştirir).
/// - Kesişen ek açıklamaları ve AcroForm `/Fields` `/V` değerlerini temizler.
/// - İstenirse tüm `/Info`, XMP `/Metadata` ve `/PieceInfo` üst verilerini eksiksiz temizler.
pub fn apply_true_redaction_to_slice_ex(
    raw: &[u8],
    rects: &[RedactionRect],
    sensitive_patterns: &[String],
    redact_tc: bool,
    redact_iban: bool,
    scrub_metadata: bool,
) -> Result<(Vec<u8>, RedactionReport), String> {
    apply_true_redaction_to_slice_core(
        raw,
        rects,
        sensitive_patterns,
        redact_tc,
        redact_iban,
        scrub_metadata,
        None,
    )
}

fn apply_true_redaction_to_slice_core(
    raw: &[u8],
    rects: &[RedactionRect],
    sensitive_patterns: &[String],
    redact_tc: bool,
    redact_iban: bool,
    scrub_metadata: bool,
    extra_outline_criteria: Option<(&[String], bool, bool, bool, bool)>,
) -> Result<(Vec<u8>, RedactionReport), String> {
    let mut doc = load_lopdf_from_slice(raw)?;
    let page_ids = ordered_page_ids(&doc)?;
    let mut report = RedactionReport::default();
    let raw_arc: Option<Arc<Vec<u8>>> = if rects.is_empty() && !redact_tc && !redact_iban && sensitive_patterns.is_empty() {
        None
    } else {
        Some(Arc::new(raw.to_vec()))
    };
    let mut fallback_renderer: Option<RenderEngine> = None;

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
            let remaining = MAX_CONTENT_STREAM_BYTES.saturating_sub(content_bytes.len());
            let decoded_part = decompress_stream_bounded(stream, remaining).map_err(|e| {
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
        let mut needs_raster_fallback = false;
        let (mut new_ops, mut page_modified, new_xobjs, removable_old_xnames) =
            redact_content_stream(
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
                &mut needs_raster_fallback,
                &mut report,
            )
            .map_err(|e| {
                format!(
                    "Sayfa {} içerik akışı çözümlenemedi (sayfa bütünlüğü korundu): {}",
                    page_idx + 1,
                    e
                )
            })?;

        let mut all_black_boxes = manual_boxes;
        all_black_boxes.extend(auto_boxes);
        if redact_tc || redact_iban || !sensitive_patterns.is_empty() {
            let annot_boxes = collect_sensitive_annot_boxes_on_page(
                &doc,
                pid,
                sensitive_patterns,
                redact_tc,
                redact_iban,
                false,
                false,
            );
            if !annot_boxes.is_empty() {
                report.text_ops_removed += annot_boxes.len();
                all_black_boxes.extend(annot_boxes);
            }
        }

        if needs_raster_fallback && !all_black_boxes.is_empty() {
            if let Some(ref arc) = raw_arc {
                let rend = fallback_renderer.get_or_insert_with(RenderEngine::default);
                let (rw_px, rh_px, rgba) = rend.render_rgba(1, Arc::clone(arc), page_idx, 2000)?;
                let px_count = rw_px.saturating_mul(rh_px);
                let mut rgb = Vec::with_capacity(px_count * 3);
                for ch in rgba.chunks_exact(4) {
                    let a = ch[3] as u16;
                    let inv = 255 - a;
                    rgb.push(((ch[0] as u16 * a + 255 * inv) / 255) as u8);
                    rgb.push(((ch[1] as u16 * a + 255 * inv) / 255) as u8);
                    rgb.push(((ch[2] as u16 * a + 255 * inv) / 255) as u8);
                }
                let page_box = get_page_box(&doc, pid);
                let rot = ((get_page_rotation(&doc, pid) % 360) + 360) % 360;
                for &b in &all_black_boxes {
                    let nr = pdf_box_to_norm_rect(page_box, rot, b);
                    let x0 = ((nr[0] * rw_px as f32).floor() as usize).min(rw_px.saturating_sub(1));
                    let x1 = ((nr[2] * rw_px as f32).ceil() as usize).min(rw_px.saturating_sub(1));
                    let y0 = ((nr[1] * rh_px as f32).floor() as usize).min(rh_px.saturating_sub(1));
                    let y1 = ((nr[3] * rh_px as f32).ceil() as usize).min(rh_px.saturating_sub(1));
                    for py in y0..=y1 {
                        for px in x0..=x1 {
                            let base = (py * rw_px + px) * 3;
                            rgb[base] = 0;
                            rgb[base + 1] = 0;
                            rgb[base + 2] = 0;
                        }
                    }
                    report.rects_drawn += 1;
                    remove_intersecting_annots(&mut doc, pid, b);
                }
                let mut img_stream = Stream::new(
                    dictionary! {
                        "Type" => "XObject",
                        "Subtype" => "Image",
                        "Width" => rw_px as i64,
                        "Height" => rh_px as i64,
                        "ColorSpace" => "DeviceRGB",
                        "BitsPerComponent" => 8,
                    },
                    rgb,
                );
                let _ = img_stream.compress();
                let img_id = doc.add_object(img_stream);
                let xname = format!("AnvilRR{}", img_id.0);
                let pw = (page_box[2] - page_box[0]).max(1.0);
                let ph = (page_box[3] - page_box[1]).max(1.0);
                let cm = upright_image_matrix(page_box, pw, ph, rot);
                let flat_ops = vec![
                    Operation::new("q", vec![]),
                    Operation::new("cm", cm.into_iter().map(Object::from).collect()),
                    Operation::new("Do", vec![Object::Name(xname.clone().into_bytes())]),
                    Operation::new("Q", vec![]),
                ];
                let encoded = Content {
                    operations: flat_ops,
                }
                .encode()
                .map_err(|e| format!("Raster karartma akışı kodlanamadı: {}", e))?;
                let mut st = Stream::new(dictionary! {}, encoded);
                let _ = st.compress();
                let st_id = doc.add_object(st);
                if let Ok(page_dict) = doc.get_object_mut(pid).and_then(Object::as_dict_mut) {
                    page_dict.set("Contents", Object::Reference(st_id));
                    page_dict.set(
                        "Resources",
                        dictionary! {
                            "XObject" => dictionary! {
                                xname => Object::Reference(img_id),
                            },
                        },
                    );
                }
                report.pages_modified += 1;
                continue;
            }
        }

        for (xname, xid) in new_xobjs {
            register_page_resource(&mut doc, pid, b"XObject", &xname, Object::Reference(xid))?;
        }
        if !removable_old_xnames.is_empty() {
            unregister_page_xobjects(&mut doc, pid, &removable_old_xnames)?;
        }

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

    if redact_tc || redact_iban || !sensitive_patterns.is_empty() {
        purge_sensitive_acroform_fields_in_doc(
            &mut doc,
            sensitive_patterns,
            redact_tc,
            redact_iban,
            false,
            false,
            false,
        );
    } else if let Some((ep, etc, eiban, eemail, ephone)) = extra_outline_criteria {
        if etc || eiban || eemail || ephone || !ep.is_empty() {
            purge_sensitive_acroform_fields_in_doc(
                &mut doc,
                ep,
                etc,
                eiban,
                eemail,
                ephone,
                true,
            );
        }
    }

    if report.pages_modified > 0 || report.rects_drawn > 0 || scrub_metadata {
        strip_struct_tree_in_doc(&mut doc);
    }

    let (ol_patterns, ol_tc, ol_iban, ol_email, ol_phone) =
        if let Some((ep, etc, eiban, eemail, ephone)) = extra_outline_criteria {
            (
                ep,
                etc || redact_tc || scrub_metadata,
                eiban || redact_iban || scrub_metadata,
                eemail || scrub_metadata,
                ephone || scrub_metadata,
            )
        } else {
            (
                sensitive_patterns,
                redact_tc || scrub_metadata,
                redact_iban || scrub_metadata,
                scrub_metadata,
                scrub_metadata,
            )
        };
    if ol_tc || ol_iban || ol_email || ol_phone || !ol_patterns.is_empty() {
        scrub_sensitive_outlines_in_doc(
            &mut doc,
            ol_patterns,
            ol_tc,
            ol_iban,
            ol_email,
            ol_phone,
        );
    }

    if scrub_metadata {
        scrub_all_metadata_in_doc(&mut doc);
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

/// Seçilen konum, ölçek, görsel en-boy oranı ve gerçek görünür sayfa oranından (0°/90°/180°/270°/yatay)
/// normalleştirilmiş sayfa dikdörtgeni hesaplar (v1.11.2).
pub fn compute_stamp_norm_rect_for_page(
    placement: StampPlacement,
    scale: f32,
    aspect_ratio: f32,
    page_vis_aspect: f32,
) -> [f32; 4] {
    let w = scale.clamp(0.08, 0.70);
    let ar = aspect_ratio.clamp(0.4, 5.0);
    let page_ar = page_vis_aspect.clamp(0.35, 3.0);
    let h = (w / ar * page_ar).clamp(0.04, 0.45);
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

/// Seçilen konum, ölçek ve en-boy oranından (standart A4 dikey oranı) normalleştirilmiş sayfa dikdörtgeni hesaplar.
#[allow(dead_code)]
pub fn compute_stamp_norm_rect(
    placement: StampPlacement,
    scale: f32,
    aspect_ratio: f32,
) -> [f32; 4] {
    compute_stamp_norm_rect_for_page(placement, scale, aspect_ratio, 0.72)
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

    let mut doc = load_lopdf_from_slice(raw)?;
    let page_ids = ordered_page_ids(&doc)?;
    let pid = *page_ids
        .get(page_idx)
        .ok_or_else(|| format!("Geçersiz sayfa indeksi: {}", page_idx + 1))?;
    let rot = ((get_page_rotation(&doc, pid) % 360) + 360) % 360;
    let page_box = get_page_box(&doc, pid);
    let (vis_w, vis_h) = if rot == 90 || rot == 270 {
        (
            (page_box[3] - page_box[1]).max(1.0),
            (page_box[2] - page_box[0]).max(1.0),
        )
    } else {
        (
            (page_box[2] - page_box[0]).max(1.0),
            (page_box[3] - page_box[1]).max(1.0),
        )
    };
    let norm_rect = compute_stamp_norm_rect_for_page(placement, scale, aspect, vis_w / vis_h);
    let pdf_box = norm_rect_to_pdf_box(&doc, pid, norm_rect)?;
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
            let font_name = ensure_turkish_helvetica_font(&mut doc, pid)?;
            let enc = encode_cp1254_turkish(ts_clean);
            let page_box = get_page_box(&doc, pid);
            let (vis_w, vis_h) = if rot == 90 || rot == 270 {
                (
                    (page_box[3] - page_box[1]).max(1.0),
                    (page_box[2] - page_box[0]).max(1.0),
                )
            } else {
                (
                    (page_box[2] - page_box[0]).max(1.0),
                    (page_box[3] - page_box[1]).max(1.0),
                )
            };
            let ts_h_norm = (13.0 / vis_h).clamp(0.012, 0.06);
            let ts_w_norm = (norm_rect[2] - norm_rect[0])
                .max(150.0 / vis_w)
                .clamp(0.08, 0.96);
            let ts_x0 = norm_rect[0].clamp(0.01, (0.99 - ts_w_norm).max(0.01));
            let ts_x1 = (ts_x0 + ts_w_norm).min(0.99);
            let ts_y0 = (norm_rect[3] + 0.003).min((1.0 - ts_h_norm - 0.005).max(0.01));
            let ts_y1 = (ts_y0 + ts_h_norm).min(0.995);
            let ts_norm = [ts_x0, ts_y0, ts_x1, ts_y1];
            let ts_box = norm_rect_to_pdf_box(&doc, pid, ts_norm)?;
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
        let font_name = ensure_turkish_helvetica_font(&mut doc, pid)?;
        let label = format_page_or_bates_label(cfg, seq, total);
        let safe = encode_cp1254_turkish(&label);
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

    let wm_safe = encode_cp1254_turkish(wm_text);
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
            let wm_font = ensure_turkish_pdf_font(&mut doc, pid, "Helvetica-Bold")?;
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
            let hf_font = ensure_turkish_helvetica_font(&mut doc, pid)?;
            for &(anchor, tpl) in &hf_slots {
                if tpl.is_empty() {
                    continue;
                }
                let resolved = substitute_hf_tokens(tpl, page_idx + 1, total);
                let safe = encode_cp1254_turkish(&resolved);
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
    depth: usize,
) {
    if depth >= 16 {
        return;
    }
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
                        depth + 1,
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
    collect_xobject_images_recursive(doc, &res_dict, &mut visited_forms, seen_images, &mut out, 0);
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

fn clear_catalog_xmp_metadata(doc: &mut Document) {
    if let Ok(root_id) = doc.trailer.get(b"Root").and_then(Object::as_reference) {
        let old_meta_ref = doc
            .get_object(root_id)
            .and_then(Object::as_dict)
            .ok()
            .and_then(|c| c.get(b"Metadata").and_then(Object::as_reference).ok());
        if let Ok(cat) = doc.get_object_mut(root_id).and_then(Object::as_dict_mut) {
            cat.remove(b"Metadata");
        }
        if let Some(mref) = old_meta_ref {
            doc.objects.remove(&mref);
        }
    }
}

fn scrub_all_metadata_in_doc(doc: &mut Document) {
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
    strip_struct_tree_in_doc(doc);
    let page_ids = ordered_page_ids(doc).unwrap_or_default();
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
        scrub_all_metadata_in_doc(&mut doc);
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
    clear_catalog_xmp_metadata(&mut doc);
    doc.prune_objects();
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

pub(crate) fn resolve_base_colorspace_stride(doc: &Document, cs_obj: &Object) -> Option<u8> {
    match deref_obj(doc, cs_obj) {
        Object::Name(n) => match n.as_slice() {
            b"DeviceGray" | b"G" | b"CalGray" => Some(1),
            b"DeviceRGB" | b"RGB" | b"CalRGB" => Some(3),
            b"DeviceCMYK" | b"CMYK" => Some(4),
            _ => None,
        },
        Object::Array(arr) => {
            let first = arr
                .first()
                .and_then(|o| deref_obj(doc, o).as_name().ok())
                .unwrap_or(b"");
            match first {
                b"DeviceGray" | b"G" | b"CalGray" | b"Separation" => Some(1),
                b"DeviceRGB" | b"RGB" | b"CalRGB" => Some(3),
                b"DeviceCMYK" | b"CMYK" => Some(4),
                b"ICCBased" => {
                    let n = arr
                        .get(1)
                        .and_then(|o| o.as_reference().ok())
                        .and_then(|id| doc.get_object(id).ok())
                        .and_then(|o| o.as_stream().ok())
                        .and_then(|st| st.dict.get(b"N").ok())
                        .and_then(|o| deref_obj(doc, o).as_i64().ok())?;
                    match n {
                        1 => Some(1),
                        3 => Some(3),
                        4 => Some(4),
                        _ => None,
                    }
                }
                b"DeviceN" => None,
                _ => None,
            }
        }
        _ => None,
    }
}

fn resolve_colorspace_channels(
    doc: &Document,
    dict: &lopdf::Dictionary,
) -> Option<(u8, Option<(u8, Vec<u8>)>)> {
    let Ok(cs_obj) = dict.get(b"ColorSpace") else {
        return Some((3, None));
    };
    match deref_obj(doc, cs_obj) {
        Object::Array(arr) => {
            let first = arr
                .first()
                .and_then(|o| deref_obj(doc, o).as_name().ok())
                .unwrap_or(b"");
            if first == b"Indexed" || first == b"I" {
                let base_stride = resolve_base_colorspace_stride(doc, arr.get(1)?)?;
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
                })?;
                Some((1, Some((base_stride, palette))))
            } else {
                Some((resolve_base_colorspace_stride(doc, cs_obj)?, None))
            }
        }
        _ => Some((resolve_base_colorspace_stride(doc, cs_obj)?, None)),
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

            let Some((channels, palette)) = resolve_colorspace_channels(&doc, &stream.dict) else {
                continue;
            };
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
        .map_err(|e| format!("PDF okunamadı ({}): {}", path_display_lossy(pdf_path), e))?;
    extract_embedded_images_from_slice(&raw, out_dir)
}

#[allow(dead_code)]
fn path_display_lossy(p: &Path) -> String {
    p.display().to_string()
}

// ═══════════════════════════════════════════════════════════════════════════════
// v1.11.0 — Özellik 1: PDF Şifreleme & İzin Yönetimi (AES-256 / AES-128)
// ═══════════════════════════════════════════════════════════════════════════════

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PdfEncryptionAlg {
    Aes256,
    Aes128,
}

impl PdfEncryptionAlg {
    pub fn label_tr(self) -> &'static str {
        match self {
            Self::Aes256 => "AES-256 (PDF 2.0 — Önerilen)",
            Self::Aes128 => "AES-128 (PDF 1.7 — Geniş Uyumlu)",
        }
    }
}

/// Hassas parola dizgesinin bellek tamponunu derleyici tarafından kaldırılmayacak biçimde sıfırlar.
pub fn zeroize_string(s: &mut String) {
    // SAFETY: Sıfır baytı (0x00) geçerli ASCII/UTF-8'dir; hemen ardından `clear()` ve `shrink_to_fit()` çağrılır.
    unsafe {
        for b in s.as_bytes_mut() {
            std::ptr::write_volatile(b, 0);
        }
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    s.clear();
    s.shrink_to_fit();
}

#[derive(Clone, Debug)]
pub struct PdfSecurityConfig {
    pub user_password: String,
    pub owner_password: String,
    pub algorithm: PdfEncryptionAlg,
    pub allow_print: bool,
    pub allow_copy: bool,
    pub allow_modify: bool,
    pub allow_annotate: bool,
}

impl Drop for PdfSecurityConfig {
    fn drop(&mut self) {
        zeroize_string(&mut self.user_password);
        zeroize_string(&mut self.owner_password);
    }
}

impl Default for PdfSecurityConfig {
    fn default() -> Self {
        Self {
            user_password: String::new(),
            owner_password: String::new(),
            algorithm: PdfEncryptionAlg::Aes256,
            allow_print: true,
            allow_copy: true,
            allow_modify: false,
            allow_annotate: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PdfEncryptionInfo {
    pub is_encrypted: bool,
    pub requires_open_password: bool,
    pub version_code: i64,
    pub revision_code: i64,
    pub algorithm_label: String,
    pub permissions_bits: Option<i32>,
}

fn fill_crypto_random_bytes(buf: &mut [u8]) -> Result<(), String> {
    if buf.is_empty() {
        return Ok(());
    }
    #[cfg(windows)]
    {
        #[link(name = "bcrypt")]
        extern "system" {
            fn BCryptGenRandom(
                h_algorithm: *mut std::ffi::c_void,
                pb_buffer: *mut u8,
                cb_buffer: u32,
                dw_flags: u32,
            ) -> i32;
        }
        const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
        let status = unsafe {
            BCryptGenRandom(
                std::ptr::null_mut(),
                buf.as_mut_ptr(),
                buf.len() as u32,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        if status != 0 {
            return Err(format!(
                "Sistem kriptografik rastgele sayı üreticisi başarısız oldu (0x{:08X}).",
                status as u32
            ));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        use std::io::Read;
        let mut f = std::fs::File::open("/dev/urandom")
            .map_err(|e| format!("Rastgele sayı kaynağı açılamadı: {}", e))?;
        f.read_exact(buf)
            .map_err(|e| format!("Rastgele bayt okunamadı: {}", e))?;
        Ok(())
    }
}

/// PDF belgesini AES-256 veya AES-128 ile şifreler ve yazdırma/kopyalama/düzenleme izin bayraklarını uygular.
pub fn encrypt_pdf_bytes(raw: &[u8], cfg: &PdfSecurityConfig) -> Result<Vec<u8>, String> {
    let user_pw = cfg.user_password.as_str();
    let owner_pw = if cfg.owner_password.is_empty() {
        user_pw
    } else {
        cfg.owner_password.as_str()
    };
    if user_pw.trim().is_empty() && owner_pw.trim().is_empty() {
        return Err("En az bir açılış veya sahip parolası girmelisiniz (yalnızca boşluk olamaz).".to_string());
    }
    if (!user_pw.is_empty() && user_pw.trim().is_empty())
        || (!owner_pw.is_empty() && owner_pw.trim().is_empty())
    {
        return Err("Parola yalnızca boşluk karakterlerinden oluşamaz.".to_string());
    }
    if cfg.algorithm == PdfEncryptionAlg::Aes128 && (!user_pw.is_ascii() || !owner_pw.is_ascii()) {
        return Err(
            "AES-128 (PDF 1.7) yalnızca ASCII karakterli parolaları destekler; Türkçe veya Unicode parola için AES-256 (PDF 2.0) seçin."
                .to_string(),
        );
    }

    let mut doc = load_lopdf_from_slice(raw)?;
    if doc.is_encrypted() {
        if let Ok(enc_id) = doc.trailer.get(b"Encrypt").and_then(Object::as_reference) {
            doc.objects.remove(&enc_id);
        }
        doc.trailer.remove(b"Encrypt");
        doc.encryption_state = None;
    }

    // PDF 1.6+/2.0 şifreleme için trailer /ID gereklidir
    if doc.trailer.get(b"ID").is_err() {
        let mut id_bytes = [0u8; 16];
        fill_crypto_random_bytes(&mut id_bytes)?;
        doc.trailer.set(
            "ID",
            Object::Array(vec![
                Object::string_literal(id_bytes.to_vec()),
                Object::string_literal(id_bytes.to_vec()),
            ]),
        );
    }

    let mut perms = Permissions::empty();
    if cfg.allow_print {
        perms |= Permissions::PRINTABLE | Permissions::PRINTABLE_IN_HIGH_QUALITY;
    }
    if cfg.allow_copy {
        perms |= Permissions::COPYABLE | Permissions::COPYABLE_FOR_ACCESSIBILITY;
    }
    if cfg.allow_modify {
        perms |= Permissions::MODIFIABLE | Permissions::ASSEMBLABLE;
    }
    if cfg.allow_annotate {
        perms |= Permissions::ANNOTABLE | Permissions::FILLABLE;
    }

    let state = match cfg.algorithm {
        PdfEncryptionAlg::Aes256 => {
            if doc.version.as_str() < "2.0" {
                doc.version = "2.0".to_string();
            }
            let mut fek = [0u8; 32];
            fill_crypto_random_bytes(&mut fek)?;
            let mut filters: BTreeMap<Vec<u8>, Arc<dyn CryptFilter>> = BTreeMap::new();
            filters.insert(b"StdCF".to_vec(), Arc::new(Aes256CryptFilter));
            EncryptionState::try_from(EncryptionVersion::V5 {
                encrypt_metadata: true,
                crypt_filters: filters,
                file_encryption_key: &fek,
                stream_filter: b"StdCF".to_vec(),
                string_filter: b"StdCF".to_vec(),
                owner_password: owner_pw,
                user_password: user_pw,
                permissions: perms,
            })
            .map_err(|e| format!("AES-256 şifreleme hazırlanamadı: {}", e))?
        }
        PdfEncryptionAlg::Aes128 => {
            if doc.version.as_str() < "1.7" {
                doc.version = "1.7".to_string();
            }
            let mut filters: BTreeMap<Vec<u8>, Arc<dyn CryptFilter>> = BTreeMap::new();
            filters.insert(b"StdCF".to_vec(), Arc::new(Aes128CryptFilter));
            EncryptionState::try_from(EncryptionVersion::V4 {
                document: &doc,
                encrypt_metadata: true,
                crypt_filters: filters,
                stream_filter: b"StdCF".to_vec(),
                string_filter: b"StdCF".to_vec(),
                owner_password: owner_pw,
                user_password: user_pw,
                permissions: perms,
            })
            .map_err(|e| format!("AES-128 şifreleme hazırlanamadı: {}", e))?
        }
    };

    doc.encrypt(&state)
        .map_err(|e| format!("PDF şifrelenemedi: {}", e))?;
    save_doc_to_bytes(&mut doc)
}

/// Şifreli bir PDF'i verilen parola ile çözer ve şifresiz PDF baytlarını döndürür.
pub fn decrypt_pdf_bytes_with_password(raw: &[u8], password: &str) -> Result<Vec<u8>, PdfOpenError> {
    let mut doc = catch_unwind(AssertUnwindSafe(|| {
        Document::load_mem_with_options(raw, lopdf::LoadOptions::with_password(password))
    }))
    .map_err(|_| {
        PdfOpenError::Other("PDF nesneleri ayrıştırılırken hata yakalandı.".to_string())
    })?
    .map_err(|e| match e {
        lopdf::Error::InvalidPassword | lopdf::Error::Decryption(_) => {
            if password.is_empty() {
                PdfOpenError::PasswordRequired
            } else {
                PdfOpenError::WrongPassword
            }
        }
        other => PdfOpenError::Other(format!("PDF ayrıştırılamadı: {}", other)),
    })?;

    if doc.is_encrypted() && doc.decrypt(password).is_err() {
        return if password.is_empty() {
            Err(PdfOpenError::PasswordRequired)
        } else {
            Err(PdfOpenError::WrongPassword)
        };
    }

    if let Ok(enc_id) = doc.trailer.get(b"Encrypt").and_then(Object::as_reference) {
        doc.objects.remove(&enc_id);
    }
    doc.trailer.remove(b"Encrypt");
    doc.encryption_state = None;
    save_doc_to_bytes(&mut doc).map_err(PdfOpenError::Other)
}

/// PDF bayt diliminin şifreleme durumunu ve algoritma/izin bilgilerini paniksiz denetler.
pub fn inspect_pdf_encryption_from_slice(raw: &[u8]) -> PdfEncryptionInfo {
    let Ok(Ok(doc)) = catch_unwind(AssertUnwindSafe(|| Document::load_mem(raw))) else {
        return PdfEncryptionInfo {
            is_encrypted: false,
            requires_open_password: false,
            version_code: 0,
            revision_code: 0,
            algorithm_label: "Bilinmiyor".to_string(),
            permissions_bits: None,
        };
    };
    let (version_code, revision_code, permissions_bits, was_auto_decrypted) = if doc.is_encrypted() {
        let enc_dict = doc
            .trailer
            .get(b"Encrypt")
            .ok()
            .and_then(|o| resolve_dict_from_obj(&doc, o));
        let v = enc_dict
            .as_ref()
            .and_then(|d| d.get(b"V").ok())
            .and_then(|o| deref_obj(&doc, o).as_i64().ok())
            .unwrap_or(0);
        let r = enc_dict
            .as_ref()
            .and_then(|d| d.get(b"R").ok())
            .and_then(|o| deref_obj(&doc, o).as_i64().ok())
            .unwrap_or(0);
        let p = enc_dict
            .as_ref()
            .and_then(|d| d.get(b"P").ok())
            .and_then(|o| deref_obj(&doc, o).as_i64().ok())
            .map(|val| val as i32);
        (v, r, p, false)
    } else if let Some(ref state) = doc.encryption_state {
        // Sahip şifreli (boş kullanıcı parolalı) kısıtlı PDF: lopdf load_mem sırasında otomatik
        // çözdüğü için /Encrypt kaldırılır ancak özgün şifreleme durumu `encryption_state` içinde korunur!
        (
            state.version(),
            state.revision(),
            Some(state.permissions().bits() as i32),
            true,
        )
    } else if doc.was_encrypted() {
        (0, 0, None, true)
    } else {
        return PdfEncryptionInfo {
            is_encrypted: false,
            requires_open_password: false,
            version_code: 0,
            revision_code: 0,
            algorithm_label: "Şifresiz".to_string(),
            permissions_bits: None,
        };
    };

    let algorithm_label = match version_code {
        5 => "AES-256".to_string(),
        4 => "AES-128".to_string(),
        2 | 3 => "RC4-128".to_string(),
        1 => "RC4-40".to_string(),
        _ => format!("PDF Şifreleme (V{})", version_code),
    };

    let requires_open_password = if was_auto_decrypted {
        false
    } else {
        match catch_unwind(AssertUnwindSafe(|| {
            HayroPdf::new(Arc::new(raw.to_vec()))
        })) {
            Ok(Err(LoadPdfError::Decryption(_))) => true,
            _ => false,
        }
    };

    PdfEncryptionInfo {
        is_encrypted: true,
        requires_open_password,
        version_code,
        revision_code,
        algorithm_label,
        permissions_bits,
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// v1.11.0 — Özellik 3: Etkileşimli Tuval Metin Seçimi & Konumsal Metin Çıkarımı
// ═══════════════════════════════════════════════════════════════════════════════

#[derive(Clone, Debug)]
pub struct PageTextSpan {
    pub text: String,
    pub norm_rect: [f32; 4],
    #[allow(dead_code)]
    pub line_index: usize,
    pub char_rects: Vec<[f32; 4]>,
}

#[derive(Clone, Debug, Default)]
pub struct SelectedTextResult {
    pub text: String,
    pub highlight_rects: Vec<[f32; 4]>,
}

/// Önceden ayrıştırılmış `lopdf::Document` üzerinden tek sayfanın metin aralıklarını çıkarır (işçi önbelleği için).
pub(crate) fn extract_page_text_spans_from_doc(
    doc: &Document,
    page_idx: usize,
) -> Result<Vec<PageTextSpan>, String> {
    let page_ids = ordered_page_ids(doc)?;
    let Some(&pid) = page_ids.get(page_idx) else {
        return Err(format!("Geçersiz sayfa numarası: {}", page_idx + 1));
    };
    let page_box = get_page_box(doc, pid);
    let rot = ((get_page_rotation(doc, pid) % 360) + 360) % 360;
    let Some(lines) = extract_page_lines_with_boxes(doc, pid) else {
        return Ok(Vec::new());
    };

    let mut spans: Vec<PageTextSpan> = Vec::with_capacity(lines.len());
    for (line_idx, (raw_chars, char_boxes)) in lines.into_iter().enumerate() {
        if raw_chars.len() != char_boxes.len() || raw_chars.is_empty() {
            continue;
        }
        let mut clean_text = String::with_capacity(raw_chars.len());
        let mut char_rects: Vec<[f32; 4]> = Vec::with_capacity(raw_chars.len());
        let mut line_rect = [
            f32::INFINITY,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::NEG_INFINITY,
        ];
        for (ch, pbox) in raw_chars.into_iter().zip(char_boxes.into_iter()) {
            // Kırpılmış (CropBox) görünür alanın tamamen dışındaki gizli karakterleri seçime katma
            if pbox[2] <= page_box[0]
                || pbox[0] >= page_box[2]
                || pbox[3] <= page_box[1]
                || pbox[1] >= page_box[3]
            {
                continue;
            }
            let nr = pdf_box_to_norm_rect(page_box, rot, pbox);
            if !nr.iter().all(|v| v.is_finite()) {
                continue;
            }
            let nr_clamped = [
                nr[0].min(nr[2]).clamp(0.0, 1.0),
                nr[1].min(nr[3]).clamp(0.0, 1.0),
                nr[0].max(nr[2]).clamp(0.0, 1.0),
                nr[1].max(nr[3]).clamp(0.0, 1.0),
            ];
            clean_text.push(ch);
            char_rects.push(nr_clamped);
            line_rect[0] = line_rect[0].min(nr_clamped[0]);
            line_rect[1] = line_rect[1].min(nr_clamped[1]);
            line_rect[2] = line_rect[2].max(nr_clamped[2]);
            line_rect[3] = line_rect[3].max(nr_clamped[3]);
        }
        if clean_text.trim().is_empty() || !line_rect.iter().all(|v| v.is_finite()) {
            continue;
        }
        spans.push(PageTextSpan {
            text: clean_text,
            norm_rect: line_rect,
            line_index: line_idx,
            char_rects,
        });
    }

    // Görsel okuma sırası: yukarıdan aşağıya, aynı satır bandında soldan sağa
    spans.sort_by(|a, b| {
        let ay = (a.norm_rect[1] + a.norm_rect[3]) * 0.5;
        let by = (b.norm_rect[1] + b.norm_rect[3]) * 0.5;
        let row_tol = ((a.norm_rect[3] - a.norm_rect[1]).max(b.norm_rect[3] - b.norm_rect[1]) * 0.45)
            .max(0.008);
        if (ay - by).abs() <= row_tol {
            a.norm_rect[0]
                .partial_cmp(&b.norm_rect[0])
                .unwrap_or(std::cmp::Ordering::Equal)
        } else {
            ay.partial_cmp(&by).unwrap_or(std::cmp::Ordering::Equal)
        }
    });

    Ok(spans)
}

/// Tek bir PDF sayfasındaki metin satırlarını ve her karakterin dik görünüm (döndürme dahil)
/// normalize `[x0, y0, x1, y1]` koordinatlarını okuma sırasına göre çıkarır.
#[cfg_attr(not(test), allow(dead_code))]
pub fn extract_page_text_spans_from_slice(
    raw: &[u8],
    page_idx: usize,
) -> Result<Vec<PageTextSpan>, String> {
    let doc = load_lopdf_from_slice(raw)?;
    extract_page_text_spans_from_doc(&doc, page_idx)
}

/// Normalize sürükleme dikdörtgeniyle kesişen karakterleri okuma sırasına göre seçer ve
/// satır bazlı birleştirilmiş vurgu kutuları üretir.
pub fn select_text_in_norm_rect(
    spans: &[PageTextSpan],
    drag_rect: [f32; 4],
) -> SelectedTextResult {
    let rx0 = drag_rect[0].min(drag_rect[2]).clamp(0.0, 1.0);
    let ry0 = drag_rect[1].min(drag_rect[3]).clamp(0.0, 1.0);
    let rx1 = drag_rect[0].max(drag_rect[2]).clamp(0.0, 1.0);
    let ry1 = drag_rect[1].max(drag_rect[3]).clamp(0.0, 1.0);
    if (rx1 - rx0) < 0.001 && (ry1 - ry0) < 0.001 {
        return SelectedTextResult::default();
    }

    let mut out_lines: Vec<String> = Vec::new();
    let mut highlight_rects: Vec<[f32; 4]> = Vec::new();
    let tol = 0.0015_f32;

    for span in spans {
        if span.norm_rect[2] < rx0 - tol
            || span.norm_rect[0] > rx1 + tol
            || span.norm_rect[3] < ry0 - tol
            || span.norm_rect[1] > ry1 + tol
        {
            continue;
        }
        let mut matched_chars = String::new();
        let mut seg_rect = [
            f32::INFINITY,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::NEG_INFINITY,
        ];
        for (ch, cr) in span.text.chars().zip(span.char_rects.iter()) {
            let cx = (cr[0] + cr[2]) * 0.5;
            let cy = (cr[1] + cr[3]) * 0.5;
            let center_in = cx >= rx0 - tol && cx <= rx1 + tol && cy >= ry0 - tol && cy <= ry1 + tol;
            let overlaps = cr[2] >= rx0 && cr[0] <= rx1 && cr[3] >= ry0 && cr[1] <= ry1;
            if center_in || (overlaps && (rx1 - rx0) >= 0.008 && (ry1 - ry0) >= 0.008) {
                matched_chars.push(ch);
                seg_rect[0] = seg_rect[0].min(cr[0]);
                seg_rect[1] = seg_rect[1].min(cr[1]);
                seg_rect[2] = seg_rect[2].max(cr[2]);
                seg_rect[3] = seg_rect[3].max(cr[3]);
            }
        }
        let trimmed = matched_chars.trim();
        if !trimmed.is_empty() && seg_rect.iter().all(|v| v.is_finite()) {
            out_lines.push(trimmed.to_string());
            highlight_rects.push([
                (seg_rect[0] - 0.002).clamp(0.0, 1.0),
                (seg_rect[1] - 0.002).clamp(0.0, 1.0),
                (seg_rect[2] + 0.002).clamp(0.0, 1.0),
                (seg_rect[3] + 0.002).clamp(0.0, 1.0),
            ]);
        }
    }

    SelectedTextResult {
        text: out_lines.join("\n"),
        highlight_rects,
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// v1.11.0 — Özellik 5: Canlı Karartma Önizleme & KVKK Denetim Raporu (.txt/.json)
// ═══════════════════════════════════════════════════════════════════════════════

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum SensitiveMatchKind {
    TcKimlik,
    Iban,
    Email,
    Phone,
    CustomPattern,
    ManualArea,
}

impl SensitiveMatchKind {
    pub fn label_tr(self) -> &'static str {
        match self {
            Self::TcKimlik => "T.C. Kimlik No",
            Self::Iban => "TR IBAN",
            Self::Email => "E-posta Adresi",
            Self::Phone => "Telefon Numarası",
            Self::CustomPattern => "Özel Kalıp",
            Self::ManualArea => "Manuel Alan",
        }
    }
}

#[derive(Clone, Debug)]
pub struct RedactionPreviewMatch {
    pub id: usize,
    pub page_index: usize,
    pub kind: SensitiveMatchKind,
    pub norm_rect: [f32; 4],
    pub masked_preview: String,
    pub context_snippet: String,
    pub approved: bool,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct KvkkCategoryCount {
    pub category: String,
    pub approved_count: usize,
    pub excluded_count: usize,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct KvkkAuditEntry {
    pub page_number: usize,
    pub category: String,
    pub masked_value: String,
    pub status: String,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct KvkkAuditReport {
    pub generated_at: String,
    pub source_file: String,
    pub total_scanned: usize,
    pub total_approved: usize,
    pub total_excluded: usize,
    pub pages_modified: usize,
    pub manual_areas_count: usize,
    pub metadata_scrubbed: bool,
    pub categories: Vec<KvkkCategoryCount>,
    pub entries: Vec<KvkkAuditEntry>,
}

/// Denetim raporunda ve önizleme listesinde ham kişisel veriyi sızdırmadan maskeler.
pub fn mask_sensitive_text(raw: &str, kind: SensitiveMatchKind) -> String {
    let trimmed = raw.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.is_empty() {
        return "***".to_string();
    }
    match kind {
        SensitiveMatchKind::TcKimlik => {
            if chars.len() >= 6 {
                let head: String = chars[..2].iter().collect();
                let tail: String = chars[chars.len() - 2..].iter().collect();
                format!("{}*******{}", head, tail)
            } else {
                "***********".to_string()
            }
        }
        SensitiveMatchKind::Iban => {
            let compact: Vec<char> = chars.iter().copied().filter(|c| !c.is_whitespace()).collect();
            if compact.len() >= 10 {
                let head: String = compact[..4].iter().collect();
                let tail: String = compact[compact.len() - 4..].iter().collect();
                format!("{} **** **** **** {}", head, tail)
            } else {
                "TR** **** ****".to_string()
            }
        }
        SensitiveMatchKind::Email => {
            if let Some(at) = trimmed.find('@') {
                let local: Vec<char> = trimmed[..at].chars().collect();
                let domain = &trimmed[at + 1..];
                let head: String = local.iter().take(1).collect();
                format!("{}***@{}", head, domain)
            } else {
                "***@***".to_string()
            }
        }
        SensitiveMatchKind::Phone => {
            if chars.len() >= 6 {
                let head: String = chars[..3].iter().collect();
                let tail: String = chars[chars.len() - 2..].iter().collect();
                format!("{}*** ** {}", head, tail)
            } else {
                "*** *** ** **".to_string()
            }
        }
        SensitiveMatchKind::CustomPattern => {
            if chars.len() <= 2 {
                "*".repeat(chars.len())
            } else {
                let first = chars[0];
                let last = chars[chars.len() - 1];
                format!("{}{}{}", first, "*".repeat(chars.len().saturating_sub(2).min(8)), last)
            }
        }
        SensitiveMatchKind::ManualArea => "Manuel Karartma Alanı".to_string(),
    }
}

fn is_email_local_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '%' | '+' | '-')
}

fn is_email_domain_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '-')
}

fn find_email_char_spans(chars: &[char]) -> Vec<(usize, usize)> {
    let n = chars.len();
    let mut out = Vec::new();
    let mut i = 0;
    while i < n {
        if chars[i] == '@' && i > 0 && i + 3 < n {
            let mut l = i;
            while l > 0 && is_email_local_char(chars[l - 1]) {
                l -= 1;
            }
            let mut r = i + 1;
            while r < n && is_email_domain_char(chars[r]) {
                r += 1;
            }
            while l < i && chars[l] == '.' {
                l += 1;
            }
            while r > i + 1 && (chars[r - 1] == '.' || chars[r - 1] == '-') {
                r -= 1;
            }
            let domain = &chars[i + 1..r];
            let has_dot = domain.contains(&'.');
            let tld_len = domain
                .rsplit(|&c| c == '.')
                .next()
                .map(|s| s.len())
                .unwrap_or(0);
            if l < i && has_dot && tld_len >= 2 {
                out.push((l, r));
                i = r;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn find_phone_char_spans(chars: &[char]) -> Vec<(usize, usize)> {
    let n = chars.len();
    let mut out = Vec::new();
    let mut i = 0;
    while i < n {
        let boundary_before = i == 0 || !chars[i - 1].is_ascii_alphanumeric();
        let starts_tr_phone = boundary_before
            && ((chars[i] == '+' && i + 2 < n && chars[i + 1] == '9' && chars[i + 2] == '0')
                || (chars[i] == '0' && i + 1 < n && (chars[i + 1].is_ascii_digit() || matches!(chars[i + 1], ' ' | '(' | '-' | '.'))));
        if starts_tr_phone {
            let mut j = i;
            let mut digits = 0usize;
            let mut last_end = i;
            let mut has_sep = false;
            while j < n && digits < 13 {
                let c = chars[j];
                if c.is_ascii_digit() {
                    digits += 1;
                    j += 1;
                    last_end = j;
                } else if matches!(c, ' ' | '-' | '(' | ')' | '.' | '+') {
                    if j > i {
                        has_sep = true;
                    }
                    j += 1;
                } else {
                    break;
                }
            }
            let boundary_after = last_end >= n || !chars[last_end].is_ascii_alphanumeric();
            let valid_tr_plus = chars[i] == '+' && digits == 12;
            let valid_tr_zero = chars[i] == '0'
                && digits == 11
                && (has_sep || chars.get(i + 1).copied() == Some('5'));
            if boundary_after && (valid_tr_plus || valid_tr_zero) {
                out.push((i, last_end));
                i = last_end;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn strip_struct_tree_in_doc(doc: &mut Document) {
    let mut remove_id: Option<ObjectId> = None;
    if let Ok(root_id) = doc.trailer.get(b"Root").and_then(Object::as_reference) {
        if let Ok(cat) = doc.get_object_mut(root_id).and_then(Object::as_dict_mut) {
            if let Ok(st_ref) = cat.get(b"StructTreeRoot").and_then(Object::as_reference) {
                remove_id = Some(st_ref);
            }
            cat.remove(b"StructTreeRoot");
            cat.remove(b"MarkInfo");
        }
    }
    if let Some(oid) = remove_id {
        doc.objects.remove(&oid);
    }
}

fn extract_pdf_dict_string(doc: &Document, dict: &lopdf::Dictionary, key: &[u8]) -> Option<String> {
    let obj = dict.get(key).ok()?;
    let resolved = deref_obj(doc, obj);
    let bytes = resolved.as_str().ok()?;
    let text = decode_pdf_text_string(bytes);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn extract_annot_sensitive_texts(doc: &Document, dict: &lopdf::Dictionary) -> Vec<String> {
    let mut out = Vec::new();
    for key in [b"Contents".as_slice(), b"V".as_slice(), b"DV".as_slice(), b"RV".as_slice()] {
        if let Some(s) = extract_pdf_dict_string(doc, dict, key) {
            if !out.contains(&s) {
                out.push(s);
            }
        }
    }
    if let Ok(parent_obj) = dict.get(b"Parent") {
        if let Some(pdict) = resolve_dict_from_obj(doc, parent_obj) {
            for key in [b"V".as_slice(), b"DV".as_slice(), b"RV".as_slice()] {
                if let Some(s) = extract_pdf_dict_string(doc, &pdict, key) {
                    if !out.contains(&s) {
                        out.push(s);
                    }
                }
            }
        }
    }
    out
}

fn find_all_sensitive_typed_spans(
    raw_chars: &[char],
    redact_tc: bool,
    redact_iban: bool,
    redact_email: bool,
    redact_phone: bool,
    custom_patterns: &[String],
) -> Vec<(usize, usize, SensitiveMatchKind)> {
    let mut typed_spans: Vec<(usize, usize, SensitiveMatchKind)> = Vec::new();
    if redact_tc {
        for (s, e) in find_sensitive_char_spans(raw_chars, &[], true, false) {
            typed_spans.push((s, e, SensitiveMatchKind::TcKimlik));
        }
    }
    if redact_iban {
        for (s, e) in find_sensitive_char_spans(raw_chars, &[], false, true) {
            typed_spans.push((s, e, SensitiveMatchKind::Iban));
        }
    }
    if redact_email {
        for (s, e) in find_email_char_spans(raw_chars) {
            typed_spans.push((s, e, SensitiveMatchKind::Email));
        }
    }
    if redact_phone {
        for (s, e) in find_phone_char_spans(raw_chars) {
            typed_spans.push((s, e, SensitiveMatchKind::Phone));
        }
    }
    if !custom_patterns.is_empty() {
        for (s, e) in find_sensitive_char_spans(raw_chars, custom_patterns, false, false) {
            typed_spans.push((s, e, SensitiveMatchKind::CustomPattern));
        }
    }
    typed_spans.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
    let mut deduped: Vec<(usize, usize, SensitiveMatchKind)> = Vec::new();
    for (s, e, kind) in typed_spans {
        if deduped.iter().any(|&(ps, pe, _)| s < pe && e > ps) {
            continue;
        }
        deduped.push((s, e, kind));
    }
    deduped
}

fn collect_sensitive_annot_boxes_on_page(
    doc: &Document,
    pid: ObjectId,
    custom_patterns: &[String],
    redact_tc: bool,
    redact_iban: bool,
    redact_email: bool,
    redact_phone: bool,
) -> Vec<[f32; 4]> {
    let mut out = Vec::new();
    let Some(annots) = doc
        .get_object(pid)
        .and_then(Object::as_dict)
        .ok()
        .and_then(|d| d.get(b"Annots").ok())
        .and_then(|a| match a {
            Object::Array(v) => Some(v.clone()),
            Object::Reference(r) => doc.get_object(*r).and_then(Object::as_array).cloned().ok(),
            _ => None,
        })
    else {
        return out;
    };
    for item in annots {
        let Some(adict) = resolve_dict_from_obj(doc, &item) else {
            continue;
        };
        let texts = extract_annot_sensitive_texts(doc, &adict);
        let has_hit = texts.iter().any(|t| {
            let chars: Vec<char> = t.chars().collect();
            !find_all_sensitive_typed_spans(
                &chars,
                redact_tc,
                redact_iban,
                redact_email,
                redact_phone,
                custom_patterns,
            )
            .is_empty()
        });
        if has_hit {
            if let Some(rect) = adict.get(b"Rect").ok().and_then(|o| parse_rect_array_doc(doc, o)) {
                out.push(rect);
            }
        }
    }
    out
}

fn purge_sensitive_acroform_fields_in_doc(
    doc: &mut Document,
    custom_patterns: &[String],
    redact_tc: bool,
    redact_iban: bool,
    redact_email: bool,
    redact_phone: bool,
    rectless_only: bool,
) {
    let Some(field_ids) = (|| -> Option<Vec<ObjectId>> {
        let root_id = doc.trailer.get(b"Root").and_then(Object::as_reference).ok()?;
        let cat = doc.get_object(root_id).and_then(Object::as_dict).ok()?;
        let acro = resolve_dict_from_obj(doc, cat.get(b"AcroForm").ok()?)?;
        let fields_obj = acro.get(b"Fields").ok()?;
        let arr = match fields_obj {
            Object::Array(v) => v.clone(),
            Object::Reference(r) => doc.get_object(*r).and_then(Object::as_array).cloned().ok()?,
            _ => return None,
        };
        let mut stack: Vec<ObjectId> = arr.iter().filter_map(|o| o.as_reference().ok()).collect();
        let mut visited = std::collections::HashSet::new();
        let mut all = Vec::new();
        while let Some(fid) = stack.pop() {
            if !visited.insert(fid) {
                continue;
            }
            all.push(fid);
            if let Ok(fd) = doc.get_object(fid).and_then(Object::as_dict) {
                if let Ok(kids_obj) = fd.get(b"Kids") {
                    if let Ok(karr) = deref_obj(doc, kids_obj).as_array() {
                        for ko in karr {
                            if let Ok(kid) = ko.as_reference() {
                                stack.push(kid);
                            }
                        }
                    }
                }
            }
        }
        Some(all)
    })() else {
        return;
    };

    let mut matched_ids = std::collections::HashSet::new();
    for fid in field_ids {
        if let Ok(fd) = doc.get_object(fid).and_then(Object::as_dict) {
            if rectless_only
                && fd
                    .get(b"Rect")
                    .ok()
                    .and_then(|o| parse_rect_array_doc(doc, o))
                    .is_some()
            {
                continue;
            }
            let texts = extract_annot_sensitive_texts(doc, fd);
            let hit = texts.iter().any(|t| {
                let chars: Vec<char> = t.chars().collect();
                !find_all_sensitive_typed_spans(
                    &chars,
                    redact_tc,
                    redact_iban,
                    redact_email,
                    redact_phone,
                    custom_patterns,
                )
                .is_empty()
            });
            if hit {
                matched_ids.insert(fid);
            }
        }
    }
    for &fid in &matched_ids {
        if let Ok(fd) = doc.get_object_mut(fid).and_then(Object::as_dict_mut) {
            fd.remove(b"V");
            fd.remove(b"DV");
            fd.remove(b"RV");
            fd.remove(b"AP");
        }
    }
}

fn scrub_sensitive_outlines_in_doc(
    doc: &mut Document,
    custom_patterns: &[String],
    redact_tc: bool,
    redact_iban: bool,
    redact_email: bool,
    redact_phone: bool,
) {
    let Some(first_id) = (|| -> Option<ObjectId> {
        let root_id = doc.trailer.get(b"Root").and_then(Object::as_reference).ok()?;
        let cat = doc.get_object(root_id).and_then(Object::as_dict).ok()?;
        let outlines_obj = cat.get(b"Outlines").ok()?;
        let outlines_dict = resolve_dict_from_obj(doc, outlines_obj)?;
        outlines_dict.get(b"First").ok()?.as_reference().ok()
    })() else {
        return;
    };

    let mut stack = vec![first_id];
    let mut visited = std::collections::HashSet::new();
    let mut to_scrub: Vec<ObjectId> = Vec::new();
    while let Some(oid) = stack.pop() {
        if !visited.insert(oid) || visited.len() > 8192 {
            continue;
        }
        if let Ok(d) = doc.get_object(oid).and_then(Object::as_dict) {
            if let Ok(next_id) = d.get(b"Next").and_then(Object::as_reference) {
                stack.push(next_id);
            }
            if let Ok(child_id) = d.get(b"First").and_then(Object::as_reference) {
                stack.push(child_id);
            }
            if let Some(title) = extract_pdf_dict_string(doc, d, b"Title") {
                let chars: Vec<char> = title.chars().collect();
                if !find_all_sensitive_typed_spans(
                    &chars,
                    redact_tc,
                    redact_iban,
                    redact_email,
                    redact_phone,
                    custom_patterns,
                )
                .is_empty()
                {
                    to_scrub.push(oid);
                }
            }
        }
    }
    for oid in to_scrub {
        if let Ok(d) = doc.get_object_mut(oid).and_then(Object::as_dict_mut) {
            d.set("Title", Object::string_literal("[KARARTILDI]"));
        }
    }
}

/// PDF'teki tüm hassas verileri (TC Kimlik, TR IBAN, E-posta, Telefon, özel Türkçe kelimeler)
/// kalıcı değişiklik yapmadan önce tarar ve sayfa üstü canlı önizleme kutularıyla listeler.
pub fn scan_redaction_preview_matches(
    raw: &[u8],
    redact_tc: bool,
    redact_iban: bool,
    redact_email: bool,
    redact_phone: bool,
    custom_patterns: &[String],
) -> Result<Vec<RedactionPreviewMatch>, String> {
    let doc = load_lopdf_from_slice(raw)?;
    let page_ids = ordered_page_ids(&doc)?;
    let mut matches: Vec<RedactionPreviewMatch> = Vec::new();
    let mut next_id = 1usize;

    for (page_idx, &pid) in page_ids.iter().enumerate() {
        let page_box = get_page_box(&doc, pid);
        let rot = ((get_page_rotation(&doc, pid) % 360) + 360) % 360;

        if let Some(lines) = extract_page_lines_with_boxes(&doc, pid) {
            for (raw_chars, char_boxes) in lines {
                if raw_chars.len() != char_boxes.len() || raw_chars.is_empty() {
                    continue;
                }
                let deduped = find_all_sensitive_typed_spans(
                    &raw_chars,
                    redact_tc,
                    redact_iban,
                    redact_email,
                    redact_phone,
                    custom_patterns,
                );

                for (s, e, kind) in deduped {
                    let mut pdf_box = [
                        f32::INFINITY,
                        f32::INFINITY,
                        f32::NEG_INFINITY,
                        f32::NEG_INFINITY,
                    ];
                    for b in &char_boxes[s..e] {
                        pdf_box[0] = pdf_box[0].min(b[0]);
                        pdf_box[1] = pdf_box[1].min(b[1]);
                        pdf_box[2] = pdf_box[2].max(b[2]);
                        pdf_box[3] = pdf_box[3].max(b[3]);
                    }
                    if !pdf_box.iter().all(|v| v.is_finite()) {
                        continue;
                    }
                    let nr = pdf_box_to_norm_rect(page_box, rot, pdf_box);
                    if !nr.iter().all(|v| v.is_finite()) {
                        continue;
                    }
                    let norm_rect = [
                        (nr[0].min(nr[2]) - 0.002).clamp(0.0, 1.0),
                        (nr[1].min(nr[3]) - 0.002).clamp(0.0, 1.0),
                        (nr[0].max(nr[2]) + 0.002).clamp(0.0, 1.0),
                        (nr[1].max(nr[3]) + 0.002).clamp(0.0, 1.0),
                    ];
                    let raw_match: String = raw_chars[s..e].iter().collect();
                    let masked = mask_sensitive_text(&raw_match, kind);
                    let ctx_start = s.saturating_sub(14);
                    let ctx_end = (e + 14).min(raw_chars.len());
                    let before: String = raw_chars[ctx_start..s].iter().collect();
                    let after: String = raw_chars[e..ctx_end].iter().collect();
                    let context_snippet =
                        format!("{}{}{}", before.trim_start(), masked, after.trim_end());

                    matches.push(RedactionPreviewMatch {
                        id: next_id,
                        page_index: page_idx,
                        kind,
                        norm_rect,
                        masked_preview: masked,
                        context_snippet,
                        approved: true,
                    });
                    next_id += 1;
                }
            }
        }

        // AcroForm form alanları (/V, /DV, /RV) ve Yapışkan Not / FreeText ek açıklamaları (/Contents) tara (P0 #1)
        if let Some(annots) = doc
            .get_object(pid)
            .and_then(Object::as_dict)
            .ok()
            .and_then(|d| d.get(b"Annots").ok())
            .and_then(|a| match a {
                Object::Array(v) => Some(v.clone()),
                Object::Reference(r) => doc.get_object(*r).and_then(Object::as_array).cloned().ok(),
                _ => None,
            })
        {
            for item in annots {
                let Some(adict) = resolve_dict_from_obj(&doc, &item) else {
                    continue;
                };
                let Some(arect) = adict
                    .get(b"Rect")
                    .ok()
                    .and_then(|o| parse_rect_array_doc(&doc, o))
                else {
                    continue;
                };
                let nr = pdf_box_to_norm_rect(page_box, rot, arect);
                if !nr.iter().all(|v| v.is_finite()) {
                    continue;
                }
                let norm_rect = [
                    nr[0].min(nr[2]).clamp(0.0, 1.0),
                    nr[1].min(nr[3]).clamp(0.0, 1.0),
                    nr[0].max(nr[2]).clamp(0.0, 1.0),
                    nr[1].max(nr[3]).clamp(0.0, 1.0),
                ];
                for text in extract_annot_sensitive_texts(&doc, &adict) {
                    let raw_chars: Vec<char> = text.chars().collect();
                    let deduped = find_all_sensitive_typed_spans(
                        &raw_chars,
                        redact_tc,
                        redact_iban,
                        redact_email,
                        redact_phone,
                        custom_patterns,
                    );
                    for (s, e, kind) in deduped {
                        let raw_match: String = raw_chars[s..e].iter().collect();
                        let masked = mask_sensitive_text(&raw_match, kind);
                        let ctx_start = s.saturating_sub(14);
                        let ctx_end = (e + 14).min(raw_chars.len());
                        let before: String = raw_chars[ctx_start..s].iter().collect();
                        let after: String = raw_chars[e..ctx_end].iter().collect();
                        let context_snippet = format!(
                            "[Alan/Not] {}{}{}",
                            before.trim_start(),
                            masked,
                            after.trim_end()
                        );
                        matches.push(RedactionPreviewMatch {
                            id: next_id,
                            page_index: page_idx,
                            kind,
                            norm_rect,
                            masked_preview: masked,
                            context_snippet,
                            approved: true,
                        });
                        next_id += 1;
                    }
                }
            }
        }
    }

    Ok(matches)
}

/// Yalnızca kullanıcının onayladığı önizleme eşleşmelerini + manuel karartma alanlarını kalıcı olarak
/// karartır (hariç tutulan eşleşmelere DOKUNULMAZ) ve maskelenmiş KVKK Denetim Raporu üretir.
#[cfg_attr(not(test), allow(dead_code))]
pub fn apply_true_redaction_selected_matches(
    raw: &[u8],
    manual_rects: &[RedactionRect],
    preview_matches: &[RedactionPreviewMatch],
    scrub_metadata: bool,
    source_name: &str,
) -> Result<(Vec<u8>, RedactionReport, KvkkAuditReport), String> {
    let has_tc = preview_matches
        .iter()
        .any(|m| m.approved && m.kind == SensitiveMatchKind::TcKimlik);
    let has_iban = preview_matches
        .iter()
        .any(|m| m.approved && m.kind == SensitiveMatchKind::Iban);
    let has_email = preview_matches
        .iter()
        .any(|m| m.approved && m.kind == SensitiveMatchKind::Email);
    let has_phone = preview_matches
        .iter()
        .any(|m| m.approved && m.kind == SensitiveMatchKind::Phone);
    apply_true_redaction_selected_matches_with_criteria(
        raw,
        manual_rects,
        preview_matches,
        scrub_metadata,
        source_name,
        &[],
        has_tc,
        has_iban,
        has_email,
        has_phone,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn apply_true_redaction_selected_matches_with_criteria(
    raw: &[u8],
    manual_rects: &[RedactionRect],
    preview_matches: &[RedactionPreviewMatch],
    scrub_metadata: bool,
    source_name: &str,
    custom_patterns: &[String],
    redact_tc: bool,
    redact_iban: bool,
    redact_email: bool,
    redact_phone: bool,
) -> Result<(Vec<u8>, RedactionReport, KvkkAuditReport), String> {
    let mut all_rects: Vec<RedactionRect> = manual_rects.to_vec();
    for m in preview_matches {
        if m.approved {
            all_rects.push(RedactionRect {
                page_index: m.page_index,
                norm_rect: m.norm_rect,
            });
        }
    }

    let has_outline_criteria =
        redact_tc || redact_iban || redact_email || redact_phone || !custom_patterns.is_empty();
    let (out_bytes, report) = if all_rects.is_empty() && !scrub_metadata && !has_outline_criteria {
        (raw.to_vec(), RedactionReport::default())
    } else {
        apply_true_redaction_to_slice_core(
            raw,
            &all_rects,
            &[],
            false,
            false,
            scrub_metadata,
            Some((
                custom_patterns,
                redact_tc,
                redact_iban,
                redact_email,
                redact_phone,
            )),
        )?
    };

    let mut cat_map: BTreeMap<&'static str, (usize, usize)> = BTreeMap::new();
    let mut entries: Vec<KvkkAuditEntry> = Vec::with_capacity(preview_matches.len() + manual_rects.len());
    let mut total_approved = 0usize;
    let mut total_excluded = 0usize;

    for m in preview_matches {
        let entry = cat_map.entry(m.kind.label_tr()).or_insert((0, 0));
        if m.approved {
            entry.0 += 1;
            total_approved += 1;
        } else {
            entry.1 += 1;
            total_excluded += 1;
        }
        entries.push(KvkkAuditEntry {
            page_number: m.page_index + 1,
            category: m.kind.label_tr().to_string(),
            masked_value: m.masked_preview.clone(),
            status: if m.approved {
                "Karartıldı".to_string()
            } else {
                "Hariç Tutuldu".to_string()
            },
        });
    }

    for r in manual_rects {
        let entry = cat_map
            .entry(SensitiveMatchKind::ManualArea.label_tr())
            .or_insert((0, 0));
        entry.0 += 1;
        total_approved += 1;
        entries.push(KvkkAuditEntry {
            page_number: r.page_index + 1,
            category: SensitiveMatchKind::ManualArea.label_tr().to_string(),
            masked_value: format!(
                "Alan ({:.0}%,{:.0}%)–({:.0}%,{:.0}%)",
                r.norm_rect[0] * 100.0,
                r.norm_rect[1] * 100.0,
                r.norm_rect[2] * 100.0,
                r.norm_rect[3] * 100.0
            ),
            status: "Karartıldı".to_string(),
        });
    }

    let categories: Vec<KvkkCategoryCount> = cat_map
        .into_iter()
        .map(|(cat, (approved_count, excluded_count))| KvkkCategoryCount {
            category: cat.to_string(),
            approved_count,
            excluded_count,
        })
        .collect();

    let audit = KvkkAuditReport {
        generated_at: format_local_timestamp_tr(),
        source_file: source_name.to_string(),
        total_scanned: preview_matches.len() + manual_rects.len(),
        total_approved,
        total_excluded,
        pages_modified: report.pages_modified,
        manual_areas_count: manual_rects.len(),
        metadata_scrubbed: scrub_metadata,
        categories,
        entries,
    };

    Ok((out_bytes, report, audit))
}

/// KVKK Denetim Raporunu UTF-8 BOM'lu okunabilir düz metin (`.txt`) biçimine dönüştürür.
pub fn build_kvkk_audit_report_txt(report: &KvkkAuditReport) -> String {
    let mut out = String::from("\u{FEFF}");
    out.push_str("══════════════════════════════════════════════════════════════\n");
    out.push_str("  ANVILPRESS KVKK KALICI KARARTMA DENETİM RAPORU\n");
    out.push_str("══════════════════════════════════════════════════════════════\n");
    out.push_str(&format!("Tarih / Saat       : {}\n", report.generated_at));
    out.push_str(&format!("Kaynak Belge       : {}\n", report.source_file));
    out.push_str(&format!("Taranan Toplam     : {}\n", report.total_scanned));
    out.push_str(&format!("Kalıcı Karartılan  : {}\n", report.total_approved));
    out.push_str(&format!("Hariç Tutulan      : {}\n", report.total_excluded));
    out.push_str(&format!("Değiştirilen Sayfa : {}\n", report.pages_modified));
    out.push_str(&format!("Manuel Alan Sayısı : {}\n", report.manual_areas_count));
    out.push_str(&format!(
        "Meta Veri Temizliği: {}\n",
        if report.metadata_scrubbed {
            "Evet (XMP & Info silindi)"
        } else {
            "Hayır"
        }
    ));
    out.push_str("\n── Kategori Özeti ───────────────────────────────────────────\n");
    if report.categories.is_empty() {
        out.push_str("  (Kayıt yok)\n");
    } else {
        for c in &report.categories {
            out.push_str(&format!(
                "  • {:<20} : {} karartıldı, {} hariç tutuldu\n",
                c.category, c.approved_count, c.excluded_count
            ));
        }
    }
    out.push_str("\n── Ayrıntılı Maskelenmiş Kayıtlar (Ham Veri İçermez) ────────\n");
    for (idx, e) in report.entries.iter().enumerate() {
        out.push_str(&format!(
            "  {:>3}. Sayfa {:>3} | {:<18} | {:<14} | {}\n",
            idx + 1,
            e.page_number,
            e.category,
            e.status,
            e.masked_value
        ));
    }
    out
}

/// KVKK Denetim Raporunu yapılandırılmış `.json` biçimine dönüştürür.
pub fn build_kvkk_audit_report_json(report: &KvkkAuditReport) -> Result<String, String> {
    serde_json::to_string_pretty(report)
        .map_err(|e| format!("KVKK JSON raporu serileştirilemedi: {}", e))
}
