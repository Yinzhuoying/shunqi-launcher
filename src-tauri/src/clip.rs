//! 剪贴板历史：Win32 系统消息监听（不轮询）、文本/图片/文件记录与一键粘贴回填
use crate::config::Config;
use crate::screen;
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder};
use windows_sys::Win32::Foundation::{HGLOBAL, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
    GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard, RemoveClipboardFormatListener,
    SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::System::Ole::{CF_DIB, CF_HDROP, CF_UNICODETEXT};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VK_CONTROL, VK_V,
};
use windows_sys::Win32::UI::Shell::DragQueryFileW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetForegroundWindow,
    GetMessageW, GetWindowThreadProcessId, IsWindow, PostQuitMessage, RegisterClassW, SetForegroundWindow,
    TranslateMessage, HWND_MESSAGE, MSG, WNDCLASSW, WM_CLIPBOARDUPDATE, WM_DESTROY,
};

const MAX_TEXT_ITEMS: usize = 200;
const MAX_IMAGE_ITEMS: usize = 50;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipEntry {
    pub id: String,
    pub kind: String, // text | image | files
    pub text: String, // 文本全文、文件路径换行列表，或图片摘要
    #[serde(default)]
    pub img_file: String, // 相对 data_dir() 的文件名，保证便携模式迁移
    #[serde(default)]
    pub w: u32,
    #[serde(default)]
    pub h: u32,
    #[serde(default)]
    pub hash: u64,
    pub time: u64,
    #[serde(default)]
    pub pinned: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipMeta {
    pub id: String,
    pub kind: String,
    pub preview: String,
    pub w: u32,
    pub h: u32,
    pub time: u64,
    pub pinned: bool,
}

static HISTORY: Lazy<Mutex<Vec<ClipEntry>>> = Lazy::new(|| Mutex::new(Vec::new()));
static CLIP_ENABLED: AtomicBool = AtomicBool::new(true);
static SELF_SEQ: AtomicU32 = AtomicU32::new(0);
static LAST_SEQ: AtomicU32 = AtomicU32::new(0);
static STARTED: AtomicBool = AtomicBool::new(false);
static APP_HANDLE: Lazy<Mutex<Option<AppHandle>>> = Lazy::new(|| Mutex::new(None));
static PREV_FOREGROUND: Lazy<Mutex<isize>> = Lazy::new(|| Mutex::new(0));

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

fn history_file() -> PathBuf {
    crate::config::data_dir().join("clipboard-history.json")
}

fn save_history_locked(list: &[ClipEntry]) {
    let Ok(json) = serde_json::to_string_pretty(list) else { return };
    let dir = crate::config::data_dir();
    let _ = fs::create_dir_all(&dir);
    let tmp = dir.join(format!("clipboard-history.{}.tmp", std::process::id()));
    if fs::write(&tmp, json).is_ok() {
        let _ = fs::rename(&tmp, history_file());
    }
}

fn load_history() -> Vec<ClipEntry> {
    fs::read_to_string(history_file())
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<ClipEntry>>(&s).ok())
        .unwrap_or_default()
}

fn trim_and_clean(list: &mut Vec<ClipEntry>) {
    let mut texts = 0usize;
    let mut imgs = 0usize;
    let mut removed_files: Vec<String> = Vec::new();
    list.retain(|e| {
        if e.pinned {
            return true;
        }
        if e.kind == "image" {
            imgs += 1;
            if imgs > MAX_IMAGE_ITEMS {
                removed_files.push(e.img_file.clone());
                return false;
            }
            true
        } else {
            texts += 1;
            texts <= MAX_TEXT_ITEMS
        }
    });
    let dir = crate::config::data_dir();
    for rel in removed_files {
        if !rel.is_empty() {
            let _ = fs::remove_file(dir.join(rel));
        }
    }
    save_history_locked(list);
}

fn notify_changed() {
    if let Ok(guard) = APP_HANDLE.lock() {
        if let Some(app) = guard.as_ref() {
            let _ = app.emit("clip-changed", ());
        }
    }
}

