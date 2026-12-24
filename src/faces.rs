//! 人脸照片质检、方案库与轮换取片。

use rand::seq::SliceRandom;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const MIN_BYTES: usize = 50 * 1024;
const SOFT_MAX_BYTES: usize = 150 * 1024;
const ASPECT_TARGET: f64 = 3.0 / 4.0;
const ASPECT_TOLERANCE: f64 = 0.05;

fn is_sof(marker: u8) -> bool {
    matches!(
        marker,
        0xC0 | 0xC1 | 0xC2 | 0xC3 | 0xC5 | 0xC6 | 0xC7 | 0xC9 | 0xCA | 0xCB | 0xCD | 0xCE | 0xCF
    )
}

fn check_jpeg(data: &[u8]) -> (bool, String, Option<(u32, u32)>) {
    if data.len() < 3 || &data[..3] != b"\xff\xd8\xff" {
        let head = hex::encode(&data[..data.len().min(3)]);
        return (false, format!("不是 JPEG(文件头 {head})"), None);
    }
    let mut i = 2usize;
    let n = data.len();
    while i + 9 < n {
        if data[i] != 0xFF {
            i += 1;
            continue;
        }
        let marker = data[i + 1];
        if is_sof(marker) {
            let height = u16::from_be_bytes([data[i + 5], data[i + 6]]) as u32;
            let width = u16::from_be_bytes([data[i + 7], data[i + 8]]) as u32;
            return (true, "JPEG".to_string(), Some((width, height)));
        }
        if marker == 0xD8 || marker == 0xD9 || (0xD0..=0xD7).contains(&marker) {
            i += 2;
            continue;
        }
        let seg_len = u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize;
        i += 2 + seg_len;
    }
    (true, "JPEG(未解析到尺寸)".to_string(), None)
}

fn check_aspect_ratio(w: u32, h: u32) -> (bool, String) {
    if w == 0 || h == 0 {
        return (false, "尺寸异常".to_string());
    }
    let ratio = w as f64 / h as f64;
    if (ratio - ASPECT_TARGET).abs() < ASPECT_TOLERANCE {
        return (true, format!("3:4 竖版(宽高比 {ratio:.2})"));
    }
    if (ratio - 1.0).abs() < 0.02 {
        return (false, format!("正方形(宽高比 {ratio:.2})，应为 3:4 竖版"));
    }
    if ratio < 1.0 {
        return (false, format!("竖版但比例不是 3:4(宽高比 {ratio:.2})"));
    }
    (false, format!("横版(宽高比 {ratio:.2})，应为 3:4 竖版"))
}

fn fmt_kb(n: usize) -> String {
    format!("{:.1}KB", n as f64 / 1024.0)
}

/// 校验一张待入库照片。返回 {ok, errors, warning, detail}。
pub fn validate(data: &[u8]) -> Value {
    let mut detail = json!({"bytes": data.len()});
    let (is_jpeg, jpeg_info, size) = check_jpeg(data);
    detail["format"] = json!(jpeg_info);
    if !is_jpeg {
        return json!({
            "ok": false,
            "errors": [format!("格式错误：{jpeg_info}（需 JPEG）")],
            "warning": "",
            "detail": detail,
        });
    }
    let Some((w, h)) = size else {
        return json!({
            "ok": false,
            "errors": ["无法从照片里解析出尺寸，请重新拍摄或选择"],
            "warning": "",
            "detail": detail,
        });
    };
    detail["width"] = json!(w);
    detail["height"] = json!(h);
    let (ratio_ok, ratio_msg) = check_aspect_ratio(w, h);
    detail["ratio"] = json!(ratio_msg);
    let mut errors: Vec<String> = Vec::new();
    if !ratio_ok {
        errors.push(format!("照片比例不合格：{ratio_msg}"));
    }
    let mut warning = String::new();
    if data.len() < MIN_BYTES {
        errors.push(format!(
            "照片仅 {}，低于 50KB，细节不够容易被判不过",
            fmt_kb(data.len())
        ));
    } else if data.len() > SOFT_MAX_BYTES {
        warning = format!("照片 {} 超过建议的 150KB，仍可保存", fmt_kb(data.len()));
    }
    json!({"ok": errors.is_empty(), "errors": errors, "warning": warning, "detail": detail})
}

// ── 方案库 ───────────────────────────────────────────────────────────

fn faces_dir() -> PathBuf {
    crate::paths::data_dir().join("faces")
}

