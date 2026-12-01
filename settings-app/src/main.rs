//! heng-settings —— 设置窗口（wry + 内嵌 HTML）。
//!
//! 独立进程：不链接 librime。配置写 *.custom.yaml patch；
//! 运行时选项（ascii_punct 等）与运维动作通过 user/.heng/cmd 交给输入法进程。

mod config;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tao::dpi::LogicalSize;
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::window::WindowBuilder;
use wry::WebViewBuilder;

use config::Config;
use heng_dict::dict_pack;

const HTML: &str = include_str!("../ui/index.html");
/// 内联 <script> 在 loadHTMLString 下不执行（实测），改由 Rust 注入
const APP_JS: &str = include_str!("../ui/app.js");

#[derive(Clone, Debug)]
enum UserEvent {
    Eval(String),
    ImportPicked(Vec<PathBuf>),
    Show,
}

fn main() -> wry::Result<()> {
    let mut user = default_user_dir();
    let mut shared: Option<PathBuf> = None;
    let mut start_page: Option<String> = None;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--page" => {
                i += 1;
                start_page = args.get(i).cloned();
            }
            "--user" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    user = PathBuf::from(v);
                }
            }
            "--shared" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    shared = Some(PathBuf::from(v));
                }
            }
            _ => {}
        }
        i += 1;
    }

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    if notify_existing(&user) {
        return Ok(());
    }
    spawn_show_listener(&user, proxy.clone());

    let window = WindowBuilder::new()
        .with_title("衡 · 设置")
        .with_inner_size(LogicalSize::new(780.0, 580.0))
        .with_min_inner_size(LogicalSize::new(700.0, 500.0))
        .build(&event_loop)
        .expect("创建窗口失败");

    // 默认尺寸 = 屏幕的 50%，并居中（不同分辨率下比固定 780×580 合理）
    if let Some(mon) = window.current_monitor().or_else(|| event_loop.primary_monitor()) {
        let sf = mon.scale_factor();
        let phys = mon.size();
        let w = (phys.width as f64 / sf * 0.5).round().max(760.0);
        let h = (phys.height as f64 / sf * 0.53).round().max(520.0);
        window.set_inner_size(LogicalSize::new(w, h));

        let pos = mon.position();
        let pw = phys.width as f64 / sf;
        let ph = phys.height as f64 / sf;
        window.set_outer_position(tao::dpi::LogicalPosition::new(
            pos.x as f64 / sf + (pw - w) / 2.0,
            pos.y as f64 / sf + (ph - h) / 2.0,
        ));
    }

    let ipc_proxy = proxy.clone();
    let ipc_user = user.clone();
    let ipc_shared = shared.clone();

    let mut app_js = format!("try{{\n{APP_JS}\n}}catch(e){{console.error(e);}}");
    if let Some(p) = &start_page {
        // 菜单可直接落到某一页（--page look / dict / service …）
        app_js.push_str(&format!("\nwindow.__setPage && window.__setPage(\"{p}\");"));
    }
    let load_proxy = proxy.clone();
    let webview = WebViewBuilder::new()
        .with_html(HTML)
        .with_on_page_load_handler(move |event, _url| {
            if matches!(event, wry::PageLoadEvent::Finished) {
                let _ = load_proxy.send_event(UserEvent::Eval(app_js.clone()));
            }
        })
        .with_ipc_handler(move |req| {
            let body = req.body().to_string();
            handle_ipc(&body, &ipc_user, ipc_shared.as_deref(), &ipc_proxy);
        })
        .build(&window)?;

    let keepalive: u64 = std::env::var("HENG_SETTINGS_KEEPALIVE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60);
    let mut deadline: Option<Instant> = None;

    event_loop.run(move |event, _, control_flow| {
        *control_flow = match deadline {
            Some(d) => ControlFlow::WaitUntil(d),
            None => ControlFlow::Wait,
        };
        match event {
            // AppKit 启动完成后才能稳定设图标（早于 Init 会被 LaunchServices 覆盖）
            Event::NewEvents(StartCause::Init) => set_dock_icon(),
            Event::NewEvents(StartCause::ResumeTimeReached { .. }) => {
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    remove_socket(&user);
                    *control_flow = ControlFlow::Exit;
                }
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                if keepalive == 0 {
                    remove_socket(&user);
                    *control_flow = ControlFlow::Exit;
                } else {
                    // 关窗只是隐藏，进程还保活一段：定时任务跟着页面走，不在这里销毁，
                    // 免得重新打开时还要重建（进程退出时随页面一起没）
                    window.set_visible(false);
                    deadline = Some(Instant::now() + Duration::from_secs(keepalive));
                }
            }
            Event::Reopen { .. } => {
                deadline = None;
                window.set_visible(true);
                window.set_focus();
                let _ = webview.evaluate_script("window.__reload && window.__reload()");
            }
            Event::UserEvent(UserEvent::Show) => {
                deadline = None;
                window.set_visible(true);
                window.set_focus();
                let _ = webview.evaluate_script("window.__reload && window.__reload()");
            }
            Event::UserEvent(UserEvent::Eval(js)) => {
                let _ = webview.evaluate_script(&js);
            }
            Event::UserEvent(UserEvent::ImportPicked(paths)) => {
                let js = import_js(&user, shared.as_deref(), &paths);
                let _ = webview.evaluate_script(&js);
            }
            _ => {}
        }
    });
}

