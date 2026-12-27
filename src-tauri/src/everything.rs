use libloading::{Library, Symbol};
use serde::Serialize;
use std::ffi::OsString;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EverythingResult {
    pub name: String,
    pub path: String,
    pub ext: String,
    pub modified: String,
    pub size: u64,
}

const REQUEST_FLAGS: u32 = 0x0000_0001   // FILE_NAME
    | 0x0000_0002                        // PATH
    | 0x0000_0004                        // EXTENSION
    | 0x0000_0040                        // DATE_MODIFIED
    | 0x1000_0000;                       // SIZE

type FnSetSearchW = unsafe extern "system" fn(*const u16);
type FnSetRequestFlags = unsafe extern "system" fn(u32);
type FnQueryW = unsafe extern "system" fn(i32) -> i32;
type FnGetNumResults = unsafe extern "system" fn() -> u32;
type FnGetResultFullPathNameW = unsafe extern "system" fn(u32, *mut u16, u32) -> u32;
type FnGetResultDateModified = unsafe extern "system" fn(u32) -> u64;
type FnGetResultSize = unsafe extern "system" fn(u32) -> u64;
type FnGetResultExtStringW = unsafe extern "system" fn(u32, *mut u16, u32) -> u32;
type FnIsDBLoaded = unsafe extern "system" fn() -> i32;

static LIB: Mutex<Option<Library>> = Mutex::new(None);

fn to_wide(s: &str) -> Vec<u16> {
    OsString::from(s).encode_wide().chain(Some(0)).collect()
}

fn from_wide(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

fn candidate_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            out.push(dir.join("everything").join("Everything64.dll"));
            out.push(dir.join("Everything64.dll"));
        }
    }
    out.push(PathBuf::from(r"C:\Program Files\Everything\Everything64.dll"));
    out
}

fn ensure_loaded() -> Result<(), String> {
    let mut guard = LIB.lock().map_err(|_| "DLL 锁不可用".to_string())?;
    if guard.is_some() {
        return Ok(());
    }
    let mut last_err = String::from("未找到 Everything64.dll");
    for path in candidate_paths() {
        if !path.exists() {
            continue;
        }
        match unsafe { Library::new(path) } {
            Ok(lib) => {
                *guard = Some(lib);
                return Ok(());
            }
            Err(e) => last_err = e.to_string(),
        }
    }
    Err(last_err)
}

pub fn is_ready() -> bool {
    if ensure_loaded().is_err() {
        return false;
    }
    let guard = match LIB.lock() {
        Ok(g) => g,
        Err(_) => return false,
    };
    let lib = match guard.as_ref() {
        Some(l) => l,
        None => return false,
    };
    unsafe {
        let is_loaded: Symbol<FnIsDBLoaded> = match lib.get(b"Everything_IsDBLoaded") {
            Ok(f) => f,
            Err(_) => return false,
        };
        is_loaded() != 0
    }
}

fn filetime_to_text(ft: u64) -> String {
    // FILETIME: 1601-01-01 起的 100ns 间隔 -> Unix 秒
    const EPOCH_DIFF_100NS: u64 = 11_644_473_600_000_000;
    let secs = ft.saturating_sub(EPOCH_DIFF_100NS) / 10_000_000;
    let days = secs / 86400;
    let rem = secs % 86400;
    let (y, m, d) = civil_from_days(days as i64);
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", y, m, d, h, mi, s)
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m as u32, d as u32)
}

pub fn search(query: &str, limit: usize) -> Result<Vec<EverythingResult>, String> {
    ensure_loaded()?;
    let guard = LIB.lock().map_err(|_| "DLL 锁不可用".to_string())?;
    let lib = guard.as_ref().ok_or("Everything64.dll 未加载")?;
    unsafe {
        let set_search: Symbol<FnSetSearchW> = lib.get(b"Everything_SetSearchW").map_err(|e| e.to_string())?;
        let set_flags: Symbol<FnSetRequestFlags> = lib.get(b"Everything_SetRequestFlags").map_err(|e| e.to_string())?;
        let query_w: Symbol<FnQueryW> = lib.get(b"Everything_QueryW").map_err(|e| e.to_string())?;
        let num_results: Symbol<FnGetNumResults> = lib.get(b"Everything_GetNumResults").map_err(|e| e.to_string())?;
        let full_path: Symbol<FnGetResultFullPathNameW> = lib.get(b"Everything_GetResultFullPathNameW").map_err(|e| e.to_string())?;
        let date_mod: Symbol<FnGetResultDateModified> = lib.get(b"Everything_GetResultDateModified").map_err(|e| e.to_string())?;
        let size_fn: Symbol<FnGetResultSize> = lib.get(b"Everything_GetResultSize").map_err(|e| e.to_string())?;
        let ext_fn: Symbol<FnGetResultExtStringW> = lib.get(b"Everything_GetResultExtStringW").map_err(|e| e.to_string())?;

        let q = to_wide(query);
        set_flags(REQUEST_FLAGS);
        set_search(q.as_ptr());
        if query_w(1) == 0 {
            return Err("Everything 查询失败，请确认已启动并完成索引".into());
        }
        let total = num_results();
        let count = (total as usize).min(limit.max(1));
        let mut results = Vec::with_capacity(count);
        for i in 0..count as u32 {
            let mut buf = vec![0u16; 1024];
            let n = full_path(i, buf.as_mut_ptr(), buf.len() as u32) as usize;
            let path = from_wide(&buf[..n.min(buf.len())]);
            if path.is_empty() {
                continue;
            }
            let name = std::path::Path::new(&path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&path)
                .to_string();
            let mut ebuf = vec![0u16; 64];
            let en = ext_fn(i, ebuf.as_mut_ptr(), ebuf.len() as u32) as usize;
            let ext = from_wide(&ebuf[..en.min(ebuf.len())]);
            results.push(EverythingResult {
                name,
                path,
                ext,
                modified: filetime_to_text(date_mod(i)),
                size: size_fn(i),
            });
        }
        Ok(results)
    }
}
