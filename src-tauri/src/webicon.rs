use crate::icons::{cache_dir, encode_png};
use base64::Engine;
use once_cell::sync::Lazy;
use serde::Serialize;
use std::collections::HashMap;
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows::core::Interface;
use windows::Win32::Foundation::{CO_E_NOTINITIALIZED, S_FALSE, S_OK};
use windows::Win32::Graphics::Imaging::{
    IWICBitmapSource, IWICFormatConverter, IWICImagingFactory, CLSID_WICImagingFactory,
    GUID_WICPixelFormat32bppBGRA, WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant,
    WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnLoad,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::UI::Shell::SHCreateMemStream;
use windows_sys::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetOption, INTERNET_DEFAULT_HTTPS_PORT, INTERNET_DEFAULT_HTTP_PORT,
    WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_OPTION_CONNECT_TIMEOUT,
    WINHTTP_OPTION_RECEIVE_TIMEOUT, WINHTTP_OPTION_REDIRECT_POLICY,
    WINHTTP_OPTION_REDIRECT_POLICY_ALWAYS, WINHTTP_OPTION_RESOLVE_TIMEOUT,
    WINHTTP_OPTION_SEND_TIMEOUT, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
};

#[derive(Debug, Clone, Serialize)]
pub struct WebInfo {
    pub icon: Option<String>,
    pub title: Option<String>,
}

pub fn is_web_url(s: &str) -> bool {
    let b = s.trim().as_bytes();
    (b.len() > 7 && b[..7].eq_ignore_ascii_case(b"http://"))
        || (b.len() > 8 && b[..8].eq_ignore_ascii_case(b"https://"))
}

fn wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ParsedUrl {
    pub https: bool,
    pub host: String,
    pub port: u16,
    pub path_query: String,
    pub origin: String,
}

pub(crate) fn parse_http_url(input: &str) -> Option<ParsedUrl> {
    let s = input.trim().trim_matches('"').trim_matches('\'');
    let lower = s.to_ascii_lowercase();
    let (https, rest) = if lower.starts_with("https://") {
        (true, &s[8..])
    } else if lower.starts_with("http://") {
        (false, &s[7..])
    } else {
        return None;
    };
    let auth_end = rest
        .find(|c| c == '/' || c == '?' || c == '#' || c == '\\')
        .unwrap_or(rest.len());
    let mut authority = &rest[..auth_end];
    if let Some(at) = authority.rfind('@') {
        authority = &authority[at + 1..];
    }
    if authority.is_empty() {
        return None;
    }
    let (connect_host, port, authority_norm) = if authority.starts_with('[') {
        let close = authority.find(']')?;
        let host_in = authority[1..close].to_string();
        let tail = &authority[close + 1..];
        let p = tail
            .strip_prefix(':')
            .and_then(|ps| ps.parse::<u16>().ok())
            .unwrap_or(if https { INTERNET_DEFAULT_HTTPS_PORT } else { INTERNET_DEFAULT_HTTP_PORT });
        (host_in, p, authority.to_string())
    } else if let Some(colon) = authority.rfind(':') {
        let h = &authority[..colon];
        let p = authority[colon + 1..].parse::<u16>().ok();
        if h.is_empty() || p.is_none() {
            return None;
        }
        let p = p.unwrap();
        (h.to_string(), p, format!("{}:{}", h.to_ascii_lowercase(), p))
    } else {
        let def_p = if https { INTERNET_DEFAULT_HTTPS_PORT } else { INTERNET_DEFAULT_HTTP_PORT };
        (authority.to_string(), def_p, authority.to_ascii_lowercase())
    };
    if connect_host.is_empty() {
        return None;
    }
    let raw_tail = rest[auth_end..].replace('\\', "/");
    let no_frag = raw_tail.split('#').next().unwrap_or("");
    let path_query = if no_frag.is_empty() {
        "/".to_string()
    } else if no_frag.starts_with('?') {
        format!("/{}", no_frag)
    } else {
        no_frag.to_string()
    };
    Some(ParsedUrl {
        https,
        host: connect_host,
        port,
        path_query,
        origin: format!("{}://{}", if https { "https" } else { "http" }, authority_norm),
    })
}

