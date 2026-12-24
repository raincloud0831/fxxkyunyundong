//! 从自己的安卓真机接管登录态：定位 adb → 读取设备身份 → 从 logcat / App 文件提取 token。
//!
//! 全程在后台线程执行，界面只轮询内存快照，不阻塞 UI 线程。
//! 这是原 Python `takeover.py` 的完整行为移植，并额外做了：
//! - 所有 adb 调用都有超时（读取输出与等待分离，避免管道写满死锁，也不会无限挂起）；
//! - 文本解析全程按字节下标操作，不会在中文 UTF-8 日志上切出非法边界而 panic；
//! - 日志抓取多档降级（tag → pid+tag → pid → tag 不限行 → 全缓冲），不再只认 `--pid`；
//! - 设备号读取补上 root 兜底，token 读取补上流式 logcat、App 文件与私有目录兜底；
//! - 失败时保留诊断信息与抓到过但已失效的候选 token，便于手动补填。

use crate::paths;
use crate::school;
use crate::upstream;
use crate::{log_info, log_warn};
use chrono::{Datelike, TimeZone};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;

const PKG: &str = "com.yunzhi.tiyu";
const DEVICE_ID_PATH: &str = "/sdcard/Android/data/com.yunzhi.tiyu/files/.sys_device_id";
const FILES_DIR: &str = "/sdcard/Android/data/com.yunzhi.tiyu/files";
const PRIVATE_DIR: &str = "/data/data/com.yunzhi.tiyu";
const PLAT_URL: &str = "https://dl.google.com/android/repository/platform-tools-latest-windows.zip";
const TOKEN_WAIT_S: u64 = 180;
const TAIL_PRE: usize = 20000;
const TAIL_POLL: usize = 4000;
const FRESH_WINDOW_S: f64 = 600.0;
const TAIL_FRESH_LINES: usize = 20;
const MAX_TRUSTED_SKEW_S: f64 = 6.0 * 3600.0;
const LOG_TAG_FILTER: &str = "snow:D";
const MAX_CAT_BYTES: usize = 64 * 1024;

// ── 进程执行（带超时，读线程排空管道） ────────────────────────────────

struct CmdOut {
    out: String,
    err: String,
    code: i32,
}

impl CmdOut {
    fn failed(&self) -> bool {
        self.code != 0
    }
}

fn run_cmd_owned(args: &[String], timeout_s: u64) -> CmdOut {
    if args.is_empty() {
        return CmdOut { out: String::new(), err: "空命令".into(), code: -1 };
    }
    let mut cmd = Command::new(&args[0]);
    cmd.args(&args[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return CmdOut { out: String::new(), err: e.to_string(), code: -1 };
        }
    };
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (tx_out, rx_out) = mpsc::channel::<Vec<u8>>();
    let (tx_err, rx_err) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut stream) = stdout {
            let _ = stream.read_to_end(&mut buf);
        }
        let _ = tx_out.send(buf);
    });
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut stream) = stderr {
            let _ = stream.read_to_end(&mut buf);
        }
        let _ = tx_err.send(buf);
    });

    let seconds = timeout_s.max(1);
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut timed_out = false;
    let mut exit_code: i32 = -1;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_code = status.code().unwrap_or(-1);
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    timed_out = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
        }
    }

    let out_bytes = rx_out.recv_timeout(Duration::from_secs(3)).unwrap_or_default();
    let err_bytes = rx_err.recv_timeout(Duration::from_secs(3)).unwrap_or_default();
    let out = String::from_utf8_lossy(&out_bytes).trim().to_string();
    let mut err = String::from_utf8_lossy(&err_bytes).trim().to_string();
    if timed_out {
        if err.is_empty() {
            err = "adb 响应超时".to_string();
        }
        exit_code = -1;
    }
    CmdOut { out, err, code: exit_code }
}

fn run_adb(adb: &str, rest: &[&str], timeout_s: u64) -> CmdOut {
    let mut args: Vec<String> = Vec::with_capacity(rest.len() + 1);
    args.push(adb.to_string());
    args.extend(rest.iter().map(|s| s.to_string()));
    run_cmd_owned(&args, timeout_s)
}

/// 拆成独立参数交给 adb shell（getprop / pidof / ps 这类不含引号的命令）。
fn shell_words(adb: &str, cmd: &str) -> String {
    let mut args: Vec<String> = vec![adb.to_string(), "shell".to_string()];
    args.extend(cmd.split_whitespace().map(|s| s.to_string()));
    run_cmd_owned(&args, 15).out
}

/// 整条命令作为一个参数交给 adb shell：路径里有空格也不会被拆开。
fn sh(adb: &str, cmd: &str, timeout_s: u64) -> String {
    run_cmd_owned(&[adb.to_string(), "shell".to_string(), cmd.to_string()], timeout_s).out
}

fn locate_adb_inner() -> Option<String> {
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            for name in ["adb.exe", "adb"] {
                let cand = dir.join(name);
                if cand.is_file() {
                    return Some(cand.to_string_lossy().to_string());
                }
            }
        }
    }
    for base in [paths::app_data_root(), paths::data_dir()] {
        let cand = base.join("platform-tools").join("adb.exe");
        if cand.is_file() {
            return Some(cand.to_string_lossy().to_string());
        }
    }
    None
}

pub fn locate_adb() -> Option<String> {
    locate_adb_inner()
}

// ── 文本解析（全部基于字节下标，UTF-8 安全，不引入 regex） ──────────────

fn is_hex(b: u8) -> bool {
    b.is_ascii_hexdigit()
}

fn find_sub(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn is_uuid_at(b: &[u8], i: usize) -> bool {
    if i + 36 > b.len() {
        return false;
    }
    let chunk = &b[i..i + 36];
    for (k, &c) in chunk.iter().enumerate() {
        if matches!(k, 8 | 13 | 18 | 23) {
            if c != b'-' {
                return false;
            }
        } else if !is_hex(c) {
            return false;
        }
    }
    true
}

fn uuid_boundary_ok(b: &[u8], i: usize) -> bool {
    let before_ok = i == 0 || !(is_hex(b[i - 1]) || b[i - 1] == b'-');
    let end = i + 36;
    let after_ok = end >= b.len() || !(is_hex(b[end]) || b[end] == b'-');
    before_ok && after_ok
}

fn uuid_string(b: &[u8], i: usize) -> Option<String> {
    std::str::from_utf8(&b[i..i + 36]).ok().map(|s| s.to_string())
}

fn find_uuid_bare(text: &str) -> Option<String> {
    let b = text.as_bytes();
    if b.len() < 36 {
        return None;
    }
    for i in 0..=b.len() - 36 {
        if is_uuid_at(b, i) && uuid_boundary_ok(b, i) {
            return uuid_string(b, i);
        }
    }
    None
}

/// 从一行文本中找带 `token` 键的 UUID：`"token": "uuid"` / `token=uuid` / `token: uuid`。
/// 只认带 token 键的写法，绝不退回裸 UUID —— 系统日志里到处都是 requestId / reqId 这类
/// 随机 UUID（DRS、okhttp 等），退回裸 UUID 会把它们当成候选 token 送去校验，全部 401。
fn find_keyed_token_in_line(line: &str) -> Option<String> {
    let b = line.as_bytes();
    let lower = b.to_ascii_lowercase();
    let key = b"token";
    let mut from = 0usize;
    while from + key.len() <= lower.len() {
        let Some(rel) = find_sub(&lower[from..], key) else {
            break;
        };
        let pos = from + rel;
        from = pos + key.len();
        // 允许下划线/连字符前缀（ACCESS_TOKEN、access-token 这类键名），但不能是普通单词中间（mytoken）
        let before_ok = pos == 0 || !b[pos - 1].is_ascii_alphanumeric();
        if !before_ok {
            continue;
        }
        let mut p = pos + key.len();
        // JSON 的键 `"token"` 或 XML 属性名 `name="ACCESS_TOKEN"`：允许紧跟一个引号
        if p < b.len() && (b[p] == b'"' || b[p] == b'\'') {
            p += 1;
        }
        while p < b.len() && (b[p] == b' ' || b[p] == b'\t') {
            p += 1;
        }
        // `>` 覆盖 Android SharedPreferences XML：<string name="ACCESS_TOKEN">uuid</string>
        if p >= b.len() || (b[p] != b':' && b[p] != b'=' && b[p] != b'>') {
            continue;
        }
        p += 1;
        while p < b.len() && matches!(b[p], b' ' | b'\t' | b'"' | b'\'') {
            p += 1;
        }
        if is_uuid_at(b, p) && uuid_boundary_ok(b, p) {
            return uuid_string(b, p);
        }
    }
    None
}

/// 文件内容兜底用：先认带 token 键的写法，再退回任意独立 UUID（文件里可能只存了一串裸 token）。
fn find_token_in_text(text: &str) -> Option<String> {
    for line in text.lines() {
        if let Some(tok) = find_keyed_token_in_line(line) {
            return Some(tok);
        }
    }
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        // 明显是请求号/追踪号的裸 UUID 不当成文件里的 token
        if lower.contains("reqid") || lower.contains("requestid") || lower.contains("request_id") {
            continue;
        }
        if let Some(tok) = find_uuid_bare(line) {
            return Some(tok);
        }
    }
    None
}

