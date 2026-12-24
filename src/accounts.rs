//! 单账号本机会话：token 与可选密码分别用 Windows DPAPI 加密。

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

const PROFILE_KEYS: [&str; 9] = [
    "realName", "nickName", "studentId", "school", "campus", "faculty", "major", "className", "sex",
];

fn accounts_path() -> PathBuf {
    crate::paths::data_dir().join("accounts.json")
}

pub fn account_id(session: &Value) -> String {
    let raw = format!(
        "{}\0{}",
        session.get("school_code").and_then(|v| v.as_str()).unwrap_or("").trim(),
        session.get("user").and_then(|v| v.as_str()).unwrap_or("").trim()
    );
    let digest = Sha256::digest(raw.as_bytes());
    hex::encode(digest)[..20].to_string()
}

fn random_device_id() -> String {
    use rand::RngCore;
    let mut buf = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(Sha256::digest(buf))
}

fn read_rows(path: &PathBuf) -> Vec<Value> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let rows = value
        .get("accounts")
        .and_then(|v| v.as_array())
        .cloned()
        .or_else(|| value.as_array().cloned())
        .unwrap_or_default();
    rows.into_iter()
        .filter(|r| r.is_object() && r.get("id").and_then(|v| v.as_str()).map(|s| !s.is_empty()).unwrap_or(false))
        .collect()
}

fn write_rows(path: &PathBuf, rows: &[Value]) -> Result<(), String> {
    let payload = json!({"version": 1, "accounts": rows});
    crate::paths::write_json_atomic(path, &payload, true).map_err(|e| format!("写入账号会话失败：{e}"))
}

fn choose<'a>(rows: &'a [Value], key: &str, user: &str, school_code: &str) -> Result<&'a Value, String> {
    let mut matches: Vec<&Value> = rows.iter().collect();
    if !key.trim().is_empty() {
        matches.retain(|r| r.get("id").and_then(|v| v.as_str()) == Some(key.trim()));
    }
    if !user.trim().is_empty() {
        matches.retain(|r| r.get("user").and_then(|v| v.as_str()) == Some(user.trim()));
    }
    if !school_code.trim().is_empty() {
        matches.retain(|r| r.get("school_code").and_then(|v| v.as_str()) == Some(school_code.trim()));
    }
    if matches.is_empty() {
        return Err("本机没有当前账号的保存会话，请重新登录".to_string());
    }
    if rows.len() != 1 {
        let row = matches
            .iter()
            .max_by(|a, b| {
                let sa = a.get("updated_at").and_then(|v| v.as_str()).unwrap_or("");
                let sb = b.get("updated_at").and_then(|v| v.as_str()).unwrap_or("");
                sa.cmp(sb)
            })
            .copied()
            .unwrap();
        let path = accounts_path();
        let _ = write_rows(&path, &[row.clone()]);
        return Ok(matches.iter().find(|r| *r == &row).copied().unwrap_or(row));
    }
    Ok(matches[0])
}

fn session_from_row(row: &Value) -> Result<Value, String> {
    let enc = row.get("token_protected").and_then(|v| v.as_str()).unwrap_or("");
    let token = if enc.is_empty() {
        String::new()
    } else {
        crate::secure_store::unprotect(enc).map_err(|e| format!("当前账号的会话无法解密：{e}"))?
    };
    if token.is_empty() {
        return Err("当前账号没有可用会话，请重新登录".to_string());
    }
    let mut session = json!({
        "user": row.get("user").and_then(|v| v.as_str()).unwrap_or(""),
        "school_code": row.get("school_code").and_then(|v| v.as_str()).unwrap_or(""),
        "uuid": row.get("uuid").and_then(|v| v.as_str()).unwrap_or(""),
        "device_name": row.get("device_name").and_then(|v| v.as_str()).unwrap_or(""),
        "token": token,
        "run_areas": row.get("run_areas").and_then(|v| v.as_array()).cloned().unwrap_or_default(),
    });
    if let Some(obj) = session.as_object_mut() {
        for key in PROFILE_KEYS {
            obj.insert(
                key.to_string(),
                Value::String(row.get(key).and_then(|v| v.as_str()).unwrap_or("").to_string()),
            );
        }
    }
    Ok(session)
}

