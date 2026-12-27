//! 区域录屏（GIF 增量编码，低内存占用）与 GIF / MP4 / WebP 导出，以及录屏与长截图共用的控制条窗口
use crate::screen;
use crate::tools;
use once_cell::sync::Lazy;
use std::borrow::Cow;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_dialog::DialogExt;
use windows_sys::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::System::Ole::CF_HDROP;
use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
use windows_sys::Win32::UI::WindowsAndMessaging::{IsWindowVisible, ShowWindowAsync, SW_HIDE};

const CREATE_NO_WINDOW: u32 = 0x08000000;

static REC_ACTIVE: AtomicBool = AtomicBool::new(false);
static REC_STOP: AtomicBool = AtomicBool::new(false);
static REC_PAUSED: AtomicBool = AtomicBool::new(false);
static REC_START_EPOCH_MS: AtomicU64 = AtomicU64::new(0);
static RECBAR_HWND: AtomicUsize = AtomicUsize::new(0);

static REC_STATE: Lazy<Mutex<serde_json::Value>> = Lazy::new(|| Mutex::new(serde_json::json!({
    "mode": "record", "seconds": 0, "frames": 0, "paused": false, "pieces": 1, "height": 0
})));

struct GifResult {
    gif: Vec<u8>,
    w: u32,
    h: u32,
    ms: u64,
}
static LAST_GIF: Lazy<Mutex<Option<GifResult>>> = Lazy::new(|| Mutex::new(None));

pub fn is_recording() -> bool {
    REC_ACTIVE.load(Ordering::SeqCst)
}

pub(crate) fn rec_start_epoch_ms() -> u64 {
    REC_START_EPOCH_MS.load(Ordering::Relaxed)
}

/// 纯原子操作停止录制：绝不获取任何互斥锁，也不会卡在 Tauri 主线程队列上
pub fn request_stop() {
    REC_STOP.store(true, Ordering::SeqCst);
    crate::capture::longshot_stop_flag();
}

/// 跨线程立即隐藏录制控制条（Win32 ShowWindowAsync 非阻塞投递，不依赖主线程消息泵）
pub(crate) fn hide_recbar_now() {
    let h = RECBAR_HWND.load(Ordering::Relaxed);
    if h != 0 {
        unsafe {
            let hwnd = h as windows_sys::Win32::Foundation::HWND;
            if !hwnd.is_null() && IsWindowVisible(hwnd) != 0 {
                let _ = ShowWindowAsync(hwnd, SW_HIDE);
            }
        }
    }
}

pub fn show_recbar(app: &AppHandle, mode: &str, bottom_cx: i32, bottom_y: i32) {
    if crate::watchdog::is_main_thread() {
        show_recbar_main(app, mode, bottom_cx, bottom_y);
        return;
    }
    let app_c = app.clone();
    let mode_s = mode.to_string();
    let _ = app.run_on_main_thread(move || show_recbar_main(&app_c, &mode_s, bottom_cx, bottom_y));
}

