//! heng-settings —— 设置窗口（wry + 内嵌 HTML）。
//!
//! 独立进程：不链接 librime。配置写 *.custom.yaml patch；
//! 运行时选项（ascii_punct 等）与运维动作通过 user/.heng/cmd 交给输入法进程。

// Windows 默认按 console 子系统链接，由外壳拉起时会多出一个黑色控制台窗口。
// 改成 GUI 子系统后没有控制台，启动失败也就没有 stderr —— 错误改写进
// %TEMP%\heng-settings.log（main 里统一兜）。
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use heng_settings_core::ipc_reply;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tao::dpi::LogicalSize;
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::window::WindowBuilder;
use wry::WebViewBuilder;

const HTML: &str = include_str!("../ui/index.html");
/// 内联 <script> 在 loadHTMLString 下不执行（实测），改由 Rust 注入
const APP_JS: &str = include_str!("../ui/app.js");

#[derive(Clone, Debug)]
enum UserEvent {
    /// 已有窗口换到新的设置地址（输入法进程重启后端口/token 变了）
    LoadUrl(String),
    Eval(String),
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

/// 窗口图标（标题栏 / 任务栏 / Alt+Tab）。
///
/// 取 macOS 设置窗同一枚 `HengSettings.icns` 的 256×256 帧（白底蓝图形），
/// 编进 exe，运行时解成 RGBA 交给 tao。不设的话标题栏左上角是系统默认的白框图标。
fn app_icon() -> Option<tao::window::Icon> {
    const PNG: &[u8] = include_bytes!("../assets/app-icon.png");
    let mut decoder = png::Decoder::new(std::io::Cursor::new(PNG));
    decoder.set_transformations(png::Transformations::EXPAND);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size().unwrap_or(0)];
    let info = reader.next_frame(&mut buf).ok()?;
    if info.color_type != png::ColorType::Rgba || info.bit_depth != png::BitDepth::Eight {
        return None;
    }
    buf.truncate(info.buffer_size());
    tao::window::Icon::from_rgba(buf, info.width, info.height).ok()
}

fn main() -> wry::Result<()> {
    let r = run();
    if let Err(e) = &r {
        // GUI 子系统没有 stderr（外壳拉起时也没有终端可看）：失败必须落盘，
        // 否则表现为「点了设置没反应」。WebView2 缺失就落在这里。
        let mut p = std::env::temp_dir();
        p.push("heng-settings.log");
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&p)
            .and_then(|mut f| {
                use std::io::Write;
                writeln!(f, "[{stamp}] 启动失败: {e}")
            });
    }
    r
}

