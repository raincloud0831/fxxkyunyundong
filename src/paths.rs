//! 统一运行目录与外部配置读取。

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

pub const APP_NAME: &str = "FxxkYunYundong";

/// 可写数据根目录：优先 FXXK_DATA_DIR，其次 EXE 同目录（便携模式）。
pub fn app_data_root() -> PathBuf {
    if let Ok(raw) = env::var("FXXK_DATA_DIR") {
        let raw = raw.trim();
        if !raw.is_empty() {
            return PathBuf::from(raw);
        }
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.to_path_buf();
        }
    }
    PathBuf::from(".")
}

pub fn data_dir() -> PathBuf {
    let p = app_data_root().join("data");
    let _ = fs::create_dir_all(&p);
    p
}

/// 日志目录已并入数据目录：`data/logs`；旧版本根目录下的 `logs/` 自动迁移过来。
pub fn logs_dir() -> PathBuf {
    let p = data_dir().join("logs");
    let _ = fs::create_dir_all(&p);
    migrate_legacy_logs(&p);
    p
}

fn migrate_legacy_logs(new_dir: &Path) {
    use std::sync::Mutex;
    static LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let old_dir = app_data_root().join("logs");
    if old_dir == new_dir || !old_dir.is_dir() {
        return;
    }
    let Ok(entries) = fs::read_dir(&old_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let src = entry.path();
        if !src.is_file() {
            continue;
        }
        let name = entry.file_name();
        let dst = new_dir.join(&name);
        if !dst.exists() {
            if fs::rename(&src, &dst).is_err() {
                if fs::copy(&src, &dst).is_ok() {
                    let _ = fs::remove_file(&src);
                }
            }
        } else {
            let alt = new_dir.join(format!("legacy-{}", name.to_string_lossy()));
            if !alt.exists() {
                if fs::rename(&src, &alt).is_err() {
                    if fs::copy(&src, &alt).is_ok() {
                        let _ = fs::remove_file(&src);
                    }
                }
            }
        }
    }
    // 旧目录已清空时移除；还有无法迁移的内容则保留
    if fs::read_dir(&old_dir).map(|mut it| it.next().is_none()).unwrap_or(false) {
        let _ = fs::remove_dir(&old_dir);
    }
}

fn activation_settings_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(p) = env::var("FXXK_ACTIVATION_SETTINGS") {
        let p = p.trim();
        if !p.is_empty() {
            out.push(PathBuf::from(p));
        }
    }
    out.push(app_data_root().join("activation_settings.json"));
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            out.push(dir.join("activation_settings.json"));
        }
    }
    // 开发模式：项目根目录
    out.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("activation_settings.json"));
    out
}

