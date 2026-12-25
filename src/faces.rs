//! 人脸照片质检、照片列表与轮换取片。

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

// ── 照片列表 ─────────────────────────────────────────────────────────
// 面向单账号，不再区分“方案”：当前启用的照片记录在 data/faces.json，
// 照片文件本身仍保存在 data/faces/*.jpg。

fn faces_dir() -> PathBuf {
    crate::paths::data_dir().join("faces")
}

fn photos_path() -> PathBuf {
    crate::paths::data_dir().join("faces.json")
}

fn legacy_profiles_path() -> PathBuf {
    crate::paths::data_dir().join("face_profiles.json")
}

static PHOTO_LOCK: Mutex<()> = Mutex::new(());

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

fn file_photo_names() -> Vec<String> {
    let dir = faces_dir();
    let mut names: Vec<String> = fs::read_dir(&dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| n.to_ascii_lowercase().ends_with(".jpg"))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn read_saved_photos() -> Option<Vec<String>> {
    let path = photos_path();
    if !path.is_file() {
        return None;
    }
    let raw = fs::read_to_string(&path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let arr = val.get("photos")?.as_array()?;
    let mut out: Vec<String> = Vec::new();
    for item in arr {
        if let Some(name) = item.as_str().and_then(|s| valid_photo(s).ok()) {
            if !out.contains(&name) {
                out.push(name);
            }
        }
    }
    Some(out)
}

/// 旧版多方案数据迁移：把所有方案里的照片合并成单一列表（去重）。
fn legacy_profile_photos() -> Vec<String> {
    let Ok(raw) = fs::read_to_string(legacy_profiles_path()) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let profiles = val
        .get("profiles")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut out: Vec<String> = Vec::new();
    for row in &profiles {
        for item in row
            .get("photos")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
        {
            if let Some(name) = item.as_str().and_then(|n| valid_photo(n).ok()) {
                if !out.contains(&name) {
                    out.push(name);
                }
            }
        }
    }
    out
}

/// 当前生效的照片名（可能包含磁盘上已不存在的名字，展示/取路径时会过滤）。
/// 新数据读 data/faces.json；旧版数据按启用方案迁移；两者都没有时使用 data/faces 下的全部照片。
fn load_photo_names() -> Vec<String> {
    if let Some(saved) = read_saved_photos() {
        return saved;
    }
    if legacy_profiles_path().is_file() {
        return legacy_profile_photos();
    }
    file_photo_names()
}

fn current_photo_files() -> Vec<(String, PathBuf)> {
    let stored = load_photo_names();
    let dir = faces_dir();
    file_photo_names()
        .into_iter()
        .filter(|name| stored.iter().any(|s| s == name))
        .map(|name| {
            let path = dir.join(&name);
            (name, path)
        })
        .filter(|(_, path)| path.is_file())
        .collect()
}

/// 当前生效且磁盘上存在的照片名，按文件名排序。
pub fn photo_names() -> Vec<String> {
    current_photo_files().into_iter().map(|(name, _)| name).collect()
}

/// 当前生效且磁盘上存在的照片完整路径，按文件名排序。
pub fn all_paths() -> Vec<String> {
    current_photo_files()
        .into_iter()
        .map(|(_, path)| path.to_string_lossy().to_string())
        .collect()
}

fn save_photo_names(names: &[String]) -> Result<(), String> {
    crate::paths::write_json_atomic(&photos_path(), &json!({"photos": names}), true)
        .map_err(|e| e.to_string())
}

/// 把已落盘的照片加入当前列表；保存列表失败时由调用方清理照片文件。
pub fn add_photo(photo: &str) -> Result<(), String> {
    let photo = valid_photo(photo)?;
    let _g = PHOTO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = faces_dir();
    let mut names: Vec<String> = load_photo_names()
        .into_iter()
        .filter(|name| dir.join(name).is_file())
        .collect();
    if !names.iter().any(|name| name == &photo) {
        names.push(photo);
    }
    save_photo_names(&names)
}

/// 把本机照片文件移到系统回收站，可从回收站恢复。
#[cfg(windows)]
fn recycle_file(path: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::{
        SHFileOperationW, SHFILEOPSTRUCTW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI,
        FOF_SILENT, FO_DELETE,
    };
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("读取照片路径失败：{e}"))?
            .join(path)
    };
    let mut wide: Vec<u16> = abs.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err("照片路径包含非法字符".to_string());
    }
    wide.push(0);
    wide.push(0); // pFrom 需要双 NUL 结尾
    let mut op: SHFILEOPSTRUCTW = unsafe { std::mem::zeroed() };
    op.wFunc = FO_DELETE;
    op.pFrom = wide.as_ptr();
    op.fFlags = (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI) as u16;
    let rc = unsafe { SHFileOperationW(&mut op) };
    if rc != 0 {
        return Err(format!("移到回收站失败（错误码 0x{:X}）", rc));
    }
    if op.fAnyOperationsAborted != 0 {
        return Err("移到回收站被中止".to_string());
    }
    if path.exists() {
        return Err("移到回收站失败：照片文件仍存在".to_string());
    }
    Ok(())
}

#[cfg(not(windows))]
fn recycle_file(path: &Path) -> Result<(), String> {
    fs::remove_file(path).map_err(|e| format!("删除照片文件失败：{e}"))
}

/// 从当前列表移除照片，并把本机照片文件移到系统回收站。
pub fn remove_photo(photo: &str) -> Result<(), String> {
    let photo = valid_photo(photo)?;
    let _g = PHOTO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = faces_dir();
    let mut names: Vec<String> = load_photo_names()
        .into_iter()
        .filter(|name| dir.join(name).is_file())
        .collect();
    let listed = names.iter().any(|name| name == &photo);
    let file = dir.join(&photo);
    if !listed && !file.is_file() {
        return Err("照片不存在".to_string());
    }
    names.retain(|name| name != &photo);
    if file.is_file() {
        recycle_file(&file)?;
    }
    save_photo_names(&names)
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


#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn recycle_file_moves_unicode_photo_to_recycle_bin() {
        let dir = std::env::temp_dir().join(format!("fxxk_recycle_test_测试_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("人脸照片_回收测试.jpg");
        fs::write(&file, b"recycle-check").unwrap();
        recycle_file(&file).expect("移到回收站应成功");
        assert!(!file.exists(), "照片应已从原目录移走");
        let _ = fs::remove_dir(&dir);
    }
}
