//! Windows `.exe` içine `anvilpress.ico` uygulama simgesini gömer.

use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=installer/anvilpress.ico");
    println!("cargo:rerun-if-changed=assets/anvilpress_icon.png");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let ico = Path::new("installer/anvilpress.ico");
    if !ico.exists() {
        return;
    }

    let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR missing");
    let rc_path = Path::new(&out_dir).join("anvilpress_icon.rc");
    let abs_ico = std::fs::canonicalize(ico).unwrap_or_else(|_| ico.to_path_buf());
    let ico_escaped = abs_ico
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .replace('\\', "\\\\");
    std::fs::write(&rc_path, format!("1 ICON \"{}\"\n", ico_escaped))
        .expect("anvilpress_icon.rc yazılamadı");

    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_env == "gnu" {
        let obj_path = Path::new(&out_dir).join("anvilpress_icon.o");
        if Command::new("windres")
            .args([
                "-i",
                rc_path.to_str().unwrap(),
                "-o",
                obj_path.to_str().unwrap(),
            ])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
        {
            println!("cargo:rustc-link-arg={}", obj_path.display());
        }
    } else {
        let res_path = Path::new(&out_dir).join("anvilpress_icon.res");
        let rc_exe = find_rc_exe().unwrap_or_else(|| "rc.exe".to_string());
        if Command::new(rc_exe)
            .args([
                "/nologo",
                "/fo",
                res_path.to_str().unwrap(),
                rc_path.to_str().unwrap(),
            ])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
        {
            println!("cargo:rustc-link-arg={}", res_path.display());
        }
    }
}

fn find_rc_exe() -> Option<String> {
    let kits = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    if let Ok(entries) = std::fs::read_dir(kits) {
        let mut versions: Vec<_> = entries.flatten().map(|e| e.path()).collect();
        versions.sort();
        for v in versions.into_iter().rev() {
            let cand = v.join("x64").join("rc.exe");
            if cand.exists() {
                return Some(cand.to_string_lossy().to_string());
            }
        }
    }
    None
}