/// 从任意文本里找独立的 64 位十六进制串（设备号文件可能只写了一串裸 hex）。
fn find_hex64_any(text: &str) -> Option<String> {
    let b = text.as_bytes();
    let mut i = 0usize;
    while i < b.len() {
        if is_hex(b[i]) {
            let mut j = i;
            while j < b.len() && is_hex(b[j]) {
                j += 1;
            }
            if j - i == 64 {
                let before_ok = i == 0 || !is_hex(b[i - 1]);
                let after_ok = j >= b.len() || !is_hex(b[j]);
                if before_ok && after_ok {
                    return std::str::from_utf8(&b[i..j]).ok().map(|s| s.to_string());
                }
            }
            i = j;
        } else {
            i += 1;
        }
    }
    None
}

/// 匹配 `deviceId` / `deviceId:` / `"deviceId":"…"` / `deviceId=…` 后的 64 位 hex。
fn find_device_id_in_text(text: &str) -> Option<String> {
    let b = text.as_bytes();
    let lower = b.to_ascii_lowercase();
    let key = b"deviceid";
    let mut from = 0usize;
    while from + key.len() <= lower.len() {
        let Some(rel) = find_sub(&lower[from..], key) else {
            break;
        };
        let pos = from + rel;
        from = pos + key.len();
        let mut p = pos + key.len();
        if p < b.len() && (b[p] == b'"' || b[p] == b'\'') {
            p += 1;
        }
        while p < b.len() && (b[p] == b' ' || b[p] == b'\t') {
            p += 1;
        }
        if p >= b.len() || (b[p] != b':' && b[p] != b'=') {
            continue;
        }
        p += 1;
        while p < b.len() && matches!(b[p], b' ' | b'\t' | b'"' | b'\'') {
            p += 1;
        }
        if p + 64 <= b.len() && b[p..p + 64].iter().all(|&c| is_hex(c)) {
            let after_ok = p + 64 >= b.len() || !is_hex(b[p + 64]);
            if after_ok {
                return std::str::from_utf8(&b[p..p + 64]).ok().map(|s| s.to_string());
            }
        }
    }
    None
}

pub fn is_uuid_shape(text: &str) -> bool {
    let t = text.trim();
    let b = t.as_bytes();
    b.len() == 36 && is_uuid_at(b, 0)
}

fn take_head(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn take_tail(s: &str, n: usize) -> String {
    let mut chars: Vec<char> = s.chars().rev().take(n).collect();
    chars.reverse();
    chars.into_iter().collect()
}

// ── 日志时间戳 / 新旧判断 ────────────────────────────────────────────

/// 解析 threadtime 行首 `MM-DD HH:MM:SS`，按最近年份对齐，返回本地时间戳（秒）。
fn parse_log_ts(line: &str) -> Option<i64> {
    let trimmed = line.trim_start();
    let b = trimmed.as_bytes();
    if b.len() < 14 {
        return None;
    }
    if b[2] != b'-' || b[5] != b' ' || b[8] != b':' || b[11] != b':' {
        return None;
    }
    for &i in &[0usize, 1, 3, 4, 6, 7, 9, 10, 12, 13] {
        if !b[i].is_ascii_digit() {
            return None;
        }
    }
    let head = std::str::from_utf8(&b[..14]).ok()?;
    let now = chrono::Local::now();
    let year = now.year();
    let now_ts = now.timestamp();
    let mut best: Option<i64> = None;
    for delta in [-1i32, 0, 1] {
        let full = format!("{}-{}", year + delta, head);
        if let Ok(ndt) = chrono::NaiveDateTime::parse_from_str(&full, "%Y-%m-%d %H:%M:%S") {
            if let Some(dt) = chrono::Local.from_local_datetime(&ndt).earliest() {
                let ts = dt.timestamp();
                let diff = (now_ts - ts).abs();
                if best.map(|b| diff < (now_ts - b).abs()).unwrap_or(true) {
                    best = Some(ts);
                }
            }
        }
    }
    best
}

fn age_text(age: Option<f64>) -> String {
    let Some(age) = age else {
        return "时间未知".to_string();
    };
    if age < 0.0 {
        return "时钟偏差内".to_string();
    }
    let secs = age as i64;
    if secs < 90 {
        format!("{} 秒前", secs.max(1))
    } else if secs < 3600 {
        format!("{} 分钟前", secs / 60)
    } else if secs < 86400 {
        format!("{} 小时前", secs / 3600)
    } else {
        format!("{} 天前", secs / 86400)
    }
}

#[derive(Clone)]
struct Hit {
    token: String,
    age: Option<f64>,
    fresh: bool,
    tail: bool,
}

/// 从一组日志行里找最新一条 token，并结合时间戳与是否在末尾给出新旧判断。
fn scan_lines(lines: &[String]) -> Option<Hit> {
    let mut hits: Vec<(usize, String)> = Vec::new();
    let mut newest_ts: Option<i64> = None;
    for (idx, line) in lines.iter().enumerate() {
        if let Some(ts) = parse_log_ts(line) {
            newest_ts = Some(newest_ts.map(|x| x.max(ts)).unwrap_or(ts));
        }
        if let Some(tok) = find_keyed_token_in_line(line) {
            hits.push((idx, tok));
        }
    }
    let (idx, token) = hits.last()?.clone();
    let now = chrono::Local::now().timestamp();
    let mut skew = 0.0f64;
    if let Some(newest) = newest_ts {
        let ahead = (newest - now) as f64;
        if ahead > 0.0 && ahead <= MAX_TRUSTED_SKEW_S {
            skew = ahead;
        }
    }
    let mut age = parse_log_ts(&lines[idx]).map(|ts| (now - ts) as f64 + skew);
    if let Some(a) = age {
        if a.abs() > MAX_TRUSTED_SKEW_S {
            age = None;
        }
    }
    let tail = idx >= lines.len().saturating_sub(TAIL_FRESH_LINES);
    let fresh = age.map(|a| a <= FRESH_WINDOW_S).unwrap_or(true);
    Some(Hit { token, age, fresh, tail })
}

// ── 任务状态 ────────────────────────────────────────────────────────

fn new_steps() -> Vec<Value> {
    [
        ("adb", "查找 adb"),
        ("device", "连接手机"),
        ("identity", "读取设备身份"),
        ("token", "提取 token"),
    ]
    .iter()
    .map(|(k, l)| json!({"key": k, "label": l, "state": "pending", "detail": ""}))
    .collect()
}

struct Job {
    status: String,
    steps: Vec<Value>,
    log: Vec<String>,
    result: Option<Value>,
    partial: Option<Value>,
    error: String,
    cancel: Arc<AtomicBool>,
    noted: HashSet<String>,
}

impl Job {
    fn snapshot(&self) -> Value {
        let log: Vec<String> = if self.log.len() > 40 {
            self.log[self.log.len() - 40..].to_vec()
        } else {
            self.log.clone()
        };
        json!({
            "status": self.status,
            "steps": self.steps,
            "log": log,
            "result": self.result,
            "error": self.error,
            "partial": self.partial.clone().unwrap_or(json!({})),
        })
    }

    fn set_step(&mut self, key: &str, state: &str, detail: &str) {
        for s in self.steps.iter_mut() {
            if s.get("key").and_then(|v| v.as_str()) == Some(key) {
                s["state"] = json!(state);
                s["detail"] = json!(detail);
                break;
            }
        }
        if !detail.is_empty() {
            self.note(detail);
        }
    }

    fn note(&mut self, text: &str) {
        let stamp = chrono::Local::now().format("%H:%M:%S").to_string();
        self.log.push(format!("{} {}", stamp, text));
        if self.log.len() > 200 {
            let drop_n = self.log.len() - 200;
            self.log.drain(0..drop_n);
        }
    }

    fn note_once(&mut self, key: &str, text: &str) {
        if self.noted.insert(key.to_string()) {
            self.note(text);
        }
    }
}

fn job_cell() -> &'static Mutex<Option<Job>> {
    static JOB: OnceLock<Mutex<Option<Job>>> = OnceLock::new();
    JOB.get_or_init(|| Mutex::new(None))
}

