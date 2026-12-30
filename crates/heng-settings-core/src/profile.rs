//! 设备配置备份：把本机个性化设置打包成 JSON，存到同步服务端（每设备一份）。
//!
//! 备份范围（只设置，不含词库/凭据/缓存）：
//! - 用户目录根下的 `*.custom.yaml`（方案顺序、快捷键、标点、外观）
//! - `custom_phrase.txt`（自定义短语，用户自己写的词条）
//! - `heng_options.yaml`（运行时选项与功能位）
//! - `.heng/open_mode`（窗口/浏览器，按设备记）
//!
//! 不备份：`.heng/sync.yaml`（凭据）、`memecub.key`（密钥）、词库与缓存、
//! `installation.yaml`（设备身份）。服务端只存 JSON 文本，不解析内容。
//!
//! 归属模型是**每设备一份**：重装后 installation_id 会变，需要在设置页
//! 「配置备份」里从列表挑一台旧设备恢复。

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::dispatch::{sync_login, write_open_mode};

/// 单份备份上限（与服务端的 512KB 上限留余量）
const MAX_TOTAL: usize = 256 * 1024;
const MAX_FILE: usize = 64 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Doc {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub files: BTreeMap<String, String>,
    #[serde(default)]
    pub open_mode: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Meta {
    pub installation_id: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub platform: String,
    pub updated_at: i64,
    #[serde(default)]
    pub size: i64,
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(3))
        .timeout_read(Duration::from_secs(5))
        .timeout_write(Duration::from_secs(5))
        .build()
}

fn http_err(e: ureq::Error) -> String {
    match e {
        ureq::Error::Status(code, resp) => {
            let v: serde_json::Value = resp.into_json().unwrap_or(serde_json::Value::Null);
            let msg = v
                .get("error")
                .and_then(|x| x.as_str())
                .unwrap_or("请求失败");
            format!("HTTP {code}：{msg}")
        }
        ureq::Error::Transport(t) => t.to_string(),
    }
}

fn valid_installation_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// `installation.yaml` 里的 `installation_id`（core 维护）。
pub fn installation_id(user: &Path) -> Option<String> {
    let text = std::fs::read_to_string(user.join("installation.yaml")).ok()?;
    let v: serde_yaml::Value = serde_yaml::from_str(&text).ok()?;
    let id = v
        .get(serde_yaml::Value::from("installation_id"))
        .and_then(|x| x.as_str())?
        .trim()
        .to_string();
    valid_installation_id(&id).then_some(id)
}

/// 文件名白名单：只收根目录的设置文件，挡掉路径穿越。
fn allowed_name(name: &str) -> bool {
    name == "heng_options.yaml"
        || name == "custom_phrase.txt"
        || (name.ends_with(".custom.yaml")
            && name.len() > ".custom.yaml".len()
            && name.len() <= 128
            && !name.contains('/')
            && !name.contains('\\')
            && !name.contains(".."))
}

fn collect_files(user: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut total = 0usize;
    let Ok(rd) = std::fs::read_dir(user) else {
        return out;
    };
    for entry in rd.flatten() {
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !allowed_name(&name) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        if text.len() > MAX_FILE || total + text.len() > MAX_TOTAL {
            continue;
        }
        total += text.len();
        out.insert(name, text);
    }
    out
}

fn read_open_mode(user: &Path) -> Option<String> {
    let s = std::fs::read_to_string(user.join(".heng/open_mode")).ok()?;
    let s = s.trim();
    (s == "window" || s == "browser").then(|| s.to_string())
}

/// 把本机设置打包（不联网）。
pub fn build(user: &Path) -> Doc {
    Doc {
        version: 1,
        files: collect_files(user),
        open_mode: read_open_mode(user),
    }
}

fn save_with_mode(user: &Path, if_absent: bool) -> Result<i64, String> {
    let (server, token) = sync_login(user).ok_or("还没登录同步账号")?;
    let id = installation_id(user).ok_or("读不到 installation_id")?;
    let body = serde_json::to_string(&build(user)).map_err(|e| e.to_string())?;
    let url = if if_absent {
        format!(
            "{}/api/account/profiles/{id}?if_absent=1",
            server.trim_end_matches('/')
        )
    } else {
        format!("{}/api/account/profiles/{id}", server.trim_end_matches('/'))
    };
    let resp: serde_json::Value = agent()
        .put(&url)
        .set("Authorization", &format!("Bearer {token}"))
        .set("Content-Type", "application/json")
        .send_string(&body)
        .map_err(http_err)?
        .into_json()
        .map_err(|e| e.to_string())?;
    resp.get("updated_at")
        .and_then(|x| x.as_i64())
        .ok_or_else(|| "服务端没有返回更新时间".to_string())
}

