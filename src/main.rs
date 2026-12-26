#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! 纯 Rust 桌面外壳（tao + wry/WebView2）。
//!
//! 卡顿修复要点：UI 线程只做窗口/JS 求值；所有业务调用（联网、磁盘、生成、等待）都丢到
//! 独立工作线程执行，结果通过事件循环代理回到 UI 线程调用 JS resolve。启动阶段刷学校
//! 缓存也在后台线程，窗口立即渲染，不再“白着卡几秒”。

use std::borrow::Cow;
use std::env;
use std::fs;
use std::path::Path;
use std::ptr::null_mut;
use std::thread;
use std::time::Duration;

use fxxkyunyundong::{activation, license::license, logging, paths, school, services};
use serde_json::{json, Value};
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::window::WindowBuilder;
use windows_sys::Win32::Foundation::{GlobalFree, HANDLE};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
use wry::http::{Request, Response};
use wry::WebViewBuilder;

const INDEX_HTML: &[u8] = include_bytes!("../static/index.html");
const BRIDGE_JS: &str = include_str!("../gui/src/bridge.js");
const CF_UNICODETEXT: u32 = 13;

#[derive(Debug)]
enum UserEvent {
    RpcResult { id: u64, result_json: String },
    Tick,
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn show_error(message: &str) {
    let title = wide("fxxkyunyundong");
    let body = wide(message);
    unsafe {
        MessageBoxW(
            null_mut(),
            body.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}

fn set_clipboard_text(text: &str) -> bool {
    let data: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        if OpenClipboard(null_mut()) == 0 {
            return false;
        }
        let _ = EmptyClipboard();
        let bytes = data.len() * std::mem::size_of::<u16>();
        let handle = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if handle.is_null() {
            let _ = CloseClipboard();
            return false;
        }
        let ptr = GlobalLock(handle);
        if ptr.is_null() {
            let _ = GlobalFree(handle);
            let _ = CloseClipboard();
            return false;
        }
        std::ptr::copy_nonoverlapping(data.as_ptr() as *const u8, ptr as *mut u8, bytes);
        let _ = GlobalUnlock(handle);
        let result = SetClipboardData(CF_UNICODETEXT, handle as HANDLE);
        if result.is_null() {
            let _ = GlobalFree(handle);
        }
        let _ = CloseClipboard();
        !result.is_null()
    }
}

fn profile_lines(root: &Path) -> Vec<String> {
    let default_lines = vec![
        "fxxkyunyundong".to_string(),
        "未登录 · 暂无实名信息".to_string(),
        "登录后自动显示水印".to_string(),
    ];
    let path = root.join("data").join("watermark_profile.json");
    let Ok(raw) = fs::read_to_string(path) else {
        return default_lines;
    };
    let Ok(value) = serde_json::from_str::<Value>(&raw) else {
        return default_lines;
    };
    let Some(profile) = value.get("profile").unwrap_or(&value).as_object() else {
        return default_lines;
    };
    let field = |key: &str| -> Option<String> {
        profile
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let (Some(name), Some(sid), Some(school)) = (
        field("name"),
        field("student_id"),
        field("school"),
    ) else {
        return default_lines;
    };
    let (class_name, major) = match (field("class_name"), field("major")) {
        (Some(c), Some(m)) => (c, m),
        _ => {
            // 兼容旧版只有 major_class 的资料：拆成「班级」「专业」两行显示
            if let Some(legacy) = field("major_class") {
                match legacy.split_once(' ') {
                    Some((first, rest)) if !rest.trim().is_empty() => {
                        (rest.trim().to_string(), first.trim().to_string())
                    }
                    _ => (legacy, "未提供".to_string()),
                }
            } else {
                ("未提供".to_string(), "未提供".to_string())
            }
        }
    };
    // 四行：姓名·学号 / 学校 / 专业 / 班级
    vec![format!("{name}·{sid}"), school, major, class_name]
}

fn send_result(proxy: &EventLoopProxy<UserEvent>, id: u64, value: Value) {
    let _ = proxy.send_event(UserEvent::RpcResult {
        id,
        result_json: value.to_string(),
    });
}

fn main() {
    logging::init();
    // 启动即后台刷新学校缓存：不等待、不阻塞窗口创建与首屏渲染。
    thread::Builder::new()
        .name("fxxk-school-init".into())
        .spawn(|| {
            let _ = school::refresh_school_cache(false);
        })
        .ok();
    // 激活状态/设备信息预热同样放到后台：首屏渲染不等待读盘、DPAPI 解密与验签。
    // 首次运行会在这里计算设备身份并写入 data/device_info.json，之后直接命中缓存。
    thread::Builder::new()
        .name("fxxk-license-init".into())
        .spawn(|| {
            let _ = license().status();
        })
        .ok();

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let window = match WindowBuilder::new()
        .with_title("fxxkyunyundong · 3.2.1")
        .with_inner_size(LogicalSize::new(1280.0_f64, 820.0_f64))
        .with_min_inner_size(LogicalSize::new(960.0_f64, 640.0_f64))
        .build(&event_loop)
    {
        Ok(w) => w,
        Err(err) => {
            show_error(&format!("创建主窗口失败：{err}"));
            return;
        }
    };

    let protocol = move |_id: wry::WebViewId,
                         request: Request<Vec<u8>>|
          -> Response<Cow<'static, [u8]>> {
        let path = request.uri().path();
        if path == "/" || path == "/index.html" {
            Response::builder()
                .status(200)
                .header("Content-Type", "text/html; charset=utf-8")
                .header("Cache-Control", "no-store")
                .body(Cow::Borrowed(INDEX_HTML))
                .unwrap()
        } else if path == "/favicon.ico" {
            Response::builder()
                .status(204)
                .body(Cow::Borrowed(&[][..]))
                .unwrap()
        } else {
            Response::builder()
                .status(404)
                .header("Content-Type", "text/plain; charset=utf-8")
                .body(Cow::Borrowed(&b"not found"[..]))
                .unwrap()
        }
    };

    let proxy_ipc = proxy.clone();
    let ipc_handler = move |request: Request<String>| {
        let raw = request.body().to_string();
        let Ok(message) = serde_json::from_str::<Value>(&raw) else {
            return;
        };
        let id = message.get("id").and_then(Value::as_u64).unwrap_or(0);
        let method = message
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let args = message.get("args").cloned().unwrap_or(Value::Null);
        match method.as_str() {
            "__copy_text" => {
                let text = args.as_str().unwrap_or("");
                let ok = set_clipboard_text(text);
                send_result(
                    &proxy_ipc,
                    id,
                    if ok {
                        json!({"ok": true})
                    } else {
                        json!({"__error": "复制到剪贴板失败"})
                    },
                );
            }
            "__open_url" => {
                let url = args.as_str().unwrap_or("").trim().to_string();
                let allowed = url.starts_with("http://") || url.starts_with("https://");
                if allowed {
                    thread::spawn(move || {
                        let _ = open::that(url);
                    });
                    send_result(&proxy_ipc, id, json!({"ok": true}));
                } else {
                    send_result(&proxy_ipc, id, json!({"__error": "链接未获授权"}));
                }
            }
            "__open_path" => {
                let path = args.as_str().unwrap_or("").trim().to_string();
                if !Path::new(&path).exists() {
                    send_result(&proxy_ipc, id, json!({"__error": "目录不存在"}));
                } else {
                    thread::spawn(move || {
                        let _ = open::that(path);
                    });
                    send_result(&proxy_ipc, id, json!({"ok": true}));
                }
            }
            "" => {}
            _ => {
                // 每个业务调用独立工作线程：不占用 UI 线程，也不会被别的慢请求堵住队列。
                let proxy_call = proxy_ipc.clone();
                let method_call = method.clone();
                let args_call = args.clone();
                let name_part: String = method.chars().take(12).collect();
                let spawn = thread::Builder::new()
                    .name(format!("fxxk-rpc-{}", name_part))
                    .spawn(move || {
                        let result = services::bridge_call(&method_call, &args_call);
                        send_result(&proxy_call, id, result);
                    });
                if let Err(e) = spawn {
                    send_result(&proxy_ipc, id, json!({"__error": format!("创建工作线程失败：{}", e)}));
                }
            }
        }
    };

    let data_root = paths::app_data_root();
    let webview_data_dir = data_root.join("data").join("storage");
    let _ = fs::create_dir_all(&webview_data_dir);
    // 已有设备缓存时把机器码直接注入页面，激活页首帧即可显示，不用等首次 RPC。
    let preload_code = activation::cached_machine_code().unwrap_or_default();
    let init_script = if preload_code.is_empty() {
        BRIDGE_JS.to_string()
    } else {
        format!(
            "window.__FXXK_DEVICE_PRELOAD__ = {};\n{}",
            json!({ "machine_code": preload_code }),
            BRIDGE_JS
        )
    };
    let mut web_context = wry::WebContext::new(Some(webview_data_dir));
    let mut builder = WebViewBuilder::with_web_context(&mut web_context)
        .with_custom_protocol("fxxk".to_string(), protocol)
        .with_url("fxxk://localhost/index.html#app")
        .with_initialization_script(&init_script)
        .with_ipc_handler(ipc_handler);
    {
        use wry::WebViewBuilderExtWindows;
        let mut args = concat!(
            "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection ",
            "--disable-gpu --disable-background-networking --disable-component-update ",
            "--disable-default-apps --disable-sync --disable-extensions --no-first-run ",
            "--disable-breakpad --disable-crash-reporter --disable-domain-reliability"
        )
        .to_string();
        if let Ok(port) = env::var("FXXK_DEVTOOLS_PORT") {
            let port = port.trim();
            if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) {
                args.push_str(&format!(" --remote-debugging-port={port}"));
            }
        }
        if let Ok(extra) = env::var("FXXK_WEBVIEW_EXTRA_ARGS") {
            let extra = extra.trim();
            if !extra.is_empty() {
                args.push(' ');
                args.push_str(extra);
            }
        }
        builder = builder.with_additional_browser_args(args);
    }
    let webview = match builder.build(&window) {
        Ok(w) => w,
        Err(err) => {
            show_error(&format!(
                "创建 WebView2 界面失败：{err}\n\n请确认系统已安装 Microsoft Edge WebView2 Runtime。"
            ));
            return;
        }
    };

    let tick_proxy = proxy.clone();
    thread::Builder::new()
        .name("fxxk-tick".into())
        .spawn(move || loop {
            thread::sleep(Duration::from_millis(400));
            if tick_proxy.send_event(UserEvent::Tick).is_err() {
                break;
            }
        })
        .ok();

    let mut last_sent_lines: Option<Vec<String>> = None;
    let mut tick_count: u64 = 0;
    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(UserEvent::RpcResult { id, result_json }) => {
                if id > 0 {
                    if let Ok(encoded) = serde_json::to_string(&result_json) {
                        let js = format!("window.__fxxkRustBridgeResolve({id},{encoded});");
                        let _ = webview.evaluate_script(&js);
                    }
                }
            }
            Event::UserEvent(UserEvent::Tick) => {
                tick_count = tick_count.wrapping_add(1);
                let latest = profile_lines(&data_root);
                let changed = last_sent_lines.as_ref() != Some(&latest);
                if changed || tick_count % 4 == 0 {
                    if let Ok(encoded) = serde_json::to_string(&latest) {
                        let js = format!(
                            "window.__fxxkSetWatermark && window.__fxxkSetWatermark({encoded});"
                        );
                        let _ = webview.evaluate_script(&js);
                    }
                    last_sent_lines = Some(latest);
                }
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                *control_flow = ControlFlow::Exit;
            }
            _ => {}
        }
        let _ = (&window, &web_context);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watermark_lines_order_is_name_school_major_class() {
        let dir = std::env::temp_dir().join(format!("fxxk_wm_test_{}", std::process::id()));
        let data = dir.join("data");
        let _ = fs::create_dir_all(&data);
        let profile = r#"{"profile":{"name":"李程恩","student_id":"2601011195","school":"安徽三联学院","class_name":"2026级1班","major":"计算机科学与技术"}}"#;
        fs::write(data.join("watermark_profile.json"), profile).unwrap();
        let lines = profile_lines(&dir);
        assert_eq!(
            lines,
            vec![
                "李程恩·2601011195".to_string(),
                "安徽三联学院".to_string(),
                "计算机科学与技术".to_string(),
                "2026级1班".to_string(),
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
