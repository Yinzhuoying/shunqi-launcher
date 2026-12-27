//! 屏幕抓图、窗口识别与图像编码工具（纯 Win32 GDI + png + gif，零重型依赖）
use base64::Engine;
use serde::Serialize;
use std::io::Cursor;
use windows_sys::Win32::Foundation::{HGLOBAL, HWND, POINT, RECT};
use windows_sys::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows_sys::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, EnumDisplayMonitors,
    GetDC, GetMonitorInfoW, MonitorFromPoint, ReleaseDC, SelectObject, StretchDIBits,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT, DIB_RGB_COLORS, HBITMAP, HDC, MONITORINFO,
    MONITOR_DEFAULTTOPRIMARY, SRCCOPY,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::System::Ole::CF_DIB;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DrawIconEx, GetAncestor, GetCursorInfo, GetIconInfo, GetWindow, GetWindowLongW,
    GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindowVisible, SendMessageTimeoutW,
    WindowFromPoint, CURSORINFO, CURSOR_SHOWING, DI_NORMAL, GA_ROOT, GW_OWNER, GWL_STYLE, ICONINFO,
    SMTO_ABORTIFHUNG, SMTO_BLOCK, WM_GETTEXT, WS_VISIBLE,
};

pub fn to_wide(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct MonRect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct WinRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub title: String,
}

unsafe extern "system" fn mon_enum_cb(
    hmon: *mut core::ffi::c_void,
    _hdc: HDC,
    _r: *mut RECT,
    data: isize,
) -> i32 {
    let list = &mut *(data as *mut Vec<MonRect>);
    let mut mi: MONITORINFO = std::mem::zeroed();
    mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    if GetMonitorInfoW(hmon, &mut mi) != 0 {
        let r = mi.rcMonitor;
        let w = (r.right - r.left).max(0) as u32;
        let h = (r.bottom - r.top).max(0) as u32;
        if w > 0 && h > 0 {
            list.push(MonRect { x: r.left, y: r.top, w, h });
        }
    }
    1
}

pub fn all_monitors() -> Vec<MonRect> {
    let mut list: Vec<MonRect> = Vec::new();
    unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(mon_enum_cb),
            &mut list as *mut Vec<MonRect> as isize,
        );
    }
    if list.is_empty() {
        unsafe {
            let pt = POINT { x: 0, y: 0 };
            let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTOPRIMARY);
            let mut mi: MONITORINFO = std::mem::zeroed();
            mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(hmon, &mut mi) != 0 {
                let r = mi.rcMonitor;
                list.push(MonRect { x: r.left, y: r.top, w: (r.right - r.left).max(1) as u32, h: (r.bottom - r.top).max(1) as u32 });
            } else {
                list.push(MonRect { x: 0, y: 0, w: 1920, h: 1080 });
            }
        }
    }
    list
}

pub fn work_area_at(x: i32, y: i32) -> RECT {
    unsafe {
        let pt = POINT { x, y };
        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTOPRIMARY);
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(hmon, &mut mi) != 0 {
            mi.rcWork
        } else {
            RECT { left: 0, top: 0, right: 1920, bottom: 1040 }
        }
    }
}

struct MemBitmap {
    hdc: HDC,
    bmp: HBITMAP,
    old: *mut core::ffi::c_void,
    bits: *mut core::ffi::c_void,
}

impl MemBitmap {
    fn new(w: i32, h: i32) -> Option<Self> {
        unsafe {
            let hdc_screen = GetDC(std::ptr::null_mut());
            if hdc_screen.is_null() {
                return None;
            }
            let hdc = CreateCompatibleDC(hdc_screen);
            if hdc.is_null() {
                ReleaseDC(std::ptr::null_mut(), hdc_screen);
                return None;
            }
            let mut bmi: BITMAPINFO = std::mem::zeroed();
            bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            bmi.bmiHeader.biWidth = w;
            bmi.bmiHeader.biHeight = -h; // 自顶向下
            bmi.bmiHeader.biPlanes = 1;
            bmi.bmiHeader.biBitCount = 32;
            bmi.bmiHeader.biCompression = BI_RGB;
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let bmp = CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
            ReleaseDC(std::ptr::null_mut(), hdc_screen);
            if bmp.is_null() || bits.is_null() {
                DeleteDC(hdc);
                return None;
            }
            let old = SelectObject(hdc, bmp as *mut core::ffi::c_void);
            Some(Self { hdc, bmp, old, bits })
        }
    }
}

