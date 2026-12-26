//! 跑步参数（配速/步频/步幅 + 拟真风格）、跑前自检与本地轨迹体检。

use crate::error::{AppError, AppResult};
use crate::paths;
use crate::track;
use crate::{log_info, log_warn};
use serde_json::{json, Map, Value};
use std::fs;
use std::path::{Path, PathBuf};

const RUN_OPTIONS_BOUNDS: [(&str, (f64, f64)); 3] = [
    ("pace_range_min_per_km", (3.0, 12.0)),
    ("cadence_range_spm", (100.0, 220.0)),
    ("stride_range_m", (0.5, 2.0)),
];

fn factory_style_map() -> Map<String, Value> {
    track::default_style()
}

fn default_pace() -> [f64; 2] {
    [6.8, 8.2]
}
fn default_cadence() -> [f64; 2] {
    [132.0, 150.0]
}
fn default_stride() -> [f64; 2] {
    [0.92, 1.02]
}

pub fn default_run_options() -> Value {
    json!({
        "pace_range_min_per_km": default_pace(),
        "cadence_range_spm": default_cadence(),
        "stride_range_m": default_stride(),
        "style": Value::Object(factory_style_map()),
    })
}

fn bounds_of(name: &str) -> (f64, f64) {
    RUN_OPTIONS_BOUNDS
        .iter()
        .find(|(k, _)| *k == name)
        .map(|(_, b)| *b)
        .unwrap_or((0.0, f64::MAX))
}

fn round_to(v: f64, digits: i32) -> f64 {
    let p = 10_f64.powi(digits);
    (v * p).round() / p
}

fn num_value(v: &Value, default: f64) -> f64 {
    let parsed = match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    match parsed {
        Some(x) if x.is_finite() => x,
        _ => default,
    }
}

