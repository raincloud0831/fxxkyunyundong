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

/// 机器码派生用的固定盐值：所有来源都混入盐与用途域，避免不同来源相互碰撞或离线预计算。
const MACHINE_SALT: &str = "fxxk-yunyundong@2026#board-cpu:4b7e1c9a2f6d8053";
const DEVICE_CACHE_VERSION: u32 = 2;

fn sha256_prefix_tag(material: &str) -> String {
    let digest = Sha256::digest(material.as_bytes());
    format_machine_tag(&digest[..10]).unwrap_or_default()
}

/// 由主板序列号 + CPU 序列号加盐派生 80 位机器码（重装系统后不变）。
pub fn build_machine_code(board_serial: &str, cpu_serial: &str) -> String {
    let material = format!(
        "fxxk-yunyundong:device:v2\0{}\0hardware\0{}\0{}",
        MACHINE_SALT,
        board_serial.trim().to_lowercase(),
        cpu_serial.trim().to_lowercase()
    );
    sha256_prefix_tag(&material)
}

/// 读不到主板/CPU 序列号时，退回用系统 MachineGuid 加盐派生机器码。
fn build_machine_code_from_guid(machine_guid: &str) -> String {
    let material = format!(
        "fxxk-yunyundong:device:v2\0{}\0machine-guid\0{}",
        MACHINE_SALT,
        machine_guid.trim().to_lowercase()
    );
    sha256_prefix_tag(&material)
}

/// 清理 WMI/PowerShell 返回的序列号：去首尾空白、引号与控制字符。
fn clean_serial(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .trim_matches('"')
        .trim()
        .to_string()
}

/// 判断序列号是否为可用硬件标识，过滤厂商占位符与全 0/全 F 的假值。
fn is_usable_serial(raw: &str) -> bool {
    let s = clean_serial(raw);
    if s.is_empty() {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    const PLACEHOLDERS: &[&str] = &[
        "to be filled by o.e.m.",
        "to be filled by oem",
        "default string",
        "system serial number",
        "base board serial number",
        "serial number",
        "not specified",
        "not applicable",
        "not available",
        "n/a",
        "na",
        "none",
        "null",
        "unknown",
        "oem",
        "0123456789",
        "1234567890",
    ];
    if PLACEHOLDERS.contains(&lower.as_str()) {
        return false;
    }
    if lower.chars().all(|c| c == '0' || c == 'f' || c == '-') {
        return false;
    }
    lower.chars().filter(|c| c.is_ascii_alphanumeric()).count() >= 4
}

fn parse_hardware_output(text: &str) -> (String, String) {
    let mut board = String::new();
    let mut cpu = String::new();
    for raw in text.lines() {
        let line = raw.trim().trim_start_matches('\u{feff}');
        if let Some(v) = line.strip_prefix("FXXK_BOARD=") {
            board = clean_serial(v);
        } else if let Some(v) = line.strip_prefix("FXXK_CPU=") {
            cpu = clean_serial(v);
        }
    }
    (board, cpu)
}

#[cfg(windows)]
fn windows_hardware_serials() -> (String, String) {
    use std::io::Read;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let script = "$ErrorActionPreference='SilentlyContinue'; \
        [Console]::OutputEncoding=[System.Text.Encoding]::UTF8; \
        $b=(Get-CimInstance Win32_BaseBoard | Select-Object -First 1 -ExpandProperty SerialNumber); \
        $c=(Get-CimInstance Win32_Processor | Select-Object -First 1 -ExpandProperty ProcessorId); \
        Write-Output ('FXXK_BOARD=' + [string]$b); \
        Write-Output ('FXXK_CPU=' + [string]$c)";
    let ps = std::env::var_os("SystemRoot")
        .map(std::path::PathBuf::from)
        .map(|p| p.join("System32").join("WindowsPowerShell").join("v1.0").join("powershell.exe"))
        .filter(|p| p.is_file());
    let program = ps.unwrap_or_else(|| std::path::PathBuf::from("powershell.exe"));
    let mut command = Command::new(program);
    command
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    let Ok(mut child) = command.spawn() else {
        return (String::new(), String::new());
    };
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return (String::new(), String::new());
    };
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    // 避免 WMI/服务异常时长期卡在“正在读取设备信息…”，超时后按读取失败回退。
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(40));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
        }
    }
    let buf = rx.recv_timeout(Duration::from_millis(500)).unwrap_or_default();
    parse_hardware_output(&String::from_utf8_lossy(&buf))
}

