//! 上游云运动平台协议：SM4/SM2 加密请求、学校列表、登录、跑步上报与人脸接口。
//!
//! 与原 Python 版 `upstream.py` 字段、路径、重试策略保持一致，但全部改为同步阻塞实现，
//! 由上层（后台任务线程 / 工作线程池）调用，绝不在界面线程上执行网络请求。

use crate::error::{AppError, AppResult};
use crate::{log_error, log_info, log_warn};
use crate::track;
use base64::Engine;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use rand::seq::SliceRandom;
use rand::Rng;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const VERSION_BASELINE: &str = "3.6.7";
pub const DEVICE_MODELS: [&str; 10] = [
    "vivo(V2366GA)",
    "vivo(V2415A)",
    "vivo(V2509A)",
    "Xiaomi(24129PN74C)",
    "Xiaomi(25019PNF3C)",
    "Xiaomi(25113PN0EC)",
    "Redmi(2407FRK8EC)",
    "Redmi(2510DRK44C)",
    "OPPO(PKZ110)",
    "iQOO(V2307A)",
];
const PUBLIC_KEY_B64: &str =
    "BDdKFsuBf51UObke1pEgfER17biBg/5r8slqE4s8oOa8lVesWgIUxsRc+AmZ72GcuJ56f7avnyJe3CJY4n00LU4=";
pub const SCHOOL_LIST_URL: &str = "https://sports.aiyyd.com:9011/api/app/lisshtcool";
const FACE_REQUEST_MAX: usize = 3;
const FACE_RETRY_WAIT_S: f64 = 2.0;
/// 慢速模式流式上报：一个小包最多覆盖的轨迹时长（秒）。
/// 真机 App 不会每两分钟才整批上传一次，而是边跑边按秒级节奏上传；
/// 这里把每批 61 个点再按该时长切片，到点才发，抽查刷脸也按真实时间触发。
const SLOW_STREAM_SLICE_SECONDS: i64 = 10;
const CONNECT_TIMEOUT_S: u64 = 10;
const READ_TIMEOUT_S: u64 = 30;
const WRITE_PATHS: [&str; 6] = [
    "/run/start",
    "/run/splitPointCheating",
    "/run/isStandard",
    "/run/finish",
    "/run/appFace/runFaceInfo",
    "/run/appFace/runFaceInfoComparison",
];

fn version_cell() -> &'static Mutex<String> {
    static V: OnceLock<Mutex<String>> = OnceLock::new();
    V.get_or_init(|| Mutex::new(VERSION_BASELINE.to_string()))
}

/// 当前上报版本（可在设置页热改，与原 Python 版 `upstream.VERSION` 对应）。
pub fn version() -> String {
    version_cell()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|e| e.into_inner().clone())
}

pub fn set_version(value: &str) -> String {
    let mut g = version_cell().lock().unwrap_or_else(|e| e.into_inner());
    let old = g.clone();
    *g = value.to_string();
    old
}

pub fn have_device_name() -> String {
    let idx = rand::thread_rng().gen_range(0..DEVICE_MODELS.len());
    DEVICE_MODELS[idx].to_string()
}

// ── 加密 ────────────────────────────────────────────────────────────

fn sm2_key() -> Result<&'static sm2::pke::EncryptingKey, String> {
    static KEY: OnceLock<Result<sm2::pke::EncryptingKey, String>> = OnceLock::new();
    KEY.get_or_init(|| {
        let raw = base64::engine::general_purpose::STANDARD
            .decode(PUBLIC_KEY_B64)
            .map_err(|e| format!("公钥 Base64 解析失败：{e}"))?;
        sm2::pke::EncryptingKey::from_sec1_bytes(&raw).map_err(|e| format!("SM2 公钥无效：{e}"))
    })
    .as_ref()
    .map_err(|e| e.clone())
}

/// SM2 加密：输出 base64(0x04 || C1 || C3 || C2)，与 gmssl `mode=1` 兼容。
pub fn encrypt_sm2(plain_text: &str) -> Result<String, String> {
    let key = sm2_key()?;
    let cipher = key
        .encrypt(&mut getrandom::SysRng, plain_text.as_bytes())
        .map_err(|e| format!("SM2 加密失败：{e}"))?;
    Ok(base64::engine::general_purpose::STANDARD.encode(cipher))
}

fn pkcs7_pad(data: &[u8]) -> Vec<u8> {
    let pad = 16 - (data.len() % 16);
    let mut out = Vec::with_capacity(data.len() + pad);
    out.extend_from_slice(data);
    out.extend(std::iter::repeat(pad as u8).take(pad));
    out
}

fn pkcs7_unpad(data: &[u8]) -> Vec<u8> {
    if data.is_empty() || data.len() % 16 != 0 {
        return data.to_vec();
    }
    let pad = *data.last().unwrap_or(&0) as usize;
    if pad == 0 || pad > 16 || pad > data.len() {
        return data.to_vec();
    }
    if data[data.len() - pad..].iter().any(|b| *b as usize != pad) {
        return data.to_vec();
    }
    data[..data.len() - pad].to_vec()
}

pub fn encrypt_sm4(value: &[u8], sm_key: &[u8; 16]) -> String {
    use sm4::cipher::{BlockEncrypt, KeyInit};
    let cipher = sm4::Sm4::new_from_slice(sm_key).expect("SM4 key size");
    let padded = pkcs7_pad(value);
    let mut out = Vec::with_capacity(padded.len());
    for chunk in padded.chunks(16) {
        let mut block = sm4::cipher::generic_array::GenericArray::clone_from_slice(chunk);
        cipher.encrypt_block(&mut block);
        out.extend_from_slice(&block);
    }
    base64::engine::general_purpose::STANDARD.encode(out)
}

fn parse_json_or_string(text: &str) -> Value {
    match serde_json::from_str::<Value>(text) {
        Ok(v) => v,
        Err(_) => Value::String(text.to_string()),
    }
}

pub fn decrypt_sm4(sm4_key: &[u8; 16], data_base64: &str) -> Value {
    use sm4::cipher::{BlockDecrypt, KeyInit};
    let trimmed = data_base64.trim();
    // 上游可能把密文包成 JSON 字符串返回（body 形如 "base64..."）。
    // 旧 Python 版靠 b64decode 默认忽略引号/空白字符才没暴露；这里先剥掉外层引号，
    // 再清掉非 base64 字符并补齐 padding，兼容两种返回形态。
    let inner = if trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2 {
        serde_json::from_str::<String>(trimmed).unwrap_or_else(|_| trimmed.trim_matches('"').to_string())
    } else {
        trimmed.to_string()
    };
    let cleaned: String = inner
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=' | '-' | '_'))
        .collect();
    let mut padded = cleaned.trim_end_matches('=').to_string();
    while padded.len() % 4 != 0 {
        padded.push('=');
    }
    let raw = match base64::engine::general_purpose::STANDARD.decode(&padded) {
        Ok(v) if !v.is_empty() && v.len() % 16 == 0 => v,
        _ => return parse_json_or_string(data_base64),
    };
    let cipher = match sm4::Sm4::new_from_slice(sm4_key) {
        Ok(c) => c,
        Err(_) => return parse_json_or_string(data_base64),
    };
    let mut decrypted = Vec::with_capacity(raw.len());
    for chunk in raw.chunks(16) {
        let mut block = sm4::cipher::generic_array::GenericArray::clone_from_slice(chunk);
        cipher.decrypt_block(&mut block);
        decrypted.extend_from_slice(&block);
    }
    let plain = pkcs7_unpad(&decrypted);
    let mut text = match String::from_utf8(plain.clone()) {
        Ok(t) => t,
        Err(_) => {
            // 少数接口会先 gzip 再 SM4
            let mut gz = GzDecoder::new(plain.as_slice());
            let mut out = String::new();
            if gz.read_to_string(&mut out).is_ok() {
                out
            } else {
                return parse_json_or_string(data_base64);
            }
        }
    };
    // Python json.loads 会忽略首尾空白；明文里若残留 NUL/控制尾字节也一并容忍
    let t = text.trim().trim_end_matches(|c: char| c.is_control()).trim();
    match serde_json::from_str::<Value>(t) {
        Ok(v) => v,
        Err(_) => {
            text.clear();
            parse_json_or_string(data_base64)
        }
    }
}

fn random_key_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::thread_rng().fill(&mut buf[..]);
    hex::encode(buf)
}

fn generate_sm4_key() -> [u8; 16] {
    let mut key = [0u8; 16];
    let hex_key = random_key_hex(16);
    let raw = hex::decode(hex_key).unwrap_or_default();
    for (i, b) in raw.iter().take(16).enumerate() {
        key[i] = *b;
    }
    key
}