fn default_user_dir() -> PathBuf {
    if let Some(v) = std::env::var_os("HENG_USER_DIR") {
        return PathBuf::from(v);
    }
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var("HOME").unwrap_or_default();
        return PathBuf::from(home).join("Library/Rime-dev");
    }
    #[cfg(target_os = "windows")]
    {
        let appdata = std::env::var("APPDATA").unwrap_or_default();
        return PathBuf::from(appdata).join("Rime");
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let home = std::env::var("HOME").unwrap_or_default();
        return PathBuf::from(home).join(".local/share/fcitx5/rime");
    }
}

/// IPC：{ id, cmd, args } -> window.__reply(id, {ok,data|error})
fn handle_ipc(body: &str, user: &Path, shared: Option<&Path>, proxy: &EventLoopProxy<UserEvent>) {
    let Ok(v) = serde_json::from_str::<Value>(body) else { return };
    let id = v.get("id").and_then(|x| x.as_u64()).unwrap_or(0);
    let cmd = v.get("cmd").and_then(|x| x.as_str()).unwrap_or("");
    let args = v.get("args").cloned().unwrap_or(Value::Null);

    let payload = match dispatch(cmd, &args, user, shared, proxy) {
        Ok(data) => json!({ "ok": true, "data": data }),
        Err(e) => json!({ "ok": false, "error": e }),
    };
    let _ = proxy.send_event(UserEvent::Eval(format!(
        "window.__reply({id}, {payload})"
    )));
}

