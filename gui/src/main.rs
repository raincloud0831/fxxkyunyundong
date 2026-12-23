#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod backend;
mod watermark;

use std::borrow::Cow;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::sync::atomic::Ordering;
use std::sync::mpsc::Sender;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::platform::windows::WindowExtWindows;
use tao::window::WindowBuilder;
use windows_sys::Win32::Foundation::{GlobalFree, HANDLE};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
use wry::http::{Request, Response};
use wry::WebViewBuilder;

use backend::{app_data_root, Backend};
use watermark::WatermarkOverlay;

const INDEX_HTML: &[u8] = include_bytes!("../../static/index.html");
const BRIDGE_JS: &str = include_str!("bridge.js");
const CF_UNICODETEXT: u32 = 13;

#[derive(Debug)]
enum UserEvent {
    RpcResult { id: u64, result_json: String },
    BackendClosed,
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

fn is_qq_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority
        .rsplit('@')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    host == "qq.com" || host.ends_with(".qq.com")
}

fn configured_qq_url(exe_dir: &Path) -> String {
    if let Ok(url) = env::var("FXXK_QQ_GROUP_URL") {
        let url = url.trim().to_string();
        if is_qq_url(&url) {
            return url;
        }
    }
    let mut candidates = Vec::new();
    if let Ok(path) = env::var("FXXK_ACTIVATION_SETTINGS") {
        candidates.push(PathBuf::from(path));
    }
    candidates.push(exe_dir.join("activation_settings.json"));
    candidates.push(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .map(|p| p.join("activation_settings.json"))
            .unwrap_or_else(|| PathBuf::from("activation_settings.json")),
    );
    for path in candidates {
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if let Some(url) = value.get("qq_group_url").and_then(Value::as_str) {
            let url = url.trim();
            if is_qq_url(url) {
                return url.to_string();
            }
        }
    }
    String::new()
}

fn profile_lines(root: &Path) -> [String; 3] {
    let default_lines = [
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
    let (Some(name), Some(sid), Some(school), Some(major_class)) = (
        field("name"),
        field("student_id"),
        field("school"),
        field("major_class"),
    ) else {
        return default_lines;
    };
    [
        format!("{name} · {sid}"),
        school,
        major_class,
    ]
}

fn direct_response(proxy: &EventLoopProxy<UserEvent>, id: u64, value: Value) {
    let _ = proxy.send_event(UserEvent::RpcResult {
        id,
        result_json: value.to_string(),
    });
}

fn main() {
    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let window = match WindowBuilder::new()
        .with_title("fxxkyunyundong · 3.0")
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

    let backend = match Backend::start(proxy.clone()) {
        Ok(b) => b,
        Err(err) => {
            show_error(&format!(
                "无法启行业务后端。\n\n{err}\n\n请确认 fxxkyunyundong-backend.exe 与主程序位于同一目录。"
            ));
            return;
        }
    };
    let backend_tx: Sender<Option<Value>> = backend.sender();
    let activated = backend.activated.clone();
    let exe_dir = env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    let qq_url = configured_qq_url(&exe_dir);

    let protocol = move |_id: wry::WebViewId, request: Request<Vec<u8>>| -> Response<Cow<'static, [u8]>> {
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
    let tx_ipc = backend_tx.clone();
    let activated_ipc = activated.clone();
    let qq_url_ipc = qq_url.clone();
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
                direct_response(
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
                let active = activated_ipc.load(Ordering::Relaxed);
                let allowed = if active {
                    url.starts_with("http://") || url.starts_with("https://")
                } else {
                    !qq_url_ipc.is_empty() && url == qq_url_ipc
                };
                if allowed {
                    thread::spawn(move || {
                        let _ = open::that(url);
                    });
                    direct_response(&proxy_ipc, id, json!({"ok": true}));
                } else {
                    direct_response(&proxy_ipc, id, json!({"__error": "链接未获授权"}));
                }
            }
            "__open_path" => {
                let path = args.as_str().unwrap_or("").trim().to_string();
                if !activated_ipc.load(Ordering::Relaxed) {
                    direct_response(&proxy_ipc, id, json!({"__error": "请先完成设备激活"}));
                } else if !Path::new(&path).exists() {
                    direct_response(&proxy_ipc, id, json!({"__error": "目录不存在"}));
                } else {
                    thread::spawn(move || {
                        let _ = open::that(path);
                    });
                    direct_response(&proxy_ipc, id, json!({"ok": true}));
                }
            }
            "" => {}
            _ => {
                let req = json!({"id": id, "method": method, "args": args});
                if tx_ipc.send(Some(req)).is_err() {
                    direct_response(&proxy_ipc, id, json!({"__error": "业务后端已退出"}));
                }
            }
        }
    };

    let data_root = app_data_root();
    let webview_data_dir = data_root.join("webview2");
    let _ = fs::create_dir_all(&webview_data_dir);
    let mut web_context = wry::WebContext::new(Some(webview_data_dir));
    let mut builder = WebViewBuilder::with_web_context(&mut web_context)
        .with_custom_protocol("fxxk".to_string(), protocol)
        .with_url("fxxk://localhost/index.html#app")
        .with_initialization_script(BRIDGE_JS)
        .with_ipc_handler(ipc_handler);
    {
        use wry::WebViewBuilderExtWindows;
        // 软件合成可省去 WebView2 的独立 GPU 进程（实测私有内存下降约一半），
        // 对本应用的表单/日志类界面足够流畅。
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
    let webview = match builder
        .build(&window)
    {
        Ok(w) => w,
        Err(err) => {
            backend.shutdown();
            show_error(&format!(
                "创建 WebView2 界面失败：{err}\n\n请确认系统已安装 Microsoft Edge WebView2 Runtime。"
            ));
            return;
        }
    };

    let owner_hwnd = window.hwnd();
    let mut overlay = WatermarkOverlay::new(owner_hwnd);
    let mut current_lines = profile_lines(&data_root);
    let mut last_profile_check = Instant::now() - Duration::from_secs(2);

    let tick_proxy = proxy.clone();
    thread::spawn(move || loop {
        thread::sleep(Duration::from_millis(70));
        if tick_proxy.send_event(UserEvent::Tick).is_err() {
            break;
        }
    });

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
            Event::UserEvent(UserEvent::BackendClosed) => {
                activated.store(false, Ordering::Relaxed);
            }
            Event::UserEvent(UserEvent::Tick) => {
                if last_profile_check.elapsed() >= Duration::from_millis(450) {
                    last_profile_check = Instant::now();
                    let latest = profile_lines(&data_root);
                    if latest != current_lines {
                        current_lines = latest;
                    }
                }
                if let Some(wm) = overlay.as_mut() {
                    wm.update(&current_lines);
                }
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                backend.shutdown();
                overlay = None;
                *control_flow = ControlFlow::Exit;
            }
            _ => {}
        }
        let _ = (&window, &web_context);
    });
}
