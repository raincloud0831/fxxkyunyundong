//! 跑步任务：请求校验、后台线程执行、进度表与取消。
//!
//! 卡顿修复要点：所有耗时逻辑（轨迹生成、等待、上报、人脸比对）都在后台线程执行，
//! 界面轮询任务表只是读内存；同一时间只允许一个跑步任务，取消通过原子标志协作完成。

use crate::error::{AppError, AppResult};
use crate::faces;
use crate::paths;
use crate::records;
use crate::run_options;
use crate::school;
use crate::services;
use crate::track;
use crate::upstream;
use crate::{log_error, log_info, log_warn};
use rand::RngCore;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn uuid4_string() -> String {
    let mut b = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = hex::encode(b);
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

pub fn new_uuid_v4() -> String {
    uuid4_string()
}

fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

// ── 请求解析 ────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct YunRunRequest {
    pub user: String,
    pub school_code: String,
    pub uuid: String,
    pub device_name: String,
    pub token: String,
    pub target_distance: i64,
    pub pace_range_min_per_km: Option<Value>,
    pub cadence_range_spm: Option<Value>,
    pub stride_range_m: Option<Value>,
    pub style: Option<Value>,
    pub fast: Option<bool>,
    pub ra_name: String,
    pub face_base64: Option<String>,
    pub track_files: Option<Vec<String>>,
    pub use_replay: bool,
    pub background: bool,
}

fn req_str(obj: &serde_json::Map<String, Value>, key: &str) -> AppResult<String> {
    match obj.get(key) {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(Value::Null) | None => Err(AppError::new(format!("参数错误: 缺少字段 {}", key))),
        Some(_) => Err(AppError::new(format!("参数错误: {} 必须是字符串", key))),
    }
}

impl YunRunRequest {
    pub fn from_value(v: &Value) -> AppResult<Self> {
        let obj = v
            .as_object()
            .ok_or_else(|| AppError::new("参数错误: 需要对象"))?;
        let user = req_str(obj, "user")?;
        let school_code = req_str(obj, "school_code")?;
        let uuid = req_str(obj, "uuid")?;
        let device_name = req_str(obj, "device_name")?;
        let token = req_str(obj, "token")?;
        let ra_name = req_str(obj, "ra_name")?;
        let target_distance = match obj.get("target_distance") {
            Some(Value::Number(n)) => n
                .as_i64()
                .or_else(|| n.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64)),
            Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
            _ => None,
        }
        .ok_or_else(|| AppError::new("参数错误: target_distance 缺失或不是整数"))?;
        let pair_opt = |key: &str| -> AppResult<Option<Value>> {
            match obj.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(v @ Value::Array(arr)) if arr.len() == 2 => Ok(Some(v.clone())),
                _ => Err(AppError::new(format!(
                    "参数错误: {} 需要两个数（下限、上限）",
                    key
                ))),
            }
        };
        let pace_range_min_per_km = pair_opt("pace_range_min_per_km")?;
        let cadence_range_spm = pair_opt("cadence_range_spm")?;
        let stride_range_m = pair_opt("stride_range_m")?;
        let style = match obj.get("style") {
            None | Some(Value::Null) => None,
            Some(v @ Value::Object(_)) => Some(v.clone()),
            _ => return Err(AppError::new("参数错误: style 必须是对象")),
        };
        let fast = match obj.get("fast") {
            None | Some(Value::Null) => None,
            Some(Value::Bool(b)) => Some(*b),
            _ => return Err(AppError::new("参数错误: fast 必须是布尔值")),
        };
        let face_base64 = match obj.get("face_base64") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            _ => return Err(AppError::new("参数错误: face_base64 必须是字符串")),
        };
        let track_files = match obj.get("track_files") {
            None | Some(Value::Null) => None,
            Some(Value::Array(arr)) => {
                let mut out = Vec::new();
                for item in arr {
                    match item {
                        Value::String(s) => out.push(s.clone()),
                        _ => return Err(AppError::new("参数错误: track_files 必须是字符串数组")),
                    }
                }
                Some(out)
            }
            _ => return Err(AppError::new("参数错误: track_files 必须是字符串数组")),
        };
        let use_replay = obj.get("use_replay").and_then(|v| v.as_bool()).unwrap_or(false);
        let background = obj.get("background").and_then(|v| v.as_bool()).unwrap_or(false);
        Ok(Self {
            user,
            school_code,
            uuid,
            device_name,
            token,
            target_distance,
            pace_range_min_per_km,
            cadence_range_spm,
            stride_range_m,
            style,
            fast,
            ra_name,
            face_base64,
            track_files,
            use_replay,
            background,
        })
    }
}