fn dispatch(
    cmd: &str,
    args: &Value,
    user: &Path,
    shared: Option<&Path>,
    proxy: &EventLoopProxy<UserEvent>,
) -> Result<Value, String> {
    let cfg = Config::new(user, shared);
    let pay = match cmd {
        "state.load" => Ok(state_json(user, shared, &cfg)),
        // 轻量轮询：只读 state.json + 登录结果，不扫词库、不解析 yaml
        "state.poll" => Ok(poll_json(user)),
        "dict.toggle" => {
            let name = args.get("name").and_then(|x| x.as_str()).unwrap_or("");
            let on = args.get("on").and_then(|x| x.as_bool()).unwrap_or(false);
            match dict_pack::set_enabled(user, shared, name, on) {
                Ok(changed) => {
                    if changed {
                        touch_reload(user);
                    }
                    Ok(json!({ "changed": changed }))
                }
                Err(e) => Err(e),
            }
        }
        "dict.remove" => {
            let name = args.get("name").and_then(|x| x.as_str()).unwrap_or("");
            match dict_pack::remove_pack(user, shared, name) {
                Ok(_) => {
                    touch_reload(user);
                    Ok(json!({}))
                }
                Err(e) => Err(e),
            }
        }
        "dict.import" => {
            let p = proxy.clone();
            std::thread::spawn(move || {
                let picked = rfd::FileDialog::new()
                    .add_filter("细胞词库", &["scel", "qcel"])
                    .set_title("选择搜狗 / QQ 细胞词库")
                    .pick_files();
                match picked {
                    Some(paths) => {
                        let _ = p.send_event(UserEvent::ImportPicked(paths));
                    }
                    None => {
                        let _ = p.send_event(UserEvent::Eval(
                            "window.__import_cancelled && window.__import_cancelled()".into(),
                        ));
                    }
                }
            });
            return Ok(json!({ "picking": true }));
        }
        "schema.default" => {
            let id = args.get("id").and_then(|x| x.as_str()).unwrap_or("");
            let mut ids: Vec<String> = cfg.schemas().into_iter().map(|s| s.id).collect();
            ids.retain(|x| x != id);
            if !id.is_empty() {
                ids.insert(0, id.to_string());
            }
            cfg.set_schema_order(&ids)?;
            touch_reload(user);
            Ok(json!({}))
        }
        "appearance.inline" => {
            let on = args.get("on").and_then(|x| x.as_bool()).unwrap_or(true);
            cfg.set_inline(on)?;
            cfg.push_cmd("theme")?;
            Ok(json!({}))
        }
        "appearance.font" => {
            let n = args.get("n").and_then(|x| x.as_i64()).unwrap_or(16).clamp(14, 20);
            cfg.set_font(n)?;
            cfg.push_cmd("theme")?;
            Ok(json!({}))
        }
        "appearance.weight" => {
            let which = args.get("which").and_then(|x| x.as_str()).unwrap_or("text");
            let value = args.get("value").and_then(|x| x.as_i64()).unwrap_or(400);
            cfg.set_weight(which, value)?;
            cfg.push_cmd("theme")?;
            Ok(json!({}))
        }
        "appearance.color" => {
            let key = args.get("key").and_then(|x| x.as_str()).unwrap_or("");
            let hex = args.get("hex").and_then(|x| x.as_str()).unwrap_or("");
            // 「不填充」只允许用在选中背景（与 core 的 TRANSPARENT_MARK 约定一致）
            let transparent_ok = hex == "transparent" && key == "hilite_back";
            if !config::COLOR_KEYS.contains(&key) || !(hex.starts_with('#') || transparent_ok) {
                return Err(format!("非法颜色项：{key} {hex}"));
            }
            cfg.set_color(key, hex)?;
            cfg.push_cmd("theme")?;
            Ok(json!({}))
        }
        "keys.set" => {
            let g = |k: &str| args.get(k).and_then(|x| x.as_u64()).unwrap_or(0) as usize;
            cfg.set_keys(g("simp"), g("punct"), g("full"))?;
            touch_reload(user);
            Ok(json!({}))
        }
        "punct.set" => {
            let on = args.get("on").and_then(|x| x.as_bool()).unwrap_or(false);
            cfg.push_cmd(&format!("option ascii_punct {}", if on { 1 } else { 0 }))?;
            Ok(json!({}))
        }
        "service" => {
            let action = args.get("action").and_then(|x| x.as_str()).unwrap_or("");
            match action {
                "open-user" => open_dir(user),
                "backup" => {
                    let _ = cfg.push_cmd("service backup");
                }
                "" => {}
                other => cfg.push_cmd(&format!("service {other}"))?,
            }
            Ok(json!({}))
        }
        "sync" => {
            let action = args.get("action").and_then(|x| x.as_str()).unwrap_or("");
            if !action.is_empty() {
                cfg.push_cmd(&format!("sync {action}"))?;
            }
            Ok(json!({}))
        }
        // 登录由输入法进程发请求（它有 sync 的状态与定时器），这里只投递请求：
        // 写 .heng/sync_login → core 执行 → 结果落 .heng/sync_login_result → 前端轮询
        "sync.login" => {
            let s = |k: &str| args.get(k).and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            let (server, username) = (s("server"), s("username"));
            let password = args.get("password").and_then(|x| x.as_str()).unwrap_or("").to_string();
            if server.is_empty() || username.is_empty() || password.is_empty() {
                return Err("服务器、账号、密码都要填".into());
            }
            let dir = user.join(".heng");
            std::fs::create_dir_all(&dir).map_err(|e| format!("建目录失败：{e}"))?;
            let _ = std::fs::remove_file(dir.join("sync_login_result"));
            let req = json!({ "server": server, "username": username, "password": password });
            write_private(dir.join("sync_login"), req.to_string().as_bytes())
                .map_err(|e| format!("写登录请求失败：{e}"))?;
            Ok(json!({}))
        }
        "sync.loginAck" => {
            let _ = std::fs::remove_file(user.join(".heng/sync_login_result"));
            Ok(json!({}))
        }
        "reload" => {
            touch_reload(user);
            Ok(json!({}))
        }
        "openDir" => {
            open_dir(user);
            Ok(json!({}))
        }
        other => Err(format!("未知命令 {other}")),
    };
    pay
}

