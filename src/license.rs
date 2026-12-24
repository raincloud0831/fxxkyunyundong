//! 客户端激活状态、防回拨与实名水印信息管理。

use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use crate::activation::{self, ActivationError, ActivationErrorKind};

pub const PROFILE_FIELDS: [&str; 5] = ["name", "student_id", "school", "class_name", "major"];
const PROFILE_LABELS: [(&str, &str, usize); 5] = [
    ("name", "姓名", 20),
    ("student_id", "学号", 24),
    ("school", "学校", 32),
    ("class_name", "班级", 36),
    ("major", "专业", 32),
];
const CLOCK_ROLLBACK_TOLERANCE: i64 = 300;
const STATE_WRITE_INTERVAL: i64 = 30;

fn field_limit(key: &str) -> usize {
    PROFILE_LABELS.iter().find(|(k, _, _)| *k == key).map(|(_, _, l)| *l).unwrap_or(32)
}

fn field_label(key: &str) -> &'static str {
    PROFILE_LABELS.iter().find(|(k, _, _)| *k == key).map(|(_, l, _)| *l).unwrap_or("字段")
}

fn has_bad_char(ch: char) -> bool {
    (ch as u32) < 32 || ('\u{202a}'..='\u{202e}').contains(&ch)
}

pub fn normalize_profile(raw: &Value) -> Result<HashMap<String, String>, ActivationError> {
    let Some(obj) = raw.as_object() else {
        return Err(ActivationError::new(
            ActivationErrorKind::Format,
            "请完整填写使用人信息（姓名、学号、学校、班级、专业）",
        ));
    };
    let mut result = HashMap::new();
    for key in PROFILE_FIELDS {
        let text = obj
            .get(key)
            .map(|v| match v {
                Value::Null => String::new(),
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default();
        let text: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if text.is_empty() {
            return Err(ActivationError::new(
                ActivationErrorKind::Format,
                format!("请填写{}，用于全界面防扩散水印", field_label(key)),
            ));
        }
        if text.chars().count() > field_limit(key) {
            return Err(ActivationError::new(
                ActivationErrorKind::Format,
                format!("{}不能超过 {} 个字符", field_label(key), field_limit(key)),
            ));
        }
        if text.chars().any(has_bad_char) {
            return Err(ActivationError::new(
                ActivationErrorKind::Format,
                format!("{}包含不支持的字符", field_label(key)),
            ));
        }
        result.insert(key.to_string(), text);
    }
    Ok(result)
}

fn clean_text(value: Option<&Value>, limit: usize, fallback: &str) -> String {
    let raw = match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    };
    let mut text: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    text = text.chars().filter(|c| !has_bad_char(*c)).collect();
    if text.is_empty() {
        text = fallback.to_string();
    }
    if text.chars().count() > limit {
        let keep = limit.saturating_sub(1).max(1);
        text = format!("{}…", text.chars().take(keep).collect::<String>());
    }
    text
}

fn pick_str<'a>(data: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    for key in keys {
        if let Some(v) = data.get(*key) {
            if !v.is_null() {
                let s = v.as_str().map(|x| x.to_string()).unwrap_or_else(|| v.to_string());
                if !s.trim().is_empty() {
                    return Some(v);
                }
            }
        }
    }
    None
}

/// 从原登录接口返回的学生信息中提取水印资料，不修改登录请求或响应。
/// 水印分四行显示：姓名·学号 / 学校 / 班级 / 专业；班级与专业分开保存，
/// 避免拼成一行后被长度上限截断。
pub fn profile_from_session(session: &Value) -> Result<HashMap<String, String>, ActivationError> {
    let data = session;
    let name = pick_str(data, &["realName", "nickName", "user", "studentId"]);
    let student_id = pick_str(data, &["studentId", "user"]);
    let school = pick_str(data, &["school", "schoolName", "school_name"]);
    let clean = |v: Option<&Value>| -> String {
        let raw = v
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        raw
    };
    let major = clean(data.get("major"));
    let class_name = clean(data.get("className").or_else(|| data.get("class_name")));
    let faculty = data.get("faculty").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    // 专业缺失时退回学院名（与原逻辑一致）；班级缺失就用「未提供」，不再与专业拼行。
    let major_text = if !major.is_empty() { major } else { faculty };
    let profile = json!({
        "name": clean_text(name, 20, "未知用户"),
        "student_id": clean_text(student_id, 24, "未提供"),
        "school": clean_text(school, 32, "未提供"),
        "class_name": clean_text(Some(&Value::String(class_name)), 36, "未提供"),
        "major": clean_text(Some(&Value::String(major_text)), 32, "未提供"),
    });
    normalize_profile(&profile)
}

