use crate::config::data_dir;
use base64::Engine;
use std::ffi::OsString;
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, GetDIBits, GetObjectW,
    ReleaseDC, SelectObject, BITMAP, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HDC,
    HBITMAP, HGDIOBJ,
};
use windows_sys::Win32::UI::Shell::{SHGetFileInfoW, SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON};
use windows_sys::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO};

pub fn cache_dir() -> PathBuf {
    data_dir().join("icon-cache")
}

fn to_wide(s: &str) -> Vec<u16> {
    OsString::from(s).encode_wide().chain(Some(0)).collect()
}

fn hash_key(path: &Path) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let text = path.to_string_lossy();
    for b in text.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x1000_0000_01b3);
    }
    if let Ok(m) = fs::metadata(path) {
        if let Ok(t) = m.modified() {
            if let Ok(d) = t.duration_since(std::time::UNIX_EPOCH) {
                for b in d.as_secs().to_le_bytes() {
                    h ^= b as u64;
                    h = h.wrapping_mul(0x1000_0000_01b3);
                }
            }
        }
    }
    format!("{:016x}", h)
}

pub fn clear_cache() -> Result<(), String> {
    let dir = cache_dir();
    if !dir.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(&dir).map_err(|e| e.to_string())? {
        if let Ok(e) = entry {
            let p = e.path();
            let fname = p.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            let is_web_cache = fname.starts_with("web_") && fname.ends_with(".txt");
            if p.extension().and_then(|s| s.to_str()) == Some("png") || is_web_cache {
                let _ = fs::remove_file(p);
            }
        }
    }
    crate::webicon::clear_negative_cache();
    Ok(())
}

fn enforce_cache_limit() {
    let dir = cache_dir();
    let entries = match fs::read_dir(&dir) {
        Ok(v) => v,
        Err(_) => return,
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf, u64)> = Vec::new();
    let mut total = 0u64;
    for e in entries.flatten() {
        let p = e.path();
        if p.extension().and_then(|s| s.to_str()) != Some("png") {
            continue;
        }
        if let Ok(md) = e.metadata() {
            if let Ok(mtime) = md.modified() {
                total += md.len();
                files.push((mtime, p, md.len()));
            }
        }
    }
    if total <= 50 * 1024 * 1024 {
        return;
    }
    files.sort_by_key(|x| x.0);
    for (_, p, len) in files {
        if total <= 45 * 1024 * 1024 {
            break;
        }
        if fs::remove_file(&p).is_ok() {
            total = total.saturating_sub(len);
        }
    }
}

/// 提取 Windows 文件图标（程序 / 快捷方式 / 文件夹 / 文档 / 协议链接均适用），返回 data:image/png;base64,...
/// 缓存按路径 + 修改时间失效
pub fn get_icon_data_url(path: &str) -> Result<Option<String>, String> {
    let trimmed = path.trim();
    if crate::webicon::is_web_url(trimmed) {
        return Ok(Some(crate::webicon::get_web_icon_or_generic(trimmed)));
    }
    // .url 网页快捷方式：解析其中的 URL= 优先取网站自身图标，失败用通用网页图标
    if trimmed.to_lowercase().ends_with(".url") {
        if let Ok(bytes) = fs::read(trimmed) {
            if let Some(target) = crate::webicon::extract_url_from_shortcut(&bytes) {
                return Ok(Some(crate::webicon::get_web_icon_or_generic(&target)));
            }
        }
    }
    let file = Path::new(path);
    if !file.exists() {
        return Ok(None);
    }
    let dir = cache_dir();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let cached = dir.join(format!("{}.png", hash_key(file)));
    let png_bytes = if cached.exists() {
        match fs::read(&cached) {
            Ok(bytes) if !bytes.is_empty() => bytes,
            _ => match unsafe { extract_png(file) } {
                Some(bytes) => {
                    let _ = fs::write(&cached, &bytes);
                    bytes
                }
                None => return Ok(None),
            },
        }
    } else {
        match unsafe { extract_png(file) } {
            Some(bytes) => {
                let _ = fs::write(&cached, &bytes);
                enforce_cache_limit();
                bytes
            }
            None => return Ok(None),
        }
    };
    Ok(Some(format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(png_bytes)
    )))
}

