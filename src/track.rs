//! 轨迹引擎：勾选记忆、几何校验、轨迹合成、上报分包与跑前体检。
//! 从原 track_gen.py / track_tags.py 重构为纯 Rust 同步实现。

use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub type Gps = (f64, f64); // (longitude, latitude)

pub const DEFAULT_CHUNK_SIZE: usize = 61;
pub const DEFAULT_POINT_INTERVAL_S: usize = 2;
pub const MAX_TRACK_CLOSURE_GAP_M: f64 = 5.0;
pub const MIN_CLOSURE_SEGMENT_M: f64 = 0.5;
pub const MAX_SEGMENT_SPEED_MS: f64 = 9.0;

// ── 风格参数 ─────────────────────────────────────────────────────────

pub fn default_style() -> serde_json::Map<String, Value> {
    let mut m = serde_json::Map::new();
    let items: [(&str, f64); 14] = [
        ("lap_drift_pct", 0.5),
        ("speed_jitter_pct", 5.0),
        ("cadence_swing_pct", 8.0),
        ("fatigue_dip_pct", 55.0),
        ("finish_kick_pct", 0.0),
        ("path_shift_m", 2.2),
        ("path_wobble_m", 1.6),
        ("gps_noise_m", 0.90),
        ("point_noise_pct", 7.0),
        ("walk_chance_pct", 90.0),
        ("glitch_pct", 1.2),
        ("narrow_limit_enabled", 0.0),
        ("narrow_min_gap_m", 2.4),
        ("narrow_margin_m", 0.45),
    ];
    for (k, v) in items {
        m.insert(k.to_string(), json!(v));
    }
    m
}

fn style_bounds(key: &str) -> Option<(f64, f64)> {
    Some(match key {
        "lap_drift_pct" => (0.0, 5.0),
        "speed_jitter_pct" => (0.0, 16.0),
        "cadence_swing_pct" => (0.0, 15.0),
        "fatigue_dip_pct" => (0.0, 120.0),
        "finish_kick_pct" => (0.0, 20.0),
        "path_shift_m" => (0.0, 10.0),
        "path_wobble_m" => (0.0, 10.0),
        "gps_noise_m" => (0.0, 6.0),
        "point_noise_pct" => (0.0, 20.0),
        "walk_chance_pct" => (0.0, 100.0),
        "glitch_pct" => (0.0, 6.0),
        "narrow_limit_enabled" => (0.0, 1.0),
        "narrow_min_gap_m" => (0.5, 12.0),
        "narrow_margin_m" => (0.0, 3.0),
        _ => return None,
    })
}

/// 把界面/接口传来的风格参数收敛成一份可用的字典：缺的用默认，越界夹回去。
pub fn normalize_style(style: Option<&Value>) -> Result<serde_json::Map<String, Value>, String> {
    let mut out = default_style();
    let Some(style) = style else {
        return Ok(out);
    };
    let Some(obj) = style.as_object() else {
        return Err("style 必须是字典".to_string());
    };
    for (key, value) in obj {
        let Some((low, high)) = style_bounds(key) else {
            continue;
        };
        if value.is_null() || value.as_str() == Some("") {
            continue;
        }
        let num = match value {
            Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
            Value::String(s) => s.trim().parse::<f64>().map_err(|_| format!("style.{key} 必须是数字"))?,
            _ => return Err(format!("style.{key} 必须是数字")),
        };
        if !num.is_finite() {
            return Err(format!("style.{key} 必须是有限数字"));
        }
        out.insert(key.clone(), json!(num.clamp(low, high)));
    }
    Ok(out)
}

// ── 轨迹勾选（track_tags）───────────────────────────────────────────

static TAGS_LOCK: Mutex<()> = Mutex::new(());

fn selection_path() -> PathBuf {
    crate::paths::data_dir().join("track_selection.json")
}

fn load_selection() -> Value {
    fs::read_to_string(selection_path())
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| json!({}))
}

pub fn track_pool(tracks_dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    if let Ok(rd) = fs::read_dir(tracks_dir) {
        for e in rd.filter_map(|e| e.ok()) {
            let p = e.path();
            if p.is_file() && p.extension().and_then(|s| s.to_str()).map(|s| s.eq_ignore_ascii_case("json")).unwrap_or(false) {
                if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                    names.push(stem.to_string());
                }
            }
        }
    }
    names.sort_by_key(|a| a.to_lowercase());
    names
}

fn area_key(ra_name: &str) -> String {
    crate::paths::shared_area_name(ra_name)
}

fn selection_rows(school_code: &str) -> HashMap<String, Vec<String>> {
    let mut out = HashMap::new();
    let data = load_selection();
    let Some(rows) = data.get(school_code).and_then(|v| v.as_object()) else {
        return out;
    };
    for (ra, files) in rows {
        let Some(arr) = files.as_array() else { continue };
        let mut names: Vec<String> = Vec::new();
        for item in arr {
            let Some(text) = item.as_str() else { continue };
            let text = text.trim();
            if !text.is_empty() && !names.iter().any(|n| n == text) {
                names.push(text.to_string());
            }
        }
        if !names.is_empty() {
            out.insert(ra.clone(), names);
        }
    }
    out
}

/// 该场地勾选过的轨迹名（不带后缀）；没勾选返回空列表。
pub fn selected(school_code: &str, ra_name: &str) -> Vec<String> {
    let ra = ra_name.trim();
    if ra.is_empty() || school_code.trim().is_empty() {
        return Vec::new();
    }
    let rows = selection_rows(school_code.trim());
    let key = area_key(ra);
    if let Some(files) = rows.get(&key) {
        return files.clone();
    }
    for (old_key, files) in &rows {
        if area_key(old_key) == key {
            return files.clone();
        }
    }
    Vec::new()
}

