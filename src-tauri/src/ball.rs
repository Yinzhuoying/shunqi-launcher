use crate::config::Config;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, Position};
use windows_sys::Win32::Foundation::{
    HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetMonitorInfoW,
    MonitorFromPoint, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, HDC,
    HBITMAP, AC_SRC_ALPHA as AC_SRC_ALPHA_U32, AC_SRC_OVER as AC_SRC_OVER_U32, BI_RGB,
    DIB_RGB_COLORS, MONITORINFO, MONITOR_DEFAULTTOPRIMARY,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
    DispatchMessageW, GetCursorPos, GetMessageW, GetSystemMetrics, GetWindowLongPtrW,
    GetWindowRect, KillTimer, LoadCursorW, PostMessageW, PostQuitMessage, RegisterClassW,
    SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow, TrackPopupMenu, TranslateMessage,
    UpdateLayeredWindow, GWLP_USERDATA, HWND_NOTOPMOST, HWND_TOPMOST, IDC_ARROW,
    MF_CHECKED, MF_POPUP, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG, SM_CXSCREEN, SM_CYSCREEN,
    SW_HIDE, SW_SHOWNA, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    TPM_LEFTALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON, ULW_ALPHA, WM_APP, WM_CAPTURECHANGED,
    WM_DESTROY, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCDESTROY,
    WM_RBUTTONUP, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP,
};

const CLASS_NAME: &str = "ShunQiFloatingBall";
const WM_BALL_SHOW: u32 = WM_APP + 1;
const WM_BALL_TOPMOST: u32 = WM_APP + 2;
const DRAG_TIMER_ID: usize = 0x51;