fn pair_number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// 校验区间：上下限写反也照收（排一下序），但必须是大于 0 的有限数字。
fn require_pair(value: &Value) -> AppResult<(f64, f64)> {
    let arr = value.as_array();
    let parsed = arr.and_then(|a| {
        if a.len() < 2 {
            return None;
        }
        let x = pair_number(&a[0])?;
        let y = pair_number(&a[1])?;
        Some((x, y))
    });
    let Some((a, b)) = parsed else {
        return Err(AppError::new(format!(
            "区间格式不对：{}（需要两个数字）",
            value
        )));
    };
    let (low, high) = if a <= b { (a, b) } else { (b, a) };
    if !(low > 0.0 && low <= high) || !high.is_finite() || !low.is_finite() {
        return Err(AppError::new(format!(
            "区间必须是大于 0 的有限数字（收到 {}）",
            value
        )));
    }
    Ok((low, high))
}

fn resolve_face_file(face_base64: &str) -> AppResult<String> {
    let b64 = if face_base64.starts_with("data:") {
        match face_base64.split_once(',') {
            Some((_, rest)) => rest,
            None => face_base64,
        }
    } else {
        face_base64
    };
    let data = base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        b64.trim(),
    )
    .map_err(|e| AppError::new(format!("人脸照片 Base64 解析失败：{}", e)))?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let path = std::env::temp_dir().join(format!(
        "fxxk_face_{}_{}.jpg",
        std::process::id(),
        nanos
    ));
    fs::write(&path, data)
        .map_err(|e| AppError::new(format!("写入临时人脸照片失败：{}", e)))?;
    Ok(path.to_string_lossy().to_string())
}

// ── 任务表 ──────────────────────────────────────────────────────────

struct TaskState {
    rows: HashMap<String, Value>,
    running_users: HashSet<String>,
    cancels: HashMap<String, Arc<AtomicBool>>,
}

fn task_state() -> &'static Mutex<TaskState> {
    static STATE: OnceLock<Mutex<TaskState>> = OnceLock::new();
    STATE.get_or_init(|| {
        Mutex::new(TaskState {
            rows: HashMap::new(),
            running_users: HashSet::new(),
            cancels: HashMap::new(),
        })
    })
}

fn strip_internal(row: &Value) -> Value {
    match row.as_object() {
        Some(obj) => {
            let mut out = serde_json::Map::new();
            for (k, v) in obj {
                if !k.starts_with('_') {
                    out.insert(k.clone(), v.clone());
                }
            }
            Value::Object(out)
        }
        None => row.clone(),
    }
}

fn mark_task(task_id: &str, status: &str, result: &str) {
    let mut st = task_state().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(row) = st.rows.get_mut(task_id) {
        if let Some(obj) = row.as_object_mut() {
            obj.insert("status".into(), json!(status));
            obj.insert("result".into(), json!(result));
            obj.insert("updated_at".into(), json!(paths::now_string()));
            obj.insert("_updated_ts".into(), json!(now_epoch()));
        }
    }
}

fn mark_progress(task_id: &str, payload: &Value) {
    let mut st = task_state().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(row) = st.rows.get_mut(task_id) {
        if let Some(obj) = row.as_object_mut() {
            obj.insert("progress".into(), payload.clone());
            obj.insert("updated_at".into(), json!(paths::now_string()));
            obj.insert("_updated_ts".into(), json!(now_epoch()));
        }
    }
}

