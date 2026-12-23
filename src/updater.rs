//! GitHub Releases tabanlı, CDN önbellek atlatmalı (cache-busting) ve API kota sınırsız AnvilPress güncelleyici.

use std::io::Read;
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
static DL_SEQ: AtomicU64 = AtomicU64::new(1);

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
        let mut bytes = Vec::with_capacity(6 * 1024 * 1024);
        if let Err(e) = resp
            .into_reader()
            .take(MAX_INSTALLER_BYTES + 1)
            .read_to_end(&mut bytes)
        {
            let _ = tx.send(UpdateEvent::InstallError(format!("Okuma hatası: {}", e)));
            ctx.request_repaint();
            return;
        }
        if bytes.len() < 100_000 || bytes.len() as u64 > MAX_INSTALLER_BYTES {
            let _ = tx.send(UpdateEvent::InstallError(
                "İndirilen kurulum dosyası geçersiz boyutta.".to_string(),
            ));
            ctx.request_repaint();
            return;
        }
        let dir = std::env::temp_dir().join("AnvilPress_Updates");
        let _ = std::fs::create_dir_all(&dir);
        let seq = DL_SEQ.fetch_add(1, Ordering::Relaxed);
        let out: PathBuf = dir.join(format!("AnvilPress_setup_{}_{}.exe", std::process::id(), seq));
        if let Err(e) = std::fs::write(&out, &bytes) {
            let _ = tx.send(UpdateEvent::InstallError(format!("Yazma hatası: {}", e)));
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
        let res = unsafe { ShellExecuteW(0, op.as_ptr(), file.as_ptr(), std::ptr::null(), std::ptr::null(), 1) };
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