fn safe_group_url(raw: &str) -> String {
    let url = raw.trim();
    let Some(rest) = url.strip_prefix("https://") else {
        return String::new();
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority
        .rsplit('@')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if host == "qm.qq.com" || host == "jq.qq.com" || host.ends_with(".qq.com") {
        url.to_string()
    } else {
        String::new()
    }
}

/// 从激活设置 JSON 取非空的 QQ 群号 / 加群链接。
fn settings_fields(v: &serde_json::Value) -> (Option<String>, Option<String>) {
    let pick = |key: &str| {
        v.get(key)
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    (pick("qq_group"), pick("qq_group_url"))
}

/// 激活页展示的 QQ 群信息。
pub fn activation_settings() -> (String, String) {
    // 编译期内嵌一份默认配置：单 EXE 分发时即使旁边没有 activation_settings.json 也能显示群号。
    let mut group = String::new();
    let mut url = String::new();
    let embedded = include_str!("../activation_settings.json").trim_start_matches('\u{feff}');
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(embedded) {
        let (g, u) = settings_fields(&v);
        if let Some(g) = g {
            group = g;
        }
        if let Some(u) = u {
            url = u;
        }
    }
    // 外部配置（数据目录 / EXE 同目录 / 开发目录）中非空的字段覆盖内嵌默认值。
    for path in activation_settings_candidates() {
        if !path.is_file() {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let raw = raw.trim_start_matches('\u{feff}');
        let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) else {
            continue;
        };
        let (g, u) = settings_fields(&v);
        if let Some(g) = g {
            group = g;
        }
        if let Some(u) = u {
            url = u;
        }
        break;
    }
    if let Ok(env_group) = env::var("FXXK_QQ_GROUP") {
        if !env_group.trim().is_empty() {
            group = env_group.trim().to_string();
        }
    }
    if let Ok(env_url) = env::var("FXXK_QQ_GROUP_URL") {
        if !env_url.trim().is_empty() {
            url = env_url.trim().to_string();
        }
    }
    group = group
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '-' || *c == '_')
        .take(24)
        .collect();
    (group, safe_group_url(&url))
}

/// 只按场地共享轨迹：去掉年级/性别前缀，保留南操场/北操场等场地名。
pub fn shared_area_name(ra_name: &str) -> String {
    let mut name = ra_name.trim().to_string();
    for prefix in [
        "大一女生跑", "大一男生跑", "大二女生跑", "大二男生跑", "大三女生跑", "大三男生跑",
        "大四女生跑", "大四男生跑",
    ] {
        if let Some(rest) = name.strip_prefix(prefix) {
            name = rest.to_string();
            break;
        }
    }
    let trimmed = name.trim_matches(|c: char| c == '-' || c == '—' || c == '_' || c == '：' || c == ':' || c == ' ');
    if trimmed.is_empty() {
        ra_name.trim().to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn check_path_part(name: &str, val: &str) -> Result<String, String> {
    let val = val.trim();
    if val.is_empty()
        || val == "."
        || val == ".."
        || val.contains('/')
        || val.contains('\\')
        || val.contains(':')
        || val.chars().any(|c| c.is_control())
    {
        return Err(format!("{name} 非法"));
    }
    Ok(val.to_string())
}

pub fn write_json_atomic(path: &Path, value: &serde_json::Value, pretty: bool) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let text = if pretty {
        serde_json::to_string_pretty(value).unwrap_or_default()
    } else {
        serde_json::to_string(value).unwrap_or_default()
    };
    let tmp = path.with_file_name(format!(
        "{}.{}.tmp",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("data"),
        std::process::id()
    ));
    fs::write(&tmp, text)?;
    match fs::rename(&tmp, path) {
        Ok(_) => Ok(()),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

pub fn now_string() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

pub fn today_string() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

pub fn format_unix_time(ts: Option<i64>) -> String {
    match ts {
        None | Some(0) => String::new(),
        Some(t) => {
            use chrono::TimeZone;
            match chrono::Local.timestamp_opt(t, 0) {
                chrono::LocalResult::Single(dt) => dt.format("%Y-%m-%d %H:%M").to_string(),
                _ => String::new(),
            }
        }
    }
}

pub fn is_safe_school_code(code: &str) -> bool {
    let c = code.trim();
    !c.is_empty()
        && c != "."
        && c != ".."
        && !c.contains('/')
        && !c.contains('\\')
        && !c.contains(':')
        && !c.chars().any(|ch| ch.is_control())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_activation_settings_has_qq_group() {
        let embedded = include_str!("../activation_settings.json").trim_start_matches('\u{feff}');
        let v: serde_json::Value = serde_json::from_str(embedded).expect("内嵌激活配置应为合法 JSON");
        let (group, url) = settings_fields(&v);
        assert_eq!(group.as_deref(), Some("1138978447"));
        assert_eq!(url, None);
    }

    #[test]
    fn empty_external_fields_do_not_override_embedded() {
        let v: serde_json::Value = serde_json::from_str(r#"{"qq_group":"","qq_group_url":""}"#).unwrap();
        assert_eq!(settings_fields(&v), (None, None));
    }
}
