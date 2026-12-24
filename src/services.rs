//! 业务服务层：登录/会话/凭据/记录详情/日志与 GUI 桥接分发。
//!
//! 所有会联网或耗时的调用都应由调用方放到后台线程执行；这里只做同步业务逻辑。
//! `bridge_call` 是 GUI（以及可选的 stdio 后端）统一入口，返回 `{"__error": msg}` 约定。

use crate::accounts;
use crate::error::{AppError, AppResult};
use crate::exporter;
use crate::faces;
use crate::license::license;
use crate::paths;
use crate::records;
use crate::run_options;
use crate::runner;
use crate::school;
use crate::secure_store;
use crate::takeover;
use crate::upstream;
use crate::{log_info, log_warn};
use base64::Engine;
use chrono::{FixedOffset, TimeZone};
use serde_json::{json, Value};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

// ── 小工具 ──────────────────────────────────────────────────────────

fn p_value<'a>(p: &'a Value, key: &str) -> Option<&'a Value> {
    p.as_object().and_then(|o| o.get(key))
}

fn p_str(p: &Value, key: &str) -> String {
    match p_value(p, key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn p_trim(p: &Value, key: &str) -> String {
    p_str(p, key).trim().to_string()
}

fn p_bool(p: &Value, key: &str) -> bool {
    match p_value(p, key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Some(Value::String(s)) => matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"),
        _ => false,
    }
}

fn p_i64(p: &Value, key: &str, default: i64) -> i64 {
    match p_value(p, key) {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(default),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(default),
        _ => default,
    }
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn err_val(msg: impl Into<String>) -> Value {
    json!({"__error": msg.into()})
}

fn finish_res(res: AppResult<Value>) -> Value {
    match res {
        Ok(v) => v,
        Err(e) => err_val(e.detail),
    }
}

fn finish_str(res: Result<Value, String>) -> Value {
    match res {
        Ok(v) => v,
        Err(e) => err_val(e),
    }
}

// ── 当前会话 ────────────────────────────────────────────────────────

#[derive(Clone)]
struct CurrentSession {
    school_code: String,
    run_areas: Vec<Value>,
}

fn current_cell() -> &'static Mutex<Option<CurrentSession>> {
    static CURRENT: OnceLock<Mutex<Option<CurrentSession>>> = OnceLock::new();
    CURRENT.get_or_init(|| Mutex::new(None))
}

fn set_current(school_code: &str, run_areas: Vec<Value>) {
    let mut guard = current_cell().lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(CurrentSession {
        school_code: school_code.to_string(),
        run_areas,
    });
    school::clear_school_stale(school_code);
}

fn current_session() -> AppResult<CurrentSession> {
    let guard = current_cell().lock().unwrap_or_else(|e| e.into_inner());
    guard
        .clone()
        .ok_or_else(|| AppError::new("尚未登录，请先登录"))
}

// ── 状态 / 学校 ─────────────────────────────────────────────────────

pub fn api_status() -> Value {
    let tz = FixedOffset::east_opt(8 * 3600).unwrap_or_else(|| FixedOffset::east_opt(0).unwrap());
    let now = chrono::Utc::now().with_timezone(&tz);
    json!({"server_time": now.format("%Y-%m-%d %H:%M:%S").to_string()})
}

pub fn api_schools() -> Value {
    let mut d = school::api_list_schools();
    if let Some(cache) = d.get("cache").cloned() {
        school::note_school_change(&cache);
    }
    d["stale"] = json!(school::session_stale());
    d
}

pub fn api_set_app_version(payload: &Value) -> AppResult<Value> {
    let raw = p_trim(payload, "version");
    let v = raw.trim_start_matches(|c| c == 'v' || c == 'V').to_string();
    if v.is_empty() {
        let old = upstream::version();
        upstream::set_version(upstream::VERSION_BASELINE);
        log_info!(
            "[version] 上报版本恢复内置基线 {}（原 {}）",
            upstream::VERSION_BASELINE,
            old
        );
        return Ok(json!({"version": upstream::VERSION_BASELINE, "warning": ""}));
    }
    let parts: Vec<&str> = v.split('.').collect();
    let valid = (parts.len() == 2 || parts.len() == 3)
        && parts.iter().all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()));
    if !valid {
        return Err(AppError::new(format!(
            "版本号格式不对，应形如 3.6.7（收到 {:?}）",
            v
        )));
    }
    let old = upstream::set_version(&v);
    log_warn!("[version] 上报版本 {} → {}（来源: 设置页手改）", old, v);
    let warning = if v.split('.').next().unwrap_or("") != upstream::VERSION_BASELINE.split('.').next().unwrap_or("") {
        format!(
            "与内置基线 {} 不同大版本，协议可能一起变了；跑不通就点「恢复默认」",
            upstream::VERSION_BASELINE
        )
    } else {
        String::new()
    };
    Ok(json!({"version": v, "previous": old, "warning": warning}))
}

pub fn api_device_models() -> Value {
    json!({"models": upstream::DEVICE_MODELS.to_vec(), "version": upstream::version()})
}

pub fn api_device_uuid() -> Value {
    let uuid = school::gen_device_id();
    json!({
        "length": uuid.len(),
        "uuid": uuid,
        "device_name": upstream::have_device_name(),
    })
}

// ── 登录 / 会话恢复 / 登出 ──────────────────────────────────────────

fn info_truthy(info: &Value, key: &str) -> bool {
    info.get(key)
        .and_then(|v| v.as_str())
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
}

fn merge_info_with(info: &Value, extra: Value) -> Value {
    let mut map = info.as_object().cloned().unwrap_or_default();
    if let Some(obj) = extra.as_object() {
        for (k, v) in obj {
            map.insert(k.clone(), v.clone());
        }
    }
    Value::Object(map)
}

