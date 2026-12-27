//! 窗口置顶：跨进程实时状态读取 + 标题栏红色图钉徽章（点击图钉取消置顶）
//!
//! 防卡死设计要点（v1.5.3）：
//! 1. 所有对目标窗口的跨进程 SetWindowPos 一律放到专用串行 worker 线程执行，主线程零等待。
//! 2. 图钉徽章为无 owner 的独立 TOPMOST 弹窗（不设跨进程 owner，避免 Windows 同步维护跨进程属主 Z 序造成锁反转），
//!    所有徽章层级/位置调用带 SWP_NOOWNERZORDER，并由 OP_LOCK 与 worker 的窗口操作互斥。
//! 3. 读取目标标题用带超时的 SendMessageTimeoutW（SMTO_ABORTIFHUNG），目标卡顿也不拖死本程序。
//! 4. toast 弹窗一律通过 run_on_main_thread 在主线程弹出，后台线程绝不直接操作 WebviewWindow。
use crate::screen;
use crate::tools;
use once_cell::sync::Lazy;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Mutex};
use std::time::Duration;
use windows_sys::Win32::Foundation::{GetLastError, SetLastError, HWND, POINT, RECT};
use windows_sys::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CAPTION_BUTTON_BOUNDS, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CreatePen, CreateRoundRectRgn, CreateSolidBrush, DeleteObject, EndPaint, FillRect,
    GetDeviceCaps, GetDC, LineTo, LOGPIXELSX, MoveToEx, Polygon, ReleaseDC, SelectObject,
    SetWindowRgn, PAINTSTRUCT, PS_SOLID,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EnumWindows, GetAncestor,
    GetClassNameW, GetClientRect, GetCursorPos, GetForegroundWindow, GetWindow, GetWindowInfo, GW_OWNER,
    GetWindowLongW, GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, IsHungAppWindow,
    IsIconic, IsWindow, IsWindowVisible, LoadCursorW, PeekMessageW, RegisterClassW, SendMessageTimeoutW,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage, WindowFromPoint, GA_ROOT,
    GWLP_USERDATA, GWL_EXSTYLE, HWND_NOTOPMOST, HWND_TOPMOST, IDC_HAND, PM_REMOVE, SMTO_ABORTIFHUNG,
    SMTO_BLOCK, SW_HIDE, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE,
    SWP_SHOWWINDOW, WNDCLASSW, WINDOWINFO, WM_ERASEBKGND, WM_GETTEXT, WM_LBUTTONUP,
    WM_PAINT, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use tauri::AppHandle;

const BADGE_CLASS: &str = "ShunQiTopPinBadgeWnd";
const DWMWA_CAPTION_BUTTON_BOUNDS_NUM: u32 = DWMWA_CAPTION_BUTTON_BOUNDS as u32;

static PINNED_TARGETS: Lazy<Mutex<HashSet<isize>>> = Lazy::new(|| Mutex::new(HashSet::new()));
static LAST_EXT_FG: Lazy<Mutex<isize>> = Lazy::new(|| Mutex::new(0));
static APP_HANDLE: Lazy<Mutex<Option<AppHandle>>> = Lazy::new(|| Mutex::new(None));
static BADGE_STARTED: AtomicBool = AtomicBool::new(false);

/// 串行化「目标置顶状态变更」与「图钉徽章层级/位置调整」，避免跨线程并发改 Z 序死锁
static OP_LOCK: Lazy<Mutex<()>> = Lazy::new(|| Mutex::new(()));

enum TopJob {
    Toggle(isize),
    SetState(isize, bool),
}

static JOB_TX: Lazy<Mutex<Option<mpsc::Sender<TopJob>>>> = Lazy::new(|| Mutex::new(None));
static WORKER_STARTED: AtomicBool = AtomicBool::new(false);

unsafe fn read_ex_style(hwnd: HWND) -> u32 {
    let mut wi: WINDOWINFO = std::mem::zeroed();
    wi.cbSize = std::mem::size_of::<WINDOWINFO>() as u32;
    // GetWindowInfo 直接查询内核窗口状态，不向目标线程发送同步消息
    if GetWindowInfo(hwnd, &mut wi) != 0 {
        wi.dwExStyle
    } else {
        GetWindowLongW(hwnd, GWL_EXSTYLE) as u32
    }
}