pub fn md5_hex(data: &str) -> String {
    format!("{:x}", md5::compute(data.as_bytes()))
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn new_uuid_v4_upper() -> String {
    let mut b: [u8; 16] = rand::thread_rng().gen();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let raw = hex::encode(b);
    format!(
        "{}-{}-{}-{}-{}",
        &raw[0..8],
        &raw[8..12],
        &raw[12..16],
        &raw[16..20],
        &raw[20..32]
    )
    .to_uppercase()
}

pub fn requests_headers(uuid: &str, device_name: &str, token: &str) -> Vec<(&'static str, String)> {
    let utc = now_secs().to_string();
    let request_uuid = new_uuid_v4_upper();
    let sign_raw = format!(
        "platform=android&utc={utc}&uuid={request_uuid}&appsecret=0h1UIfMDSc7piesRINRXXfkE"
    );
    vec![
        ("token", token.to_string()),
        ("isApp", "app".to_string()),
        ("deviceId", uuid.to_string()),
        ("deviceName", device_name.to_string()),
        ("version", version()),
        ("sysVersion", "15".to_string()),
        ("platform", "android".to_string()),
        ("uuid", request_uuid),
        ("utc", utc),
        ("sign", md5_hex(&sign_raw)),
        ("Content-Type", "application/json; charset=utf-8".to_string()),
        ("Connection", "Keep-Alive".to_string()),
        ("Accept-Encoding", "gzip".to_string()),
        ("User-Agent", "okhttp/4.9.1".to_string()),
    ]
}

fn http_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(CONNECT_TIMEOUT_S))
            .timeout_read(Duration::from_secs(READ_TIMEOUT_S))
            .timeout_write(Duration::from_secs(READ_TIMEOUT_S))
            .build()
    })
}

/// 发送 POST，返回 (状态码, 响应文本)；网络层失败返回 Err(text)。
fn http_post(url: &str, body: &[u8], headers: &[(&str, String)]) -> Result<(u16, String), String> {
    let mut req = http_agent().post(url);
    for (k, v) in headers {
        req = req.set(k, v);
    }
    match req.send_bytes(body) {
        Ok(resp) => {
            let status = resp.status();
            let text = resp.into_string().map_err(|e| e.to_string())?;
            Ok((status, text))
        }
        Err(ureq::Error::Status(code, resp)) => {
            let text = resp.into_string().unwrap_or_default();
            Ok((code, text))
        }
        Err(e) => Err(e.to_string()),
    }
}

fn is_write_url(url: &str) -> bool {
    let trimmed = url.trim_end_matches('/');
    WRITE_PATHS.iter().any(|p| trimmed.ends_with(p))
}

/// 加密并发送业务请求：自动加密 SM4 密钥/载荷，按状态码与写接口策略重试。
/// 任何失败返回 None（与 Python 版 `creat_request_async` 语义一致）。
pub fn creat_request(
    url: &str,
    data: &[u8],
    uuid: &str,
    device_name: &str,
    token: &str,
) -> Option<Value> {
    let max_retries: usize = if is_write_url(url) { 0 } else { 3 };
    let key_bytes = generate_sm4_key();
    let key_b64 = base64::engine::general_purpose::STANDARD.encode(key_bytes);
    let cipher_key = match encrypt_sm2(&key_b64) {
        Ok(v) => v,
        Err(e) => {
            log_error!("[creat_request] SM2 加密失败 url={} err={}", url, e);
            return None;
        }
    };
    let content = encrypt_sm4(data, &key_bytes);
    let body = serde_json::to_vec(&json!({
        "cipherKey": cipher_key,
        "content": content,
    }))
    .unwrap_or_default();
    let headers = requests_headers(uuid, device_name, token);

    let mut last_err = String::from("未知错误");
    for attempt in 0..=max_retries {
        match http_post(url, &body, &headers) {
            Ok((status, text)) => {
                if status >= 500 {
                    last_err = format!("服务器错误 {status}");
                } else if status >= 400 {
                    log_warn!("[creat_request] {} 客户端错误 {}", url, status);
                    return None;
                } else {
                    return Some(decrypt_sm4(&key_bytes, text.trim()));
                }
            }
            Err(e) => {
                last_err = e;
            }
        }
        if attempt < max_retries {
            let base = 1.0_f64 * 2_f64.powi(attempt as i32);
            let wait = base + rand::thread_rng().gen_range(0.0..0.5);
            log_warn!(
                "[creat_request] 第{}次重试 url={} 等待{:.1}s 原因={}",
                attempt + 1,
                url,
                wait,
                last_err
            );
            std::thread::sleep(Duration::from_secs_f64(wait));
        }
    }
    log_error!(
        "[creat_request] 已达最大重试次数 url={} err={}",
        url,
        last_err
    );
    None
}

/// 单次只读请求（不重试、短超时），用于接管 token 的只读校验：
/// 网络抖动不应把好 token 判死，也不能在断网时卡住等待队列几十秒。
/// 返回 None 表示网络层失败/HTTP 错误（调用方应视为"无法判断"而非"已失效"）。
pub fn creat_request_once(
    url: &str,
    data: &[u8],
    uuid: &str,
    device_name: &str,
    token: &str,
) -> Option<Value> {
    let key_bytes = generate_sm4_key();
    let key_b64 = base64::engine::general_purpose::STANDARD.encode(key_bytes);
    let cipher_key = match encrypt_sm2(&key_b64) {
        Ok(v) => v,
        Err(e) => {
            log_warn!("[creat_request_once] SM2 加密失败 url={} err={}", url, e);
            return None;
        }
    };
    let content = encrypt_sm4(data, &key_bytes);
    let body = serde_json::to_vec(&json!({
        "cipherKey": cipher_key,
        "content": content,
    }))
    .unwrap_or_default();
    let headers = requests_headers(uuid, device_name, token);
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(6))
        .timeout_read(Duration::from_secs(15))
        .timeout_write(Duration::from_secs(15))
        .build();
    let mut req = agent.post(url);
    for (k, v) in &headers {
        req = req.set(k, v);
    }
    match req.send_bytes(&body) {
        Ok(resp) => {
            if resp.status() >= 400 {
                log_warn!("[creat_request_once] {} HTTP {}", url, resp.status());
                return None;
            }
            let text = resp.into_string().ok()?;
            Some(decrypt_sm4(&key_bytes, text.trim()))
        }
        Err(ureq::Error::Status(code, resp)) => {
            let _ = resp;
            log_warn!("[creat_request_once] {} 客户端错误 {}", url, code);
            None
        }
        Err(e) => {
            log_warn!("[creat_request_once] 网络失败 url={} err={}", url, e);
            None
        }
    }
}

// ── 基础工具 ────────────────────────────────────────────────────────

pub fn endpoint(base: &str, path: &str) -> String {
    format!(
        "{}/{}",
        base.trim_end_matches('/'),
        path.trim_start_matches('/')
    )
}

fn val_str(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn val_i64(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or_else(|_| {
            s.trim()
                .parse::<f64>()
                .map(|f| f as i64)
                .unwrap_or(0)
        }),
        Some(Value::Bool(b)) => {
            if *b {
                1
            } else {
                0
            }
        }
        _ => 0,
    }
}

fn round_to(v: f64, digits: i32) -> f64 {
    let p = 10_f64.powi(digits);
    (v * p).round() / p
}

// ── 学校列表 / 登录 ─────────────────────────────────────────────────

pub fn list_schools(uuid: &str, device_name: &str) -> Vec<Value> {
    let headers = requests_headers(uuid, device_name, "");
    let result = match http_post(SCHOOL_LIST_URL, b"", &headers) {
        Ok((status, text)) if (200..300).contains(&status) => {
            serde_json::from_str::<Value>(&text).ok()
        }
        Ok((status, _)) => {
            log_error!("[list_schools] 请求失败: HTTP {}", status);
            None
        }
        Err(e) => {
            log_error!("[list_schools] 请求失败: {}", e);
            None
        }
    };
    let Some(result) = result else {
        return Vec::new();
    };
    if result.get("code").and_then(|v| v.as_i64()) == Some(200) {
        return result
            .get("data")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
    }
    Vec::new()
}

fn login_path_cache() -> &'static Mutex<HashMap<String, String>> {
    static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn login_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn get_login_paths(school_code: &str, preferred_path: &str) -> Vec<String> {
    let mut paths: Vec<String> = match school_code {
        "100" => vec!["/login/appLoginHGD".into(), "/login/appLogin".into()],
        "106" => vec!["/login/appLoginCHZU".into(), "/login/appLogin".into()],
        _ => vec!["/login/appLogin".into()],
    };
    if !preferred_path.is_empty() {
        if let Some(pos) = paths.iter().position(|p| p == preferred_path) {
            paths.remove(pos);
        }
        paths.insert(0, preferred_path.to_string());
    }
    paths
}

/// 登录（密码或 token 均可走同一接口），返回 `{"token": ...}` 或 `{"msg": ...}`。
#[allow(clippy::too_many_arguments)]
pub fn login(
    user: &str,
    password: &str,
    uuid: &str,
    device_name: &str,
    school_url: &str,
    school_code: &str,
    preferred_path: &str,
    school_id: &str,
) -> Value {
    let upstream_id = if school_id.trim().is_empty() {
        school_code.trim()
    } else {
        school_id.trim()
    };
    let body = serde_json::to_vec(&json!({
        "password": password,
        "schoolId": upstream_id,
        "userName": user,
        "type": "1",
    }))
    .unwrap_or_default();

    // 登录本身不频繁；整段串行化避免同学校多路径缓存竞争，且只在后台线程调用。
    let _guard = login_lock().lock().unwrap_or_else(|e| e.into_inner());
    let cached_path = login_path_cache()
        .lock()
        .ok()
        .and_then(|m| m.get(school_code).cloned())
        .unwrap_or_default();
    let preferred = if cached_path.is_empty() {
        preferred_path
    } else {
        cached_path.as_str()
    };
    let paths = get_login_paths(school_code, preferred);
    let mut last_message = "登录失败".to_string();
    for path in paths {
        let url = endpoint(school_url, &path);
        let content = creat_request(&url, &body, uuid, device_name, "");
        let token = content
            .as_ref()
            .and_then(|c| c.get("data"))
            .and_then(|d| d.get("token"))
            .and_then(|t| t.as_str())
            .filter(|t| !t.is_empty())
            .map(|t| t.to_string());
        if let Some(token) = token {
            if let Ok(mut cache) = login_path_cache().lock() {
                cache.insert(school_code.to_string(), path.clone());
            }
            log_info!("[login] 登录端点成功: {}", path);
            return json!({"token": token});
        }
        if let Some(obj) = content.as_ref() {
            if let Some(msg) = obj.get("msg").and_then(|v| v.as_str()) {
                if !msg.is_empty() {
                    last_message = msg.to_string();
                }
            } else if let Some(s) = obj.as_str() {
                last_message = s.to_string();
            }
        }
        log_warn!("[login] 登录端点失败，尝试下一个: {}", path);
    }
    json!({"msg": last_message})
}

