//! 区域截图会话、多显示器选区覆盖层、滚动长截图拼接与截图导出
use crate::screen::{self, WinRect};
use crate::tools;
use once_cell::sync::Lazy;
use serde::Serialize;
use std::fs;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use tauri::{AppHandle, Manager, PhysicalPosition, PhysicalSize, Position, Size, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_dialog::DialogExt;
use windows_sys::Win32::Foundation::POINT;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    keybd_event, mouse_event, GetAsyncKeyState, ReleaseCapture, KEYEVENTF_KEYUP, MOUSEEVENTF_WHEEL, VK_ESCAPE, VK_SHIFT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, IsWindowVisible, PostMessageW, SetCursorPos, ShowWindow, ShowWindowAsync, WindowFromPoint,
    WM_HSCROLL, SB_LINERIGHT, SW_HIDE,
};

#[derive(Clone)]
struct MonitorShot {
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    png: Vec<u8>,
}

struct ShotSession {
    mode: String,
    monitors: Vec<MonitorShot>,
    rects: Vec<WinRect>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MonInfoDto {
    x: i32,
    y: i32,
    w: u32,
    h: u32,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionDto {
    mode: String,
    monitors: Vec<MonInfoDto>,
    rects: Vec<WinRect>,
}

static SHOT: Lazy<Mutex<Option<ShotSession>>> = Lazy::new(|| Mutex::new(None));
static RESULT_PNG: Lazy<Mutex<Option<(u32, u32, Vec<u8>)>>> = Lazy::new(|| Mutex::new(None));
static LONG_STOP: AtomicBool = AtomicBool::new(false);

static OVERLAY_OPEN: AtomicBool = AtomicBool::new(false);
static OVERLAY_CLOSE_REQ_MS: AtomicU64 = AtomicU64::new(0);
static SHOT_HWNDS: Lazy<[AtomicUsize; 16]> = Lazy::new(|| std::array::from_fn(|_| AtomicUsize::new(0)));

pub fn is_overlay_open(_app: &AppHandle) -> bool {
    OVERLAY_OPEN.load(Ordering::SeqCst)
}

pub(crate) fn is_overlay_open_flag() -> bool {
    OVERLAY_OPEN.load(Ordering::SeqCst)
}

pub(crate) fn overlay_close_requested_ms() -> u64 {
    OVERLAY_CLOSE_REQ_MS.load(Ordering::Relaxed)
}

pub(crate) fn shot_hwnds() -> Vec<usize> {
    SHOT_HWNDS.iter().map(|s| s.load(Ordering::Relaxed)).filter(|v| *v != 0).collect()
}

pub(crate) fn force_mark_overlays_closed() {
    OVERLAY_OPEN.store(false, Ordering::SeqCst);
    OVERLAY_CLOSE_REQ_MS.store(crate::watchdog::epoch_ms(), Ordering::Relaxed);
    if let Ok(mut s) = SHOT.try_lock() {
        *s = None;
    }
}

fn record_shot_hwnd(idx: usize, w: &tauri::WebviewWindow) {
    if idx < SHOT_HWNDS.len() {
        if let Ok(h) = w.hwnd() {
            SHOT_HWNDS[idx].store(h.0 as usize, Ordering::Relaxed);
        }
    }
}

/// 覆盖层常驻复用：只隐藏、绝不 destroy。
/// 1) 直接在主线程调 Win32 ShowWindow(SW_HIDE)，同步立即生效，不经过 Tauri 标签回收异步队列，也不销毁 WebView2 控制器；
/// 2) 释放主线程可能残留的鼠标捕获（ReleaseCapture），杜绝隐藏后鼠标点击仍被路由到覆盖层；
/// 3) 主线程同步结束后配合后台线程的 ShowWindowAsync 兜底，确保任何时序下都不会残留挡点击的全屏置顶层。
pub fn close_all_overlays_main_sync(app: &AppHandle) {
    OVERLAY_OPEN.store(false, Ordering::SeqCst);
    OVERLAY_CLOSE_REQ_MS.store(crate::watchdog::epoch_ms(), Ordering::SeqCst);
    let labels: Vec<String> = app.webview_windows().keys().filter(|k| k.starts_with("shot-")).cloned().collect();
    for label in labels {
        if let Some(w) = app.get_webview_window(&label) {
            if let Ok(h) = w.hwnd() {
                unsafe { ShowWindow(h.0, SW_HIDE); }
            }
            let _ = w.hide();
        }
    }
    unsafe { ReleaseCapture(); }
    // 连续贴图期间为穿透鼠标临时禁用了贴图交互，退出截图时统一恢复
    tools::set_all_pins_clickthrough(app, false);
}

pub fn close_all_overlays(app: &AppHandle) {
    OVERLAY_OPEN.store(false, Ordering::SeqCst);
    OVERLAY_CLOSE_REQ_MS.store(crate::watchdog::epoch_ms(), Ordering::SeqCst);
    // 先从当前线程直接异步隐藏 Win32 窗口：不依赖主线程排队，立即阻断鼠标拦截
    for hwnd_val in shot_hwnds() {
        unsafe {
            let hwnd = hwnd_val as windows_sys::Win32::Foundation::HWND;
            if !hwnd.is_null() && IsWindowVisible(hwnd) != 0 {
                let _ = ShowWindowAsync(hwnd, SW_HIDE);
            }
        }
    }
    let a = app.clone();
    let _ = app.run_on_main_thread(move || close_all_overlays_main_sync(&a));
}

/// 在主线程启动截图选区（mode: normal / long / record）：复用已有 shot-* 窗口，关闭仅隐藏不销毁
pub fn start_screenshot(app: &AppHandle, mode: &str) {
    if is_overlay_open(app) {
        close_all_overlays_main_sync(app);
        if let Ok(mut s) = SHOT.lock() {
            *s = None;
        }
        return;
    }
    // 提前置打开标志，防止抓屏/编码期间看门狗把即将展示的覆盖层当成残留窗口强制隐藏
    OVERLAY_OPEN.store(true, Ordering::SeqCst);
    // 先收起悬浮球弹出的菜单与剪贴板浮窗，避免遮挡目标内容
    if let Some(p) = app.get_webview_window("popup") {
        let _ = p.hide();
    }
    if let Some(c) = app.get_webview_window("clip") {
        let _ = c.hide();
    }

    let mons = screen::all_monitors();
    let mut shots = Vec::new();
    for m in &mons {
        if let Some((w, h, rgba)) = screen::capture_rgba(m.x, m.y, m.w, m.h, false) {
            if let Some(png) = screen::png_bytes(w, h, &rgba) {
                shots.push(MonitorShot { x: m.x, y: m.y, w, h, png });
            }
        }
    }
    if shots.is_empty() {
        OVERLAY_OPEN.store(false, Ordering::SeqCst);
        tools::notify(app, "屏幕截图失败，请重试");
        return;
    }
    let rects = screen::enum_window_rects();
    if let Ok(mut s) = SHOT.lock() {
        *s = Some(ShotSession { mode: mode.to_string(), monitors: shots.clone(), rects });
    }

    // 先把所有已存在的 shot-* 隐藏起来（含旧显示器数量多出来的窗口），统一在主线程内直接隐藏
    for (label, w) in app.webview_windows() {
        if label.starts_with("shot-") {
            if let Ok(h) = w.hwnd() {
                unsafe { ShowWindow(h.0, SW_HIDE); }
            }
            let _ = w.hide();
        }
    }

    let (cur_x, cur_y) = unsafe {
        let mut p: POINT = std::mem::zeroed();
        GetCursorPos(&mut p);
        (p.x, p.y)
    };
    let mut focus_idx = 0usize;
    for (i, m) in shots.iter().enumerate() {
        if cur_x >= m.x && cur_x < m.x + m.w as i32 && cur_y >= m.y && cur_y < m.y + m.h as i32 {
            focus_idx = i;
        }
        let label = format!("shot-{}", i);
        if let Some(existing) = app.get_webview_window(&label) {
            let _ = existing.set_position(Position::Physical(PhysicalPosition::new(m.x, m.y)));
            let _ = existing.set_size(Size::Physical(PhysicalSize::new(m.w, m.h)));
            let _ = existing.set_always_on_top(true);
            // 通过页面内重置函数清空上次框选/笔迹/拖拽状态并重新拉取底图（不整页 reload，规避 Tauri IPC 重注入竞态）
            let _ = existing.eval(format!("window.__shotResetSession && window.__shotResetSession({})", i));
            let _ = existing.show();
            record_shot_hwnd(i, &existing);
            continue;
        }

        let url = format!("tools/shot.html?m={}", i);
        match WebviewWindowBuilder::new(app, &label, WebviewUrl::App(url.into()))
            .title("瞬启截图")
            .inner_size(m.w as f64, m.h as f64)
            .position(m.x as f64, m.y as f64)
            .background_color(tauri::window::Color(22, 22, 26, 255))
            .decorations(false)
            .transparent(false)
            .resizable(false)
            .always_on_top(true)
            .skip_taskbar(true)
            .shadow(false)
            .focused(false)
            .build()
        {
            Ok(win) => {
                let app_ev = app.clone();
                win.on_window_event(move |ev| {
                    if let tauri::WindowEvent::CloseRequested { api, .. } = ev {
                        // 拦截 Alt+F4 等原生关闭：只隐藏不销毁，杜绝标签销毁异步化带来的重建冲突
                        api.prevent_close();
                        close_all_overlays_main_sync(&app_ev);
                        if let Ok(mut s) = SHOT.lock() {
                            *s = None;
                        }
                    }
                });
                let _ = win.set_position(Position::Physical(PhysicalPosition::new(m.x, m.y)));
                let _ = win.set_size(Size::Physical(PhysicalSize::new(m.w, m.h)));
                OVERLAY_OPEN.store(true, Ordering::SeqCst);
                let _ = win.show();
                record_shot_hwnd(i, &win);
            }
            Err(e) => eprintln!("创建截图覆盖窗失败: {}", e),
        }
    }
    OVERLAY_OPEN.store(true, Ordering::SeqCst);
    if let Some(w) = app.get_webview_window(&format!("shot-{}", focus_idx)) {
        let _ = w.set_focus();
    }
}

#[tauri::command]
pub fn get_shot_session() -> Option<SessionDto> {
    SHOT.lock().ok().and_then(|s| {
        s.as_ref().map(|sess| SessionDto {
            mode: sess.mode.clone(),
            monitors: sess.monitors.iter().map(|m| MonInfoDto { x: m.x, y: m.y, w: m.w, h: m.h }).collect(),
            rects: sess.rects.clone(),
        })
    })
}

#[tauri::command]
pub fn get_shot_monitor_image(index: usize) -> Option<String> {
    SHOT.lock().ok().and_then(|s| {
        s.as_ref().and_then(|sess| sess.monitors.get(index)).map(|m| {
            format!("data:image/png;base64,{}", base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &m.png))
        })
    })
}

#[tauri::command]
pub async fn shot_point_rects(x: i32, y: i32) -> Vec<WinRect> {
    // 放到阻塞线程池执行，绝不在 WebView2 所在的主 UI 线程做跨进程窗口查询
    tauri::async_runtime::spawn_blocking(move || screen::rects_at_point(x, y))
        .await
        .unwrap_or_default()
}

#[tauri::command]
pub fn cancel_shot(app: AppHandle) {
    close_all_overlays(&app);
    if let Ok(mut s) = SHOT.lock() {
        *s = None;
    }
}

pub(crate) async fn save_bytes_dialog(app: &AppHandle, default_name: String, filter_name: &str, ext: &str, bytes: Vec<u8>) -> Result<Option<String>, String> {
    let app2 = app.clone();
    let filter = filter_name.to_string();
    let ext_s = ext.to_string();
    tauri::async_runtime::spawn_blocking(move || {
        app2.dialog()
            .file()
            .add_filter(filter, &[ext_s.as_str()])
            .set_file_name(default_name)
            .blocking_save_file()
            .and_then(|p| p.into_path().ok())
            .map(|p| p.to_string_lossy().to_string())
    })
    .await
    .map_err(|e| e.to_string())?
    .map_or(Ok(None), |path| {
        fs::write(&path, bytes).map_err(|e| format!("保存文件失败: {}", e))?;
        Ok(Some(path))
    })
}

/// 截图完成后的统一处理：copy / save / pin / record / longshot
#[tauri::command]
pub async fn finish_shot(
    action: String,
    data_url: String,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    fps: Option<u32>,
    app: AppHandle,
) -> Result<String, String> {
    // 连续贴图：钉到屏幕原位后保留截图覆盖层，立即继续框选下一张
    if action == "pin_keep" {
        let png = screen::data_url_bytes(&data_url)?;
        let app2 = app.clone();
        app.run_on_main_thread(move || {
            tools::pin_png_at(&png, x, y, &app2, true);
        })
        .map_err(|e| e.to_string())?;
        return Ok("已贴到屏幕，继续截下一张".into());
    }

    if action == "record" || action == "longshot" || action == "longshot_h" {
        // close_all_overlays 内部已跨线程立即 ShowWindowAsync(SW_HIDE) 所有覆盖层 HWND；此处再从 Win32 校验确实不可见后才开录
        close_all_overlays(&app);
        let check_vis = || -> bool {
            shot_hwnds().into_iter().any(|v| unsafe {
                IsWindowVisible(v as windows_sys::Win32::Foundation::HWND) != 0
            })
        };
        for _ in 0..25 {
            if !check_vis() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        // 最后兜底再投递一次异步隐藏，防止个别延迟消息
        for hwnd_val in shot_hwnds() {
            unsafe { let _ = ShowWindowAsync(hwnd_val as windows_sys::Win32::Foundation::HWND, SW_HIDE); }
        }
    } else {
        close_all_overlays(&app);
    }
    if let Ok(mut s) = SHOT.lock() {
        *s = None;
    }

    match action.as_str() {
        "record" => {
            std::thread::sleep(Duration::from_millis(300));
            let app2 = app.clone();
            let _ = app.run_on_main_thread(move || {
                crate::rec::start_recording(x, y, w.max(2), h.max(2), fps.unwrap_or(10), &app2);
            });
            Ok("已开始录制".into())
        }
        "longshot" | "longshot_h" => {
            let horizontal = action == "longshot_h";
            std::thread::sleep(Duration::from_millis(260));
            std::thread::spawn(move || run_longshot(x, y, w, h, app, horizontal));
            Ok(if horizontal { "已开始横向长截图拼接".into() } else { "已开始长截图拼接".into() })
        }
        "copy" | "save" | "pin" => {
            let png = screen::data_url_bytes(&data_url)?;
            if action == "copy" {
                let (iw, ih, rgba) = screen::decode_png_rgba(&png).ok_or("截图解码失败")?;
                screen::set_clipboard_image(iw, ih, &rgba)?;
                std::thread::spawn({
                    let app = app.clone();
                    move || {
                        std::thread::sleep(Duration::from_millis(120));
                        tools::notify(&app, "✓ 截图已复制到剪贴板（同时已存入剪贴板历史）");
                    }
                });
                Ok("已复制".into())
            } else if action == "pin" {
                let app2 = app.clone();
                let _ = app.run_on_main_thread(move || {
                    if x != 0 || y != 0 {
                        tools::pin_png_at(&png, x, y, &app2, false);
                    } else {
                        tools::pin_png_bytes(&png, &app2);
                    }
                });
                Ok("已贴到屏幕".into())
            } else {
                let stamp = stamp_now();
                let name = format!("瞬启截图_{}.png", stamp);
                match save_bytes_dialog(&app, name, "PNG 图片", "png", png).await? {
                    Some(path) => {
                        let fname = std::path::Path::new(&path).file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or(path);
                        tools::notify(&app, &format!("✓ 已保存：{}", fname));
                        Ok("已保存".into())
                    }
                    None => Ok("已取消保存".into()),
                }
            }
        }
        _ => Err("未知操作".into()),
    }
}

pub(crate) fn stamp_now() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
    // 仅用于文件名去重的时间后缀，用时分秒格式化本地时间（避免引入 chrono）
    let t = (secs + 8 * 3600) % 86400;
    format!("{:02}{:02}{:02}", t / 3600, (t % 3600) / 60, t % 60)
}

pub fn store_result_png(w: u32, h: u32, png: Vec<u8>) {
    if let Ok(mut r) = RESULT_PNG.lock() {
        *r = Some((w, h, png));
    }
}

#[tauri::command]
pub fn get_result_image() -> Option<String> {
    RESULT_PNG.lock().ok().and_then(|r| {
        r.as_ref().map(|(_, _, png)| format!("data:image/png;base64,{}", base64::Engine::encode(&base64::engine::general_purpose::STANDARD, png)))
    })
}


pub fn open_result_window(app: &AppHandle, title: &str) {
    if let Some(existing) = app.get_webview_window("shotresult") {
        let _ = existing.close();
    }
    let res = WebviewWindowBuilder::new(app, "shotresult", WebviewUrl::App("tools/shot.html?result=1".into()))
        .title(title)
        .inner_size(860.0, 760.0)
        .min_inner_size(520.0, 420.0)
        .decorations(true)
        .transparent(false)
        .resizable(true)
        .always_on_top(false)
        .skip_taskbar(false)
        .center()
        .focused(true)
        .build();
    if let Ok(win) = res {
        let _ = win.show();
        let _ = win.set_focus();
    }
}

pub(crate) fn resolve_result_png(data_url: Option<String>) -> Result<Vec<u8>, String> {
    if let Some(u) = data_url.filter(|s| !s.is_empty()) {
        return screen::data_url_bytes(&u);
    }
    RESULT_PNG.lock().ok().and_then(|r| r.as_ref().map(|x| x.2.clone())).ok_or_else(|| "没有可用的结果图".to_string())
}

#[tauri::command]
pub async fn save_result_png(data_url: Option<String>, app: AppHandle) -> Result<String, String> {
    let png = resolve_result_png(data_url)?;
    let name = format!("瞬启长截图_{}.png", stamp_now());
    Ok(save_bytes_dialog(&app, name, "PNG 图片", "png", png).await?.unwrap_or_default())
}

#[tauri::command]
pub fn copy_result_png(data_url: Option<String>, app: AppHandle) -> Result<(), String> {
    let png = resolve_result_png(data_url)?;
    let (w, h, rgba) = screen::decode_png_rgba(&png).ok_or("图像解码失败")?;
    screen::set_clipboard_image(w, h, &rgba)?;
    tools::notify(&app, "✓ 已复制到剪贴板（含标注）");
    Ok(())
}

#[tauri::command]
pub fn pin_result_png(data_url: Option<String>, app: AppHandle) -> Result<(), String> {
    let png = resolve_result_png(data_url)?;
    let app2 = app.clone();
    tools::post_main_task(&app, move || tools::pin_png_bytes(&png, &app2));
    Ok(())
}

// ==================== 长截图滚动拼接（纵向 + 横向） ====================
/// 计算某候选偏移 s 的采样平均色差与纹理强度（0..255 尺度）。
/// s > 0 表示 cur 中位置 p 对应 prev 中 p+s（内容向上/向左滚动，即向下/向右滚动页面）。
fn overlap_score(prev: &[u8], cur: &[u8], w: u32, dim: u32, cross: u32, s: i32, horizontal: bool) -> (u64, u64) {
    let lo = (-s).max(0);
    let hi = (dim as i32 - s).min(dim as i32);
    if hi - lo < 12 {
        return (u64::MAX, 0);
    }
    let margin = (hi - lo) / 8; // 缩进 12.5% 避开固定顶栏/侧栏边缘
    let lo_i = lo + margin;
    let hi_i = hi - margin;
    if hi_i - lo_i < 6 {
        return (u64::MAX, 0);
    }
    let c_lo = (cross as i32 * 12 / 100).max(0);
    let c_hi = (cross as i32 * 88 / 100).min(cross as i32);
    let mut diff: u64 = 0;
    let mut sum: u64 = 0;
    let mut sum_sq: u64 = 0;
    let mut cnt: u64 = 0;
    let wu = w as usize;
    const N: usize = 24;
    for i in 0..N {
        let p_pos = lo_i + (hi_i - lo_i) * (2 * i as i32 + 1) / (2 * N as i32);
        let q_pos = p_pos + s;
        for j in 0..N {
            let c_pos = c_lo + (c_hi - c_lo) * (2 * j as i32 + 1) / (2 * N as i32);
            let (ci, pi) = if !horizontal {
                ((p_pos as usize * wu + c_pos as usize) * 4, (q_pos as usize * wu + c_pos as usize) * 4)
            } else {
                ((c_pos as usize * wu + p_pos as usize) * 4, (c_pos as usize * wu + q_pos as usize) * 4)
            };
            diff += (cur[ci] as i32 - prev[pi] as i32).unsigned_abs() as u64
                + (cur[ci + 1] as i32 - prev[pi + 1] as i32).unsigned_abs() as u64
                + (cur[ci + 2] as i32 - prev[pi + 2] as i32).unsigned_abs() as u64;
            // 以亮度采样 prev 纹理能量，过滤纯白/纯黑无特征区域
            let lum = (prev[pi] as u64 * 3 + prev[pi + 1] as u64 * 6 + prev[pi + 2] as u64) / 10;
            sum += lum;
            sum_sq += lum * lum;
            cnt += 1;
        }
    }
    let mean = sum / cnt.max(1);
    // 方差 E[x^2]-E[x]^2 近似纹理丰富度
    let var = sum_sq / cnt.max(1) - mean * mean;
    let texture_std = (var as f64).sqrt() as u64;
    (diff / cnt.max(1) / 3, texture_std)
}

/// 带符号重叠偏移匹配（粗搜 + 局部精搜）：
/// 返回正数表示向下（纵向）或向右（横向）滚动；负数表示反向滚动；0 表示未滚动/匹配不可靠。
pub fn compute_overlap_delta(prev: &[u8], cur: &[u8], w: u32, h: u32, horizontal: bool) -> i32 {
    let dim = if horizontal { w } else { h };
    let cross = if horizontal { h } else { w };
    if dim < 40 || cross < 16 || prev.len() < (w * h * 4) as usize || cur.len() < (w * h * 4) as usize {
        return 0;
    }
    let max_off = dim as i32 - 14;
    let min_off = -max_off;
    if max_off < 6 {
        return 0;
    }

    // 步长 1 全区间扫描：文本/噪点类界面相邻像素相关性弱，粗搜容易漏掉精确偏移。
    // 每次只采样 24×24 网格点，Rust 下单帧仅数百万次简单比较，耗时仅数毫秒。
    let mut best_s = 0i32;
    let mut best_score = u64::MAX;
    for cand in min_off..=max_off {
        if cand.abs() < 4 {
            continue;
        }
        let (sc, tex) = overlap_score(prev, cur, w, dim, cross, cand, horizontal);
        if tex < 3 {
            continue;
        }
        // 仅在完全同分时优先较小偏移，避免重复纹理造成多算段
        if sc < best_score || (sc == best_score && cand.abs() < best_s.abs()) {
            best_score = sc;
            best_s = cand;
        }
    }
    // 平均单通道色差阈值 28/255：过滤“滚到底画面未变”与无关画面的假匹配
    if best_s.abs() >= 4 && best_score <= 28 {
        best_s
    } else {
        0
    }
}

/// 计算两次截屏之间向下滚动的像素数（0 表示未滚动/已到底；测试辅助入口）
#[cfg(test)]
pub fn compute_scroll_shift(prev: &[u8], cur: &[u8], w: u32, h: u32) -> u32 {
    compute_overlap_delta(prev, cur, w, h, false).max(0) as u32
}

/// 从当前帧 cur 中截取新增的条带（纵向为行段，横向为列段），打包成行主序便于最终拼接
fn extract_strip(cur: &[u8], w: u32, h: u32, offset: u32, extent: u32, horizontal: bool) -> Vec<u8> {
    let cap = (if horizontal { extent * h } else { extent * w }) as usize * 4;
    let mut out = Vec::with_capacity(cap);
    if !horizontal {
        let row_bytes = (w * 4) as usize;
        let b0 = offset as usize * row_bytes;
        out.extend_from_slice(&cur[b0..b0 + (extent as usize * row_bytes)]);
    } else {
        let wu = w as usize;
        let c0 = offset as usize;
        for y in 0..h as usize {
            let s = (y * wu + c0) * 4;
            out.extend_from_slice(&cur[s..s + (extent as usize) * 4]);
        }
    }
    out
}

/// 把基准帧 + 前/后追加的条带一次性拼成完整 RGBA（避免循环里反复全量拷贝）
fn assemble_long_image(
    base: &[u8],
    w: u32,
    h: u32,
    left_parts: &[(u32, Vec<u8>)],  // 上侧/左侧条带（按时间先后 push）
    right_parts: &[(u32, Vec<u8>)], // 下侧/右侧条带（按时间先后 push）
    horizontal: bool,
) -> Option<(u32, u32, Vec<u8>)> {
    let l_sum: u32 = left_parts.iter().map(|p| p.0).sum();
    let r_sum: u32 = right_parts.iter().map(|p| p.0).sum();
    if !horizontal {
        let total_h = h.checked_add(l_sum)?.checked_add(r_sum)?;
        if total_h > 32000 {
            return None;
        }
        let mut out = Vec::with_capacity((w as usize) * (total_h as usize) * 4);
        for p in left_parts.iter().rev() {
            out.extend_from_slice(&p.1);
        }
        out.extend_from_slice(base);
        for p in right_parts.iter() {
            out.extend_from_slice(&p.1);
        }
        Some((w, total_h, out))
    } else {
        let total_w = w.checked_add(l_sum)?.checked_add(r_sum)?;
        if total_w > 32000 || (total_w as u64) * (h as u64) > 120_000_000 {
            return None;
        }
        let mut out = vec![0u8; (total_w * h * 4) as usize];
        let stride = (total_w * 4) as usize;
        let base_stride = (w * 4) as usize;
        for y in 0..h as usize {
            let mut dx = y * stride;
            for p in left_parts.iter().rev() {
                let len = (p.0 * 4) as usize;
                out[dx..dx + len].copy_from_slice(&p.1[y * len..(y + 1) * len]);
                dx += len;
            }
            out[dx..dx + base_stride].copy_from_slice(&base[y * base_stride..(y + 1) * base_stride]);
            dx += base_stride;
            for p in right_parts.iter() {
                let len = (p.0 * 4) as usize;
                out[dx..dx + len].copy_from_slice(&p.1[y * len..(y + 1) * len]);
                dx += len;
            }
        }
        Some((total_w, h, out))
    }
}

fn do_scroll_step(cx: i32, cy: i32, horizontal: bool, wheel: i32, also_hscroll_msg: bool) {
    unsafe {
        if horizontal {
            // 浏览器/资源管理器/多数 IDE：Shift + 滚轮 = 横向滚动
            keybd_event(VK_SHIFT as u8, 0, 0, 0);
            std::thread::sleep(Duration::from_millis(6));
            mouse_event(MOUSEEVENTF_WHEEL, 0, 0, wheel, 0);
            std::thread::sleep(Duration::from_millis(6));
            keybd_event(VK_SHIFT as u8, 0, KEYEVENTF_KEYUP, 0);
            if also_hscroll_msg {
                // 传统 Win32 控件（列表/编辑框等）：直接向光标下窗口投递横向滚动消息兜底
                let target = WindowFromPoint(POINT { x: cx, y: cy });
                if !target.is_null() {
                    let sb = if wheel < 0 { SB_LINERIGHT } else { 0i32 /* SB_LINELEFT = 0 */ };
                    PostMessageW(target, WM_HSCROLL, sb as usize, 0);
                }
            }
        } else {
            mouse_event(MOUSEEVENTF_WHEEL, 0, 0, wheel, 0);
        }
    }
}

pub fn longshot_stop_flag() {
    LONG_STOP.store(true, Ordering::SeqCst);
}

fn run_longshot(x: i32, y: i32, w: u32, h: u32, app: AppHandle, horizontal: bool) {
    LONG_STOP.store(false, Ordering::SeqCst);
    crate::rec::show_recbar(&app, if horizontal { "long_h" } else { "long" }, x + w as i32 / 2, y + h as i32);

    // 把光标放到选区中心，让滚轮作用于目标窗口；结束时还原光标位置
    let cx = x + w as i32 / 2;
    let cy = y + h as i32 / 2;
    let orig_pt = unsafe {
        let mut p: POINT = std::mem::zeroed();
        GetCursorPos(&mut p);
        (p.x, p.y)
    };
    unsafe { SetCursorPos(cx, cy) };
    std::thread::sleep(Duration::from_millis(240));
    // 消耗开始前的 ESC 状态
    unsafe { GetAsyncKeyState(VK_ESCAPE as i32) };

    let first = screen::capture_rgba(x, y, w, h, false);
    let Some((_, _, base)) = first else {
        crate::rec::close_recbar(&app);
        tools::notify(&app, "长截图起始区域抓取失败");
        return;
    };
    let mut prev = base.clone();
    let mut left_parts: Vec<(u32, Vec<u8>)> = Vec::new();
    let mut right_parts: Vec<(u32, Vec<u8>)> = Vec::new();
    let mut total_extent = if horizontal { w } else { h };
    let mut pieces = 1u32;
    let mut dir_sign: i32 = 1; // 首次正向滚；若发现实际往反向滚，自动跟随有效方向

    for _ in 0..80 {
        if LONG_STOP.load(Ordering::SeqCst) {
            break;
        }
        if unsafe { GetAsyncKeyState(VK_ESCAPE as i32) < 0 } {
            break;
        }
        if total_extent > 29000 || (pieces > 1 && total_extent as u64 * (if horizontal { h } else { w }) as u64 > 115_000_000) {
            break;
        }

        let base_wheel: i32 = if (horizontal && w < 260) || (!horizontal && h < 240) { -240 } else { -360 };
        let wheel = base_wheel * dir_sign;
        do_scroll_step(cx, cy, horizontal, wheel, false);
        std::thread::sleep(Duration::from_millis(340));

        let Some((_, _, mut cur_frame)) = screen::capture_rgba(x, y, w, h, false) else { break };
        let mut delta = compute_overlap_delta(&prev, &cur_frame, w, h, horizontal);
        if delta == 0 && horizontal {
            // 个别控件不吃 Shift+滚轮时，用 WM_HSCROLL 消息再试一次再判停
            do_scroll_step(cx, cy, horizontal, wheel, true);
            std::thread::sleep(Duration::from_millis(380));
            if let Some((_, _, cur2)) = screen::capture_rgba(x, y, w, h, false) {
                let d2 = compute_overlap_delta(&prev, &cur2, w, h, horizontal);
                if d2 != 0 {
                    cur_frame = cur2;
                    delta = d2;
                }
            }
        }
        if delta == 0 {
            break;
        }

        let shift_abs = delta.unsigned_abs();
        if delta > 0 {
            dir_sign = 1;
            let start = if horizontal { w - shift_abs } else { h - shift_abs };
            right_parts.push((shift_abs, extract_strip(&cur_frame, w, h, start, shift_abs, horizontal)));
        } else {
            dir_sign = -1;
            left_parts.push((shift_abs, extract_strip(&cur_frame, w, h, 0, shift_abs, horizontal)));
        }
        total_extent += shift_abs;
        pieces += 1;
        prev = cur_frame;
        crate::rec::update_long_progress(pieces, total_extent, horizontal, &app);
    }

    unsafe {
        // 兜底确保 Shift 未被残留按下
        keybd_event(VK_SHIFT as u8, 0, KEYEVENTF_KEYUP, 0);
        SetCursorPos(orig_pt.0, orig_pt.1);
    }
    crate::rec::close_recbar(&app);

    match assemble_long_image(&base, w, h, &left_parts, &right_parts, horizontal) {
        Some((ow, oh, rgba)) if pieces > 0 => {
            if let Some(png) = screen::png_bytes(ow, oh, &rgba) {
                store_result_png(ow, oh, png);
                let app2 = app.clone();
                let kind = if horizontal { "横向长截图" } else { "长截图" };
                let _ = app.run_on_main_thread(move || {
                    open_result_window(&app2, &format!("{}预览 · {}×{} 像素（可在预览中复制/保存/贴图）", kind, ow, oh));
                });
            }
        }
        _ => {
            tools::notify(&app, "长截图拼接失败：未能生成有效图像");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scroll_shift_detection_exact() {
        let w = 120u32;
        let h = 300u32;
        // 生成有竖向纹理的伪随机画面，高 900px 模拟长页面
        let page_h = 900u32;
        let mut page = vec![0u8; (w * page_h * 4) as usize];
        let mut seed = 12345u32;
        for y in 0..page_h {
            for x in 0..w {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let i = ((y * w + x) * 4) as usize;
                let v = ((seed >> 24) as u8 / 16) * 16; // 低幅量化避免噪声难匹配
                page[i] = v;
                page[i + 1] = v.wrapping_add((y % 251) as u8);
                page[i + 2] = (x * 3 % 255) as u8;
                page[i + 3] = 255;
            }
        }
        // 取页面前两屏，第二屏向下滚动 180 像素
        let mut f1 = Vec::new();
        let mut f2 = Vec::new();
        for y in 0..h {
            let r = (y * w * 4) as usize;
            f1.extend_from_slice(&page[r..r + (w * 4) as usize]);
        }
        for y in 180..180 + h {
            let r = (y * w * 4) as usize;
            f2.extend_from_slice(&page[r..r + (w * 4) as usize]);
        }
        assert_eq!(compute_scroll_shift(&f1, &f2, w, h), 180);

        // 奇数偏移同样精确
        let mut f3 = Vec::new();
        for y in 173..173 + h {
            let r = (y * w * 4) as usize;
            f3.extend_from_slice(&page[r..r + (w * 4) as usize]);
        }
        assert_eq!(compute_scroll_shift(&f1, &f3, w, h), 173);
        // 未滚动时返回 0
        assert_eq!(compute_scroll_shift(&f1, &f1, w, h), 0);
    }

    #[test]
    fn horizontal_shift_detection_and_assembly() {
        let w = 400u32;
        let h = 240u32;
        let page_w = 1500u32;
        let mut page = vec![0u8; (page_w * h * 4) as usize];
        let mut seed = 98765u32;
        for y in 0..h {
            for x in 0..page_w {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let i = ((y * page_w + x) * 4) as usize;
                let v = (seed >> 24) as u8;
                page[i] = v;
                page[i + 1] = (x % 251) as u8;
                page[i + 2] = (y % 251) as u8;
                page[i + 3] = 255;
            }
        }
        // 从 x0 截取 w×h 视口
        let crop = |x0: u32| -> Vec<u8> {
            let mut out = Vec::new();
            for y in 0..h {
                let b = ((y * page_w + x0) * 4) as usize;
                out.extend_from_slice(&page[b..b + (w * 4) as usize]);
            }
            out
        };
        let f1 = crop(120);
        let f2 = crop(120 + 137); // 向右滚 137px
        let f0 = crop(120 - 61);  // 向左回滚 61px
        assert_eq!(compute_overlap_delta(&f1, &f2, w, h, true), 137);
        assert_eq!(compute_overlap_delta(&f2, &f1, w, h, true), -137);

        // f2 向右滚、随后回滚到 f0（相对初始 f1 净偏移 -61）→ 左前右后拼接应精确还原
        let right_strip = extract_strip(&f2, w, h, w - 137, 137, true);
        let left_strip = extract_strip(&f0, w, h, 0, 61, true);
        let (ow, oh, assembled) = assemble_long_image(&f1, w, h, &[(61, left_strip)], &[(137, right_strip)], true).unwrap();
        assert_eq!((ow, oh), (w + 61 + 137, h));
        // 起点 x=59，总宽 w+61+137=598，右边界=657，正好等于 page[59..657]
        let mut direct = Vec::new();
        for y in 0..h {
            let b = ((y * page_w + 59) * 4) as usize;
            direct.extend_from_slice(&page[b..b + (ow * 4) as usize]);
        }
        assert_eq!(assembled, direct);
    }
}