/// 统一登录入口：密码登录走完整上游登录；带 token 则按“接管已有会话”处理。
pub fn api_login(payload: &Value) -> AppResult<Value> {
    let school_code = p_trim(payload, "school_code");
    if school_code.is_empty() {
        return Err(AppError::new("参数错误: school_code 不能为空"));
    }
    let user = p_trim(payload, "user");
    let password = p_str(payload, "password").trim().to_string();
    let token = p_trim(payload, "token");
    let remember = p_bool(payload, "remember");
    let provided_uuid = p_value(payload, "uuid")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let req_device_name = p_value(payload, "device_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();

    log_info!("[/login] user={} school_code={}", user, school_code);

    if !token.is_empty() {
        // 接管已有会话：不走登录接口，用真机 token/设备身份直接取数据
        if provided_uuid.is_empty() || req_device_name.is_empty() {
            return Err(AppError::new("接管登录必须同时提供设备号与设备名"));
        }
        let school_url = school::resolve_school_url(&school_code)?;
        let info = upstream::get_student_info(&school_url, &provided_uuid, &req_device_name, &token);
        if !info_truthy(&info, "realName") && !info_truthy(&info, "studentId") {
            return Err(AppError::new("token 无效或已过期：上游未返回学生信息"));
        }
        let areas = match upstream::get_home_run_info(&school_url, &provided_uuid, &req_device_name, &token) {
            Ok(Some(v)) => v,
            Ok(None) => Vec::new(),
            Err(e) => {
                return Err(AppError::new(format!(
                    "token 可用，但跑区获取失败：{}",
                    e.detail
                )))
            }
        };
        let final_user = if user.is_empty() {
            info.get("studentId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        } else {
            user.clone()
        };
        set_current(&school_code, areas.clone());
        let result = merge_info_with(
            &info,
            json!({
                "user": final_user,
                "school_code": school_code,
                "uuid": provided_uuid,
                "device_name": req_device_name,
                "token": token,
                "run_areas": areas,
            }),
        );
        return Ok(result);
    }

    if user.is_empty() || password.is_empty() {
        return Err(AppError::new("请填写学号和密码"));
    }

    let school_url = school::resolve_school_url(&school_code)?;
    let normalized_uuid = if provided_uuid.is_empty() {
        String::new()
    } else {
        school::normalize_device_id(&provided_uuid)?
    };
    let device_uuid = accounts::device_for_login(&user, &school_code, &normalized_uuid);
    let device_name = if req_device_name.is_empty() {
        upstream::have_device_name()
    } else {
        req_device_name.clone()
    };
    if !provided_uuid.is_empty() {
        log_info!(
            "[/login] 使用指定设备 ID {}…（共 {} 位）",
            &device_uuid[..device_uuid.len().min(12)],
            device_uuid.len()
        );
    }
    let school_id = school::school_upstream_id(&school_code);
    let raw = upstream::login(
        &user,
        &password,
        &device_uuid,
        &device_name,
        &school_url,
        &school_code,
        "",
        &school_id,
    );
    let token = raw
        .get("token")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if !school::is_valid_token(&token) {
        let detail = raw
            .get("msg")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("用户名或密码错误");
        return Err(AppError::new(detail));
    }
    let info = upstream::get_student_info(&school_url, &device_uuid, &device_name, &token);
    let run_areas = match upstream::get_home_run_info(&school_url, &device_uuid, &device_name, &token) {
        Ok(Some(v)) => v,
        Ok(None) => Vec::new(),
        Err(e) => {
            log_warn!("[/login] 获取跑区失败 user={} err={}", user, e.detail);
            Vec::new()
        }
    };
    let mut extra = json!({
        "user": user,
        "school_code": school_code,
        "uuid": device_uuid,
        "device_name": device_name,
        "token": token,
        "run_areas": run_areas,
    });
    if remember {
        let saved = secure_store::save(&user, &school_code, &password);
        if saved.get("saved").and_then(|v| v.as_bool()) != Some(true) {
            log_warn!(
                "[/login] 凭据没保存成功：{}",
                saved.get("message").and_then(|v| v.as_str()).unwrap_or("")
            );
        }
        if let Some(obj) = extra.as_object_mut() {
            obj.insert("credentials".into(), saved);
        }
    }
    set_current(&school_code, run_areas);
    let result = merge_info_with(&info, extra);
    log_info!("[/login] 完成 user={}", user);
    Ok(result)
}

/// bridge.login：登录成功后保存会话（token/可选密码加密）并同步实名水印。
pub fn bridge_login(payload: &Value) -> Value {
    let req_school = p_trim(payload, "school_code");
    let remember = p_bool(payload, "remember");
    let password = p_str(payload, "password");
    let data = match api_login(payload) {
        Ok(d) => d,
        Err(e) => return err_val(e.detail),
    };
    if data.get("token").and_then(|v| v.as_str()).map(|s| !s.is_empty()).unwrap_or(false) {
        let pw_opt = if remember && !password.is_empty() {
            Some(password.as_str())
        } else {
            None
        };
        if let Err(e) = accounts::remember_session(&data, pw_opt) {
            log_warn!("[bridge] 保存本机会话失败：{}", e);
        }
        let code = data
            .get("school_code")
            .and_then(|v| v.as_str())
            .unwrap_or(&req_school)
            .to_string();
        school::clear_school_stale(&code);
        if let Err(e) = license().update_profile_from_login(&data) {
            log_warn!("[watermark] 从登录结果同步实名信息失败：{}", e);
        }
    }
    data
}

/// 用本机保存的当前账号恢复登录态。
pub fn session_restore(payload: &Value) -> Value {
    let user = p_trim(payload, "user");
    let school_code = p_trim(payload, "school_code");
    let session = match accounts::restore(&user, &school_code) {
        Ok(s) => s,
        Err(e) => return err_val(e),
    };
    let key = accounts::account_id(&session);
    let password = accounts::get_password(&key).unwrap_or_default();
    let s_user = session.get("user").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let s_code = session.get("school_code").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let s_uuid = session.get("uuid").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let s_device = session.get("device_name").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let s_token = session.get("token").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let req = if !password.is_empty() {
        json!({
            "user": s_user, "password": password, "school_code": s_code,
            "uuid": s_uuid, "device_name": s_device, "remember": true,
        })
    } else {
        json!({
            "user": s_user, "token": s_token, "school_code": s_code,
            "uuid": s_uuid, "device_name": s_device,
        })
    };
    let mut d = match api_login(&req) {
        Ok(d) => d,
        Err(e) => return err_val(format!("恢复本机登录态失败：{}", e.detail)),
    };
    let pw_opt = if password.is_empty() { None } else { Some(password.as_str()) };
    if let Err(e) = accounts::remember_session(&d, pw_opt) {
        log_warn!("[bridge] 恢复会话后写回账号库失败：{}", e);
    }
    if let Err(e) = license().update_profile_from_login(&d) {
        log_warn!("[watermark] 从恢复的会话同步实名信息失败：{}", e);
    }
    if !password.is_empty() {
        let u = d.get("user").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let c = d.get("school_code").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let saved = secure_store::save(&u, &c, &password);
        if let Some(obj) = d.as_object_mut() {
            obj.insert("credentials".into(), saved);
        }
    }
    let code = d
        .get("school_code")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    school::clear_school_stale(&code);
    d
}

pub fn api_logout() -> Value {
    let cancelled = runner::cancel_running_tasks();
    accounts::clear();
    secure_store::clear();
    {
        let mut guard = current_cell().lock().unwrap_or_else(|e| e.into_inner());
        *guard = None;
    }
    school::clear_school_stale("");
    json!({"ok": true, "cancelled": cancelled.get("cancelled").cloned().unwrap_or(json!(0))})
}

// ── token 维护（自动重登） ──────────────────────────────────────────

pub fn is_auth_error(detail: &str) -> bool {
    detail.contains("登录态已失效") || detail.contains("token 可能已失效") || detail.contains("401")
}

fn account_session_by_identity(school_code: &str, user: &str) -> Option<(String, Value)> {
    let key = accounts::account_id(&json!({"school_code": school_code, "user": user}));
    match accounts::get_session(&key) {
        Ok(s) => Some((key, s)),
        Err(_) => None,
    }
}

fn token_usable(session: &Value) -> bool {
    let school_code = session.get("school_code").and_then(|v| v.as_str()).unwrap_or("");
    let uuid = session.get("uuid").and_then(|v| v.as_str()).unwrap_or("");
    let device_name = session.get("device_name").and_then(|v| v.as_str()).unwrap_or("");
    let token = session.get("token").and_then(|v| v.as_str()).unwrap_or("");
    let school_url = match school::resolve_school_url(school_code) {
        Ok(u) => u,
        Err(_) => return true,
    };
    match upstream::get_home_run_info(&school_url, uuid, device_name, token) {
        Ok(_) => true,
        Err(e) => {
            if is_auth_error(&e.detail) {
                false
            } else {
                log_warn!("[token] 校验异常，先按可用处理 user={} err={}", session.get("user").and_then(|v| v.as_str()).unwrap_or(""), e.detail);
                true
            }
        }
    }
}

fn relogin_account_session(school_code: &str, user: &str, reason: &str) -> AppResult<Value> {
    let key = accounts::account_id(&json!({"school_code": school_code, "user": user}));
    let old = accounts::get_session(&key).unwrap_or_else(|_| json!({}));
    let password = match accounts::get_password(&key) {
        Some(p) if !p.is_empty() => p,
        _ => {
            return Err(AppError::new(
                "登录态已失效，且本机没有保存该账号密码，请重新登录",
            ))
        }
    };
    log_info!("[token] 尝试自动重新登录 user={} reason={}", user, if reason.is_empty() { "-" } else { reason });
    let req = json!({
        "user": user,
        "password": password,
        "school_code": school_code,
        "uuid": old.get("uuid").and_then(|v| v.as_str()).unwrap_or(""),
        "device_name": old.get("device_name").and_then(|v| v.as_str()).unwrap_or(""),
        "remember": true,
    });
    let fresh_data = api_login(&req)?;
    if let Err(e) = accounts::remember_session(&fresh_data, Some(&password)) {
        return Err(AppError::new(format!("写回自动重登会话失败：{}", e)));
    }
    let fresh = accounts::get_session(&key).map_err(AppError::new)?;
    log_info!("[token] 自动重新登录成功 user={} reason={}", user, if reason.is_empty() { "-" } else { reason });
    Ok(fresh)
}

/// 账号库里有更新的 token 时优先使用，避免前端旧 session 反复 401。
pub fn prefer_stored_tokens(
    school_code: &str,
    user: &str,
    token: &str,
    uuid: &str,
    device_name: &str,
) -> (String, String, String) {
    let Some((_, stored)) = account_session_by_identity(school_code, user) else {
        return (token.to_string(), uuid.to_string(), device_name.to_string());
    };
    let stored_token = stored.get("token").and_then(|v| v.as_str()).unwrap_or("");
    if !stored_token.is_empty() && stored_token != token {
        let u = stored.get("uuid").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).unwrap_or(uuid);
        let d = stored
            .get("device_name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(device_name);
        return (stored_token.to_string(), u.to_string(), d.to_string());
    }
    (token.to_string(), uuid.to_string(), device_name.to_string())
}

/// 只读接口拿到空结果时校验 token；失效则自动重登并返回新 token。
pub fn refresh_tokens_if_invalid(
    school_code: &str,
    user: &str,
    token: &str,
    uuid: &str,
    device_name: &str,
    reason: &str,
) -> AppResult<(String, String, String, bool)> {
    if account_session_by_identity(school_code, user).is_none() {
        return Ok((token.to_string(), uuid.to_string(), device_name.to_string(), false));
    }
    let candidate = json!({
        "school_code": school_code,
        "user": user,
        "token": token,
        "uuid": uuid,
        "device_name": device_name,
    });
    if token_usable(&candidate) {
        return Ok((token.to_string(), uuid.to_string(), device_name.to_string(), false));
    }
    let fresh = relogin_account_session(school_code, user, reason)?;
    let new_token = fresh.get("token").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let new_uuid = fresh
        .get("uuid")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(uuid)
        .to_string();
    let new_device = fresh
        .get("device_name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(device_name)
        .to_string();
    Ok((new_token, new_uuid, new_device, true))
}

/// 任务开跑前校验 token；失效时用本机保存的密码重登并回写到参数里。
pub fn ensure_run_token(params: &mut upstream::YunRunParams, reason: &str) -> AppResult<()> {
    let school_code = params.school_code.clone();
    let user = params.user.clone();
    let Some((_key, stored)) = account_session_by_identity(&school_code, &user) else {
        return Ok(());
    };
    let stored_token = stored.get("token").and_then(|v| v.as_str()).unwrap_or("");
    if !stored_token.is_empty() && stored_token != params.token && token_usable(&stored) {
        params.token = stored_token.to_string();
        if let Some(u) = stored.get("uuid").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            params.uuid = u.to_string();
        }
        if let Some(d) = stored
            .get("device_name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            params.device_name = d.to_string();
        }
        return Ok(());
    }
    let candidate = json!({
        "school_code": school_code,
        "user": user,
        "token": params.token,
        "uuid": params.uuid,
        "device_name": params.device_name,
    });
    if token_usable(&candidate) {
        return Ok(());
    }
    let fresh = relogin_account_session(&school_code, &user, reason)?;
    let token = fresh.get("token").and_then(|v| v.as_str()).unwrap_or("");
    if !token.is_empty() {
        params.token = token.to_string();
    }
    if let Some(u) = fresh.get("uuid").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        params.uuid = u.to_string();
    }
    if let Some(d) = fresh
        .get("device_name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        params.device_name = d.to_string();
    }
    log_info!("[token] 任务已切换到新登录态 user={}", user);
    Ok(())
}

// ── 运动信息 / 记录详情 ────────────────────────────────────────────

pub fn api_have_yd_info(payload: &Value) -> AppResult<Value> {
    let school_code = p_trim(payload, "school_code");
    let token_in = p_trim(payload, "token");
    let uuid_in = p_trim(payload, "uuid");
    let device_in = p_trim(payload, "device_name");
    let user = p_trim(payload, "user");
    let school_url = school::resolve_school_url(&school_code)?;
    let (token, uuid_used, device_used) =
        prefer_stored_tokens(&school_code, &user, &token_in, &uuid_in, &device_in);
    let mut result = upstream::have_yd_info(&school_url, &token, &uuid_used, &device_used);
    if !truthy(&result) {
        let (t2, u2, d2, refreshed) =
            refresh_tokens_if_invalid(&school_code, &user, &token, &uuid_used, &device_used, "have_yd_info")?;
        if refreshed {
            result = upstream::have_yd_info(&school_url, &t2, &u2, &d2);
        }
    }
    Ok(if result.is_null() { json!({}) } else { result })
}

pub fn api_sport_info(payload: &Value) -> AppResult<Value> {
    let school_code = p_trim(payload, "school_code");
    let token_in = p_trim(payload, "token");
    let uuid_in = p_trim(payload, "uuid");
    let device_in = p_trim(payload, "device_name");
    let user = p_trim(payload, "user");
    let school_url = school::resolve_school_url(&school_code)?;
    let (token, uuid_used, device_used) =
        prefer_stored_tokens(&school_code, &user, &token_in, &uuid_in, &device_in);
    let mut result = upstream::get_sport_detail(&school_url, &token, &uuid_used, &device_used);
    let has_stat = result.get("stat").map(truthy).unwrap_or(false);
    if !result.is_object() || !has_stat {
        let (t2, u2, d2, refreshed) =
            refresh_tokens_if_invalid(&school_code, &user, &token, &uuid_used, &device_used, "sport_info")?;
        if refreshed {
            result = upstream::get_sport_detail(&school_url, &t2, &u2, &d2);
        }
    }
    Ok(result)
}

/// 拉取一条运动记录详情；`table_name` 为空时自动查当前学期。
pub fn api_run_record_detail(
    school_code: &str,
    token_in: &str,
    uuid_in: &str,
    device_name_in: &str,
    user: &str,
    record_id: &str,
    table_name_opt: Option<&str>,
) -> AppResult<Value> {
    let school_url = school::resolve_school_url(school_code)?;
    let (mut token, mut uuid_used, mut device_used) =
        prefer_stored_tokens(school_code, user, token_in, uuid_in, device_name_in);
    let mut table_name = table_name_opt.unwrap_or("").trim().to_string();
    if table_name.is_empty() {
        let mut xn_list =
            upstream::list_xn_year_xq_by_student_id(&school_url, &token, &uuid_used, &device_used);
        if xn_list.is_empty() {
            let (t2, u2, d2, refreshed) = refresh_tokens_if_invalid(
                school_code,
                user,
                &token,
                &uuid_used,
                &device_used,
                "run_record_detail",
            )?;
            if refreshed {
                token = t2;
                uuid_used = u2;
                device_used = d2;
                xn_list = upstream::list_xn_year_xq_by_student_id(&school_url, &token, &uuid_used, &device_used);
            }
        }
        let Some(first) = xn_list.first() else {
            return Err(AppError::new("无可用学期"));
        };
        table_name = first
            .get("value")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
    }
    let parameter = serde_json::to_vec(&json!({
        "id": record_id,
        "tableName": table_name,
    }))
    .unwrap_or_default();
    let url = upstream::endpoint(&school_url, "/run/crsReocordInfo");
    let mut content = match upstream::creat_request(&url, &parameter, &uuid_used, &device_used, &token) {
        Some(c) if c.is_object() && c.get("code").and_then(|v| v.as_i64()) == Some(200) => c,
        Some(c) => {
            let msg = c
                .get("msg")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("获取记录详情失败");
            return Err(AppError::new(msg));
        }
        None => return Err(AppError::new("获取记录详情失败")),
    };
    // 统计逐点 speed 字段量级（只读，不阻断详情）
    let mut speeds: Vec<f64> = Vec::new();
    if let Some(points) = content
        .get("data")
        .and_then(|d| d.get("pointsList"))
        .and_then(|v| v.as_array())
    {
        for p in points {
            if let Some(v) = p.get("speed") {
                let text = match v {
                    Value::String(s) => s.trim().to_string(),
                    Value::Number(n) => n.to_string(),
                    _ => String::new(),
                };
                if !text.is_empty() && text != "None" {
                    if let Ok(f) = text.parse::<f64>() {
                        speeds.push(f);
                    }
                }
            }
        }
    }
    if !speeds.is_empty() {
        speeds.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let round2 = |x: f64| (x * 100.0).round() / 100.0;
        let stat = json!({
            "count": speeds.len(),
            "min": round2(speeds[0]),
            "median": round2(speeds[speeds.len() / 2]),
            "max": round2(speeds[speeds.len() - 1]),
        });
        log_info!(
            "[/run_record_detail] 逐点 speed 字段 min={} median={} max={}（共 {} 点）",
            stat["min"], stat["median"], stat["max"], speeds.len()
        );
        if let Some(obj) = content.as_object_mut() {
            obj.insert("speedField".into(), stat);
        }
    }
    Ok(content)
}

pub fn api_run_record_detail_from_payload(payload: &Value) -> AppResult<Value> {
    let school_code = p_trim(payload, "school_code");
    let token = p_trim(payload, "token");
    let uuid = p_trim(payload, "uuid");
    let device_name = p_trim(payload, "device_name");
    let user = p_trim(payload, "user");
    let record_id = p_trim(payload, "record_id");
    let table_name = p_trim(payload, "table_name");
    let table_opt = if table_name.is_empty() { None } else { Some(table_name.as_str()) };
    api_run_record_detail(&school_code, &token, &uuid, &device_name, &user, &record_id, table_opt)
}

// ── 记录导出 ────────────────────────────────────────────────────────

pub fn api_export_records(payload: &Value) -> AppResult<Value> {
    let school_code = p_trim(payload, "school_code");
    let req = json!({
        "school_code": school_code,
        "uuid": p_trim(payload, "uuid"),
        "device_name": p_trim(payload, "device_name"),
        "token": p_trim(payload, "token"),
        "user": p_trim(payload, "user"),
    });
    let records = api_have_yd_info(&req)?;
    let kind = p_str(payload, "kind");
    let kind = if kind.trim().is_empty() { "csv".to_string() } else { kind };
    let user = p_trim(payload, "user");
    exporter::export(&records, &kind, None, &school_code, &user)
}

// ── 日志 / 目录 / 控制台文件 ───────────────────────────────────────

fn read_tail(path: &Path, lines: usize, max_bytes: usize) -> Vec<String> {
    let Ok(mut fh) = fs::File::open(path) else {
        return Vec::new();
    };
    let Ok(size) = fh.seek(SeekFrom::End(0)) else {
        return Vec::new();
    };
    let chunk = (size as usize).min(max_bytes);
    if fh.seek(SeekFrom::Start((size as usize - chunk) as u64)).is_err() {
        return Vec::new();
    }
    let mut data = Vec::with_capacity(chunk);
    if fh.read_to_end(&mut data).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&data);
    let mut rows: Vec<String> = text.lines().map(|s| s.to_string()).collect();
    if chunk < size as usize && !rows.is_empty() {
        rows.remove(0);
    }
    if rows.len() > lines {
        rows = rows[rows.len() - lines..].to_vec();
    }
    rows
}