pub fn snapshot_or_idle() -> Value {
    let guard = job_cell().lock().unwrap_or_else(|e| e.into_inner());
    match guard.as_ref() {
        Some(j) => j.snapshot(),
        None => json!({"status": "idle", "steps": [], "log": [], "result": null, "error": ""}),
    }
}

pub fn poll() -> Value {
    snapshot_or_idle()
}

pub fn cancel() -> Value {
    {
        let mut guard = job_cell().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(j) = guard.as_mut() {
            if j.status == "running" {
                j.cancel.store(true, Ordering::Relaxed);
            }
        }
    }
    snapshot_or_idle()
}

// ── 启动与工作线程 ─────────────────────────────────────────────────

pub fn start(clear_log: bool, school_code: String) -> Value {
    let mut guard = job_cell().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(j) = guard.as_ref() {
        if j.status == "running" {
            return j.snapshot();
        }
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let job = Job {
        status: "running".into(),
        steps: new_steps(),
        log: Vec::new(),
        result: None,
        partial: None,
        error: String::new(),
        cancel: cancel.clone(),
        noted: HashSet::new(),
    };
    let snap = job.snapshot();
    *guard = Some(job);
    drop(guard);
    let school_code = school_code.trim().to_string();
    if let Err(e) = std::thread::Builder::new()
        .name("fxxk-takeover".into())
        .spawn(move || worker(cancel, clear_log, school_code))
    {
        finish_job("failed", None, &format!("启动接管线程失败：{}", e));
    }
    snap
}

fn finish_job(status: &str, result: Option<Value>, error: &str) {
    let mut guard = job_cell().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(j) = guard.as_mut() {
        j.status = status.to_string();
        if let Some(r) = result {
            j.result = Some(r);
        }
        j.error = error.to_string();
    }
}

fn note_job(text: &str) {
    let mut guard = job_cell().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(j) = guard.as_mut() {
        j.note(text);
    }
}

fn note_once_job(key: &str, text: &str) {
    let mut guard = job_cell().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(j) = guard.as_mut() {
        j.note_once(key, text);
    }
}

fn set_step_job(key: &str, state: &str, detail: &str) {
    let mut guard = job_cell().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(j) = guard.as_mut() {
        j.set_step(key, state, detail);
    }
}

fn set_partial_job(identity: &Value) {
    let mut guard = job_cell().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(j) = guard.as_mut() {
        j.partial = Some(identity.clone());
    }
}

fn set_partial_token_candidate(token: &str) {
    let mut guard = job_cell().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(j) = guard.as_mut() {
        let mut base = j.partial.clone().unwrap_or_else(|| json!({}));
        base["token_candidate"] = json!(token);
        j.partial = Some(base);
    }
}

fn worker(cancel: Arc<AtomicBool>, clear_log: bool, school_code: String) {
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        worker_inner(cancel.clone(), clear_log, school_code)
    }));
    if let Err(payload) = res {
        let msg = if let Some(s) = payload.downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = payload.downcast_ref::<String>() {
            s.clone()
        } else {
            "未知异常".to_string()
        };
        log_warn!("[takeover] 工作线程异常：{}", msg);
        // 只在仍处于 running 时收尾，避免覆盖已经写入的 done/failed/cancelled
        let still_running = {
            let guard = job_cell().lock().unwrap_or_else(|e| e.into_inner());
            guard.as_ref().map(|j| j.status == "running").unwrap_or(false)
        };
        if still_running {
            finish_job("failed", None, &format!("接管过程出错：{}（请重试）", msg));
        }
    }
}

fn worker_inner(cancel: Arc<AtomicBool>, clear_log: bool, school_code: String) {
    let adb = match step_adb() {
        Ok(a) => a,
        Err(e) => {
            finish_job("failed", None, &e);
            return;
        }
    };
    let (device_name, sys_edition) = match step_device(&adb) {
        Ok(v) => v,
        Err(e) => {
            finish_job("failed", None, &e);
            return;
        }
    };
    let identity = match step_identity(&adb, &device_name, &sys_edition) {
        Ok(v) => v,
        Err(e) => {
            finish_job("failed", None, &e);
            return;
        }
    };
    let token_res = step_token(&adb, &identity, clear_log, &school_code, &cancel);
    if cancel.load(Ordering::Relaxed) {
        finish_job("cancelled", None, "");
        return;
    }
    match token_res {
        Ok(token) => {
            let mut result = identity;
            result["token"] = json!(token);
            log_info!(
                "[takeover] 接管成功 device={} uuid_source={}",
                device_name,
                result.get("uuid_source").and_then(|v| v.as_str()).unwrap_or("")
            );
            finish_job("done", Some(result), "");
        }
        Err(msg) => {
            finish_job("failed", None, &msg);
        }
    }
}

fn first_nonempty(a: &str, b: &str) -> String {
    if !a.trim().is_empty() {
        a.trim().to_string()
    } else if !b.trim().is_empty() {
        b.trim().to_string()
    } else {
        "未知错误".to_string()
    }
}

fn step_adb() -> Result<String, String> {
    let Some(adb) = locate_adb_inner() else {
        let msg = "未找到 adb。请安装 Android platform-tools，或点「自动下载」";
        set_step_job("adb", "failed", msg);
        return Err(msg.to_string());
    };
    let r = run_adb(&adb, &["version"], 20);
    if r.failed() {
        let detail = first_nonempty(&r.err, &r.out);
        let detail = if r.code == -1 && detail.contains("超时") {
            detail
        } else {
            take_head(&detail, 80)
        };
        let msg = format!("adb 无法执行：{}", detail);
        set_step_job("adb", "failed", &msg);
        return Err(msg);
    }
    let first = r
        .out
        .lines()
        .next()
        .unwrap_or("adb")
        .trim()
        .chars()
        .take(48)
        .collect::<String>();
    set_step_job("adb", "ok", &first);
    Ok(adb)
}

fn step_device(adb: &str) -> Result<(String, String), String> {
    let _ = run_adb(adb, &["start-server"], 10);
    let r = run_adb(adb, &["get-state"], 10);
    if r.failed() || r.out.trim() != "device" {
        let text = format!("{} {}", r.out, r.err).to_ascii_lowercase();
        let detail = if text.contains("offline") || text.contains("unauthorized") {
            "设备处于 offline/unauthorized：请在手机弹窗上勾选「一律允许」".to_string()
        } else if text.contains("no device") || text.contains("not found") {
            "未检测到设备：请用数据线连接手机，并确认已开启 USB 调试".to_string()
        } else if text.contains("more than one") || text.contains("multiple") {
            "同时连接了多台设备：请只保留一台（或在开发者选项里断开其余 adb 会话）".to_string()
        } else if r.code == -1 {
            "adb 响应超时：请重新插拔数据线".to_string()
        } else {
            let raw = first_nonempty(&r.out, &r.err);
            format!("设备不可用：{}", take_head(&raw, 80))
        };
        set_step_job("device", "failed", &detail);
        return Err(detail);
    }
    let mfr = shell_words(adb, "getprop ro.product.manufacturer");
    let model = shell_words(adb, "getprop ro.product.model");
    let release = shell_words(adb, "getprop ro.build.version.release");
    if mfr.is_empty() || model.is_empty() {
        let msg = "读不到设备属性：手机可能未授权调试，或系统限制 adb shell getprop";
        set_step_job("device", "failed", msg);
        return Err(msg.to_string());
    }
    let device_name = format!("{}({})", mfr, model);
    let sys_edition = format!("Android_{}", release);
    set_step_job(
        "device",
        "ok",
        &format!("{} · Android {}", device_name, release),
    );
    Ok((device_name, sys_edition))
}

fn app_pids(adb: &str) -> Vec<String> {
    let out = shell_words(adb, &format!("pidof {}", PKG));
    let mut pids = extract_short_numbers(&out);
    if !pids.is_empty() {
        return pids;
    }
    let mut out = shell_words(adb, "ps -A");
    if out.trim().is_empty() {
        out = shell_words(adb, "ps");
    }
    for line in out.lines() {
        if line.contains(PKG) {
            if let Some(num) = line
                .split_whitespace()
                .find(|p| (2..=7).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()))
            {
                pids.push(num.to_string());
            }
        }
    }
    pids
}

