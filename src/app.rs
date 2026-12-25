//! AnvilPress — Tam asenkron 8 MB yığınlı arka plan PDF işçisi, görünür-alan küçük resim sanallaştırması,
//! güvenli Win32 `WM_DROPFILES` sürükle-bırak ve UI/UX Pro Max 3 panelli çerçevesiz Fluent arayüzü.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::Instant;

use egui::{
    Align2, Color32, ColorImage, CornerRadius, Event, Frame, Id, Key, Margin, Pos2, Rect, Sense,
    Stroke, TextureHandle, TextureOptions, Ui, Vec2,
};

use crate::converter::{
    export_images_to_pdf, export_pdf_bytes_to_docx, export_pdf_bytes_to_images_zip,
    export_pdf_bytes_to_txt, ConversionKind,
};
use crate::icons::{paint_icon, Icon};
use crate::modals::{self, FeedbackCategory};
use crate::pdf_engine::{
    apply_image_transforms_bytes, apply_page_or_bates_numbering_to_slice,
    apply_true_redaction_selected_matches_with_criteria, apply_watermark_and_headers_to_slice,
    auto_generate_bookmarks_from_slice, compare_pdf_bytes, compress_pdf_bytes, create_sample_pdf,
    default_stamps_dir, downscale_for_gpu_preview, embed_signature_or_stamp_in_slice,
    encode_rgba_to_png, encrypt_pdf_bytes, extract_all_page_notes_from_doc,
    extract_embedded_images_from_slice, extract_form_fields_from_slice, extract_image_preview_rgba,
    extract_outlines_from_slice, extract_page_text_spans_from_doc,
    extract_pages_from_slice_with_options, extract_single_page_text_from_slice, fill_form_in_slice,
    inspect_page_images_from_slice, inspect_pdf_encryption_from_slice,
    inspect_pdf_metadata_from_slice, load_hayro_pdf, load_image_from_memory_safe,
    load_lopdf_from_slice, load_stamp_library_from_dir, new_render_cache, parse_pdf_metadata_only,
    parse_pdf_metadata_with_password_and_info, read_metadata_from_slice,
    read_pdf_bookmarks_from_slice, remove_page_image_from_slice, render_hayro_page_with_cache,
    replace_page_image_from_slice, run_windows_ocr_on_bytes, scan_redaction_preview_matches,
    search_text_in_bytes_with_options, select_text_in_norm_rect, split_pdf_at_page_to_files,
    transform_page_image_from_slice, update_or_scrub_pdf_metadata_in_slice, write_bytes_atomic,
    write_pdf_bookmarks_to_slice, zeroize_string, CompressionPreset, ExtractedImageInfo,
    KvkkAuditReport, LoadedHayroPdf, OutlineItem, PageImageInfo, PageNote, PageNumberConfig,
    PageTextSpan, PdfBookmarkItem, PdfDiffReport, PdfEncryptionAlg, PdfEncryptionInfo,
    PdfFontChoice, PdfFormField, PdfMetadataInfo, PdfOpenError, PdfRenderCache, PdfSecurityConfig,
    PdfWorkspace, RedactionPreviewMatch, RedactionRect, RedactionReport, RenderEngine, SearchHit,
    SearchOptions, SearchResults, SelectedTextResult, ShapeKind, StampLibraryEntry,
    StampPlacement, WatermarkHeaderConfig,
};
use crate::print::PrintState;
use crate::settings::PressSettings;
use crate::theme::{
    apply_press_theme, bold_font, fluent_primary_btn, fluent_secondary_btn, paint_badge,
    regular_font, PressPalette, ThemeMode,
};
use crate::updater::{self, ReleaseInfo, UpdateEvent, CURRENT_VERSION};
use crate::win_chrome;

const MAX_PAGE_TEXTURES: usize = 16;
const MAX_THUMB_TEXTURES: usize = 96;
const MAX_TEXT_SPAN_PAGES: usize = 32;
const MAX_IMAGE_META_PAGES: usize = 48;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolMode {
    Browse,
    Crop,
    EditText,
    EditImage,
    AddTextBox,
    AddNote,
    Highlight,
    Redact,
    PlaceImage,
    FreehandDraw,
    DrawShape,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewLayout {
    SingleContinuous,
    FacingPages,
    GridOrganizer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadingTint {
    Normal,
    Sepia,
    Night,
}

impl ReadingTint {
    pub fn next(self) -> Self {
        match self {
            Self::Normal => Self::Sepia,
            Self::Sepia => Self::Night,
            Self::Night => Self::Normal,
        }
    }

    pub fn label_tr(self) -> &'static str {
        match self {
            Self::Normal => "Normal",
            Self::Sepia => "Sepya",
            Self::Night => "Gece",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeftTab {
    Pages,
    Bookmarks,
}

impl ToolMode {
    pub fn hint_tr(self) -> Option<&'static str> {
        match self {
            Self::Browse => None,
            Self::Crop => Some("Kırpma modu: Sayfada bırakmak istediğiniz alanı fare ile sürükleyerek seçin (Esc: iptal)."),
            Self::EditText => Some("Yazı düzenleme modu: Değiştirmek istediğiniz metnin üzerine dikdörtgen çizin (Esc: iptal)."),
            Self::EditImage => Some("Görsel düzenleme: Düzenlemek için sayfadaki bir görsele tıklayın (veya manuel alan sürükleyin — Esc: iptal)."),
            Self::AddTextBox => Some("Metin kutusu modu: Metin eklemek istediğiniz yere tıklayın (Esc: iptal)."),
            Self::AddNote => Some("Not modu: Yapışkan not bırakmak istediğiniz noktaya tıklayın (Esc: iptal)."),
            Self::Highlight => Some("Vurgulama modu: Rengi seçin ve metin alanını sürükleyerek vurgulayın (Esc: iptal)."),
            Self::Redact => Some("Kalıcı karartma modu: Kalıcı olarak gizlenecek alanı sürükleyerek seçin (altındaki metin tamamen silinir — Esc: iptal)."),
            Self::PlaceImage => Some("Yerleştirme modu: Görseli taşıyın, 4 köşeden boyutlandırın, döndürün veya çevirin — Onayla: Enter, İptal: Esc."),
            Self::FreehandDraw => Some("Serbest çizim (Kalem): Renk ve kalınlık seçip sayfa üzerinde doğrudan çizin (Esc: iptal)."),
            Self::DrawShape => Some("Şekil modu: Şekil türünü seçip sayfada sürükleyerek çizin (Esc: iptal)."),
        }
    }
}

#[derive(Clone, Debug)]
pub enum CommandModal {
    Rotate {
        range: String,
        angle: i32,
    },
    Extract {
        range: String,
        preserve_order: bool,
        deduplicate: bool,
        copy_bookmarks: bool,
        last_saved_path: Option<PathBuf>,
        last_saved_count: usize,
    },
    Split {
        split_from_page: usize,
    },
    Compress {
        preset: CompressionPreset,
    },
    Ocr {
        all_pages: bool,
    },
    TextBox {
        page_idx: usize,
        norm_rect: [f32; 4],
        text: String,
        font_size: f32,
        font: PdfFontChoice,
        fill_white: bool,
    },
    StickyNote {
        page_idx: usize,
        norm_pt: [f32; 2],
        content: String,
    },
    EditImage {
        page_idx: usize,
        norm_rect: [f32; 4],
    },
    Watermark {
        config: WatermarkHeaderConfig,
    },
    PageNumbers {
        config: PageNumberConfig,
        all_pages: bool,
        start_page_1: usize,
        end_page_1: usize,
    },
    DocProperties {
        info: PdfMetadataInfo,
        title: String,
        author: String,
        subject: String,
        keywords: String,
        page_w_mm: f32,
        page_h_mm: f32,
    },
    PageTextViewer {
        page_idx: usize,
        text: String,
    },
}

enum ImageEditAction {
    Remove {
        info: PageImageInfo,
    },
    Transform {
        info: PageImageInfo,
        new_rect: [f32; 4],
        rot_cw: i32,
        flip_h: bool,
        flip_v: bool,
    },
    Replace {
        info: Option<PageImageInfo>,
        new_rect: [f32; 4],
        img_bytes: Vec<u8>,
        rot_cw: i32,
        flip_h: bool,
        flip_v: bool,
    },
}

pub struct SelectedPageImage {
    pub page_idx: usize,
    pub info: PageImageInfo,
    pub edit_rect: [f32; 4],
    pub rot_cw: i32,
    pub flip_h: bool,
    pub flip_v: bool,
    pub lock_aspect: bool,
    pub aspect_ratio: f32,
    pub replacement_bytes: Option<Vec<u8>>,
    pub preview_rgba: Option<(usize, usize, Vec<u8>)>,
    pub preview_tex: Option<TextureHandle>,
    pub preview_tex_key: (i32, bool, bool, usize),
}

impl SelectedPageImage {
    pub fn has_changes(&self) -> bool {
        self.replacement_bytes.is_some()
            || self.rot_cw % 360 != 0
            || self.flip_h
            || self.flip_v
            || (0..4).any(|i| (self.edit_rect[i] - self.info.norm_rect[i]).abs() > 0.0015)
    }
}

enum WorkerReq {
    OpenFile {
        gen_id: u64,
        path: PathBuf,
        password: Option<String>,
    },
    EncryptPdf {
        bytes: Arc<Vec<u8>>,
        config: PdfSecurityConfig,
        target: PathBuf,
    },
    ExtractPageTextSpans {
        rev: u64,
        bytes: Arc<Vec<u8>>,
        page_idx: usize,
    },
    ExtractAllNotes {
        rev: u64,
        bytes: Arc<Vec<u8>>,
    },
    MergeFiles {
        gen_id: u64,
        base_bytes: Option<Arc<Vec<u8>>>,
        paths: Vec<PathBuf>,
        insert_after: Option<usize>,
    },
    RenderPage {
        rev: u64,
        bytes: Arc<Vec<u8>>,
        page_idx: usize,
        max_px: u32,
    },
    RenderThumb {
        rev: u64,
        bytes: Arc<Vec<u8>>,
        page_idx: usize,
    },
    Search {
        rev: u64,
        bytes: Arc<Vec<u8>>,
        page_count: usize,
        query: String,
        turkish_exact: bool,
        whole_word: bool,
    },
    Compress {
        rev: u64,
        bytes: Arc<Vec<u8>>,
        preset: CompressionPreset,
    },
    Ocr {
        rev: u64,
        bytes: Arc<Vec<u8>>,
        pages: Vec<usize>,
    },
    Convert {
        kind: ConversionKind,
        open_bytes: Option<Arc<Vec<u8>>>,
        page_count: usize,
        sources: Vec<PathBuf>,
        target: PathBuf,
    },
    InspectPageImages {
        rev: u64,
        bytes: Arc<Vec<u8>>,
        page_idx: usize,
    },
    ExtractImagePreview {
        rev: u64,
        bytes: Arc<Vec<u8>>,
        page_idx: usize,
        img_index: usize,
        norm_rect: [f32; 4],
    },
    EditImageOp {
        rev: u64,
        bytes: Arc<Vec<u8>>,
        page_idx: usize,
        action: ImageEditAction,
    },
    ExportImagePng {
        rev: u64,
        bytes: Arc<Vec<u8>>,
        page_idx: usize,
        norm_rect: [f32; 4],
        rot_cw: i32,
        flip_h: bool,
        flip_v: bool,
        replacement_bytes: Option<Vec<u8>>,
        target: PathBuf,
    },
    LoadOutlines {
        rev: u64,
        bytes: Arc<Vec<u8>>,
    },
    ReadMetadata {
        rev: u64,
        bytes: Arc<Vec<u8>>,
    },
    UpdateMetadata {
        rev: u64,
        bytes: Arc<Vec<u8>>,
        title: String,
        author: String,
        subject: String,
        keywords: String,
        scrub_all: bool,
    },
    ExtractPageText {
        rev: u64,
        bytes: Arc<Vec<u8>>,
        page_idx: usize,
    },
    ApplyWatermarkHeader {
        rev: u64,
        bytes: Arc<Vec<u8>>,
        config: WatermarkHeaderConfig,
        save_as: Option<PathBuf>,
    },
    ApplyPageOrBates {
        rev: u64,
        bytes: Arc<Vec<u8>>,
        config: PageNumberConfig,
        save_as: Option<PathBuf>,
    },
    ExtractEmbeddedImages {
        bytes: Arc<Vec<u8>>,
        out_dir: PathBuf,
    },
    SplitTwoPdfs {
        bytes: Arc<Vec<u8>>,
        split_from_page: usize,
        out_part1: PathBuf,
        out_part2: PathBuf,
    },
    ExtractPages {
        bytes: Arc<Vec<u8>>,
        pages: Vec<usize>,
        copy_bookmarks: bool,
        target: PathBuf,
    },
    ComparePdfs {
        req_id: u64,
        path_a: PathBuf,
        path_b: PathBuf,
    },
    RenderComparePage {
        req_id: u64,
        bytes_a: Option<Arc<Vec<u8>>>,
        bytes_b: Option<Arc<Vec<u8>>>,
        page_idx: usize,
    },
    ExtractFormFields {
        rev: u64,
        bytes: Arc<Vec<u8>>,
    },
    SaveFilledForm {
        bytes: Arc<Vec<u8>>,
        fields: Vec<PdfFormField>,
        flatten: bool,
        target: PathBuf,
    },
}

enum WorkerResp {
    Opened {
        gen_id: u64,
        path: PathBuf,
        result: Result<(Arc<Vec<u8>>, Vec<(f32, f32)>, Option<PdfEncryptionInfo>), String>,
    },
    PasswordRequired {
        gen_id: u64,
        path: PathBuf,
        wrong_password: bool,
    },
    EncryptedSaved {
        target: PathBuf,
        alg_label: String,
        result: Result<Option<PdfEncryptionInfo>, String>,
    },
    PageTextSpansExtracted {
        rev: u64,
        page_idx: usize,
        spans: Vec<PageTextSpan>,
    },
    TextSpansSkipped {
        rev: u64,
        page_idx: usize,
    },
    AllNotesExtracted {
        rev: u64,
        notes: HashMap<usize, Vec<PageNote>>,
    },
    Merged {
        gen_id: u64,
        added_hint: usize,
        first_path: Option<PathBuf>,
        result: Result<Vec<u8>, String>,
    },
    PageRendered {
        rev: u64,
        page_idx: usize,
        bucket: u32,
        result: Result<(usize, usize, Vec<u8>), String>,
    },
    PageSkipped {
        rev: u64,
        page_idx: usize,
        bucket: u32,
    },
    ThumbRendered {
        rev: u64,
        page_idx: usize,
        result: Result<(usize, usize, Vec<u8>), String>,
    },
    ThumbSkipped {
        rev: u64,
        page_idx: usize,
    },
    SearchDone {
        rev: u64,
        query: String,
        turkish_exact: bool,
        whole_word: bool,
        results: SearchResults,
    },
    CompressDone {
        rev: u64,
        result: Result<(Vec<u8>, usize, usize), String>,
    },
    OcrDone {
        rev: u64,
        result: Result<(Option<Vec<u8>>, usize), String>,
    },
    ConvertDone {
        target: PathBuf,
        result: Result<(), String>,
    },
    ExtractDone {
        target: PathBuf,
        page_count: usize,
        result: Result<(), String>,
    },
    PageImagesInspected {
        rev: u64,
        page_idx: usize,
        result: Result<Vec<PageImageInfo>, String>,
    },
    ImagePreviewExtracted {
        rev: u64,
        page_idx: usize,
        img_index: usize,
        result: Result<(usize, usize, Vec<u8>), String>,
    },
    ImageOpDone {
        rev: u64,
        label: String,
        result: Result<Vec<u8>, String>,
    },
    OutlinesLoaded {
        rev: u64,
        items: Vec<OutlineItem>,
    },
    MetadataLoaded {
        rev: u64,
        result: Result<(PdfMetadataInfo, f32, f32), String>,
    },
    EmbeddedImagesExtracted {
        out_dir: PathBuf,
        result: Result<Vec<ExtractedImageInfo>, String>,
    },
    PageTextExtracted {
        rev: u64,
        page_idx: usize,
        result: Result<String, String>,
    },
    SplitTwoDone {
        out1: PathBuf,
        out2: PathBuf,
        result: Result<(usize, usize), String>,
    },
    CompareDone {
        req_id: u64,
        result: Result<(PdfDiffReport, Arc<Vec<u8>>, Arc<Vec<u8>>), String>,
    },
    ComparePageRendered {
        req_id: u64,
        page_idx: usize,
        img_a: Option<(usize, usize, Vec<u8>)>,
        img_b: Option<(usize, usize, Vec<u8>)>,
    },
    FormFieldsLoaded {
        rev: u64,
        result: Result<Vec<PdfFormField>, String>,
    },
    FormSaved {
        target: PathBuf,
        flatten: bool,
        result: Result<(), String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PendingDirtyAction {
    CloseApp,
    OpenPdfPath(PathBuf),
    OpenPdfDialog,
}

#[derive(Default)]
pub struct PdfCompareState {
    pub open: bool,
    pub req_id: u64,
    pub path_a: Option<PathBuf>,
    pub path_b: Option<PathBuf>,
    pub bytes_a: Option<Arc<Vec<u8>>>,
    pub bytes_b: Option<Arc<Vec<u8>>>,
    pub report: Option<PdfDiffReport>,
    pub selected_page: usize,
    pub tex_a: Option<(usize, TextureHandle)>,
    pub tex_b: Option<(usize, TextureHandle)>,
    pub rendering_page: bool,
    pub busy: bool,
    pub error: Option<String>,
}

impl PdfCompareState {
    pub fn close_and_release(&mut self) {
        self.req_id = self.req_id.wrapping_add(1);
        self.open = false;
        self.busy = false;
        self.rendering_page = false;
        self.bytes_a = None;
        self.bytes_b = None;
        self.tex_a = None;
        self.tex_b = None;
        self.report = None;
        self.error = None;
    }
}

#[derive(Default)]
pub struct FormFillState {
    pub open: bool,
    pub loaded_rev: Option<u64>,
    pub loading: bool,
    pub saving: bool,
    pub fields: Vec<PdfFormField>,
    pub error: Option<String>,
}

pub struct RedactionState {
    pub open: bool,
    pub rects: Vec<RedactionRect>,
    pub redact_tc: bool,
    pub redact_iban: bool,
    pub redact_email: bool,
    pub redact_phone: bool,
    pub scrub_metadata: bool,
    pub custom_words_text: String,
    pub error: Option<String>,
    pub last_report: Option<RedactionReport>,
    pub preview_matches: Vec<RedactionPreviewMatch>,
    pub preview_scanned_rev: Option<u64>,
    pub preview_scan_fingerprint: Option<(u64, bool, bool, bool, bool, String)>,
    pub last_audit_report: Option<KvkkAuditReport>,
}

impl Default for RedactionState {
    fn default() -> Self {
        Self {
            open: false,
            rects: Vec::new(),
            redact_tc: true,
            redact_iban: true,
            redact_email: true,
            redact_phone: true,
            scrub_metadata: true,
            custom_words_text: String::new(),
            error: None,
            last_report: None,
            preview_matches: Vec::new(),
            preview_scanned_rev: None,
            preview_scan_fingerprint: None,
            last_audit_report: None,
        }
    }
}

impl RedactionState {
    pub fn scan_fingerprint(&self, rev: u64) -> (u64, bool, bool, bool, bool, String) {
        (
            rev,
            self.redact_tc,
            self.redact_iban,
            self.redact_email,
            self.redact_phone,
            self.custom_words_text.clone(),
        )
    }

    pub fn invalidate_preview(&mut self) {
        self.preview_scanned_rev = None;
        self.preview_scan_fingerprint = None;
    }
}

#[derive(Default)]
pub struct PasswordPromptState {
    pub open: bool,
    pub path: Option<PathBuf>,
    pub password_input: String,
    pub show_password: bool,
    pub error: Option<String>,
}

impl PasswordPromptState {
    pub fn close_and_clear(&mut self) {
        self.open = false;
        self.path = None;
        zeroize_string(&mut self.password_input);
        self.show_password = false;
        self.error = None;
    }
}

impl Drop for PasswordPromptState {
    fn drop(&mut self) {
        zeroize_string(&mut self.password_input);
    }
}

pub struct SecurityModalState {
    pub open: bool,
    pub user_password: String,
    pub confirm_password: String,
    pub owner_password: String,
    pub show_passwords: bool,
    pub algorithm: PdfEncryptionAlg,
    pub allow_print: bool,
    pub allow_copy: bool,
    pub allow_modify: bool,
    pub allow_annotate: bool,
    pub error: Option<String>,
    pub info: Option<PdfEncryptionInfo>,
}

impl SecurityModalState {
    pub fn close_and_clear(&mut self) {
        self.open = false;
        zeroize_string(&mut self.user_password);
        zeroize_string(&mut self.confirm_password);
        zeroize_string(&mut self.owner_password);
        self.show_passwords = false;
        self.error = None;
    }
}

impl Drop for SecurityModalState {
    fn drop(&mut self) {
        zeroize_string(&mut self.user_password);
        zeroize_string(&mut self.confirm_password);
        zeroize_string(&mut self.owner_password);
    }
}

impl Default for SecurityModalState {
    fn default() -> Self {
        Self {
            open: false,
            user_password: String::new(),
            confirm_password: String::new(),
            owner_password: String::new(),
            show_passwords: false,
            algorithm: PdfEncryptionAlg::Aes256,
            allow_print: true,
            allow_copy: true,
            allow_modify: false,
            allow_annotate: false,
            error: None,
            info: None,
        }
    }
}

impl RedactionState {
    pub fn parsed_patterns(&self) -> Vec<String> {
        self.custom_words_text
            .split([',', ';', '\n', '\r'])
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum StampStudioTab {
    #[default]
    DrawSignature,
    Library,
    OfficeStamps,
}

pub struct StampStudioState {
    pub tab: StampStudioTab,
    pub library: Vec<StampLibraryEntry>,
    pub library_loaded: bool,
    pub selected_entry_id: Option<String>,
    pub sig_name_buf: String,
    pub office_preset: usize,
    pub custom_stamp_label: String,
    pub add_timestamp: bool,
    pub placement: StampPlacement,
    pub custom_x: f32,
    pub custom_y: f32,
    pub scale: f32,
    pub target_page: usize,
    pub thumb_cache: HashMap<String, TextureHandle>,
    pub error: Option<String>,
}

impl Default for StampStudioState {
    fn default() -> Self {
        Self {
            tab: StampStudioTab::DrawSignature,
            library: Vec::new(),
            library_loaded: false,
            selected_entry_id: None,
            sig_name_buf: "İmzam".to_string(),
            office_preset: 0,
            custom_stamp_label: String::new(),
            add_timestamp: true,
            placement: StampPlacement::BottomRight,
            custom_x: 0.62,
            custom_y: 0.78,
            scale: 0.26,
            target_page: 0,
            thumb_cache: HashMap::new(),
            error: None,
        }
    }
}

pub struct BookmarksState {
    pub open: bool,
    pub loaded_rev: Option<u64>,
    pub items: Vec<PdfBookmarkItem>,
    pub new_title: String,
    pub new_page_1based: usize,
    pub new_level: u8,
    pub error: Option<String>,
}

impl Default for BookmarksState {
    fn default() -> Self {
        Self {
            open: false,
            loaded_rev: None,
            items: Vec::new(),
            new_title: String::new(),
            new_page_1based: 1,
            new_level: 0,
            error: None,
        }
    }
}

pub struct FeedbackState {
    pub open: bool,
    pub category: FeedbackCategory,
    pub title: String,
    pub description: String,
    pub include_system_info: bool,
    pub status: Option<(String, bool)>,
}

impl Default for FeedbackState {
    fn default() -> Self {
        Self {
            open: false,
            category: FeedbackCategory::Bug,
            title: String::new(),
            description: String::new(),
            include_system_info: true,
            status: None,
        }
    }
}

fn collect_prioritized_worker_batch(
    first: WorkerReq,
    req_rx: &Receiver<WorkerReq>,
    resp_tx: &Sender<WorkerResp>,
    pending: &mut VecDeque<WorkerReq>,
) -> Vec<WorkerReq> {
    // Kuyrukta birikmiş istekleri topla ve öncelik sırasına koy:
    // 1) RenderPage (en son 3 görünür sayfa)
    // 2) Kontrol/yazma/arama/dönüştürme istekleri + ExtractAllNotes (rev başına 1)
    // 3) RenderThumb (en son 8) ve ExtractPageTextSpans (en son 4) — bayatlar atlanır!
    let mut batch = vec![first];
    while let Some(p) = pending.pop_front() {
        batch.push(p);
    }
    while let Ok(more) = req_rx.try_recv() {
        batch.push(more);
    }

    let mut page_reqs: Vec<WorkerReq> = Vec::new();
    let mut thumb_reqs: Vec<WorkerReq> = Vec::new();
    let mut span_reqs: Vec<WorkerReq> = Vec::new();
    let mut notes_req: Option<WorkerReq> = None;
    let mut control_reqs: Vec<WorkerReq> = Vec::new();
    for req in batch {
        match req {
            WorkerReq::RenderPage { .. } => page_reqs.push(req),
            WorkerReq::RenderThumb { .. } => thumb_reqs.push(req),
            WorkerReq::ExtractPageTextSpans { .. } => span_reqs.push(req),
            WorkerReq::ExtractAllNotes { .. } => notes_req = Some(req),
            other => control_reqs.push(other),
        }
    }

    let mut kept_pages: Vec<WorkerReq> = Vec::new();
    let mut seen_pages: HashSet<(u64, usize)> = HashSet::new();
    for req in page_reqs.into_iter().rev() {
        if let WorkerReq::RenderPage {
            rev,
            page_idx,
            max_px,
            ..
        } = &req
        {
            if kept_pages.len() < 3 && seen_pages.insert((*rev, *page_idx)) {
                kept_pages.push(req);
            } else {
                let _ = resp_tx.send(WorkerResp::PageSkipped {
                    rev: *rev,
                    page_idx: *page_idx,
                    bucket: *max_px,
                });
            }
        }
    }
    kept_pages.reverse();

    let mut kept_thumbs: Vec<WorkerReq> = Vec::new();
    let mut seen_thumbs: HashSet<(u64, usize)> = HashSet::new();
    for req in thumb_reqs.into_iter().rev() {
        if let WorkerReq::RenderThumb { rev, page_idx, .. } = &req {
            if kept_thumbs.len() < 8 && seen_thumbs.insert((*rev, *page_idx)) {
                kept_thumbs.push(req);
            } else {
                let _ = resp_tx.send(WorkerResp::ThumbSkipped {
                    rev: *rev,
                    page_idx: *page_idx,
                });
            }
        }
    }
    kept_thumbs.reverse();

    let mut kept_spans: Vec<WorkerReq> = Vec::new();
    let mut seen_spans: HashSet<(u64, usize)> = HashSet::new();
    for req in span_reqs.into_iter().rev() {
        if let WorkerReq::ExtractPageTextSpans { rev, page_idx, .. } = &req {
            if kept_spans.len() < 4 && seen_spans.insert((*rev, *page_idx)) {
                kept_spans.push(req);
            } else {
                let _ = resp_tx.send(WorkerResp::TextSpansSkipped {
                    rev: *rev,
                    page_idx: *page_idx,
                });
            }
        }
    }
    kept_spans.reverse();

    let mut ordered: Vec<WorkerReq> = Vec::with_capacity(
        kept_pages.len() + control_reqs.len() + kept_thumbs.len() + kept_spans.len() + 1,
    );
    ordered.extend(kept_pages);
    ordered.extend(control_reqs);
    if let Some(nr) = notes_req {
        ordered.push(nr);
    }
    ordered.extend(kept_thumbs);
    ordered.extend(kept_spans);
    ordered
}

fn execute_worker_req<'a>(
    req: WorkerReq,
    active_render: Option<(u64, &'a LoadedHayroPdf, &PdfRenderCache<'a>)>,
    render_eng: &mut RenderEngine,
    cached_lopdf: &mut Option<(u64, lopdf::Document)>,
) -> WorkerResp {
    match req {
        WorkerReq::OpenFile {
            gen_id,
            path,
            mut password,
        } => {
            let out_resp = if !path.is_file() {
                WorkerResp::Opened {
                    gen_id,
                    path: path.clone(),
                    result: Err(format!("Dosya bulunamadı: {}", path.display())),
                }
            } else {
                match std::fs::read(&path) {
                    Err(e) => WorkerResp::Opened {
                        gen_id,
                        path,
                        result: Err(format!("Dosya okunamadı: {}", e)),
                    },
                    Ok(raw) => match parse_pdf_metadata_with_password_and_info(
                        raw,
                        password.as_deref(),
                    ) {
                        Ok(loaded) => {
                            *cached_lopdf = None;
                            WorkerResp::Opened {
                                gen_id,
                                path,
                                result: Ok(loaded),
                            }
                        }
                        Err(PdfOpenError::PasswordRequired) => WorkerResp::PasswordRequired {
                            gen_id,
                            path,
                            wrong_password: false,
                        },
                        Err(PdfOpenError::WrongPassword) => WorkerResp::PasswordRequired {
                            gen_id,
                            path,
                            wrong_password: true,
                        },
                        Err(PdfOpenError::Other(msg)) => WorkerResp::Opened {
                            gen_id,
                            path,
                            result: Err(msg),
                        },
                    },
                }
            };
            if let Some(ref mut pw) = password {
                zeroize_string(pw);
            }
            out_resp
        }
        WorkerReq::EncryptPdf {
            bytes,
            config,
            target,
        } => {
            let alg_label = config.algorithm.label_tr().to_string();
            let res = encrypt_pdf_bytes(bytes.as_slice(), &config).and_then(|out| {
                let info = inspect_pdf_encryption_from_slice(&out);
                write_bytes_atomic(&target, &out)?;
                Ok(if info.is_encrypted { Some(info) } else { None })
            });
            WorkerResp::EncryptedSaved {
                target,
                alg_label,
                result: res,
            }
        }
        WorkerReq::ExtractPageTextSpans {
            rev,
            bytes,
            page_idx,
        } => {
            if cached_lopdf.as_ref().map(|(r, _)| *r) != Some(rev) {
                *cached_lopdf = load_lopdf_from_slice(bytes.as_slice())
                    .ok()
                    .map(|d| (rev, d));
            }
            let spans = cached_lopdf
                .as_ref()
                .and_then(|(_, d)| extract_page_text_spans_from_doc(d, page_idx).ok())
                .unwrap_or_default();
            WorkerResp::PageTextSpansExtracted {
                rev,
                page_idx,
                spans,
            }
        }
        WorkerReq::ExtractAllNotes { rev, bytes } => {
            if cached_lopdf.as_ref().map(|(r, _)| *r) != Some(rev) {
                *cached_lopdf = load_lopdf_from_slice(bytes.as_slice())
                    .ok()
                    .map(|d| (rev, d));
            }
            let notes = cached_lopdf
                .as_ref()
                .map(|(_, d)| extract_all_page_notes_from_doc(d))
                .unwrap_or_default();
            WorkerResp::AllNotesExtracted { rev, notes }
        }
        WorkerReq::MergeFiles {
            gen_id,
            base_bytes,
            paths,
            insert_after,
        } => {
            let first_path = paths.first().cloned();
            let mut temp = PdfWorkspace::default();
            let res = (|| -> Result<(Vec<u8>, usize), String> {
                if let Some(b) = base_bytes {
                    let (arc, sizes) = parse_pdf_metadata_only((*b).clone())?;
                    temp.set_loaded_document(arc, sizes, None);
                }
                let added = temp.merge_pdf_files(&paths, insert_after)?;
                let out = temp
                    .bytes
                    .map(|a| (*a).clone())
                    .ok_or_else(|| "Birleştirme çıktısı oluşturulamadı.".to_string())?;
                Ok((out, added))
            })();
            match res {
                Ok((out, added)) => WorkerResp::Merged {
                    gen_id,
                    added_hint: added,
                    first_path,
                    result: Ok(out),
                },
                Err(e) => WorkerResp::Merged {
                    gen_id,
                    added_hint: 0,
                    first_path,
                    result: Err(e),
                },
            }
        }
        WorkerReq::RenderPage {
            rev,
            bytes,
            page_idx,
            max_px,
        } => {
            let res = if let Some((srev, hpdf, cache)) = active_render {
                if srev == rev {
                    render_hayro_page_with_cache(hpdf, cache, page_idx, max_px)
                } else {
                    render_eng.render_rgba(rev, bytes, page_idx, max_px)
                }
            } else {
                render_eng.render_rgba(rev, bytes, page_idx, max_px)
            };
            WorkerResp::PageRendered {
                rev,
                page_idx,
                bucket: max_px,
                result: res,
            }
        }
        WorkerReq::RenderThumb {
            rev,
            bytes,
            page_idx,
        } => {
            let res = if let Some((srev, hpdf, cache)) = active_render {
                if srev == rev {
                    render_hayro_page_with_cache(hpdf, cache, page_idx, 180)
                } else {
                    render_eng.render_rgba(rev, bytes, page_idx, 180)
                }
            } else {
                render_eng.render_rgba(rev, bytes, page_idx, 180)
            };
            WorkerResp::ThumbRendered {
                rev,
                page_idx,
                result: res,
            }
        }
                    WorkerReq::Search {
                        rev,
                        bytes,
                        page_count,
                        query,
                        turkish_exact,
                        whole_word,
                    } => {
                        let results = search_text_in_bytes_with_options(
                            bytes.as_slice(),
                            page_count,
                            &query,
                            SearchOptions {
                                turkish_exact,
                                whole_word,
                            },
                        );
                        WorkerResp::SearchDone {
                            rev,
                            query,
                            turkish_exact,
                            whole_word,
                            results,
                        }
                    }
                    WorkerReq::Compress { rev, bytes, preset } => {
                        let res = compress_pdf_bytes(bytes.as_slice(), preset);
                        WorkerResp::CompressDone { rev, result: res }
                    }
                    WorkerReq::Ocr { rev, bytes, pages } => {
                        let res = run_windows_ocr_on_bytes(bytes, &pages);
                        WorkerResp::OcrDone { rev, result: res }
                    }
                    WorkerReq::Convert {
                        kind,
                        open_bytes,
                        page_count,
                        sources,
                        target,
                    } => {
                        let res = match kind {
                            ConversionKind::ImagesToPdf => export_images_to_pdf(&sources, &target),
                            other => {
                                let loaded: Result<(Arc<Vec<u8>>, usize), String> =
                                    if let Some(b) = open_bytes {
                                        Ok((b, page_count))
                                    } else if let Some(src) = sources.first() {
                                        std::fs::read(src)
                                            .map_err(|e| format!("PDF okunamadı: {}", e))
                                            .and_then(parse_pdf_metadata_only)
                                            .map(|(arc, sz)| (arc, sz.len()))
                                    } else {
                                        Err("Kaynak PDF seçilmedi.".to_string())
                                    };
                                loaded.and_then(|(b, pc)| match other {
                                    ConversionKind::PdfToDocx => {
                                        export_pdf_bytes_to_docx(b.as_slice(), pc, &target)
                                    }
                                    ConversionKind::PdfToTxt => {
                                        export_pdf_bytes_to_txt(b.as_slice(), pc, &target)
                                    }
                                    ConversionKind::PdfToPngZip => {
                                        export_pdf_bytes_to_images_zip(b, pc, &target, false)
                                    }
                                    ConversionKind::PdfToJpegZip => {
                                        export_pdf_bytes_to_images_zip(b, pc, &target, true)
                                    }
                                    ConversionKind::ImagesToPdf => unreachable!(),
                                })
                            }
                        };
                        WorkerResp::ConvertDone {
                            target,
                            result: res,
                        }
                    }
                    WorkerReq::InspectPageImages {
                        rev,
                        bytes,
                        page_idx,
                    } => {
                        let res = inspect_page_images_from_slice(bytes.as_slice(), page_idx);
                        WorkerResp::PageImagesInspected {
                            rev,
                            page_idx,
                            result: res,
                        }
                    }
                    WorkerReq::ExtractImagePreview {
                        rev,
                        bytes,
                        page_idx,
                        img_index,
                        norm_rect,
                    } => {
                        let res = extract_image_preview_rgba(
                            render_eng,
                            rev,
                            bytes,
                            page_idx,
                            norm_rect,
                            1400,
                        );
                        WorkerResp::ImagePreviewExtracted {
                            rev,
                            page_idx,
                            img_index,
                            result: res,
                        }
                    }
                    WorkerReq::EditImageOp {
                        rev,
                        bytes,
                        page_idx,
                        action,
                    } => {
                        let (label, res) = match action {
                            ImageEditAction::Remove { info } => (
                                "Görsel sayfadan kalıcı olarak kaldırıldı (Geri al ile döndürülebilir).".to_string(),
                                remove_page_image_from_slice(bytes.as_slice(), page_idx, &info),
                            ),
                            ImageEditAction::Transform {
                                info,
                                new_rect,
                                rot_cw,
                                flip_h,
                                flip_v,
                            } => (
                                "Görsel değişiklikleri kalite kayıpsız uygulandı.".to_string(),
                                transform_page_image_from_slice(
                                    bytes.as_slice(),
                                    page_idx,
                                    &info,
                                    new_rect,
                                    rot_cw,
                                    flip_h,
                                    flip_v,
                                ),
                            ),
                            ImageEditAction::Replace {
                                info,
                                new_rect,
                                img_bytes,
                                rot_cw,
                                flip_h,
                                flip_v,
                            } => (
                                "Görsel yenisiyle değiştirildi.".to_string(),
                                replace_page_image_from_slice(
                                    bytes.as_slice(),
                                    page_idx,
                                    info.as_ref(),
                                    new_rect,
                                    &img_bytes,
                                    rot_cw,
                                    flip_h,
                                    flip_v,
                                ),
                            ),
                        };
                        WorkerResp::ImageOpDone {
                            rev,
                            label,
                            result: res,
                        }
                    }
                    WorkerReq::ExportImagePng {
                        rev,
                        bytes,
                        page_idx,
                        norm_rect,
                        rot_cw,
                        flip_h,
                        flip_v,
                        replacement_bytes,
                        target,
                    } => {
                        let res = (|| -> Result<(), String> {
                            let png_data = if let Some(rep) = replacement_bytes {
                                apply_image_transforms_bytes(&rep, rot_cw, flip_h, flip_v)?
                            } else {
                                let (w, h, rgba) = extract_image_preview_rgba(
                                    render_eng,
                                    rev,
                                    bytes,
                                    page_idx,
                                    norm_rect,
                                    2400,
                                )?;
                                let base_png = encode_rgba_to_png(w, h, &rgba)?;
                                apply_image_transforms_bytes(&base_png, rot_cw, flip_h, flip_v)?
                            };
                            std::fs::write(&target, png_data)
                                .map_err(|e| format!("PNG kaydedilemedi: {}", e))
                        })();
                        WorkerResp::ConvertDone {
                            target,
                            result: res,
                        }
                    }
                    WorkerReq::LoadOutlines { rev, bytes } => {
                        let items = extract_outlines_from_slice(bytes.as_slice());
                        WorkerResp::OutlinesLoaded { rev, items }
                    }
                    WorkerReq::ReadMetadata { rev, bytes } => {
                        let res = inspect_pdf_metadata_from_slice(bytes.as_slice()).map(|info| {
                            let (pw, ph) = read_metadata_from_slice(bytes.as_slice())
                                .map(|m| (m.page_w_mm, m.page_h_mm))
                                .unwrap_or((210.0, 297.0));
                            (info, pw, ph)
                        });
                        WorkerResp::MetadataLoaded { rev, result: res }
                    }
                    WorkerReq::UpdateMetadata {
                        rev,
                        bytes,
                        title,
                        author,
                        subject,
                        keywords,
                        scrub_all,
                    } => {
                        let res = update_or_scrub_pdf_metadata_in_slice(
                            bytes.as_slice(),
                            &title,
                            &author,
                            &subject,
                            &keywords,
                            scrub_all,
                        );
                        let label = if scrub_all {
                            "Tüm gizli meta veriler ve XMP izleri belgeden kalıcı olarak temizlendi."
                                .to_string()
                        } else {
                            "Belge üst verileri güncellendi.".to_string()
                        };
                        WorkerResp::ImageOpDone {
                            rev,
                            label,
                            result: res,
                        }
                    }
                    WorkerReq::ExtractPageText {
                        rev,
                        bytes,
                        page_idx,
                    } => {
                        let res = extract_single_page_text_from_slice(bytes.as_slice(), page_idx);
                        WorkerResp::PageTextExtracted {
                            rev,
                            page_idx,
                            result: res,
                        }
                    }
                    WorkerReq::ApplyWatermarkHeader {
                        rev,
                        bytes,
                        config,
                        save_as,
                    } => {
                        let res = apply_watermark_and_headers_to_slice(bytes.as_slice(), &config);
                        if let Some(target) = save_as {
                            let write_res = res.and_then(|(out, _)| write_bytes_atomic(&target, &out));
                            WorkerResp::ConvertDone {
                                target,
                                result: write_res,
                            }
                        } else {
                            let (label, out_res) = match res {
                                Ok((out, cnt)) => (
                                    format!("{} sayfaya filigran / üst-alt bilgi uygulandı.", cnt),
                                    Ok(out),
                                ),
                                Err(e) => (String::new(), Err(e)),
                            };
                            WorkerResp::ImageOpDone {
                                rev,
                                label,
                                result: out_res,
                            }
                        }
                    }
                    WorkerReq::ApplyPageOrBates {
                        rev,
                        bytes,
                        config,
                        save_as,
                    } => {
                        let res = apply_page_or_bates_numbering_to_slice(bytes.as_slice(), &config);
                        if let Some(target) = save_as {
                            let write_res = res.and_then(|(out, _)| write_bytes_atomic(&target, &out));
                            WorkerResp::ConvertDone {
                                target,
                                result: write_res,
                            }
                        } else {
                            let (label, out_res) = match res {
                                Ok((out, cnt)) => (
                                    format!("{} sayfaya sayfa / Bates numarası uygulandı.", cnt),
                                    Ok(out),
                                ),
                                Err(e) => (String::new(), Err(e)),
                            };
                            WorkerResp::ImageOpDone {
                                rev,
                                label,
                                result: out_res,
                            }
                        }
                    }
                    WorkerReq::ExtractEmbeddedImages { bytes, out_dir } => {
                        let res = extract_embedded_images_from_slice(bytes.as_slice(), &out_dir);
                        WorkerResp::EmbeddedImagesExtracted {
                            out_dir,
                            result: res,
                        }
                    }
                    WorkerReq::SplitTwoPdfs {
                        bytes,
                        split_from_page,
                        out_part1,
                        out_part2,
                    } => {
                        let res = split_pdf_at_page_to_files(
                            bytes.as_slice(),
                            split_from_page,
                            &out_part1,
                            &out_part2,
                        );
                        WorkerResp::SplitTwoDone {
                            out1: out_part1,
                            out2: out_part2,
                            result: res,
                        }
                    }
                    WorkerReq::ExtractPages {
                        bytes,
                        pages,
                        copy_bookmarks,
                        target,
                    } => {
                        let page_count = pages.len();
                        let res = extract_pages_from_slice_with_options(
                            bytes.as_slice(),
                            &pages,
                            copy_bookmarks,
                        )
                        .and_then(|out| write_bytes_atomic(&target, &out));
                        WorkerResp::ExtractDone {
                            target,
                            page_count,
                            result: res,
                        }
                    }
                    WorkerReq::ComparePdfs {
                        req_id,
                        path_a,
                        path_b,
                    } => {
                        let res = (|| -> Result<(PdfDiffReport, Arc<Vec<u8>>, Arc<Vec<u8>>), String> {
                            let raw_a = std::fs::read(&path_a)
                                .map_err(|e| format!("PDF A okunamadı: {}", e))?;
                            let raw_b = std::fs::read(&path_b)
                                .map_err(|e| format!("PDF B okunamadı: {}", e))?;
                            let report = compare_pdf_bytes(path_a, &raw_a, path_b, &raw_b)?;
                            Ok((report, Arc::new(raw_a), Arc::new(raw_b)))
                        })();
                        WorkerResp::CompareDone {
                            req_id,
                            result: res,
                        }
                    }
                    WorkerReq::RenderComparePage {
                        req_id,
                        bytes_a,
                        bytes_b,
                        page_idx,
                    } => {
                        let img_a = bytes_a.and_then(|ba| {
                            let mut eng = RenderEngine::default();
                            eng.render_rgba(1, ba, page_idx, 560).ok()
                        });
                        let img_b = bytes_b.and_then(|bb| {
                            let mut eng = RenderEngine::default();
                            eng.render_rgba(2, bb, page_idx, 560).ok()
                        });
                        WorkerResp::ComparePageRendered {
                            req_id,
                            page_idx,
                            img_a,
                            img_b,
                        }
                    }
                    WorkerReq::ExtractFormFields { rev, bytes } => {
                        let res = extract_form_fields_from_slice(bytes.as_slice());
                        WorkerResp::FormFieldsLoaded { rev, result: res }
                    }
                    WorkerReq::SaveFilledForm {
                        bytes,
                        fields,
                        flatten,
                        target,
                    } => {
                        let res = fill_form_in_slice(bytes.as_slice(), &fields, flatten)
                            .and_then(|out| write_bytes_atomic(&target, &out));
                        WorkerResp::FormSaved {
                            target,
                            flatten,
                            result: res,
                        }
                    }
                }
}

fn spawn_pdf_worker(ctx: egui::Context) -> (Sender<WorkerReq>, Receiver<WorkerResp>) {
    let (req_tx, req_rx) = mpsc::channel::<WorkerReq>();
    let (resp_tx, resp_rx) = mpsc::channel::<WorkerResp>();

    let builder = std::thread::Builder::new()
        .name("anvilpress-pdf-worker".into())
        .stack_size(8 * 1024 * 1024); // 8 MB yığın: karmaşık PDF'lerde stack overflow'u önler!

    let _ = builder.spawn(move || {
        let mut render_eng = RenderEngine::default();
        // Revizyon başına tek ayrıştırılmış `lopdf::Document` önbelleği (P0-2 & P1-perf):
        // ExtractPageTextSpans ve ExtractAllNotes her sayfada PDF'yi sıfırdan ayrıştırmaz!
        let mut cached_lopdf: Option<(u64, lopdf::Document)> = None;
        let mut pending: VecDeque<WorkerReq> = VecDeque::new();

        loop {
            let first = if let Some(p) = pending.pop_front() {
                p
            } else {
                match req_rx.recv() {
                    Ok(r) => r,
                    Err(_) => return,
                }
            };
            let mut ordered =
                collect_prioritized_worker_batch(first, &req_rx, &resp_tx, &mut pending);

            // Revizyon başına tek `HayroPdf` + sıcak `RenderCache` oturumu (P1-perf):
            // Aynı revizyondaki tüm RenderPage & RenderThumb çağrıları yazı tipi/XObject
            // önbelleğini yeniden kullanır; yeni belge/revizyon geldiğinde oturum bırakılır.
            let session_seed = ordered.iter().find_map(|r| match r {
                WorkerReq::RenderPage { rev, bytes, .. }
                | WorkerReq::RenderThumb { rev, bytes, .. } => Some((*rev, Arc::clone(bytes))),
                _ => None,
            });
            if let Some((session_rev, seed_bytes)) = session_seed {
                if let Ok(hpdf) = load_hayro_pdf(seed_bytes) {
                    let cache = new_render_cache();
                    let mut batch_to_run = ordered;
                    'session: loop {
                        let mut iter = batch_to_run.into_iter();
                        while let Some(req) = iter.next() {
                            let breaks_session = match &req {
                                WorkerReq::OpenFile { .. } => true,
                                WorkerReq::RenderPage { rev, .. }
                                | WorkerReq::RenderThumb { rev, .. } => *rev != session_rev,
                                _ => false,
                            };
                            if breaks_session {
                                let mut rest: VecDeque<WorkerReq> = VecDeque::new();
                                rest.push_back(req);
                                rest.extend(iter);
                                while let Some(p) = pending.pop_front() {
                                    rest.push_back(p);
                                }
                                pending = rest;
                                break 'session;
                            }
                            let resp = execute_worker_req(
                                req,
                                Some((session_rev, &hpdf, &cache)),
                                &mut render_eng,
                                &mut cached_lopdf,
                            );
                            if resp_tx.send(resp).is_err() {
                                return;
                            }
                            ctx.request_repaint();
                        }
                        let next_first = if let Some(p) = pending.pop_front() {
                            p
                        } else {
                            match req_rx.recv() {
                                Ok(r) => r,
                                Err(_) => return,
                            }
                        };
                        batch_to_run = collect_prioritized_worker_batch(
                            next_first,
                            &req_rx,
                            &resp_tx,
                            &mut pending,
                        );
                    }
                    continue;
                }
            }

            for req in ordered.drain(..) {
                let resp = execute_worker_req(req, None, &mut render_eng, &mut cached_lopdf);
                if resp_tx.send(resp).is_err() {
                    return;
                }
                ctx.request_repaint();
            }
        }
    });

    (req_tx, resp_rx)
}

pub struct AnvilPressApp {
    pub settings: PressSettings,
    pub ws: PdfWorkspace,
    pub current_page: usize,
    pub zoom_fit: bool,
    pub zoom_fit_width: bool,
    pub zoom_scale: f32,
    pub last_effective_scale: f32,
    pub view_layout: ViewLayout,
    pub reading_tint: ReadingTint,
    pub left_tab: LeftTab,
    pub page_jump_buf: String,
    pub page_jump_synced_page: usize,
    pub focus_page_jump: bool,
    pub outlines: Vec<OutlineItem>,
    pub outlines_loaded_rev: Option<u64>,
    pub outlines_loading: bool,

    pub tool_mode: ToolMode,
    pub highlight_color: [f32; 3],
    pub draw_color: [f32; 3],
    pub draw_width: f32,
    pub draw_shape_kind: ShapeKind,
    pub live_pen_page: Option<usize>,
    pub live_pen_points: Vec<[f32; 2]>,

    pub drag_page_idx: Option<usize>,
    pub drag_start_norm: Option<[f32; 2]>,
    pub drag_cur_norm: Option<[f32; 2]>,
    pub pending_scroll_to_page: Option<usize>,
    scroll_settle_frames: u8,
    last_canvas_scroll_y: f32,
    user_scroll_grace_frames: u8,

    pub pending_image_bytes: Option<Vec<u8>>,
    pub pending_image_is_signature: bool,
    pub pending_image_rect: [f32; 4],
    pub pending_image_tex: Option<TextureHandle>,
    pub pending_image_rot_cw: i32,
    pub pending_image_flip_h: bool,
    pub pending_image_flip_v: bool,
    pub pending_image_lock_aspect: bool,
    pub pending_image_aspect: f32,

    pub page_images_cache: HashMap<(u64, usize), Vec<PageImageInfo>>,
    pub in_flight_img_inspect: HashSet<(u64, usize)>,
    pub selected_image: Option<SelectedPageImage>,

    pub signature_modal_open: bool,
    pub sig_strokes: Vec<Vec<[f32; 2]>>,
    pub sig_color: [u8; 3],
    pub sig_width: f32,

    pub convert_modal_open: bool,
    pub convert_kind: ConversionKind,
    pub print_state: PrintState,
    pub settings_modal_open: bool,
    pub command_modal: Option<CommandModal>,
    pub modal_error: Option<String>,
    pub viewing_note: Option<String>,
    pub pending_drop_prompt: Option<Vec<PathBuf>>,
    pub confirm_close_open: bool,
    pub allow_close_confirmed: bool,
    pub pending_dirty_action: Option<PendingDirtyAction>,
    pub compare_state: PdfCompareState,
    pub form_fill_state: FormFillState,
    pub redaction_state: RedactionState,
    pub password_prompt: PasswordPromptState,
    pub security_modal: SecurityModalState,
    pub stamp_studio: StampStudioState,
    pub bookmarks_state: BookmarksState,
    pub feedback_state: FeedbackState,
    pub default_app_status: Option<(String, bool)>,

    // v1.11.0: Sayfa Izgara Düzenleyicisi (Grid Organizer + Çoklu Seçim)
    pub grid_selected_pages: BTreeSet<usize>,
    pub grid_anchor_page: Option<usize>,
    pub grid_dragging_page: Option<usize>,
    pub grid_thumb_scale: f32,

    // v1.11.0: Etkileşimli Tuval Metin Seçimi & Mini Eylem Kapsülü
    pub page_text_spans_cache: HashMap<(u64, usize), Vec<PageTextSpan>>,
    pub in_flight_text_spans: HashSet<(u64, usize)>,
    pub text_sel_page: Option<usize>,
    pub text_sel_drag_start: Option<[f32; 2]>,
    pub text_sel_drag_cur: Option<[f32; 2]>,
    pub text_sel_result: SelectedTextResult,

    pub search_open: bool,
    pub search_query: String,
    pub search_hits: Vec<SearchHit>,
    pub search_total_occurrences: usize,
    pub search_matching_lines: usize,
    pub search_turkish_exact: bool,
    pub search_whole_word: bool,
    pub search_idx: usize,
    pub search_pending_since: Option<Instant>,
    pub search_busy: bool,

    pub status_msg: Option<(String, bool)>,
    pub last_extracted_pdf: Option<PathBuf>,
    pub busy_label: Option<String>,
    pub ram_mb: f64,
    last_ram_poll: Instant,
    applied_theme: Option<ThemeMode>,

    pub update_tx: Sender<UpdateEvent>,
    update_rx: Receiver<UpdateEvent>,
    pub available_update: Option<ReleaseInfo>,

    worker_tx: Sender<WorkerReq>,
    worker_rx: Receiver<WorkerResp>,
    io_generation: u64,
    notes_requested_rev: Option<u64>,
    in_flight_pages: HashSet<(u64, usize, u32)>,
    in_flight_thumbs: HashSet<(u64, usize)>,
    failed_pages: HashSet<(u64, usize)>,

    app_icon_tex: Option<TextureHandle>,
    app_icon_small_tex: Option<TextureHandle>,
    last_icon_ppp: f32,
    page_textures: HashMap<(u64, usize, u32), TextureHandle>,
    page_tex_lru: VecDeque<(u64, usize, u32)>,
    thumb_textures: HashMap<(u64, usize), TextureHandle>,
    thumb_tex_lru: VecDeque<(u64, usize)>,

    /// Test telemetrisi
    #[allow(dead_code)]
    pub last_top_bar_bounds: (f32, f32),
    #[allow(dead_code)]
    pub last_banner_rect: Option<Rect>,
    #[allow(dead_code)]
    pub last_canvas_rect: Option<Rect>,
}

impl AnvilPressApp {
    pub fn new(ctx: &egui::Context, startup_file: Option<PathBuf>) -> Self {
        crate::fonts::init_system_fonts(ctx);
        let settings = PressSettings::load();
        apply_press_theme(ctx, settings.theme);

        let (update_tx, update_rx) = mpsc::channel();
        let (worker_tx, worker_rx) = spawn_pdf_worker(ctx.clone());

        let mut app = Self {
            settings,
            ws: PdfWorkspace::default(),
            current_page: 0,
            zoom_fit: true,
            zoom_fit_width: false,
            zoom_scale: 1.0,
            last_effective_scale: 1.0,
            view_layout: ViewLayout::SingleContinuous,
            reading_tint: ReadingTint::Normal,
            left_tab: LeftTab::Pages,
            page_jump_buf: "1".to_string(),
            page_jump_synced_page: 0,
            focus_page_jump: false,
            outlines: Vec::new(),
            outlines_loaded_rev: None,
            outlines_loading: false,
            tool_mode: ToolMode::Browse,
            highlight_color: [1.0, 0.92, 0.25],
            draw_color: [0.88, 0.16, 0.18],
            draw_width: 2.5,
            draw_shape_kind: ShapeKind::Rect,
            live_pen_page: None,
            live_pen_points: Vec::new(),
            drag_page_idx: None,
            drag_start_norm: None,
            drag_cur_norm: None,
            pending_scroll_to_page: None,
            scroll_settle_frames: 0,
            last_canvas_scroll_y: 0.0,
            user_scroll_grace_frames: 0,
            pending_image_bytes: None,
            pending_image_is_signature: false,
            pending_image_rect: [0.25, 0.25, 0.75, 0.55],
            pending_image_tex: None,
            pending_image_rot_cw: 0,
            pending_image_flip_h: false,
            pending_image_flip_v: false,
            pending_image_lock_aspect: true,
            pending_image_aspect: 1.5,
            page_images_cache: HashMap::new(),
            in_flight_img_inspect: HashSet::new(),
            selected_image: None,
            signature_modal_open: false,
            sig_strokes: Vec::new(),
            sig_color: [15, 23, 42],
            sig_width: 2.8,
            convert_modal_open: false,
            convert_kind: ConversionKind::PdfToDocx,
            print_state: PrintState::default(),
            settings_modal_open: false,
            command_modal: None,
            modal_error: None,
            viewing_note: None,
            pending_drop_prompt: None,
            confirm_close_open: false,
            allow_close_confirmed: false,
            pending_dirty_action: None,
            compare_state: PdfCompareState::default(),
            form_fill_state: FormFillState::default(),
            redaction_state: RedactionState::default(),
            password_prompt: PasswordPromptState::default(),
            security_modal: SecurityModalState::default(),
            stamp_studio: StampStudioState::default(),
            bookmarks_state: BookmarksState::default(),
            feedback_state: FeedbackState::default(),
            default_app_status: None,
            grid_selected_pages: BTreeSet::new(),
            grid_anchor_page: None,
            grid_dragging_page: None,
            grid_thumb_scale: 1.0,
            page_text_spans_cache: HashMap::new(),
            in_flight_text_spans: HashSet::new(),
            text_sel_page: None,
            text_sel_drag_start: None,
            text_sel_drag_cur: None,
            text_sel_result: SelectedTextResult::default(),
            search_open: false,
            search_query: String::new(),
            search_hits: Vec::new(),
            search_total_occurrences: 0,
            search_matching_lines: 0,
            search_turkish_exact: true,
            search_whole_word: false,
            search_idx: 0,
            search_pending_since: None,
            search_busy: false,
            status_msg: None,
            last_extracted_pdf: None,
            busy_label: None,
            ram_mb: read_rss_mb(),
            last_ram_poll: Instant::now(),
            applied_theme: None,
            update_tx,
            update_rx,
            available_update: None,
            worker_tx,
            worker_rx,
            io_generation: 0,
            notes_requested_rev: None,
            in_flight_pages: HashSet::new(),
            in_flight_thumbs: HashSet::new(),
            failed_pages: HashSet::new(),
            app_icon_tex: None,
            app_icon_small_tex: None,
            last_icon_ppp: 0.0,
            page_textures: HashMap::new(),
            page_tex_lru: VecDeque::new(),
            thumb_textures: HashMap::new(),
            thumb_tex_lru: VecDeque::new(),
            last_top_bar_bounds: (0.0, 1360.0),
            last_banner_rect: None,
            last_canvas_rect: None,
        };

        if let Some(p) = startup_file {
            if p.is_file() {
                app.request_open_pdf_async(p);
            }
        }
        if !cfg!(test) && app.settings.auto_check_updates {
            app.trigger_update_check(ctx);
        }
        app
    }

    pub fn palette(&self) -> PressPalette {
        PressPalette::for_mode(self.settings.theme)
    }

    pub fn set_theme(&mut self, ctx: &egui::Context, mode: ThemeMode) {
        self.settings.theme = mode;
        self.settings.save();
        apply_press_theme(ctx, mode);
        self.applied_theme = Some(mode);
    }

    pub fn trigger_update_check(&mut self, ctx: &egui::Context) {
        updater::check_for_updates_async(self.update_tx.clone(), ctx.clone());
    }

    pub fn invalidate_textures(&mut self) {
        self.page_textures.clear();
        self.page_tex_lru.clear();
        self.thumb_textures.clear();
        self.thumb_tex_lru.clear();
        self.in_flight_pages.clear();
        self.in_flight_thumbs.clear();
        self.failed_pages.clear();
        self.page_images_cache.clear();
        self.in_flight_img_inspect.clear();
        self.selected_image = None;
        self.outlines.clear();
        self.outlines_loaded_rev = None;
        self.outlines_loading = false;
        self.form_fill_state.loaded_rev = None;
        self.form_fill_state.loading = false;
        self.bookmarks_state.loaded_rev = None;
        self.notes_requested_rev = None;
        self.page_text_spans_cache.clear();
        self.in_flight_text_spans.clear();
        self.clear_text_selection();
        let total = self.ws.page_count();
        self.grid_selected_pages.retain(|&p| p < total);
        if self.grid_anchor_page.map(|a| a >= total).unwrap_or(false) {
            self.grid_anchor_page = None;
        }
        self.grid_dragging_page = None;
        if self.current_page >= total {
            self.current_page = total.saturating_sub(1);
        }
        self.ws.selected_page = self.current_page;
        self.page_jump_buf = (self.current_page + 1).to_string();
        self.page_jump_synced_page = self.current_page;
    }

    pub fn clear_text_selection(&mut self) {
        self.text_sel_page = None;
        self.text_sel_drag_start = None;
        self.text_sel_drag_cur = None;
        self.text_sel_result = SelectedTextResult::default();
    }

    fn ensure_all_page_notes_requested(&mut self) {
        let rev = self.ws.revision;
        if self.ws.has_notes_cache_for_current_rev() || self.notes_requested_rev == Some(rev) {
            return;
        }
        if let Some(ref bytes) = self.ws.bytes {
            self.notes_requested_rev = Some(rev);
            let _ = self.worker_tx.send(WorkerReq::ExtractAllNotes {
                rev,
                bytes: Arc::clone(bytes),
            });
        }
    }

    fn ensure_page_text_spans(&mut self, page_idx: usize) {
        let rev = self.ws.revision;
        let key = (rev, page_idx);
        if self.page_text_spans_cache.contains_key(&key)
            || self.in_flight_text_spans.contains(&key)
        {
            return;
        }
        if let Some(ref bytes) = self.ws.bytes {
            self.in_flight_text_spans.insert(key);
            let _ = self.worker_tx.send(WorkerReq::ExtractPageTextSpans {
                rev,
                bytes: Arc::clone(bytes),
                page_idx,
            });
        }
    }

    /// Izgara görünümünde tekli, `Ctrl` (çoklu) veya `Shift` (aralık) tıklamasıyla sayfa seçimini günceller.
    pub fn grid_select_click(&mut self, page_idx: usize, ctrl: bool, shift: bool) {
        let total = self.ws.page_count();
        if page_idx >= total {
            return;
        }
        if shift {
            let anchor = self.grid_anchor_page.unwrap_or(self.current_page).min(total - 1);
            let lo = anchor.min(page_idx);
            let hi = anchor.max(page_idx);
            if !ctrl {
                self.grid_selected_pages.clear();
            }
            for p in lo..=hi {
                self.grid_selected_pages.insert(p);
            }
        } else if ctrl {
            if !self.grid_selected_pages.remove(&page_idx) {
                self.grid_selected_pages.insert(page_idx);
            }
            self.grid_anchor_page = Some(page_idx);
        } else {
            self.grid_selected_pages.clear();
            self.grid_selected_pages.insert(page_idx);
            self.grid_anchor_page = Some(page_idx);
        }
        self.current_page = page_idx;
        self.ws.selected_page = page_idx;
        self.page_jump_buf = (page_idx + 1).to_string();
        self.page_jump_synced_page = page_idx;
    }

    /// Izgarada seçili sayfaları sıkıştırılmış aralık metnine (`1-3, 5`) dönüştürür.
    pub fn grid_selected_range_string(&self) -> String {
        if self.grid_selected_pages.is_empty() {
            return format!("{}", self.current_page + 1);
        }
        let sorted: Vec<usize> = self.grid_selected_pages.iter().copied().collect();
        let mut parts: Vec<String> = Vec::new();
        let mut start = sorted[0];
        let mut prev = sorted[0];
        for &p in &sorted[1..] {
            if p == prev + 1 {
                prev = p;
            } else {
                if start == prev {
                    parts.push(format!("{}", start + 1));
                } else {
                    parts.push(format!("{}-{}", start + 1, prev + 1));
                }
                start = p;
                prev = p;
            }
        }
        if start == prev {
            parts.push(format!("{}", start + 1));
        } else {
            parts.push(format!("{}-{}", start + 1, prev + 1));
        }
        parts.join(", ")
    }

    /// Izgarada seçili sayfaları toplu döndürür.
    pub fn grid_bulk_rotate(&mut self, angle_deg: i32) -> Result<usize, String> {
        let total = self.ws.page_count();
        if total == 0 {
            return Err("Açık bir PDF belgesi yok.".to_string());
        }
        let targets: Vec<usize> = if self.grid_selected_pages.is_empty() {
            vec![self.current_page.min(total - 1)]
        } else {
            self.grid_selected_pages
                .iter()
                .copied()
                .filter(|&p| p < total)
                .collect()
        };
        if targets.is_empty() {
            return Err("Döndürülecek geçerli sayfa seçin.".to_string());
        }
        let count = targets.len();
        self.ws.selected_page = self.current_page.min(total - 1);
        self.ws.rotate_pages(&targets, angle_deg)?;
        self.clear_pending_redaction_state();
        self.invalidate_textures();
        self.status_msg = Some((
            format!("{} sayfa {}° döndürüldü.", count, angle_deg),
            false,
        ));
        Ok(count)
    }

    /// Izgarada seçili sayfaları toplu siler (en az 1 sayfa kalmasını güvenceye alır).
    pub fn grid_bulk_delete(&mut self) -> Result<usize, String> {
        let total = self.ws.page_count();
        if total == 0 {
            return Err("Açık bir PDF belgesi yok.".to_string());
        }
        let targets: Vec<usize> = if self.grid_selected_pages.is_empty() {
            vec![self.current_page.min(total - 1)]
        } else {
            self.grid_selected_pages
                .iter()
                .copied()
                .filter(|&p| p < total)
                .collect()
        };
        if targets.is_empty() {
            return Err("Silinecek geçerli sayfa seçin.".to_string());
        }
        if targets.len() >= total {
            return Err("Belgedeki tüm sayfalar silinemez; en az 1 sayfa kalmalıdır.".to_string());
        }
        let count = targets.len();
        self.ws.selected_page = self.current_page.min(total - 1);
        self.ws.delete_pages(&targets)?;
        let new_max = self.ws.page_count().saturating_sub(1);
        self.current_page = self.current_page.min(new_max);
        self.ws.selected_page = self.current_page;
        self.page_jump_buf = (self.current_page + 1).to_string();
        self.page_jump_synced_page = self.current_page;
        self.grid_selected_pages.clear();
        self.grid_anchor_page = None;
        self.clear_pending_redaction_state();
        self.invalidate_textures();
        self.status_msg = Some((format!("{} sayfa silindi.", count), false));
        Ok(count)
    }

    /// Izgarada sürükle-bırak ile bir sayfayı yeni konumuna taşır.
    pub fn grid_reorder_page(&mut self, from_idx: usize, to_idx: usize) -> Result<(), String> {
        let total = self.ws.page_count();
        if from_idx >= total || to_idx >= total || from_idx == to_idx {
            return Ok(());
        }
        self.ws.selected_page = from_idx;
        self.ws.reorder_page(from_idx, to_idx)?;
        self.grid_selected_pages.clear();
        self.grid_selected_pages.insert(to_idx);
        self.grid_anchor_page = Some(to_idx);
        self.current_page = to_idx;
        self.ws.selected_page = to_idx;
        self.page_jump_buf = (to_idx + 1).to_string();
        self.page_jump_synced_page = to_idx;
        self.clear_pending_redaction_state();
        self.invalidate_textures();
        self.status_msg = Some((
            format!("Sayfa {} → {}. sıraya taşındı.", from_idx + 1, to_idx + 1),
            false,
        ));
        Ok(())
    }

    fn clear_pending_overlays(&mut self) {
        self.tool_mode = ToolMode::Browse;
        self.pending_image_bytes = None;
        self.pending_image_tex = None;
        self.pending_image_rot_cw = 0;
        self.pending_image_flip_h = false;
        self.pending_image_flip_v = false;
        self.selected_image = None;
        self.drag_page_idx = None;
        self.drag_start_norm = None;
        self.drag_cur_norm = None;
        self.live_pen_page = None;
        self.live_pen_points.clear();
    }

    pub fn clear_pending_redaction_state(&mut self) {
        self.redaction_state.rects.clear();
        self.redaction_state.last_report = None;
        self.redaction_state.preview_matches.clear();
        self.redaction_state.invalidate_preview();
    }

    pub fn open_security_modal(&mut self) {
        self.security_modal.close_and_clear();
        self.security_modal.info = self
            .ws
            .source_encryption_info
            .clone()
            .or_else(|| {
                self.ws
                    .bytes
                    .as_ref()
                    .map(|b| inspect_pdf_encryption_from_slice(b.as_slice()))
            });
        self.security_modal.open = true;
    }

    pub fn request_encrypt_pdf_async(&mut self, config: PdfSecurityConfig, target: PathBuf) {
        let Some(ref bytes) = self.ws.bytes else {
            self.security_modal.error = Some("Önce bir PDF belgesi açın.".to_string());
            return;
        };
        self.busy_label = Some("PDF şifreleniyor ve kaydediliyor...".to_string());
        self.security_modal.error = None;
        let _ = self.worker_tx.send(WorkerReq::EncryptPdf {
            bytes: Arc::clone(bytes),
            config,
            target,
        });
    }

    pub fn request_apply_watermark_header_async(
        &mut self,
        config: WatermarkHeaderConfig,
        save_as: Option<PathBuf>,
    ) {
        let Some(ref bytes) = self.ws.bytes else { return };
        self.busy_label = Some("Filigran ve üst/alt bilgi uygulanıyor...".into());
        let _ = self.worker_tx.send(WorkerReq::ApplyWatermarkHeader {
            rev: self.ws.revision,
            bytes: Arc::clone(bytes),
            config,
            save_as,
        });
    }

    pub fn request_apply_page_numbers_async(
        &mut self,
        config: PageNumberConfig,
        save_as: Option<PathBuf>,
    ) {
        let Some(ref bytes) = self.ws.bytes else { return };
        self.busy_label = Some("Sayfa / Bates numaraları uygulanıyor...".into());
        let _ = self.worker_tx.send(WorkerReq::ApplyPageOrBates {
            rev: self.ws.revision,
            bytes: Arc::clone(bytes),
            config,
            save_as,
        });
    }

    pub fn request_update_metadata_async(
        &mut self,
        title: String,
        author: String,
        subject: String,
        keywords: String,
        scrub_all: bool,
    ) {
        let Some(ref bytes) = self.ws.bytes else { return };
        self.busy_label = Some(if scrub_all {
            "Gizli meta veriler ve XMP izleri temizleniyor...".into()
        } else {
            "Belge özellikleri kaydediliyor...".into()
        });
        let _ = self.worker_tx.send(WorkerReq::UpdateMetadata {
            rev: self.ws.revision,
            bytes: Arc::clone(bytes),
            title,
            author,
            subject,
            keywords,
            scrub_all,
        });
    }

    pub fn request_extract_embedded_images_async(&mut self, out_dir: PathBuf) {
        let Some(ref bytes) = self.ws.bytes else { return };
        self.busy_label = Some("Gömülü görseller çıkarılıyor...".into());
        let _ = self.worker_tx.send(WorkerReq::ExtractEmbeddedImages {
            bytes: Arc::clone(bytes),
            out_dir,
        });
    }

    pub fn request_read_metadata_async(&mut self) {
        let Some(ref bytes) = self.ws.bytes else { return };
        self.busy_label = Some("Belge özellikleri okunuyor...".into());
        let _ = self.worker_tx.send(WorkerReq::ReadMetadata {
            rev: self.ws.revision,
            bytes: Arc::clone(bytes),
        });
    }

    pub fn request_extract_page_text_async(&mut self, page_idx: usize) {
        let Some(ref bytes) = self.ws.bytes else { return };
        self.busy_label = Some(format!("Sayfa {} metni çıkarılıyor...", page_idx + 1));
        let _ = self.worker_tx.send(WorkerReq::ExtractPageText {
            rev: self.ws.revision,
            bytes: Arc::clone(bytes),
            page_idx,
        });
    }

    pub fn request_split_two_pdfs_async(
        &mut self,
        split_from_page: usize,
        out_part1: PathBuf,
        out_part2: PathBuf,
    ) {
        let Some(ref bytes) = self.ws.bytes else { return };
        self.busy_label = Some(format!(
            "PDF {} . sayfadan itibaren 2 ayrı PDF'ye bölünüyor...",
            split_from_page
        ));
        let _ = self.worker_tx.send(WorkerReq::SplitTwoPdfs {
            bytes: Arc::clone(bytes),
            split_from_page,
            out_part1,
            out_part2,
        });
    }

    pub fn request_extract_pages_async(
        &mut self,
        pages: Vec<usize>,
        copy_bookmarks: bool,
        target: PathBuf,
    ) {
        let Some(ref bytes) = self.ws.bytes else { return };
        self.busy_label = Some(format!("{} sayfa PDF olarak çıkarılıyor...", pages.len()));
        let _ = self.worker_tx.send(WorkerReq::ExtractPages {
            bytes: Arc::clone(bytes),
            pages,
            copy_bookmarks,
            target,
        });
    }

    pub fn open_compare_modal(&mut self) {
        if self.compare_state.path_a.is_none() {
            if let Some(ref p) = self.ws.source_path {
                self.compare_state.path_a = Some(p.clone());
            }
        }
        self.compare_state.error = None;
        self.compare_state.open = true;
    }

    pub fn request_compare_pdfs_async(&mut self, path_a: PathBuf, path_b: PathBuf) {
        self.compare_state.req_id = self.compare_state.req_id.wrapping_add(1);
        self.compare_state.busy = true;
        self.compare_state.error = None;
        self.compare_state.report = None;
        self.compare_state.bytes_a = None;
        self.compare_state.bytes_b = None;
        self.compare_state.tex_a = None;
        self.compare_state.tex_b = None;
        self.compare_state.selected_page = 0;
        let _ = self.worker_tx.send(WorkerReq::ComparePdfs {
            req_id: self.compare_state.req_id,
            path_a,
            path_b,
        });
    }

    pub fn request_render_compare_page_async(&mut self, page_idx: usize) {
        let req_id = self.compare_state.req_id;
        let bytes_a = self.compare_state.bytes_a.clone();
        let bytes_b = self.compare_state.bytes_b.clone();
        if bytes_a.is_none() && bytes_b.is_none() {
            return;
        }
        self.compare_state.selected_page = page_idx;
        self.compare_state.rendering_page = true;
        let _ = self.worker_tx.send(WorkerReq::RenderComparePage {
            req_id,
            bytes_a,
            bytes_b,
            page_idx,
        });
    }

    pub fn open_form_fill_modal(&mut self) {
        self.form_fill_state.open = true;
        self.form_fill_state.error = None;
        if self.form_fill_state.loaded_rev != Some(self.ws.revision)
            && !self.form_fill_state.loading
        {
            if let Some(ref bytes) = self.ws.bytes {
                self.form_fill_state.loading = true;
                self.form_fill_state.fields.clear();
                let _ = self.worker_tx.send(WorkerReq::ExtractFormFields {
                    rev: self.ws.revision,
                    bytes: Arc::clone(bytes),
                });
            }
        }
    }

    /// Doldurulan AcroForm alanlarını doğrudan açık belgenin belleğine uygular,
    /// belgeyi kirli (dirty) işaretler ve tam Geri Al / Yinele (Undo/Redo) geçmişi oluşturur (v1.11.2).
    pub fn apply_filled_form_in_memory(&mut self, flatten: bool) -> Result<(), String> {
        let raw = self
            .ws
            .bytes
            .as_ref()
            .ok_or_else(|| "Açık bir PDF belgesi yok.".to_string())?;
        if self.form_fill_state.fields.is_empty() {
            return Err("Uygulanacak form alanı bulunamadı.".to_string());
        }
        let out = fill_form_in_slice(raw.as_slice(), &self.form_fill_state.fields, flatten)?;
        let keep = self.current_page;
        self.ws.selected_page = keep;
        self.ws.commit_edited_bytes(out)?;
        self.invalidate_textures();
        self.lock_page_view(keep);
        if flatten {
            self.form_fill_state.fields.clear();
        }
        self.form_fill_state.error = None;
        self.form_fill_state.open = false;
        self.status_msg = Some((
            if flatten {
                "Form alanları belgeye düzleştirilerek (salt-okunur) uygulandı. Ctrl+Z ile geri alınabilir."
                    .to_string()
            } else {
                "Form alanları belgeye uygulandı. Kaydetmek için Ctrl+S, geri almak için Ctrl+Z kullanın."
                    .to_string()
            },
            false,
        ));
        Ok(())
    }

    pub fn request_save_filled_form_async(&mut self, flatten: bool, target: PathBuf) {
        let Some(ref bytes) = self.ws.bytes else { return };
        if self.is_blocked_encrypted_overwrite(&target) {
            self.form_fill_state.error = Some(
                "Şifreli kaynak PDF düz metin formla üzerine yazılamaz. Farklı bir dosya adı seçin veya Güvenlik penceresinden şifreli kaydedin."
                    .to_string(),
            );
            return;
        }
        self.form_fill_state.saving = true;
        self.form_fill_state.error = None;
        self.busy_label = Some(if flatten {
            "Form düzleştirilerek (salt-okunur) kaydediliyor...".into()
        } else {
            "Doldurulmuş form kaydediliyor...".into()
        });
        let _ = self.worker_tx.send(WorkerReq::SaveFilledForm {
            bytes: Arc::clone(bytes),
            fields: self.form_fill_state.fields.clone(),
            flatten,
            target,
        });
    }

    pub fn open_redaction_modal(&mut self) {
        self.redaction_state.error = None;
        self.redaction_state.open = true;
    }

    /// Kalıcı karartma öncesi belgeyi canlı tarar ve sayfa üstü önizleme eşleşmelerini doldurur (v1.11.0).
    pub fn scan_redaction_preview_now(&mut self) -> Result<usize, String> {
        let raw = self
            .ws
            .bytes
            .as_ref()
            .ok_or_else(|| "Açık bir PDF belgesi yok.".to_string())?;
        let patterns = self.redaction_state.parsed_patterns();
        if patterns.is_empty()
            && !self.redaction_state.redact_tc
            && !self.redaction_state.redact_iban
            && !self.redaction_state.redact_email
            && !self.redaction_state.redact_phone
        {
            self.redaction_state.preview_matches.clear();
            self.redaction_state.preview_scanned_rev = Some(self.ws.revision);
            return Err(
                "Taramak için en az bir otomatik kategori (TC, IBAN, E-posta, Telefon) veya özel kelime seçin."
                    .to_string(),
            );
        }
        let matches = scan_redaction_preview_matches(
            raw.as_slice(),
            self.redaction_state.redact_tc,
            self.redaction_state.redact_iban,
            self.redaction_state.redact_email,
            self.redaction_state.redact_phone,
            &patterns,
        )?;
        let count = matches.len();
        self.redaction_state.preview_matches = matches;
        self.redaction_state.preview_scanned_rev = Some(self.ws.revision);
        self.redaction_state.preview_scan_fingerprint =
            Some(self.redaction_state.scan_fingerprint(self.ws.revision));
        self.redaction_state.error = None;
        self.status_msg = Some((
            if count == 0 {
                "Canlı karartma taraması tamamlandı: hassas veri eşleşmesi bulunamadı.".to_string()
            } else {
                format!(
                    "Canlı karartma önizlemesi: {} hassas eşleşme bulundu. Sayfada sarı vurgularla inceleyip onaylayabilirsiniz.",
                    count
                )
            },
            false,
        ));
        Ok(count)
    }

    pub fn apply_true_redaction_in_memory(&mut self) -> Result<RedactionReport, String> {
        let raw = self
            .ws
            .bytes
            .as_ref()
            .ok_or_else(|| "Açık bir PDF belgesi yok.".to_string())?;
        let patterns = self.redaction_state.parsed_patterns();
        let any_auto = !patterns.is_empty()
            || self.redaction_state.redact_tc
            || self.redaction_state.redact_iban
            || self.redaction_state.redact_email
            || self.redaction_state.redact_phone;
        if self.redaction_state.rects.is_empty() && !any_auto {
            return Err(
                "En az bir karartma alanı, hassas kelime veya otomatik tarama seçeneği belirleyin."
                    .to_string(),
            );
        }

        let cur_fp = self.redaction_state.scan_fingerprint(self.ws.revision);
        let preview_matches = if self.redaction_state.preview_scanned_rev == Some(self.ws.revision)
            && self.redaction_state.preview_scan_fingerprint.as_ref() == Some(&cur_fp)
        {
            self.redaction_state.preview_matches.clone()
        } else if any_auto {
            scan_redaction_preview_matches(
                raw.as_slice(),
                self.redaction_state.redact_tc,
                self.redaction_state.redact_iban,
                self.redaction_state.redact_email,
                self.redaction_state.redact_phone,
                &patterns,
            )?
        } else {
            Vec::new()
        };

        let approved_auto = preview_matches.iter().filter(|m| m.approved).count();
        if self.redaction_state.rects.is_empty()
            && approved_auto == 0
            && !self.redaction_state.scrub_metadata
        {
            return Err("Karartmak için onaylı en az bir eşleşme veya manuel alan seçin.".to_string());
        }

        let src_name = self
            .ws
            .source_path
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("AnvilPress_Belge.pdf")
            .to_string();

        let (out, report, audit) = apply_true_redaction_selected_matches_with_criteria(
            raw.as_slice(),
            &self.redaction_state.rects,
            &preview_matches,
            self.redaction_state.scrub_metadata,
            &src_name,
            &patterns,
            self.redaction_state.redact_tc,
            self.redaction_state.redact_iban,
            self.redaction_state.redact_email,
            self.redaction_state.redact_phone,
        )?;
        self.ws.selected_page = self.current_page;
        self.ws.commit_edited_bytes(out)?;
        self.redaction_state.rects.clear();
        self.redaction_state.preview_matches.clear();
        self.redaction_state.preview_scanned_rev = None;
        self.redaction_state.last_report = Some(report.clone());
        self.redaction_state.last_audit_report = Some(audit);
        self.tool_mode = ToolMode::Browse;
        self.invalidate_textures();
        self.status_msg = Some((
            format!(
                "Kalıcı karartma uygulandı: {} sayfa, {} metin bloğu silindi, {} karartma kutusu çizildi. KVKK raporu dışa aktarıma hazır.",
                report.pages_modified, report.text_ops_removed, report.rects_drawn
            ),
            false,
        ));
        Ok(report)
    }

    pub fn apply_true_redaction_and_save(&mut self, dst: PathBuf) -> Result<RedactionReport, String> {
        if self.is_blocked_encrypted_overwrite(&dst) {
            let msg = "Şifreli kaynak PDF doğrudan düz metin olarak üzerine yazılamaz; farklı bir dosya adı seçin."
                .to_string();
            self.redaction_state.error = Some(msg.clone());
            self.status_msg = Some((msg.clone(), true));
            return Err(msg);
        }
        let report = self.apply_true_redaction_in_memory()?;
        self.ws.save_to(&dst)?;
        self.ws.source_encryption_info = None;
        self.settings.push_recent(&dst);
        self.status_msg = Some((
            format!(
                "Kalıcı karartılmış PDF kaydedildi ({} metin bloğu silindi, {} kutu): {}",
                report.text_ops_removed,
                report.rects_drawn,
                dst.file_name().and_then(|s| s.to_str()).unwrap_or("PDF")
            ),
            false,
        ));
        Ok(report)
    }

    pub fn open_stamp_studio_modal(&mut self, tab: StampStudioTab) {
        self.stamp_studio.tab = tab;
        self.stamp_studio.error = None;
        self.stamp_studio.target_page = self.current_page;
        if !self.stamp_studio.library_loaded && !cfg!(test) {
            self.refresh_stamp_library();
        }
        self.signature_modal_open = true;
    }

    pub fn refresh_stamp_library(&mut self) {
        let dir = default_stamps_dir();
        self.stamp_studio.library = load_stamp_library_from_dir(&dir);
        self.stamp_studio.library_loaded = true;
        self.stamp_studio.thumb_cache.clear();
    }

    pub fn apply_stamp_png_to_page(
        &mut self,
        page_idx: usize,
        png_bytes: &[u8],
        placement: StampPlacement,
        scale: f32,
        timestamp_text: Option<&str>,
    ) -> Result<(), String> {
        let raw = self
            .ws
            .bytes
            .as_ref()
            .ok_or_else(|| "Açık bir PDF belgesi yok.".to_string())?;
        let out = embed_signature_or_stamp_in_slice(
            raw.as_slice(),
            page_idx,
            png_bytes,
            placement,
            scale,
            timestamp_text,
        )?;
        self.ws.selected_page = self.current_page;
        self.ws.commit_edited_bytes(out)?;
        self.invalidate_textures();
        self.status_msg = Some((
            format!("İmza / kaşe Sayfa {} üzerine kalıcı olarak eklendi.", page_idx + 1),
            false,
        ));
        Ok(())
    }

    pub fn open_bookmarks_modal(&mut self) {
        self.bookmarks_state.open = true;
        self.bookmarks_state.error = None;
        self.bookmarks_state.new_page_1based = self.current_page + 1;
        if self.bookmarks_state.loaded_rev != Some(self.ws.revision) {
            if let Some(ref bytes) = self.ws.bytes {
                match read_pdf_bookmarks_from_slice(bytes.as_slice()) {
                    Ok(items) => {
                        self.bookmarks_state.items = items;
                        self.bookmarks_state.loaded_rev = Some(self.ws.revision);
                    }
                    Err(e) => {
                        self.bookmarks_state.error = Some(e);
                    }
                }
            }
        }
    }

    pub fn auto_generate_bookmarks(&mut self) {
        let Some(ref bytes) = self.ws.bytes else {
            self.bookmarks_state.error = Some("Önce bir PDF belgesi açın.".to_string());
            return;
        };
        match auto_generate_bookmarks_from_slice(bytes.as_slice()) {
            Ok(items) => {
                if items.is_empty() {
                    self.bookmarks_state.error =
                        Some("Sayfalarda otomatik başlık algılanamadı.".to_string());
                } else {
                    let count = items.len();
                    self.bookmarks_state.items = items;
                    self.bookmarks_state.error = None;
                    self.status_msg = Some((
                        format!("{} adet yer imi otomatik oluşturuldu.", count),
                        false,
                    ));
                }
            }
            Err(e) => self.bookmarks_state.error = Some(e),
        }
    }

    pub fn apply_bookmarks_to_workspace(&mut self) -> Result<(), String> {
        let raw = self
            .ws
            .bytes
            .as_ref()
            .ok_or_else(|| "Açık bir PDF belgesi yok.".to_string())?;
        let out = write_pdf_bookmarks_to_slice(raw.as_slice(), &self.bookmarks_state.items)?;
        self.ws.selected_page = self.current_page;
        self.ws.commit_edited_bytes(out)?;
        self.invalidate_textures();
        self.outlines = self
            .bookmarks_state
            .items
            .iter()
            .map(|b| OutlineItem {
                title: b.title.clone(),
                page_index: b.page_index,
                depth: b.level as usize,
            })
            .collect();
        self.outlines_loaded_rev = Some(self.ws.revision);
        self.bookmarks_state.loaded_rev = Some(self.ws.revision);
        self.status_msg = Some((
            format!(
                "{} adet yer imi PDF içindekiler (/Outlines) ağacına işlendi.",
                self.bookmarks_state.items.len()
            ),
            false,
        ));
        Ok(())
    }

    pub fn save_bookmarks_to_file(&mut self, dst: PathBuf) -> Result<(), String> {
        self.apply_bookmarks_to_workspace()?;
        self.ws.save_to(&dst)?;
        self.settings.push_recent(&dst);
        self.status_msg = Some((
            format!(
                "Yer imleri PDF'e kaydedildi: {}",
                dst.file_name().and_then(|s| s.to_str()).unwrap_or("PDF")
            ),
            false,
        ));
        Ok(())
    }

    pub fn open_feedback_modal(&mut self) {
        self.feedback_state.status = None;
        self.feedback_state.open = true;
    }

    fn ensure_outlines_loaded(&mut self) {
        if self.outlines_loaded_rev == Some(self.ws.revision) || self.outlines_loading {
            return;
        }
        if let Some(ref bytes) = self.ws.bytes {
            self.outlines_loading = true;
            let _ = self.worker_tx.send(WorkerReq::LoadOutlines {
                rev: self.ws.revision,
                bytes: Arc::clone(bytes),
            });
        }
    }

    pub fn lock_page_view(&mut self, page_idx: usize) {
        let total = self.ws.page_count();
        if total == 0 {
            return;
        }
        let target = page_idx.min(total - 1);
        if self.text_sel_page != Some(target) {
            self.clear_text_selection();
        }
        self.current_page = target;
        self.ws.selected_page = target;
        self.page_jump_buf = (target + 1).to_string();
        self.page_jump_synced_page = target;
        self.pending_scroll_to_page = Some(target);
        self.scroll_settle_frames = 4;
        self.user_scroll_grace_frames = 0;
    }

    pub fn jump_to_page(&mut self, page_idx: usize) {
        self.lock_page_view(page_idx);
    }

    pub fn navigate_search_hit(&mut self, delta: isize) {
        let count = self.search_hits.len();
        if count == 0 {
            return;
        }
        self.search_idx = ((self.search_idx as isize + delta).rem_euclid(count as isize)) as usize;
        let pg = self.search_hits[self.search_idx].page_index;
        self.jump_to_page(pg);
    }

    pub fn perform_undo(&mut self) -> Result<(), String> {
        self.ws.selected_page = self.current_page;
        self.ws.undo()?;
        let restored = self.ws.selected_page;
        self.clear_pending_redaction_state();
        self.redaction_state.last_audit_report = None;
        self.invalidate_textures();
        self.lock_page_view(restored);
        self.status_msg = Some(("Son işlem geri alındı.".into(), false));
        Ok(())
    }

    pub fn perform_redo(&mut self) -> Result<(), String> {
        self.ws.selected_page = self.current_page;
        self.ws.redo()?;
        let restored = self.ws.selected_page;
        self.clear_pending_redaction_state();
        self.invalidate_textures();
        self.lock_page_view(restored);
        self.status_msg = Some(("İşlem yinelendi.".into(), false));
        Ok(())
    }

    pub fn set_pending_image_bytes(
        &mut self,
        ctx: &egui::Context,
        bytes: Vec<u8>,
        is_signature: bool,
        rect: [f32; 4],
    ) {
        match load_image_from_memory_safe(&bytes) {
            Ok(img) => {
                let (orig_w, orig_h) = (img.width(), img.height());
                if orig_w == 0 || orig_h == 0 {
                    self.status_msg = Some(("Seçilen görsel geçersiz (0×0).".into(), true));
                    return;
                }
                let aspect = (orig_w as f32 / orig_h as f32).clamp(0.1, 10.0);
                let preview = downscale_for_gpu_preview(img, 2048);
                let rgba = preview.to_rgba8();
                let (iw, ih) = rgba.dimensions();
                // Görselin gerçek en-boy oranını koruyarak ortalanmış başlangıç kutusu oluştur
                let (pw, ph) = self
                    .ws
                    .page_sizes
                    .get(self.current_page)
                    .copied()
                    .unwrap_or((595.0, 842.0));
                let fitted_rect = if is_signature {
                    rect
                } else {
                    let target_w_pt = (pw * 0.48).min(pw * 0.72);
                    let mut target_h_pt = target_w_pt / aspect;
                    let mut nw = target_w_pt / pw.max(1.0);
                    let mut nh = target_h_pt / ph.max(1.0);
                    if nh > 0.55 {
                        nh = 0.55;
                        target_h_pt = nh * ph;
                        nw = ((target_h_pt * aspect) / pw.max(1.0)).clamp(0.08, 0.86);
                    }
                    let x0 = ((1.0 - nw) * 0.5).clamp(0.04, 0.90);
                    let y0 = ((1.0 - nh) * 0.5).clamp(0.04, 0.90);
                    [x0, y0, (x0 + nw).min(0.96), (y0 + nh).min(0.96)]
                };
                let tex = ctx.load_texture(
                    format!("ap_pending_img_{}", self.ws.revision.wrapping_add(iw as u64)),
                    ColorImage::from_rgba_unmultiplied([iw as usize, ih as usize], rgba.as_raw()),
                    TextureOptions::LINEAR,
                );
                self.pending_image_tex = Some(tex);
                self.pending_image_bytes = Some(bytes);
                self.pending_image_is_signature = is_signature;
                self.pending_image_rect = fitted_rect;
                self.pending_image_rot_cw = 0;
                self.pending_image_flip_h = false;
                self.pending_image_flip_v = false;
                self.pending_image_lock_aspect = true;
                self.pending_image_aspect = aspect;
                self.selected_image = None;
                self.tool_mode = ToolMode::PlaceImage;
            }
            Err(e) => {
                self.status_msg = Some((format!("Görsel okunamadı: {}", e), true));
            }
        }
    }

    fn refresh_pending_image_preview(&mut self, ctx: &egui::Context) {
        let Some(ref bytes) = self.pending_image_bytes else {
            return;
        };
        if let Ok(tbytes) = apply_image_transforms_bytes(
            bytes,
            self.pending_image_rot_cw,
            self.pending_image_flip_h,
            self.pending_image_flip_v,
        ) {
            if let Ok(img) = load_image_from_memory_safe(&tbytes) {
                let (orig_w, orig_h) = (img.width(), img.height());
                if orig_w > 0 && orig_h > 0 {
                    self.pending_image_aspect = (orig_w as f32 / orig_h as f32).clamp(0.1, 10.0);
                    let preview = downscale_for_gpu_preview(img, 2048);
                    let rgba = preview.to_rgba8();
                    let (iw, ih) = rgba.dimensions();
                    let tex = ctx.load_texture(
                        format!(
                            "ap_pending_img_{}_{}_{}_{}",
                            self.ws.revision,
                            self.pending_image_rot_cw,
                            self.pending_image_flip_h as u8,
                            self.pending_image_flip_v as u8
                        ),
                        ColorImage::from_rgba_unmultiplied([iw as usize, ih as usize], rgba.as_raw()),
                        TextureOptions::LINEAR,
                    );
                    self.pending_image_tex = Some(tex);
                }
            }
        }
    }

    pub fn request_inspect_page_images(&mut self, page_idx: usize) {
        let key = (self.ws.revision, page_idx);
        if self.page_images_cache.contains_key(&key) || self.in_flight_img_inspect.contains(&key) {
            return;
        }
        if let Some(ref bytes) = self.ws.bytes {
            self.in_flight_img_inspect.insert(key);
            let _ = self.worker_tx.send(WorkerReq::InspectPageImages {
                rev: self.ws.revision,
                bytes: Arc::clone(bytes),
                page_idx,
            });
        }
    }

    fn select_page_image(&mut self, page_idx: usize, info: PageImageInfo) {
        let (pw, ph) = self
            .ws
            .page_sizes
            .get(page_idx)
            .copied()
            .unwrap_or((595.0, 842.0));
        let box_w_pt = ((info.norm_rect[2] - info.norm_rect[0]) * pw).max(1.0);
        let box_h_pt = ((info.norm_rect[3] - info.norm_rect[1]) * ph).max(1.0);
        let aspect = (box_w_pt / box_h_pt).clamp(0.1, 10.0);
        let img_index = info.index;
        let norm_rect = info.norm_rect;
        self.current_page = page_idx;
        self.ws.selected_page = page_idx;
        self.selected_image = Some(SelectedPageImage {
            page_idx,
            info,
            edit_rect: norm_rect,
            rot_cw: 0,
            flip_h: false,
            flip_v: false,
            lock_aspect: true,
            aspect_ratio: aspect,
            replacement_bytes: None,
            preview_rgba: None,
            preview_tex: None,
            preview_tex_key: (0, false, false, 0),
        });
        if let Some(ref bytes) = self.ws.bytes {
            let _ = self.worker_tx.send(WorkerReq::ExtractImagePreview {
                rev: self.ws.revision,
                bytes: Arc::clone(bytes),
                page_idx,
                img_index,
                norm_rect,
            });
        }
    }

    fn ensure_selected_image_preview_tex(&mut self, ctx: &egui::Context) {
        let Some(ref mut sel) = self.selected_image else {
            return;
        };
        let rep_len = sel.replacement_bytes.as_ref().map(|b| b.len()).unwrap_or(0);
        let wanted_key = (sel.rot_cw, sel.flip_h, sel.flip_v, rep_len);
        if sel.preview_tex.is_some() && sel.preview_tex_key == wanted_key {
            return;
        }
        let base_rgba: Option<(usize, usize, Vec<u8>)> = if let Some(ref rep) = sel.replacement_bytes {
            load_image_from_memory_safe(rep).ok().map(|im| {
                let preview = downscale_for_gpu_preview(im, 2048);
                let r = preview.to_rgba8();
                let (w, h) = r.dimensions();
                (w as usize, h as usize, r.into_raw())
            })
        } else {
            sel.preview_rgba.clone()
        };
        let Some((bw, bh, braw)) = base_rgba else {
            return;
        };
        let Some(img_buf) = image::RgbaImage::from_raw(bw as u32, bh as u32, braw) else {
            return;
        };
        let mut dyn_img = image::DynamicImage::ImageRgba8(img_buf);
        if sel.flip_h {
            dyn_img = dyn_img.fliph();
        }
        if sel.flip_v {
            dyn_img = dyn_img.flipv();
        }
        dyn_img = match ((sel.rot_cw % 360) + 360) % 360 {
            90 => dyn_img.rotate90(),
            180 => dyn_img.rotate180(),
            270 => dyn_img.rotate270(),
            _ => dyn_img,
        };
        let dyn_img = downscale_for_gpu_preview(dyn_img, 2048);
        let rgba = dyn_img.to_rgba8();
        let (w, h) = rgba.dimensions();
        if w > 0 && h > 0 {
            let tex = ctx.load_texture(
                format!(
                    "ap_sel_img_{}_{}_{}_{}_{}",
                    self.ws.revision, sel.info.index, sel.rot_cw, sel.flip_h as u8, sel.flip_v as u8
                ),
                ColorImage::from_rgba_unmultiplied([w as usize, h as usize], rgba.as_raw()),
                TextureOptions::LINEAR,
            );
            sel.preview_tex = Some(tex);
            sel.preview_tex_key = wanted_key;
        }
    }

    fn dispatch_remove_selected_image(&mut self) {
        let Some(sel) = self.selected_image.take() else {
            return;
        };
        let Some(ref bytes) = self.ws.bytes else {
            return;
        };
        self.busy_label = Some("Görsel sayfadan kaldırılıyor...".into());
        let _ = self.worker_tx.send(WorkerReq::EditImageOp {
            rev: self.ws.revision,
            bytes: Arc::clone(bytes),
            page_idx: sel.page_idx,
            action: ImageEditAction::Remove { info: sel.info },
        });
    }

    fn dispatch_commit_selected_image(&mut self) {
        let Some(sel) = self.selected_image.take() else {
            return;
        };
        let Some(ref bytes) = self.ws.bytes else {
            return;
        };
        let action = if let Some(rep) = sel.replacement_bytes {
            self.busy_label = Some("Görsel değiştiriliyor...".into());
            ImageEditAction::Replace {
                info: Some(sel.info),
                new_rect: sanitize_norm_rect(sel.edit_rect),
                img_bytes: rep,
                rot_cw: sel.rot_cw,
                flip_h: sel.flip_h,
                flip_v: sel.flip_v,
            }
        } else {
            self.busy_label = Some("Görsel değişiklikleri uygulanıyor...".into());
            ImageEditAction::Transform {
                info: sel.info,
                new_rect: sanitize_norm_rect(sel.edit_rect),
                rot_cw: sel.rot_cw,
                flip_h: sel.flip_h,
                flip_v: sel.flip_v,
            }
        };
        let _ = self.worker_tx.send(WorkerReq::EditImageOp {
            rev: self.ws.revision,
            bytes: Arc::clone(bytes),
            page_idx: sel.page_idx,
            action,
        });
    }

    pub fn request_open_pdf_async(&mut self, path: PathBuf) {
        if self.ws.dirty {
            self.pending_dirty_action = Some(PendingDirtyAction::OpenPdfPath(path));
            self.confirm_close_open = true;
            return;
        }
        self.request_open_pdf_async_now(path);
    }

    pub fn request_open_pdf_async_now(&mut self, path: PathBuf) {
        self.io_generation = self.io_generation.wrapping_add(1);
        self.password_prompt.close_and_clear();
        self.security_modal.close_and_clear();
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("PDF")
            .to_string();
        let size_hint = std::fs::metadata(&path)
            .map(|m| {
                let mb = m.len() as f64 / (1024.0 * 1024.0);
                if mb >= 1.0 {
                    format!(" ({:.1} MB)", mb)
                } else {
                    String::new()
                }
            })
            .unwrap_or_default();
        self.busy_label = Some(format!("Açılıyor: {}{}...", name, size_hint));
        self.status_msg = None;
        let _ = self.worker_tx.send(WorkerReq::OpenFile {
            gen_id: self.io_generation,
            path,
            password: None,
        });
    }

    pub fn request_open_pdf_with_password_async(&mut self, path: PathBuf, password: String) {
        self.io_generation = self.io_generation.wrapping_add(1);
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("PDF")
            .to_string();
        self.busy_label = Some(format!("Parola doğrulanıyor: {}...", name));
        self.password_prompt.error = None;
        let _ = self.worker_tx.send(WorkerReq::OpenFile {
            gen_id: self.io_generation,
            path,
            password: Some(password),
        });
    }

    pub fn request_merge_pdfs_async(&mut self, paths: Vec<PathBuf>, insert_after: Option<usize>) {
        self.io_generation = self.io_generation.wrapping_add(1);
        self.busy_label = Some(format!("{} PDF birleştiriliyor...", paths.len()));
        self.status_msg = None;
        let _ = self.worker_tx.send(WorkerReq::MergeFiles {
            gen_id: self.io_generation,
            base_bytes: self.ws.bytes.clone(),
            paths,
            insert_after,
        });
    }

    pub fn request_compress_async(&mut self, preset: CompressionPreset) {
        let Some(ref bytes) = self.ws.bytes else { return };
        self.busy_label = Some("PDF sıkıştırılıyor...".into());
        let _ = self.worker_tx.send(WorkerReq::Compress {
            rev: self.ws.revision,
            bytes: Arc::clone(bytes),
            preset,
        });
    }

    pub fn request_ocr_async(&mut self, pages: Vec<usize>) {
        let Some(ref bytes) = self.ws.bytes else { return };
        self.busy_label = Some(format!("OCR çalıştırılıyor ({} sayfa)...", pages.len()));
        let _ = self.worker_tx.send(WorkerReq::Ocr {
            rev: self.ws.revision,
            bytes: Arc::clone(bytes),
            pages,
        });
    }

    pub fn request_convert_async(
        &mut self,
        kind: ConversionKind,
        open_bytes: Option<Arc<Vec<u8>>>,
        page_count: usize,
        sources: Vec<PathBuf>,
        target: PathBuf,
    ) {
        self.busy_label = Some(format!("Dönüştürülüyor ({})...", kind.label_tr()));
        let _ = self.worker_tx.send(WorkerReq::Convert {
            kind,
            open_bytes,
            page_count,
            sources,
            target,
        });
    }

    pub fn open_pdf_dialog(&mut self) {
        if self.ws.dirty {
            self.pending_dirty_action = Some(PendingDirtyAction::OpenPdfDialog);
            self.confirm_close_open = true;
            return;
        }
        self.open_pdf_dialog_now();
    }

    pub fn open_pdf_dialog_now(&mut self) {
        let mut dlg = rfd::FileDialog::new()
            .set_title("PDF Belgesi Aç")
            .add_filter("PDF Belgeleri (*.pdf)", &["pdf"]);
        if let Some(dir) = self.ws.source_path.as_ref().and_then(|p| p.parent()) {
            dlg = dlg.set_directory(dir);
        }
        if let Some(p) = dlg.pick_file() {
            self.request_open_pdf_async_now(p);
        }
    }

    /// `Ctrl+S`: Mevcut dosya yolu varsa doğrudan üzerine atomik kaydeder; yoksa Farklı Kaydet açar.
    pub fn save_pdf_smart(&mut self) {
        if !self.ws.is_open() {
            return;
        }
        // P0-1: Başlangıçta şifreli/izin korumalı açılmış bir PDF dosyasının üzerine
        // Ctrl+S ile ASLA sessizce şifresiz düz metin yazma!
        if self.ws.is_source_encrypted() {
            self.open_security_modal();
            let warn = "Bu belge parola/izin korumalı açıldı. Şifrelemenin kaybolmaması için aşağıdan yeniden şifreleyerek kaydedin veya Farklı Kaydet (Ctrl+Shift+S) ile yeni bir dosyaya kaydedin.".to_string();
            self.security_modal.error = Some(warn.clone());
            self.status_msg = Some((warn, true));
            return;
        }
        if let Some(path) = self.ws.source_path.clone() {
            match self.ws.save_to(&path) {
                Ok(()) => {
                    self.settings.push_recent(&path);
                    self.status_msg = Some((format!("Kaydedildi: {}", path.display()), false));
                }
                Err(e) => self.status_msg = Some((e, true)),
            }
        } else {
            self.save_pdf_as_dialog();
        }
    }

    pub fn paths_equal_normalized(a: &std::path::Path, b: &std::path::Path) -> bool {
        let norm = |p: &std::path::Path| -> String {
            let abs = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
            let s = abs.to_string_lossy();
            let stripped = s.strip_prefix(r"\\?\").unwrap_or(&s);
            let unified = stripped.replace('/', "\\");
            #[cfg(windows)]
            {
                unified.to_ascii_lowercase()
            }
            #[cfg(not(windows))]
            {
                unified
            }
        };
        norm(a) == norm(b)
    }

    pub fn is_blocked_encrypted_overwrite(&self, target: &std::path::Path) -> bool {
        if !self.ws.is_source_encrypted() {
            return false;
        }
        self.ws
            .source_path
            .as_deref()
            .is_some_and(|src| Self::paths_equal_normalized(src, target))
    }

    pub fn save_pdf_to_path_checked(&mut self, dst: PathBuf) -> Result<(), String> {
        if self.is_blocked_encrypted_overwrite(&dst) {
            let msg = "Şifreli kaynak PDF doğrudan düz metin olarak üzerine yazılamaz! Farklı bir dosya adı seçin veya Güvenlik penceresinden şifreli kaydedin."
                .to_string();
            self.status_msg = Some((msg.clone(), true));
            return Err(msg);
        }
        match self.ws.save_to(&dst) {
            Ok(()) => {
                self.ws.source_encryption_info = None;
                self.settings.push_recent(&dst);
                self.status_msg = Some((format!("Kaydedildi: {}", dst.display()), false));
                Ok(())
            }
            Err(e) => {
                self.status_msg = Some((e.clone(), true));
                Err(e)
            }
        }
    }

    pub fn default_save_as_filename(&self) -> String {
        if self.ws.is_source_encrypted() {
            let stem = self
                .ws
                .source_path
                .as_ref()
                .and_then(|p| p.file_stem())
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("AnvilPress_Belge");
            return format!("{}_acik.pdf", stem);
        }
        self.ws
            .source_path
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("AnvilPress_Belge.pdf")
            .to_string()
    }

    pub fn save_pdf_as_dialog(&mut self) {
        if !self.ws.is_open() {
            return;
        }
        let default_name = self.default_save_as_filename();
        let mut dlg = rfd::FileDialog::new()
            .set_title("PDF Olarak Kaydet")
            .set_file_name(&default_name)
            .add_filter("PDF (*.pdf)", &["pdf"]);
        if let Some(dir) = self.ws.source_path.as_ref().and_then(|p| p.parent()) {
            dlg = dlg.set_directory(dir);
        }
        if let Some(dst) = dlg.save_file() {
            let _ = self.save_pdf_to_path_checked(dst);
        }
    }

    /// Önbellekte hazır sayfa dokusunu döndürür; yoksa arka plan işçisine tek bir istek gönderir (ASLA bloklamaz!).
    pub fn get_or_request_page_texture(
        &mut self,
        page_idx: usize,
        max_px: u32,
    ) -> Option<TextureHandle> {
        let bucket = ((max_px + 32) / 64 * 64).clamp(640, 2400);
        let key = (self.ws.revision, page_idx, bucket);
        if let Some(t) = self.page_textures.get(&key).cloned() {
            if let Some(pos) = self.page_tex_lru.iter().position(|k| *k == key) {
                self.page_tex_lru.remove(pos);
            }
            self.page_tex_lru.push_back(key);
            return Some(t);
        }
        // Yakın çözünürlükte önbellekteki mevcut bir kopyayı geçici olarak göster (sıfır yanıp sönme!)
        let fallback = self
            .page_textures
            .iter()
            .find(|((rev, idx, _), _)| *rev == self.ws.revision && *idx == page_idx)
            .map(|(_, t)| t.clone())
            .or_else(|| self.thumb_textures.get(&(self.ws.revision, page_idx)).cloned());

        if !self.in_flight_pages.contains(&key)
            && !self.failed_pages.contains(&(self.ws.revision, page_idx))
        {
            if let Some(ref bytes) = self.ws.bytes {
                self.in_flight_pages.insert(key);
                let _ = self.worker_tx.send(WorkerReq::RenderPage {
                    rev: self.ws.revision,
                    bytes: Arc::clone(bytes),
                    page_idx,
                    max_px: bucket,
                });
            }
        }
        fallback
    }

    fn get_or_request_thumb_texture(&mut self, page_idx: usize) -> Option<TextureHandle> {
        let key = (self.ws.revision, page_idx);
        if let Some(t) = self.thumb_textures.get(&key).cloned() {
            if let Some(pos) = self.thumb_tex_lru.iter().position(|k| *k == key) {
                self.thumb_tex_lru.remove(pos);
            }
            self.thumb_tex_lru.push_back(key);
            return Some(t);
        }
        if !self.in_flight_thumbs.contains(&key) && !self.failed_pages.contains(&key) {
            if let Some(ref bytes) = self.ws.bytes {
                self.in_flight_thumbs.insert(key);
                let _ = self.worker_tx.send(WorkerReq::RenderThumb {
                    rev: self.ws.revision,
                    bytes: Arc::clone(bytes),
                    page_idx,
                });
            }
        }
        None
    }

    fn poll_worker(&mut self, ctx: &egui::Context) {
        while let Ok(resp) = self.worker_rx.try_recv() {
            match resp {
                WorkerResp::Opened {
                    gen_id,
                    path,
                    result,
                } => {
                    if gen_id != self.io_generation {
                        continue;
                    }
                    self.busy_label = None;
                    match result {
                        Ok((arc, sizes, enc_info)) => {
                            let count = sizes.len();
                            self.ws.set_loaded_document_with_encryption(
                                arc,
                                sizes,
                                Some(path.clone()),
                                enc_info,
                            );
                            self.last_extracted_pdf = None;
                            self.command_modal = None;
                            self.modal_error = None;
                            self.viewing_note = None;
                            self.print_state.open = false;
                            self.print_state.custom_range.clear();
                            self.print_state.status_msg = None;
                            self.form_fill_state.open = false;
                            self.form_fill_state.fields.clear();
                            self.bookmarks_state.open = false;
                            self.bookmarks_state.items.clear();
                            self.search_hits.clear();
                            self.search_total_occurrences = 0;
                            self.search_matching_lines = 0;
                            self.search_idx = 0;
                            self.search_pending_since = None;
                            self.search_busy = false;
                            self.password_prompt.close_and_clear();
                            self.security_modal.close_and_clear();
                            self.grid_selected_pages.clear();
                            self.grid_anchor_page = None;
                            self.redaction_state.last_audit_report = None;
                            self.jump_to_page(0);
                            self.clear_pending_overlays();
                            self.clear_pending_redaction_state();
                            self.invalidate_textures();
                            self.settings.push_recent(&path);
                            let name = path
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("PDF");
                            self.status_msg = Some((
                                format!("'{}' açıldı ({} sayfa).", name, count),
                                false,
                            ));
                        }
                        Err(e) => {
                            self.password_prompt.close_and_clear();
                            self.status_msg = Some((e, true));
                        }
                    }
                }
                WorkerResp::PasswordRequired {
                    gen_id,
                    path,
                    wrong_password,
                } => {
                    if gen_id != self.io_generation {
                        continue;
                    }
                    self.busy_label = None;
                    self.password_prompt.open = true;
                    self.password_prompt.path = Some(path);
                    if wrong_password {
                        zeroize_string(&mut self.password_prompt.password_input);
                        self.password_prompt.show_password = false;
                        self.password_prompt.error =
                            Some("Girilen parola yanlış. Lütfen tekrar deneyin.".to_string());
                    } else {
                        self.password_prompt.error = None;
                    }
                }
                WorkerResp::EncryptedSaved {
                    target,
                    alg_label,
                    result,
                } => {
                    self.busy_label = None;
                    match result {
                        Ok(enc_info) => {
                            if self.ws.source_path.as_ref() == Some(&target) {
                                self.ws.dirty = false;
                                self.ws.source_encryption_info = enc_info;
                            }
                            self.security_modal.close_and_clear();
                            self.status_msg = Some((
                                format!(
                                    "Şifreli PDF kaydedildi ({}): {}",
                                    alg_label,
                                    target
                                        .file_name()
                                        .and_then(|s| s.to_str())
                                        .unwrap_or("PDF")
                                ),
                                false,
                            ));
                        }
                        Err(e) => {
                            self.security_modal.error = Some(e.clone());
                            self.status_msg = Some((e, true));
                        }
                    }
                }
                WorkerResp::TextSpansSkipped { rev, page_idx } => {
                    self.in_flight_text_spans.remove(&(rev, page_idx));
                }
                WorkerResp::AllNotesExtracted { rev, notes } => {
                    self.ws.set_all_page_notes_cache(rev, notes);
                }
                WorkerResp::ThumbSkipped { rev, page_idx } => {
                    self.in_flight_thumbs.remove(&(rev, page_idx));
                }
                WorkerResp::PageTextSpansExtracted {
                    rev,
                    page_idx,
                    spans,
                } => {
                    self.in_flight_text_spans.remove(&(rev, page_idx));
                    if rev == self.ws.revision {
                        self.page_text_spans_cache.insert((rev, page_idx), spans);
                        while self.page_text_spans_cache.len() > MAX_TEXT_SPAN_PAGES {
                            let cur = self.current_page;
                            if let Some(&farthest_key) = self
                                .page_text_spans_cache
                                .keys()
                                .filter(|&&(_, p)| p != page_idx)
                                .max_by_key(|&&(_, p)| p.abs_diff(cur))
                            {
                                self.page_text_spans_cache.remove(&farthest_key);
                            } else {
                                break;
                            }
                        }
                    }
                }
                WorkerResp::Merged {
                    gen_id,
                    added_hint,
                    first_path,
                    result,
                } => {
                    if gen_id != self.io_generation {
                        continue;
                    }
                    self.busy_label = None;
                    match result {
                        Ok(bytes) => {
                            let was_open = self.ws.is_open();
                            let r = if was_open {
                                self.ws.selected_page = self.current_page;
                                self.ws.commit_edited_bytes(bytes)
                            } else {
                                self.ws.open_bytes(bytes, None).map(|()| {
                                    self.ws.mark_unsaved_new();
                                })
                            };
                            match r {
                                Ok(()) => {
                                    if !was_open {
                                        self.current_page = 0;
                                        self.password_prompt.close_and_clear();
                                        self.security_modal.close_and_clear();
                                    }
                                    self.clear_pending_overlays();
                                    self.clear_pending_redaction_state();
                                    self.invalidate_textures();
                                    if let Some(fp) = first_path {
                                        self.settings.push_recent(&fp);
                                    }
                                    self.status_msg = Some((
                                        format!("{} sayfa birleştirildi.", added_hint),
                                        false,
                                    ));
                                }
                                Err(e) => self.status_msg = Some((e, true)),
                            }
                        }
                        Err(e) => self.status_msg = Some((e, true)),
                    }
                }
                WorkerResp::PageRendered {
                    rev,
                    page_idx,
                    bucket,
                    result,
                } => {
                    let key = (rev, page_idx, bucket);
                    self.in_flight_pages.remove(&key);
                    if rev != self.ws.revision {
                        continue;
                    }
                    match result {
                        Ok((w, h, rgba)) if w > 0 && h > 0 && rgba.len() == w * h * 4 => {
                            let img = ColorImage::from_rgba_unmultiplied([w, h], &rgba);
                            let tex = ctx.load_texture(
                                format!("ap_p_{}_{}_{}", rev, page_idx, bucket),
                                img,
                                TextureOptions::LINEAR,
                            );
                            // Aynı sayfanın eski yakınlaştırma kovalarını hemen boşalt (VRAM şişmesini önle!)
                            let stale: Vec<_> = self
                                .page_textures
                                .keys()
                                .copied()
                                .filter(|&(r, p, b)| r == rev && p == page_idx && b != bucket)
                                .collect();
                            for sk in stale {
                                self.page_textures.remove(&sk);
                                self.page_tex_lru.retain(|k| *k != sk);
                            }
                            self.page_textures.insert(key, tex);
                            self.page_tex_lru.retain(|k| *k != key);
                            self.page_tex_lru.push_back(key);
                            while self.page_tex_lru.len() > MAX_PAGE_TEXTURES {
                                if let Some(old) = self.page_tex_lru.pop_front() {
                                    self.page_textures.remove(&old);
                                }
                            }
                        }
                        Ok(_) => {
                            self.failed_pages.insert((rev, page_idx));
                        }
                        Err(e) => {
                            self.failed_pages.insert((rev, page_idx));
                            self.status_msg = Some((e, true));
                        }
                    }
                }
                WorkerResp::PageSkipped {
                    rev,
                    page_idx,
                    bucket,
                } => {
                    self.in_flight_pages.remove(&(rev, page_idx, bucket));
                }
                WorkerResp::ThumbRendered {
                    rev,
                    page_idx,
                    result,
                } => {
                    let key = (rev, page_idx);
                    self.in_flight_thumbs.remove(&key);
                    if rev != self.ws.revision {
                        continue;
                    }
                    if let Ok((w, h, rgba)) = result {
                        if w > 0 && h > 0 && rgba.len() == w * h * 4 {
                            let img = ColorImage::from_rgba_unmultiplied([w, h], &rgba);
                            let tex = ctx.load_texture(
                                format!("ap_t_{}_{}", rev, page_idx),
                                img,
                                TextureOptions::LINEAR,
                            );
                            self.thumb_textures.insert(key, tex);
                            self.thumb_tex_lru.retain(|k| *k != key);
                            self.thumb_tex_lru.push_back(key);
                            while self.thumb_tex_lru.len() > MAX_THUMB_TEXTURES {
                                if let Some(old) = self.thumb_tex_lru.pop_front() {
                                    self.thumb_textures.remove(&old);
                                }
                            }
                        }
                    }
                }
                WorkerResp::SearchDone {
                    rev,
                    query,
                    turkish_exact,
                    whole_word,
                    results,
                } => {
                    self.search_busy = false;
                    if rev != self.ws.revision
                        || query != self.search_query
                        || turkish_exact != self.search_turkish_exact
                        || whole_word != self.search_whole_word
                    {
                        continue;
                    }
                    self.search_total_occurrences = results.total_occurrences;
                    self.search_matching_lines = results.matching_lines;
                    self.search_hits = results.hits;
                    self.search_idx = 0;
                    if let Some(first) = self.search_hits.first() {
                        let pg = first.page_index;
                        self.jump_to_page(pg);
                    }
                }
                WorkerResp::CompressDone { rev, result } => {
                    if rev != self.ws.revision {
                        continue;
                    }
                    self.busy_label = None;
                    match result {
                        Ok((out, before, after)) => {
                            let keep = self.current_page;
                            self.ws.selected_page = keep;
                            if let Err(e) = self.ws.commit_edited_bytes(out) {
                                self.status_msg = Some((e, true));
                            } else {
                                self.invalidate_textures();
                                self.lock_page_view(keep);
                                let saved_pct =
                                    (100.0 - (after as f64 * 100.0 / before.max(1) as f64))
                                        .max(0.0);
                                self.status_msg = Some((
                                    format!(
                                        "Sıkıştırıldı: {:.0} KB → {:.0} KB (%{:.1} küçüldü).",
                                        before as f64 / 1024.0,
                                        after as f64 / 1024.0,
                                        saved_pct
                                    ),
                                    false,
                                ));
                            }
                        }
                        Err(e) => self.status_msg = Some((e, true)),
                    }
                }
                WorkerResp::OcrDone { rev, result } => {
                    if rev != self.ws.revision {
                        continue;
                    }
                    self.busy_label = None;
                    match result {
                        Ok((Some(out), n)) => {
                            let keep = self.current_page;
                            self.ws.selected_page = keep;
                            if let Err(e) = self.ws.commit_edited_bytes(out) {
                                self.status_msg = Some((e, true));
                            } else {
                                self.invalidate_textures();
                                self.lock_page_view(keep);
                                self.status_msg = Some((
                                    format!("{} sayfaya aranabilir OCR metin katmanı eklendi.", n),
                                    false,
                                ));
                            }
                        }
                        Ok((None, _)) => {
                            self.status_msg = Some((
                                "Seçili sayfalarda zaten seçilebilir metin var veya metin algılanamadı."
                                    .into(),
                                false,
                            ));
                        }
                        Err(e) => self.status_msg = Some((e, true)),
                    }
                }
                WorkerResp::ConvertDone { target, result } => {
                    self.busy_label = None;
                    match result {
                        Ok(()) => {
                            self.status_msg = Some((
                                format!("Kaydedildi: {}", target.display()),
                                false,
                            ));
                        }
                        Err(e) => self.status_msg = Some((e, true)),
                    }
                }
                WorkerResp::ExtractDone {
                    target,
                    page_count,
                    result,
                } => {
                    self.busy_label = None;
                    match result {
                        Ok(()) => {
                            self.last_extracted_pdf = Some(target.clone());
                            if let Some(CommandModal::Extract {
                                last_saved_path,
                                last_saved_count,
                                ..
                            }) = self.command_modal.as_mut()
                            {
                                *last_saved_path = Some(target.clone());
                                *last_saved_count = page_count;
                            }
                            self.status_msg = Some((
                                format!(
                                    "{} sayfa çıkarıldı: {}",
                                    page_count,
                                    target.display()
                                ),
                                false,
                            ));
                        }
                        Err(e) => {
                            self.modal_error = Some(e.clone());
                            self.status_msg = Some((e, true));
                        }
                    }
                }
                WorkerResp::PageImagesInspected {
                    rev,
                    page_idx,
                    result,
                } => {
                    self.in_flight_img_inspect.remove(&(rev, page_idx));
                    if rev != self.ws.revision {
                        continue;
                    }
                    match result {
                        Ok(imgs) => {
                            self.page_images_cache.insert((rev, page_idx), imgs);
                        }
                        Err(e) => {
                            self.page_images_cache.insert((rev, page_idx), Vec::new());
                            self.status_msg = Some((e, true));
                        }
                    }
                    while self.page_images_cache.len() > MAX_IMAGE_META_PAGES {
                        let cur = self.current_page;
                        if let Some(&farthest_key) = self
                            .page_images_cache
                            .keys()
                            .filter(|&&(_, p)| p != page_idx)
                            .max_by_key(|&&(_, p)| p.abs_diff(cur))
                        {
                            self.page_images_cache.remove(&farthest_key);
                        } else {
                            break;
                        }
                    }
                }
                WorkerResp::ImagePreviewExtracted {
                    rev,
                    page_idx,
                    img_index,
                    result,
                } => {
                    if rev != self.ws.revision {
                        continue;
                    }
                    if let Ok((w, h, rgba)) = result {
                        if let Some(ref mut sel) = self.selected_image {
                            if sel.page_idx == page_idx && sel.info.index == img_index {
                                sel.preview_rgba = Some((w, h, rgba));
                                sel.preview_tex = None;
                            }
                        }
                    }
                }
                WorkerResp::ImageOpDone { rev, label, result } => {
                    if rev != self.ws.revision {
                        continue;
                    }
                    self.busy_label = None;
                    match result {
                        Ok(new_bytes) => {
                            let keep = self.current_page;
                            self.ws.selected_page = keep;
                            if let Err(e) = self.ws.commit_edited_bytes(new_bytes) {
                                self.status_msg = Some((e, true));
                            } else {
                                self.invalidate_textures();
                                self.lock_page_view(keep);
                                self.status_msg = Some((label, false));
                                if self.tool_mode == ToolMode::EditImage {
                                    self.request_inspect_page_images(self.current_page);
                                }
                            }
                        }
                        Err(e) => self.status_msg = Some((e, true)),
                    }
                }
                WorkerResp::OutlinesLoaded { rev, items } => {
                    self.outlines_loading = false;
                    if rev != self.ws.revision {
                        continue;
                    }
                    self.outlines = items;
                    self.outlines_loaded_rev = Some(rev);
                }
                WorkerResp::MetadataLoaded { rev, result } => {
                    if rev != self.ws.revision {
                        continue;
                    }
                    self.busy_label = None;
                    match result {
                        Ok((info, page_w_mm, page_h_mm)) => {
                            let title = info.title.clone();
                            let author = info.author.clone();
                            let subject = info.subject.clone();
                            let keywords = info.keywords.clone();
                            self.command_modal = Some(CommandModal::DocProperties {
                                info,
                                title,
                                author,
                                subject,
                                keywords,
                                page_w_mm,
                                page_h_mm,
                            });
                        }
                        Err(e) => self.status_msg = Some((e, true)),
                    }
                }
                WorkerResp::EmbeddedImagesExtracted { out_dir, result } => {
                    self.busy_label = None;
                    match result {
                        Ok(list) => {
                            if list.is_empty() {
                                self.status_msg = Some((
                                    "Bu PDF belgesinde çıkarılabilir gömülü görsel bulunamadı."
                                        .to_string(),
                                    false,
                                ));
                            } else {
                                self.status_msg = Some((
                                    format!(
                                        "{} görsel çıkarıldı: {}",
                                        list.len(),
                                        out_dir.display()
                                    ),
                                    false,
                                ));
                            }
                        }
                        Err(e) => self.status_msg = Some((e, true)),
                    }
                }
                WorkerResp::PageTextExtracted {
                    rev,
                    page_idx,
                    result,
                } => {
                    if rev != self.ws.revision {
                        continue;
                    }
                    self.busy_label = None;
                    match result {
                        Ok(txt) => {
                            if txt.is_empty() {
                                self.status_msg = Some((
                                    format!(
                                        "Sayfa {} üzerinde seçilebilir metin bulunamadı (taranmış sayfa için OCR kullanabilirsiniz).",
                                        page_idx + 1
                                    ),
                                    false,
                                ));
                            } else {
                                self.command_modal = Some(CommandModal::PageTextViewer {
                                    page_idx,
                                    text: txt,
                                });
                            }
                        }
                        Err(e) => self.status_msg = Some((e, true)),
                    }
                }
                WorkerResp::SplitTwoDone { out1, out2, result } => {
                    self.busy_label = None;
                    match result {
                        Ok((c1, c2)) => {
                            let n1 = out1
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("bolum1.pdf");
                            let n2 = out2
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("bolum2.pdf");
                            self.status_msg = Some((
                                format!(
                                    "PDF 2 ayrı dosyaya bölündü: {} ({} sayfa) ve {} ({} sayfa).",
                                    n1, c1, n2, c2
                                ),
                                false,
                            ));
                        }
                        Err(e) => self.status_msg = Some((e, true)),
                    }
                }
                WorkerResp::CompareDone { req_id, result } => {
                    if req_id != self.compare_state.req_id {
                        continue;
                    }
                    self.compare_state.busy = false;
                    match result {
                        Ok((report, bytes_a, bytes_b)) => {
                            self.compare_state.report = Some(report);
                            self.compare_state.bytes_a = Some(bytes_a);
                            self.compare_state.bytes_b = Some(bytes_b);
                            self.compare_state.error = None;
                            self.request_render_compare_page_async(0);
                        }
                        Err(e) => {
                            self.compare_state.error = Some(e);
                        }
                    }
                }
                WorkerResp::ComparePageRendered {
                    req_id,
                    page_idx,
                    img_a,
                    img_b,
                } => {
                    if req_id != self.compare_state.req_id {
                        continue;
                    }
                    self.compare_state.rendering_page = false;
                    if let Some((w, h, rgba)) = img_a {
                        if w > 0 && h > 0 && rgba.len() == w * h * 4 {
                            let tex = ctx.load_texture(
                                format!("ap_cmp_a_{}_{}", req_id, page_idx),
                                ColorImage::from_rgba_unmultiplied([w, h], &rgba),
                                TextureOptions::LINEAR,
                            );
                            self.compare_state.tex_a = Some((page_idx, tex));
                        } else {
                            self.compare_state.tex_a = None;
                        }
                    } else {
                        self.compare_state.tex_a = None;
                    }
                    if let Some((w, h, rgba)) = img_b {
                        if w > 0 && h > 0 && rgba.len() == w * h * 4 {
                            let tex = ctx.load_texture(
                                format!("ap_cmp_b_{}_{}", req_id, page_idx),
                                ColorImage::from_rgba_unmultiplied([w, h], &rgba),
                                TextureOptions::LINEAR,
                            );
                            self.compare_state.tex_b = Some((page_idx, tex));
                        } else {
                            self.compare_state.tex_b = None;
                        }
                    } else {
                        self.compare_state.tex_b = None;
                    }
                }
                WorkerResp::FormFieldsLoaded { rev, result } => {
                    if rev != self.ws.revision {
                        continue;
                    }
                    self.form_fill_state.loading = false;
                    self.form_fill_state.loaded_rev = Some(rev);
                    match result {
                        Ok(fields) => {
                            self.form_fill_state.fields = fields;
                            self.form_fill_state.error = None;
                        }
                        Err(e) => {
                            self.form_fill_state.error = Some(e);
                        }
                    }
                }
                WorkerResp::FormSaved {
                    target,
                    flatten,
                    result,
                } => {
                    self.form_fill_state.saving = false;
                    self.busy_label = None;
                    match result {
                        Ok(()) => {
                            let label = if flatten {
                                format!(
                                    "Form düzleştirilerek (salt-okunur) kaydedildi: {}",
                                    target.display()
                                )
                            } else {
                                format!("Doldurulmuş form kaydedildi: {}", target.display())
                            };
                            self.status_msg = Some((label, false));
                            self.form_fill_state.open = false;
                        }
                        Err(e) => {
                            self.form_fill_state.error = Some(e.clone());
                            self.status_msg = Some((e, true));
                        }
                    }
                }
            }
        }

        // Gecikmeli (debounced 250ms) asenkron arama tetikleyici
        if let Some(since) = self.search_pending_since {
            if since.elapsed().as_millis() >= 250 {
                self.search_pending_since = None;
                self.dispatch_search_now();
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(60));
            }
        }
    }

    fn dispatch_search_now(&mut self) {
        if self.search_query.trim().is_empty() {
            self.search_hits.clear();
            self.search_total_occurrences = 0;
            self.search_matching_lines = 0;
            self.search_idx = 0;
            self.search_busy = false;
            return;
        }
        if let Some(ref bytes) = self.ws.bytes {
            self.search_busy = true;
            let _ = self.worker_tx.send(WorkerReq::Search {
                rev: self.ws.revision,
                bytes: Arc::clone(bytes),
                page_count: self.ws.page_count(),
                query: self.search_query.clone(),
                turkish_exact: self.search_turkish_exact,
                whole_word: self.search_whole_word,
            });
        }
    }

    fn poll_updates(&mut self, ctx: &egui::Context) {
        while let Ok(ev) = self.update_rx.try_recv() {
            match ev {
                UpdateEvent::UpToDate => {}
                UpdateEvent::Available(info) => {
                    self.status_msg = Some((
                        format!("Yeni AnvilPress v{} sürümü hazır!", info.version),
                        false,
                    ));
                    self.available_update = Some(info);
                }
                UpdateEvent::Error(err) => {
                    if self.settings_modal_open {
                        self.status_msg = Some((err, true));
                    }
                }
                UpdateEvent::InstallStarted => {
                    self.allow_close_confirmed = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                UpdateEvent::InstallError(e) => {
                    self.status_msg = Some((e, true));
                }
            }
        }
    }

    pub fn handle_dropped_paths(&mut self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        let mut seen: HashSet<String> = HashSet::with_capacity(paths.len());
        let mut pdfs = Vec::new();
        let mut rejected_names = Vec::new();
        for p in paths {
            let norm_key = if cfg!(windows) {
                p.to_string_lossy().replace('/', "\\").to_ascii_lowercase()
            } else {
                p.to_string_lossy().into_owned()
            };
            if !seen.insert(norm_key) {
                continue;
            }
            let is_valid_pdf = p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.eq_ignore_ascii_case("pdf"))
                    .unwrap_or(false)
                && std::fs::metadata(&p).map(|m| m.len() > 0).unwrap_or(false);
            if is_valid_pdf {
                pdfs.push(p);
            } else {
                let n = p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("öğe")
                    .to_string();
                rejected_names.push(n);
            }
        }
        let rejected_summary = if rejected_names.len() > 4 {
            format!(
                "{} (+{} diğer)",
                rejected_names[..4].join(", "),
                rejected_names.len() - 4
            )
        } else {
            rejected_names.join(", ")
        };
        if pdfs.is_empty() {
            self.status_msg = Some((
                format!(
                    "Yalnızca boş olmayan .pdf dosyaları bırakılabilir (desteklenmeyen/boş: {}).",
                    rejected_summary
                ),
                true,
            ));
            return;
        }
        if !rejected_names.is_empty() {
            self.status_msg = Some((
                format!(
                    "{} geçersiz/boş öğe atlandı ({}).",
                    rejected_names.len(),
                    rejected_summary
                ),
                true,
            ));
        }
        if self.ws.is_open() {
            // Açık belgenin üzerine sessizce birleştirme YAPMA — kullanıcıya sor!
            self.pending_drop_prompt = Some(pdfs);
        } else if pdfs.len() == 1 {
            self.request_open_pdf_async(pdfs.remove(0));
        } else {
            self.request_merge_pdfs_async(pdfs, None);
        }
    }

    fn handle_close_request(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.viewport().close_requested())
            && self.ws.dirty
            && !self.allow_close_confirmed
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.pending_dirty_action = Some(PendingDirtyAction::CloseApp);
            self.confirm_close_open = true;
        }
    }

    fn handle_shortcuts_and_zoom(&mut self, ctx: &egui::Context) {
        let modal_open = self.signature_modal_open
            || self.convert_modal_open
            || self.print_state.open
            || self.settings_modal_open
            || self.command_modal.is_some()
            || self.viewing_note.is_some()
            || self.pending_drop_prompt.is_some()
            || self.confirm_close_open
            || self.compare_state.open
            || self.form_fill_state.open
            || self.redaction_state.open
            || self.password_prompt.open
            || self.security_modal.open
            || self.bookmarks_state.open
            || self.feedback_state.open;

        // Ctrl + MouseWheel: kesin ±%10 ayrık yakınlaştırma (mevcut `last_effective_scale` üzerinden sıçramasız!)
        if self.ws.is_open() && !modal_open {
            let mut wheel_steps: i32 = 0;
            ctx.input(|i| {
                let ctrl = (i.modifiers.ctrl || i.modifiers.command) && !i.modifiers.alt;
                if ctrl {
                    for ev in &i.events {
                        if let Event::MouseWheel { delta, .. } = ev {
                            if delta.y > 0.0 {
                                wheel_steps += 1;
                            } else if delta.y < 0.0 {
                                wheel_steps -= 1;
                            }
                        }
                    }
                }
            });
            if wheel_steps != 0 {
                if self.zoom_fit || self.zoom_fit_width {
                    self.zoom_scale = self.last_effective_scale;
                    self.zoom_fit = false;
                    self.zoom_fit_width = false;
                }
                self.zoom_scale = (self.zoom_scale + wheel_steps as f32 * 0.10).clamp(0.25, 3.0);
                self.clear_text_selection();
            }
        }

        let ctrl = ctx.input(|i| (i.modifiers.ctrl || i.modifiers.command) && !i.modifiers.alt);
        let shift = ctx.input(|i| i.modifiers.shift);
        let typing = ctx.wants_keyboard_input();

        if modal_open {
            // Açık bir ComboBox / açılır liste varken Esc yalnızca açılır listeyi kapatmalı,
            // üstteki tüm modalı silmemeli! Çoklu modalda tek Esc yalnızca en üstteki katmanı kapatır.
            if !ctx.memory(|m| m.any_popup_open())
                && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape))
            {
                if self.confirm_close_open {
                    self.confirm_close_open = false;
                    self.pending_dirty_action = None;
                } else if self.pending_drop_prompt.is_some() {
                    self.pending_drop_prompt = None;
                } else if self.password_prompt.open {
                    self.password_prompt.close_and_clear();
                } else if self.command_modal.is_some() {
                    self.command_modal = None;
                } else if self.viewing_note.is_some() {
                    self.viewing_note = None;
                } else if self.security_modal.open {
                    self.security_modal.close_and_clear();
                } else if self.redaction_state.open {
                    self.redaction_state.open = false;
                } else if self.form_fill_state.open {
                    self.form_fill_state.open = false;
                } else if self.compare_state.open {
                    self.compare_state.close_and_release();
                } else if self.signature_modal_open {
                    self.signature_modal_open = false;
                } else if self.convert_modal_open {
                    self.convert_modal_open = false;
                } else if self.print_state.open {
                    self.print_state.open = false;
                } else if self.bookmarks_state.open {
                    self.bookmarks_state.open = false;
                } else if self.feedback_state.open {
                    self.feedback_state.open = false;
                } else if self.settings_modal_open {
                    self.settings_modal_open = false;
                }
            }
            return;
        }

        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            if !self.text_sel_result.text.is_empty() || self.text_sel_drag_start.is_some() {
                self.clear_text_selection();
            } else if self.selected_image.is_some() {
                self.selected_image = None;
            } else if self.tool_mode != ToolMode::Browse {
                self.clear_pending_overlays();
            } else if self.search_open {
                self.search_open = false;
                self.search_hits.clear();
                self.search_total_occurrences = 0;
                self.search_matching_lines = 0;
                self.search_idx = 0;
                self.search_pending_since = None;
                self.search_busy = false;
            } else if self.status_msg.is_some() {
                self.status_msg = None;
            }
        }

        if !typing
            && ctrl
            && ctx.input(|i| i.key_pressed(Key::C))
            && !self.text_sel_result.text.is_empty()
        {
            ctx.copy_text(self.text_sel_result.text.clone());
            self.status_msg = Some(("Seçili metin panoya kopyalandı.".into(), false));
        }

        if ctrl && ctx.input(|i| i.key_pressed(Key::O)) {
            self.open_pdf_dialog();
        }
        if ctrl && ctx.input(|i| i.key_pressed(Key::S)) && self.ws.is_open() {
            if shift {
                self.save_pdf_as_dialog();
            } else {
                self.save_pdf_smart();
            }
        }
        if ctrl && ctx.input(|i| i.key_pressed(Key::P)) && self.ws.is_open() {
            self.print_state.open_for_doc(self.current_page, ctx);
        }
        if ctrl && ctx.input(|i| i.key_pressed(Key::F)) && self.ws.is_open() {
            self.search_open = true;
        }
        if ctrl && ctx.input(|i| i.key_pressed(Key::G)) && self.ws.is_open() {
            self.focus_page_jump = true;
        }
        if ctrl && ctx.input(|i| i.key_pressed(Key::D)) && self.ws.is_open() && self.busy_label.is_none() {
            self.request_read_metadata_async();
        }
        if ctrl && self.ws.is_open() {
            if ctx.input(|i| i.key_pressed(Key::Num0)) {
                self.zoom_fit = true;
                self.zoom_fit_width = false;
                self.clear_text_selection();
            } else if ctx.input(|i| i.key_pressed(Key::Num1)) {
                self.zoom_fit = false;
                self.zoom_fit_width = false;
                self.zoom_scale = 1.0;
                self.clear_text_selection();
            } else if ctx.input(|i| i.key_pressed(Key::Num2)) {
                self.zoom_fit = false;
                self.zoom_fit_width = true;
                self.clear_text_selection();
            } else if ctx.input(|i| i.key_pressed(Key::Plus) || i.key_pressed(Key::Equals)) {
                if self.zoom_fit || self.zoom_fit_width {
                    self.zoom_scale = self.last_effective_scale;
                    self.zoom_fit = false;
                    self.zoom_fit_width = false;
                }
                self.zoom_scale = (self.zoom_scale + 0.10).clamp(0.25, 3.0);
                self.clear_text_selection();
            } else if ctx.input(|i| i.key_pressed(Key::Minus)) {
                if self.zoom_fit || self.zoom_fit_width {
                    self.zoom_scale = self.last_effective_scale;
                    self.zoom_fit = false;
                    self.zoom_fit_width = false;
                }
                self.zoom_scale = (self.zoom_scale - 0.10).clamp(0.25, 3.0);
                self.clear_text_selection();
            }
        }

        // Metin kutusunda yazarken Ctrl+Z/Ctrl+Y/Enter/PageUp-Down belgeyi ETKİLEMEMELİ (H2)!
        if !typing {
            if ctrl && ctx.input(|i| i.key_pressed(Key::Z)) && !shift && self.ws.can_undo() {
                if let Err(e) = self.perform_undo() {
                    self.status_msg = Some((e, true));
                }
            }
            if ctrl
                && (ctx.input(|i| i.key_pressed(Key::Y))
                    || (shift && ctx.input(|i| i.key_pressed(Key::Z))))
                && self.ws.can_redo()
            {
                if let Err(e) = self.perform_redo() {
                    self.status_msg = Some((e, true));
                }
            }
            if self.ws.is_open() {
                let total = self.ws.page_count();
                if ctx.input(|i| i.key_pressed(Key::PageDown)) && self.current_page + 1 < total {
                    self.jump_to_page(self.current_page + 1);
                }
                if ctx.input(|i| i.key_pressed(Key::PageUp)) && self.current_page > 0 {
                    self.jump_to_page(self.current_page - 1);
                }
                if ctx.input(|i| i.key_pressed(Key::Home)) && total > 0 {
                    self.jump_to_page(0);
                }
                if ctx.input(|i| i.key_pressed(Key::End)) && total > 0 {
                    self.jump_to_page(total - 1);
                }
                if self.search_open
                    && !self.search_hits.is_empty()
                    && self.tool_mode != ToolMode::PlaceImage
                    && !(self.tool_mode == ToolMode::EditImage && self.selected_image.is_some())
                {
                    if ctx.input(|i| i.key_pressed(Key::Enter)) {
                        self.navigate_search_hit(if shift { -1 } else { 1 });
                    } else if ctx.input(|i| i.key_pressed(Key::ArrowDown)) {
                        self.navigate_search_hit(1);
                    } else if ctx.input(|i| i.key_pressed(Key::ArrowUp)) {
                        self.navigate_search_hit(-1);
                    }
                }
            }
            if self.tool_mode == ToolMode::PlaceImage && ctx.input(|i| i.key_pressed(Key::Enter)) {
                self.commit_pending_image();
            }
            if self.tool_mode == ToolMode::EditImage && self.selected_image.is_some() {
                if ctx.input(|i| i.key_pressed(Key::Delete)) && self.busy_label.is_none() {
                    self.dispatch_remove_selected_image();
                } else if ctx.input(|i| i.key_pressed(Key::Enter))
                    && self.busy_label.is_none()
                    && self
                        .selected_image
                        .as_ref()
                        .map(|s| s.has_changes())
                        .unwrap_or(false)
                {
                    self.dispatch_commit_selected_image();
                } else {
                    // Ok tuşları ile hassas konum kaydırma (Shift: 5x hızlı)
                    let step = if shift { 0.025_f32 } else { 0.005_f32 };
                    let mut dx = 0.0_f32;
                    let mut dy = 0.0_f32;
                    if ctx.input(|i| i.key_pressed(Key::ArrowLeft)) {
                        dx -= step;
                    }
                    if ctx.input(|i| i.key_pressed(Key::ArrowRight)) {
                        dx += step;
                    }
                    if ctx.input(|i| i.key_pressed(Key::ArrowUp)) {
                        dy -= step;
                    }
                    if ctx.input(|i| i.key_pressed(Key::ArrowDown)) {
                        dy += step;
                    }
                    if dx != 0.0 || dy != 0.0 {
                        if let Some(ref mut sel) = self.selected_image {
                            let r = sanitize_norm_rect(sel.edit_rect);
                            let w = r[2] - r[0];
                            let h = r[3] - r[1];
                            let nx0 = (r[0] + dx).clamp(0.0, (1.0 - w).max(0.0));
                            let ny0 = (r[1] + dy).clamp(0.0, (1.0 - h).max(0.0));
                            sel.edit_rect = [nx0, ny0, (nx0 + w).min(1.0), (ny0 + h).min(1.0)];
                        }
                    }
                }
            }
        }
    }

    fn commit_pending_image(&mut self) {
        let Some(bytes) = self.pending_image_bytes.take() else {
            return;
        };
        let is_sig = self.pending_image_is_signature;
        let prepared = apply_image_transforms_bytes(
            &bytes,
            self.pending_image_rot_cw,
            self.pending_image_flip_h,
            self.pending_image_flip_v,
        );
        match prepared.and_then(|final_bytes| {
            self.ws
                .add_image_overlay(self.current_page, self.pending_image_rect, &final_bytes)
        }) {
            Ok(()) => {
                self.invalidate_textures();
                self.pending_image_tex = None;
                self.pending_image_rot_cw = 0;
                self.pending_image_flip_h = false;
                self.pending_image_flip_v = false;
                self.tool_mode = ToolMode::Browse;
                self.status_msg = Some((
                    if is_sig {
                        "İmza sayfaya yerleştirildi.".into()
                    } else {
                        "Görsel sayfaya eklendi.".into()
                    },
                    false,
                ));
            }
            Err(e) => {
                self.pending_image_bytes = Some(bytes);
                self.status_msg = Some((e, true));
            }
        }
    }

    pub fn render_frame(&mut self, ctx: &egui::Context) {
        ctx.options_mut(|o| o.zoom_with_keyboard = false);
        win_chrome::ensure_icon_applied();
        win_chrome::ensure_safe_file_drop_registered(ctx);
        let (tb_bg, tb_txt, tb_brd, tb_dark) = self.settings.theme.window_titlebar_colors();
        win_chrome::sync_window_frame(tb_bg, tb_txt, tb_brd, tb_dark);
        self.handle_close_request(ctx);

        if self.applied_theme != Some(self.settings.theme) {
            apply_press_theme(ctx, self.settings.theme);
            self.applied_theme = Some(self.settings.theme);
        }

        let ppp = ctx.pixels_per_point().clamp(1.0, 3.0);
        if (ppp - self.last_icon_ppp).abs() > 0.05 {
            self.app_icon_tex = None;
            self.app_icon_small_tex = None;
            self.last_icon_ppp = ppp;
        }
        if self.app_icon_tex.is_none() || self.app_icon_small_tex.is_none() {
            if let Ok(img) = image::load_from_memory(crate::PRESS_ICON_PNG) {
                let rgba = img.to_rgba8();
                let large_px = (64.0 * ppp).round().clamp(64.0, 128.0) as u32;
                let small_px = (22.0 * ppp).round().clamp(22.0, 64.0) as u32;
                let large_img = image::imageops::resize(
                    &rgba,
                    large_px,
                    large_px,
                    image::imageops::FilterType::Lanczos3,
                );
                let small_img = image::imageops::resize(
                    &rgba,
                    small_px,
                    small_px,
                    image::imageops::FilterType::Lanczos3,
                );
                self.app_icon_tex = Some(ctx.load_texture(
                    "anvilpress_icon_tex",
                    ColorImage::from_rgba_unmultiplied(
                        [large_px as usize, large_px as usize],
                        large_img.as_raw(),
                    ),
                    TextureOptions::LINEAR,
                ));
                self.app_icon_small_tex = Some(ctx.load_texture(
                    "anvilpress_icon_small_tex",
                    ColorImage::from_rgba_unmultiplied(
                        [small_px as usize, small_px as usize],
                        small_img.as_raw(),
                    ),
                    TextureOptions::LINEAR,
                ));
            }
        }

        self.last_banner_rect = None;
        self.last_canvas_rect = None;
        self.ws.selected_page = self.current_page;

        self.poll_worker(ctx);
        self.poll_updates(ctx);
        if let Some(print_res) = self.print_state.poll_print_job() {
            match print_res {
                Ok(msg) => {
                    self.status_msg = Some((msg, false));
                    self.print_state.status_msg = None;
                    self.print_state.open = false;
                }
                Err(e) => {
                    self.print_state.status_msg = Some(e.clone());
                    self.status_msg = Some((e, true));
                }
            }
        }
        self.handle_shortcuts_and_zoom(ctx);

        if self.last_ram_poll.elapsed().as_secs() >= 2 {
            self.ram_mb = read_rss_mb();
            self.last_ram_poll = Instant::now();
        }

        // Güvenli Win32 `WM_DROPFILES` kuyruğu + testlerdeki `raw.dropped_files`
        let mut dropped = win_chrome::take_dropped_files();
        let raw_dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        dropped.extend(raw_dropped);
        if !dropped.is_empty() {
            self.handle_dropped_paths(dropped);
        }

        let pal = self.palette();
        let screen_w = ctx.screen_rect().width();

        // 1. Birleşik 36px çerçevesiz Fluent üst bar
        self.draw_top_bar(ctx, &pal, screen_w);

        // 2. Alt izleyici ve durum çubuğu (belge açıkken)
        if self.ws.is_open() {
            self.draw_viewer_bar(ctx, &pal);
        }

        // 3. Sol Sayfalar küçük resim paneli (görünür alana göre sanallaştırılmış!)
        if self.settings.show_pages_panel && screen_w >= 800.0 {
            self.draw_pages_panel(ctx, &pal);
        }

        // 4. Sağ Araçlar & Favoriler paneli
        if self.settings.show_tools_panel && screen_w >= 820.0 {
            self.draw_tools_panel(ctx, &pal);
        }

        // 5. Orta PDF tuvali veya Karşılama ekranı
        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(pal.canvas_bg)
                    .inner_margin(Margin::symmetric(14, 10)),
            )
            .show(ctx, |ui| {
                self.last_canvas_rect = Some(ui.max_rect());
                if let Some(ref busy) = self.busy_label.clone() {
                    self.draw_busy_banner(ui, &pal, busy);
                    ui.add_space(6.0);
                }
                if let Some((msg, is_err)) = self.status_msg.clone() {
                    self.draw_status_banner(ui, &pal, &msg, is_err);
                    ui.add_space(8.0);
                }
                if let Some(hint) = self.tool_mode.hint_tr() {
                    self.draw_mode_bar(ui, &pal, hint);
                    ui.add_space(6.0);
                }
                if self.search_open && self.ws.is_open() {
                    self.draw_search_bar(ui, &pal);
                    ui.add_space(6.0);
                }
                if self.ws.is_open() {
                    if self.view_layout == ViewLayout::GridOrganizer {
                        self.draw_grid_organizer_canvas(ui, ctx, &pal);
                    } else {
                        self.draw_pdf_canvas(ui, ctx, &pal);
                    }
                } else {
                    self.draw_welcome_view(ui, ctx, &pal);
                }
            });

        // 6. Modallar
        modals::draw_all_modals(self, ctx, &pal);

        // 7. 8 yönlü pencere yeniden boyutlandırma
        win_chrome::handle_borderless_window_resize(ctx);
    }

    fn draw_busy_banner(&self, ui: &mut Ui, pal: &PressPalette, text: &str) {
        Frame::new()
            .fill(pal.card_bg)
            .stroke(Stroke::new(1.0_f32, pal.active_pill_stroke()))
            .corner_radius(CornerRadius::same(9))
            .inner_margin(Margin::symmetric(12, 6))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        egui::RichText::new(text)
                            .font(bold_font(11.3))
                            .color(pal.text_primary),
                    );
                });
            });
    }

    fn draw_top_bar(&mut self, ctx: &egui::Context, pal: &PressPalette, screen_w: f32) {
        let light_top = self.settings.theme.has_light_title_bar();
        let on_colored_bar = !pal.dark && !light_top;
        let is_max = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        let top_fg = if on_colored_bar {
            Color32::WHITE
        } else {
            pal.text_primary
        };
        let top_muted = if on_colored_bar {
            Color32::from_rgba_unmultiplied(255, 255, 255, 210)
        } else {
            pal.text_muted
        };
        let top_icon = if on_colored_bar {
            Color32::WHITE
        } else {
            pal.icon_stroke
        };
        let bento_bar_fill = if on_colored_bar {
            Color32::from_rgba_unmultiplied(255, 255, 255, 22)
        } else {
            pal.card_bg
        };
        let bento_bar_border = if on_colored_bar {
            Color32::from_rgba_unmultiplied(255, 255, 255, 48)
        } else {
            pal.border
        };
        let v_div_col = if on_colored_bar {
            Color32::from_rgba_unmultiplied(255, 255, 255, 58)
        } else {
            pal.border
        };

        egui::TopBottomPanel::top("anvilpress_top_bar")
            .exact_height(42.0)
            .frame(
                Frame::new()
                    .fill(pal.title_bg)
                    .stroke(Stroke::new(
                        1.0_f32,
                        if on_colored_bar {
                            Color32::from_rgba_unmultiplied(0, 0, 0, 32)
                        } else {
                            pal.border
                        },
                    ))
                    .inner_margin(Margin {
                        left: 10,
                        right: 0,
                        top: 0,
                        bottom: 0,
                    }),
            )
            .show(ctx, |ui| {
                let bar_rect = ui.max_rect();
                ui.horizontal_centered(|ui| {
                    if let Some(ref tex) = self.app_icon_small_tex.as_ref().or(self.app_icon_tex.as_ref()) {
                        ui.image((tex.id(), Vec2::splat(22.0)));
                    }
                    ui.add_space(4.0);
                    let title_resp = ui.add(
                        egui::Label::new(
                            egui::RichText::new("AnvilPress")
                                .font(bold_font(13.0))
                                .color(top_fg),
                        )
                        .sense(Sense::click_and_drag()),
                    );
                    if title_resp.drag_started_by(egui::PointerButton::Primary) {
                        ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                    }
                    if title_resp.double_clicked() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!is_max));
                    }
                    if screen_w >= 1040.0 {
                        let max_ch = if screen_w >= 1220.0 { 32 } else { 20 };
                        let doc_title = self
                            .ws
                            .source_path
                            .as_ref()
                            .and_then(|p| p.file_name())
                            .and_then(|s| s.to_str())
                            .map(|s| {
                                let cut: String = s.chars().take(max_ch).collect();
                                if self.ws.dirty {
                                    format!("• {} *", cut)
                                } else {
                                    format!("• {}", cut)
                                }
                            })
                            .unwrap_or_else(|| format!("v{}", CURRENT_VERSION));
                        ui.label(
                            egui::RichText::new(doc_title)
                                .font(regular_font(10.8))
                                .color(top_muted),
                        );
                    }

                    ui.add_space(6.0);
                    // Floating Toolbar Bento Card with crisp 1px vertical group dividers
                    Frame::new()
                        .fill(bento_bar_fill)
                        .stroke(Stroke::new(1.0_f32, bento_bar_border))
                        .corner_radius(CornerRadius::same(9))
                        .inner_margin(Margin::symmetric(5, 2))
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.x = 2.0;
                            ui.horizontal_centered(|ui| {
                                if top_icon_btn(
                                    ui,
                                    pal,
                                    if self.settings.show_pages_panel {
                                        Icon::ChevronLeft
                                    } else {
                                        Icon::ChevronRight
                                    },
                                    top_icon,
                                    on_colored_bar,
                                    self.settings.show_pages_panel,
                                    "Sayfalar Panelini Aç / Gizle",
                                )
                                .clicked()
                                {
                                    self.settings.show_pages_panel = !self.settings.show_pages_panel;
                                    self.settings.save();
                                }

                                paint_toolbar_vdiv(ui, v_div_col);

                                if top_icon_btn(
                                    ui,
                                    pal,
                                    Icon::Open,
                                    top_icon,
                                    on_colored_bar,
                                    false,
                                    "PDF Aç (Ctrl+O)",
                                )
                                .clicked()
                                {
                                    self.open_pdf_dialog();
                                }
                                ui.add_enabled_ui(self.ws.is_open(), |ui| {
                                    if top_icon_btn(
                                        ui,
                                        pal,
                                        Icon::Save,
                                        top_icon,
                                        on_colored_bar,
                                        self.ws.dirty,
                                        "Kaydet (Ctrl+S) / Farklı Kaydet (Ctrl+Shift+S)",
                                    )
                                    .clicked()
                                    {
                                        self.save_pdf_smart();
                                    }
                                });
                                ui.add_enabled_ui(self.ws.is_open(), |ui| {
                                    if top_icon_btn(
                                        ui,
                                        pal,
                                        Icon::Print,
                                        top_icon,
                                        on_colored_bar,
                                        self.print_state.open,
                                        "Yazdır (Ctrl+P)",
                                    )
                                    .clicked()
                                    {
                                        self.print_state.open_for_doc(self.current_page, ctx);
                                    }
                                });

                                paint_toolbar_vdiv(ui, v_div_col);

                                if top_icon_btn(
                                    ui,
                                    pal,
                                    Icon::Convert,
                                    top_icon,
                                    on_colored_bar,
                                    self.convert_modal_open,
                                    "Dosya Dönüştür (PDF ↔ DOCX/TXT/PNG/JPEG)",
                                )
                                .clicked()
                                {
                                    self.convert_modal_open = true;
                                }
                                if top_icon_btn(
                                    ui,
                                    pal,
                                    Icon::Compare,
                                    top_icon,
                                    on_colored_bar,
                                    self.compare_state.open,
                                    "PDF Karşılaştır (Görsel & Metin Farkı)",
                                )
                                .clicked()
                                {
                                    self.open_compare_modal();
                                }
                                ui.add_enabled_ui(self.ws.is_open(), |ui| {
                                    if top_icon_btn(
                                        ui,
                                        pal,
                                        Icon::FormFill,
                                        top_icon,
                                        on_colored_bar,
                                        self.form_fill_state.open,
                                        "Form Doldur (AcroForm Doldurma & Düzleştirme)",
                                    )
                                    .clicked()
                                    {
                                        self.open_form_fill_modal();
                                    }
                                });
                                if screen_w >= 920.0 {
                                    ui.add_enabled_ui(self.ws.is_open(), |ui| {
                                        if top_icon_btn(
                                            ui,
                                            pal,
                                            Icon::Redact,
                                            top_icon,
                                            on_colored_bar,
                                            self.redaction_state.open
                                                || self.tool_mode == ToolMode::Redact,
                                            "Kalıcı Karartma (True Redaction — TC/IBAN & Hassas Veri)",
                                        )
                                        .clicked()
                                        {
                                            self.open_redaction_modal();
                                        }
                                    });
                                    ui.add_enabled_ui(self.ws.is_open(), |ui| {
                                        if top_icon_btn(
                                            ui,
                                            pal,
                                            Icon::Bookmark,
                                            top_icon,
                                            on_colored_bar,
                                            self.bookmarks_state.open,
                                            "Yer İmleri Düzenleyici & Otomatik İçindekiler",
                                        )
                                        .clicked()
                                        {
                                            self.open_bookmarks_modal();
                                        }
                                    });
                                }
                                if screen_w >= 980.0 {
                                    let props_open = matches!(
                                        self.command_modal,
                                        Some(CommandModal::DocProperties { .. })
                                    );
                                    ui.add_enabled_ui(
                                        self.ws.is_open() && self.busy_label.is_none(),
                                        |ui| {
                                            if top_icon_btn(
                                                ui,
                                                pal,
                                                Icon::Info,
                                                top_icon,
                                                on_colored_bar,
                                                props_open,
                                                "Belge Özellikleri & Gizlilik Denetçisi (Ctrl+D)",
                                            )
                                            .clicked()
                                            {
                                                self.request_read_metadata_async();
                                            }
                                        },
                                    );
                                }

                                paint_toolbar_vdiv(ui, v_div_col);

                                ui.add_enabled_ui(self.ws.can_undo(), |ui| {
                                    if top_icon_btn(
                                        ui,
                                        pal,
                                        Icon::Undo,
                                        top_icon,
                                        on_colored_bar,
                                        false,
                                        "Geri Al (Ctrl+Z)",
                                    )
                                    .clicked()
                                    {
                                        if let Err(e) = self.perform_undo() {
                                            self.status_msg = Some((e, true));
                                        }
                                    }
                                });
                                ui.add_enabled_ui(self.ws.can_redo(), |ui| {
                                    if top_icon_btn(
                                        ui,
                                        pal,
                                        Icon::Redo,
                                        top_icon,
                                        on_colored_bar,
                                        false,
                                        "Yinele (Ctrl+Y)",
                                    )
                                    .clicked()
                                    {
                                        if let Err(e) = self.perform_redo() {
                                            self.status_msg = Some((e, true));
                                        }
                                    }
                                });
                                ui.add_enabled_ui(self.ws.is_open(), |ui| {
                                    if top_icon_btn(
                                        ui,
                                        pal,
                                        Icon::Search,
                                        top_icon,
                                        on_colored_bar,
                                        self.search_open,
                                        "Metin Ara (Ctrl+F)",
                                    )
                                    .clicked()
                                    {
                                        self.search_open = !self.search_open;
                                    }
                                });
                            });
                        });

                    let left_end_x = ui.cursor().min.x;
                    let mut right_min_x = ui.max_rect().max.x;

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let cr = win_chrome::draw_window_control_buttons(
                            ui, ctx, top_icon, light_top, is_max,
                        );
                        right_min_x = right_min_x.min(cr.min.x);

                        ui.add_space(4.0);
                        let (sep, _) =
                            ui.allocate_exact_size(Vec2::new(1.0, 18.0), Sense::hover());
                        ui.painter().rect_filled(sep, 0.0, v_div_col);
                        ui.add_space(4.0);
                        right_min_x = right_min_x.min(sep.min.x - 4.0);

                        let util_fr = Frame::new()
                            .fill(bento_bar_fill)
                            .stroke(Stroke::new(1.0_f32, bento_bar_border))
                            .corner_radius(CornerRadius::same(9))
                            .inner_margin(Margin::symmetric(4, 2))
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.x = 2.0;
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let r_set = top_icon_btn(
                                            ui,
                                            pal,
                                            Icon::Settings,
                                            top_icon,
                                            on_colored_bar,
                                            self.settings_modal_open,
                                            "Ayarlar",
                                        );
                                        if r_set.clicked() {
                                            self.settings_modal_open = true;
                                        }

                                        let r_fb = top_icon_btn(
                                            ui,
                                            pal,
                                            Icon::Feedback,
                                            top_icon,
                                            on_colored_bar,
                                            self.feedback_state.open,
                                            "Sorun Bildir / Geri Bildirim",
                                        );
                                        if r_fb.clicked() {
                                            self.open_feedback_modal();
                                        }

                                        let th_icon = if self.settings.theme.is_dark() {
                                            Icon::ThemeSun
                                        } else {
                                            Icon::ThemeMoon
                                        };
                                        let r_th = top_icon_btn(
                                            ui,
                                            pal,
                                            th_icon,
                                            top_icon,
                                            on_colored_bar,
                                            false,
                                            &format!(
                                                "Tema: {}",
                                                self.settings.theme.short_label_tr()
                                            ),
                                        );
                                        if r_th.clicked() {
                                            let next = self.settings.theme.next();
                                            self.set_theme(ctx, next);
                                        }

                                        let r_tp = top_icon_btn(
                                            ui,
                                            pal,
                                            if self.settings.show_tools_panel {
                                                Icon::ChevronRight
                                            } else {
                                                Icon::ChevronLeft
                                            },
                                            top_icon,
                                            on_colored_bar,
                                            self.settings.show_tools_panel,
                                            "Araçlar Panelini Aç / Gizle",
                                        );
                                        if r_tp.clicked() {
                                            self.settings.show_tools_panel =
                                                !self.settings.show_tools_panel;
                                            self.settings.save();
                                        }
                                    },
                                );
                            });
                        right_min_x = right_min_x.min(util_fr.response.rect.min.x);

                        if self.available_update.is_some() && right_min_x - left_end_x >= 120.0 {
                            let btn = egui::Button::new(
                                egui::RichText::new("Yeni Sürüm")
                                    .font(bold_font(10.8))
                                    .color(Color32::WHITE),
                            )
                            .fill(pal.solid_accent_bg())
                            .corner_radius(CornerRadius::same(10));
                            let r = ui.add(btn);
                            if r.hovered() {
                                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            right_min_x = right_min_x.min(r.rect.min.x);
                            if r.clicked() {
                                self.settings_modal_open = true;
                            }
                        }
                    });

                    let drag_top = if is_max {
                        bar_rect.min.y
                    } else {
                        bar_rect.min.y + 4.0
                    };
                    if right_min_x > left_end_x + 4.0 {
                        let dr = Rect::from_min_max(
                            Pos2::new(left_end_x, drag_top),
                            Pos2::new(right_min_x, bar_rect.max.y),
                        );
                        let resp =
                            ui.interact(dr, Id::new("ap_title_drag"), Sense::click_and_drag());
                        if resp.drag_started_by(egui::PointerButton::Primary) {
                            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                        }
                        if resp.double_clicked() {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!is_max));
                        }
                    }

                    self.last_top_bar_bounds = (left_end_x, right_min_x);
                });
            });
    }

    fn draw_viewer_bar(&mut self, ctx: &egui::Context, pal: &PressPalette) {
        egui::TopBottomPanel::bottom("anvilpress_viewer_bar")
            .exact_height(38.0)
            .frame(
                Frame::new()
                    .fill(pal.sidebar_bg)
                    .stroke(Stroke::new(1.0_f32, pal.border))
                    .inner_margin(Margin::symmetric(12, 4)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    let total = self.ws.page_count();
                    if self.page_jump_synced_page != self.current_page {
                        self.page_jump_buf = (self.current_page + 1).to_string();
                        self.page_jump_synced_page = self.current_page;
                    }

                    // Bento Page Navigation Pill
                    Frame::new()
                        .fill(pal.card_bg)
                        .stroke(Stroke::new(1.0_f32, pal.border))
                        .corner_radius(CornerRadius::same(9))
                        .inner_margin(Margin::symmetric(6, 2))
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            ui.horizontal_centered(|ui| {
                                let prev_r = ui
                                    .small_button("‹")
                                    .on_hover_text("Önceki sayfa (PageUp)");
                                if prev_r.hovered() {
                                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                if prev_r.clicked() && self.current_page > 0 {
                                    self.jump_to_page(self.current_page - 1);
                                }
                                let jump_resp = ui
                                    .add(
                                        egui::TextEdit::singleline(&mut self.page_jump_buf)
                                            .desired_width(38.0)
                                            .horizontal_align(egui::Align::Center),
                                    )
                                    .on_hover_text("Sayfa numarası yazıp Enter'a basın (Ctrl+G)");
                                if self.focus_page_jump {
                                    jump_resp.request_focus();
                                    self.focus_page_jump = false;
                                }
                                if jump_resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                                    if let Ok(p) = self.page_jump_buf.trim().parse::<usize>() {
                                        if p >= 1 && p <= total {
                                            self.jump_to_page(p - 1);
                                        } else {
                                            self.page_jump_buf = (self.current_page + 1).to_string();
                                        }
                                    } else {
                                        self.page_jump_buf = (self.current_page + 1).to_string();
                                    }
                                }
                                ui.label(
                                    egui::RichText::new(format!("/ {}", total))
                                        .font(bold_font(11.0))
                                        .color(pal.text_muted),
                                );
                                let next_r = ui
                                    .small_button("›")
                                    .on_hover_text("Sonraki sayfa (PageDown)");
                                if next_r.hovered() {
                                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                if next_r.clicked() && self.current_page + 1 < total {
                                    self.jump_to_page(self.current_page + 1);
                                }
                            });
                        });

                    ui.add_space(6.0);
                    // Bento Layout & Reading Tint Pill
                    Frame::new()
                        .fill(pal.card_bg)
                        .stroke(Stroke::new(1.0_f32, pal.border))
                        .corner_radius(CornerRadius::same(9))
                        .inner_margin(Margin::symmetric(6, 2))
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            ui.horizontal_centered(|ui| {
                                let single = self.view_layout == ViewLayout::SingleContinuous;
                                let spread = self.view_layout == ViewLayout::FacingPages;
                                let grid = self.view_layout == ViewLayout::GridOrganizer;
                                if pill_toggle_btn(
                                    ui,
                                    pal,
                                    "Tek",
                                    single,
                                    "Tek sütun sürekli sayfa görünümü",
                                )
                                .clicked()
                                {
                                    self.view_layout = ViewLayout::SingleContinuous;
                                    self.lock_page_view(self.current_page);
                                }
                                if pill_toggle_btn(
                                    ui,
                                    pal,
                                    "Çift",
                                    spread,
                                    "Çift sayfa (kitap / katalog yan yana görünüm)",
                                )
                                .clicked()
                                {
                                    self.view_layout = ViewLayout::FacingPages;
                                    self.lock_page_view(self.current_page);
                                }
                                if pill_toggle_btn(
                                    ui,
                                    pal,
                                    "Izgara",
                                    grid,
                                    "Tam ekran Sayfa Izgarası: sürükle-bırak sıralama ve çoklu seçimle toplu düzenleme",
                                )
                                .clicked()
                                {
                                    self.view_layout = ViewLayout::GridOrganizer;
                                    if self.grid_selected_pages.is_empty() {
                                        self.grid_selected_pages.insert(self.current_page);
                                        self.grid_anchor_page = Some(self.current_page);
                                    }
                                }
                                paint_toolbar_vdiv(ui, pal.border);
                                let tint_active = self.reading_tint != ReadingTint::Normal;
                                if pill_toggle_btn(
                                    ui,
                                    pal,
                                    &format!("Okuma: {}", self.reading_tint.label_tr()),
                                    tint_active,
                                    "Göz koruma okuma tonunu değiştirir (Normal / Sepya / Gece — PDF dosyasını değiştirmez)",
                                )
                                .clicked()
                                {
                                    self.reading_tint = self.reading_tint.next();
                                }
                            });
                        });

                    ui.add_space(6.0);
                    // Bento Zoom Pill
                    Frame::new()
                        .fill(pal.card_bg)
                        .stroke(Stroke::new(1.0_f32, pal.border))
                        .corner_radius(CornerRadius::same(9))
                        .inner_margin(Margin::symmetric(6, 2))
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            ui.horizontal_centered(|ui| {
                                let zm_out = ui
                                    .small_button("−")
                                    .on_hover_text("Uzaklaştır (Ctrl+- veya Ctrl+Tekerlek)");
                                if zm_out.hovered() {
                                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                if zm_out.clicked() {
                                    if self.zoom_fit || self.zoom_fit_width {
                                        self.zoom_scale = self.last_effective_scale;
                                        self.zoom_fit = false;
                                        self.zoom_fit_width = false;
                                    }
                                    self.zoom_scale = (self.zoom_scale - 0.15).clamp(0.25, 3.0);
                                    self.clear_text_selection();
                                }
                                let zoom_lbl = if self.zoom_fit {
                                    format!("Sayfa ({:.0}%)", self.last_effective_scale * 100.0)
                                } else if self.zoom_fit_width {
                                    format!("Genişlik ({:.0}%)", self.last_effective_scale * 100.0)
                                } else {
                                    format!("{:.0}%", self.zoom_scale * 100.0)
                                };
                                egui::ComboBox::from_id_salt("ap_zoom_combo")
                                    .width(114.0)
                                    .selected_text(zoom_lbl)
                                    .show_ui(ui, |ui| {
                                        if ui
                                            .selectable_label(self.zoom_fit, "Sayfaya Sığdır (Ctrl+0)")
                                            .clicked()
                                        {
                                            self.zoom_fit = true;
                                            self.zoom_fit_width = false;
                                            self.clear_text_selection();
                                        }
                                        if ui
                                            .selectable_label(
                                                self.zoom_fit_width,
                                                "Genişliğe Sığdır (Ctrl+2)",
                                            )
                                            .clicked()
                                        {
                                            self.zoom_fit = false;
                                            self.zoom_fit_width = true;
                                            self.clear_text_selection();
                                        }
                                        ui.separator();
                                        for pct in [50, 75, 100, 125, 150, 200, 300] {
                                            let s = pct as f32 / 100.0;
                                            if ui
                                                .selectable_label(
                                                    !self.zoom_fit
                                                        && !self.zoom_fit_width
                                                        && (self.zoom_scale - s).abs() < 0.02,
                                                    format!("{}%", pct),
                                                )
                                                .clicked()
                                            {
                                                self.zoom_fit = false;
                                                self.zoom_fit_width = false;
                                                self.zoom_scale = s;
                                                self.clear_text_selection();
                                            }
                                        }
                                    });
                                let zm_in = ui
                                    .small_button("+")
                                    .on_hover_text("Yakınlaştır (Ctrl++ veya Ctrl+Tekerlek)");
                                if zm_in.hovered() {
                                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                if zm_in.clicked() {
                                    if self.zoom_fit || self.zoom_fit_width {
                                        self.zoom_scale = self.last_effective_scale;
                                        self.zoom_fit = false;
                                        self.zoom_fit_width = false;
                                    }
                                    self.zoom_scale = (self.zoom_scale + 0.15).clamp(0.25, 3.0);
                                    self.clear_text_selection();
                                }
                            });
                        });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let size_str = if self.ws.byte_len() >= 1_048_576 {
                            format!("{:.1} MB", self.ws.byte_len() as f64 / 1_048_576.0)
                        } else {
                            format!("{:.0} KB", self.ws.byte_len() as f64 / 1024.0)
                        };
                        Frame::new()
                            .fill(pal.card_bg)
                            .stroke(Stroke::new(1.0_f32, pal.border))
                            .corner_radius(CornerRadius::same(9))
                            .inner_margin(Margin::symmetric(10, 3))
                            .show(ui, |ui| {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "RAM: {:.0} MB  •  {}",
                                        self.ram_mb, size_str
                                    ))
                                    .font(regular_font(10.3))
                                    .color(pal.text_muted),
                                );
                            });
                    });
                });
            });
    }

    fn draw_pages_panel(&mut self, ctx: &egui::Context, pal: &PressPalette) {
        egui::SidePanel::left("anvilpress_pages_panel")
            .default_width(218.0)
            .min_width(204.0)
            .max_width(420.0)
            .resizable(true)
            .frame(
                Frame::new()
                    .fill(pal.sidebar_bg)
                    .stroke(Stroke::new(1.0_f32, pal.border))
                    .inner_margin(Margin::symmetric(8, 8)),
            )
            .show(ctx, |ui| {
                // Bento Segmented Tab Card
                Frame::new()
                    .fill(pal.card_bg)
                    .stroke(Stroke::new(1.0_f32, pal.border))
                    .corner_radius(CornerRadius::same(9))
                    .inner_margin(Margin::same(4))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            let tab_w = ((ui.available_width() - 4.0) * 0.5).max(80.0);
                            if pill_toggle_btn_sized(
                                ui,
                                pal,
                                &format!("Sayfalar ({})", self.ws.page_count()),
                                self.left_tab == LeftTab::Pages,
                                "Sayfa küçük resimleri (sağ tık ile sayfa işlemleri)",
                                Some(tab_w),
                            )
                            .clicked()
                            {
                                self.left_tab = LeftTab::Pages;
                            }
                            if pill_toggle_btn_sized(
                                ui,
                                pal,
                                "İçindekiler",
                                self.left_tab == LeftTab::Bookmarks,
                                "PDF içindeki bölüm başlıkları / yer imleri",
                                Some(tab_w),
                            )
                            .clicked()
                            {
                                self.left_tab = LeftTab::Bookmarks;
                                if self.ws.is_open() {
                                    self.ensure_outlines_loaded();
                                }
                            }
                        });
                    });
                ui.add_space(6.0);

                if !self.ws.is_open() {
                    Frame::new()
                        .fill(pal.card_bg)
                        .stroke(Stroke::new(1.0_f32, pal.border))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(Margin::same(10))
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new("PDF açtığınızda sayfa önizlemeleri ve içindekiler burada görünür.")
                                    .font(regular_font(10.8))
                                    .color(pal.text_muted),
                            );
                        });
                    return;
                }

                if self.left_tab == LeftTab::Bookmarks {
                    self.ensure_outlines_loaded();
                    Frame::new()
                        .fill(pal.card_bg)
                        .stroke(Stroke::new(1.0_f32, pal.border))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(Margin::same(6))
                        .show(ui, |ui| {
                            let btn_w = ui.available_width().max(130.0);
                            if fluent_secondary_btn(ui, pal, "Yer İmlerini Düzenle", btn_w)
                                .on_hover_text(
                                    "Yer imi ekle, düzenle, sırala veya otomatik içindekiler üret",
                                )
                                .clicked()
                            {
                                self.open_bookmarks_modal();
                            }
                            ui.add_space(6.0);
                            if self.outlines_loading {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label(
                                        egui::RichText::new("İçindekiler okunuyor...")
                                            .font(regular_font(10.8))
                                            .color(pal.text_muted),
                                    );
                                });
                            } else if self.outlines.is_empty() {
                                ui.label(
                                    egui::RichText::new(
                                        "Bu PDF belgesinde gömülü içindekiler (yer imi) başlığı bulunmuyor.",
                                    )
                                    .font(regular_font(10.8))
                                    .color(pal.text_muted),
                                );
                            } else {
                                let items = self.outlines.clone();
                                egui::ScrollArea::vertical()
                                    .id_salt("ap_outlines_scroll")
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        let row_w = ui.available_width().max(130.0);
                                        let page_col_w = 38.0_f32;
                                        for item in &items {
                                            let indent = (item.depth as f32 * 10.0).min(36.0);
                                            let active = item.page_index == self.current_page;
                                            let title_w =
                                                (row_w - indent - page_col_w - 18.0).max(54.0);
                                            let fr = Frame::new()
                                                .fill(if active {
                                                    pal.active_pill_fill()
                                                } else {
                                                    Color32::TRANSPARENT
                                                })
                                                .stroke(if active {
                                                    Stroke::new(1.0_f32, pal.active_pill_stroke())
                                                } else {
                                                    Stroke::NONE
                                                })
                                                .corner_radius(CornerRadius::same(7))
                                                .inner_margin(Margin::symmetric(5, 4))
                                                .show(ui, |ui| {
                                                    ui.set_width((row_w - 4.0).max(120.0));
                                                    ui.horizontal_top(|ui| {
                                                        ui.spacing_mut().item_spacing.x = 4.0;
                                                        if indent > 0.0 {
                                                            ui.add_space(indent);
                                                        }
                                                        ui.allocate_ui_with_layout(
                                                            Vec2::new(title_w, 0.0),
                                                            egui::Layout::top_down(egui::Align::LEFT),
                                                            |ui| {
                                                                ui.set_width(title_w);
                                                                ui.add(
                                                                    egui::Label::new(
                                                                        egui::RichText::new(&item.title)
                                                                            .font(if active {
                                                                                bold_font(10.6)
                                                                            } else {
                                                                                regular_font(10.4)
                                                                            })
                                                                            .color(if active {
                                                                                pal.accent_bright
                                                                            } else {
                                                                                pal.text_primary
                                                                            }),
                                                                    )
                                                                    .wrap()
                                                                    .selectable(false),
                                                                );
                                                            },
                                                        );
                                                        ui.allocate_ui_with_layout(
                                                            Vec2::new(page_col_w, 0.0),
                                                            egui::Layout::top_down(egui::Align::RIGHT),
                                                            |ui| {
                                                                ui.set_width(page_col_w);
                                                                ui.add(
                                                                    egui::Label::new(
                                                                        egui::RichText::new(format!(
                                                                            "s.{}",
                                                                            item.page_index + 1
                                                                        ))
                                                                        .font(bold_font(10.0))
                                                                        .color(if active {
                                                                            pal.accent_bright
                                                                        } else {
                                                                            pal.text_muted
                                                                        }),
                                                                    )
                                                                    .selectable(false),
                                                                );
                                                            },
                                                        );
                                                    });
                                                });
                                            let r = fr.response.interact(Sense::click());
                                            if r.hovered() {
                                                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                                if !active {
                                                    ui.painter().rect_stroke(
                                                        r.rect,
                                                        CornerRadius::same(7),
                                                        Stroke::new(1.0_f32, pal.border),
                                                        egui::StrokeKind::Inside,
                                                    );
                                                }
                                            }
                                            if r.on_hover_text(format!(
                                                "{}\nSayfa {} konumuna git",
                                                item.title,
                                                item.page_index + 1
                                            ))
                                            .clicked()
                                            {
                                                self.jump_to_page(item.page_index);
                                            }
                                            ui.add_space(2.0);
                                        }
                                    });
                            }
                        });
                    return;
                }

                enum ThumbCtxAction {
                    Reorder(usize, usize),
                    Rotate(usize, i32),
                    Duplicate(usize),
                    InsertBlank(usize),
                    Delete(usize),
                }
                let mut action: Option<ThumbCtxAction> = None;
                let total = self.ws.page_count();

                // Cohesive Bento Card container for Thumbnail Rail
                Frame::new()
                    .fill(pal.card_bg)
                    .stroke(Stroke::new(1.0_f32, pal.border))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::same(6))
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("ap_thumbs_scroll")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                let card_w = (ui.available_width() - 4.0).clamp(132.0, 260.0);
                                let thumb_w = (card_w - 14.0).clamp(114.0, 232.0);
                                for idx in 0..total {
                                    let active = idx == self.current_page;
                                    let (pw, ph) = self
                                        .ws
                                        .page_sizes
                                        .get(idx)
                                        .copied()
                                        .unwrap_or((595.0, 842.0));
                                    let thumb_h = (thumb_w * (ph / pw.max(1.0))).clamp(64.0, 220.0);

                                    let (card_r, resp) = ui.allocate_exact_size(
                                        Vec2::new(card_w, thumb_h + 28.0),
                                        Sense::click(),
                                    );
                                    // GÖRÜNÜR ALAN SANALLAŞTIRMASI (C2): yalnızca ekranda görünen sayfalar çizilir!
                                    let visible =
                                        ui.is_rect_visible(card_r.expand2(Vec2::new(0.0, 260.0)));
                                    if visible {
                                        if resp.hovered() {
                                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                        }
                                        ui.painter().rect_filled(
                                            card_r,
                                            CornerRadius::same(8),
                                            if active {
                                                pal.btn_active_bg
                                            } else if resp.hovered() {
                                                pal.btn_hover_bg
                                            } else {
                                                pal.input_bg
                                            },
                                        );
                                        // Active page thumbnail: crisp 2px amethyst outline!
                                        ui.painter().rect_stroke(
                                            card_r,
                                            CornerRadius::same(8),
                                            Stroke::new(
                                                if active { 2.0_f32 } else { 1.0_f32 },
                                                if active { pal.accent } else { pal.border },
                                            ),
                                            egui::StrokeKind::Inside,
                                        );

                                        let img_r = Rect::from_min_size(
                                            Pos2::new(
                                                card_r.center().x - thumb_w * 0.5,
                                                card_r.min.y + 7.0,
                                            ),
                                            Vec2::new(thumb_w, thumb_h),
                                        );
                                        if let Some(tex) = self.get_or_request_thumb_texture(idx) {
                                            ui.painter().image(
                                                tex.id(),
                                                img_r,
                                                Rect::from_min_max(
                                                    Pos2::ZERO,
                                                    Pos2::new(1.0, 1.0),
                                                ),
                                                Color32::WHITE,
                                            );
                                            ui.painter().rect_stroke(
                                                img_r,
                                                CornerRadius::same(2),
                                                Stroke::new(1.0_f32, pal.border.gamma_multiply(0.65)),
                                                egui::StrokeKind::Inside,
                                            );
                                        } else {
                                            ui.painter().rect_filled(
                                                img_r,
                                                CornerRadius::same(3),
                                                Color32::from_rgb(245, 247, 250),
                                            );
                                            ui.painter().text(
                                                img_r.center(),
                                                Align2::CENTER_CENTER,
                                                format!("{}", idx + 1),
                                                bold_font(14.0),
                                                Color32::from_rgb(148, 163, 184),
                                            );
                                        }

                                        ui.painter().text(
                                            Pos2::new(card_r.min.x + 10.0, card_r.max.y - 10.5),
                                            Align2::LEFT_CENTER,
                                            format!("Sayfa {}", idx + 1),
                                            if active {
                                                bold_font(10.5)
                                            } else {
                                                regular_font(10.5)
                                            },
                                            if active { pal.accent_bright } else { pal.text_primary },
                                        );

                                        if total > 1 {
                                            let up_r = Rect::from_center_size(
                                                Pos2::new(card_r.max.x - 28.0, card_r.max.y - 10.5),
                                                Vec2::splat(16.0),
                                            );
                                            let dn_r = Rect::from_center_size(
                                                Pos2::new(card_r.max.x - 10.0, card_r.max.y - 10.5),
                                                Vec2::splat(16.0),
                                            );
                                            if idx > 0 {
                                                let ur = ui.interact(
                                                    up_r,
                                                    Id::new(("pg_up", idx)),
                                                    Sense::click(),
                                                );
                                                if ur.hovered() {
                                                    ctx.set_cursor_icon(
                                                        egui::CursorIcon::PointingHand,
                                                    );
                                                }
                                                ui.painter().text(
                                                    up_r.center(),
                                                    Align2::CENTER_CENTER,
                                                    "▲",
                                                    regular_font(8.5),
                                                    if ur.hovered() {
                                                        pal.accent_bright
                                                    } else {
                                                        pal.text_muted
                                                    },
                                                );
                                                if ur.on_hover_text("Yukarı taşı").clicked() {
                                                    action =
                                                        Some(ThumbCtxAction::Reorder(idx, idx - 1));
                                                }
                                            }
                                            if idx + 1 < total {
                                                let dr = ui.interact(
                                                    dn_r,
                                                    Id::new(("pg_dn", idx)),
                                                    Sense::click(),
                                                );
                                                if dr.hovered() {
                                                    ctx.set_cursor_icon(
                                                        egui::CursorIcon::PointingHand,
                                                    );
                                                }
                                                ui.painter().text(
                                                    dn_r.center(),
                                                    Align2::CENTER_CENTER,
                                                    "▼",
                                                    regular_font(8.5),
                                                    if dr.hovered() {
                                                        pal.accent_bright
                                                    } else {
                                                        pal.text_muted
                                                    },
                                                );
                                                if dr.on_hover_text("Aşağı taşı").clicked() {
                                                    action =
                                                        Some(ThumbCtxAction::Reorder(idx, idx + 1));
                                                }
                                            }
                                        }

                                        // Küçük resim sağ tık bağlam menüsü
                                        resp.context_menu(|ui| {
                                            ui.label(
                                                egui::RichText::new(format!("Sayfa {}", idx + 1))
                                                    .font(bold_font(11.0)),
                                            );
                                            ui.separator();
                                            if ui.button("↻ 90° Sağ Döndür").clicked() {
                                                action = Some(ThumbCtxAction::Rotate(idx, 90));
                                                ui.close_menu();
                                            }
                                            if ui.button("↺ 90° Sol Döndür").clicked() {
                                                action = Some(ThumbCtxAction::Rotate(idx, -90));
                                                ui.close_menu();
                                            }
                                            if ui
                                                .button(format!("{}. sayfayı çoğalt", idx + 1))
                                                .clicked()
                                            {
                                                action = Some(ThumbCtxAction::Duplicate(idx));
                                                ui.close_menu();
                                            }
                                            if ui.button("Sonrasına Boş Sayfa Ekle").clicked() {
                                                action = Some(ThumbCtxAction::InsertBlank(idx));
                                                ui.close_menu();
                                            }
                                            if total > 1 {
                                                ui.separator();
                                                if ui
                                                    .button(
                                                        egui::RichText::new("Sayfayı Sil")
                                                            .color(pal.danger),
                                                    )
                                                    .clicked()
                                                {
                                                    action = Some(ThumbCtxAction::Delete(idx));
                                                    ui.close_menu();
                                                }
                                            }
                                        });

                                        if resp.clicked() {
                                            self.jump_to_page(idx);
                                        }
                                    }
                                    ui.add_space(6.0);
                                }
                            });
                    });

                match action {
                    Some(ThumbCtxAction::Reorder(from, to)) => {
                        self.ws.selected_page = self.current_page;
                        match self.ws.reorder_page(from, to) {
                            Ok(()) => {
                                self.clear_pending_redaction_state();
                                self.invalidate_textures();
                                self.lock_page_view(to);
                                self.status_msg = Some((
                                    format!("Sayfa {} → {} konumuna taşındı.", from + 1, to + 1),
                                    false,
                                ));
                            }
                            Err(e) => self.status_msg = Some((e, true)),
                        }
                    }
                    Some(ThumbCtxAction::Rotate(idx, deg)) => {
                        let keep_page = self.current_page;
                        self.ws.selected_page = keep_page;
                        match self.ws.rotate_pages(&[idx], deg) {
                            Ok(()) => {
                                self.clear_pending_redaction_state();
                                self.invalidate_textures();
                                self.lock_page_view(keep_page);
                                self.status_msg =
                                    Some((format!("Sayfa {} döndürüldü.", idx + 1), false));
                            }
                            Err(e) => self.status_msg = Some((e, true)),
                        }
                    }
                    Some(ThumbCtxAction::Duplicate(idx)) => {
                        self.ws.selected_page = self.current_page;
                        match self.ws.duplicate_page(idx) {
                            Ok(new_idx) => {
                                self.clear_pending_redaction_state();
                                self.invalidate_textures();
                                self.lock_page_view(new_idx);
                                self.status_msg =
                                    Some((format!("{}. sayfa çoğaltıldı.", idx + 1), false));
                            }
                            Err(e) => self.status_msg = Some((e, true)),
                        }
                    }
                    Some(ThumbCtxAction::InsertBlank(idx)) => {
                        self.ws.selected_page = self.current_page;
                        match self.ws.insert_blank_page(idx) {
                            Ok(new_idx) => {
                                self.clear_pending_redaction_state();
                                self.invalidate_textures();
                                self.lock_page_view(new_idx);
                                self.status_msg = Some(("Boş sayfa eklendi.".into(), false));
                            }
                            Err(e) => self.status_msg = Some((e, true)),
                        }
                    }
                    Some(ThumbCtxAction::Delete(idx)) => {
                        let pre_page = self.current_page;
                        self.ws.selected_page = pre_page;
                        match self.ws.delete_pages(&[idx]) {
                            Ok(()) => {
                                self.clear_pending_redaction_state();
                                self.invalidate_textures();
                                let keep = pre_page.min(self.ws.page_count().saturating_sub(1));
                                self.lock_page_view(keep);
                                self.status_msg =
                                    Some((format!("Sayfa {} silindi.", idx + 1), false));
                            }
                            Err(e) => self.status_msg = Some((e, true)),
                        }
                    }
                    None => {}
                }
            });
    }

    fn draw_tools_panel(&mut self, ctx: &egui::Context, pal: &PressPalette) {
        egui::SidePanel::right("anvilpress_tools_panel")
            .exact_width(236.0)
            .resizable(false)
            .frame(
                Frame::new()
                    .fill(pal.sidebar_bg)
                    .stroke(Stroke::new(1.0_f32, pal.border))
                    .inner_margin(Margin::symmetric(8, 8)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new("Araçlar")
                            .font(bold_font(13.0))
                            .color(pal.text_primary),
                    );
                });
                ui.add_space(6.0);

                let has_doc = self.ws.is_open() && self.busy_label.is_none();
                let mut triggered: Option<&'static str> = None;
                let mut toggle_fav: Option<&'static str> = None;

                // (id, etiket, ikon, grup, belge_gerekli, tehlikeli, araç_açıklaması)
                let all_tools: &[(
                    &'static str,
                    &'static str,
                    Icon,
                    &'static str,
                    bool,
                    bool,
                    &'static str,
                )] = &[
                    (
                        "grid_organizer",
                        "Sayfa Izgarası",
                        Icon::Grid,
                        "sayfa",
                        true,
                        false,
                        "Tüm sayfaları tam ekran ızgarada görür; sürükle-bırak sıralama ve çoklu seçimle toplu döndürme/silme/çıkarma yapar.",
                    ),
                    (
                        "blank",
                        "Boş sayfa",
                        Icon::Plus,
                        "sayfa",
                        true,
                        false,
                        "Seçili sayfadan sonra yeni bir boş sayfa ekler.",
                    ),
                    (
                        "duplicate",
                        "Sayfayı çoğalt",
                        Icon::Duplicate,
                        "sayfa",
                        true,
                        false,
                        "Geçerli sayfanın birebir kopyasını hemen arkasına ekler.",
                    ),
                    (
                        "insert",
                        "PDF ekle",
                        Icon::InsertPdf,
                        "sayfa",
                        true,
                        false,
                        "Başka bir PDF dosyasının sayfalarını geçerli sayfadan sonra araya ekler.",
                    ),
                    (
                        "merge",
                        "PDF birleştir",
                        Icon::MergePdf,
                        "sayfa",
                        false,
                        false,
                        "Bir veya daha fazla PDF dosyasını belgenin sonuna birleştirir.",
                    ),
                    (
                        "delete",
                        "Sayfayı sil",
                        Icon::Trash,
                        "sayfa",
                        true,
                        true,
                        "Geçerli sayfayı belgeden siler (Geri al ile geri getirilebilir).",
                    ),
                    (
                        "rotate",
                        "Döndür",
                        Icon::Rotate,
                        "sayfa",
                        true,
                        false,
                        "Seçilen sayfaları 90° saat yönünde, 90° ters veya 180° döndürür.",
                    ),
                    (
                        "crop",
                        "Kırp",
                        Icon::Crop,
                        "sayfa",
                        true,
                        false,
                        "Sayfa üzerinde dikdörtgen sürükleyerek görünen kenarları kırpar.",
                    ),
                    (
                        "extract",
                        "Sayfaları çıkar",
                        Icon::Extract,
                        "sayfa",
                        true,
                        false,
                        "Belirttiğiniz sayfa aralığını ayrı bir PDF dosyası olarak kaydeder.",
                    ),
                    (
                        "split",
                        "PDF böl",
                        Icon::Split,
                        "sayfa",
                        true,
                        false,
                        "Belgeyi seçtiğiniz sayfadan itibaren 2 ayrı PDF dosyasına böler (ZIP olmadan).",
                    ),
                    (
                        "edit_text",
                        "Yazı",
                        Icon::TextEdit,
                        "duzen",
                        true,
                        false,
                        "Sayfadaki mevcut bir yazının üzerini seçip yeni metinle değiştirir.",
                    ),
                    (
                        "image",
                        "Görsel ekle",
                        Icon::Image,
                        "duzen",
                        true,
                        false,
                        "Bilgisayardan seçtiğiniz PNG veya JPG görseli sayfaya yerleştirir.",
                    ),
                    (
                        "edit_image",
                        "Görseli düzenle",
                        Icon::EditImage,
                        "duzen",
                        true,
                        false,
                        "Sayfadaki bir görselin üzerine alan çizip o görseli yenisiyle değiştirir veya kaldırır.",
                    ),
                    (
                        "sign",
                        "İmza & Kaşe",
                        Icon::Signature,
                        "duzen",
                        true,
                        false,
                        "El yazısı imza çizimi, PNG imza/kaşe kitaplığı, ofis kaşeleri ve tarih/saat damgası.",
                    ),
                    (
                        "stamp",
                        "Ofis Kaşesi",
                        Icon::Stamp,
                        "duzen",
                        true,
                        false,
                        "ONAYLANDI, GİZLİ, ASLI GİBİDİR, TASLAK kaşeleri ve tarih/saat damgası ekler.",
                    ),
                    (
                        "pen",
                        "Çiz (Kalem)",
                        Icon::Pen,
                        "duzen",
                        true,
                        false,
                        "Sayfa üzerine renk ve kalınlık seçerek serbest vektörel çizim yapar.",
                    ),
                    (
                        "shape",
                        "Şekil",
                        Icon::Shape,
                        "duzen",
                        true,
                        false,
                        "Sayfaya vektörel dikdörtgen, ok, çizgi veya daire/elips çizer.",
                    ),
                    (
                        "text_box",
                        "Metin kutusu",
                        Icon::TextBox,
                        "duzen",
                        true,
                        false,
                        "Sayfada tıkladığınız noktaya yeni bir metin kutusu ekler.",
                    ),
                    (
                        "note",
                        "Not ekle",
                        Icon::Note,
                        "duzen",
                        true,
                        false,
                        "Sayfada tıkladığınız noktaya açılır yapışkan not (yorum) bırakır.",
                    ),
                    (
                        "highlight",
                        "Vurgula",
                        Icon::Highlight,
                        "duzen",
                        true,
                        false,
                        "Sürüklediğiniz alanı yarı saydam fosforlu kalemle vurgular.",
                    ),
                    (
                        "redact",
                        "Kalıcı Karartma",
                        Icon::Redact,
                        "duzen",
                        true,
                        true,
                        "TC Kimlik, IBAN, özel kelimeler ve seçili kutulardaki metinleri PDF akışından kalıcı siler.",
                    ),
                    (
                        "form_fill",
                        "Form Doldur",
                        Icon::FormFill,
                        "duzen",
                        true,
                        false,
                        "PDF içindeki AcroForm metin ve onay kutusu alanlarını doldurur veya salt-okunur düzleştirir.",
                    ),
                    (
                        "bookmarks",
                        "Yer İmleri",
                        Icon::Bookmark,
                        "belge",
                        true,
                        false,
                        "PDF /Outlines yer imlerini düzenler, otomatik içindekiler üretir ve PDF'e kaydeder.",
                    ),
                    (
                        "compare",
                        "Karşılaştır",
                        Icon::Compare,
                        "belge",
                        false,
                        false,
                        "İki PDF belgesini yan yana görsel önizleme ve satır düzeyi metin farklarıyla karşılaştırır.",
                    ),
                    (
                        "find",
                        "Ara",
                        Icon::Search,
                        "belge",
                        true,
                        false,
                        "PDF genelinde kelime arar ve eşleşen sayfalara gider (Ctrl+F).",
                    ),
                    (
                        "page_numbers",
                        "Sayfa / Bates No",
                        Icon::PageNumber,
                        "belge",
                        true,
                        false,
                        "Sayfa numaralandırma ve hukuki Bates damgalama (DAVA-2026-0001) uygular.",
                    ),
                    (
                        "watermark",
                        "Filigran & Başlık",
                        Icon::Watermark,
                        "belge",
                        true,
                        false,
                        "Açılı metin filigranı (GİZLİ, TASLAK vb.) ve 6 bölgeli üst/alt bilgi ekler.",
                    ),
                    (
                        "extract_images",
                        "Görselleri Çıkar",
                        Icon::ExtractImages,
                        "belge",
                        true,
                        false,
                        "PDF içine gömülü tüm görselleri (JPG/PNG) seçilen klasöre toplu çıkarır.",
                    ),
                    (
                        "copy_text",
                        "Metni kopyala",
                        Icon::CopyText,
                        "belge",
                        true,
                        false,
                        "Geçerli sayfadaki tüm seçilebilir metni çıkarıp panoya kopyalamanızı sağlar.",
                    ),
                    (
                        "ocr",
                        "OCR",
                        Icon::Ocr,
                        "belge",
                        true,
                        false,
                        "Taranmış veya görsel sayfalardaki Türkçe/İngilizce yazıları aranabilir metne dönüştürür.",
                    ),
                    (
                        "compress",
                        "Sıkıştır",
                        Icon::Compress,
                        "belge",
                        true,
                        false,
                        "PDF içindeki görselleri optimize ederek dosya boyutunu küçültür.",
                    ),
                    (
                        "convert",
                        "Dönüştür",
                        Icon::Convert,
                        "belge",
                        false,
                        false,
                        "PDF'yi DOCX, TXT veya PNG/JPEG'e; görselleri de PDF'ye dönüştürür.",
                    ),
                    (
                        "security",
                        "Şifrele & İzinler",
                        Icon::Lock,
                        "belge",
                        true,
                        false,
                        "PDF'yi AES-256/AES-128 parolayla korur; yazdırma, kopyalama ve düzenleme izinlerini yönetir.",
                    ),
                    (
                        "properties",
                        "Belge Özellikleri",
                        Icon::Info,
                        "belge",
                        true,
                        false,
                        "KPI denetimi, meta veri düzenleme ve tek tıkla gizlilik temizliği (Ctrl+D).",
                    ),
                ];

                let avail_h = (ui.available_height() - 40.0).max(160.0);
                egui::ScrollArea::vertical()
                    .id_salt("ap_tools_scroll")
                    .max_height(avail_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        // Favoriler Bento Kartı
                        Frame::new()
                            .fill(pal.card_bg)
                            .stroke(Stroke::new(1.0_f32, pal.border))
                            .corner_radius(CornerRadius::same(9))
                            .inner_margin(Margin::same(6))
                            .show(ui, |ui| {
                                ui.label(
                                    egui::RichText::new("FAVORİLER")
                                        .font(bold_font(9.6))
                                        .color(pal.accent),
                                );
                                ui.add_space(3.0);
                                if self.settings.favorite_tools.is_empty() {
                                    ui.label(
                                        egui::RichText::new(
                                            "Favoriye eklemek için aracın yanındaki yıldıza bas.",
                                        )
                                        .font(regular_font(10.0))
                                        .color(pal.text_muted),
                                    );
                                } else {
                                    let dup_dyn_label =
                                        format!("{}. sayfayı çoğalt", self.current_page + 1);
                                    for &(id, lbl, icon, _, needs_doc, is_danger, tip) in all_tools {
                                        if !self.settings.is_favorite(id) {
                                            continue;
                                        }
                                        let enabled =
                                            (!needs_doc || has_doc) && self.busy_label.is_none();
                                        let active = self.is_tool_active(id);
                                        let display_lbl = if id == "duplicate" && self.ws.is_open() {
                                            dup_dyn_label.as_str()
                                        } else {
                                            lbl
                                        };
                                        if tool_row_btn(
                                            ui, ctx, pal, icon, display_lbl, tip, active, enabled,
                                            is_danger, true, &mut toggle_fav, "fav", id,
                                        ) {
                                            triggered = Some(id);
                                        }
                                    }
                                }
                            });
                        ui.add_space(6.0);

                        let dup_dyn_label = format!("{}. sayfayı çoğalt", self.current_page + 1);
                        for (group_key, group_title) in [
                            ("sayfa", "SAYFA İŞLEMLERİ"),
                            ("duzen", "DÜZENLEME"),
                            ("belge", "BELGE ARAÇLARI"),
                        ] {
                            Frame::new()
                                .fill(pal.card_bg)
                                .stroke(Stroke::new(1.0_f32, pal.border))
                                .corner_radius(CornerRadius::same(9))
                                .inner_margin(Margin::same(6))
                                .show(ui, |ui| {
                                    ui.label(
                                        egui::RichText::new(group_title)
                                            .font(bold_font(9.6))
                                            .color(pal.text_muted),
                                    );
                                    ui.add_space(3.0);
                                    for &(id, lbl, icon, grp, needs_doc, is_danger, tip) in
                                        all_tools
                                    {
                                        if grp != group_key {
                                            continue;
                                        }
                                        let enabled =
                                            (!needs_doc || has_doc) && self.busy_label.is_none();
                                        let active = self.is_tool_active(id);
                                        let fav = self.settings.is_favorite(id);
                                        let display_lbl = if id == "duplicate" && self.ws.is_open() {
                                            dup_dyn_label.as_str()
                                        } else {
                                            lbl
                                        };
                                        if tool_row_btn(
                                            ui, ctx, pal, icon, display_lbl, tip, active, enabled,
                                            is_danger, fav, &mut toggle_fav, group_key, id,
                                        ) {
                                            triggered = Some(id);
                                        }
                                    }
                                });
                            ui.add_space(6.0);
                        }
                    });

                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let half = ((ui.available_width() - 6.0) * 0.5).max(80.0);
                    let can_u = self.ws.can_undo() && self.busy_label.is_none();
                    let can_r = self.ws.can_redo() && self.busy_label.is_none();
                    let ur = ui
                        .add_enabled_ui(can_u, |ui| {
                            fluent_secondary_btn(ui, pal, "Geri al", half)
                        })
                        .inner
                        .on_hover_text("Son yapılan işlemi geri alır (Ctrl+Z)");
                    if ur.clicked() && can_u {
                        if let Err(e) = self.perform_undo() {
                            self.status_msg = Some((e, true));
                        }
                    }
                    let rr = ui
                        .add_enabled_ui(can_r, |ui| {
                            fluent_secondary_btn(ui, pal, "Yinele", half)
                        })
                        .inner
                        .on_hover_text("Geri alınan işlemi yeniden uygular (Ctrl+Y)");
                    if rr.clicked() && can_r {
                        if let Err(e) = self.perform_redo() {
                            self.status_msg = Some((e, true));
                        }
                    }
                });

                if let Some(fid) = toggle_fav {
                    self.settings.toggle_favorite(fid);
                }
                if let Some(tid) = triggered {
                    self.execute_tool_action(ctx, tid);
                }
            });
    }

    fn is_tool_active(&self, id: &str) -> bool {
        match (id, self.tool_mode) {
            ("crop", ToolMode::Crop)
            | ("edit_text", ToolMode::EditText)
            | ("edit_image", ToolMode::EditImage)
            | ("text_box", ToolMode::AddTextBox)
            | ("note", ToolMode::AddNote)
            | ("highlight", ToolMode::Highlight)
            | ("redact", ToolMode::Redact)
            | ("pen", ToolMode::FreehandDraw)
            | ("shape", ToolMode::DrawShape) => true,
            ("grid_organizer", _) => self.view_layout == ViewLayout::GridOrganizer,
            ("security", _) => self.security_modal.open,
            ("sign", ToolMode::PlaceImage) => self.pending_image_is_signature,
            ("image", ToolMode::PlaceImage) => !self.pending_image_is_signature,
            _ => false,
        }
    }

    fn execute_tool_action(&mut self, ctx: &egui::Context, id: &str) {
        self.modal_error = None;
        match id {
            "grid_organizer" => {
                if self.view_layout == ViewLayout::GridOrganizer {
                    self.view_layout = ViewLayout::SingleContinuous;
                    self.lock_page_view(self.current_page);
                } else {
                    self.view_layout = ViewLayout::GridOrganizer;
                    if self.grid_selected_pages.is_empty() {
                        self.grid_selected_pages.insert(self.current_page);
                        self.grid_anchor_page = Some(self.current_page);
                    }
                }
            }
            "security" => {
                self.open_security_modal();
            }
            "blank" => {
                self.ws.selected_page = self.current_page;
                match self.ws.insert_blank_page(self.current_page) {
                    Ok(new_idx) => {
                        self.clear_pending_redaction_state();
                        self.invalidate_textures();
                        self.lock_page_view(new_idx);
                        self.status_msg = Some(("Boş sayfa eklendi.".into(), false));
                    }
                    Err(e) => self.status_msg = Some((e, true)),
                }
            }
            "duplicate" => {
                let target_idx = self.current_page;
                self.ws.selected_page = target_idx;
                match self.ws.duplicate_page(target_idx) {
                    Ok(new_idx) => {
                        self.clear_pending_redaction_state();
                        self.invalidate_textures();
                        self.lock_page_view(new_idx);
                        self.status_msg =
                            Some((format!("{}. sayfa çoğaltıldı.", target_idx + 1), false));
                    }
                    Err(e) => self.status_msg = Some((e, true)),
                }
            }
            "insert" => {
                if let Some(files) = rfd::FileDialog::new()
                    .set_title("Araya Eklenecek PDF Seçin")
                    .add_filter("PDF", &["pdf"])
                    .pick_files()
                {
                    self.request_merge_pdfs_async(files, Some(self.current_page));
                }
            }
            "merge" => {
                if let Some(files) = rfd::FileDialog::new()
                    .set_title("Birleştirilecek PDF Dosyalarını Seçin")
                    .add_filter("PDF", &["pdf"])
                    .pick_files()
                {
                    self.request_merge_pdfs_async(files, None);
                }
            }
            "delete" => {
                let pre_page = self.current_page;
                self.ws.selected_page = pre_page;
                match self.ws.delete_pages(&[pre_page]) {
                    Ok(()) => {
                        self.clear_pending_redaction_state();
                        self.invalidate_textures();
                        let keep = pre_page.min(self.ws.page_count().saturating_sub(1));
                        self.lock_page_view(keep);
                        self.status_msg = Some(("Sayfa silindi.".into(), false));
                    }
                    Err(e) => self.status_msg = Some((e, true)),
                }
            }
            "rotate" => {
                self.command_modal = Some(CommandModal::Rotate {
                    range: format!("{}", self.current_page + 1),
                    angle: 90,
                });
            }
            "crop" => self.tool_mode = ToolMode::Crop,
            "extract" => {
                self.command_modal = Some(CommandModal::Extract {
                    range: format!("{}", self.current_page + 1),
                    preserve_order: true,
                    deduplicate: false,
                    copy_bookmarks: true,
                    last_saved_path: None,
                    last_saved_count: 0,
                });
            }
            "split" => {
                let total = self.ws.page_count();
                let default_split = if self.current_page >= 1 {
                    (self.current_page + 1).min(total.max(2))
                } else {
                    2.min(total.max(1))
                };
                self.command_modal = Some(CommandModal::Split {
                    split_from_page: default_split,
                });
            }
            "edit_text" => self.tool_mode = ToolMode::EditText,
            "edit_image" => {
                self.tool_mode = ToolMode::EditImage;
                self.selected_image = None;
                self.request_inspect_page_images(self.current_page);
            }
            "text_box" => self.tool_mode = ToolMode::AddTextBox,
            "image" => {
                if let Some(p) = rfd::FileDialog::new()
                    .set_title("Eklenecek Görseli Seçin")
                    .add_filter("Görseller", &["png", "jpg", "jpeg"])
                    .pick_file()
                {
                    match std::fs::read(&p) {
                        Ok(bytes) => {
                            self.set_pending_image_bytes(ctx, bytes, false, [0.22, 0.22, 0.72, 0.52]);
                        }
                        Err(e) => self.status_msg = Some((e.to_string(), true)),
                    }
                }
            }
            "sign" => {
                self.open_stamp_studio_modal(StampStudioTab::DrawSignature);
            }
            "note" => self.tool_mode = ToolMode::AddNote,
            "highlight" => self.tool_mode = ToolMode::Highlight,
            "redact" => {
                self.open_redaction_modal();
            }
            "find" => self.search_open = true,
            "ocr" => {
                self.command_modal = Some(CommandModal::Ocr { all_pages: false });
            }
            "compress" => {
                self.command_modal = Some(CommandModal::Compress {
                    preset: CompressionPreset::Medium,
                });
            }
            "convert" => self.convert_modal_open = true,
            "stamp" => {
                self.open_stamp_studio_modal(StampStudioTab::OfficeStamps);
            }
            "bookmarks" => {
                self.open_bookmarks_modal();
            }
            "pen" => {
                self.tool_mode = ToolMode::FreehandDraw;
                self.live_pen_points.clear();
                self.live_pen_page = None;
            }
            "shape" => {
                self.tool_mode = ToolMode::DrawShape;
            }
            "watermark" => {
                self.command_modal = Some(CommandModal::Watermark {
                    config: WatermarkHeaderConfig::default(),
                });
            }
            "page_numbers" => {
                let total = self.ws.page_count().max(1);
                self.command_modal = Some(CommandModal::PageNumbers {
                    config: PageNumberConfig::default(),
                    all_pages: true,
                    start_page_1: 1,
                    end_page_1: total,
                });
            }
            "extract_images" => {
                if let Some(folder) = rfd::FileDialog::new()
                    .set_title("Gömülü Görsellerin Çıkarılacağı Klasörü Seçin")
                    .pick_folder()
                {
                    self.request_extract_embedded_images_async(folder);
                }
            }
            "copy_text" => {
                self.request_extract_page_text_async(self.current_page);
            }
            "properties" => {
                self.request_read_metadata_async();
            }
            "compare" => {
                self.open_compare_modal();
            }
            "form_fill" => {
                self.open_form_fill_modal();
            }
            _ => {}
        }
    }

    fn draw_status_banner(&mut self, ui: &mut Ui, pal: &PressPalette, msg: &str, is_err: bool) {
        let (bg, border, fg) = if is_err {
            (
                if pal.dark {
                    Color32::from_rgb(64, 24, 28)
                } else {
                    Color32::from_rgb(254, 242, 242)
                },
                pal.danger,
                if pal.dark {
                    Color32::from_rgb(254, 202, 202)
                } else {
                    Color32::from_rgb(153, 27, 27)
                },
            )
        } else {
            (
                pal.btn_active_bg,
                pal.active_pill_stroke(),
                pal.text_primary,
            )
        };
        let mut close_clicked = false;
        let mut open_extracted: Option<PathBuf> = None;
        let extracted_path = if !is_err {
            self.last_extracted_pdf.clone()
        } else {
            None
        };
        let action_btn_w = if extracted_path.is_some() { 150.0 } else { 0.0 };
        let fr = Frame::new()
            .fill(bg)
            .stroke(Stroke::new(1.0_f32, border))
            .corner_radius(CornerRadius::same(9))
            .inner_margin(Margin::symmetric(12, 6))
            .show(ui, |ui| {
                let inner_w = ui.available_width().max(180.0);
                ui.set_width(inner_w);
                let text_w = (inner_w - 30.0 - action_btn_w).max(120.0);
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    ui.allocate_ui_with_layout(
                        Vec2::new(text_w, 0.0),
                        egui::Layout::top_down(egui::Align::LEFT),
                        |ui| {
                            ui.set_min_width(text_w);
                            ui.add_space(2.0);
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(msg).font(regular_font(11.3)).color(fg),
                                )
                                .wrap(),
                            );
                        },
                    );
                    if let Some(ref ep) = extracted_path {
                        if fluent_primary_btn(ui, pal.accent, "Çıkarılan PDF'i Aç", 142.0)
                            .clicked()
                        {
                            open_extracted = Some(ep.clone());
                        }
                    }
                    let cb = ui.add(
                        egui::Button::new(egui::RichText::new("×").font(bold_font(13.0)).color(fg))
                            .fill(Color32::TRANSPARENT)
                            .stroke(Stroke::NONE)
                            .min_size(Vec2::splat(22.0)),
                    );
                    if cb.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if cb.clicked() {
                        close_clicked = true;
                    }
                });
            });
        self.last_banner_rect = Some(fr.response.rect);
        if let Some(path) = open_extracted {
            self.last_extracted_pdf = None;
            self.request_open_pdf_async(path);
        }
        if close_clicked {
            self.status_msg = None;
            self.last_extracted_pdf = None;
        }
    }

    fn draw_mode_bar(&mut self, ui: &mut Ui, pal: &PressPalette, hint: &str) {
        let ctx = ui.ctx().clone();
        Frame::new()
            .fill(pal.card_bg)
            .stroke(Stroke::new(1.0_f32, pal.active_pill_stroke()))
            .corner_radius(CornerRadius::same(9))
            .inner_margin(Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if self.tool_mode == ToolMode::EditImage {
                        let key = (self.ws.revision, self.current_page);
                        let scanning = self.in_flight_img_inspect.contains(&key);
                        if scanning {
                            ui.spinner();
                            ui.label(
                                egui::RichText::new(format!(
                                    "Sayfa {} görselleri algılanıyor...",
                                    self.current_page + 1
                                ))
                                .font(bold_font(11.0))
                                .color(pal.text_primary),
                            );
                        } else if self.selected_image.is_some() {
                            let (badge_txt, has_changes, mut lock_aspect) = {
                                let s = self.selected_image.as_ref().unwrap();
                                (
                                    format!(
                                        "Görsel #{} • {}×{} px ({})",
                                        s.info.index + 1,
                                        s.info.pixel_size.0,
                                        s.info.pixel_size.1,
                                        s.info.color_space
                                    ),
                                    s.has_changes(),
                                    s.lock_aspect,
                                )
                            };
                            paint_badge(ui, &badge_txt, pal.btn_active_bg, pal.accent_bright);

                            let mut do_replace = false;
                            let mut do_rot = false;
                            let mut do_fliph = false;
                            let mut do_flipv = false;
                            let mut do_save_png = false;
                            let mut do_reset = false;
                            let mut do_remove = false;
                            let mut do_commit = false;

                            if fluent_secondary_btn(ui, pal, "Değiştir...", 84.0)
                                .on_hover_text("Bilgisayardan yeni PNG/JPG seçerek bu görseli değiştirir")
                                .clicked()
                            {
                                do_replace = true;
                            }
                            if fluent_secondary_btn(ui, pal, "↻ 90°", 56.0)
                                .on_hover_text("Görseli saat yönünde 90° döndürür")
                                .clicked()
                            {
                                do_rot = true;
                            }
                            if fluent_secondary_btn(ui, pal, "⇄", 34.0)
                                .on_hover_text("Yatay ayna (sağ-sol çevir)")
                                .clicked()
                            {
                                do_fliph = true;
                            }
                            if fluent_secondary_btn(ui, pal, "⇅", 34.0)
                                .on_hover_text("Dikey ayna (üst-alt çevir)")
                                .clicked()
                            {
                                do_flipv = true;
                            }
                            if ui
                                .checkbox(&mut lock_aspect, "Oran")
                                .on_hover_text("Köşeden boyutlandırırken en-boy oranını koru")
                                .changed()
                            {
                                if let Some(ref mut s) = self.selected_image {
                                    s.lock_aspect = lock_aspect;
                                }
                            }
                            if fluent_secondary_btn(ui, pal, "PNG Kaydet", 88.0)
                                .on_hover_text("Seçili görseli yüksek çözünürlüklü PNG dosyası olarak kaydeder")
                                .clicked()
                            {
                                do_save_png = true;
                            }
                            if has_changes
                                && fluent_secondary_btn(ui, pal, "Sıfırla", 60.0)
                                    .on_hover_text("Henüz uygulanmamış taşıma/döndürme/değiştirme işlemini geri alır")
                                    .clicked()
                            {
                                do_reset = true;
                            }
                            let rm_btn = egui::Button::new(
                                egui::RichText::new("Kaldır (Del)")
                                    .font(bold_font(11.0))
                                    .color(Color32::WHITE),
                            )
                            .fill(pal.solid_danger_bg())
                            .corner_radius(CornerRadius::same(6))
                            .min_size(Vec2::new(88.0, 26.0));
                            let rm_r = ui
                                .add(rm_btn)
                                .on_hover_text("Görseli arka planı bozmadan doğrudan PDF'den siler (Delete)");
                            if rm_r.hovered() {
                                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            if rm_r.clicked() {
                                do_remove = true;
                            }
                            if has_changes
                                && fluent_primary_btn(ui, pal.accent, "Uygula (Enter)", 108.0)
                                    .on_hover_text("Görsel değişikliklerini PDF'ye kalıcı olarak uygular")
                                    .clicked()
                            {
                                do_commit = true;
                            }

                            if do_replace {
                                if let Some(p) = rfd::FileDialog::new()
                                    .set_title("Yerine Koyulacak Görseli Seçin")
                                    .add_filter("Görseller", &["png", "jpg", "jpeg"])
                                    .pick_file()
                                {
                                    match std::fs::read(&p) {
                                        Ok(bytes) => {
                                            if let Ok(im) = load_image_from_memory_safe(&bytes) {
                                                let (iw, ih) = (im.width().max(1), im.height().max(1));
                                                if let Some(ref mut s) = self.selected_image {
                                                    s.replacement_bytes = Some(bytes);
                                                    s.rot_cw = 0;
                                                    s.flip_h = false;
                                                    s.flip_v = false;
                                                    s.aspect_ratio = (iw as f32 / ih as f32).clamp(0.1, 10.0);
                                                    s.preview_tex = None;
                                                }
                                                self.status_msg = Some((
                                                    "Yeni görsel yüklendi — boyutlandırıp 'Uygula (Enter)' ile kaydedin."
                                                        .into(),
                                                    false,
                                                ));
                                            } else {
                                                self.status_msg = Some(("Seçilen görsel okunamadı veya boyut sınırını aşıyor.".into(), true));
                                            }
                                        }
                                        Err(e) => self.status_msg = Some((e.to_string(), true)),
                                    }
                                }
                            }
                            if do_rot {
                                if let Some(ref mut s) = self.selected_image {
                                    s.rot_cw = (s.rot_cw + 90) % 360;
                                    // 90° döndürünce kutu en-boy oranını da çevir
                                    let (pw, ph) = self
                                        .ws
                                        .page_sizes
                                        .get(s.page_idx)
                                        .copied()
                                        .unwrap_or((595.0, 842.0));
                                    let r = sanitize_norm_rect(s.edit_rect);
                                    let cx = (r[0] + r[2]) * 0.5;
                                    let cy = (r[1] + r[3]) * 0.5;
                                    let old_w_pt = (r[2] - r[0]) * pw;
                                    let old_h_pt = (r[3] - r[1]) * ph;
                                    let new_nw = (old_h_pt / pw.max(1.0)).clamp(0.05, 0.96);
                                    let new_nh = (old_w_pt / ph.max(1.0)).clamp(0.04, 0.96);
                                    let x0 = (cx - new_nw * 0.5).clamp(0.0, (1.0 - new_nw).max(0.0));
                                    let y0 = (cy - new_nh * 0.5).clamp(0.0, (1.0 - new_nh).max(0.0));
                                    s.edit_rect = [x0, y0, (x0 + new_nw).min(1.0), (y0 + new_nh).min(1.0)];
                                    s.aspect_ratio = (1.0 / s.aspect_ratio.max(0.1)).clamp(0.1, 10.0);
                                    s.preview_tex = None;
                                }
                            }
                            if do_fliph {
                                if let Some(ref mut s) = self.selected_image {
                                    s.flip_h = !s.flip_h;
                                    s.preview_tex = None;
                                }
                            }
                            if do_flipv {
                                if let Some(ref mut s) = self.selected_image {
                                    s.flip_v = !s.flip_v;
                                    s.preview_tex = None;
                                }
                            }
                            if do_reset {
                                if let Some(ref mut s) = self.selected_image {
                                    let (pw, ph) = self
                                        .ws
                                        .page_sizes
                                        .get(s.page_idx)
                                        .copied()
                                        .unwrap_or((595.0, 842.0));
                                    s.edit_rect = s.info.norm_rect;
                                    let box_w_pt =
                                        ((s.info.norm_rect[2] - s.info.norm_rect[0]).abs() * pw)
                                            .max(1.0);
                                    let box_h_pt =
                                        ((s.info.norm_rect[3] - s.info.norm_rect[1]).abs() * ph)
                                            .max(1.0);
                                    s.aspect_ratio = (box_w_pt / box_h_pt).clamp(0.1, 10.0);
                                    s.rot_cw = 0;
                                    s.flip_h = false;
                                    s.flip_v = false;
                                    s.replacement_bytes = None;
                                    s.preview_tex = None;
                                }
                            }
                            if do_save_png {
                                if let (Some(ref s), Some(ref bytes)) = (&self.selected_image, &self.ws.bytes) {
                                    if let Some(dst) = rfd::FileDialog::new()
                                        .set_title("Görseli PNG Olarak Kaydet")
                                        .set_file_name(format!(
                                            "sayfa_{}_gorsel_{}.png",
                                            s.page_idx + 1,
                                            s.info.index + 1
                                        ))
                                        .add_filter("PNG Görseli", &["png"])
                                        .save_file()
                                    {
                                        self.busy_label = Some("Görsel PNG olarak dışa aktarılıyor...".into());
                                        let _ = self.worker_tx.send(WorkerReq::ExportImagePng {
                                            rev: self.ws.revision,
                                            bytes: Arc::clone(bytes),
                                            page_idx: s.page_idx,
                                            norm_rect: s.info.norm_rect,
                                            rot_cw: s.rot_cw,
                                            flip_h: s.flip_h,
                                            flip_v: s.flip_v,
                                            replacement_bytes: s.replacement_bytes.clone(),
                                            target: dst,
                                        });
                                    }
                                }
                            }
                            if do_remove {
                                self.dispatch_remove_selected_image();
                            } else if do_commit {
                                self.dispatch_commit_selected_image();
                            }
                        } else {
                            let count = self
                                .page_images_cache
                                .get(&key)
                                .map(|v| v.len())
                                .unwrap_or(0);
                            let info_msg = if count > 0 {
                                format!(
                                    "Görsel düzenleme: Sayfada {} görsel algılandı — düzenlemek için üzerine tıklayın (veya alan çizin).",
                                    count
                                )
                            } else {
                                "Görsel düzenleme: Bu sayfada gömülü görsel yok — fareyle alan sürükleyerek yine de görsel değiştirebilirsiniz.".to_string()
                            };
                            ui.label(
                                egui::RichText::new(info_msg)
                                    .font(bold_font(11.0))
                                    .color(pal.text_primary),
                            );
                        }
                    } else if self.tool_mode == ToolMode::PlaceImage {
                        ui.label(
                            egui::RichText::new(if self.pending_image_is_signature {
                                "İmza yerleştirme:"
                            } else {
                                "Görsel yerleştirme:"
                            })
                            .font(bold_font(11.0))
                            .color(pal.text_primary),
                        );
                        if fluent_secondary_btn(ui, pal, "↻ 90°", 56.0)
                            .on_hover_text("90° saat yönünde döndür")
                            .clicked()
                        {
                            self.pending_image_rot_cw = (self.pending_image_rot_cw + 90) % 360;
                            let (pw, ph) = self
                                .ws
                                .page_sizes
                                .get(self.current_page)
                                .copied()
                                .unwrap_or((595.0, 842.0));
                            let r = sanitize_norm_rect(self.pending_image_rect);
                            let cx = (r[0] + r[2]) * 0.5;
                            let cy = (r[1] + r[3]) * 0.5;
                            let old_w_pt = (r[2] - r[0]) * pw;
                            let old_h_pt = (r[3] - r[1]) * ph;
                            let new_nw = (old_h_pt / pw.max(1.0)).clamp(0.05, 0.96);
                            let new_nh = (old_w_pt / ph.max(1.0)).clamp(0.04, 0.96);
                            let x0 = (cx - new_nw * 0.5).clamp(0.0, (1.0 - new_nw).max(0.0));
                            let y0 = (cy - new_nh * 0.5).clamp(0.0, (1.0 - new_nh).max(0.0));
                            self.pending_image_rect = [x0, y0, (x0 + new_nw).min(1.0), (y0 + new_nh).min(1.0)];
                            self.refresh_pending_image_preview(&ctx);
                        }
                        if fluent_secondary_btn(ui, pal, "⇄", 34.0)
                            .on_hover_text("Yatay ayna")
                            .clicked()
                        {
                            self.pending_image_flip_h = !self.pending_image_flip_h;
                            self.refresh_pending_image_preview(&ctx);
                        }
                        if fluent_secondary_btn(ui, pal, "⇅", 34.0)
                            .on_hover_text("Dikey ayna")
                            .clicked()
                        {
                            self.pending_image_flip_v = !self.pending_image_flip_v;
                            self.refresh_pending_image_preview(&ctx);
                        }
                        ui.checkbox(&mut self.pending_image_lock_aspect, "Oran")
                            .on_hover_text("Köşeden boyutlandırırken en-boy oranını koru");
                        if fluent_secondary_btn(ui, pal, "Ortala", 60.0)
                            .on_hover_text("Görseli sayfanın tam ortasına hizala")
                            .clicked()
                        {
                            let r = sanitize_norm_rect(self.pending_image_rect);
                            let w = r[2] - r[0];
                            let h = r[3] - r[1];
                            let x0 = ((1.0 - w) * 0.5).clamp(0.0, 1.0 - w);
                            let y0 = ((1.0 - h) * 0.5).clamp(0.0, 1.0 - h);
                            self.pending_image_rect = [x0, y0, x0 + w, y0 + h];
                        }
                        if fluent_primary_btn(ui, pal.accent, "Yerleştir (Enter)", 118.0).clicked()
                        {
                            self.commit_pending_image();
                        }
                    } else if self.tool_mode == ToolMode::Highlight {
                        ui.label(
                            egui::RichText::new("Vurgulama rengi:")
                                .font(bold_font(11.0))
                                .color(pal.text_primary),
                        );
                        for (name, rgb) in [
                            ("Sarı", [1.0_f32, 0.92, 0.25]),
                            ("Yeşil", [0.40, 0.92, 0.52]),
                            ("Pembe", [1.0, 0.52, 0.72]),
                            ("Mavi", [0.42, 0.78, 1.0]),
                        ] {
                            let sel = (self.highlight_color[0] - rgb[0]).abs() < 0.05
                                && (self.highlight_color[1] - rgb[1]).abs() < 0.05;
                            let sw = Color32::from_rgb(
                                (rgb[0] * 255.0) as u8,
                                (rgb[1] * 255.0) as u8,
                                (rgb[2] * 255.0) as u8,
                            );
                            let btn = egui::Button::new(
                                egui::RichText::new(name)
                                    .font(bold_font(10.5))
                                    .color(Color32::from_rgb(15, 23, 42)),
                            )
                            .fill(sw)
                            .stroke(Stroke::new(
                                if sel { 2.0_f32 } else { 1.0_f32 },
                                if sel { pal.accent_bright } else { pal.border },
                            ))
                            .corner_radius(CornerRadius::same(5));
                            if ui
                                .add(btn)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                self.highlight_color = rgb;
                            }
                        }
                    } else if self.tool_mode == ToolMode::FreehandDraw
                        || self.tool_mode == ToolMode::DrawShape
                    {
                        if self.tool_mode == ToolMode::DrawShape {
                            for kind in [
                                ShapeKind::Rect,
                                ShapeKind::Arrow,
                                ShapeKind::Line,
                                ShapeKind::Ellipse,
                            ] {
                                if ui
                                    .selectable_label(self.draw_shape_kind == kind, kind.label_tr())
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    self.draw_shape_kind = kind;
                                }
                            }
                            ui.separator();
                        } else {
                            ui.label(
                                egui::RichText::new("Kalem:")
                                    .font(bold_font(11.0))
                                    .color(pal.text_primary),
                            );
                        }
                        for (name, rgb) in [
                            ("Kırmızı", [0.88_f32, 0.16, 0.18]),
                            ("Mavi", [0.15, 0.39, 0.92]),
                            ("Siyah", [0.08, 0.10, 0.16]),
                            ("Yeşil", [0.09, 0.62, 0.28]),
                            ("Turuncu", [0.92, 0.44, 0.08]),
                        ] {
                            let sel = (self.draw_color[0] - rgb[0]).abs() < 0.06
                                && (self.draw_color[1] - rgb[1]).abs() < 0.06;
                            let sw = Color32::from_rgb(
                                (rgb[0] * 255.0) as u8,
                                (rgb[1] * 255.0) as u8,
                                (rgb[2] * 255.0) as u8,
                            );
                            let (r, resp) = ui.allocate_exact_size(Vec2::splat(20.0), Sense::click());
                            if resp.hovered() {
                                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            ui.painter().circle_filled(r.center(), 7.5, sw);
                            if sel {
                                ui.painter().circle_stroke(
                                    r.center(),
                                    9.2,
                                    Stroke::new(2.0_f32, pal.accent_bright),
                                );
                            }
                            if resp.on_hover_text(name).clicked() {
                                self.draw_color = rgb;
                            }
                        }
                        ui.label(egui::RichText::new("Kalınlık:").font(regular_font(10.5)));
                        ui.add(
                            egui::Slider::new(&mut self.draw_width, 1.0..=8.0)
                                .show_value(false)
                                .max_decimals(1),
                        );
                    } else if self.tool_mode == ToolMode::Redact {
                        paint_badge(
                            ui,
                            &format!(
                                "Kalıcı Karartma • {} alan",
                                self.redaction_state.rects.len()
                            ),
                            Color32::from_rgb(127, 29, 29),
                            Color32::from_rgb(254, 202, 202),
                        );
                        ui.label(
                            egui::RichText::new("Karartılacak alanları sürükleyip seçin.")
                                .font(regular_font(10.8))
                                .color(pal.text_muted),
                        );
                        if fluent_primary_btn(ui, pal.danger, "Karartma Paneli", 122.0).clicked() {
                            self.redaction_state.open = true;
                        }
                        if !self.redaction_state.rects.is_empty()
                            && fluent_secondary_btn(ui, pal, "Kutuları Temizle", 112.0).clicked()
                        {
                            self.redaction_state.rects.clear();
                        }
                    } else {
                        ui.label(
                            egui::RichText::new(hint)
                                .font(bold_font(11.0))
                                .color(pal.text_primary),
                        );
                    }
                    if fluent_secondary_btn(ui, pal, "İptal (Esc)", 82.0).clicked() {
                        self.clear_pending_overlays();
                    }
                });
            });
    }

    fn draw_search_bar(&mut self, ui: &mut Ui, pal: &PressPalette) {
        Frame::new()
            .fill(pal.card_bg)
            .stroke(Stroke::new(1.0_f32, pal.border))
            .corner_radius(CornerRadius::same(9))
            .inner_margin(Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(egui::RichText::new("Ara:").font(bold_font(11.2)));
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut self.search_query)
                            .desired_width(196.0)
                            .hint_text("Belgede kelime ara..."),
                    );
                    if r.changed() {
                        self.search_pending_since = Some(Instant::now());
                    }
                    let enter_pressed = ui.input(|i| i.key_pressed(Key::Enter));
                    let shift_held = ui.input(|i| i.modifiers.shift);
                    if (r.lost_focus() || r.has_focus()) && enter_pressed {
                        if self.search_pending_since.is_some()
                            || (self.search_hits.is_empty() && !self.search_busy)
                        {
                            self.search_pending_since = None;
                            self.dispatch_search_now();
                        } else if !self.search_hits.is_empty() {
                            self.navigate_search_hit(if shift_held { -1 } else { 1 });
                        }
                        r.request_focus();
                    } else if r.has_focus() && !self.search_hits.is_empty() {
                        if ui.input(|i| i.key_pressed(Key::ArrowDown)) {
                            self.navigate_search_hit(1);
                        } else if ui.input(|i| i.key_pressed(Key::ArrowUp)) {
                            self.navigate_search_hit(-1);
                        }
                    }

                    // Türkçe duyarlı & Tam sözcük hızlı geçiş yongaları (P03)
                    let tr_chip = ui
                        .selectable_label(
                            self.search_turkish_exact,
                            egui::RichText::new("Türkçe duyarlı").font(bold_font(10.4)),
                        )
                        .on_hover_text(
                            "Türkçe harfleri ayırt eder (FİŞ araması OFİS ile eşleşmez; İ↔i, I↔ı büyük/küçük harf duyarlıdır)",
                        );
                    if tr_chip.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if tr_chip.clicked() {
                        self.search_turkish_exact = !self.search_turkish_exact;
                        self.search_pending_since = None;
                        self.dispatch_search_now();
                    }

                    let ww_chip = ui
                        .selectable_label(
                            self.search_whole_word,
                            egui::RichText::new("Tam sözcük").font(bold_font(10.4)),
                        )
                        .on_hover_text(
                            "Yalnızca tam sözcük eşleşmelerini bulur (ör. fiş araması afiş içinde eşleşmez)",
                        );
                    if ww_chip.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if ww_chip.clicked() {
                        self.search_whole_word = !self.search_whole_word;
                        self.search_pending_since = None;
                        self.dispatch_search_now();
                    }

                    let count = self.search_hits.len();
                    let status = if self.search_busy {
                        "Aranıyor...".to_string()
                    } else if self.search_query.trim().is_empty() {
                        "0 sonuç".to_string()
                    } else if count == 0 {
                        "Eşleşme yok".to_string()
                    } else {
                        format!(
                            "{} / {}  •  {} eşleşme ({} satır)",
                            self.search_idx + 1,
                            count,
                            self.search_total_occurrences,
                            self.search_matching_lines
                        )
                    };
                    ui.label(
                        egui::RichText::new(status)
                            .font(regular_font(11.0))
                            .color(pal.text_muted),
                    );
                    if count > 0 {
                        let prev_btn = ui
                            .small_button("‹")
                            .on_hover_text("Önceki eşleşme (Shift+Enter / ↑)");
                        if prev_btn.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if prev_btn.clicked() {
                            self.navigate_search_hit(-1);
                        }
                        let next_btn = ui
                            .small_button("›")
                            .on_hover_text("Sonraki eşleşme (Enter / ↓)");
                        if next_btn.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if next_btn.clicked() {
                            self.navigate_search_hit(1);
                        }
                        if let Some(hit) = self.search_hits.get(self.search_idx) {
                            let occ_suffix = if hit.line_occurrences > 1 {
                                format!(" [{}/{}]", hit.occurrence_in_line, hit.line_occurrences)
                            } else {
                                String::new()
                            };
                            ui.label(
                                egui::RichText::new(format!(
                                    "S.{}{}: {}",
                                    hit.page_index + 1,
                                    occ_suffix,
                                    hit.snippet
                                ))
                                .font(regular_font(10.5))
                                .color(pal.text_muted),
                            );
                        }
                    }
                    let close_btn = ui
                        .small_button("×")
                        .on_hover_text("Aramayı kapat (Esc)");
                    if close_btn.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if close_btn.clicked() {
                        self.search_open = false;
                        self.search_hits.clear();
                        self.search_total_occurrences = 0;
                        self.search_matching_lines = 0;
                        self.search_pending_since = None;
                    }
                });
            });
    }

    fn draw_welcome_view(&mut self, ui: &mut Ui, ctx: &egui::Context, pal: &PressPalette) {
        let avail = ui.available_size();
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add_space((avail.y * 0.10).clamp(16.0, 64.0));
                ui.vertical_centered(|ui| {
                    if let Some(ref tex) = self.app_icon_tex {
                        ui.image((tex.id(), Vec2::splat(64.0)));
                    }
                    ui.add_space(10.0);
                    ui.label(
                        egui::RichText::new("AnvilPress")
                            .font(bold_font(22.0))
                            .color(pal.text_primary),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(
                            "Bir PDF açın, pencereye sürükleyip bırakın ya da birden fazla PDF'yi tek tıkla birleştirin.",
                        )
                        .font(regular_font(12.0))
                        .color(pal.text_muted),
                    );
                    ui.add_space(16.0);

                    ui.horizontal(|ui| {
                        let total_w = 112.0 + 136.0 + 122.0 + 16.0;
                        let pad = ((ui.available_width() - total_w) * 0.5).max(0.0);
                        ui.add_space(pad);
                        if fluent_primary_btn(ui, pal.accent, "PDF Aç", 112.0).clicked() {
                            self.open_pdf_dialog();
                        }
                        if fluent_secondary_btn(ui, pal, "PDF'leri Birleştir", 136.0).clicked() {
                            self.execute_tool_action(ctx, "merge");
                        }
                        if fluent_secondary_btn(ui, pal, "Boş PDF Oluştur", 122.0).clicked() {
                            if let Ok(b) = create_sample_pdf(&[""]) {
                                self.password_prompt.close_and_clear();
                                self.security_modal.close_and_clear();
                                let _ = self.ws.open_bytes(b, None);
                                self.current_page = 0;
                                self.invalidate_textures();
                            }
                        }
                    });

                    if !self.settings.recent_files.is_empty() {
                        ui.add_space(24.0);
                        let card_w = (avail.x - 40.0).clamp(280.0, 520.0);
                        Frame::new()
                            .fill(pal.card_bg)
                            .stroke(Stroke::new(1.0_f32, pal.border))
                            .corner_radius(CornerRadius::same(10))
                            .inner_margin(Margin::same(12))
                            .show(ui, |ui| {
                                ui.set_width(card_w);
                                ui.label(
                                    egui::RichText::new("Son PDF Dosyaları")
                                        .font(bold_font(12.5))
                                        .color(pal.text_primary),
                                );
                                ui.add_space(6.0);
                                let mut to_open: Option<PathBuf> = None;
                                let mut to_remove: Option<String> = None;
                                for (i, p_str) in
                                    self.settings.recent_files.iter().take(6).enumerate()
                                {
                                    let p = PathBuf::from(p_str);
                                    let fname = p
                                        .file_name()
                                        .and_then(|s| s.to_str())
                                        .unwrap_or(p_str);
                                    let (r, resp) = ui.allocate_exact_size(
                                        Vec2::new(card_w - 4.0, 32.0),
                                        Sense::click(),
                                    );
                                    let del_r = Rect::from_center_size(
                                        Pos2::new(r.max.x - 16.0, r.center().y),
                                        Vec2::splat(22.0),
                                    );
                                    let del_resp = ui.interact(
                                        del_r,
                                        Id::new(("ap_rec_del", i)),
                                        Sense::click(),
                                    );
                                    if resp.hovered() || del_resp.hovered() {
                                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                        ui.painter().rect_filled(
                                            r,
                                            CornerRadius::same(6),
                                            pal.btn_hover_bg,
                                        );
                                    }
                                    let clip_r = Rect::from_min_max(
                                        Pos2::new(r.min.x + 8.0, r.min.y),
                                        Pos2::new(del_r.min.x - 6.0, r.max.y),
                                    )
                                    .intersect(ui.clip_rect());
                                    if clip_r.is_positive() {
                                        let clip = ui.painter().with_clip_rect(clip_r);
                                        clip.text(
                                            Pos2::new(r.min.x + 8.0, r.center().y),
                                            Align2::LEFT_CENTER,
                                            fname,
                                            regular_font(11.5),
                                            pal.text_primary,
                                        );
                                    }
                                    ui.painter().text(
                                        del_r.center(),
                                        Align2::CENTER_CENTER,
                                        "×",
                                        bold_font(12.0),
                                        if del_resp.hovered() {
                                            pal.danger
                                        } else {
                                            pal.text_muted
                                        },
                                    );
                                    if del_resp.on_hover_text("Listeden kaldır").clicked() {
                                        to_remove = Some(p_str.clone());
                                    } else if resp.on_hover_text(p_str).clicked() {
                                        to_open = Some(p);
                                    }
                                }
                                if let Some(rm) = to_remove {
                                    self.settings.recent_files.retain(|x| x != &rm);
                                    self.settings.save();
                                } else if let Some(p) = to_open {
                                    self.request_open_pdf_async(p);
                                }
                            });
                    }
                });
            });
    }

    /// Tam tuval Sayfa Düzenleyici Izgara Görünümü (Grid Organizer + Çoklu Seçim + Sürükle-Bırak Sıralama, v1.11.0).
    fn draw_grid_organizer_canvas(&mut self, ui: &mut Ui, ctx: &egui::Context, pal: &PressPalette) {
        let total = self.ws.page_count();
        if total == 0 {
            return;
        }
        let mut do_rotate_cw = false;
        let mut do_rotate_ccw = false;
        let mut do_delete = false;
        let mut do_extract = false;
        let mut do_insert_pdf = false;
        let mut do_blank = false;
        let mut do_select_all = false;
        let mut do_clear_sel = false;
        let mut exit_grid = false;

        // Üst toplu işlem çubuğu (Obsidian Bento)
        Frame::new()
            .fill(pal.card_bg)
            .stroke(Stroke::new(1.0_f32, pal.border))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::symmetric(10, 7))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let sel_count = if self.grid_selected_pages.is_empty() {
                        0
                    } else {
                        self.grid_selected_pages.len()
                    };
                    paint_badge(
                        ui,
                        &format!("{} / {} sayfa seçili", sel_count, total),
                        pal.active_pill_fill(),
                        pal.accent_bright,
                    );
                    ui.add_space(4.0);
                    if fluent_secondary_btn(ui, pal, "Tümünü Seç", 84.0).clicked() {
                        do_select_all = true;
                    }
                    if sel_count > 0 && fluent_secondary_btn(ui, pal, "Temizle", 64.0).clicked() {
                        do_clear_sel = true;
                    }
                    paint_toolbar_vdiv(ui, pal.border);
                    let busy = self.busy_label.is_some();
                    ui.add_enabled_ui(!busy, |ui| {
                        if fluent_secondary_btn(ui, pal, "↻ 90°", 58.0)
                            .on_hover_text("Seçili sayfaları saat yönünde 90° döndür")
                            .clicked()
                        {
                            do_rotate_cw = true;
                        }
                        if fluent_secondary_btn(ui, pal, "↺ 90°", 58.0)
                            .on_hover_text("Seçili sayfaları sola 90° döndür")
                            .clicked()
                        {
                            do_rotate_ccw = true;
                        }
                        if fluent_secondary_btn(ui, pal, "Çıkar", 58.0)
                            .on_hover_text("Seçili sayfaları yeni PDF olarak çıkar")
                            .clicked()
                        {
                            do_extract = true;
                        }
                        if fluent_secondary_btn(ui, pal, "PDF Ekle", 68.0)
                            .on_hover_text("Seçili sayfadan sonra başka bir PDF ekle")
                            .clicked()
                        {
                            do_insert_pdf = true;
                        }
                        if fluent_secondary_btn(ui, pal, "Boş Sayfa", 74.0)
                            .on_hover_text("Seçili sayfadan sonra boş sayfa ekle")
                            .clicked()
                        {
                            do_blank = true;
                        }
                        let can_del = total > 1 && sel_count < total;
                        ui.add_enabled_ui(can_del, |ui| {
                            if fluent_primary_btn(ui, pal.solid_danger_bg(), "Sil", 48.0)
                                .on_hover_text("Seçili sayfaları sil (Ctrl+Z ile geri alınabilir)")
                                .clicked()
                            {
                                do_delete = true;
                            }
                        });
                    });
                    paint_toolbar_vdiv(ui, pal.border);
                    ui.label(
                        egui::RichText::new("Boyut:")
                            .font(regular_font(10.5))
                            .color(pal.text_muted),
                    );
                    ui.add(
                        egui::Slider::new(&mut self.grid_thumb_scale, 0.7..=1.5)
                            .show_value(false)
                            .step_by(0.05),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if fluent_primary_btn(ui, pal.solid_accent_bg(), "Okuyucuya Dön", 108.0)
                            .clicked()
                        {
                            exit_grid = true;
                        }
                    });
                });
                ui.add_space(3.0);
                ui.label(
                    egui::RichText::new(
                        "İpucu: Çoklu seçim için Ctrl+Tıkla veya Shift+Tıkla; sayfa sırasını değiştirmek için kartı sürükleyip başka bir sayfanın üzerine bırakın; açmak için çift tıklayın.",
                    )
                    .font(regular_font(10.0))
                    .color(pal.text_muted),
                );
            });
        ui.add_space(8.0);

        let avail_w = ui.available_width().max(240.0);
        let card_w = (152.0 * self.grid_thumb_scale).clamp(112.0, 230.0);
        let card_h = (card_w * 1.38 + 30.0).round();
        let gap = 12.0_f32;
        let cols = (((avail_w + gap) / (card_w + gap)).floor() as usize).max(1);
        let num_rows = total.div_ceil(cols);

        let mut clicked_page: Option<(usize, bool, bool)> = None;
        let mut dbl_clicked_page: Option<usize> = None;
        let mut drop_target: Option<usize> = None;
        let pointer_pos = ctx.input(|i| i.pointer.hover_pos());
        let pointer_released = ctx.input(|i| i.pointer.any_released());
        let ctrl_down = ctx.input(|i| i.modifiers.ctrl || i.modifiers.command);
        let shift_down = ctx.input(|i| i.modifiers.shift);

        egui::ScrollArea::vertical()
            .id_salt("ap_grid_organizer_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add_space(4.0);
                for row_idx in 0..num_rows {
                    let first_in_row = row_idx * cols;
                    let end_in_row = (first_in_row + cols).min(total);
                    ui.horizontal(|ui| {
                        let used_w = (end_in_row - first_in_row) as f32 * card_w
                            + (end_in_row - first_in_row).saturating_sub(1) as f32 * gap;
                        let pad_x = ((avail_w - used_w) * 0.5).max(4.0);
                        ui.add_space(pad_x);

                        for idx in first_in_row..end_in_row {
                            if idx > first_in_row {
                                ui.add_space(gap);
                            }
                            let (card_r, resp) = ui.allocate_exact_size(
                                Vec2::new(card_w, card_h),
                                Sense::click_and_drag(),
                            );
                            let visible = ui.is_rect_visible(card_r.expand2(Vec2::new(0.0, 220.0)));
                            if !visible {
                                continue;
                            }

                            let is_selected = self.grid_selected_pages.contains(&idx);
                            let is_current = idx == self.current_page;
                            let is_drag_src = self.grid_dragging_page == Some(idx);
                            let is_drop_hover = self.grid_dragging_page.is_some()
                                && self.grid_dragging_page != Some(idx)
                                && pointer_pos.map(|p| card_r.contains(p)).unwrap_or(false);

                            if is_drop_hover {
                                drop_target = Some(idx);
                            }
                            if resp.drag_started() {
                                self.grid_dragging_page = Some(idx);
                            }
                            if resp.hovered() {
                                ctx.set_cursor_icon(if self.grid_dragging_page.is_some() {
                                    egui::CursorIcon::Grabbing
                                } else {
                                    egui::CursorIcon::PointingHand
                                });
                            }
                            if resp.double_clicked() {
                                dbl_clicked_page = Some(idx);
                            } else if resp.clicked() {
                                clicked_page = Some((idx, ctrl_down, shift_down));
                            }

                            let card_bg = if is_selected {
                                pal.active_pill_fill()
                            } else if resp.hovered() {
                                pal.btn_hover_bg
                            } else {
                                pal.card_bg
                            };
                            let border_col = if is_drop_hover {
                                pal.warning
                            } else if is_selected {
                                pal.accent
                            } else if is_current {
                                pal.active_pill_stroke()
                            } else {
                                pal.border
                            };
                            let border_w = if is_drop_hover || is_selected {
                                2.0_f32
                            } else {
                                1.0_f32
                            };

                            let painter = ui.painter();
                            painter.rect_filled(card_r, CornerRadius::same(10), card_bg);
                            painter.rect_stroke(
                                card_r,
                                CornerRadius::same(10),
                                Stroke::new(border_w, border_col),
                                egui::StrokeKind::Inside,
                            );

                            // Küçük resim kutusu
                            let thumb_area = Rect::from_min_max(
                                Pos2::new(card_r.min.x + 8.0, card_r.min.y + 8.0),
                                Pos2::new(card_r.max.x - 8.0, card_r.max.y - 28.0),
                            );
                            let (pw, ph) = self
                                .ws
                                .page_sizes
                                .get(idx)
                                .copied()
                                .unwrap_or((595.0, 842.0));
                            let aspect = (pw / ph.max(1.0)).clamp(0.35, 2.5);
                            let mut tw = thumb_area.width();
                            let mut th = tw / aspect;
                            if th > thumb_area.height() {
                                th = thumb_area.height();
                                tw = th * aspect;
                            }
                            let img_r = Rect::from_center_size(thumb_area.center(), Vec2::new(tw, th));
                            painter.rect_filled(img_r, CornerRadius::same(3), Color32::WHITE);
                            if let Some(tex) = self.get_or_request_thumb_texture(idx) {
                                let tint = if is_drag_src {
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 145)
                                } else {
                                    Color32::WHITE
                                };
                                painter.image(
                                    tex.id(),
                                    img_r,
                                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                    tint,
                                );
                            } else {
                                painter.text(
                                    img_r.center(),
                                    Align2::CENTER_CENTER,
                                    format!("{}", idx + 1),
                                    bold_font(12.0),
                                    Color32::from_rgb(100, 116, 139),
                                );
                            }
                            painter.rect_stroke(
                                img_r,
                                CornerRadius::same(3),
                                Stroke::new(1.0_f32, pal.border),
                                egui::StrokeKind::Inside,
                            );

                            // Seçim rozeti (sağ üst)
                            if is_selected {
                                let ck_c = Pos2::new(card_r.max.x - 16.0, card_r.min.y + 16.0);
                                painter.circle_filled(ck_c, 8.5, pal.solid_accent_bg());
                                painter.text(
                                    ck_c,
                                    Align2::CENTER_CENTER,
                                    "✓",
                                    bold_font(10.0),
                                    Color32::WHITE,
                                );
                            }

                            // Bırakma hedefi göstergesi (sol kenarda parlak çubuk)
                            if is_drop_hover {
                                painter.rect_filled(
                                    Rect::from_min_max(
                                        Pos2::new(card_r.min.x - 4.0, card_r.min.y + 8.0),
                                        Pos2::new(card_r.min.x, card_r.max.y - 8.0),
                                    ),
                                    CornerRadius::same(2),
                                    pal.warning,
                                );
                            }

                            // Alt sayfa numarası (clip_rect kesişimli)
                            let lbl_clip = Rect::from_min_max(
                                Pos2::new(card_r.min.x + 6.0, card_r.max.y - 24.0),
                                Pos2::new(card_r.max.x - 6.0, card_r.max.y - 4.0),
                            )
                            .intersect(ui.clip_rect());
                            if lbl_clip.is_positive() {
                                painter.with_clip_rect(lbl_clip).text(
                                    Pos2::new(card_r.center().x, card_r.max.y - 14.0),
                                    Align2::CENTER_CENTER,
                                    format!("Sayfa {}", idx + 1),
                                    if is_selected || is_current {
                                        bold_font(11.0)
                                    } else {
                                        regular_font(11.0)
                                    },
                                    if is_selected {
                                        pal.accent_bright
                                    } else {
                                        pal.text_primary
                                    },
                                );
                            }
                        }
                    });
                    ui.add_space(gap);
                }
            });

        // Sürükle-bırak bırakıldığında sırayı güncelle
        if pointer_released {
            if let Some(from_idx) = self.grid_dragging_page.take() {
                if let Some(to_idx) = drop_target {
                    if let Err(e) = self.grid_reorder_page(from_idx, to_idx) {
                        self.status_msg = Some((e, true));
                    }
                }
            }
        }

        if let Some(idx) = dbl_clicked_page {
            self.view_layout = ViewLayout::SingleContinuous;
            self.lock_page_view(idx);
            return;
        }
        if let Some((idx, ctrl, shift)) = clicked_page {
            self.grid_select_click(idx, ctrl, shift);
        }

        if do_select_all {
            self.grid_selected_pages = (0..total).collect();
            self.grid_anchor_page = Some(0);
        }
        if do_clear_sel {
            self.grid_selected_pages.clear();
            self.grid_anchor_page = None;
        }
        if do_rotate_cw {
            if let Err(e) = self.grid_bulk_rotate(90) {
                self.status_msg = Some((e, true));
            }
        }
        if do_rotate_ccw {
            if let Err(e) = self.grid_bulk_rotate(-90) {
                self.status_msg = Some((e, true));
            }
        }
        if do_delete {
            if let Err(e) = self.grid_bulk_delete() {
                self.status_msg = Some((e, true));
            }
        }
        if do_extract {
            let range = self.grid_selected_range_string();
            self.command_modal = Some(CommandModal::Extract {
                range,
                preserve_order: true,
                deduplicate: false,
                copy_bookmarks: true,
                last_saved_path: None,
                last_saved_count: 0,
            });
        }
        if do_insert_pdf {
            let after_pg = self
                .grid_selected_pages
                .iter()
                .next_back()
                .copied()
                .unwrap_or(self.current_page);
            if let Some(files) = rfd::FileDialog::new()
                .set_title("Araya Eklenecek PDF Seçin")
                .add_filter("PDF", &["pdf"])
                .pick_files()
            {
                self.request_merge_pdfs_async(files, Some(after_pg));
            }
        }
        if do_blank {
            let after_pg = self
                .grid_selected_pages
                .iter()
                .next_back()
                .copied()
                .unwrap_or(self.current_page);
            self.ws.selected_page = after_pg;
            match self.ws.insert_blank_page(after_pg) {
                Ok(new_idx) => {
                    self.current_page = new_idx;
                    self.ws.selected_page = new_idx;
                    self.grid_anchor_page = Some(new_idx);
                    self.page_jump_buf = (new_idx + 1).to_string();
                    self.page_jump_synced_page = new_idx;
                    self.clear_pending_redaction_state();
                    self.invalidate_textures();
                    self.grid_selected_pages.clear();
                    self.grid_selected_pages.insert(new_idx);
                    self.status_msg = Some(("Boş sayfa eklendi.".into(), false));
                }
                Err(e) => self.status_msg = Some((e, true)),
            }
        }
        if exit_grid {
            self.view_layout = ViewLayout::SingleContinuous;
            self.lock_page_view(self.current_page);
        }
    }

    fn draw_pdf_canvas(&mut self, ui: &mut Ui, ctx: &egui::Context, pal: &PressPalette) {
        let total = self.ws.page_count();
        if total == 0 {
            return;
        }
        let avail = ui.available_size();
        let (ref_w, ref_h) = self
            .ws
            .page_sizes
            .get(self.current_page.min(total - 1))
            .copied()
            .unwrap_or((595.0, 842.0));

        let spread_mode = self.view_layout == ViewLayout::FacingPages && total > 1;
        let target_scale = if self.zoom_fit {
            let eff_w = if spread_mode { ref_w * 2.0 + 18.0 } else { ref_w };
            ((avail.x - 42.0) / eff_w.max(1.0))
                .min((avail.y - 28.0) / ref_h.max(1.0))
                .clamp(0.25, 2.5)
        } else if self.zoom_fit_width {
            let eff_w = if spread_mode { ref_w * 2.0 + 18.0 } else { ref_w };
            ((avail.x - 42.0) / eff_w.max(1.0)).clamp(0.25, 3.0)
        } else {
            self.zoom_scale
        };
        self.last_effective_scale = target_scale;

        let scroll_target = self.pending_scroll_to_page.take();
        let mut best_visible_row: Option<(Vec<usize>, f32, f32)> = None;
        let ppp = ctx.pixels_per_point();

        // Çift sayfa (kitap/katalog) düzeninde satır gruplarını kur: [0], [1,2], [3,4], ...
        let rows: Vec<Vec<usize>> = if spread_mode {
            let mut r = Vec::new();
            r.push(vec![0]);
            let mut i = 1;
            while i < total {
                if i + 1 < total {
                    r.push(vec![i, i + 1]);
                    i += 2;
                } else {
                    r.push(vec![i]);
                    i += 1;
                }
            }
            r
        } else {
            (0..total).map(|i| vec![i]).collect()
        };

        let space_pan = self.tool_mode == ToolMode::Browse
            && !ctx.wants_keyboard_input()
            && ctx.input(|i| i.key_down(Key::Space));

        let scroll_out = egui::ScrollArea::both()
            .id_salt("ap_pdf_canvas_scroll")
            .auto_shrink([false, false])
            .drag_to_scroll(space_pan)
            .show(ui, |ui| {
                let viewport_clip = ui.clip_rect();
                ui.add_space(6.0);

                for row in &rows {
                    let gap = 14.0_f32;
                    let row_w: f32 = row
                        .iter()
                        .map(|&idx| {
                            let (pw, _) = self
                                .ws
                                .page_sizes
                                .get(idx)
                                .copied()
                                .unwrap_or((595.0, 842.0));
                            (pw * target_scale).max(120.0)
                        })
                        .sum::<f32>()
                        + if row.len() > 1 { gap } else { 0.0 };
                    let pad_x = (((avail.x - row_w) * 0.5).max(8.0) * ppp).round() / ppp;
                    let sense = if self.tool_mode == ToolMode::Browse && space_pan {
                        Sense::click()
                    } else {
                        Sense::click_and_drag()
                    };

                    let mut allocated: Vec<(usize, Rect, egui::Response)> = Vec::with_capacity(row.len());
                    ui.horizontal(|ui| {
                        ui.add_space(pad_x);
                        for (pos_in_row, &idx) in row.iter().enumerate() {
                            if pos_in_row > 0 {
                                ui.add_space(gap);
                            }
                            let (pw, ph) = self
                                .ws
                                .page_sizes
                                .get(idx)
                                .copied()
                                .unwrap_or((595.0, 842.0));
                            // Tam fiziksel piksel hizalaması: bilineer bulanıklığı sıfırlar (sıfır ek VRAM!)
                            let draw_w = ((pw * target_scale).max(120.0) * ppp).round() / ppp;
                            let draw_h = ((ph * target_scale).max(120.0) * ppp).round() / ppp;
                            let (r, resp) =
                                ui.allocate_exact_size(Vec2::new(draw_w, draw_h), sense);
                            let snapped = Rect::from_min_size(
                                Pos2::new((r.min.x * ppp).round() / ppp, (r.min.y * ppp).round() / ppp),
                                Vec2::new(draw_w, draw_h),
                            );
                            allocated.push((idx, snapped, resp));
                        }
                    });

                    let mut row_best_ov = 0.0_f32;
                    let mut row_best_ratio = 0.0_f32;
                    for (idx, page_r, page_resp) in allocated {
                        if scroll_target == Some(idx) {
                            let hit_scroll_rect = if self.search_open {
                                self.search_hits
                                    .get(self.search_idx)
                                    .filter(|h| h.page_index == idx)
                                    .and_then(|h| h.norm_rect)
                                    .map(|nr| {
                                        Rect::from_min_max(
                                            Pos2::new(
                                                page_r.min.x + nr[0] * page_r.width(),
                                                page_r.min.y + nr[1] * page_r.height(),
                                            ),
                                            Pos2::new(
                                                page_r.min.x + nr[2] * page_r.width(),
                                                page_r.min.y + nr[3] * page_r.height(),
                                            ),
                                        )
                                        .expand2(Vec2::new(40.0, 64.0))
                                    })
                            } else {
                                None
                            };
                            if let Some(hr) = hit_scroll_rect {
                                ui.scroll_to_rect(hr, Some(egui::Align::Center));
                            } else {
                                ui.scroll_to_rect(
                                    page_r.expand2(Vec2::new(0.0, 8.0)),
                                    Some(egui::Align::TOP),
                                );
                            }
                        }
                        let ov_top = page_r.min.y.max(viewport_clip.min.y);
                        let ov_bot = page_r.max.y.min(viewport_clip.max.y);
                        let ov = (ov_bot - ov_top).max(0.0);
                        let ratio = ov / page_r.height().max(1.0);
                        if ratio > row_best_ratio || ((ratio - row_best_ratio).abs() < 0.01 && ov > row_best_ov) {
                            row_best_ratio = ratio;
                            row_best_ov = ov;
                        }

                        // GÖRÜNÜR ALAN SANALLAŞTIRMASI: yalnızca ekranda veya komşu sayfalar çizilir!
                        let visible = ui.is_rect_visible(page_r.expand2(Vec2::new(0.0, 260.0)));
                        if visible {
                            let render_px = (page_r.width().max(page_r.height()) * ppp)
                                .clamp(700.0, 2200.0) as u32;
                            let tex = self.get_or_request_page_texture(idx, render_px);
                            self.ensure_all_page_notes_requested();
                            let notes = self.ws.list_page_notes_cached(idx);

                            let sheet_bg = match self.reading_tint {
                                ReadingTint::Normal => Color32::WHITE,
                                ReadingTint::Sepia => Color32::from_rgb(248, 240, 222),
                                ReadingTint::Night => Color32::from_rgb(212, 216, 224),
                            };
                            let img_tint = match self.reading_tint {
                                ReadingTint::Normal => Color32::WHITE,
                                ReadingTint::Sepia => Color32::from_rgb(250, 241, 220),
                                ReadingTint::Night => Color32::from_rgb(198, 204, 214),
                            };

                            ui.painter().rect_filled(page_r, 0.0, sheet_bg);
                            if let Some(ref t) = tex {
                                ui.painter().image(
                                    t.id(),
                                    page_r,
                                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                    img_tint,
                                );
                            } else {
                                ui.painter().text(
                                    page_r.center(),
                                    Align2::CENTER_CENTER,
                                    format!("Sayfa {} çiziliyor...", idx + 1),
                                    bold_font(13.0),
                                    Color32::from_rgb(100, 116, 139),
                                );
                            }
                            let is_active_page = idx == self.current_page;
                            if is_active_page {
                                ui.painter().rect_stroke(
                                    page_r,
                                    0.0,
                                    Stroke::new(
                                        if spread_mode { 2.4_f32 } else { 2.0_f32 },
                                        pal.accent,
                                    ),
                                    egui::StrokeKind::Outside,
                                );
                            } else {
                                ui.painter().rect_stroke(
                                    page_r,
                                    0.0,
                                    Stroke::new(1.0_f32, pal.border),
                                    egui::StrokeKind::Inside,
                                );
                            }

                            // Arama eşleşmeleri için sayfa içi görsel sarı / kehribar vurgulama kutuları (P03 • v1.9.0)
                            if self.search_open && !self.search_hits.is_empty() {
                                let clip_r = ui.clip_rect().intersect(page_r);
                                if clip_r.is_positive() {
                                    let hp = ui.painter().with_clip_rect(clip_r);
                                    let mut active_rect: Option<Rect> = None;
                                    for (hi, hit) in self.search_hits.iter().enumerate() {
                                        if hit.page_index != idx {
                                            continue;
                                        }
                                        let Some(nr) = hit.norm_rect else {
                                            continue;
                                        };
                                        let hr = Rect::from_min_max(
                                            Pos2::new(
                                                page_r.min.x + nr[0] * page_r.width(),
                                                page_r.min.y + nr[1] * page_r.height(),
                                            ),
                                            Pos2::new(
                                                page_r.min.x + nr[2] * page_r.width(),
                                                page_r.min.y + nr[3] * page_r.height(),
                                            ),
                                        );
                                        if hi == self.search_idx {
                                            active_rect = Some(hr);
                                        } else {
                                            hp.rect_filled(
                                                hr,
                                                CornerRadius::same(2),
                                                Color32::from_rgba_unmultiplied(253, 224, 71, 105),
                                            );
                                        }
                                    }
                                    if let Some(ahr) = active_rect {
                                        hp.rect_filled(
                                            ahr,
                                            CornerRadius::same(2),
                                            Color32::from_rgba_unmultiplied(245, 158, 11, 150),
                                        );
                                        hp.rect_stroke(
                                            ahr,
                                            CornerRadius::same(2),
                                            Stroke::new(1.8_f32, Color32::from_rgb(217, 119, 6)),
                                            egui::StrokeKind::Outside,
                                        );
                                    }
                                }
                            }

                            // Canlı KVKK Karartma Önizleme kutuları (sarı/kehribar — v1.11.0)
                            if !self.redaction_state.preview_matches.is_empty() {
                                let clip_r = ui.clip_rect().intersect(page_r);
                                if clip_r.is_positive() {
                                    let rp = ui.painter().with_clip_rect(clip_r);
                                    for pm in &self.redaction_state.preview_matches {
                                        if pm.page_index != idx {
                                            continue;
                                        }
                                        let pr = Rect::from_min_max(
                                            Pos2::new(
                                                page_r.min.x + pm.norm_rect[0] * page_r.width(),
                                                page_r.min.y + pm.norm_rect[1] * page_r.height(),
                                            ),
                                            Pos2::new(
                                                page_r.min.x + pm.norm_rect[2] * page_r.width(),
                                                page_r.min.y + pm.norm_rect[3] * page_r.height(),
                                            ),
                                        );
                                        if pm.approved {
                                            rp.rect_filled(
                                                pr,
                                                CornerRadius::same(2),
                                                Color32::from_rgba_unmultiplied(250, 204, 21, 130),
                                            );
                                            rp.rect_stroke(
                                                pr,
                                                CornerRadius::same(2),
                                                Stroke::new(1.5_f32, Color32::from_rgb(217, 119, 6)),
                                                egui::StrokeKind::Outside,
                                            );
                                        } else {
                                            rp.rect_stroke(
                                                pr,
                                                CornerRadius::same(2),
                                                Stroke::new(
                                                    1.0_f32,
                                                    Color32::from_rgba_unmultiplied(148, 163, 184, 175),
                                                ),
                                                egui::StrokeKind::Outside,
                                            );
                                        }
                                    }
                                }
                            }

                            // İşaretlenmiş bekleyen kalıcı karartma kutuları önizlemesi
                            for (ri, rbox) in self.redaction_state.rects.iter().enumerate() {
                                if rbox.page_index == idx {
                                    let rr = Rect::from_min_max(
                                        Pos2::new(
                                            page_r.min.x + rbox.norm_rect[0] * page_r.width(),
                                            page_r.min.y + rbox.norm_rect[1] * page_r.height(),
                                        ),
                                        Pos2::new(
                                            page_r.min.x + rbox.norm_rect[2] * page_r.width(),
                                            page_r.min.y + rbox.norm_rect[3] * page_r.height(),
                                        ),
                                    );
                                    ui.painter().rect_filled(
                                        rr,
                                        0.0,
                                        Color32::from_rgba_unmultiplied(15, 23, 42, 215),
                                    );
                                    ui.painter().rect_stroke(
                                        rr,
                                        0.0,
                                        Stroke::new(1.5_f32, Color32::from_rgb(239, 68, 68)),
                                        egui::StrokeKind::Inside,
                                    );
                                    if rr.width() >= 48.0 && rr.height() >= 14.0 {
                                        ui.painter().text(
                                            rr.center(),
                                            Align2::CENTER_CENTER,
                                            format!("KARART #{}", ri + 1),
                                            bold_font(9.0),
                                            Color32::from_rgb(254, 202, 202),
                                        );
                                    }
                                }
                            }

                            // Tuval sağ tık bağlam menüsü + etkileşimli metin seçimi + çift sayfa aktif seçim (Gezinme modunda)
                            if self.tool_mode == ToolMode::Browse {
                                self.ensure_page_text_spans(idx);
                                let rev = self.ws.revision;
                                let norm_of_browse = |pos: Pos2| -> [f32; 2] {
                                    [
                                        ((pos.x - page_r.min.x) / page_r.width()).clamp(0.0, 1.0),
                                        ((pos.y - page_r.min.y) / page_r.height()).clamp(0.0, 1.0),
                                    ]
                                };

                                if page_resp.hovered() {
                                    if space_pan {
                                        ctx.set_cursor_icon(egui::CursorIcon::Grab);
                                    } else {
                                        let over_text = page_resp
                                            .hover_pos()
                                            .and_then(|hp| {
                                                let n = norm_of_browse(hp);
                                                self.page_text_spans_cache.get(&(rev, idx)).map(|spans| {
                                                    spans.iter().any(|sp| {
                                                        n[0] >= sp.norm_rect[0] - 0.004
                                                            && n[0] <= sp.norm_rect[2] + 0.004
                                                            && n[1] >= sp.norm_rect[1] - 0.004
                                                            && n[1] <= sp.norm_rect[3] + 0.004
                                                    })
                                                })
                                            })
                                            .unwrap_or(false);
                                        if over_text {
                                            ctx.set_cursor_icon(egui::CursorIcon::Text);
                                        } else if spread_mode && idx != self.current_page {
                                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                        }
                                    }
                                }

                                if !space_pan {
                                    if page_resp.drag_started() {
                                        if let Some(p) = page_resp.interact_pointer_pos() {
                                            let n = norm_of_browse(p);
                                            self.text_sel_page = Some(idx);
                                            self.text_sel_drag_start = Some(n);
                                            self.text_sel_drag_cur = Some(n);
                                            self.text_sel_result = SelectedTextResult::default();
                                            self.current_page = idx;
                                            self.ws.selected_page = idx;
                                        }
                                    }
                                    if page_resp.dragged() && self.text_sel_page == Some(idx) {
                                        if let Some(p) = page_resp.interact_pointer_pos() {
                                            let cur = norm_of_browse(p);
                                            self.text_sel_drag_cur = Some(cur);
                                            if let Some(start) = self.text_sel_drag_start {
                                                if let Some(spans) =
                                                    self.page_text_spans_cache.get(&(rev, idx))
                                                {
                                                    self.text_sel_result = select_text_in_norm_rect(
                                                        spans,
                                                        [start[0], start[1], cur[0], cur[1]],
                                                    );
                                                }
                                            }
                                        }
                                    }
                                    if page_resp.drag_stopped() && self.text_sel_page == Some(idx) {
                                        if let (Some(start), Some(cur)) =
                                            (self.text_sel_drag_start, self.text_sel_drag_cur)
                                        {
                                            if let Some(spans) =
                                                self.page_text_spans_cache.get(&(rev, idx))
                                            {
                                                self.text_sel_result = select_text_in_norm_rect(
                                                    spans,
                                                    [start[0], start[1], cur[0], cur[1]],
                                                );
                                            }
                                        }
                                        self.text_sel_drag_start = None;
                                        self.text_sel_drag_cur = None;
                                        if self.text_sel_result.text.is_empty() {
                                            self.text_sel_page = None;
                                        }
                                    }
                                }

                                // Aktif metin seçimi vurguları + kayan Obsidian Bento Mini Eylem Kapsülü (v1.11.0)
                                if self.text_sel_page == Some(idx) {
                                    let clip_r = ui.clip_rect().intersect(page_r);
                                    if clip_r.is_positive() {
                                        let sp = ui.painter().with_clip_rect(clip_r);
                                        if !self.text_sel_result.highlight_rects.is_empty() {
                                            for hr in &self.text_sel_result.highlight_rects {
                                                let r = Rect::from_min_max(
                                                    Pos2::new(
                                                        page_r.min.x + hr[0] * page_r.width(),
                                                        page_r.min.y + hr[1] * page_r.height(),
                                                    ),
                                                    Pos2::new(
                                                        page_r.min.x + hr[2] * page_r.width(),
                                                        page_r.min.y + hr[3] * page_r.height(),
                                                    ),
                                                );
                                                sp.rect_filled(
                                                    r,
                                                    CornerRadius::same(2),
                                                    Color32::from_rgba_unmultiplied(139, 92, 246, 92),
                                                );
                                            }
                                        } else if let (Some(a), Some(b)) =
                                            (self.text_sel_drag_start, self.text_sel_drag_cur)
                                        {
                                            let r = Rect::from_min_max(
                                                Pos2::new(
                                                    page_r.min.x + a[0].min(b[0]) * page_r.width(),
                                                    page_r.min.y + a[1].min(b[1]) * page_r.height(),
                                                ),
                                                Pos2::new(
                                                    page_r.min.x + a[0].max(b[0]) * page_r.width(),
                                                    page_r.min.y + a[1].max(b[1]) * page_r.height(),
                                                ),
                                            );
                                            sp.rect_filled(
                                                r,
                                                CornerRadius::same(2),
                                                Color32::from_rgba_unmultiplied(139, 92, 246, 44),
                                            );
                                            sp.rect_stroke(
                                                r,
                                                CornerRadius::same(2),
                                                Stroke::new(1.0_f32, pal.accent),
                                                egui::StrokeKind::Inside,
                                            );
                                        }
                                    }

                                    // Sürükleme bittiğinde ve metin seçiliyse Mini Eylem Kapsülünü göster
                                    if self.text_sel_drag_start.is_none()
                                        && !self.text_sel_result.text.is_empty()
                                        && !self.text_sel_result.highlight_rects.is_empty()
                                    {
                                        let first_hr = self.text_sel_result.highlight_rects[0];
                                        let sel_r = Rect::from_min_max(
                                            Pos2::new(
                                                page_r.min.x + first_hr[0] * page_r.width(),
                                                page_r.min.y + first_hr[1] * page_r.height(),
                                            ),
                                            Pos2::new(
                                                page_r.min.x + first_hr[2] * page_r.width(),
                                                page_r.min.y + first_hr[3] * page_r.height(),
                                            ),
                                        );
                                        if let Some(pill_pos) = compute_text_pill_pos(
                                            viewport_clip,
                                            ctx.screen_rect(),
                                            sel_r,
                                            Vec2::new(290.0, 34.0),
                                        ) {
                                        let mut pill_copy = false;
                                        let mut pill_hl = false;
                                        let mut pill_redact = false;
                                        let mut pill_dismiss = false;

                                        egui::Area::new(Id::new(("ap_text_sel_pill", idx)))
                                            .order(egui::Order::Foreground)
                                            .fixed_pos(pill_pos)
                                            .show(ctx, |ui| {
                                                Frame::new()
                                                    .fill(pal.card_bg)
                                                    .stroke(Stroke::new(1.2_f32, pal.accent))
                                                    .corner_radius(CornerRadius::same(14))
                                                    .inner_margin(Margin::symmetric(8, 4))
                                                    .show(ui, |ui| {
                                                        ui.spacing_mut().item_spacing.x = 4.0;
                                                        ui.horizontal(|ui| {
                                                            if pill_toggle_btn(
                                                                ui,
                                                                pal,
                                                                "Kopyala",
                                                                true,
                                                                "Seçili metni panoya kopyala (Ctrl+C)",
                                                            )
                                                            .clicked()
                                                            {
                                                                pill_copy = true;
                                                            }
                                                            if pill_toggle_btn(
                                                                ui,
                                                                pal,
                                                                "Vurgula",
                                                                false,
                                                                "Seçili metni PDF üzerinde fosforlu vurgula",
                                                            )
                                                            .clicked()
                                                            {
                                                                pill_hl = true;
                                                            }
                                                            if pill_toggle_btn(
                                                                ui,
                                                                pal,
                                                                "Kalıcı Karart",
                                                                false,
                                                                "Seçili metni kalıcı karartma listesine ekle",
                                                            )
                                                            .clicked()
                                                            {
                                                                pill_redact = true;
                                                            }
                                                            let x_btn = ui.small_button("×");
                                                            if x_btn.hovered() {
                                                                ctx.set_cursor_icon(
                                                                    egui::CursorIcon::PointingHand,
                                                                );
                                                            }
                                                            if x_btn.clicked() {
                                                                pill_dismiss = true;
                                                            }
                                                        });
                                                    });
                                            });

                                        if pill_copy {
                                            ctx.copy_text(self.text_sel_result.text.clone());
                                            self.status_msg = Some((
                                                "Seçili metin panoya kopyalandı.".into(),
                                                false,
                                            ));
                                        } else if pill_hl {
                                            let rects =
                                                self.text_sel_result.highlight_rects.clone();
                                            let res = self.ws.add_highlights_batch(
                                                idx,
                                                &rects,
                                                self.highlight_color,
                                            );
                                            self.clear_text_selection();
                                            match res {
                                                Ok(()) => {
                                                    self.invalidate_textures();
                                                    self.status_msg = Some((
                                                        "Seçili metin vurgulandı.".into(),
                                                        false,
                                                    ));
                                                }
                                                Err(e) => {
                                                    self.status_msg = Some((e, true));
                                                }
                                            }
                                        } else if pill_redact {
                                            let rects =
                                                self.text_sel_result.highlight_rects.clone();
                                            for r in rects {
                                                self.redaction_state.rects.push(RedactionRect {
                                                    page_index: idx,
                                                    norm_rect: r,
                                                });
                                            }
                                            self.clear_text_selection();
                                            self.redaction_state.open = true;
                                            self.status_msg = Some((
                                                "Seçili metin kalıcı karartma listesine eklendi."
                                                    .into(),
                                                false,
                                            ));
                                        } else if pill_dismiss {
                                            self.clear_text_selection();
                                        }
                                        }
                                    }
                                }

                                if page_resp.clicked() || page_resp.secondary_clicked() {
                                    if page_resp.clicked() && self.text_sel_drag_start.is_none() {
                                        self.clear_text_selection();
                                    }
                                    self.current_page = idx;
                                    self.ws.selected_page = idx;
                                    self.page_jump_buf = (idx + 1).to_string();
                                    self.page_jump_synced_page = idx;
                                }
                                let mut ctx_act: Option<&'static str> = None;
                                page_resp.context_menu(|ui| {
                                    ui.label(
                                        egui::RichText::new(format!("Sayfa {}", idx + 1))
                                            .font(bold_font(11.0)),
                                    );
                                    ui.separator();
                                    if ui.button("Sayfaya Sığdır (Ctrl+0)").clicked() {
                                        self.zoom_fit = true;
                                        self.zoom_fit_width = false;
                                        self.clear_text_selection();
                                        ui.close_menu();
                                    }
                                    if ui.button("Genişliğe Sığdır (Ctrl+2)").clicked() {
                                        self.zoom_fit = false;
                                        self.zoom_fit_width = true;
                                        self.clear_text_selection();
                                        ui.close_menu();
                                    }
                                    ui.separator();
                                    if ui.button("↻ Sayfayı 90° Döndür").clicked() {
                                        ctx_act = Some("rot90");
                                        ui.close_menu();
                                    }
                                    if ui.button(format!("{}. sayfayı çoğalt", idx + 1)).clicked() {
                                        ctx_act = Some("dup");
                                        ui.close_menu();
                                    }
                                    if ui.button("Metin Kutusu Ekle").clicked() {
                                        self.current_page = idx;
                                        self.tool_mode = ToolMode::AddTextBox;
                                        ui.close_menu();
                                    }
                                    if ui.button("Not Ekle").clicked() {
                                        self.current_page = idx;
                                        self.tool_mode = ToolMode::AddNote;
                                        ui.close_menu();
                                    }
                                    if ui.button("Görseli Düzenle").clicked() {
                                        self.current_page = idx;
                                        ctx_act = Some("edit_image");
                                        ui.close_menu();
                                    }
                                    ui.separator();
                                    if ui.button("Sayfa Metnini Kopyala").clicked() {
                                        ctx_act = Some("copy_text");
                                        ui.close_menu();
                                    }
                                    if ui.button("Gömülü Görselleri Çıkar...").clicked() {
                                        ctx_act = Some("extract_images");
                                        ui.close_menu();
                                    }
                                    if ui.button("Belge Özellikleri (Ctrl+D)").clicked() {
                                        ctx_act = Some("props");
                                        ui.close_menu();
                                    }
                                });
                                match ctx_act {
                                    Some("rot90") => {
                                        self.ws.selected_page = idx;
                                        match self.ws.rotate_pages(&[idx], 90) {
                                            Ok(()) => {
                                                self.clear_pending_redaction_state();
                                                self.invalidate_textures();
                                                self.lock_page_view(idx);
                                                self.status_msg = Some((
                                                    format!("Sayfa {} 90° döndürüldü.", idx + 1),
                                                    false,
                                                ));
                                            }
                                            Err(e) => self.status_msg = Some((e, true)),
                                        }
                                    }
                                    Some("dup") => {
                                        self.ws.selected_page = idx;
                                        match self.ws.duplicate_page(idx) {
                                            Ok(new_idx) => {
                                                self.clear_pending_redaction_state();
                                                self.invalidate_textures();
                                                self.lock_page_view(new_idx);
                                                self.status_msg = Some((
                                                    format!("{}. sayfa çoğaltıldı.", idx + 1),
                                                    false,
                                                ));
                                            }
                                            Err(e) => self.status_msg = Some((e, true)),
                                        }
                                    }
                                    Some("edit_image") => {
                                        self.tool_mode = ToolMode::EditImage;
                                        self.selected_image = None;
                                        self.request_inspect_page_images(idx);
                                    }
                                    Some("copy_text") => {
                                        self.request_extract_page_text_async(idx);
                                    }
                                    Some("extract_images") => {
                                        if let Some(folder) = rfd::FileDialog::new()
                                            .set_title("Gömülü Görsellerin Çıkarılacağı Klasörü Seçin")
                                            .pick_folder()
                                        {
                                            self.request_extract_embedded_images_async(folder);
                                        }
                                    }
                                    Some("props") => {
                                        self.request_read_metadata_async();
                                    }
                                    _ => {}
                                }
                            }

                            for (ni, note) in notes.iter().enumerate() {
                                let nx = page_r.min.x + note.norm_pos[0] * page_r.width();
                                let ny = page_r.min.y + note.norm_pos[1] * page_r.height();
                                let nr = Rect::from_min_size(Pos2::new(nx, ny), Vec2::splat(20.0));
                                let nresp = ui.interact(
                                    nr,
                                    Id::new(("ap_note_pin", idx, ni)),
                                    Sense::click(),
                                );
                                if nresp.hovered() {
                                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                if nresp.on_hover_text(&note.content).clicked() {
                                    self.viewing_note = Some(note.content.clone());
                                }
                            }

                            let norm_of = |pos: Pos2| -> [f32; 2] {
                                [
                                    ((pos.x - page_r.min.x) / page_r.width()).clamp(0.0, 1.0),
                                    ((pos.y - page_r.min.y) / page_r.height()).clamp(0.0, 1.0),
                                ]
                            };

                            let page_resp_opt = Some(page_resp);
                            if let Some(page_resp) = page_resp_opt {
                                match self.tool_mode {
                                    ToolMode::Browse => {}
                                    ToolMode::FreehandDraw => {
                                        if page_resp.hovered() {
                                            ctx.set_cursor_icon(egui::CursorIcon::Crosshair);
                                        }
                                        if page_resp.drag_started() {
                                            if let Some(p) = page_resp.interact_pointer_pos() {
                                                self.live_pen_page = Some(idx);
                                                self.current_page = idx;
                                                self.live_pen_points.clear();
                                                self.live_pen_points.push(norm_of(p));
                                            }
                                        }
                                        if page_resp.dragged() && self.live_pen_page == Some(idx) {
                                            if let Some(p) = page_resp.interact_pointer_pos() {
                                                let n = norm_of(p);
                                                let push = self
                                                    .live_pen_points
                                                    .last()
                                                    .map(|last| {
                                                        (last[0] - n[0]).hypot(last[1] - n[1])
                                                            > 0.0025
                                                    })
                                                    .unwrap_or(true);
                                                if push {
                                                    self.live_pen_points.push(n);
                                                }
                                            }
                                        }
                                        if self.live_pen_page == Some(idx)
                                            && self.live_pen_points.len() >= 2
                                        {
                                            let col = Color32::from_rgb(
                                                (self.draw_color[0] * 255.0) as u8,
                                                (self.draw_color[1] * 255.0) as u8,
                                                (self.draw_color[2] * 255.0) as u8,
                                            );
                                            let st = Stroke::new(
                                                (self.draw_width * target_scale).max(1.5),
                                                col,
                                            );
                                            let pts: Vec<Pos2> = self
                                                .live_pen_points
                                                .iter()
                                                .map(|p| {
                                                    Pos2::new(
                                                        page_r.min.x + p[0] * page_r.width(),
                                                        page_r.min.y + p[1] * page_r.height(),
                                                    )
                                                })
                                                .collect();
                                            for w in pts.windows(2) {
                                                ui.painter().line_segment([w[0], w[1]], st);
                                            }
                                        }
                                        if page_resp.drag_stopped()
                                            && self.live_pen_page == Some(idx)
                                        {
                                            self.live_pen_page = None;
                                            let pts = std::mem::take(&mut self.live_pen_points);
                                            if pts.len() >= 2 {
                                                match self.ws.add_freehand_stroke(
                                                    idx,
                                                    &pts,
                                                    self.draw_color,
                                                    self.draw_width,
                                                ) {
                                                    Ok(()) => {
                                                        self.invalidate_textures();
                                                        self.status_msg =
                                                            Some(("Çizim eklendi.".into(), false));
                                                    }
                                                    Err(e) => self.status_msg = Some((e, true)),
                                                }
                                            }
                                        }
                                    }
                                    ToolMode::DrawShape => {
                                        if page_resp.hovered() {
                                            ctx.set_cursor_icon(egui::CursorIcon::Crosshair);
                                        }
                                        if page_resp.drag_started() {
                                            if let Some(p) = page_resp.interact_pointer_pos() {
                                                let n = norm_of(p);
                                                self.drag_page_idx = Some(idx);
                                                self.current_page = idx;
                                                self.drag_start_norm = Some(n);
                                                self.drag_cur_norm = Some(n);
                                            }
                                        }
                                        if page_resp.dragged() && self.drag_page_idx == Some(idx) {
                                            if let Some(p) = page_resp.interact_pointer_pos() {
                                                self.drag_cur_norm = Some(norm_of(p));
                                            }
                                        }
                                        if self.drag_page_idx == Some(idx) {
                                            if let (Some(a), Some(b)) =
                                                (self.drag_start_norm, self.drag_cur_norm)
                                            {
                                                let col = Color32::from_rgb(
                                                    (self.draw_color[0] * 255.0) as u8,
                                                    (self.draw_color[1] * 255.0) as u8,
                                                    (self.draw_color[2] * 255.0) as u8,
                                                );
                                                let st = Stroke::new(
                                                    (self.draw_width * target_scale).max(1.5),
                                                    col,
                                                );
                                                let p0 = Pos2::new(
                                                    page_r.min.x + a[0] * page_r.width(),
                                                    page_r.min.y + a[1] * page_r.height(),
                                                );
                                                let p1 = Pos2::new(
                                                    page_r.min.x + b[0] * page_r.width(),
                                                    page_r.min.y + b[1] * page_r.height(),
                                                );
                                                match self.draw_shape_kind {
                                                    ShapeKind::Rect => {
                                                        ui.painter().rect_stroke(
                                                            Rect::from_two_pos(p0, p1),
                                                            0.0,
                                                            st,
                                                            egui::StrokeKind::Inside,
                                                        );
                                                    }
                                                    ShapeKind::Ellipse => {
                                                        let r = Rect::from_two_pos(p0, p1);
                                                        let c = r.center();
                                                        let rx = (r.width() * 0.5).max(1.0);
                                                        let ry = (r.height() * 0.5).max(1.0);
                                                        let pts: Vec<Pos2> = (0..32)
                                                            .map(|k| {
                                                                let a = (k as f32 / 32.0)
                                                                    * std::f32::consts::TAU;
                                                                Pos2::new(
                                                                    c.x + a.cos() * rx,
                                                                    c.y + a.sin() * ry,
                                                                )
                                                            })
                                                            .collect();
                                                        ui.painter()
                                                            .add(egui::Shape::closed_line(pts, st));
                                                    }
                                                    ShapeKind::Line | ShapeKind::Arrow => {
                                                        ui.painter().line_segment([p0, p1], st);
                                                    }
                                                }
                                            }
                                        }
                                        if page_resp.drag_stopped()
                                            && self.drag_page_idx == Some(idx)
                                        {
                                            self.drag_page_idx = None;
                                            if let (Some(a), Some(b)) = (
                                                self.drag_start_norm.take(),
                                                self.drag_cur_norm.take(),
                                            ) {
                                                match self.ws.add_vector_shape(
                                                    idx,
                                                    self.draw_shape_kind,
                                                    [a[0], a[1], b[0], b[1]],
                                                    self.draw_color,
                                                    self.draw_width,
                                                ) {
                                                    Ok(()) => {
                                                        self.invalidate_textures();
                                                        self.status_msg = Some((
                                                            format!(
                                                                "{} eklendi.",
                                                                self.draw_shape_kind.label_tr()
                                                            ),
                                                            false,
                                                        ));
                                                    }
                                                    Err(e) => self.status_msg = Some((e, true)),
                                                }
                                            }
                                        }
                                    }
                                    ToolMode::EditImage => {
                                    // Görünür tüm sayfaların (çift sayfa dahil) gömülü görsellerini arka planda algıla
                                    self.request_inspect_page_images(idx);
                                    self.ensure_selected_image_preview_tex(ctx);

                                    let detected = self
                                        .page_images_cache
                                        .get(&(self.ws.revision, idx))
                                        .cloned()
                                        .unwrap_or_default();
                                    let selected_idx_on_page = self
                                        .selected_image
                                        .as_ref()
                                        .filter(|s| s.page_idx == idx)
                                        .map(|s| s.info.index);

                                    // 1. Sayfadaki tüm algılanmış görselleri tıklanabilir çerçeveyle göster
                                    let mut clicked_image: Option<PageImageInfo> = None;
                                    for info in &detected {
                                        if selected_idx_on_page == Some(info.index) {
                                            continue;
                                        }
                                        let r = info.norm_rect;
                                        let ir = Rect::from_min_max(
                                            Pos2::new(
                                                page_r.min.x + r[0] * page_r.width(),
                                                page_r.min.y + r[1] * page_r.height(),
                                            ),
                                            Pos2::new(
                                                page_r.min.x + r[2] * page_r.width(),
                                                page_r.min.y + r[3] * page_r.height(),
                                            ),
                                        );
                                        let iresp = ui.interact(
                                            ir,
                                            Id::new(("ap_det_img", self.ws.revision, idx, info.index)),
                                            Sense::click(),
                                        );
                                        let hovered = iresp.hovered();
                                        if hovered {
                                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                        }
                                        let fill = if hovered {
                                            Color32::from_rgba_unmultiplied(14, 165, 233, 46)
                                        } else {
                                            Color32::from_rgba_unmultiplied(14, 165, 233, 14)
                                        };
                                        let stroke_col = if hovered {
                                            Color32::from_rgb(56, 189, 248)
                                        } else {
                                            Color32::from_rgba_unmultiplied(14, 165, 233, 155)
                                        };
                                        ui.painter().rect_filled(ir, 0.0, fill);
                                        ui.painter().rect_stroke(
                                            ir,
                                            0.0,
                                            Stroke::new(if hovered { 2.0_f32 } else { 1.2_f32 }, stroke_col),
                                            egui::StrokeKind::Inside,
                                        );
                                        if ir.width() >= 48.0 && ir.height() >= 28.0 {
                                            let avail_badge_w = (ir.width() - 8.0).max(24.0);
                                            let compact_text = format!("#{}", info.index + 1);
                                            let full_text = format!(
                                                "Görsel {} • {}×{}",
                                                info.index + 1,
                                                info.pixel_size.0,
                                                info.pixel_size.1
                                            );
                                            let badge_text = if avail_badge_w < 86.0 {
                                                compact_text.clone()
                                            } else {
                                                full_text
                                            };
                                            let desired_w = (badge_text.chars().count() as f32 * 6.2
                                                + 12.0)
                                                .max(26.0);
                                            let badge_r = Rect::from_min_size(
                                                Pos2::new(ir.min.x + 4.0, ir.min.y + 4.0),
                                                Vec2::new(desired_w.min(avail_badge_w), 18.0),
                                            );
                                            let display_text = if badge_r.width() < 86.0 {
                                                compact_text
                                            } else {
                                                badge_text
                                            };
                                            ui.painter().rect_filled(
                                                badge_r,
                                                CornerRadius::same(4),
                                                Color32::from_rgba_unmultiplied(15, 23, 42, 205),
                                            );
                                            let badge_clip = badge_r.intersect(ui.clip_rect());
                                            if badge_clip.is_positive() {
                                                ui.painter().with_clip_rect(badge_clip).text(
                                                    badge_r.center(),
                                                    Align2::CENTER_CENTER,
                                                    display_text,
                                                    bold_font(9.5),
                                                    Color32::WHITE,
                                                );
                                            }
                                        }
                                        if iresp
                                            .on_hover_text(format!(
                                                "Görsel #{} ({}×{} px, {}) — düzenlemek için tıklayın",
                                                info.index + 1,
                                                info.pixel_size.0,
                                                info.pixel_size.1,
                                                info.color_space
                                            ))
                                            .clicked()
                                        {
                                            clicked_image = Some(info.clone());
                                        }
                                    }
                                    if let Some(info) = clicked_image {
                                        self.select_page_image(idx, info);
                                    }

                                    // 2. Seçili görsel varsa: canlı önizleme + 4 köşe boyutlandırma + sürükleyip taşıma!
                                    let is_selected_here = self
                                        .selected_image
                                        .as_ref()
                                        .map(|s| s.page_idx == idx)
                                        .unwrap_or(false);
                                    if is_selected_here {
                                        let (orig_r, mut cur_r, lock_asp, asp_ratio, has_chg, tex_id_opt) = {
                                            let s = self.selected_image.as_ref().unwrap();
                                            (
                                                s.info.norm_rect,
                                                sanitize_norm_rect(s.edit_rect),
                                                s.lock_aspect,
                                                s.aspect_ratio,
                                                s.has_changes(),
                                                s.preview_tex.as_ref().map(|t| t.id()),
                                            )
                                        };
                                        if has_chg {
                                            let orig_px = Rect::from_min_max(
                                                Pos2::new(
                                                    page_r.min.x + orig_r[0] * page_r.width(),
                                                    page_r.min.y + orig_r[1] * page_r.height(),
                                                ),
                                                Pos2::new(
                                                    page_r.min.x + orig_r[2] * page_r.width(),
                                                    page_r.min.y + orig_r[3] * page_r.height(),
                                                ),
                                            );
                                            ui.painter().rect_filled(
                                                orig_px,
                                                0.0,
                                                Color32::from_rgba_unmultiplied(15, 23, 42, 40),
                                            );
                                            ui.painter().rect_stroke(
                                                orig_px,
                                                0.0,
                                                Stroke::new(
                                                    1.0_f32,
                                                    Color32::from_rgba_unmultiplied(148, 163, 184, 180),
                                                ),
                                                egui::StrokeKind::Inside,
                                            );
                                        }
                                        interact_editable_image_box(
                                            ui,
                                            ctx,
                                            pal,
                                            page_r,
                                            &mut cur_r,
                                            lock_asp,
                                            asp_ratio,
                                            if has_chg { tex_id_opt } else { None },
                                            Id::new(("ap_sel_box", idx)),
                                        );
                                        if let Some(ref mut s) = self.selected_image {
                                            s.edit_rect = cur_r;
                                        }
                                    } else {
                                        // 3. Hiç görsel seçilmemişken boş alana tıklama/sürükleme ile sayfa odakla veya manuel alan seç
                                        if page_resp.clicked() {
                                            self.current_page = idx;
                                            self.ws.selected_page = idx;
                                        }
                                        if page_resp.drag_started() {
                                            if let Some(p) = page_resp.interact_pointer_pos() {
                                                let n = norm_of(p);
                                                self.drag_page_idx = Some(idx);
                                                self.current_page = idx;
                                                self.ws.selected_page = idx;
                                                self.drag_start_norm = Some(n);
                                                self.drag_cur_norm = Some(n);
                                            }
                                        }
                                        if page_resp.dragged() && self.drag_page_idx == Some(idx) {
                                            if let Some(p) = page_resp.interact_pointer_pos() {
                                                self.drag_cur_norm = Some(norm_of(p));
                                            }
                                        }
                                        if self.drag_page_idx == Some(idx) {
                                            if let (Some(a), Some(b)) =
                                                (self.drag_start_norm, self.drag_cur_norm)
                                            {
                                                let p0 = Pos2::new(
                                                    page_r.min.x + a[0].min(b[0]) * page_r.width(),
                                                    page_r.min.y + a[1].min(b[1]) * page_r.height(),
                                                );
                                                let p1 = Pos2::new(
                                                    page_r.min.x + a[0].max(b[0]) * page_r.width(),
                                                    page_r.min.y + a[1].max(b[1]) * page_r.height(),
                                                );
                                                let sel_r = Rect::from_min_max(p0, p1);
                                                ui.painter().rect_filled(
                                                    sel_r,
                                                    0.0,
                                                    Color32::from_rgba_unmultiplied(14, 165, 233, 55),
                                                );
                                                ui.painter().rect_stroke(
                                                    sel_r,
                                                    0.0,
                                                    Stroke::new(1.5_f32, Color32::from_rgb(14, 165, 233)),
                                                    egui::StrokeKind::Inside,
                                                );
                                            }
                                        }
                                        if page_resp.drag_stopped() && self.drag_page_idx == Some(idx) {
                                            self.drag_page_idx = None;
                                            if let (Some(a), Some(b)) =
                                                (self.drag_start_norm.take(), self.drag_cur_norm.take())
                                            {
                                                if (a[0] - b[0]).abs() > 0.02
                                                    && (a[1] - b[1]).abs() > 0.02
                                                {
                                                    self.command_modal = Some(CommandModal::EditImage {
                                                        page_idx: idx,
                                                        norm_rect: [a[0], a[1], b[0], b[1]],
                                                    });
                                                }
                                            }
                                        }
                                    }
                                }
                                ToolMode::Crop
                                | ToolMode::Highlight
                                | ToolMode::Redact
                                | ToolMode::EditText => {
                                    if page_resp.hovered() {
                                        ctx.set_cursor_icon(egui::CursorIcon::Crosshair);
                                    }
                                    if page_resp.drag_started() {
                                        if let Some(p) = page_resp.interact_pointer_pos() {
                                            let n = norm_of(p);
                                            self.drag_page_idx = Some(idx);
                                            self.current_page = idx;
                                            self.drag_start_norm = Some(n);
                                            self.drag_cur_norm = Some(n);
                                        }
                                    }
                                    if page_resp.dragged() && self.drag_page_idx == Some(idx) {
                                        if let Some(p) = page_resp.interact_pointer_pos() {
                                            self.drag_cur_norm = Some(norm_of(p));
                                        }
                                    }
                                    if self.drag_page_idx == Some(idx) {
                                        if let (Some(a), Some(b)) =
                                            (self.drag_start_norm, self.drag_cur_norm)
                                        {
                                            let p0 = Pos2::new(
                                                page_r.min.x + a[0].min(b[0]) * page_r.width(),
                                                page_r.min.y + a[1].min(b[1]) * page_r.height(),
                                            );
                                            let p1 = Pos2::new(
                                                page_r.min.x + a[0].max(b[0]) * page_r.width(),
                                                page_r.min.y + a[1].max(b[1]) * page_r.height(),
                                            );
                                            let sel_r = Rect::from_min_max(p0, p1);
                                            let (fill, stroke) = match self.tool_mode {
                                                ToolMode::Highlight => (
                                                    Color32::from_rgba_unmultiplied(
                                                        255, 235, 64, 95,
                                                    ),
                                                    Color32::from_rgb(202, 138, 4),
                                                ),
                                                ToolMode::Redact => (
                                                    Color32::from_rgba_unmultiplied(
                                                        15, 23, 42, 195,
                                                    ),
                                                    Color32::from_rgb(239, 68, 68),
                                                ),
                                                ToolMode::EditImage => (
                                                    Color32::from_rgba_unmultiplied(
                                                        14, 165, 233, 55,
                                                    ),
                                                    Color32::from_rgb(14, 165, 233),
                                                ),
                                                _ => (
                                                    Color32::from_rgba_unmultiplied(
                                                        109, 40, 217, 45,
                                                    ),
                                                    pal.accent_bright,
                                                ),
                                            };
                                            ui.painter().rect_filled(sel_r, 0.0, fill);
                                            ui.painter().rect_stroke(
                                                sel_r,
                                                0.0,
                                                Stroke::new(1.5_f32, stroke),
                                                egui::StrokeKind::Inside,
                                            );
                                        }
                                    }
                                    if page_resp.drag_stopped() && self.drag_page_idx == Some(idx) {
                                        self.drag_page_idx = None;
                                        if let (Some(a), Some(b)) =
                                            (self.drag_start_norm.take(), self.drag_cur_norm.take())
                                        {
                                            let rect = [a[0], a[1], b[0], b[1]];
                                            match self.tool_mode {
                                                ToolMode::Crop => {
                                                    self.ws.selected_page = idx;
                                                    match self.ws.crop_page(idx, rect) {
                                                        Ok(()) => {
                                                            self.clear_pending_redaction_state();
                                                            self.invalidate_textures();
                                                            self.lock_page_view(idx);
                                                            self.tool_mode = ToolMode::Browse;
                                                            self.status_msg = Some((
                                                                "Sayfa kırpıldı.".into(),
                                                                false,
                                                            ));
                                                        }
                                                        Err(e) => {
                                                            self.status_msg = Some((e, true))
                                                        }
                                                    }
                                                }
                                                ToolMode::Highlight => {
                                                    match self.ws.add_highlight(
                                                        idx,
                                                        rect,
                                                        self.highlight_color,
                                                    ) {
                                                        Ok(()) => {
                                                            self.invalidate_textures();
                                                            self.status_msg = Some((
                                                                "Alan vurgulandı.".into(),
                                                                false,
                                                            ));
                                                        }
                                                        Err(e) => {
                                                            self.status_msg = Some((e, true))
                                                        }
                                                    }
                                                }
                                                ToolMode::Redact => {
                                                    let nr = [
                                                        rect[0].min(rect[2]),
                                                        rect[1].min(rect[3]),
                                                        rect[0].max(rect[2]),
                                                        rect[1].max(rect[3]),
                                                    ];
                                                    if (nr[2] - nr[0]) >= 0.005
                                                        && (nr[3] - nr[1]) >= 0.005
                                                    {
                                                        self.redaction_state.rects.push(
                                                            RedactionRect {
                                                                page_index: idx,
                                                                norm_rect: nr,
                                                            },
                                                        );
                                                        self.status_msg = Some((
                                                            format!(
                                                                "Karartma kutusu eklendi (toplam {} alan). Uygulamak için Karartma Panelini açın.",
                                                                self.redaction_state.rects.len()
                                                            ),
                                                            false,
                                                        ));
                                                    }
                                                }
                                                ToolMode::EditText => {
                                                    self.command_modal =
                                                        Some(CommandModal::TextBox {
                                                            page_idx: idx,
                                                            norm_rect: rect,
                                                            text: String::new(),
                                                            font_size: 12.0,
                                                            font: PdfFontChoice::Helvetica,
                                                            fill_white: true,
                                                        });
                                                }
                                                ToolMode::EditImage => {
                                                    self.command_modal =
                                                        Some(CommandModal::EditImage {
                                                            page_idx: idx,
                                                            norm_rect: rect,
                                                        });
                                                }
                                                _ => {}
                                            }
                                        }
                                    }
                                }
                                ToolMode::AddTextBox | ToolMode::AddNote => {
                                    if page_resp.hovered() {
                                        ctx.set_cursor_icon(egui::CursorIcon::Crosshair);
                                    }
                                    if page_resp.clicked() {
                                        if let Some(p) = page_resp.interact_pointer_pos() {
                                            let pt = norm_of(p);
                                            self.current_page = idx;
                                            if self.tool_mode == ToolMode::AddTextBox {
                                                self.command_modal = Some(CommandModal::TextBox {
                                                    page_idx: idx,
                                                    norm_rect: [
                                                        pt[0],
                                                        pt[1],
                                                        (pt[0] + 0.35).min(0.98),
                                                        (pt[1] + 0.08).min(0.98),
                                                    ],
                                                    text: String::new(),
                                                    font_size: 13.0,
                                                    font: PdfFontChoice::Helvetica,
                                                    fill_white: false,
                                                });
                                            } else {
                                                self.command_modal =
                                                    Some(CommandModal::StickyNote {
                                                        page_idx: idx,
                                                        norm_pt: pt,
                                                        content: String::new(),
                                                    });
                                            }
                                        }
                                    }
                                }
                                ToolMode::PlaceImage if idx == self.current_page => {
                                    let mut pr = sanitize_norm_rect(self.pending_image_rect);
                                    let tex_id = self.pending_image_tex.as_ref().map(|t| t.id());
                                    interact_editable_image_box(
                                        ui,
                                        ctx,
                                        pal,
                                        page_r,
                                        &mut pr,
                                        self.pending_image_lock_aspect,
                                        self.pending_image_aspect,
                                        tex_id,
                                        Id::new(("ap_place_box", idx)),
                                    );
                                    self.pending_image_rect = pr;
                                }
                                ToolMode::PlaceImage => {
                                    if page_resp.hovered() {
                                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }
                                    if page_resp.clicked() {
                                        self.current_page = idx;
                                        self.ws.selected_page = idx;
                                        if let Some(p) = page_resp.interact_pointer_pos() {
                                            let pt = norm_of(p);
                                            let pr = sanitize_norm_rect(self.pending_image_rect);
                                            let w = (pr[2] - pr[0]).clamp(0.05, 0.96);
                                            let h = (pr[3] - pr[1]).clamp(0.05, 0.96);
                                            let x0 =
                                                (pt[0] - w * 0.5).clamp(0.02, (0.98 - w).max(0.02));
                                            let y0 =
                                                (pt[1] - h * 0.5).clamp(0.02, (0.98 - h).max(0.02));
                                            self.pending_image_rect =
                                                [x0, y0, (x0 + w).min(0.98), (y0 + h).min(0.98)];
                                        }
                                    }
                                }
                            }
                        }
                    }
                    }

                    if row_best_ov > 0.0 {
                        let better = match best_visible_row {
                            None => true,
                            Some((_, best_ratio, best_ov)) => {
                                row_best_ratio > best_ratio + 0.01
                                    || ((row_best_ratio - best_ratio).abs() <= 0.01
                                        && row_best_ov > best_ov)
                            }
                        };
                        if better {
                            best_visible_row = Some((row.clone(), row_best_ratio, row_best_ov));
                        }
                    }

                    ui.add_space(16.0);
                }
            });

        let scroll_y = scroll_out.state.offset.y;
        let offset_moved = (scroll_y - self.last_canvas_scroll_y).abs() > 1.5;
        let user_scroll_input = ctx.input(|i| {
            i.raw_scroll_delta.y.abs() > 0.1
                || i.smooth_scroll_delta.y.abs() > 0.1
                || i.pointer.any_down()
        });
        if user_scroll_input && scroll_target.is_none() && self.scroll_settle_frames == 0 {
            self.user_scroll_grace_frames = 6;
        }
        self.last_canvas_scroll_y = scroll_y;

        if scroll_target.is_some() {
            // Programatik atlama karesi: kaydırma ofsetinin oturmasını bekle
        } else if self.scroll_settle_frames > 0 {
            self.scroll_settle_frames -= 1;
        } else if offset_moved && (user_scroll_input || self.user_scroll_grace_frames > 0) {
            if let Some((vis_row, _, _)) = best_visible_row {
                // Çift sayfa görünümünde kullanıcı sağ sayfayı seçtiyse görünür çift değişmediği sürece sol sayfaya geri zorlama!
                if !vis_row.contains(&self.current_page) {
                    if let Some(&first_in_row) = vis_row.first() {
                        self.current_page = first_in_row;
                        self.ws.selected_page = first_in_row;
                    }
                }
            }
        }
        if !user_scroll_input && self.user_scroll_grace_frames > 0 {
            self.user_scroll_grace_frames -= 1;
        }
    }
}

pub fn sanitize_norm_rect(r: [f32; 4]) -> [f32; 4] {
    let x0 = r[0].min(r[2]).clamp(0.0, 0.96);
    let y0 = r[1].min(r[3]).clamp(0.0, 0.97);
    let x1 = r[0].max(r[2]).clamp((x0 + 0.04).min(1.0), 1.0);
    let y1 = r[1].max(r[3]).clamp((y0 + 0.03).min(1.0), 1.0);
    [x0, y0, x1, y1]
}

/// 4 köşeli boyutlandırma (`NW/NE/SW/SE`) + oran kilidi + sürükleyip taşıma kutusu (`Görseli düzenle` ve `Görsel ekle` ortak bileşeni).
#[allow(clippy::too_many_arguments)]
fn interact_editable_image_box(
    ui: &mut Ui,
    ctx: &egui::Context,
    pal: &PressPalette,
    page_r: Rect,
    rect: &mut [f32; 4],
    lock_aspect: bool,
    aspect_ratio: f32,
    preview_tex: Option<egui::TextureId>,
    id_salt: Id,
) {
    let pr = sanitize_norm_rect(*rect);
    *rect = pr;
    let box_r = Rect::from_min_max(
        Pos2::new(
            page_r.min.x + pr[0] * page_r.width(),
            page_r.min.y + pr[1] * page_r.height(),
        ),
        Pos2::new(
            page_r.min.x + pr[2] * page_r.width(),
            page_r.min.y + pr[3] * page_r.height(),
        ),
    );
    if let Some(tid) = preview_tex {
        ui.painter().image(
            tid,
            box_r,
            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
            Color32::WHITE,
        );
    } else {
        ui.painter().rect_filled(
            box_r,
            0.0,
            Color32::from_rgba_unmultiplied(109, 40, 217, 24),
        );
    }
    ui.painter().rect_stroke(
        box_r,
        0.0,
        Stroke::new(2.0_f32, pal.accent_bright),
        egui::StrokeKind::Inside,
    );

    let norm_of = |pos: Pos2| -> [f32; 2] {
        [
            ((pos.x - page_r.min.x) / page_r.width()).clamp(0.0, 1.0),
            ((pos.y - page_r.min.y) / page_r.height()).clamp(0.0, 1.0),
        ]
    };

    let page_aspect = (page_r.width() / page_r.height().max(1.0)).max(0.1);
    let norm_aspect = (aspect_ratio / page_aspect).clamp(0.08, 12.0);

    let corners = [
        ("nw", box_r.min, egui::CursorIcon::ResizeNwSe),
        ("ne", Pos2::new(box_r.max.x, box_r.min.y), egui::CursorIcon::ResizeNeSw),
        ("sw", Pos2::new(box_r.min.x, box_r.max.y), egui::CursorIcon::ResizeNeSw),
        ("se", box_r.max, egui::CursorIcon::ResizeNwSe),
    ];

    let mut corner_dragged = false;
    for (tag, pos, cursor) in corners {
        let hr = Rect::from_center_size(pos, Vec2::splat(13.0));
        ui.painter()
            .rect_filled(hr, CornerRadius::same(3), pal.accent_bright);
        ui.painter().rect_stroke(
            hr,
            CornerRadius::same(3),
            Stroke::new(1.3_f32, Color32::WHITE),
            egui::StrokeKind::Inside,
        );
        let resp = ui.interact(hr, id_salt.with(tag), Sense::drag());
        if resp.hovered() || resp.dragged() {
            ctx.set_cursor_icon(cursor);
        }
        if resp.dragged() {
            corner_dragged = true;
            if let Some(p) = resp.interact_pointer_pos() {
                let n = norm_of(p);
                match tag {
                    "se" => {
                        let nw = (n[0] - pr[0]).clamp(0.04, 1.0 - pr[0]);
                        let nh = if lock_aspect {
                            (nw / norm_aspect).clamp(0.03, 1.0 - pr[1])
                        } else {
                            (n[1] - pr[1]).clamp(0.03, 1.0 - pr[1])
                        };
                        let final_nw = if lock_aspect { (nh * norm_aspect).min(1.0 - pr[0]) } else { nw };
                        *rect = [pr[0], pr[1], pr[0] + final_nw, pr[1] + nh];
                    }
                    "nw" => {
                        let nw = (pr[2] - n[0]).clamp(0.04, pr[2]);
                        let nh = if lock_aspect {
                            (nw / norm_aspect).clamp(0.03, pr[3])
                        } else {
                            (pr[3] - n[1]).clamp(0.03, pr[3])
                        };
                        let final_nw = if lock_aspect { (nh * norm_aspect).min(pr[2]) } else { nw };
                        *rect = [pr[2] - final_nw, pr[3] - nh, pr[2], pr[3]];
                    }
                    "ne" => {
                        let nw = (n[0] - pr[0]).clamp(0.04, 1.0 - pr[0]);
                        let nh = if lock_aspect {
                            (nw / norm_aspect).clamp(0.03, pr[3])
                        } else {
                            (pr[3] - n[1]).clamp(0.03, pr[3])
                        };
                        let final_nw = if lock_aspect { (nh * norm_aspect).min(1.0 - pr[0]) } else { nw };
                        *rect = [pr[0], pr[3] - nh, pr[0] + final_nw, pr[3]];
                    }
                    "sw" => {
                        let nw = (pr[2] - n[0]).clamp(0.04, pr[2]);
                        let nh = if lock_aspect {
                            (nw / norm_aspect).clamp(0.03, 1.0 - pr[1])
                        } else {
                            (n[1] - pr[1]).clamp(0.03, 1.0 - pr[1])
                        };
                        let final_nw = if lock_aspect { (nh * norm_aspect).min(pr[2]) } else { nw };
                        *rect = [pr[2] - final_nw, pr[1], pr[2], pr[1] + nh];
                    }
                    _ => {}
                }
            }
        }
    }

    if !corner_dragged {
        let m_resp = ui.interact(box_r, id_salt.with("move"), Sense::drag());
        if m_resp.hovered() || m_resp.dragged() {
            ctx.set_cursor_icon(egui::CursorIcon::Grab);
        }
        if m_resp.dragged() {
            let d = m_resp.drag_delta();
            let dx = d.x / page_r.width();
            let dy = d.y / page_r.height();
            let w = (pr[2] - pr[0]).clamp(0.04, 1.0);
            let h = (pr[3] - pr[1]).clamp(0.03, 1.0);
            let nx0 = (pr[0] + dx).clamp(0.0, (1.0 - w).max(0.0));
            let ny0 = (pr[1] + dy).clamp(0.0, (1.0 - h).max(0.0));
            *rect = [nx0, ny0, (nx0 + w).min(1.0), (ny0 + h).min(1.0)];
        }
    }
}

impl eframe::App for AnvilPressApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.render_frame(ctx);
    }
}

fn paint_toolbar_vdiv(ui: &mut Ui, color: Color32) {
    ui.add_space(2.0);
    let (sep, _) = ui.allocate_exact_size(Vec2::new(1.0, 16.0), Sense::hover());
    ui.painter().rect_filled(sep, 0.0, color);
    ui.add_space(2.0);
}

fn pill_toggle_btn(
    ui: &mut Ui,
    pal: &PressPalette,
    label: &str,
    active: bool,
    tooltip: &str,
) -> egui::Response {
    pill_toggle_btn_sized(ui, pal, label, active, tooltip, None)
}

fn pill_toggle_btn_sized(
    ui: &mut Ui,
    pal: &PressPalette,
    label: &str,
    active: bool,
    tooltip: &str,
    fixed_width: Option<f32>,
) -> egui::Response {
    let fg = if active { pal.accent_bright } else { pal.text_muted };
    let font = if active {
        bold_font(10.8)
    } else {
        regular_font(10.8)
    };
    let w = match fixed_width {
        Some(fw) => fw.max(36.0),
        None => {
            let g = ui
                .painter()
                .layout_no_wrap(label.to_string(), font.clone(), fg);
            (g.size().x + 16.0).max(36.0)
        }
    };
    let sz = Vec2::new(w, 22.0);
    let (rect, resp) = ui.allocate_exact_size(sz, Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if active {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(6), pal.active_pill_fill());
        ui.painter().rect_stroke(
            rect,
            CornerRadius::same(6),
            Stroke::new(1.0_f32, pal.active_pill_stroke()),
            egui::StrokeKind::Inside,
        );
    } else if resp.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(6), pal.btn_hover_bg);
    }
    let text_col = if active {
        pal.accent_bright
    } else if resp.hovered() {
        pal.text_primary
    } else {
        pal.text_muted
    };
    let clip_r = rect.shrink2(Vec2::new(4.0, 0.0)).intersect(ui.clip_rect());
    if clip_r.is_positive() {
        ui.painter()
            .with_clip_rect(clip_r)
            .text(rect.center(), Align2::CENTER_CENTER, label, font, text_col);
    }
    resp.on_hover_text(tooltip)
}

fn top_icon_btn(
    ui: &mut Ui,
    pal: &PressPalette,
    icon: Icon,
    color: Color32,
    on_colored_bar: bool,
    active: bool,
    tooltip: &str,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(27.0), Sense::click());
    let enabled = ui.is_enabled();
    if resp.hovered() && enabled {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if active && enabled {
        if on_colored_bar {
            ui.painter().rect_filled(
                rect,
                CornerRadius::same(6),
                Color32::from_rgba_unmultiplied(255, 255, 255, 42),
            );
            ui.painter().rect_stroke(
                rect,
                CornerRadius::same(6),
                Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 130)),
                egui::StrokeKind::Inside,
            );
        } else {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(6), pal.active_pill_fill());
            ui.painter().rect_stroke(
                rect,
                CornerRadius::same(6),
                Stroke::new(1.0_f32, pal.active_pill_stroke()),
                egui::StrokeKind::Inside,
            );
        }
    } else if resp.hovered() && enabled {
        let bg = if on_colored_bar {
            Color32::from_rgba_unmultiplied(255, 255, 255, 28)
        } else {
            pal.btn_hover_bg
        };
        ui.painter().rect_filled(rect, CornerRadius::same(6), bg);
    }
    let col = if !enabled {
        color.gamma_multiply(0.32)
    } else if active {
        if on_colored_bar {
            Color32::WHITE
        } else {
            pal.accent_bright
        }
    } else if resp.hovered() {
        if on_colored_bar {
            Color32::WHITE
        } else {
            pal.text_primary
        }
    } else {
        color
    };
    paint_icon(ui.painter(), rect.shrink(5.5), icon, col);
    resp.on_hover_text(tooltip)
}

#[allow(clippy::too_many_arguments)]
fn tool_row_btn(
    ui: &mut Ui,
    ctx: &egui::Context,
    pal: &PressPalette,
    icon: Icon,
    label: &str,
    tooltip: &str,
    active: bool,
    enabled: bool,
    is_danger: bool,
    favorite: bool,
    toggle_fav: &mut Option<&'static str>,
    section_salt: &'static str,
    id: &'static str,
) -> bool {
    let w = ui.available_width();
    let (r, resp) = ui.allocate_exact_size(
        Vec2::new(w, 29.0),
        if enabled { Sense::click() } else { Sense::hover() },
    );
    let star_r = Rect::from_center_size(Pos2::new(r.max.x - 14.0, r.center().y), Vec2::splat(22.0));
    let star_resp = ui.interact(
        star_r,
        Id::new(("ap_fav", section_salt, id, favorite)),
        Sense::click(),
    );

    if (resp.hovered() && enabled) || star_resp.hovered() {
        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if active {
        ui.painter()
            .rect_filled(r, CornerRadius::same(7), pal.active_pill_fill());
        ui.painter().rect_stroke(
            r,
            CornerRadius::same(7),
            Stroke::new(1.0_f32, pal.active_pill_stroke()),
            egui::StrokeKind::Inside,
        );
    } else if resp.hovered() && enabled {
        let hover_bg = if is_danger {
            if pal.dark {
                Color32::from_rgb(76, 26, 30)
            } else {
                Color32::from_rgb(254, 226, 226)
            }
        } else {
            pal.btn_hover_bg
        };
        ui.painter().rect_filled(r, CornerRadius::same(7), hover_bg);
    }

    let icon_col = if !enabled {
        pal.icon_stroke.gamma_multiply(0.38)
    } else if active {
        pal.accent_bright
    } else if is_danger && resp.hovered() {
        pal.danger
    } else if resp.hovered() {
        pal.text_primary
    } else {
        pal.icon_stroke
    };
    let text_col = if !enabled {
        pal.text_muted.gamma_multiply(0.45)
    } else if active {
        pal.accent_bright
    } else if is_danger && resp.hovered() {
        pal.danger
    } else {
        pal.text_primary
    };
    let icon_r = Rect::from_min_size(Pos2::new(r.min.x + 8.0, r.center().y - 7.5), Vec2::splat(15.0));
    paint_icon(ui.painter(), icon_r, icon, icon_col);
    let clip_r = Rect::from_min_max(
        Pos2::new(icon_r.max.x + 6.0, r.min.y),
        Pos2::new(star_r.min.x - 4.0, r.max.y),
    )
    .intersect(ui.clip_rect());
    if clip_r.is_positive() {
        let label_clip = ui.painter().with_clip_rect(clip_r);
        label_clip.text(
            Pos2::new(icon_r.max.x + 8.0, r.center().y),
            Align2::LEFT_CENTER,
            label,
            if active { bold_font(11.2) } else { regular_font(11.2) },
            text_col,
        );
    }

    paint_icon(
        ui.painter(),
        star_r.shrink(5.0),
        if favorite { Icon::StarFilled } else { Icon::Star },
        if favorite {
            pal.warning
        } else if star_resp.hovered() {
            pal.text_primary
        } else {
            pal.icon_stroke.gamma_multiply(0.50)
        },
    );

    if star_resp
        .on_hover_text(if favorite {
            "Favorilerden çıkar"
        } else {
            "Favorilere ekle"
        })
        .clicked()
    {
        *toggle_fav = Some(id);
        return false;
    }

    // Fareyle aracın üzerine gelince ne işe yaradığını net olarak göster (pasifken bile!)
    let tip_text = if enabled {
        format!("{}\n{}", label, tooltip)
    } else {
        format!("{}\n{}\n(Önce bir PDF dosyası açın)", label, tooltip)
    };
    let resp = resp.on_hover_text(tip_text);
    enabled && resp.clicked()
}

/// Kayan Metin Seçimi Mini Eylem Kapsülü konumunu hesaplar:
/// - Seçim kutusu görünür alandan tamamen dışarı kaydıysa `None` döner.
/// - Aksi halde hem `viewport_clip` hem `screen_rect` sınırları içine (4 kenar + dar ekranlar) güvenle kıstırır.
pub fn compute_text_pill_pos(
    viewport_clip: Rect,
    screen_rect: Rect,
    sel_rect: Rect,
    pill_size: Vec2,
) -> Option<Pos2> {
    if !viewport_clip.intersects(sel_rect) {
        return None;
    }
    let pad = 8.0_f32;
    let bounds = viewport_clip.intersect(screen_rect);
    let active_bounds = if bounds.width() >= pill_size.x + pad * 2.0
        && bounds.height() >= pill_size.y + pad * 2.0
    {
        bounds
    } else {
        screen_rect
    };
    let min_x = active_bounds.min.x + pad;
    let max_x = (active_bounds.max.x - pill_size.x - pad).max(min_x);
    let min_y = active_bounds.min.y + pad;
    let max_y = (active_bounds.max.y - pill_size.y - pad).max(min_y);

    let desired_x = sel_rect.center().x - pill_size.x * 0.5;
    let desired_y = if sel_rect.min.y - pill_size.y - 6.0 >= min_y {
        sel_rect.min.y - pill_size.y - 6.0
    } else {
        sel_rect.max.y + 6.0
    };
    Some(Pos2::new(
        desired_x.clamp(min_x, max_x),
        desired_y.clamp(min_y, max_y),
    ))
}

fn read_rss_mb() -> f64 {
    memory_stats::memory_stats()
        .map(|m| m.physical_mem as f64 / (1024.0 * 1024.0))
        .unwrap_or(0.0)
}
