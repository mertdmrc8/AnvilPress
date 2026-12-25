//! GitHub Releases tabanlı, CDN önbellek atlatmalı (cache-busting) ve API kota sınırsız AnvilPress güncelleyici.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use semver::Version;

pub const GITHUB_OWNER: &str = "mertdmrc8";
pub const GITHUB_REPO: &str = "AnvilPress";
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

const MAX_INSTALLER_BYTES: u64 = 256 * 1024 * 1024;
const MIN_INSTALLER_BYTES: u64 = 100_000;
const ALLOWED_DOWNLOAD_PREFIX: &str =
    "https://github.com/mertdmrc8/AnvilPress/releases/download/";
static DL_SEQ: AtomicU64 = AtomicU64::new(1);

pub(crate) fn is_allowed_download_input_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix(ALLOWED_DOWNLOAD_PREFIX) else {
        return false;
    };
    if rest.is_empty()
        || url.bytes().any(|b| b <= 0x20 || b == 0x7F)
        || rest.contains('\\')
        || rest.contains('@')
        || rest.contains('?')
        || rest.contains('#')
    {
        return false;
    }
    let lower = rest.to_ascii_lowercase();
    if lower.contains("%2e") || lower.contains("%2f") || lower.contains("%5c") {
        return false;
    }
    // Tam olarak `<tag>/<dosya.exe>` (2 segment, `.` / `..` veya boş segment yok)
    let segments: Vec<&str> = rest.split('/').collect();
    if segments.len() != 2 {
        return false;
    }
    segments
        .iter()
        .all(|s| !s.is_empty() && *s != "." && *s != "..")
}

pub(crate) fn is_allowed_redirect_url(final_url: &str) -> bool {
    let Some(rest) = final_url.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    let host = authority.strip_suffix(":443").unwrap_or(authority);
    host.eq_ignore_ascii_case("github.com")
        || host.eq_ignore_ascii_case("objects.githubusercontent.com")
        || host.eq_ignore_ascii_case("release-assets.githubusercontent.com")
        || host.eq_ignore_ascii_case("github-releases.githubusercontent.com")
}

/// Önceki güncellemelerden `%TEMP%\AnvilPress_Updates` içinde kalan eski kurulum paketlerini temizler.
pub fn cleanup_stale_update_installers() {
    let dir = std::env::temp_dir().join("AnvilPress_Updates");
    let now = SystemTime::now();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if name.starts_with("AnvilPress_setup_") && name.ends_with(".exe") {
                    let is_stale = entry
                        .metadata()
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .and_then(|mtime| now.duration_since(mtime).ok())
                        .map(|age| age >= Duration::from_secs(3600))
                        .unwrap_or(false);
                    if is_stale {
                        let _ = std::fs::remove_file(entry.path());
                    }
                }
            }
        }
    }
}