fn path_identity(meta: &fs::Metadata) -> String {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // creation_time 在文件追加内容时保持不变，可识别日志被轮转/替换
        format!("creation:{}", meta.creation_time())
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::MetadataExt;
        format!("{}:{}", meta.dev(), meta.ino())
    }
}

pub fn api_logs_tail(payload: &Value) -> Value {
    let log_dir = paths::logs_dir();
    let want = {
        let raw = p_i64(payload, "lines", 200);
        raw.clamp(20, 2000) as usize
    };
    let mut files: Vec<Value> = Vec::new();
    if log_dir.is_dir() {
        if let Ok(rd) = fs::read_dir(&log_dir) {
            let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok()).map(|e| e.path()).collect();
            entries.sort();
            for f in entries {
                if !f.is_file() {
                    continue;
                }
                if let Ok(st) = f.metadata() {
                    let mtime = st
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    let at = chrono::Local
                        .timestamp_opt(mtime, 0)
                        .single()
                        .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
                        .unwrap_or_default();
                    files.push(json!({
                        "name": f.file_name().and_then(|s| s.to_str()).unwrap_or(""),
                        "size": st.len(),
                        "at": at,
                    }));
                }
            }
        }
    }
    let app_log = log_dir.join("app.log");
    let dir_str = log_dir.to_string_lossy().to_string();
    if !app_log.is_file() {
        return json!({
            "dir": dir_str, "file": "", "lines": [], "files": files,
            "total": 0, "message": "还没有日志文件",
            "offset": null, "id": "", "reset": true,
        });
    }
    let meta = match fs::metadata(&app_log) {
        Ok(m) => m,
        Err(e) => return err_val(format!("读日志失败: {}", e)),
    };
    let total = meta.len() as i64;
    let file_id = path_identity(&meta);
    let raw_offset = p_value(payload, "offset");
    let offset: Option<i64> = match raw_offset {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.trim().is_empty() => None,
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    };
    let known_id = p_str(payload, "id");
    let full = match offset {
        None => true,
        Some(off) => off < 0 || off > total || (!known_id.is_empty() && known_id != file_id),
    };
    let file_str = app_log.to_string_lossy().to_string();
    if full || total - offset.unwrap_or(0) > 512 * 1024 {
        let lines = read_tail(&app_log, want, 512 * 1024);
        return json!({
            "dir": dir_str, "file": file_str, "total": total,
            "lines": lines, "files": files, "message": "",
            "offset": total, "id": file_id, "reset": true,
        });
    }
    let off = offset.unwrap_or(0);
    let mut buf = Vec::new();
    let read_res = (|| -> std::io::Result<()> {
        let mut fh = fs::File::open(&app_log)?;
        fh.seek(SeekFrom::Start(off as u64))?;
        fh.take((total - off) as u64).read_to_end(&mut buf)?;
        Ok(())
    })();
    if let Err(e) = read_res {
        return err_val(format!("读日志失败: {}", e));
    }
    let text = String::from_utf8_lossy(&buf);
    let lines: Vec<String> = text.lines().map(|s| s.to_string()).collect();
    json!({
        "dir": dir_str, "file": file_str, "total": total,
        "lines": lines, "files": files, "message": "",
        "offset": total, "id": file_id, "reset": false,
    })
}