pub fn get_student_info(school_url: &str, uuid: &str, device_name: &str, token: &str) -> Value {
    let url = endpoint(school_url, "/login/getStudentInfo");
    let content = match creat_request(&url, b"", uuid, device_name, token) {
        Some(v) if v.get("code").and_then(|c| c.as_i64()) == Some(200) => v,
        _ => return json!({}),
    };
    let Some(data) = content.get("data").and_then(|d| d.as_object()) else {
        return json!({});
    };
    let field = |k: &str| -> String {
        data.get(k)
            .map(|v| match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => String::new(),
            })
            .unwrap_or_default()
    };
    let sex = match data.get("sex") {
        Some(Value::Number(n)) if n.as_i64() == Some(1) => "男",
        Some(Value::Number(n)) if n.as_i64() == Some(2) => "女",
        Some(Value::String(s)) if s == "1" => "男",
        Some(Value::String(s)) if s == "2" => "女",
        _ => "未知",
    };
    json!({
        "nickName": field("nickName"),
        "sex": sex,
        "realName": field("realName"),
        "studentId": field("userName"),
        "school": field("schoolName"),
        "campus": field("campusName"),
        "faculty": field("facName"),
        "major": field("pfsName"),
        "className": field("className"),
    })
}

pub fn get_home_run_info(
    school_url: &str,
    uuid: &str,
    device_name: &str,
    token: &str,
) -> AppResult<Option<Vec<Value>>> {
    let url = endpoint(school_url, "/run/getHomeRunInfo");
    let Some(content) = creat_request(&url, b"", uuid, device_name, token) else {
        return Ok(None);
    };
    if content.get("code").and_then(|c| c.as_i64()) == Some(401) {
        return Err(AppError::new("登录态已失效，请重新登录"));
    }
    let Some(data) = content.get("data").and_then(|d| d.as_object()) else {
        return Err(AppError::new("获取跑步活动信息失败：上游 data 格式异常"));
    };
    let cra_list = data
        .get("cralist")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if cra_list.is_empty() {
        return Err(AppError::new(format!(
            "cralist 为空，无法获取跑步活动信息（code={} msg={}）",
            val_str(content.get("code")),
            content
                .get("msg")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("无")
        )));
    }
    Ok(Some(cra_list))
}

pub fn get_home_run_stat(school_url: &str, uuid: &str, device_name: &str, token: &str) -> Value {
    let url = endpoint(school_url, "/run/getHomeRunInfo");
    let Some(content) = creat_request(&url, b"", uuid, device_name, token) else {
        return json!({});
    };
    if content.get("code").and_then(|c| c.as_i64()) == Some(401) {
        return json!({});
    }
    content
        .get("data")
        .filter(|d| d.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}))
}

// ── 跑步接口 ────────────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
pub fn run_start(
    school_url: &str,
    uuid: &str,
    token: &str,
    ra_run_area: &str,
    ra_type: &str,
    run_area_id: &str,
    device_name: &str,
) -> Value {
    let url = endpoint(school_url, "/run/start");
    let parameter = serde_json::to_vec(&json!({
        "raRunArea": ra_run_area,
        "raType": ra_type,
        "raId": run_area_id,
    }))
    .unwrap_or_default();
    let content = creat_request(&url, &parameter, uuid, device_name, token);
    let ok = content
        .as_ref()
        .map(|c| c.is_object() && c.get("code").and_then(|v| v.as_i64()) == Some(200))
        .unwrap_or(false);
    if !ok {
        let server_msg = match &content {
            None => "接口请求失败".to_string(),
            Some(c) if c.is_object() => c
                .get("msg")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("接口请求失败")
                .to_string(),
            Some(_) => "接口请求失败".to_string(),
        };
        log_warn!(
            "[run/start] 失败 -> code={} msg={} data={}",
            content
                .as_ref()
                .map(|c| val_str(c.get("code")))
                .unwrap_or_default(),
            server_msg,
            content
                .as_ref()
                .map(|c| c.get("data").cloned().unwrap_or(Value::Null))
                .unwrap_or(Value::Null)
        );
        return json!({
            "id": Value::Null,
            "recordStartTime": Value::Null,
            "ip": Value::Null,
            "warnContent": server_msg,
            "raId": Value::Null,
        });
    }
    let info = content
        .as_ref()
        .and_then(|c| c.get("data"))
        .and_then(|d| d.as_object())
        .cloned();
    let Some(info) = info else {
        return json!({
            "id": Value::Null,
            "recordStartTime": Value::Null,
            "ip": Value::Null,
            "warnContent": "上游 data 格式异常",
            "raId": Value::Null,
        });
    };
    let pick = |k: &str| info.get(k).cloned().unwrap_or(Value::Null);
    json!({
        "id": pick("id"),
        "recordStartTime": pick("recordStartTime"),
        "ip": pick("ip"),
        "warnContent": pick("warnContent"),
        "raId": pick("raId"),
        "faceTime": pick("faceTime"),
        "randomList": info.get("randomList").cloned().unwrap_or_else(|| json!([])),
    })
}

pub fn split_point_cheating(
    school_url: &str,
    token: &str,
    y_point: &Value,
    uuid: &str,
    device_name: &str,
) {
    let url = endpoint(school_url, "/run/splitPointCheating");
    let plain = serde_json::to_vec(y_point).unwrap_or_default();
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    let data = match encoder.write_all(&plain).and_then(|_| encoder.finish()) {
        Ok(v) => v,
        Err(_) => plain,
    };
    let _ = creat_request(&url, &data, uuid, device_name, token);
}

pub fn is_standard(
    school_url: &str,
    uuid: &str,
    token: &str,
    device_name: &str,
    generate_data: &str,
) {
    let url = endpoint(school_url, "/run/isStandard");
    let _ = creat_request(&url, generate_data.as_bytes(), uuid, device_name, token);
}

pub fn finish(
    school_url: &str,
    token: &str,
    generate_data: &str,
    uuid: &str,
    device_name: &str,
) -> String {
    let url = endpoint(school_url, "/run/finish");
    let content = creat_request(&url, generate_data.as_bytes(), uuid, device_name, token);
    match content {
        None => "finish 请求失败".to_string(),
        Some(Value::Object(obj)) => obj
            .get("msg")
            .and_then(|v| v.as_str())
            .unwrap_or("未知结果")
            .to_string(),
        Some(_) => "上游返回格式异常".to_string(),
    }
}

pub fn file_to_base64(path: &str) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("读取人脸照片失败（{path}）：{e}"))?;
    Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
}

pub fn start_face_run(
    school_url: &str,
    uuid: &str,
    token: &str,
    ra_run_area: &str,
    device_name: &str,
) -> Result<String, String> {
    let url = endpoint(school_url, "/run/getRlStatus");
    let parameter = serde_json::to_vec(&json!({"raRunArea": ra_run_area}))
        .map_err(|e| format!("getRlStatus 请求构造失败：{}", e))?;
    let content = creat_request(&url, &parameter, uuid, device_name, token)
        .ok_or_else(|| "getRlStatus 请求失败（网络异常或服务端返回错误）".to_string())?;
    let code = content.get("code").and_then(|c| c.as_i64());
    if code != Some(200) {
        return Err(format!(
            "getRlStatus 返回异常 code={} msg={}",
            code.map(|c| c.to_string())
                .unwrap_or_else(|| "None".to_string()),
            val_str(content.get("msg"))
        ));
    }
    content
        .get("data")
        .and_then(|d| d.get("runFaceStudentStatus"))
        .and_then(|s| s.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| "getRlStatus 未返回 runFaceStudentStatus".to_string())
}

pub fn face_run_add_face(
    school_url: &str,
    uuid: &str,
    token: &str,
    face_base_data: &str,
    device_name: &str,
) -> Value {
    let url = endpoint(school_url, "/run/appFace/runFaceInfo");
    let parameter = serde_json::to_vec(&json!({"faceBaseData": face_base_data})).unwrap_or_default();
    creat_request(&url, &parameter, uuid, device_name, token).unwrap_or(Value::Null)
}

pub fn face_run_compare_face(
    school_url: &str,
    uuid: &str,
    token: &str,
    face_base_data: &str,
    record_id: &str,
    device_name: &str,
) -> Value {
    let url = endpoint(school_url, "/run/appFace/runFaceInfoComparison");
    let parameter = serde_json::to_vec(&json!({
        "faceBaseData": face_base_data,
        "recordId": record_id,
    }))
    .unwrap_or_default();
    creat_request(&url, &parameter, uuid, device_name, token).unwrap_or(Value::Null)
}