/// 相对路径/绝对路径解析为绝对 URL（处理 ..、.、// 与查询串）
pub(crate) fn resolve_url(base: &str, href: &str) -> Option<String> {
    let h = href.trim().replace("&amp;", "&");
    if h.is_empty() || h.starts_with('#') || h.starts_with("javascript:") {
        return None;
    }
    if h.starts_with("data:") {
        return Some(h);
    }
    let b = parse_http_url(base)?;
    if h.starts_with("http://") || h.starts_with("https://") {
        return Some(h);
    }
    if h.starts_with("//") {
        return Some(format!("{}:{}", if b.https { "https" } else { "http" }, h));
    }
    let path = if h.starts_with('/') {
        h
    } else {
        let dir_end = b.path_query.find('?').unwrap_or(b.path_query.len());
        let path_only = &b.path_query[..dir_end];
        match path_only.rfind('/') {
            Some(slash) => format!("{}/{}", &path_only[..slash], h),
            None => format!("/{}", h),
        }
    };
    let (pure_path, query) = match path.find('?') {
        Some(q) => (&path[..q], &path[q..]),
        None => (path.as_str(), ""),
    };
    let mut segs: Vec<&str> = Vec::new();
    for seg in pure_path.split('/') {
        match seg {
            "" | "." => continue,
            ".." => {
                segs.pop();
            }
            other => segs.push(other),
        }
    }
    let norm = format!("/{}{}", segs.join("/"), query);
    Some(format!("{}{}", b.origin, norm))
}

/// 从 HTML 中提取网页标题与候选图标 URL
pub(crate) fn parse_html_metadata(base_url: &str, html: &str) -> (Option<String>, Vec<String>) {
    let lower = html.to_ascii_lowercase();
    let mut title = None;
    if let Some(tpos) = find_tag_open(&lower, "title", 0) {
        if let Some(gt) = html[tpos..].find('>') {
            let content_start = tpos + gt + 1;
            if let Some(end_rel) = lower[content_start..].find("</title") {
                let raw = &html[content_start..content_start + end_rel];
                let cleaned = decode_entities(&strip_tags(raw))
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                if !cleaned.is_empty() {
                    title = Some(cleaned.chars().take(60).collect());
                }
            }
        }
    }

    let mut icon_links: Vec<(String, String)> = Vec::new(); // (rel, href)
    let mut pos = 0usize;
    while let Some(lp) = find_tag_open(&lower, "link", pos) {
        let Some(gt) = find_tag_end(html, lp) else {
            break;
        };
        let tag = &html[lp..=gt];
        let rel = attr_value(tag, "rel").unwrap_or_default().to_ascii_lowercase();
        let href = attr_value(tag, "href").unwrap_or_default();
        pos = gt + 1;
        if href.trim().is_empty() {
            continue;
        }
        let tokens: Vec<&str> = rel.split_whitespace().collect();
        let is_icon = tokens.iter().any(|t| *t == "icon")
            || rel == "apple-touch-icon"
            || rel == "apple-touch-icon-precomposed";
        if is_icon {
            icon_links.push((rel, href));
        }
    }

    // 非 SVG 图标优先尝试（解析快、显示稳定），SVG 与 apple-touch-icon 次之，最后回退 /favicon.ico
    let mut scored: Vec<(u32, String)> = Vec::new();
    for (idx, (rel, href)) in icon_links.into_iter().enumerate() {
        let h_lower = href.to_ascii_lowercase();
        let is_svg = h_lower.contains(".svg") || h_lower.starts_with("data:image/svg");
        let is_apple = rel.starts_with("apple-touch-icon");
        let prio = if is_svg {
            40
        } else if is_apple {
            30
        } else if h_lower.contains(".png") {
            10
        } else {
            20
        };
        let _ = idx;
        if let Some(abs) = resolve_url(base_url, &href) {
            scored.push((prio, abs));
        }
    }
    scored.sort_by_key(|x| x.0);
    let mut out: Vec<String> = Vec::new();
    for (_, u) in scored {
        if !out.contains(&u) {
            out.push(u);
        }
    }
    if let Some(parsed) = parse_http_url(base_url) {
        let fallback = format!("{}/favicon.ico", parsed.origin);
        if !out.contains(&fallback) {
            out.push(fallback);
        }
    }
    out.truncate(6);
    (title, out)
}

fn find_tag_open(lower_html: &str, tag: &str, from: usize) -> Option<usize> {
    let needle = format!("<{}", tag);
    let mut pos = from;
    while let Some(i) = lower_html[pos..].find(&needle) {
        let abs = pos + i;
        let after = lower_html.as_bytes().get(abs + needle.len()).copied().unwrap_or(b'>');
        if after == b'>' || after == b' ' || after == b'\t' || after == b'\n' || after == b'\r' || after == b'/' {
            return Some(abs);
        }
        pos = abs + needle.len();
    }
    None
}