/// 同一账号沿用原设备 ID；换账号登录时重新生成，不复用别人的身份。
pub fn device_for_login(user: &str, school_code: &str, requested_uuid: &str) -> String {
    let requested = requested_uuid.trim();
    if !requested.is_empty() {
        return requested.to_string();
    }
    let ident = account_id(&json!({"user": user, "school_code": school_code}));
    for row in read_rows(&accounts_path()) {
        if row.get("id").and_then(|v| v.as_str()) == Some(ident.as_str()) {
            let current = row.get("uuid").and_then(|v| v.as_str()).unwrap_or("").trim();
            if !current.is_empty() {
                return current.to_string();
            }
        }
    }
    random_device_id()
}

static LOCK: Mutex<()> = Mutex::new(());

/// 保存会话（token DPAPI 加密；password 可选）。返回最新会话。
pub fn remember_session(session: &Value, password: Option<&str>) -> Result<Value, String> {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = accounts_path();
    let token = session.get("token").and_then(|v| v.as_str()).unwrap_or("");
    if token.is_empty() {
        return Err("会话缺少 token".to_string());
    }
    let token_protected = crate::secure_store::protect(token)?;
    let password_protected = match password {
        Some(p) if !p.is_empty() => crate::secure_store::protect(p)?,
        _ => String::new(),
    };
    let mut row = serde_json::Map::new();
    row.insert("id".into(), json!(account_id(session)));
    row.insert("user".into(), json!(session.get("user").and_then(|v| v.as_str()).unwrap_or("").trim()));
    row.insert("school_code".into(), json!(session.get("school_code").and_then(|v| v.as_str()).unwrap_or("").trim()));
    row.insert("uuid".into(), json!(session.get("uuid").and_then(|v| v.as_str()).unwrap_or("").trim()));
    row.insert("device_name".into(), json!(session.get("device_name").and_then(|v| v.as_str()).unwrap_or("").trim()));
    row.insert("token_protected".into(), json!(token_protected));
    row.insert("password_protected".into(), json!(password_protected));
    row.insert(
        "run_areas".into(),
        session.get("run_areas").and_then(|v| v.as_array()).cloned().unwrap_or_default().into(),
    );
    row.insert("updated_at".into(), json!(crate::paths::now_string()));
    for key in PROFILE_KEYS {
        row.insert(key.to_string(), json!(session.get(key).and_then(|v| v.as_str()).unwrap_or("")));
    }
    for need in ["user", "school_code", "uuid", "device_name", "token_protected"] {
        if row.get(need).and_then(|v| v.as_str()).map(|s| s.is_empty()).unwrap_or(true) {
            return Err("会话缺少学号、学校、设备身份或 token".to_string());
        }
    }
    let mut new_row = Value::Object(row);
    let old_rows = read_rows(&path);
    if old_rows.len() == 1 && old_rows[0].get("id") == new_row.get("id") && password.map(|p| p.is_empty()).unwrap_or(true) {
        if let Some(old_pw) = old_rows[0].get("password_protected").and_then(|v| v.as_str()) {
            if let Some(obj) = new_row.as_object_mut() {
                obj.insert("password_protected".into(), json!(old_pw));
            }
        }
    }
    write_rows(&path, &[new_row])?;
    let stored = read_rows(&path);
    session_from_row(stored.first().unwrap_or(&Value::Null))
}

pub fn get_session(key: &str) -> Result<Value, String> {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let rows = read_rows(&accounts_path());
    let row = choose(&rows, key, "", "")?;
    session_from_row(row)
}

pub fn get_password(key: &str) -> Option<String> {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let rows = read_rows(&accounts_path());
    let row = choose(&rows, key, "", "").ok()?;
    let enc = row.get("password_protected").and_then(|v| v.as_str()).unwrap_or("");
    if enc.is_empty() {
        return None;
    }
    crate::secure_store::unprotect(enc).ok().filter(|s| !s.is_empty())
}

pub fn restore(user: &str, school_code: &str) -> Result<Value, String> {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let rows = read_rows(&accounts_path());
    let row = choose(&rows, "", user, school_code)?;
    session_from_row(row)
}

pub fn clear() -> bool {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    fs::remove_file(accounts_path()).is_ok()
}
