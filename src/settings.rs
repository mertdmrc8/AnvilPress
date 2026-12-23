//! AnvilPress kalıcı ayarları (`%LOCALAPPDATA%\AnvilPress\settings.json`) —
//! atomik kayıt, Anvil Forge tema eşitleme ve son dosyalar entegrasyonu ile tam uyumlu.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::theme::ThemeMode;

static ATOMIC_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PressSettings {
    pub theme: ThemeMode,
    pub auto_check_updates: bool,
    pub show_pages_panel: bool,
    pub show_tools_panel: bool,
    pub favorite_tools: Vec<String>,
    pub recent_files: Vec<String>,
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
    let tmp = target.with_extension(format!("json.tmp.{}.{}", std::process::id(), seq));
    fs::write(&tmp, content)
        .map_err(|e| format!("Geçici dosya yazılamadı: {}", e))?;
    if fs::rename(&tmp, target).is_err() {
        let _ = fs::remove_file(target);
        if let Err(e2) = fs::rename(&tmp, target) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("Atomik kayıt başarısız: {}", e2));
        }
    }
    Ok(())
}

impl PressSettings {
    pub fn config_path() -> PathBuf {
        local_app_data_root().join("AnvilPress").join("settings.json")
    }

    pub fn load() -> Self {
        let p = Self::config_path();
        if let Ok(raw) = fs::read_to_string(&p) {
            if let Ok(parsed) = serde_json::from_str::<Self>(&raw) {
                return parsed;
            }
        }
        Self::default()
    }

    pub fn save(&self) {
        if cfg!(test) {
            return;
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = write_file_atomic(&Self::config_path(), &json);
        }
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
