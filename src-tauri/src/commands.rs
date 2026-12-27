use crate::ball;
use crate::config::{new_id, Config, LaunchItem};
use crate::everything::{self, EverythingResult};
use crate::icons;
use crate::pathutil;
use crate::webicon;
use crate::window;
use std::ffi::OsString;
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_dialog::DialogExt;
use windows_sys::Win32::Foundation::{HGLOBAL, HWND};
use windows_sys::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData};
use windows_sys::Win32::System::Ole::CF_UNICODETEXT;
use windows_sys::Win32::System::Registry::{RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_SZ};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};

fn to_wide(s: &str) -> Vec<u16> {
    OsString::from(s).encode_wide().chain(Some(0)).collect()
}

fn shell_execute_dir(path: &str, args: &str, verb: &str, workdir: Option<&str>) -> Result<(), String> {
    let p = to_wide(path);
    let a = to_wide(args);
    let v = to_wide(verb);
    let w = workdir.map(to_wide);
    let res = unsafe {
        ShellExecuteW(
            0 as HWND,
            v.as_ptr(),
            p.as_ptr(),
            if a.is_empty() { std::ptr::null() } else { a.as_ptr() },
            match &w {
                Some(wptr) => wptr.as_ptr(),
                None => std::ptr::null(),
            },
            5, // SW_SHOW
        )
    };
    if (res as isize) <= 32 {
        Err(format!("无法启动（ShellExecute 错误码 {}）", res as isize))
    } else {
        Ok(())
    }
}

fn copy_text_to_clipboard(text: &str) -> Result<(), String> {
    let wide = to_wide(text);
    let bytes = wide.len() * 2;
    unsafe {
        if OpenClipboard(0 as HWND) == 0 {
            return Err("无法打开剪贴板".into());
        }
        EmptyClipboard();
        let hmem: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if hmem.is_null() {
            CloseClipboard();
            return Err("剪贴板内存分配失败".into());
        }
        let dst = GlobalLock(hmem) as *mut u16;
        if !dst.is_null() {
            std::ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
            GlobalUnlock(hmem);
            if SetClipboardData(CF_UNICODETEXT as u32, hmem).is_null() {
                CloseClipboard();
                return Err("写入剪贴板失败".into());
            }
        }
        CloseClipboard();
    }
    Ok(())
}

fn reveal_in_explorer(path: &str) -> Result<(), String> {
    let p = Path::new(path);
    if p.is_dir() {
        return shell_execute_dir(path, "", "open", None);
    }
    let arg = format!("/select,\"{}\"", path.replace('"', ""));
    shell_execute_dir("explorer.exe", &arg, "open", None)
}

#[tauri::command]
pub fn get_config() -> Config {
    Config::load()
}

#[tauri::command]
pub fn save_config(cfg: Config, app: AppHandle) -> Result<(), String> {
    cfg.save()?;
    window::set_auto_dock(cfg.settings.auto_dock);
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.set_always_on_top(cfg.settings.always_on_top);
        let _ = window::apply_opacity(&win, cfg.settings.opacity);
    }
    ball::sync_visible(cfg.settings.ball_enabled);
    ball::sync_topmost(cfg.settings.ball_topmost);
    crate::clip::sync_enabled_runtime(cfg.settings.clipboard_enabled);
    Ok(())
}

#[tauri::command]
pub fn hide_popup(app: AppHandle) {
    if let Some(win) = app.get_webview_window("popup") {
        let _ = win.hide();
    }
}

fn record_usage_and_emit(app: &AppHandle, item_id: &str) {
    if item_id.is_empty() {
        return;
    }
    if let Ok(Some((count, last_used))) = Config::record_usage(item_id) {
        let _ = app.emit("usage-changed", serde_json::json!({
            "id": item_id,
            "useCount": count,
            "lastUsed": last_used
        }));
    }
}

#[tauri::command]
pub fn launch_item(item: LaunchItem, admin: bool, app: AppHandle) -> Result<(), String> {
    if item.kind == "flow" {
        let cfg = Config::load();
        for id in &item.flow_ids {
            if let Some(sub) = cfg.items.iter().find(|x| &x.id == id) {
                let _ = launch_item(sub.clone(), false, app.clone());
            }
        }
        record_usage_and_emit(&app, &item.id);
        return Ok(());
    }
    if item.path.trim().is_empty() {
        return Err("项目路径为空".into());
    }
    let target = pathutil::resolve_for_launch_here(&item.path);
    // 以目标程序所在文件夹作为工作目录运行便携软件（裸命令如 notepad.exe 不设目录）
    let workdir = if !webicon::is_web_url(&target) && Path::new(&target).is_absolute() {
        Path::new(&target).parent().map(|p| p.to_string_lossy().to_string())
    } else {
        None
    };
    let verb = if admin { "runas" } else { "open" };
    shell_execute_dir(&target, &item.args, verb, workdir.as_deref())?;
    record_usage_and_emit(&app, &item.id);
    Ok(())
}

