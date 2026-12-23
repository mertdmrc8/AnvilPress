//! AnvilPress — Saf Native Rust PDF görüntüleyici, düzenleyici ve dönüştürücü giriş noktası.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod converter;
mod fonts;
mod icons;
mod modals;
mod pdf_engine;
mod print;
mod settings;
mod theme;
mod updater;
mod win_chrome;

use std::path::PathBuf;
use std::sync::Arc;

use app::AnvilPressApp;

pub const PRESS_ICON_PNG: &[u8] = include_bytes!("../assets/anvilpress_icon.png");

fn load_window_icon() -> Option<Arc<egui::IconData>> {
    let img = image::load_from_memory(PRESS_ICON_PNG).ok()?.to_rgba8();
    let (w, h) = img.dimensions();
    Some(Arc::new(egui::IconData {
        rgba: img.into_raw(),
        width: w,
        height: h,
    }))
}

fn main() -> eframe::Result<()> {
    win_chrome::init_aumid();
    print::cleanup_stale_print_temps();
    let startup_file = std::env::args_os().nth(1).map(PathBuf::from);

    // `with_drag_and_drop(false)`: winit 0.30'un Windows OLE `IDropTarget::QueryInterface`
    // unimplemented!() FFI çökmesini önler; yerine `win_chrome::ensure_safe_file_drop_registered`
    // güvenli Win32 `WM_DROPFILES` sürükle-bırak işleyicisini kaydeder!
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(format!("AnvilPress v{}", updater::CURRENT_VERSION))
        .with_decorations(false)
        .with_inner_size([1340.0, 820.0])
        .with_min_inner_size([820.0, 540.0])
        .with_drag_and_drop(false);
    if let Some(icon) = load_window_icon() {
        viewport = viewport.with_icon(icon);
    }

    let options = eframe::NativeOptions {
        viewport,
        multisampling: 0,
        depth_buffer: 0,
        stencil_buffer: 0,
        ..Default::default()
    };

    eframe::run_native(
        "AnvilPress",
        options,
        Box::new(move |cc| Ok(Box::new(AnvilPressApp::new(&cc.egui_ctx, startup_file)))),
    )
}

#[cfg(test)]
mod tests;