/// 外部程序写入剪贴板文本（内部工具复用，并标记序列号避免被自身历史重复捕获）
pub fn write_text_clipboard(text: &str, track_self: bool) -> Result<(), String> {
    let wide = screen::to_wide(text);
    unsafe {
        let mut opened = false;
        for _ in 0..6 {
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
        let hmem: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2);
        if hmem.is_null() {
            CloseClipboard();
            return Err("剪贴板内存分配失败".into());
        }
        let dst = GlobalLock(hmem) as *mut u16;
        if dst.is_null() {
            CloseClipboard();
            return Err("剪贴板内存锁定失败".into());
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
        GlobalUnlock(hmem);
        if SetClipboardData(CF_UNICODETEXT as u32, hmem as *mut core::ffi::c_void).is_null() {
            CloseClipboard();
            return Err("写入剪贴板失败".into());
        }
        CloseClipboard();
        if track_self {
            let seq = GetClipboardSequenceNumber();
            SELF_SEQ.store(seq, Ordering::SeqCst);
            LAST_SEQ.store(seq, Ordering::SeqCst);
        }
        Ok(())
    }
}

fn write_image_clipboard(w: u32, h: u32, rgba: &[u8]) -> Result<(), String> {
    let mut r = Err("写入失败".to_string());
    for _ in 0..4 {
        r = screen::set_clipboard_image(w, h, rgba);
        if r.is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let seq = unsafe { GetClipboardSequenceNumber() };
    SELF_SEQ.store(seq, Ordering::SeqCst);
    LAST_SEQ.store(seq, Ordering::SeqCst);
    r
}

fn read_text_clipboard_locked() -> String {
    unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT as u32) == 0 {
            return String::new();
        }
        let hmem = GetClipboardData(CF_UNICODETEXT as u32);
        if hmem.is_null() {
            return String::new();
        }
        let ptr = GlobalLock(hmem) as *const u16;
        if ptr.is_null() {
            return String::new();
        }
        let mut len = 0usize;
        while len < 200_000 && *ptr.add(len) != 0 {
            len += 1;
        }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
        GlobalUnlock(hmem);
        s
    }
}

fn read_files_clipboard_locked() -> Vec<String> {
    let mut out = Vec::new();
    unsafe {
        if IsClipboardFormatAvailable(CF_HDROP as u32) == 0 {
            return out;
        }
        let hdrop = GetClipboardData(CF_HDROP as u32) as *mut core::ffi::c_void;
        if hdrop.is_null() {
            return out;
        }
        let count = DragQueryFileW(hdrop, 0xFFFFFFFF, std::ptr::null_mut(), 0);
        for i in 0..count.min(200) {
            let n = DragQueryFileW(hdrop, i, std::ptr::null_mut(), 0);
            if n > 0 {
                let mut buf = vec![0u16; n as usize + 1];
                DragQueryFileW(hdrop, i, buf.as_mut_ptr(), buf.len() as u32);
                out.push(String::from_utf16_lossy(&buf[..n as usize]));
            }
        }
    }
    out
}

