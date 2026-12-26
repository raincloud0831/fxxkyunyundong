//! 学校列表缓存与设备 ID 工具。
//!
//! 卡顿修复要点：
//! - 联网刷新不持有缓存锁（只串行化刷新本身），界面/其他调用读缓存永远不被网络阻塞；
//! - 失败后 5 秒退避、成功后 15 秒节流；首次启动不阻塞界面，由后台线程刷新；
//! - 上游重号学校（同 schoolCode）保留为 `125`、`125-2` 本机别名，schoolId 仍发原值。

use crate::error::{AppError, AppResult};
use crate::upstream;
use crate::{log_info, log_warn};
use rand::RngCore;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const SCHOOL_REFRESH_MIN_INTERVAL_S: u64 = 15;
const SCHOOL_REFRESH_FAIL_BACKOFF_S: u64 = 5;

fn fallback_schools() -> Vec<(&'static str, Value)> {
    vec![
        (
            "106",
            json!({
                "schoolName": "滁州学院",
                "schoolUrl": "https://tiyu.chzu.edu.cn:8010/m-api",
                "schoolId": "106",
            }),
        ),
        (
            "125",
            json!({
                "schoolName": "安徽三联学院",
                "schoolUrl": "https://sports.aiyyd.com:8000/",
                "schoolId": "125",
            }),
        ),
    ]
}

struct SchoolCache {
    schools: HashMap<String, Value>,
    loaded: bool,
    last_refresh: String,
    last_error: String,
    summary: String,
    moved: Vec<String>,
    added: Vec<String>,
    removed: Vec<String>,
    refresh_last_mono: Option<Instant>,
    backoff_until: Option<Instant>,
}

fn cache_cell() -> &'static Mutex<SchoolCache> {
    static CELL: OnceLock<Mutex<SchoolCache>> = OnceLock::new();
    CELL.get_or_init(|| {
        let mut schools = HashMap::new();
        for (code, value) in fallback_schools() {
            schools.insert(code.to_string(), value);
        }
        Mutex::new(SchoolCache {
            schools,
            loaded: false,
            last_refresh: String::new(),
            last_error: String::new(),
            summary: String::new(),
            moved: Vec::new(),
            added: Vec::new(),
            removed: Vec::new(),
            refresh_last_mono: None,
            backoff_until: None,
        })
    })
}

fn refresh_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn override_path() -> PathBuf {
    crate::paths::data_dir().join("school_override.json")
}

fn extract_host(url: &str) -> String {
    let trimmed = url.trim();
    let after_scheme = match trimmed.find("://") {
        Some(idx) => &trimmed[idx + 3..],
        None => trimmed,
    };
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or("");
    // IPv6 形如 [::1]:8080：先取方括号内的 host
    if let Some(rest) = host_port.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            return rest[..end].to_ascii_lowercase();
        }
    }
    host_port
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// 过滤内网 / 保留地址 / 本机地址（校外访问不到）。
pub fn usable_school_url(url: &str) -> bool {
    let host = extract_host(url);
    if host.is_empty() || host == "localhost" {
        return false;
    }
    let private = host.starts_with("10.")
        || host.starts_with("127.")
        || host.starts_with("0.")
        || host.starts_with("169.254.")
        || host.starts_with("192.168.")
        || is_172_private(&host);
    !private
}

fn is_172_private(host: &str) -> bool {
    let Some(rest) = host.strip_prefix("172.") else {
        return false;
    };
    let octet: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    match octet.parse::<u32>() {
        Ok(n) => (16..=31).contains(&n),
        Err(_) => false,
    }
}

