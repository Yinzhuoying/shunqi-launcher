//! WinRT 离线文字识别（Windows.Media.Ocr）：系统自带引擎，零第三方模型/体积开销。
//! - 专用 MTA 工作线程串行处理，懒加载并复用 OcrEngine，空闲时不占额外 CPU。
//! - 超过系统 MaxImageDimension（通常 2600）的长图按重叠网格切块，利用每行中心落点去重，既不重复也不切断文字。
use crate::{capture, clip, screen};
use std::sync::{mpsc, Mutex};
use std::time::Instant;
use once_cell::sync::Lazy;
use windows::core::{Interface, HSTRING};
use windows::Globalization::Language;
use windows::Graphics::Imaging::{BitmapBufferAccessMode, BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::WinRT::IMemoryBufferByteAccess;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Tile {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    /// 接受文本行的有效区域（去掉与相邻块的重叠半区，按行中心点去重）
    pub keep_x0: u32,
    pub keep_y0: u32,
    pub keep_x1: u32,
    pub keep_y1: u32,
}

/// 按 max_dim 限制规划二维切块：相邻块重叠 overlap 像素，按中心有效区无缝覆盖 [0,w)×[0,h)。
pub(crate) fn plan_tiles(w: u32, h: u32, max_dim: u32, overlap: u32) -> Vec<Tile> {
    if w == 0 || h == 0 {
        return Vec::new();
    }
    let max_dim = max_dim.max(64);
    let ov = overlap.min(max_dim / 3);

    fn axis(len: u32, max_dim: u32, ov: u32) -> Vec<(u32, u32, u32, u32)> {
        // 返回 (start, end, keep_lo, keep_hi)
        let mut out = Vec::new();
        let mut s = 0u32;
        loop {
            let e = (s + max_dim).min(len);
            let last = e >= len;
            let next_s = if last { len } else { e - ov };
            let keep_lo = if s == 0 { 0 } else { s + ov / 2 };
            let keep_hi = if last { len } else { e - ov / 2 };
            out.push((s, e, keep_lo, keep_hi));
            if last {
                break;
            }
            s = next_s;
        }
        out
    }

    let xs = axis(w, max_dim, ov);
    let ys = axis(h, max_dim, ov);
    let mut tiles = Vec::new();
    for (y, ey, ky0, ky1) in &ys {
        for (x, ex, kx0, kx1) in &xs {
            tiles.push(Tile {
                x: *x,
                y: *y,
                w: ex - x,
                h: ey - y,
                keep_x0: *kx0,
                keep_y0: *ky0,
                keep_x1: *kx1,
                keep_y1: *ky1,
            });
        }
    }
    tiles
}

fn create_engine() -> Result<OcrEngine, String> {
    // 优先简体中文（中英文混排识别友好）；不支持则回退用户配置语言
    if let Ok(lang) = Language::CreateLanguage(&HSTRING::from("zh-Hans-CN")) {
        if OcrEngine::IsLanguageSupported(&lang).unwrap_or(false) {
            if let Ok(e) = OcrEngine::TryCreateFromLanguage(&lang) {
                return Ok(e);
            }
        }
    }
    if let Ok(e) = OcrEngine::TryCreateFromUserProfileLanguages() {
        return Ok(e);
    }
    if let Ok(langs) = OcrEngine::AvailableRecognizerLanguages() {
        if langs.Size().unwrap_or(0) > 0 {
            if let Ok(first) = langs.GetAt(0) {
                if let Ok(e) = OcrEngine::TryCreateFromLanguage(&first) {
                    return Ok(e);
                }
            }
        }
    }
    Err("当前系统未安装可用的 OCR 语言包（请在 Windows 设置中安装中文/英文 OCR 语言包）".into())
}

fn make_tile_bitmap(bgra_full: &[u8], full_w: u32, t: &Tile) -> Result<SoftwareBitmap, String> {
    let bmp = SoftwareBitmap::Create(BitmapPixelFormat::Bgra8, t.w as i32, t.h as i32)
        .map_err(|e| format!("创建识别位图失败：{}", e.message()))?;
    let buffer = bmp.LockBuffer(BitmapBufferAccessMode::Write).map_err(|e| format!("锁定像素缓冲失败：{}", e.message()))?;
    let desc = buffer.GetPlaneDescription(0).map_err(|e| e.message().to_string())?;
    let reference = buffer.CreateReference().map_err(|e| e.message().to_string())?;
    let access = reference.cast::<IMemoryBufferByteAccess>().map_err(|e| format!("像素接口访问失败：{}", e.message()))?;
    unsafe {
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut cap: u32 = 0;
        access.GetBuffer(&mut ptr, &mut cap).map_err(|e| format!("获取像素地址失败：{}", e.message()))?;
        if ptr.is_null() {
            return Err("像素缓冲为空".into());
        }
        let stride = if desc.Stride > 0 { desc.Stride as usize } else { (t.w as usize) * 4 };
        let row_bytes = (t.w as usize) * 4;
        let start = desc.StartIndex.max(0) as usize;
        for row in 0..t.h as usize {
            let src_off = (((t.y as usize + row) * full_w as usize) + t.x as usize) * 4;
            let dst_off = start + row * stride;
            if src_off + row_bytes <= bgra_full.len() && dst_off + row_bytes <= cap as usize {
                std::ptr::copy_nonoverlapping(bgra_full.as_ptr().add(src_off), ptr.add(dst_off), row_bytes);
                for x in 0..t.w as usize {
                    *ptr.add(dst_off + x * 4 + 3) = 255;
                }
            }
        }
    }
    drop(access);
    drop(reference);
    let _ = buffer.Close();
    drop(buffer);
    Ok(bmp)
}

fn recognize_bgra(engine: &OcrEngine, bgra: &[u8], w: u32, h: u32) -> Result<String, String> {
    let max_dim = OcrEngine::MaxImageDimension().unwrap_or(2600).max(256);
    let tiles = plan_tiles(w, h, max_dim, 64);
    let mut all_lines: Vec<String> = Vec::new();

    for t in &tiles {
        let bmp = make_tile_bitmap(bgra, w, t)?;
        let op = engine.RecognizeAsync(&bmp).map_err(|e| format!("OCR 启动失败：{}", e.message()))?;
        let result = op.join().map_err(|e| format!("OCR 识别失败：{}", e.message()))?;
        let lines = result.Lines().map_err(|e| format!("读取识别结果失败：{}", e.message()))?;
        let n = lines.Size().unwrap_or(0);
        for i in 0..n {
            let Ok(line) = lines.GetAt(i) else { continue };
            let txt = line.Text().map(|s| s.to_string()).unwrap_or_default();
            if txt.trim().is_empty() {
                continue;
            }
            // 计算该行文字中心点（相对当前 tile），落在本 tile 有效框内才收录，避免跨块重复
            let (mut sum_x, mut sum_y, mut cnt) = (0f32, 0f32, 0usize);
            if let Ok(words) = line.Words() {
                let wn = words.Size().unwrap_or(0);
                for wi in 0..wn {
                    if let Ok(word) = words.GetAt(wi) {
                        if let Ok(r) = word.BoundingRect() {
                            sum_x += r.X + r.Width / 2.0;
                            sum_y += r.Y + r.Height / 2.0;
                            cnt += 1;
                        }
                    }
                }
            }
            let (cx, cy) = if cnt > 0 { (sum_x / cnt as f32, sum_y / cnt as f32) } else { (t.w as f32 / 2.0, t.h as f32 / 2.0) };
            let gx = cx + t.x as f32;
            let gy = cy + t.y as f32;
            if gx >= t.keep_x0 as f32 && gx < t.keep_x1 as f32 && gy >= t.keep_y0 as f32 && gy < t.keep_y1 as f32 {
                all_lines.push(txt);
            }
        }
    }

    let joined = all_lines.join("\n");
    // Windows CF_UNICODETEXT 换行统一用 CRLF，记事本/Office/微信粘贴都不会连成一行
    Ok(joined.replace("\r\n", "\n").replace('\n', "\r\n"))
}

struct OcrJob {
    bgra: Vec<u8>,
    w: u32,
    h: u32,
    reply: mpsc::Sender<Result<String, String>>,
}

static OCR_TX: Lazy<Mutex<Option<mpsc::Sender<OcrJob>>>> = Lazy::new(|| Mutex::new(None));

fn ensure_ocr_thread() {
    static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if STARTED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let (tx, rx) = mpsc::channel::<OcrJob>();
    if let Ok(mut g) = OCR_TX.lock() {
        *g = Some(tx);
    }
    std::thread::Builder::new()
        .name("shunqi-winrt-ocr".into())
        .spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            let mut engine: Option<OcrEngine> = None;
            while let Ok(job) = rx.recv() {
                let res = match &engine {
                    Some(e) => recognize_bgra(e, &job.bgra, job.w, job.h),
                    None => match create_engine() {
                        Ok(e) => {
                            let r = recognize_bgra(&e, &job.bgra, job.w, job.h);
                            engine = Some(e);
                            r
                        }
                        Err(msg) => Err(msg),
                    },
                };
                let _ = job.reply.send(res);
            }
            STARTED.store(false, std::sync::atomic::Ordering::SeqCst);
        })
        .expect("无法启动 OCR 工作线程");
}

