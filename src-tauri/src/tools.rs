//! 小工具基础设施：Toast 轻提示、多开贴图、窗口置顶、全局快捷键统一分发
use crate::clip;
use crate::config::Config;
use crate::screen;
use once_cell::sync::Lazy;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, RwLock};
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder};
use windows_sys::Win32::Foundation::POINT;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetWindowLongPtrW, SetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE, HWND_TOPMOST,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, WS_EX_LAYERED, WS_EX_TRANSPARENT,
};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};

static PIN_SEQ: AtomicU32 = AtomicU32::new(1);
static PIN_DATA: Lazy<Mutex<HashMap<String, serde_json::Value>>> = Lazy::new(|| Mutex::new(HashMap::new()));
static TOAST_MSG: Lazy<Mutex<String>> = Lazy::new(|| Mutex::new(String::new()));
static HOTKEY_MAP: Lazy<RwLock<HashMap<u32, String>>> = Lazy::new(|| RwLock::new(HashMap::new()));
static REGISTERED: Lazy<Mutex<Vec<String>>> = Lazy::new(|| Mutex::new(Vec::new()));
static LAST_HK_FAILED: Lazy<Mutex<Vec<String>>> = Lazy::new(|| Mutex::new(Vec::new()));

pub fn default_tool_hotkeys() -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    m.insert("shot".into(), "Ctrl+Alt+X".into());
    m.insert("longshot".into(), "Ctrl+Alt+S".into());
    m.insert("record".into(), "Ctrl+Alt+R".into());
    m.insert("clip".into(), "Ctrl+Alt+V".into());
    m.insert("topmost".into(), "Ctrl+Alt+T".into());
    m.insert("pin_clipboard".into(), "Ctrl+Alt+P".into());
    m
}

fn merge_tool_hotkeys(stored: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut m = default_tool_hotkeys();
    for (k, v) in stored {
        m.insert(k.clone(), v.clone());
    }
    m
}

fn reserved_hotkey(hk: &str) -> bool {
    let l = hk.to_lowercase();
    l.contains("super") || l.contains("win") || l == "alt+space"
}

/// 重新同步所有快捷键到全局快捷键插件（统一走 register + 全局 with_handler 分发，避免修改热键后失效）
pub fn sync_hotkeys(app: &AppHandle) -> Vec<String> {
    let mgr = app.global_shortcut();
    let old: Vec<String> = REGISTERED.lock().map(|mut v| std::mem::take(&mut *v)).unwrap_or_default();
    for k in old {
        let _ = mgr.unregister(k.as_str());
    }
    if let Ok(mut map) = HOTKEY_MAP.write() {
        map.clear();
    }

    let cfg = Config::load();
    let mut pairs: Vec<(String, String)> = Vec::new();
    if !cfg.settings.hotkey.trim().is_empty() {
        pairs.push(("main".into(), cfg.settings.hotkey.trim().to_string()));
    }
    for (action, hk) in merge_tool_hotkeys(&cfg.settings.tool_hotkeys) {
        if !hk.trim().is_empty() {
            pairs.push((action, hk.trim().to_string()));
        }
    }

    let mut seen: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    for (action, hk) in pairs {
        let low = hk.to_lowercase();
        if reserved_hotkey(&hk) || seen.iter().any(|s| s.to_lowercase() == low) {
            continue;
        }
        match mgr.register(hk.as_str()) {
            Ok(_) => {
                if let Ok(sc) = hk.parse::<Shortcut>() {
                    if let Ok(mut map) = HOTKEY_MAP.write() {
                        map.insert(sc.id(), action);
                    }
                }
                seen.push(hk.clone());
                if let Ok(mut reg) = REGISTERED.lock() {
                    reg.push(hk);
                }
            }
            Err(_) => failed.push(hk),
        }
    }
    if let Ok(mut g) = LAST_HK_FAILED.lock() {
        *g = failed.clone();
    }
    failed
}

