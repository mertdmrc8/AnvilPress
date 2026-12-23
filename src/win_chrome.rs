//! Windows görev çubuğu AUMID, gömülü simge, Windows 11 DWM yuvarlatılmış köşeler
//! ve çerçevesiz 36px Fluent pencere kontrol düğmeleri (`−`, `□`/`❐`, `×`) + 8 yönlü boyutlandırma.

use egui::{Color32, Pos2, Rect, Sense, Stroke, Ui, Vec2};

#[cfg(windows)]
mod imp {
    use std::ffi::{c_void, OsStr};
    use std::os::windows::ffi::OsStrExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    type Hwnd = isize;
    type Hinstance = isize;
    type Hicon = isize;
    type Lparam = isize;
    type Wparam = usize;
    type Lresult = isize;

    const IMAGE_ICON: u32 = 1;
    const LR_DEFAULTSIZE: u32 = 0x0040;
    const LR_LOADFROMFILE: u32 = 0x0010;
    const WM_SETICON: u32 = 0x0080;
    const ICON_SMALL: Wparam = 0;
    const ICON_BIG: Wparam = 1;
    const GW_OWNER: u32 = 4;

    const DWMWA_USE_IMMERSIVE_DARK_MODE_OLD: u32 = 19;
    const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWA_BORDER_COLOR: u32 = 34;
    const DWMWA_CAPTION_COLOR: u32 = 35;
    const DWMWA_TEXT_COLOR: u32 = 36;
    const DWMWCP_ROUND: i32 = 2;

    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOZORDER: u32 = 0x0004;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_FRAMECHANGED: u32 = 0x0020;

