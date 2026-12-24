//! AnvilPress baskı önizleme ve asenkron yazıcı listelemeli Windows yerel yazdırma motoru (`Ctrl+P`).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::pdf_engine::{extract_pages_from_slice, parse_page_range, PdfWorkspace};

static PRINT_TMP_SEQ: AtomicU64 = AtomicU64::new(1);
const STALE_PRINT_TEMP_AGE: Duration = Duration::from_secs(3600);

pub struct PrintState {
    pub open: bool,
    pub range_mode: PrintRangeMode,
    pub custom_range: String,
    pub copies: u32,
    pub preview_page_pos: usize,
    pub printers: Vec<String>,
    pub selected_printer: String,
    pub status_msg: Option<String>,
    pub printing: bool,
    printers_rx: Option<Receiver<Vec<String>>>,
    print_rx: Option<Receiver<Result<String, String>>>,
    printers_loaded: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrintRangeMode {
    All,
    Current,
    Custom,
}

impl Default for PrintState {
    fn default() -> Self {
        Self {
            open: false,
            range_mode: PrintRangeMode::All,
            custom_range: String::new(),
            copies: 1,
            preview_page_pos: 0,
            printers: vec!["Varsayılan Yazıcı".to_string()],
            selected_printer: "Varsayılan Yazıcı".to_string(),
            status_msg: None,
            printing: false,
            printers_rx: None,
            print_rx: None,
            printers_loaded: false,
        }
    }
}

impl PrintState {
    pub fn open_for_doc(&mut self, current_page: usize, ctx: &egui::Context) {
        self.open = true;
        self.preview_page_pos = 0;
        self.status_msg = None;
        if self.custom_range.is_empty() {
            self.custom_range = format!("{}", current_page + 1);
        }
        if !self.printers_loaded && self.printers_rx.is_none() && !cfg!(test) {
            let (tx, rx) = mpsc::channel();
            let c = ctx.clone();
            std::thread::spawn(move || {
                let list = enumerate_windows_printers();
                let _ = tx.send(list);
                c.request_repaint();
            });
            self.printers_rx = Some(rx);
        }
    }

    pub fn poll_printers(&mut self) {
        if let Some(ref rx) = self.printers_rx {
            if let Ok(list) = rx.try_recv() {
                self.printers = list;
                if !self.printers.contains(&self.selected_printer) {
                    self.selected_printer = self
                        .printers
                        .first()
                        .cloned()
                        .unwrap_or_else(|| "Varsayılan Yazıcı".to_string());
                }
                self.printers_loaded = true;
                self.printers_rx = None;
            }
        }
    }

    pub fn start_print_job_async(
        &mut self,
        data: Arc<Vec<u8>>,
        pages: Vec<usize>,
        ctx: &egui::Context,
    ) {
        if self.printing {
            return;
        }
        self.printing = true;
        self.status_msg = None;
        let printer = self.selected_printer.clone();
        let copies = self.copies;
        let (tx, rx) = mpsc::channel();
        let c = ctx.clone();
        std::thread::spawn(move || {
            let res = dispatch_print_bytes(&data, &pages, &printer, copies);
            let _ = tx.send(res);
            c.request_repaint();
        });
        self.print_rx = Some(rx);
    }

    pub fn poll_print_job(&mut self) -> Option<Result<String, String>> {
        let rx = self.print_rx.as_ref()?;
        match rx.try_recv() {
            Ok(res) => {
                self.printing = false;
                self.print_rx = None;
                Some(res)
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.printing = false;
                self.print_rx = None;
                Some(Err("Yazdırma işlemi beklenmedik şekilde sonlandı.".to_string()))
            }
            Err(mpsc::TryRecvError::Empty) => None,
        }
    }

