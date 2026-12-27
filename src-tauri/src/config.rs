use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// 「瞬启」独立数据目录，与任何其他启动器互不干扰
pub const APP_DIR: &str = "com.shunqi.launcher";

/// 保存 config.json 的完整 JSON，save() 时只更新受管字段
static RAW_ROOT: Lazy<Mutex<Value>> = Lazy::new(|| Mutex::new(Value::Object(Map::new())));
/// 串行化所有写盘操作，避免主窗口防抖保存、几何自动保存与悬浮球位置保存互相踩踏
static SAVE_MUTEX: Lazy<Mutex<()>> = Lazy::new(|| Mutex::new(()));
static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct WindowFrame {
    pub monitor: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// "left" | "right" | "top" | ""
    pub edge: String,
    pub collapsed: bool,
}

impl Default for WindowFrame {
    fn default() -> Self {
        Self {
            monitor: String::new(),
            x: 100,
            y: 80,
            width: 1040,
            height: 660,
            edge: String::new(),
            collapsed: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    pub theme: String,
    pub icon_size: u32,
    pub opacity: f64,
    pub always_on_top: bool,
    pub auto_dock: bool,
    pub launch_at_startup: bool,
    pub minimize_on_start: bool,
    pub hide_after_launch: bool,
    pub hotkey: String,
    pub window_frame: WindowFrame,
    /// 悬浮球开关
    pub ball_enabled: bool,
    /// 悬浮球永远置顶
    pub ball_topmost: bool,
    /// 悬浮球位置（-1 表示自动放到屏幕右侧中部）
    pub ball_x: i32,
    pub ball_y: i32,
    /// 悬浮球直径（像素）
    pub ball_size: u32,
    /// 剪贴板历史开关（默认开启，支持文本/图片/文件）
    pub clipboard_enabled: bool,
    /// 点选剪贴板历史后自动模拟 Ctrl+V 粘贴到原窗口
    pub clip_auto_paste: bool,
    /// 小工具快捷键映射（action -> 快捷键字符串）
    pub tool_hotkeys: std::collections::BTreeMap<String, String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: "dark".into(),
            icon_size: 48,
            opacity: 1.0,
            always_on_top: true,
            auto_dock: true,
            launch_at_startup: false,
            minimize_on_start: false,
            hide_after_launch: true,
            hotkey: String::new(),
            window_frame: WindowFrame::default(),
            ball_enabled: true,
            ball_topmost: true,
            ball_x: -1,
            ball_y: -1,
            ball_size: 56,
            clipboard_enabled: true,
            clip_auto_paste: true,
            tool_hotkeys: crate::tools::default_tool_hotkeys(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Group {
    pub id: String,
    pub name: String,
    pub order: i32,
}

impl Default for Group {
    fn default() -> Self {
        Self {
            id: new_id("g"),
            name: "默认".into(),
            order: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LaunchItem {
    pub id: String,
    #[serde(alias = "group_id")]
    pub group_id: String,
    #[serde(alias = "type")]
    pub kind: String,
    pub name: String,
    pub path: String,
    pub args: String,
    pub keywords: String,
    pub info: String,
    pub pinned: bool,
    #[serde(alias = "use_count", alias = "exec_count")]
    pub use_count: u32,
    #[serde(alias = "last_used")]
    pub last_used: u64,
    pub icon: String,
    #[serde(alias = "flow_ids")]
    pub flow_ids: Vec<String>,
}

impl Default for LaunchItem {
    fn default() -> Self {
        Self {
            id: new_id("i"),
            group_id: String::new(),
            kind: "app".into(),
            name: String::new(),
            path: String::new(),
            args: String::new(),
            keywords: String::new(),
            info: String::new(),
            pinned: false,
            use_count: 0,
            last_used: 0,
            icon: String::new(),
            flow_ids: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub version: u32,
    pub settings: Settings,
    pub groups: Vec<Group>,
    pub items: Vec<LaunchItem>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: 2,
            settings: Settings::default(),
            groups: vec![Group { id: "default".into(), name: "默认".into(), order: 0 }],
            items: Vec::new(),
        }
    }
}

pub fn new_id(prefix: &str) -> String {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("{}{:x}{:04x}", prefix, stamp, rand_u16())
}

fn rand_u16() -> u16 {
    use std::sync::atomic::{AtomicU16, Ordering};
    static COUNTER: AtomicU16 = AtomicU16::new(0);
    COUNTER.fetch_add(1, Ordering::Relaxed)
        .wrapping_add((std::process::id() as u16).wrapping_mul(37))
}

pub fn data_dir() -> PathBuf {
    // 便携模式：EXE 同目录存在 data 文件夹时，配置与图标缓存全部落在该目录内，随 U 盘整体迁移
    let exe_dir = crate::pathutil::exe_dir();
    let portable = exe_dir.join("data");
    if portable.is_dir() {
        return portable;
    }
    let root = std::env::var("APPDATA").unwrap_or_else(|_| {
        std::env::var("USERPROFILE").unwrap_or_else(|_| ".".to_string())
    });
    PathBuf::from(root).join(APP_DIR)
}

pub fn config_path() -> PathBuf {
    data_dir().join("config.json")
}

fn s(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(|x| x.as_str()).map(|x| x.to_string())
}

fn s_or(v: &Value, key: &str, def: &str) -> String {
    s(v, key).unwrap_or_else(|| def.to_string())
}

fn b_or(v: &Value, key: &str, def: bool) -> bool {
    v.get(key).and_then(|x| x.as_bool()).unwrap_or(def)
}

fn u_or(v: &Value, key: &str, def: u32) -> u32 {
    v.get(key).and_then(|x| x.as_u64()).unwrap_or(def as u64) as u32
}

fn join_words(v: Option<&Value>) -> String {
    match v {
        None => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|x| x.as_str())
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

fn split_words(s: &str) -> Value {
    let arr: Vec<&str> = s.split_whitespace().collect();
    Value::Array(arr.into_iter().map(|x| Value::String(x.to_string())).collect())
}

fn as_i32_or(v: &Value, key: &str, def: i32) -> i32 {
    v.get(key).and_then(|x| x.as_i64()).unwrap_or(def as i64) as i32
}

fn pick_bool_def(v: &Value, keys: &[&str], def: bool) -> bool {
    for k in keys {
        if let Some(b) = v.get(*k).and_then(|x| x.as_bool()) {
            return b;
        }
    }
    def
}

fn pick_i32(v: &Value, keys: &[&str], def: i32) -> i32 {
    for k in keys {
        if let Some(n) = v.get(*k).and_then(|x| x.as_i64()) {
            return n as i32;
        }
    }
    def
}

/// 将 config.json 的 JSON 结构转换为内部模型
fn from_json_value(root: &Value) -> Config {
    let mut groups = Vec::new();
    if let Some(arr) = root.get("categories").and_then(|v| v.as_array()) {
        for (i, g) in arr.iter().enumerate() {
            groups.push(Group {
                id: s_or(g, "id", &format!("g{}", i)),
                name: s_or(g, "name", &format!("分组{}", i + 1)),
                order: as_i32_or(g, "sort_order", i as i32),
            });
        }
    }
    if groups.is_empty() {
        groups.push(Group { id: "default".into(), name: "默认".into(), order: 0 });
    }

    let mut items = Vec::new();
    if let Some(arr) = root.get("apps").and_then(|v| v.as_array()) {
        for it in arr.iter() {
            let web = s(it, "web_url").unwrap_or_default();
            let path = if !web.is_empty() {
                web.clone()
            } else {
                s(it, "path").unwrap_or_default()
            };
            let stored_kind = s(it, "kind").unwrap_or_default();
            let kind = if !web.is_empty() {
                "url".into()
            } else if stored_kind == "flow" {
                "flow".into()
            } else {
                let lower = path.to_lowercase();
                if lower.ends_with(".lnk") || lower.ends_with(".url") {
                    "shortcut".into()
                } else if !path.is_empty() && Path::new(&crate::pathutil::resolve(&path)).is_dir() {
                    "folder".into()
                } else {
                    "app".into()
                }
            };
            let has_flow = it.get("flow_ids").and_then(|v| v.as_array()).map(|a| !a.is_empty()).unwrap_or(false)
                || it.get("flowIds").and_then(|v| v.as_array()).map(|a| !a.is_empty()).unwrap_or(false);
            if path.is_empty() && kind != "flow" && !has_flow {
                continue;
            }
            items.push(LaunchItem {
                id: s_or(it, "id", &new_id("i")),
                group_id: s_or(it, "category_id", &groups[0].id),
                kind,
                name: s_or(it, "name", &path),
                path,
                args: join_words(it.get("args")),
                keywords: join_words(it.get("keywords")),
                info: it.get("description").and_then(|x| x.as_str()).unwrap_or_default().into(),
                pinned: b_or(it, "pinned", false),
                use_count: u_or(it, "exec_count", 0),
                last_used: it.get("last_executed")
                    .or_else(|| it.get("last_used"))
                    .or_else(|| it.get("lastUsed"))
                    .and_then(|x| x.as_u64()).unwrap_or(0),
                icon: s(it, "icon").unwrap_or_default(),
                flow_ids: it.get("flow_ids").or_else(|| it.get("flowIds"))
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
                    .unwrap_or_default(),
            });
        }
    }

    let mut st = Settings::default();
    st.theme = s_or(root, "theme", "dark");
    st.icon_size = u_or(root, "icon_size", 48);
    st.opacity = (u_or(root, "window_opacity", 100) as f64 / 100.0).clamp(0.2, 1.0);
    st.always_on_top = b_or(root, "always_on_top", true);
    st.launch_at_startup = b_or(root, "auto_start", false);
    st.auto_dock = b_or(root, "edge_auto_hide", true);
    st.minimize_on_start = b_or(root, "start_minimized", false);
    st.hide_after_launch = b_or(root, "hide_on_launch_click", true);
    st.hotkey = s(root, "hotkey").unwrap_or_default();
    st.ball_enabled = pick_bool_def(root, &["ball_enabled", "ballEnabled"], true);
    st.ball_topmost = pick_bool_def(root, &["ball_topmost", "ballTopmost"], true);
    st.ball_x = pick_i32(root, &["ball_x", "ballX"], -1);
    st.ball_y = pick_i32(root, &["ball_y", "ballY"], -1);
    st.ball_size = pick_i32(root, &["ball_size", "ballSize"], 56).clamp(40, 80) as u32;
    st.clipboard_enabled = b_or(root, "clipboard_enabled", true);
    st.clip_auto_paste = b_or(root, "clip_auto_paste", true);
    if let Some(obj) = root.get("tool_hotkeys").and_then(|v| v.as_object()) {
        let mut m = crate::tools::default_tool_hotkeys();
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                m.insert(k.clone(), s.to_string());
            }
        }
        st.tool_hotkeys = m;
    }

    let geo = root.get("window_geometry").cloned().unwrap_or(Value::Null);
    st.window_frame = WindowFrame {
        monitor: String::new(),
        x: as_i32_or(&geo, "x", 100),
        y: as_i32_or(&geo, "y", 80),
        width: u_or(&geo, "width", 1040),
        height: u_or(&geo, "height", 660),
        edge: s(root, "dock_edge").unwrap_or_default(),
        collapsed: false,
    };

    Config { version: 2, settings: st, groups, items }
}

/// 将内部模型写回 config.json，保留未知字段
fn merge_into_json(root: &mut Value, cfg: &Config) {
    if !root.is_object() {
        *root = Value::Object(Map::new());
    }
    // 以原有分类/项目对象为基础合并受管字段，保留 icon 与未识别的扩展字段不被整包保存抹掉
    let obj = root.as_object_mut().unwrap();
    let collect_by_id = |key: &str| -> std::collections::HashMap<String, Map<String, Value>> {
        obj.get(key).and_then(|v| v.as_array()).into_iter().flatten()
            .filter_map(|v| Some((v.get("id")?.as_str()?.to_string(), v.as_object()?.clone())))
            .collect()
    };
    let old_cats = collect_by_id("categories");
    let old_apps = collect_by_id("apps");

    let mut cats = Vec::new();
    for g in &cfg.groups {
        let mut o = old_cats.get(&g.id).cloned().unwrap_or_default();
        o.insert("id".into(), Value::String(g.id.clone()));
        o.insert("name".into(), Value::String(g.name.clone()));
        o.insert("sort_order".into(), Value::from(g.order));
        o.entry("visible").or_insert(Value::Bool(true));
        cats.push(Value::Object(o));
    }
    obj.insert("categories".into(), Value::Array(cats));

    // 使用次数与最近使用时间是单调递增统计：普通整包保存不得用内存旧值覆盖其它窗口刚写入的新统计
    let mut disk_stats = std::collections::HashMap::new();
    for (id, a) in &old_apps {
        let ec = a.get("exec_count").and_then(|x| x.as_u64()).unwrap_or(0);
        let lu = a.get("last_executed").and_then(|x| x.as_u64()).unwrap_or(0);
        disk_stats.insert(id.clone(), (ec, lu));
    }
    let mut apps = Vec::new();
    for it in &cfg.items {
        let (disk_ec, disk_lu) = disk_stats.get(&it.id).copied().unwrap_or((0, 0));
        let mut o = old_apps.get(&it.id).cloned().unwrap_or_default();
        o.insert("icon".into(), Value::String(it.icon.clone()));
        o.insert("id".into(), Value::String(it.id.clone()));
        o.insert("category_id".into(), Value::String(it.group_id.clone()));
        o.insert("name".into(), Value::String(it.name.clone()));
        o.insert("kind".into(), Value::String(it.kind.clone()));
        let is_url = it.kind == "url" || it.path.starts_with("http://") || it.path.starts_with("https://");
        o.insert("path".into(), if is_url { Value::Null } else { Value::String(it.path.clone()) });
        o.insert("web_url".into(), if is_url { Value::String(it.path.clone()) } else { Value::Null });
        o.insert("args".into(), split_words(&it.args));
        o.insert("pinned".into(), Value::Bool(it.pinned));
        o.insert("exec_count".into(), Value::from((it.use_count as u64).max(disk_ec)));
        o.insert("last_executed".into(), Value::from(it.last_used.max(disk_lu)));
        o.insert("flow_ids".into(), Value::Array(it.flow_ids.iter().map(|s| Value::String(s.clone())).collect()));
        o.insert("description".into(), Value::String(it.info.clone()));
        o.insert("keywords".into(), split_words(&it.keywords));
        apps.push(Value::Object(o));
    }
    obj.insert("apps".into(), Value::Array(apps));

    obj.insert("theme".into(), Value::String(cfg.settings.theme.clone()));
    obj.insert("skin".into(), Value::String(cfg.settings.theme.clone()));
    obj.insert("icon_size".into(), Value::from(cfg.settings.icon_size));
    obj.insert("window_opacity".into(), Value::from((cfg.settings.opacity * 100.0).round() as u32));
    obj.insert("always_on_top".into(), Value::Bool(cfg.settings.always_on_top));
    obj.insert("auto_start".into(), Value::Bool(cfg.settings.launch_at_startup));
    obj.insert("edge_auto_hide".into(), Value::Bool(cfg.settings.auto_dock));
    obj.insert("start_minimized".into(), Value::Bool(cfg.settings.minimize_on_start));
    obj.insert("hide_on_launch_click".into(), Value::Bool(cfg.settings.hide_after_launch));
    obj.insert("hotkey".into(), if cfg.settings.hotkey.is_empty() { Value::Null } else { Value::String(cfg.settings.hotkey.clone()) });
    obj.insert("dock_edge".into(), if cfg.settings.window_frame.edge.is_empty() { Value::Null } else { Value::String(cfg.settings.window_frame.edge.clone()) });
    obj.insert("launcher_title".into(), Value::String("瞬启".into()));
    obj.insert("ball_enabled".into(), Value::Bool(cfg.settings.ball_enabled));
    obj.insert("ball_topmost".into(), Value::Bool(cfg.settings.ball_topmost));
    obj.insert("ball_x".into(), Value::from(cfg.settings.ball_x));
    obj.insert("ball_y".into(), Value::from(cfg.settings.ball_y));
    obj.insert("ball_size".into(), Value::from(cfg.settings.ball_size));
    obj.insert("clipboard_enabled".into(), Value::Bool(cfg.settings.clipboard_enabled));
    obj.insert("clip_auto_paste".into(), Value::Bool(cfg.settings.clip_auto_paste));
    obj.insert("tool_hotkeys".into(), serde_json::to_value(&cfg.settings.tool_hotkeys).unwrap_or(Value::Object(Map::new())));

    let mut geo = Map::new();
    geo.insert("x".into(), Value::from(cfg.settings.window_frame.x));
    geo.insert("y".into(), Value::from(cfg.settings.window_frame.y));
    geo.insert("width".into(), Value::from(cfg.settings.window_frame.width));
    geo.insert("height".into(), Value::from(cfg.settings.window_frame.height));
    obj.insert("window_geometry".into(), Value::Object(geo));
}

impl Config {
    pub fn load() -> Self {
        let path = config_path();
        match fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<Value>(&text) {
                Ok(root) => {
                    let cfg = from_json_value(&root);
                    if let Ok(mut guard) = RAW_ROOT.lock() {
                        *guard = root;
                    }
                    cfg
                }
                Err(_) => Self::default(),
            },
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self) -> Result<(), String> {
        let _guard = SAVE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let dir = data_dir();
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        // 始终以磁盘最新文件为底，避免其它线程刚写入的数据被旧内存覆盖
        let disk_root = fs::read_to_string(config_path())
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .filter(|v| v.is_object())
            .or_else(|| RAW_ROOT.lock().ok().map(|g| g.clone()))
            .unwrap_or_else(|| Value::Object(Map::new()));
        // 悬浮球坐标唯一写入方是 patch_ball_position；普通整包保存不得覆盖它
        let keep_ball = (
            disk_root.get("ball_x").and_then(|v| v.as_i64()),
            disk_root.get("ball_y").and_then(|v| v.as_i64()),
        );
        let mut root = disk_root;
        merge_into_json(&mut root, self);
        if let (Some(bx), Some(by)) = keep_ball {
            if let Some(obj) = root.as_object_mut() {
                obj.insert("ball_x".into(), Value::from(bx));
                obj.insert("ball_y".into(), Value::from(by));
            }
        }
        write_json_atomic(&dir, &root)?;
        if let Ok(mut guard) = RAW_ROOT.lock() {
            *guard = root;
        }
        Ok(())
    }

    /// 仅更新悬浮球坐标并立即原子写盘，不动分组、项目或其它设置
    pub fn patch_ball_position(x: i32, y: i32) -> Result<(), String> {
        let _guard = SAVE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let dir = data_dir();
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let mut root = fs::read_to_string(config_path())
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .filter(|v| v.is_object())
            .or_else(|| RAW_ROOT.lock().ok().map(|g| g.clone()))
            .unwrap_or_else(|| Value::Object(Map::new()));
        if let Some(obj) = root.as_object_mut() {
            obj.insert("ball_x".into(), Value::from(x));
            obj.insert("ball_y".into(), Value::from(y));
        }
        write_json_atomic(&dir, &root)?;
        if let Ok(mut guard) = RAW_ROOT.lock() {
            if let Some(obj) = guard.as_object_mut() {
                obj.insert("ball_x".into(), Value::from(x));
                obj.insert("ball_y".into(), Value::from(y));
            }
        }
        Ok(())
    }

    /// 原子累加某项目的使用次数并记录最近使用时间（毫秒），立即写盘并保留该项目其它字段
    pub fn record_usage(item_id: &str) -> Result<Option<(u32, u64)>, String> {
        if item_id.is_empty() {
            return Ok(None);
        }
        let _guard = SAVE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let dir = data_dir();
        let mut root = match fs::read_to_string(config_path()) {
            Ok(text) => serde_json::from_str::<Value>(&text).ok(),
            Err(_) => None,
        }.unwrap_or(Value::Null);
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let Some(stats) = bump_usage_in_root(&mut root, item_id, now_ms) else {
            return Ok(None);
        };
        if !dir.exists() {
            fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        }
        write_json_atomic(&dir, &root)?;
        if let Ok(mut guard) = RAW_ROOT.lock() {
            *guard = root;
        }
        Ok(Some(stats))
    }
}

/// 在 JSON 根上原地累加 exec_count、刷新 last_executed；同毫秒内连续点击也保证 last_executed 严格递增
fn bump_usage_in_root(root: &mut Value, item_id: &str, now_ms: u64) -> Option<(u32, u64)> {
    let apps = root.get_mut("apps").and_then(|v| v.as_array_mut())?;
    for app in apps.iter_mut() {
        if app.get("id").and_then(|x| x.as_str()) != Some(item_id) {
            continue;
        }
        let old_ec = app.get("exec_count").and_then(|x| x.as_u64()).unwrap_or(0);
        let old_lu = app.get("last_executed").and_then(|x| x.as_u64()).unwrap_or(0);
        let new_ec = (old_ec.saturating_add(1)).min(u32::MAX as u64);
        let new_lu = now_ms.max(old_lu.saturating_add(1));
        if let Some(obj) = app.as_object_mut() {
            obj.insert("exec_count".into(), Value::from(new_ec));
            obj.insert("last_executed".into(), Value::from(new_lu));
        }
        return Some((new_ec as u32, new_lu));
    }
    None
}

/// 使用进程内唯一临时文件 + 原子重命名，杜绝并发写同一个 .tmp 导致的 rename 失败
fn write_json_atomic(dir: &Path, root: &Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(root).map_err(|e| e.to_string())?;
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!("config.json.{}.{}.tmp", std::process::id(), seq));
    fs::write(&tmp, text).map_err(|e| e.to_string())?;
    fs::rename(&tmp, dir.join("config.json")).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        e.to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_roundtrip_preserves_fields() {
        let sample = r#"{
          "categories": [{"id":"default","name":"默认","color":null,"sort_order":0,"visible":true,"password":null}],
          "apps": [
            {"id":"a1","category_id":"default","name":"工作台","web_url":"https://example.com","path":null,"args":[],"pinned":true,"exec_count":3,"description":"办公","keywords":["gzt","gw"]},
            {"id":"a2","category_id":"default","name":"记事本","path":"C://Windows//notepad.exe","web_url":null,"args":["/A"],"pinned":false,"exec_count":1,"keywords":[]}
          ],
          "theme": "light",
          "window_geometry": {"x":604,"y":387,"width":1222,"height":823},
          "hotkey": null,
          "icon_size": 32,
          "window_opacity": 100,
          "ball_enabled": true,
          "ball_topmost": false,
          "ball_x": 1800,
          "ball_y": 420,
          "custom_unknown_field": "keep-me"
        }"#;
        let root: Value = serde_json::from_str(sample).unwrap();
        let cfg = from_json_value(&root);
        assert_eq!(cfg.groups.len(), 1);
        assert_eq!(cfg.groups[0].id, "default");
        assert_eq!(cfg.items.len(), 2);
        assert_eq!(cfg.items[0].kind, "url");
        assert_eq!(cfg.items[0].path, "https://example.com");
        assert_eq!(cfg.items[0].pinned, true);
        assert_eq!(cfg.items[0].use_count, 3);
        assert_eq!(cfg.items[1].args, "/A");
        assert_eq!(cfg.settings.theme, "light");
        assert_eq!(cfg.settings.icon_size, 32);
        assert_eq!(cfg.settings.window_frame.width, 1222);
        assert_eq!(cfg.settings.ball_enabled, true);
        assert_eq!(cfg.settings.ball_topmost, false);
        assert_eq!(cfg.settings.ball_x, 1800);
        assert_eq!(cfg.settings.ball_y, 420);
        let mut out = root.clone();
        merge_into_json(&mut out, &cfg);
        assert_eq!(out["custom_unknown_field"], "keep-me");
        assert_eq!(out["apps"][0]["web_url"], "https://example.com");
        assert_eq!(out["apps"][1]["args"][0], "/A");
        assert_eq!(out["window_geometry"]["width"], 1222);
        assert_eq!(out["theme"], "light");
        assert_eq!(out["launcher_title"], "瞬启");
        assert_eq!(out["categories"][0]["color"], Value::Null);
        assert_eq!(out["categories"][0]["password"], Value::Null);
        assert_eq!(out["apps"][0]["icon"], "");
        let mut direct = serde_json::json!({
            "categories": [{"id":"default","name":"默认","color":"#123456","sort_order":0}],
            "apps": [{"id":"c1","category_id":"default","name":"C","path":"D:\\c.exe","icon":"D:\\c.ico","app_custom":7}]
        });
        let parsed = from_json_value(&direct);
        merge_into_json(&mut direct, &parsed);
        assert_eq!(direct["apps"][0]["icon"], "D:\\c.ico");
        assert_eq!(direct["apps"][0]["app_custom"], 7);
        assert_eq!(direct["categories"][0]["color"], "#123456");
    }

    #[test]
    fn concurrent_atomic_writes_never_collide() {
        let dir = std::env::temp_dir().join(format!("shunqi_cfg_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let mut handles = Vec::new();
        for t in 0..4u32 {
            let d = dir.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..10u32 {
                    let v = serde_json::json!({"t": t, "i": i});
                    write_json_atomic(&d, &v).unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let final_text = fs::read_to_string(dir.join("config.json")).unwrap();
        let _: Value = serde_json::from_str(&final_text).unwrap();
        // 不应残留临时文件
        let leftovers = fs::read_dir(&dir).unwrap().filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp")).count();
        assert_eq!(leftovers, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn usage_stats_bump_and_merge_preserve_latest_disk_values() {
        let mut root: Value = serde_json::from_str(r#"{
          "categories":[{"id":"default","name":"默认","sort_order":0}],
          "apps":[{"id":"a1","category_id":"g2","name":"工作台","web_url":"https://example.com","exec_count":4,"last_executed":1000,"custom_keep":1}]
        }"#).unwrap();

        assert_eq!(bump_usage_in_root(&mut root, "missing", 2000), None);
        assert_eq!(bump_usage_in_root(&mut root, "a1", 2000), Some((5, 2000)));
        // 同一毫秒内再次启动，last_executed 仍严格递增，保证最近前 10 顺序稳定
        assert_eq!(bump_usage_in_root(&mut root, "a1", 2000), Some((6, 2001)));
        assert_eq!(root["apps"][0]["custom_keep"], 1);

        // 模拟主窗口持有旧快照（use_count=4, last_used=0），整包保存不能把磁盘上的 6/2001 回退掉
        let mut stale_cfg = from_json_value(&serde_json::json!({
          "categories":[{"id":"default","name":"默认","sort_order":0}],
          "apps":[{"id":"a1","category_id":"default","name":"工作台","web_url":"https://example.com","exec_count":4}]
        }));
        stale_cfg.items[0].use_count = 4;
        stale_cfg.items[0].last_used = 0;
        merge_into_json(&mut root, &stale_cfg);
        assert_eq!(root["apps"][0]["exec_count"], 6);
        assert_eq!(root["apps"][0]["last_executed"], 2001);

        // 重新加载能读回 last_executed 与跨分组归属
        let reloaded = from_json_value(&root);
        assert_eq!(reloaded.items[0].use_count, 6);
        assert_eq!(reloaded.items[0].last_used, 2001);
        assert_eq!(reloaded.items[0].group_id, "default");
    }
}