/// 提取 2~7 位独立数字（pid），等价于正则 `\b\d{2,7}\b`。
fn extract_short_numbers(text: &str) -> Vec<String> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < b.len() {
        if b[i].is_ascii_digit() {
            let mut j = i;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            let len = j - i;
            let before_ok = i == 0 || !b[i - 1].is_ascii_digit();
            let after_ok = j >= b.len() || !b[j].is_ascii_digit();
            if before_ok && after_ok && (2..=7).contains(&len) {
                if let Ok(s) = std::str::from_utf8(&b[i..j]) {
                    out.push(s.to_string());
                }
            }
            i = j;
        } else {
            i += 1;
        }
    }
    out
}

fn live_pid(adb: &str, current: &str, quiet: bool) -> String {
    let pids = app_pids(adb);
    if pids.is_empty() {
        note_once_job(
            "pid:none",
            "读不到云运动进程号，日志改为按全缓冲抓取（也能取到 token，只是慢一点）",
        );
        return current.to_string();
    }
    let new_pid = pids[0].clone();
    if !current.is_empty() && new_pid != current && !quiet {
        note_job(&format!(
            "云运动进程变了（{} → {}），日志过滤跟着更新",
            current, new_pid
        ));
    }
    new_pid
}

fn read_error(r: &CmdOut) -> String {
    let text = format!("{} {}", r.out, r.err).to_ascii_lowercase();
    if text.contains("offline") || text.contains("unauthorized") || text.contains("no device") || r.code == -1 {
        return "设备连接异常（offline/unauthorized/超时）".to_string();
    }
    if text.contains("permission denied") {
        return "读取被拒：该文件属应用私有外部目录，部分系统版本需 root".to_string();
    }
    if text.contains("no such file") || text.contains("not found") || text.contains("does not exist") {
        return "文件不存在：云运动可能未安装或未启动过".to_string();
    }
    let raw = first_nonempty(&r.out, &r.err);
    take_head(&raw, 80)
}

fn step_identity(adb: &str, device_name: &str, sys_edition: &str) -> Result<Value, String> {
    let pids = app_pids(adb);
    let pid = pids.first().cloned().unwrap_or_default();

    let read_device_file = |prefix: &[&str]| -> (String, String) {
        let mut args: Vec<String> = vec![adb.to_string(), "shell".to_string()];
        args.extend(prefix.iter().map(|s| s.to_string()));
        args.push("cat".to_string());
        args.push(DEVICE_ID_PATH.to_string());
        let r = run_cmd_owned(&args, 15);
        let combined = format!("{}\n{}", r.out, r.err);
        let found = find_hex64_any(&combined).unwrap_or_default();
        let reason = read_error(&r);
        (found, reason)
    };

    let (mut uuid, mut reason) = read_device_file(&[]);
    let mut source = "phone";
    if uuid.is_empty() {
        // Android 11+ 常见：adb shell 读不到应用私有外部目录，有 root 的机器再试一次
        let (rooted, reason2) = read_device_file(&["su", "-c"]);
        if !rooted.is_empty() {
            uuid = rooted;
            source = "phone(root)";
        } else if reason == "未知错误" {
            reason = reason2;
        }
    }
    if uuid.is_empty() {
        let lines = dump_log(adb, &pid, TAIL_POLL);
        for line in &lines {
            if let Some(hit) = find_device_id_in_text(line) {
                note_job("deviceId 从调试日志的请求头里读到了");
                uuid = hit;
                source = "logcat";
                break;
            }
        }
    }
    if uuid.is_empty() {
        uuid = school::gen_device_id();
        source = "generated";
        note_job(&format!(
            "读不到真机的 deviceId（{}），本次改用本机生成的新设备 ID：{}。平台会把它当一台新设备，登录与跑步不受影响",
            reason, uuid
        ));
    }

    let label = match source {
        "phone" => "真机",
        "phone(root)" => "真机(root)",
        "logcat" => "真机(日志)",
        _ => "本机生成",
    };
    let identity = json!({
        "device_name": device_name,
        "sys_edition": sys_edition,
        "uuid": uuid,
        "pid": pid,
        "uuid_source": source,
    });
    set_partial_job(&identity);
    set_step_job(
        "identity",
        "ok",
        &format!(
            "deviceId={}… {}（{}）",
            take_head(&uuid, 12),
            device_name,
            label
        ),
    );
    if pid.is_empty() {
        note_job("云运动进程不在运行：打开 App 后再点开始，能更快抓到 token");
    }
    Ok(identity)
}

// ── 日志抓取（多档降级） ─────────────────────────────────────────────