fn find_tag_end(html: &str, open_pos: usize) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut quote: Option<u8> = None;
    let mut i = open_pos;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn attr_value(tag: &str, key: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let key_b = key.as_bytes();
    let mut i = 0usize;
    while i + key_b.len() < bytes.len() {
        if &bytes[i..i + key_b.len()] == key_b {
            let before_ok = i == 0 || bytes[i - 1].is_ascii_whitespace() || bytes[i - 1] == b'<';
            if before_ok {
                let mut j = i + key_b.len();
                while j < bytes.len() && (bytes[j] as char).is_whitespace() {
                    j += 1;
                }
                if bytes.get(j) == Some(&b'=') {
                    j += 1;
                    while j < bytes.len() && (bytes[j] as char).is_whitespace() {
                        j += 1;
                    }
                    if bytes.get(j) == Some(&b'"') || bytes.get(j) == Some(&b'\'') {
                        let q = bytes[j];
                        let start = j + 1;
                        let end = tag.as_bytes()[start..].iter().position(|&b| b == q)? + start;
                        return Some(tag[start..end].to_string());
                    } else {
                        let start = j;
                        while j < bytes.len()
                            && !(bytes[j] as char).is_whitespace()
                            && bytes[j] != b'>'
                        {
                            j += 1;
                        }
                        return Some(tag[start..j].to_string());
                    }
                }
            }
        }
        i += 1;
    }
    None
}

fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut inside = false;
    for ch in s.chars() {
        match ch {
            '<' => inside = true,
            '>' => inside = false,
            _ if !inside => out.push(ch),
            _ => {}
        }
    }
    out
}

fn decode_entities(s: &str) -> String {
    s.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
}

pub fn extract_url_from_shortcut(bytes: &[u8]) -> Option<String> {
    let text = if bytes.starts_with(&[0xFF, 0xFE]) {
        let u16s: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&u16s)
    } else {
        let s = String::from_utf8_lossy(bytes);
        s.trim_start_matches('\u{feff}').to_string()
    };
    for line in text.lines() {
        let l = line.trim();
        if let Some(rest) = l.get(..4).filter(|p| p.eq_ignore_ascii_case("url=")).map(|_| &l[4..]) {
            if is_web_url(rest) {
                return Some(rest.trim().to_string());
            }
        }
    }
    None
}

/* ================= WinHTTP 下载 ================= */

struct HttpHandle(*mut std::ffi::c_void);
impl Drop for HttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { WinHttpCloseHandle(self.0) };
        }
    }
}