fn apply_school_overrides(cache: &mut HashMap<String, Value>) {
    let path = override_path();
    if !path.is_file() {
        return;
    }
    let overrides = match fs::read_to_string(&path)
        .map_err(|e| format!("读取失败：{e}"))
        .and_then(|raw| serde_json::from_str::<Value>(&raw).map_err(|e| format!("解析失败：{e}")))
    {
        Ok(v) => v,
        Err(e) => {
            log_warn!("[cache] 学校覆盖配置读取失败：{}", e);
            return;
        }
    };
    let Some(obj) = overrides.as_object() else {
        log_warn!("[cache] 学校覆盖配置必须是 {{编码或校名: {{...}}}} 的字典");
        return;
    };
    for (key, patch) in obj {
        let Some(patch_obj) = patch.as_object() else {
            continue;
        };
        let target_key = if cache.contains_key(key) {
            Some(key.clone())
        } else {
            cache
                .iter()
                .find(|(_, v)| v.get("schoolName").and_then(|s| s.as_str()) == Some(key.as_str()))
                .map(|(k, _)| k.clone())
        };
        let Some(target_key) = target_key else {
            log_warn!("[cache] 覆盖配置里的 {} 不在当前列表里，已忽略", key);
            continue;
        };
        let Some(target) = cache.get_mut(&target_key).and_then(|v| v.as_object_mut()) else {
            continue;
        };
        for field in ["schoolUrl", "schoolName", "schoolId"] {
            if let Some(s) = patch_obj.get(field).and_then(|v| v.as_str()) {
                if !s.trim().is_empty() {
                    target.insert(field.to_string(), json!(s.trim()));
                }
            }
        }
        log_info!(
            "[cache] 本地覆盖生效：{} -> {}",
            key,
            serde_json::to_string(&Value::Object(target.clone())).unwrap_or_default()
        );
    }
}

