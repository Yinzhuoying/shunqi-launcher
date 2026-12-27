use crate::config::WindowFrame;
use once_cell::sync::Lazy;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, Position, Size};
use windows_sys::Win32::Foundation::POINT;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetWindowLongPtrW, SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos,
    GWL_EXSTYLE, LWA_ALPHA, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    WS_EX_LAYERED,
};

pub static CURRENT_FRAME: Lazy<Mutex<WindowFrame>> = Lazy::new(|| Mutex::new(WindowFrame::default()));
static AUTO_DOCK: Lazy<Mutex<bool>> = Lazy::new(|| Mutex::new(true));

pub fn set_auto_dock(enabled: bool) {
    if let Ok(mut g) = AUTO_DOCK.lock() {
        *g = enabled;
    }
}

pub fn auto_dock_enabled() -> bool {
    AUTO_DOCK.lock().map(|g| *g).unwrap_or(true)
}

pub fn update_frame(frame: &WindowFrame) {
    if let Ok(mut g) = CURRENT_FRAME.lock() {
        *g = frame.clone();
    }
}

/// 用 Win32 顶层窗口 LWA_ALPHA 做真实透明（WebView2 子窗口一并半透明），而非 CSS 把颜色混灰
pub fn apply_opacity(win: &tauri::WebviewWindow, opacity: f64) -> Result<(), String> {
    let hwnd = win.hwnd().map_err(|e| e.to_string())?.0;
    unsafe {
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        if ex & WS_EX_LAYERED as isize == 0 {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex | WS_EX_LAYERED as isize);
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED | SWP_NOACTIVATE,
            );
        }
        let alpha = (opacity.clamp(0.2, 1.0) * 255.0).round() as u8;
        if SetLayeredWindowAttributes(hwnd, 0, alpha, LWA_ALPHA) == 0 {
            return Err("设置窗口不透明度失败".into());
        }
    }
    Ok(())
}

/// 当前窗口所在显示器的工作矩形（物理像素，统一坐标系避免 DPI 换算误差）
fn monitor_bounds(app: &AppHandle) -> (i32, i32, i32, i32) {
    let win = match app.get_webview_window("main") {
        Some(w) => w,
        None => return (0, 0, 1920, 1080),
    };
    if let Ok(Some(mon)) = win.current_monitor() {
        let p = mon.position();
        let s = mon.size();
        return (p.x, p.y, p.x + s.width as i32, p.y + s.height as i32);
    }
    (0, 0, 1920, 1080)
}

/// 全部使用物理像素：收起时只留 8px 触发边贴在对应屏幕边缘外侧
fn target_xy(frame: &WindowFrame, mon: (i32, i32, i32, i32)) -> (i32, i32) {
    if !frame.collapsed {
        return (frame.x, frame.y);
    }
    let (l, t, r, _) = mon;
    let w = frame.width as i32;
    let h = frame.height as i32;
    match frame.edge.as_str() {
        "left" => (l - w + 8, frame.y),
        "right" => (r - 8, frame.y),
        "top" => (frame.x, t - h + 8),
        _ => (frame.x, frame.y),
    }
}

pub fn apply_frame(app: &AppHandle, frame: &WindowFrame) -> Result<(), String> {
    let win = app
        .get_webview_window("main")
        .ok_or_else(|| "主窗口不存在".to_string())?;
    let (x, y) = target_xy(frame, monitor_bounds(app));
    win.set_position(Position::Physical(PhysicalPosition::new(x, y)))
        .map_err(|e| e.to_string())?;
    win.set_size(Size::Physical(PhysicalSize::new(frame.width, frame.height)))
        .map_err(|e| e.to_string())?;
    update_frame(frame);
    Ok(())
}

pub fn animate_frame(app: &AppHandle, from: &WindowFrame, to: &WindowFrame, duration_ms: u64) {
    let app = app.clone();
    let from = from.clone();
    let to = to.clone();
    std::thread::spawn(move || {
        let mon = monitor_bounds(&app);
        let (fx, fy) = target_xy(&from, mon);
        let (tx, ty) = target_xy(&to, mon);
        let steps = 10u64;
        let step_ms = (duration_ms.max(40) / steps).max(8);
        for s in 1..=steps {
            let t = s as f64 / steps as f64;
            let x = fx as f64 + (tx - fx) as f64 * t;
            let y = fy as f64 + (ty - fy) as f64 * t;
            if let Some(win) = app.get_webview_window("main") {
                let _ = win.set_position(Position::Physical(PhysicalPosition::new(
                    x.round() as i32,
                    y.round() as i32,
                )));
            }
            std::thread::sleep(Duration::from_millis(step_ms));
        }
        let _ = apply_frame(&app, &to);
    });
}