    #[link(name = "shell32")]
    extern "system" {
        fn SetCurrentProcessExplicitAppUserModelID(app_id: *const u16) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> Hinstance;
    }

    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: Hwnd,
            dw_attribute: u32,
            pv_attribute: *const c_void,
            cb_attribute: u32,
        ) -> i32;
    }

    #[link(name = "user32")]
    extern "system" {
        fn EnumWindows(
            lp_enum_func: unsafe extern "system" fn(Hwnd, Lparam) -> i32,
            lparam: Lparam,
        ) -> i32;
        fn GetWindowThreadProcessId(hwnd: Hwnd, lpdw_process_id: *mut u32) -> u32;
        fn IsWindowVisible(hwnd: Hwnd) -> i32;
        fn GetWindow(hwnd: Hwnd, u_cmd: u32) -> Hwnd;
        fn SetWindowPos(
            hwnd: Hwnd,
            hwnd_insert_after: Hwnd,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            u_flags: u32,
        ) -> i32;
        fn LoadImageW(
            hinst: Hinstance,
            name: *const u16,
            img_type: u32,
            cx: i32,
            cy: i32,
            fu_load: u32,
        ) -> Hicon;
        fn SendMessageW(hwnd: Hwnd, msg: u32, wparam: Wparam, lparam: Lparam) -> Lresult;
    }

    static ICON_APPLIED: AtomicBool = AtomicBool::new(false);
    static LAST_FRAME_STATE: Mutex<Option<(u32, u32, u32, bool)>> = Mutex::new(None);

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
    }

    #[inline]
    fn rgb_to_colorref(rgb: [u8; 3]) -> u32 {
        (rgb[0] as u32) | ((rgb[1] as u32) << 8) | ((rgb[2] as u32) << 16)
    }

    pub fn init_aumid() {
        let wide = to_wide("mertdmrc8.AnvilPress");
        unsafe {
            let _ = SetCurrentProcessExplicitAppUserModelID(wide.as_ptr());
        }
    }

    struct FindState {
        pid: u32,
        primary: Hwnd,
        fallback: Hwnd,
    }

    unsafe extern "system" fn enum_proc(hwnd: Hwnd, lparam: Lparam) -> i32 {
        let st = &mut *(lparam as *mut FindState);
        let mut wpid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut wpid);
        if wpid == st.pid && IsWindowVisible(hwnd) != 0 {
            if st.fallback == 0 {
                st.fallback = hwnd;
            }
            if GetWindow(hwnd, GW_OWNER) == 0 {
                st.primary = hwnd;
                return 0;
            }
        }
        1
    }

    fn find_app_hwnd() -> Hwnd {
        let mut st = FindState {
            pid: std::process::id(),
            primary: 0,
            fallback: 0,
        };
        unsafe {
            EnumWindows(enum_proc, &mut st as *mut FindState as Lparam);
        }
        if st.primary != 0 {
            st.primary
        } else {
            st.fallback
        }
    }

    pub fn ensure_icon_applied() {
        if ICON_APPLIED.load(Ordering::Relaxed) {
            return;
        }
        let hwnd = find_app_hwnd();
        if hwnd == 0 {
            return;
        }
        unsafe {
            let hinst = GetModuleHandleW(std::ptr::null());
            let mut h_big = LoadImageW(hinst, 1usize as *const u16, IMAGE_ICON, 48, 48, LR_DEFAULTSIZE);
            let mut h_sm = LoadImageW(hinst, 1usize as *const u16, IMAGE_ICON, 16, 16, LR_DEFAULTSIZE);
            if h_big == 0 {
                if let Ok(exe) = std::env::current_exe() {
                    if let Some(dir) = exe.parent() {
                        let ico = dir.join("anvilpress.ico");
                        if ico.is_file() {
                            let w = to_wide(&ico.to_string_lossy());
                            h_big = LoadImageW(0, w.as_ptr(), IMAGE_ICON, 48, 48, LR_LOADFROMFILE);
                            h_sm = LoadImageW(0, w.as_ptr(), IMAGE_ICON, 16, 16, LR_LOADFROMFILE);
                        }
                    }
                }
            }
            if h_big != 0 {
                SendMessageW(hwnd, WM_SETICON, ICON_BIG, h_big);
            }
            if h_sm != 0 {
                SendMessageW(hwnd, WM_SETICON, ICON_SMALL, h_sm);
            }
        }
        ICON_APPLIED.store(true, Ordering::Relaxed);
    }

    pub fn sync_window_frame(caption_rgb: [u8; 3], text_rgb: [u8; 3], border_rgb: [u8; 3], dark: bool) {
        let cap = rgb_to_colorref(caption_rgb);
        let txt = rgb_to_colorref(text_rgb);
        let brd = rgb_to_colorref(border_rgb);
        let state = (cap, txt, brd, dark);
        if let Ok(guard) = LAST_FRAME_STATE.lock() {
            if *guard == Some(state) {
                return;
            }
        }
        let hwnd = find_app_hwnd();
        if hwnd == 0 {
            return;
        }
        let dark_val: i32 = if dark { 1 } else { 0 };
        let round_val: i32 = DWMWCP_ROUND;
        unsafe {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                &round_val as *const i32 as *const c_void,
                4,
            );
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &dark_val as *const i32 as *const c_void,
                4,
            );
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE_OLD,
                &dark_val as *const i32 as *const c_void,
                4,
            );
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_CAPTION_COLOR,
                &cap as *const u32 as *const c_void,
                4,
            );
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_TEXT_COLOR,
                &txt as *const u32 as *const c_void,
                4,
            );
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_BORDER_COLOR,
                &brd as *const u32 as *const c_void,
                4,
            );
            let _ = SetWindowPos(
                hwnd,
                0,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
        if let Ok(mut guard) = LAST_FRAME_STATE.lock() {
            *guard = Some(state);
        }
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn init_aumid() {}
    pub fn ensure_icon_applied() {}
    pub fn sync_window_frame(_: [u8; 3], _: [u8; 3], _: [u8; 3], _: bool) {}
}

pub use imp::{ensure_icon_applied, init_aumid, sync_window_frame};