pub fn api_paths() -> Value {
    let root = paths::app_data_root();
    let data = paths::data_dir();
    json!({
        "root": root.to_string_lossy(),
        "data": data.to_string_lossy(),
        "logs": paths::logs_dir().to_string_lossy(),
        "exports": data.join("exports").to_string_lossy(),
        "tracks": data.join("tracks").to_string_lossy(),
        "faces": data.join("faces").to_string_lossy(),
    })
}

pub fn api_save_console_text(payload: &Value) -> AppResult<Value> {
    let text = p_str(payload, "text");
    if text.trim().is_empty() {
        return Err(AppError::new("当前面板没有可导出的内容"));
    }
    let mut kind: String = p_str(payload, "kind")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(16)
        .collect();
    if kind.is_empty() {
        kind = "console".to_string();
    }
    let mut text = text;
    const MAX: usize = 2 * 1024 * 1024;
    if text.len() > MAX {
        let mut start = text.len() - MAX;
        while start < text.len() && !text.is_char_boundary(start) {
            start += 1;
        }
        text = text[start..].to_string();
    }
    let out_dir = paths::data_dir().join("exports");
    fs::create_dir_all(&out_dir)
        .map_err(|e| AppError::new(format!("导出控制台内容失败：{}", e)))?;
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let stem = format!("console-{}-{}", kind, stamp);
    let mut path = out_dir.join(format!("{}.log", stem));
    let mut n = 2;
    while path.exists() {
        path = out_dir.join(format!("{}-{}.log", stem, n));
        n += 1;
    }
    fs::write(&path, text.as_bytes())
        .map_err(|e| AppError::new(format!("导出控制台内容失败：{}", e)))?;
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("").to_string();
    Ok(json!({
        "ok": true,
        "name": name,
        "path": path.to_string_lossy(),
        "dir": out_dir.to_string_lossy(),
    }))
}