#[tauri::command]
pub fn open_item_location(path: String) -> Result<(), String> {
    reveal_in_explorer(&pathutil::resolve(&path))
}

#[tauri::command]
pub fn copy_path(path: String) -> Result<(), String> {
    let resolved = if webicon::is_web_url(&path) { path } else { pathutil::resolve(&path) };
    copy_text_to_clipboard(&resolved)
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PathInfo {
    pub resolved: String,
    pub exists: bool,
    pub portable: String,
    pub relative: bool,
}

#[tauri::command]
pub fn path_info(path: String) -> PathInfo {
    let base = pathutil::exe_dir();
    let resolved = pathutil::resolve_for_launch(&path, &base);
    let portable = pathutil::to_portable_with_base(&path, &base);
    let is_web = webicon::is_web_url(&path);
    let exists = is_web || Path::new(&resolved).exists();
    PathInfo {
        relative: pathutil::is_relative_input(&path),
        portable,
        resolved,
        exists,
    }
}

#[tauri::command]
pub fn add_paths(paths: Vec<String>, category_id: Option<String>) -> Result<Vec<LaunchItem>, String> {
    let base = pathutil::exe_dir();
    let cat_id = category_id.unwrap_or_default();
    // 已有同分组项目的解析路径集合，防止「绝对路径添加」与「相对路径已存」重复入库
    let cfg = Config::load();
    let mut existing: Vec<String> = cfg.items.iter()
        .filter(|i| i.group_id == cat_id)
        .map(|i| pathutil::resolve_for_launch(&i.path, &base).to_lowercase())
        .collect();
    let mut out = Vec::new();
    for raw in paths {
        let p = pathutil::clean_input(&raw);
        if p.is_empty() {
            continue;
        }
        let abs_resolved = pathutil::resolve_for_launch(&p, &base);
        let resolved_key = abs_resolved.to_lowercase();
        if existing.contains(&resolved_key) {
            continue;
        }
        let is_url = webicon::is_web_url(&p);
        let abs_path = Path::new(&abs_resolved);
        let ext = abs_path.extension().and_then(|s| s.to_str()).unwrap_or("").to_lowercase();
        let name = if is_url {
            p.trim_start_matches("https://")
                .trim_start_matches("http://")
                .split('/')
                .next()
                .unwrap_or(&p)
                .to_string()
        } else {
            abs_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(&p)
                .to_string()
        };
        let kind = if is_url {
            "url"
        } else if ext == "lnk" || ext == "url" {
            "shortcut"
        } else if abs_path.is_dir() {
            "folder"
        } else {
            "app"
        };
        // 原位置引用（不再私自复制 .lnk/.url）；在 EXE 目录内自动转相对路径便于便携
        let stored = pathutil::to_portable_with_base(&abs_resolved, &base);
        existing.push(resolved_key);
        out.push(LaunchItem {
            id: new_id("i"),
            group_id: cat_id.clone(),
            kind: kind.into(),
            name,
            path: stored,
            ..LaunchItem::default()
        });
    }
    Ok(out)
}

#[tauri::command]
pub async fn get_icon(path: String) -> Result<Option<String>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let resolved = if webicon::is_web_url(&path) {
            path.clone()
        } else {
            pathutil::resolve_for_launch_here(&path)
        };
        icons::get_icon_data_url(&resolved)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 拉取网站图标与网页真实标题（后台线程执行，不阻塞 UI）
#[tauri::command]
pub async fn fetch_web_meta(url: String) -> webicon::WebInfo {
    tauri::async_runtime::spawn_blocking(move || webicon::fetch_web_info(&url, true))
        .await
        .unwrap_or(webicon::WebInfo { icon: None, title: None })
}

#[tauri::command]
pub fn read_clipboard_text() -> Result<String, String> {
    unsafe {
        if OpenClipboard(0 as HWND) == 0 {
            return Err("无法打开剪贴板".into());
        }
        let hmem = GetClipboardData(CF_UNICODETEXT as u32);
        if hmem.is_null() {
            CloseClipboard();
            return Ok(String::new());
        }
        let ptr = windows_sys::Win32::System::Memory::GlobalLock(hmem) as *const u16;
        if ptr.is_null() {
            CloseClipboard();
            return Ok(String::new());
        }
        let mut len = 0usize;
        while len < 65536 && *ptr.add(len) != 0 {
            len += 1;
        }
        let out = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
        windows_sys::Win32::System::Memory::GlobalUnlock(hmem);
        CloseClipboard();
        Ok(out)
    }
}

#[tauri::command]
pub fn clear_icon_cache() -> Result<(), String> {
    icons::clear_cache()
}

#[tauri::command]
pub fn everything_ready() -> bool {
    everything::is_ready()
}

#[tauri::command]
pub async fn search_everything(query: String, limit: Option<usize>) -> Result<Vec<EverythingResult>, String> {
    tauri::async_runtime::spawn_blocking(move || everything::search(&query, limit.unwrap_or(200)))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub fn set_autostart(enabled: bool) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let exe_str = exe.to_string_lossy().replace('"', "");
    let cmd = format!("\"{}\"", exe_str);
    let key = to_wide(r"Software\Microsoft\Windows\CurrentVersion\Run");
    let name = to_wide("ShunQiLauncher");
    unsafe {
        let mut hkey: HKEY = std::ptr::null_mut();
        let rc = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        );
        if rc != 0 {
            return Err(format!("打开启动项注册表失败: {}", rc));
        }
        let result = if enabled {
            let val = to_wide(&cmd);
            RegSetValueExW(
                hkey,
                name.as_ptr(),
                0,
                REG_SZ,
                val.as_ptr() as *const u8,
                (val.len() * 2) as u32,
            )
        } else {
            RegDeleteValueW(hkey, name.as_ptr())
        };
        RegCloseKey(hkey);
        // 关闭自启时若注册表项本就不存在，ERROR_FILE_NOT_FOUND(2) 属正常情况
        if result != 0 && (enabled || result != 2) {
            return Err(format!("设置开机自启失败: {}", result));
        }
    }
    Ok(())
}

