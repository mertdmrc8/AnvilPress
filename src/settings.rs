//! AnvilPress kalıcı ayarları (`%LOCALAPPDATA%\AnvilPress\settings.json`) —
//! atomik kayıt, Anvil Forge tema eşitleme ve son dosyalar entegrasyonu ile tam uyumlu.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::theme::ThemeMode;

static ATOMIC_SEQ: AtomicU64 = AtomicU64::new(1);
const MAX_SETTINGS_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PressSettings {
    pub theme: ThemeMode,
    pub auto_check_updates: bool,
    pub show_pages_panel: bool,
    pub show_tools_panel: bool,
    pub favorite_tools: Vec<String>,
    pub recent_files: Vec<String>,
    /// Hızlı Dönüştürme Çarkı: sabitlenen hedef profil anahtarı (`QuickTargetKind::as_settings_key`)
    pub quick_wheel_pinned_target: Option<String>,
    /// Hızlı Dönüştürme Çarkı: son kullanılan dönüştürme hedefi
    pub quick_wheel_last_target: Option<String>,
    /// Hızlı Dönüştürme Çarkı: JPEG kalitesi (70 / 85 / 95)
    pub quick_wheel_jpeg_quality: u8,
    /// Hızlı Dönüştürme Çarkı: PDF sıkıştırma ön ayarı (0=Yüksek, 1=Orta, 2=Küçük)
    pub quick_wheel_compress_preset: u8,
    /// Hızlı Dönüştürme Çarkı: çıktıları alt klasöre çıkar (`AnvilPress_Cikti/`)
    pub quick_wheel_use_subfolder: bool,
    /// Hızlı Dönüştürme Çarkı: alt klasör adı
    pub quick_wheel_subfolder_name: String,
}

impl Default for PressSettings {
    fn default() -> Self {
        Self {
            theme: ThemeMode::Dark,
            auto_check_updates: true,
            show_pages_panel: true,
            show_tools_panel: true,
            favorite_tools: vec!["merge".into(), "sign".into(), "highlight".into(), "ocr".into()],
            recent_files: Vec::new(),
            quick_wheel_pinned_target: None,
            quick_wheel_last_target: None,
            quick_wheel_jpeg_quality: 90,
            quick_wheel_compress_preset: 1,
            quick_wheel_use_subfolder: false,
            quick_wheel_subfolder_name: "AnvilPress_Cikti".to_string(),
        }
    }
}

pub fn local_app_data_root() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

pub(crate) fn write_file_atomic(target: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Klasör oluşturulamadı ({}): {}", parent.display(), e))?;
    }
    let seq = ATOMIC_SEQ.fetch_add(1, Ordering::Relaxed);
    let fname = target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("settings.json");
    let tmp = target.with_file_name(format!("{}.tmp.{}.{}", fname, std::process::id(), seq));

    let write_res: Result<(), String> = (|| {
        let mut f = File::create(&tmp)
            .map_err(|e| format!("Geçici dosya oluşturulamadı: {}", e))?;
        f.write_all(content.as_bytes())
            .map_err(|e| format!("Geçici dosya yazılamadı: {}", e))?;
        f.sync_all()
            .map_err(|e| format!("Geçici dosya diske eşitlenemedi: {}", e))?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }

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
        let src_w = to_w(&tmp);
        let dst_w = to_w(target);

        let mut last_err = 0u32;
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
                std::thread::sleep(std::time::Duration::from_millis(20 * (attempt as u64 + 1)));
                continue;
            }
            break;
        }
        let _ = fs::remove_file(&tmp);
        Err(format!("Atomik kayıt başarısız (Win32 hata kodu: {}).", last_err))
    }
    #[cfg(not(windows))]
    {
        fs::rename(&tmp, target).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("Atomik kayıt başarısız: {}", e)
        })
    }
}

impl PressSettings {
    pub fn config_path() -> PathBuf {
        local_app_data_root().join("AnvilPress").join("settings.json")
    }

    pub fn sanitize(&mut self) {
        if self.quick_wheel_jpeg_quality == 0 {
            self.quick_wheel_jpeg_quality = 90;
        } else {
            self.quick_wheel_jpeg_quality = self.quick_wheel_jpeg_quality.clamp(50, 100);
        }
        if self.quick_wheel_compress_preset > 2 {
            self.quick_wheel_compress_preset = 1;
        }
        self.quick_wheel_subfolder_name =
            crate::converter::sanitize_subfolder_name(&self.quick_wheel_subfolder_name);
        self.recent_files.truncate(20);
    }