static BALL_HWND: AtomicUsize = AtomicUsize::new(0);

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn set_topmost(hwnd: HWND, on: bool) {
    let after = if on { HWND_TOPMOST } else { HWND_NOTOPMOST };
    unsafe {
        SetWindowPos(
            hwnd,
            after,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

/// 面积平均降采样：源像素已预乘 alpha，直接对 BGRA 四通道按覆盖权重求均值
fn downscale_premul(src: &[u8], sw: i32, sh: i32, dw: i32, dh: i32) -> Vec<u8> {
    let mut out = vec![0u8; (dw * dh * 4) as usize];
    for y in 0..dh {
        let (y0, y1) = (y as f64 * sh as f64 / dh as f64, (y + 1) as f64 * sh as f64 / dh as f64);
        for x in 0..dw {
            let (x0, x1) = (x as f64 * sw as f64 / dw as f64, (x + 1) as f64 * sw as f64 / dw as f64);
            let (mut sum, mut area) = ([0.0f64; 4], 0.0f64);
            for py in y0.floor() as i32..y1.ceil() as i32 {
                let wy = (y1.min((py + 1) as f64) - y0.max(py as f64)).max(0.0);
                for px in x0.floor() as i32..x1.ceil() as i32 {
                    let wx = (x1.min((px + 1) as f64) - x0.max(px as f64)).max(0.0);
                    let w = wx * wy;
                    if w <= 0.0 {
                        continue;
                    }
                    let o = ((py * sw + px) * 4) as usize;
                    for c in 0..4 {
                        sum[c] += src[o + c] as f64 * w;
                    }
                    area += w;
                }
            }
            let d = ((y * dw + x) * 4) as usize;
            for c in 0..4 {
                out[d + c] = (sum[c] / area.max(1e-6)).round() as u8;
            }
        }
    }
    out
}

/// 加载 PNG、预乘 alpha 并缩放到窗口尺寸（UpdateLayeredWindow 只按 1:1 拷贝像素，不缩放）
fn load_ball_bitmap(size: i32) -> Option<(HBITMAP, HDC)> {
    let decoded = png::Decoder::new(std::io::Cursor::new(include_bytes!("../assets/ball.png")));
    let mut reader = decoded.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size().unwrap_or(0)];
    let info = reader.next_frame(&mut buf).ok()?;
    let rgba = &buf[..info.buffer_size()];
    let (iw, ih) = (info.width as i32, info.height as i32);
    let n = (iw * ih) as usize;
    let mut bgra = vec![0u8; n * 4];
    for i in 0..n {
        let r = rgba[i * 4] as u32;
        let g = rgba[i * 4 + 1] as u32;
        let b = rgba[i * 4 + 2] as u32;
        let a = rgba[i * 4 + 3] as u32;
        bgra[i * 4] = ((b * a + 127) / 255) as u8;
        bgra[i * 4 + 1] = ((g * a + 127) / 255) as u8;
        bgra[i * 4 + 2] = ((r * a + 127) / 255) as u8;
        bgra[i * 4 + 3] = a as u8;
    }
    let scaled = downscale_premul(&bgra, iw, ih, size, size);
    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size,
            biHeight: -size,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: (scaled.len()) as u32,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmiColors: [unsafe { std::mem::zeroed() }],
    };
    let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
    let hdc: HDC = unsafe { CreateCompatibleDC(std::ptr::null_mut()) };
    if hdc.is_null() {
        return None;
    }
    let bmp = unsafe {
        CreateDIBSection(
            hdc,
            &mut bmi,
            DIB_RGB_COLORS,
            &mut bits,
            std::ptr::null_mut(),
            0,
        )
    };
    if bmp.is_null() || bits.is_null() {
        unsafe { DeleteDC(hdc) };
        return None;
    }
    unsafe {
        SelectObject(hdc, bmp);
        std::ptr::copy_nonoverlapping(scaled.as_ptr(), bits as *mut u8, scaled.len());
    }
    Some((bmp, hdc))
}

struct BallState {
    app: AppHandle,
    bmp: HBITMAP,
    hdc_mem: HDC,
    size: i32,
    topmost: bool,
    dragging: bool,
    moved: bool,
    /// 鼠标按下时距球左上角的偏移（屏幕坐标系）
    grab_dx: i32,
    grab_dy: i32,
    press_x: i32,
    press_y: i32,
    cur_x: i32,
    cur_y: i32,
}

impl BallState {
    fn save_position(&self) {
        if Config::patch_ball_position(self.cur_x, self.cur_y).is_ok() {
            let _ = self.app.emit(
                "ball-moved",
                serde_json::json!({ "x": self.cur_x, "y": self.cur_y }),
            );
        }
    }

    fn reset_position(&mut self, hwnd: HWND) {
        let (x, y) = default_ball_xy(-1, -1, self.size);
        self.cur_x = x;
        self.cur_y = y;
        self.paint_at(hwnd, x, y);
        self.save_position();
    }

    /// 移动 + 重绘一次原子提交给 DWM，避免 SetWindowPos 触发擦除闪烁，位置永远跟手
    fn paint_at(&self, hwnd: HWND, x: i32, y: i32) {
        let mut dst_pt = POINT { x, y };
        let mut sz = SIZE {
            cx: self.size,
            cy: self.size,
        };
        let mut src_pt = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER_U32 as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA_U32 as u8,
        };
        unsafe {
            UpdateLayeredWindow(
                hwnd,
                std::ptr::null_mut(),
                &mut dst_pt,
                &mut sz,
                self.hdc_mem,
                &mut src_pt,
                0,
                &blend,
                ULW_ALPHA,
            );
        }
    }

    fn drag_to_cursor(&mut self, hwnd: HWND) {
        let mut cur: POINT = unsafe { std::mem::zeroed() };
        if unsafe { GetCursorPos(&mut cur) } == 0 {
            return;
        }
        if (cur.x - self.press_x).abs() > 3 || (cur.y - self.press_y).abs() > 3 {
            self.moved = true;
        }
        if self.moved {
            let nx = cur.x - self.grab_dx;
            let ny = cur.y - self.grab_dy;
            if nx != self.cur_x || ny != self.cur_y {
                self.cur_x = nx;
                self.cur_y = ny;
                self.paint_at(hwnd, nx, ny);
            }
        }
    }

    fn end_drag(&mut self, hwnd: HWND, from_timer_capture_lost: bool) {
        if !self.dragging {
            return;
        }
        // 先置标志，防止 ReleaseCapture 同步触发的 WM_CAPTURECHANGED 重入
        self.dragging = false;
        unsafe {
            KillTimer(hwnd, DRAG_TIMER_ID);
            if !from_timer_capture_lost {
                ReleaseCapture();
            }
        }
        self.drag_to_cursor(hwnd);
        if self.moved {
            self.save_position();
        } else if !from_timer_capture_lost {
            self.show_popup(hwnd);
        }
    }

    fn show_popup(&self, hwnd: HWND) {
        let Some(popup) = self.app.get_webview_window("popup") else {
            return;
        };
        if popup.is_visible().unwrap_or(false) {
            let _ = popup.hide();
            return;
        }
        let mut r: RECT = unsafe { std::mem::zeroed() };
        unsafe { GetWindowRect(hwnd, &mut r) };
        if let Some(main) = self.app.get_webview_window("main") {
            let _ = main.hide();
        }
        position_popup(&self.app, r.left, r.top, self.size);
        let _ = popup.show();
        let _ = popup.set_focus();
        let _ = popup.emit("popup-open", ());
    }

    fn context_menu(&mut self, hwnd: HWND) {
        let menu = unsafe { CreatePopupMenu() };
        if menu.is_null() {
            return;
        }
        let top_txt = wide(if self.topmost { "取消悬浮球置顶" } else { "悬浮球置顶" });
        unsafe {
            AppendMenuW(menu, MF_STRING, 1001, wide("打开主窗口").as_ptr());
            AppendMenuW(
                menu,
                MF_STRING | if self.topmost { MF_CHECKED } else { MF_UNCHECKED },
                1002,
                top_txt.as_ptr(),
            );
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            // 小工具子菜单
            let sub = CreatePopupMenu();
            if !sub.is_null() {
                let tcfg = Config::load();
                let hk = |action: &str| -> String {
                    tcfg.settings.tool_hotkeys.get(action).map(|s| s.as_str()).unwrap_or("").trim().to_string()
                };
                let item_lbl = |name: &str, action: &str| -> Vec<u16> {
                    let k = hk(action);
                    wide(&(if k.is_empty() { name.to_string() } else { format!("{}\t{}", name, k) }))
                };
                let l1 = item_lbl("截图", "shot");
                let l2 = item_lbl("长截图", "longshot");
                let l3 = item_lbl("区域录屏 GIF", "record");
                let l4 = item_lbl("剪贴板历史", "clip");
                let l5 = item_lbl("置顶鼠标所在窗口", "topmost");
                let l6 = item_lbl("把剪贴板钉成贴图", "pin_clipboard");
                AppendMenuW(sub, MF_STRING, 2001, l1.as_ptr());
                AppendMenuW(sub, MF_STRING, 2002, l2.as_ptr());
                AppendMenuW(sub, MF_STRING, 2003, l3.as_ptr());
                AppendMenuW(sub, MF_SEPARATOR, 0, std::ptr::null());
                AppendMenuW(sub, MF_STRING, 2004, l4.as_ptr());
                AppendMenuW(sub, MF_STRING, 2005, l5.as_ptr());
                AppendMenuW(sub, MF_STRING, 2006, l6.as_ptr());
                AppendMenuW(menu, MF_POPUP, sub as usize, wide("小工具").as_ptr());
            }
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            AppendMenuW(menu, MF_STRING, 1003, wide("打开设置").as_ptr());
            AppendMenuW(menu, MF_STRING, 1006, wide("悬浮球归位").as_ptr());
            AppendMenuW(menu, MF_STRING, 1004, wide("隐藏悬浮球").as_ptr());
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            AppendMenuW(menu, MF_STRING, 1005, wide("退出瞬启").as_ptr());
        }
        let mut cur: POINT = unsafe { std::mem::zeroed() };
        unsafe { GetCursorPos(&mut cur) };
        let cmd = unsafe {
            TrackPopupMenu(
                menu,
                TPM_LEFTALIGN | TPM_RIGHTBUTTON | TPM_RETURNCMD,
                cur.x,
                cur.y,
                0,
                hwnd,
                std::ptr::null(),
            ) as i32
        };
        unsafe { DestroyMenu(menu) };
        match cmd {
            1001 => {
                if let Some(win) = self.app.get_webview_window("main") {
                    let _ = win.show();
                    let _ = win.set_focus();
                }
            }
            1002 => {
                self.topmost = !self.topmost;
                set_topmost(hwnd, self.topmost);
                let mut cfg = Config::load();
                cfg.settings.ball_topmost = self.topmost;
                let _ = cfg.save();
                let _ = self.app.emit("ball-settings-changed", ());
            }
            1003 => {
                if let Some(win) = self.app.get_webview_window("main") {
                    let _ = win.show();
                    let _ = win.set_focus();
                    let _ = win.emit("open-settings", ());
                }
            }
            1004 => {
                unsafe { ShowWindow(hwnd, SW_HIDE) };
                let mut cfg = Config::load();
                cfg.settings.ball_enabled = false;
                let _ = cfg.save();
                let _ = self.app.emit("ball-settings-changed", ());
            }
            1005 => self.app.exit(0),
            1006 => {
                self.reset_position(hwnd);
            }
            2001 | 2002 | 2003 | 2004 | 2005 | 2006 => {
                let action = match cmd {
                    2001 => "shot",
                    2002 => "longshot",
                    2003 => "record",
                    2004 => "clip",
                    2005 => "topmost",
                    _ => "pin_clipboard",
                }.to_string();
                let app = self.app.clone();
                let _ = self.app.run_on_main_thread(move || crate::tools::dispatch_action(&app, &action));
            }
            _ => {}
        }
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCDESTROY {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut BallState;
        if !ptr.is_null() {
            let state = Box::from_raw(ptr);
            DeleteObject(state.bmp);
            DeleteDC(state.hdc_mem);
        }
        BALL_HWND.store(0, Ordering::SeqCst);
        PostQuitMessage(0);
        return 0;
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut BallState;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let state = &mut *ptr;
    match msg {
        WM_ERASEBKGND => 1,
        WM_LBUTTONDOWN => {
            let mut cur: POINT = std::mem::zeroed();
            let mut r: RECT = std::mem::zeroed();
            GetCursorPos(&mut cur);
            GetWindowRect(hwnd, &mut r);
            state.cur_x = r.left;
            state.cur_y = r.top;
            state.dragging = true;
            state.moved = false;
            state.grab_dx = cur.x - r.left;
            state.grab_dy = cur.y - r.top;
            state.press_x = cur.x;
            state.press_y = cur.y;
            SetCapture(hwnd);
            // 8ms 高频轮询光标，即使鼠标消息合并也能紧贴光标移动
            SetTimer(hwnd, DRAG_TIMER_ID, 8, None);
            0
        }
        WM_MOUSEMOVE => {
            if state.dragging {
                state.drag_to_cursor(hwnd);
            }
            0
        }
        WM_TIMER if wparam == DRAG_TIMER_ID => {
            if state.dragging {
                state.drag_to_cursor(hwnd);
            }
            0
        }
        WM_LBUTTONUP => {
            state.end_drag(hwnd, false);
            0
        }
        WM_CAPTURECHANGED => {
            if state.dragging {
                state.end_drag(hwnd, true);
            }
            0
        }
        WM_RBUTTONUP => {
            state.context_menu(hwnd);
            0
        }
        WM_BALL_SHOW => {
            ShowWindow(hwnd, if wparam != 0 { SW_SHOWNA } else { SW_HIDE });
            0
        }
        WM_BALL_TOPMOST => {
            state.topmost = wparam != 0;
            set_topmost(hwnd, state.topmost);
            0
        }
        WM_DESTROY => 0,
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn work_area_for_point(px: i32, py: i32) -> (i32, i32, i32, i32) {
    unsafe {
        let mon = MonitorFromPoint(POINT { x: px, y: py }, MONITOR_DEFAULTTOPRIMARY);
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(mon, &mut mi) != 0 {
            return (mi.rcWork.left, mi.rcWork.top, mi.rcWork.right, mi.rcWork.bottom);
        }
        let sx = GetSystemMetrics(SM_CXSCREEN);
        let sy = GetSystemMetrics(SM_CYSCREEN);
        (0, 0, sx, sy)
    }
}

fn default_ball_xy(x: i32, y: i32, size: i32) -> (i32, i32) {
    if x >= 0 && y >= 0 {
        // 兼容多屏/负坐标副屏：钳制在球心所在显示器工作区内
        let (l, t, r, b) = work_area_for_point(x + size / 2, y + size / 2);
        return (x.clamp(l, (r - size).max(l)), y.clamp(t, (b - size).max(t)));
    }
    let (l, t, r, b) = work_area_for_point(0, 0);
    ((r - size - 28).max(l), (t + (b - t - size) / 2).max(t))
}

/// 将弹出菜单放到悬浮球一侧，且完全落在屏幕内
pub fn position_popup(app: &AppHandle, ball_x: i32, ball_y: i32, ball_size: i32) {
    let Some(popup) = app.get_webview_window("popup") else {
        return;
    };
    let (pw, ph) = popup
        .outer_size()
        .map(|s| (s.width as i32, s.height as i32))
        .unwrap_or((760, 520));
    let (sl, st, sr, sb) = work_area_for_point(ball_x + ball_size / 2, ball_y + ball_size / 2);
    let sw = sr - sl;
    // 悬浮球在屏幕右半侧时菜单向左展开（与 Brun 一致），左半侧向右展开
    let mut x = if ball_x + ball_size / 2 > sl + sw / 2 {
        ball_x - pw - 10
    } else {
        ball_x + ball_size + 10
    };
    let mut y = ball_y + ball_size / 2 - ph / 2;
    x = x.clamp(sl + 8, (sr - pw - 8).max(sl + 8));
    y = y.clamp(st + 8, (sb - ph - 8).max(st + 8));
    let _ = popup.set_position(Position::Physical(PhysicalPosition::new(x, y)));
}

pub fn ball_post(msg: u32, wparam: usize) {
    let hwnd = BALL_HWND.load(Ordering::SeqCst) as HWND;
    if !hwnd.is_null() {
        unsafe { PostMessageW(hwnd, msg, wparam, 0) };
    }
}

pub fn sync_visible(enabled: bool) {
    ball_post(WM_BALL_SHOW, if enabled { 1 } else { 0 });
}

pub fn sync_topmost(topmost: bool) {
    ball_post(WM_BALL_TOPMOST, if topmost { 1 } else { 0 });
}

/// 在独立线程中创建原生 Layered 悬浮球并运行消息循环
pub fn start_ball(app: AppHandle) {
    std::thread::spawn(move || {
        let cfg = Config::load();
        let size = (cfg.settings.ball_size as i32).clamp(40, 80);
        let Some((bmp, hdc_mem)) = load_ball_bitmap(size) else {
            return;
        };
        let (x, y) = default_ball_xy(cfg.settings.ball_x, cfg.settings.ball_y, size);
        let name = wide(CLASS_NAME);
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: std::ptr::null_mut(),
            hIcon: std::ptr::null_mut(),
            hCursor: unsafe { LoadCursorW(std::ptr::null_mut(), IDC_ARROW) },
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: name.as_ptr(),
        };
        unsafe { RegisterClassW(&wc) };

        let ex_style = WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE
            | if cfg.settings.ball_topmost { WS_EX_TOPMOST } else { 0 };
        let hwnd = unsafe {
            CreateWindowExW(
                ex_style,
                name.as_ptr(),
                wide("瞬启悬浮球").as_ptr(),
                WS_POPUP,
                x,
                y,
                size,
                size,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        if hwnd.is_null() {
            return;
        }
        let state = Box::new(BallState {
            app,
            bmp,
            hdc_mem,
            size,
            topmost: cfg.settings.ball_topmost,
            dragging: false,
            moved: false,
            grab_dx: 0,
            grab_dy: 0,
            press_x: 0,
            press_y: 0,
            cur_x: x,
            cur_y: y,
        });
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);
        }
        BALL_HWND.store(hwnd as usize, Ordering::SeqCst);
        let ptr = unsafe { &*(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const BallState) };
        ptr.paint_at(hwnd, x, y);
        if cfg.settings.ball_enabled {
            unsafe { ShowWindow(hwnd, SW_SHOWNA) };
        }

        let mut msg: MSG = unsafe { std::mem::zeroed() };
        loop {
            let ret = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
            if ret <= 0 {
                break;
            }
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downscale_premul_keeps_size_and_averages_channels() {
        // 2x2 四像素平均为 1x1：BGRA (10,20,30,40)
        let src = [0, 0, 0, 0, 20, 40, 60, 80, 20, 40, 60, 80, 0, 0, 0, 0];
        assert_eq!(downscale_premul(&src, 2, 2, 1, 1), vec![10, 20, 30, 40]);
        let big = vec![200u8; 128 * 128 * 4];
        assert_eq!(downscale_premul(&big, 128, 128, 56, 56).len(), 56 * 56 * 4);
    }
}
