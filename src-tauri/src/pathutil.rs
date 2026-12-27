use std::path::{Component, Path, PathBuf};

pub fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn is_web_url(s: &str) -> bool {
    crate::webicon::is_web_url(s)
}

/// 去掉首尾空白与成对双引号（用户从资源管理器复制路径常带引号）
pub fn clean_input(path: &str) -> String {
    let t = path.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        t[1..t.len() - 1].trim().to_string()
    } else {
        t.to_string()
    }
}

/// 纯词法规范化路径：不依赖文件是否存在，也不会产生 Windows `\\?\` 扩展路径前缀
pub fn lexical_clean(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                let last_is_normal = out
                    .components()
                    .next_back()
                    .map(|c| matches!(c, Component::Normal(_)))
                    .unwrap_or(false);
                if last_is_normal {
                    out.pop();
                } else {
                    out.push("..");
                }
            }
        }
    }
    out
}

pub fn is_relative_input(path: &str) -> bool {
    let t = clean_input(path);
    !t.is_empty() && !is_web_url(&t) && !Path::new(&t).is_absolute() && !Path::new(&t.replace('/', "\\")).is_absolute()
}

pub fn resolve_with_base(path: &str, base: &Path) -> String {
    let t = clean_input(path);
    if t.is_empty() || is_web_url(&t) {
        return t;
    }
    let norm = t.replace('/', "\\");
    if Path::new(&norm).is_absolute() {
        return lexical_clean(Path::new(&norm)).to_string_lossy().to_string();
    }
    let rel = norm.trim_start_matches(".\\");
    lexical_clean(&base.join(rel)).to_string_lossy().to_string()
}

/// 用于启动：相对路径基于瞬启 EXE 所在目录解析；
/// 但像 `notepad.exe` 这种裸命令若不在瞬启目录内，则保留原名交给 ShellExecute 走 PATH / App Paths 查找。
pub fn resolve_for_launch(path: &str, base: &Path) -> String {
    let t = clean_input(path);
    if t.is_empty() || is_web_url(&t) {
        return t;
    }
    let resolved = resolve_with_base(&t, base);
    if is_relative_input(&t) && !t.contains('\\') && !t.contains('/') && !t.contains(':') {
        if !Path::new(&resolved).exists() {
            return t;
        }
    }
    resolved
}

/// 若绝对路径位于瞬启 EXE 目录内（含子目录），转为便携相对路径；已相对的规范分隔符；外部路径保持绝对路径
pub fn to_portable_with_base(path: &str, base: &Path) -> String {
    let t = clean_input(path);
    if t.is_empty() || is_web_url(&t) {
        return t;
    }
    let norm = t.replace('/', "\\");
    if Path::new(&norm).is_absolute() {
        let abs = lexical_clean(Path::new(&norm));
        let base_clean = lexical_clean(base);
        let abs_comps: Vec<Component> = abs.components().collect();
        let base_comps: Vec<Component> = base_clean.components().collect();
        if abs_comps.len() >= base_comps.len()
            && abs_comps.iter().zip(base_comps.iter()).all(|(a, b)| {
                a.as_os_str().to_string_lossy().eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
            })
        {
            let rel: PathBuf = abs_comps[base_comps.len()..].iter().collect();
            return rel.to_string_lossy().replace('/', "\\");
        }
        return abs.to_string_lossy().replace('/', "\\");
    }
    let trimmed_rel = norm.trim_start_matches(".\\");
    lexical_clean(Path::new(trimmed_rel)).to_string_lossy().replace('/', "\\")
}

pub fn resolve(path: &str) -> String {
    resolve_with_base(path, &exe_dir())
}

pub fn resolve_for_launch_here(path: &str) -> String {
    resolve_for_launch(path, &exe_dir())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_resolution_against_base() {
        let base = Path::new(r"D:\Portable\A");
        assert_eq!(resolve_with_base(r"B\B.exe", base), r"D:\Portable\A\B\B.exe");
        assert_eq!(resolve_with_base("B/B.exe", base), r"D:\Portable\A\B\B.exe");
        assert_eq!(resolve_with_base(r".\B\B.exe", base), r"D:\Portable\A\B\B.exe");
        assert_eq!(resolve_with_base(r"C\C.exe", base), r"D:\Portable\A\C\C.exe");
        assert_eq!(resolve_with_base(r"..\Tools\D.exe", base), r"D:\Portable\Tools\D.exe");
        assert_eq!(resolve_with_base(r"D:\Other\E.exe", base), r"D:\Other\E.exe");
        assert_eq!(resolve_with_base("https://example.com/a", base), "https://example.com/a");
        assert_eq!(resolve_with_base(r#""B\B.exe""#, base), r"D:\Portable\A\B\B.exe");
    }

    #[test]
    fn portable_conversion_and_drive_case_insensitive() {
        let base = Path::new(r"D:\Portable\A");
        assert_eq!(to_portable_with_base(r"D:\Portable\A\B\B.exe", base), r"B\B.exe");
        assert_eq!(to_portable_with_base(r"d:\portable\a\C\C.exe", base), r"C\C.exe");
        assert_eq!(to_portable_with_base(r"D:\Portable\A2\NotInside.exe", base), r"D:\Portable\A2\NotInside.exe");
        assert_eq!(to_portable_with_base(r"E:\U盘\A\B\B.exe", base), r"E:\U盘\A\B\B.exe");
        assert_eq!(to_portable_with_base("./B/B.exe", base), r"B\B.exe");
        assert_eq!(to_portable_with_base(r".\B\B.exe", base), r"B\B.exe");
        assert_eq!(to_portable_with_base(r"B\B.exe", base), r"B\B.exe");
        assert_eq!(to_portable_with_base("https://example.com", base), "https://example.com");
    }
}
