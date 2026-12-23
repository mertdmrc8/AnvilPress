//! AnvilPress — UI/UX Pro Max tam uyumlu, 3 panelli çerçevesiz Fluent PDF düzenleyici arayüzü.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Instant;

use egui::{
    Align2, Color32, ColorImage, CornerRadius, Event, Frame, Id, Key, Margin, Order, Pos2, Rect,
    Sense, Stroke, TextureHandle, TextureOptions, Ui, Vec2,
};

use crate::converter::ConversionKind;
use crate::icons::{paint_icon, Icon};
use crate::modals;
use crate::pdf_engine::{create_sample_pdf, CompressionPreset, PdfWorkspace, SearchHit};
use crate::print::PrintState;
use crate::settings::PressSettings;
use crate::theme::{
    apply_press_theme, bold_font, fluent_primary_btn, fluent_secondary_btn, paint_badge,
    regular_font, PressPalette, ThemeMode,
};
use crate::updater::{self, ReleaseInfo, UpdateEvent, CURRENT_VERSION};
use crate::win_chrome;

const MAX_PAGE_TEXTURES: usize = 16;
const MAX_THUMB_TEXTURES: usize = 48;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolMode {
    Browse,
    Crop,
    EditText,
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
            Self::AddTextBox => Some("Metin kutusu modu: Metin eklemek istediğiniz yere tıklayın (Esc: iptal)."),
            Self::AddNote => Some("Not modu: Yapışkan not bırakmak istediğiniz noktaya tıklayın (Esc: iptal)."),
            Self::Highlight => Some("Vurgulama modu: Vurgulamak istediğiniz metin alanını sürükleyerek seçin (Esc: iptal)."),
            Self::Redact => Some("Kalıcı karartma modu: Kalıcı olarak gizlenecek alanı sürükleyerek seçin (Esc: iptal)."),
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
}

pub struct AnvilPressApp {
    pub settings: PressSettings,
    pub ws: PdfWorkspace,
    pub current_page: usize,
    pub zoom_fit: bool,
    pub zoom_scale: f32,
    pub tool_mode: ToolMode,
    pub highlight_color: [f32; 3],

    pub drag_start_norm: Option<[f32; 2]>,
    pub drag_cur_norm: Option<[f32; 2]>,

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
    pub viewing_note: Option<String>,

    pub search_open: bool,
    pub search_query: String,
    pub search_hits: Vec<SearchHit>,
    pub search_idx: usize,

    pub status_msg: Option<(String, bool)>,
    pub ram_mb: f64,
    last_ram_poll: Instant,
    applied_theme: Option<ThemeMode>,

    pub update_tx: Sender<UpdateEvent>,
    update_rx: Receiver<UpdateEvent>,
    pub available_update: Option<ReleaseInfo>,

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
        let mut app = Self {
            settings,
            ws: PdfWorkspace::default(),
            current_page: 0,
            zoom_fit: true,
            zoom_scale: 1.0,
            tool_mode: ToolMode::Browse,
            highlight_color: [1.0, 0.92, 0.25],
            drag_start_norm: None,
            drag_cur_norm: None,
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
            viewing_note: None,
            search_open: false,
            search_query: String::new(),
            search_hits: Vec::new(),
            search_idx: 0,
            status_msg: None,
            ram_mb: read_rss_mb(),
            last_ram_poll: Instant::now(),
            applied_theme: None,
            update_tx,
            update_rx,
            available_update: None,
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
                app.open_pdf_path(&p);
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
        if self.current_page >= self.ws.page_count() {
            self.current_page = self.ws.page_count().saturating_sub(1);
        }
    }

    pub fn open_pdf_path(&mut self, path: &Path) {
        match self.ws.open_file(path) {
            Ok(()) => {
                self.current_page = 0;
                self.tool_mode = ToolMode::Browse;
                self.invalidate_textures();
                self.settings.push_recent(path);
                let name = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("PDF");
                self.status_msg = Some((
                    format!("'{}' açıldı ({} sayfa).", name, self.ws.page_count()),
                    false,
                ));
            }
            Err(e) => {
                self.status_msg = Some((e, true));
            }
        }
    }

    pub fn open_pdf_dialog(&mut self) {
        if let Some(p) = rfd::FileDialog::new()
            .set_title("PDF Belgesi Aç")
            .add_filter("PDF Belgeleri (*.pdf)", &["pdf"])
            .pick_file()
        {
            self.open_pdf_path(&p);
        }
    }