fn profiles_path() -> PathBuf {
    crate::paths::data_dir().join("face_profiles.json")
}

static PROFILE_LOCK: Mutex<()> = Mutex::new(());

fn valid_name(value: &str) -> Result<String, String> {
    let text = value.trim();
    let bad = text.is_empty()
        || text == "."
        || text == ".."
        || text.chars().count() > 40
        || text.chars().any(|c| matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\r' | '\n'));
    if bad {
        return Err("方案名不能为空，且不能包含路径或特殊字符".to_string());
    }
    Ok(text.to_string())
}

fn valid_photo(value: &str) -> Result<String, String> {
    let text = Path::new(value)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if text.is_empty() || text != value.trim() {
        return Err("照片名不合法".to_string());
    }
    Ok(text.to_string())
}

fn load_profiles() -> Value {
    let path = profiles_path();
    if !path.is_file() {
        return json!({"active": "", "profiles": []});
    }
    match fs::read_to_string(&path).ok().and_then(|raw| serde_json::from_str::<Value>(&raw).ok()) {
        Some(raw) if raw.is_object() => json!({
            "active": raw.get("active").and_then(|v| v.as_str()).unwrap_or(""),
            "profiles": raw.get("profiles").and_then(|v| v.as_array()).cloned().unwrap_or_default(),
        }),
        _ => json!({"active": "", "profiles": []}),
    }
}

fn save_profiles(data: &Value) -> Result<(), String> {
    crate::paths::write_json_atomic(&profiles_path(), data, true).map_err(|e| e.to_string())
}

/// 规范化方案库；首次使用时已有照片自动归入默认方案「方案一」。
fn public_profiles(data: &Value) -> Value {
    if data.get("profiles").and_then(|v| v.as_array()).map(|a| a.is_empty()).unwrap_or(true) && !profiles_path().is_file() {
        let faces = faces_dir();
        let mut photos: Vec<String> = Vec::new();
        if faces.is_dir() {
            if let Ok(rd) = fs::read_dir(&faces) {
                let mut names: Vec<String> = rd
                    .filter_map(|e| e.ok())
                    .filter_map(|e| e.file_name().into_string().ok())
                    .filter(|n| n.to_ascii_lowercase().ends_with(".jpg"))
                    .collect();
                names.sort_by_key(|a| a.to_lowercase());
                photos = names;
            }
        }
        if !photos.is_empty() {
            let upgraded = json!({
                "active": "方案一",
                "profiles": [{"name": "方案一", "photos": photos}],
            });
            let _ = save_profiles(&upgraded);
            return public_profiles_no_migrate(&upgraded);
        }
    }
    public_profiles_no_migrate(data)
}

fn public_profiles_no_migrate(data: &Value) -> Value {
    let mut names: Vec<String> = Vec::new();
    let mut rows: Vec<Value> = Vec::new();
    for row in data.get("profiles").and_then(|v| v.as_array()).cloned().unwrap_or_default() {
        let Some(name) = row.get("name").and_then(|v| v.as_str()).and_then(|s| valid_name(s).ok()) else {
            continue;
        };
        if names.contains(&name) {
            continue;
        }
        let mut photos: Vec<String> = Vec::new();
        for raw in row.get("photos").and_then(|v| v.as_array()).cloned().unwrap_or_default() {
            let Some(photo) = raw.as_str().and_then(|s| valid_photo(s).ok()) else {
                continue;
            };
            if !photos.contains(&photo) {
                photos.push(photo);
            }
        }
        rows.push(json!({"name": name, "photos": photos}));
        names.push(name);
    }
    let active_raw = data.get("active").and_then(|v| v.as_str()).unwrap_or("");
    let active = if names.iter().any(|n| n == active_raw) {
        active_raw.to_string()
    } else {
        names.first().cloned().unwrap_or_default()
    };
    json!({"active": active, "profiles": rows})
}

pub fn status() -> Value {
    let _g = PROFILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    public_profiles(&load_profiles())
}

pub fn add_profile(name: &str) -> Result<Value, String> {
    let name = valid_name(name)?;
    let _g = PROFILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut data = public_profiles(&load_profiles());
    if data["profiles"].as_array().unwrap().iter().any(|r| r["name"] == name) {
        return Err("方案名已存在".to_string());
    }
    data["profiles"].as_array_mut().unwrap().push(json!({"name": name, "photos": []}));
    data["active"] = json!(name);
    save_profiles(&data)?;
    Ok(data)
}

pub fn select_profile(name: &str) -> Result<Value, String> {
    let name = valid_name(name)?;
    let _g = PROFILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut data = public_profiles(&load_profiles());
    if !data["profiles"].as_array().unwrap().iter().any(|r| r["name"] == name) {
        return Err("人脸方案不存在".to_string());
    }
    data["active"] = json!(name);
    save_profiles(&data)?;
    Ok(data)
}

pub fn rename_profile(old: &str, new: &str) -> Result<Value, String> {
    let old = valid_name(old)?;
    let new = valid_name(new)?;
    let _g = PROFILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut data = public_profiles(&load_profiles());
    let row = data["profiles"].as_array().unwrap().iter().position(|r| r["name"] == old);
    let Some(idx) = row else {
        return Err("人脸方案不存在".to_string());
    };
    if data["profiles"].as_array().unwrap().iter().enumerate().any(|(i, r)| i != idx && r["name"] == new) {
        return Err("方案名已存在".to_string());
    }
    data["profiles"][idx]["name"] = json!(new);
    if data["active"] == old {
        data["active"] = json!(new);
    }
    save_profiles(&data)?;
    Ok(data)
}

pub fn remove_profile(name: &str) -> Result<Value, String> {
    let name = valid_name(name)?;
    let _g = PROFILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut data = public_profiles(&load_profiles());
    let before = data["profiles"].as_array().map(|a| a.len()).unwrap_or(0);
    data["profiles"] = json!(data["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["name"] != name)
        .cloned()
        .collect::<Vec<_>>());
    if before == data["profiles"].as_array().map(|a| a.len()).unwrap_or(0) {
        return Err("人脸方案不存在".to_string());
    }
    if data["active"] == name {
        data["active"] = json!("");
    }
    save_profiles(&data)?;
    Ok(data)
}

pub fn add_photo(profile: &str, photo: &str) -> Result<Value, String> {
    let profile = valid_name(profile)?;
    let photo = valid_photo(photo)?;
    let _g = PROFILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut data = public_profiles(&load_profiles());
    let Some(idx) = data["profiles"].as_array().unwrap().iter().position(|r| r["name"] == profile) else {
        return Err("人脸方案不存在".to_string());
    };
    let photos = data["profiles"][idx]["photos"].as_array_mut().unwrap();
    if !photos.iter().any(|p| p.as_str() == Some(photo.as_str())) {
        photos.push(json!(photo));
    }
    data["active"] = json!(profile);
    save_profiles(&data)?;
    Ok(data)
}

pub fn remove_photo(profile: &str, photo: &str) -> Result<Value, String> {
    let profile = valid_name(profile)?;
    let photo = valid_photo(photo)?;
    let _g = PROFILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut data = public_profiles(&load_profiles());
    let Some(idx) = data["profiles"].as_array().unwrap().iter().position(|r| r["name"] == profile) else {
        return Err("人脸方案不存在".to_string());
    };
    data["profiles"][idx]["photos"] = json!(data["profiles"][idx]["photos"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p.as_str() != Some(photo.as_str()))
        .cloned()
        .collect::<Vec<_>>());
    save_profiles(&data)?;
    Ok(data)
}

pub fn paths_for(profile: &str) -> Vec<String> {
    let name = profile.trim();
    if name.is_empty() {
        return Vec::new();
    }
    let data = status();
    let faces = faces_dir();
    for row in data["profiles"].as_array().cloned().unwrap_or_default() {
        if row["name"] == name {
            return row["photos"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter_map(|p| p.as_str().map(|s| s.to_string()))
                .map(|p| faces.join(p))
                .filter(|p| p.is_file())
                .map(|p| p.to_string_lossy().to_string())
                .collect();
        }
    }
    Vec::new()
}

pub fn active_paths() -> Vec<String> {
    let data = status();
    paths_for(data["active"].as_str().unwrap_or(""))
}

pub fn list_jpgs() -> Vec<PathBuf> {
    let dir = faces_dir();
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir(&dir) {
        for e in rd.filter_map(|e| e.ok()) {
            let p = e.path();
            if p.is_file() && p.extension().and_then(|x| x.to_str()).map(|x| x.eq_ignore_ascii_case("jpg")).unwrap_or(false) {
                out.push(p);
            }
        }
    }
    out.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    out
}

// ── 刷脸照片轮换 ─────────────────────────────────────────────────────

fn rotation_path() -> PathBuf {
    crate::paths::data_dir().join("face_rotation.json")
}

fn file_md5(path: &str) -> Option<String> {
    fs::read(path).ok().map(|bytes| format!("{:x}", md5::compute(&bytes)))
}

/// 返回 (选中的路径, 本轮已用张数, 池子总张数)。
/// 未激活：只从全部照片里随机取一张，不去重、不轮换、不写状态（同一次任务可能抽到同一张）。
/// 已激活：先按文件 MD5 做一轮去重校验，再按去重后的照片轮换取片，一轮内不重复、连续两次不重复，状态落盘。
pub fn pick_face(paths: &[String], account_key: &str) -> Result<(String, usize, usize), String> {
    let mut entries: Vec<(String, String)> = Vec::new();
    for raw in paths {
        let p = Path::new(raw);
        if !p.is_file() {
            continue;
        }
        let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("").to_string();
        if name.is_empty() || entries.iter().any(|(n, _)| n == &name) {
            continue;
        }
        entries.push((name, raw.clone()));
    }
    if entries.is_empty() {
        return Err("没有人脸照片".to_string());
    }
    if !crate::license::is_activated() {
        if entries.len() == 1 {
            return Ok((entries[0].1.clone(), 1, 1));
        }
        let mut rng = rand::thread_rng();
        let idx = rand::Rng::gen_range(&mut rng, 0..entries.len());
        return Ok((entries[idx].1.clone(), 1, entries.len()));
    }
    // 已激活：一轮 MD5 校验，同内容照片只保留第一张，再去重后的池子里轮换
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut unique: Vec<(String, String)> = Vec::new();
    let mut seen_sigs: Vec<String> = Vec::new();
    for (name, raw) in &entries {
        let sig = file_md5(raw).unwrap_or_else(|| format!("name:{name}"));
        if seen_sigs.contains(&sig) {
            continue;
        }
        seen_sigs.push(sig);
        unique.push((name.clone(), raw.clone()));
    }
    if unique.len() == 1 {
        return Ok((unique[0].1.clone(), 1, 1));
    }
    let names: Vec<String> = unique.iter().map(|(n, _)| n.clone()).collect();
    let pool_sig = {
        let mut h = Sha256::new();
        h.update(names.join("|").as_bytes());
        hex::encode(h.finalize())[..12].to_string()
    };
    let mut state = fs::read_to_string(rotation_path())
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .unwrap_or_else(|| json!({}));
    let mut used: Vec<String> = state
        .get(account_key)
        .and_then(|v| v.get(&pool_sig))
        .and_then(|v| v.get("used"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|v| v.as_str().map(|s| s.to_string()))
        .filter(|n| names.contains(n))
        .collect();
    let last = state
        .get(account_key)
        .and_then(|v| v.get(&pool_sig))
        .and_then(|v| v.get("last"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let remaining: Vec<String> = names.iter().filter(|n| !used.contains(n)).cloned().collect();
    let mut rng = rand::thread_rng();
    let pick = if remaining.is_empty() {
        // 新一轮：上一轮最后一张不参与本轮第一张抽取，避免跨轮连续重复
        used.clear();
        let mut pool: Vec<String> = if names.len() > 1 {
            names.iter().filter(|n| *n != &last).cloned().collect()
        } else {
            names.clone()
        };
        if pool.is_empty() {
            pool = names.clone();
        }
        pool.shuffle(&mut rng);
        pool.choose(&mut rng).cloned().unwrap_or_else(|| names[0].clone())
    } else {
        // 同一轮：排除上一张，避免连续两次重复；若只剩上一张（状态异常兜底）则用原剩余集合
        let mut candidates: Vec<String> = remaining.iter().filter(|n| *n != &last).cloned().collect();
        if candidates.is_empty() {
            candidates = remaining;
        }
        candidates.choose(&mut rng).cloned().unwrap_or_else(|| names[0].clone())
    };
    used.push(pick.clone());
    if let Some(root) = state.as_object_mut() {
        root.entry(account_key.to_string()).or_insert_with(|| json!({}));
        root[account_key][&pool_sig] = json!({"used": used, "last": pick});
    }
    let _ = crate::paths::write_json_atomic(&rotation_path(), &state, false);
    let full = unique
        .iter()
        .find(|(n, _)| n == &pick)
        .map(|(_, r)| r.clone())
        .unwrap_or_else(|| unique[0].1.clone());
    let used_count = state[account_key][&pool_sig]["used"].as_array().map(|a| a.len()).unwrap_or(1);
    Ok((full, used_count, names.len()))
}
