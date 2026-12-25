//! Windows görev çubuğu AUMID, gömülü simge, Windows 11 DWM yuvarlatılmış köşeler,
//! güvenli Win32 `WM_DROPFILES` sürükle-bırak işleyicisi (`winit` OLE `QueryInterface` çökmesine karşı!)
//! ve çerçevesiz 36px Fluent pencere kontrol düğmeleri (`−`, `□`/`❐`, `×`) + 8 yönlü boyutlandırma.

use egui::{Color32, Pos2, Rect, Sense, Stroke, Ui, Vec2};

#[cfg(windows)]
mod imp {
    use std::ffi::{c_void, OsStr, OsString};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
    use std::sync::{Mutex, OnceLock};

    type Hwnd = isize;
    type Hinstance = isize;
    type Hicon = isize;
    type Hdrop = isize;
    type Lparam = isize;
    type Wparam = usize;
    type Lresult = isize;
    type WndProc = unsafe extern "system" fn(Hwnd, u32, Wparam, Lparam) -> Lresult;

    const IMAGE_ICON: u32 = 1;
    const LR_DEFAULTSIZE: u32 = 0x0040;
    const LR_LOADFROMFILE: u32 = 0x0010;
    const LR_SHARED: u32 = 0x8000;
    const WM_SETICON: u32 = 0x0080;
    const WM_DROPFILES: u32 = 0x0233;
    const WM_COPYDATA: u32 = 0x004A;
    const WM_COPYGLOBALDATA: u32 = 0x0049;
    const MSGFLT_ALLOW: u32 = 1;
    const GWLP_WNDPROC: i32 = -4;
    const ICON_SMALL: Wparam = 0;
    const ICON_BIG: Wparam = 1;
    const GW_OWNER: u32 = 4;

    const DWMWA_USE_IMMERSIVE_DARK_MODE_OLD: u32 = 19;
    const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWA_BORDER_COLOR: u32 = 34;
    const DWMWA_CAPTION_COLOR: u32 = 35;
    const DWMWA_TEXT_COLOR: u32 = 36;
    const DWMWCP_DONOTROUND: i32 = 1;
    const DWMWCP_ROUND: i32 = 2;
    const DWMWA_COLOR_NONE: u32 = 0xFFFFFFFE;
    const MONITOR_DEFAULTTONEAREST: u32 = 2;

    const HKEY_CURRENT_USER: isize = 0x80000001u32 as isize;
    const HKEY_LOCAL_MACHINE: isize = 0x80000002u32 as isize;
    const KEY_READ: u32 = 0x20019;
    const KEY_WRITE: u32 = 0x20006;
    const REG_SZ: u32 = 1;
    const SHCNE_ASSOCCHANGED: i32 = 0x08000000;
    const SHCNF_IDLIST: u32 = 0x0000;
    const SW_SHOWNORMAL: i32 = 1;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct WinRect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[repr(C)]
    struct MonitorInfo {
        cb_size: u32,
        rc_monitor: WinRect,
        rc_work: WinRect,
        dw_flags: u32,
    }

    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOZORDER: u32 = 0x0004;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_FRAMECHANGED: u32 = 0x0020;

    #[link(name = "shell32")]
    extern "system" {
        fn SetCurrentProcessExplicitAppUserModelID(app_id: *const u16) -> i32;
        fn DragAcceptFiles(hwnd: Hwnd, accept: i32);
        fn DragQueryFileW(hdrop: Hdrop, i_file: u32, lpsz_file: *mut u16, cch: u32) -> u32;
        fn DragFinish(hdrop: Hdrop);
        fn SHChangeNotify(w_event_id: i32, u_flags: u32, dw_item1: *const c_void, dw_item2: *const c_void);
        fn ShellExecuteW(
            hwnd: Hwnd,
            lp_operation: *const u16,
            lp_file: *const u16,
            lp_parameters: *const u16,
            lp_directory: *const u16,
            n_show_cmd: i32,
        ) -> isize;
        fn ILCreateFromPathW(psz_path: *const u16) -> *mut c_void;
        fn SHOpenFolderAndSelectItems(
            pidl_folder: *const c_void,
            cidl: u32,
            apidl: *const *const c_void,
            dw_flags: u32,
        ) -> i32;
        fn ILFree(pidl: *mut c_void);
    }

