//! 独立看门狗线程：不依赖 Tauri 主线程消息泵、也不依赖 WebView2 IPC。
//! 1) 录屏期间每 20ms 轮询一次 ESC（同时识别长按 0x8000 与短按 0x0001），即便抓屏/编码卡顿也能立即发出停止信号并隐藏控制条；
//! 2) 监控截图覆盖层：若已请求关闭但窗口仍可见，或主线程超过 1.8s 未响应，直接用 Win32 ShowWindowAsync(SW_HIDE) 非阻塞隐藏所有覆盖层 HWND，
//!    保证瞬启永远不会在全屏置顶覆盖层残留时把用户电脑鼠标「锁死」。
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::AppHandle;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE};
use windows_sys::Win32::UI::WindowsAndMessaging::{IsWindowVisible, ShowWindowAsync, SW_HIDE};

static STARTED: AtomicBool = AtomicBool::new(false);
static MAIN_TID: std::sync::OnceLock<std::thread::ThreadId> = std::sync::OnceLock::new();

pub(crate) fn is_main_thread() -> bool {
    MAIN_TID.get().map(|t| *t == std::thread::current().id()).unwrap_or(false)
}

pub(crate) fn epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn start(app: AppHandle) {
    let _ = MAIN_TID.set(std::thread::current().id());
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        let last_ack = Arc::new(AtomicU64::new(epoch_ms()));
        let mut last_ping = Instant::now() - Duration::from_millis(1000);
        let mut esc_latched = false;
        let mut main_hung_since: Option<Instant> = None;

        loop {
            std::thread::sleep(Duration::from_millis(20));
            let now = epoch_ms();

            // 主线程心跳探测（每 200ms 投递一次轻量任务）
            if last_ping.elapsed() >= Duration::from_millis(200) {
                last_ping = Instant::now();
                let ack = last_ack.clone();
                let _ = app.run_on_main_thread(move || {
                    ack.store(epoch_ms(), Ordering::SeqCst);
                });
            }
            let main_idle_ms = now.saturating_sub(last_ack.load(Ordering::Relaxed));
            if main_idle_ms > 1500 {
                if main_hung_since.is_none() {
                    main_hung_since = Some(Instant::now());
                }
            } else {
                main_hung_since = None;
            }
            let main_unresponsive = main_idle_ms > 1800
                && main_hung_since.map(|t| t.elapsed() >= Duration::from_millis(300)).unwrap_or(false);

            // ESC 独立轮询：只在录屏期间接管 ESC 停止，避免干扰截图里的文字输入 Esc 等交互
            let esc = unsafe { GetAsyncKeyState(VK_ESCAPE as i32) } as u16;
            if esc == 0 {
                esc_latched = false;
            }
            if !esc_latched && esc != 0 && crate::rec::is_recording() {
                if now.saturating_sub(crate::rec::rec_start_epoch_ms()) >= 400 {
                    esc_latched = true;
                    crate::rec::request_stop();
                    crate::rec::hide_recbar_now();
                }
            }

            // 覆盖层安全兜底（纯 Win32，不经主线程消息泵）
            let open_flag = crate::capture::is_overlay_open_flag();
            if !open_flag || main_unresponsive {
                let close_ms = now.saturating_sub(crate::capture::overlay_close_requested_ms());
                let need_force_hide = (!open_flag && close_ms >= 250) || main_unresponsive;
                if need_force_hide {
                    let mut hid_any = false;
                    for hwnd_val in crate::capture::shot_hwnds() {
                        unsafe {
                            let hwnd = hwnd_val as windows_sys::Win32::Foundation::HWND;
                            if !hwnd.is_null() && IsWindowVisible(hwnd) != 0 {
                                // ShowWindowAsync：跨线程异步投递，绝不阻塞等待无响应的目标线程
                                let _ = ShowWindowAsync(hwnd, SW_HIDE);
                                hid_any = true;
                            }
                        }
                    }
                    if hid_any || main_unresponsive {
                        crate::capture::force_mark_overlays_closed();
                    }
                }
            }
        }
    });
}
