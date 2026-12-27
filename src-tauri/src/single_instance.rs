//! 单实例守卫：同一 Windows 会话只允许运行一个瞬启进程，避免多实例叠全屏截图层、抢热键与共用 WebView2 目录互相卡死。
use std::sync::atomic::{AtomicIsize, Ordering};
use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetWindowThreadProcessId, SetForegroundWindow, ShowWindow, SW_RESTORE,
};

const ERROR_ALREADY_EXISTS: u32 = 183;
static MUTEX_HANDLE: AtomicIsize = AtomicIsize::new(0);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 在创建任何窗口或 WebView2 之前调用。返回 true 表示获得唯一运行权；false 表示已有实例在跑，当前进程应立即退出。
pub fn acquire_or_focus_existing() -> bool {
    unsafe {
        let name = wide("Local\\ShunQiLauncher_SingleInstanceMutex_9E7C2A");
        let h = CreateMutexW(std::ptr::null(), 1, name.as_ptr());
        if h.is_null() {
            // 极端情况下创建失败：不阻断主程序启动
            return true;
        }
        let err = GetLastError();
        MUTEX_HANDLE.store(h as isize, Ordering::SeqCst);
        if err == ERROR_ALREADY_EXISTS {
            focus_existing_main();
            return false;
        }
        true
    }
}

fn focus_existing_main() {
    unsafe {
        let title = wide("瞬启");
        let hwnd = FindWindowW(std::ptr::null(), title.as_ptr());
        if !hwnd.is_null() {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid != std::process::id() {
                ShowWindow(hwnd, SW_RESTORE);
                let _ = SetForegroundWindow(hwnd);
            }
        }
    }
}