fn profile_to_json(profile: &Option<HashMap<String, String>>) -> Value {
    match profile {
        None => json!({}),
        Some(p) => {
            let mut obj = serde_json::Map::new();
            for key in PROFILE_FIELDS {
                obj.insert(key.to_string(), Value::String(p.get(key).cloned().unwrap_or_default()));
            }
            Value::Object(obj)
        }
    }
}

struct Inner {
    state_path: PathBuf,
    profile_path: PathBuf,
    profile: Option<HashMap<String, String>>,
    revision: u64,
    machine_code: Option<String>,
    last_state_write: i64,
    state_cache_raw: Vec<u8>,
    state_cache: Option<Value>,
    status_cache: Option<(i64, bool, Value)>,
}

pub struct LicenseManager {
    inner: Mutex<Inner>,
}

impl Inner {
    fn load_state(&mut self) -> (Option<Value>, &'static str) {
        let path = self.state_path.clone();
        if !path.is_file() {
            return (None, "missing");
        }
        let Ok(raw) = fs::read_to_string(&path) else {
            return (None, "corrupt");
        };
        let bytes = raw.as_bytes().to_vec();
        if bytes == self.state_cache_raw && self.state_cache.is_some() {
            return (self.state_cache.clone(), "");
        }
        let parsed = (|| -> Option<Value> {
            let wrapper: Value = serde_json::from_str(&raw).ok()?;
            let protected = wrapper.get("protected")?.as_str()?;
            if protected.is_empty() {
                return None;
            }
            let plain = crate::secure_store::unprotect(protected).ok()?;
            let state: Value = serde_json::from_str(&plain).ok()?;
            let token = state.get("token")?.as_str()?;
            if token.is_empty() {
                return None;
            }
            Some(state)
        })();
        match parsed {
            Some(state) => {
                self.state_cache_raw = bytes;
                self.state_cache = Some(state.clone());
                (Some(state), "")
            }
            None => {
                self.state_cache_raw = bytes;
                self.state_cache = None;
                (None, "corrupt")
            }
        }
    }

    fn save_state(&mut self, state: &Value) -> Result<(), String> {
        let plain = serde_json::to_string(state).map_err(|e| e.to_string())?;
        let protected = crate::secure_store::protect(&plain)?;
        let payload = json!({"version": 1, "protected": protected});
        let path = self.state_path.clone();
        crate::paths::write_json_atomic(&path, &payload, true).map_err(|e| e.to_string())?;
        // 写盘后清空缓存，下次按新内容重新加载
        self.state_cache_raw.clear();
        self.state_cache = None;
        self.last_state_write = activation::now_unix();
        Ok(())
    }
}

impl LicenseManager {
    pub fn new(data_dir: Option<PathBuf>) -> Self {
        let dir = data_dir.unwrap_or_else(crate::paths::data_dir);
        let _ = fs::create_dir_all(&dir);
        let state_path = dir.join("activation_state.json");
        let profile_path = dir.join("watermark_profile.json");
        let profile = Self::load_profile(&profile_path);
        let revision = if profile.is_some() { 1 } else { 0 };
        Self {
            inner: Mutex::new(Inner {
                state_path,
                profile_path,
                profile,
                revision,
                machine_code: None,
                last_state_write: 0,
                state_cache_raw: Vec::new(),
                state_cache: None,
                status_cache: None,
            }),
        }
    }

    pub fn set_machine_code(&self, code: &str) {
        if let Ok(mut g) = self.inner.lock() {
            g.machine_code = Some(code.to_string());
            g.status_cache = None;
        }
    }