/// 轻量轮询用的数据（每秒一次，不能走 state.load 那套扫目录/解析 yaml）
fn poll_json(user: &Path) -> Value {
    let runtime = std::fs::read_to_string(user.join(".heng/state.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .unwrap_or(Value::Null);
    let login = std::fs::read_to_string(user.join(".heng/sync_login_result"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok());
    json!({ "runtime": runtime, "login": login })
}

/// 登录请求里有明文密码，落盘就设 0600（core 读完会立刻删）
fn write_private(path: PathBuf, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut opt = std::fs::OpenOptions::new();
    opt.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opt.mode(0o600);
    }
    let mut f = opt.open(path)?;
    // 文件已存在时 mode 不生效，显式再收紧一次
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    f.write_all(bytes)
}

fn state_json(user: &Path, shared: Option<&Path>, cfg: &Config) -> Value {
    let packs: Vec<Value> = dict_pack::list(user, shared)
        .into_iter()
        .map(|p| {
            json!({ "name": p.name, "entries": p.entries, "bytes": p.bytes, "enabled": p.enabled })
        })
        .collect();
    let phrase = dict_pack::phrase_stats(user).map(|(n, b)| json!({ "entries": n, "bytes": b }));
    // 输入法进程写回的运行时状态（选项 / 同步）；没有就是 null
    let runtime = std::fs::read_to_string(user.join(".heng/state.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .unwrap_or(Value::Null);
    json!({
        "runtime": runtime,
        "version": env!("CARGO_PKG_VERSION"),
        "user": user.display().to_string(),
        "packs": packs,
        "phrase": phrase,
        "schemas": cfg.schemas(),
        "appearance": cfg.appearance(),
        "keys": cfg.keys(),
        "asciiPunct": cfg.ascii_punct(),
    })
}

fn import_js(user: &Path, shared: Option<&Path>, paths: &[PathBuf]) -> String {
    let result = dict_pack::import_files(user, shared, paths);
    let payload = match result {
        Ok(v) if !v.is_empty() => {
            touch_reload(user);
            let names: Vec<String> = v.iter().map(|(n, c)| format!("{n}（{c} 条）")).collect();
            json!({ "ok": true, "data": names.join("、") })
        }
        Ok(_) => json!({ "ok": false, "error": "没有可导入的词条" }),
        Err(e) => json!({ "ok": false, "error": e }),
    };
    format!("window.__imported({payload})")
}

fn touch_reload(user: &Path) {
    let dir = user.join(".heng");
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(dir.join("reload"), b"1");
}

fn open_dir(dir: &Path) {
    #[cfg(target_os = "macos")]
    let _ = Command::new("open").arg(dir).spawn();
    #[cfg(target_os = "windows")]
    let _ = Command::new("explorer").arg(dir).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = Command::new("xdg-open").arg(dir).spawn();
}

fn remove_socket(user: &Path) {
    let _ = std::fs::remove_file(user.join(".heng/settings.sock"));
}

#[cfg(unix)]
fn notify_existing(user: &Path) -> bool {
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    let path = user.join(".heng/settings.sock");
    if let Ok(mut s) = UnixStream::connect(&path) {
        let _ = s.write_all(b"show\n");
        return true;
    }
    false
}

#[cfg(not(unix))]
fn notify_existing(_user: &Path) -> bool {
    false
}

#[cfg(unix)]
fn spawn_show_listener(user: &Path, proxy: EventLoopProxy<UserEvent>) {
    use std::io::Read;
    use std::os::unix::net::UnixListener;
    let dir = user.join(".heng");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("settings.sock");
    let _ = std::fs::remove_file(&path);
    let Ok(listener) = UnixListener::bind(&path) else { return };
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let mut buf = [0u8; 32];
            let mut c = conn;
            let _ = c.read(&mut buf);
            let _ = proxy.send_event(UserEvent::Show);
        }
    });
}

#[cfg(not(unix))]
fn spawn_show_listener(_user: &Path, _proxy: EventLoopProxy<UserEvent>) {}
/// 直接设置 Dock 图标：LaunchServices 对「先注册后补图标」的 bundle 会一直
/// 沿用缓存，plist + icns 都正确也仍显示白块，运行时设一次最稳。
#[cfg(target_os = "macos")]
fn set_dock_icon() {
    use objc2::rc::Retained;
    use objc2::AnyThread;
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSString;

    let Some(mtm) = MainThreadMarker::new() else { return };
    let Ok(exe) = std::env::current_exe() else { return };
    let Some(mac_dir) = exe.parent() else { return };
    let icon = mac_dir.join("../Resources/AppIcon.icns");
    if !icon.is_file() {
        return;
    }
    let path = NSString::from_str(&icon.to_string_lossy());
    unsafe {
        let img: Option<Retained<NSImage>> = NSImage::initWithContentsOfFile(NSImage::alloc(), &path);
        let Some(img) = img else { return };
        let app = NSApplication::sharedApplication(mtm);
        app.setApplicationIconImage(Some(&img));
    }
}

#[cfg(not(target_os = "macos"))]
fn set_dock_icon() {}