fn diff_school_cache(old: &HashMap<String, Value>, new: &HashMap<String, Value>) -> Value {
    let mut added: Vec<String> = new
        .keys()
        .filter(|k| !old.contains_key(*k))
        .cloned()
        .collect();
    let mut removed: Vec<String> = old
        .keys()
        .filter(|k| !new.contains_key(*k))
        .cloned()
        .collect();
    added.sort();
    removed.sort();
    let mut moved: Vec<String> = old
        .keys()
        .filter(|k| {
            new.get(*k)
                .map(|nv| {
                    old.get(*k).and_then(|ov| ov.get("schoolUrl"))
                        != nv.get("schoolUrl")
                })
                .unwrap_or(false)
        })
        .cloned()
        .collect();
    moved.sort();
    let summary = if old.is_empty() {
        format!("；首次装载 {} 所", new.len())
    } else {
        let mut parts: Vec<String> = Vec::new();
        if !added.is_empty() {
            parts.push(format!("新增 {} 所", added.len()));
        }
        if !removed.is_empty() {
            parts.push(format!("下线 {} 所", removed.len()));
        }
        if !moved.is_empty() {
            parts.push(format!("地址变更 {} 所", moved.len()));
            for c in moved.iter().take(10) {
                let from = old
                    .get(c)
                    .and_then(|v| v.get("schoolUrl"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let to = new
                    .get(c)
                    .and_then(|v| v.get("schoolUrl"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                log_warn!("[cache] 学校 {} 地址变更 {} → {}", c, from, to);
            }
        }
        if parts.is_empty() {
            "；无变化".to_string()
        } else {
            format!("；{}", parts.join("，"))
        }
    };
    json!({
        "added": added,
        "removed": removed,
        "moved": moved,
        "summary": summary,
    })
}

fn throttled_response(cache: &SchoolCache) -> Value {
    json!({
        "skipped": true,
        "throttled": true,
        "kept": cache.schools.len(),
        "added": cache.added,
        "removed": cache.removed,
        "moved": cache.moved,
        "summary": cache.summary,
    })
}

fn should_throttle(cache: &SchoolCache, force: bool, now: Instant) -> bool {
    if force {
        return false;
    }
    if cache.backoff_until.map(|t| now < t).unwrap_or(false) {
        return true;
    }
    if cache.loaded {
        if let Some(last) = cache.refresh_last_mono {
            if now.duration_since(last) < Duration::from_secs(SCHOOL_REFRESH_MIN_INTERVAL_S) {
                return true;
            }
        }
    }
    false
}

fn normalize_online(schools: &[Value]) -> HashMap<String, Value> {
    let mut order: Vec<String> = Vec::new();
    let mut grouped: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for item in schools {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let code = obj
            .get("schoolCode")
            .map(|v| match v {
                Value::String(s) => s.trim().to_string(),
                Value::Number(n) => n.to_string(),
                _ => String::new(),
            })
            .unwrap_or_default();
        let url = obj
            .get("schoolUrl")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let name = obj
            .get("schoolName")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if code.is_empty() || url.is_empty() {
            continue;
        }
        if !grouped.contains_key(&code) {
            order.push(code.clone());
        }
        grouped.entry(code).or_default().push((name, url));
    }
    let mut online: HashMap<String, Value> = HashMap::new();
    for code in order {
        let Some(items) = grouped.remove(&code) else {
            continue;
        };
        let mut usable: Vec<(String, String)> = Vec::new();
        let mut private: Vec<(String, String)> = Vec::new();
        for (name, url) in items {
            if usable_school_url(&url) {
                usable.push((name, url));
            } else {
                private.push((name, url));
            }
        }
        usable.extend(private);
        for (idx, (name, url)) in usable.into_iter().enumerate() {
            let local_code = if idx == 0 {
                code.clone()
            } else {
                format!("{}-{}", code, idx + 1)
            };
            if idx > 0 {
                log_warn!(
                    "[cache] 学校编码 {} 重号：{}（{}）挂到本机别名 {}，上游 schoolId 仍为 {}",
                    code,
                    name,
                    url,
                    local_code,
                    code
                );
            }
            online.insert(
                local_code,
                json!({
                    "schoolName": name,
                    "schoolUrl": url,
                    "schoolId": code,
                }),
            );
        }
    }
    online
}

/// 刷新学校缓存，返回变更摘要。可能联网，调用方应在后台线程执行。
pub fn refresh_school_cache(force: bool) -> Value {
    {
        let cache = cache_cell().lock().unwrap_or_else(|e| e.into_inner());
        if should_throttle(&cache, force, Instant::now()) {
            return throttled_response(&cache);
        }
    }
    let _refresh_guard = refresh_lock().lock().unwrap_or_else(|e| e.into_inner());
    {
        let mut cache = cache_cell().lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if should_throttle(&cache, force, now) {
            return throttled_response(&cache);
        }
        cache.refresh_last_mono = Some(now);
    }

    // 联网阶段绝不持有缓存锁
    let temp_uuid = gen_device_id();
    let device_name = upstream::have_device_name();
    let mut schools: Vec<Value> = Vec::new();
    for attempt in 1..=3 {
        schools = upstream::list_schools(&temp_uuid, &device_name);
        if !schools.is_empty() {
            break;
        }
        log_warn!(
            "[cache] 学校列表第 {} 次拉取为空，{:.1} 秒后重试",
            attempt,
            0.8 * attempt as f64
        );
        std::thread::sleep(Duration::from_secs_f64(0.8 * attempt as f64));
    }
    if schools.is_empty() {
        let mut cache = cache_cell().lock().unwrap_or_else(|e| e.into_inner());
        cache.backoff_until = Some(Instant::now() + Duration::from_secs(SCHOOL_REFRESH_FAIL_BACKOFF_S));
        cache.last_error = format!("{} 上游返回空列表，已保留旧缓存", crate::paths::now_string());
        log_warn!(
            "[cache] 学校列表返回空，跳过本轮覆盖（当前仍用 {} 所）",
            cache.schools.len()
        );
        return json!({
            "skipped": true,
            "kept": cache.schools.len(),
            "added": [],
            "removed": [],
            "moved": [],
            "summary": cache.summary,
        });
    }

    let online = normalize_online(&schools);
    if online.is_empty() {
        let mut cache = cache_cell().lock().unwrap_or_else(|e| e.into_inner());
        cache.last_error = format!(
            "{} 上游列表里没有任何带 schoolUrl 的记录，已保留旧缓存",
            crate::paths::now_string()
        );
        log_warn!(
            "[cache] {}（当前仍用 {} 所）",
            cache.last_error,
            cache.schools.len()
        );
        return json!({
            "skipped": true,
            "kept": cache.schools.len(),
            "added": [],
            "removed": [],
            "moved": [],
            "summary": cache.summary,
        });
    }

    let mut new_cache: HashMap<String, Value> = HashMap::new();
    for (code, value) in fallback_schools() {
        new_cache.insert(code.to_string(), value);
    }
    let online_count = online.len();
    for (code, value) in online {
        new_cache.insert(code, value);
    }
    apply_school_overrides(&mut new_cache);

    let mut cache = cache_cell().lock().unwrap_or_else(|e| e.into_inner());
    let diff = diff_school_cache(&cache.schools, &new_cache);
    cache.schools = new_cache;
    cache.loaded = true;
    cache.last_refresh = crate::paths::now_string();
    cache.last_error.clear();
    cache.summary = diff
        .get("summary")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    cache.moved = diff
        .get("moved")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default();
    cache.added = diff
        .get("added")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default();
    cache.removed = diff
        .get("removed")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default();
    let total = cache.schools.len();
    let summary = diff
        .get("summary")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    log_info!(
        "[cache] 学校缓存刷新完成，共 {} 所（在线 {} 所）{}",
        total,
        online_count,
        summary
    );
    drop(cache);
    diff
}

pub fn school_cache_status() -> Value {
    let cache = cache_cell().lock().unwrap_or_else(|e| e.into_inner());
    json!({
        "count": cache.schools.len(),
        "loaded": cache.loaded,
        "last_refresh": cache.last_refresh,
        "last_error": cache.last_error,
        "summary": cache.summary,
        "moved": cache.moved,
        "added": cache.added,
        "removed": cache.removed,
        "refresh_seconds": SCHOOL_REFRESH_MIN_INTERVAL_S,
    })
}

pub fn get_school_info(school_code: &str) -> Option<Value> {
    let cache = cache_cell().lock().unwrap_or_else(|e| e.into_inner());
    cache.schools.get(school_code.trim()).cloned()
}

pub fn school_upstream_id(school_code: &str) -> String {
    let code = school_code.trim();
    let info = get_school_info(code);
    info.and_then(|v| v.get("schoolId").and_then(|s| s.as_str()).map(|s| s.to_string()))
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| code.to_string())
}

fn school_code_sort_key(code: &str) -> (i64, i64, String) {
    let text = code.trim();
    let (head, tail) = match text.split_once('-') {
        Some((h, t)) => (h, t),
        None => (text, ""),
    };
    let num = head.parse::<i64>().unwrap_or(1_000_000_000);
    let sub = if !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()) {
        tail.parse::<i64>().unwrap_or(0)
    } else {
        0
    };
    (num, sub, text.to_string())
}

pub fn get_all_school_names() -> Vec<Value> {
    let cache = cache_cell().lock().unwrap_or_else(|e| e.into_inner());
    let mut rows: Vec<Value> = cache
        .schools
        .iter()
        .map(|(code, v)| {
            let school_id = v
                .get("schoolId")
                .and_then(|s| s.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(code.as_str())
                .to_string();
            json!({
                "schoolName": v.get("schoolName").and_then(|s| s.as_str()).unwrap_or(""),
                "schoolCode": code,
                "schoolId": school_id,
                "alias": school_id != *code,
            })
        })
        .collect();
    rows.sort_by(|a, b| {
        let ca = a.get("schoolCode").and_then(|v| v.as_str()).unwrap_or("");
        let cb = b.get("schoolCode").and_then(|v| v.as_str()).unwrap_or("");
        school_code_sort_key(ca).cmp(&school_code_sort_key(cb))
    });
    rows
}

pub fn resolve_school_url(school_code: &str) -> AppResult<String> {
    let code = school_code.trim();
    if let Some(info) = get_school_info(code) {
        if let Some(url) = info.get("schoolUrl").and_then(|v| v.as_str()) {
            if !url.is_empty() {
                return Ok(url.to_string());
            }
        }
    }
    refresh_school_cache(true);
    if let Some(info) = get_school_info(code) {
        if let Some(url) = info.get("schoolUrl").and_then(|v| v.as_str()) {
            if !url.is_empty() {
                return Ok(url.to_string());
            }
        }
    }
    Err(AppError::new(format!("学校编码 {} 不存在", school_code)))
}

pub fn api_list_schools() -> Value {
    let diff = refresh_school_cache(false);
    json!({
        "schools": get_all_school_names(),
        "cache": diff,
    })
}

// ── 设备 / token 校验 ──────────────────────────────────────────────

/// 生成随机设备 ID：16 位随机十六进制串的 SHA-256（64 位 hex）。
pub fn gen_device_id() -> String {
    loop {
        let mut bytes = [0u8; 8];
        rand::thread_rng().fill_bytes(&mut bytes);
        let mut android_id = String::with_capacity(16);
        for b in bytes {
            android_id.push_str(&format!("{:02x}", b));
        }
        if android_id != "9774d56d682e549c" {
            let digest = Sha256::digest(android_id.as_bytes());
            return hex::encode(digest);
        }
    }
}

pub fn normalize_device_id(value: &str) -> AppResult<String> {
    let text = value.trim();
    if text.is_empty() {
        return Ok(String::new());
    }
    let valid = text.len() == 64 && text.chars().all(|c| c.is_ascii_hexdigit());
    if !valid {
        let hint = if text.len() == 32 {
            "（这是 32 位，看起来像 md5）".to_string()
        } else {
            format!("（收到 {} 位）", text.len())
        };
        return Err(AppError::new(format!(
            "设备 ID 格式不对：应为 64 位十六进制 0-9a-f{}",
            hint
        )));
    }
    Ok(text.to_ascii_lowercase())
}

pub fn is_valid_token(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (i, b) in bytes.iter().enumerate() {
        let is_dash_pos = matches!(i, 8 | 13 | 18 | 23);
        if is_dash_pos {
            if *b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

/// 与界面显示相关的当前会话学校（用于 stale 提示），不保存敏感信息。
pub struct SessionMark {
    pub code: String,
    pub stale: String,
}

fn session_mark() -> &'static Mutex<SessionMark> {
    static MARK: OnceLock<Mutex<SessionMark>> = OnceLock::new();
    MARK.get_or_init(|| {
        Mutex::new(SessionMark {
            code: String::new(),
            stale: String::new(),
        })
    })
}

pub fn session_code() -> String {
    session_mark()
        .lock()
        .map(|g| g.code.clone())
        .unwrap_or_default()
}

pub fn session_stale() -> String {
    session_mark()
        .lock()
        .map(|g| g.stale.clone())
        .unwrap_or_default()
}

pub fn clear_school_stale(code: &str) {
    if let Ok(mut g) = session_mark().lock() {
        g.code = code.trim().to_string();
        g.stale.clear();
    }
}

pub fn note_school_change(cache: &Value) {
    let code = session_code();
    if code.is_empty() {
        return;
    }
    let moved = cache
        .get("cache")
        .and_then(|c| c.get("moved"))
        .or_else(|| cache.get("moved"))
        .and_then(|v| v.as_array());
    let Some(moved) = moved else {
        return;
    };
    if moved.iter().any(|v| v.as_str() == Some(code.as_str())) {
        let stale = format!("学校 {} 的接口地址已变更", code);
        log_warn!("[bridge] {}", stale);
        if let Ok(mut g) = session_mark().lock() {
            g.stale = stale;
        }
    }
}

/// 调试用：查看缓存内学校数。
#[allow(dead_code)]
pub fn cached_school_count() -> usize {
    cache_cell()
        .lock()
        .map(|g| g.schools.len())
        .unwrap_or(0)
}

#[allow(dead_code)]
pub fn cached_school_codes() -> Vec<String> {
    let cache = cache_cell().lock().unwrap_or_else(|e| e.into_inner());
    let mut keys: Vec<String> = cache.schools.keys().cloned().collect();
    keys.sort();
    keys
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_school_code_keeps_both_schools() {
        // 125 同时对应安徽三联学院与安徽农业大学：不能再把安徽农业大学剔除，
        // 第 2 条挂本机别名 125-2，两条的协议 schoolId 都保持 125。
        let schools = vec![
            json!({"schoolCode": "125", "schoolName": "安徽三联学院", "schoolUrl": "https://sports.aiyyd.com:8000/"}),
            json!({"schoolCode": "125", "schoolName": "安徽农业大学", "schoolUrl": "http://192.168.5.134:8080/"}),
        ];
        let online = normalize_online(&schools);
        assert_eq!(online.len(), 2, "重号学校应全部保留而不是覆盖/剔除");
        assert_eq!(online["125"]["schoolName"], "安徽三联学院");
        assert_eq!(online["125"]["schoolId"], "125");
        assert_eq!(online["125-2"]["schoolName"], "安徽农业大学");
        assert_eq!(online["125-2"]["schoolId"], "125");
        assert_eq!(
            online["125-2"]["schoolUrl"],
            "http://192.168.5.134:8080/"
        );
    }

    #[test]
    fn private_url_school_gets_alias_even_when_listed_first() {
        let schools = vec![
            json!({"schoolCode": "125", "schoolName": "安徽农业大学", "schoolUrl": "http://192.168.5.134:8080/"}),
            json!({"schoolCode": "125", "schoolName": "安徽三联学院", "schoolUrl": "https://sports.aiyyd.com:8000/"}),
        ];
        let online = normalize_online(&schools);
        assert_eq!(online["125"]["schoolName"], "安徽三联学院");
        assert_eq!(online["125-2"]["schoolName"], "安徽农业大学");
        assert_eq!(online["125-2"]["schoolId"], "125");
    }
}