fn prune_tasks_locked(st: &mut TaskState, keep_minutes: i64) {
    if st.rows.len() < 50 {
        return;
    }
    let cutoff = now_epoch() - (keep_minutes as f64) * 60.0;
    let stale: Vec<String> = st
        .rows
        .iter()
        .filter(|(_, row)| {
            let status = row.get("status").and_then(|v| v.as_str()).unwrap_or("");
            let updated = row.get("_updated_ts").and_then(|v| v.as_f64()).unwrap_or(0.0);
            matches!(status, "done" | "failed") && updated < cutoff
        })
        .map(|(k, _)| k.clone())
        .collect();
    for id in stale {
        st.rows.remove(&id);
    }
}

pub fn prune_tasks(keep_minutes: i64) {
    let mut st = task_state().lock().unwrap_or_else(|e| e.into_inner());
    prune_tasks_locked(&mut st, keep_minutes);
}

fn remove_running_user(run_key: &str) {
    let mut st = task_state().lock().unwrap_or_else(|e| e.into_inner());
    st.running_users.remove(run_key);
}

pub fn has_active_tasks() -> bool {
    let st = task_state().lock().unwrap_or_else(|e| e.into_inner());
    st.rows.values().any(|row| {
        let status = row.get("status").and_then(|v| v.as_str()).unwrap_or("");
        !matches!(status, "done" | "failed")
    })
}

/// 单次加锁完成“检查是否已有任务 + 占位”，避免并发点击同时通过检查。
fn try_reserve_running_user(run_key: &str) -> bool {
    let mut st = task_state().lock().unwrap_or_else(|e| e.into_inner());
    if !st.running_users.is_empty() {
        return false;
    }
    st.running_users.insert(run_key.to_string());
    true
}

/// “正在运行”标记的 RAII 守卫：离开作用域（包括 panic 展开）时必定释放。
struct RunSlotGuard {
    run_key: String,
}

impl RunSlotGuard {
    fn reserve(run_key: &str) -> Option<Self> {
        if try_reserve_running_user(run_key) {
            Some(Self {
                run_key: run_key.to_string(),
            })
        } else {
            None
        }
    }
}

impl Drop for RunSlotGuard {
    fn drop(&mut self) {
        remove_running_user(&self.run_key);
    }
}

/// 临时人脸照片清理守卫：无论正常结束、提前报错还是线程 panic 都会删除。
struct TempFaceGuard {
    path: Option<String>,
    log_tag: &'static str,
}

impl TempFaceGuard {
    fn new(path: Option<String>, log_tag: &'static str) -> Self {
        Self { path, log_tag }
    }

    fn cleanup(&mut self) {
        if let Some(path) = self.path.take() {
            if Path::new(&path).exists() {
                let _ = fs::remove_file(&path);
                log_info!("[/yun_run] {}: 临时人脸照片已删除", self.log_tag);
            }
        }
    }
}

impl Drop for TempFaceGuard {
    fn drop(&mut self) {
        self.cleanup();
    }
}

pub fn api_get_task(task_id: &str) -> AppResult<Value> {
    let st = task_state().lock().unwrap_or_else(|e| e.into_inner());
    match st.rows.get(task_id) {
        Some(row) => Ok(strip_internal(row)),
        None => Err(AppError::new("任务不存在")),
    }
}

pub fn api_task_list() -> Value {
    let st = task_state().lock().unwrap_or_else(|e| e.into_inner());
    let mut rows: Vec<&Value> = st.rows.values().collect();
    rows.sort_by(|a, b| {
        let ta = a.get("_created_ts").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let tb = b.get("_created_ts").and_then(|v| v.as_f64()).unwrap_or(0.0);
        tb.partial_cmp(&ta).unwrap_or(std::cmp::Ordering::Equal)
    });
    let tasks: Vec<Value> = rows.into_iter().take(100).map(strip_internal).collect();
    json!({"tasks": tasks})
}