fn dump_variants(adb: &str, pid: &str, tail: usize) -> Vec<(Vec<String>, &'static str)> {
    let a = adb.to_string();
    let tail_s = tail.to_string();
    let base = vec![
        a.clone(),
        "logcat".into(),
        "-d".into(),
        "-v".into(),
        "threadtime".into(),
        "-t".into(),
        tail_s,
    ];
    let mut variants: Vec<(Vec<String>, &'static str)> = Vec::new();
    // ① tag 过滤、不带 pid：与原 devinfo 抓法一致，最不容易被 pid 问题带偏
    let mut tag = base.clone();
    tag.extend(["-s".to_string(), LOG_TAG_FILTER.to_string()]);
    variants.push((tag, "tag（-t 截断）"));
    if !pid.is_empty() {
        let mut pid_tag = base.clone();
        pid_tag.extend([
            "--pid".to_string(),
            pid.to_string(),
            "-s".to_string(),
            LOG_TAG_FILTER.to_string(),
        ]);
        variants.push((pid_tag, "pid+tag"));
        let mut pid_only = base.clone();
        pid_only.extend(["--pid".to_string(), pid.to_string()]);
        variants.push((pid_only, "pid"));
    }
    // ③ tag 过滤、不限行数：历史 token 也不会被 -t 截掉
    variants.push((
        vec![
            a.clone(),
            "logcat".into(),
            "-d".into(),
            "-v".into(),
            "threadtime".into(),
            "-s".into(),
            LOG_TAG_FILTER.into(),
        ],
        "tag（不限行数）",
    ));
    // ④ 全缓冲兜底
    variants.push((base, "全缓冲（-t 截断）"));
    variants.push((
        vec![
            a,
            "logcat".into(),
            "-d".into(),
            "-v".into(),
            "threadtime".into(),
        ],
        "全缓冲（不限行数）",
    ));
    variants
}

fn dump_log(adb: &str, pid: &str, tail: usize) -> Vec<String> {
    for (args, label) in dump_variants(adb, pid, tail) {
        let r = run_cmd_owned(&args, 25);
        if r.code == 0 && !r.out.trim().is_empty() {
            note_once_job(
                &format!("dump:{}", label),
                &format!("日志抓取方式：{}", label),
            );
            return r.out.lines().map(|s| s.to_string()).collect();
        }
        if r.code != 0 {
            let raw = first_nonempty(&r.err, &r.out);
            note_once_job(
                &format!("dump-fail:{}", label),
                &format!("logcat（{}）不可用：{}", label, take_head(&raw, 60)),
            );
        }
    }
    Vec::new()
}

fn probe_log(adb: &str) -> (bool, u64, String) {
    let r = run_adb(adb, &["logcat", "-d", "-t", "1"], 10);
    if r.code != 0 {
        let raw = if !r.err.is_empty() {
            r.err.clone()
        } else if !r.out.is_empty() {
            r.out.clone()
        } else {
            "无输出".to_string()
        };
        let err = take_head(&raw, 120);
        note_once_job(
            "probe:log",
            &format!("这台机器的日志读不到（{}），主要靠 App 文件/私有目录", err),
        );
        return (false, 0, err);
    }
    let g = run_adb(adb, &["logcat", "-g"], 10).out;
    let main_kb = parse_main_kb(&g).unwrap_or(0);
    if main_kb > 0 {
        if main_kb < 512 {
            note_once_job(
                "probe:small",
                &format!(
                    "日志主缓冲只有 {} KB，token 可能刚打印就被刷掉（所以这里用流式抓，不靠回头翻缓冲）",
                    main_kb
                ),
            );
        } else {
            note_once_job("probe:size", &format!("日志主缓冲 {} KB", main_kb));
        }
    }
    (true, main_kb, String::new())
}

fn parse_main_kb(g: &str) -> Option<u64> {
    for line in g.lines() {
        let lower = line.to_ascii_lowercase();
        if !lower.contains("main:") {
            continue;
        }
        let lb = lower.as_bytes();
        let marker = b"ring buffer is";
        let Some(pos) = find_sub(lb, marker) else {
            continue;
        };
        let b = line.as_bytes();
        let mut p = pos + marker.len();
        while p < b.len() && !b[p].is_ascii_digit() {
            p += 1;
        }
        let start = p;
        while p < b.len() && (b[p].is_ascii_digit() || b[p] == b'.') {
            p += 1;
        }
        let Ok(num_text) = std::str::from_utf8(&b[start..p]) else {
            continue;
        };
        let Ok(num) = num_text.parse::<f64>() else {
            continue;
        };
        while p < b.len() && (b[p] == b' ' || b[p] == b'\t') {
            p += 1;
        }
        let unit_start = p;
        while p < b.len() && b[p].is_ascii_alphabetic() {
            p += 1;
        }
        let Ok(unit_text) = std::str::from_utf8(&b[unit_start..p]) else {
            continue;
        };
        let kb = match unit_text.to_ascii_lowercase().as_str() {
            "kib" => num,
            "mib" => num * 1024.0,
            "b" => (num / 1024.0).floor().max(1.0),
            _ => continue,
        };
        return Some(kb.max(0.0) as u64);
    }
    None
}

// ── 只读校验：/login/getStudentInfo 能拿到学生信息说明 token 还活着 ────

fn verify_token(school_code: &str, identity: &Value, token: &str) -> Result<bool, ()> {
    let code = school_code.trim();
    let uuid = identity.get("uuid").and_then(|v| v.as_str()).unwrap_or("");
    let device_name = identity.get("device_name").and_then(|v| v.as_str()).unwrap_or("");
    if code.is_empty() || token.is_empty() || uuid.is_empty() || device_name.is_empty() {
        return Err(());
    }
    let school_url = match school::resolve_school_url(code) {
        Ok(u) => u,
        Err(e) => {
            log_warn!("[takeover] 校验前取学校地址失败：{}", e.detail);
            return Err(());
        }
    };
    let url = upstream::endpoint(&school_url, "/login/getStudentInfo");
    let Some(content) = upstream::creat_request_once(&url, b"", uuid, device_name, token) else {
        return Err(());
    };
    let Some(obj) = content.as_object() else {
        return Err(());
    };
    let status_code = obj.get("code").and_then(|v| v.as_i64());
    if status_code != Some(200) {
        let msg = obj.get("msg").cloned().unwrap_or(json!(""));
        log_info!(
            "[takeover] token 校验不通过（code={:?} msg={} url={} token={}…{} uuid={}… device={}）",
            status_code,
            msg,
            url,
            take_head(token, 6),
            take_tail(token, 4),
            take_head(uuid, 8),
            device_name
        );
        return Ok(false);
    }
    let data = obj.get("data").cloned().unwrap_or(json!({}));
    let nonempty = |key: &str| -> bool {
        data.get(key)
            .and_then(|v| v.as_str())
            .map(|s| !s.is_empty())
            .unwrap_or(false)
    };
    let ok = nonempty("realName") || nonempty("userName");
    log_info!("[takeover] token 校验 {}（{}）", if ok { "通过" } else { "不通过" }, code);
    Ok(ok)
}

fn try_candidate(
    token: &str,
    when: &str,
    extra: &str,
    school_code: &str,
    identity: &Value,
    rejected: &mut Vec<String>,
) -> Option<String> {
    note_once_job(
        "verify:start",
        &format!("拿到一条候选 token（{}），正在用只读接口确认它还有效…", when),
    );
    let verdict = verify_token(school_code, identity, token);
    if verdict == Ok(false) {
        note_job(&format!(
            "候选 token（{}…，{}）已被上游判为失效，继续找下一个",
            take_head(token, 6),
            when
        ));
        if !rejected.iter().any(|t| t == token) {
            rejected.push(token.to_string());
        }
        return None;
    }
    let mut tags: Vec<&str> = Vec::new();
    if !extra.is_empty() {
        tags.push(extra);
    }
    if verdict == Ok(true) {
        tags.push("已校验可用");
    }
    Some(accept_token(token, when, &tags))
}

fn accept_token(token: &str, when: &str, tags: &[&str]) -> String {
    log_info!(
        "[takeover] 收下 token（{}…{}，来源={}，{}）",
        take_head(token, 6),
        take_tail(token, 4),
        when,
        if tags.is_empty() {
            "未校验".to_string()
        } else {
            tags.join("、")
        }
    );
    let mut detail = format!(
        "{}…{}（共 {} 字符",
        take_head(token, 6),
        take_tail(token, 4),
        token.len()
    );
    if !when.is_empty() {
        detail.push_str(&format!("，{}", when));
    }
    if !tags.is_empty() {
        detail.push_str(&format!("，{}", tags.join("、")));
    }
    detail.push('）');
    set_step_job("token", "ok", &detail);
    token.to_string()
}

// ── App 文件 / 私有目录兜底 ──────────────────────────────────────────

fn has_name_hint(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "token", "login", "sess", "user", "account", "sys", "cfg", "pref", "credential",
        "campus", "access",
    ]
    .iter()
        .any(|k| lower.contains(k))
}

#[derive(Clone)]
struct FileCand {
    name: String,
    size: u64,
    mtime: Option<String>,
    hint: bool,
}

fn file_candidates(adb: &str) -> Vec<FileCand> {
    let listing = sh(adb, &format!("ls -la {}", FILES_DIR), 10);
    if listing.trim().is_empty() {
        return Vec::new();
    }
    let mut out: Vec<FileCand> = Vec::new();
    for raw in listing.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("total") {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 4 {
            continue;
        }
        let name = parts[parts.len() - 1];
        if name == "." || name == ".." || name == ".sys_device_id" || name.ends_with(':') {
            continue;
        }
        if parts[0].starts_with('d') {
            continue;
        }
        if name.contains('\'') || name.contains('"') || name.contains(' ') {
            continue;
        }
        let size = parts
            .get(4)
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let mut mtime = None;
        if parts.len() >= 6 {
            let d = parts[parts.len() - 3];
            let t = parts[parts.len() - 2];
            let db = d.as_bytes();
            let tb = t.as_bytes();
            if d.len() == 10
                && t.len() == 5
                && db[4] == b'-'
                && db[7] == b'-'
                && tb[2] == b':'
            {
                mtime = Some(format!("{} {}", d, t));
            }
        }
        let hint = has_name_hint(name);
        out.push(FileCand { name: name.to_string(), size, mtime, hint });
    }
    out.sort_by(|a, b| {
        b.hint
            .cmp(&a.hint)
            .then_with(|| b.mtime.cmp(&a.mtime))
    });
    out
}

fn scan_files_for_token(
    adb: &str,
    school_code: &str,
    identity: &Value,
    rejected: &mut Vec<String>,
) -> Option<String> {
    let cands = file_candidates(adb);
    if cands.is_empty() {
        return None;
    }
    let names: Vec<String> = cands.iter().take(10).map(|c| c.name.clone()).collect();
    note_once_job(
        "files:list",
        &format!(
            "App 文件目录里有：{}{}",
            names.join("、"),
            if cands.len() > 10 { "…" } else { "" }
        ),
    );
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut verifies = 0usize;
    for cand in cands.iter().take(8) {
        if Instant::now() > deadline {
            note_once_job("files:slow", "翻文件花的时间有点久，先停下，改等日志现打");
            break;
        }
        if cand.size as usize > MAX_CAT_BYTES {
            continue;
        }
        let path = format!("{}/{}", FILES_DIR, cand.name);
        let text = sh(adb, &format!("cat '{}'", path), 8);
        if text.is_empty() || text.len() > MAX_CAT_BYTES {
            continue;
        }
        let Some(token) = find_token_in_text(&text) else {
            continue;
        };
        if rejected.iter().any(|t| t == &token) {
            continue;
        }
        let when = format!(
            "App 文件 {}（{}改过）",
            cand.name,
            cand.mtime.clone().unwrap_or_else(|| "时间未知".to_string())
        );
        let verdict = verify_token(school_code, identity, &token);
        if verdict == Ok(false) {
            note_job(&format!("{}里的 token 已被上游判为失效，继续找下一个文件", when));
            rejected.push(token);
            verifies += 1;
            if verifies >= 5 {
                break;
            }
            continue;
        }
        let tags = if verdict == Ok(true) {
            "已校验可用"
        } else {
            "未校验，可能已过期"
        };
        note_job(&format!("token 来自 {}，{}", when, tags));
        return Some(accept_token(&token, &when, &[tags]));
    }
    None
}