pub fn draw_window_control_buttons(
    ui: &mut Ui,
    ctx: &egui::Context,
    fg_color: Color32,
    light_top: bool,
    is_maximized: bool,
) -> Rect {
    let hover_bg = if light_top {
        Color32::from_rgba_unmultiplied(15, 23, 42, 18)
    } else {
        Color32::from_rgba_unmultiplied(255, 255, 255, 28)
    };
    let close_hover = Color32::from_rgb(196, 43, 28);
    let btn_sz = Vec2::new(38.0, 36.0);

    let (r_close, resp_close) = ui.allocate_exact_size(btn_sz, Sense::click());
    if resp_close.hovered() {
        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
        ui.painter().rect_filled(r_close, 0.0, close_hover);
    }
    let close_col = if resp_close.hovered() {
        Color32::WHITE
    } else {
        fg_color
    };
    let cc = r_close.center();
    let d = 4.5_f32;
    ui.painter()
        .line_segment([Pos2::new(cc.x - d, cc.y - d), Pos2::new(cc.x + d, cc.y + d)], Stroke::new(1.3_f32, close_col));
    ui.painter()
        .line_segment([Pos2::new(cc.x + d, cc.y - d), Pos2::new(cc.x - d, cc.y + d)], Stroke::new(1.3_f32, close_col));
    if resp_close.on_hover_text("Kapat").clicked() {
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    let (r_max, resp_max) = ui.allocate_exact_size(btn_sz, Sense::click());
    if resp_max.hovered() {
        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
        ui.painter().rect_filled(r_max, 0.0, hover_bg);
    }
    let mc = r_max.center();
    if is_maximized {
        let back = Rect::from_min_size(Pos2::new(mc.x - 2.5, mc.y - 4.5), Vec2::splat(7.0));
        ui.painter()
            .rect_stroke(back, 0.0, Stroke::new(1.2_f32, fg_color), egui::StrokeKind::Inside);
        let front = Rect::from_min_size(Pos2::new(mc.x - 4.5, mc.y - 2.5), Vec2::splat(7.0));
        ui.painter()
            .rect_stroke(front, 0.0, Stroke::new(1.2_f32, fg_color), egui::StrokeKind::Inside);
    } else {
        let sq = Rect::from_center_size(mc, Vec2::splat(9.0));
        ui.painter()
            .rect_stroke(sq, 0.0, Stroke::new(1.2_f32, fg_color), egui::StrokeKind::Inside);
    }
    let max_tip = if is_maximized {
        "Önceki Boyut"
    } else {
        "Ekranı Kapla"
    };
    if resp_max.on_hover_text(max_tip).clicked() {
        ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!is_maximized));
    }

    let (r_min, resp_min) = ui.allocate_exact_size(btn_sz, Sense::click());
    if resp_min.hovered() {
        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
        ui.painter().rect_filled(r_min, 0.0, hover_bg);
    }
    let nc = r_min.center();
    ui.painter().line_segment(
        [Pos2::new(nc.x - 5.0, nc.y), Pos2::new(nc.x + 5.0, nc.y)],
        Stroke::new(1.3_f32, fg_color),
    );
    if resp_min.on_hover_text("Simge Durumuna Küçült").clicked() {
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
    }

    r_min.union(r_max).union(r_close)
}

pub fn handle_borderless_window_resize(ctx: &egui::Context) {
    let is_max = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
    if is_max {
        return;
    }
    let screen = ctx.screen_rect();
    let Some(pos) = ctx.input(|i| i.pointer.hover_pos()) else {
        return;
    };
    if pos.x >= screen.max.x - 114.0 && pos.y <= screen.min.y + 36.0 {
        return;
    }
    let m = 5.0_f32;
    let left = pos.x <= screen.min.x + m;
    let right = pos.x >= screen.max.x - m;
    let top = pos.y <= screen.min.y + m;
    let bottom = pos.y >= screen.max.y - m;
    let dir = match (left, right, top, bottom) {
        (true, _, true, _) => Some(egui::ResizeDirection::NorthWest),
        (_, true, true, _) => Some(egui::ResizeDirection::NorthEast),
        (true, _, _, true) => Some(egui::ResizeDirection::SouthWest),
        (_, true, _, true) => Some(egui::ResizeDirection::SouthEast),
        (true, _, _, _) => Some(egui::ResizeDirection::West),
        (_, true, _, _) => Some(egui::ResizeDirection::East),
        (_, _, true, _) => Some(egui::ResizeDirection::North),
        (_, _, _, true) => Some(egui::ResizeDirection::South),
        _ => None,
    };
    let Some(d) = dir else {
        return;
    };
    let icon = match d {
        egui::ResizeDirection::North | egui::ResizeDirection::South => egui::CursorIcon::ResizeVertical,
        egui::ResizeDirection::East | egui::ResizeDirection::West => egui::CursorIcon::ResizeHorizontal,
        egui::ResizeDirection::NorthWest | egui::ResizeDirection::SouthEast => egui::CursorIcon::ResizeNwSe,
        egui::ResizeDirection::NorthEast | egui::ResizeDirection::SouthWest => egui::CursorIcon::ResizeNeSw,
    };
    ctx.set_cursor_icon(icon);
    if ctx.input(|i| i.pointer.primary_pressed()) {
        ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(d));
    }
}