    fn load_profile(path: &PathBuf) -> Option<HashMap<String, String>> {
        let raw = fs::read_to_string(path).ok()?;
        let value: Value = serde_json::from_str(&raw).ok()?;
        let inner = if value.get("profile").is_some() {
            value.get("profile")?.clone()
        } else {
            value
        };
        // 兼容旧版只有 major_class（专业+班级拼成一行）的水印资料：
        // 旧格式是「专业 班级」或「班级」，拆出专业，剩余部分当班级。
        let inner = if let Some(obj) = inner.as_object() {
            if !obj.contains_key("class_name") || !obj.contains_key("major") {
                let mut migrated = obj.clone();
                let legacy = obj
                    .get("major_class")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let (class_name, major) = if legacy.is_empty() {
                    ("未提供".to_string(), "未提供".to_string())
                } else if let Some((first, rest)) = legacy.split_once(' ') {
                    if rest.trim().is_empty() {
                        (legacy.clone(), "未提供".to_string())
                    } else {
                        (rest.trim().to_string(), first.trim().to_string())
                    }
                } else {
                    (legacy.clone(), "未提供".to_string())
                };
                migrated
                    .entry("class_name".to_string())
                    .or_insert(Value::String(class_name));
                migrated
                    .entry("major".to_string())
                    .or_insert(Value::String(major));
                Value::Object(migrated)
            } else {
                inner
            }
        } else {
            inner
        };
        normalize_profile(&inner).ok()
    }

    pub fn current_profile(&self) -> Option<HashMap<String, String>> {
        self.inner.lock().ok().and_then(|g| g.profile.clone())
    }

    pub fn revision(&self) -> u64 {
        self.inner.lock().map(|g| g.revision).unwrap_or(0)
    }

    pub fn machine_code(&self) -> String {
        if let Ok(mut g) = self.inner.lock() {
            if let Some(code) = &g.machine_code {
                return code.clone();
            }
            let code = activation::platform_machine_code();
            g.machine_code = Some(code.clone());
            return code;
        }
        activation::platform_machine_code()
    }

    /// 仅由桥接层在登录/恢复会话成功后调用，前端无法直接写入水印身份。
    pub fn update_profile_from_login(&self, session: &Value) -> Result<HashMap<String, String>, ActivationError> {
        let profile = profile_from_session(session)?;
        let mut g = self.inner.lock().map_err(|_| ActivationError::new(ActivationErrorKind::Format, "内部锁异常"))?;
        let payload = json!({
            "version": 1,
            "profile": profile_to_json(&Some(profile.clone())),
            "updated_at": activation::now_unix(),
        });
        crate::paths::write_json_atomic(&g.profile_path, &payload, true)
            .map_err(|e| ActivationError::new(ActivationErrorKind::Format, format!("保存水印资料失败：{e}")))?;
        g.profile = Some(profile.clone());
        g.revision += 1;
        g.status_cache = None;
        Ok(profile)
    }

    fn status_payload(
        &self,
        g: &Inner,
        activated: bool,
        reason: &str,
        expired: bool,
        issued_at: Option<i64>,
        expires_at: Option<i64>,
        remaining_seconds: i64,
    ) -> Value {
        let profile = profile_to_json(&g.profile);
        let complete = g.profile.is_some();
        let (qq_group, qq_group_url) = crate::paths::activation_settings();
        let days_left = if activated && remaining_seconds > 0 {
            (remaining_seconds + 86399) / 86400
        } else {
            0
        };
        let machine_code = g
            .machine_code
            .clone()
            .unwrap_or_default();
        json!({
            "activated": activated,
            "reason": reason,
            "expired": expired,
            "machine_code": machine_code,
            "profile": profile,
            "profile_complete": complete,
            "issued_at": issued_at,
            "expires_at": expires_at,
            "issued_at_text": crate::paths::format_unix_time(issued_at),
            "expires_at_text": crate::paths::format_unix_time(expires_at),
            "remaining_seconds": remaining_seconds.max(0),
            "days_left": days_left,
            "days_valid": activation::VALID_DAYS,
            "qq_group": qq_group,
            "qq_group_url": qq_group_url,
            "now": activation::now_unix(),
        })
    }