/// 上传本机配置（整份覆盖本设备的那一份）。
pub fn save(user: &Path) -> Result<i64, String> {
    save_with_mode(user, false)
}

/// 仅在云端尚无本设备备份时上传基线配置（固定硬件 ID 设备重装登录后避免空白覆盖旧备份）。
pub fn save_if_absent(user: &Path) -> Result<i64, String> {
    save_with_mode(user, true)
}

/// 列出本账号下所有设备的配置备份。
pub fn list(user: &Path) -> Result<Vec<Meta>, String> {
    let (server, token) = sync_login(user).ok_or("还没登录同步账号")?;
    let resp: serde_json::Value = agent()
        .get(&format!("{}/api/account/profiles", server.trim_end_matches('/')))
        .set("Authorization", &format!("Bearer {token}"))
        .call()
        .map_err(http_err)?
        .into_json()
        .map_err(|e| e.to_string())?;
    let arr = resp
        .get("profiles")
        .and_then(|x| x.as_array())
        .ok_or_else(|| "服务端返回格式不对".to_string())?;
    serde_json::from_value(serde_json::Value::Array(arr.clone())).map_err(|e| e.to_string())
}

/// 取一份备份。
pub fn fetch(user: &Path, id: &str) -> Result<Doc, String> {
    if !valid_installation_id(id) {
        return Err("installation_id 格式非法".into());
    }
    let (server, token) = sync_login(user).ok_or("还没登录同步账号")?;
    agent()
        .get(&format!(
            "{}/api/account/profiles/{id}",
            server.trim_end_matches('/')
        ))
        .set("Authorization", &format!("Bearer {token}"))
        .call()
        .map_err(http_err)?
        .into_json()
        .map_err(|e| e.to_string())
}

/// 删掉一份备份。
pub fn delete(user: &Path, id: &str) -> Result<(), String> {
    if !valid_installation_id(id) {
        return Err("installation_id 格式非法".into());
    }
    let (server, token) = sync_login(user).ok_or("还没登录同步账号")?;
    agent()
        .delete(&format!(
            "{}/api/account/profiles/{id}",
            server.trim_end_matches('/')
        ))
        .set("Authorization", &format!("Bearer {token}"))
        .call()
        .map_err(http_err)?;
    Ok(())
}

/// 应用一份备份：只写白名单内的设置文件，返回写入个数。
pub fn apply(user: &Path, doc: &Doc) -> Result<usize, String> {
    let mut n = 0usize;
    for (name, text) in &doc.files {
        if !allowed_name(name) || text.len() > MAX_FILE {
            continue;
        }
        let path = user.join(name);
        let tmp = path.with_file_name(format!("{name}.restore"));
        std::fs::write(&tmp, text).map_err(|e| format!("写 {name} 失败：{e}"))?;
        std::fs::rename(&tmp, &path).map_err(|e| format!("替换 {name} 失败：{e}"))?;
        n += 1;
    }
    if let Some(mode) = doc.open_mode.as_deref() {
        if mode == "window" || mode == "browser" {
            let _ = write_open_mode(user, mode);
        }
    }
    Ok(n)
}

/// 设置改动后延迟上传（合并连续改动：只让最后一次真正发请求）。
static SAVE_SEQ: AtomicU64 = AtomicU64::new(0);

fn spawn_save_inner(user: &Path, if_absent: bool) {
    let user = user.to_path_buf();
    let seq = SAVE_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(400));
        // 期间又有改动：让更新的那次去传，避免旧快照后到覆盖新快照
        if SAVE_SEQ.load(Ordering::SeqCst) != seq {
            return;
        }
        let _ = save_with_mode(&user, if_absent);
    });
}

pub fn spawn_save(user: &Path) {
    spawn_save_inner(user, false);
}