fn show_recbar_main(app: &AppHandle, mode: &str, bottom_cx: i32, bottom_y: i32) {
    if let Ok(mut st) = REC_STATE.lock() {
        *st = serde_json::json!({ "mode": mode, "seconds": 0, "frames": 0, "paused": false, "pieces": 1, "height": 0 });
    }
    let work = screen::work_area_at(bottom_cx, bottom_y);
    let (ww, wh) = (372i32, 54i32);
    let x = (bottom_cx - ww / 2).clamp(work.left, (work.right - ww).max(work.left));
    let mut y = bottom_y + 10;
    if y + wh > work.bottom {
        y = bottom_y - wh - 24;
    }
    let y = y.clamp(work.top, (work.bottom - wh).max(work.top));

    if let Some(win) = app.get_webview_window("recbar") {
        let _ = win.set_size(tauri::Size::Logical(tauri::LogicalSize::new(ww as f64, wh as f64)));
        let _ = win.set_position(tauri::Position::Physical(tauri::PhysicalPosition::new(x, y)));
        if let Ok(h) = win.hwnd() {
            RECBAR_HWND.store(h.0 as usize, Ordering::Relaxed);
        }
        let _ = win.show();
        return;
    }
    let res = WebviewWindowBuilder::new(app, "recbar", WebviewUrl::App("tools/recbar.html".into()))
        .title("")
        .inner_size(ww as f64, wh as f64)
        .position(x as f64, y as f64)
        .decorations(false)
        .transparent(false)
        .resizable(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .shadow(true)
        .focused(false)
        .build();
    if let Ok(win) = res {
        if let Ok(h) = win.hwnd() {
            RECBAR_HWND.store(h.0 as usize, Ordering::Relaxed);
        }
        let _ = win.set_position(tauri::Position::Physical(tauri::PhysicalPosition::new(x, y)));
        let _ = win.show();
    }
}

pub fn close_recbar(app: &AppHandle) {
    hide_recbar_now();
    let app_c = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(win) = app_c.get_webview_window("recbar") {
            let _ = win.hide(); // 常驻复用，不销毁标签
        }
    });
}

pub fn update_long_progress(pieces: u32, extent: u32, horizontal: bool, _app: &AppHandle) {
    if let Ok(mut st) = REC_STATE.lock() {
        *st = serde_json::json!({
            "mode": if horizontal { "long_h" } else { "long" },
            "pieces": pieces,
            "height": extent,
            "width": if horizontal { extent } else { 0 }
        });
    }
}

#[tauri::command]
pub fn get_recbar_state() -> serde_json::Value {
    let mut v = REC_STATE.lock().map(|s| s.clone()).unwrap_or(serde_json::json!({}));
    if let Some(obj) = v.as_object_mut() {
        if obj.get("mode").and_then(|m| m.as_str()) == Some("record") {
            obj.insert("paused".into(), serde_json::json!(REC_PAUSED.load(Ordering::SeqCst)));
        }
    }
    v
}

#[tauri::command]
pub fn rec_toggle_pause() {
    if is_recording() {
        REC_PAUSED.fetch_xor(true, Ordering::SeqCst);
    }
}

#[tauri::command]
pub fn rec_stop_all() {
    request_stop();
    hide_recbar_now();
}

/// 把 32³ RGB 桶中心映射到固定调色板最近色索引（只建一次 LUT，后续每帧纯查表索引）
fn build_palette_lut(palette: &[u8]) -> Vec<u8> {
    let mut colors: Vec<(i32, i32, i32)> = palette
        .chunks_exact(3)
        .map(|c| (c[0] as i32, c[1] as i32, c[2] as i32))
        .collect();
    if colors.is_empty() {
        colors.push((0, 0, 0));
    }
    let mut lut = vec![0u8; 32 * 32 * 32];
    for ri in 0..32i32 {
        let r = ri * 255 / 31;
        for gi in 0..32i32 {
            let g = gi * 255 / 31;
            for bi in 0..32i32 {
                let b = bi * 255 / 31;
                let mut best = 0u8;
                let mut bd = i32::MAX;
                for (pi, &(pr, pg, pb)) in colors.iter().enumerate() {
                    let dr = pr - r;
                    let dg = pg - g;
                    let db = pb - b;
                    let d = dr * dr + dg * dg + db * db;
                    if d < bd {
                        bd = d;
                        best = pi as u8;
                        if d == 0 { break; }
                    }
                }
                lut[(ri * 1024 + gi * 32 + bi) as usize] = best;
            }
        }
    }
    lut
}

fn fallback_palette() -> Vec<u8> {
    let mut pal = Vec::with_capacity(256 * 3);
    for i in 0..216u32 {
        pal.push(((i / 36) * 51) as u8);
        pal.push((((i / 6) % 6) * 51) as u8);
        pal.push(((i % 6) * 51) as u8);
    }
    while pal.len() < 256 * 3 {
        let v = ((pal.len() / 3 - 216) * 255 / 39) as u8;
        pal.push(v); pal.push(v); pal.push(v);
    }
    pal
}