fn scan_private_storage(
    adb: &str,
    school_code: &str,
    identity: &Value,
    rejected: &mut Vec<String>,
) -> Option<String> {
    let targets = [
        (format!("{}/shared_prefs", PRIVATE_DIR), 16usize),
        (format!("{}/files", PRIVATE_DIR), 6usize),
    ];
    let budget = Instant::now() + Duration::from_secs(12);
    let mut scanned = 0usize;
    let mut any_listed = false;
    for how in ["root", "run-as"] {
        if Instant::now() > budget {
            break;
        }
        // 按目录分别排序、分别限流：shared_prefs 才是 token/login 状态的落脚点，
        // 不能被 files 目录下几十个广告 SDK 缓存文件挤掉名额。
        let mut ordered: Vec<String> = Vec::new();
        for (target, limit) in &targets {
            let cmd = if how == "root" {
                format!("su -c 'ls {}'", target)
            } else {
                format!("run-as {} ls {}", PKG, target)
            };
            let out = sh(adb, &cmd, 10);
            let lower = out.to_ascii_lowercase();
            if out.is_empty() || lower.contains("denied") || lower.contains("not found") {
                continue;
            }
            any_listed = true;
            let mut names: Vec<String> = Vec::new();
            for line in out.lines() {
                let name = line.trim();
                if name.is_empty() || name == "." || name == ".." || name.ends_with(':') {
                    continue;
                }
                if name.contains(' ') || name.contains('/') || name.contains('\'') {
                    continue;
                }
                names.push(format!("{}/{}", target, name));
            }
            names.sort_by(|a, b| {
                let an = a.rsplit('/').next().unwrap_or(a);
                let bn = b.rsplit('/').next().unwrap_or(b);
                has_name_hint(bn)
                    .cmp(&has_name_hint(an))
                    .then_with(|| a.cmp(b))
            });
            names.truncate(*limit);
            ordered.extend(names);
        }
        if ordered.is_empty() {
            continue;
        }
        note_once_job(
            &format!("priv:{}", how),
            &format!("用 {} 读到了 App 私有目录（待查 {} 个文件）", how, ordered.len()),
        );
        for path in &ordered {
            if Instant::now() > budget {
                break;
            }
            let cmd = if how == "root" {
                format!("su -c 'cat {}'", path)
            } else {
                format!("run-as {} cat {}", PKG, path)
            };
            let text = sh(adb, &cmd, 8);
            if text.is_empty() {
                continue;
            }
            scanned += 1;
            if text.len() > MAX_CAT_BYTES * 4 {
                continue;
            }
            // 单个 SharedPreferences XML 可能很大，只做文本搜索，不要求整份 <=64KB
            let Some(token) = find_token_in_text(&text) else {
                continue;
            };
            if rejected.iter().any(|t| t == &token) {
                continue;
            }
            let short_path = path.rsplit("/data/data/").next().unwrap_or(path);
            let when = format!("{} 的 {}", how, short_path);
            let verdict = verify_token(school_code, identity, &token);
            if verdict == Ok(false) {
                note_job(&format!("{} 里的 token 已被上游判为失效", when));
                rejected.push(token);
                continue;
            }
            let tags = if verdict == Ok(true) {
                "已校验可用"
            } else {
                "未校验，可能已过期"
            };
            note_job(&format!("token 来自 App 私有目录 {}，{}", when, tags));
            return Some(accept_token(&token, &when, &[tags]));
        }
    }
    if any_listed {
        note_once_job(
            "priv:none",
            &format!(
                "App 私有目录里没找到可用的 token（已扫描 {} 个文件），继续等日志现打",
                scanned
            ),
        );
    } else {
        note_once_job(
            "priv:none",
            "读不到 App 私有目录（没 root、也不是 debuggable 包），这条兜底路走不通",
        );
    }
    None
}

// ── 按包名扫描：兼容包名不是默认 com.yunzhi.tiyu 的学校定制版 ───────────

const PKG_HINTS: [&str; 4] = ["yunzhi", "tiyu", "sport", "run"];

fn list_app_packages(adb: &str, keyword: &str) -> Vec<String> {
    let parse = |out: &str| -> Vec<String> {
        out.lines()
            .filter_map(|line| {
                let rest = line.trim().strip_prefix("package:")?;
                let name = rest.split(':').next().unwrap_or("").trim();
                if name.is_empty() { None } else { Some(name.to_string()) }
            })
            .collect()
    };
    let mut packages = parse(&sh(adb, "pm list packages -3", 15));
    if packages.is_empty() {
        packages = parse(&sh(adb, "pm list packages", 15));
    }
    if packages.is_empty() {
        return Vec::new();
    }
    let hints: Vec<String> = if keyword.trim().is_empty() {
        PKG_HINTS.iter().map(|s| s.to_string()).collect()
    } else {
        vec![keyword.trim().to_lowercase()]
    };
    let mut hits: Vec<String> = packages
        .into_iter()
        .filter(|name| {
            let lower = name.to_lowercase();
            hints.iter().any(|h| lower.contains(h.as_str()))
        })
        .collect();
    // 稳定排序：已知包名优先，其次短的（短包名更像主包）
    hits.sort_by(|a, b| {
        (a.as_str() != PKG, a.len(), a.as_str()).cmp(&(b.as_str() != PKG, b.len(), b.as_str()))
    });
    hits.dedup();
    hits
}

fn scan_package_tokens(
    adb: &str,
    pkg: &str,
    school_code: &str,
    identity: &Value,
    rejected: &mut Vec<String>,
) -> Option<String> {
    let pkg = {
        let p = pkg.trim();
        if p.is_empty() { PKG } else { p }
    };
    let modes = [
        (
            "extern",
            format!("ls -1 /sdcard/Android/data/{pkg}/files"),
            format!("cat '/sdcard/Android/data/{pkg}/files/{{name}}'"),
        ),
        (
            "run-as",
            format!("run-as {pkg} ls /data/data/{pkg}/shared_prefs"),
            format!("run-as {pkg} cat /data/data/{pkg}/shared_prefs/{{name}}"),
        ),
        (
            "root",
            format!("su -c 'ls /data/data/{pkg}/shared_prefs'"),
            format!("su -c 'cat /data/data/{pkg}/shared_prefs/{{name}}'"),
        ),
    ];
    let mut sources: Vec<(String, String)> = Vec::new();
    for (how, listing_cmd, cat_tpl) in modes {
        let out = sh(adb, &listing_cmd, 15);
        let lower = out.to_lowercase();
        if out.is_empty() || lower.contains("denied") || lower.contains("not found") {
            continue;
        }
        let mut names: Vec<String> = Vec::new();
        for line in out.lines() {
            let name = line.trim();
            if name.is_empty() || name == "." || name == ".." || name.ends_with(':') {
                continue;
            }
            if name.contains(' ') || name.contains("No such file") {
                continue;
            }
            names.push(name.to_string());
        }
        if names.is_empty() {
            continue;
        }
        note_once_job(
            &format!("pkg:{how}:{pkg}"),
            &format!("{how} 能读 {pkg} 的 {} 个文件", names.len()),
        );
        names.sort_by(|a, b| {
            (!has_name_hint(a), a.as_str()).cmp(&(!has_name_hint(b), b.as_str()))
        });
        for name in names.iter().take(12) {
            let cat_cmd = cat_tpl.replace("{name}", name);
            let text = sh(adb, &cat_cmd, 15);
            if text.is_empty() || text.len() > MAX_CAT_BYTES {
                continue;
            }
            if let Some(token) = find_token_in_text(&text) {
                sources.push((token, format!("{how}:{pkg}/{name}")));
            }
        }
    }
    let mut seen: Vec<String> = Vec::new();
    for (token, source) in sources {
        if seen.iter().any(|t| t == &token) {
            continue;
        }
        seen.push(token.clone());
        let verdict = verify_token(school_code, identity, &token);
        if verdict == Ok(false) {
            note_job(&format!("{source} 里的 token 已被上游判为失效"));
            continue;
        }
        let tags: &[&str] = if verdict == Ok(true) {
            &["已校验可用"]
        } else {
            &["未校验，可能已过期"]
        };
        note_job(&format!("按包名找到 token：{source}（{}）", tags[0]));
        if rejected.iter().any(|t| t == &token) {
            continue;
        }
        return Some(accept_token(&token, &source, tags));
    }
    note_once_job(
        &format!("pkg:miss:{pkg}"),
        &format!("按包名 {pkg} 没读到能用的 token（外部目录/run-as/root 都试过了）"),
    );
    None
}

// ── 流式 logcat：小缓冲 / 刷屏快时，轮询容易正好错过那一行 ─────────────