// ── 轨迹校验 / 上传 / 恢复 ─────────────────────────────────────────

fn parse_points(points: &Value) -> AppResult<Vec<(f64, f64)>> {
    let arr = points
        .as_array()
        .ok_or_else(|| AppError::new("参数错误: points 必须是数组"))?;
    if arr.len() < 2 {
        return Err(AppError::new("参数错误: points 至少需要 2 个点"));
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item
            .as_object()
            .ok_or_else(|| AppError::new("参数错误: points 每项必须包含 lng/lat"))?;
        let num = |key: &str| -> AppResult<f64> {
            match obj.get(key) {
                Some(Value::Number(n)) => n
                    .as_f64()
                    .ok_or_else(|| AppError::new(format!("参数错误: {} 不是数字", key))),
                Some(Value::String(s)) => s
                    .trim()
                    .parse::<f64>()
                    .map_err(|_| AppError::new(format!("参数错误: {} 不是数字", key))),
                _ => Err(AppError::new(format!("参数错误: 缺少 {}", key))),
            }
        };
        out.push((num("lng")?, num("lat")?));
    }
    Ok(out)
}

fn distance_m(a: (f64, f64), b: (f64, f64)) -> f64 {
    let lat = ((a.1 + b.1) / 2.0).to_radians();
    let dlat = (b.1 - a.1).to_radians();
    let dlng = (b.0 - a.0).to_radians();
    let x = dlng * lat.cos();
    let y = dlat;
    6_378_137.0 * (x * x + y * y).sqrt()
}