pub fn list_xn_year_xq_by_student_id(
    school_url: &str,
    token: &str,
    uuid: &str,
    device_name: &str,
) -> Vec<Value> {
    let url = endpoint(school_url, "/run/listXnYearXqByStudentId");
    let content = creat_request(&url, b"", uuid, device_name, token);
    content
        .and_then(|c| c.get("data").cloned())
        .and_then(|d| d.as_array().cloned())
        .unwrap_or_default()
}

pub fn crs_reocord_info_list(
    school_url: &str,
    token: &str,
    uuid: &str,
    device_name: &str,
    table_name: &str,
) -> Value {
    let url = endpoint(school_url, "/run/crsReocordInfoList");
    let data = serde_json::to_vec(&json!({"tableName": table_name})).unwrap_or_default();
    creat_request(&url, &data, uuid, device_name, token).unwrap_or(Value::Null)
}

pub fn have_yd_info(school_url: &str, token: &str, uuid: &str, device_name: &str) -> Value {
    let xn_list = list_xn_year_xq_by_student_id(school_url, token, uuid, device_name);
    let Some(first) = xn_list.first() else {
        return json!({});
    };
    let table_name = val_str(first.get("value"));
    crs_reocord_info_list(school_url, token, uuid, device_name, &table_name)
}

pub fn get_sport_detail(school_url: &str, token: &str, uuid: &str, device_name: &str) -> Value {
    let stat = get_home_run_stat(school_url, uuid, device_name, token);
    let mut term = String::new();
    let mut records = json!({});
    let xn_list = list_xn_year_xq_by_student_id(school_url, token, uuid, device_name);
    if let Some(first) = xn_list.first() {
        term = val_str(first.get("value"));
        let raw = crs_reocord_info_list(school_url, token, uuid, device_name, &term);
        if !raw.is_null() {
            records = raw;
        } else {
            records = have_yd_info(school_url, token, uuid, device_name);
        }
    } else {
        records = have_yd_info(school_url, token, uuid, device_name);
    }
    json!({"stat": stat, "records": records, "term": term})
}

// ── 上报包构造 ──────────────────────────────────────────────────────

fn num_of(v: Option<&Value>, default: f64) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(default),
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(default),
        _ => default,
    }
}

fn int_of(v: Option<&Value>, default: i64) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(default),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(default),
        _ => default,
    }
}

fn compute_pace(distance_m: f64, duration_s: f64) -> f64 {
    if distance_m <= 0.0 || duration_s <= 0.0 {
        0.0
    } else {
        (duration_s / 60.0) / (distance_m / 1000.0)
    }
}

/// 从已建好的批里切出一段，重算包级增量字段（对应 Python `build_payload_from_card_points`）。
pub fn build_payload_from_card_points(
    batch: &Value,
    points: &[Value],
    previous_last_point: Option<&Value>,
) -> Option<Value> {
    if points.is_empty() {
        return None;
    }
    let prev_step = int_of(previous_last_point.and_then(|p| p.get("runStep")), 0);
    let prev_time = int_of(previous_last_point.and_then(|p| p.get("runTime")), 0);
    let prev_mileage = num_of(previous_last_point.and_then(|p| p.get("runMileage")), 0.0);
    let last = points.last()?;
    let step_number = int_of(last.get("runStep"), 0) - prev_step;
    let times = int_of(last.get("runTime"), 0) - prev_time;
    let mileage = num_of(last.get("runMileage"), 0.0) - prev_mileage;
    if step_number < 0 || times <= 0 || mileage <= 0.0 {
        return None;
    }
    let mut obj: Map<String, Value> = batch.as_object()?.clone();
    obj.insert("StepNumber".into(), json!(step_number));
    obj.insert("cardPointList".into(), Value::Array(points.to_vec()));
    obj.insert("mileage".into(), json!(mileage));
    obj.insert(
        "speeds".into(),
        json!(compute_pace(mileage, times as f64)),
    );
    obj.insert(
        "strides".into(),
        json!(if step_number > 0 {
            mileage / step_number as f64
        } else {
            0.0
        }),
    );
    obj.insert(
        "runSteps".into(),
        json!(step_number as f64 / (times as f64 / 60.0)),
    );
    obj.insert("times".into(), json!(times));
    Some(Value::Object(obj))
}

#[allow(clippy::too_many_arguments)]
pub fn build_finish_from_batches(
    batches: &[Value],
    device_name: &str,
    ra_run_area: &str,
    ra_type: &str,
    record_id: &str,
    record_start_time: &str,
    ra_id: &str,
    card_points: &[String],
    ra_dislikes: i64,
    app_no_qualified_reason: Option<&str>,
) -> Value {
    let all_card_points: Vec<Value> = batches
        .iter()
        .flat_map(|b| {
            b.get("cardPointList")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
        })
        .collect();
    let last = all_card_points.last().cloned().unwrap_or_else(|| json!({}));
    let total_mileage_m = num_of(last.get("runMileage"), 0.0);
    let total_time_s = int_of(last.get("runTime"), 0);
    let total_steps = int_of(last.get("runStep"), 0);
    let total_km = total_mileage_m / 1000.0;
    let pace = if total_km > 0.0 {
        (total_time_s as f64 / 60.0) / total_km
    } else {
        0.0
    };
    let cadence = if total_time_s > 0 {
        total_steps as f64 / (total_time_s as f64 / 60.0)
    } else {
        0.0
    };

    let manage_list: Vec<Value> = if !card_points.is_empty() {
        let chosen: Vec<String> = if ra_dislikes > 0 && (ra_dislikes as usize) < card_points.len() {
            let mut pool = card_points.to_vec();
            pool.shuffle(&mut rand::thread_rng());
            pool.truncate(ra_dislikes as usize);
            pool
        } else {
            card_points.to_vec()
        };
        chosen
            .into_iter()
            .enumerate()
            .map(|(i, pt)| json!({"point": pt, "marked": "Y", "index": i.to_string()}))
            .collect()
    } else {
        let all_points: Vec<String> = all_card_points
            .iter()
            .map(|p| val_str(p.get("point")))
            .collect();
        let take_n = all_points.len().min(5);
        let selected: Vec<String> = if take_n > 1 {
            (0..take_n)
                .map(|i| {
                    let idx = ((i as f64 * (all_points.len() - 1) as f64)
                        / (take_n - 1) as f64)
                        .round() as usize;
                    all_points[idx.min(all_points.len() - 1)].clone()
                })
                .collect()
        } else {
            all_points.iter().take(1).cloned().collect()
        };
        selected
            .into_iter()
            .enumerate()
            .map(|(i, pt)| json!({"point": pt, "marked": "Y", "index": i.to_string()}))
            .collect()
    };

    // 与 Python 版保持完全一致的字段顺序（真机报文里就是 shkScore 在前的紧凑 JSON）
    let extra_text = r#"{"shkScore":"0","shkName":"{}","devEnable":"0","rootEnable":"0","emulatorName":""}"#;
    let mut payload = json!({
        "manageList": manage_list,
        "recordMileage": format!("{:.2}", total_km),
        "recodeCadence": format!("{}", cadence as i64),
        "recodePace": format!("{:.2}", pace),
        "deviceName": device_name,
        "sysEdition": "Android_15",
        "appEdition": version(),
        "raIsStartPoint": "Y",
        "raIsEndPoint": "Y",
        "raRunArea": ra_run_area,
        "recodeDislikes": format!("{}", manage_list.len()),
        "raId": ra_id,
        "raType": ra_type,
        "id": record_id,
        "duration": total_time_s.to_string(),
        "recordStartTime": record_start_time,
        "remake": "0|{}",
        "extra": extra_text,
    });
    if let Some(reason) = app_no_qualified_reason {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("appNoQualifiedReason".into(), json!(reason));
        }
    }
    payload
}

/// 刷脸比对单次响应的判定结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FaceCompareVerdict {
    /// 服务端返回 data.status = "Y"，本次抽查通过
    Passed,
    /// 服务端明确判定不通过（data.status = "N"，或 code=200 但状态不是 "Y"）
    Failed,
    /// 接口异常/网络失败且没有明确结论，可按窗口补发
    Retryable,
}

/// 判定一次人脸比对响应：
/// - `data.status == "Y"`：通过
/// - `data.status == "N"`：服务器已明确判定不合格，绝不补发
/// - `code == 200` 但状态不是 `"Y"`：同样按不合格处理（与上游约定一致）
/// - 其余情况（无响应、非 200 且无明确状态）：只算接口异常，可补发
fn face_compare_verdict(res: &Value) -> FaceCompareVerdict {
    let code = res.get("code").and_then(|v| v.as_i64());
    let status = res
        .get("data")
        .filter(|d| d.is_object())
        .and_then(|d| d.get("status"))
        .and_then(|s| s.as_str());
    if status == Some("Y") {
        FaceCompareVerdict::Passed
    } else if status == Some("N") || code == Some(200) {
        FaceCompareVerdict::Failed
    } else {
        FaceCompareVerdict::Retryable
    }
}

/// 抽查点刷脸停留秒数：识别窗口内取一小段随机停留。
pub fn face_capture_seconds(face_time: &Value) -> f64 {
    let window = match face_time {
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        Value::String(s) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    };
    if window <= 0.0 {
        return 0.0;
    }
    let lo = (3.0_f64).min(window * 0.5);
    let hi = lo.max((8.0_f64).min(window * 0.2));
    let v = rand::thread_rng().gen_range(lo..=hi);
    round_to(v, 1)
}