pub(crate) fn verify_downloaded_size(
    downloaded: u64,
    expected_content_length: Option<u64>,
) -> Result<(), String> {
    if downloaded > MAX_INSTALLER_BYTES {
        return Err(
            "İndirilen kurulum dosyası maksimum boyut sınırını (256 MiB) aşıyor.".to_string(),
        );
    }
    if downloaded < MIN_INSTALLER_BYTES {
        return Err("İndirilen kurulum dosyası geçersiz boyutta.".to_string());
    }
    if let Some(expected) = expected_content_length {
        if expected > MAX_INSTALLER_BYTES {
            return Err(
                "Sunucu bildirilen kurulum boyutu maksimum sınırı (256 MiB) aşıyor.".to_string(),
            );
        }
        if downloaded != expected {
            return Err(format!(
                "Kurulum dosyası eksik indirildi ({} / {} bayt); güvenlik nedeniyle iptal edildi.",
                downloaded, expected
            ));
        }
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct ReleaseInfo {
    pub version: String,
    #[allow(dead_code)]
    pub html_url: String,
    pub download_url: Option<String>,
}

#[derive(Debug)]
pub enum UpdateEvent {
    UpToDate,
    Available(ReleaseInfo),
    Error(String),
    InstallStarted,
    InstallError(String),
}

fn build_https_agent() -> Result<ureq::Agent, String> {
    let tls = native_tls::TlsConnector::new()
        .map_err(|e| format!("TLS başlatılamadı: {}", e))?;
    Ok(ureq::AgentBuilder::new()
        .tls_connector(Arc::new(tls))
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(30))
        .build())
}

pub fn check_for_updates_async(tx: Sender<UpdateEvent>, ctx: egui::Context) {
    std::thread::spawn(move || {
        let ev = fetch_latest_release_event();
        let _ = tx.send(ev);
        ctx.request_repaint();
    });
}

pub fn fetch_latest_release_event() -> UpdateEvent {
    let agent = match build_https_agent() {
        Ok(a) => a,
        Err(e) => return UpdateEvent::Error(e),
    };
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let url = format!(
        "https://github.com/{}/{}/releases/latest?_={}",
        GITHUB_OWNER, GITHUB_REPO, ts
    );
    let ua = format!("AnvilPress/{}", CURRENT_VERSION);

    let resp = agent
        .head(&url)
        .set("User-Agent", &ua)
        .set("Cache-Control", "no-cache")
        .set("Pragma", "no-cache")
        .call();

    let final_url = match resp {
        Ok(r) => r.get_url().to_string(),
        Err(ureq::Error::Status(404, _)) => return UpdateEvent::UpToDate,
        Err(e) => return UpdateEvent::Error(format!("Bağlantı hatası: {}", e)),
    };
    let Some((_, tag_part)) = final_url.rsplit_once("/releases/tag/") else {
        return UpdateEvent::UpToDate;
    };
    let tag_name = tag_part
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    let clean_ver = tag_name.trim_start_matches('v').trim();
    let (Ok(cur), Ok(lat)) = (Version::parse(CURRENT_VERSION), Version::parse(clean_ver)) else {
        return UpdateEvent::UpToDate;
    };
    if lat <= cur {
        return UpdateEvent::UpToDate;
    }

    let setup_url = format!(
        "https://github.com/{}/{}/releases/download/{}/AnvilPress-Setup-{}.exe",
        GITHUB_OWNER, GITHUB_REPO, tag_name, tag_name
    );
    let dl = if agent.head(&setup_url).set("User-Agent", &ua).call().is_ok() {
        Some(setup_url)
    } else {
        None
    };

    UpdateEvent::Available(ReleaseInfo {
        version: lat.to_string(),
        html_url: final_url,
        download_url: dl,
    })
}

pub fn download_and_install_async(url: String, tx: Sender<UpdateEvent>, ctx: egui::Context) {
    std::thread::spawn(move || {
        if !is_allowed_download_input_url(&url) {
            let _ = tx.send(UpdateEvent::InstallError(
                "Güvenilmeyen güncelleme adresi reddedildi.".to_string(),
            ));
            ctx.request_repaint();
            return;
        }
        let agent = match build_https_agent() {
            Ok(a) => a,
            Err(e) => {
                let _ = tx.send(UpdateEvent::InstallError(e));
                ctx.request_repaint();
                return;
            }
        };
        let resp = match agent
            .get(&url)
            .set("User-Agent", &format!("AnvilPress/{}", CURRENT_VERSION))
            .call()
        {
            Ok(r) => r,
            Err(e) => {
                let _ = tx.send(UpdateEvent::InstallError(format!("İndirme hatası: {}", e)));
                ctx.request_repaint();
                return;
            }
        };
        if resp.status() != 200 {
            let _ = tx.send(UpdateEvent::InstallError(format!(
                "Güncelleme sunucusu beklenmeyen HTTP yanıtı döndürdü (HTTP {}).",
                resp.status()
            )));
            ctx.request_repaint();
            return;
        }
        let final_url = resp.get_url().to_string();
        if !is_allowed_redirect_url(&final_url) {
            let _ = tx.send(UpdateEvent::InstallError(
                "Güncelleme yönlendirmesi güvenilir GitHub alan adları dışında kaldı.".to_string(),
            ));
            ctx.request_repaint();
            return;
        }

        let expected_len: Option<u64> = resp
            .header("Content-Length")
            .and_then(|s| s.trim().parse::<u64>().ok());
        if let Some(exp) = expected_len {
            if exp > MAX_INSTALLER_BYTES {
                let _ = tx.send(UpdateEvent::InstallError(
                    "Güncelleme paketi 256 MiB güvenlik sınırını aşıyor.".to_string(),
                ));
                ctx.request_repaint();
                return;
            }
        }

        let dir = std::env::temp_dir().join("AnvilPress_Updates");
        if let Err(e) = std::fs::create_dir_all(&dir) {
            let _ = tx.send(UpdateEvent::InstallError(format!(
                "Güncelleme klasörü oluşturulamadı: {}",
                e
            )));
            ctx.request_repaint();
            return;
        }
        let seq = DL_SEQ.fetch_add(1, Ordering::Relaxed);
        let out: PathBuf = dir.join(format!("AnvilPress_setup_{}_{}.exe", std::process::id(), seq));

        let stream_res: Result<u64, String> = (|| {
            let mut file = std::fs::File::create(&out)
                .map_err(|e| format!("Kurulum dosyası oluşturulamadı: {}", e))?;
            let mut reader = resp.into_reader().take(MAX_INSTALLER_BYTES + 1);
            let mut buf = [0u8; 64 * 1024];
            let mut total: u64 = 0;
            let mut hdr = [0u8; 2];
            let mut hdr_len = 0usize;

            loop {
                let n = reader
                    .read(&mut buf)
                    .map_err(|e| format!("İndirme okuma hatası: {}", e))?;
                if n == 0 {
                    break;
                }
                if hdr_len < 2 {
                    let take = (2 - hdr_len).min(n);
                    hdr[hdr_len..hdr_len + take].copy_from_slice(&buf[..take]);
                    hdr_len += take;
                }
                total = total.saturating_add(n as u64);
                if total > MAX_INSTALLER_BYTES {
                    return Err("İndirilen kurulum dosyası maksimum boyut sınırını (256 MiB) aşıyor.".to_string());
                }
                file.write_all(&buf[..n])
                    .map_err(|e| format!("Kurulum dosyası yazılamadı: {}", e))?;
            }
            file.flush()
                .map_err(|e| format!("Kurulum dosyası tamamlanamadı: {}", e))?;
            file.sync_all()
                .map_err(|e| format!("Kurulum dosyası diske eşitlenemedi: {}", e))?;
            verify_downloaded_size(total, expected_len)?;
            if hdr_len < 2 || &hdr[..2] != b"MZ" {
                return Err("İndirilen dosya geçerli bir Windows kurulum paketi (PE/MZ) değil.".to_string());
            }
            Ok(total)
        })();

        if let Err(e) = stream_res {
            let _ = std::fs::remove_file(&out);
            let _ = tx.send(UpdateEvent::InstallError(e));
            ctx.request_repaint();
            return;
        }

        match launch_setup_elevated(&out) {
            Ok(()) => {
                let _ = tx.send(UpdateEvent::InstallStarted);
            }
            Err(e) => {
                let _ = std::fs::remove_file(&out);
                let _ = tx.send(UpdateEvent::InstallError(e));
            }
        }
        ctx.request_repaint();
    });
}

fn launch_setup_elevated(path: &PathBuf) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;

        #[link(name = "shell32")]
        extern "system" {
            fn ShellExecuteW(
                hwnd: isize,
                lp_operation: *const u16,
                lp_file: *const u16,
                lp_parameters: *const u16,
                lp_directory: *const u16,
                n_show_cmd: i32,
            ) -> isize;
        }
        let to_w = |s: &str| OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect::<Vec<u16>>();
        let op = to_w("runas");
        let file = to_w(&path.to_string_lossy());
        let params = to_w("/SILENT /CLOSEAPPLICATIONS");
        let res = unsafe {
            ShellExecuteW(
                0,
                op.as_ptr(),
                file.as_ptr(),
                params.as_ptr(),
                std::ptr::null(),
                1,
            )
        };
        if res > 32 {
            Ok(())
        } else {
            Err(format!("Kurulum başlatılamadı (kod: {}).", res))
        }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Ok(())
    }
}