/// 返回当前因被其它软件占用等原因未能在 Windows 注册成功的全局快捷键列表
#[tauri::command]
pub fn get_failed_hotkeys() -> Vec<String> {
    LAST_HK_FAILED.lock().map(|v| v.clone()).unwrap_or_default()
}

/// 把闭包作为独立 Task 投递到主线程事件循环的下一轮执行（绝不内联同步执行）。
///
/// 关键原因：tauri-runtime-wry 的 `run_on_main_thread` 在调用线程已是主线程时，会
/// 直接在原栈帧内同步执行闭包。而 Tauri 的非 async 命令（`run_tool_action` 等）本身
/// 就运行在主线程的 WebView2 IPC 回调栈里，若此时内联 `WebviewWindowBuilder::build()`
/// 新建 WebView2 窗口，会在 WebView2 消息回调内部嵌套初始化新控制器导致主线程死锁。
/// 通过 `tauri::async_runtime::spawn` 切到后台工作线程再 `run_on_main_thread`，强制走
/// `EventLoopProxy::send_event` 排队，等当前 IPC 回调彻底退出后由事件循环干净执行。
pub fn post_main_task<F>(app: &AppHandle, f: F)
where
    F: FnOnce() + Send + 'static,
{
    let app2 = app.clone();
    tauri::async_runtime::spawn(async move {
        let _ = app2.run_on_main_thread(f);
    });
}

pub fn on_hotkey_event(app: &AppHandle, shortcut: &Shortcut, state: ShortcutState) {
    if state != ShortcutState::Pressed {
        return;
    }
    let action = HOTKEY_MAP.read().ok().and_then(|m| m.get(&shortcut.id()).cloned());
    if let Some(act) = action {
        if act == "record" && crate::rec::is_recording() {
            // 录制中再按 Ctrl+Alt+R：直接在当前线程原子置停止位并立即隐藏控制条，不依赖主线程消息泵
            crate::rec::request_stop();
            crate::rec::hide_recbar_now();
            return;
        }
        let app2 = app.clone();
        post_main_task(app, move || dispatch_action(&app2, &act));
    }
}

/// 在主线程执行具体小工具动作（悬浮球菜单、快捷菜单按钮、全局热键共用同一入口）
pub fn dispatch_action(app: &AppHandle, action: &str) {
    if let Some(popup) = app.get_webview_window("popup") {
        if action != "main" {
            let _ = popup.hide();
        }
    }
    match action {
        "main" => toggle_main(app),
        "shot" => crate::capture::start_screenshot(app, "normal"),
        "longshot" => crate::capture::start_screenshot(app, "long"),
        "record" => {
            if crate::rec::is_recording() {
                crate::rec::request_stop();
                crate::rec::hide_recbar_now();
                notify(app, "正在结束录制并生成预览…");
            } else {
                crate::capture::start_screenshot(app, "record");
            }
        }
        "clip" => clip::toggle_clip_window(app),
        "topmost" => toggle_window_topmost(app),
        "pin_clipboard" => pin_clipboard_current(app),
        _ => {}
    }
}

fn toggle_main(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        if win.is_visible().unwrap_or(false) {
            let _ = win.hide();
        } else {
            let _ = win.show();
            let _ = win.set_focus();
            let _ = win.emit("focus-search", ());
        }
    }
}

#[tauri::command]
pub fn run_tool_action(action: String, app: AppHandle) -> Result<(), String> {
    // 绝不内联 dispatch_action：必须从非主线程投递为事件循环独立 Task，避免 WebView2 IPC 栈内嵌套建窗死锁
    let app2 = app.clone();
    post_main_task(&app, move || dispatch_action(&app2, &action));
    Ok(())
}

#[tauri::command]
pub fn get_tool_hotkeys() -> BTreeMap<String, String> {
    let mut m = merge_tool_hotkeys(&Config::load().settings.tool_hotkeys);
    m.insert("main".into(), Config::load().settings.hotkey);
    m
}

