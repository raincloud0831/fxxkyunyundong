use std::env;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tao::event_loop::EventLoopProxy;

use crate::UserEvent;

/// 单文件发行：业务 sidecar 在编译期内嵌，运行时按内容摘要释放到数据目录。
static EMBEDDED_BACKEND: &[u8] = include_bytes!("../embedded/fxxkyunyundong-backend.exe");

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in bytes {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

pub fn app_data_root() -> PathBuf {
    if let Ok(raw) = env::var("FXXK_DATA_DIR") {
        if !raw.trim().is_empty() {
            return PathBuf::from(raw);
        }
    }
    // 便携模式：与 Python 版目录结构一致，data/ 与 logs/ 位于 EXE 所在目录。
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.to_path_buf();
        }
    }
    PathBuf::from(".")
}

fn ensure_embedded_backend() -> Result<PathBuf, String> {
    let runtime = app_data_root().join("data").join("runtime");
    fs::create_dir_all(&runtime)
        .map_err(|e| format!("无法创建运行时目录 {}：{e}", runtime.display()))?;
    let digest = fnv1a64(EMBEDDED_BACKEND);
    let target = runtime.join(format!("fxxkyunyundong-backend-{digest:016x}.exe"));
    if let Ok(meta) = fs::metadata(&target) {
        if meta.len() == EMBEDDED_BACKEND.len() as u64 {
            if let Ok(existing) = fs::read(&target) {
                if fnv1a64(&existing) == digest {
                    return Ok(target);
                }
            }
        }
    }
    let tmp = runtime.join(format!(
        "fxxkyunyundong-backend-{digest:016x}.{}.tmp",
        std::process::id()
    ));
    fs::write(&tmp, EMBEDDED_BACKEND)
        .map_err(|e| format!("释放内置业务后端失败 {}：{e}", tmp.display()))?;
    let _ = fs::remove_file(&target);
    if let Err(rename_err) = fs::rename(&tmp, &target) {
        fs::copy(&tmp, &target)
            .map_err(|copy_err| format!("释放内置业务后端失败：{rename_err} / {copy_err}"))?;
        let _ = fs::remove_file(&tmp);
    }
    Ok(target)
}

fn backend_command() -> Result<(PathBuf, Vec<String>), String> {
    if let Ok(exe) = env::var("FXXK_BACKEND_EXE") {
        let path = PathBuf::from(exe);
        if path.is_file() {
            return Ok((path, Vec::new()));
        }
    }
    Ok((ensure_embedded_backend()?, Vec::new()))
}

pub struct Backend {
    tx: Sender<Option<Value>>,
    child: Arc<Mutex<Option<Child>>>,
    pub activated: Arc<AtomicBool>,
}

impl Backend {
    pub fn start(proxy: EventLoopProxy<UserEvent>) -> Result<Self, String> {
        let (program, args) = backend_command()?;
        let app_root = app_data_root();
        let logs = app_root.join("logs");
        let _ = fs::create_dir_all(&logs);
        let log_path = logs.join("rust-backend.log");
        let log_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .map_err(|e| format!("无法创建后端日志 {}：{e}", log_path.display()))?;
        let log_file_err = log_file
            .try_clone()
            .map_err(|e| format!("无法克隆日志文件句柄：{e}"))?;

        let build = |file_err: std::fs::File| {
            let mut cmd = Command::new(&program);
            cmd.args(&args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .env("FXXK_DATA_DIR", &app_root)
                .env("PYTHONUTF8", "1")
                .env("PYTHONUNBUFFERED", "1")
                .env("PYTHONIOENCODING", "utf-8");
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
            }
            let _ = file_err;
            cmd
        };

        let mut command = build(log_file_err);
        let mut child = command
            .spawn()
            .map_err(|e| format!("无法启动业务后端 {}：{e}", program.display()))?;
        let stdin = child.stdin.take().ok_or("后端 stdin 不可用")?;
        let stdout = child.stdout.take().ok_or("后端 stdout 不可用")?;
        let stderr = child.stderr.take().ok_or("后端 stderr 不可用")?;

        let activated = Arc::new(AtomicBool::new(false));
        let activated_reader = activated.clone();
        let proxy_reader = proxy.clone();
        thread::Builder::new()
            .name("backend-stdout".to_string())
            .spawn(move || {
                let reader = BufReader::new(stdout);
                for line in reader.lines() {
                    let line = match line {
                        Ok(l) => l,
                        Err(_) => break,
                    };
                    if line.trim().is_empty() {
                        continue;
                    }
                    let mut msg: Value = match serde_json::from_str(&line) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    let id = msg.get("id").and_then(Value::as_u64).unwrap_or(0);
                    let result = msg.get_mut("result").map(Value::take).unwrap_or(Value::Null);
                    if let Some(flag) = result.get("activated").and_then(Value::as_bool) {
                        activated_reader.store(flag, Ordering::Relaxed);
                    }
                    let result_json = serde_json::to_string(&result)
                        .unwrap_or_else(|_| "{\"__error\":\"后端响应序列化失败\"}".to_string());
                    if proxy_reader
                        .send_event(UserEvent::RpcResult { id, result_json })
                        .is_err()
                    {
                        break;
                    }
                }
                let _ = proxy_reader.send_event(UserEvent::BackendClosed);
            })
            .map_err(|e| format!("无法启动后端读取线程：{e}"))?;

        let mut log_for_err = log_file;
        thread::Builder::new()
            .name("backend-stderr".to_string())
            .spawn(move || {
                let reader = BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok) {
                    let _ = writeln!(log_for_err, "{line}");
                    let _ = log_for_err.flush();
                }
            })
            .map_err(|e| format!("无法启动后端日志线程：{e}"))?;

        let (tx, rx) = mpsc::channel::<Option<Value>>();
        let proxy_writer = proxy.clone();
        let activated_writer = activated.clone();
        thread::Builder::new()
            .name("backend-stdin".to_string())
            .spawn(move || {
                let mut stdin = stdin;
                while let Ok(item) = rx.recv() {
                    let Some(req) = item else { break };
                    let id = req.get("id").and_then(Value::as_u64).unwrap_or(0);
                    let mut line = serde_json::to_string(&req).unwrap_or_default();
                    line.push('\n');
                    let ok = stdin
                        .write_all(line.as_bytes())
                        .and_then(|_| stdin.flush())
                        .is_ok();
                    if !ok {
                        activated_writer.store(false, Ordering::Relaxed);
                        let result_json =
                            json!({"__error": "业务后端已退出，请重启程序"}).to_string();
                        let _ = proxy_writer.send_event(UserEvent::RpcResult { id, result_json });
                        break;
                    }
                }
                drop(stdin);
            })
            .map_err(|e| format!("无法启动后端写入线程：{e}"))?;

        Ok(Self {
            tx,
            child: Arc::new(Mutex::new(Some(child))),
            activated,
        })
    }

    pub fn sender(&self) -> Sender<Option<Value>> {
        self.tx.clone()
    }

    pub fn shutdown(&self) {
        let _ = self.tx.send(None);
        let deadline = Instant::now() + Duration::from_millis(1400);
        loop {
            let mut guard = match self.child.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            let Some(child) = guard.as_mut() else { return };
            match child.try_wait() {
                Ok(Some(_)) => {
                    *guard = None;
                    return;
                }
                Ok(None) if Instant::now() < deadline => {
                    drop(guard);
                    thread::sleep(Duration::from_millis(40));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    *guard = None;
                    return;
                }
            }
        }
    }
}