fn fnv_hash(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn open_clipboard_retry() -> bool {
    unsafe {
        for _ in 0..8 {
            if OpenClipboard(std::ptr::null_mut()) != 0 {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }
}

fn on_clipboard_change() {
    let seq = unsafe { GetClipboardSequenceNumber() };
    if seq == 0 || seq == SELF_SEQ.load(Ordering::SeqCst) || seq == LAST_SEQ.load(Ordering::SeqCst) {
        return;
    }
    LAST_SEQ.store(seq, Ordering::SeqCst);
    if !CLIP_ENABLED.load(Ordering::SeqCst) {
        return;
    }
    // 给源程序一点时间补齐多格式数据（如浏览器同时写文本与图片）
    std::thread::sleep(Duration::from_millis(90));
    if !CLIP_ENABLED.load(Ordering::SeqCst) {
        return;
    }

    // 先读文本与文件列表
    let mut text = String::new();
    let mut files: Vec<String> = Vec::new();
    if open_clipboard_retry() {
        text = read_text_clipboard_locked();
        files = read_files_clipboard_locked();
        unsafe { CloseClipboard(); }
    }

    let has_dib = unsafe { IsClipboardFormatAvailable(CF_DIB as u32) != 0 };
    let want_image = {
        let t = text.trim();
        has_dib && files.is_empty() && (t.is_empty() || (t.starts_with("http") && !t.contains('\n')))
    };

    let mut new_entry: Option<ClipEntry> = None;
    if !files.is_empty() {
        let joined = files.join("\n");
        new_entry = Some(ClipEntry {
            id: crate::config::new_id("c"),
            kind: "files".into(),
            text: joined,
            img_file: String::new(),
            w: 0,
            h: 0,
            hash: 0,
            time: now_ms(),
            pinned: false,
        });
    } else if want_image {
        for _ in 0..3 {
            if let Some((w, h, rgba)) = screen::read_clipboard_image_rgba() {
                if w >= 4 && h >= 4 {
                    let hash = fnv_hash(&rgba);
                    let dir = crate::config::data_dir().join("clip-images");
                    let _ = fs::create_dir_all(&dir);
                    let id = crate::config::new_id("ci");
                    let rel = format!("clip-images/{}.png", id);
                    if let Some(bytes) = screen::png_bytes(w, h, &rgba) {
                        if fs::write(crate::config::data_dir().join(&rel), bytes).is_ok() {
                            new_entry = Some(ClipEntry {
                                id,
                                kind: "image".into(),
                                text: format!("图片 {}×{}", w, h),
                                img_file: rel,
                                w,
                                h,
                                hash,
                                time: now_ms(),
                                pinned: false,
                            });
                        }
                    }
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(40));
        }
    } else if !text.trim().is_empty() && text.len() <= 120_000 {
        new_entry = Some(ClipEntry {
            id: crate::config::new_id("c"),
            kind: "text".into(),
            text,
            img_file: String::new(),
            w: 0,
            h: 0,
            hash: 0,
            time: now_ms(),
            pinned: false,
        });
    }

    let Some(entry) = new_entry else { return };
    if let Ok(mut list) = HISTORY.lock() {
        // 与最近一条同类型同内容重复：置顶该条即可，不堆积
        let dup_pos = list.iter().position(|e| {
            if e.kind != entry.kind {
                return false;
            }
            match e.kind.as_str() {
                "image" => e.hash == entry.hash && entry.hash != 0,
                _ => e.text == entry.text,
            }
        });
        if let Some(pos) = dup_pos {
            if !entry.img_file.is_empty() {
                let _ = fs::remove_file(crate::config::data_dir().join(&entry.img_file));
            }
            let mut old = list.remove(pos);
            old.time = now_ms();
            let mut idx = 0;
            while idx < list.len() && list[idx].pinned {
                idx += 1;
            }
            list.insert(idx, old);
            save_history_locked(&list);
            notify_changed();
            return;
        }
        let mut idx = 0;
        while idx < list.len() && list[idx].pinned {
            idx += 1;
        }
        list.insert(idx, entry);
        trim_and_clean(&mut list);
        notify_changed();
    }
}

unsafe extern "system" fn clip_wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CLIPBOARDUPDATE => {
            on_clipboard_change();
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

pub fn set_enabled(enabled: bool, app: &AppHandle) -> Result<(), String> {
    CLIP_ENABLED.store(enabled, Ordering::SeqCst);
    let mut cfg = Config::load();
    cfg.settings.clipboard_enabled = enabled;
    cfg.save()?;
    if enabled {
        // 开启后先把当前剪贴板内容收录一次
        on_clipboard_change();
    }
    let _ = app.emit("clip-enabled-changed", enabled);
    Ok(())
}

/// 启动剪贴板监听线程（只启动一次）
pub fn init(app: &AppHandle) {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    if let Ok(mut h) = APP_HANDLE.lock() {
        *h = Some(app.clone());
    }
    let enabled = Config::load().settings.clipboard_enabled;
    CLIP_ENABLED.store(enabled, Ordering::SeqCst);
    if let Ok(mut list) = HISTORY.lock() {
        *list = load_history();
        trim_and_clean(&mut list);
    }
    std::thread::spawn(|| unsafe {
        let cls = screen::to_wide("ShunQiClipListenerWnd");
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.lpfnWndProc = Some(clip_wnd_proc);
        wc.lpszClassName = cls.as_ptr();
        let atom = RegisterClassW(&wc);
        if atom == 0 {
            return;
        }
        let hwnd = CreateWindowExW(0, cls.as_ptr(), cls.as_ptr(), 0, 0, 0, 0, 0, HWND_MESSAGE, 0 as _, 0 as _, std::ptr::null());
        if hwnd.is_null() {
            return;
        }
        if AddClipboardFormatListener(hwnd) == 0 {
            DestroyWindow(hwnd);
            return;
        }
        LAST_SEQ.store(GetClipboardSequenceNumber(), Ordering::SeqCst);
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        RemoveClipboardFormatListener(hwnd);
        DestroyWindow(hwnd);
    });
}

fn preview_text(s: &str, max_chars: usize) -> String {
    let clean = s.replace("\r\n", "\n");
    let trimmed = clean.trim_end();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let mut out: String = trimmed.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

pub fn read_clipboard_text_public() -> Result<String, String> {
    if !open_clipboard_retry() {
        return Err("无法打开剪贴板".into());
    }
    let s = read_text_clipboard_locked();
    unsafe { CloseClipboard(); }
    Ok(s)
}

pub fn get_entry_text(id: &str) -> Option<String> {
    HISTORY.lock().ok().and_then(|l| l.iter().find(|e| e.id == id).map(|e| e.text.clone()))
}

pub fn get_entry_image_info(id: &str) -> Option<String> {
    HISTORY.lock().ok().and_then(|l| l.iter().find(|e| e.id == id).map(|e| e.img_file.clone()))
}

#[tauri::command]
pub fn clip_list() -> Vec<ClipMeta> {
    HISTORY.lock().map(|list| {
        list.iter().map(|e| ClipMeta {
            id: e.id.clone(),
            kind: e.kind.clone(),
            preview: preview_text(&e.text, 420),
            w: e.w,
            h: e.h,
            time: e.time,
            pinned: e.pinned,
        }).collect()
    }).unwrap_or_default()
}

#[tauri::command]
pub fn clip_image_data(id: String) -> Result<Option<String>, String> {
    let rel = HISTORY.lock().ok().and_then(|list| {
        list.iter().find(|e| e.id == id).map(|e| e.img_file.clone())
    });
    let Some(rel) = rel else { return Ok(None) };
    if rel.is_empty() {
        return Ok(None);
    }
    let path = crate::config::data_dir().join(rel);
    fs::read(path)
        .ok()
        .map(|b| format!("data:image/png;base64,{}", base64::Engine::encode(&base64::engine::general_purpose::STANDARD, b)))
        .ok_or_else(|| "图片文件不存在".into())
        .map(Some)
}

fn send_ctrl_v() {
    unsafe {
        let mut inputs = [
            INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VK_CONTROL, wScan: 0, dwFlags: 0, time: 0, dwExtraInfo: 0 } } },
            INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VK_V, wScan: 0, dwFlags: 0, time: 0, dwExtraInfo: 0 } } },
            INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VK_V, wScan: 0, dwFlags: KEYEVENTF_KEYUP, time: 0, dwExtraInfo: 0 } } },
            INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VK_CONTROL, wScan: 0, dwFlags: KEYEVENTF_KEYUP, time: 0, dwExtraInfo: 0 } } },
        ];
        SendInput(inputs.len() as u32, inputs.as_mut_ptr(), std::mem::size_of::<INPUT>() as i32);
    }
}