#[tauri::command]
pub fn set_tool_hotkey(action: String, hotkey: String, app: AppHandle) -> Result<bool, String> {
    let hk = hotkey.trim().to_string();
    if !hk.is_empty() && reserved_hotkey(&hk) {
        return Ok(false);
    }
    let old_cfg = Config::load();
    let mut new_cfg = old_cfg.clone();
    if action == "main" {
        new_cfg.settings.hotkey = hk.clone();
    } else {
        new_cfg.settings.tool_hotkeys.insert(action.clone(), hk.clone());
    }
    new_cfg.save()?;
    let failed = sync_hotkeys(&app);
    let bad = !hk.is_empty() && failed.iter().any(|f| f.to_lowercase() == hk.to_lowercase());
    if bad {
        // 快捷键被其它程序占用：回滚配置并恢复原绑定
        let _ = old_cfg.save();
        sync_hotkeys(&app);
        return Ok(false);
    }
    Ok(true)
}


// ==================== Toast 轻提示 ====================
#[derive(Clone, Serialize)]
struct ToastPayload {
    text: String,
}

#[tauri::command]
pub fn get_toast_msg() -> String {
    TOAST_MSG.lock().map(|s| s.clone()).unwrap_or_default()
}

pub fn notify(app: &AppHandle, msg: &str) {
    let text = msg.to_string();
    if let Ok(mut s) = TOAST_MSG.lock() {
        *s = text.clone();
    }
    // toast 首次创建同样不能在 WebView2 IPC 回调栈内内联 build，统一投递为独立主线程 Task
    let app2 = app.clone();
    post_main_task(app, move || {
        let app: &AppHandle = &app2;
        if let Some(win) = app.get_webview_window("toast") {
            let _ = win.emit("toast-msg", ToastPayload { text });
            let _ = win.show();
            position_toast(&win);
            return;
        }
        let created = WebviewWindowBuilder::new(app, "toast", WebviewUrl::App("tools/toast.html".into()))
            .title("")
            .inner_size(360.0, 52.0)
            .decorations(false)
            .transparent(true)
            .resizable(false)
            .always_on_top(true)
            .skip_taskbar(true)
            .shadow(false)
            .focused(false)
            .build();
        if let Ok(win) = created {
            position_toast(&win);
            let _ = win.show();
        }
    });
}

fn position_toast(win: &tauri::WebviewWindow) {
    let (cx, cy) = unsafe {
        let mut p: POINT = std::mem::zeroed();
        GetCursorPos(&mut p);
        (p.x, p.y)
    };
    let work = screen::work_area_at(cx, cy);
    if let Ok(sz) = win.outer_size() {
        let x = work.left + ((work.right - work.left) - sz.width as i32) / 2;
        let y = work.top + 48;
        let _ = win.set_position(tauri::Position::Physical(tauri::PhysicalPosition::new(x, y)));
    }
}

// ==================== 窗口置顶 ====================
pub fn toggle_window_topmost(app: &AppHandle) {
    crate::topmost::toggle_at_cursor(app);
}

// ==================== 贴图窗口 ====================
fn set_hwnd_clickthrough(win: &tauri::WebviewWindow, on: bool) {
    if let Ok(h) = win.hwnd() {
        unsafe {
            let hwnd = h.0;
            let mut ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            if on {
                ex |= WS_EX_LAYERED as isize;
                ex |= WS_EX_TRANSPARENT as isize;
            } else {
                ex &= !(WS_EX_TRANSPARENT as isize);
            }
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex);
            SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED);
        }
    }
}

pub fn set_all_pins_clickthrough(app: &AppHandle, on: bool) {
    for (label, win) in app.webview_windows() {
        if label.starts_with("pin-") {
            set_hwnd_clickthrough(&win, on);
        }
    }
}