/// 严格数值解析（模拟 Python float()，失败返回 None）。
fn strict_num(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

fn clamp_pair(name: &str, value: Option<&Value>, fallback: [f64; 2]) -> AppResult<Vec<f64>> {
    let Some(v) = value else {
        return Ok(fallback.to_vec());
    };
    let Some(arr) = v.as_array() else {
        return Err(AppError::new(format!("{} 需要两个数（下限、上限）", name)));
    };
    if arr.len() != 2 {
        return Err(AppError::new(format!("{} 需要两个数（下限、上限）", name)));
    }
    let low = num_value(&arr[0], fallback[0]);
    let high = num_value(&arr[1], fallback[1]);
    let (lo_bound, hi_bound) = bounds_of(name);
    let mut low = low.clamp(lo_bound, hi_bound);
    let mut high = high.clamp(lo_bound, hi_bound);
    if low > high {
        std::mem::swap(&mut low, &mut high);
    }
    Ok(vec![round_to(low, 3), round_to(high, 3)])
}

/// 把界面传来的参数收敛成一份可落盘的配置：越界夹住、上下限写反自动换位。
pub fn normalize_run_options(raw: &Value) -> AppResult<Value> {
    let empty = Map::new();
    let raw_obj = raw.as_object().unwrap_or(&empty);
    let style_raw = raw_obj
        .get("style")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let mut merged = factory_style_map();
    for (k, v) in style_raw {
        if v.is_null() || v.as_str() == Some("") {
            continue;
        }
        merged.insert(k, v);
    }
    let style = track::normalize_style(Some(&Value::Object(merged)))
        .map_err(|e| AppError::new(format!("拟真参数不合法：{}", e)))?;
    let pace = clamp_pair(
        "pace_range_min_per_km",
        raw_obj.get("pace_range_min_per_km"),
        default_pace(),
    )?;
    let cadence = clamp_pair(
        "cadence_range_spm",
        raw_obj.get("cadence_range_spm"),
        default_cadence(),
    )?;
    let stride = clamp_pair(
        "stride_range_m",
        raw_obj.get("stride_range_m"),
        default_stride(),
    )?;
    Ok(json!({
        "pace_range_min_per_km": pace,
        "cadence_range_spm": cadence,
        "stride_range_m": stride,
        "style": style,
    }))
}

fn range_tuple(value: Option<&Value>) -> Option<(f64, f64)> {
    let arr = value?.as_array()?;
    if arr.len() < 2 {
        return None;
    }
    let a = strict_num(&arr[0])?;
    let b = strict_num(&arr[1])?;
    if a <= b {
        Some((a, b))
    } else {
        Some((b, a))
    }
}

fn close_pair(value: Option<(f64, f64)>, target: (f64, f64)) -> bool {
    match value {
        Some(v) => (v.0 - target.0).abs() < 1e-6 && (v.1 - target.1).abs() < 1e-6,
        None => false,
    }
}

fn legacy_factory_ranges() -> [((f64, f64), (f64, f64), (f64, f64)); 2] {
    [
        ((5.5, 6.7), (145.0, 175.0), (0.9, 1.12)),
        ((5.25, 6.83), (164.0, 176.0), (0.9, 1.12)),
    ]
}

fn legacy_path_styles() -> Vec<Vec<(&'static str, f64)>> {
    vec![
        vec![("path_shift_m", 0.8), ("path_wobble_m", 0.6), ("gps_noise_m", 1.2)],
        vec![("path_shift_m", 0.5), ("path_wobble_m", 0.25), ("gps_noise_m", 0.3)],
        vec![("path_shift_m", 3.0), ("path_wobble_m", 2.5), ("gps_noise_m", 0.3)],
        vec![("path_shift_m", 4.5), ("path_wobble_m", 3.0), ("gps_noise_m", 1.1)],
        vec![("path_shift_m", 4.5), ("path_wobble_m", 2.6), ("gps_noise_m", 1.1)],
        vec![("path_shift_m", 4.5), ("path_wobble_m", 1.8), ("gps_noise_m", 1.3)],
        vec![("path_shift_m", 1.3), ("path_wobble_m", 0.7), ("gps_noise_m", 0.9)],
    ]
}

/// 老配置若还是旧出厂值，就顺手升级成新出厂值；用户自己调过的数字一律不动。
fn migrate_factory_defaults(raw: &Value) -> (Value, bool) {
    let Some(obj) = raw.as_object() else {
        return (raw.clone(), false);
    };
    let pace = range_tuple(obj.get("pace_range_min_per_km"));
    let cadence = range_tuple(obj.get("cadence_range_spm"));
    let stride = range_tuple(obj.get("stride_range_m"));
    for (old_pace, old_cadence, old_stride) in legacy_factory_ranges() {
        if close_pair(pace, old_pace) && close_pair(cadence, old_cadence) && close_pair(stride, old_stride) {
            let mut upgraded = obj.clone();
            upgraded.insert("pace_range_min_per_km".into(), json!(default_pace()));
            upgraded.insert("cadence_range_spm".into(), json!(default_cadence()));
            upgraded.insert("stride_range_m".into(), json!(default_stride()));
            return (Value::Object(upgraded), true);
        }
    }
    (raw.clone(), false)
}

fn migrate_style_defaults(raw: &Value) -> (Value, bool) {
    let Some(obj) = raw.as_object() else {
        return (raw.clone(), false);
    };
    let Some(style) = obj.get("style").and_then(|v| v.as_object()) else {
        return (raw.clone(), false);
    };
    let factory = factory_style_map();
    for legacy in legacy_path_styles() {
        let mut matches = true;
        for (key, target) in &legacy {
            // 与 Python float(style.get(k, -1)) 一致：缺失按 -1，非法类型直接放弃迁移
            let value = style.get(*key);
            let parsed = match value {
                None => Some(-1.0),
                Some(v) => strict_num(v),
            };
            match parsed {
                Some(x) if (x - target).abs() < 1e-6 => {}
                Some(_) => {
                    matches = false;
                    break;
                }
                None => return (raw.clone(), false),
            }
        }
        if matches {
            let mut upgraded = obj.clone();
            let mut new_style = style.clone();
            for (key, _) in &legacy {
                if let Some(v) = factory.get(*key) {
                    new_style.insert((*key).to_string(), v.clone());
                }
            }
            upgraded.insert("style".into(), Value::Object(new_style));
            return (Value::Object(upgraded), true);
        }
    }
    (raw.clone(), false)
}

fn safe_school_file_stem(school_code: &str) -> String {
    let code = school_code.trim();
    let mut out = String::new();
    let mut last_underscore = false;
    for ch in code.chars() {
        let keep = ch.is_ascii_alphanumeric() || ch == '_' || ch == '-';
        if keep {
            out.push(ch);
            last_underscore = false;
        } else if !last_underscore {
            out.push('_');
            last_underscore = true;
        }
    }
    out.chars().take(64).collect()
}

fn run_options_path() -> PathBuf {
    paths::data_dir().join("run_style.json")
}

fn school_run_options_dir() -> PathBuf {
    paths::data_dir().join("run_schools")
}

fn school_options_path(school_code: &str) -> PathBuf {
    let safe = safe_school_file_stem(school_code);
    school_run_options_dir().join(format!(
        "{}.json",
        if safe.is_empty() { "default" } else { safe.as_str() }
    ))
}

fn write_run_options(options: &Value, path: &Path) -> AppResult<()> {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    paths::write_json_atomic(path, options, true)
        .map_err(|e| AppError::new(format!("保存失败：{}", e)))
}

/// 读跑步参数；传入学校编码时优先读该校独立文件，否则回退全局旧文件。
pub fn load_run_options(school_code: &str) -> Value {
    let code = school_code.trim();
    let mut path = if !code.is_empty() {
        school_options_path(code)
    } else {
        run_options_path()
    };
    let mut used_path = path.clone();
    if !code.is_empty() && !path.is_file() {
        used_path = run_options_path();
        path = run_options_path();
    }
    let mut raw = if path.is_file() {
        match fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|text| serde_json::from_str::<Value>(&text).map_err(|e| e.to_string()))
        {
            Ok(v) => v,
            Err(e) => {
                log_warn!(
                    "[run_options] {} 读取失败({})，用默认参数",
                    path.file_name().and_then(|s| s.to_str()).unwrap_or("run_style.json"),
                    e
                );
                json!({})
            }
        }
    } else {
        json!({})
    };
    let (migrated_raw, m1) = migrate_factory_defaults(&raw);
    let (migrated_raw2, m2) = migrate_style_defaults(&migrated_raw);
    raw = migrated_raw2;
    let migrated = m1 || m2;
    let options = match normalize_run_options(&raw) {
        Ok(o) => o,
        Err(e) => {
            log_warn!("[run_options] 参数不合法({})，用默认参数", e.detail);
            normalize_run_options(&json!({})).unwrap_or_else(|_| default_run_options())
        }
    };
    if migrated && used_path == run_options_path() {
        log_info!(
            "[run_options] 旧出厂参数升级为新默认 配速={} 步频={} 步幅={}",
            options.get("pace_range_min_per_km").cloned().unwrap_or(Value::Null),
            options.get("cadence_range_spm").cloned().unwrap_or(Value::Null),
            options.get("stride_range_m").cloned().unwrap_or(Value::Null)
        );
        if let Err(e) = write_run_options(&options, &used_path) {
            log_warn!("[run_options] 升级后写盘失败({})，本次仍按新默认跑", e.detail);
        }
    }
    options
}