fn stream_stage(
    args: &[String],
    stage_name: &str,
    deadline: Instant,
    cancel: &AtomicBool,
    school_code: &str,
    identity: &Value,
    rejected: &mut Vec<String>,
) -> Option<String> {
    let mut cmd = Command::new(&args[0]);
    cmd.args(&args[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            note_once_job(
                &format!("stream:spawn:{}", stage_name),
                &format!("流式抓日志起不来（{}），改用轮询", e),
            );
            return None;
        }
    };
    let stdout = child.stdout.take();
    let (tx, rx) = mpsc::channel::<Option<String>>();
    std::thread::spawn(move || {
        if let Some(stream) = stdout {
            let mut reader = BufReader::new(stream);
            let mut buf: Vec<u8> = Vec::new();
            loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf) {
                    Ok(0) => break,
                    Ok(_) => {
                        let line = String::from_utf8_lossy(&buf)
                            .trim_end_matches(|c| c == '\n' || c == '\r')
                            .to_string();
                        if tx.send(Some(line)).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        }
        let _ = tx.send(None);
    });

    let mut start = Instant::now();
    let mut got_any = false;
    let mut result: Option<String> = None;
    let mut ended = false;
    loop {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let wait = Duration::from_millis(400).min(deadline.saturating_duration_since(now));
        match rx.recv_timeout(wait) {
            Ok(Some(line)) => {
                if !got_any {
                    got_any = true;
                    start = Instant::now();
                }
                let Some(tok) = find_keyed_token_in_line(&line) else {
                    continue;
                };
                if rejected.iter().any(|t| t == &tok) {
                    continue;
                }
                match verify_token(school_code, identity, &tok) {
                    Ok(false) => {
                        note_job(&format!(
                            "流式日志里的 token（{}…）已被上游判为失效，继续等新的",
                            take_head(&tok, 6)
                        ));
                        rejected.push(tok);
                    }
                    verdict => {
                        note_once_job("stream:hit", "token 是从流式日志里当场抓到的");
                        let tags = if verdict == Ok(true) {
                            vec!["已校验可用"]
                        } else {
                            vec![]
                        };
                        result = Some(accept_token(&tok, "流式日志", &tags));
                        break;
                    }
                }
            }
            Ok(None) => {
                ended = true;
                break;
            }
            Err(RecvTimeoutError::Timeout) => {
                // 这一档 8 秒一行都没来，说明过滤条件不对，换下一档
                if !got_any && start.elapsed() >= Duration::from_secs(8) {
                    if stage_name == "tag" {
                        note_once_job("stream:notag", "只跟 snow 这个 tag 没等到输出，改成跟全缓冲再试");
                    }
                    break;
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                ended = true;
                break;
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    if result.is_none() && ended {
        note_once_job(
            &format!("stream:end:{}", stage_name),
            "流式日志中断（adb 退出），改用轮询",
        );
    }
    result
}

fn stream_token(
    adb: &str,
    pid: &str,
    deadline: Instant,
    cancel: &AtomicBool,
    school_code: &str,
    identity: &Value,
    rejected: &mut Vec<String>,
) -> Option<String> {
    let a = adb.to_string();
    let pid_args: Vec<String> = if pid.is_empty() {
        Vec::new()
    } else {
        vec!["--pid".to_string(), pid.to_string()]
    };
    let mut tag_args = vec![
        a.clone(),
        "logcat".into(),
        "-v".into(),
        "threadtime".into(),
        "-s".into(),
        LOG_TAG_FILTER.to_string(),
    ];
    tag_args.extend(pid_args.clone());
    let mut all_args = vec![
        a,
        "logcat".into(),
        "-v".into(),
        "threadtime".into(),
        "-b".into(),
        "all".into(),
    ];
    all_args.extend(pid_args);
    for (args, name) in [(tag_args, "tag"), (all_args, "all")] {
        if cancel.load(Ordering::Relaxed) || Instant::now() >= deadline {
            break;
        }
        if let Some(tok) = stream_stage(&args, name, deadline, cancel, school_code, identity, rejected) {
            return Some(tok);
        }
    }
    None
}

// ── 提取 token 主流程 ────────────────────────────────────────────────

fn step_token(
    adb: &str,
    identity: &Value,
    clear_log: bool,
    school_code: &str,
    cancel: &AtomicBool,
) -> Result<String, String> {
    let initial_pid = identity.get("pid").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let mut pid = live_pid(adb, &initial_pid, true);
    let probe = probe_log(adb);

    // ① 先扫现有缓冲：App 已经是登录态时不会重新打印 token，旧的那条照样可能是有效会话
    let pre_lines = dump_log(adb, &pid, TAIL_PRE);
    let pre = scan_lines(&pre_lines);
    let pre_existed = pre.is_some();
    let mut rejected: Vec<String> = Vec::new();
    let mut stale: Option<Hit> = None;

    if let Some(hit) = &pre {
        if hit.fresh || hit.tail {
            let when = age_text(hit.age);
            let extra = if hit.fresh { "" } else { "可能是旧会话" };
            if let Some(tok) = try_candidate(&hit.token, &when, extra, school_code, identity, &mut rejected) {
                return Ok(tok);
            }
        } else {
            stale = Some(hit.clone());
        }
    }

    // ② 日志里没有（或已失效）就翻 App 自己的文件目录：外部目录 + 私有目录（root/run-as）
    note_job("日志里暂时没有可用 token，正在翻 App 的文件目录…");
    if let Some(tok) = scan_files_for_token(adb, school_code, identity, &mut rejected) {
        return Ok(tok);
    }
    if let Some(tok) = scan_private_storage(adb, school_code, identity, &mut rejected) {
        return Ok(tok);
    }

    // ②b 按包名再扫一遍（外部目录 / run-as / root），兼容包名不是默认那个的学校定制版
    let mut other_pkgs: Vec<String> = Vec::new();
    for p in list_app_packages(adb, "") {
        if p != PKG && !other_pkgs.contains(&p) {
            other_pkgs.push(p);
            if other_pkgs.len() >= 2 {
                break;
            }
        }
    }
    for pkg in &other_pkgs {
        if let Some(tok) = scan_package_tokens(adb, pkg, school_code, identity, &mut rejected) {
            return Ok(tok);
        }
    }

    if clear_log {
        let _ = run_adb(adb, &["logcat", "-c"], 10);
        note_job(if pre_existed {
            "已清空设备日志缓冲（清空前已扫过一遍现有日志）"
        } else {
            "已清空设备日志缓冲"
        });
    }
    if let Some(hit) = &pre {
        if rejected.is_empty() {
            note_job(&format!(
                "现有日志里的 token 是{}的，可能已过期，先等新的",
                age_text(hit.age)
            ));
        }
    }
    note_job(&format!(
        "请在手机上打开云运动并重新登录一次（已登录状态不会重新打印 token）；最长等 {} 秒",
        TOKEN_WAIT_S
    ));
    let deadline = Instant::now() + Duration::from_secs(TOKEN_WAIT_S);

    // ③ 先上流式：缓冲小/刷屏快时，轮询很容易正好错过那一行
    if let Some(tok) = stream_token(adb, &pid, deadline, cancel, school_code, identity, &mut rejected) {
        return Ok(tok);
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(String::new());
    }

    // ④ 剩下的时间用轮询兜底（流式起不来/中断时，这里就是主路径）
    let mut polls = 0usize;
    while Instant::now() < deadline {
        if sleep_cancel(Duration::from_millis(3000), cancel) {
            return Err(String::new());
        }
        polls += 1;
        pid = live_pid(adb, &pid, false);
        let lines = dump_log(adb, &pid, TAIL_POLL);
        if let Some(hit) = scan_lines(&lines) {
            if rejected.iter().any(|t| t == &hit.token) {
                // 同一条已经判过失效，别再三番五次打校验接口
            } else if hit.fresh || hit.tail {
                let when = age_text(hit.age);
                let extra = if hit.fresh { "" } else { "可能是旧会话" };
                if let Some(tok) =
                    try_candidate(&hit.token, &when, extra, school_code, identity, &mut rejected)
                {
                    return Ok(tok);
                }
            } else {
                stale = Some(hit);
            }
        }
        if polls % 10 == 0 {
            if let Some(tok) = scan_files_for_token(adb, school_code, identity, &mut rejected) {
                return Ok(tok);
            }
            if let Some(tok) = scan_private_storage(adb, school_code, identity, &mut rejected) {
                return Ok(tok);
            }
        }
    }

    // ⑤ 兜底：只交出"没被上游否掉"的旧候选，绝不把已知失效的 token 塞给用户
    if let Some(st) = &stale {
        if !rejected.iter().any(|t| t == &st.token) {
            if let Some(tok) = try_candidate(
                &st.token,
                &age_text(st.age),
                "旧会话",
                school_code,
                identity,
                &mut rejected,
            ) {
                return Ok(tok);
            }
        }
    }

    // 失败诊断：把可用的线索都写清楚
    let diag = vec![
        format!(
            "日志可读={}{}",
            if probe.0 { "是" } else { "否" },
            if probe.2.is_empty() {
                String::new()
            } else {
                format!("（{}）", probe.2)
            }
        ),
        if probe.1 > 0 {
            format!("主缓冲={}KB", probe.1)
        } else {
            "主缓冲=未知".to_string()
        },
        "App 文件目录已翻".to_string(),
        "私有目录需 root/run-as".to_string(),
    ];
    let candidate = stale
        .as_ref()
        .map(|s| s.token.clone())
        .or_else(|| rejected.first().cloned())
        .unwrap_or_default();
    let mut extra_hint = String::new();
    if !candidate.is_empty() {
        set_partial_token_candidate(&candidate);
        extra_hint = format!(
            "抓到过一条 token（{}…{}），但上游校验说它已失效；已放进「手动填 token」，要的话可直接用。",
            take_head(&candidate, 6),
            take_tail(&candidate, 4)
        );
    }
    Err(format!(
        "没读到能用的 token。诊断：{}。常见原因：①云运动本来就是登录状态，打开不会重新打印；②这版 App 在发布包里关掉了日志；③系统省电策略挡了日志/后台。{}可以在下面的「手动填 token」里自己粘一个（抓包/别的工具拿到的都行，会先校验一遍），设备身份已经读到了",
        diag.join("；"),
        extra_hint
    ))
}

/// 可取消的等待：返回 true 表示被取消。
fn sleep_cancel(total: Duration, cancel: &AtomicBool) -> bool {
    let deadline = Instant::now() + total;
    while Instant::now() < deadline {
        if cancel.load(Ordering::Relaxed) {
            return true;
        }
        let remain = deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(remain.min(Duration::from_millis(100)));
    }
    cancel.load(Ordering::Relaxed)
}

// ── 手动 token / adb 下载 ───────────────────────────────────────────

pub fn manual_token(token: &str, school_code: &str) -> Value {
    let text = token.trim().trim_matches(|c| c == '"' || c == '\'').to_string();
    let (snap, base, running) = {
        let guard = job_cell().lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            None => {
                return json!({
                    "status": "idle", "steps": [], "log": [], "result": null,
                    "error": "还没有开始过一次检测", "partial": {},
                    "manual_error": "还没有开始过一次检测",
                });
            }
            Some(j) => (
                j.snapshot(),
                j.partial.clone().unwrap_or(json!({})),
                j.status == "running",
            ),
        }
    };
    let mut snap = snap;
    if running {
        snap["manual_error"] = json!("检测还在跑：先点「取消」（或等它结束）再手动填 token");
        return snap;
    }
    if !is_uuid_shape(&text) {
        snap["manual_error"] = json!("token 应形如 3f2a9c41-8b7d-4e56-9a10-6c3d8e5f7b21（8-4-4-4-12 的十六进制）");
        return snap;
    }
    if base.get("uuid").and_then(|v| v.as_str()).map(|s| s.is_empty()).unwrap_or(true) {
        snap["manual_error"] = json!("还没读到设备身份：请先点「开始检测」，走到第 3 步再手动填 token");
        return snap;
    }
    let verdict = verify_token(school_code, &base, &text);
    if verdict == Ok(false) {
        let mut s = snapshot_or_idle();
        s["manual_error"] = json!("这个 token 上游不认（多半已经过期），换一个再试");
        return s;
    }
    let mut guard = job_cell().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(j) = guard.as_mut() {
        j.note(&format!(
            "使用手动填写的 token{}",
            if verdict == Ok(true) {
                "（已校验可用）"
            } else {
                "（没联网校验，登录失败就换一个）"
            }
        ));
        let mut result = base.clone();
        result["token"] = json!(text);
        j.result = Some(result);
        j.status = "done".into();
        j.error.clear();
        return j.snapshot();
    }
    snap
}

/// 下载 Google 官方 platform-tools 并解压到数据目录，供 locate_adb 兜底发现。
pub fn install_adb() -> Value {
    if let Some(path) = locate_adb_inner() {
        return json!({"ok": true, "path": path, "message": "adb 已存在"});
    }
    let root = paths::app_data_root();
    let tmp = std::env::temp_dir().join(format!("platform-tools-{}.zip", std::process::id()));
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(120))
        .build();
    let resp = match agent.get(PLAT_URL).call() {
        Ok(r) => r,
        Err(e) => {
            return json!({"ok": false, "path": "", "message": format!("adb 安装失败：{}", e)});
        }
    };
    let mut reader = resp.into_reader();
    let mut buf = Vec::new();
    if let Err(e) = reader.read_to_end(&mut buf) {
        let _ = fs::remove_file(&tmp);
        return json!({"ok": false, "path": "", "message": format!("adb 安装失败：{}", e)});
    }
    if let Err(e) = fs::write(&tmp, &buf) {
        let _ = fs::remove_file(&tmp);
        return json!({"ok": false, "path": "", "message": format!("adb 安装失败：{}", e)});
    }
    // Windows 10+ 自带 bsdtar，可直接解压 zip
    let mut cmd = Command::new("tar");
    cmd.args(["-xf", &tmp.to_string_lossy(), "-C", &root.to_string_lossy()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let status = cmd.output();
    let _ = fs::remove_file(&tmp);
    match status {
        Ok(out) if out.status.success() => {
            let path = root.join("platform-tools").join("adb.exe");
            if path.is_file() {
                json!({"ok": true, "path": path.to_string_lossy(), "message": "adb 安装完成"})
            } else {
                json!({"ok": false, "path": "", "message": "adb 安装失败：解压后未找到 adb.exe"})
            }
        }
        Ok(out) => json!({
            "ok": false,
            "path": "",
            "message": format!("adb 安装失败：{}", take_head(String::from_utf8_lossy(&out.stderr).trim(), 200))
        }),
        Err(e) => json!({"ok": false, "path": "", "message": format!("adb 安装失败：{}", e)}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: &str = "11111111-2222-3333-4444-555555555555";
    const JUNK: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

    #[test]
    fn keyed_token_formats() {
        assert_eq!(
            find_keyed_token_in_line(&format!("{{\"token\":\"{}\"}}", T)).as_deref(),
            Some(T)
        );
        assert_eq!(
            find_keyed_token_in_line(&format!("token: {}", T)).as_deref(),
            Some(T)
        );
        assert_eq!(
            find_keyed_token_in_line(&format!("POST /x?token={} HTTP/1.1", T)).as_deref(),
            Some(T)
        );
        assert_eq!(
            find_keyed_token_in_line(&format!("TOKEN={}", T.to_uppercase())).as_deref(),
            Some(T.to_uppercase().as_str())
        );
    }

    #[test]
    fn xml_access_token_pref_is_recognized() {
        let xml = format!(
            "<?xml version='1.0' encoding='utf-8' standalone='yes' ?>\n<map>\n    <string name=\"ACCOUNT\">x</string>\n    <string name=\"ACCESS_TOKEN\">{}</string>\n    <string name=\"USERID\">y</string>\n</map>",
            T
        );
        assert_eq!(find_keyed_token_in_line(&format!("<string name=\"ACCESS_TOKEN\">{}</string>", T)).as_deref(), Some(T));
        assert_eq!(find_token_in_text(&xml).as_deref(), Some(T));
    }

    #[test]
    fn bare_and_unrelated_uuids_are_not_log_tokens() {
        // 系统日志里的 reqId / 非 UUID 的 token 值不能当候选
        assert_eq!(find_keyed_token_in_line(&format!("reqId={}, costMs=1", JUNK)), None);
        assert_eq!(find_keyed_token_in_line("sending pkt opcode 0x1001006 token 0x11b06000"), None);
        assert_eq!(find_keyed_token_in_line(&format!("token={{\"id\":\"{}\"}}", JUNK)), None);
        // 文件兜底仍认裸 UUID，但跳过明显的请求号
        assert_eq!(find_token_in_text(T).as_deref(), Some(T));
        assert_eq!(find_token_in_text(&format!("reqId={}", JUNK)), None);
    }

    #[test]
    fn scan_lines_ignores_trailing_system_uuid() {
        let lines = vec![
            format!("12-24 12:00:00.000 123 456 I snow : login ok, {{\"token\":\"{}\"}}", T),
            format!("12-24 12:00:01.000 5539 22317 I DRS_LOG: reqId={}, costMs=1", JUNK),
        ];
        let hit = scan_lines(&lines).expect("应有命中");
        assert_eq!(hit.token, T);
        assert!(hit.tail);
    }
}