fn map_with_lut(raw: &[u8], lut: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() / 4);
    for px in raw.chunks_exact(4) {
        let key = ((px[0] as usize >> 3) << 10) | ((px[1] as usize >> 3) << 5) | (px[2] as usize >> 3);
        out.push(lut[key]);
    }
    out
}

/// 录制主循环（纯函数式核心，不创建任何窗口，便于单测直接验证真实抓屏与 GIF 编码）。
/// 停止条件：stop 原子标志（由看门狗 Esc / 控制条按钮 / 快捷键立即置位）或录制满 120 秒。
fn record_gif_frames(
    x: i32, y: i32, w: u32, h: u32, fps: u32,
    stop: &AtomicBool, paused: &AtomicBool,
    mut on_state: impl FnMut(u64, u32, bool),
) -> Option<GifResult> {
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL); }
    // SRCCOPY 连续抓屏，不强制 CAPTUREBLT 合成硬件/分层平面
    let (fw, fh, first_rgba) = screen::capture_rgba_ex(x, y, w, h, true, false)?;
    let scale = (1280.0f64 / fw as f64).min(1.0).min(65000.0 / fh as f64);
    let dw = ((fw as f64 * scale).round() as u32).clamp(2, 65500);
    let dh = ((fh as f64 * scale).round() as u32).clamp(2, 65500);
    let fps = fps.clamp(2, 30);
    let interval = Duration::from_millis((1000u64 / fps as u64).max(1));

    let first_resized = screen::resize_box(&first_rgba, fw, fh, dw, dh);
    let mut pal_px = first_resized.clone();
    let first_q = gif::Frame::from_rgba_speed(dw as u16, dh as u16, &mut pal_px, 20);
    let palette: Vec<u8> = first_q.palette.filter(|p| !p.is_empty()).unwrap_or_else(fallback_palette);
    let lut = build_palette_lut(&palette);

    let mut out_buf: Vec<u8> = Vec::new();
    let frames_cnt = AtomicU32::new(0);
    let mut running_ms: u64;
    {
        let mut enc = gif::Encoder::new(&mut out_buf, dw as u16, dh as u16, &palette).ok()?;
        let _ = enc.set_repeat(gif::Repeat::Infinite);

        let mut frame0 = gif::Frame {
            width: dw as u16,
            height: dh as u16,
            buffer: Cow::Owned(map_with_lut(&first_resized, &lut)),
            delay: (interval.as_millis() as f32 / 10.0).round().max(2.0) as u16,
            dispose: gif::DisposalMethod::Background,
            ..Default::default()
        };
        frame0.interlaced = false;
        enc.write_frame(&frame0).ok()?;
        frames_cnt.store(1, Ordering::Relaxed);

        let start_all = Instant::now();
        running_ms = interval.as_millis() as u64;
        let mut last_time = start_all;
        let mut next_due = start_all + interval;
        let mut last_state_push = Instant::now();

        loop {
            if stop.load(Ordering::SeqCst) || start_all.elapsed() > Duration::from_secs(120) {
                break;
            }
            if paused.load(Ordering::SeqCst) {
                on_state(running_ms / 1000, frames_cnt.load(Ordering::Relaxed), true);
                std::thread::sleep(Duration::from_millis(40));
                let now = Instant::now();
                last_time = now;
                next_due = now + interval;
                continue;
            }
            let now = Instant::now();
            if now < next_due {
                std::thread::sleep((next_due - now).min(Duration::from_millis(20)));
                continue;
            }
            next_due = now + interval; // 慢帧顺延下一拍，绝不零休眠追赶

            let Some((cw, ch, raw)) = screen::capture_rgba_ex(x, y, w, h, true, false) else {
                std::thread::sleep(Duration::from_millis(40));
                continue;
            };
            let resized = screen::resize_box(&raw, cw, ch, dw, dh);
            let dt_ms = now.saturating_duration_since(last_time).as_millis().max(1) as u64;
            last_time = now;
            let frame = gif::Frame {
                width: dw as u16,
                height: dh as u16,
                buffer: Cow::Owned(map_with_lut(&resized, &lut)),
                delay: ((dt_ms as f32) / 10.0).round().max(2.0) as u16,
                dispose: gif::DisposalMethod::Background,
                ..Default::default()
            };
            if enc.write_frame(&frame).is_err() {
                break;
            }
            let fcount = frames_cnt.fetch_add(1, Ordering::Relaxed) + 1;
            running_ms += dt_ms;
            if last_state_push.elapsed() >= Duration::from_millis(300) {
                last_state_push = Instant::now();
                on_state(running_ms / 1000, fcount, false);
            }
        }
    }

    let ms = running_ms.max(200);
    let out_w = u16::from_le_bytes([out_buf[6], out_buf[7]]) as u32;
    let out_h = u16::from_le_bytes([out_buf[8], out_buf[9]]) as u32;
    if frames_cnt.load(Ordering::Relaxed) == 0 || out_buf.is_empty() {
        return None;
    }
    Some(GifResult { gif: out_buf, w: out_w, h: out_h, ms })
}