/// 保存跑步参数；有学校编码时写入该校独立文件，学校之间互不影响。
pub fn save_run_options(raw: &Value, school_code: &str) -> AppResult<Value> {
    let options = normalize_run_options(raw)?;
    let code = school_code.trim();
    let path = if !code.is_empty() {
        school_options_path(code)
    } else {
        run_options_path()
    };
    write_run_options(&options, &path)?;
    log_info!(
        "[run_options] 已保存 school={} 配速={} 步频={} 步幅={} 风格={}",
        if code.is_empty() { "global" } else { code },
        options.get("pace_range_min_per_km").cloned().unwrap_or(Value::Null),
        options.get("cadence_range_spm").cloned().unwrap_or(Value::Null),
        options.get("stride_range_m").cloned().unwrap_or(Value::Null),
        options.get("style").cloned().unwrap_or(Value::Null)
    );
    Ok(options)
}

pub fn range_from_options(options: &Value, key: &str) -> (f64, f64) {
    let arr = options.get(key).and_then(|v| v.as_array());
    let tuple = arr.and_then(|a| {
        if a.len() < 2 {
            return None;
        }
        let low = a[0].as_f64()?;
        let high = a[1].as_f64()?;
        Some((low.min(high), low.max(high)))
    });
    match tuple {
        Some(v) => v,
        None => match key {
            "pace_range_min_per_km" => (default_pace()[0], default_pace()[1]),
            "cadence_range_spm" => (default_cadence()[0], default_cadence()[1]),
            _ => (default_stride()[0], default_stride()[1]),
        },
    }
}