    #[link(name = "ole32")]
    extern "system" {
        fn CoInitializeEx(pv_reserved: *mut c_void, dw_co_init: u32) -> i32;
        fn CoUninitialize();
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn RegCreateKeyExW(
            hkey: isize,
            lp_sub_key: *const u16,
            reserved: u32,
            lp_class: *const u16,
            dw_options: u32,
            sam_desired: u32,
            lp_security_attributes: *const c_void,
            phk_result: *mut isize,
            lpdw_disposition: *mut u32,
        ) -> i32;
        fn RegOpenKeyExW(
            hkey: isize,
            lp_sub_key: *const u16,
            ul_options: u32,
            sam_desired: u32,
            phk_result: *mut isize,
        ) -> i32;
        fn RegSetValueExW(
            hkey: isize,
            lp_value_name: *const u16,
            reserved: u32,
            dw_type: u32,
            lp_data: *const u8,
            cb_data: u32,
        ) -> i32;
        fn RegDeleteTreeW(hkey: isize, lp_sub_key: *const u16) -> i32;
        fn RegCloseKey(hkey: isize) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> Hinstance;
        fn GetProcAddress(hmodule: Hinstance, lp_proc_name: *const u8) -> *const c_void;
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
        fn ChangeWindowMessageFilterEx(
            hwnd: Hwnd,
            message: u32,
            action: u32,
            change_filter: *mut c_void,
        ) -> i32;
        fn GetWindowLongPtrW(hwnd: Hwnd, index: i32) -> isize;
        fn SetWindowLongPtrW(hwnd: Hwnd, index: i32, new_long: isize) -> isize;
        fn CallWindowProcW(
            prev_func: WndProc,
            hwnd: Hwnd,
            msg: u32,
            wparam: Wparam,
            lparam: Lparam,
        ) -> Lresult;
        fn DefWindowProcW(hwnd: Hwnd, msg: u32, wparam: Wparam, lparam: Lparam) -> Lresult;
        fn GetCursorPos(lp_point: *mut Point) -> i32;
        fn MonitorFromPoint(pt: Point, dw_flags: u32) -> isize;
        fn GetMonitorInfoW(hmonitor: isize, lpmi: *mut MonitorInfo) -> i32;
    }

    static ICON_APPLIED: AtomicBool = AtomicBool::new(false);
    static LAST_FRAME_STATE: Mutex<Option<(u32, u32, u32, bool)>> = Mutex::new(None);
    static DROP_HOOKED_HWND: AtomicIsize = AtomicIsize::new(0);
    static PREV_WNDPROC: AtomicIsize = AtomicIsize::new(0);
    static DROP_QUEUE: OnceLock<Mutex<Vec<PathBuf>>> = OnceLock::new();
    static DROP_CTX: OnceLock<Mutex<Option<egui::Context>>> = OnceLock::new();