unsafe fn is_topmost_now(hwnd: HWND) -> bool {
    if hwnd.is_null() || IsWindow(hwnd) == 0 {
        return false;
    }
    (read_ex_style(hwnd) & WS_EX_TOPMOST as u32) != 0
}

/// 设置窗口置顶状态（仅在 worker 线程或单测中调用）。返回 Err(win32_error_code) 表示未生效。
/// 常规路径只用纯 SetWindowPos，不带 SWP_FRAMECHANGED（避免触发目标进程同步重算非客户区）。
pub(crate) fn set_topmost_state(hwnd: HWND, on: bool) -> Result<(), u32> {
    unsafe {
        if hwnd.is_null() || IsWindow(hwnd) == 0 {
            return Err(0);
        }
        if IsHungAppWindow(hwnd) != 0 {
            return Err(1460); // ERROR_TIMEOUT：目标窗口无响应
        }
        let flags_base = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER;
        for attempt in 0..3u32 {
            SetLastError(0);
            // 首选标准 SetWindowPos：由系统维护 Z 序与 WS_EX_TOPMOST 样式位
            SetWindowPos(hwnd, if on { HWND_TOPMOST } else { HWND_NOTOPMOST }, 0, 0, 0, 0, flags_base);
            for _ in 0..5 {
                if is_topmost_now(hwnd) == on {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            // 回退 1：补 FRAMECHANGED 刷新非客户区样式
            if attempt >= 1 {
                SetWindowPos(
                    hwnd,
                    if on { HWND_TOPMOST } else { HWND_NOTOPMOST },
                    0,
                    0,
                    0,
                    0,
                    flags_base | SWP_FRAMECHANGED,
                );
                if is_topmost_now(hwnd) == on {
                    return Ok(());
                }
            }
            // 回退 2：极个别自绘窗口补写样式位
            if attempt == 2 {
                let cur_ex = read_ex_style(hwnd) as isize;
                let want_ex = if on { cur_ex | WS_EX_TOPMOST as isize } else { cur_ex & !(WS_EX_TOPMOST as isize) };
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, want_ex);
                SetWindowPos(hwnd, if on { HWND_TOPMOST } else { HWND_NOTOPMOST }, 0, 0, 0, 0, flags_base | SWP_FRAMECHANGED);
            }
        }
        let err = GetLastError();
        Err(if err == 0 { 1168 } else { err })
    }
}

unsafe fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    let n = GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
    if n <= 0 { String::new() } else { String::from_utf16_lossy(&buf[..n as usize]) }
}

unsafe fn is_shell_desktop_or_tray(hwnd: HWND) -> bool {
    let cls = class_name(hwnd);
    matches!(
        cls.as_str(),
        "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "Progman"
            | "WorkerW"
            | "NotifyIconOverflowWindow"
            | "ShunQiTopPinBadgeWnd"
    ) || (cls == "Windows.UI.Core.CoreWindow" && GetWindow(hwnd, GW_OWNER) != std::ptr::null_mut())
}

unsafe fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED as u32, &mut cloaked as *mut u32 as *mut core::ffi::c_void, 4);
    cloaked != 0
}

unsafe fn is_external_target(hwnd: HWND) -> bool {
    if hwnd.is_null() || IsWindow(hwnd) == 0 || IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 {
        return false;
    }
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, &mut pid);
    if pid == 0 || pid == std::process::id() {
        return false;
    }
    if GetWindow(hwnd, GW_OWNER) != std::ptr::null_mut() {
        let ex = read_ex_style(hwnd);
        if (ex & WS_EX_TOOLWINDOW as u32) != 0 {
            return false;
        }
    }
    if is_shell_desktop_or_tray(hwnd) || is_cloaked(hwnd) {
        return false;
    }
    let mut r: RECT = std::mem::zeroed();
    if GetWindowRect(hwnd, &mut r) == 0 {
        return false;
    }
    (r.right - r.left) >= 80 && (r.bottom - r.top) >= 40
}

