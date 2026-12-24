//! 本机凭据：Windows DPAPI 加密保存账号密码，只给「自动重登」用。

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use std::fs;
use std::path::PathBuf;
use std::ptr;
use std::time::{SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};

const ENTROPY: &[u8] = b"fxxkyunyundong/credentials/v1";

fn blob_from(data: &[u8]) -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr() as *mut u8,
    }
}

/// 明文 → DPAPI 密文（base64）
pub fn protect(text: &str) -> Result<String, String> {
    if text.is_empty() {
        return Ok(String::new());
    }
    let data = text.as_bytes();
    let entropy = ENTROPY;
    let blob_in = blob_from(data);
    let blob_ent = blob_from(entropy);
    let mut blob_out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: ptr::null_mut() };
    let desc: Vec<u16> = "fxxkyunyundong\0".encode_utf16().collect();
    let ok = unsafe {
        CryptProtectData(
            &blob_in,
            desc.as_ptr(),
            &blob_ent,
            ptr::null(),
            ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut blob_out,
        )
    };
    if ok == 0 {
        return Err(format!("CryptProtectData 失败（错误码 {}）", std::io::Error::last_os_error().raw_os_error().unwrap_or(0)));
    }
    let out = unsafe { std::slice::from_raw_parts(blob_out.pbData, blob_out.cbData as usize) }.to_vec();
    unsafe {
        LocalFree(blob_out.pbData as _);
    }
    Ok(B64.encode(out))
}

/// DPAPI 密文（base64）→ 明文；解不开返回 Err
pub fn unprotect(blob_b64: &str) -> Result<String, String> {
    if blob_b64.is_empty() {
        return Ok(String::new());
    }
    let raw = B64
        .decode(blob_b64.as_bytes())
        .map_err(|e| format!("密文不是合法 base64：{e}"))?;
    let entropy = ENTROPY;
    let blob_in = blob_from(&raw);
    let blob_ent = blob_from(entropy);
    let mut blob_out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: ptr::null_mut() };
    let ok = unsafe {
        CryptUnprotectData(
            &blob_in,
            ptr::null_mut(),
            &blob_ent,
            ptr::null(),
            ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut blob_out,
        )
    };
    if ok == 0 {
        return Err("CryptUnprotectData 失败（可能换了 Windows 用户或机器）".to_string());
    }
    let out = unsafe { std::slice::from_raw_parts(blob_out.pbData, blob_out.cbData as usize) }.to_vec();
    unsafe {
        LocalFree(blob_out.pbData as _);
    }
    Ok(String::from_utf8_lossy(&out).to_string())
}

pub fn cred_path() -> PathBuf {
    crate::paths::data_dir().join("credentials.json")
}

/// 保存凭据（密码走 DPAPI）。返回状态字典，写不进去也不抛给界面。
pub fn save(user: &str, school_code: &str, password: &str) -> serde_json::Value {
    let user = user.trim();
    let school_code = school_code.trim();
    if user.is_empty() || password.is_empty() {
        return serde_json::json!({"saved": false, "message": "学号或密码为空，没有保存"});
    }
    let secret = match protect(password) {
        Ok(s) => s,
        Err(e) => {
            crate::log_warn!("[credentials] 加密失败，不保存：{}", e);
            return serde_json::json!({"saved": false, "message": format!("加密失败：{e}")});
        }
    };
    let saved_at = crate::paths::now_string();
    let payload = serde_json::json!({
        "version": 1,
        "user": user,
        "school_code": school_code,
        "secret": secret,
        "saved_at": saved_at,
    });
    if let Err(e) = crate::paths::write_json_atomic(&cred_path(), &payload, true) {
        crate::log_warn!("[credentials] 写盘失败：{}", e);
        return serde_json::json!({"saved": false, "message": format!("写盘失败：{e}")});
    }
    crate::log_info!("[credentials] 已保存 {} 的凭据（DPAPI 加密）", user);
    serde_json::json!({
        "saved": true, "user": user, "school_code": school_code,
        "saved_at": saved_at, "message": "已保存"
    })
}

/// 读回明文凭据；没有/解不开/文件坏了都返回 None。
pub fn load() -> Option<serde_json::Value> {
    let path = cred_path();
    if !path.is_file() {
        return None;
    }
    let raw = fs::read_to_string(&path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let user = value.get("user").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let secret = value.get("secret").and_then(|v| v.as_str()).unwrap_or("").to_string();
    if user.is_empty() || secret.is_empty() {
        return None;
    }
    let password = unprotect(&secret).ok()?;
    if password.is_empty() {
        return None;
    }
    Some(serde_json::json!({
        "user": user,
        "password": password,
        "school_code": value.get("school_code").and_then(|v| v.as_str()).unwrap_or(""),
        "saved_at": value.get("saved_at").and_then(|v| v.as_str()).unwrap_or(""),
    }))
}

pub fn clear() -> serde_json::Value {
    let path = cred_path();
    let existed = path.is_file();
    if existed {
        if let Err(e) = fs::remove_file(&path) {
            return serde_json::json!({"saved": false, "message": format!("删除失败：{e}")});
        }
        crate::log_info!("[credentials] 已清除本机保存的凭据");
    }
    serde_json::json!({
        "saved": false,
        "message": if existed { "已清除" } else { "本机没有保存过凭据" }
    })
}

pub fn status() -> serde_json::Value {
    if !cred_path().is_file() {
        return serde_json::json!({"saved": false, "usable": false, "user": "", "saved_at": "", "message": ""});
    }
    match load() {
        None => serde_json::json!({
            "saved": true, "usable": false, "user": "", "saved_at": "",
            "message": "本机存了凭据，但当前 Windows 用户解不开（换过用户或机器）"
        }),
        Some(creds) => {
            let user = creds["user"].as_str().unwrap_or("");
            serde_json::json!({
                "saved": true, "usable": true, "user": user,
                "school_code": creds["school_code"],
                "saved_at": creds["saved_at"],
                "message": format!("已保存 {user} 的凭据"),
            })
        }
    }
}

#[allow(dead_code)]
pub fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}