// ── 一次完整跑步 ────────────────────────────────────────────────────

pub struct YunRunParams {
    pub school_url: String,
    pub school_code: String,
    pub school_id: String,
    pub uuid: String,
    pub device_name: String,
    pub token: String,
    pub target_distance: i64,
    pub user: String,
    pub pace_range_min_per_km: (f64, f64),
    pub cadence_range_spm: (f64, f64),
    pub stride_range: (f64, f64),
    pub style: Option<Value>,
    pub fast: bool,
    pub preferred_ra_name: Option<String>,
    pub face_image_paths: Vec<String>,
    pub track_files: Vec<String>,
    pub lane_m: f64,
    pub replay_points: Option<Vec<Value>>,
    /// 取消标志：由后台任务线程设置，逐批检查后尽快中止（避免退出登录后旧任务继续发包）。
    pub cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

fn ra_id_string(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn sleep_s(seconds: f64) {
    if seconds > 0.0 {
        std::thread::sleep(Duration::from_secs_f64(seconds));
    }
}

fn parse_plan_start(record_start_time: &str) -> i64 {
    use chrono::NaiveDateTime;
    match NaiveDateTime::parse_from_str(record_start_time, "%Y-%m-%d %H:%M:%S") {
        Ok(ndt) => ndt.and_utc().timestamp() - 8 * 3600 + 6,
        Err(_) => chrono::Utc::now().timestamp(),
    }
}

#[allow(dead_code)]
struct RunCtx<'a> {
    params: &'a YunRunParams,
    record_id: String,
    record_start_time: String,
    ra_id: String,
    ra_run_area: String,
    ra_type: String,
    ra_name: String,
    card_points: Vec<String>,
    ra_dislikes: i64,
    total: usize,
    t0: Instant,
    checks_done: usize,
}

fn progress_emit(
    cb: &mut dyn FnMut(Value),
    t0: Instant,
    target_m: f64,
    plan_s: i64,
    phase: &str,
    mileage_m: f64,
    extra: Value,
) {
    let mut obj = Map::new();
    obj.insert("phase".into(), json!(phase));
    obj.insert("mileage_m".into(), json!(round_to(mileage_m, 1)));
    obj.insert("target_m".into(), json!(target_m));
    obj.insert("plan_s".into(), json!(plan_s));
    obj.insert("elapsed_s".into(), json!(round_to(t0.elapsed().as_secs_f64(), 1)));
    if let Some(extra_obj) = extra.as_object() {
        for (k, v) in extra_obj {
            obj.insert(k.clone(), v.clone());
        }
    }
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb(Value::Object(obj))));
}

fn finalize_run(
    ctx: &RunCtx<'_>,
    batches: &[Value],
    reason: Option<&str>,
    notify: &mut dyn FnMut(&str, f64, Value),
) -> AppResult<Value> {
    let p = ctx.params;
    let payload = build_finish_from_batches(
        batches,
        &p.device_name,
        &ctx.ra_run_area,
        &ctx.ra_type,
        &ctx.record_id,
        &ctx.record_start_time,
        &ctx.ra_id,
        &ctx.card_points,
        ctx.ra_dislikes,
        reason,
    );
    log_info!(
        "[yun_run] [提交] 上报包数={}(轨迹共{}批) 里程={}km 时长={}s 步频={} 配速={} 打卡点={} 不合格原因={}",
        batches.len(),
        ctx.total,
        val_str(payload.get("recordMileage")),
        val_str(payload.get("duration")),
        val_str(payload.get("recodeCadence")),
        val_str(payload.get("recodePace")),
        val_str(payload.get("recodeDislikes")),
        reason.unwrap_or("无")
    );
    let manage_point = serde_json::to_string(&payload).unwrap_or_default();
    is_standard(
        &p.school_url,
        &p.uuid,
        &p.token,
        &p.device_name,
        &manage_point,
    );
    let msg = finish(
        &p.school_url,
        &p.token,
        &manage_point,
        &p.uuid,
        &p.device_name,
    );
    log_info!(
        "[yun_run] [提交] isStandard+finish 已发送 -> {} 全程墙钟={:.1}s 人脸比对={}次",
        msg,
        ctx.t0.elapsed().as_secs_f64(),
        ctx.checks_done
    );
    let verdict = msg.as_str();
    let (qualified, final_reason): (bool, Option<String>) = if let Some(r) = reason {
        (false, Some(r.to_string()))
    } else if verdict.contains("不合格") {
        (false, Some(format!("服务端判定不合格：{verdict}")))
    } else if verdict.contains("合格") {
        (true, None)
    } else {
        (
            false,
            Some(format!("服务端返回无法识别，按未通过处理：{verdict}")),
        )
    };
    let mileage_m = num_of(payload.get("recordMileage"), 0.0) * 1000.0;
    notify(
        "finish",
        mileage_m,
        json!({"batch": ctx.total, "total": ctx.total}),
    );
    Ok(json!({
        "msg": msg,
        "start_time": ctx.record_start_time,
        "qualified": qualified,
        "reason": final_reason,
    }))
}

/// 慢速流式上报：计算 [cursor..] 这一片的终点下标（含），
/// 片内跨度不超过 `SLOW_STREAM_SLICE_SECONDS` 秒，至少包含 cursor 本身。
fn slow_slice_end(points: &[Value], cursor: usize) -> usize {
    let slice_start_t = int_of(points[cursor].get("runTime"), 0);
    let mut end = cursor;
    while end + 1 < points.len() {
        let next_t = int_of(points[end + 1].get("runTime"), 0);
        if next_t - slice_start_t > SLOW_STREAM_SLICE_SECONDS {
            break;
        }
        end += 1;
    }
    end
}

/// 执行一次抽查点刷脸：停留拍照时长 -> 取片 -> 比对（异常最多补发 3 次）。
/// 返回 `Some(原因)` 表示服务端明确判定不合格，调用方应立即终止后续上报；
/// 返回 `None` 表示通过或接口异常但未明确判不合格，继续跑完全程。
#[allow(clippy::too_many_arguments)]
fn perform_face_check(
    params: &YunRunParams,
    ctx: &RunCtx<'_>,
    batch_no: usize,
    target_km: f64,
    offset_s: i64,
    hit_idx: usize,
    hit_mileage_m: f64,
    face_time: &Value,
    checks_done: usize,
    capture_s: f64,
    last_check_ts: &mut Option<Instant>,
) -> AppResult<Option<String>> {
    let due_ts = Instant::now();
    sleep_s(capture_s);
    let face_b64 = {
        let raw: Vec<String> = params
            .face_image_paths
            .iter()
            .filter(|p| !p.trim().is_empty() && std::path::Path::new(p).is_file())
            .cloned()
            .collect();
        let account_key = format!("{}:{}", params.school_code, params.user);
        let (chosen, used, total_n) =
            crate::faces::pick_face(&raw, &account_key).map_err(AppError::new)?;
        log_info!(
            "[yun_run] [人脸] 本次取 {}（本机共 {} 张，本轮已用 {} 张）",
            std::path::Path::new(&chosen)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&chosen),
            total_n,
            used
        );
        file_to_base64(&chosen)?
    };
    let face_fp = md5_hex(&face_b64);
    let now_ts = Instant::now();
    let since_last = last_check_ts
        .map(|t| now_ts.duration_since(t).as_secs_f64())
        .unwrap_or(0.0);
    log_info!(
        "[yun_run] [人脸] 越过抽查点{:.2}km(批{}第{}s处 已补报至批内第{}点{:.1}m 窗口{}s 停留{:.1}s) -> 第{}次比对(指纹={} 距上次{:.1}s)",
        target_km,
        batch_no,
        offset_s,
        hit_idx + 1,
        hit_mileage_m,
        face_time,
        capture_s,
        checks_done + 1,
        &face_fp[..face_fp.len().min(8)],
        since_last
    );
    *last_check_ts = Some(now_ts);
    let mut failed_check: Option<String> = None;
    for attempt in 1..=FACE_REQUEST_MAX {
        let req_t0 = Instant::now();
        let res = face_run_compare_face(
            &params.school_url,
            &params.uuid,
            &params.token,
            &face_b64,
            &ctx.record_id,
            &params.device_name,
        );
        let code = res.get("code").and_then(|v| v.as_i64());
        let data_out = res.get("data");
        let status = data_out
            .filter(|d| d.is_object())
            .and_then(|d| d.get("status"))
            .and_then(|s| s.as_str())
            .map(|s| s.to_string());
        log_info!(
            "[yun_run] [人脸] 第{}次比对(第{}/{}发)返回 -> status={} code={} msg={} 本次请求{:.1}s",
            checks_done + 1,
            attempt,
            FACE_REQUEST_MAX,
            status.as_deref().unwrap_or("None"),
            code.map(|c| c.to_string()).unwrap_or_else(|| "None".into()),
            res.get("msg").and_then(|v| v.as_str()).unwrap_or(""),
            req_t0.elapsed().as_secs_f64()
        );
        match face_compare_verdict(&res) {
            FaceCompareVerdict::Passed => break,
            FaceCompareVerdict::Failed => {
                // 服务器已明确判定不合格：立即停止补发并终止后续批次/上报，
                // 走失败收尾（带失败原因 finish，避免继续制造里程）
                failed_check = Some(format!("人脸识别对比失败(抽查点 {}km)", target_km));
                log_warn!(
                    "[yun_run] [人脸] 服务器判定比对不合格(抽查点{:.2}km)，立即终止跑步 完整响应={}",
                    target_km,
                    serde_json::to_string(&res).unwrap_or_default()
                );
                break;
            }
            FaceCompareVerdict::Retryable => {
                if attempt == FACE_REQUEST_MAX {
                    let raw_txt = serde_json::to_string(&res).unwrap_or_default();
                    log_warn!(
                        "[yun_run] [人脸] 第{}次比对接口异常(抽查点{:.2}km 共{}发)，不判定为刷脸不合格，继续跑完 完整响应={}",
                        checks_done + 1,
                        target_km,
                        attempt,
                        raw_txt.chars().take(800).collect::<String>()
                    );
                    break;
                }
                let window = match face_time {
                    Value::Number(n) => n.as_f64().unwrap_or(0.0),
                    Value::String(s) => s.trim().parse::<f64>().unwrap_or(0.0),
                    _ => 0.0,
                };
                if window > 0.0
                    && due_ts.elapsed().as_secs_f64() + FACE_RETRY_WAIT_S >= window
                {
                    log_warn!(
                        "[yun_run] [人脸] 比对连续异常且识别窗口 {}s 将用尽，停止补发（继续跑完）",
                        window
                    );
                    break;
                }
                sleep_s(FACE_RETRY_WAIT_S);
            }
        }
    }
    Ok(failed_check)
}