/// 用 Shell 图标接口取系统图标（含文件夹、未知类型、.url、.lnk），再编码为 PNG
unsafe fn extract_png(file: &Path) -> Option<Vec<u8>> {
    let wide = to_wide(&file.to_string_lossy());
    let mut sfi: SHFILEINFOW = std::mem::zeroed();
    let ok = SHGetFileInfoW(
        wide.as_ptr(),
        0,
        &mut sfi,
        std::mem::size_of::<SHFILEINFOW>() as u32,
        SHGFI_ICON | SHGFI_LARGEICON,
    );
    if ok == 0 || sfi.hIcon.is_null() {
        return None;
    }
    let hicon: HICON = sfi.hIcon;
    let rgb = icon_to_rgba(hicon);
    DestroyIcon(hicon);
    let (width, height, rgba) = rgb?;
    encode_png(width, height, &rgba)
}

unsafe fn icon_to_rgba(hicon: HICON) -> Option<(u32, u32, Vec<u8>)> {
    let mut info: ICONINFO = std::mem::zeroed();
    if GetIconInfo(hicon, &mut info) == 0 {
        return None;
    }

    let mut bmp: BITMAP = std::mem::zeroed();
    let got = if !info.hbmColor.is_null() {
        GetObjectW(
            info.hbmColor as HGDIOBJ,
            std::mem::size_of::<BITMAP>() as i32,
            &mut bmp as *mut _ as *mut std::ffi::c_void,
        )
    } else {
        0
    };
    let (width, height) = (bmp.bmWidth.max(0) as u32, bmp.bmHeight.max(0) as u32);
    let has_color = got > 0 && !info.hbmColor.is_null() && width > 0 && height > 0;

    let rgba = if has_color {
        let screen_dc: HDC = GetDC(std::ptr::null_mut());
        let mem_dc: HDC = CreateCompatibleDC(screen_dc);
        let mut bi: BITMAPINFO = std::mem::zeroed();
        bi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: width * height * 4,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let dib: HBITMAP = CreateDIBSection(
            mem_dc,
            &bi,
            DIB_RGB_COLORS,
            &mut bits,
            std::ptr::null_mut(),
            0,
        );
        let old = SelectObject(mem_dc, dib as HGDIOBJ);
        let ok = GetDIBits(
            mem_dc,
            info.hbmColor as HBITMAP,
            0,
            height,
            bits,
            &mut bi,
            DIB_RGB_COLORS,
        );
        let mut out = Vec::with_capacity((width * height * 4) as usize);
        if ok != 0 && !bits.is_null() {
            let slice =
                std::slice::from_raw_parts(bits as *const u8, (width * height * 4) as usize);
            let mut has_alpha = false;
            for px in slice.chunks_exact(4) {
                if px[3] != 0 {
                    has_alpha = true;
                }
                out.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
            }
            // 老式无 alpha 通道的图标：把全 0 的 alpha 置为不透明，避免整张图透明
            if !has_alpha {
                for px in out.chunks_exact_mut(4) {
                    px[3] = 255;
                }
            }
        }
        SelectObject(mem_dc, old);
        if !dib.is_null() {
            DeleteObject(dib as HGDIOBJ);
        }
        DeleteDC(mem_dc);
        ReleaseDC(std::ptr::null_mut(), screen_dc);
        if out.len() == (width * height * 4) as usize {
            Some(out)
        } else {
            None
        }
    } else {
        None
    };

    if !info.hbmColor.is_null() {
        DeleteObject(info.hbmColor as HGDIOBJ);
    }
    if !info.hbmMask.is_null() {
        DeleteObject(info.hbmMask as HGDIOBJ);
    }

    rgba.map(|v| (width, height, v))
}

pub(crate) fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut buf, width, height);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().ok()?;
        writer.write_image_data(rgba).ok()?;
        writer.finish().ok()?;
    }
    Some(buf)
}