struct FindPointCtx {
    x: i32,
    y: i32,
    found: HWND,
}

unsafe extern "system" fn find_point_cb(hwnd: HWND, data: isize) -> i32 {
    if !is_external_target(hwnd) {
        return 1;
    }
    let ctx = &mut *(data as *mut FindPointCtx);
    let mut r: RECT = std::mem::zeroed();
    let hr = DwmGetWindowAttribute(
        hwnd,
        DWMWA_EXTENDED_FRAME_BOUNDS as u32,
        &mut r as *mut RECT as *mut core::ffi::c_void,
        std::mem::size_of::<RECT>() as u32,
    );
    if hr != 0 {
        GetWindowRect(hwnd, &mut r);
    }
    if ctx.x >= r.left && ctx.x < r.right && ctx.y >= r.top && ctx.y < r.bottom {
        ctx.found = hwnd;
        return 0;
    }
    1
}

unsafe fn resolve_target_hwnd() -> HWND {
    let mut pt: POINT = std::mem::zeroed();
    GetCursorPos(&mut pt);
    let hit = WindowFromPoint(pt);
    if !hit.is_null() {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hit, &mut pid);
        if pid != std::process::id() {
            let mut root = GetAncestor(hit, GA_ROOT);
            if root.is_null() {
                root = hit;
            }
            if is_external_target(root) {
                return root;
            }
        }
    }
    let mut ctx = FindPointCtx { x: pt.x, y: pt.y, found: std::ptr::null_mut() };
    EnumWindows(Some(find_point_cb), &mut ctx as *mut FindPointCtx as isize);
    if !ctx.found.is_null() && is_external_target(ctx.found) {
        return ctx.found;
    }
    let fg = GetForegroundWindow();
    if is_external_target(fg) {
        return fg;
    }
    let last = LAST_EXT_FG.lock().map(|v| *v).unwrap_or(0);
    let lhwnd = last as HWND;
    if is_external_target(lhwnd) {
        return lhwnd;
    }
    std::ptr::null_mut()
}

/// 带 100ms 超时读取窗口标题，绝不用跨进程无超时的 GetWindowTextW
fn window_title_short(hwnd: HWND) -> String {
    unsafe {
        if hwnd.is_null() || IsWindow(hwnd) == 0 {
            return "目标窗口".into();
        }
        let mut buf = [0u16; 128];
        let mut res: usize = 0;
        let ok = SendMessageTimeoutW(
            hwnd,
            WM_GETTEXT,
            buf.len() as usize,
            buf.as_mut_ptr() as isize,
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            100,
            &mut res as *mut usize,
        );
        let n = if ok == 0 { 0 } else { (res as usize).min(buf.len() - 1) };
        let mut s = if n > 0 { String::from_utf16_lossy(&buf[..n]) } else { "目标窗口".into() };
        if s.trim().is_empty() {
            s = "目标窗口".into();
        }
        if s.chars().count() > 22 {
            s = s.chars().take(22).collect::<String>() + "…";
        }
        s
    }
}

fn notify_main_thread(app: &AppHandle, msg: String) {
    let app2 = app.clone();
    let _ = app.run_on_main_thread(move || tools::notify(&app2, &msg));
}

fn notify_cached(msg: String) {
    let app = APP_HANDLE.lock().ok().and_then(|g| g.clone());
    if let Some(app) = app {
        notify_main_thread(&app, msg);
    }
}