pub fn start_recording(x: i32, y: i32, w: u32, h: u32, fps: u32, app: &AppHandle) {
    if is_recording() {
        request_stop();
        return;
    }
    if w < 4 || h < 4 {
        tools::notify(app, "录制区域太小");
        return;
    }
    if REC_ACTIVE.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return;
    }
    REC_STOP.store(false, Ordering::SeqCst);
    REC_PAUSED.store(false, Ordering::SeqCst);
    REC_START_EPOCH_MS.store(crate::watchdog::epoch_ms(), Ordering::SeqCst);

    show_recbar(app, "record", x + w as i32 / 2, y + h as i32);
    let app2 = app.clone();
    std::thread::spawn(move || {
        let res = record_gif_frames(x, y, w, h, fps, &REC_STOP, &REC_PAUSED, |sec, frames, paused_flag| {
            if let Ok(mut st) = REC_STATE.lock() {
                *st = serde_json::json!({
                    "mode": "record", "seconds": sec, "frames": frames, "paused": paused_flag
                });
            }
        });
        REC_ACTIVE.store(false, Ordering::SeqCst);
        close_recbar(&app2);

        if let Some(item) = res {
            if let Ok(mut g) = LAST_GIF.lock() {
                *g = Some(item);
            }
            let app3 = app2.clone();
            let _ = app2.run_on_main_thread(move || open_recview(&app3));
        } else {
            tools::notify(&app2, "录制未生成有效画面（区域可能被遮挡或抓屏失败）");
        }
    });
}

fn open_recview(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("recview") {
        let _ = w.show();
        let _ = w.set_focus();
        let _ = w.eval("window.location.reload()");
        return;
    }
    let res = WebviewWindowBuilder::new(app, "recview", WebviewUrl::App("tools/recview.html".into()))
        .title("录屏预览")
        .inner_size(760.0, 600.0)
        .min_inner_size(460.0, 380.0)
        .decorations(true)
        .transparent(false)
        .resizable(true)
        .center()
        .focused(true)
        .build();
    if let Ok(win) = res {
        let _ = win.show();
        let _ = win.set_focus();
    }
}