impl Drop for MemBitmap {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.hdc, self.old);
            DeleteObject(self.bmp as *mut core::ffi::c_void);
            DeleteDC(self.hdc);
        }
    }
}

/// 抓取屏幕指定物理像素区域为 RGBA 像素缓冲（可选叠加鼠标光标）
pub fn capture_rgba(x: i32, y: i32, w: u32, h: u32, with_cursor: bool) -> Option<(u32, u32, Vec<u8>)> {
    capture_rgba_ex(x, y, w, h, with_cursor, true)
}

/// capture_blt=false 时仅走 SRCCOPY：不触发 DWM 硬件/分层平面强制合成，连续录屏对桌面输入与合成器更友好
pub fn capture_rgba_ex(x: i32, y: i32, w: u32, h: u32, with_cursor: bool, capture_blt: bool) -> Option<(u32, u32, Vec<u8>)> {
    if w == 0 || h == 0 || w > 16384 || h > 32768 {
        return None;
    }
    let mb = MemBitmap::new(w as i32, h as i32)?;
    unsafe {
        let screen = GetDC(std::ptr::null_mut());
        if screen.is_null() {
            return None;
        }
        let flags = SRCCOPY | if capture_blt { CAPTUREBLT } else { 0 };
        let ok = BitBlt(mb.hdc, 0, 0, w as i32, h as i32, screen, x, y, flags);
        if ok == 0 {
            // 某些显卡驱动不支持 CAPTUREBLT，退化为普通 SRCCOPY
            BitBlt(mb.hdc, 0, 0, w as i32, h as i32, screen, x, y, SRCCOPY);
        }
        if with_cursor {
            let mut ci: CURSORINFO = std::mem::zeroed();
            ci.cbSize = std::mem::size_of::<CURSORINFO>() as u32;
            if GetCursorInfo(&mut ci) != 0 && ci.flags == CURSOR_SHOWING && !ci.hCursor.is_null() {
                let mut ii: ICONINFO = std::mem::zeroed();
                if GetIconInfo(ci.hCursor, &mut ii) != 0 {
                    let cx = ci.ptScreenPos.x - x - ii.xHotspot as i32;
                    let cy = ci.ptScreenPos.y - y - ii.yHotspot as i32;
                    DrawIconEx(mb.hdc, cx, cy, ci.hCursor, 0, 0, 0, std::ptr::null_mut(), DI_NORMAL);
                    if !ii.hbmMask.is_null() {
                        DeleteObject(ii.hbmMask as *mut core::ffi::c_void);
                    }
                    if !ii.hbmColor.is_null() {
                        DeleteObject(ii.hbmColor as *mut core::ffi::c_void);
                    }
                }
            }
        }
        ReleaseDC(std::ptr::null_mut(), screen);
        let n = (w as usize) * (h as usize);
        let raw = std::slice::from_raw_parts(mb.bits as *const u8, n * 4);
        let mut rgba = vec![0u8; n * 4];
        for i in 0..n {
            rgba[i * 4] = raw[i * 4 + 2];
            rgba[i * 4 + 1] = raw[i * 4 + 1];
            rgba[i * 4 + 2] = raw[i * 4];
            rgba[i * 4 + 3] = 255;
        }
        Some((w, h, rgba))
    }
}

pub fn png_bytes(w: u32, h: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    crate::icons::encode_png(w, h, rgba)
}

pub fn data_url_bytes(data_url: &str) -> Result<Vec<u8>, String> {
    let s = data_url.split_once(',').map(|(_, b)| b).unwrap_or(data_url);
    base64::engine::general_purpose::STANDARD.decode(s.trim()).map_err(|e| format!("图像数据解码失败: {}", e))
}

pub fn decode_png_rgba(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut dec = png::Decoder::new(Cursor::new(bytes));
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = dec.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    let raw = &buf[..info.buffer_size()];
    let (w, h) = (info.width, info.height);
    match info.color_type {
        png::ColorType::Rgba => Some((w, h, raw.to_vec())),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity((w * h * 4) as usize);
            for px in raw.chunks_exact(3) {
                out.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
            Some((w, h, out))
        }
        _ => None,
    }
}

