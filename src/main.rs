//! AnvilPress — Saf Native Rust PDF görüntüleyici, düzenleyici ve dönüştürücü giriş noktası.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod converter;
mod fonts;
mod icons;
mod modals;
mod pdf_engine;
mod print;
mod quick_wheel;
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
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if let Some(first) = args.first().and_then(|s| s.to_str()) {
        match first {
            "--quick-convert" => {
                let targets: Vec<PathBuf> = args.iter().skip(1).map(PathBuf::from).collect();
                if !targets.is_empty() {
                    return quick_wheel::run_quick_convert_wheel(targets);
                }
                return Ok(());
            }
            "--register-context-menu" => {
                let _ = win_chrome::register_desktop_context_menu();
                return Ok(());
            }
            "--unregister-context-menu" => {
                let _ = win_chrome::unregister_desktop_context_menu();
                return Ok(());
            }
            _ => {
                // Çoklu dosya sürükle-bırak veya Windows "Gönder" (SendTo) ile 2+ dosya gelirse
                // doğrudan toplu radyal dönüştürme çarkını aç!
                if args.len() >= 2 && !first.starts_with("--") {
                    let targets: Vec<PathBuf> = args.into_iter().map(PathBuf::from).collect();
                    return quick_wheel::run_quick_convert_wheel(targets);
                }
            }
        }
    }

    print::cleanup_stale_print_temps();
    let startup_file = args.first().map(PathBuf::from);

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