    pub fn status_at(&self, now: Option<i64>, persist: bool) -> Value {
        let current = now.unwrap_or_else(activation::now_unix);
        let mut g = match self.inner.lock() {
            Ok(g) => g,
            Err(_) => return json!({"activated": false, "reason": "内部锁异常"}),
        };
        // 性能：同一秒内重复查询直接复用，避免每次 RPC 都读盘/解密/验签
        if let Some((ts, cached_persist, value)) = &g.status_cache {
            if *ts == current && *cached_persist == persist {
                return value.clone();
            }
        }
        let machine_code = match &g.machine_code {
            Some(c) => c.clone(),
            None => {
                let c = activation::platform_machine_code();
                g.machine_code = Some(c.clone());
                c
            }
        };
        let (state, problem) = g.load_state();
        let Some(state) = state else {
            let reason = if problem == "corrupt" {
                "本机激活状态损坏，请重新输入激活码"
            } else {
                "当前设备尚未激活"
            };
            let out = self.status_payload(&g, false, reason, false, None, None, 0);
            g.status_cache = Some((current, persist, out.clone()));
            return out;
        };
        let last_seen = state.get("last_seen").and_then(|v| v.as_i64()).unwrap_or(0);
        let token = state.get("token").and_then(|v| v.as_str()).unwrap_or("");
        let result = if last_seen > current + CLOCK_ROLLBACK_TOLERANCE {
            Err(ActivationError::new(
                ActivationErrorKind::Clock,
                "检测到系统时间回退，请校准系统时间后重试",
            ))
        } else {
            activation::verify_token(token, &machine_code, Some(current))
        };
        let out = match result {
            Ok(info) => {
                if persist && current > last_seen + STATE_WRITE_INTERVAL {
                    let mut new_state = state.clone();
                    if let Some(obj) = new_state.as_object_mut() {
                        obj.insert("last_seen".into(), json!(current));
                    }
                    let _ = g.save_state(&new_state);
                }
                self.status_payload(
                    &g,
                    true,
                    "",
                    false,
                    Some(info.issued_at),
                    Some(info.expires_at),
                    info.remaining_seconds,
                )
            }
            Err(err) => match err.kind {
                ActivationErrorKind::Expired => self.status_payload(
                    &g,
                    false,
                    "激活已过期，请重新加群获取激活码",
                    true,
                    state.get("issued_at").and_then(|v| v.as_i64()).filter(|v| *v != 0),
                    state.get("expires_at").and_then(|v| v.as_i64()).filter(|v| *v != 0),
                    0,
                ),
                ActivationErrorKind::Signature => {
                    self.status_payload(&g, false, "本机激活状态无效，请重新输入激活码", false, None, None, 0)
                }
                ActivationErrorKind::DeviceMismatch => self.status_payload(
                    &g,
                    false,
                    "本机激活状态与设备不匹配，请重新激活",
                    false,
                    None,
                    None,
                    0,
                ),
                ActivationErrorKind::Clock => self.status_payload(&g, false, &err.message, false, None, None, 0),
                ActivationErrorKind::Format => self.status_payload(&g, false, &err.message, false, None, None, 0),
            },
        };
        g.status_cache = Some((current, persist, out.clone()));
        out
    }

    pub fn status(&self) -> Value {
        self.status_at(None, true)
    }

    /// 验证并保存激活状态。签名错误不写盘；到期时间以签发时间为准。
    pub fn activate_at(&self, token: &str, now: Option<i64>) -> Result<Value, ActivationError> {
        let current = now.unwrap_or_else(activation::now_unix);
        let mut g = self
            .inner
            .lock()
            .map_err(|_| ActivationError::new(ActivationErrorKind::Format, "内部锁异常"))?;
        let machine_code = match &g.machine_code {
            Some(c) => c.clone(),
            None => {
                let c = activation::platform_machine_code();
                g.machine_code = Some(c.clone());
                c
            }
        };
        let info = activation::verify_token(token, &machine_code, Some(current))?;
        let state = json!({
            "version": 1,
            "token": token.trim(),
            "machine_code": machine_code,
            "issued_at": info.issued_at,
            "expires_at": info.expires_at,
            "activated_at": current,
            "last_seen": current,
        });
        g.save_state(&state)
            .map_err(|e| ActivationError::new(ActivationErrorKind::Format, format!("保存激活状态失败：{e}")))?;
        g.status_cache = None;
        drop(g);
        Ok(self.status_at(Some(current), false))
    }

    pub fn activate(&self, token: &str) -> Result<Value, ActivationError> {
        self.activate_at(token, None)
    }
}

static LICENSE: OnceLock<LicenseManager> = OnceLock::new();

pub fn license() -> &'static LicenseManager {
    LICENSE.get_or_init(|| LicenseManager::new(None))
}

/// 未激活时的轨迹数量开关：每个跑区最多保存的轨迹条数；激活后自动解除限制（0 表示不限制）。
pub const UNACTIVATED_TRACK_LIMIT_PER_AREA: usize = 1;

/// 当前设备激活是否有效；用于未激活时的功能降级判断。
pub fn is_activated() -> bool {
    license()
        .status()
        .get("activated")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}