fn find_ffmpeg() -> Option<PathBuf> {
    let path_env = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_env) {
        let cand = dir.join("ffmpeg.exe");
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

#[tauri::command]
pub fn get_recording_preview() -> serde_json::Value {
    let g = LAST_GIF.lock().ok();
    let Some(item) = g.as_ref().and_then(|x| x.as_ref()) else {
        return serde_json::json!({ "ok": false });
    };
    use base64::Engine;
    serde_json::json!({
        "ok": true,
        "dataUrl": format!("data:image/gif;base64,{}", base64::engine::general_purpose::STANDARD.encode(&item.gif)),
        "w": item.w,
        "h": item.h,
        "ms": item.ms,
        "bytes": item.gif.len(),
        "hasFfmpeg": find_ffmpeg().is_some(),
    })
}

#[tauri::command]
pub async fn save_recording_gif(app: AppHandle) -> Result<String, String> {
    let bytes = LAST_GIF.lock().ok().and_then(|g| g.as_ref().map(|x| x.gif.clone())).ok_or("没有可保存的录制")?;
    let default_name = format!("瞬启录屏_{}.gif", crate::capture::stamp_now());
    let app_dlg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        app_dlg.dialog()
            .file()
            .add_filter("GIF 动图", &["gif"])
            .set_file_name(default_name)
            .blocking_save_file()
            .and_then(|p| p.into_path().ok())
            .map(|p| p.to_string_lossy().to_string())
    })
    .await
    .map_err(|e| e.to_string())?
    .map_or(Ok(String::new()), |path| {
        fs::write(&path, &bytes).map_err(|e| format!("写入 GIF 失败: {}", e))?;
        tools::notify(&app, "✓ GIF 已保存");
        Ok(path)
    })
}

#[tauri::command]
pub async fn export_recording_video(format: String, app: AppHandle) -> Result<String, String> {
    let Some(ffmpeg) = find_ffmpeg() else {
        return Err("未在系统 PATH 中检测到 ffmpeg。导出 GIF 不受影响；如需 MP4/WebP 请先安装 ffmpeg 并加入 PATH。".into());
    };
    let bytes = LAST_GIF.lock().ok().and_then(|g| g.as_ref().map(|x| x.gif.clone())).ok_or("没有录制内容")?;
    let ext = if format == "mp4" { "mp4" } else { "webp" };
    let filter = if ext == "mp4" { "MP4 视频" } else { "WebP 动图" };
    let default_name = format!("瞬启录屏_{}.{}", crate::capture::stamp_now(), ext);
    let app_dlg = app.clone();
    let target = tauri::async_runtime::spawn_blocking(move || {
        app_dlg.dialog()
            .file()
            .add_filter(filter, &[ext])
            .set_file_name(default_name)
            .blocking_save_file()
            .and_then(|p| p.into_path().ok())
            .map(|p| p.to_string_lossy().to_string())
    })
    .await
    .map_err(|e| e.to_string())?;
    let Some(out_path) = target else { return Ok(String::new()) };

    let tmp_gif = std::env::temp_dir().join(format!("shunqi_rec_{}.gif", std::process::id()));
    fs::write(&tmp_gif, &bytes).map_err(|e| e.to_string())?;

    let mut cmd = std::process::Command::new(ffmpeg);
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.arg("-y").arg("-i").arg(&tmp_gif);
    if ext == "mp4" {
        cmd.args(["-c:v", "libx264", "-preset", "veryfast", "-pix_fmt", "yuv420p", "-vf", "pad=ceil(iw/2)*2:ceil(ih/2)*2", "-movflags", "+faststart"]);
    } else {
        cmd.args(["-c:v", "libwebp", "-q:v", "80"]);
    }
    cmd.arg(&out_path);
    let output = tauri::async_runtime::spawn_blocking(move || cmd.output()).await.map_err(|e| e.to_string())?;
    let _ = fs::remove_file(&tmp_gif);

    match output {
        Ok(out) if out.status.success() && std::path::Path::new(&out_path).exists() => {
            tools::notify(&app, &format!("✓ 已导出 {}", ext.to_uppercase()));
            Ok(out_path)
        }
        Ok(out) => {
            let msg = String::from_utf8_lossy(&out.stderr);
            let tail: String = msg.lines().last().unwrap_or("ffmpeg 转码失败").to_string();
            Err(format!("转码失败：{}", tail))
        }
        Err(e) => Err(format!("无法启动 ffmpeg: {}", e)),
    }
}

