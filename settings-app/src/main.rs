//! heng-settings —— 设置窗口（wry + 内嵌 HTML）。
//!
//! 独立进程：不链接 librime。配置写 *.custom.yaml patch；
//! 运行时选项（ascii_punct 等）与运维动作通过 user/.heng/cmd 交给输入法进程。

mod config;
mod http;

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
    /// 已有实例：切到指定页再显示（关于/服务等）
    ShowPage(String),
}

/// Linux：wry 0.58 的 GTK IPC 在这套 WebKitGTK(2.52) 上收不到消息（JS 侧
/// postMessage 不报错，但 Rust 的 handler 从不触发）。这里自己在
/// UserContentManager 上注册一条 `hengipc` 通道；页面里的 `window.ipc` 由
/// 初始化脚本指向它，回包仍走 wry 的 evaluate_script（这条是通的）。
#[cfg(target_os = "linux")]
fn install_ipc_bridge(
    webview: &wry::WebView,
    proxy: tao::event_loop::EventLoopProxy<UserEvent>,
    user: std::path::PathBuf,
    shared: Option<std::path::PathBuf>,
) {
    use webkit2gtk::UserContentManagerExt;
    use webkit2gtk::WebViewExt;
    use wry::WebViewExtUnix;

    let Some(ucm) = webview.webview().user_content_manager() else {
        eprintln!("[settings] 没有 UserContentManager，IPC 不可用");
        return;
    };
    ucm.register_script_message_handler("hengipc");
    ucm.connect_script_message_received(None, move |_m, res| {
        let Some(v) = res.js_value() else { return };
        let body = v.to_string();
        handle_ipc(&body, &user, shared.as_deref(), &proxy);
    });
}

/// Linux/GTK：wry 的自动铺满在这套环境里没生效（webview 停在 1×1），
/// 显式把视口设成窗口大小；窗口大小变化时也要重设。
#[cfg(target_os = "linux")]
fn set_webview_bounds(webview: &wry::WebView, window: &tao::window::Window) {
    let sz = window.inner_size();
    let _ = webview.set_bounds(wry::Rect {
        position: wry::dpi::Position::Physical(wry::dpi::PhysicalPosition::new(0, 0)),
        size: wry::dpi::Size::Physical(wry::dpi::PhysicalSize::new(sz.width, sz.height)),
    });
}