fn normalize_points(points: Vec<(f64, f64)>, route_type: &str) -> AppResult<Vec<(f64, f64)>> {
    let mut clean: Vec<(f64, f64)> = Vec::new();
    for (lng, lat) in points {
        if !(-180.0..=180.0).contains(&lng) || !(-90.0..=90.0).contains(&lat) {
            return Err(AppError::new("存在无效经纬度"));
        }
        if clean.is_empty() || distance_m(*clean.last().unwrap(), (lng, lat)) >= 0.5 {
            clean.push((lng, lat));
        }
    }
    if route_type == "loop" && clean.len() >= 2 {
        let d = distance_m(clean[0], *clean.last().unwrap());
        if d > 5.0 {
            return Err(AppError::new("轨迹未闭合：首尾距离必须不超过 5 米"));
        }
        if d > 0.01 {
            clean.push(clean[0]);
        }
    }
    Ok(clean)
}

fn validate_track(
    session: &CurrentSession,
    index: i64,
    points: Vec<(f64, f64)>,
    route_type: &str,
) -> AppResult<(Vec<(f64, f64)>, f64, Value)> {
    let clean = normalize_points(points, route_type)?;
    if route_type == "loop" {
        if clean.len() < 4 {
            return Err(AppError::new("至少需要 3 个不同轨迹点，并闭合成一圈"));
        }
    } else if clean.len() < 2 {
        return Err(AppError::new("折返路线至少需要 2 个轨迹点"));
    }
    if index < 0 || index as usize >= session.run_areas.len() {
        return Err(AppError::new("跑区不存在"));
    }
    let area = session.run_areas[index as usize].clone();
    let meters: f64 = clean.windows(2).map(|w| distance_m(w[0], w[1])).sum();
    Ok((clean, (meters * 100.0).round() / 100.0, area))
}

fn parse_route_type(payload: &Value) -> AppResult<String> {
    let rt = p_str(payload, "route_type");
    let rt = if rt.trim().is_empty() { "loop".to_string() } else { rt.trim().to_string() };
    if rt != "loop" && rt != "out_and_back" {
        return Err(AppError::new("参数错误: route_type 只能是 loop 或 out_and_back"));
    }
    Ok(rt)
}

pub fn api_validate(payload: &Value) -> AppResult<Value> {
    let session = current_session()?;
    let index = p_i64(payload, "run_area_index", 0);
    if index < 0 {
        return Err(AppError::new("参数错误: run_area_index 不能为负"));
    }
    let points = parse_points(p_value(payload, "points").unwrap_or(&Value::Null))?;
    let route_type = parse_route_type(payload)?;
    let (clean, distance, area) = validate_track(&session, index, points, &route_type)?;
    let clean_json: Vec<Value> = clean.iter().map(|(lng, lat)| json!({"lng": lng, "lat": lat})).collect();
    Ok(json!({"points": clean_json, "distance_m": distance, "area": area}))
}

pub fn api_upload(payload: &Value) -> AppResult<Value> {
    let session = current_session()?;
    let index = p_i64(payload, "run_area_index", 0);
    if index < 0 {
        return Err(AppError::new("参数错误: run_area_index 不能为负"));
    }
    let points = parse_points(p_value(payload, "points").unwrap_or(&Value::Null))?;
    let route_type = parse_route_type(payload)?;
    let name = p_trim(payload, "name");
    if name.is_empty() {
        return Err(AppError::new("参数错误: name 不能为空"));
    }
    let (clean, distance, area) = validate_track(&session, index, points, &route_type)?;
    let ra_name = {
        let from_area = area.get("raName").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        if from_area.is_empty() { name.clone() } else { from_area }
    };
    let req_code = p_trim(payload, "school_code");
    let school_code = paths::check_path_part(
        "school_code",
        if req_code.is_empty() { &session.school_code } else { &req_code },
    )
    .map_err(AppError::new)?;
    if school_code != session.school_code {
        log_warn!(
            "[upload] 会话学校={} 与请求学校={} 不一致，按请求学校落盘",
            session.school_code,
            school_code
        );
    }
    let track_value: Value = Value::Array(clean.iter().map(|(lng, lat)| json!([lng, lat])).collect());
    let overwrite = p_bool(payload, "overwrite");
    let overwrite_file = p_trim(payload, "overwrite_file");
    let data = records::track_upload(
        &school_code,
        &ra_name,
        &track_value,
        &name,
        overwrite,
        &overwrite_file,
    )?;
    Ok(json!({"name": name, "distance_m": distance, "message": data}))
}

pub fn api_resume(school_code: &str, run_areas: &Value) -> AppResult<Value> {
    let code = paths::check_path_part("school_code", school_code).map_err(AppError::new)?;
    let arr = run_areas
        .as_array()
        .ok_or_else(|| AppError::new("run_areas 格式错误"))?;
    let areas: Vec<Value> = arr.iter().filter(|a| a.is_object()).take(100).cloned().collect();
    let count = areas.len();
    set_current(&code, areas);
    Ok(json!({"school_code": code, "run_areas": count}))
}

pub fn api_track_query(school_code: &str, ra_name: &str, file: &str) -> AppResult<Value> {
    records::api_track_query(school_code, ra_name, file)
}

pub fn api_track_select(school_code: &str, ra_name: &str, files: &Value) -> AppResult<Value> {
    records::api_track_select(school_code, ra_name, files)
}

pub fn api_track_status(school_code: &str, ra_names: &[String]) -> AppResult<Value> {
    records::api_track_status(school_code, ra_names)
}

// ── 人脸方案 / 照片 ─────────────────────────────────────────────────

fn faces_dir() -> PathBuf {
    paths::data_dir().join("faces")
}

fn face_files() -> Vec<PathBuf> {
    let dir = faces_dir();
    let Ok(rd) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|s| s.to_str())
                    .map(|s| s.eq_ignore_ascii_case("jpg"))
                    .unwrap_or(false)
        })
        .collect();
    files.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    files
}

