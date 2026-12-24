//! 设备机器码与离线激活码校验（客户端只做验证，签发由 issuer 二进制完成）。

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use sha2::{Digest, Sha256};
use std::fmt;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

pub const MACHINE_PREFIX: &str = "FXYD";
pub const TOKEN_PREFIX: &str = "FXYD1.";
pub const VALID_DAYS: i64 = 7;
pub const VALID_SECONDS: i64 = VALID_DAYS * 24 * 60 * 60;
pub const TOKEN_MAGIC: &[u8; 4] = b"FYD1";
pub const SIGN_DOMAIN: &[u8] = b"fxxkyunyundong.activation.v1\0";
pub const PUBLIC_KEY_B64: &str = "o76tU0lYoJoqgEGV1cBJSXS3kI5Sfo90nxgKhcNjhVE";
const CLOCK_SKEW_SECONDS: i64 = 300;

const B32_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const PAYLOAD_LEN: usize = 19; // 4 + 10 + 4 + 1
const SIGNATURE_LEN: usize = 64;
const TOKEN_BYTES: usize = PAYLOAD_LEN + SIGNATURE_LEN;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivationErrorKind {
    Format,
    Signature,
    DeviceMismatch,
    Expired,
    Clock,
}

#[derive(Debug, Clone)]
pub struct ActivationError {
    pub kind: ActivationErrorKind,
    pub message: String,
}

impl ActivationError {
    pub fn new(kind: ActivationErrorKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into() }
    }
}

impl fmt::Display for ActivationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ActivationError {}

fn format_err(msg: impl Into<String>) -> ActivationError {
    ActivationError::new(ActivationErrorKind::Format, msg)
}

fn b32_map(ch: u8) -> Option<u8> {
    match ch {
        b'0'..=b'9' => Some(ch - b'0'),
        b'A'..=b'H' => Some(ch - b'A' + 10),
        b'J' | b'K' => Some(ch - b'J' + 18),
        b'M' | b'N' => Some(ch - b'M' + 20),
        b'P'..=b'T' => Some(ch - b'P' + 22),
        b'V'..=b'Z' => Some(ch - b'V' + 27),
        b'O' => Some(0),
        b'I' | b'L' => Some(1),
        _ => None,
    }
}

pub fn encode_b32(raw: &[u8]) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let mut bits: u128 = 0;
    let bit_len = raw.len() * 8;
    for &b in raw {
        bits = (bits << 8) | b as u128;
    }
    let mut out = String::new();
    // 与 Python 实现一致：按 5 位窗口输出，不足补零
    let mut shift: i32 = bit_len as i32 - 5;
    while shift > -5 {
        let idx = if shift >= 0 {
            ((bits >> shift) & 31) as usize
        } else {
            ((bits << (-shift)) & 31) as usize
        };
        out.push(B32_ALPHABET[idx] as char);
        shift -= 5;
    }
    out
}

fn decode_b32(text: &str) -> Result<Vec<u8>, ActivationError> {
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let mut value: u128 = 0;
    for b in text.bytes() {
        let Some(v) = b32_map(b) else {
            return Err(format_err("机器码格式不正确，请从客户端完整复制"));
        };
        value = (value << 5) | v as u128;
    }
    let extra = (text.len() * 5) % 8;
    value >>= extra;
    let out_len = text.len() * 5 / 8;
    let mut out = vec![0u8; out_len];
    for i in (0..out_len).rev() {
        out[i] = (value & 0xff) as u8;
        value >>= 8;
    }
    Ok(out)
}

pub fn format_machine_tag(tag: &[u8]) -> Result<String, ActivationError> {
    if tag.len() != 10 {
        return Err(format_err("machine tag must be 10 bytes"));
    }
    let encoded = encode_b32(tag);
    let mut groups = Vec::new();
    let bytes = encoded.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let end = (i + 4).min(bytes.len());
        groups.push(std::str::from_utf8(&bytes[i..end]).unwrap_or("").to_string());
        i = end;
    }
    Ok(format!("{}-{}", MACHINE_PREFIX, groups.join("-")))
}