fn create_pin_window(
    app: &AppHandle,
    payload: serde_json::Value,
    init_w: u32,
    init_h: u32,
    place: Option<(i32, i32)>,
    clickthrough: bool,
) {
    let n = PIN_SEQ.fetch_add(1, Ordering::SeqCst);
    let label = format!("pin-{}", n);
    if let Ok(mut map) = PIN_DATA.lock() {
        map.insert(label.clone(), payload);
    }
    let (px, py) = match place {
        Some(pt) => pt,
        None => unsafe {
            let mut p: POINT = std::mem::zeroed();
            GetCursorPos(&mut p);
            (0, 0)
        },
    };
    let work = screen::work_area_at(px, py);
    let mut w = init_w.max(80) as f64;
    let mut h = init_h.max(60) as f64;
    let (max_w, max_h) = if place.is_some() {
        ((work.right - work.left - 40).max(200) as f64, (work.bottom - work.top - 40).max(160) as f64)
    } else {
        (560.0, 460.0)
    };
    let scale = (max_w / w).min(max_h / h).min(1.0);
    w = (w * scale).round().max(120.0);
    h = (h * scale).round().max(80.0);

    let (x, y) = if let Some((sx, sy)) = place {
        (sx as f64, sy as f64)
    } else {
        let (cx, cy) = unsafe {
            let mut p: POINT = std::mem::zeroed();
            GetCursorPos(&mut p);
            (p.x, p.y)
        };
        let cwork = screen::work_area_at(cx, cy);
        let offset = ((n % 8) as i32) * 26;
        ((cwork.left + 90 + offset) as f64, (cwork.top + 70 + offset) as f64)
    };
    let url = format!("tools/pin.html?label={}", label);
    let res = WebviewWindowBuilder::new(app, label.clone(), WebviewUrl::App(url.into()))
        .title("瞬启贴图")
        .inner_size(w, h)
        .position(x, y)
        .decorations(false)
        .transparent(true)
        .resizable(true)
        .always_on_top(true)
        .skip_taskbar(true)
        .shadow(true)
        .focused(!clickthrough)
        .build();
    match res {
        Ok(win) => {
            if let Some((sx, sy)) = place {
                // 精确让图片区域 1:1 落在原框选位置：顶部留 28 CSS px 标题栏，位置向上补偿标题栏高度
                let sf = win.scale_factor().unwrap_or(1.0);
                let head_px = (28.0 * sf).round() as i32;
                let ih = (h as i32 + head_px).max(80) as u32;
                let iw = w.round().max(80.0) as u32;
                let _ = win.set_size(tauri::Size::Physical(tauri::PhysicalSize::new(iw, ih)));
                let _ = win.set_position(tauri::Position::Physical(tauri::PhysicalPosition::new(sx, sy - head_px)));
            }
            if clickthrough {
                set_hwnd_clickthrough(&win, true);
            } else {
                set_hwnd_clickthrough(&win, false);
            }
        }
        Err(e) => {
            if let Ok(mut map) = PIN_DATA.lock() {
                map.remove(&label);
            }
            eprintln!("创建贴图窗口失败: {}", e);
            notify(app, "贴图窗口创建失败");
        }
    }
}

/// 把截图钉到屏幕指定物理像素位置（1:1 保真）；in_shot=true 时悬浮在截图覆盖层之上且不挡鼠标框选
pub fn pin_png_at(png: &[u8], x: i32, y: i32, app: &AppHandle, in_shot: bool) {
    use base64::Engine;
    let w = png.get(16..20).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]])).unwrap_or(400);
    let h = png.get(20..24).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]])).unwrap_or(300);
    let url = format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(png));
    let payload = serde_json::json!({ "kind": "image", "dataUrl": url, "w": w, "h": h });
    create_pin_window(app, payload, w, h, Some((x, y)), in_shot);
}