    fn drop_queue() -> &'static Mutex<Vec<PathBuf>> {
        DROP_QUEUE.get_or_init(|| Mutex::new(Vec::new()))
    }

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
    }

    #[inline]
    fn rgb_to_colorref(rgb: [u8; 3]) -> u32 {
        (rgb[0] as u32) | ((rgb[1] as u32) << 8) | ((rgb[2] as u32) << 16)
    }

    pub fn init_aumid() {
        unsafe {
            // Windows 10/11 Per-Monitor-V2 DPI farkındalığı (sıfır ek yük).
            let u32_w = to_wide("user32.dll");
            let u32_mod = GetModuleHandleW(u32_w.as_ptr());
            if u32_mod != 0 {
                let p = GetProcAddress(u32_mod, b"SetProcessDpiAwarenessContext\0".as_ptr());
                if !p.is_null() {
                    let f: unsafe extern "system" fn(isize) -> i32 = std::mem::transmute(p);
                    let _ = f(-4isize); // DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2
                }
            }
        }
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

    unsafe extern "system" fn drop_subclass_proc(
        hwnd: Hwnd,
        msg: u32,
        wparam: Wparam,
        lparam: Lparam,
    ) -> Lresult {
        if msg == WM_DROPFILES {
            let hdrop = wparam as Hdrop;
            let count = DragQueryFileW(hdrop, u32::MAX, std::ptr::null_mut(), 0);
            let mut paths = Vec::with_capacity(count as usize);
            for i in 0..count {
                let len = DragQueryFileW(hdrop, i, std::ptr::null_mut(), 0);
                if len > 0 {
                    let mut buf = vec![0u16; (len + 1) as usize];
                    let got = DragQueryFileW(hdrop, i, buf.as_mut_ptr(), len + 1);
                    if got > 0 {
                        let os = OsString::from_wide(&buf[..got as usize]);
                        paths.push(PathBuf::from(os));
                    }
                }
            }
            DragFinish(hdrop);
            if !paths.is_empty() {
                if let Ok(mut q) = drop_queue().lock() {
                    q.extend(paths);
                }
                if let Some(m) = DROP_CTX.get() {
                    if let Ok(g) = m.lock() {
                        if let Some(ref c) = *g {
                            c.request_repaint();
                        }
                    }
                }
            }
            return 0;
        }
        let prev = PREV_WNDPROC.load(Ordering::Acquire);
        let self_fn = drop_subclass_proc as *const () as isize;
        if prev != 0 && prev != self_fn {
            let func: WndProc = std::mem::transmute(prev);
            CallWindowProcW(func, hwnd, msg, wparam, lparam)
        } else {
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
    }

    /// Güvenli Win32 `WM_DROPFILES` kancasını kurar (`winit`'in çöken OLE `QueryInterface` yolunu tamamen devre dışı bırakır).
    pub fn ensure_safe_file_drop_registered(ctx: &egui::Context) {
        let cell = DROP_CTX.get_or_init(|| Mutex::new(None));
        if let Ok(mut g) = cell.lock() {
            if g.is_none() {
                *g = Some(ctx.clone());
            }
        }
        if DROP_HOOKED_HWND.load(Ordering::Relaxed) != 0 {
            return;
        }
        let hwnd = find_app_hwnd();
        if hwnd == 0 {
            return;
        }
        unsafe {
            ChangeWindowMessageFilterEx(hwnd, WM_DROPFILES, MSGFLT_ALLOW, std::ptr::null_mut());
            ChangeWindowMessageFilterEx(hwnd, WM_COPYDATA, MSGFLT_ALLOW, std::ptr::null_mut());
            ChangeWindowMessageFilterEx(hwnd, WM_COPYGLOBALDATA, MSGFLT_ALLOW, std::ptr::null_mut());
            DragAcceptFiles(hwnd, 1);
            let self_fn = drop_subclass_proc as *const () as isize;
            let cur = GetWindowLongPtrW(hwnd, GWLP_WNDPROC);
            if cur == self_fn {
                DROP_HOOKED_HWND.store(hwnd, Ordering::Relaxed);
                return;
            }
            if cur != 0 {
                PREV_WNDPROC.store(cur, Ordering::Release);
            }
            let prev = SetWindowLongPtrW(hwnd, GWLP_WNDPROC, self_fn);
            if prev != 0 && prev != self_fn {
                PREV_WNDPROC.store(prev, Ordering::Release);
                DROP_HOOKED_HWND.store(hwnd, Ordering::Relaxed);
            }
        }
    }

    pub fn take_dropped_files() -> Vec<PathBuf> {
        if let Ok(mut q) = drop_queue().lock() {
            std::mem::take(&mut *q)
        } else {
            Vec::new()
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
            let mut h_big = LoadImageW(
                hinst,
                1usize as *const u16,
                IMAGE_ICON,
                48,
                48,
                LR_DEFAULTSIZE | LR_SHARED,
            );
            let mut h_sm = LoadImageW(
                hinst,
                1usize as *const u16,
                IMAGE_ICON,
                16,
                16,
                LR_DEFAULTSIZE | LR_SHARED,
            );
            if h_big == 0 {
                if let Ok(exe) = std::env::current_exe() {
                    if let Some(dir) = exe.parent() {
                        let ico = dir.join("anvilpress.ico");
                        if ico.is_file() {
                            let w = to_wide(&ico.to_string_lossy());
                            h_big = LoadImageW(0, w.as_ptr(), IMAGE_ICON, 48, 48, LR_LOADFROMFILE);
                            if h_sm == 0 {
                                h_sm = LoadImageW(0, w.as_ptr(), IMAGE_ICON, 16, 16, LR_LOADFROMFILE);
                            }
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

    /// Şeffaf dairesel çark penceresinde Windows 11 kare dış çerçevesini / gölge kenarlığını kapatır.
    pub fn prepare_transparent_wheel_window() {
        let hwnd = find_app_hwnd();
        if hwnd == 0 {
            return;
        }
        let no_round: i32 = DWMWCP_DONOTROUND;
        let no_border: u32 = DWMWA_COLOR_NONE;
        unsafe {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                &no_round as *const i32 as *const c_void,
                4,
            );
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_BORDER_COLOR,
                &no_border as *const u32 as *const c_void,
                4,
            );
        }
    }

    fn enable_per_monitor_dpi_v2() {
        unsafe {
            let u32_w = to_wide("user32.dll");
            let u32_mod = GetModuleHandleW(u32_w.as_ptr());
            if u32_mod != 0 {
                let p = GetProcAddress(u32_mod, b"SetProcessDpiAwarenessContext\0".as_ptr());
                if !p.is_null() {
                    let f: unsafe extern "system" fn(*mut c_void) -> i32 = std::mem::transmute(p);
                    // DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 = ((DPI_AWARENESS_CONTEXT)-4)
                    let _ = f((-4isize) as *mut c_void);
                }
            }
        }
    }

    fn system_dpi_scale() -> f32 {
        unsafe {
            let u32_w = to_wide("user32.dll");
            let u32_mod = GetModuleHandleW(u32_w.as_ptr());
            if u32_mod != 0 {
                let p = GetProcAddress(u32_mod, b"GetDpiForSystem\0".as_ptr());
                if !p.is_null() {
                    let f: unsafe extern "system" fn() -> u32 = std::mem::transmute(p);
                    let dpi = f();
                    if dpi >= 96 {
                        return dpi as f32 / 96.0;
                    }
                }
            }
        }
        1.0
    }

    fn monitor_dpi_scale(hmon: isize) -> f32 {
        #[link(name = "kernel32")]
        extern "system" {
            fn LoadLibraryW(lp_lib_file_name: *const u16) -> isize;
        }
        if hmon != 0 {
            unsafe {
                let shcore_w = to_wide("shcore.dll");
                let shcore_mod = LoadLibraryW(shcore_w.as_ptr());
                if shcore_mod != 0 {
                    let p = GetProcAddress(shcore_mod, b"GetDpiForMonitor\0".as_ptr());
                    if !p.is_null() {
                        let f: unsafe extern "system" fn(isize, u32, *mut u32, *mut u32) -> i32 =
                            std::mem::transmute(p);
                        let mut dpi_x: u32 = 96;
                        let mut dpi_y: u32 = 96;
                        // MDT_EFFECTIVE_DPI = 0
                        if f(hmon, 0, &mut dpi_x, &mut dpi_y) == 0 && dpi_x >= 96 {
                            return dpi_x as f32 / 96.0;
                        }
                    }
                }
            }
        }
        system_dpi_scale()
    }

    /// Çark penceresini Win32 Per-Monitor V2 DPI farkındalığıyla imleç konumunun tam merkezine
    /// yerleştirir ve hedef monitörün çalışma alanı içine kırpar (karma DPI çoklu monitör güvenli).
    pub fn cursor_centered_window_pos(win_w: f32, win_h: f32) -> Option<[f32; 2]> {
        enable_per_monitor_dpi_v2();
        let mut pt = Point::default();
        if unsafe { GetCursorPos(&mut pt) } == 0 {
            return None;
        }
        let primary_scale = system_dpi_scale().max(1.0);
        let hmon = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) };
        let mon_scale = monitor_dpi_scale(hmon).max(1.0);
        let phys_w = win_w * mon_scale;
        let phys_h = win_h * mon_scale;
        let pad = 8.0 * mon_scale;

        let mut min_x = 0.0_f32;
        let mut min_y = 0.0_f32;
        let mut max_x = 1920.0_f32 * primary_scale;
        let mut max_y = 1080.0_f32 * primary_scale;

        if hmon != 0 {
            let mut mi = MonitorInfo {
                cb_size: std::mem::size_of::<MonitorInfo>() as u32,
                rc_monitor: WinRect::default(),
                rc_work: WinRect::default(),
                dw_flags: 0,
            };
            if unsafe { GetMonitorInfoW(hmon, &mut mi) } != 0 {
                min_x = mi.rc_work.left as f32;
                min_y = mi.rc_work.top as f32;
                max_x = mi.rc_work.right as f32;
                max_y = mi.rc_work.bottom as f32;
            }
        }

        let phys_x = (pt.x as f32 - phys_w * 0.5)
            .clamp(min_x + pad, (max_x - phys_w - pad).max(min_x + pad));
        let phys_y = (pt.y as f32 - phys_h * 0.45)
            .clamp(min_y + pad, (max_y - phys_h - pad).max(min_y + pad));
        Some([phys_x / primary_scale, phys_y / primary_scale])
    }

    const SHELL_KEY_PATH: &str = r"Software\Classes\*\shell\AnvilPressConvert";
    const SHELL_CMD_KEY_PATH: &str = r"Software\Classes\*\shell\AnvilPressConvert\command";

    fn reg_set_sz(hkey: isize, name: Option<&str>, value: &str) -> Result<(), String> {
        let w_name = name.map(to_wide);
        let name_ptr = w_name.as_ref().map(|v| v.as_ptr()).unwrap_or(std::ptr::null());
        let w_val = to_wide(value);
        let rc = unsafe {
            RegSetValueExW(
                hkey,
                name_ptr,
                0,
                REG_SZ,
                w_val.as_ptr() as *const u8,
                (w_val.len() * 2) as u32,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(format!("Kayıt defteri değeri yazılamadı (kod: {}).", rc))
        }
    }

    /// Windows Explorer / Masaüstü sağ tık menüsüne 'AnvilPress ile Dönüştür' öğesini ekler.
    pub fn register_desktop_context_menu() -> Result<(), String> {
        let exe = std::env::current_exe()
            .map_err(|e| format!("Uygulama yolu alınamadı: {}", e))?;
        let exe_str = exe.to_string_lossy().to_string();
        let icon_str = exe
            .parent()
            .map(|d| d.join("anvilpress.ico"))
            .filter(|p| p.is_file())
            .map(|p| format!("{},0", p.to_string_lossy()))
            .unwrap_or_else(|| format!("{},0", exe_str));
        let cmd_str = format!("\"{}\" --quick-convert \"%1\"", exe_str);

        let w_root = to_wide(SHELL_KEY_PATH);
        let mut h_root: isize = 0;
        let rc1 = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                w_root.as_ptr(),
                0,
                std::ptr::null(),
                0,
                KEY_WRITE,
                std::ptr::null(),
                &mut h_root,
                std::ptr::null_mut(),
            )
        };
        if rc1 != 0 {
            return Err(format!("Sağ tık anahtarı oluşturulamadı (kod: {}).", rc1));
        }
        let r1 = reg_set_sz(h_root, None, "AnvilPress ile Dönüştür")
            .and_then(|_| reg_set_sz(h_root, Some("MUIVerb"), "AnvilPress ile Dönüştür"))
            .and_then(|_| reg_set_sz(h_root, Some("Icon"), &icon_str));
        unsafe {
            RegCloseKey(h_root);
        }
        r1?;

        let w_cmd = to_wide(SHELL_CMD_KEY_PATH);
        let mut h_cmd: isize = 0;
        let rc2 = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                w_cmd.as_ptr(),
                0,
                std::ptr::null(),
                0,
                KEY_WRITE,
                std::ptr::null(),
                &mut h_cmd,
                std::ptr::null_mut(),
            )
        };
        if rc2 != 0 {
            return Err(format!("Sağ tık komut anahtarı oluşturulamadı (kod: {}).", rc2));
        }
        let r2 = reg_set_sz(h_cmd, None, &cmd_str);
        unsafe {
            RegCloseKey(h_cmd);
        }
        r2?;

        unsafe {
            SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, std::ptr::null(), std::ptr::null());
        }
        Ok(())
    }

    /// Windows sağ tık menüsündeki 'AnvilPress ile Dönüştür' öğesini kaldırır.
    pub fn unregister_desktop_context_menu() -> Result<(), String> {
        let w_root = to_wide(SHELL_KEY_PATH);
        let rc = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, w_root.as_ptr()) };
        // ERROR_FILE_NOT_FOUND (2) sorun değil — zaten yok demektir
        if rc != 0 && rc != 2 {
            return Err(format!("Sağ tık anahtarı silinemedi (kod: {}).", rc));
        }
        unsafe {
            SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, std::ptr::null(), std::ptr::null());
        }
        Ok(())
    }

    pub fn is_desktop_context_menu_registered() -> bool {
        let w_root = to_wide(SHELL_KEY_PATH);
        for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
            let mut h: isize = 0;
            if unsafe { RegOpenKeyExW(root, w_root.as_ptr(), 0, KEY_READ, &mut h) } == 0 {
                unsafe {
                    RegCloseKey(h);
                }
                return true;
            }
        }
        false
    }

    const WIN11_CLASSIC_MENU_ROOT: &str = r"Software\Classes\CLSID\{86ca1aa0-34aa-4e8b-a509-50c905bae2a2}";
    const WIN11_CLASSIC_MENU_INPROC: &str = r"Software\Classes\CLSID\{86ca1aa0-34aa-4e8b-a509-50c905bae2a2}\InprocServer32";

    /// Windows 11'de tüm sağ tık öğelerinin "Daha fazla seçenek göster" olmadan doğrudan ana menüde gösterilme durumunu okur.
    pub fn is_win11_classic_context_menu_enabled() -> bool {
        let w_key = to_wide(WIN11_CLASSIC_MENU_INPROC);
        let mut h: isize = 0;
        if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, w_key.as_ptr(), 0, KEY_READ, &mut h) } == 0 {
            unsafe {
                RegCloseKey(h);
            }
            true
        } else {
            false
        }
    }

    /// Windows 11'de ana sağ tık menüsü tercihini (kullanıcı profili HKCU) güvenli şekilde açar veya eski haline döndürür.
    pub fn set_win11_classic_context_menu(enable: bool) -> Result<(), String> {
        if enable {
            let w_key = to_wide(WIN11_CLASSIC_MENU_INPROC);
            let mut h: isize = 0;
            let rc = unsafe {
                RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    w_key.as_ptr(),
                    0,
                    std::ptr::null(),
                    0,
                    KEY_WRITE,
                    std::ptr::null(),
                    &mut h,
                    std::ptr::null_mut(),
                )
            };
            if rc != 0 {
                return Err(format!("Ana sağ tık menü tercihi yazılamadı (kod: {}).", rc));
            }
            let r = reg_set_sz(h, None, "");
            unsafe {
                RegCloseKey(h);
            }
            r?;
        } else {
            let w_root = to_wide(WIN11_CLASSIC_MENU_ROOT);
            let rc = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, w_root.as_ptr()) };
            if rc != 0 && rc != 2 {
                return Err(format!("Menü tercihi sıfırlanamadı (kod: {}).", rc));
            }
        }
        unsafe {
            SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, std::ptr::null(), std::ptr::null());
        }
        Ok(())
    }

    /// Değişikliğin hemen görünmesi için Windows Explorer kabuğunu nazikçe yeniler.
    pub fn restart_explorer_shell() {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new("cmd.exe")
            .args(["/C", "taskkill /F /IM explorer.exe >nul 2>&1 & start explorer.exe"])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }

    pub fn open_file_default(path: &std::path::Path) {
        let op = to_wide("open");
        let file = to_wide(&path.to_string_lossy());
        unsafe {
            let _ = ShellExecuteW(
                0,
                op.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            );
        }
    }

    pub fn open_url(url: &str) -> Result<(), String> {
        let trimmed = url.trim();
        let b = trimmed.as_bytes();
        let valid_scheme = (b.len() >= 8 && b[..8].eq_ignore_ascii_case(b"https://"))
            || (b.len() >= 7 && b[..7].eq_ignore_ascii_case(b"http://"));
        if !valid_scheme || b.iter().any(|&c| c < 0x20 || c == 0x7F) {
            return Err("Yalnızca geçerli http:// veya https:// bağlantıları açılabilir.".to_string());
        }
        let op = to_wide("open");
        let target = to_wide(trimmed);
        let rc = unsafe {
            ShellExecuteW(
                0,
                op.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if rc > 32 {
            Ok(())
        } else {
            Err(format!("Bağlantı tarayıcıda açılamadı (kod: {}).", rc))
        }
    }

    pub fn reveal_in_explorer(path: &std::path::Path) {
        const COINIT_APARTMENTTHREADED: u32 = 0x2;
        const COINIT_DISABLE_OLE1DDE: u32 = 0x4;
        const S_OK: i32 = 0;
        const S_FALSE: i32 = 1;

        let normalized = path.to_string_lossy().replace('/', "\\");
        let w_path = to_wide(&normalized);
        unsafe {
            let hr = CoInitializeEx(
                std::ptr::null_mut(),
                COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE,
            );
            let should_uninit = hr == S_OK || hr == S_FALSE;
            let pidl = ILCreateFromPathW(w_path.as_ptr());
            if !pidl.is_null() {
                let _ = SHOpenFolderAndSelectItems(pidl, 0, std::ptr::null(), 0);
                ILFree(pidl);
            }
            if should_uninit {
                CoUninitialize();
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use std::path::{Path, PathBuf};
    pub fn init_aumid() {}
    pub fn ensure_icon_applied() {}
    pub fn sync_window_frame(_: [u8; 3], _: [u8; 3], _: [u8; 3], _: bool) {}
    pub fn ensure_safe_file_drop_registered(_: &egui::Context) {}
    pub fn take_dropped_files() -> Vec<PathBuf> {
        Vec::new()
    }
    pub fn prepare_transparent_wheel_window() {}
    pub fn cursor_centered_window_pos(_: f32, _: f32) -> Option<[f32; 2]> {
        None
    }
    pub fn register_desktop_context_menu() -> Result<(), String> {
        Err("Sağ tık menüsü yalnızca Windows'ta desteklenir.".to_string())
    }
    pub fn unregister_desktop_context_menu() -> Result<(), String> {
        Ok(())
    }
    pub fn is_desktop_context_menu_registered() -> bool {
        false
    }
    pub fn is_win11_classic_context_menu_enabled() -> bool {
        false
    }
    pub fn set_win11_classic_context_menu(_: bool) -> Result<(), String> {
        Err("Yalnızca Windows'ta desteklenir.".to_string())
    }
    pub fn restart_explorer_shell() {}
    pub fn open_file_default(_: &Path) {}
    pub fn open_url(url: &str) -> Result<(), String> {
        let trimmed = url.trim();
        let b = trimmed.as_bytes();
        let valid_scheme = (b.len() >= 8 && b[..8].eq_ignore_ascii_case(b"https://"))
            || (b.len() >= 7 && b[..7].eq_ignore_ascii_case(b"http://"));
        if !valid_scheme || b.iter().any(|&c| c < 0x20 || c == 0x7F) {
            return Err("Yalnızca geçerli http:// veya https:// bağlantıları açılabilir.".to_string());
        }
        Ok(())
    }
    pub fn reveal_in_explorer(_: &Path) {}
}

pub use imp::{
    cursor_centered_window_pos, ensure_icon_applied, ensure_safe_file_drop_registered, init_aumid,
    is_desktop_context_menu_registered, is_win11_classic_context_menu_enabled, open_file_default,
    open_url, prepare_transparent_wheel_window, register_desktop_context_menu,
    restart_explorer_shell, reveal_in_explorer, set_win11_classic_context_menu, sync_window_frame,
    take_dropped_files, unregister_desktop_context_menu,
};

pub fn draw_window_control_buttons(
    ui: &mut Ui,
    ctx: &egui::Context,
    fg_color: Color32,
    light_top: bool,
    is_maximized: bool,
) -> Rect {
    let hover_bg = if light_top {
        Color32::from_rgb(233, 239, 247) // Alabaster Bento hover
    } else {
        Color32::from_rgba_unmultiplied(255, 255, 255, 24)
    };
    let close_hover = Color32::from_rgb(196, 43, 28);
    let btn_sz = Vec2::new(38.0, 42.0);

    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;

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
        ui.painter().line_segment(
            [Pos2::new(cc.x - d, cc.y - d), Pos2::new(cc.x + d, cc.y + d)],
            Stroke::new(1.3_f32, close_col),
        );
        ui.painter().line_segment(
            [Pos2::new(cc.x + d, cc.y - d), Pos2::new(cc.x - d, cc.y + d)],
            Stroke::new(1.3_f32, close_col),
        );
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
            ui.painter().rect_stroke(
                back,
                0.0,
                Stroke::new(1.2_f32, fg_color),
                egui::StrokeKind::Inside,
            );
            let front = Rect::from_min_size(Pos2::new(mc.x - 4.5, mc.y - 2.5), Vec2::splat(7.0));
            ui.painter().rect_stroke(
                front,
                0.0,
                Stroke::new(1.2_f32, fg_color),
                egui::StrokeKind::Inside,
            );
        } else {
            let sq = Rect::from_center_size(mc, Vec2::splat(9.0));
            ui.painter().rect_stroke(
                sq,
                0.0,
                Stroke::new(1.2_f32, fg_color),
                egui::StrokeKind::Inside,
            );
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
    })
    .inner
}

pub fn handle_borderless_window_resize(ctx: &egui::Context) {
    let is_max = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
    if is_max || ctx.is_using_pointer() {
        return;
    }
    let screen = ctx.screen_rect();
    let Some(pos) = ctx.input(|i| i.pointer.hover_pos()) else {
        return;
    };
    if pos.x >= screen.max.x - 114.0 && pos.y <= screen.min.y + 42.0 {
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