    pub fn resolved_pages(&self, total: usize, current_page: usize) -> Result<Vec<usize>, String> {
        if total == 0 {
            return Err("Yazdırılacak sayfa yok.".to_string());
        }
        match self.range_mode {
            PrintRangeMode::All => Ok((0..total).collect()),
            PrintRangeMode::Current => Ok(vec![current_page.min(total - 1)]),
            PrintRangeMode::Custom => parse_page_range(&self.custom_range, total),
        }
    }
}

pub fn cleanup_stale_print_temps() {
    let dir = std::env::temp_dir();
    let now = SystemTime::now();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if name.starts_with("anvilpress_print_") && name.ends_with(".pdf") {
                    let is_stale = entry
                        .metadata()
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .and_then(|mtime| now.duration_since(mtime).ok())
                        .map(|age| age >= STALE_PRINT_TEMP_AGE)
                        .unwrap_or(false);
                    if is_stale {
                        let _ = std::fs::remove_file(entry.path());
                    }
                }
            }
        }
    }
}

pub fn enumerate_windows_printers() -> Vec<String> {
    #[cfg_attr(not(all(windows, not(test))), allow(unused_mut))]
    let mut out = vec!["Varsayılan Yazıcı".to_string()];
    #[cfg(all(windows, not(test)))]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        if let Ok(res) = std::process::Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "[Console]::OutputEncoding=[System.Text.Encoding]::UTF8; (Get-Printer -ErrorAction SilentlyContinue).Name",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        {
            if res.status.success() {
                for line in String::from_utf8_lossy(&res.stdout).lines() {
                    let name = line.trim();
                    if !name.is_empty() && !out.iter().any(|x| x == name) {
                        out.push(name.to_string());
                    }
                }
            }
        }
    }
    out
}

#[allow(dead_code)]
pub fn dispatch_print_job(
    ws: &PdfWorkspace,
    pages: &[usize],
    printer: &str,
    copies: u32,
) -> Result<String, String> {
    let Some(ref data) = ws.bytes else {
        return Err("Önce bir PDF açın.".to_string());
    };
    dispatch_print_bytes(data.as_slice(), pages, printer, copies)
}