// ── 跑前自检 ────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct PreflightRequest {
    pub school_code: String,
    pub ra_name: String,
    pub distance: i64,
    pub seed: Option<u64>,
}

impl PreflightRequest {
    pub fn from_value(v: &Value) -> AppResult<Self> {
        let obj = v.as_object().ok_or_else(|| AppError::new("参数错误: 需要对象"))?;
        let s = |k: &str, d: &str| -> String {
            obj.get(k)
                .and_then(|x| x.as_str())
                .unwrap_or(d)
                .to_string()
        };
        let school_code = s("school_code", "");
        if school_code.is_empty() {
            return Err(AppError::new("参数错误: school_code 不能为空"));
        }
        let distance = obj
            .get("distance")
            .map(|x| match x {
                Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
                Value::String(s) => s.trim().parse::<i64>().ok(),
                _ => None,
            })
            .flatten()
            .unwrap_or(2000);
        let seed = obj.get("seed").and_then(|x| match x {
            Value::Null => None,
            Value::Number(n) => n
                .as_u64()
                .or_else(|| n.as_i64().filter(|i| *i >= 0).map(|i| i as u64))
                .or_else(|| n.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64)),
            Value::String(s) => s.trim().parse::<u64>().ok(),
            _ => None,
        });
        Ok(Self {
            school_code,
            ra_name: s("ra_name", ""),
            distance,
            seed,
        })
    }
}