fn http_get(url: &str, timeout_ms: u32, max_bytes: usize) -> Result<Vec<u8>, String> {
    let p = parse_http_url(url).ok_or_else(|| "无效网址".to_string())?;
    let ua = wide("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36");
    unsafe {
        let session = HttpHandle(WinHttpOpen(
            ua.as_ptr(),
            WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
            std::ptr::null(),
            std::ptr::null(),
            0,
        ));
        if session.0.is_null() {
            return Err("WinHttpOpen 失败".into());
        }
        for opt in [
            WINHTTP_OPTION_RESOLVE_TIMEOUT,
            WINHTTP_OPTION_CONNECT_TIMEOUT,
            WINHTTP_OPTION_SEND_TIMEOUT,
            WINHTTP_OPTION_RECEIVE_TIMEOUT,
        ] {
            let t: u32 = timeout_ms;
            WinHttpSetOption(session.0, opt, &t as *const u32 as *const _, 4);
        }
        let host_w = wide(&p.host);
        let conn = HttpHandle(WinHttpConnect(session.0, host_w.as_ptr(), p.port, 0));
        if conn.0.is_null() {
            return Err("连接服务器失败".into());
        }
        let verb = wide("GET");
        let path_w = wide(&p.path_query);
        let acc_html = wide("text/html");
        let acc_img = wide("image/*");
        let acc_any = wide("*/*");
        let accepts: [*const u16; 4] = [acc_html.as_ptr(), acc_img.as_ptr(), acc_any.as_ptr(), std::ptr::null()];
        let req = HttpHandle(WinHttpOpenRequest(
            conn.0,
            verb.as_ptr(),
            path_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            accepts.as_ptr(),
            if p.https { WINHTTP_FLAG_SECURE } else { 0 },
        ));
        if req.0.is_null() {
            return Err("创建请求失败".into());
        }
        let policy: u32 = WINHTTP_OPTION_REDIRECT_POLICY_ALWAYS;
        WinHttpSetOption(
            req.0,
            WINHTTP_OPTION_REDIRECT_POLICY,
            &policy as *const u32 as *const _,
            4,
        );
        let extra = wide("Accept: text/html,application/xhtml+xml,image/avif,image/webp,image/png,image/*,*/*;q=0.8\r\nAccept-Language: zh-CN,zh;q=0.9,en;q=0.8\r\n");
        if WinHttpSendRequest(
            req.0,
            extra.as_ptr(),
            (extra.len() - 1) as u32,
            std::ptr::null(),
            0,
            0,
            0,
        ) == 0
        {
            return Err("发送请求失败".into());
        }
        if WinHttpReceiveResponse(req.0, std::ptr::null_mut()) == 0 {
            return Err("接收响应超时".into());
        }
        let mut status: u32 = 0;
        let mut status_len: u32 = 4;
        let mut idx: u32 = 0;
        WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            std::ptr::null(),
            &mut status as *mut u32 as *mut _,
            &mut status_len,
            &mut idx,
        );
        if !(200..300).contains(&status) {
            return Err(format!("HTTP 状态码 {}", status));
        }

        let mut out = Vec::new();
        loop {
            let mut avail: u32 = 0;
            if WinHttpQueryDataAvailable(req.0, &mut avail) == 0 {
                break;
            }
            if avail == 0 {
                break;
            }
            let remain = max_bytes.saturating_sub(out.len());
            if remain == 0 {
                break;
            }
            let want = (avail as usize).min(remain).min(16384) as u32;
            let mut chunk = vec![0u8; want as usize];
            let mut read_n: u32 = 0;
            if WinHttpReadData(req.0, chunk.as_mut_ptr() as *mut _, want, &mut read_n) == 0 || read_n == 0 {
                break;
            }
            out.extend_from_slice(&chunk[..read_n as usize]);
            if out.len() >= max_bytes {
                break;
            }
        }
        if out.is_empty() {
            return Err("响应内容为空".into());
        }
        Ok(out)
    }
}

/* ================= WIC 解码 + 缩放为 PNG ================= */

thread_local! {
    static COM_READY: bool = init_com();
}

fn init_com() -> bool {
    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        hr == S_OK || hr == S_FALSE || hr.0 == CO_E_NOTINITIALIZED.0
    }
}

fn decode_icon_png(bytes: &[u8]) -> Option<Vec<u8>> {
    if !COM_READY.with(|v| *v) {
        return None;
    }
    unsafe {
        let stream = SHCreateMemStream(Some(bytes))?;
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let decoder = factory
            .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnLoad)
            .ok()?;
        let count = decoder.GetFrameCount().ok()?.min(16).max(1);
        let mut best: Option<(u64, windows::Win32::Graphics::Imaging::IWICBitmapFrameDecode)> = None;
        for i in 0..count {
            let Ok(frame) = decoder.GetFrame(i) else { continue };
            let (mut w, mut h) = (0u32, 0u32);
            if frame.GetSize(&mut w, &mut h).is_ok() && w > 0 && h > 0 {
                let area = (w as u64) * (h as u64);
                if best.as_ref().map(|b| b.0 < area).unwrap_or(true) {
                    best = Some((area, frame));
                }
            }
        }
        let (_, frame) = best?;
        let src: IWICBitmapSource = frame.cast().ok()?;
        let conv: IWICFormatConverter = factory.CreateFormatConverter().ok()?;
        conv.Initialize(
            &src,
            &GUID_WICPixelFormat32bppBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )
        .ok()?;
        let csrc: IWICBitmapSource = conv.cast().ok()?;
        let (mut w, mut h) = (0u32, 0u32);
        csrc.GetSize(&mut w, &mut h).ok()?;
        if w == 0 || h == 0 || w > 4096 || h > 4096 {
            return None;
        }
        // 统一缩放到最长边 64px，保持宽高比
        let scale = 64.0f64 / (w.max(h) as f64);
        let tw = ((w as f64 * scale).round() as u32).max(1);
        let th = ((h as f64 * scale).round() as u32).max(1);
        let scaler = factory.CreateBitmapScaler().ok()?;
        if scaler.Initialize(&csrc, tw, th, WICBitmapInterpolationModeFant).is_ok() {
            let ssrc: IWICBitmapSource = scaler.cast().ok()?;
            let mut bgra = vec![0u8; (tw * th * 4) as usize];
            ssrc.CopyPixels(std::ptr::null(), tw * 4, &mut bgra).ok()?;
            let mut rgba = Vec::with_capacity(bgra.len());
            for px in bgra.chunks_exact(4) {
                rgba.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
            }
            return encode_png(tw, th, &rgba);
        }
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        csrc.CopyPixels(std::ptr::null(), w * 4, &mut bgra).ok()?;
        let mut rgba = Vec::with_capacity(bgra.len());
        for px in bgra.chunks_exact(4) {
            rgba.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
        }
        encode_png(w, h, &rgba)
    }
}