fn ensure_worker() {
    if WORKER_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let (tx, rx) = mpsc::channel::<TopJob>();
    if let Ok(mut g) = JOB_TX.lock() {
        *g = Some(tx);
    }
    std::thread::spawn(move || {
        while let Ok(job) = rx.recv() {
            let (hwnd_val, on_opt) = match job {
                TopJob::Toggle(h) => (h, None),
                TopJob::SetState(h, on) => (h, Some(on)),
            };
            let hwnd = hwnd_val as HWND;
            if hwnd.is_null() {
                continue;
            }
            let cur_top = unsafe { is_topmost_now(hwnd) };
            let want = on_opt.unwrap_or(!cur_top);
            let res = {
                let _guard = OP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                set_topmost_state(hwnd, want)
            };
            // 以系统真实样式同步 PINNED_TARGETS，确保徽章与窗口实际状态严格一致
            let actual_top = unsafe { is_topmost_now(hwnd) };
            if let Ok(mut set) = PINNED_TARGETS.lock() {
                if actual_top {
                    set.insert(hwnd_val);
                } else {
                    set.remove(&hwnd_val);
                }
            }
            let title = window_title_short(hwnd);
            match res {
                Ok(()) if actual_top => {
                    notify_cached(format!("📌 已置顶（点标题栏旁红色图钉可取消）：{}", title));
                }
                Ok(()) => {
                    notify_cached(format!("已取消置顶：{}", title));
                }
                Err(code) => {
                    if code == 1460 {
                        notify_cached(format!("目标窗口暂无响应，稍后再试：{}", title));
                    } else if code == 1168 {
                        notify_cached(format!("该程序自动还原了窗口状态，无法保持置顶：{}", title));
                    } else {
                        notify_cached(format!("置顶未生效（错误码 {}）：目标可能以管理员身份运行 · {}", code, title));
                    }
                }
            }
        }
        WORKER_STARTED.store(false, Ordering::SeqCst);
    });
}

fn enqueue_job(job: TopJob) {
    ensure_worker();
    let tx = JOB_TX.lock().ok().and_then(|g| g.clone());
    if let Some(tx) = tx {
        let _ = tx.send(job);
    }
}

pub fn toggle_at_cursor(app: &AppHandle) {
    if let Ok(mut g) = APP_HANDLE.lock() {
        *g = Some(app.clone());
    }
    ensure_worker();
    ensure_badge_thread();
    // 目标解析只做纯内核查询，不阻塞；真正的跨进程 SetWindowPos 交给 worker 线程
    let hwnd = unsafe { resolve_target_hwnd() };
    if hwnd.is_null() {
        notify_main_thread(app, "未找到可置顶的窗口（把鼠标移到目标窗口上再按快捷键）".into());
        return;
    }
    enqueue_job(TopJob::Toggle(hwnd as isize));
}

fn ensure_badge_thread() {
    if BADGE_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| unsafe { badge_thread_main() });
}