fn recognize_png(png: &[u8]) -> Result<String, String> {
    let (w, h, mut bgra) = screen::decode_png_rgba(png).ok_or("图像解码失败，请重试")?;
    if w < 4 || h < 4 {
        return Err("截图区域太小，无法识别文字".into());
    }
    if (w as u64) * (h as u64) > 80_000_000 {
        return Err("图片尺寸过大，建议分段识别".into());
    }
    // RGBA -> BGRA 一次性转换，并统一置为不透明（避免 alpha=0 像素被 OCR 引擎视为透明背景）
    for px in bgra.chunks_exact_mut(4) {
        px.swap(0, 2);
        px[3] = 255;
    }
    ensure_ocr_thread();
    let (tx, rx) = mpsc::channel();
    let job = OcrJob { bgra, w, h, reply: tx };
    let sender = OCR_TX.lock().ok().and_then(|g| g.clone()).ok_or("OCR 线程未就绪")?;
    sender.send(job).map_err(|_| "OCR 线程异常退出".to_string())?;
    rx.recv_timeout(std::time::Duration::from_secs(60)).map_err(|_| "OCR 识别超时，请重试".to_string())?
}

/// 截图/预览窗口调用：识别无标注选区文字并写入剪贴板（进入剪贴板历史）
#[tauri::command]
pub async fn ocr_copy_text(data_url: Option<String>) -> Result<serde_json::Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let png = capture::resolve_result_png(data_url)?;
        let t0 = Instant::now();
        let text = recognize_png(&png)?;
        let ms = t0.elapsed().as_millis() as u64;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            // 识别不到文字时不覆盖用户原剪贴板
            return Err("未识别到文字（原剪贴板未改动）".into());
        }
        clip::write_text_clipboard(&text, false)?;
        let chars = text.chars().filter(|c| !c.is_whitespace()).count();
        let preview: String = trimmed.chars().take(26).collect::<String>().replace(['\r', '\n'], " ");
        Ok(serde_json::json!({
            "chars": chars,
            "ms": ms,
            "preview": preview,
        }))
    })
    .await
    .map_err(|e| format!("OCR 任务异常：{}", e))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use windows_sys::Win32::Graphics::Gdi::*;
    use windows_sys::Win32::Foundation::RECT;

    #[test]
    fn tile_plan_keeps_seamless_non_overlapping_coverage() {
        for (w, h, maxd) in [(5000, 8000, 2600), (400, 300, 2600), (3000, 100, 1000), (100, 9000, 700)] {
            let tiles = plan_tiles(w, h, maxd, 64);
            assert!(!tiles.is_empty());
            // 每个像素点的中心应恰好被 1 个 tile 的 keep 区域覆盖
            let mut pts: HashSet<(u32, u32)> = HashSet::new();
            for t in &tiles {
                assert!(t.w <= maxd && t.h <= maxd);
                assert!(t.keep_x0 >= t.x && t.keep_x1 <= t.x + t.w);
                assert!(t.keep_y0 >= t.y && t.keep_y1 <= t.y + t.h);
                for py in (t.keep_y0..t.keep_y1).step_by(7) {
                    for px in (t.keep_x0..t.keep_x1).step_by(7) {
                        assert!(pts.insert((px, py)), "duplicate center at {},{}", px, py);
                    }
                }
            }
            assert!(pts.contains(&(0, 0)) || tiles.iter().any(|t| t.keep_x0 == 0 && t.keep_y0 == 0));
        }
    }

    unsafe fn render_text_bgra(lines: &[(i32, &str)], w: u32, h: u32) -> Vec<u8> {
        let screen_dc = GetDC(std::ptr::null_mut());
        let hdc = CreateCompatibleDC(screen_dc);
        let hbmp = CreateCompatibleBitmap(screen_dc, w as i32, h as i32);
        let old = SelectObject(hdc, hbmp as *mut core::ffi::c_void);
        let white = CreateSolidBrush(0x00FFFFFF);
        let full = RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 };
        FillRect(hdc, &full, white);
        DeleteObject(white as *mut core::ffi::c_void);
        SetBkMode(hdc, TRANSPARENT as i32);
        SetTextColor(hdc, 0x00101010);
        let font_name = screen::to_wide("Microsoft YaHei");
        let font = CreateFontW(-28, 0, 0, 0, FW_BOLD as i32, 0, 0, 0, 1, 0, 0, 0, 0, font_name.as_ptr());
        let old_font = if !font.is_null() { SelectObject(hdc, font as *mut core::ffi::c_void) } else { std::ptr::null_mut() };
        for (y, text) in lines {
            let wide = screen::to_wide(text);
            TextOutW(hdc, 24, *y, wide.as_ptr(), (wide.len() - 1) as i32);
        }
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w as i32;
        bmi.bmiHeader.biHeight = -(h as i32); // top-down
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        GetDIBits(hdc, hbmp, 0, h, bgra.as_mut_ptr() as *mut core::ffi::c_void, &mut bmi, DIB_RGB_COLORS);
        if !old_font.is_null() { SelectObject(hdc, old_font); }
        DeleteObject(font as *mut core::ffi::c_void);
        SelectObject(hdc, old);
        DeleteObject(hbmp as *mut core::ffi::c_void);
        DeleteDC(hdc);
        ReleaseDC(std::ptr::null_mut(), screen_dc);
        bgra
    }

    #[test]
    fn winrt_ocr_end_to_end_real_text() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let w = 1100u32;
            let h = 2900u32; // 超过常见 MaxImageDimension(2600)，强制触发纵向切块拼接
            let bgra = render_text_bgra(&[(40, "ShunQi Screen OCR 2026"), (2780, "Bottom Text Check 888")], w, h);
            let engine = create_engine().expect("WinRT OCR engine should be available");
            let text = recognize_bgra(&engine, &bgra, w, h).expect("OCR should succeed");
            let lower = text.to_lowercase();
            assert!(lower.contains("shunqi") && text.contains("2026"), "top text missing: {}", text);
            assert!(lower.contains("bottom") && text.contains("888"), "tail text missing after tiling: {}", text);
            // 两端的文字都必须各自只出现一次（验证重叠块去重无重复行）
            assert_eq!(lower.matches("shunqi").count(), 1, "duplicate top line: {}", text);
        }
    }
}
