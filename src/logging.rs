//! 极简日志：写入 `data/logs/app.log`（旧版 `logs/` 启动时自动迁移并入），
//! 5MB 轮转，保留 2 份；同时输出到 stderr。
//! 使用全局 Mutex 保证多线程安全，避免引入额外日志框架。

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

const MAX_BYTES: u64 = 5 * 1024 * 1024;

struct Logger {
    path: PathBuf,
    file: Option<fs::File>,
}

static LOGGER: OnceLock<Mutex<Logger>> = OnceLock::new();

fn logger() -> &'static Mutex<Logger> {
    LOGGER.get_or_init(|| {
        let path = crate::paths::logs_dir().join("app.log");
        Mutex::new(Logger { path, file: None })
    })
}

pub fn init() {
    let _ = logger();
}

pub fn log(level: &str, message: &str) {
    let line = format!(
        "{} [{}] fxxkyunyundong {}\n",
        crate::paths::now_string(),
        level,
        message
    );
    if let Ok(mut guard) = logger().lock() {
        if guard.file.is_none() {
            let _ = fs::create_dir_all(guard.path.parent().unwrap_or_else(|| std::path::Path::new(".")));
            guard.file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&guard.path)
                .ok();
        }
        if let Ok(meta) = fs::metadata(&guard.path) {
            if meta.len() > MAX_BYTES {
                guard.file = None;
                let bak1 = guard.path.with_extension("log.1");
                let bak2 = guard.path.with_extension("log.2");
                let _ = fs::remove_file(&bak2);
                let _ = fs::rename(&bak1, &bak2);
                let _ = fs::rename(&guard.path, &bak1);
                guard.file = OpenOptions::new().create(true).append(true).open(&guard.path).ok();
            }
        }
        if let Some(f) = guard.file.as_mut() {
            let _ = f.write_all(line.as_bytes());
            let _ = f.flush();
        }
    }
    // stderr 只在控制台调试时可见；GUI 的 stderr 被丢弃也无妨
    if std::env::var("FXXK_QUIET_LOG").is_err() {
        eprint!("{}", line);
    }
}

#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => { $crate::logging::log("INFO", &format!($($arg)*)) };
}
#[macro_export]
macro_rules! log_warn {
    ($($arg:tt)*) => { $crate::logging::log("WARNING", &format!($($arg)*)) };
}
#[macro_export]
macro_rules! log_error {
    ($($arg:tt)*) => { $crate::logging::log("ERROR", &format!($($arg)*)) };
}
#[macro_export]
macro_rules! log_debug {
    ($($arg:tt)*) => { $crate::logging::log("DEBUG", &format!($($arg)*)) };
}
