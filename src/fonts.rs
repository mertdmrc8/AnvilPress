//! Windows sistem fontları (Segoe UI / Arial) yükleyicisi — her zaman güvenli yedek zincirli.

use std::path::PathBuf;
use std::sync::Arc;

use egui::{FontData, FontDefinitions, FontFamily};

pub fn init_system_fonts(ctx: &egui::Context) {
    let mut defs = FontDefinitions::default();
    let default_prop = defs
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();

    let windir = std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let fonts_dir = windir.join("Fonts");

    let regular_candidates = ["segoeui.ttf", "arial.ttf", "calibri.ttf", "tahoma.ttf"];
    let bold_candidates = ["segoeuib.ttf", "arialbd.ttf", "calibrib.ttf", "tahomabd.ttf"];

    if let Some(bytes) = load_first_existing(&fonts_dir, &regular_candidates) {
        defs.font_data.insert(
            "anvil_ui_regular".to_string(),
            Arc::new(FontData::from_owned(bytes)),
        );
        defs.families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, "anvil_ui_regular".to_string());
    }

    // `FontFamily::Name("bold")` her koşulda geçerli yedek zinciriyle bağlı olmalı (H9 panik koruması!)
    let mut bold_chain = default_prop;
    if defs.font_data.contains_key("anvil_ui_regular") {
        bold_chain.insert(0, "anvil_ui_regular".to_string());
    }
    if let Some(bytes) = load_first_existing(&fonts_dir, &bold_candidates) {
        defs.font_data.insert(
            "anvil_ui_bold".to_string(),
            Arc::new(FontData::from_owned(bytes)),
        );
        bold_chain.insert(0, "anvil_ui_bold".to_string());
    }
    defs.families
        .insert(FontFamily::Name("bold".into()), bold_chain);

    ctx.set_fonts(defs);
}

fn load_first_existing(dir: &PathBuf, names: &[&str]) -> Option<Vec<u8>> {
    for name in names {
        let p = dir.join(name);
        if let Ok(bytes) = std::fs::read(&p) {
            if bytes.len() > 4096 {
                return Some(bytes);
            }
        }
    }
    None
}