/// 跑前自检：用当前参数在本机生成一次，按平台口径逐项核对，不发任何请求。
pub fn api_preflight(req: &PreflightRequest) -> AppResult<Value> {
    let options = load_run_options(&req.school_code);
    let distance = req.distance.clamp(400, 5000);
    let seed = req
        .seed
        .unwrap_or_else(|| rand::Rng::gen_range(&mut rand::thread_rng(), 1u64..=2_147_483_647u64));
    let pace_range = range_from_options(&options, "pace_range_min_per_km");
    let cadence_range = range_from_options(&options, "cadence_range_spm");
    let stride_range = range_from_options(&options, "stride_range_m");
    let picked = track::selected(&req.school_code, &req.ra_name);
    // 与保存/勾选一致，本地轨迹目录按学校编码（含本机别名）定位。
    let tracks_json_dir = paths::check_path_part("school_code", &req.school_code)
        .map(|code| {
            paths::data_dir()
                .join("tracks")
                .join(code)
                .to_string_lossy()
                .to_string()
        })
        .ok();
    let params = track::GenerateParams {
        target_distance: distance as f64,
        record_id: "preflight".into(),
        user: "preflight".into(),
        ra_name: req.ra_name.clone(),
        school_id: crate::school::school_upstream_id(&req.school_code),
        cadence_range_spm: cadence_range,
        pace_range_min_per_km: pace_range,
        stride_range,
        json_dir: tracks_json_dir,
        random_seed: Some(seed),
        start_epoch_s: None,
        route_mode: "auto".into(),
        style: Some(options.get("style").cloned().unwrap_or(Value::Null)),
        fence: Value::Null,
        variant_key: String::new(),
        track_files: if picked.is_empty() { None } else { Some(picked) },
        lane_m: 0.0,
        replay_points: None,
        restricted: !crate::license::is_activated(),
    };
    let payloads = track::generate_run_data(&params).map_err(|e| {
        if e.contains("轨迹") {
            AppError::new(format!("先给这个学校画一条跑区轨迹再自检：{}", e))
        } else {
            AppError::new(format!("自检生成失败：{}", e))
        }
    })?;
    let points: Vec<Value> = payloads
        .iter()
        .flat_map(|batch| {
            batch
                .get("cardPointList")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
        })
        .collect();
    let mut report = track::preflight_report(
        &points,
        distance as f64,
        pace_range,
        cadence_range,
        stride_range,
        None,
        4.2,
    );
    if let Some(obj) = report.as_object_mut() {
        obj.insert("seed".into(), json!(seed));
        obj.insert("distance".into(), json!(distance));
        obj.insert("ra_name".into(), json!(req.ra_name));
        let metrics = obj.get("metrics").cloned().unwrap_or(Value::Null);
        log_info!(
            "[/preflight] ok={} 点数={} 平均配速={} 平均步频={} 分段={}",
            obj.get("ok").cloned().unwrap_or(Value::Null),
            metrics.get("points").cloned().unwrap_or(Value::Null),
            metrics.get("avg_pace_min_per_km").cloned().unwrap_or(Value::Null),
            metrics.get("avg_cadence_spm").cloned().unwrap_or(Value::Null),
            metrics.get("km_paces").cloned().unwrap_or(Value::Null)
        );
    }
    Ok(report)
}

// ── 本地轨迹体检 ────────────────────────────────────────────────────

/// 检查本机所有轨迹有没有"窄口/自交"——那种地方所有圈都会挤成一束。
pub fn api_route_health() -> Value {
    let root = paths::data_dir().join("tracks");
    let mut bad: Vec<Value> = Vec::new();
    if root.is_dir() {
        let mut school_dirs: Vec<PathBuf> = fs::read_dir(&root)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .filter(|p| p.is_dir())
                    .collect()
            })
            .unwrap_or_default();
        school_dirs.sort();
        for sdir in school_dirs {
            let mut files: Vec<PathBuf> = fs::read_dir(&sdir)
                .map(|rd| {
                    rd.filter_map(|e| e.ok())
                        .map(|e| e.path())
                        .filter(|p| {
                            p.is_file()
                                && p.extension()
                                    .and_then(|s| s.to_str())
                                    .map(|e| e.eq_ignore_ascii_case("json"))
                                    .unwrap_or(false)
                        })
                        .collect()
                })
                .unwrap_or_default();
            files.sort();
            for path in files {
                let Ok(pts) = track::load_track_points_from_json(&path.to_string_lossy()) else {
                    continue;
                };
                if pts.len() < 8 {
                    continue;
                }
                let Ok((closed, _)) = track::prepare_route_points(&pts, "auto") else {
                    continue;
                };
                let defects = track::analyze_route_defects(&closed, 0.0);
                if !defects.is_empty() {
                    bad.push(json!({
                        "school": sdir.file_name().and_then(|s| s.to_str()).unwrap_or(""),
                        "name": path.file_stem().and_then(|s| s.to_str()).unwrap_or(""),
                        "defects": defects,
                    }));
                }
            }
        }
    }
    json!({"tracks": bad})
}