pub fn set_selected(school_code: &str, ra_name: &str, files: &[String], tracks_dir: Option<&Path>) -> Result<Vec<String>, String> {
    let code = school_code.trim();
    let ra = ra_name.trim();
    if code.is_empty() {
        return Err("学校不能为空".to_string());
    }
    if ra.is_empty() {
        return Err("跑区不能为空".to_string());
    }
    let mut wanted: Vec<String> = Vec::new();
    for raw in files {
        let path = Path::new(raw.trim());
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or(raw.trim()).to_string();
        if !stem.is_empty() && !wanted.iter().any(|n| n == &stem) {
            wanted.push(stem);
        }
    }
    if let Some(dir) = tracks_dir {
        let have: Vec<String> = track_pool(dir).iter().map(|s| s.to_lowercase()).collect();
        wanted.retain(|n| have.contains(&n.to_lowercase()));
    }
    let key = area_key(ra);
    let _g = TAGS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut data = load_selection();
    let mut rows = data
        .get(code)
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let old_keys: Vec<String> = rows.keys().filter(|k| area_key(k) == key).cloned().collect();
    for k in old_keys {
        rows.remove(&k);
    }
    if !wanted.is_empty() {
        rows.insert(key, json!(wanted));
    }
    if rows.is_empty() {
        if let Some(root) = data.as_object_mut() {
            root.remove(code);
        }
    } else if let Some(root) = data.as_object_mut() {
        root.insert(code.to_string(), Value::Object(rows));
    }
    let _ = crate::paths::write_json_atomic(&selection_path(), &data, true);
    Ok(wanted)
}

/// 该跑区本次可用的轨迹：只返回明确勾选且真实存在的文件；未勾选 = 无可用轨迹。
pub fn selected_track_paths(school_code: &str, ra_name: &str, tracks_dir: &Path) -> Vec<String> {
    let all_names = track_pool(tracks_dir);
    if all_names.is_empty() {
        return Vec::new();
    }
    let chosen = selected(school_code, ra_name);
    if chosen.is_empty() {
        return Vec::new();
    }
    let lower: Vec<String> = all_names.iter().map(|n| n.to_lowercase()).collect();
    let mut out = Vec::new();
    for c in chosen {
        if let Some(idx) = lower.iter().position(|n| *n == c.to_lowercase()) {
            out.push(tracks_dir.join(format!("{}.json", all_names[idx])).to_string_lossy().to_string());
        }
    }
    out
}

// ── 几何基础 ───────────────────────────────────────────────────────────

pub fn geodesic_distance_m(a: Gps, b: Gps) -> f64 {
    let lat1 = a.1.to_radians();
    let lat2 = b.1.to_radians();
    let dlat = (b.1 - a.1).to_radians();
    let dlon = (b.0 - a.0).to_radians();
    let h = (dlat / 2.0).sin().powi(2) + lat1.cos() * lat2.cos() * (dlon / 2.0).sin().powi(2);
    2.0 * 6_371_008.8 * h.sqrt().asin()
}

pub fn point_in_polygon(point: Gps, polygon: &[Gps]) -> bool {
    if polygon.len() < 3 {
        return true;
    }
    let mut inside = false;
    let n = polygon.len();
    let mut j = n - 1;
    for i in 0..n {
        let (xi, yi) = polygon[i];
        let (xj, yj) = polygon[j];
        if ((yi > point.1) != (yj > point.1)) && (point.0 < (xj - xi) * (point.1 - yi) / (yj - yi) + xi) {
            inside = !inside;
        }
        j = i;
    }
    inside
}

pub fn parse_fence(fence: &Value) -> Vec<Gps> {
    if fence.is_null() {
        return Vec::new();
    }
    if let Some(s) = fence.as_str() {
        let mut out = Vec::new();
        for part in s.split('|') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let nums: Vec<f64> = part
                .split(|c| c == ',' || c == ';' || c == ' ')
                .filter_map(|x| x.trim().parse::<f64>().ok())
                .collect();
            if nums.len() >= 2 {
                out.push((nums[0], nums[1]));
            }
        }
        return out;
    }
    if let Some(arr) = fence.as_array() {
        let mut out = Vec::new();
        for item in arr {
            if let Some(pair) = item.as_array() {
                if pair.len() >= 2 {
                    if let (Some(lon), Some(lat)) = (pair[0].as_f64(), pair[1].as_f64()) {
                        out.push((lon, lat));
                    }
                }
            } else if let Some(p) = item.as_object() {
                let get = |keys: &[&str]| keys.iter().find_map(|k| p.get(*k).and_then(|v| v.as_f64()));
                let lon = get(&["lon", "lng", "longitude", "x"]);
                let lat = get(&["lat", "latitude", "y"]);
                if let (Some(lon), Some(lat)) = (lon, lat) {
                    out.push((lon, lat));
                }
            }
        }
        return out;
    }
    Vec::new()
}

pub fn list_all_json_files(dir: &str) -> Result<Vec<String>, String> {
    let path = Path::new(dir);
    if !path.is_dir() {
        return Err(format!("轨迹目录不存在: {dir}，请为该学校配置轨迹文件"));
    }
    let mut names: Vec<String> = Vec::new();
    for e in fs::read_dir(path).map_err(|e| e.to_string())?.filter_map(|e| e.ok()) {
        let p = e.path();
        if p.is_file()
            && p.extension()
                .and_then(|s| s.to_str())
                .map(|s| s.eq_ignore_ascii_case("json"))
                .unwrap_or(false)
        {
            if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                names.push(name.to_string());
            }
        }
    }
    names.sort_by_key(|a| a.to_lowercase());
    if names.is_empty() {
        return Err(format!("轨迹目录为空: {dir}"));
    }
    Ok(names
        .into_iter()
        .map(|n| path.join(n).to_string_lossy().to_string())
        .collect())
}

fn parse_point_list(raw: &Value) -> Result<Vec<Gps>, String> {
    let Some(arr) = raw.as_array() else {
        return Err("轨迹文件顶层必须为 list".to_string());
    };
    if arr.len() < 2 {
        return Err("轨迹点数量不足".to_string());
    }
    let mut points: Vec<Gps> = Vec::new();
    for (idx, item) in arr.iter().enumerate() {
        let pair = if let Some(p) = item.as_array() {
            if p.len() != 2 {
                return Err(format!("第 {idx} 个轨迹点格式错误"));
            }
            let lon = p[0].as_f64().or_else(|| p[0].as_str().and_then(|s| s.parse().ok()));
            let lat = p[1].as_f64().or_else(|| p[1].as_str().and_then(|s| s.parse().ok()));
            match (lon, lat) {
                (Some(lon), Some(lat)) => (lon, lat),
                _ => return Err(format!("第 {idx} 个轨迹点格式错误")),
            }
        } else if let Some(obj) = item.as_object() {
            // 兼容 pointsList 结构：{"point": "lon,lat"}
            let text = obj.get("point").and_then(|v| v.as_str()).unwrap_or("");
            let mut it = text.split(',');
            let lon = it.next().and_then(|s| s.trim().parse::<f64>().ok());
            let lat = it.next().and_then(|s| s.trim().parse::<f64>().ok());
            match (lon, lat) {
                (Some(lon), Some(lat)) => (lon, lat),
                _ => return Err(format!("第 {idx} 个轨迹点格式错误")),
            }
        } else {
            return Err(format!("第 {idx} 个轨迹点格式错误"));
        };
        if !pair.0.is_finite() || !pair.1.is_finite() {
            return Err(format!("第 {idx} 个点包含非有限坐标"));
        }
        if !(-180.0..=180.0).contains(&pair.0) {
            return Err(format!("第 {idx} 个点经度超范围: {}", pair.0));
        }
        if !(-90.0..=90.0).contains(&pair.1) {
            return Err(format!("第 {idx} 个点纬度超范围: {}", pair.1));
        }
        if points.last() == Some(&pair) {
            continue;
        }
        points.push(pair);
    }
    if points.len() < 2 {
        return Err("轨迹有效点数量不足".to_string());
    }
    Ok(points)
}