fn bytes_to_icon_data_url(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 4 {
        return None;
    }
    // SVG 矢量图标：直接转 SVG data URI 交给 WebView2 渲染
    let head_len = bytes.len().min(512);
    let head = String::from_utf8_lossy(&bytes[..head_len]).to_ascii_lowercase();
    if head.contains("<svg") {
        return Some(format!(
            "data:image/svg+xml;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(bytes)
        ));
    }
    decode_icon_png(bytes).map(|png| {
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(png)
        )
    })
}

fn icon_from_data_uri(uri: &str) -> Option<String> {
    let (meta, b64) = uri.split_once(',')?;
    if !meta.contains(";base64") {
        return None;
    }
    let raw = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    bytes_to_icon_data_url(&raw)
}

/* ================= 内置通用网页图标（蓝底地球） ================= */

fn generic_globe_png() -> Vec<u8> {
    // 4x4 超采样抗锯齿绘制 64x64 圆角蓝底 + 白色经纬地球
    let out_n = 64usize;
    let ss = 4usize;
    let big = out_n * ss;
    let mut acc = vec![0u8; out_n * out_n * 4];
    for y in 0..out_n {
        for x in 0..out_n {
            let (mut r_sum, mut g_sum, mut b_sum, mut a_sum) = (0u32, 0u32, 0u32, 0u32);
            for sy in 0..ss {
                for sx in 0..ss {
                    let px = (x * ss + sx) as f32 + 0.5;
                    let py = (y * ss + sy) as f32 + 0.5;
                    let (r, g, b, a) = globe_sample(px, py, big as f32);
                    r_sum += (r as f32 * a) as u32;
                    g_sum += (g as f32 * a) as u32;
                    b_sum += (b as f32 * a) as u32;
                    a_sum += (a * 255.0) as u32;
                }
            }
            let n = (ss * ss) as u32;
            let o = (y * out_n + x) * 4;
            let alpha = (a_sum / n) as u8;
            acc[o] = if alpha > 0 { (r_sum * 255 / a_sum).min(255) as u8 } else { 0 };
            acc[o + 1] = if alpha > 0 { (g_sum * 255 / a_sum).min(255) as u8 } else { 0 };
            acc[o + 2] = if alpha > 0 { (b_sum * 255 / a_sum).min(255) as u8 } else { 0 };
            acc[o + 3] = alpha;
        }
    }
    encode_png(64, 64, &acc).unwrap_or_default()
}

fn globe_sample(px: f32, py: f32, big: f32) -> (u8, u8, u8, f32) {
    let s = big / 64.0;
    let x = px / s;
    let y = py / s;
    // 圆角矩形背景（圆角 14px）
    let rad = 14.0f32;
    let cx = x.clamp(rad, 64.0 - rad);
    let cy = y.clamp(rad, 64.0 - rad);
    if (x - cx).powi(2) + (y - cy).powi(2) > rad * rad {
        return (0, 0, 0, 0.0);
    }
    // 背景渐变蓝
    let t = (x + y) / 128.0;
    let mut r = (0x3d as f32 * (1.0 - t) + 0x1e as f32 * t) as u8;
    let mut g = (0x9a as f32 * (1.0 - t) + 0x6a as f32 * t) as u8;
    let mut b = (0xfa as f32 * (1.0 - t) + 0xd2 as f32 * t) as u8;
    let mut a = 1.0f32;

    // 地球：圆心 (32,32)，半径 22，白线宽 3.2
    let dx = x - 32.0;
    let dy = y - 32.0;
    let d = (dx * dx + dy * dy).sqrt();
    let stroke = 1.6f32;
    let on_ring = (d - 22.0).abs() <= stroke;
    // 外接椭圆经线（半宽 10，半高 22）
    let ell = ((dx / 10.0).powi(2) + (dy / 22.0).powi(2) - 1.0).abs() * 10.0;
    let on_meridian = d <= 22.0 && ell < stroke * 0.9 && dy.abs() <= 22.0;
    let on_equator = d <= 22.0 && dy.abs() < stroke;
    let on_parallels = d <= 22.0 && ((dy - 11.5).abs() < stroke * 0.9 || (dy + 11.5).abs() < stroke * 0.9)
        && (dx.abs() < 18.6);
    if on_ring || on_meridian || on_equator || on_parallels {
        r = 255;
        g = 255;
        b = 255;
    }
    // 边缘抗锯齿羽化
    let dist_edge = rad.min(x.min(64.0 - x).min(y.min(64.0 - y)));
    if dist_edge < 1.0 {
        a = dist_edge.max(0.0);
    }
    (r, g, b, a)
}

