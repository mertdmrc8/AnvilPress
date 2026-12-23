//! Windows sistem fontları (`Segoe UI`, `Segoe UI Semibold` ve Windows 11 `Segoe Fluent Icons`)
//! ile sıfır ek yükle tam-piksel çizim yapılandırması.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use egui::{FontData, FontDefinitions, FontFamily};

static FLUENT_ICONS_LOADED: AtomicBool = AtomicBool::new(false);

pub fn has_fluent_icons() -> bool {
    FLUENT_ICONS_LOADED.load(Ordering::Relaxed)
}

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
    let bold_candidates = ["seguisb.ttf", "segoeuib.ttf", "arialbd.ttf", "calibrib.ttf", "tahomabd.ttf"];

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

    // Windows 11 Segoe Fluent Icons (yedek: Windows 10 Segoe MDL2 Assets)
    let mut loaded_icons = false;
    if let Some(bytes) = load_first_existing(&fonts_dir, &["SegoeIcons.ttf", "segmdl2.ttf"]) {
        defs.font_data.insert(
            "fluent_icons".to_string(),
            Arc::new(FontData::from_owned(bytes)),
        );
        defs.families.insert(
            FontFamily::Name("fluent_icons".into()),
            vec!["fluent_icons".to_string()],
        );
        loaded_icons = true;
    }
    FLUENT_ICONS_LOADED.store(loaded_icons, Ordering::Relaxed);

    ctx.set_fonts(defs);
    // Sıfır ek GPU/RAM maliyetiyle tam piksel hizalı, keskin 1px kenarlıklar ve metinler
    ctx.tessellation_options_mut(|opts| {
        opts.round_text_to_pixels = true;
        opts.round_line_segments_to_pixels = true;
        opts.round_rects_to_pixels = true;
        opts.feathering = true;
        opts.feathering_size_in_pixels = 0.65;
    });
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