#[tauri::command]
pub fn clip_paste(id: String, auto_paste: Option<bool>, app: AppHandle) -> Result<(), String> {
    let entry = HISTORY.lock().ok().and_then(|list| list.iter().find(|e| e.id == id).cloned()).ok_or("该剪贴板记录已不存在")?;
    match entry.kind.as_str() {
        "image" => {
            let bytes = fs::read(crate::config::data_dir().join(&entry.img_file)).map_err(|e| format!("读取图片失败: {}", e))?;
            let (w, h, rgba) = screen::decode_png_rgba(&bytes).ok_or("图片解码失败")?;
            write_image_clipboard(w, h, &rgba)?;
        }
        _ => write_text_clipboard(&entry.text, true)?,
    }

    if let Some(win) = app.get_webview_window("clip") {
        let _ = win.hide();
    }
    let do_paste = auto_paste.unwrap_or_else(|| Config::load().settings.clip_auto_paste);
    if do_paste {
        let prev = PREV_FOREGROUND.lock().ok().map(|g| *g).unwrap_or(0);
        if prev != 0 {
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(90));
                unsafe {
                    let hwnd = prev as HWND;
                    if IsWindow(hwnd) != 0 {
                        SetForegroundWindow(hwnd);
                    }
                }
                std::thread::sleep(Duration::from_millis(80));
                send_ctrl_v();
            });
        }
    }
    Ok(())
}

#[tauri::command]
pub fn clip_toggle_pin(id: String) -> Result<(), String> {
    if let Ok(mut list) = HISTORY.lock() {
        if let Some(pos) = list.iter().position(|e| e.id == id) {
            list[pos].pinned = !list[pos].pinned;
            let item = list.remove(pos);
            if item.pinned {
                list.insert(0, item);
            } else {
                let mut idx = 0;
                while idx < list.len() && list[idx].pinned {
                    idx += 1;
                }
                list.insert(idx, item);
            }
            save_history_locked(&list);
            notify_changed();
        }
    }
    Ok(())
}

#[tauri::command]
pub fn clip_delete(id: String) -> Result<(), String> {
    if let Ok(mut list) = HISTORY.lock() {
        if let Some(pos) = list.iter().position(|e| e.id == id) {
            let item = list.remove(pos);
            if item.kind == "image" && !item.img_file.is_empty() {
                let _ = fs::remove_file(crate::config::data_dir().join(&item.img_file));
            }
            save_history_locked(&list);
            notify_changed();
        }
    }
    Ok(())
}