static GENERIC_WEB_ICON: Lazy<String> = Lazy::new(|| {
    let png = generic_globe_png();
    let uri = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&png)
    );
    let _ = fs::create_dir_all(cache_dir());
    let _ = fs::write(cache_dir().join("generic_web.png"), &png);
    uri
});

pub fn generic_web_icon_data_url() -> String {
    GENERIC_WEB_ICON.clone()
}

pub fn clear_negative_cache() {
    if let Ok(mut m) = FAIL_CACHE.lock() {
        m.clear();
    }
}

/* ================= 缓存与对外入口 ================= */

static FAIL_CACHE: Lazy<Mutex<HashMap<String, Instant>>> = Lazy::new(|| Mutex::new(HashMap::new()));

fn url_hash(s: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x1000_0000_01b3);
    }
    format!("{:016x}", h)
}

fn cached_icon_url(url: &str) -> Option<String> {
    let p = cache_dir().join(format!("web_{}.txt", url_hash(url)));
    let meta_ok = p
        .metadata()
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.elapsed().ok())
        .map(|age| age < Duration::from_secs(7 * 24 * 3600))
        .unwrap_or(false);
    if !meta_ok {
        return None;
    }
    let s = fs::read_to_string(&p).ok()?;
    if s.starts_with("data:image/") && s.len() < 1024 * 1024 {
        Some(s)
    } else {
        None
    }
}

fn save_cached_icon(url: &str, data_url: &str) {
    let dir = cache_dir();
    let _ = fs::create_dir_all(&dir);
    let _ = fs::write(dir.join(format!("web_{}.txt", url_hash(url))), data_url);
}

fn recently_failed(url: &str) -> bool {
    FAIL_CACHE
        .lock()
        .ok()
        .and_then(|m| m.get(url).copied())
        .map(|t| t.elapsed() < Duration::from_secs(10 * 60))
        .unwrap_or(false)
}

fn mark_failed(url: &str) {
    if let Ok(mut m) = FAIL_CACHE.lock() {
        if m.len() > 512 {
            m.clear();
        }
        m.insert(url.to_string(), Instant::now());
    }
}

fn clear_recent_fail(url: &str) {
    if let Ok(mut m) = FAIL_CACHE.lock() {
        m.remove(url);
    }
}

/// 一次网页请求同时拿到标题与网站图标
pub fn fetch_web_info(url: &str, with_title: bool) -> WebInfo {
    let url = url.trim();
    if !is_web_url(url) {
        return WebInfo { icon: None, title: None };
    }
    let cached_icon = cached_icon_url(url);
    let need_icon = cached_icon.is_none() && !recently_failed(url);
    // 图标已缓存且不需要标题时零网络开销直接返回
    if cached_icon.is_some() && !with_title {
        return WebInfo { icon: cached_icon, title: None };
    }
    if cached_icon.is_none() && !need_icon && !with_title {
        return WebInfo { icon: None, title: None };
    }

    let html_bytes = http_get(url, 5500, 768 * 1024).ok();
    let html = html_bytes
        .as_ref()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_default();
    let (title, candidates) = if !html.is_empty() {
        parse_html_metadata(url, &html)
    } else {
        (None, Vec::new())
    };

    if !need_icon {
        return WebInfo { icon: cached_icon, title };
    }

    // 首页请求失败时也兜底尝试 origin/favicon.ico
    let candidates = if candidates.is_empty() {
        parse_http_url(url)
            .map(|p| vec![format!("{}/favicon.ico", p.origin)])
            .unwrap_or_default()
    } else {
        candidates
    };

    for cand in candidates {
        let icon_data = if cand.starts_with("data:") {
            icon_from_data_uri(&cand)
        } else if cand.starts_with("http://") || cand.starts_with("https://") {
            http_get(&cand, 5000, 4 * 1024 * 1024)
                .ok()
                .and_then(|b| bytes_to_icon_data_url(&b))
        } else {
            None
        };
        if let Some(uri) = icon_data {
            save_cached_icon(url, &uri);
            clear_recent_fail(url);
            return WebInfo {
                icon: Some(uri),
                title: title.clone(),
            };
        }
    }
    mark_failed(url);
    WebInfo { icon: None, title }
}