pub fn pin_png_bytes(png: &[u8], app: &AppHandle) {
    use base64::Engine;
    let w = png.get(16..20).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]])).unwrap_or(400);
    let h = png.get(20..24).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]])).unwrap_or(300);
    let url = format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(png));
    let payload = serde_json::json!({ "kind": "image", "dataUrl": url, "w": w, "h": h });
    create_pin_window(app, payload, w, h, None, false);
}

pub fn pin_image_rgba(w: u32, h: u32, rgba: &[u8], app: &AppHandle) {
    if let Some(png) = screen::png_bytes(w, h, rgba) {
        pin_png_bytes(&png, app);
    }
}

pub fn pin_text(text: String, app: &AppHandle) {
    if text.trim().is_empty() {
        notify(app, "没有可贴出的文字");
        return;
    }
    let lines = text.lines().count().max(1) as u32;
    let longest = text.lines().map(|l| l.chars().count()).max().unwrap_or(12).min(50) as u32;
    let h = (lines * 24 + 56).clamp(120, 420);
    let w = (longest * 14 + 44).clamp(240, 540);
    let payload = serde_json::json!({ "kind": "text", "text": text });
    create_pin_window(app, payload, w, h, None, false);
}

pub fn pin_clipboard_current(app: &AppHandle) {
    // 剪贴板里有图优先贴图，否则贴文字
    let has_img = unsafe { windows_sys::Win32::System::DataExchange::IsClipboardFormatAvailable(windows_sys::Win32::System::Ole::CF_DIB as u32) != 0 };
    if has_img {
        if let Some((w, h, rgba)) = screen::read_clipboard_image_rgba() {
            pin_image_rgba(w, h, &rgba, app);
            return;
        }
    }
    match clip::read_clipboard_text_public() {
        Ok(t) if !t.trim().is_empty() => pin_text(t, app),
        _ => notify(app, "剪贴板为空，没有可钉住的内容"),
    }
}

#[tauri::command]
pub fn get_pin_content(label: String) -> Option<serde_json::Value> {
    PIN_DATA.lock().ok().and_then(|m| m.get(&label).cloned())
}

#[tauri::command]
pub fn close_pin(label: String, app: AppHandle) {
    if let Ok(mut map) = PIN_DATA.lock() {
        map.remove(&label);
    }
    if let Some(win) = app.get_webview_window(&label) {
        let _ = win.destroy();
    }
}

#[tauri::command]
pub fn pin_text_item(id: String, app: AppHandle) -> Result<(), String> {
    let entry = clip::get_entry_text(&id).ok_or("记录不存在")?;
    let app2 = app.clone();
    post_main_task(&app, move || pin_text(entry, &app2));
    Ok(())
}

#[tauri::command]
pub fn pin_clip_item_image(id: String, app: AppHandle) -> Result<(), String> {
    let rel = clip::get_entry_image_info(&id).ok_or("记录不存在")?;
    let bytes = std::fs::read(crate::config::data_dir().join(rel)).map_err(|e| e.to_string())?;
    let app2 = app.clone();
    post_main_task(&app, move || pin_png_bytes(&bytes, &app2));
    Ok(())
}

#[tauri::command]
pub fn pin_resize(label: String, factor: f64, w: Option<u32>, h: Option<u32>, app: AppHandle) -> Result<(), String> {
    if let Some(win) = app.get_webview_window(&label) {
        if let (Some(ww), Some(hh)) = (w, h) {
            win.set_size(tauri::Size::Physical(tauri::PhysicalSize::new(ww.clamp(80, 1800), hh.clamp(60, 1400)))).map_err(|e| e.to_string())?;
        } else if let Ok(sz) = win.outer_size() {
            let f = factor.clamp(0.2, 5.0);
            let nw = ((sz.width as f64 * f).round() as u32).clamp(120, 1800);
            let nh = ((sz.height as f64 * f).round() as u32).clamp(90, 1400);
            win.set_size(tauri::Size::Physical(tauri::PhysicalSize::new(nw, nh))).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}