pub fn load_track_points_from_json(json_path: &str) -> Result<Vec<Gps>, String> {
    if !Path::new(json_path).exists() {
        return Err(format!("轨迹文件不存在: {json_path}"));
    }
    let raw = fs::read_to_string(json_path).map_err(|e| e.to_string())?;
    let value: Value = serde_json::from_str(&raw).map_err(|e| format!("轨迹文件不是合法 JSON: {e}"))?;
    // 真机录制格式：{"data":{"pointsList":[...]}}
    if let Some(points) = extract_recorded_points(&value) {
        return parse_point_list(&json!(points.iter().map(|p| json!([p.0, p.1])).collect::<Vec<_>>()));
    }
    parse_point_list(&value)
}

fn extract_recorded_points(value: &Value) -> Option<Vec<Gps>> {
    fn walk(node: &Value, depth: usize) -> Option<Vec<Gps>> {
        if depth > 6 {
            return None;
        }
        if let Some(obj) = node.as_object() {
            for key in ["pointsList", "pointList", "runRecordDetails", "recordDetails", "points"] {
                if let Some(arr) = obj.get(key).and_then(|v| v.as_array()) {
                    if !arr.is_empty() {
                        let mut out = Vec::new();
                        for item in arr {
                            if let Some(p) = item.as_object() {
                                if let Some(text) = p.get("point").and_then(|v| v.as_str()) {
                                    let mut it = text.split(',');
                                    let lon = it.next().and_then(|s| s.trim().parse::<f64>().ok());
                                    let lat = it.next().and_then(|s| s.trim().parse::<f64>().ok());
                                    if let (Some(lon), Some(lat)) = (lon, lat) {
                                        out.push((lon, lat));
                                        continue;
                                    }
                                }
                                // {"longitude":..,"latitude":..}
                                if let (Some(lon), Some(lat)) = (
                                    p.get("longitude").or_else(|| p.get("lon")).and_then(|v| v.as_f64()),
                                    p.get("latitude").or_else(|| p.get("lat")).and_then(|v| v.as_f64()),
                                ) {
                                    out.push((lon, lat));
                                }
                            } else if let Some(pair) = item.as_array() {
                                if pair.len() == 2 {
                                    if let (Some(lon), Some(lat)) = (pair[0].as_f64(), pair[1].as_f64()) {
                                        out.push((lon, lat));
                                    }
                                }
                            } else if let Some(s) = item.as_str() {
                                let mut it = s.split(',');
                                let lon = it.next().and_then(|x| x.trim().parse::<f64>().ok());
                                let lat = it.next().and_then(|x| x.trim().parse::<f64>().ok());
                                if let (Some(lon), Some(lat)) = (lon, lat) {
                                    out.push((lon, lat));
                                }
                            }
                        }
                        if out.len() >= 2 {
                            return Some(out);
                        }
                    }
                }
            }
            for v in obj.values() {
                if let Some(found) = walk(v, depth + 1) {
                    return Some(found);
                }
            }
        } else if let Some(arr) = node.as_array() {
            for v in arr.iter().take(20) {
                if let Some(found) = walk(v, depth + 1) {
                    return Some(found);
                }
            }
        }
        None
    }
    walk(value, 0)
}

fn ensure_closed_loop(points: &[Gps]) -> Result<Vec<Gps>, String> {
    if points.len() < 3 {
        return Err("闭环轨迹至少需要 3 个有效点".to_string());
    }
    let mut closed = points.to_vec();
    let gap = geodesic_distance_m(closed[closed.len() - 1], closed[0]);
    if gap > MAX_TRACK_CLOSURE_GAP_M {
        return Err(format!(
            "轨迹未闭合，首尾相距 {gap:.2} 米，超过允许值 {MAX_TRACK_CLOSURE_GAP_M:.2} 米"
        ));
    }
    if gap > 0.0 {
        closed.push(closed[0]);
    } else {
        let first = closed[0];
        if let Some(last) = closed.last_mut() {
            *last = first;
        }
    }
    while closed.len() >= 4
        && geodesic_distance_m(closed[closed.len() - 2], closed[0]) < MIN_CLOSURE_SEGMENT_M
    {
        closed.remove(closed.len() - 2);
    }
    Ok(closed)
}

fn prepare_open_route(points: &[Gps]) -> Result<Vec<Gps>, String> {
    let mut forward: Vec<Gps> = Vec::new();
    for p in points {
        if forward.last() != Some(p) {
            forward.push(*p);
        }
    }
    if forward.len() >= 3 && forward[forward.len() - 1] == forward[0] {
        forward.pop();
    }
    if forward.len() < 2 {
        return Err("开放路线至少需要 2 个不同坐标点".to_string());
    }
    let mut len = 0.0;
    for i in 1..forward.len() {
        len += geodesic_distance_m(forward[i - 1], forward[i]);
    }
    if len <= 0.0 {
        return Err("开放路线长度必须大于 0".to_string());
    }
    Ok(forward)
}