    /// Alan-bazlı hataya dayanıklı JSON çözücü: tek bir bilinmeyen/bozuk alan (ör. `"theme":"Sepia"`
    /// veya taşan sayı) yalnızca o alanı varsayılana düşürür; `recent_files` ve diğer geçerli ayarlar korunur.
    pub fn from_json_str(raw: &str) -> Self {
        let stripped = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
        let mut out = Self::default();
        let Ok(serde_json::Value::Object(map)) =
            serde_json::from_str::<serde_json::Value>(stripped)
        else {
            out.sanitize();
            return out;
        };
        if let Some(v) = map.get("theme") {
            if let Ok(t) = serde_json::from_value::<ThemeMode>(v.clone()) {
                out.theme = t;
            }
        }
        if let Some(v) = map.get("auto_check_updates").and_then(|v| v.as_bool()) {
            out.auto_check_updates = v;
        }
        if let Some(v) = map.get("show_pages_panel").and_then(|v| v.as_bool()) {
            out.show_pages_panel = v;
        }
        if let Some(v) = map.get("show_tools_panel").and_then(|v| v.as_bool()) {
            out.show_tools_panel = v;
        }
        if let Some(v) = map.get("favorite_tools") {
            if let Ok(arr) = serde_json::from_value::<Vec<String>>(v.clone()) {
                out.favorite_tools = arr;
            }
        }
        if let Some(v) = map.get("recent_files") {
            if let Ok(arr) = serde_json::from_value::<Vec<String>>(v.clone()) {
                out.recent_files = arr;
            }
        }
        if let Some(v) = map.get("quick_wheel_pinned_target") {
            if let Ok(opt) = serde_json::from_value::<Option<String>>(v.clone()) {
                out.quick_wheel_pinned_target = opt;
            }
        }
        if let Some(v) = map.get("quick_wheel_last_target") {
            if let Ok(opt) = serde_json::from_value::<Option<String>>(v.clone()) {
                out.quick_wheel_last_target = opt;
            }
        }
        if let Some(v) = map.get("quick_wheel_jpeg_quality").and_then(|v| v.as_u64()) {
            out.quick_wheel_jpeg_quality = v.min(u8::MAX as u64) as u8;
        }
        if let Some(v) = map.get("quick_wheel_compress_preset").and_then(|v| v.as_u64()) {
            out.quick_wheel_compress_preset = v.min(u8::MAX as u64) as u8;
        }
        if let Some(v) = map.get("quick_wheel_use_subfolder").and_then(|v| v.as_bool()) {
            out.quick_wheel_use_subfolder = v;
        }
        if let Some(v) = map.get("quick_wheel_subfolder_name").and_then(|v| v.as_str()) {
            out.quick_wheel_subfolder_name = v.to_string();
        }
        out.sanitize();
        out
    }

    fn read_json_file_capped(path: &Path) -> Option<String> {
        let f = File::open(path).ok()?;
        let mut buf = Vec::new();
        f.take(MAX_SETTINGS_BYTES + 1).read_to_end(&mut buf).ok()?;
        if buf.len() as u64 > MAX_SETTINGS_BYTES {
            return None;
        }
        String::from_utf8(buf).ok()
    }

    pub fn load_from_path(path: &Path) -> Self {
        let Some(raw) = Self::read_json_file_capped(path) else {
            return Self::default();
        };
        let stripped = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
        if serde_json::from_str::<serde_json::Value>(stripped).is_err() {
            // Tamamen bozuk JSON dosyasını kaybetmemek için `.bak` yedeği al
            let bak = path.with_extension("json.bak");
            let _ = fs::copy(path, bak);
        }
        Self::from_json_str(&raw)
    }

    pub fn load() -> Self {
        Self::load_from_path(&Self::config_path())
    }

    /// Ana uygulama ayarlarını diske yazar; diskte eşzamanlı değişmiş olabilecek çark (`quick_wheel_*`)
    /// alanlarını okuyup koruyarak süreçler arası kayıp güncellemeyi (lost update) önler.
    pub fn save_main_to_path(&self, path: &Path) {
        let mut merged = self.clone();
        if path.is_file() {
            let disk = Self::load_from_path(path);
            merged.quick_wheel_pinned_target = disk.quick_wheel_pinned_target;
            merged.quick_wheel_last_target = disk.quick_wheel_last_target;
            merged.quick_wheel_jpeg_quality = disk.quick_wheel_jpeg_quality;
            merged.quick_wheel_compress_preset = disk.quick_wheel_compress_preset;
            merged.quick_wheel_use_subfolder = disk.quick_wheel_use_subfolder;
            merged.quick_wheel_subfolder_name = disk.quick_wheel_subfolder_name;
        }
        merged.sanitize();
        if let Ok(json) = serde_json::to_string_pretty(&merged) {
            let _ = write_file_atomic(path, &json);
        }
    }