#[tauri::command]
pub fn copy_recording_gif_file(app: AppHandle) -> Result<(), String> {
    let bytes = LAST_GIF.lock().ok().and_then(|g| g.as_ref().map(|x| x.gif.clone())).ok_or("没有录制内容")?;
    let dir = crate::config::data_dir().join("exports");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(format!("瞬启录屏_{}.gif", crate::capture::stamp_now()));
    fs::write(&path, &bytes).map_err(|e| e.to_string())?;

    // DROPFILES 结构：20 字节头（pFiles=20, fWide=1）+ 双 \0 结尾的宽字符路径
    let wide = screen::to_wide(&path.to_string_lossy());
    let mut data = vec![0u8; 20];
    data[0..4].copy_from_slice(&20u32.to_le_bytes());
    data[16..20].copy_from_slice(&1u32.to_le_bytes());
    for ch in wide {
        data.extend_from_slice(&ch.to_le_bytes());
    }
    data.extend_from_slice(&[0, 0]);

    unsafe {
        let mut opened = false;
        for _ in 0..5 {
            if OpenClipboard(std::ptr::null_mut()) != 0 {
                opened = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        if !opened {
            return Err("无法打开剪贴板".into());
        }
        EmptyClipboard();
        let hmem = GlobalAlloc(GMEM_MOVEABLE, data.len());
        if hmem.is_null() {
            CloseClipboard();
            return Err("剪贴板内存分配失败".into());
        }
        let dst = GlobalLock(hmem) as *mut u8;
        if dst.is_null() {
            CloseClipboard();
            return Err("内存锁定失败".into());
        }
        std::ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len());
        GlobalUnlock(hmem);
        if SetClipboardData(CF_HDROP as u32, hmem as *mut core::ffi::c_void).is_null() {
            CloseClipboard();
            return Err("写入剪贴板失败".into());
        }
        CloseClipboard();
    }
    tools::notify(&app, "✓ 已复制 GIF 文件，可直接粘贴到微信/QQ 或文件夹");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_lut_maps_exact_palette_colors_and_black() {
        let pal = vec![0, 0, 0, 255, 0, 0, 0, 255, 0, 255, 255, 255];
        let lut = build_palette_lut(&pal);
        let raw = vec![0, 0, 0, 255, 255, 0, 0, 255, 0, 255, 0, 255, 255, 255, 255, 255];
        let idx = map_with_lut(&raw, &lut);
        assert_eq!(idx.len(), 4);
        assert_eq!(idx[0], 0);
        assert_eq!(idx[3], 3);
    }

    #[test]
    fn fallback_palette_has_256_colors() {
        assert_eq!(fallback_palette().len(), 256 * 3);
    }

    #[test]
    fn real_screen_record_produces_decodable_gif_frames() {
        let stop = AtomicBool::new(false);
        let paused = AtomicBool::new(false);
        let stop_clone = &stop;
        // 在独立线程里 1.4s 后置停止位，验证 stop 原子标志无需主线程/窗口即可终止录制
        std::thread::scope(|scope| {
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(1400));
                stop_clone.store(true, Ordering::SeqCst);
            });
            let t0 = Instant::now();
            let res = record_gif_frames(0, 0, 320, 240, 10, &stop, &paused, |_, _, _| {}).expect("GIF recording failed");
            let elapsed = t0.elapsed();
            assert!(elapsed < Duration::from_secs(5), "recording did not stop promptly: {:?}", elapsed);
            assert!(res.w > 0 && res.h > 0);
            let mut decoder = gif::Decoder::new(&res.gif[..]).expect("invalid GIF header");
            let mut frames = 0;
            while let Some(f) = decoder.read_next_frame().expect("decode frame") {
                assert_eq!(f.width as u32, res.w);
                assert_eq!(f.height as u32, res.h);
                frames += 1;
            }
            assert!(frames >= 3, "expected multiple frames, got {}", frames);
        });
    }
}