fn main() -> wry::Result<()> {
    let mut user = default_user_dir();
    let mut shared: Option<PathBuf> = None;
    let mut start_page: Option<String> = None;
    let mut serve_only = false;
    let mut ready_file: Option<PathBuf> = None;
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
            "--serve" => serve_only = true,
            "--ready-file" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    ready_file = Some(PathBuf::from(v));
                }
            }
            _ => {}
        }
        i += 1;
    }

    // 本地 HTTP 接口：浏览器模式的主入口，窗口模式也开着（页面同一份）
    let http_user = user.clone();
    let http_shared = shared.clone();
    let http_dispatch: std::sync::Arc<http::Dispatch> = std::sync::Arc::new(move |cmd, args| {
        dispatch(cmd, args, &http_user, http_shared.as_deref(), None)
    });
    let mut server = match http::start(http_dispatch, HTML, APP_JS, user.clone()) {
        Ok(s) => Some(s),
        Err(e) => {
            eprintln!("[settings] 本地接口启动失败: {e}");
            None
        }
    };

    // 无窗口模式要先把 app 设成「配件」：否则程序坞里会出现一个跳动图标，
    // 又没有窗口可点（用户看到的就是「图标一直跳、点了没反应」）。
    let mut event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    #[cfg(target_os = "macos")]
    {
        use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
        event_loop.set_activation_policy(if serve_only {
            ActivationPolicy::Accessory
        } else {
            ActivationPolicy::Regular
        });
    }
    let proxy = event_loop.create_proxy();

    if serve_only {
        // 无窗口：只等浏览器来取页面；30 分钟没请求就退出
        let Some(s) = server.take() else { std::process::exit(2) };
        write_ready(&user, ready_file.as_deref(), s.port, &s.token, false);
        println!("[settings] serve 模式 http://127.0.0.1:{}", s.port);
        let idle_user = user.clone();
        let mut next_check = Instant::now() + Duration::from_secs(20);
        event_loop.run(move |_event, _, control_flow| {
            *control_flow = ControlFlow::WaitUntil(next_check);
            if Instant::now() >= next_check {
                if s.idle_secs() > 30 * 60 {
                    cleanup(&idle_user);
                    *control_flow = ControlFlow::Exit;
                } else {
                    next_check = Instant::now() + Duration::from_secs(20);
                }
            }
        });
        return Ok(());
    }

    // 先把端口发给外壳：窗口即使建不出来，外壳也能退回浏览器
    if let Some(s) = server.as_ref() {
        write_ready(&user, ready_file.as_deref(), s.port, &s.token, false);
    }

    if notify_existing(&user, start_page.as_deref()) {
        return Ok(());
    }
    spawn_show_listener(&user, proxy.clone());

    let window = match WindowBuilder::new()
        .with_title("衡 · 设置")
        .with_inner_size(LogicalSize::new(780.0, 580.0))
        .with_min_inner_size(LogicalSize::new(700.0, 500.0))
        .build(&event_loop)
    {
        Ok(w) => w,
        Err(e) => {
            // 窗口建不出来（缺 WebView2 运行时、GTK 环境异常等）：
            // 不退出，留着 HTTP 接口让外壳退回浏览器
            eprintln!("[settings] 创建窗口失败: {e}");
            if let Some(s) = server.as_ref() {
                write_ready(&user, ready_file.as_deref(), s.port, &s.token, false);
                serve_loop(s);
            }
            return Ok(());
        }
    };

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

    // Linux：脚本内联进 HTML，等 DOM 就绪再跑（否则 getElementById 可能拿到 null）；
    // 出错时把原因直接画在页面上，方便没有 devtools 时定位。
    #[cfg(target_os = "linux")]
    let mut app_body = format!("try{{{APP_JS}}}catch(e){{document.body.textContent='ERR: '+e;}}");
    #[cfg(not(target_os = "linux"))]
    let mut app_body = format!("try{{\n{APP_JS}\n}}catch(e){{console.error(e);}}");
    if let Some(p) = &start_page {
        // 菜单可直接落到某一页（--page look / dict / service …）。
        // 必须和 app.js 处在同一个 DOMContentLoaded 回调里、排在它后面：
        // 放到 listener 外面时 __setPage 还没定义，条件判断直接短路，等于没切页。
        app_body.push_str(&format!("\nwindow.__setPage && window.__setPage(\"{p}\");"));
    }
    #[cfg(target_os = "linux")]
    let app_js = format!(
        "document.addEventListener('DOMContentLoaded',function(){{{app_body}}});"
    );
    #[cfg(not(target_os = "linux"))]
    let app_js = app_body;
    let load_proxy = proxy.clone();
    // Linux/WebKitGTK：load_html 在这套环境里加载不出内容（整页 about:blank），
    // 且 PageLoadEvent::Finished 也不触发，注入的 app.js 从未执行 —— 两个现象
    // 合起来就是「设置页打开空白」。改成把 HTML+脚本落成临时文件用 file:// 加载，
    // 其余平台仍走 with_html + 页面加载后注入。
    #[cfg(target_os = "linux")]
    let mut html = String::from(HTML);
    #[cfg(target_os = "linux")]
    {
        // 必须插在 </body> 之前：拼到 </html> 之后时脚本先于部分节点执行，
        // app.js 里 getElementById 拿到 null（实测 c-cancel）
        let tag = format!("<script>\n{app_js}\n</script>\n</body>");
        html = html.replacen("</body>", &tag, 1);
    }
    #[cfg(target_os = "linux")]
    let url = {
        // 清掉上次被强杀的进程留下的页面（文件名带 pid，正常退出会自己删）
        if let Ok(rd) = std::fs::read_dir(std::env::temp_dir()) {
            for e in rd.flatten() {
                let n = e.file_name();
                let n = n.to_string_lossy();
                if n.starts_with("heng-settings-") && n.ends_with(".html") {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        let mut p = std::env::temp_dir();
        p.push(format!("heng-settings-{}.html", std::process::id()));
        std::fs::write(&p, &html).ok();
        format!("file://{}", p.display())
    };
    #[cfg(target_os = "linux")]
    // 页面里的 window.ipc 由我们自己注入：wry 的 GTK 路径在这套 WebKitGTK
    // (2.52) 上注册的 script message handler 收不到消息，换成 hengipc 通道。
    let builder = WebViewBuilder::new().with_initialization_script(
        "window.ipc = { postMessage: function (s) { try { window.webkit.messageHandlers.hengipc.postMessage(String(s)); } catch (e) {} } };",
    );
    #[cfg(not(target_os = "linux"))]
    let builder = WebViewBuilder::new().with_html(HTML);
    // Linux/GTK：窗口必须先 realize（有 GdkWindow）再建 WebView，否则
    // webview 挂不上去、页面永远不加载（表现就是空白）。
    #[cfg(target_os = "linux")]
    window.set_visible(true);
    let ready_path = ready_file.clone();
    let ready_user = user.clone();
    let ready_port = server.as_ref().map(|s| s.port).unwrap_or(0);
    let ready_token = server.as_ref().map(|s| s.token.clone()).unwrap_or_default();
    let builder = builder
        .with_on_page_load_handler(move |event, _url| {
            if matches!(event, wry::PageLoadEvent::Finished) {
                // 页面真的加载出来了才告诉外壳「窗口可用」
                if ready_port != 0 {
                    write_ready(&ready_user, ready_path.as_deref(), ready_port, &ready_token, true);
                }
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = load_proxy.send_event(UserEvent::Eval(app_js.clone()));
                }
                let _ = &load_proxy;
            }
        });
    // macOS 用 wry 自带 IPC；Linux 的 wry IPC 在这套 WebKitGTK 上不通，
    // 见下面的 install_ipc_bridge（自有 hengipc 通道）
    #[cfg(not(target_os = "linux"))]
    let builder = builder.with_ipc_handler(move |req| {
        let body = req.body().to_string();
        handle_ipc(&body, &ipc_user, ipc_shared.as_deref(), &ipc_proxy);
    });
    #[cfg(target_os = "linux")]
    let _ = (&ipc_proxy, &ipc_user, &ipc_shared);
    #[cfg(target_os = "linux")]
    let webview = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        let vbox = window.default_vbox().expect("窗口没有 default_vbox");
        let wv = builder.build_gtk(vbox)?;
        // 先注册消息通道，再加载页面（否则首屏的 state.load 会丢）
        install_ipc_bridge(&wv, ipc_proxy.clone(), ipc_user.clone(), ipc_shared.clone());
        {
            use webkit2gtk::WebViewExt;
            use wry::WebViewExtUnix;
            wv.webview().load_uri(&url);
        }
        wv
    };
    #[cfg(not(target_os = "linux"))]
    let webview = builder.build(&window)?;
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
            Event::NewEvents(StartCause::Init) => {
                set_dock_icon();
                // Linux/GTK：wry 自动铺满依赖 gtk size-allocate，实测 webview 停在
                // 1×1（整窗只剩白底）。显式设一次 bounds，并跟着 Resized 更新。
                #[cfg(target_os = "linux")]
                set_webview_bounds(&webview, &window);
            }
            Event::WindowEvent {
                event: WindowEvent::Resized(_),
                ..
            } => {
                #[cfg(target_os = "linux")]
                set_webview_bounds(&webview, &window);
            }
            // 窗口在 Init 时还没 realize，bounds 会被丢弃：每轮都补一次，
            // 尺寸没变时 wry 内部会短路，开销可忽略。
            Event::MainEventsCleared => {
                #[cfg(target_os = "linux")]
                    set_webview_bounds(&webview, &window);
            }
            Event::NewEvents(StartCause::ResumeTimeReached { .. }) => {
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    cleanup(&user);
                    *control_flow = ControlFlow::Exit;
                }
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                if keepalive == 0 {
                    cleanup(&user);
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
            Event::UserEvent(UserEvent::ShowPage(p)) => {
                deadline = None;
                window.set_visible(true);
                window.set_focus();
                let _ = webview.evaluate_script(&format!(
                    "window.__setPage && window.__setPage(\"{p}\"); window.__reload && window.__reload()"
                ));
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
    let (id, payload) = ipc_reply(body, user, shared, Some(proxy));
    let _ = proxy.send_event(UserEvent::Eval(format!(
        "window.__reply({id}, {payload})"
    )));
}

/// 纯逻辑版：HTTP 接口与窗口 IPC 共用。proxy 为 None 表示没有 UI 事件循环
/// （浏览器模式），需要往页面推消息的命令会返回错误。
fn ipc_reply(
    body: &str,
    user: &Path,
    shared: Option<&Path>,
    proxy: Option<&EventLoopProxy<UserEvent>>,
) -> (u64, Value) {
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return (0, json!({ "ok": false, "error": "bad json" }));
    };
    let id = v.get("id").and_then(|x| x.as_u64()).unwrap_or(0);
    let cmd = v.get("cmd").and_then(|x| x.as_str()).unwrap_or("");
    let args = v.get("args").cloned().unwrap_or(Value::Null);
    let payload = match dispatch(cmd, &args, user, shared, proxy) {
        Ok(data) => json!({ "ok": true, "data": data }),
        Err(e) => json!({ "ok": false, "error": e }),
    };
    (id, payload)
}

fn dispatch(
    cmd: &str,
    args: &Value,
    user: &Path,
    shared: Option<&Path>,
    proxy: Option<&EventLoopProxy<UserEvent>>,
) -> Result<Value, String> {
    let cfg = Config::new(user, shared);
    let pay = match cmd {
        "state.load" => Ok(state_json(user, shared, &cfg)),
        // 轻量轮询：只读 state.json + 登录结果，不扫词库、不解析 yaml
        "state.poll" => Ok(poll_json(user)),
        "shell.setOpenMode" => {
            let mode = args.get("mode").and_then(|x| x.as_str()).unwrap_or("window");
            write_open_mode(user, mode)?;
            Ok(json!({ "mode": mode }))
        }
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
            // 浏览器模式没有 UI 事件循环，文件选择框弹不出来
            let Some(p) = proxy.cloned() else {
                return Err("浏览器模式不支持文件选择：请用窗口模式导入，或把词库放进词库目录".into());
            };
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
            // 四项都允许「不填充」（与 core 的 COLOR_ALLOW_TRANSPARENT 一致）
            let transparent_ok = hex == "transparent";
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
        // 斗图搜索 API Key：不入配置文件（避免被同步/提交），单独存
        // <user>/.heng/memecub.key，core 的 meme::api_key 直接读它。
        "meme.key.get" => {
            let p = user.join(".heng/memecub.key");
            let key = std::fs::read_to_string(p).unwrap_or_default();
            Ok(json!({ "key": key.trim() }))
        }
        "meme.key.set" => {
            let key = args
                .get("key")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let dir = user.join(".heng");
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let p = dir.join("memecub.key");
            if key.is_empty() {
                let _ = std::fs::remove_file(&p);
            } else {
                std::fs::write(&p, &key).map_err(|e| e.to_string())?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
                }
            }
            Ok(json!({}))
        }
        // 候选行为开关：core 的功能位（heng/ 前缀），走同一条 option 命令，
        // core 只记录不灌 librime，下一键起生效
        "feature.set" => {
            let key = match args.get("key").and_then(|x| x.as_str()).unwrap_or("") {
                "english_priority" => "heng/english_priority",
                "emoji_candidates" => "heng/emoji_candidates",
                _ => return Err("未知开关".into()),
            };
            let on = args.get("on").and_then(|x| x.as_bool()).unwrap_or(false);
            cfg.push_cmd(&format!("option {key} {}", if on { 1 } else { 0 }))?;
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
        "openMode": read_open_mode(user),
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

/// 设置打开方式：window（自有窗口，默认）/ browser（浏览器）
fn open_mode_path(user: &Path) -> PathBuf {
    user.join(".heng/open_mode")
}

fn read_open_mode(user: &Path) -> String {
    std::fs::read_to_string(open_mode_path(user))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| s == "window" || s == "browser")
        .unwrap_or_else(|| "window".into())
}

fn write_open_mode(user: &Path, mode: &str) -> Result<(), String> {
    if mode != "window" && mode != "browser" {
        return Err("未知打开方式".into());
    }
    let dir = user.join(".heng");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    std::fs::write(open_mode_path(user), mode).map_err(|e| e.to_string())
}

/// 把端口/token/窗口状态写给外壳（原子写：先写 .tmp 再 rename）
fn write_ready(user: &Path, path: Option<&Path>, port: u16, token: &str, window: bool) {
    let body = json!({ "port": port, "token": token, "window": window }).to_string();
    let mut targets: Vec<PathBuf> = vec![user.join(".heng/settings.ready")];
    if let Some(p) = path {
        targets.push(p.to_path_buf());
    }
    for p in targets {
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = p.with_extension("tmp");
        if std::fs::write(&tmp, &body).is_ok() {
            let _ = std::fs::rename(&tmp, &p);
        }
    }
}

/// 没有窗口时保活：30 分钟无人访问就退出
fn serve_loop(server: &http::Server) {
    loop {
        std::thread::sleep(Duration::from_secs(20));
        if server.idle_secs() > 30 * 60 {
            return;
        }
    }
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

#[cfg(target_os = "linux")]
fn cleanup(user: &Path) {
    remove_socket(user);
    let _ = std::fs::remove_file(user.join(".heng/settings.ready"));
    let mut p = std::env::temp_dir();
    p.push(format!("heng-settings-{}.html", std::process::id()));
    let _ = std::fs::remove_file(p);
}

#[cfg(not(target_os = "linux"))]
fn cleanup(user: &Path) {
    remove_socket(user);
    // 就绪文件代表「窗口/接口还活着」：退出时删掉，否则外壳会把旧文件当成窗口已开
    let _ = std::fs::remove_file(user.join(".heng/settings.ready"));
}

fn remove_socket(user: &Path) {
    let _ = std::fs::remove_file(user.join(".heng/settings.sock"));
}

#[cfg(unix)]
fn notify_existing(user: &Path, page: Option<&str>) -> bool {
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    let path = user.join(".heng/settings.sock");
    if let Ok(mut s) = UnixStream::connect(&path) {
        // 带页名时让已有实例切页（菜单「关于」走这条）
        let msg = match page {
            Some(p) => format!("page:{p}\n"),
            None => "show\n".to_string(),
        };
        let _ = s.write_all(msg.as_bytes());
        return true;
    }
    false
}

#[cfg(not(unix))]
fn notify_existing(_user: &Path, _page: Option<&str>) -> bool {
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
            let mut buf = [0u8; 64];
            let mut c = conn;
            let n = c.read(&mut buf).unwrap_or(0);
            let msg = String::from_utf8_lossy(&buf[..n]);
            let msg = msg.trim();
            let ev = match msg.strip_prefix("page:") {
                Some(p) if !p.is_empty() => UserEvent::ShowPage(p.to_string()),
                _ => UserEvent::Show,
            };
            let _ = proxy.send_event(ev);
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