    pub fn save_pdf_dialog(&mut self) {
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
        if let Some(dst) = rfd::FileDialog::new()
            .set_title("PDF Olarak Kaydet")
            .set_file_name(&default_name)
            .add_filter("PDF (*.pdf)", &["pdf"])
            .save_file()
        {
            match self.ws.save_to(&dst) {
                Ok(()) => {
                    self.settings.push_recent(&dst);
                    self.status_msg = Some((format!("Kaydedildi: {}", dst.display()), false));
                }
                Err(e) => self.status_msg = Some((e, true)),
            }
        }
    }

    pub fn ensure_page_texture(
        &mut self,
        ctx: &egui::Context,
        page_idx: usize,
        max_px: u32,
    ) -> Option<TextureHandle> {
        let bucket = ((max_px + 199) / 200 * 200).clamp(600, 2400);
        let key = (self.ws.revision, page_idx, bucket);
        if let Some(t) = self.page_textures.get(&key) {
            return Some(t.clone());
        }
        let (w, h, rgba) = self.ws.render_page_rgba(page_idx, bucket).ok()?;
        let img = ColorImage::from_rgba_unmultiplied([w, h], &rgba);
        let tex = ctx.load_texture(
            format!("ap_p_{}_{}_{}", key.0, key.1, key.2),
            img,
            TextureOptions::LINEAR,
        );
        self.page_textures.insert(key, tex.clone());
        self.page_tex_lru.push_back(key);
        while self.page_tex_lru.len() > MAX_PAGE_TEXTURES {
            if let Some(old) = self.page_tex_lru.pop_front() {
                self.page_textures.remove(&old);
            }
        }
        Some(tex)
    }