/// 退出登录时停掉当前个人任务，避免旧任务在后台继续消耗账号。
pub fn cancel_running_tasks() -> Value {
    let flags: Vec<Arc<AtomicBool>> = {
        let st = task_state().lock().unwrap_or_else(|e| e.into_inner());
        for flag in st.cancels.values() {
            flag.store(true, Ordering::Relaxed);
        }
        st.cancels.values().cloned().collect()
    };
    let count = flags.len();
    if count > 0 {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let active = {
                let st = task_state().lock().unwrap_or_else(|e| e.into_inner());
                st.rows.values().any(|row| {
                    let status = row.get("status").and_then(|v| v.as_str()).unwrap_or("");
                    matches!(status, "pending" | "running")
                })
            };
            if !active {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
    json!({"cancelled": count})
}

// ── 后台任务执行 ────────────────────────────────────────────────────

fn run_yun_with_auth_retry(
    params: &mut upstream::YunRunParams,
    task_id: &str,
    cancel: &Arc<AtomicBool>,
) -> AppResult<Value> {
    let first = upstream::yun_run(params, &mut |progress| mark_progress(task_id, &progress));
    match first {
        Ok(v) => Ok(v),
        Err(e) => {
            if services::is_auth_error(&e.detail) && !cancel.load(Ordering::Relaxed) {
                log_warn!("[token] 开跑前登录态失效，刷新后重试 task_id={}", task_id);
                services::ensure_run_token(params, &format!("retry={}", task_id))?;
                upstream::yun_run(params, &mut |progress| mark_progress(task_id, &progress))
            } else {
                Err(e)
            }
        }
    }
}

/// 后台任务收尾守卫：无论正常结束、提前返回还是线程 panic，
/// 都会释放“运行中”占位、取消标志、临时人脸文件，并确保任务表不卡在“运行中”。
struct RunCleanup {
    task_id: String,
    slot: Option<RunSlotGuard>,
    temp_face: TempFaceGuard,
    resources_released: bool,
    finished: bool,
}

impl RunCleanup {
    fn new(task_id: String, slot: RunSlotGuard, temp_face: TempFaceGuard) -> Self {
        Self {
            task_id,
            slot: Some(slot),
            temp_face,
            resources_released: false,
            finished: false,
        }
    }

    fn release_resources(&mut self) {
        if self.resources_released {
            return;
        }
        self.resources_released = true;
        drop(self.slot.take());
        {
            let mut st = task_state().lock().unwrap_or_else(|e| e.into_inner());
            st.cancels.remove(&self.task_id);
        }
        self.temp_face.cleanup();
    }

    fn finish(mut self, user: &str, school_code: &str, status: &str, result_str: &str) {
        self.release_resources();
        if status == "done" {
            records::mark_daily_run_done(school_code, user);
        }
        mark_task(&self.task_id, status, result_str);
        log_info!(
            "[/yun_run] task_id={} status={} result={}",
            self.task_id,
            status,
            result_str
        );
        self.finished = true;
    }
}

impl Drop for RunCleanup {
    fn drop(&mut self) {
        self.release_resources();
        if self.finished {
            return;
        }
        let current = {
            let st = task_state().lock().unwrap_or_else(|e| e.into_inner());
            st.rows
                .get(&self.task_id)
                .and_then(|row| row.get("status"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };
        if matches!(current.as_str(), "pending" | "running") {
            mark_task(
                &self.task_id,
                "failed",
                "任务异常终止（内部错误），请重试或查看日志",
            );
            log_error!(
                "[/yun_run] task_id={} 异常结束（未正常收尾），已标记失败并清理资源",
                self.task_id
            );
        }
    }
}

fn do_yun_run(
    task_id: String,
    user: String,
    mut params: upstream::YunRunParams,
    cancel: Arc<AtomicBool>,
    temp_face: TempFaceGuard,
    slot: RunSlotGuard,
) {
    let school_code = params.school_code.clone();
    let cleanup = RunCleanup::new(task_id.clone(), slot, temp_face);
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut status = "failed".to_string();
        let result_str: String;

        let pre = services::ensure_run_token(&mut params, &format!("task={}", task_id));
        if let Err(e) = pre {
            result_str = e.detail;
        } else {
            log_info!(
                "[/yun_run] {}后台任务启动 task_id={} 目标={}m 人脸={}",
                if params.fast { "快速" } else { "慢速" },
                task_id,
                params.target_distance,
                if params.face_image_paths.is_empty() { "无" } else { "有" }
            );
            mark_task(
                &task_id,
                "running",
                &format!("目标 {} 米，正在上报", params.target_distance),
            );
            match run_yun_with_auth_retry(&mut params, &task_id, &cancel) {
                Ok(v) => {
                    if !v.is_object() {
                        status = "failed".into();
                        result_str = "这次跑步没有产生任何上报包，成绩未提交（先确认该跑区勾选了轨迹）".into();
                    } else if v.get("qualified").and_then(|q| q.as_bool()) == Some(false) {
                        let reason = match v.get("reason") {
                            Some(Value::String(s)) => s.clone(),
                            Some(other) => other.to_string(),
                            None => "未知".to_string(),
                        };
                        status = "failed".into();
                        result_str = format!("本次成绩不合格：{}", reason);
                    } else {
                        status = "done".into();
                        result_str = serde_json::to_string(&v).unwrap_or_default();
                    }
                }
                Err(e) => {
                    if cancel.load(Ordering::Relaxed) {
                        result_str = "任务被取消".into();
                    } else {
                        result_str = e.detail;
                    }
                }
            }
        }
        (status, result_str)
    }));
    match outcome {
        Ok((status, result_str)) => cleanup.finish(&user, &school_code, &status, &result_str),
        Err(payload) => {
            let panic_msg = payload
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "未知 panic".to_string());
            log_error!(
                "[/yun_run] task_id={} 后台线程 panic：{}",
                task_id,
                panic_msg
            );
            cleanup.finish(
                &user,
                &school_code,
                "failed",
                "任务异常终止（内部错误），请重试或查看日志",
            );
        }
    }
}