    /// Yalnızca Hızlı Dönüştürme Çarkı (`quick_wheel_*`) tercihlerini diskteki güncel ayarların
    /// üzerine birleştirir; ana uygulamanın `recent_files` / `theme` / `favorite_tools` verilerini ASLA ezmez.
    pub fn save_wheel_only_to_path(&self, path: &Path) {
        let mut merged = if path.is_file() {
            Self::load_from_path(path)
        } else {
            self.clone()
        };
        merged.quick_wheel_pinned_target = self.quick_wheel_pinned_target.clone();
        merged.quick_wheel_last_target = self.quick_wheel_last_target.clone();
        merged.quick_wheel_jpeg_quality = self.quick_wheel_jpeg_quality;
        merged.quick_wheel_compress_preset = self.quick_wheel_compress_preset;
        merged.quick_wheel_use_subfolder = self.quick_wheel_use_subfolder;
        merged.quick_wheel_subfolder_name = self.quick_wheel_subfolder_name.clone();
        merged.sanitize();
        if let Ok(json) = serde_json::to_string_pretty(&merged) {
            let _ = write_file_atomic(path, &json);
        }
    }

    pub fn save(&self) {
        if cfg!(test) {
            return;
        }
        self.save_main_to_path(&Self::config_path());
    }

    pub fn save_wheel_settings(&self) {
        if cfg!(test) {
            return;
        }
        self.save_wheel_only_to_path(&Self::config_path());
    }

    pub fn push_recent(&mut self, path: &Path) {
        let s = path.to_string_lossy().to_string();
        let norm = s.replace('/', "\\").to_lowercase();
        self.recent_files
            .retain(|existing| existing.replace('/', "\\").to_lowercase() != norm);
        self.recent_files.insert(0, s);
        self.recent_files.truncate(20);
        self.save();
    }

    pub fn is_favorite(&self, id: &str) -> bool {
        self.favorite_tools.iter().any(|f| f == id)
    }

    pub fn toggle_favorite(&mut self, id: &str) -> bool {
        if let Some(pos) = self.favorite_tools.iter().position(|f| f == id) {
            self.favorite_tools.remove(pos);
            self.save();
            false
        } else {
            self.favorite_tools.push(id.to_string());
            self.save();
            true
        }
    }
}

/// Kullanıcı bazlı (`HKCU`) Windows varsayılan PDF uygulaması kayıt defteri girdisi.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DefaultAppRegEntry {
    pub subkey: String,
    pub value_name: String,
    pub value_data: String,
}

/// AnvilPress'i Windows'ta kullanıcı bazlı (UAC gerektirmeyen, resmi `HKCU` yollarıyla)
/// varsayılan PDF görüntüleyici olarak kaydetmek için gereken tüm kayıt defteri girdilerini üretir.
pub fn default_app_registry_entries(exe_path: &Path) -> Vec<DefaultAppRegEntry> {
    let exe = exe_path.to_string_lossy();
    let command = format!("\"{}\" \"%1\"", exe);
    let icon = format!("\"{}\",0", exe);
    vec![
        DefaultAppRegEntry {
            subkey: r"Software\Classes\AnvilPress.PDF".to_string(),
            value_name: String::new(),
            value_data: "AnvilPress PDF Belgesi".to_string(),
        },
        DefaultAppRegEntry {
            subkey: r"Software\Classes\AnvilPress.PDF\DefaultIcon".to_string(),
            value_name: String::new(),
            value_data: icon,
        },
        DefaultAppRegEntry {
            subkey: r"Software\Classes\AnvilPress.PDF\shell\open\command".to_string(),
            value_name: String::new(),
            value_data: command,
        },
        DefaultAppRegEntry {
            subkey: r"Software\Classes\.pdf\OpenWithProgids".to_string(),
            value_name: "AnvilPress.PDF".to_string(),
            value_data: String::new(),
        },
        DefaultAppRegEntry {
            subkey: r"Software\AnvilPress\Capabilities".to_string(),
            value_name: "ApplicationName".to_string(),
            value_data: "AnvilPress".to_string(),
        },
        DefaultAppRegEntry {
            subkey: r"Software\AnvilPress\Capabilities".to_string(),
            value_name: "ApplicationDescription".to_string(),
            value_data: "AnvilPress — Yerel PDF Görüntüleyici, Düzenleyici ve Dönüştürücü"
                .to_string(),
        },
        DefaultAppRegEntry {
            subkey: r"Software\AnvilPress\Capabilities\FileAssociations".to_string(),
            value_name: ".pdf".to_string(),
            value_data: "AnvilPress.PDF".to_string(),
        },
        DefaultAppRegEntry {
            subkey: r"Software\RegisteredApplications".to_string(),
            value_name: "AnvilPress".to_string(),
            value_data: r"Software\AnvilPress\Capabilities".to_string(),
        },
    ]
}