pub fn prepare_route_points(points: &[Gps], route_mode: &str) -> Result<(Vec<Gps>, String), String> {
    if !["auto", "loop", "out_and_back"].contains(&route_mode) {
        return Err(format!("route_mode 必须是以下值之一: auto, loop, out_and_back"));
    }
    if points.len() < 2 {
        return Err("路线至少需要 2 个有效点".to_string());
    }
    let gap = geodesic_distance_m(points[points.len() - 1], points[0]);
    let resolved = if route_mode == "auto" {
        if points.len() >= 3 && gap <= MAX_TRACK_CLOSURE_GAP_M {
            "loop"
        } else {
            "out_and_back"
        }
    } else {
        route_mode
    };
    if resolved == "loop" {
        Ok((ensure_closed_loop(points)?, "loop".to_string()))
    } else {
        Ok((prepare_open_route(points)?, "out_and_back".to_string()))
    }
}

pub(crate) fn rotate_closed_route(points: &[Gps], offset: usize) -> Vec<Gps> {
    if points.len() < 3 {
        return points.to_vec();
    }
    let closed = points[0] == points[points.len() - 1];
    let core: Vec<Gps> = if closed { points[..points.len() - 1].to_vec() } else { points.to_vec() };
    if core.len() < 2 {
        return points.to_vec();
    }
    let off = offset % core.len();
    let mut out: Vec<Gps> = core[off..].iter().chain(core[..off].iter()).cloned().collect();
    if closed {
        out.push(out[0]);
    }
    out
}

// ── 生成与上报 ───────────────────────────────────────────────────────

pub struct GenerateParams {
    pub target_distance: f64,
    pub record_id: String,
    pub user: String,
    pub ra_name: String,
    pub school_id: String,
    pub cadence_range_spm: (f64, f64),
    pub pace_range_min_per_km: (f64, f64),
    pub stride_range: (f64, f64),
    pub json_dir: Option<String>,
    pub random_seed: Option<u64>,
    pub start_epoch_s: Option<i64>,
    pub route_mode: String,
    pub style: Option<Value>,
    pub fence: Value,
    pub variant_key: String,
    pub track_files: Option<Vec<String>>,
    pub lane_m: f64,
    pub replay_points: Option<Vec<Value>>,
    /// 未激活降级：固定起点/首条轨迹，走线、配速、步频更规整。
    pub restricted: bool,
}

impl Default for GenerateParams {
    fn default() -> Self {
        Self {
            target_distance: 2000.0,
            record_id: "preflight".into(),
            user: "preflight".into(),
            ra_name: String::new(),
            school_id: String::new(),
            cadence_range_spm: (132.0, 150.0),
            pace_range_min_per_km: (6.8, 8.2),
            stride_range: (0.92, 1.02),
            json_dir: None,
            random_seed: None,
            start_epoch_s: None,
            route_mode: "auto".into(),
            style: None,
            fence: Value::Null,
            variant_key: String::new(),
            track_files: None,
            lane_m: 0.0,
            replay_points: None,
            restricted: false,
        }
    }
}

pub(crate) fn pick_tracks_by_names(paths: &[String], wanted: &[String], ra_name: &str) -> Result<Vec<String>, String> {
    let names: Vec<String> = wanted.iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    if names.is_empty() {
        return Ok(paths.to_vec());
    }
    let mut picked: Vec<String> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    for name in names {
        let key = Path::new(&name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&name)
            .to_lowercase();
        match paths.iter().find(|p| {
            Path::new(p)
                .file_stem()
                .and_then(|s| s.to_str())
                .map(|s| s.to_lowercase() == key)
                .unwrap_or(false)
        }) {
            Some(p) => {
                if !picked.contains(p) {
                    picked.push(p.clone());
                }
            }
            None => missing.push(name),
        }
    }
    if !missing.is_empty() {
        let avail: Vec<String> = paths
            .iter()
            .map(|p| Path::new(p).file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string())
            .collect();
        return Err(format!(
            "跑区「{ra_name}」没有这些轨迹：{}，可选：{}",
            missing.join("、"),
            if avail.is_empty() { "无".to_string() } else { avail.join("、") }
        ));
    }
    Ok(picked)
}

/// 生成整场轨迹并按 61 点分包（实现见 trackgen，与 Python 版逐函数对齐）。
pub fn generate_run_data(params: &GenerateParams) -> Result<Vec<Value>, String> {
    crate::trackgen::generate_run_data(params)
}

// ── 跑前体检 ───────────────────────────────────────────────────────────

fn check_item(key: &str, label: &str, ok: bool, detail: impl Into<Value>) -> Value {
    json!({"key": key, "label": label, "ok": ok, "detail": detail.into()})
}

fn point_field<'a>(p: &'a Value, camel: &str, snake: &str) -> Option<&'a Value> {
    p.get(camel).or_else(|| p.get(snake))
}

fn point_num(p: &Value, camel: &str, snake: &str) -> f64 {
    point_field(p, camel, snake).and_then(|v| v.as_f64()).unwrap_or(0.0)
}

fn point_int(p: &Value, camel: &str, snake: &str) -> i64 {
    point_field(p, camel, snake)
        .map(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)).unwrap_or(0))
        .unwrap_or(0)
}

fn point_lonlat(p: &Value) -> (f64, f64) {
    if let (Some(lon), Some(lat)) = (p.get("longitude").and_then(|v| v.as_f64()), p.get("latitude").and_then(|v| v.as_f64())) {
        return (lon, lat);
    }
    if let Some(text) = p.get("point").and_then(|v| v.as_str()) {
        let mut it = text.split(',');
        let lon = it.next().and_then(|s| s.trim().parse::<f64>().ok()).unwrap_or(0.0);
        let lat = it.next().and_then(|s| s.trim().parse::<f64>().ok()).unwrap_or(0.0);
        return (lon, lat);
    }
    (0.0, 0.0)
}