#[tauri::command]
pub fn clip_clear(include_pinned: bool) -> Result<(), String> {
    if let Ok(mut list) = HISTORY.lock() {
        let mut removed_imgs = Vec::new();
        list.retain(|e| {
            let keep = !include_pinned && e.pinned;
            if !keep && e.kind == "image" {
                removed_imgs.push(e.img_file.clone());
            }
            keep
        });
        let dir = crate::config::data_dir();
        for rel in removed_imgs {
            if !rel.is_empty() {
                let _ = fs::remove_file(dir.join(rel));
            }
        }
        save_history_locked(&list);
        notify_changed();
    }
    Ok(())
}

#[tauri::command]
pub fn clip_set_enabled(enabled: bool, app: AppHandle) -> Result<(), String> {
    set_enabled(enabled, &app)
}

#[tauri::command]
pub fn clip_set_auto_paste(enabled: bool) -> Result<(), String> {
    let mut cfg = Config::load();
    cfg.settings.clip_auto_paste = enabled;
    cfg.save()
}

/// 打开或隐藏剪贴板历史浮窗（同时记录唤起前的原前台窗口以便回填粘贴）
pub fn toggle_clip_window(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("clip") {
        if win.is_visible().unwrap_or(false) {
            let _ = win.hide();
            return;
        }
    }
    open_clip_window(app);
}

/// 供 save_config 同步运行时开关（不重复写盘）
pub fn sync_enabled_runtime(enabled: bool) {
    CLIP_ENABLED.store(enabled, Ordering::SeqCst);
}

fn position_clip_window(win: &tauri::WebviewWindow, cx: i32, cy: i32) {
    let work = screen::work_area_at(cx, cy);
    let (ww, wh) = (420i32, 560i32);
    let (x, y) = match win.outer_size() {
        Ok(sz) => {
            let mut nx = cx - sz.width as i32 / 2;
            let mut ny = cy + 18;
            if ny + sz.height as i32 > work.bottom {
                ny = cy - sz.height as i32 - 18;
            }
            nx = nx.clamp(work.left, (work.right - sz.width as i32).max(work.left));
            ny = ny.clamp(work.top, (work.bottom - sz.height as i32).max(work.top));
            (nx, ny)
        }
        Err(_) => (cx - ww / 2, cy - wh - 20),
    };
    let _ = win.set_position(tauri::Position::Physical(tauri::PhysicalPosition::new(x, y)));
}

pub fn open_clip_window(app: &AppHandle) {
    let prev = unsafe { GetForegroundWindow() };
    let prev_pid = unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(prev, &mut pid);
        pid
    };
    if prev_pid != std::process::id() {
        if let Ok(mut g) = PREV_FOREGROUND.lock() {
            *g = prev as isize;
        }
    }
    let mut pt: POINT = unsafe { std::mem::zeroed() };
    unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut pt) };
    if let Some(existing) = app.get_webview_window("clip") {
        position_clip_window(&existing, pt.x, pt.y);
        let _ = existing.show();
        let _ = existing.set_focus();
        let _ = existing.emit("clip-opened", ());
        return;
    }
    // 首次创建：不在 builder 上传坐标（builder 的 position 是逻辑像素，直接传物理像素会在
    // 150% 缩放下把窗口推到右下屏幕外）。先按逻辑尺寸 430×560 建窗，再用物理坐标定位函数
    // 按真实外框尺寸夹紧到光标所在显示器工作区内，与复用分支保持完全一致。
    let bg = if Config::load().settings.theme == "light" {
        tauri::window::Color(245, 246, 248, 255)
    } else {
        tauri::window::Color(30, 30, 36, 255)
    };
    match WebviewWindowBuilder::new(app, "clip", WebviewUrl::App("tools/clip.html".into()))
        .title("剪贴板历史")
        .inner_size(430.0, 560.0)
        .background_color(bg)
        .decorations(false)
        .transparent(false)
        .resizable(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .shadow(true)
        .focused(true)
        .build()
    {
        Ok(win) => {
            position_clip_window(&win, pt.x, pt.y);
            let _ = win.show();
            let _ = win.set_focus();
            let win_ref = win.clone();
            win.on_window_event(move |ev| {
                if let tauri::WindowEvent::Focused(false) = ev {
                    let w = win_ref.clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(220));
                        if w.is_visible().unwrap_or(false) && !w.is_focused().unwrap_or(true) {
                            let _ = w.hide();
                        }
                    });
                }
            });
        }
        Err(e) => {
            eprintln!("创建剪贴板窗口失败: {}", e);
            crate::tools::notify(app, "剪贴板窗口打开失败，请重试");
        }
    }
}
