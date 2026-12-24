//! 今日已跑、真机回放、运动记录与本地轨迹文件操作。

use crate::error::{AppError, AppResult};
use crate::exporter;
use crate::paths;
use crate::school;
use crate::services;
use crate::track;
use crate::upstream;
use crate::{log_info, log_warn};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn now_epoch() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

// ── 今日是否已跑 ────────────────────────────────────────────────────

fn daily_run_path() -> PathBuf {
    paths::data_dir().join("daily_runs.json")
}

fn read_daily_runs() -> Map<String, Value> {
    fs::read_to_string(daily_run_path())
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

pub fn daily_run_key(school_code: &str, user: &str) -> String {
    format!("{}:{}", school_code.trim(), user.trim())
}

/// 本机记录的当天完成标记：只读本机 data/daily_runs.json，不访问服务器。
pub fn daily_run_status(school_code: &str, user: &str) -> Value {
    let today = paths::today_string();
    let key = daily_run_key(school_code, user);
    let data = read_daily_runs();
    let done = data
        .get(&key)
        .and_then(|row| row.get("date"))
        .and_then(|d| d.as_str())
        .map(|d| d == today)
        .unwrap_or(false);
    json!({
        "school_code": school_code,
        "user": user,
        "date": today,
        "done": done,
        "source": "local",
    })
}

/// 只有任务真正 done 才由后台写入；关客户端后完成也能记住。
fn daily_run_done(school_code: &str, user: &str) {
    let key = daily_run_key(school_code, user);
    if key == ":" {
        return;
    }
    let today = paths::today_string();
    let mut data = read_daily_runs();
    if let Some(row) = data.get(&key) {
        if row.get("date").and_then(|d| d.as_str()) == Some(today.as_str()) {
            return;
        }
    }
    data.insert(key, json!({"date": today, "done": true}));
    if let Err(e) = paths::write_json_atomic(&daily_run_path(), &Value::Object(data), true) {
        log_warn!("[daily_run] 保存完成标记失败 user={} err={}", user, e);
    }
}

/// 后台任务 done 时由 runner 调用：写本机“今日已跑”标记并清远端缓存。
pub fn mark_daily_run_done(school_code: &str, user: &str) {
    daily_run_done(school_code, user);
}

/// 今日是否已跑：只看本机标记（data/daily_runs.json），不访问服务器。
pub fn api_daily_run(req: &Value) -> Value {
    let school_code = req
        .get("school_code")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let user = req
        .get("user")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    daily_run_status(&school_code, &user)
}

// ── 真机回放缓存（进程内存，key = 学校:学号） ─────────────────────────

fn replay_cache() -> &'static Mutex<HashMap<String, Value>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Value>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn replay_key(school_code: &str, user: &str) -> String {
    format!("{}:{}", school_code.trim(), user.trim())
}

pub fn replay_points_for(school_code: &str, user: &str) -> Option<Vec<Value>> {
    let cache = replay_cache().lock().ok()?;
    let item = cache.get(&replay_key(school_code, user))?;
    item.get("points").and_then(|v| v.as_array()).cloned()
}

pub fn replay_clear(school_code: &str, user: &str) {
    if let Ok(mut cache) = replay_cache().lock() {
        cache.remove(&replay_key(school_code, user));
    }
}

pub fn api_replay_state(school_code: &str, user: &str) -> Value {
    if !crate::license::is_activated() {
        return json!({"active": false, "label": ""});
    }
    let cache = replay_cache().lock().unwrap_or_else(|e| e.into_inner());
    let Some(item) = cache.get(&replay_key(school_code, user)) else {
        return json!({"active": false, "label": ""});
    };
    json!({
        "active": true,
        "label": item.get("label").and_then(|v| v.as_str()).unwrap_or(""),
        "km": item.get("km").cloned().unwrap_or(json!(0)),
        "points": item.get("points").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0),
    })
}

// ── 记录列表 / 导入 ────────────────────────────────────────────────

