//! 显式 `--self-test` 命令行参数触发的端到端自检（不影响普通启动）。
//! 在真实桌面与真实 WebView2 环境下验证：底部快捷菜单首开剪贴板与截图、覆盖层复用/隐藏、录屏全流程、停止出 GIF 与预览窗。
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager};
use tauri_plugin_global_shortcut::GlobalShortcutExt;
use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowThreadProcessId, IsWindowVisible, SendMessageTimeoutW, WM_NULL, SMTO_ABORTIFHUNG};

fn slog(msg: &str) {
    let path = std::env::temp_dir().join("shunqi_selftest.log");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{}", msg);
        let _ = f.flush();
    }
}

fn visible_shot_hwnds() -> Vec<usize> {
    crate::capture::shot_hwnds()
        .into_iter()
        .filter(|v| unsafe { IsWindowVisible(*v as windows_sys::Win32::Foundation::HWND) != 0 })
        .collect()
}

fn hung_visible_windows() -> usize {
    unsafe extern "system" fn cb(hwnd: windows_sys::Win32::Foundation::HWND, data: isize) -> i32 {
        let cnt = &mut *(data as *mut usize);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == std::process::id() && IsWindowVisible(hwnd) != 0 {
            let mut res = 0usize;
            if SendMessageTimeoutW(hwnd, WM_NULL, 0, 0, SMTO_ABORTIFHUNG, 30, &mut res) == 0 {
                *cnt += 1;
            }
        }
        1
    }
    let mut cnt = 0usize;
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::EnumWindows(Some(cb), &mut cnt as *mut _ as isize);
    }
    cnt
}