pub fn normalize_machine_code(value: &str) -> Result<String, ActivationError> {
    let mut text: String = value
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_uppercase();
    if let Some(rest) = text.strip_prefix(MACHINE_PREFIX) {
        text = rest.to_string();
    }
    let mapped: String = text
        .chars()
        .map(|c| match c {
            'O' => '0',
            'I' | 'L' => '1',
            other => other,
        })
        .collect();
    if mapped.len() != 16 || mapped.bytes().any(|b| b32_map(b).is_none()) {
        return Err(format_err("机器码格式不正确，应为 FXYD-XXXX-XXXX-XXXX-XXXX"));
    }
    let mut groups = Vec::new();
    let chars: Vec<char> = mapped.chars().collect();
    for chunk in chars.chunks(4) {
        groups.push(chunk.iter().collect::<String>());
    }
    Ok(format!("{}-{}", MACHINE_PREFIX, groups.join("-")))
}

pub fn machine_tag(machine_code: &str) -> Result<Vec<u8>, ActivationError> {
    let code = normalize_machine_code(machine_code)?;
    let body: String = code[5..].chars().filter(|c| *c != '-').collect();
    let tag = decode_b32(&body)?;
    if tag.len() != 10 {
        return Err(format_err("机器码格式不正确"));
    }
    Ok(tag)
}

/// 由两项稳定设备信息派生 80 位机器码。
pub fn build_machine_code(machine_guid: &str, volume_serial: &str) -> String {
    let material = format!(
        "fxxk-yunyundong:device:v1\0{}\0{}",
        machine_guid.trim().to_lowercase(),
        volume_serial.trim().to_lowercase()
    );
    let digest = Sha256::digest(material.as_bytes());
    format_machine_tag(&digest[..10]).unwrap_or_default()
}

#[cfg(windows)]
fn windows_machine_guid() -> String {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
    let subkey: Vec<u16> = "SOFTWARE\\Microsoft\\Cryptography\0".encode_utf16().collect();
    let value_name: Vec<u16> = "MachineGuid\0".encode_utf16().collect();
    let mut buf = vec![0u16; 256];
    let mut size = (buf.len() * 2) as u32;
    let flags = RRF_RT_REG_SZ | 0x0000_0100; // KEY_WOW64_64KEY
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            subkey.as_ptr(),
            value_name.as_ptr(),
            flags,
            std::ptr::null_mut(),
            buf.as_mut_ptr() as *mut _,
            &mut size,
        )
    };
    if rc != 0 {
        return String::new();
    }
    let len = (size as usize / 2).min(buf.len());
    let end = buf[..len].iter().position(|&c| c == 0).unwrap_or(len);
    String::from_utf16_lossy(&buf[..end]).trim().to_string()
}

#[cfg(not(windows))]
fn windows_machine_guid() -> String {
    String::new()
}

#[cfg(windows)]
fn windows_volume_serial() -> String {
    use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationW;
    let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".to_string());
    let root: Vec<u16> = format!("{drive}\\").encode_utf16().chain(std::iter::once(0)).collect();
    let mut serial: u32 = 0;
    let ok = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            std::ptr::null_mut(),
            0,
            &mut serial,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
        )
    };
    if ok != 0 {
        format!("{serial:08X}")
    } else {
        String::new()
    }
}

#[cfg(not(windows))]
fn windows_volume_serial() -> String {
    String::new()
}

static PLATFORM_IDENTITY: OnceLock<(String, String)> = OnceLock::new();
static PLATFORM_MACHINE_CODE: OnceLock<String> = OnceLock::new();

fn identity_override() -> Option<(String, String)> {
    let over = std::env::var("FXXK_MACHINE_IDENTITY").ok()?;
    let (guid, serial) = over.split_once('|')?;
    Some((guid.to_string(), serial.to_string()))
}

fn device_cache_path() -> std::path::PathBuf {
    crate::paths::data_dir().join("device_info.json")
}

/// 读取首次启动时写入 `data/device_info.json` 的设备身份缓存。
/// 若缓存里的机器码与缓存的身份不一致（文件被误改或写坏），按无缓存处理。
fn read_cached_identity() -> Option<(String, String)> {
    let raw = std::fs::read_to_string(device_cache_path()).ok()?;
    let raw = raw.trim_start_matches('\u{feff}');
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    let guid = value.get("machine_guid")?.as_str()?.trim().to_string();
    let serial = value.get("volume_serial")?.as_str()?.trim().to_string();
    if guid.is_empty() && serial.is_empty() {
        return None;
    }
    if let Some(code) = value.get("machine_code").and_then(|v| v.as_str()) {
        if !code.is_empty() && build_machine_code(&guid, &serial) != code {
            return None;
        }
    }
    Some((guid, serial))
}