fn run() -> wry::Result<()> {
    let mut user = default_user_dir();
    let mut shared: Option<PathBuf> = None;
    let mut start_page: Option<String> = None;
    // 输入法进程给的设置页地址（core 里的 HTTP 服务）；给了就只当窗口壳用
    let mut start_url: Option<String> = None;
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
            "--url" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    start_url = Some(v.clone());
                }
            }
            _ => {}
        }
        i += 1;
    }

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    if notify_existing(&user, start_page.as_deref(), start_url.as_deref()) {
        return Ok(());
    }
    spawn_show_listener(&user, proxy.clone());

    let builder = WindowBuilder::new()
        .with_title("衡 · 设置")
        .with_window_icon(app_icon())
        .with_inner_size(LogicalSize::new(780.0, 580.0))
        .with_min_inner_size(LogicalSize::new(700.0, 500.0));
    // tao 的 with_window_icon 只写 ICON_SMALL（标题栏那枚）；任务栏与 Alt+Tab 读
    // ICON_BIG，得走 Windows 扩展单独设。不设则任务栏退回 exe 的图标资源，
    // 而本 exe 没有图标资源，画出来就是系统默认的白框。
    #[cfg(target_os = "windows")]
    let builder = {
        use tao::platform::windows::WindowBuilderExtWindows;
        builder.with_taskbar_icon(app_icon())
    };
    // 窗口建不出来（缺 WebView2 运行时、GTK 环境异常等）就退出，
    // 外壳会收到启动失败并退回浏览器
    let window = match builder.build(&event_loop) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("[settings] 创建窗口失败: {e}");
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
    let url = if let Some(u) = &start_url {
        u.clone()
    } else {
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
    // Windows/WebView2：默认用户数据目录在 exe 同级（EBWebView），而本 exe 装进
    // Program Files 后那里不可写 —— 环境创建失败，窗口直接空白，且没有任何提示。
    // 显式指到 %LOCALAPPDATA%\HengIME\settings-webview（每用户可写、跨启动稳定）。
    #[cfg(target_os = "windows")]
    let mut web_ctx = {
        let dir = std::env::var_os("LOCALAPPDATA")
            .map(|p| PathBuf::from(p).join("HengIME").join("settings-webview"));
        if let Some(d) = &dir {
            let _ = std::fs::create_dir_all(d);
        }
        wry::WebContext::new(dir)
    };
    #[cfg(target_os = "windows")]
    let builder = match &start_url {
        Some(u) => WebViewBuilder::new_with_web_context(&mut web_ctx).with_url(u.as_str()),
        None => WebViewBuilder::new_with_web_context(&mut web_ctx).with_html(HTML),
    };
    #[cfg(target_os = "macos")]
    let builder = match &start_url {
        Some(u) => WebViewBuilder::new().with_url(u.as_str()),
        None => WebViewBuilder::new().with_html(HTML),
    };
    // Linux/GTK：窗口必须先 realize（有 GdkWindow）再建 WebView，否则
    // webview 挂不上去、页面永远不加载（表现就是空白）。
    #[cfg(target_os = "linux")]
    window.set_visible(true);
    // --url 模式页面由输入法进程提供，脚本已经在页面里，不再注入
    let from_url = start_url.is_some();
    let builder = builder
        .with_on_page_load_handler(move |event, _url| {
            if matches!(event, wry::PageLoadEvent::Finished) {
                if !from_url {
                    #[cfg(not(target_os = "linux"))]
                    {
                        let _ = load_proxy.send_event(UserEvent::Eval(app_js.clone()));
                    }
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
    // 输入法重启后端口/token 会变：每 2 秒看一眼外壳写的地址文件，变了就换过去。
    // 不能只靠 Reopen —— 窗口还开着时 macOS 不会再发 Reopen（只激活），
    // 那样第一次打开会一直用旧地址，直到关窗重开。
    let mut loaded_url: Option<String> = start_url.clone();
    let mut next_url_check = Instant::now() + Duration::from_secs(2);
    let keepalive: u64 = std::env::var("HENG_SETTINGS_KEEPALIVE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60);
    let mut deadline: Option<Instant> = None;


    event_loop.run(move |event, _, control_flow| {
        *control_flow = match deadline {
            Some(d) => ControlFlow::WaitUntil(d),
            None => ControlFlow::WaitUntil(next_url_check),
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
                // 地址文件变了就换页面（输入法重启后端口/token 变了）
                if Instant::now() >= next_url_check {
                    next_url_check = Instant::now() + Duration::from_secs(2);
                    if let Some(u) = read_url_file(&user) {
                        if loaded_url.as_deref() != Some(u.as_str()) {
                            loaded_url = Some(u.clone());
                            let _ = webview.load_url(&u);
                        }
                    }
                }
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
                // 输入法重启后端口/token 会变；外壳把新地址写在 user/.heng/settings.url。
                // 已运行的实例只会收到 Reopen（LaunchServices 不会再起进程），
                // 所以这里按文件重新加载，而不是只刷新旧地址。
                match read_url_file(&user) {
                    Some(u) => {
                        let _ = webview.load_url(&u);
                    }
                    None => {
                        let _ = webview.evaluate_script("window.__reload && window.__reload()");
                    }
                }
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
            Event::UserEvent(UserEvent::LoadUrl(u)) => {
                let _ = webview.load_url(&u);
                window.set_visible(true);
                window.set_focus();
            }
            Event::UserEvent(UserEvent::Eval(js)) => {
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
    let (id, payload) = ipc_reply(body, user, shared);
    let _ = proxy.send_event(UserEvent::Eval(format!(
        "window.__reply({id}, {payload})"
    )));
}

#[cfg(target_os = "linux")]
fn cleanup(user: &Path) {
    remove_socket(user);
    let mut p = std::env::temp_dir();
    p.push(format!("heng-settings-{}.html", std::process::id()));
    let _ = std::fs::remove_file(p);
}

#[cfg(not(target_os = "linux"))]
fn cleanup(user: &Path) {
    remove_socket(user);
}

/// 外壳写下的最新设置页地址（输入法重启后换端口/token 用）
fn read_url_file(user: &Path) -> Option<String> {
    let s = std::fs::read_to_string(user.join(".heng/settings.url")).ok()?;
    let s = s.trim().to_string();
    if s.starts_with("http://127.0.0.1:") { Some(s) } else { None }
}

fn remove_socket(user: &Path) {
    let _ = std::fs::remove_file(user.join(".heng/settings.sock"));
    #[cfg(windows)]
    let _ = std::fs::remove_file(port_file(user));
}

#[cfg(unix)]
fn notify_existing(user: &Path, page: Option<&str>, url: Option<&str>) -> bool {
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    let path = user.join(".heng/settings.sock");
    if let Ok(mut s) = UnixStream::connect(&path) {
        // 优先把新地址发过去：输入法重启后端口/token 会变，旧窗口得跟着换
        let msg = match url {
            Some(u) => format!("url:{u}\n"),
            None => match page {
                Some(p) => format!("page:{p}\n"),
                None => "show\n".to_string(),
            },
        };
        let _ = s.write_all(msg.as_bytes());
        return true;
    }
    false
}

/// Windows 没有 unix socket：单实例改走环回 TCP。端口不固定（进程每次启动
/// 让系统分配），写进 `<user>/.heng/settings.port`，后启动的实例按文件连上去。
/// 绑定 127.0.0.1 而非 0.0.0.0，同机其它用户连不上。
#[cfg(windows)]
fn port_file(user: &Path) -> PathBuf {
    user.join(".heng/settings.port")
}

#[cfg(windows)]
fn notify_existing(user: &Path, page: Option<&str>, url: Option<&str>) -> bool {
    use std::io::Write;
    use std::net::TcpStream;
    let Ok(text) = std::fs::read_to_string(port_file(user)) else {
        return false;
    };
    let Ok(port) = text.trim().parse::<u16>() else {
        return false;
    };
    let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)) else {
        return false;
    };
    let msg = match url {
        Some(u) => format!("url:{u}\n"),
        None => match page {
            Some(p) => format!("page:{p}\n"),
            None => "show\n".to_string(),
        },
    };
    s.write_all(msg.as_bytes()).is_ok()
}

#[cfg(windows)]
fn spawn_show_listener(user: &Path, proxy: EventLoopProxy<UserEvent>) {
    use std::io::Read;
    use std::net::TcpListener;
    let dir = user.join(".heng");
    let _ = std::fs::create_dir_all(&dir);
    let Ok(listener) = TcpListener::bind(("127.0.0.1", 0)) else {
        return;
    };
    let Ok(addr) = listener.local_addr() else { return };
    let _ = std::fs::write(port_file(user), addr.port().to_string());
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let mut buf = [0u8; 1024];
            let mut c = conn;
            let n = c.read(&mut buf).unwrap_or(0);
            let msg = String::from_utf8_lossy(&buf[..n]).trim().to_string();
            let ev = match msg.strip_prefix("url:") {
                Some(u) if !u.is_empty() => UserEvent::LoadUrl(u.to_string()),
                _ => match msg.strip_prefix("page:") {
                    Some(p) if !p.is_empty() => UserEvent::ShowPage(p.to_string()),
                    _ => UserEvent::Show,
                },
            };
            let _ = proxy.send_event(ev);
        }
    });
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
            let mut buf = [0u8; 1024];
            let mut c = conn;
            let n = c.read(&mut buf).unwrap_or(0);
            let msg = String::from_utf8_lossy(&buf[..n]);
            let msg = msg.trim();
            let ev = match msg.strip_prefix("url:") {
                Some(u) if !u.is_empty() => UserEvent::LoadUrl(u.to_string()),
                _ => match msg.strip_prefix("page:") {
                    Some(p) if !p.is_empty() => UserEvent::ShowPage(p.to_string()),
                    _ => UserEvent::Show,
                },
            };
            let _ = proxy.send_event(ev);
        }
    });
}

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

