//! 设置 HTTP 服务：跑在输入法进程里，懒启动、常驻到进程退出。
//!
//! - 只绑 127.0.0.1，随机端口 + 随机 token；
//! - 页面就是 settings-app 的 index.html + app.js（编译期内联）；
//! - 所有命令走 heng-settings-core 的 dispatch，和窗口里完全同一套逻辑；
//! - 每个请求 catch_unwind：设置代码 panic 不能把输入法带走。

use crate::LockExt;
use std::ffi::CStr;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Mutex, OnceLock};

use serde_json::Value;

const INDEX_HTML: &str = include_str!("../../settings-app/ui/index.html");
const APP_JS: &str = include_str!("../../settings-app/ui/app.js");

struct Server {
    port: u16,
    token: String,
}

static SLOT: OnceLock<Mutex<Option<Server>>> = OnceLock::new();

fn slot() -> &'static Mutex<Option<Server>> {
    SLOT.get_or_init(|| Mutex::new(None))
}

/// 懒启动：第一次调用时 bind，之后一直复用。
pub fn ensure() -> Option<(u16, String)> {
    let mut g = slot().lock_unpoisoned();
    if let Some(s) = g.as_ref() {
        return Some((s.port, s.token.clone()));
    }
    match start() {
        Ok(s) => {
            crate::ui::ui_log(&format!("settings http: 127.0.0.1:{}", s.port));
            let out = (s.port, s.token.clone());
            *g = Some(s);
            Some(out)
        }
        Err(e) => {
            crate::ui::ui_log(&format!("settings http 启动失败: {e}"));
            None
        }
    }
}

/// 带 token 的页面地址；page 为 None 时落在默认页
pub fn url(page: Option<&str>) -> Option<String> {
    let (port, token) = ensure()?;
    let mut s = format!("http://127.0.0.1:{port}/?t={token}");
    if let Some(p) = page {
        if !p.is_empty() {
            s.push_str("&page=");
            s.push_str(&urlencode(p));
        }
    }
    Some(s)
}

fn start() -> std::io::Result<Server> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let token = random_token();
    let tok = token.clone();
    std::thread::Builder::new()
        .name("heng-settings-http".into())
        .spawn(move || {
            for stream in listener.incoming() {
                let Ok(s) = stream else { continue };
                let tok = tok.clone();
                std::thread::spawn(move || {
                    let _ = handle(s, &tok);
                });
            }
        })?;
    Ok(Server { port, token })
}

fn random_token() -> String {
    let mut buf = [0u8; 16];
    if getrandom::fill(&mut buf).is_err() {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        for (i, b) in buf.iter_mut().enumerate() {
            *b = ((t >> (i * 8)) & 0xFF) as u8;
        }
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// 排查用：把请求记到 user/.heng/http.log（1MB 上限，自用）
fn log_req(line: &str) {
    let Some(dir) = crate::global::engine().ok().map(|e| e.user_data_dir().join(".heng")) else {
        return;
    };
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("http.log");
    if std::fs::metadata(&path).map(|m| m.len() > 1_000_000).unwrap_or(false) {
        let _ = std::fs::remove_file(&path);
    }
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{line}");
    }
}

fn handle(mut s: TcpStream, token: &str) -> std::io::Result<()> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        let n = s.read(&mut tmp)?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if buf.len() > 64 * 1024 {
            return respond(&mut s, 431, "text/plain", b"header too large");
        }
    }
    let head_end = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.split("\r\n");
    let Some(req_line) = lines.next() else {
        return respond(&mut s, 400, "text/plain", b"bad");
    };
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/").to_string();

    let mut headers: Vec<(String, String)> = Vec::new();
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    let hdr = |name: &str| -> Option<String> {
        headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
    };

    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target.clone(), String::new()),
    };

    if let Some(o) = hdr("origin") {
        if !o.is_empty() && !origin_is_local(&o) {
            return respond(&mut s, 403, "text/plain", b"forbidden");
        }
    }

    // 每秒一次的 state.poll 不记，否则日志一直在刷
    let quiet = path == "/api" && buf.windows(8).any(|w| w == b"state.po");
    if !quiet {
        log_req(&format!(
            "{method} {path} origin={} token={}",
            hdr("origin").unwrap_or_else(|| "-".into()),
            hdr("x-heng-token")
                .map(|t| if t == token { "ok" } else { "BAD" })
                .unwrap_or_else(|| {
                    if query_param(&query, "t").as_deref() == Some(token) { "ok" } else { "none" }
                        .into()
                })
        ));
    }

    if method == "GET" && (path == "/" || path == "/index.html") {
        if query_param(&query, "t").as_deref() != Some(token) {
            log_req("  -> 403 token");
            return respond(&mut s, 403, "text/plain", b"token required");
        }
        let page = query_param(&query, "page");
        let html = render_page(token, page.as_deref());
        return respond(&mut s, 200, "text/html; charset=utf-8", html.as_bytes());
    }

    if method == "POST" && path == "/api" {
        if hdr("x-heng-token").as_deref() != Some(token) {
            log_req("  -> 403 api token");
            return respond(&mut s, 403, "application/json", br#"{"ok":false,"error":"token"}"#);
        }
        let len: usize = hdr("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
        if len > 64 * 1024 * 1024 {
            return respond(&mut s, 413, "text/plain", b"too large");
        }
        let mut body = buf[head_end..].to_vec();
        while body.len() < len {
            let n = s.read(&mut tmp)?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&tmp[..n]);
        }
        let text = String::from_utf8_lossy(&body[..len.min(body.len())]).to_string();
        let reply = api(&text);
        return respond(&mut s, 200, "application/json", reply.as_bytes());
    }

    respond(&mut s, 404, "text/plain", b"not found")
}