/// 面积平均盒式缩放至固定目标宽高
pub fn resize_box(src: &[u8], w: u32, h: u32, tw: u32, th: u32) -> Vec<u8> {
    if w == 0 || h == 0 || tw == 0 || th == 0 {
        return Vec::new();
    }
    if w == tw && h == th {
        return src.to_vec();
    }
    let mut out = vec![0u8; (tw * th * 4) as usize];
    for ty in 0..th {
        let y0 = (ty as u64 * h as u64 / th as u64) as u32;
        let y1 = (((ty as u64 + 1) * h as u64 + th as u64 - 1) / th as u64) as u32;
        let y1 = y1.clamp(y0 + 1, h);
        for tx in 0..tw {
            let x0 = (tx as u64 * w as u64 / tw as u64) as u32;
            let x1 = (((tx as u64 + 1) * w as u64 + tw as u64 - 1) / tw as u64) as u32;
            let x1 = x1.clamp(x0 + 1, w);
            let (mut r, mut g, mut b, mut cnt) = (0u64, 0u64, 0u64, 0u64);
            for yy in y0..y1 {
                for xx in x0..x1 {
                    let i = ((yy * w + xx) * 4) as usize;
                    r += src[i] as u64;
                    g += src[i + 1] as u64;
                    b += src[i + 2] as u64;
                    cnt += 1;
                }
            }
            let o = ((ty * tw + tx) * 4) as usize;
            out[o] = (r / cnt.max(1)) as u8;
            out[o + 1] = (g / cnt.max(1)) as u8;
            out[o + 2] = (b / cnt.max(1)) as u8;
            out[o + 3] = 255;
        }
    }
    out
}

/// 面积平均盒式降采样，使宽不超过 max_w（高度保持比例）
#[cfg(test)]
pub fn downscale_rgba(src: &[u8], w: u32, h: u32, max_w: u32) -> (u32, u32, Vec<u8>) {
    if w <= max_w || max_w == 0 {
        return (w, h, src.to_vec());
    }
    let tw = max_w;
    let th = ((h as u64 * max_w as u64) / w as u64).max(1) as u32;
    (tw, th, resize_box(src, w, h, tw, th))
}

fn window_frame_rect(hwnd: HWND) -> Option<RECT> {
    unsafe {
        let mut r: RECT = std::mem::zeroed();
        let hr = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS as u32,
            &mut r as *mut RECT as *mut core::ffi::c_void,
            std::mem::size_of::<RECT>() as u32,
        );
        if hr != 0 || (r.right - r.left) <= 0 || (r.bottom - r.top) <= 0 {
            if GetWindowRect(hwnd, &mut r) == 0 {
                return None;
            }
        }
        if r.right - r.left <= 0 || r.bottom - r.top <= 0 {
            return None;
        }
        Some(r)
    }
}

unsafe fn window_title(hwnd: HWND) -> String {
    // 带超时读取：目标窗口无响应时最多等 30ms 即放弃，绝不阻塞窗口枚举/悬停查询
    let mut buf = [0u16; 256];
    let mut res: usize = 0;
    let ok = SendMessageTimeoutW(
        hwnd,
        WM_GETTEXT,
        buf.len() as usize,
        buf.as_mut_ptr() as isize,
        SMTO_ABORTIFHUNG | SMTO_BLOCK,
        30,
        &mut res as *mut usize,
    );
    let n = if ok == 0 { 0 } else { (res as usize).min(buf.len() - 1) };
    if n == 0 {
        String::new()
    } else {
        String::from_utf16_lossy(&buf[..n])
    }
}

struct EnumCtx {
    our_pid: u32,
    items: Vec<WinRect>,
}

unsafe extern "system" fn win_enum_cb(hwnd: HWND, data: isize) -> i32 {
    let ctx = &mut *(data as *mut EnumCtx);
    let mut pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, &mut pid);
    if pid == ctx.our_pid || IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 {
        return 1;
    }
    let mut cloaked: u32 = 0;
    DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED as u32, &mut cloaked as *mut u32 as *mut core::ffi::c_void, 4);
    if cloaked != 0 || GetWindow(hwnd, GW_OWNER) != std::ptr::null_mut() {
        return 1;
    }
    let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
    if (style & WS_VISIBLE) == 0 {
        return 1;
    }
    let title = window_title(hwnd);
    if let Some(r) = window_frame_rect(hwnd) {
        let w = r.right - r.left;
        let h = r.bottom - r.top;
        if w >= 60 && h >= 40 && (w * h >= 120 * 80 || !title.trim().is_empty()) {
            ctx.items.push(WinRect { x: r.left, y: r.top, w, h, title });
        }
    }
    1
}