/// AnvilPress'i `HKCU` altına kaydeder ve Windows 10/11 resmi "Varsayılan Uygulamalar" ekranını açar.
#[cfg(windows)]
pub fn register_as_default_pdf_app() -> Result<(), String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    const HKEY_CURRENT_USER: isize = -2147483647_i32 as isize;
    const KEY_WRITE: u32 = 0x20006;
    const REG_SZ: u32 = 1;
    const SHCNE_ASSOCCHANGED: i32 = 0x0800_0000;
    const SHCNF_IDLIST: u32 = 0x0000;
    const SW_SHOWNORMAL: i32 = 1;

    #[link(name = "advapi32")]
    extern "system" {
        fn RegCreateKeyExW(
            hkey: isize,
            lp_sub_key: *const u16,
            reserved: u32,
            lp_class: *const u16,
            dw_options: u32,
            sam_desired: u32,
            lp_security_attributes: *const std::ffi::c_void,
            phk_result: *mut isize,
            lpdw_disposition: *mut u32,
        ) -> i32;
        fn RegSetValueExW(
            hkey: isize,
            lp_value_name: *const u16,
            reserved: u32,
            dw_type: u32,
            lp_data: *const u8,
            cb_data: u32,
        ) -> i32;
        fn RegCloseKey(hkey: isize) -> i32;
    }

    #[link(name = "shell32")]
    extern "system" {
        fn SHChangeNotify(
            w_event_id: i32,
            u_flags: u32,
            dw_item1: *const std::ffi::c_void,
            dw_item2: *const std::ffi::c_void,
        );
        fn ShellExecuteW(
            hwnd: isize,
            lp_operation: *const u16,
            lp_file: *const u16,
            lp_parameters: *const u16,
            lp_directory: *const u16,
            n_show_cmd: i32,
        ) -> isize;
    }

    let to_wide = |s: &str| -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    };

    let raw_exe = std::env::current_exe()
        .map_err(|e| format!("Uygulama yürütülebilir yolu alınamadı: {}", e))?;
    let exe_str = raw_exe.to_string_lossy();
    let exe = PathBuf::from(exe_str.strip_prefix(r"\\?\").unwrap_or(&exe_str));
    let entries = default_app_registry_entries(&exe);

    for entry in &entries {
        let w_sub = to_wide(&entry.subkey);
        let mut hkey: isize = 0;
        let rc = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                w_sub.as_ptr(),
                0,
                std::ptr::null(),
                0,
                KEY_WRITE,
                std::ptr::null(),
                &mut hkey,
                std::ptr::null_mut(),
            )
        };
        if rc != 0 {
            return Err(format!(
                "Kayıt defteri anahtarı oluşturulamadı ({}, kod: {}).",
                entry.subkey, rc
            ));
        }
        let w_name = if entry.value_name.is_empty() {
            None
        } else {
            Some(to_wide(&entry.value_name))
        };
        let name_ptr = w_name
            .as_ref()
            .map(|v| v.as_ptr())
            .unwrap_or(std::ptr::null());
        let w_data = to_wide(&entry.value_data);
        let rc_set = unsafe {
            RegSetValueExW(
                hkey,
                name_ptr,
                0,
                REG_SZ,
                w_data.as_ptr() as *const u8,
                (w_data.len() * 2) as u32,
            )
        };
        unsafe {
            RegCloseKey(hkey);
        }
        if rc_set != 0 {
            return Err(format!(
                "Kayıt defteri değeri yazılamadı ({}, kod: {}).",
                entry.subkey, rc_set
            ));
        }
    }

    unsafe {
        SHChangeNotify(
            SHCNE_ASSOCCHANGED,
            SHCNF_IDLIST,
            std::ptr::null(),
            std::ptr::null(),
        );
    }

    let w_open = to_wide("open");
    let w_uri = to_wide("ms-settings:defaultapps");
    unsafe {
        let _ = ShellExecuteW(
            0,
            w_open.as_ptr(),
            w_uri.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        );
    }

    Ok(())
}

#[cfg(not(windows))]
pub fn register_as_default_pdf_app() -> Result<(), String> {
    Err("Varsayılan PDF programı kaydı yalnızca Windows'ta desteklenir.".to_string())
}