#[cfg(not(windows))]
fn windows_hardware_serials() -> (String, String) {
    (String::new(), String::new())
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IdentitySource {
    /// 主板序列号 + CPU 序列号（跨重装系统稳定）
    Hardware,
    /// 主板/CPU 序列号读取不到时的 MachineGuid 兜底
    MachineGuid,
}

impl IdentitySource {
    fn as_str(self) -> &'static str {
        match self {
            IdentitySource::Hardware => "hardware",
            IdentitySource::MachineGuid => "machine_guid",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DeviceIdentity {
    board_serial: String,
    cpu_serial: String,
    machine_guid: String,
    source: IdentitySource,
    machine_code: String,
}

/// 根据主板序列号 / CPU 序列号 / MachineGuid 选出当前生效的机器码来源。
/// 两项硬件序列号都有效时优先硬件；任一读取不到或被占位符填充时回退 MachineGuid。
fn identity_from_fields(board_serial: &str, cpu_serial: &str, machine_guid: &str) -> Option<DeviceIdentity> {
    let board = clean_serial(board_serial);
    let cpu = clean_serial(cpu_serial);
    let guid = clean_serial(machine_guid);
    if is_usable_serial(&board) && is_usable_serial(&cpu) {
        let machine_code = build_machine_code(&board, &cpu);
        return Some(DeviceIdentity {
            board_serial: board,
            cpu_serial: cpu,
            machine_guid: String::new(),
            source: IdentitySource::Hardware,
            machine_code,
        });
    }
    if !guid.is_empty() {
        let machine_code = build_machine_code_from_guid(&guid);
        return Some(DeviceIdentity {
            board_serial: board,
            cpu_serial: cpu,
            machine_guid: guid,
            source: IdentitySource::MachineGuid,
            machine_code,
        });
    }
    None
}

fn identity_override() -> Option<DeviceIdentity> {
    let over = std::env::var("FXXK_MACHINE_IDENTITY").ok()?;
    let (left, right) = over.split_once('|')?;
    if let Some(guid) = left.strip_prefix("guid:") {
        return identity_from_fields("", "", guid);
    }
    identity_from_fields(left, right, "")
}

fn device_cache_path() -> std::path::PathBuf {
    crate::paths::data_dir().join("device_info.json")
}

/// 解析并校验 v2 设备身份缓存；旧版 v1（MachineGuid + 卷序列号）按无缓存处理并重算。
fn parse_cached_identity(raw: &str) -> Option<DeviceIdentity> {
    let raw = raw.trim_start_matches('\u{feff}');
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    if value.get("version").and_then(|v| v.as_u64())? != DEVICE_CACHE_VERSION as u64 {
        return None;
    }
    let board = value.get("board_serial").and_then(|v| v.as_str()).unwrap_or("");
    let cpu = value.get("cpu_serial").and_then(|v| v.as_str()).unwrap_or("");
    let guid = value.get("machine_guid").and_then(|v| v.as_str()).unwrap_or("");
    let expected = identity_from_fields(board, cpu, guid)?;
    if let Some(source) = value.get("source").and_then(|v| v.as_str()) {
        if source != expected.source.as_str() {
            return None;
        }
    }
    if let Some(code) = value.get("machine_code").and_then(|v| v.as_str()) {
        if !code.is_empty() && code != expected.machine_code {
            return None;
        }
    }
    Some(expected)
}

fn read_cached_identity() -> Option<DeviceIdentity> {
    let raw = std::fs::read_to_string(device_cache_path()).ok()?;
    parse_cached_identity(&raw)
}

fn write_cached_identity(identity: &DeviceIdentity) {
    let value = serde_json::json!({
        "version": DEVICE_CACHE_VERSION,
        "source": identity.source.as_str(),
        "board_serial": identity.board_serial,
        "cpu_serial": identity.cpu_serial,
        "machine_guid": identity.machine_guid,
        "machine_code": identity.machine_code,
        "cached_at": now_unix(),
    });
    let _ = crate::paths::write_json_atomic(&device_cache_path(), &value, true);
}

/// 返回当前可用的设备身份：主板/CPU 序列号优先，读不到时 MachineGuid 兜底；
/// 首次成功获取后写入 data/device_info.json，之后每次启动直接命中缓存。
fn resolve_platform_identity() -> DeviceIdentity {
    if let Some(id) = identity_override() {
        return id;
    }
    if let Some(id) = read_cached_identity() {
        return id;
    }
    let (board, cpu) = windows_hardware_serials();
    if is_usable_serial(&board) && is_usable_serial(&cpu) {
        let id = identity_from_fields(&board, &cpu, "").expect("有效硬件序列号应能生成身份");
        write_cached_identity(&id);
        return id;
    }
    let guid = windows_machine_guid();
    if !guid.is_empty() {
        let id = identity_from_fields(&board, &cpu, &guid).expect("非空 MachineGuid 应能生成身份");
        write_cached_identity(&id);
        return id;
    }
    // 连 MachineGuid 都拿不到时的最后兜底（不缓存，避免写入临时主机名覆盖真实身份）。
    let host = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "host".to_string());
    let synthetic_guid = format!("host:{host}:000000000000");
    DeviceIdentity {
        board_serial: board,
        cpu_serial: cpu,
        machine_code: build_machine_code_from_guid(&synthetic_guid),
        machine_guid: synthetic_guid,
        source: IdentitySource::MachineGuid,
    }
}

static PLATFORM_IDENTITY: OnceLock<DeviceIdentity> = OnceLock::new();

fn platform_identity() -> &'static DeviceIdentity {
    PLATFORM_IDENTITY.get_or_init(resolve_platform_identity)
}

/// 只在已经存在缓存（或环境变量覆盖）时返回机器码，不做注册表/磁盘/WMI 查询。
/// 主程序启动时用它在首屏渲染前立即显示机器码，首次运行返回 None 由后台计算并缓存。
pub fn cached_machine_code() -> Option<String> {
    if let Some(id) = identity_override() {
        return Some(id.machine_code);
    }
    if let Some(id) = PLATFORM_IDENTITY.get() {
        return Some(id.machine_code.clone());
    }
    let id = read_cached_identity()?;
    let code = id.machine_code.clone();
    let _ = PLATFORM_IDENTITY.set(id);
    Some(code)
}

pub fn platform_machine_code() -> String {
    platform_identity().machine_code.clone()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardware_machine_code_is_salted_and_stable() {
        let code = build_machine_code("S624NRCX004VCKMB", "178BFBFF00A70F52");
        assert!(code.starts_with("FXYD-"));
        assert_eq!(code, build_machine_code(" s624nrcx004vckmb ", "178bfbff00a70f52"));
        assert_ne!(code, build_machine_code("S624NRCX004VCKMA", "178BFBFF00A70F52"));
        assert_ne!(code, build_machine_code("S624NRCX004VCKMB", "178BFBFF00A70F53"));

        // 与手工按“盐 + 用途域 + 主板 + CPU”计算的摘要一致，确保盐确实参与派生。
        let digest = Sha256::digest(
            format!(
                "fxxk-yunyundong:device:v2\0{}\0hardware\0s624nrcx004vckmb\x00178bfbff00a70f52",
                MACHINE_SALT
            )
            .as_bytes(),
        );
        assert_eq!(code, format_machine_tag(&digest[..10]).unwrap());
    }

    #[test]
    fn guid_fallback_code_is_stable_and_distinct() {
        let code = build_machine_code_from_guid("Device-Guid-001");
        assert!(code.starts_with("FXYD-"));
        assert_eq!(code, build_machine_code_from_guid("device-guid-001"));
        assert_ne!(code, build_machine_code_from_guid("device-guid-002"));
        assert_ne!(code, build_machine_code("board-001", "cpu-001"));
        assert_ne!(code, build_machine_code("device-guid-001", ""));
    }

    #[test]
    fn serial_placeholder_and_noise_filtering() {
        for bad in [
            "",
            "   ",
            "To be filled by O.E.M.",
            "Default string",
            "System Serial Number",
            "None",
            "N/A",
            "00000000",
            "FFFFFFFF",
            "0",
        ] {
            assert!(!is_usable_serial(bad), "应判为无效序列号: {bad:?}");
        }
        assert!(is_usable_serial(" S624NRCX004VCKMB "));
        assert!(is_usable_serial("178BFBFF00A70F52"));
        assert_eq!(clean_serial("  \"BOARD-001\"\r\n"), "BOARD-001");

        let (board, cpu) = parse_hardware_output("noise\r\nFXXK_BOARD=BOARD-001\r\nFXXK_CPU=CPU-001\r\n");
        assert_eq!(board, "BOARD-001");
        assert_eq!(cpu, "CPU-001");
    }

    #[test]
    fn hardware_source_preferred_with_guid_fallback() {
        let hw = identity_from_fields("BOARD-001", "CPU-001", "ignored-guid").unwrap();
        assert_eq!(hw.source, IdentitySource::Hardware);
        assert_eq!(hw.machine_code, build_machine_code("BOARD-001", "CPU-001"));
        assert!(hw.machine_guid.is_empty());

        let fallback = identity_from_fields("To be filled by O.E.M.", "CPU-001", "guid-001").unwrap();
        assert_eq!(fallback.source, IdentitySource::MachineGuid);
        assert_eq!(fallback.machine_code, build_machine_code_from_guid("guid-001"));
        assert_eq!(fallback.machine_guid, "guid-001");

        let fallback2 = identity_from_fields("BOARD-001", "", "guid-001").unwrap();
        assert_eq!(fallback2.source, IdentitySource::MachineGuid);
        assert_eq!(fallback2.machine_code, build_machine_code_from_guid("guid-001"));

        assert!(identity_from_fields("", "", "").is_none());
        assert!(identity_from_fields("To be filled by O.E.M.", "Default string", "").is_none());
    }

    #[test]
    fn cached_identity_requires_v2_and_matching_code() {
        let hw = identity_from_fields("BOARD-001", "CPU-001", "").unwrap();
        let cache = serde_json::json!({
            "version": 2,
            "source": "hardware",
            "board_serial": "BOARD-001",
            "cpu_serial": "CPU-001",
            "machine_guid": "",
            "machine_code": hw.machine_code,
        });
        assert_eq!(parse_cached_identity(&cache.to_string()), Some(hw.clone()));

        let mut tampered = cache.clone();
        tampered["machine_code"] = serde_json::json!("FXYD-0000-0000-0000-0000");
        assert!(parse_cached_identity(&tampered.to_string()).is_none());

        let mut wrong_source = cache.clone();
        wrong_source["source"] = serde_json::json!("machine_guid");
        assert!(parse_cached_identity(&wrong_source.to_string()).is_none());

        // 旧版 v1 缓存（MachineGuid + 卷序列号）应被忽略并触发重算。
        let legacy = serde_json::json!({
            "version": 1,
            "machine_guid": "guid-001",
            "volume_serial": "A1B2C3D4",
            "machine_code": "FXYD-AAAA-BBBB-CCCC-DDDD",
        });
        assert!(parse_cached_identity(&legacy.to_string()).is_none());

        let fallback = identity_from_fields("", "", "guid-001").unwrap();
        let cache = serde_json::json!({
            "version": 2,
            "source": "machine_guid",
            "board_serial": "",
            "cpu_serial": "",
            "machine_guid": "guid-001",
            "machine_code": fallback.machine_code,
        });
        assert_eq!(parse_cached_identity(&cache.to_string()), Some(fallback));
    }
}