pub fn get_web_icon_or_generic(url: &str) -> String {
    fetch_web_info(url, false)
        .icon
        .unwrap_or_else(generic_web_icon_data_url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_parse_and_resolve() {
        let p = parse_http_url("HTTPS://Example.COM:443/a/b/index.html?q=1#frag").unwrap();
        assert!(p.https);
        assert_eq!(p.host, "Example.COM");
        assert_eq!(p.port, 443);
        assert_eq!(p.path_query, "/a/b/index.html?q=1");
        assert_eq!(p.origin, "https://example.com:443");
        assert_eq!(
            resolve_url("https://a.com/news/page.html", "../img/icon.png"),
            Some("https://a.com/img/icon.png".to_string())
        );
        assert_eq!(
            resolve_url("https://a.com/news/", "/favicon.ico"),
            Some("https://a.com/favicon.ico".to_string())
        );
        assert_eq!(
            resolve_url("https://a.com/news/", "//cdn.a.com/i.png"),
            Some("https://cdn.a.com/i.png".to_string())
        );
        assert!(parse_http_url("C:\\notepad.exe").is_none());
    }

    #[test]
    fn html_metadata_extracts_title_and_links() {
        let html = r#"<!doctype html><html><head>
            <title> 测试站点 &amp; 首页 - 控制台 </title>
            <link rel="stylesheet" href="/style.css">
            <link rel="icon" type="image/png" sizes="32x32" href="/assets/logo32.png">
            <link rel="shortcut icon" href='favicon.ico'>
            <link rel="apple-touch-icon" href="/apple.png">
            </head><body>x</body></html>"#;
        let (title, icons) = parse_html_metadata("https://demo.cn/sub/index.html", html);
        assert_eq!(title, Some("测试站点 & 首页 - 控制台".to_string()));
        assert!(icons[0].ends_with("/assets/logo32.png"), "{:?}", icons);
        assert!(icons.contains(&"https://demo.cn/sub/favicon.ico".to_string()));
        assert!(icons.contains(&"https://demo.cn/favicon.ico".to_string()));
    }

    #[test]
    fn url_shortcut_parse() {
        let raw = b"[InternetShortcut]\r\nURL=https://www.qq.com/\r\nIconIndex=0";
        assert_eq!(extract_url_from_shortcut(raw), Some("https://www.qq.com/".into()));
    }

    #[test]
    fn generic_globe_is_valid_png() {
        let png = generic_globe_png();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert!(png.len() > 500);
    }

    #[test]
    fn wic_decodes_and_scales_png_to_64px() {
        // 造一张 20x40 纯红色 PNG 交给 WIC 解码缩放，验证整条 COM/WIC 管线
        let mut src_rgba = Vec::new();
        for _ in 0..(20 * 40) {
            src_rgba.extend_from_slice(&[255, 0, 0, 255]);
        }
        let src_png = encode_png(20, 40, &src_rgba).unwrap();
        let out_png = decode_icon_png(&src_png).expect("WIC decode failed");
        let dec = png::Decoder::new(std::io::Cursor::new(out_png));
        let mut reader = dec.read_info().unwrap();
        let mut buf = vec![0u8; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut buf).unwrap();
        assert_eq!((info.width, info.height), (32, 64));
        let px = &buf[..info.buffer_size()];
        assert_eq!(px[0], 255);
        assert_eq!(px[1], 0);
        assert_eq!(px[3], 255);
        assert!(bytes_to_icon_data_url(&src_png).unwrap().starts_with("data:image/png;base64,"));
    }
}