    fn ensure_thumb_texture(
        &mut self,
        ctx: &egui::Context,
        page_idx: usize,
    ) -> Option<TextureHandle> {
        let key = (self.ws.revision, page_idx);
        if let Some(t) = self.thumb_textures.get(&key) {
            return Some(t.clone());
        }
        let (w, h, rgba) = self.ws.render_page_rgba(page_idx, 180).ok()?;
        let img = ColorImage::from_rgba_unmultiplied([w, h], &rgba);
        let tex = ctx.load_texture(
            format!("ap_t_{}_{}", key.0, key.1),
            img,
            TextureOptions::LINEAR,
        );
        self.thumb_textures.insert(key, tex.clone());
        self.thumb_tex_lru.push_back(key);
        while self.thumb_tex_lru.len() > MAX_THUMB_TEXTURES {
            if let Some(old) = self.thumb_tex_lru.pop_front() {
                self.thumb_textures.remove(&old);
            }
        }
        Some(tex)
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
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                UpdateEvent::InstallError(e) => {
                    self.status_msg = Some((e, true));
                }
            }
        }
    }

    fn handle_shortcuts_and_zoom(&mut self, ctx: &egui::Context) {
        let modal_open = self.signature_modal_open
            || self.convert_modal_open
            || self.print_state.open
            || self.settings_modal_open
            || self.command_modal.is_some()
            || self.viewing_note.is_some();

        // Ctrl + MouseWheel: kesin ±%10 ayrık yakınlaştırma (smooth zoom_delta sıçraması YOK!)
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
                self.zoom_fit = false;
                self.zoom_scale = (self.zoom_scale + wheel_steps as f32 * 0.10).clamp(0.25, 3.0);
            }
        }

        let ctrl = ctx.input(|i| i.modifiers.ctrl || i.modifiers.command);
        let shift = ctx.input(|i| i.modifiers.shift);
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            if self.tool_mode != ToolMode::Browse {
                self.tool_mode = ToolMode::Browse;
                self.pending_image_bytes = None;
                self.pending_image_tex = None;
                self.drag_start_norm = None;
                self.drag_cur_norm = None;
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
            self.save_pdf_dialog();
        }
        if ctrl && ctx.input(|i| i.key_pressed(Key::P)) && self.ws.is_open() {
            self.print_state.open_for_doc(self.current_page);
        }
        if ctrl && ctx.input(|i| i.key_pressed(Key::F)) && self.ws.is_open() {
            self.search_open = true;
        }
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

        if self.tool_mode == ToolMode::PlaceImage && ctx.input(|i| i.key_pressed(Key::Enter)) {
            self.commit_pending_image();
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
        let (tb_bg, tb_txt, tb_brd, tb_dark) = self.settings.theme.window_titlebar_colors();
        win_chrome::sync_window_frame(tb_bg, tb_txt, tb_brd, tb_dark);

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

        self.poll_updates(ctx);
        self.handle_shortcuts_and_zoom(ctx);

        if self.last_ram_poll.elapsed().as_secs() >= 2 {
            self.ram_mb = read_rss_mb();
            self.last_ram_poll = Instant::now();
        }

        // Sürükle-bırak PDF açma / birleştirme
        let dropped_pdfs: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .filter(|p| {
                    p.extension()
                        .and_then(|e| e.to_str())
                        .map(|e| e.eq_ignore_ascii_case("pdf"))
                        .unwrap_or(false)
                })
                .collect()
        });
        if !dropped_pdfs.is_empty() {
            if !self.ws.is_open() && dropped_pdfs.len() == 1 {
                self.open_pdf_path(&dropped_pdfs[0]);
            } else {
                match self.ws.merge_pdf_files(&dropped_pdfs, None) {
                    Ok(n) => {
                        self.invalidate_textures();
                        self.status_msg = Some((
                            format!("{} PDF sayfası birleştirildi.", n),
                            false,
                        ));
                    }
                    Err(e) => self.status_msg = Some((e, true)),
                }
            }
        }

        let pal = self.palette();
        let screen_w = ctx.screen_rect().width();

        // 1. Birleşik 36px çerçevesiz Fluent üst bar
        self.draw_top_bar(ctx, &pal, screen_w);

        // 2. Alt izleyici ve durum çubuğu (belge açıkken)
        if self.ws.is_open() {
            self.draw_viewer_bar(ctx, &pal);
        }

        // 3. Sol Sayfalar küçük resim paneli
        if self.settings.show_pages_panel && screen_w >= 800.0 {
            self.draw_pages_panel(ctx, &pal);
        }

        // 4. Sağ Araçlar & Favoriler paneli
        if self.settings.show_tools_panel && screen_w >= 860.0 {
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

        // 7. Dosya sürükleme katmanı
        self.draw_drop_overlay(ctx, &pal);

        // 8. 8 yönlü pencere yeniden boyutlandırma
        win_chrome::handle_borderless_window_resize(ctx);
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
                                if self.ws.dirty {
                                    format!("• {} *", s)
                                } else {
                                    format!("• {}", s)
                                }
                            })
                            .unwrap_or_else(|| format!("v{}", CURRENT_VERSION));
                        ui.label(
                            egui::RichText::new(doc_title)
                                .font(regular_font(10.8))
                                .color(top_muted),
                        );
                    }

                    ui.add_space(8.0);
                    if top_icon_btn(ui, Icon::Open, top_icon, light_top, "PDF Aç (Ctrl+O)").clicked()
                    {
                        self.open_pdf_dialog();
                    }
                    ui.add_enabled_ui(self.ws.is_open(), |ui| {
                        if top_icon_btn(ui, Icon::Save, top_icon, light_top, "PDF Kaydet (Ctrl+S)")
                            .clicked()
                        {
                            self.save_pdf_dialog();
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
                            self.print_state.open_for_doc(self.current_page);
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

                        if screen_w >= 900.0 {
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
                    if ui.small_button("‹").clicked() && self.current_page > 0 {
                        self.current_page -= 1;
                    }
                    ui.label(
                        egui::RichText::new(format!("Sayfa {} / {}", self.current_page + 1, total))
                            .font(bold_font(11.5))
                            .color(pal.text_primary),
                    );
                    if ui.small_button("›").clicked() && self.current_page + 1 < total {
                        self.current_page += 1;
                    }

                    ui.add_space(16.0);
                    if ui.small_button("−").clicked() {
                        self.zoom_fit = false;
                        self.zoom_scale = (self.zoom_scale - 0.15).clamp(0.25, 3.0);
                    }
                    let zoom_lbl = if self.zoom_fit {
                        "Sığdır".to_string()
                    } else {
                        format!("{:.0}%", self.zoom_scale * 100.0)
                    };
                    egui::ComboBox::from_id_salt("ap_zoom_combo")
                        .width(76.0)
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
                    if ui.small_button("+").clicked() {
                        self.zoom_fit = false;
                        self.zoom_scale = (self.zoom_scale + 0.15).clamp(0.25, 3.0);
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new(format!(
                                "RAM: {:.0} MB  •  {:.0} KB",
                                self.ram_mb,
                                self.ws.byte_len() as f64 / 1024.0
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
                            if let Some(tex) = self.ensure_thumb_texture(ctx, idx) {
                                ui.painter().image(
                                    tex.id(),
                                    img_r,
                                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                    Color32::WHITE,
                                );
                            } else {
                                ui.painter().rect_filled(img_r, 0.0, Color32::WHITE);
                            }

                            ui.painter().text(
                                Pos2::new(card_r.min.x + 10.0, card_r.max.y - 10.0),
                                Align2::LEFT_CENTER,
                                format!("Sayfa {}", idx + 1),
                                if active { bold_font(10.5) } else { regular_font(10.5) },
                                pal.text_primary,
                            );

                            // Sayfa yukarı/aşağı taşıma mini okları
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
                                    let ur = ui.interact(up_r, Id::new(("pg_up", idx)), Sense::click());
                                    ui.painter().text(
                                        up_r.center(),
                                        Align2::CENTER_CENTER,
                                        "▲",
                                        regular_font(8.5),
                                        if ur.hovered() { pal.accent_bright } else { pal.text_muted },
                                    );
                                    if ur.on_hover_text("Yukarı taşı").clicked() {
                                        reorder_action = Some((idx, idx - 1));
                                    }
                                }
                                if idx + 1 < total {
                                    let dr = ui.interact(dn_r, Id::new(("pg_dn", idx)), Sense::click());
                                    ui.painter().text(
                                        dn_r.center(),
                                        Align2::CENTER_CENTER,
                                        "▼",
                                        regular_font(8.5),
                                        if dr.hovered() { pal.accent_bright } else { pal.text_muted },
                                    );
                                    if dr.on_hover_text("Aşağı taşı").clicked() {
                                        reorder_action = Some((idx, idx + 1));
                                    }
                                }
                            }

                            if resp.clicked() {
                                self.current_page = idx;
                            }
                            ui.add_space(6.0);
                        }
                    });

                if let Some((from, to)) = reorder_action {
                    match self.ws.reorder_page(from, to) {
                        Ok(()) => {
                            self.current_page = to;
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
            .exact_width(222.0)
            .resizable(false)
            .frame(
                Frame::new()
                    .fill(pal.sidebar_bg)
                    .stroke(Stroke::new(1.0_f32, pal.divider))
                    .inner_margin(Margin::symmetric(10, 10)),
            )
            .show(ctx, |ui| {
                ui.label(
                    egui::RichText::new("PDF Araçları")
                        .font(bold_font(13.0))
                        .color(pal.text_primary),
                );
                ui.add_space(6.0);

                let has_doc = self.ws.is_open();
                let mut triggered: Option<&'static str> = None;
                let mut toggle_fav: Option<&'static str> = None;

                let all_tools: &[(&'static str, &'static str, Icon, &'static str, bool)] = &[
                    ("blank", "Boş Sayfa Ekle", Icon::Plus, "sayfa", true),
                    ("insert", "Araya PDF Ekle", Icon::InsertPdf, "sayfa", true),
                    ("merge", "PDF Birleştir", Icon::MergePdf, "sayfa", false),
                    ("delete", "Sayfayı Sil", Icon::Trash, "sayfa", true),
                    ("rotate", "Döndür", Icon::Rotate, "sayfa", true),
                    ("crop", "Kırp (Crop)", Icon::Crop, "sayfa", true),
                    ("extract", "Sayfaları Çıkar", Icon::Extract, "sayfa", true),
                    ("split", "PDF Böl (.zip)", Icon::Split, "sayfa", true),
                    ("edit_text", "Yazı Düzenle", Icon::TextEdit, "duzen", true),
                    ("text_box", "Metin Kutusu", Icon::TextBox, "duzen", true),
                    ("image", "Görsel Ekle", Icon::Image, "duzen", true),
                    ("sign", "İmza Çiz", Icon::Signature, "duzen", true),
                    ("note", "Not Ekle", Icon::Note, "duzen", true),
                    ("highlight", "Vurgula", Icon::Highlight, "duzen", true),
                    ("redact", "Kalıcı Karart", Icon::Redact, "duzen", true),
                    ("find", "Metin Ara (Ctrl+F)", Icon::Search, "belge", true),
                    ("ocr", "OCR (TR + EN)", Icon::Ocr, "belge", true),
                    ("compress", "Sıkıştır", Icon::Compress, "belge", true),
                    ("convert", "Dönüştür (Convert)", Icon::Convert, "belge", false),
                ];

                egui::ScrollArea::vertical()
                    .id_salt("ap_tools_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        // Favoriler bölümü
                        if !self.settings.favorite_tools.is_empty() {
                            ui.label(
                                egui::RichText::new("FAVORİLER")
                                    .font(bold_font(9.8))
                                    .color(pal.accent_bright),
                            );
                            ui.add_space(3.0);
                            for &(id, lbl, icon, _, needs_doc) in all_tools {
                                if !self.settings.is_favorite(id) {
                                    continue;
                                }
                                let enabled = !needs_doc || has_doc;
                                let active = self.is_tool_active(id);
                                if tool_row_btn(ui, ctx, pal, icon, lbl, active, enabled, true, &mut toggle_fav, id) {
                                    triggered = Some(id);
                                }
                            }
                            ui.add_space(8.0);
                        }

                        for (group_key, group_title) in [
                            ("sayfa", "SAYFA İŞLEMLERİ"),
                            ("duzen", "DÜZENLEME & İŞARETLEME"),
                            ("belge", "BELGE ARAÇLARI"),
                        ] {
                            ui.label(
                                egui::RichText::new(group_title)
                                    .font(bold_font(9.8))
                                    .color(pal.text_muted),
                            );
                            ui.add_space(3.0);
                            for &(id, lbl, icon, grp, needs_doc) in all_tools {
                                if grp != group_key {
                                    continue;
                                }
                                let enabled = !needs_doc || has_doc;
                                let active = self.is_tool_active(id);
                                let fav = self.settings.is_favorite(id);
                                if tool_row_btn(ui, ctx, pal, icon, lbl, active, enabled, fav, &mut toggle_fav, id) {
                                    triggered = Some(id);
                                }
                            }
                            ui.add_space(8.0);
                        }
                    });

                if let Some(fid) = toggle_fav {
                    self.settings.toggle_favorite(fid);
                }
                if let Some(tid) = triggered {
                    self.execute_tool_action(tid);
                }
            });
    }

    fn is_tool_active(&self, id: &str) -> bool {
        matches!(
            (id, self.tool_mode),
            ("crop", ToolMode::Crop)
                | ("edit_text", ToolMode::EditText)
                | ("text_box", ToolMode::AddTextBox)
                | ("note", ToolMode::AddNote)
                | ("highlight", ToolMode::Highlight)
                | ("redact", ToolMode::Redact)
                | ("image", ToolMode::PlaceImage)
        )
    }

    fn execute_tool_action(&mut self, id: &str) {
        match id {
            "blank" => match self.ws.insert_blank_page(self.current_page) {
                Ok(new_idx) => {
                    self.current_page = new_idx;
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
                    match self.ws.merge_pdf_files(&files, Some(self.current_page)) {
                        Ok(n) => {
                            self.invalidate_textures();
                            self.status_msg = Some((format!("{} sayfa araya eklendi.", n), false));
                        }
                        Err(e) => self.status_msg = Some((e, true)),
                    }
                }
            }
            "merge" => {
                if let Some(files) = rfd::FileDialog::new()
                    .set_title("Birleştirilecek PDF Dosyalarını Seçin")
                    .add_filter("PDF", &["pdf"])
                    .pick_files()
                {
                    match self.ws.merge_pdf_files(&files, None) {
                        Ok(n) => {
                            self.invalidate_textures();
                            self.status_msg = Some((format!("{} sayfa birleştirildi.", n), false));
                        }
                        Err(e) => self.status_msg = Some((e, true)),
                    }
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
            "text_box" => self.tool_mode = ToolMode::AddTextBox,
            "image" => {
                if let Some(p) = rfd::FileDialog::new()
                    .set_title("Eklenecek Görseli Seçin")
                    .add_filter("Görseller", &["png", "jpg", "jpeg"])
                    .pick_file()
                {
                    match std::fs::read(&p) {
                        Ok(bytes) => {
                            self.pending_image_bytes = Some(bytes);
                            self.pending_image_is_signature = false;
                            self.pending_image_rect = [0.22, 0.22, 0.72, 0.52];
                            self.pending_image_tex = None;
                            self.tool_mode = ToolMode::PlaceImage;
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
                    if self.tool_mode == ToolMode::PlaceImage {
                        if fluent_primary_btn(ui, pal.accent, "Yerleştir (Enter)", 120.0).clicked()
                        {
                            self.commit_pending_image();
                        }
                    }
                    if fluent_secondary_btn(ui, pal, "İptal (Esc)", 86.0).clicked() {
                        self.tool_mode = ToolMode::Browse;
                        self.pending_image_bytes = None;
                        self.pending_image_tex = None;
                        self.drag_start_norm = None;
                        self.drag_cur_norm = None;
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
                        self.search_hits = self.ws.search_text(&self.search_query);
                        self.search_idx = 0;
                        if let Some(first) = self.search_hits.first() {
                            self.current_page = first.page_index;
                        }
                    }
                    let count = self.search_hits.len();
                    ui.label(
                        egui::RichText::new(if self.search_query.trim().is_empty() {
                            "0 sonuç".to_string()
                        } else if count == 0 {
                            "Eşleşme yok".to_string()
                        } else {
                            format!("{} / {}", self.search_idx + 1, count)
                        })
                        .font(regular_font(11.0))
                        .color(pal.text_muted),
                    );
                    if count > 0 {
                        if ui.small_button("‹").clicked() {
                            self.search_idx = (self.search_idx + count - 1) % count;
                            self.current_page = self.search_hits[self.search_idx].page_index;
                        }
                        if ui.small_button("›").clicked() {
                            self.search_idx = (self.search_idx + 1) % count;
                            self.current_page = self.search_hits[self.search_idx].page_index;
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
                            "Bir PDF açın, sürükleyip bırakın ya da birden fazla PDF'yi tek tıkla birleştirin.",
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
                            self.execute_tool_action("merge");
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
                                for p_str in self.settings.recent_files.iter().take(6) {
                                    let p = PathBuf::from(p_str);
                                    let fname = p
                                        .file_name()
                                        .and_then(|s| s.to_str())
                                        .unwrap_or(p_str);
                                    let (r, resp) = ui.allocate_exact_size(
                                        Vec2::new(card_w - 4.0, 32.0),
                                        Sense::click(),
                                    );
                                    if resp.hovered() {
                                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                        ui.painter().rect_filled(
                                            r,
                                            CornerRadius::same(6),
                                            pal.btn_hover_bg,
                                        );
                                    }
                                    ui.painter().text(
                                        Pos2::new(r.min.x + 8.0, r.center().y),
                                        Align2::LEFT_CENTER,
                                        fname,
                                        regular_font(11.5),
                                        pal.text_primary,
                                    );
                                    if resp.on_hover_text(p_str).clicked() {
                                        to_open = Some(p);
                                    }
                                }
                                if let Some(p) = to_open {
                                    self.open_pdf_path(&p);
                                }
                            });
                    }
                });
            });
    }

    fn draw_pdf_canvas(&mut self, ui: &mut Ui, ctx: &egui::Context, pal: &PressPalette) {
        let avail = ui.available_size();
        let (pw, ph) = self
            .ws
            .page_sizes
            .get(self.current_page)
            .copied()
            .unwrap_or((595.0, 842.0));

        let target_scale = if self.zoom_fit {
            ((avail.x - 36.0) / pw.max(1.0))
                .min((avail.y - 24.0) / ph.max(1.0))
                .clamp(0.25, 2.5)
        } else {
            self.zoom_scale
        };
        let draw_w = (pw * target_scale).max(120.0);
        let draw_h = (ph * target_scale).max(120.0);
        let render_px = (draw_w.max(draw_h) * ctx.pixels_per_point()).clamp(700.0, 2400.0) as u32;

        let tex = self.ensure_page_texture(ctx, self.current_page, render_px);
        let notes = self.ws.list_page_notes(self.current_page);

        egui::ScrollArea::both()
            .id_salt("ap_pdf_canvas_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let pad_x = ((avail.x - draw_w) * 0.5).max(8.0);
                ui.horizontal(|ui| {
                    ui.add_space(pad_x);
                    let (page_r, page_resp) = ui.allocate_exact_size(
                        Vec2::new(draw_w, draw_h),
                        Sense::click_and_drag(),
                    );

                    // Temiz kağıt arka planı + PDF render görüntüsü
                    ui.painter().rect_filled(page_r, 0.0, Color32::WHITE);
                    if let Some(ref t) = tex {
                        ui.painter().image(
                            t.id(),
                            page_r,
                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    }
                    ui.painter().rect_stroke(
                        page_r,
                        0.0,
                        Stroke::new(1.0_f32, pal.border),
                        egui::StrokeKind::Inside,
                    );

                    // Tıklanabilir yapışkan not rozetleri
                    for (ni, note) in notes.iter().enumerate() {
                        let nx = page_r.min.x + note.norm_pos[0] * page_r.width();
                        let ny = page_r.min.y + note.norm_pos[1] * page_r.height();
                        let nr = Rect::from_min_size(Pos2::new(nx, ny), Vec2::splat(20.0));
                        let nresp = ui.interact(nr, Id::new(("ap_note_pin", self.current_page, ni)), Sense::click());
                        if nresp.hovered() {
                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if nresp.on_hover_text(&note.content).clicked() {
                            self.viewing_note = Some(note.content.clone());
                        }
                    }

                    // Araç etkileşimleri
                    let norm_of = |pos: Pos2| -> [f32; 2] {
                        [
                            ((pos.x - page_r.min.x) / page_r.width()).clamp(0.0, 1.0),
                            ((pos.y - page_r.min.y) / page_r.height()).clamp(0.0, 1.0),
                        ]
                    };

                    match self.tool_mode {
                        ToolMode::Browse => {}
                        ToolMode::Crop | ToolMode::Highlight | ToolMode::Redact | ToolMode::EditText => {
                            if page_resp.hovered() {
                                ctx.set_cursor_icon(egui::CursorIcon::Crosshair);
                            }
                            if page_resp.drag_started() {
                                if let Some(p) = page_resp.interact_pointer_pos() {
                                    let n = norm_of(p);
                                    self.drag_start_norm = Some(n);
                                    self.drag_cur_norm = Some(n);
                                }
                            }
                            if page_resp.dragged() {
                                if let Some(p) = page_resp.interact_pointer_pos() {
                                    self.drag_cur_norm = Some(norm_of(p));
                                }
                            }
                            if let (Some(a), Some(b)) = (self.drag_start_norm, self.drag_cur_norm) {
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
                                        Color32::from_rgba_unmultiplied(255, 235, 64, 95),
                                        Color32::from_rgb(202, 138, 4),
                                    ),
                                    ToolMode::Redact => (
                                        Color32::from_rgba_unmultiplied(15, 23, 42, 185),
                                        Color32::from_rgb(239, 68, 68),
                                    ),
                                    _ => (
                                        Color32::from_rgba_unmultiplied(109, 40, 217, 45),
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
                            if page_resp.drag_stopped() {
                                if let (Some(a), Some(b)) =
                                    (self.drag_start_norm.take(), self.drag_cur_norm.take())
                                {
                                    let rect = [a[0], a[1], b[0], b[1]];
                                    match self.tool_mode {
                                        ToolMode::Crop => {
                                            match self.ws.crop_page(self.current_page, rect) {
                                                Ok(()) => {
                                                    self.invalidate_textures();
                                                    self.tool_mode = ToolMode::Browse;
                                                    self.status_msg = Some(("Sayfa kırpıldı.".into(), false));
                                                }
                                                Err(e) => self.status_msg = Some((e, true)),
                                            }
                                        }
                                        ToolMode::Highlight => {
                                            match self.ws.add_highlight(
                                                self.current_page,
                                                rect,
                                                self.highlight_color,
                                            ) {
                                                Ok(()) => {
                                                    self.invalidate_textures();
                                                    self.status_msg = Some(("Alan vurgulandı.".into(), false));
                                                }
                                                Err(e) => self.status_msg = Some((e, true)),
                                            }
                                        }
                                        ToolMode::Redact => {
                                            match self.ws.redact_area(self.current_page, rect) {
                                                Ok(()) => {
                                                    self.invalidate_textures();
                                                    self.status_msg = Some(("Seçili alan kalıcı olarak karartıldı.".into(), false));
                                                }
                                                Err(e) => self.status_msg = Some((e, true)),
                                            }
                                        }
                                        ToolMode::EditText => {
                                            self.command_modal = Some(CommandModal::TextBox {
                                                page_idx: self.current_page,
                                                norm_rect: rect,
                                                text: String::new(),
                                                font_size: 12.0,
                                                fill_white: true,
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
                                    if self.tool_mode == ToolMode::AddTextBox {
                                        self.command_modal = Some(CommandModal::TextBox {
                                            page_idx: self.current_page,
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
                                        self.command_modal = Some(CommandModal::StickyNote {
                                            page_idx: self.current_page,
                                            norm_pt: pt,
                                            content: String::new(),
                                        });
                                    }
                                }
                            }
                        }
                        ToolMode::PlaceImage => {
                            if self.pending_image_tex.is_none() {
                                if let Some(ref raw) = self.pending_image_bytes {
                                    if let Ok(img) = image::load_from_memory(raw) {
                                        let rgba = img.to_rgba8();
                                        let (iw, ih) = rgba.dimensions();
                                        self.pending_image_tex = Some(ctx.load_texture(
                                            "ap_pending_img",
                                            ColorImage::from_rgba_unmultiplied(
                                                [iw as usize, ih as usize],
                                                rgba.as_raw(),
                                            ),
                                            TextureOptions::LINEAR,
                                        ));
                                    }
                                }
                            }
                            let pr = self.pending_image_rect;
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
                            let handle_r = Rect::from_center_size(box_r.max, Vec2::splat(14.0));
                            ui.painter()
                                .rect_filled(handle_r, CornerRadius::same(3), pal.accent);

                            let h_resp = ui.interact(handle_r, Id::new("ap_img_resize"), Sense::drag());
                            if h_resp.hovered() || h_resp.dragged() {
                                ctx.set_cursor_icon(egui::CursorIcon::ResizeNwSe);
                            }
                            if h_resp.dragged() {
                                if let Some(p) = h_resp.interact_pointer_pos() {
                                    let n = norm_of(p);
                                    self.pending_image_rect[2] = (n[0]).max(pr[0] + 0.05);
                                    self.pending_image_rect[3] = (n[1]).max(pr[1] + 0.04);
                                }
                            } else {
                                let m_resp = ui.interact(box_r, Id::new("ap_img_move"), Sense::drag());
                                if m_resp.hovered() || m_resp.dragged() {
                                    ctx.set_cursor_icon(egui::CursorIcon::Grab);
                                }
                                if m_resp.dragged() {
                                    let d = m_resp.drag_delta();
                                    let dx = d.x / page_r.width();
                                    let dy = d.y / page_r.height();
                                    let w = pr[2] - pr[0];
                                    let h = pr[3] - pr[1];
                                    let nx0 = (pr[0] + dx).clamp(0.0, 1.0 - w);
                                    let ny0 = (pr[1] + dy).clamp(0.0, 1.0 - h);
                                    self.pending_image_rect = [nx0, ny0, nx0 + w, ny0 + h];
                                }
                            }
                        }
                    }
                });
            });
    }

    fn draw_drop_overlay(&self, ctx: &egui::Context, pal: &PressPalette) {
        let hovered = ctx.input(|i| !i.raw.hovered_files.is_empty());
        if !hovered {
            return;
        }
        let screen = ctx.screen_rect();
        let painter = ctx.layer_painter(egui::LayerId::new(
            Order::Foreground,
            Id::new("anvilpress_drop_overlay"),
        ));
        painter.rect_filled(
            screen,
            CornerRadius::ZERO,
            Color32::from_rgba_unmultiplied(12, 16, 28, 150),
        );
        let box_r = Rect::from_center_size(screen.center(), Vec2::new(360.0, 84.0));
        painter.rect_filled(box_r, CornerRadius::same(12), pal.accent);
        painter.rect_stroke(
            box_r,
            CornerRadius::same(12),
            Stroke::new(2.0_f32, Color32::WHITE),
            egui::StrokeKind::Inside,
        );
        let msg = if self.ws.is_open() {
            "PDF'yi mevcut belgeyle birleştirmek için bırakın"
        } else {
            "PDF dosyasını açmak için buraya bırakın"
        };
        painter.text(
            box_r.center(),
            Align2::CENTER_CENTER,
            msg,
            bold_font(13.5),
            Color32::WHITE,
        );
    }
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
    active: bool,
    enabled: bool,
    favorite: bool,
    toggle_fav: &mut Option<&'static str>,
    id: &'static str,
) -> bool {
    let w = ui.available_width();
    let (r, resp) = ui.allocate_exact_size(
        Vec2::new(w, 30.0),
        if enabled { Sense::click() } else { Sense::hover() },
    );
    let star_r = Rect::from_center_size(Pos2::new(r.max.x - 14.0, r.center().y), Vec2::splat(22.0));
    let star_resp = ui.interact(star_r, Id::new(("ap_fav", id, favorite)), Sense::click());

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
        ui.painter()
            .rect_filled(r, CornerRadius::same(6), pal.btn_hover_bg);
    }

    let fg = if !enabled {
        pal.text_muted.gamma_multiply(0.45)
    } else if active {
        pal.accent_bright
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
    enabled && resp.clicked()
}

fn read_rss_mb() -> f64 {
    memory_stats::memory_stats()
        .map(|m| m.physical_mem as f64 / (1024.0 * 1024.0))
        .unwrap_or(0.0)
}