use std::path::Path;

// ── 跑步入口 ────────────────────────────────────────────────────────

pub fn api_yun_run(req: &YunRunRequest) -> AppResult<Value> {
    let start = Instant::now();
    log_info!(
        "[/yun_run] user={} target={} 模式={} 人脸照片={}",
        req.user,
        req.target_distance,
        if req.fast == Some(true) { "快速" } else { "慢速" },
        match &req.face_base64 {
            Some(b) if !b.is_empty() => format!("{}字符base64", b.len()),
            _ => "未携带".to_string(),
        }
    );
    if req.target_distance > 5000 {
        return Err(AppError::new("target_distance 不能超过 5000"));
    }
    if req.use_replay && !crate::license::is_activated() {
        return Err(AppError::new("该功能需激活后使用"));
    }
    let extra = rand::Rng::gen_range(&mut rand::thread_rng(), 0..=150i64);
    let actual_distance = (req.target_distance + extra).min(5000);
    let school_url = school::resolve_school_url(&req.school_code)?;
    let mut params = upstream::YunRunParams {
        school_url,
        school_code: req.school_code.clone(),
        school_id: school::school_upstream_id(&req.school_code),
        uuid: req.uuid.clone(),
        device_name: req.device_name.clone(),
        token: req.token.clone(),
        target_distance: actual_distance,
        user: req.user.clone(),
        pace_range_min_per_km: (6.8, 8.2),
        cadence_range_spm: (132.0, 150.0),
        stride_range: (0.92, 1.02),
        style: None,
        fast: false,
        preferred_ra_name: Some(req.ra_name.clone()),
        face_image_paths: Vec::new(),
        track_files: Vec::new(),
        lane_m: 0.0,
        replay_points: None,
        cancel: None,
    };
    if let Some(v) = &req.pace_range_min_per_km {
        params.pace_range_min_per_km = require_pair(v)?;
    }
    if let Some(v) = &req.cadence_range_spm {
        params.cadence_range_spm = require_pair(v)?;
    }
    if let Some(v) = &req.stride_range_m {
        params.stride_range = require_pair(v)?;
    }
    let options = run_options::load_run_options(&req.school_code);
    let options_style = options.get("style").cloned().unwrap_or(Value::Null);
    let style_value = if let Some(style) = &req.style {
        let mut merged = options_style.as_object().cloned().unwrap_or_default();
        if let Some(sobj) = style.as_object() {
            for (k, v) in sobj {
                if v.is_null() || v.as_str() == Some("") {
                    continue;
                }
                merged.insert(k.clone(), v.clone());
            }
        }
        let normalized = track::normalize_style(Some(&Value::Object(merged)))
            .map_err(|e| AppError::new(format!("拟真参数不合法：{}", e)))?;
        Value::Object(normalized)
    } else {
        options_style.clone()
    };
    params.style = Some(style_value);
    if req.pace_range_min_per_km.is_none() {
        params.pace_range_min_per_km =
            run_options::range_from_options(&options, "pace_range_min_per_km");
    }
    if req.cadence_range_spm.is_none() {
        params.cadence_range_spm =
            run_options::range_from_options(&options, "cadence_range_spm");
    }
    if req.stride_range_m.is_none() {
        params.stride_range = run_options::range_from_options(&options, "stride_range_m");
    }
    if req.use_replay {
        match records::replay_points_for(&req.school_code, &req.user) {
            Some(pts) if !pts.is_empty() => params.replay_points = Some(pts),
            _ => {
                return Err(AppError::new(
                    "真机回放已失效（这是临时数据，重启客户端后就没了），请重新选一次记录",
                ))
            }
        }
    }
    if let Some(f) = req.fast {
        params.fast = f;
    }
    let mut picked_tracks = track::selected(&req.school_code, &req.ra_name);
    if picked_tracks.is_empty() {
        if let Some(tf) = &req.track_files {
            picked_tracks = tf
                .iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        }
    }
    if picked_tracks.is_empty() {
        return Err(AppError::new(
            "当前跑区没有勾选轨迹，请先在「选择轨迹」里勾选至少一条",
        ));
    }
    params.track_files = picked_tracks.clone();
    log_info!(
        "[/yun_run] 使用轨迹 user={} 勾选={}",
        req.user,
        picked_tracks.join("、")
    );
    let run_key = format!("{}:{}", req.school_code.trim(), req.user.trim());
    // 单次加锁检查并占位：并发点击时只有一个请求能通过，后续占位由守卫保证必定释放
    let slot = RunSlotGuard::reserve(&run_key)
        .ok_or_else(|| AppError::new("当前已有跑步任务在运行，请稍后再试"))?;

    let mut temp_face_path: Option<String> = None;
    let mut face_paths: Vec<String> = Vec::new();
    if let Some(b64) = req.face_base64.as_deref().filter(|s| !s.is_empty()) {
        let path = resolve_face_file(b64)?;
        temp_face_path = Some(path.clone());
        face_paths.push(path);
    } else {
        let pool = faces::all_paths();
        if !pool.is_empty() {
            face_paths = pool;
        }
    }
    params.face_image_paths = face_paths;

    if req.fast == Some(true) && !req.background {
        let mut temp_face = TempFaceGuard::new(temp_face_path, "快速");
        services::ensure_run_token(&mut params, "fast_run")?;
        let res = upstream::yun_run(&params, &mut |_| {});
        drop(slot);
        temp_face.cleanup();
        let result = match res {
            Ok(v) => v,
            Err(e) => {
                log_error!(
                    "[/yun_run] 快速模式失败 耗时={:.2}s err={}",
                    start.elapsed().as_secs_f64(),
                    e.detail
                );
                return Err(e);
            }
        };
        log_info!("[/yun_run] 快速完成 耗时={:.2}s", start.elapsed().as_secs_f64());
        if !result.is_object() {
            return Err(AppError::new(
                "这次跑步没有产生任何上报包，成绩未提交（先确认该跑区勾选了轨迹）",
            ));
        }
        return Ok(json!({"result": result}));
    }

    // 后台任务
    prune_tasks(180);
    let task_id = uuid4_string();
    let now = now_epoch();
    {
        let mut st = task_state().lock().unwrap_or_else(|e| e.into_inner());
        st.rows.insert(
            task_id.clone(),
            json!({
                "task_id": task_id,
                "user": req.user,
                "status": "pending",
                "school_code": req.school_code,
                "result": Value::Null,
                "progress": {},
                "created_at": paths::now_string(),
                "updated_at": paths::now_string(),
                "_created_ts": now,
                "_updated_ts": now,
            }),
        );
    }
    let cancel = Arc::new(AtomicBool::new(false));
    params.cancel = Some(cancel.clone());
    {
        let mut st = task_state().lock().unwrap_or_else(|e| e.into_inner());
        st.cancels.insert(task_id.clone(), cancel.clone());
    }
    let task_id_for_thread = task_id.clone();
    let user_for_thread = req.user.clone();
    let temp_guard = TempFaceGuard::new(temp_face_path, "后台");
    let params_for_thread = params;
    let cancel_for_thread = cancel.clone();
    let slot_for_thread = slot;
    let spawn_res = thread::Builder::new()
        .name(format!("fxxk-run-{}", task_id.chars().take(8).collect::<String>()))
        .spawn(move || {
            do_yun_run(
                task_id_for_thread,
                user_for_thread,
                params_for_thread,
                cancel_for_thread,
                temp_guard,
                slot_for_thread,
            );
        });
    if let Err(e) = spawn_res {
        {
            let mut st = task_state().lock().unwrap_or_else(|e| e.into_inner());
            st.rows.remove(&task_id);
            st.running_users.remove(&run_key);
            st.cancels.remove(&task_id);
        }
        return Err(AppError::new(format!("创建跑步任务失败：{}", e)));
    }
    log_info!("[/yun_run] 任务已创建 task_id={}", task_id);
    Ok(json!({"task_id": task_id, "status": "pending"}))
}