fn write_cached_identity(guid: &str, serial: &str) {
    let value = serde_json::json!({
        "version": 1,
        "machine_guid": guid,
        "volume_serial": serial,
        "machine_code": build_machine_code(guid, serial),
        "cached_at": now_unix(),
    });
    let _ = crate::paths::write_json_atomic(&device_cache_path(), &value, true);
}

/// 只在已经存在缓存（或环境变量覆盖）时返回机器码，不做注册表/磁盘查询。
/// 主程序启动时用它在首屏渲染前立即显示机器码，首次运行返回 None 由后台计算并缓存。
pub fn cached_machine_code() -> Option<String> {
    if let Some((guid, serial)) = identity_override() {
        return Some(build_machine_code(&guid, &serial));
    }
    if let Some(code) = PLATFORM_MACHINE_CODE.get() {
        return Some(code.clone());
    }
    let (guid, serial) = read_cached_identity()?;
    let code = build_machine_code(&guid, &serial);
    let _ = PLATFORM_IDENTITY.set((guid, serial));
    let _ = PLATFORM_MACHINE_CODE.set(code.clone());
    Some(code)
}

/// 返回 (系统 MachineGuid, 系统盘卷序列号)；全拿不到时退化为稳定主机信息。
/// 首次成功获取后写入 `data/device_info.json`，之后每次启动直接读缓存，不再查询系统。
pub fn platform_machine_identity() -> (String, String) {
    if let Some(pair) = identity_override() {
        return pair;
    }
    PLATFORM_IDENTITY
        .get_or_init(|| {
            if let Some(pair) = read_cached_identity() {
                return pair;
            }
            let guid = windows_machine_guid();
            let serial = windows_volume_serial();
            let cacheable = !guid.is_empty() || !serial.is_empty();
            let pair = if cacheable {
                write_cached_identity(&guid, &serial);
                (guid, serial)
            } else {
                let host = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "host".to_string());
                (format!("host:{host}:000000000000"), "fallback".to_string())
            };
            pair
        })
        .clone()
}

pub fn platform_machine_code() -> String {
    if let Some((guid, serial)) = identity_override() {
        return build_machine_code(&guid, &serial);
    }
    PLATFORM_MACHINE_CODE
        .get_or_init(|| {
            let (guid, serial) = platform_machine_identity();
            build_machine_code(&guid, &serial)
        })
        .clone()
}

fn normalize_token(value: &str) -> Result<String, ActivationError> {
    let text: String = value.chars().filter(|c| !c.is_whitespace()).collect();
    if text.is_empty() {
        return Err(format_err("请输入激活码"));
    }
    if !text.is_ascii() {
        return Err(format_err("激活码中含有无法识别的字符，请重新复制"));
    }
    if text.len() < 6 || !text[..5].eq_ignore_ascii_case("FXYD1") || !".-_:".contains(text.as_bytes()[5] as char) {
        return Err(format_err("激活码格式不正确，请以 FXYD1. 开头并完整复制"));
    }
    let body = &text[6..];
    if body.is_empty() || !body.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return Err(format_err("激活码中含有无法识别的字符，请重新复制"));
    }
    Ok(body.to_string())
}

fn b64decode_body(body: &str) -> Result<Vec<u8>, ActivationError> {
    let raw = URL_SAFE_NO_PAD
        .decode(body.as_bytes())
        .map_err(|_| format_err("激活码格式不正确，请重新复制"))?;
    if raw.len() != TOKEN_BYTES {
        return Err(format_err("激活码长度不正确，请完整复制"));
    }
    Ok(raw)
}

#[derive(Debug, Clone)]
pub struct TokenInfo {
    pub issued_at: i64,
    pub expires_at: i64,
    pub days: i64,
    pub remaining_seconds: i64,
}

fn public_key() -> Result<VerifyingKey, ActivationError> {
    let raw = URL_SAFE_NO_PAD
        .decode(PUBLIC_KEY_B64.as_bytes())
        .map_err(|_| format_err("激活公钥无效"))?;
    let bytes: [u8; 32] = raw
        .as_slice()
        .try_into()
        .map_err(|_| format_err("激活公钥长度无效"))?;
    VerifyingKey::from_bytes(&bytes).map_err(|_| format_err("激活公钥无效"))
}