fn near_edge(edge: &str, pos_x: i32, pos_y: i32, w: i32, h: i32, mon: (i32, i32, i32, i32)) -> bool {
    let (l, t, r, _) = mon;
    let threshold = 10;
    match edge {
        "left" => pos_x <= l + threshold && pos_x >= l - w + 4,
        "right" => pos_x + w >= r - threshold && pos_x < r - 4,
        "top" => pos_y <= t + threshold && pos_y >= t - h + 4,
        _ => false,
    }
}

/// 后台轮询鼠标位置，实现贴边唤出与鼠标离开自动收起
pub fn start_dock_watcher(app: AppHandle) {
    std::thread::spawn(move || {
        let mut outside_since: Option<Instant> = None;
        loop {
            std::thread::sleep(Duration::from_millis(120));
            if !auto_dock_enabled() {
                continue;
            }
            let frame = match CURRENT_FRAME.lock() {
                Ok(g) => g.clone(),
                Err(_) => continue,
            };
            let win = match app.get_webview_window("main") {
                Some(w) => w,
                None => continue,
            };
            let (Ok(pos), Ok(size)) = (win.outer_position(), win.outer_size()) else {
                continue;
            };
            let (w, h) = (size.width as i32, size.height as i32);
            let mon = monitor_bounds(&app);
            let mut pt: POINT = unsafe { std::mem::zeroed() };
            unsafe { GetCursorPos(&mut pt) };
            let (cx, cy) = (pt.x, pt.y);
            let dragging = unsafe { (GetAsyncKeyState(0x0001) as u16) & 0x8000 } != 0;

            // 拖到屏幕左/右/上边缘自动吸附
            if frame.edge.is_empty() && !frame.collapsed && dragging {
                let threshold = 10;
                let mut next = frame.clone();
                if pos.x <= mon.0 + threshold {
                    next.edge = "left".into();
                    next.x = mon.0;
                } else if pos.x + w >= mon.2 - threshold {
                    next.edge = "right".into();
                    next.x = mon.2 - w;
                } else if pos.y <= mon.1 + threshold {
                    next.edge = "top".into();
                    next.y = mon.1;
                }
                if !next.edge.is_empty() {
                    let _ = apply_frame(&app, &next);
                    let _ = win.emit("frame-changed", ());
                    outside_since = None;
                    continue;
                }
            }

            if frame.edge.is_empty() {
                continue;
            }

            if frame.collapsed {
                // 收起状态下窗口本身在屏幕外，唤出热区按屏幕边缘判断
                let near = match frame.edge.as_str() {
                    "left" => cx >= mon.0 && cx <= mon.0 + 10,
                    "right" => cx <= mon.2 && cx >= mon.2 - 10,
                    "top" => cy >= mon.1 && cy <= mon.1 + 10,
                    _ => false,
                };
                if near {
                    let mut next = frame.clone();
                    next.collapsed = false;
                    animate_frame(&app, &frame, &next, 180);
                    let _ = win.set_focus();
                    let _ = win.emit("focus-search", ());
                    outside_since = None;
                    continue;
                }
            } else {
                // 用户把已停靠的窗口拖离原边缘时解除停靠，避免永远无法脱离贴边模式
                if !dragging && !near_edge(&frame.edge, pos.x, pos.y, w, h, mon) {
                    let mut next = frame.clone();
                    next.edge = String::new();
                    next.collapsed = false;
                    next.x = pos.x;
                    next.y = pos.y;
                    update_frame(&next);
                    let _ = win.emit("frame-changed", ());
                    continue;
                }
                let inside = cx >= pos.x && cx <= pos.x + w && cy >= pos.y && cy <= pos.y + h;
                if inside {
                    outside_since = None;
                } else {
                    let since = *outside_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= Duration::from_millis(1100) {
                        let mut next = frame.clone();
                        next.collapsed = true;
                        animate_frame(&app, &frame, &next, 180);
                        outside_since = None;
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapsed_target_xy_sticks_to_actual_monitor_edges() {
        let mon = (0, 0, 1920, 1040);
        let mut f = WindowFrame { width: 1000, height: 600, collapsed: true, ..WindowFrame::default() };
        f.edge = "left".into();
        assert_eq!(target_xy(&f, mon), (0 - 1000 + 8, f.y));
        f.edge = "right".into();
        assert_eq!(target_xy(&f, mon), (1920 - 8, f.y));
        f.edge = "top".into();
        assert_eq!(target_xy(&f, mon), (f.x, -600 + 8));
        // 负坐标副屏同样按该屏右边缘计算
        assert_eq!(target_xy(&f, (-1920, 0, 0, 1040)).0, f.x);
        f.edge = "right".into();
        assert_eq!(target_xy(&f, (-1920, 0, 0, 1040)), (-8, f.y));
        assert!(near_edge("right", 930, 100, 1000, 600, mon));
        assert!(!near_edge("right", 200, 100, 1000, 600, mon));
    }
}