/// 调试：把重复出现的并发上限提示集中在这里，便于测试。
#[allow(dead_code)]
pub fn running_task_count() -> usize {
    let st = task_state().lock().unwrap_or_else(|e| e.into_inner());
    st.rows
        .values()
        .filter(|row| {
            let status = row.get("status").and_then(|v| v.as_str()).unwrap_or("");
            matches!(status, "pending" | "running")
        })
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_state_guards_release_and_mark_failed_on_unwind() {
        let key_a = "unit-school:unit-user-a";
        let key_b = "unit-school:unit-user-b";
        let slot_a = RunSlotGuard::reserve(key_a).expect("首次占位应成功");
        assert!(
            RunSlotGuard::reserve(key_b).is_none(),
            "已有任务占位时，第二次占位必须失败"
        );
        drop(slot_a);

        let tmp = std::env::temp_dir().join(format!(
            "fxxk_runner_guard_test_{}.jpg",
            std::process::id()
        ));
        fs::write(&tmp, b"x").unwrap();
        let tmp_path = tmp.to_string_lossy().to_string();

        let task_id = "unit-task-panic-cleanup".to_string();
        {
            let mut st = task_state().lock().unwrap_or_else(|e| e.into_inner());
            st.rows.insert(
                task_id.clone(),
                json!({
                    "task_id": task_id,
                    "status": "running",
                    "result": Value::Null,
                    "progress": {},
                }),
            );
        }
        let slot = RunSlotGuard::reserve(key_a).expect("释放后应可再次占位");
        let guard = RunCleanup::new(
            task_id.clone(),
            slot,
            TempFaceGuard::new(Some(tmp_path.clone()), "test"),
        );
        drop(guard); // 模拟线程 panic 展开：未调用 finish 直接 drop

        let row = api_get_task(&task_id).expect("任务应仍在表里");
        assert_eq!(row.get("status").and_then(|v| v.as_str()), Some("failed"));
        assert!(row
            .get("result")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .contains("异常终止"));
        assert!(!Path::new(&tmp_path).exists(), "临时人脸照片应已清理");

        let slot_b = RunSlotGuard::reserve(key_b).expect("任务收尾后占位应已释放");
        drop(slot_b);
        task_state()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .rows
            .remove(&task_id);
    }
}
