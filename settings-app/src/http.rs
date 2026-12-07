//! 本地 HTTP 接口：给浏览器打开设置页用，和窗口模式共用同一套 dispatch。
//!
//! - 只绑 127.0.0.1，随机端口 + 随机 token（写进 ready 文件给外壳读）；
//! - 所有 API 要求请求头 X-Heng-Token，并校验 Origin（空或同源），防别的网页乱调；
//! - 页面就是 ui/index.html，把 app.js 内联进去（浏览器里没有 window.ipc，
//!   由 app.js 自己切到 fetch）。

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

pub type Dispatch =
  dyn Fn(&str, &serde_json::Value) -> Result<serde_json::Value, String> + Send + Sync;

pub struct Server {
  pub port: u16,
  pub token: String,
  last_hit: Arc<AtomicU64>,
}

impl Server {
  /// 最近一次请求到现在过了多少秒（供无请求自动退出用）
  pub fn idle_secs(&self) -> u64 {
    now_secs().saturating_sub(self.last_hit.load(Ordering::Relaxed))
  }
}

fn now_secs() -> u64 {
  SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn random_token() -> String {
  let mut buf = [0u8; 16];
  if getrandom::fill(&mut buf).is_err() {
    let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let p = &buf as *const _ as u128;
    for (i, b) in buf.iter_mut().enumerate() {
      *b = (((t >> (i * 8)) as u64 ^ (p >> (i * 3)) as u64) & 0xFF) as u8;
    }
  }
  buf.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn start(
  dispatch: Arc<Dispatch>,
  index_html: &'static str,
  app_js: &'static str,
  user: std::path::PathBuf,
) -> std::io::Result<Server> {
  let listener = TcpListener::bind("127.0.0.1:0")?;
  let port = listener.local_addr()?.port();
  let token = random_token();
  let last_hit = Arc::new(AtomicU64::new(now_secs()));

  let tok = token.clone();
  let last = last_hit.clone();
  std::thread::spawn(move || {
    for stream in listener.incoming() {
      let Ok(s) = stream else { continue };
      let tok = tok.clone();
      let dispatch = dispatch.clone();
      let last = last.clone();
      let user = user.clone();
      std::thread::spawn(move || {
        let _ = handle(s, &tok, dispatch, last, index_html, app_js, &user);
      });
    }
  });

  Ok(Server { port, token, last_hit })
}

fn handle(
  mut s: TcpStream,
  token: &str,
  dispatch: Arc<Dispatch>,
  last: Arc<AtomicU64>,
  index_html: &'static str,
  app_js: &'static str,
  user: &std::path::Path,
) -> std::io::Result<()> {
  last.store(now_secs(), Ordering::Relaxed);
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
  let Some(req_line) = lines.next() else { return respond(&mut s, 400, "text/plain", b"bad") };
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

  let port = s.local_addr().map(|a| a.port()).unwrap_or(0);
  let origin = hdr("origin").unwrap_or_else(|| "无".into());
  let has_token = hdr("x-heng-token").is_some() || query_param(&query, "t").is_some();
  log_req(
    user,
    &format!("{method} {path} origin={origin} token={has_token} ua={}", hdr("user-agent").unwrap_or_else(|| "-".into())),
  );

  if let Some(o) = hdr("origin") {
    // 只要求「来自本机页面」。Edge/Safari 的 Origin 有时省掉端口
    //（实测发来的是 http://127.0.0.1 而不是 http://127.0.0.1:56304），
    // 所以按主机名判断，不看端口。
    let ok = o.is_empty() || origin_is_local(&o);
    if !ok {
      log_req(user, &format!("  blocked origin={o}"));
      return respond(&mut s, 403, "text/plain", b"forbidden");
    }
  }

  if method == "GET" && (path == "/" || path == "/index.html") {
    if query_param(&query, "t").as_deref() != Some(token) {
      return respond(&mut s, 403, "text/plain", b"token required");
    }
    let page = query_param(&query, "page");
    let html = render_page(index_html, app_js, token, page.as_deref());
    return respond(&mut s, 200, "text/html; charset=utf-8", html.as_bytes());
  }

  if method == "POST" && path == "/api" {
    if hdr("x-heng-token").as_deref() != Some(token) {
      return respond(&mut s, 403, "application/json", br#"{"ok":false,"error":"token"}"#);
    }
    let len: usize = hdr("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    if len > 4 * 1024 * 1024 {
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
    let reply = api(&text, &dispatch);
    return respond(&mut s, 200, "application/json", reply.as_bytes());
  }

  respond(&mut s, 404, "text/plain", b"not found")
}

/// 排查用：把每个请求记到 user/.heng/http.log（超过 1MB 清一次）
fn log_req(user: &std::path::Path, line: &str) {
  let dir = user.join(".heng");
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

fn origin_is_local(origin: &str) -> bool {
  let rest = origin.strip_prefix("http://").or_else(|| origin.strip_prefix("https://"));
  let Some(rest) = rest else { return false };
  let host = rest.split('/').next().unwrap_or(rest);
  let host = host.rsplit_once(':').map(|(h, _)| h).unwrap_or(host);
  matches!(host, "127.0.0.1" | "localhost" | "[::1]" | "::1")
}

fn api(body: &str, dispatch: &Arc<Dispatch>) -> String {
  let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
    return r#"{"id":0,"payload":{"ok":false,"error":"bad json"}}"#.to_string();
  };
  let id = v.get("id").and_then(|x| x.as_u64()).unwrap_or(0);
  let cmd = v.get("cmd").and_then(|x| x.as_str()).unwrap_or("");
  let args = v.get("args").cloned().unwrap_or(serde_json::Value::Null);
  let payload = match dispatch(cmd, &args) {
    Ok(data) => serde_json::json!({ "ok": true, "data": data }),
    Err(e) => serde_json::json!({ "ok": false, "error": e }),
  };
  serde_json::json!({ "id": id, "payload": payload }).to_string()
}

fn render_page(index: &str, app_js: &str, token: &str, page: Option<&str>) -> String {
  let mut inject = format!(
    "<script>window.__hengToken=\"{token}\";window.__hengHttp=true;</script>\n<script>\ntry{{\n{app_js}\n}}catch(e){{document.body.textContent='ERR: '+e;}}\n"
  );
  if let Some(p) = page {
    inject.push_str(&format!("window.__setPage && window.__setPage(\"{p}\");\n"));
  }
  inject.push_str("</script>\n</body>");
  index.replacen("</body>", &inject, 1)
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
    if bytes[i] == b'%' && i + 2 < bytes.len() {
      if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
        out.push(v);
        i += 3;
        continue;
      }
    }
    out.push(bytes[i]);
    i += 1;
  }
  String::from_utf8_lossy(&out).to_string()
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