fn api(body: &str) -> String {
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return r#"{"id":0,"payload":{"ok":false,"error":"bad json"}}"#.to_string();
    };
    let id = v.get("id").and_then(|x| x.as_u64()).unwrap_or(0);
    let cmd = v.get("cmd").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let args = v.get("args").cloned().unwrap_or(Value::Null);

    let paths = match crate::global::engine() {
        Ok(e) => Some((
            e.user_data_dir().to_path_buf(),
            e.shared_data_dir().map(|p| p.to_path_buf()),
        )),
        Err(_) => None,
    };
    let Some((user, shared)) = paths else {
        return serde_json::json!({
            "id": id,
            "payload": { "ok": false, "error": "输入法还没准备好" }
        })
        .to_string();
    };

    // 设置代码出 panic 只影响这一个请求，不能把输入法进程带走
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // 个人信息补全页内嵌在设置窗口内，通过宿主注册的本机存储接口读写（不写入词库与云同步）。
        if cmd.starts_with("personal.") {
            return crate::capi::call_personal_handler(&cmd, &args);
        }
        heng_settings_core::dispatch(&cmd, &args, &user, shared.as_deref())
    }));
    let noisy = cmd == "state.poll";
    let payload = match result {
        Ok(Ok(data)) => {
            if !noisy {
                log_req(&format!("  api {cmd} -> ok"));
            }
            serde_json::json!({ "ok": true, "data": data })
        }
        Ok(Err(e)) => {
            if !noisy {
                log_req(&format!("  api {cmd} -> err: {e}"));
            }
            serde_json::json!({ "ok": false, "error": e })
        }
        Err(_) => {
            log_req(&format!("  api {cmd} -> PANIC"));
            serde_json::json!({ "ok": false, "error": "设置命令执行失败（内部错误）" })
        }
    };
    serde_json::json!({ "id": id, "payload": payload }).to_string()
}

fn render_page(token: &str, page: Option<&str>) -> String {
    let personal = cfg!(target_os = "macos") || crate::capi::has_personal_handler();
    let mut inject = format!(
        "<script>window.__hengToken=\"{token}\";window.__hengHttp=true;window.__hengPersonal={personal};</script>\n<script>\ntry{{\n{APP_JS}\n}}catch(e){{document.body.textContent='ERR: '+e;}}\n"
    );
    if let Some(p) = page {
        let safe: String = p.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect();
        if !safe.is_empty() {
            inject.push_str(&format!("window.__setPage && window.__setPage(\"{safe}\");\n"));
        }
    }
    inject.push_str("</script>\n</body>");
    INDEX_HTML.replacen("</body>", &inject, 1)
}

fn origin_is_local(origin: &str) -> bool {
    let rest = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"));
    let Some(rest) = rest else { return false };
    let host = rest.split('/').next().unwrap_or(rest);
    let host = host.rsplit_once(':').map(|(h, _)| h).unwrap_or(host);
    matches!(host, "127.0.0.1" | "localhost" | "[::1]" | "::1")
}

fn query_param(query: &str, name: &str) -> Option<String> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == name {
                return Some(percent_decode(v));
            }
        }
    }
    None
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        // 按**字节**取两位十六进制：直接切 &str 会在 '%' 后跟多字节字符时
        // 落到非 UTF-8 边界上 panic（整个请求线程死掉，且没有响应）
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn respond(s: &mut TcpStream, code: u16, ctype: &str, body: &[u8]) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {code} {}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        reason(code),
        body.len()
    );
    s.write_all(head.as_bytes())?;
    s.write_all(body)?;
    s.flush()
}

fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        _ => "Error",
    }
}

/// C ABI 用：把 page 参数转成 &str
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub fn page_from_cstr(p: *const std::os::raw::c_char) -> Option<String> {
    if p.is_null() {
        return None;
    }
    unsafe { CStr::from_ptr(p) }.to_str().ok().map(|s| s.to_string())
}
