//! AnvilPress baskı önizleme ve asenkron yazıcı listelemeli Windows yerel yazdırma motoru (`Ctrl+P`).

use std::path::Path;
use std::sync::mpsc::{self, Receiver};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::pdf_engine::{parse_page_range, PdfWorkspace};

pub struct PrintState {
    pub open: bool,
    pub range_mode: PrintRangeMode,
    pub custom_range: String,
    pub copies: u32,
    pub preview_page_pos: usize,
    pub printers: Vec<String>,
    pub selected_printer: String,
    pub status_msg: Option<String>,
    printers_rx: Option<Receiver<Vec<String>>>,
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
            printers_rx: None,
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
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if name.starts_with("anvilpress_print_") && name.ends_with(".pdf") {
                    let _ = std::fs::remove_file(entry.path());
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

pub fn dispatch_print_job(
    ws: &PdfWorkspace,
    pages: &[usize],
    printer: &str,
    copies: u32,
) -> Result<(), String> {
    let pdf_bytes = ws.extract_pages_bytes(pages)?;
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let tmp = std::env::temp_dir().join(format!(
        "anvilpress_print_{}_{}.pdf",
        std::process::id(),
        ts
    ));
    std::fs::write(&tmp, &pdf_bytes)
        .map_err(|e| format!("Yazdırma dosyası hazırlanamadı: {}", e))?;

    let count = copies.clamp(1, 20);
    for i in 0..count {
        send_pdf_to_windows_printer(&tmp, printer)?;
        if i + 1 < count {
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
    }
    Ok(())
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