unsafe extern "system" fn badge_wnd_proc(hwnd: HWND, msg: u32, wparam: usize, lparam: isize) -> isize {
    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            if !hdc.is_null() {
                let mut rc: RECT = std::mem::zeroed();
                GetClientRect(hwnd, &mut rc);
                let bg = CreateSolidBrush(0x004D48E5); // #E5484D
                if !bg.is_null() {
                    FillRect(hdc, &rc, bg);
                    DeleteObject(bg as *mut core::ffi::c_void);
                }
                let white_brush = CreateSolidBrush(0x00FFFFFF);
                let old_b = if !white_brush.is_null() { SelectObject(hdc, white_brush as *mut core::ffi::c_void) } else { std::ptr::null_mut() };
                let cx = (rc.right - rc.left) as f32 / 2.0;
                let cy = (rc.bottom - rc.top) as f32 / 2.0;
                let scale = (cx / 14.0).min(cy / 14.0);
                let ang = -0.62f32;
                let cos_a = ang.cos();
                let sin_a = ang.sin();
                let make_quad = |pts: &[(f32, f32)]| -> Vec<POINT> {
                    pts.iter()
                        .map(|(x, y)| POINT {
                            x: (cx + (x * cos_a - y * sin_a) * scale).round() as i32,
                            y: (cy + (x * sin_a + y * cos_a) * scale).round() as i32,
                        })
                        .collect()
                };
                let flange = make_quad(&[(-8.0, -8.5), (8.0, -8.5), (8.0, -5.0), (-8.0, -5.0)]);
                let head = make_quad(&[(-5.2, -5.0), (5.2, -5.0), (4.2, 2.5), (-4.2, 2.5)]);
                if !white_brush.is_null() {
                    Polygon(hdc, flange.as_ptr(), flange.len() as i32);
                    Polygon(hdc, head.as_ptr(), head.len() as i32);
                }
                if !old_b.is_null() {
                    SelectObject(hdc, old_b);
                }
                if !white_brush.is_null() {
                    DeleteObject(white_brush as *mut core::ffi::c_void);
                }
                let tip_a = make_quad(&[(0.0, 2.0)]);
                let tip_b = make_quad(&[(0.0, 11.5)]);
                let pen = CreatePen(PS_SOLID, (2.0 * scale).round().max(2.0) as i32, 0x00FFFFFF);
                let old_p = if !pen.is_null() { SelectObject(hdc, pen as *mut core::ffi::c_void) } else { std::ptr::null_mut() };
                MoveToEx(hdc, tip_a[0].x, tip_a[0].y, std::ptr::null_mut());
                LineTo(hdc, tip_b[0].x, tip_b[0].y);
                if !old_p.is_null() {
                    SelectObject(hdc, old_p);
                }
                if !pen.is_null() {
                    DeleteObject(pen as *mut core::ffi::c_void);
                }
            }
            EndPaint(hwnd, &ps);
            0
        }
        WM_LBUTTONUP => {
            let target = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as HWND;
            if !target.is_null() {
                // 立即做非阻塞反馈并投递到 worker：不在窗口过程里做跨进程 SetWindowPos / 弹 toast
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                if let Ok(mut set) = PINNED_TARGETS.lock() {
                    set.remove(&(target as isize));
                }
                ShowWindow(hwnd, SW_HIDE);
                enqueue_job(TopJob::SetState(target as isize, false));
                return 0;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

struct BadgeEntry {
    hwnd: HWND,
    last_x: i32,
    last_y: i32,
    last_w: i32,
    last_h: i32,
    hidden: bool,
}

unsafe fn window_dpi_scale(hwnd: HWND) -> f32 {
    let hdc = GetDC(hwnd);
    if hdc.is_null() {
        return 1.0;
    }
    let dpi = GetDeviceCaps(hdc, LOGPIXELSX as i32);
    ReleaseDC(hwnd, hdc);
    if dpi > 0 { (dpi as f32 / 96.0).clamp(0.8, 3.0) } else { 1.0 }
}

fn target_badge_size(target: HWND) -> (i32, RECT) {
    unsafe {
        let mut frame: RECT = std::mem::zeroed();
        let hr = DwmGetWindowAttribute(
            target,
            DWMWA_EXTENDED_FRAME_BOUNDS as u32,
            &mut frame as *mut RECT as *mut core::ffi::c_void,
            std::mem::size_of::<RECT>() as u32,
        );
        if hr != 0 || frame.right - frame.left < 80 {
            if GetWindowRect(target, &mut frame) == 0 {
                return (26, RECT { left: 0, top: 0, right: 26, bottom: 26 });
            }
        }
        let scale = window_dpi_scale(target);
        let mut cap: RECT = std::mem::zeroed();
        let hr2 = DwmGetWindowAttribute(
            target,
            DWMWA_CAPTION_BUTTON_BOUNDS_NUM,
            &mut cap as *mut RECT as *mut core::ffi::c_void,
            std::mem::size_of::<RECT>() as u32,
        );
        let cap_w = cap.right - cap.left;
        let cap_h = cap.bottom - cap.top;
        let cap_sane = hr2 == 0
            && cap_w >= (60.0 * scale) as i32
            && cap_h >= (16.0 * scale) as i32
            && cap_h < (80.0 * scale) as i32
            && cap.left >= frame.left + (frame.right - frame.left) / 3
            && cap.right <= frame.right + 4
            && cap.top >= frame.top - 4
            && cap.top < frame.top + (120.0 * scale) as i32;
        if cap_sane {
            let s = ((cap_h as f32) * 0.82).round().clamp(22.0, 34.0) as i32;
            let x = (cap.left - s - 6).max(frame.left + 12);
            let y = (cap.top + ((cap_h - s) / 2)).clamp(frame.top + 4, frame.top + (90.0 * scale) as i32);
            (s, RECT { left: x, top: y, right: x + s, bottom: y + s })
        } else {
            let btn_w = (46.0 * scale).round() as i32;
            let s = (25.0 * scale).round().clamp(24.0, 32.0) as i32;
            let max_x = (frame.right - s - (10.0 * scale) as i32).max(frame.left + 12);
            let x = (frame.right - 3 * btn_w - s - (10.0 * scale) as i32).clamp(frame.left + 12, max_x);
            let y = (frame.top + (6.0 * scale).round() as i32)
                .min(frame.top + (90.0 * scale) as i32 - s)
                .max(frame.top + 4);
            (s, RECT { left: x, top: y, right: x + s, bottom: y + s })
        }
    }
}

unsafe fn badge_thread_main() {
    let cls = screen::to_wide(BADGE_CLASS);
    let title = screen::to_wide("点击取消置顶");
    let mut wc: WNDCLASSW = std::mem::zeroed();
    wc.lpfnWndProc = Some(badge_wnd_proc);
    wc.lpszClassName = cls.as_ptr();
    wc.hCursor = LoadCursorW(std::ptr::null_mut(), IDC_HAND);
    if RegisterClassW(&wc) == 0 {
        BADGE_STARTED.store(false, Ordering::SeqCst);
        return;
    }
    let mut badges: HashMap<isize, BadgeEntry> = HashMap::new();
    let mut tick_counter: u32 = 0;
    loop {
        // 先把本轮到达的消息（含跨线程发来的同步消息）泵完，保持消息队列畅通
        for _ in 0..32 {
            let mut msg: windows_sys::Win32::UI::WindowsAndMessaging::MSG = std::mem::zeroed();
            if PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) == 0 {
                break;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        tick_counter = tick_counter.wrapping_add(1);
        if tick_counter % 25 == 0 {
            let fg = GetForegroundWindow();
            if is_external_target(fg) {
                if let Ok(mut g) = LAST_EXT_FG.lock() {
                    *g = fg as isize;
                }
            }
        }
        let want: HashSet<isize> = PINNED_TARGETS.lock().map(|s| s.clone()).unwrap_or_default();

        {
            let _op_guard = OP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            // 清理已取消 / 窗口已销毁 / 已关闭图钉的徽章
            let mut dead: Vec<isize> = Vec::new();
            for (t, entry) in badges.iter() {
                let thwnd = *t as HWND;
                let target_alive = IsWindow(thwnd) != 0;
                if !want.contains(t) || !target_alive || GetWindowLongPtrW(entry.hwnd, GWLP_USERDATA) == 0 {
                    DestroyWindow(entry.hwnd);
                    dead.push(*t);
                    if target_alive {
                        // 目标仍在但已取消置顶：同步清理 PINNED_TARGETS（已在 worker 同步过）
                        if let Ok(mut s) = PINNED_TARGETS.lock() {
                            s.remove(t);
                        }
                    }
                }
            }
            for t in dead {
                badges.remove(&t);
            }

            // 更新位置/最小化隐藏，并按需创建无 owner 徽章
            for t in &want {
                let thwnd = *t as HWND;
                if is_shell_desktop_or_tray(thwnd) || IsWindow(thwnd) == 0 || !is_topmost_now(thwnd) {
                    continue;
                }
                if let Some(entry) = badges.get_mut(t) {
                    if IsWindowVisible(thwnd) == 0 || IsIconic(thwnd) != 0 || is_cloaked(thwnd) {
                        if !entry.hidden {
                            ShowWindow(entry.hwnd, SW_HIDE);
                            entry.hidden = true;
                        }
                        continue;
                    }
                    let (size, r) = target_badge_size(thwnd);
                    let w = r.right - r.left;
                    let h = r.bottom - r.top;
                    if w != entry.last_w || h != entry.last_h {
                        SetWindowRgn(entry.hwnd, CreateRoundRectRgn(0, 0, w + 1, h + 1, size / 2, size / 2), 1);
                    }
                    let pos_changed = r.left != entry.last_x || r.top != entry.last_y || w != entry.last_w || h != entry.last_h;
                    let reassert_z = tick_counter % 25 == 0; // 每秒重排一次 TOPMOST 顶层，NOOWNERZORDER 不碰目标 Z 序
                    if pos_changed || reassert_z || entry.hidden {
                        SetWindowPos(
                            entry.hwnd,
                            HWND_TOPMOST,
                            r.left,
                            r.top,
                            w,
                            h,
                            SWP_NOACTIVATE | SWP_NOOWNERZORDER | if entry.hidden || pos_changed { SWP_SHOWWINDOW } else { SWP_NOMOVE | SWP_NOSIZE },
                        );
                        entry.last_x = r.left;
                        entry.last_y = r.top;
                        entry.last_w = w;
                        entry.last_h = h;
                        entry.hidden = false;
                    }
                } else {
                    if IsWindowVisible(thwnd) == 0 || IsIconic(thwnd) != 0 || is_cloaked(thwnd) {
                        continue;
                    }
                    let (size, r) = target_badge_size(thwnd);
                    let w = r.right - r.left;
                    let h = r.bottom - r.top;
                    // 关键：无跨进程 owner（hWndParent=null），直接在最终坐标创建，避免先闪现在左上角/一边
                    let bhwnd = CreateWindowExW(
                        WS_EX_TOPMOST as u32 | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                        cls.as_ptr(),
                        title.as_ptr(),
                        WS_POPUP,
                        r.left,
                        r.top,
                        w,
                        h,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null(),
                    );
                    if !bhwnd.is_null() {
                        SetWindowLongPtrW(bhwnd, GWLP_USERDATA, thwnd as isize);
                        SetWindowRgn(bhwnd, CreateRoundRectRgn(0, 0, w + 1, h + 1, size / 2, size / 2), 1);
                        SetWindowPos(bhwnd, HWND_TOPMOST, r.left, r.top, w, h, SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW);
                        badges.insert(*t, BadgeEntry { hwnd: bhwnd, last_x: r.left, last_y: r.top, last_w: w, last_h: h, hidden: false });
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc as test_mpsc;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DefWindowProcW, PeekMessageW, PostMessageW, RegisterClassW, MSG, WNDCLASSW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };

    unsafe extern "system" fn test_wnd_proc(hwnd: HWND, msg: u32, wparam: usize, lparam: isize) -> isize {
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    unsafe fn make_test_window(tag: &str) -> HWND {
        let cls = screen::to_wide(&format!("ShunQiTopTest_{}", tag));
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.lpfnWndProc = Some(test_wnd_proc);
        wc.lpszClassName = cls.as_ptr();
        RegisterClassW(&wc);
        let h = CreateWindowExW(0, cls.as_ptr(), cls.as_ptr(), WS_OVERLAPPEDWINDOW | WS_VISIBLE, 30, 30, 260, 160, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null());
        assert!(!h.is_null());
        h
    }

    #[test]
    fn topmost_toggle_roundtrip_and_live_state() {
        unsafe {
            let h = make_test_window("roundtrip");
            for case in 0..3 {
                assert!(set_topmost_state(h, true).is_ok(), "case {} set true failed", case);
                assert!(is_topmost_now(h), "case {} should be top", case);
                assert!(set_topmost_state(h, false).is_ok(), "case {} set false failed", case);
                assert!(!is_topmost_now(h), "case {} should not be top", case);
            }
            let (bs, br) = target_badge_size(h);
            assert!(bs >= 20 && br.right > br.left && br.bottom > br.top);
            assert!(br.left >= 20 && br.right <= 30 + 260 + 20, "badge rect out of window: {}..{}", br.left, br.right);
            DestroyWindow(h);
        }
    }

    #[test]
    fn topmost_cancel_with_live_badge_stress_no_deadlock() {
        unsafe {
            // 模拟真实死锁场景：图钉徽章线程高频 SetWindowPos + worker 线程高频切换置顶 + 跨线程同步消息泵
            ensure_badge_thread();
            let h = make_test_window("stress");
            let hval = h as isize;
            if let Ok(mut s) = PINNED_TARGETS.lock() {
                s.insert(hval);
            }
            let (done_tx, done_rx) = test_mpsc::channel();
            std::thread::spawn(move || {
                for i in 0..25 {
                    let on = i % 2 == 0;
                    let _ = set_topmost_state(hval as HWND, on);
                }
                let _ = set_topmost_state(hval as HWND, false);
                let _ = done_tx.send(());
            });
            let deadline = std::time::Instant::now() + Duration::from_secs(15);
            let mut finished = false;
            while std::time::Instant::now() < deadline {
                if done_rx.try_recv().is_ok() {
                    finished = true;
                    break;
                }
                // 模拟 UI 消息泵，确保 worker 发来的任何同步窗口消息都能被处理
                for _ in 0..16 {
                    let mut msg: MSG = std::mem::zeroed();
                    if PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) == 0 {
                        break;
                    }
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            if let Ok(mut s) = PINNED_TARGETS.lock() {
                s.remove(&hval);
            }
            std::thread::sleep(Duration::from_millis(100));
            assert!(finished, "topmost toggle worker hung (>15s) while badge was live -> deadlock!");
            assert!(!is_topmost_now(h));
            DestroyWindow(h);
        }
    }

    #[test]
    fn window_title_timeout_safe() {
        unsafe {
            let h = make_test_window("title");
            let t = window_title_short(h);
            assert_eq!(t, "ShunQiTopTest_title");
            DestroyWindow(h);
        }
    }

    struct BadgeFind { target_val: isize, found: HWND }
    unsafe extern "system" fn find_badge_cb(hwnd: HWND, lparam: isize) -> i32 {
        let ctx = &mut *(lparam as *mut BadgeFind);
        let mut buf = [0u16; 128];
        let n = GetClassNameW(hwnd, buf.as_mut_ptr(), 128);
        if n > 0 {
            let name = String::from_utf16_lossy(&buf[..n as usize]);
            if name == BADGE_CLASS && GetWindowLongPtrW(hwnd, GWLP_USERDATA) == ctx.target_val {
                ctx.found = hwnd;
                return 0;
            }
        }
        1
    }

    #[test]
    fn real_badge_click_cancels_topmost_without_freeze() {
        unsafe {
            // 与线上一致的完整链路：enqueue worker 置顶 -> 徽章线程弹出图钉 -> 鼠标点击图钉 WM_LBUTTONUP -> worker 取消
            APP_HANDLE.lock().ok().map(|mut g| { *g = None; });
            ensure_badge_thread();
            ensure_worker();
            let h = make_test_window("badgeclick");
            let hv = h as isize;

            let pump_until = |pred: &dyn Fn() -> bool, timeout_ms: u64| -> bool {
                let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms);
                while std::time::Instant::now() < deadline {
                    for _ in 0..16 {
                        let mut msg: MSG = std::mem::zeroed();
                        if PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) == 0 { break; }
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    if pred() { return true; }
                    std::thread::sleep(Duration::from_millis(10));
                }
                false
            };

            enqueue_job(TopJob::SetState(hv, true));
            assert!(pump_until(&|| is_topmost_now(h), 5000), "worker failed to set topmost in 5s");

            let find_badge = || -> HWND {
                let mut c = BadgeFind { target_val: hv, found: std::ptr::null_mut() };
                EnumWindows(Some(find_badge_cb), &mut c as *mut BadgeFind as isize);
                c.found
            };
            assert!(pump_until(&|| { !find_badge().is_null() }, 5000), "badge window did not appear within 5s");

            // 投递真实点击消息到图钉窗口，并持续泵测试线程消息模拟不卡死的桌面
            assert_ne!(PostMessageW(find_badge(), WM_LBUTTONUP, 0, 0), 0);
            assert!(pump_until(&|| !is_topmost_now(h), 8000), "window did not cancel topmost after badge click (possible freeze)");
            assert!(pump_until(&|| { find_badge().is_null() }, 4000), "badge did not disappear after cancel");

            DestroyWindow(h);
        }
    }
}
