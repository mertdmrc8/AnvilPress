//! AnvilPress — Tam asenkron 8 MB yığınlı arka plan PDF işçisi, görünür-alan küçük resim sanallaştırması,
//! güvenli Win32 `WM_DROPFILES` sürükle-bırak ve UI/UX Pro Max 3 panelli çerçevesiz Fluent arayüzü.

use std::collections::{HashMap, HashSet, VecDeque};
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
use crate::modals;
use crate::pdf_engine::{
    compress_pdf_bytes, create_sample_pdf, parse_pdf_metadata_only, run_windows_ocr_on_bytes,
    search_text_in_bytes, CompressionPreset, PdfWorkspace, RenderEngine, SearchHit,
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
}

impl ToolMode {
    pub fn hint_tr(self) -> Option<&'static str> {
        match self {
            Self::Browse => None,
            Self::Crop => Some("Kırpma modu: Sayfada bırakmak istediğiniz alanı fare ile sürükleyerek seçin (Esc: iptal)."),
            Self::EditText => Some("Yazı düzenleme modu: Değiştirmek istediğiniz metnin üzerine dikdörtgen çizin (Esc: iptal)."),
            Self::EditImage => Some("Görsel düzenleme modu: Değiştirmek veya kaldırmak istediğiniz görselin üzerine dikdörtgen çizin (Esc: iptal)."),
            Self::AddTextBox => Some("Metin kutusu modu: Metin eklemek istediğiniz yere tıklayın (Esc: iptal)."),
            Self::AddNote => Some("Not modu: Yapışkan not bırakmak istediğiniz noktaya tıklayın (Esc: iptal)."),
            Self::Highlight => Some("Vurgulama modu: Vurgulamak istediğiniz metin alanını sürükleyerek seçin (Esc: iptal)."),
            Self::Redact => Some("Kalıcı karartma modu: Kalıcı olarak gizlenecek alanı sürükleyerek seçin (altındaki metin tamamen silinir — Esc: iptal)."),
            Self::PlaceImage => Some("Yerleştirme modu: Görseli/imzayı sürükleyin, sağ alt köşeden boyutlandırın — Onayla: Enter, İptal: Esc."),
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
    },
    Split {
        chunk_size: usize,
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
}

enum WorkerReq {
    OpenFile {
        gen_id: u64,
        path: PathBuf,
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
}

enum WorkerResp {
    Opened {
        gen_id: u64,
        path: PathBuf,
        result: Result<(Arc<Vec<u8>>, Vec<(f32, f32)>), String>,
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
    SearchDone {
        rev: u64,
        query: String,
        hits: Vec<SearchHit>,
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
}

fn spawn_pdf_worker(ctx: egui::Context) -> (Sender<WorkerReq>, Receiver<WorkerResp>) {
    let (req_tx, req_rx) = mpsc::channel::<WorkerReq>();
    let (resp_tx, resp_rx) = mpsc::channel::<WorkerResp>();

    let builder = std::thread::Builder::new()
        .name("anvilpress-pdf-worker".into())
        .stack_size(8 * 1024 * 1024); // 8 MB yığın: karmaşık PDF'lerde stack overflow'u önler!

    let _ = builder.spawn(move || {
        let mut render_eng = RenderEngine::default();
        while let Ok(first) = req_rx.recv() {
            // Kuyrukta birikmiş istekleri topla ve eski/geçersiz sayfa çizimlerini atla!
            let mut batch = vec![first];
            while let Ok(more) = req_rx.try_recv() {
                batch.push(more);
            }

            // Sürekli kaydırmada aynı anda görünen en son 3 farklı sayfanın çizimini öne al; eski/çakışanları temizce atla
            let mut page_reqs: Vec<WorkerReq> = Vec::new();
            let mut other_reqs: Vec<WorkerReq> = Vec::new();
            for req in batch {
                match req {
                    WorkerReq::RenderPage { .. } => page_reqs.push(req),
                    other => other_reqs.push(other),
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
            for p_req in kept_pages.into_iter().rev() {
                other_reqs.insert(0, p_req);
            }

            for req in other_reqs {
                let resp = match req {
                    WorkerReq::OpenFile { gen_id, path } => {
                        let res = if !path.is_file() {
                            Err(format!("Dosya bulunamadı: {}", path.display()))
                        } else {
                            std::fs::read(&path)
                                .map_err(|e| format!("Dosya okunamadı: {}", e))
                                .and_then(parse_pdf_metadata_only)
                        };
                        WorkerResp::Opened {
                            gen_id,
                            path,
                            result: res,
                        }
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
                        let res = render_eng.render_rgba(rev, bytes, page_idx, max_px);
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
                        let res = render_eng.render_rgba(rev, bytes, page_idx, 180);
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
                    } => {
                        let hits = search_text_in_bytes(bytes.as_slice(), page_count, &query);
                        WorkerResp::SearchDone { rev, query, hits }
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
                };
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
    pub zoom_scale: f32,
    pub last_effective_scale: f32,
    pub tool_mode: ToolMode,
    pub highlight_color: [f32; 3],

    pub drag_page_idx: Option<usize>,
    pub drag_start_norm: Option<[f32; 2]>,
    pub drag_cur_norm: Option<[f32; 2]>,
    pub pending_scroll_to_page: Option<usize>,
    scroll_settle_frames: u8,

    pub pending_image_bytes: Option<Vec<u8>>,
    pub pending_image_is_signature: bool,
    pub pending_image_rect: [f32; 4],
    pub pending_image_tex: Option<TextureHandle>,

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

    pub search_open: bool,
    pub search_query: String,
    pub search_hits: Vec<SearchHit>,
    pub search_idx: usize,
    pub search_pending_since: Option<Instant>,
    pub search_busy: bool,

    pub status_msg: Option<(String, bool)>,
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
    in_flight_pages: HashSet<(u64, usize, u32)>,
    in_flight_thumbs: HashSet<(u64, usize)>,
    failed_pages: HashSet<(u64, usize)>,

    app_icon_tex: Option<TextureHandle>,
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
            zoom_scale: 1.0,
            last_effective_scale: 1.0,
            tool_mode: ToolMode::Browse,
            highlight_color: [1.0, 0.92, 0.25],
            drag_page_idx: None,
            drag_start_norm: None,
            drag_cur_norm: None,
            pending_scroll_to_page: None,
            scroll_settle_frames: 0,
            pending_image_bytes: None,
            pending_image_is_signature: false,
            pending_image_rect: [0.25, 0.25, 0.75, 0.55],
            pending_image_tex: None,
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
            search_open: false,
            search_query: String::new(),
            search_hits: Vec::new(),
            search_idx: 0,
            search_pending_since: None,
            search_busy: false,
            status_msg: None,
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
            in_flight_pages: HashSet::new(),
            in_flight_thumbs: HashSet::new(),
            failed_pages: HashSet::new(),
            app_icon_tex: None,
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
        if self.current_page >= self.ws.page_count() {
            self.current_page = self.ws.page_count().saturating_sub(1);
        }
    }

    fn clear_pending_overlays(&mut self) {
        self.tool_mode = ToolMode::Browse;
        self.pending_image_bytes = None;
        self.pending_image_tex = None;
        self.drag_page_idx = None;
        self.drag_start_norm = None;
        self.drag_cur_norm = None;
    }

    pub fn jump_to_page(&mut self, page_idx: usize) {
        let total = self.ws.page_count();
        if total == 0 {
            return;
        }
        let target = page_idx.min(total - 1);
        self.current_page = target;
        self.pending_scroll_to_page = Some(target);
        self.scroll_settle_frames = 2;
    }

    pub fn set_pending_image_bytes(
        &mut self,
        ctx: &egui::Context,
        bytes: Vec<u8>,
        is_signature: bool,
        rect: [f32; 4],
    ) {
        match image::load_from_memory(&bytes) {
            Ok(img) => {
                let rgba = img.to_rgba8();
                let (iw, ih) = rgba.dimensions();
                if iw == 0 || ih == 0 {
                    self.status_msg = Some(("Seçilen görsel geçersiz (0×0).".into(), true));
                    return;
                }
                let tex = ctx.load_texture(
                    format!("ap_pending_img_{}", self.ws.revision.wrapping_add(iw as u64)),
                    ColorImage::from_rgba_unmultiplied([iw as usize, ih as usize], rgba.as_raw()),
                    TextureOptions::LINEAR,
                );
                self.pending_image_tex = Some(tex);
                self.pending_image_bytes = Some(bytes);
                self.pending_image_is_signature = is_signature;
                self.pending_image_rect = rect;
                self.tool_mode = ToolMode::PlaceImage;
            }
            Err(e) => {
                self.status_msg = Some((format!("Görsel okunamadı: {}", e), true));
            }
        }
    }

    pub fn request_open_pdf_async(&mut self, path: PathBuf) {
        self.io_generation = self.io_generation.wrapping_add(1);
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
        let mut dlg = rfd::FileDialog::new()
            .set_title("PDF Belgesi Aç")
            .add_filter("PDF Belgeleri (*.pdf)", &["pdf"]);
        if let Some(dir) = self.ws.source_path.as_ref().and_then(|p| p.parent()) {
            dlg = dlg.set_directory(dir);
        }
        if let Some(p) = dlg.pick_file() {
            self.request_open_pdf_async(p);
        }
    }

    /// `Ctrl+S`: Mevcut dosya yolu varsa doğrudan üzerine atomik kaydeder; yoksa Farklı Kaydet açar.
    pub fn save_pdf_smart(&mut self) {
        if !self.ws.is_open() {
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

    pub fn save_pdf_as_dialog(&mut self) {
        if !self.ws.is_open() {
            return;
        }
        let default_name = self
            .ws
            .source_path
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("AnvilPress_Belge.pdf")
            .to_string();
        let mut dlg = rfd::FileDialog::new()
            .set_title("PDF Olarak Kaydet")
            .set_file_name(&default_name)
            .add_filter("PDF (*.pdf)", &["pdf"]);
        if let Some(dir) = self.ws.source_path.as_ref().and_then(|p| p.parent()) {
            dlg = dlg.set_directory(dir);
        }
        if let Some(dst) = dlg.save_file() {
            match self.ws.save_to(&dst) {
                Ok(()) => {
                    self.settings.push_recent(&dst);
                    self.status_msg = Some((format!("Kaydedildi: {}", dst.display()), false));
                }
                Err(e) => self.status_msg = Some((e, true)),
            }
        }
    }

    /// Önbellekte hazır sayfa dokusunu döndürür; yoksa arka plan işçisine tek bir istek gönderir (ASLA bloklamaz!).
    pub fn get_or_request_page_texture(
        &mut self,
        page_idx: usize,
        max_px: u32,
    ) -> Option<TextureHandle> {
        let bucket = ((max_px + 199) / 200 * 200).clamp(600, 2200);
        let key = (self.ws.revision, page_idx, bucket);
        if let Some(t) = self.page_textures.get(&key) {
            return Some(t.clone());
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
        if let Some(t) = self.thumb_textures.get(&key) {
            return Some(t.clone());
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
                        Ok((arc, sizes)) => {
                            let count = sizes.len();
                            self.ws.set_loaded_document(arc, sizes, Some(path.clone()));
                            self.jump_to_page(0);
                            self.clear_pending_overlays();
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
                            self.status_msg = Some((e, true));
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
                                self.ws.commit_edited_bytes(bytes)
                            } else {
                                self.ws.open_bytes(bytes, None).map(|()| {
                                    self.ws.dirty = true;
                                })
                            };
                            match r {
                                Ok(()) => {
                                    if !was_open {
                                        self.current_page = 0;
                                    }
                                    self.clear_pending_overlays();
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
                            self.page_textures.insert(key, tex);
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
                            self.thumb_tex_lru.push_back(key);
                            while self.thumb_tex_lru.len() > MAX_THUMB_TEXTURES {
                                if let Some(old) = self.thumb_tex_lru.pop_front() {
                                    self.thumb_textures.remove(&old);
                                }
                            }
                        }
                    }
                }
                WorkerResp::SearchDone { rev, query, hits } => {
                    self.search_busy = false;
                    if rev != self.ws.revision || query != self.search_query {
                        continue;
                    }
                    self.search_hits = hits;
                    self.search_idx = 0;
                    if let Some(first) = self.search_hits.first() {
                        let pg = first.page_index;
                        self.jump_to_page(pg);
                    }
                }
                WorkerResp::CompressDone { rev, result } => {
                    self.busy_label = None;
                    if rev != self.ws.revision {
                        continue;
                    }
                    match result {
                        Ok((out, before, after)) => {
                            if let Err(e) = self.ws.commit_edited_bytes(out) {
                                self.status_msg = Some((e, true));
                            } else {
                                self.invalidate_textures();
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
                    self.busy_label = None;
                    if rev != self.ws.revision {
                        continue;
                    }
                    match result {
                        Ok((Some(out), n)) => {
                            if let Err(e) = self.ws.commit_edited_bytes(out) {
                                self.status_msg = Some((e, true));
                            } else {
                                self.invalidate_textures();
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
                                format!("Dönüştürme tamamlandı: {}", target.display()),
                                false,
                            ));
                        }
                        Err(e) => self.status_msg = Some((e, true)),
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

    fn handle_dropped_paths(&mut self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        let mut pdfs = Vec::new();
        let mut rejected_names = Vec::new();
        for p in paths {
            let is_pdf = p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.eq_ignore_ascii_case("pdf"))
                    .unwrap_or(false);
            if is_pdf {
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
        if pdfs.is_empty() {
            self.status_msg = Some((
                format!(
                    "Yalnızca .pdf dosyaları bırakılabilir (desteklenmeyen: {}).",
                    rejected_names.join(", ")
                ),
                true,
            ));
            return;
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
            || self.confirm_close_open;

        // Ctrl + MouseWheel: kesin ±%10 ayrık yakınlaştırma (mevcut `last_effective_scale` üzerinden sıçramasız!)
        if self.ws.is_open() && !modal_open {
            let mut wheel_steps: i32 = 0;
            ctx.input(|i| {
                let ctrl = i.modifiers.ctrl || i.modifiers.command;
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
                if self.zoom_fit {
                    self.zoom_scale = self.last_effective_scale;
                    self.zoom_fit = false;
                }
                self.zoom_scale = (self.zoom_scale + wheel_steps as f32 * 0.10).clamp(0.25, 3.0);
            }
        }

        let ctrl = ctx.input(|i| i.modifiers.ctrl || i.modifiers.command);
        let shift = ctx.input(|i| i.modifiers.shift);
        let typing = ctx.wants_keyboard_input();

        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            if self.tool_mode != ToolMode::Browse {
                self.clear_pending_overlays();
            } else if self.search_open {
                self.search_open = false;
                self.search_hits.clear();
            } else if self.status_msg.is_some() {
                self.status_msg = None;
            }
        }

        if modal_open {
            return;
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

        // Metin kutusunda yazarken Ctrl+Z/Ctrl+Y/Enter/PageUp-Down belgeyi ETKİLEMEMELİ (H2)!
        if !typing {
            if ctrl && ctx.input(|i| i.key_pressed(Key::Z)) && !shift && self.ws.can_undo() {
                if let Err(e) = self.ws.undo() {
                    self.status_msg = Some((e, true));
                } else {
                    self.invalidate_textures();
                    self.status_msg = Some(("Son işlem geri alındı.".into(), false));
                }
            }
            if ctrl
                && (ctx.input(|i| i.key_pressed(Key::Y))
                    || (shift && ctx.input(|i| i.key_pressed(Key::Z))))
                && self.ws.can_redo()
            {
                if let Err(e) = self.ws.redo() {
                    self.status_msg = Some((e, true));
                } else {
                    self.invalidate_textures();
                    self.status_msg = Some(("İşlem yinelendi.".into(), false));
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
            }
            if self.tool_mode == ToolMode::PlaceImage && ctx.input(|i| i.key_pressed(Key::Enter)) {
                self.commit_pending_image();
            }
        }
    }

    fn commit_pending_image(&mut self) {
        let Some(bytes) = self.pending_image_bytes.take() else {
            return;
        };
        let is_sig = self.pending_image_is_signature;
        match self
            .ws
            .add_image_overlay(self.current_page, self.pending_image_rect, &bytes)
        {
            Ok(()) => {
                self.invalidate_textures();
                self.pending_image_tex = None;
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

        if self.app_icon_tex.is_none() {
            if let Ok(img) = image::load_from_memory(crate::PRESS_ICON_PNG) {
                let rgba = img.to_rgba8();
                let (w, h) = rgba.dimensions();
                self.app_icon_tex = Some(ctx.load_texture(
                    "anvilpress_icon_tex",
                    ColorImage::from_rgba_unmultiplied([w as usize, h as usize], rgba.as_raw()),
                    TextureOptions::LINEAR,
                ));
            }
        }

        self.last_banner_rect = None;
        self.last_canvas_rect = None;

        self.poll_worker(ctx);
        self.poll_updates(ctx);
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
                    self.draw_pdf_canvas(ui, ctx, &pal);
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
            .stroke(Stroke::new(1.0_f32, pal.accent_bright))
            .corner_radius(CornerRadius::same(7))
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
        let is_max = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        let top_fg = if pal.dark || light_top {
            pal.text_primary
        } else {
            Color32::WHITE
        };
        let top_muted = if pal.dark || light_top {
            pal.text_muted
        } else {
            Color32::from_rgba_unmultiplied(255, 255, 255, 210)
        };
        let top_icon = if pal.dark || light_top {
            pal.icon_stroke
        } else {
            Color32::WHITE
        };

        egui::TopBottomPanel::top("anvilpress_top_bar")
            .exact_height(36.0)
            .frame(
                Frame::new()
                    .fill(pal.title_bg)
                    .stroke(Stroke::new(
                        1.0_f32,
                        if pal.dark || light_top {
                            pal.divider
                        } else {
                            Color32::from_rgba_unmultiplied(0, 0, 0, 30)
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
                    if let Some(ref tex) = self.app_icon_tex {
                        ui.image((tex.id(), Vec2::splat(21.0)));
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
                    if screen_w >= 960.0 {
                        let doc_title = self
                            .ws
                            .source_path
                            .as_ref()
                            .and_then(|p| p.file_name())
                            .and_then(|s| s.to_str())
                            .map(|s| {
                                let cut: String = s.chars().take(34).collect();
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
                    if top_icon_btn(
                        ui,
                        if self.settings.show_pages_panel {
                            Icon::ChevronLeft
                        } else {
                            Icon::ChevronRight
                        },
                        top_icon,
                        light_top,
                        "Sayfalar Panelini Aç / Gizle",
                    )
                    .clicked()
                    {
                        self.settings.show_pages_panel = !self.settings.show_pages_panel;
                        self.settings.save();
                    }
                    if top_icon_btn(ui, Icon::Open, top_icon, light_top, "PDF Aç (Ctrl+O)").clicked()
                    {
                        self.open_pdf_dialog();
                    }
                    ui.add_enabled_ui(self.ws.is_open(), |ui| {
                        if top_icon_btn(
                            ui,
                            Icon::Save,
                            top_icon,
                            light_top,
                            "Kaydet (Ctrl+S) / Farklı Kaydet (Ctrl+Shift+S)",
                        )
                        .clicked()
                        {
                            self.save_pdf_smart();
                        }
                    });
                    if top_icon_btn(
                        ui,
                        Icon::Convert,
                        top_icon,
                        light_top,
                        "Dosya Dönüştür (PDF ↔ DOCX/TXT/PNG/JPEG)",
                    )
                    .clicked()
                    {
                        self.convert_modal_open = true;
                    }
                    ui.add_enabled_ui(self.ws.is_open(), |ui| {
                        if top_icon_btn(ui, Icon::Print, top_icon, light_top, "Yazdır (Ctrl+P)")
                            .clicked()
                        {
                            self.print_state.open_for_doc(self.current_page, ctx);
                        }
                    });
                    ui.add_enabled_ui(self.ws.can_undo(), |ui| {
                        if top_icon_btn(ui, Icon::Undo, top_icon, light_top, "Geri Al (Ctrl+Z)")
                            .clicked()
                        {
                            if self.ws.undo().is_ok() {
                                self.invalidate_textures();
                            }
                        }
                    });
                    ui.add_enabled_ui(self.ws.can_redo(), |ui| {
                        if top_icon_btn(ui, Icon::Redo, top_icon, light_top, "Yinele (Ctrl+Y)")
                            .clicked()
                        {
                            if self.ws.redo().is_ok() {
                                self.invalidate_textures();
                            }
                        }
                    });
                    ui.add_enabled_ui(self.ws.is_open(), |ui| {
                        if top_icon_btn(ui, Icon::Search, top_icon, light_top, "Metin Ara (Ctrl+F)")
                            .clicked()
                        {
                            self.search_open = !self.search_open;
                        }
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
                        ui.painter()
                            .rect_filled(sep, 0.0, top_icon.gamma_multiply(0.22));
                        ui.add_space(4.0);
                        right_min_x = right_min_x.min(sep.min.x - 4.0);

                        let r_set = top_icon_btn(ui, Icon::Settings, top_icon, light_top, "Ayarlar");
                        right_min_x = right_min_x.min(r_set.rect.min.x);
                        if r_set.clicked() {
                            self.settings_modal_open = true;
                        }

                        let th_icon = if self.settings.theme.is_dark() {
                            Icon::ThemeSun
                        } else {
                            Icon::ThemeMoon
                        };
                        let r_th = top_icon_btn(
                            ui,
                            th_icon,
                            top_icon,
                            light_top,
                            &format!("Tema: {}", self.settings.theme.short_label_tr()),
                        );
                        right_min_x = right_min_x.min(r_th.rect.min.x);
                        if r_th.clicked() {
                            let next = self.settings.theme.next();
                            self.set_theme(ctx, next);
                        }

                        let r_tp = top_icon_btn(
                            ui,
                            if self.settings.show_tools_panel {
                                Icon::ChevronRight
                            } else {
                                Icon::ChevronLeft
                            },
                            top_icon,
                            light_top,
                            "Araçlar Panelini Aç / Gizle",
                        );
                        right_min_x = right_min_x.min(r_tp.rect.min.x);
                        if r_tp.clicked() {
                            self.settings.show_tools_panel = !self.settings.show_tools_panel;
                            self.settings.save();
                        }

                        if self.available_update.is_some() && right_min_x - left_end_x >= 120.0 {
                            let btn = egui::Button::new(
                                egui::RichText::new("Yeni Sürüm")
                                    .font(bold_font(10.8))
                                    .color(Color32::WHITE),
                            )
                            .fill(Color32::from_rgb(217, 119, 6))
                            .corner_radius(CornerRadius::same(10));
                            let r = ui.add(btn);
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
            .exact_height(34.0)
            .frame(
                Frame::new()
                    .fill(pal.sidebar_bg)
                    .stroke(Stroke::new(1.0_f32, pal.divider))
                    .inner_margin(Margin::symmetric(12, 4)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    let total = self.ws.page_count();
                    if ui
                        .small_button("‹")
                        .on_hover_text("Önceki sayfa (PageUp)")
                        .clicked()
                        && self.current_page > 0
                    {
                        self.jump_to_page(self.current_page - 1);
                    }
                    ui.label(
                        egui::RichText::new(format!("Sayfa {} / {}", self.current_page + 1, total))
                            .font(bold_font(11.5))
                            .color(pal.text_primary),
                    )
                    .on_hover_text("Fare tekerleği ile sayfalar arasında kesintisiz kaydırabilirsiniz");
                    if ui
                        .small_button("›")
                        .on_hover_text("Sonraki sayfa (PageDown)")
                        .clicked()
                        && self.current_page + 1 < total
                    {
                        self.jump_to_page(self.current_page + 1);
                    }

                    ui.add_space(16.0);
                    if ui
                        .small_button("−")
                        .on_hover_text("Uzaklaştır (Ctrl + Fare Tekerleği)")
                        .clicked()
                    {
                        if self.zoom_fit {
                            self.zoom_scale = self.last_effective_scale;
                            self.zoom_fit = false;
                        }
                        self.zoom_scale = (self.zoom_scale - 0.15).clamp(0.25, 3.0);
                    }
                    let zoom_lbl = if self.zoom_fit {
                        format!("Sığdır ({:.0}%)", self.last_effective_scale * 100.0)
                    } else {
                        format!("{:.0}%", self.zoom_scale * 100.0)
                    };
                    egui::ComboBox::from_id_salt("ap_zoom_combo")
                        .width(104.0)
                        .selected_text(zoom_lbl)
                        .show_ui(ui, |ui| {
                            if ui.selectable_label(self.zoom_fit, "Sığdır").clicked() {
                                self.zoom_fit = true;
                            }
                            for pct in [50, 75, 100, 125, 150, 200, 300] {
                                let s = pct as f32 / 100.0;
                                if ui
                                    .selectable_label(
                                        !self.zoom_fit && (self.zoom_scale - s).abs() < 0.02,
                                        format!("{}%", pct),
                                    )
                                    .clicked()
                                {
                                    self.zoom_fit = false;
                                    self.zoom_scale = s;
                                }
                            }
                        });
                    if ui
                        .small_button("+")
                        .on_hover_text("Yakınlaştır (Ctrl + Fare Tekerleği)")
                        .clicked()
                    {
                        if self.zoom_fit {
                            self.zoom_scale = self.last_effective_scale;
                            self.zoom_fit = false;
                        }
                        self.zoom_scale = (self.zoom_scale + 0.15).clamp(0.25, 3.0);
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let size_str = if self.ws.byte_len() >= 1_048_576 {
                            format!("{:.1} MB", self.ws.byte_len() as f64 / 1_048_576.0)
                        } else {
                            format!("{:.0} KB", self.ws.byte_len() as f64 / 1024.0)
                        };
                        ui.label(
                            egui::RichText::new(format!(
                                "RAM: {:.0} MB  •  {}",
                                self.ram_mb, size_str
                            ))
                            .font(regular_font(10.5))
                            .color(pal.text_muted),
                        );
                    });
                });
            });
    }

    fn draw_pages_panel(&mut self, ctx: &egui::Context, pal: &PressPalette) {
        egui::SidePanel::left("anvilpress_pages_panel")
            .exact_width(164.0)
            .resizable(false)
            .frame(
                Frame::new()
                    .fill(pal.sidebar_bg)
                    .stroke(Stroke::new(1.0_f32, pal.divider))
                    .inner_margin(Margin::symmetric(8, 10)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("Sayfalar")
                            .font(bold_font(12.5))
                            .color(pal.text_primary),
                    );
                    paint_badge(
                        ui,
                        &self.ws.page_count().to_string(),
                        pal.divider,
                        pal.text_primary,
                    );
                });
                ui.add_space(6.0);

                if !self.ws.is_open() {
                    ui.label(
                        egui::RichText::new("PDF açtığınızda sayfa önizlemeleri burada görünür.")
                            .font(regular_font(10.8))
                            .color(pal.text_muted),
                    );
                    return;
                }

                let mut reorder_action: Option<(usize, usize)> = None;
                let total = self.ws.page_count();

                egui::ScrollArea::vertical()
                    .id_salt("ap_thumbs_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for idx in 0..total {
                            let active = idx == self.current_page;
                            let (pw, ph) = self
                                .ws
                                .page_sizes
                                .get(idx)
                                .copied()
                                .unwrap_or((595.0, 842.0));
                            let thumb_w = 128.0_f32;
                            let thumb_h = (thumb_w * (ph / pw.max(1.0))).clamp(64.0, 176.0);

                            let (card_r, resp) = ui.allocate_exact_size(
                                Vec2::new(140.0, thumb_h + 26.0),
                                Sense::click(),
                            );
                            // GÖRÜNÜR ALAN SANALLAŞTIRMASI (C2): yalnızca ekranda görünen sayfalar çizilir!
                            let visible = ui.is_rect_visible(card_r.expand2(Vec2::new(0.0, 260.0)));
                            if visible {
                                if resp.hovered() {
                                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                ui.painter().rect_filled(
                                    card_r,
                                    CornerRadius::same(7),
                                    if active {
                                        pal.btn_active_bg
                                    } else if resp.hovered() {
                                        pal.btn_hover_bg
                                    } else {
                                        pal.card_bg
                                    },
                                );
                                ui.painter().rect_stroke(
                                    card_r,
                                    CornerRadius::same(7),
                                    Stroke::new(
                                        if active { 1.8_f32 } else { 1.0_f32 },
                                        if active { pal.accent_bright } else { pal.border },
                                    ),
                                    egui::StrokeKind::Inside,
                                );

                                let img_r = Rect::from_min_size(
                                    Pos2::new(card_r.center().x - thumb_w * 0.5, card_r.min.y + 6.0),
                                    Vec2::new(thumb_w, thumb_h),
                                );
                                if let Some(tex) = self.get_or_request_thumb_texture(idx) {
                                    ui.painter().image(
                                        tex.id(),
                                        img_r,
                                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                        Color32::WHITE,
                                    );
                                } else {
                                    ui.painter().rect_filled(
                                        img_r,
                                        CornerRadius::same(2),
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
                                    Pos2::new(card_r.min.x + 10.0, card_r.max.y - 10.0),
                                    Align2::LEFT_CENTER,
                                    format!("Sayfa {}", idx + 1),
                                    if active { bold_font(10.5) } else { regular_font(10.5) },
                                    pal.text_primary,
                                );

                                if total > 1 {
                                    let up_r = Rect::from_center_size(
                                        Pos2::new(card_r.max.x - 28.0, card_r.max.y - 10.0),
                                        Vec2::splat(16.0),
                                    );
                                    let dn_r = Rect::from_center_size(
                                        Pos2::new(card_r.max.x - 10.0, card_r.max.y - 10.0),
                                        Vec2::splat(16.0),
                                    );
                                    if idx > 0 {
                                        let ur =
                                            ui.interact(up_r, Id::new(("pg_up", idx)), Sense::click());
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
                                            reorder_action = Some((idx, idx - 1));
                                        }
                                    }
                                    if idx + 1 < total {
                                        let dr =
                                            ui.interact(dn_r, Id::new(("pg_dn", idx)), Sense::click());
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
                                            reorder_action = Some((idx, idx + 1));
                                        }
                                    }
                                }

                                if resp.clicked() {
                                    self.jump_to_page(idx);
                                }
                            }
                            ui.add_space(6.0);
                        }
                    });

                if let Some((from, to)) = reorder_action {
                    match self.ws.reorder_page(from, to) {
                        Ok(()) => {
                            self.jump_to_page(to);
                            self.invalidate_textures();
                            self.status_msg = Some((
                                format!("Sayfa {} → {} konumuna taşındı.", from + 1, to + 1),
                                false,
                            ));
                        }
                        Err(e) => self.status_msg = Some((e, true)),
                    }
                }
            });
    }

    fn draw_tools_panel(&mut self, ctx: &egui::Context, pal: &PressPalette) {
        egui::SidePanel::right("anvilpress_tools_panel")
            .exact_width(226.0)
            .resizable(false)
            .frame(
                Frame::new()
                    .fill(pal.sidebar_bg)
                    .stroke(Stroke::new(1.0_f32, pal.divider))
                    .inner_margin(Margin::symmetric(10, 10)),
            )
            .show(ctx, |ui| {
                ui.label(
                    egui::RichText::new("Araçlar")
                        .font(bold_font(13.0))
                        .color(pal.text_primary),
                );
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
                        "blank",
                        "Boş sayfa",
                        Icon::Plus,
                        "sayfa",
                        true,
                        false,
                        "Seçili sayfadan sonra yeni bir boş sayfa ekler.",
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
                        "Belgeyi belirlediğiniz sayfa gruplarına ayırıp .zip arşivi oluşturur.",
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
                        "İmza",
                        Icon::Signature,
                        "duzen",
                        true,
                        false,
                        "Fareyle imza çizip sayfanın istediğiniz yerine yerleştirir.",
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
                        "Kalıcı karart",
                        Icon::Redact,
                        "duzen",
                        true,
                        false,
                        "Seçili alandaki metin ve görselleri geri döndürülemez biçimde karartır ve altındaki veriyi siler.",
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
                ];

                let avail_h = (ui.available_height() - 40.0).max(160.0);
                egui::ScrollArea::vertical()
                    .id_salt("ap_tools_scroll")
                    .max_height(avail_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.label(
                            egui::RichText::new("FAVORİLER")
                                .font(bold_font(9.8))
                                .color(pal.accent_bright),
                        );
                        ui.add_space(3.0);
                        if self.settings.favorite_tools.is_empty() {
                            ui.label(
                                egui::RichText::new(
                                    "Favoriye eklemek için aracın yanındaki yıldıza bas.",
                                )
                                .font(regular_font(10.2))
                                .color(pal.text_muted),
                            );
                        } else {
                            for &(id, lbl, icon, _, needs_doc, is_danger, tip) in all_tools {
                                if !self.settings.is_favorite(id) {
                                    continue;
                                }
                                let enabled = (!needs_doc || has_doc) && self.busy_label.is_none();
                                let active = self.is_tool_active(id);
                                if tool_row_btn(
                                    ui, ctx, pal, icon, lbl, tip, active, enabled, is_danger, true,
                                    &mut toggle_fav, "fav", id,
                                ) {
                                    triggered = Some(id);
                                }
                            }
                        }
                        ui.add_space(8.0);

                        for (group_key, group_title) in [
                            ("sayfa", "SAYFA İŞLEMLERİ"),
                            ("duzen", "DÜZENLEME"),
                            ("belge", "BELGE ARAÇLARI"),
                        ] {
                            ui.label(
                                egui::RichText::new(group_title)
                                    .font(bold_font(9.8))
                                    .color(pal.text_muted),
                            );
                            ui.add_space(3.0);
                            for &(id, lbl, icon, grp, needs_doc, is_danger, tip) in all_tools {
                                if grp != group_key {
                                    continue;
                                }
                                let enabled = (!needs_doc || has_doc) && self.busy_label.is_none();
                                let active = self.is_tool_active(id);
                                let fav = self.settings.is_favorite(id);
                                if tool_row_btn(
                                    ui, ctx, pal, icon, lbl, tip, active, enabled, is_danger, fav,
                                    &mut toggle_fav, group_key, id,
                                ) {
                                    triggered = Some(id);
                                }
                            }
                            ui.add_space(8.0);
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
                        if let Err(e) = self.ws.undo() {
                            self.status_msg = Some((e, true));
                        } else {
                            self.invalidate_textures();
                            self.status_msg = Some(("Son işlem geri alındı.".into(), false));
                        }
                    }
                    let rr = ui
                        .add_enabled_ui(can_r, |ui| {
                            fluent_secondary_btn(ui, pal, "Yinele", half)
                        })
                        .inner
                        .on_hover_text("Geri alınan işlemi yeniden uygular (Ctrl+Y)");
                    if rr.clicked() && can_r {
                        if let Err(e) = self.ws.redo() {
                            self.status_msg = Some((e, true));
                        } else {
                            self.invalidate_textures();
                            self.status_msg = Some(("İşlem yinelendi.".into(), false));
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
            | ("redact", ToolMode::Redact) => true,
            ("sign", ToolMode::PlaceImage) => self.pending_image_is_signature,
            ("image", ToolMode::PlaceImage) => !self.pending_image_is_signature,
            _ => false,
        }
    }

    fn execute_tool_action(&mut self, ctx: &egui::Context, id: &str) {
        self.modal_error = None;
        match id {
            "blank" => match self.ws.insert_blank_page(self.current_page) {
                Ok(new_idx) => {
                    self.jump_to_page(new_idx);
                    self.invalidate_textures();
                    self.status_msg = Some(("Boş sayfa eklendi.".into(), false));
                }
                Err(e) => self.status_msg = Some((e, true)),
            },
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
            "delete" => match self.ws.delete_pages(&[self.current_page]) {
                Ok(()) => {
                    self.invalidate_textures();
                    self.status_msg = Some(("Sayfa silindi.".into(), false));
                }
                Err(e) => self.status_msg = Some((e, true)),
            },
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
                });
            }
            "split" => {
                self.command_modal = Some(CommandModal::Split { chunk_size: 1 });
            }
            "edit_text" => self.tool_mode = ToolMode::EditText,
            "edit_image" => self.tool_mode = ToolMode::EditImage,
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
                self.sig_strokes.clear();
                self.signature_modal_open = true;
            }
            "note" => self.tool_mode = ToolMode::AddNote,
            "highlight" => self.tool_mode = ToolMode::Highlight,
            "redact" => self.tool_mode = ToolMode::Redact,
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
                if pal.dark {
                    Color32::from_rgb(38, 28, 66)
                } else {
                    Color32::from_rgb(243, 238, 255)
                },
                pal.accent_bright,
                pal.text_primary,
            )
        };
        let mut close_clicked = false;
        let fr = Frame::new()
            .fill(bg)
            .stroke(Stroke::new(1.0_f32, border))
            .corner_radius(CornerRadius::same(7))
            .inner_margin(Margin::symmetric(12, 6))
            .show(ui, |ui| {
                let inner_w = ui.available_width().max(180.0);
                ui.set_width(inner_w);
                let text_w = (inner_w - 30.0).max(120.0);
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
        if close_clicked {
            self.status_msg = None;
        }
    }

    fn draw_mode_bar(&mut self, ui: &mut Ui, pal: &PressPalette, hint: &str) {
        Frame::new()
            .fill(pal.card_bg)
            .stroke(Stroke::new(1.0_f32, pal.accent_bright))
            .corner_radius(CornerRadius::same(7))
            .inner_margin(Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        egui::RichText::new(hint)
                            .font(bold_font(11.0))
                            .color(pal.text_primary),
                    );
                    if self.tool_mode == ToolMode::PlaceImage
                        && fluent_primary_btn(ui, pal.accent, "Yerleştir (Enter)", 120.0).clicked()
                    {
                        self.commit_pending_image();
                    }
                    if fluent_secondary_btn(ui, pal, "İptal (Esc)", 86.0).clicked() {
                        self.clear_pending_overlays();
                    }
                });
            });
    }

    fn draw_search_bar(&mut self, ui: &mut Ui, pal: &PressPalette) {
        Frame::new()
            .fill(pal.card_bg)
            .stroke(Stroke::new(1.0_f32, pal.border))
            .corner_radius(CornerRadius::same(7))
            .inner_margin(Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(egui::RichText::new("Ara:").font(bold_font(11.2)));
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut self.search_query)
                            .desired_width(210.0)
                            .hint_text("Belgede kelime ara..."),
                    );
                    if r.changed() {
                        self.search_pending_since = Some(Instant::now());
                    }
                    if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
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
                        format!("{} / {}", self.search_idx + 1, count)
                    };
                    ui.label(
                        egui::RichText::new(status)
                            .font(regular_font(11.0))
                            .color(pal.text_muted),
                    );
                    if count > 0 {
                        if ui.small_button("‹").clicked() {
                            self.search_idx = (self.search_idx + count - 1) % count;
                            let pg = self.search_hits[self.search_idx].page_index;
                            self.jump_to_page(pg);
                        }
                        if ui.small_button("›").clicked() {
                            self.search_idx = (self.search_idx + 1) % count;
                            let pg = self.search_hits[self.search_idx].page_index;
                            self.jump_to_page(pg);
                        }
                        if let Some(hit) = self.search_hits.get(self.search_idx) {
                            ui.label(
                                egui::RichText::new(format!(
                                    "S.{}: {}",
                                    hit.page_index + 1,
                                    hit.snippet
                                ))
                                .font(regular_font(10.5))
                                .color(pal.text_muted),
                            );
                        }
                    }
                    if ui.small_button("×").clicked() {
                        self.search_open = false;
                        self.search_hits.clear();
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
                                    let clip = ui.painter().with_clip_rect(Rect::from_min_max(
                                        Pos2::new(r.min.x + 8.0, r.min.y),
                                        Pos2::new(del_r.min.x - 6.0, r.max.y),
                                    ));
                                    clip.text(
                                        Pos2::new(r.min.x + 8.0, r.center().y),
                                        Align2::LEFT_CENTER,
                                        fname,
                                        regular_font(11.5),
                                        pal.text_primary,
                                    );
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

        let target_scale = if self.zoom_fit {
            ((avail.x - 42.0) / ref_w.max(1.0))
                .min((avail.y - 28.0) / ref_h.max(1.0))
                .clamp(0.25, 2.5)
        } else {
            self.zoom_scale
        };
        self.last_effective_scale = target_scale;

        let scroll_target = self.pending_scroll_to_page.take();
        let mut best_visible_page: Option<(usize, f32)> = None;
        let ppp = ctx.pixels_per_point();

        egui::ScrollArea::both()
            .id_salt("ap_pdf_canvas_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let viewport_clip = ui.clip_rect();
                ui.add_space(6.0);

                for idx in 0..total {
                    let (pw, ph) = self
                        .ws
                        .page_sizes
                        .get(idx)
                        .copied()
                        .unwrap_or((595.0, 842.0));
                    let draw_w = (pw * target_scale).max(120.0);
                    let draw_h = (ph * target_scale).max(120.0);
                    let pad_x = ((avail.x - draw_w) * 0.5).max(8.0);
                    let sense = if self.tool_mode == ToolMode::Browse {
                        Sense::hover()
                    } else {
                        Sense::click_and_drag()
                    };

                    let mut page_r = Rect::NOTHING;
                    let mut page_resp_opt: Option<egui::Response> = None;
                    ui.horizontal(|ui| {
                        ui.add_space(pad_x);
                        let (r, resp) =
                            ui.allocate_exact_size(Vec2::new(draw_w, draw_h), sense);
                        page_r = r;
                        page_resp_opt = Some(resp);
                    });

                    if scroll_target == Some(idx) {
                        ui.scroll_to_rect(
                            page_r.expand2(Vec2::new(0.0, 8.0)),
                            Some(egui::Align::TOP),
                        );
                    }

                    let ov_top = page_r.min.y.max(viewport_clip.min.y);
                    let ov_bot = page_r.max.y.min(viewport_clip.max.y);
                    let ov = (ov_bot - ov_top).max(0.0);
                    if ov > best_visible_page.map(|(_, b)| b).unwrap_or(0.0) {
                        best_visible_page = Some((idx, ov));
                    }

                    // GÖRÜNÜR ALAN SANALLAŞTIRMASI: yalnızca ekranda veya hemen komşu olan sayfalar çizilir!
                    let visible = ui.is_rect_visible(page_r.expand2(Vec2::new(0.0, 260.0)));
                    if visible {
                        let render_px = (draw_w.max(draw_h) * ppp).clamp(700.0, 2200.0) as u32;
                        let tex = self.get_or_request_page_texture(idx, render_px);
                        let notes = self.ws.list_page_notes_cached(idx);

                        ui.painter().rect_filled(page_r, 0.0, Color32::WHITE);
                        if let Some(ref t) = tex {
                            ui.painter().image(
                                t.id(),
                                page_r,
                                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                Color32::WHITE,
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
                        ui.painter().rect_stroke(
                            page_r,
                            0.0,
                            Stroke::new(
                                if idx == self.current_page {
                                    1.3_f32
                                } else {
                                    1.0_f32
                                },
                                if idx == self.current_page {
                                    pal.accent_bright.gamma_multiply(0.75)
                                } else {
                                    pal.border
                                },
                            ),
                            egui::StrokeKind::Inside,
                        );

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

                        if let Some(page_resp) = page_resp_opt {
                            let norm_of = |pos: Pos2| -> [f32; 2] {
                                [
                                    ((pos.x - page_r.min.x) / page_r.width()).clamp(0.0, 1.0),
                                    ((pos.y - page_r.min.y) / page_r.height()).clamp(0.0, 1.0),
                                ]
                            };

                            match self.tool_mode {
                                ToolMode::Browse => {}
                                ToolMode::Crop
                                | ToolMode::Highlight
                                | ToolMode::Redact
                                | ToolMode::EditText
                                | ToolMode::EditImage => {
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
                                                    match self.ws.crop_page(idx, rect) {
                                                        Ok(()) => {
                                                            self.invalidate_textures();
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
                                                    match self.ws.redact_area(idx, rect) {
                                                        Ok(()) => {
                                                            self.invalidate_textures();
                                                            self.status_msg = Some((
                                                                "Seçili alan ve altındaki metin kalıcı olarak silindi."
                                                                    .into(),
                                                                false,
                                                            ));
                                                        }
                                                        Err(e) => {
                                                            self.status_msg = Some((e, true))
                                                        }
                                                    }
                                                }
                                                ToolMode::EditText => {
                                                    self.command_modal =
                                                        Some(CommandModal::TextBox {
                                                            page_idx: idx,
                                                            norm_rect: rect,
                                                            text: String::new(),
                                                            font_size: 12.0,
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
                                    let pr = sanitize_norm_rect(self.pending_image_rect);
                                    self.pending_image_rect = pr;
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
                                    if let Some(ref ptex) = self.pending_image_tex {
                                        ui.painter().image(
                                            ptex.id(),
                                            box_r,
                                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                            Color32::WHITE,
                                        );
                                    }
                                    ui.painter().rect_stroke(
                                        box_r,
                                        0.0,
                                        Stroke::new(1.8_f32, pal.accent_bright),
                                        egui::StrokeKind::Inside,
                                    );
                                    let handle_r =
                                        Rect::from_center_size(box_r.max, Vec2::splat(14.0));
                                    ui.painter().rect_filled(
                                        handle_r,
                                        CornerRadius::same(3),
                                        pal.accent,
                                    );

                                    let h_resp = ui.interact(
                                        handle_r,
                                        Id::new(("ap_img_resize", idx)),
                                        Sense::drag(),
                                    );
                                    if h_resp.hovered() || h_resp.dragged() {
                                        ctx.set_cursor_icon(egui::CursorIcon::ResizeNwSe);
                                    }
                                    if h_resp.dragged() {
                                        if let Some(p) = h_resp.interact_pointer_pos() {
                                            let n = norm_of(p);
                                            self.pending_image_rect[2] =
                                                n[0].clamp((pr[0] + 0.04).min(1.0), 1.0);
                                            self.pending_image_rect[3] =
                                                n[1].clamp((pr[1] + 0.03).min(1.0), 1.0);
                                        }
                                    } else {
                                        let m_resp = ui.interact(
                                            box_r,
                                            Id::new(("ap_img_move", idx)),
                                            Sense::drag(),
                                        );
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
                                            self.pending_image_rect =
                                                [nx0, ny0, (nx0 + w).min(1.0), (ny0 + h).min(1.0)];
                                        }
                                    }
                                }
                                ToolMode::PlaceImage => {}
                            }
                        }
                    }

                    ui.add_space(16.0);
                }
            });

        if scroll_target.is_some() {
            // Programatik atlama karesi: kaydırma ofsetinin oturmasını bekle
        } else if self.scroll_settle_frames > 0 {
            self.scroll_settle_frames -= 1;
        } else if let Some((vis_idx, _)) = best_visible_page {
            self.current_page = vis_idx;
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

impl eframe::App for AnvilPressApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.render_frame(ctx);
    }
}

fn top_icon_btn(
    ui: &mut Ui,
    icon: Icon,
    color: Color32,
    light_top: bool,
    tooltip: &str,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(28.0), Sense::click());
    if resp.hovered() && ui.is_enabled() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        let bg = if light_top {
            Color32::from_rgba_unmultiplied(15, 23, 42, 16)
        } else {
            Color32::from_rgba_unmultiplied(255, 255, 255, 26)
        };
        ui.painter().rect_filled(rect, CornerRadius::same(5), bg);
    }
    let col = if ui.is_enabled() {
        color
    } else {
        color.gamma_multiply(0.35)
    };
    paint_icon(ui.painter(), rect.shrink(6.0), icon, col);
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
        Vec2::new(w, 30.0),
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
            .rect_filled(r, CornerRadius::same(6), pal.btn_active_bg);
        ui.painter().rect_stroke(
            r,
            CornerRadius::same(6),
            Stroke::new(1.2_f32, pal.accent_bright),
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
        ui.painter().rect_filled(r, CornerRadius::same(6), hover_bg);
    }

    let fg = if !enabled {
        pal.text_muted.gamma_multiply(0.45)
    } else if active {
        pal.accent_bright
    } else if is_danger && resp.hovered() {
        pal.danger
    } else {
        pal.text_primary
    };
    let icon_r = Rect::from_min_size(Pos2::new(r.min.x + 8.0, r.center().y - 7.5), Vec2::splat(15.0));
    paint_icon(ui.painter(), icon_r, icon, fg);
    ui.painter().text(
        Pos2::new(icon_r.max.x + 8.0, r.center().y),
        Align2::LEFT_CENTER,
        label,
        if active { bold_font(11.3) } else { regular_font(11.3) },
        fg,
    );

    paint_icon(
        ui.painter(),
        star_r.shrink(5.0),
        if favorite { Icon::StarFilled } else { Icon::Star },
        if favorite {
            pal.warning
        } else if star_resp.hovered() {
            pal.text_primary
        } else {
            pal.text_muted.gamma_multiply(0.55)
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

fn read_rss_mb() -> f64 {
    memory_stats::memory_stats()
        .map(|m| m.physical_mem as f64 / (1024.0 * 1024.0))
        .unwrap_or(0.0)
}