fn parse_f64_value(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

pub fn api_record_list_from_payload(payload: &Value) -> AppResult<Value> {
    let obj = payload
        .as_object()
        .ok_or_else(|| AppError::new("参数错误: 需要对象"))?;
    let get = |k: &str| {
        obj.get(k)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    let school_code = get("school_code");
    let token = get("token");
    let uuid = get("uuid");
    let device_name = get("device_name");
    let user = get("user");
    let school_url = school::resolve_school_url(&school_code)?;
    let (mut token, mut uuid_used, mut device_used) =
        services::prefer_stored_tokens(&school_code, &user, &token, &uuid, &device_name);
    let mut table_name = get("table_name").trim().to_string();
    if table_name.is_empty() {
        let mut xn_list =
            upstream::list_xn_year_xq_by_student_id(&school_url, &token, &uuid_used, &device_used);
        if xn_list.is_empty() {
            let (t2, u2, d2, refreshed) = services::refresh_tokens_if_invalid(
                &school_code,
                &user,
                &token,
                &uuid_used,
                &device_used,
                "record_list",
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
    let raw = upstream::crs_reocord_info_list(
        &school_url,
        &token,
        &uuid_used,
        &device_used,
        &table_name,
    );
    let rows = exporter::extract_rows(&if raw.is_null() { json!({}) } else { raw });
    Ok(json!({"table_name": table_name, "records": rows}))
}

/// 从记录详情里挖出点列表（不同学校字段名不一样，递归找）。
pub fn extract_points_from_record(content: &Value) -> Vec<Value> {
    fn walk(node: &Value, depth: usize, found: &mut Vec<Value>) {
        if depth > 6 || !found.is_empty() {
            return;
        }
        match node {
            Value::Object(map) => {
                for key in [
                    "pointsList",
                    "pointList",
                    "runRecordDetails",
                    "recordDetails",
                    "points",
                ] {
                    let Some(items) = map.get(key).and_then(|v| v.as_array()) else {
                        continue;
                    };
                    if items.is_empty() {
                        continue;
                    }
                    let mut parsed: Vec<Value> = Vec::new();
                    for item in items {
                        if let Some(obj) = item.as_object() {
                            if let Some(pt) = obj.get("point") {
                                let text = match pt {
                                    Value::String(s) => s.clone(),
                                    other => other.to_string(),
                                };
                                let mut parts = text.split(',');
                                let lon = parts
                                    .next()
                                    .and_then(|s| s.trim().parse::<f64>().ok());
                                let lat = parts
                                    .next()
                                    .and_then(|s| s.trim().parse::<f64>().ok());
                                if let (Some(lon), Some(lat)) = (lon, lat) {
                                    parsed.push(json!({
                                        "point": format!("{},{}", lon, lat),
                                        "speed": obj.get("speed").cloned().unwrap_or(json!("")),
                                        "runStatus": "1",
                                        "runTime": obj.get("runTime").cloned().unwrap_or(json!("")),
                                        "runStep": obj.get("runStep").cloned().unwrap_or(json!("")),
                                        "runMileage": obj.get("runMileage").cloned().unwrap_or(json!("")),
                                        "isFence": obj.get("isFence").cloned().unwrap_or(json!("Y")),
                                    }));
                                }
                            }
                        } else if let Some(arr) = item.as_array() {
                            if arr.len() == 2 {
                                let lon = parse_f64_value(arr.first());
                                let lat = parse_f64_value(arr.get(1));
                                parsed.push(json!({"point": format!("{},{}", lon, lat)}));
                            }
                        }
                    }
                    if parsed.len() >= 8 {
                        found.extend(parsed);
                        return;
                    }
                }
                for value in map.values() {
                    walk(value, depth + 1, found);
                    if !found.is_empty() {
                        return;
                    }
                }
            }
            Value::Array(arr) => {
                for value in arr.iter().take(20) {
                    walk(value, depth + 1, found);
                    if !found.is_empty() {
                        return;
                    }
                }
            }
            _ => {}
        }
    }
    let mut found = Vec::new();
    walk(content, 0, &mut found);
    found
}

fn safe_track_name(text: &str, fallback: &str) -> String {
    let mut cleaned = String::new();
    for ch in text.chars() {
        if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
            cleaned.push(' ');
        } else {
            cleaned.push(ch);
        }
    }
    let mut name = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    name = name.trim_matches(|c| c == ' ' || c == '.').to_string();
    if name.chars().count() > 48 {
        let cut: String = name.chars().take(48).collect();
        name = cut.trim_matches(|c| c == ' ' || c == '.').to_string();
    }
    if name.is_empty() {
        fallback.to_string()
    } else {
        name
    }
}

fn walk_items<'a>(node: &'a Value, depth: usize, out: &mut Vec<&'a Map<String, Value>>) {
    if depth > 6 {
        return;
    }
    match node {
        Value::Object(map) => {
            out.push(map);
            for value in map.values() {
                walk_items(value, depth + 1, out);
            }
        }
        Value::Array(arr) => {
            for value in arr.iter().take(50) {
                walk_items(value, depth + 1, out);
            }
        }
        _ => {}
    }
}

fn purge_legacy_replay_tracks(school_code: &str) -> usize {
    let folder = paths::data_dir().join("tracks").join(school_code.trim());
    if !folder.is_dir() {
        return 0;
    }
    let mut removed = 0usize;
    if let Ok(rd) = fs::read_dir(&folder) {
        for entry in rd.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("真机回放") && path.is_file() {
                if fs::remove_file(&path).is_ok() {
                    removed += 1;
                }
            }
        }
    }
    if removed > 0 {
        log_info!(
            "[/record/import] 清掉 {} 个旧版遗留的回放轨迹文件（{}）",
            removed,
            folder.display()
        );
    }
    removed
}

pub fn api_record_import_from_payload(payload: &Value) -> AppResult<Value> {
    if !crate::license::is_activated() {
        return Err(AppError::new("该功能需激活后使用"));
    }
    let obj = payload
        .as_object()
        .ok_or_else(|| AppError::new("参数错误: 需要对象"))?;
    let get = |k: &str| {
        obj.get(k)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    let school_code = get("school_code");
    let code = school_code.trim();
    if !paths::is_safe_school_code(code) {
        return Err(AppError::new(
            "school_code 非法：不能包含路径分隔符、盘符或冒号",
        ));
    }
    let token = get("token");
    let uuid = get("uuid");
    let device_name = get("device_name");
    let user = get("user");
    let record_id = get("record_id");
    let ra_name = get("ra_name");
    let save_track = obj.get("save_track").and_then(|v| v.as_bool()).unwrap_or(false);
    let mut table_name = get("table_name").trim().to_string();
    let school_url = school::resolve_school_url(&school_code)?;
    let (mut token, mut uuid_used, mut device_used) =
        services::prefer_stored_tokens(&school_code, &user, &token, &uuid, &device_name);
    if table_name.is_empty() {
        let mut xn_list =
            upstream::list_xn_year_xq_by_student_id(&school_url, &token, &uuid_used, &device_used);
        if xn_list.is_empty() {
            let (t2, u2, d2, refreshed) = services::refresh_tokens_if_invalid(
                &school_code,
                &user,
                &token,
                &uuid_used,
                &device_used,
                "record_import",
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
    let detail = services::api_run_record_detail(
        &school_code,
        &token,
        &uuid_used,
        &device_name_used(&device_used),
        &user,
        &record_id,
        Some(&table_name),
    )?;
    let points = extract_points_from_record(&detail);
    if points.len() < 8 {
        return Err(AppError::new(
            "这条记录里没有可用的定位点（可能被平台精简掉了）",
        ));
    }
    let mut rec_points: Vec<Value> = Vec::new();
    let mut recs: Vec<crate::trackgen::RecPoint> = Vec::new();
    for (i, p) in points.iter().enumerate() {
        let text = p.get("point").and_then(|v| v.as_str()).unwrap_or("");
        let mut parts = text.split(',');
        let lon = parts.next().and_then(|s| s.trim().parse::<f64>().ok()).unwrap_or(0.0);
        let lat = parts.next().and_then(|s| s.trim().parse::<f64>().ok()).unwrap_or(0.0);
        let mut mileage = parse_f64_value(p.get("runMileage"));
        if mileage == 0.0 {
            mileage = i as f64 * 4.0;
        }
        let mut time = parse_f64_value(p.get("runTime"));
        if time == 0.0 {
            time = (i + 1) as f64;
        }
        let step = parse_f64_value(p.get("runStep"));
        let speed = parse_f64_value(p.get("speed"));
        rec_points.push(json!({
            "lon": lon, "lat": lat, "mileage": mileage, "time": time,
            "step": step, "speed": speed,
        }));
        recs.push(crate::trackgen::RecPoint {
            lon,
            lat,
            mileage,
            time,
            step,
        });
    }
    let report = track::measure_recorded_style(&recs);
    let options = crate::run_options::load_run_options(&school_code);
    let suggestion = track::suggest_style_from_record(&report, options.get("style"));
    let mut label_txt = safe_track_name(&ra_name, "");
    let mut rec_day = String::new();
    let mut maps: Vec<&Map<String, Value>> = Vec::new();
    walk_items(&detail, 0, &mut maps);
    for item in maps {
        let day = exporter::record_date(item, "", "", "");
        if !day.is_empty() {
            rec_day = day;
            break;
        }
    }
    if rec_day.is_empty() {
        rec_day = paths::today_string();
    }
    let km_txt = report
        .get("total_m")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0)
        / 1000.0;
    if label_txt.is_empty() {
        label_txt = format!("真机回放 {} {:.1}km", rec_day, km_txt);
    }
    {
        let mut cache = replay_cache().lock().unwrap_or_else(|e| e.into_inner());
        cache.insert(
            replay_key(&school_code, &user),
            json!({
                "points": rec_points,
                "label": label_txt,
                "day": rec_day,
                "km": round2(km_txt),
                "at": now_epoch(),
            }),
        );
    }
    purge_legacy_replay_tracks(&school_code);
    log_info!(
        "[/record/import] 已缓存临时回放 {}（{} 点，{:.2} km），不写入轨迹目录",
        label_txt,
        rec_points.len(),
        km_txt
    );
    let mut saved = String::new();
    let mut saved_name = String::new();
    if save_track {
        let folder = paths::data_dir().join("tracks").join(code);
        if let Err(e) = fs::create_dir_all(&folder) {
            return Err(AppError::new(format!("写轨迹文件失败：{}", e)));
        }
        let target = folder.join(format!("{}.json", safe_track_name(&label_txt, "真机回放")));
        let payload = json!({
            "msg": "ok",
            "code": 200,
            "data": {
                "recordMileage": round2(km_txt),
                "duration": report.get("duration_s").cloned().unwrap_or(json!(0)),
                "pointsList": points,
            },
        });
        paths::write_json_atomic(&target, &payload, false).map_err(|e| {
            AppError::new(format!(
                "写轨迹文件失败：{}（{}）",
                target.file_name().and_then(|s| s.to_str()).unwrap_or(""),
                e
            ))
        })?;
        saved = target.to_string_lossy().to_string();
        saved_name = target
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
    }
    Ok(json!({
        "report": report,
        "suggestion": suggestion,
        "saved": saved,
        "saved_name": saved_name,
        "replay_label": label_txt,
        "replay_points": rec_points.len(),
        "replay_km": round2(km_txt),
        "ephemeral": true,
    }))
}

fn device_name_used(s: &str) -> String {
    s.to_string()
}

// ── 轨迹文件：上传 / 勾选 / 查询 / 可用性 ─────────────────────────────

fn belongs_to_area(path: &str, area_key: &str) -> bool {
    let raw_stem = Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .trim();
    let stem = paths::shared_area_name(raw_stem).trim().to_lowercase();
    let area = paths::shared_area_name(area_key).trim().to_lowercase();
    if stem.is_empty() || area.is_empty() {
        return false;
    }
    stem == area || stem.starts_with(&format!("{}__", area))
}

pub fn track_upload(
    school_code: &str,
    ra_name: &str,
    track_value: &Value,
    track_label: &str,
    overwrite: bool,
    overwrite_file: &str,
) -> AppResult<Value> {
    for (name, val) in [("school_code", school_code), ("ra_name", ra_name)] {
        if val.trim().is_empty() || val.trim() == "." || val.trim() == ".." || val.contains('/') || val.contains('\\') {
            return Err(AppError::new(format!(
                "{} 非法,不能含路径分隔符",
                name
            )));
        }
    }
    let track = track_value
        .as_array()
        .ok_or_else(|| AppError::new("轨迹点数量不足(至少 2 个)"))?;
    if track.len() < 2 {
        return Err(AppError::new("轨迹点数量不足(至少 2 个)"));
    }
    let mut cleaned: Vec<[f64; 2]> = Vec::new();
    for (idx, pt) in track.iter().enumerate() {
        let arr = pt.as_array();
        let valid_len = arr.map(|a| a.len() == 2).unwrap_or(false);
        if !valid_len {
            return Err(AppError::new(format!(
                "第 {} 个点格式错误,应为 [经度, 纬度]",
                idx
            )));
        }
        let arr = arr.unwrap();
        let lon = arr[0]
            .as_f64()
            .or_else(|| arr[0].as_str().and_then(|s| s.trim().parse::<f64>().ok()));
        let lat = arr[1]
            .as_f64()
            .or_else(|| arr[1].as_str().and_then(|s| s.trim().parse::<f64>().ok()));
        let (Some(lon), Some(lat)) = (lon, lat) else {
            return Err(AppError::new(format!("第 {} 个点坐标无法解析", idx)));
        };
        if !(-180.0..=180.0).contains(&lon) || !(-90.0..=90.0).contains(&lat) {
            return Err(AppError::new(format!("第 {} 个点坐标越界", idx)));
        }
        cleaned.push([lon, lat]);
    }

    let ra_name = ra_name.trim();
    let school_code = school_code.trim();
    if ra_name.is_empty() || school_code.is_empty() {
        return Err(AppError::new("school_code / ra_name 不能为空"));
    }
    let file_area_name = paths::shared_area_name(ra_name);
    let tracks_dir = paths::data_dir().join("tracks").join(school_code);
    fs::create_dir_all(&tracks_dir).map_err(|e| AppError::new(format!("创建轨迹目录失败：{}", e)))?;
    let all_files: Vec<String> =
        track::list_all_json_files(&tracks_dir.to_string_lossy()).unwrap_or_default();
    let area_key = file_area_name.to_lowercase();
    let area_files: Vec<String> = all_files
        .iter()
        .filter(|p| belongs_to_area(p, &area_key))
        .cloned()
        .collect();

    // 未激活功能开关：每个跑区最多只能画/保存一条轨迹；选中已有轨迹覆盖不受限，激活后自动放开。
    let track_limit = crate::license::UNACTIVATED_TRACK_LIMIT_PER_AREA;
    if !overwrite
        && !crate::license::is_activated()
        && track_limit > 0
        && area_files.len() >= track_limit
    {
        return Err(AppError::new("每个跑区最多保存一条轨迹，请选中已有轨迹覆盖保存"));
    }

    let target: String;
    if overwrite && !overwrite_file.trim().is_empty() {
        let safe_name = overwrite_file.trim();
        if safe_name.is_empty()
            || safe_name == "."
            || safe_name == ".."
            || safe_name.contains('/')
            || safe_name.contains('\\')
        {
            return Err(AppError::new("要覆盖的轨迹文件名不合法"));
        }
        let found = all_files.iter().find(|p| {
            Path::new(p).file_stem().and_then(|s| s.to_str()) == Some(safe_name)
        });
        match found {
            Some(p) => target = p.clone(),
            None => return Err(AppError::new("要覆盖的当前轨迹不存在，请重新选择轨迹")),
        }
    } else if overwrite && !area_files.is_empty() {
        target = area_files[0].clone();
    } else {
        let base = tracks_dir.join(format!("{}.json", file_area_name));
        if !base.exists() {
            target = base.to_string_lossy().to_string();
        } else {
            let raw_label = paths::shared_area_name(track_label.trim());
            let mut label = raw_label.trim().to_string();
            if !label.is_empty()
                && label.to_lowercase() != ra_name.to_lowercase()
                && label.to_lowercase() != file_area_name.to_lowercase()
            {
                if label.contains('/') || label.contains('\\') {
                    return Err(AppError::new("轨迹名称不能含路径分隔符"));
                }
                let filtered: String = label
                    .chars()
                    .filter(|c| (*c as u32) >= 32 && !matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
                    .collect();
                label = filtered
                    .trim()
                    .chars()
                    .take(40)
                    .collect::<String>()
                    .trim_matches(|c| c == '.' || c == ' ')
                    .to_string();
            } else {
                label.clear();
            }
            if !label.is_empty() {
                let stem = format!("{}__{}", file_area_name, label);
                let mut candidate = tracks_dir.join(format!("{}.json", stem));
                let mut n = 2;
                while candidate.exists() {
                    candidate = tracks_dir.join(format!("{}__{}-{}.json", file_area_name, label, n));
                    n += 1;
                }
                target = candidate.to_string_lossy().to_string();
            } else {
                let mut n = 2;
                while tracks_dir
                    .join(format!("{}__{}.json", file_area_name, n))
                    .exists()
                {
                    n += 1;
                }
                target = tracks_dir
                    .join(format!("{}__{}.json", file_area_name, n))
                    .to_string_lossy()
                    .to_string();
            }
        }
    }

    let target_path = PathBuf::from(&target);
    paths::write_json_atomic(&target_path, &json!(cleaned), false)
        .map_err(|e| AppError::new(format!("写轨迹文件失败：{}", e)))?;

    // 保存/覆盖后自动把该轨迹加入本跑区勾选，避免主页仍提示“未绘制轨迹”或需要再手动勾选。
    let saved_stem = target_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    if !saved_stem.is_empty() {
        let mut selected = track::selected(school_code, ra_name);
        if !selected.iter().any(|n| n.eq_ignore_ascii_case(&saved_stem)) {
            selected.push(saved_stem.clone());
        }
        if let Err(e) = track::set_selected(school_code, ra_name, &selected, Some(&tracks_dir)) {
            log_warn!("[/track/upload] 自动勾选轨迹 {} 失败：{}", saved_stem, e);
        }
    }

    let pool_files: Vec<String> = match track::list_all_json_files(&tracks_dir.to_string_lossy()) {
        Ok(files) => files
            .iter()
            .map(|p| {
                Path::new(p)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string()
            })
            .collect(),
        Err(_) => vec![target_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string()],
    };
    log_info!(
        "[/track/upload] school={} ra={} label={} points={} -> {}（目录共 {} 条）",
        school_code,
        ra_name,
        if track_label.is_empty() { "-" } else { track_label },
        cleaned.len(),
        target,
        pool_files.len()
    );
    Ok(json!({
        "school_code": school_code,
        "ra_name": ra_name,
        "path": target,
        "file": target_path.file_stem().and_then(|s| s.to_str()).unwrap_or(""),
        "files": pool_files,
        "count": pool_files.len(),
        "points": cleaned.len(),
    }))
}

pub fn api_track_select(school_code: &str, ra_name: &str, files: &Value) -> AppResult<Value> {
    let school_code = paths::check_path_part("school_code", school_code).map_err(AppError::new)?;
    let ra_name = paths::check_path_part("ra_name", ra_name).map_err(AppError::new)?;
    let list: Vec<String> = match files {
        Value::Null => Vec::new(),
        Value::Array(arr) => arr
            .iter()
            .map(|v| match v {
                Value::String(s) => s.clone(),
                Value::Null => String::new(),
                other => other.to_string(),
            })
            .collect(),
        _ => return Err(AppError::new("files 必须是数组")),
    };
    let tracks_dir = paths::data_dir().join("tracks").join(&school_code);
    let chosen = track::set_selected(&school_code, &ra_name, &list, Some(&tracks_dir))
        .map_err(AppError::new)?;
    Ok(json!({
        "school_code": school_code,
        "ra_name": ra_name,
        "selected": chosen,
        "pool": track::track_pool(&tracks_dir),
    }))
}

pub fn api_track_query(school_code: &str, ra_name: &str, file: &str) -> AppResult<Value> {
    let school_code = paths::check_path_part("school_code", school_code).map_err(AppError::new)?;
    if !ra_name.is_empty() {
        paths::check_path_part("ra_name", ra_name).map_err(AppError::new)?;
    }
    let mut file = file.trim().to_string();
    if !file.is_empty() {
        file = paths::check_path_part("file", &file).map_err(AppError::new)?;
        if file.to_lowercase().ends_with(".json") {
            file.truncate(file.len() - 5);
        }
    }
    let tracks_dir = paths::data_dir().join("tracks").join(&school_code);
    let paths_list: Vec<String> = if tracks_dir.is_dir() {
        track::list_all_json_files(&tracks_dir.to_string_lossy()).unwrap_or_default()
    } else {
        Vec::new()
    };
    if paths_list.is_empty() {
        return Ok(json!({
            "found": false,
            "files": [],
            "count": 0,
            "selected": [],
            "message": "轨迹目录暂无 .json 文件，请去绘制页画一条并保存",
        }));
    }
    let mut selected = track::selected(&school_code, ra_name);
    let existing: Vec<String> = paths_list
        .iter()
        .filter_map(|p| Path::new(p).file_stem().and_then(|s| s.to_str()).map(|s| s.to_lowercase()))
        .collect();
    let kept: Vec<String> = selected
        .iter()
        .filter(|n| existing.contains(&n.to_lowercase()))
        .cloned()
        .collect();
    if kept.len() != selected.len() {
        let dropped: Vec<&String> = selected
            .iter()
            .filter(|n| !existing.contains(&n.to_lowercase()))
            .collect();
        let _ = track::set_selected(&school_code, ra_name, &kept, Some(&tracks_dir));
        log_info!(
            "[/track/query] {}/{} 勾选里有 {} 条已不存在，已剔除：{}",
            school_code,
            ra_name,
            dropped.len(),
            dropped
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join("、")
        );
        selected = kept;
    }
    let chosen_path: Option<String> = if !file.is_empty() {
        let matches: Vec<&String> = paths_list
            .iter()
            .filter(|p| {
                Path::new(p)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(|s| s.eq_ignore_ascii_case(&file))
                    .unwrap_or(false)
            })
            .collect();
        match matches.first() {
            Some(p) => Some((*p).clone()),
            None => return Err(AppError::new(format!("轨迹文件 {}.json 不存在", file))),
        }
    } else {
        let mut chosen: Option<String> = paths_list
            .iter()
            .find(|p| {
                Path::new(p)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(|s| selected.iter().any(|n| n == s))
                    .unwrap_or(false)
            })
            .cloned();
        if chosen.is_none() {
            let area_key = paths::shared_area_name(ra_name).trim().to_lowercase();
            if !area_key.is_empty() {
                chosen = paths_list
                    .iter()
                    .find(|candidate| belongs_to_area(candidate, &area_key))
                    .cloned();
            }
        }
        chosen
    };
    let points: Value = chosen_path
        .as_ref()
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or_else(|| json!([]));
    let files: Vec<String> = paths_list
        .iter()
        .map(|p| {
            Path::new(p)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string()
        })
        .collect();
    // 当前跑区名下的轨迹文件（与上传限制使用同一套归属规则，供绘制页判断是否还能新建）。
    let area_key = paths::shared_area_name(ra_name).trim().to_lowercase();
    let area_files: Vec<String> = if area_key.is_empty() {
        Vec::new()
    } else {
        paths_list
            .iter()
            .filter(|p| belongs_to_area(p, &area_key))
            .map(|p| {
                Path::new(p)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string()
            })
            .collect()
    };
    // 未激活且该跑区已达数量上限时，绘制页不再提供“新建轨迹”；激活后自动放开。
    let track_limit = crate::license::UNACTIVATED_TRACK_LIMIT_PER_AREA;
    let can_create_track = crate::license::is_activated()
        || track_limit == 0
        || area_files.len() < track_limit;
    Ok(json!({
        "found": true,
        "path": chosen_path.clone().unwrap_or_default(),
        "file": chosen_path.as_ref().map(|p| Path::new(p).file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string()).unwrap_or_default(),
        "files": files,
        "area_files": area_files,
        "can_create_track": can_create_track,
        "count": files.len(),
        "selected": selected,
        "points": points,
        "message": format!("轨迹目录共 {} 条轨迹，按文件名区分", files.len()),
    }))
}

pub fn api_track_status(school_code: &str, ra_names: &[String]) -> AppResult<Value> {
    let school_code = paths::check_path_part("school_code", school_code).map_err(AppError::new)?;
    let tracks_dir = paths::data_dir().join("tracks").join(&school_code);
    let mut missing: Vec<String> = Vec::new();
    let mut no_file: Vec<String> = Vec::new();
    let mut unselected: Vec<String> = Vec::new();
    let mut details: Vec<Value> = Vec::new();
    let mut checked = 0usize;
    for raw in ra_names.iter().take(100) {
        let name = paths::check_path_part("ra_name", raw).map_err(AppError::new)?;
        checked += 1;
        let pool: Vec<String> = if tracks_dir.is_dir() {
            track::list_all_json_files(&tracks_dir.to_string_lossy())
                .map(|files| {
                    files
                        .iter()
                        .map(|p| {
                            Path::new(p)
                                .file_stem()
                                .and_then(|s| s.to_str())
                                .unwrap_or("")
                                .to_string()
                        })
                        .collect()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let chosen = track::selected_track_paths(&school_code, &name, &tracks_dir);
        if chosen.is_empty() {
            missing.push(name.clone());
            let reason = if pool.is_empty() {
                no_file.push(name.clone());
                "没有任何轨迹文件"
            } else {
                unselected.push(name.clone());
                "未勾选轨迹"
            };
            let selected_count = track::selected(&school_code, &name).len();
            details.push(json!({
                "ra_name": name,
                "files": pool.len(),
                "selected": selected_count,
                "reason": reason,
            }));
        }
    }
    Ok(json!({
        "checked": checked,
        "missing": missing,
        "no_file": no_file,
        "unselected": unselected,
        "details": details,
    }))
}