#[allow(clippy::too_many_arguments)]
fn report_through(
    p: &YunRunParams,
    y_point: &Value,
    end_idx: usize,
    sent_upto: &mut usize,
    last_reported_pt: &mut Option<Value>,
    reported: &mut Vec<Value>,
) {
    let points = y_point
        .get("cardPointList")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if end_idx >= points.len() || *sent_upto > end_idx {
        // 同一批内多个抽查阈值命中同一个点（或 sent_upto 已越过 end_idx）时，
        // 该区间没有新的里程点可报，直接跳过，避免 `points[sent_upto..=end_idx]` 反向切片 panic。
        return;
    }
    let sub = if *sent_upto == 0 && end_idx == points.len() - 1 {
        Some(y_point.clone())
    } else {
        build_payload_from_card_points(
            y_point,
            &points[*sent_upto..=end_idx],
            last_reported_pt.as_ref(),
        )
    };
    let Some(sub) = sub else {
        return;
    };
    split_point_cheating(&p.school_url, &p.token, &sub, &p.uuid, &p.device_name);
    reported.push(sub);
    *sent_upto = end_idx + 1;
    *last_reported_pt = Some(points[end_idx].clone());
}

/// 执行一次完整跑步（同步阻塞）：快速模式 0.05s/批一次发完；
/// 慢速模式按真实跑步节奏逐片流式上报（每片最多 `SLOW_STREAM_SLICE_SECONDS` 秒）。
pub fn yun_run(params: &YunRunParams, on_progress: &mut dyn FnMut(Value)) -> AppResult<Value> {
    let t0 = Instant::now();
    log_info!(
        "[yun_run] ===== {}模式 target={}m user={} school={} =====",
        if params.fast { "快速" } else { "慢速" },
        params.target_distance,
        params.user,
        params.school_code
    );
    let run_info = match get_home_run_info(
        &params.school_url,
        &params.uuid,
        &params.device_name,
        &params.token,
    )? {
        Some(v) if !v.is_empty() => v,
        _ => return Err(AppError::new("获取跑步信息失败，token 可能已失效")),
    };

    let item = if let Some(pref) = params.preferred_ra_name.as_deref() {
        if !pref.is_empty() {
            run_info
                .iter()
                .find(|i| i.get("raName").and_then(|v| v.as_str()) == Some(pref))
                .cloned()
                .unwrap_or_else(|| run_info[0].clone())
        } else if run_info.len() >= 2 {
            run_info
                .iter()
                .find(|i| {
                    i.get("raName")
                        .and_then(|v| v.as_str())
                        .map(|n| n.contains("蔚然运动场"))
                        .unwrap_or(false)
                })
                .cloned()
                .unwrap_or_else(|| run_info[0].clone())
        } else {
            run_info[0].clone()
        }
    } else if run_info.len() >= 2 {
        run_info
            .iter()
            .find(|i| {
                i.get("raName")
                    .and_then(|v| v.as_str())
                    .map(|n| n.contains("蔚然运动场"))
                    .unwrap_or(false)
            })
            .cloned()
            .unwrap_or_else(|| run_info[0].clone())
    } else {
        run_info[0].clone()
    };

    let run_area_id = ra_id_string(item.get("id"));
    let ra_run_area = val_str(item.get("raRunArea"));
    let ra_type = val_str(item.get("raType"));
    let ra_name = val_str(item.get("raName"));
    let points_str = val_str(item.get("points"));
    let card_points: Vec<String> = points_str
        .split('|')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let ra_dislikes = val_i64(item.get("raDislikes")).max(0);

    // 刷脸：需要时轮换取片、校验状态并上传/录入
    let mut face_data: Option<String> = None;
    let run_face_status = val_str(item.get("runFaceStatus"));
    log_info!(
        "[yun_run] 跑区={}(id={}) raType={} runFaceStatus={} 服务端打卡点={} raDislikes={}",
        ra_name,
        run_area_id,
        ra_type,
        if run_face_status.is_empty() {
            "-".to_string()
        } else {
            run_face_status.clone()
        },
        card_points.len(),
        ra_dislikes
    );
    if run_face_status == "Y" {
        let raw: Vec<String> = params
            .face_image_paths
            .iter()
            .filter(|p| !p.trim().is_empty())
            .cloned()
            .collect();
        let paths: Vec<String> = raw
            .iter()
            .filter(|p| std::path::Path::new(p).is_file())
            .cloned()
            .collect();
        if paths.is_empty() {
            if !raw.is_empty() {
                return Err(AppError::new(format!(
                    "当前跑区需要刷脸，但已选的人脸照片文件不存在（共 {} 张），请到「人脸照片」重新添加照片后再开始跑步",
                    raw.len()
                )));
            }
            return Err(AppError::new(
                "当前跑区需要刷脸，但还没有添加可用的人脸照片，请先到「人脸照片」添加照片后再开始跑步（成绩可能无效）",
            ));
        }
        let pick_face = |paths: &[String]| -> AppResult<(String, String)> {
            let account_key = format!("{}:{}", params.school_code, params.user);
            let (chosen, used, total) =
                crate::faces::pick_face(paths, &account_key).map_err(AppError::new)?;
            log_info!(
                "[yun_run] [人脸] 本次取 {}（本机共 {} 张，本轮已用 {} 张）",
                std::path::Path::new(&chosen)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&chosen),
                total,
                used
            );
            let b64 = file_to_base64(&chosen)?;
            Ok((b64, chosen))
        };
        let (b64, _) = pick_face(&paths)?;
        let fp = md5_hex(&b64);
        log_info!(
            "[yun_run] [人脸] 照片base64={}字符 指纹={}",
            b64.len(),
            &fp[..fp.len().min(8)]
        );
        let status = start_face_run(
            &params.school_url,
            &params.uuid,
            &params.token,
            &ra_run_area,
            &params.device_name,
        )
        .map_err(|e| {
            log_error!("[yun_run] [人脸] getRlStatus({}) 失败：{}", ra_run_area, e);
            AppError::new(format!("刷脸跑前校验失败，已中止本次跑步（{}）", e))
        })?;
        log_info!(
            "[yun_run] [人脸] getRlStatus({}) -> {}",
            ra_run_area,
            status
        );
        match status.as_str() {
            "N" | "N0" => {
                let add_res = face_run_add_face(
                    &params.school_url,
                    &params.uuid,
                    &params.token,
                    &b64,
                    &params.device_name,
                );
                let add_code = add_res.get("code").and_then(|v| v.as_i64());
                let add_msg = val_str(add_res.get("msg"));
                log_info!(
                    "[yun_run] [人脸] 录入照片 -> code={} msg={}",
                    add_code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "None".to_string()),
                    add_msg
                );
                if add_code != Some(200) {
                    return Err(AppError::new(format!(
                        "刷脸照片录入失败（code={} msg={}），已中止本次跑步",
                        add_code
                            .map(|c| c.to_string())
                            .unwrap_or_else(|| "无响应".to_string()),
                        if add_msg.is_empty() {
                            "无".to_string()
                        } else {
                            add_msg
                        }
                    )));
                }
            }
            "N1" => {
                return Err(AppError::new("身份认证审核中,无法进行跑步"));
            }
            "Y" => {}
            "" => {
                log_warn!("[yun_run] [人脸] getRlStatus 未返回有效刷脸状态，按继续处理");
            }
            other => {
                log_warn!(
                    "[yun_run] [人脸] getRlStatus 返回未知状态 {}，按继续处理",
                    other
                );
            }
        }
        face_data = Some(b64);
    } else if !params.face_image_paths.is_empty() {
        log_info!("[yun_run] [人脸] 该跑区 runFaceStatus!=Y，本次携带的照片不会被使用");
    }

    let start_info = run_start(
        &params.school_url,
        &params.uuid,
        &params.token,
        &ra_run_area,
        &ra_type,
        &run_area_id,
        &params.device_name,
    );
    log_info!(
        "[yun_run] run/start 返回 {}",
        serde_json::to_string(&start_info).unwrap_or_default()
    );
    let record_id = val_str(start_info.get("id"));
    let record_start_time = val_str(start_info.get("recordStartTime"));
    let ra_id = val_str(start_info.get("raId"));
    if record_id.is_empty() || record_start_time.is_empty() {
        let warn = val_str(start_info.get("warnContent"));
        return Err(AppError::new(format!(
            "run/start 未返回 recordId/开始时间，无法开始跑步（{}）",
            if warn.is_empty() {
                "服务端 data 缺字段"
            } else {
                warn.as_str()
            }
        )));
    }
    let start_epoch = parse_plan_start(&record_start_time);
    let face_time = start_info.get("faceTime").cloned().unwrap_or(json!(0));
    let random_list: Vec<f64> = start_info
        .get("randomList")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .map(|x| match x {
                    Value::Number(n) => n.as_f64().unwrap_or(0.0),
                    Value::String(s) => s.trim().parse::<f64>().unwrap_or(0.0),
                    _ => 0.0,
                })
                .collect()
        })
        .unwrap_or_default();
    let mut pending_checks = random_list;
    pending_checks.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

    // 本地轨迹目录始终按用户所选学校编码（含 125-2 这类本机别名）存放，
    // 不能按协议字段 school_id 去找，否则别名学校会读不到刚保存/勾选的轨迹。
    let tracks_json_dir = crate::paths::check_path_part("school_code", &params.school_code)
        .map(|code| {
            crate::paths::data_dir()
                .join("tracks")
                .join(code)
                .to_string_lossy()
                .to_string()
        })
        .map_err(AppError::new)?;
    let gen_params = track::GenerateParams {
        target_distance: params.target_distance as f64,
        record_id: record_id.clone(),
        user: params.user.clone(),
        ra_name: ra_name.clone(),
        school_id: if params.school_id.trim().is_empty() {
            params.school_code.clone()
        } else {
            params.school_id.clone()
        },
        cadence_range_spm: params.cadence_range_spm,
        pace_range_min_per_km: params.pace_range_min_per_km,
        stride_range: params.stride_range,
        json_dir: Some(tracks_json_dir),
        random_seed: None,
        start_epoch_s: Some(start_epoch),
        route_mode: "auto".to_string(),
        style: params.style.clone(),
        fence: json!(ra_run_area.clone()),
        variant_key: format!("{}:{}", params.school_code, params.user),
        track_files: if params.track_files.is_empty() {
            None
        } else {
            Some(params.track_files.clone())
        },
        lane_m: params.lane_m,
        replay_points: params.replay_points.clone(),
        restricted: !crate::license::is_activated(),
    };
    log_info!(
        "[yun_run] [轨迹] 跑区={} 勾选={}",
        ra_name,
        if params.track_files.is_empty() {
            "未勾选".to_string()
        } else {
            params.track_files.join("、")
        }
    );
    let generate_run_data_list = track::generate_run_data(&gen_params).map_err(AppError::new)?;
    log_info!(
        "[yun_run] 拟真参数 配速={:?} 步频={:?} 步幅={:?} 风格={}",
        params.pace_range_min_per_km,
        params.cadence_range_spm,
        params.stride_range,
        params
            .style
            .as_ref()
            .map(|s| serde_json::to_string(s).unwrap_or_default())
            .unwrap_or_else(|| "默认".to_string())
    );

    let total = generate_run_data_list.len();
    let plan_seconds: i64 = generate_run_data_list
        .iter()
        .map(|p| int_of(p.get("times"), 0))
        .sum();
    let target_m = params.target_distance as f64;
    log_info!(
        "[yun_run] 轨迹已生成 {}批 覆盖{}m 真实总时长={}s({:.1}min) 抽查点={} 每批等待={}",
        total,
        params.target_distance,
        plan_seconds,
        plan_seconds as f64 / 60.0,
        if pending_checks.is_empty() {
            "无".to_string()
        } else {
            pending_checks
                .iter()
                .map(|c| format!("{}km", c))
                .collect::<Vec<_>>()
                .join("、")
        },
        if params.fast {
            "固定0.05s+抽查停留(快速)"
        } else {
            "按真实时间每约10s流式分片(慢速)"
        }
    );

    let mut notify_closure = |phase: &str, mileage: f64, extra: Value| {
        progress_emit(
            on_progress,
            t0,
            target_m,
            plan_seconds,
            phase,
            mileage,
            extra,
        );
    };
    notify_closure("ready", 0.0, json!({"batch": 0, "total": total}));

    let mut ctx = RunCtx {
        params,
        record_id,
        record_start_time,
        ra_id,
        ra_run_area,
        ra_type,
        ra_name,
        card_points,
        ra_dislikes,
        total,
        t0,
        checks_done: 0,
    };

    let mut check_idx = 0usize;
    let mut last_reported_pt: Option<Value> = None;
    let mut sent_upto: usize;
    let mut reported: Vec<Value> = Vec::new();
    let mut checks_done = 0usize;
    let mut last_check_ts: Option<Instant> = None;

    for (i0, y_point) in generate_run_data_list.iter().enumerate() {
        if params
            .cancel
            .as_ref()
            .map(|c| c.load(std::sync::atomic::Ordering::Relaxed))
            .unwrap_or(false)
        {
            return Err(AppError::new("任务被取消"));
        }
        let i = i0 + 1;
        let batch_seconds = int_of(y_point.get("times"), 0);
        let points: Vec<Value> = y_point
            .get("cardPointList")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        if points.is_empty() {
            log_warn!(
                "[yun_run] 批{}/{} 没有轨迹点（cardPointList 为空），跳过本批上报",
                i,
                total
            );
            // 空批次也要保留本批时长与进度通知；若它是末批，必须在这里正常收尾，
            // 不能直接 continue 导致循环结束后返回 Null 把已有上报结果丢掉。
            sleep_s(if params.fast { 0.05 } else { batch_seconds as f64 });
            let mileage_m = last_reported_pt
                .as_ref()
                .map(|p| num_of(p.get("runMileage"), 0.0))
                .unwrap_or(0.0);
            notify_closure("batch", mileage_m, json!({"batch": i, "total": total}));
            if i == total {
                if reported.is_empty() {
                    return Err(AppError::new(
                        "轨迹生成结果没有任何可上报的里程点，本次跑步未提交",
                    ));
                }
                ctx.checks_done = checks_done;
                return finalize_run(&ctx, &reported, None, &mut notify_closure);
            }
            continue;
        }
        let last_pt = points.last().unwrap().clone();
        let cum_mileage_m = num_of(last_pt.get("runMileage"), 0.0);
        sent_upto = 0;

        // 本批各点 runTime 的基准：上一批最后已上报点的时间（首批为 0）。
        let base_t = last_reported_pt
            .as_ref()
            .map(|p| int_of(p.get("runTime"), 0))
            .unwrap_or(0);
        let mut due_checks: Vec<(f64, i64, usize)> = Vec::new();
        if face_data.is_some() {
            while check_idx < pending_checks.len() {
                let target_km = pending_checks[check_idx];
                let hit = points.iter().position(|p| {
                    num_of(p.get("runMileage"), 0.0) >= target_km * 1000.0
                });
                let Some(hit_idx) = hit else {
                    break;
                };
                let hit_time = int_of(points[hit_idx].get("runTime"), 0);
                due_checks.push((target_km, (hit_time - base_t).max(0), hit_idx));
                check_idx += 1;
            }
        }

        log_info!(
            "[yun_run] 批{}/{} 真实{}s 批末累计{:.1}m/{}s/{}步 本批抽查点={} 墙钟{:.1}s",
            i,
            total,
            batch_seconds,
            cum_mileage_m,
            int_of(last_pt.get("runTime"), 0),
            int_of(last_pt.get("runStep"), 0),
            if due_checks.is_empty() {
                "无".to_string()
            } else {
                due_checks
                    .iter()
                    .map(|(km, off, _)| format!("{}km@{}s", km, off))
                    .collect::<Vec<_>>()
                    .join("、")
            },
            t0.elapsed().as_secs_f64()
        );

        if params.fast {
            // 快速：不等真实秒数，抽查点也只保留拍照停留；本批全部点 0.05s 内发完。
            for (target_km, offset_s, hit_idx) in due_checks {
                report_through(
                    params,
                    y_point,
                    hit_idx,
                    &mut sent_upto,
                    &mut last_reported_pt,
                    &mut reported,
                );
                let capture_s = face_capture_seconds(&face_time);
                let hit_mileage_m = num_of(points[hit_idx].get("runMileage"), 0.0);
                let failed = perform_face_check(
                    params,
                    &ctx,
                    i,
                    target_km,
                    offset_s,
                    hit_idx,
                    hit_mileage_m,
                    &face_time,
                    checks_done,
                    capture_s,
                    &mut last_check_ts,
                )?;
                if let Some(reason) = failed {
                    log_warn!("[yun_run] {} —— 已立即终止后续里程上报", reason);
                    if reported.is_empty() {
                        return Err(AppError::new(format!(
                            "{}，且服务端还没有任何已上报里程",
                            reason
                        )));
                    }
                    ctx.checks_done = checks_done;
                    return finalize_run(&ctx, &reported, Some(&reason), &mut notify_closure);
                }
                checks_done += 1;
            }
            sleep_s(0.05);
            report_through(
                params,
                y_point,
                points.len() - 1,
                &mut sent_upto,
                &mut last_reported_pt,
                &mut reported,
            );
            notify_closure(
                "batch",
                cum_mileage_m,
                json!({"batch": i, "total": total}),
            );
        } else {
            // 慢速：按真实跑步节奏流式上报。把这一批 61 个点再切成最多
            // SLOW_STREAM_SLICE_SECONDS 秒的小片，到点才发一个小包；
            // 抽查刷脸也等真正跑到对应公里才触发。
            let batch_wall0 = Instant::now();
            let mut cursor = 0usize;
            let mut ci = 0usize;
            while cursor < points.len() {
                // 流式模式每个小片都检查一次取消标志，登出/取消最多 10 秒内生效。
                if params
                    .cancel
                    .as_ref()
                    .map(|c| c.load(std::sync::atomic::Ordering::Relaxed))
                    .unwrap_or(false)
                {
                    return Err(AppError::new("任务被取消"));
                }
                // 同一轨迹点命中多个抽查阈值时，前一个已经报过，这里只补做比对。
                if ci < due_checks.len() && due_checks[ci].2 < cursor {
                    let (target_km, offset_s, hit_idx) = due_checks[ci];
                    let capture_s = face_capture_seconds(&face_time);
                    let hit_mileage_m = num_of(points[hit_idx].get("runMileage"), 0.0);
                    let failed = perform_face_check(
                        params,
                        &ctx,
                        i,
                        target_km,
                        offset_s,
                        hit_idx,
                        hit_mileage_m,
                        &face_time,
                        checks_done,
                        capture_s,
                        &mut last_check_ts,
                    )?;
                    if let Some(reason) = failed {
                        log_warn!("[yun_run] {} —— 已立即终止后续里程上报", reason);
                        if reported.is_empty() {
                            return Err(AppError::new(format!(
                                "{}，且服务端还没有任何已上报里程",
                                reason
                            )));
                        }
                        ctx.checks_done = checks_done;
                        return finalize_run(&ctx, &reported, Some(&reason), &mut notify_closure);
                    }
                    checks_done += 1;
                    ci += 1;
                    continue;
                }

                let mut end = slow_slice_end(&points, cursor);
                let mut check_at_end: Option<(f64, i64, usize)> = None;
                if ci < due_checks.len() && due_checks[ci].2 <= end {
                    let c = due_checks[ci];
                    end = c.2.max(cursor);
                    check_at_end = Some(c);
                }

                // 等到片尾这个点应有的真实时刻再发，不发未来数据。
                let target_off = (int_of(points[end].get("runTime"), 0) - base_t).max(0) as f64;
                let gap_s = (target_off - batch_wall0.elapsed().as_secs_f64()).max(0.0);
                sleep_s(gap_s);
                report_through(
                    params,
                    y_point,
                    end,
                    &mut sent_upto,
                    &mut last_reported_pt,
                    &mut reported,
                );
                let slice_mileage_m = num_of(points[end].get("runMileage"), 0.0);
                notify_closure(
                    "batch",
                    slice_mileage_m,
                    json!({"batch": i, "total": total}),
                );
                log_info!(
                    "[yun_run] [慢速] 批{}/{} 点{}~{} 批内{}s 累计{:.1}m 墙钟{:.1}s",
                    i,
                    total,
                    cursor + 1,
                    end + 1,
                    int_of(points[end].get("runTime"), 0) - base_t,
                    slice_mileage_m,
                    ctx.t0.elapsed().as_secs_f64()
                );
                cursor = end + 1;

                if let Some((target_km, offset_s, hit_idx)) = check_at_end {
                    let capture_s = face_capture_seconds(&face_time);
                    let hit_mileage_m = num_of(points[hit_idx].get("runMileage"), 0.0);
                    let failed = perform_face_check(
                        params,
                        &ctx,
                        i,
                        target_km,
                        offset_s,
                        hit_idx,
                        hit_mileage_m,
                        &face_time,
                        checks_done,
                        capture_s,
                        &mut last_check_ts,
                    )?;
                    if let Some(reason) = failed {
                        log_warn!("[yun_run] {} —— 已立即终止后续里程上报", reason);
                        if reported.is_empty() {
                            return Err(AppError::new(format!(
                                "{}，且服务端还没有任何已上报里程",
                                reason
                            )));
                        }
                        ctx.checks_done = checks_done;
                        return finalize_run(&ctx, &reported, Some(&reason), &mut notify_closure);
                    }
                    checks_done += 1;
                    ci += 1;
                }
            }
        }

        if i == total {
            ctx.checks_done = checks_done;
            return finalize_run(&ctx, &reported, None, &mut notify_closure);
        }
    }
    // 兜底：正常批次的末批已在循环内收尾；若轨迹列表为空/所有批次都没有轨迹点，
    // 绝不能返回 Null 让上层误判，必须给出明确错误或带已上报数据 finish。
    if reported.is_empty() {
        return Err(AppError::new(
            "轨迹生成结果没有任何可上报的里程点，本次跑步未提交",
        ));
    }
    ctx.checks_done = checks_done;
    finalize_run(&ctx, &reported, None, &mut notify_closure)
}