pub fn preflight_report(
    points: &[Value],
    target_distance: f64,
    pace_range: (f64, f64),
    cadence_range: (f64, f64),
    stride_range: (f64, f64),
    fence: Option<&[Gps]>,
    max_speed_ms: f64,
) -> Value {
    let pts = points;
    let mut checks: Vec<Value> = Vec::new();
    let mut metrics = serde_json::Map::new();
    checks.push(check_item("points", "点数够用（≥20）", pts.len() >= 20, format!("{} 点", pts.len())));
    if pts.len() < 2 {
        return json!({"ok": false, "checks": checks, "metrics": metrics});
    }
    let mileage_at = |p: &Value| point_num(p, "runMileage", "run_mileage_m");
    let time_at = |p: &Value| point_int(p, "runTime", "run_time");
    let step_at = |p: &Value| point_int(p, "runStep", "run_step");
    let mileage = mileage_at(pts.last().unwrap()) - mileage_at(&pts[0]);
    let duration = time_at(pts.last().unwrap()) - time_at(&pts[0]);
    let steps = step_at(pts.last().unwrap()) - step_at(&pts[0]);
    let pace = if mileage > 0.0 && duration > 0 { (duration as f64 / 60.0) / (mileage / 1000.0) } else { 0.0 };
    let cadence = if duration > 0 { steps as f64 / (duration as f64 / 60.0) } else { 0.0 };
    let stride = if steps > 0 { mileage / steps as f64 } else { 0.0 };
    metrics.insert("points".into(), json!(pts.len()));
    metrics.insert("distance_m".into(), json!(round1(mileage)));
    metrics.insert("duration_s".into(), json!(duration));
    metrics.insert("avg_pace_min_per_km".into(), json!(round2(pace)));
    metrics.insert("avg_cadence_spm".into(), json!(round1(cadence)));
    metrics.insert("avg_stride_m".into(), json!(round3(stride)));

    let monotonic_time = pts.windows(2).all(|w| time_at(&w[1]) > time_at(&w[0]));
    let monotonic_mile = pts.windows(2).all(|w| mileage_at(&w[1]) >= mileage_at(&w[0]));
    let monotonic_step = pts.windows(2).all(|w| step_at(&w[1]) >= step_at(&w[0]));
    checks.push(check_item("time", "时间严格递增", monotonic_time, ""));
    checks.push(check_item("mileage", "里程单调不减", monotonic_mile, ""));
    checks.push(check_item("steps", "步数单调不减", monotonic_step, ""));
    checks.push(check_item(
        "distance",
        "里程到点",
        (mileage - target_distance).abs() <= 1.0,
        format!("{mileage:.1} / {target_distance:.0} 米"),
    ));
    let (pace_low, pace_high) = (pace_range.0.min(pace_range.1), pace_range.0.max(pace_range.1));
    checks.push(check_item(
        "pace",
        "平均配速落在设定区间",
        pace >= pace_low - 0.06 && pace <= pace_high + 0.06,
        format!("{pace:.2} vs {pace_low:.2}~{pace_high:.2}"),
    ));
    let (cad_low, cad_high) = (cadence_range.0.min(cadence_range.1), cadence_range.0.max(cadence_range.1));
    checks.push(check_item(
        "cadence",
        "平均步频落在设定区间",
        cadence >= cad_low - 6.0 && cadence <= cad_high + 6.0,
        format!("{cadence:.1} vs {cad_low:.0}~{cad_high:.0}"),
    ));
    let (str_low, str_high) = (stride_range.0.min(stride_range.1), stride_range.0.max(stride_range.1));
    checks.push(check_item(
        "stride",
        "平均步幅自洽",
        stride >= str_low * 0.85 && stride <= str_high * 1.15,
        format!("{stride:.2} vs {str_low:.2}~{str_high:.2} 米"),
    ));
    let mut speeds: Vec<f64> = Vec::new();
    for w in pts.windows(2) {
        let span = time_at(&w[1]) - time_at(&w[0]);
        let dist = mileage_at(&w[1]) - mileage_at(&w[0]);
        if span > 0 && dist > 0.0 {
            speeds.push(dist / span as f64);
        }
    }
    let v_max = speeds.iter().cloned().fold(0.0f64, f64::max);
    let fast_share = if speeds.is_empty() {
        0.0
    } else {
        speeds.iter().filter(|v| **v > max_speed_ms).count() as f64 / speeds.len() as f64
    };
    metrics.insert("max_segment_speed_ms".into(), json!(round2(v_max)));
    metrics.insert("fast_segment_share_pct".into(), json!(round2(100.0 * fast_share)));
    checks.push(check_item(
        "speed",
        "尖峰只是极少数",
        fast_share <= 0.03 && v_max <= MAX_SEGMENT_SPEED_MS,
        format!("最快 {v_max:.2} m/s（{:.0} km/h）· 超阈段占 {:.1}%", v_max * 3.6, fast_share * 100.0),
    ));
    let gaps: Vec<i64> = pts.windows(2).map(|w| time_at(&w[1]) - time_at(&w[0])).collect();
    checks.push(check_item(
        "interval",
        "采样间隔合理（1~9 秒）",
        gaps.iter().all(|g| (1..=9).contains(g)),
        format!("{:?}", {
            let mut uniq: Vec<i64> = gaps.clone();
            uniq.sort_unstable();
            uniq.dedup();
            uniq.truncate(8);
            uniq
        }),
    ));
    let mut worst_jump = 0.0f64;
    let mut over = 0usize;
    for w in pts.windows(2) {
        let geo = geodesic_distance_m(point_lonlat(&w[0]), point_lonlat(&w[1]));
        let jump = (geo - (mileage_at(&w[1]) - mileage_at(&w[0]))).abs();
        if jump > worst_jump {
            worst_jump = jump;
        }
        if jump > 15.0 {
            over += 1;
        }
    }
    metrics.insert("max_gps_jump_m".into(), json!(round1(worst_jump)));
    checks.push(check_item(
        "gps_jump",
        "没有 GPS 瞬移点",
        worst_jump <= 25.0,
        format!("最大偏差 {worst_jump:.1} 米（>15 米的段 {over} 个）"),
    ));
    // 分公里配速
    let mut buckets: std::collections::BTreeMap<i64, (f64, f64)> = std::collections::BTreeMap::new();
    for w in pts.windows(2) {
        let span = (time_at(&w[1]) - time_at(&w[0])) as f64;
        let dist = mileage_at(&w[1]) - mileage_at(&w[0]);
        if span <= 0.0 || dist <= 0.0 {
            continue;
        }
        let key = (((mileage_at(&w[0]) + mileage_at(&w[1])) / 2.0) / 1000.0).floor() as i64;
        let slot = buckets.entry(key).or_insert((0.0, 0.0));
        slot.0 += span;
        slot.1 += dist;
    }
    let km_paces: Vec<f64> = buckets
        .values()
        .filter(|(_, dist)| *dist >= 900.0)
        .map(|(seconds, dist)| seconds / 60.0 / (dist / 1000.0))
        .collect();
    if km_paces.len() >= 2 {
        metrics.insert("km_paces".into(), json!(km_paces.iter().map(|v| round2(*v)).collect::<Vec<_>>()));
        let spread = (km_paces[km_paces.len() - 1] - km_paces[0]) / km_paces[0];
        checks.push(check_item(
            "split",
            "分段配速是正分割（后段不更快）",
            spread >= -0.02,
            km_paces.iter().map(|v| format!("{v:.2}")).collect::<Vec<_>>().join("·"),
        ));
        checks.push(check_item(
            "split_range",
            "全程掉速不过分（≤50%，真机也是越跑越慢）",
            spread <= 0.50,
            format!("后段比前段 {:+.1}%", spread * 100.0),
        ));
    }
    let start_still = mileage_at(&pts[0]) == 0.0 && step_at(&pts[0]) == 0;
    checks.push(check_item("start_stop", "起止有原地站立点（像真人）", start_still, ""));
    if let Some(fence) = fence {
        if !fence.is_empty() {
            let outside = pts.iter().filter(|p| !point_in_polygon(point_lonlat(p), fence)).count();
            checks.push(check_item("fence", "所有点都在跑区内", outside == 0, format!("越界 {outside} 点")));
        }
    }
    let ok = checks.iter().all(|c| c["ok"].as_bool().unwrap_or(false));
    json!({"ok": ok, "checks": checks, "metrics": metrics})
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}
fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}
fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