/// 枚举可见顶层窗口精确矩形（排除本软件自身与隐藏 UWP 窗口），按面积从大到小排序
pub fn enum_window_rects() -> Vec<WinRect> {
    let mut ctx = EnumCtx { our_pid: std::process::id(), items: Vec::new() };
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::EnumWindows(
            Some(win_enum_cb),
            &mut ctx as *mut EnumCtx as isize,
        );
    }
    ctx.items.sort_by_key(|r| -(r.w as i64 * r.h as i64));
    ctx.items
}

/// 鼠标所在点的外层窗口与直接命中控件（如按钮/编辑框）矩形候选，供前端智能悬停使用
pub fn rects_at_point(x: i32, y: i32) -> Vec<WinRect> {
    let mut out: Vec<WinRect> = Vec::new();
    unsafe {
        let hwnd = WindowFromPoint(POINT { x, y });
        if hwnd.is_null() {
            return out;
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == std::process::id() {
            return out;
        }
        if let Some(r) = window_frame_rect(hwnd) {
            if r.right - r.left >= 16 && r.bottom - r.top >= 16 {
                out.push(WinRect { x: r.left, y: r.top, w: r.right - r.left, h: r.bottom - r.top, title: window_title(hwnd) });
            }
        }
        let root = GetAncestor(hwnd, GA_ROOT);
        if !root.is_null() && root != hwnd {
            if let Some(r) = window_frame_rect(root) {
                out.push(WinRect { x: r.left, y: r.top, w: r.right - r.left, h: r.bottom - r.top, title: window_title(root) });
            }
        }
    }
    out
}

/// 将 RGBA 图像写入系统剪贴板（CF_DIB 自底向上 32bpp，兼容微信、画图、Office 等）
pub fn set_clipboard_image(w: u32, h: u32, rgba: &[u8]) -> Result<(), String> {
    if rgba.len() < (w as usize) * (h as usize) * 4 {
        return Err("图像缓冲大小不匹配".into());
    }
    unsafe {
        let hdr_size = std::mem::size_of::<BITMAPINFOHEADER>();
        let total = hdr_size + (w as usize) * (h as usize) * 4;
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return Err("无法打开剪贴板".into());
        }
        EmptyClipboard();
        let hmem: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, total);
        if hmem.is_null() {
            CloseClipboard();
            return Err("剪贴板内存分配失败".into());
        }
        let base = GlobalLock(hmem) as *mut u8;
        if base.is_null() {
            CloseClipboard();
            return Err("剪贴板内存锁定失败".into());
        }
        std::ptr::write_bytes(base, 0, hdr_size);
        let hdr = &mut *(base as *mut BITMAPINFOHEADER);
        hdr.biSize = hdr_size as u32;
        hdr.biWidth = w as i32;
        hdr.biHeight = h as i32;
        hdr.biPlanes = 1;
        hdr.biBitCount = 32;
        hdr.biCompression = BI_RGB;
        hdr.biSizeImage = (w * h * 4) as u32;
        let dst = std::slice::from_raw_parts_mut(base.add(hdr_size), (w as usize) * (h as usize) * 4);
        // 自底向上翻转行，并 RGBA -> BGRA
        for y in 0..h as usize {
            let sy = (h as usize - 1 - y) * w as usize;
            let dy = y * w as usize;
            for x in 0..w as usize {
                let s = (sy + x) * 4;
                let d = (dy + x) * 4;
                dst[d] = rgba[s + 2];
                dst[d + 1] = rgba[s + 1];
                dst[d + 2] = rgba[s];
                dst[d + 3] = 255;
            }
        }
        GlobalUnlock(hmem);
        if SetClipboardData(CF_DIB as u32, hmem as *mut core::ffi::c_void).is_null() {
            CloseClipboard();
            return Err("写入剪贴板失败".into());
        }
        CloseClipboard();
        Ok(())
    }
}