#[tauri::command]
pub fn register_hotkey(previous: Option<String>, hotkey: String, app: AppHandle) -> Result<bool, String> {
    let _ = previous;
    crate::tools::set_tool_hotkey("main".into(), hotkey, app)
}

#[tauri::command]
pub fn set_always_on_top(on: bool, app: AppHandle) -> Result<(), String> {
    if let Some(win) = app.get_webview_window("main") {
        win.set_always_on_top(on).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
pub fn hide_window(app: AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.hide();
    }
}

#[tauri::command]
pub fn quit_app(app: AppHandle) {
    app.exit(0);
}

/// 无边框窗口：按住标题栏拖动窗口
#[tauri::command]
pub fn start_dragging(app: AppHandle) -> Result<(), String> {
    if let Some(win) = app.get_webview_window("main") {
        win.start_dragging().map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// 双击标题栏：最大化 / 还原
#[tauri::command]
pub fn toggle_maximize(app: AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        if win.is_maximized().unwrap_or(false) {
            let _ = win.unmaximize();
        } else {
            let _ = win.maximize();
        }
    }
}

/// 原生文件 / 文件夹选择（WebView2 里 input[type=file] 拿不到完整路径）
#[tauri::command]
pub async fn pick_paths(mode: String, app: AppHandle) -> Result<Vec<String>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let dialog = app.dialog().file();
        let files: Vec<tauri_plugin_dialog::FilePath> = if mode == "folder" {
            dialog.blocking_pick_folder().into_iter().collect()
        } else {
            dialog.blocking_pick_files().unwrap_or_default()
        };
        files
            .into_iter()
            .filter_map(|p| p.into_path().ok())
            .map(|p| p.to_string_lossy().to_string())
            .collect::<Vec<String>>()
    })
    .await
    .map_err(|e| e.to_string())
}

/// 原生选择 JSON 配置文件
#[tauri::command]
pub async fn pick_json_path(app: AppHandle) -> Result<Option<String>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        app.dialog()
            .file()
            .add_filter("JSON", &["json"])
            .blocking_pick_file()
            .and_then(|p| p.into_path().ok())
            .map(|p| p.to_string_lossy().to_string())
    })
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn read_text_file(path: String) -> Result<String, String> {
    let meta = fs::metadata(&path).map_err(|e| e.to_string())?;
    if meta.len() > 8 * 1024 * 1024 {
        return Err("文件过大（超过 8 MB）".into());
    }
    fs::read_to_string(&path).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn pick_save_path(default_name: String, app: AppHandle) -> Result<Option<String>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        app.dialog()
            .file()
            .add_filter("JSON", &["json"])
            .set_file_name(default_name)
            .blocking_save_file()
            .and_then(|p| p.into_path().ok())
            .map(|p| p.to_string_lossy().to_string())
    })
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn export_config(path: String, cfg: Config) -> Result<String, String> {
    let text = serde_json::to_string_pretty(&cfg).map_err(|e| e.to_string())?;
    fs::write(&path, text).map_err(|e| e.to_string())?;
    Ok(path)
}