pub fn api_face_list(payload: &Value) -> Value {
    let profiles = faces::status();
    let active = profiles.get("active").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let mut profile = p_trim(payload, "profile");
    if profile.is_empty() {
        profile = active.clone();
    }
    let mut names: Vec<String> = Vec::new();
    if let Some(rows) = profiles.get("profiles").and_then(|v| v.as_array()) {
        if let Some(row) = rows.iter().find(|r| r.get("name").and_then(|v| v.as_str()) == Some(profile.as_str())) {
            if let Some(photos) = row.get("photos").and_then(|v| v.as_array()) {
                for ph in photos {
                    if let Some(s) = ph.as_str() {
                        names.push(s.to_string());
                    }
                }
            }
        }
    }
    let photos: Vec<Value> = face_files()
        .into_iter()
        .filter(|p| {
            p.file_name()
                .and_then(|s| s.to_str())
                .map(|n| names.iter().any(|x| x == n))
                .unwrap_or(false)
        })
        .filter_map(|p| {
            let name = p.file_name()?.to_str()?.to_string();
            let size = fs::metadata(&p).ok()?.len();
            Some(json!({"name": name, "size": size}))
        })
        .collect();
    json!({
        "photos": photos,
        "profiles": profiles.get("profiles").cloned().unwrap_or(json!([])),
        "active": active,
    })
}

pub fn api_face_add(payload: &Value) -> AppResult<Value> {
    let raw_b64 = p_str(payload, "data_base64");
    let b64 = raw_b64.split(',').last().unwrap_or("").trim().to_string();
    if b64.is_empty() {
        return Err(AppError::new("照片数据为空"));
    }
    let raw = base64::engine::general_purpose::STANDARD
        .decode(b64.as_bytes())
        .map_err(|_| AppError::new("照片数据无法解析"))?;
    let check = faces::validate(&raw);
    if check.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        let errs = check
            .get("errors")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect::<Vec<_>>()
                    .join("；")
            })
            .unwrap_or_default();
        return Err(AppError::new(if errs.is_empty() { "照片校验未通过".to_string() } else { errs }));
    }
    let dir = faces_dir();
    fs::create_dir_all(&dir).map_err(|e| AppError::new(format!("保存照片失败：{}", e)))?;
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let name = format!("face_{}.jpg", millis);
    fs::write(dir.join(&name), &raw).map_err(|e| AppError::new(format!("保存照片失败：{}", e)))?;
    let mut profile = p_trim(payload, "profile");
    if profile.is_empty() {
        let st = faces::status();
        let active = st.get("active").and_then(|v| v.as_str()).unwrap_or("");
        profile = if active.is_empty() { "方案一".to_string() } else { active.to_string() };
    }
    let st = faces::status();
    let has_profiles = st
        .get("profiles")
        .and_then(|v| v.as_array())
        .map(|a| !a.is_empty())
        .unwrap_or(false);
    if !has_profiles {
        faces::add_profile(&profile).map_err(|e| AppError::new(format!("照片已保存，但加入方案失败：{}", e)))?;
    } else {
        let exists = st
            .get("profiles")
            .and_then(|v| v.as_array())
            .map(|rows| rows.iter().any(|r| r.get("name").and_then(|v| v.as_str()) == Some(profile.as_str())))
            .unwrap_or(false);
        if !exists {
            faces::add_profile(&profile).map_err(|e| AppError::new(format!("照片已保存，但加入方案失败：{}", e)))?;
            faces::select_profile(&profile).map_err(|e| AppError::new(format!("照片已保存，但加入方案失败：{}", e)))?;
        }
    }
    faces::add_photo(&profile, &name)
        .map_err(|e| AppError::new(format!("照片已保存，但加入方案失败：{}", e)))?;
    let warning = check.get("warning").and_then(|v| v.as_str()).unwrap_or("").to_string();
    Ok(json!({"name": name, "warning": warning}))
}

pub fn api_face_delete(payload: &Value) -> AppResult<Value> {
    let name = Path::new(&p_str(payload, "name"))
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let f = faces_dir().join(&name);
    if name.is_empty() || !f.is_file() {
        return Err(AppError::new("文件不存在"));
    }
    let mut profile = p_trim(payload, "profile");
    if profile.is_empty() {
        profile = faces::status()
            .get("active")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
    }
    faces::remove_photo(&profile, &name).map_err(AppError::new)?;
    Ok(json!({"ok": true, "profile": profile, "removed": name}))
}

pub fn api_face_get(payload: &Value) -> AppResult<Value> {
    let name = Path::new(&p_str(payload, "name"))
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let f = faces_dir().join(&name);
    if name.is_empty() || !f.is_file() {
        return Err(AppError::new("文件不存在"));
    }
    let raw = fs::read(&f).map_err(|e| AppError::new(format!("读取照片失败：{}", e)))?;
    Ok(json!({"name": name, "data_base64": base64::engine::general_purpose::STANDARD.encode(raw)}))
}

pub fn api_face_next() -> AppResult<Value> {
    let files = face_files();
    if files.is_empty() {
        return Err(AppError::new("没有人脸照片"));
    }
    let random_idx;
    let pick = if crate::license::is_activated() {
        let dir = faces_dir();
        let cursor = dir.join(".cursor");
        let idx = fs::read_to_string(&cursor)
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(0);
        let pick = &files[idx % files.len()];
        let _ = fs::write(&cursor, (idx + 1).to_string());
        pick
    } else {
        // 未激活：不去重、不轮换，每次随机取一张，不推进游标
        random_idx = rand::Rng::gen_range(&mut rand::thread_rng(), 0..files.len());
        &files[random_idx]
    };
    let raw = fs::read(pick).map_err(|e| AppError::new(format!("读取照片失败：{}", e)))?;
    let name = pick.file_name().and_then(|s| s.to_str()).unwrap_or("").to_string();
    Ok(json!({"name": name, "data_base64": base64::engine::general_purpose::STANDARD.encode(raw)}))
}

// ── GUI 桥接统一分发 ───────────────────────────────────────────────

fn normalize_payload(payload: &Value) -> Value {
    match payload {
        Value::Null => json!({}),
        Value::String(s) => serde_json::from_str::<Value>(s).unwrap_or_else(|_| json!({})),
        Value::Object(_) => payload.clone(),
        _ => json!({}),
    }
}

