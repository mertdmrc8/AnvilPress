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

/// Windows Explorer çoklu seçimde her dosya için ayrı `--quick-convert` süreci başlattığında
/// ~260 ms içinde gelen tüm yolları tek bir toplu çark sürecinde birleştirir (v1.11.2+).
#[cfg(windows)]
fn aggregate_quick_convert_targets(initial: Vec<PathBuf>) -> Option<Vec<PathBuf>> {
    use std::ffi::OsStr;
    use std::io::Write;
    use std::os::windows::ffi::OsStrExt;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    const ERROR_ALREADY_EXISTS: u32 = 183;
    const WAIT_OBJECT_0: u32 = 0;
    const WAIT_ABANDONED: u32 = 0x0000_0080;
    const SYNCHRONIZE: u32 = 0x0010_0000;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateMutexW(
            lp_mutex_attributes: *mut std::ffi::c_void,
            b_initial_owner: i32,
            lp_name: *const u16,
        ) -> isize;
        fn OpenMutexW(dw_desired_access: u32, b_inherit_handle: i32, lp_name: *const u16) -> isize;
        fn WaitForSingleObject(h_handle: isize, dw_milliseconds: u32) -> u32;
        fn ReleaseMutex(h_mutex: isize) -> i32;
        fn GetLastError() -> u32;
        fn CloseHandle(h_object: isize) -> i32;
    }

    // Zaten 2+ dosya doğrudan geldiyse (ör. SendTo veya sürükle-bırak) gecikmeden aç
    if initial.len() > 1 {
        return Some(initial);
    }

    let to_wide = |s: &str| -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    };

    let queue_dir = std::env::temp_dir().join("AnvilPress_QuickConvert_Queue_v2");
    if std::fs::create_dir_all(&queue_dir).is_err() {
        return Some(initial);
    }

    let dir_lock_name = to_wide("Local\\AnvilPress_QuickConvert_DirLock_v2");
    let leader_name = to_wide("Local\\AnvilPress_QuickConvert_Leader_v2");
    let h_dir_lock = unsafe { CreateMutexW(std::ptr::null_mut(), 0, dir_lock_name.as_ptr()) };
    if h_dir_lock == 0 {
        return Some(initial);
    }

    let acquire_dir_lock = || -> bool {
        let rc = unsafe { WaitForSingleObject(h_dir_lock, 2500) };
        rc == WAIT_OBJECT_0 || rc == WAIT_ABANDONED
    };

    let write_own_queue_file = |paths: &[PathBuf]| {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        for attempt in 0..8u32 {
            let entry_path = queue_dir.join(format!(
                "q_{}_{}_{}.path",
                std::process::id(),
                nanos,
                attempt
            ));
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&entry_path)
            {
                for p in paths {
                    let _ = writeln!(f, "{}", p.to_string_lossy());
                }
                let _ = f.flush();
                break;
            }
        }
    };

    // Kritik bölge: lider seçimi ve süreç-bazlı kuyruk dosyası yazımı aynı DirLock altında yapılır.
    // Hiçbir zaman paylaşılan dosya truncate/silinmez -> create/truncate & 260ms sınır yarışı sıfır!
    let mut h_leader: isize = 0;
    let is_leader = if acquire_dir_lock() {
        let existing = unsafe { OpenMutexW(SYNCHRONIZE, 0, leader_name.as_ptr()) };
        if existing != 0 {
            // Aktif bir lider var: kendi benzersiz .path dosyamızı bırak ve çık
            write_own_queue_file(&initial);
            unsafe {
                CloseHandle(existing);
                ReleaseMutex(h_dir_lock);
            }
            false
        } else {
            let created = unsafe { CreateMutexW(std::ptr::null_mut(), 1, leader_name.as_ptr()) };
            let already = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
            write_own_queue_file(&initial);
            if created == 0 {
                unsafe {
                    ReleaseMutex(h_dir_lock);
                }
                unsafe {
                    CloseHandle(h_dir_lock);
                }
                return Some(initial);
            }
            if already {
                unsafe {
                    CloseHandle(created);
                    ReleaseMutex(h_dir_lock);
                }
                false
            } else {
                h_leader = created;
                unsafe {
                    ReleaseMutex(h_dir_lock);
                }
                true
            }
        }
    } else {
        unsafe {
            CloseHandle(h_dir_lock);
        }
        return Some(initial);
    };

    if !is_leader {
        unsafe {
            CloseHandle(h_dir_lock);
        }
        return None;
    }

    // Birincil süreç: kardeş Explorer süreçlerinin kuyruk dosyalarını bırakması için bekle
    std::thread::sleep(Duration::from_millis(260));

    let mut collected: Vec<PathBuf> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if acquire_dir_lock() {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&queue_dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("path"))
            .collect();
        entries.sort();
        for entry in entries {
            if let Ok(raw) = std::fs::read_to_string(&entry) {
                for line in raw.lines() {
                    // Başındaki boşluklar geçerli dosya/klasör yolunun parçası olabilir; yalnızca \r\n temizle!
                    let cleaned = line.trim_end_matches(['\r', '\n']);
                    if cleaned.is_empty() {
                        continue;
                    }
                    let key = cleaned.replace('/', "\\").to_ascii_lowercase();
                    if seen.insert(key) {
                        collected.push(PathBuf::from(cleaned));
                    }
                }
            }
            let _ = std::fs::remove_file(&entry);
        }
        // Lider mutex'ini DirLock'u bırakmadan ÖNCE kapat -> 260ms sınırındaki yeni süreç düşmez!
        unsafe {
            ReleaseMutex(h_leader);
            CloseHandle(h_leader);
            ReleaseMutex(h_dir_lock);
        }
    } else {
        unsafe {
            ReleaseMutex(h_leader);
            CloseHandle(h_leader);
        }
    }
    unsafe {
        CloseHandle(h_dir_lock);
    }

    if collected.is_empty() {
        Some(initial)
    } else {
        Some(collected)
    }
}

#[cfg(not(windows))]
fn aggregate_quick_convert_targets(initial: Vec<PathBuf>) -> Option<Vec<PathBuf>> {
    Some(initial)
}

fn main() -> eframe::Result<()> {
    win_chrome::init_aumid();
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if let Some(first) = args.first().and_then(|s| s.to_str()) {
        match first {
            "--quick-convert" => {
                let targets: Vec<PathBuf> = args.iter().skip(1).map(PathBuf::from).collect();
                if !targets.is_empty() {
                    if let Some(merged) = aggregate_quick_convert_targets(targets) {
                        return quick_wheel::run_quick_convert_wheel(merged);
                    }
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
    updater::cleanup_stale_update_installers();
    let startup_file = args.first().map(PathBuf::from);

    // `with_drag_and_drop(false)`: winit 0.30'un Windows OLE `IDropTarget::QueryInterface`
    // unimplemented!() FFI çökmesini önler; yerine `win_chrome::ensure_safe_file_drop_registered`
    // güvenli Win32 `WM_DROPFILES` sürükle-bırak işleyicisini kaydeder!
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(format!("AnvilPress v{}", updater::CURRENT_VERSION))
        .with_decorations(false)
        .with_inner_size([1340.0, 820.0])
        .with_min_inner_size([800.0, 470.0])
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