/// 从剪贴板读取 CF_DIB 并统一转为 32bpp RGBA（借助 StretchDIBits 兼容任意位深与压缩格式）
pub fn read_clipboard_image_rgba() -> Option<(u32, u32, Vec<u8>)> {
    unsafe {
        if IsClipboardFormatAvailable(CF_DIB as u32) == 0 {
            return None;
        }
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return None;
        }
        let hmem = GetClipboardData(CF_DIB as u32);
        if hmem.is_null() {
            CloseClipboard();
            return None;
        }
        let size = GlobalSize(hmem);
        let ptr = GlobalLock(hmem) as *const u8;
        if ptr.is_null() || size < 40 {
            if !ptr.is_null() {
                GlobalUnlock(hmem);
            }
            CloseClipboard();
            return None;
        }
        let hdr = &*(ptr as *const BITMAPINFOHEADER);
        let w = hdr.biWidth;
        let h = hdr.biHeight.unsigned_abs() as i32;
        if w <= 0 || h <= 0 || w > 16384 || h > 16384 {
            GlobalUnlock(hmem);
            CloseClipboard();
            return None;
        }
        // 调色板偏移：biClrUsed 指定颜色数，否则 2^bpp（仅 32bpp 及以下是调色板，>=24 无调色板）
        let colors = if hdr.biClrUsed > 0 {
            hdr.biClrUsed as usize
        } else if (hdr.biBitCount as u32) <= 8 {
            1usize << hdr.biBitCount
        } else {
            0
        };
        let bmi_ptr = ptr as *const BITMAPINFO;
        let pixel_bits = (ptr as usize + hdr.biSize as usize + colors * 4) as *const core::ffi::c_void;
        if (pixel_bits as usize + (w as usize) * (h as usize) * 4) > (ptr as usize + size) && hdr.biBitCount == 32 {
            GlobalUnlock(hmem);
            CloseClipboard();
            return None;
        }
        let mb = MemBitmap::new(w, h)?;
        StretchDIBits(mb.hdc, 0, 0, w, h, 0, 0, w, h, pixel_bits, bmi_ptr, DIB_RGB_COLORS, SRCCOPY);
        GlobalUnlock(hmem);
        CloseClipboard();
        let n = (w * h) as usize;
        let raw = std::slice::from_raw_parts(mb.bits as *const u8, n * 4);
        let mut rgba = vec![0u8; n * 4];
        for i in 0..n {
            rgba[i * 4] = raw[i * 4 + 2];
            rgba[i * 4 + 1] = raw[i * 4 + 1];
            rgba[i * 4 + 2] = raw[i * 4];
            rgba[i * 4 + 3] = 255;
        }
        Some((w as u32, h as u32, rgba))
    }
}

/// 生成 GIF 动图字节（帧 RGBA 需尺寸一致）
#[cfg(test)]
pub fn encode_gif(frames: &[(u32, u32, Vec<u8>)], fps: u32) -> Result<Vec<u8>, String> {
    if frames.is_empty() {
        return Err("没有录制到画面".into());
    }
    let (w, h) = (frames[0].0, frames[0].1);
    if w == 0 || h == 0 || w > u16::MAX as u32 || h > u16::MAX as u32 {
        return Err("录制尺寸超出 GIF 支持范围".into());
    }
    let mut out = Vec::new();
    {
        let mut enc = gif::Encoder::new(&mut out, w as u16, h as u16, &[]).map_err(|e| e.to_string())?;
        enc.set_repeat(gif::Repeat::Infinite).map_err(|e| e.to_string())?;
        let delay_cs = ((100.0f32 / fps.max(1) as f32).round() as u16).max(2);
        for (_, _, rgba) in frames {
            let mut px = rgba.clone();
            let mut frame = gif::Frame::from_rgba_speed(w as u16, h as u16, &mut px, 10);
            frame.delay = delay_cs;
            frame.dispose = gif::DisposalMethod::Background;
            enc.write_frame(&frame).map_err(|e| e.to_string())?;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downscale_preserves_aspect_and_size() {
        let src = vec![200u8; 200 * 100 * 4];
        let (w, h, out) = downscale_rgba(&src, 200, 100, 50);
        assert_eq!((w, h), (50, 25));
        assert_eq!(out.len(), 50 * 25 * 4);
        assert_eq!(out[0], 200);
    }

    #[test]
    fn gif_encode_produces_valid_header() {
        let mut f = vec![0u8; 16 * 16 * 4];
        f[0] = 255;
        let gif = encode_gif(&[(16, 16, f.clone()), (16, 16, f)], 10).unwrap();
        assert_eq!(&gif[..4], b"GIF8");
        assert!(gif.len() > 30);
    }

    #[test]
    fn png_roundtrip_rgba() {
        let mut px = Vec::new();
        for i in 0..64u32 {
            px.extend_from_slice(&[i as u8, 100, 200, 255]);
        }
        let png = png_bytes(8, 8, &px).unwrap();
        let (w, h, back) = decode_png_rgba(&png).unwrap();
        assert_eq!((w, h), (8, 8));
        assert_eq!(back, px);
    }
}