/// 登录后延迟上传基线配置：云端已有该设备备份时跳过不覆盖。
pub fn spawn_save_if_absent(user: &Path) {
    spawn_save_inner(user, true);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!(
            "heng-profile-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(d.join(".heng")).unwrap();
        d
    }

    #[test]
    fn collects_only_settings_files() {
        let dir = tmp_dir("collect");
        std::fs::write(dir.join("weasel.custom.yaml"), "patch: {}\n").unwrap();
        std::fs::write(dir.join("rime_ice.custom.yaml"), "patch: {}\n").unwrap();
        std::fs::write(dir.join("heng_options.yaml"), "options:\n").unwrap();
        std::fs::write(dir.join("custom_phrase.txt"), "你好\tni3hao3\t1\n").unwrap();
        std::fs::write(dir.join("sync.yaml"), "token: x\n").unwrap();
        std::fs::write(dir.join("installation.yaml"), "installation_id: linux-x-ABCDEF\n").unwrap();
        std::fs::write(dir.join(".heng/open_mode"), "browser\n").unwrap();
        let doc = build(&dir);
        assert!(doc.files.contains_key("weasel.custom.yaml"));
        assert!(doc.files.contains_key("rime_ice.custom.yaml"));
        assert!(doc.files.contains_key("heng_options.yaml"));
        assert!(doc.files.contains_key("custom_phrase.txt"));
        assert!(!doc.files.contains_key("sync.yaml"));
        assert!(!doc.files.contains_key("installation.yaml"));
        assert_eq!(doc.open_mode.as_deref(), Some("browser"));
        let _ = std::fs::remove_dir_all(&dir);
    }

#[test]
    fn save_puts_profile_with_bearer_and_reads_timestamp() {
        use std::io::{Read, Write};
        let dir = tmp_dir("save");
        std::fs::write(
            dir.join("installation.yaml"),
            "installation_id: linux-test-ABCDEF\n",
        )
        .unwrap();
        std::fs::write(dir.join("weasel.custom.yaml"), "patch:\n").unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::fs::write(
            dir.join(".heng/sync.yaml"),
            format!(
                "server_url: 'http://{addr}'\nusername: 'u'\ntoken: 't0k'\nenabled: true\ninterval_secs: 1800\n"
            ),
        )
        .unwrap();
        let h = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 2048];
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = s.read(&mut tmp).unwrap();
                if n == 0 { break; }
                buf.extend_from_slice(&tmp[..n]);
            }
            let req = String::from_utf8_lossy(&buf).to_ascii_lowercase();
            assert!(req.starts_with("put /api/account/profiles/linux-test-abcdef"), "{req}");
            assert!(req.contains("authorization: bearer t0k"), "{req}");
            // 按 Content-Length 续读 body（可能已经和请求头一起到达）
            let head_end = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
            let len: usize = buf[..head_end]
                .split(|b| *b == b'\n')
                .find_map(|l| {
                    let l = String::from_utf8_lossy(l).to_ascii_lowercase();
                    l.strip_prefix("content-length:")
                        .map(|v| v.trim().parse().unwrap_or(0))
                })
                .unwrap_or(0);
            let mut body = buf[head_end..].to_vec();
            while body.len() < len {
                let n = s.read(&mut tmp).unwrap_or(0);
                if n == 0 {
                    break;
                }
                body.extend_from_slice(&tmp[..n]);
            }
            let body = String::from_utf8_lossy(&body).to_ascii_lowercase();
            assert!(body.contains("weasel.custom.yaml"), "body: {body}");
            let out = "{\"ok\":true,\"updated_at\":123}";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                out.len(),
                out
            );
            s.write_all(resp.as_bytes()).unwrap();
        });
        assert_eq!(save(&dir).unwrap(), 123);
        h.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_skips_path_traversal_and_writes_settings() {
        let dir = tmp_dir("apply");
        let mut doc = Doc::default();
        doc.files
            .insert("weasel.custom.yaml".into(), "patch:\n".into());
        doc.files.insert("../evil.yaml".into(), "x".into());
        assert_eq!(apply(&dir, &doc).unwrap(), 1);
        assert!(dir.join("weasel.custom.yaml").exists());
        assert!(!dir.parent().unwrap().join("evil.yaml").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