pub fn start(app: &AppHandle) {
    let a = app.clone();
    std::thread::spawn(move || {
        let log = std::env::temp_dir().join("shunqi_selftest.log");
        let _ = std::fs::write(&log, format!("SELFTEST start pid={} t={}\n", std::process::id(), crate::watchdog::epoch_ms()));
        std::thread::sleep(Duration::from_millis(2500));

        // 1) 检查热键注册情况
        for hk in ["Ctrl+Alt+X", "Ctrl+Alt+R", "Ctrl+Alt+S"] {
            let ok = a.global_shortcut().is_registered(hk);
            slog(&format!("HOTKEY registered {} = {}", hk, ok));
        }

        // 主线程心跳延迟监控
        let max_ping = Arc::new(AtomicU64::new(0));
        let stop_ping = Arc::new(AtomicBool::new(false));
        {
            let app = a.clone();
            let mx = max_ping.clone();
            let st = stop_ping.clone();
            std::thread::spawn(move || {
                while !st.load(Ordering::Relaxed) {
                    let (tx, rx) = std::sync::mpsc::channel();
                    let t0 = Instant::now();
                    let app2 = app.clone();
                    let _ = app.run_on_main_thread(move || {
                        let _ = app2; // 保持在主线程上下文
                        let _ = tx.send(Instant::now());
                    });
                    if let Ok(t_exec) = rx.recv_timeout(Duration::from_millis(1500)) {
                        let ms = t_exec.saturating_duration_since(t0).as_millis() as u64;
                        mx.fetch_max(ms, Ordering::Relaxed);
                    } else {
                        mx.fetch_max(99999, Ordering::Relaxed);
                    }
                    std::thread::sleep(Duration::from_millis(80));
                }
            });
        }

        // 0) 复刻用户原故障链路：左键快捷菜单（popup）首开底部「剪贴板」→ 紧接着点底部「截图」
        //    必须在真实 popup 页面内发起 WebView2 IPC invoke('run_tool_action')，且 clip 为首次创建。
        let mut clip_ok = false;
        let mut clip_in_work = false;
        let mut clip_rendered = false;
        let mut shot_via_ipc_ok = false;
        let mut shot_via_ipc_closed = false;
        let mons = crate::screen::all_monitors();
        if let Some(m0) = mons.first() {
            let (cx, cy) = (m0.x + m0.w as i32 - 160, m0.y + m0.h as i32 - 90);
            unsafe { windows_sys::Win32::UI::WindowsAndMessaging::SetCursorPos(cx, cy); }
            let work = crate::screen::work_area_at(cx, cy);
            let app0 = a.clone();
            let (tx0, rx0) = std::sync::mpsc::channel();
            let _ = a.run_on_main_thread(move || {
                crate::ball::position_popup(&app0, cx, cy, 56);
                if let Some(p) = app0.get_webview_window("popup") {
                    use tauri::Emitter;
                    let _ = p.show();
                    let _ = p.set_focus();
                    let _ = p.emit("popup-open", ());
                    let _ = tx0.send(p);
                }
            });
            if let Ok(p) = rx0.recv_timeout(Duration::from_secs(3)) {
                std::thread::sleep(Duration::from_millis(600));
                let ev = p.eval("window.__TAURI__.core.invoke('run_tool_action', {action: 'clip'});");
                slog(&format!("STEP0 popup IPC clip invoke eval ok={}", ev.is_ok()));
                for _ in 0..50 {
                    std::thread::sleep(Duration::from_millis(100));
                    if let Some(c) = a.get_webview_window("clip") {
                        if c.is_visible().unwrap_or(false) {
                            clip_ok = true;
                            break;
                        }
                    }
                }
                if clip_ok {
                    std::thread::sleep(Duration::from_millis(900));
                    if let Some(c) = a.get_webview_window("clip") {
                        use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowRect;
                        if let Ok(h) = c.hwnd() {
                            let mut r: windows_sys::Win32::Foundation::RECT = unsafe { std::mem::zeroed() };
                            unsafe { GetWindowRect(h.0 as windows_sys::Win32::Foundation::HWND, &mut r); }
                            clip_in_work = (r.right - r.left) > 100 && (r.bottom - r.top) > 100
                                && r.left >= work.left && r.top >= work.top
                                && r.right <= work.right && r.bottom <= work.bottom;
                            slog(&format!("STEP0 clip rect=({},{})-({},{}) work=({},{})-({},{}) in_work={}",
                                r.left, r.top, r.right, r.bottom, work.left, work.top, work.right, work.bottom, clip_in_work));
                        }
                        // 1) WebView2 渲染子窗口真实存在（排除纯白无控制器窗口）
                        unsafe extern "system" fn count_wv_child(h: windows_sys::Win32::Foundation::HWND, data: isize) -> i32 {
                            let cnt = &mut *(data as *mut usize);
                            let mut cls = [0u16; 64];
                            unsafe {
                                let n = windows_sys::Win32::UI::WindowsAndMessaging::GetClassNameW(h, cls.as_mut_ptr(), 64);
                                let name = String::from_utf16_lossy(&cls[..n.max(0) as usize]);
                                if name.starts_with("Chrome_WidgetWin") { *cnt += 1; }
                            }
                            1
                        }
                        let mut wv_kids = 0usize;
                        if let Ok(h) = c.hwnd() {
                            unsafe {
                                windows_sys::Win32::UI::WindowsAndMessaging::EnumChildWindows(
                                    h.0 as windows_sys::Win32::Foundation::HWND,
                                    Some(count_wv_child),
                                    &mut wv_kids as *mut _ as isize,
                                );
                            }
                        }
                        // 2) 在剪贴板页面里真实执行 JS 调 IPC（点亮 main 窗口），证明页面与 __TAURI__ 桥正常
                        if let Some(mw) = a.get_webview_window("main") {
                            let (txm, rxm) = std::sync::mpsc::channel();
                            let mw2 = mw.clone();
                            let _ = a.run_on_main_thread(move || { let _ = mw2.hide(); let _ = txm.send(()); });
                            let _ = rxm.recv_timeout(Duration::from_secs(2));
                        }
                        let _ = c.eval("window.__TAURI__.core.invoke('run_tool_action', {action: 'main'});");
                        let mut main_lit = false;
                        for _ in 0..30 {
                            std::thread::sleep(Duration::from_millis(100));
                            if a.get_webview_window("main").map(|m| m.is_visible().unwrap_or(false)).unwrap_or(false) {
                                main_lit = true;
                                break;
                            }
                        }
                        if let Some(mw) = a.get_webview_window("main") {
                            let (txm, rxm) = std::sync::mpsc::channel();
                            let _ = a.run_on_main_thread(move || { let _ = mw.hide(); let _ = txm.send(()); });
                            let _ = rxm.recv_timeout(Duration::from_secs(2));
                        }
                        clip_rendered = wv_kids > 0 && main_lit;
                        slog(&format!("STEP0 clip webview_child_count={} js_ipc_main_lit={} rendered={}", wv_kids, main_lit, clip_rendered));
                    }
                }
            }
            slog(&format!("STEP0 clip first-open via bottom IPC: ok={} in_work={} rendered={}", clip_ok, clip_in_work, clip_rendered));

            // 接着在 popup 底部点「截图」：先重新弹出快捷菜单模拟用户再次左键
            let app1 = a.clone();
            let (tx1, rx1) = std::sync::mpsc::channel();
            unsafe { windows_sys::Win32::UI::WindowsAndMessaging::SetCursorPos(cx, cy); }
            let _ = a.run_on_main_thread(move || {
                crate::ball::position_popup(&app1, cx, cy, 56);
                if let Some(p) = app1.get_webview_window("popup") {
                    use tauri::Emitter;
                    let _ = p.show();
                    let _ = p.set_focus();
                    let _ = p.emit("popup-open", ());
                    let _ = tx1.send(p);
                }
            });
            if let Ok(p) = rx1.recv_timeout(Duration::from_secs(3)) {
                std::thread::sleep(Duration::from_millis(500));
                let _ = p.eval("window.__TAURI__.core.invoke('run_tool_action', {action: 'shot'});");
                for _ in 0..50 {
                    std::thread::sleep(Duration::from_millis(100));
                    if !visible_shot_hwnds().is_empty() {
                        shot_via_ipc_ok = true;
                        break;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(600));
            slog(&format!("STEP0 after bottom IPC shot: visible={} overlay_open={}", visible_shot_hwnds().len(), crate::capture::is_overlay_open(&a)));
            if let Some(sw) = a.get_webview_window("shot-0") {
                let _ = sw.eval("window.__TAURI__.core.invoke('cancel_shot');");
            } else {
                crate::capture::close_all_overlays(&a);
            }
            for _ in 0..30 {
                std::thread::sleep(Duration::from_millis(100));
                if visible_shot_hwnds().is_empty() && !crate::capture::is_overlay_open(&a) {
                    shot_via_ipc_closed = true;
                    break;
                }
            }
            if let Some(c) = a.get_webview_window("clip") {
                let (txh, rxh) = std::sync::mpsc::channel();
                let _ = a.run_on_main_thread(move || { let _ = c.hide(); let _ = txh.send(()); });
                let _ = rxh.recv_timeout(Duration::from_secs(2));
            }
            std::thread::sleep(Duration::from_millis(400));
            slog(&format!("STEP0 shot opened via IPC={} closed cleanly via IPC={}", shot_via_ipc_ok, shot_via_ipc_closed));
        }

        // 2) 第一次打开截图覆盖层（录屏模式）
        {
            let app = a.clone();
            let _ = a.run_on_main_thread(move || crate::capture::start_screenshot(&app, "record"));
        }
        std::thread::sleep(Duration::from_millis(2200));
        let vis1 = visible_shot_hwnds();
        slog(&format!("STEP1 open1 visible_shot_count={} hwnds={:?}", vis1.len(), vis1));

        // 3) 走与 Esc 相同的 cancel_shot 路径（非阻塞 close_all_overlays）
        crate::capture::close_all_overlays(&a);
        std::thread::sleep(Duration::from_millis(600));
        let vis_after1 = visible_shot_hwnds();
        slog(&format!("STEP2 after close visible_shot_count={} is_overlay_open={}", vis_after1.len(), crate::capture::is_overlay_open(&a)));

        // 4) 第二次打开：验证复用相同 HWND
        {
            let app = a.clone();
            let _ = a.run_on_main_thread(move || crate::capture::start_screenshot(&app, "record"));
        }
        std::thread::sleep(Duration::from_millis(1800));
        let vis2 = visible_shot_hwnds();
        slog(&format!("STEP3 open2 visible_shot_count={} same_hwnds_as_open1={}", vis2.len(), !vis1.is_empty() && vis1 == vis2));

        // 5) 直接调用真实 finish_shot("record") 命令函数（与前端按钮点击完全同链路）
        let app_f = a.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let r = tauri::async_runtime::block_on(crate::capture::finish_shot("record".into(), String::new(), 150, 150, 900, 560, Some(10), app_f));
            let _ = tx.send(r);
        });
        match rx.recv_timeout(Duration::from_secs(6)) {
            Ok(r) => slog(&format!("STEP4 finish_shot returned: {:?}", r)),
            Err(_) => slog("STEP4 finish_shot TIMEOUT >6s"),
        }
        std::thread::sleep(Duration::from_millis(700));
        let mut recbar_vis = false;
        for _ in 0..30 {
            let rv = a.get_webview_window("recbar").map(|w| w.is_visible().unwrap_or(false)).unwrap_or(false);
            if rv { recbar_vis = true; break; }
            std::thread::sleep(Duration::from_millis(100));
        }
        let recording_mid = crate::rec::is_recording();
        let vis_during = visible_shot_hwnds().len();
        slog(&format!("STEP5 mid-record is_recording={} shot_overlays_visible={} recbar_visible={}", recording_mid, vis_during, recbar_vis));

        // 录制 3 秒后通过 request_stop 停止（Esc / 按钮 / 热键都走这一入口）
        std::thread::sleep(Duration::from_millis(2300));
        crate::rec::request_stop();
        let mut stop_ok = false;
        for _ in 0..50 {
            std::thread::sleep(Duration::from_millis(100));
            if !crate::rec::is_recording() {
                stop_ok = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(900));
        let prev = crate::rec::get_recording_preview();
        let prev_ok = prev.get("ok").and_then(|b| b.as_bool()).unwrap_or(false);
        let prev_bytes = prev.get("bytes").and_then(|n| n.as_u64()).unwrap_or(0);
        let recbar_after = a.get_webview_window("recbar").map(|w| w.is_visible().unwrap_or(false)).unwrap_or(true);
        let recview_vis = a.get_webview_window("recview").map(|w| w.is_visible().unwrap_or(false)).unwrap_or(false);
        let shot_vis_end = visible_shot_hwnds().len();
        let hung = hung_visible_windows();
        slog(&format!("STEP6 stop_ok={} gif_ok={} gif_bytes={} recbar_visible_after={} recview_visible={} shot_vis_end={} hung_system_windows={} max_main_ping_ms={}",
            stop_ok, prev_ok, prev_bytes, recbar_after, recview_vis, shot_vis_end, hung, max_ping.load(Ordering::Relaxed)));

        stop_ping.store(true, Ordering::Relaxed);
        let pass = clip_ok
            && clip_in_work
            && clip_rendered
            && shot_via_ipc_ok
            && shot_via_ipc_closed
            && vis1.len() > 0
            && vis_after1.is_empty()
            && !vis1.is_empty() && vis1 == vis2
            && recording_mid
            && vis_during == 0
            && recbar_vis
            && stop_ok
            && prev_ok
            && prev_bytes > 200
            && !recbar_after
            && recview_vis
            && shot_vis_end == 0
            && hung == 0
            && max_ping.load(Ordering::Relaxed) < 1500;
        slog(if pass { "SELFTEST PASS" } else { "SELFTEST FAIL" });
        std::process::exit(if pass { 0 } else { 1 });
    });
}