/// 从真机记录中提取几何并估算风格参数（完整报告，见 trackgen）。
pub fn measure_recorded_style(points: &[crate::trackgen::RecPoint]) -> Value {
    crate::trackgen::measure_recorded_style(points)
}

/// 把真机记录的圈间间距/速度质感翻译成走线场参数建议。
pub fn suggest_style_from_record(report: &Value, current: Option<&Value>) -> Value {
    crate::trackgen::suggest_style_from_record(report, current)
}

/// 寻找轨迹的窄口/自交缺陷（预算模型 + 同片合并，见 trackgen）。
pub fn analyze_route_defects(points: &[Gps], min_gap_m: f64) -> Vec<Value> {
    crate::trackgen::analyze_route_defects(points, min_gap_m, 5)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn style_defaults_and_clamp() {
        let s = normalize_style(Some(&json!({"fatigue_dip_pct": 999, "speed_jitter_pct": -5}))).unwrap();
        assert_eq!(s["fatigue_dip_pct"].as_f64().unwrap(), 120.0);
        assert_eq!(s["speed_jitter_pct"].as_f64().unwrap(), 0.0);
        assert_eq!(s["gps_noise_m"].as_f64().unwrap(), 0.9);
    }

    #[test]
    fn generate_payload_is_consistent() {
        // 400m 圆形操场
        let mut pts: Vec<Gps> = Vec::new();
        for i in 0..36 {
            let ang = std::f64::consts::TAU * i as f64 / 36.0;
            pts.push((120.0 + 0.0005 * ang.cos(), 30.0 + 0.00045 * ang.sin()));
        }
        pts.push(pts[0]);
        let dir = std::env::temp_dir().join(format!("fxxk_test_tracks_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let file = dir.join("test.json");
        fs::write(&file, serde_json::to_string(&pts).unwrap()).unwrap();
        let params = GenerateParams {
            target_distance: 1000.0,
            user: "u1".into(),
            record_id: "r1".into(),
            ra_name: "测试操场".into(),
            school_id: "test".into(),
            json_dir: Some(dir.to_string_lossy().to_string()),
            track_files: Some(vec!["test".into()]),
            random_seed: Some(12345),
            start_epoch_s: Some(1_800_000_000),
            ..Default::default()
        };
        let payloads = generate_run_data(&params).unwrap();
        assert!(payloads.len() >= 2);
        let total: f64 = payloads.iter().map(|p| p["mileage"].as_f64().unwrap()).sum();
        assert!((total - 1000.0).abs() < 1e-6);
        let points: Vec<Value> = payloads
            .iter()
            .flat_map(|p| p["cardPointList"].as_array().unwrap().clone())
            .collect();
        let report = preflight_report(
            &points,
            1000.0,
            (6.8, 8.2),
            (132.0, 150.0),
            (0.92, 1.02),
            None,
            4.2,
        );
        assert_eq!(report["ok"], true, "{}", serde_json::to_string_pretty(&report).unwrap());
        let _ = fs::remove_dir_all(&dir);
    }
    fn circle_track(r_lon: f64, r_lat: f64, n: usize) -> Vec<Gps> {
        let mut pts: Vec<Gps> = Vec::new();
        for i in 0..n {
            let ang = std::f64::consts::TAU * i as f64 / n as f64;
            pts.push((120.0 + r_lon * ang.cos(), 30.0 + r_lat * ang.sin()));
        }
        pts.push(pts[0]);
        pts
    }

    fn write_track(dir: &Path, name: &str, value: &Value) -> String {
        let path = dir.join(format!("{name}.json"));
        fs::write(&path, serde_json::to_string(value).unwrap()).unwrap();
        path.to_string_lossy().to_string()
    }

    fn points_of(payloads: &[Value]) -> Vec<Value> {
        payloads
            .iter()
            .flat_map(|p| p["cardPointList"].as_array().unwrap().clone())
            .collect()
    }

    #[test]
    fn generate_default_run_matches_preflight() {
        let dir = std::env::temp_dir().join(format!("fxxk_test_gen_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let pts = circle_track(0.00062, 0.00056, 48);
        write_track(&dir, "操场", &serde_json::to_value(&pts).unwrap());
        let params = GenerateParams {
            target_distance: 2000.0,
            record_id: "rec-1".into(),
            user: "u1".into(),
            ra_name: "操场".into(),
            school_id: "106".into(),
            json_dir: Some(dir.to_string_lossy().to_string()),
            random_seed: Some(20261224),
            start_epoch_s: Some(1_800_000_000),
            ..Default::default()
        };
        let payloads = generate_run_data(&params).unwrap();
        assert!(payloads.len() >= 5, "2000m 应分成至少 5 包");
        let pts_json = points_of(&payloads);
        // 起止原地站立点存在
        assert_eq!(pts_json[0]["runMileage"].as_f64(), Some(0.0));
        assert_eq!(pts_json[0]["runStep"].as_i64(), Some(0));
        let report = preflight_report(&pts_json, 2000.0, (6.8, 8.2), (132.0, 150.0), (0.92, 1.02), None, 4.2);
        assert_eq!(report["ok"], true, "{}", serde_json::to_string_pretty(&report).unwrap());
        // 指标中存在有效点数和时长，且所有体检项通过
        let n_points = report["metrics"]["points"].as_i64().unwrap_or(0);
        assert!(n_points >= 40, "点数异常: {n_points}");
        assert!(report["metrics"]["duration_s"].as_f64().unwrap_or(0.0) > 60.0);
        let checks = report["checks"].as_array().cloned().unwrap_or_default();
        assert!(!checks.is_empty());
        assert!(checks.iter().all(|c| c["ok"].as_bool().unwrap_or(false)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn style_parameters_actually_change_output() {
        let dir = std::env::temp_dir().join(format!("fxxk_test_style_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let pts = circle_track(0.00062, 0.00056, 48);
        write_track(&dir, "操场", &serde_json::to_value(&pts).unwrap());
        let base = |style: Value| GenerateParams {
            target_distance: 1200.0,
            record_id: "r".into(),
            user: "u".into(),
            ra_name: "操场".into(),
            school_id: "106".into(),
            json_dir: Some(dir.to_string_lossy().to_string()),
            random_seed: Some(777),
            start_epoch_s: Some(1_800_000_000),
            style: Some(style),
            ..Default::default()
        };
        let mut s0 = default_style();
        s0.insert("walk_chance_pct".into(), json!(0));
        s0.insert("point_noise_pct".into(), json!(0));
        s0.insert("glitch_pct".into(), json!(0));
        let calm = generate_run_data(&base(Value::Object(s0))).unwrap();

        let mut s1 = default_style();
        s1.insert("walk_chance_pct".into(), json!(100));
        let walking = generate_run_data(&base(Value::Object(s1))).unwrap();
        let calm_speeds: Vec<String> = points_of(&calm).iter().map(|p| p["speed"].as_str().unwrap_or("").to_string()).collect();
        let walk_speeds: Vec<String> = points_of(&walking).iter().map(|p| p["speed"].as_str().unwrap_or("").to_string()).collect();
        assert_ne!(calm_speeds, walk_speeds, "walk_chance_pct 应改变速度曲线");

        let mut s2 = default_style();
        s2.insert("glitch_pct".into(), json!(6));
        s2.insert("point_noise_pct".into(), json!(20));
        let glitchy = generate_run_data(&base(Value::Object(s2))).unwrap();
        let g_speeds: Vec<String> = points_of(&glitchy).iter().map(|p| p["speed"].as_str().unwrap_or("").to_string()).collect();
        assert_ne!(calm_speeds, g_speeds, "point_noise_pct/glitch_pct 应改变上报速度质感");
        // 尖峰参数不能顶穿单段速度上限
        let report = preflight_report(&points_of(&glitchy), 1200.0, (6.8, 8.2), (132.0, 150.0), (0.92, 1.02), None, 4.2);
        assert_eq!(report["ok"], true, "{}", serde_json::to_string_pretty(&report).unwrap());

        let mut s3 = default_style();
        s3.insert("narrow_limit_enabled".into(), json!(1));
        s3.insert("narrow_min_gap_m".into(), json!(12.0));
        let narrow = generate_run_data(&base(Value::Object(s3))).unwrap();
        assert!(narrow.len() >= 2, "narrow_limit_enabled 开启后仍应能生成");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_route_and_fence_and_replay() {
        let dir = std::env::temp_dir().join(format!("fxxk_test_open_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // 开放路线：一条向东的折线（~250m），往返跑
        let mut line: Vec<Gps> = Vec::new();
        for i in 0..20 {
            line.push((120.0 + 0.00012 * i as f64, 30.0 + 0.00003 * (i as f64).sin()));
        }
        write_track(&dir, "折返", &serde_json::to_value(&line).unwrap());
        let params = GenerateParams {
            target_distance: 600.0,
            record_id: "r".into(),
            user: "u".into(),
            ra_name: "折返".into(),
            school_id: "106".into(),
            json_dir: Some(dir.to_string_lossy().to_string()),
            random_seed: Some(42),
            start_epoch_s: Some(1_800_000_000),
            ..Default::default()
        };
        let payloads = generate_run_data(&params).unwrap();
        let report = preflight_report(&points_of(&payloads), 600.0, (6.8, 8.2), (132.0, 150.0), (0.92, 1.02), None, 4.2);
        assert_eq!(report["ok"], true, "{}", serde_json::to_string_pretty(&report).unwrap());

        // 围栏：绕圈轨迹外扩约 25m 的多边形，所有生成点都必须落在里面
        let fence: Vec<Gps> = {
            let mut v: Vec<Gps> = Vec::new();
            for i in 0..24 {
                let ang = std::f64::consts::TAU * i as f64 / 24.0;
                v.push((120.0 + 0.00095 * ang.cos(), 30.0 + 0.00088 * ang.sin()));
            }
            v
        };
        let fence_str = fence.iter().map(|p| format!("{},{}", p.0, p.1)).collect::<Vec<_>>().join("|");
        let loop_pts = circle_track(0.00062, 0.00056, 48);
        write_track(&dir, "围栏跑", &serde_json::to_value(&loop_pts).unwrap());
        let fparams = GenerateParams {
            target_distance: 800.0,
            record_id: "r".into(),
            user: "u".into(),
            ra_name: "围栏跑".into(),
            school_id: "106".into(),
            json_dir: Some(dir.to_string_lossy().to_string()),
            random_seed: Some(4242),
            start_epoch_s: Some(1_800_000_000),
            fence: json!(fence_str),
            ..Default::default()
        };
        let fpayloads = generate_run_data(&fparams).unwrap();
        let fpoints = points_of(&fpayloads);
        for p in &fpoints {
            let text = p["point"].as_str().unwrap();
            let mut it = text.split(',');
            let lon = it.next().unwrap().parse::<f64>().unwrap();
            let lat = it.next().unwrap().parse::<f64>().unwrap();
            assert!(point_in_polygon((lon, lat), &fence), "点 ({lon},{lat}) 跑出围栏");
        }
        let freport = preflight_report(&fpoints, 800.0, (6.8, 8.2), (132.0, 150.0), (0.92, 1.02), Some(&fence), 4.2);
        assert_eq!(freport["ok"], true, "{}", serde_json::to_string_pretty(&freport).unwrap());

        // 真机回放：只给内存点集，不走轨迹文件（也不要求围栏）
        let replay: Vec<Value> = (0..60)
            .map(|i| {
                let ang = std::f64::consts::TAU * (i % 48) as f64 / 48.0;
                json!({
                    "lon": 120.0 + 0.00062 * ang.cos(),
                    "lat": 30.0 + 0.00056 * ang.sin(),
                    "mileage": i as f64 * 4.0,
                    "time": (i as f64 + 1.0) * 2.0,
                    "step": (i as f64 * 2.3).round(),
                    "speed": 2.0,
                })
            })
            .collect();
        let rparams = GenerateParams {
            target_distance: 900.0,
            record_id: "r".into(),
            user: "u".into(),
            ra_name: "回放".into(),
            school_id: "106".into(),
            json_dir: Some(dir.join("不存在").to_string_lossy().to_string()),
            random_seed: Some(99),
            start_epoch_s: Some(1_800_000_000),
            replay_points: Some(replay),
            ..Default::default()
        };
        let rpayloads = generate_run_data(&rparams).unwrap();
        let rreport = preflight_report(&points_of(&rpayloads), 900.0, (6.8, 8.2), (132.0, 150.0), (0.92, 1.02), None, 4.2);
        assert_eq!(rreport["ok"], true, "{}", serde_json::to_string_pretty(&rreport).unwrap());

        // 录制格式的轨迹文件（pointsList）：走 recorded_run_to_route，借形状重新生成
        let recorded = json!({
            "data": {
                "pointsList": (0..72).map(|i| {
                    let ang = std::f64::consts::TAU * (i % 48) as f64 / 48.0;
                    json!({
                        "point": format!("{},{}", 120.0 + 0.00062 * ang.cos(), 30.0 + 0.00056 * ang.sin()),
                        "runMileage": i as f64 * 4.0,
                        "runTime": (i as f64 + 1.0) * 2.0,
                        "runStep": (i as f64 * 2.3).round(),
                        "speed": 2.0,
                    })
                }).collect::<Vec<_>>()
            }
        });
        write_track(&dir, "录制", &recorded);
        let cparams = GenerateParams {
            target_distance: 1000.0,
            record_id: "r".into(),
            user: "u".into(),
            ra_name: "录制".into(),
            school_id: "106".into(),
            json_dir: Some(dir.to_string_lossy().to_string()),
            track_files: Some(vec!["录制".into()]),
            random_seed: Some(5),
            start_epoch_s: Some(1_800_000_000),
            ..Default::default()
        };
        let cpayloads = generate_run_data(&cparams).unwrap();
        let creport = preflight_report(&points_of(&cpayloads), 1000.0, (6.8, 8.2), (132.0, 150.0), (0.92, 1.02), None, 4.2);
        assert_eq!(creport["ok"], true, "{}", serde_json::to_string_pretty(&creport).unwrap());

        // school_id 不允许越出 tracks 目录
        let bad = GenerateParams {
            record_id: "r".into(),
            user: "u".into(),
            ra_name: "x".into(),
            school_id: "..".into(),
            ..Default::default()
        };
        let err = generate_run_data(&bad).unwrap_err();
        assert!(err.contains("越出"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recorded_style_measure_and_route_defects() {
        // 两条重叠圈（真实记录典型形状）
        let mut recs: Vec<crate::trackgen::RecPoint> = Vec::new();
        for i in 0..90 {
            let ang = std::f64::consts::TAU * i as f64 / 45.0;
            let r_lon = 0.00062 + if i / 45 == 1 { 0.000015 } else { 0.0 };
            recs.push(crate::trackgen::RecPoint {
                lon: 120.0 + r_lon * ang.cos(),
                lat: 30.0 + 0.00056 * ang.sin(),
                mileage: i as f64 * 4.3,
                time: (i as f64 * 2.0 + 1.0),
                step: i as f64 * 2.4,
            });
        }
        let report = measure_recorded_style(&recs);
        assert_eq!(report["ok"], true, "{}", report);
        assert_eq!(report["points"].as_i64(), Some(90));
        assert!(report["total_m"].as_f64().unwrap() > 300.0);
        assert!(report["cadence_spm"].as_f64().unwrap() > 60.0);
        assert!(report["laps"].as_i64().unwrap() >= 1);
        assert!(report["texture"]["spm_median"].as_f64().unwrap() > 0.0);
        assert!(report["gap_p95_m"].as_f64().unwrap() > 0.0);
        assert!(suggest_style_from_record(&json!({"points": 3}), None)["ok"] == false);
        let suggested = suggest_style_from_record(&report, Some(&json!({"path_shift_m": 1.0, "narrow_limit_enabled": 1})));
        assert_eq!(suggested["ok"], true, "{}", suggested);
        assert!(suggested["suggested"]["path_shift_m"].as_f64().unwrap() > 0.0);
        assert!(suggested["suggested"]["gps_noise_m"].as_f64().unwrap() > 0.0);
        assert!(suggested["suggested"]["point_noise_pct"].as_f64().is_some());
        assert!(suggested["basis"]["texture"].is_object());

        // 窄口体检：100m x 3m 细长闭合环，两侧只隔约 3m
        let mut narrow: Vec<Gps> = Vec::new();
        let north = 0.000027; // ~3m
        let east = 0.00104; // ~100m
        for i in 0..21 {
            narrow.push((120.0 + east * i as f64 / 20.0, 30.0));
        }
        for i in 1..=4 {
            narrow.push((120.0 + east, 30.0 + north * i as f64 / 4.0));
        }
        for i in 1..21 {
            narrow.push((120.0 + east * (20 - i) as f64 / 20.0, 30.0 + north));
        }
        for i in 1..=4 {
            narrow.push((120.0, 30.0 + north * (4 - i) as f64 / 4.0));
        }
        let closed = ensure_closed_loop(&narrow).unwrap();
        let defects = analyze_route_defects(&closed, 0.0);
        assert!(!defects.is_empty(), "细长环应报窄口");
        let d = &defects[0];
        for key in ["seg_a", "seg_b", "gap_m", "lon", "lat", "score"] {
            assert!(d.get(key).is_some(), "缺字段 {key}: {d}");
        }
        assert!(d["gap_m"].as_f64().unwrap() > 0.0 && d["gap_m"].as_f64().unwrap() < 4.7);
        assert!(d["lon"].as_f64().unwrap() > 119.0 && d["lat"].as_f64().unwrap() > 29.0);
        // 正常圆形跑道不应误报
        let circle = ensure_closed_loop(&circle_track(0.00062, 0.00056, 48)).unwrap();
        assert!(analyze_route_defects(&circle, 0.0).is_empty());
    }

}