pub fn dispatch_print_bytes(
    raw: &[u8],
    pages: &[usize],
    printer: &str,
    copies: u32,
) -> Result<String, String> {
    let pdf_bytes = extract_pages_from_slice(raw, pages)?;
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = PRINT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = std::env::temp_dir().join(format!(
        "anvilpress_print_{}_{}_{}.pdf",
        std::process::id(),
        ts,
        seq
    ));
    std::fs::write(&tmp, &pdf_bytes)
        .map_err(|e| format!("Yazdırma dosyası hazırlanamadı: {}", e))?;

    if is_anvilpress_default_pdf_app() {
        return match launch_fallback_pdf_print_viewer(&tmp) {
            Ok(viewer_name) => Ok(format!(
                "AnvilPress varsayılan PDF uygulaması olduğu için belge yazdırma için {} ile açıldı (Ctrl+P ile yazdırın).",
                viewer_name
            )),
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                Err(e)
            }
        };
    }

    let count = copies.clamp(1, 20);
    for i in 0..count {
        if let Err(err) = send_pdf_to_windows_printer(&tmp, printer) {
            if i == 0 {
                if let Ok(viewer_name) = launch_fallback_pdf_print_viewer(&tmp) {
                    return Ok(format!(
                        "Doğrudan PDF yazdırma komutu bulunamadı; belge {} ile açıldı (Ctrl+P ile yazdırın).",
                        viewer_name
                    ));
                }
                let _ = std::fs::remove_file(&tmp);
            }
            return Err(err);
        }
        if i + 1 < count {
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    Ok(format!("Yazdırma işi gönderildi ({} sayfa).", pages.len()))
}

fn is_anvilpress_default_pdf_app() -> bool {
    #[cfg(windows)]
    {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        const HKEY_CURRENT_USER: isize = 0x80000001u32 as isize;
        const KEY_READ: u32 = 0x20019;
        #[link(name = "advapi32")]
        extern "system" {
            fn RegOpenKeyExW(
                hkey: isize,
                lp_sub_key: *const u16,
                ul_options: u32,
                sam_desired: u32,
                phk_result: *mut isize,
            ) -> i32;
            fn RegQueryValueExW(
                hkey: isize,
                lp_value_name: *const u16,
                lp_reserved: *mut u32,
                lp_type: *mut u32,
                lp_data: *mut u8,
                lpcb_data: *mut u32,
            ) -> i32;
            fn RegCloseKey(hkey: isize) -> i32;
        }
        let to_w = |s: &str| {
            OsStr::new(s)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect::<Vec<u16>>()
        };
        let subkey = to_w(r"Software\Microsoft\Windows\CurrentVersion\Explorer\FileExts\.pdf\UserChoice");
        let val_name = to_w("ProgId");
        let mut hkey: isize = 0;
        let rc = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut hkey) };
        if rc != 0 {
            return false;
        }
        let mut buf = [0u16; 128];
        let mut cb = (buf.len() * 2) as u32;
        let mut ty = 0u32;
        let qrc = unsafe {
            RegQueryValueExW(
                hkey,
                val_name.as_ptr(),
                std::ptr::null_mut(),
                &mut ty,
                buf.as_mut_ptr() as *mut u8,
                &mut cb,
            )
        };
        unsafe {
            RegCloseKey(hkey);
        }
        if qrc != 0 {
            return false;
        }
        let wlen = (cb as usize / 2).min(buf.len());
        let prog_id = String::from_utf16_lossy(&buf[..wlen])
            .trim_end_matches('\0')
            .to_string();
        prog_id.eq_ignore_ascii_case("AnvilPress.PDF")
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn launch_fallback_pdf_print_viewer(pdf_path: &Path) -> Result<&'static str, String> {
    #[cfg(windows)]
    {
        let mut candidates: Vec<(&'static str, PathBuf)> = Vec::new();
        for env_key in ["ProgramFiles(x86)", "ProgramFiles", "LOCALAPPDATA"] {
            if let Some(root) = std::env::var_os(env_key) {
                let base = PathBuf::from(root);
                candidates.push((
                    "Microsoft Edge",
                    base.join("Microsoft").join("Edge").join("Application").join("msedge.exe"),
                ));
                candidates.push((
                    "Google Chrome",
                    base.join("Google").join("Chrome").join("Application").join("chrome.exe"),
                ));
            }
        }
        for (label, exe) in candidates {
            if exe.is_file() {
                if std::process::Command::new(&exe).arg(pdf_path).spawn().is_ok() {
                    return Ok(label);
                }
            }
        }
        Err(
            "Windows üzerinde kayıtlı bir PDF yazıcı işleyicisi veya yedek tarayıcı (Edge/Chrome) bulunamadı; PDF'yi kaydedip manuel yazdırabilirsiniz."
                .to_string(),
        )
    }
    #[cfg(not(windows))]
    {
        let _ = pdf_path;
        Err("Yedek yazdırma görüntüleyicisi bu platformda desteklenmiyor.".to_string())
    }
}

fn send_pdf_to_windows_printer(pdf_path: &Path, printer: &str) -> Result<(), String> {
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
        let to_w = |s: &str| {
            OsStr::new(s)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect::<Vec<u16>>()
        };

        let is_default = printer == "Varsayılan Yazıcı" || printer.trim().is_empty();
        let op = to_w(if is_default { "print" } else { "printto" });
        let file = to_w(&pdf_path.to_string_lossy());
        let params_str = format!("\"{}\"", printer.replace('"', ""));
        let params = to_w(&params_str);
        let rc = unsafe {
            ShellExecuteW(
                0,
                op.as_ptr(),
                file.as_ptr(),
                if is_default {
                    std::ptr::null()
                } else {
                    params.as_ptr()
                },
                std::ptr::null(),
                0,
            )
        };
        if rc > 32 {
            Ok(())
        } else {
            Err(
                "Windows üzerinde kayıtlı bir PDF yazıcı işleyicisi bulunamadı; PDF'yi kaydedip tarayıcıdan yazdırabilirsiniz."
                    .to_string(),
            )
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (pdf_path, printer);
        Ok(())
    }
}