/// 供调试/日志：打印一次载荷摘要。
pub fn summarize_payload(payload: &Value) -> String {
    format!(
        "payload: points={} mileage={}",
        payload
            .get("cardPointList")
            .and_then(|v| v.as_array())
            .map(|a| a.len())
            .unwrap_or(0),
        val_str(payload.get("mileage"))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn face_compare_verdict_stops_on_server_rejection() {
        // 明确通过
        assert_eq!(
            face_compare_verdict(&json!({"code": 200, "data": {"status": "Y"}})),
            FaceCompareVerdict::Passed
        );
        // 明确不通过：绝不补发
        assert_eq!(
            face_compare_verdict(&json!({"code": 200, "data": {"status": "N"}})),
            FaceCompareVerdict::Failed
        );
        // code 非 200 但服务端已给出 status=N，同样按明确不通过立即终止
        assert_eq!(
            face_compare_verdict(&json!({"code": 500, "data": {"status": "N"}})),
            FaceCompareVerdict::Failed
        );
        // code=200 但没有 status=Y（缺字段/其他值）按不通过处理
        assert_eq!(
            face_compare_verdict(&json!({"code": 200, "data": null})),
            FaceCompareVerdict::Failed
        );
        assert_eq!(
            face_compare_verdict(&json!({"code": 200, "data": {"status": "X"}})),
            FaceCompareVerdict::Failed
        );
        // 接口异常（网络失败/无明确结论）：允许补发，不误判为刷脸不合格
        assert_eq!(
            face_compare_verdict(&json!({"code": 500, "data": null})),
            FaceCompareVerdict::Retryable
        );
        assert_eq!(
            face_compare_verdict(&json!({"code": 500, "data": {"status": ""}})),
            FaceCompareVerdict::Retryable
        );
        assert_eq!(face_compare_verdict(&Value::Null), FaceCompareVerdict::Retryable);
    }

    #[test]
    fn report_through_skips_when_already_past_end_index() {
        // 同一批内两个抽查阈值命中同一点时，第二次上报的 end_idx 会小于 sent_upto；
        // 这里必须直接跳过（旧实现 `&points[sent_upto..=end_idx]` 会反向切片 panic）。
        let params = YunRunParams {
            school_url: "http://127.0.0.1:1".into(),
            school_code: "test".into(),
            school_id: "test".into(),
            uuid: "u".into(),
            device_name: "d".into(),
            token: "t".into(),
            target_distance: 1000,
            user: "user".into(),
            pace_range_min_per_km: (6.8, 8.2),
            cadence_range_spm: (132.0, 150.0),
            stride_range: (0.92, 1.02),
            style: None,
            fast: true,
            preferred_ra_name: None,
            face_image_paths: Vec::new(),
            track_files: Vec::new(),
            lane_m: 0.0,
            replay_points: None,
            cancel: None,
        };
        let y_point = json!({
            "cardPointList": [
                {"runMileage": 0.0, "runTime": 0},
                {"runMileage": 400.0, "runTime": 100}
            ]
        });
        let mut sent_upto = 2usize;
        let mut last_reported = None;
        let mut reported = Vec::new();
        report_through(
            &params,
            &y_point,
            1,
            &mut sent_upto,
            &mut last_reported,
            &mut reported,
        );
        assert!(reported.is_empty());
        assert_eq!(sent_upto, 2);
        assert!(last_reported.is_none());
    }

    #[test]
    fn slow_stream_slices_by_real_seconds() {
        // 2s 一个点（首个 6s）：每片跨度不超过 10s，且切片必须严格向后推进、不丢点。
        let points: Vec<Value> = vec![
            json!({"runTime": 6}),
            json!({"runTime": 8}),
            json!({"runTime": 10}),
            json!({"runTime": 12}),
            json!({"runTime": 14}),
            json!({"runTime": 16}),
            json!({"runTime": 18}),
            json!({"runTime": 20}),
        ];
        // 从 6s 起，10s 跨度内可包含到 16s（6..=16），下一个 18s 超界
        assert_eq!(slow_slice_end(&points, 0), 5);
        // 从 18s 起只剩 18、20 两个点
        assert_eq!(slow_slice_end(&points, 6), 7);
        // 单点批也至少推进 1 个点，避免死循环
        let single = vec![json!({"runTime": 120})];
        assert_eq!(slow_slice_end(&single, 0), 0);
    }
}