/// 业务方法入口：返回结果对象；失败返回 `{"__error": 消息}`。
/// 未激活不再拦截入口，未激活的功能限制由各业务点自行降级。
pub fn bridge_call(method: &str, raw_payload: &Value) -> Value {
    if method == "__ping" {
        return json!({"ok": true, "pong": true});
    }
    if method.is_empty() || method.starts_with('_') {
        return err_val(format!("不支持的调用: {}", method));
    }
    let payload = normalize_payload(raw_payload);
    match method {
        "activation_status" => license().status(),
        "activation_activate" => {
            let token = {
                let a = p_str(&payload, "code");
                if a.is_empty() { p_str(&payload, "token") } else { a }
            };
            match license().activate(&token) {
                Ok(v) => v,
                Err(e) => err_val(e.to_string()),
            }
        }
        "status" => {
            let mut d = api_status();
            d["cache"] = school::school_cache_status();
            d["stale"] = json!(school::session_stale());
            d["version"] = json!(upstream::version());
            d
        }
        "schools" => api_schools(),
        "set_app_version" => finish_res(api_set_app_version(&payload)),
        "device_models" => api_device_models(),
        "device_uuid" => api_device_uuid(),
        "run_options_get" => run_options::load_run_options(&p_str(&payload, "school_code")),
        "run_options_save" => {
            let school_code = p_str(&payload, "school_code");
            let mut raw = payload.clone();
            if let Some(obj) = raw.as_object_mut() {
                obj.remove("school_code");
            }
            finish_res(run_options::save_run_options(&raw, &school_code))
        }
        "login" => bridge_login(&payload),
        "sport_info" => finish_res(api_sport_info(&payload)),
        "have_yd_info" => finish_res(api_have_yd_info(&payload)),
        "yun_run" => match runner::YunRunRequest::from_value(&payload) {
            Ok(req) => finish_res(runner::api_yun_run(&req)),
            Err(e) => err_val(e.detail),
        },
        "record_list" => finish_res(records::api_record_list_from_payload(&payload)),
        "record_import" => finish_res(records::api_record_import_from_payload(&payload)),
        "preflight" => match run_options::PreflightRequest::from_value(&payload) {
            Ok(req) => finish_res(run_options::api_preflight(&req)),
            Err(e) => err_val(e.detail),
        },
        "route_health" => run_options::api_route_health(),
        "task" => finish_res(runner::api_get_task(&p_str(&payload, "task_id"))),
        "task_list" => runner::api_task_list(),
        "run_record_detail" => finish_res(api_run_record_detail_from_payload(&payload)),
        "session_restore" => session_restore(&payload),
        "logout" => api_logout(),
        "replay_state" => records::api_replay_state(&p_str(&payload, "school_code"), &p_str(&payload, "user")),
        "js_error" => {
            let message: String = p_str(&payload, "message").trim().chars().take(500).collect();
            if !message.is_empty() {
                let href: String = p_str(&payload, "href").trim().chars().take(60).collect();
                log_warn!("[ui] {}（{}）", message, if href.is_empty() { "-".to_string() } else { href });
            }
            json!({"ok": true})
        }
        "daily_run" => records::api_daily_run(&payload),
        "face_profiles_status" => faces::status(),
        "face_profile_add" => finish_str(faces::add_profile(&p_str(&payload, "name"))),
        "face_profile_select" => finish_str(faces::select_profile(&p_str(&payload, "name"))),
        "face_profile_rename" => {
            finish_str(faces::rename_profile(&p_str(&payload, "old"), &p_str(&payload, "new")))
        }
        "face_profile_delete" => finish_str(faces::remove_profile(&p_str(&payload, "name"))),
        "face_profile_photo_remove" => {
            finish_str(faces::remove_photo(&p_str(&payload, "profile"), &p_str(&payload, "name")))
        }
        "credentials_status" => secure_store::status(),
        "credentials_clear" => secure_store::clear(),
        "export_records" => finish_res(api_export_records(&payload)),
        "paths" => api_paths(),
        "logs_tail" => api_logs_tail(&payload),
        "save_console_text" => finish_res(api_save_console_text(&payload)),
        "validate" => finish_res(api_validate(&payload)),
        "upload" => finish_res(api_upload(&payload)),
        "resume" => {
            let mut p = payload.clone();
            if p.get("token").and_then(|v| v.as_str()).map(|s| s.is_empty()).unwrap_or(true) {
                if let Ok(sess) = accounts::get_session("") {
                    if let Some(obj) = p.as_object_mut() {
                        for k in ["token", "school_code", "run_areas", "uuid", "device_name", "user"] {
                            if let Some(v) = sess.get(k) {
                                obj.entry(k.to_string()).or_insert_with(|| v.clone());
                            }
                        }
                        if obj.get("token").and_then(|v| v.as_str()).unwrap_or("").is_empty() {
                            if let Some(t) = sess.get("token") {
                                obj.insert("token".into(), t.clone());
                            }
                        }
                        if obj.get("school_code").and_then(|v| v.as_str()).unwrap_or("").is_empty() {
                            if let Some(sc) = sess.get("school_code") {
                                obj.insert("school_code".into(), sc.clone());
                            }
                        }
                        if obj.get("run_areas").map(|v| v.is_null()).unwrap_or(true) {
                            if let Some(ra) = sess.get("run_areas") {
                                obj.insert("run_areas".into(), ra.clone());
                            }
                        }
                    }
                }
            }
            let code = p_str(&p, "school_code");
            let areas = p.get("run_areas").cloned().unwrap_or(json!([]));
            match api_resume(&code, &areas) {
                Ok(d) => {
                    let c = d.get("school_code").and_then(|v| v.as_str()).unwrap_or(&code).to_string();
                    school::clear_school_stale(&c);
                    d
                }
                Err(e) => err_val(e.detail),
            }
        }
        "track_query" => finish_res(api_track_query(
            &p_str(&payload, "school_code"),
            &p_str(&payload, "ra_name"),
            &p_str(&payload, "file"),
        )),
        "track_select" => {
            let files = payload.get("files").cloned().unwrap_or(Value::Null);
            finish_res(api_track_select(
                &p_str(&payload, "school_code"),
                &p_str(&payload, "ra_name"),
                &files,
            ))
        }
        "track_status" => {
            let names = payload.get("ra_names").cloned().unwrap_or(json!([]));
            let Some(arr) = names.as_array() else {
                return err_val("ra_names 必须是数组");
            };
            let list: Vec<String> = arr.iter().map(|v| v.as_str().unwrap_or("").to_string()).collect();
            finish_res(api_track_status(&p_str(&payload, "school_code"), &list))
        }
        "takeover_start" => {
            let mut code = p_trim(&payload, "school_code");
            if code.is_empty() {
                code = school::session_code();
            }
            takeover::start(p_bool(&payload, "clear_log"), code)
        }
        "takeover_poll" => takeover::poll(),
        "takeover_cancel" => takeover::cancel(),
        "takeover_manual" => {
            let mut code = p_trim(&payload, "school_code");
            if code.is_empty() {
                code = school::session_code();
            }
            takeover::manual_token(&p_str(&payload, "token"), &code)
        }
        "takeover_install_adb" => takeover::install_adb(),
        "face_list" => api_face_list(&payload),
        "face_add" => finish_res(api_face_add(&payload)),
        "face_delete" => finish_res(api_face_delete(&payload)),
        "face_get" => finish_res(api_face_get(&payload)),
        "face_next" => finish_res(api_face_next()),
        _ => err_val(format!("不支持的调用: {}", method)),
    }
}

/// 运行期所有后台任务是否都已空闲（退出时可参考）。
pub fn has_active_work() -> bool {
    runner::has_active_tasks()
}