/// 校验签名、设备绑定、生成时间与 7 天有效期；失败返回 ActivationError。
pub fn verify_token(token: &str, machine_code: &str, now: Option<i64>) -> Result<TokenInfo, ActivationError> {
    let body = normalize_token(token)?;
    let raw = b64decode_body(&body)?;
    let payload = &raw[..PAYLOAD_LEN];
    let signature = &raw[PAYLOAD_LEN..];
    if &payload[0..4] != TOKEN_MAGIC {
        return Err(format_err("激活码版本或有效期不正确"));
    }
    let days = payload[18] as i64;
    if days != VALID_DAYS {
        return Err(format_err("激活码版本或有效期不正确"));
    }
    let tag = &payload[4..14];
    let issued = i32::from_be_bytes(payload[14..18].try_into().unwrap()) as i64;
    let mut signed = Vec::with_capacity(SIGN_DOMAIN.len() + PAYLOAD_LEN);
    signed.extend_from_slice(SIGN_DOMAIN);
    signed.extend_from_slice(payload);
    let sig = Signature::from_slice(signature).map_err(|_| format_err("激活码格式不正确，请重新复制"))?;
    let pk = public_key()?;
    if pk.verify(&signed, &sig).is_err() {
        return Err(ActivationError::new(
            ActivationErrorKind::Signature,
            "激活码无效或已被篡改，请重新获取",
        ));
    }
    let expected_tag = machine_tag(machine_code)?;
    if tag != expected_tag.as_slice() {
        return Err(ActivationError::new(
            ActivationErrorKind::DeviceMismatch,
            "激活码与当前设备不匹配，请重新获取本机激活码",
        ));
    }
    let current = now.unwrap_or_else(now_unix);
    if issued > current + CLOCK_SKEW_SECONDS {
        return Err(ActivationError::new(
            ActivationErrorKind::Clock,
            "激活码时间晚于本机时间，请校准系统时间后重试",
        ));
    }
    let expires = issued + VALID_SECONDS;
    if current >= expires {
        return Err(ActivationError::new(
            ActivationErrorKind::Expired,
            "激活码已过期（自签发起 7 天有效），请重新加群获取",
        ));
    }
    Ok(TokenInfo {
        issued_at: issued,
        expires_at: expires,
        days: VALID_DAYS,
        remaining_seconds: (expires - current).max(0),
    })
}

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 从 PKCS#8 PEM 私钥加载 Ed25519 签发密钥（取 DER 末尾 32 字节种子）。
pub fn load_signing_key_pem(pem: &str) -> Result<SigningKey, String> {
    let body: String = pem
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .map(|line| line.trim())
        .collect();
    let der = base64::engine::general_purpose::STANDARD
        .decode(body.as_bytes())
        .map_err(|e| format!("私钥不是合法 PEM：{e}"))?;
    if der.len() < 32 {
        return Err("私钥长度不足".to_string());
    }
    let seed: [u8; 32] = der[der.len() - 32..].try_into().unwrap();
    Ok(SigningKey::from_bytes(&seed))
}

/// 签发激活码（仅供签发工具与测试使用）。
pub fn issue_token(signing_key: &SigningKey, machine_code: &str, now: Option<i64>) -> Result<String, ActivationError> {
    let tag = machine_tag(machine_code)?;
    let issued = now.unwrap_or_else(now_unix);
    if issued <= 0 {
        return Err(format_err("invalid issue time"));
    }
    let mut payload = Vec::with_capacity(PAYLOAD_LEN);
    payload.extend_from_slice(TOKEN_MAGIC);
    payload.extend_from_slice(&tag);
    payload.extend_from_slice(&(issued as i32).to_be_bytes());
    payload.push(VALID_DAYS as u8);
    let mut signed = Vec::with_capacity(SIGN_DOMAIN.len() + PAYLOAD_LEN);
    signed.extend_from_slice(SIGN_DOMAIN);
    signed.extend_from_slice(&payload);
    let sig = signing_key.sign(&signed);
    let mut raw = payload;
    raw.extend_from_slice(&sig.to_bytes());
    Ok(format!("{}{}", TOKEN_PREFIX, URL_SAFE_NO_PAD.encode(raw)))
}

/// 测试与校验：公钥是否与私钥匹配。
pub fn public_key_matches(signing_key: &SigningKey) -> bool {
    match public_key() {
        Ok(pk) => pk.to_bytes() == signing_key.verifying_key().to_bytes(),
        Err(_) => false,
    }
}
