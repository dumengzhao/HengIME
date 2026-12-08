//! 斗图搜索：memecub API 客户端、缩略图解码与最近使用缓存。
//!
//! 网络只在 UI 线程的 worker 里跑，调用方拿到结果后再回 UI 线程建 Slint 图像。
//! API key 不入库：优先读 MEMECUB_API_KEY，其次读 <user>/.heng/memecub.key。

use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

const API: &str = "https://memecub.com/api/v1/search";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MemeItem {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub title_zh: Option<String>,
    pub url: String,
    #[serde(default)]
    pub thumb_url: Option<String>,
    #[serde(default)]
    pub preview_url: Option<String>,
    #[serde(default)]
    pub format: String,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
}

#[derive(Deserialize)]
struct SearchResp {
    #[serde(default)]
    data: Vec<MemeItem>,
    /// 命中总数（服务端上限 5000）。分页用 offset + limit，见 search 的说明。
    #[serde(default)]
    total: usize,
}

/// 全局共享 Agent：一页 24 张缩略图，复用连接/TLS 会话，避免每张都重新握手。
static AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(8))
        .timeout_read(Duration::from_secs(20))
        .user_agent("HengIME/0.1")
        .build()
});

fn agent() -> ureq::Agent {
    AGENT.clone()
}

fn http_err(e: ureq::Error) -> String {
    match e {
        ureq::Error::Status(code, resp) => {
            let body = resp.into_string().unwrap_or_default();
            let body = body.chars().take(120).collect::<String>();
            if body.is_empty() {
                format!("HTTP {code}")
            } else {
                format!("HTTP {code}: {body}")
            }
        }
        other => other.to_string(),
    }
}

/// 读取 API key：环境变量优先，其次用户目录的 .heng/memecub.key。
pub fn api_key(user: &Path) -> Option<String> {
    if let Ok(k) = std::env::var("MEMECUB_API_KEY") {
        let k = k.trim();
        if !k.is_empty() {
            return Some(k.to_string());
        }
    }
    let p = user.join(".heng/memecub.key");
    std::fs::read_to_string(p)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// 搜索斗图。q 支持中文、拼音与英文（服务端自己匹配）。
///
/// 分页只认 `offset` + `limit`（limit 上限 50，传大也按 50 截断）；
/// `page` / `skip` / `start` 这类参数服务端一律忽略，别再加了。
///
/// 匿名（无 key）时服务端只给第一页：offset>0 返回空数组、total=1，
/// 所以翻页必须配 API Key（Linux 端那次也是带 key 验的）。
/// 个别关键词第二页也可能返回空（服务端索引没铺满），按「没有更多了」处理。
pub fn search(
    key: &str,
    q: &str,
    offset: usize,
    limit: usize,
) -> Result<(Vec<MemeItem>, usize), String> {
    let limit = limit.clamp(1, 50);
    // API Key 可选：memecub 的公开搜索不带 Authorization 也能用；
    // 配了 key 就带上（额度/私有结果），没配也不该把功能锁死。
    let mut req = agent().get(API);
    if !key.trim().is_empty() {
        req = req.set("Authorization", &format!("Bearer {key}"));
    }
    let resp = req
        .query("q", q)
        .query("offset", &offset.to_string())
        .query("limit", &limit.to_string())
        .call()
        .map_err(http_err)?;
    let parsed: SearchResp = resp.into_json().map_err(|e| format!("返回格式错误: {e}"))?;
    Ok((parsed.data, parsed.total))
}

/// 单张图上限：防止异常大文件把内存吃满（斗图原图一般远小于此）。
const MAX_BYTES: u64 = 32 * 1024 * 1024;

pub fn fetch(url: &str) -> Result<Vec<u8>, String> {
    let resp = agent().get(url).call().map_err(http_err)?;
    let mut out = Vec::new();
    resp.into_reader()
        .take(MAX_BYTES + 1)
        .read_to_end(&mut out)
        .map_err(|e| e.to_string())?;
    if out.len() as u64 > MAX_BYTES {
        return Err("图片过大".into());
    }
    Ok(out)
}

/// 解码成 RGBA（GIF 取首帧，WebP/JPEG/PNG 同理）。
pub fn decode_rgba(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let img = image::load_from_memory(bytes).map_err(|e| e.to_string())?;
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    Ok((w, h, rgba.into_raw()))
}

fn cache_dir(user: &Path) -> PathBuf {
    user.join(".heng/meme-cache")
}

/// 缓存文件总数上限（缩略图 + 原图）。超过就删最旧的，没超过不动。
pub const CACHE_MAX_FILES: usize = 400;

/// 清理斗图缓存：文件数超过 max 时按修改时间删最旧的，直到不超过 max。
/// 返回实际删除的数量；目录不存在或读不了时安静返回 0。
pub fn trim_cache(user: &Path, max: usize) -> usize {
    let dir = cache_dir(user);
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return 0;
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for ent in rd.flatten() {
        let Ok(md) = ent.metadata() else { continue };
        if !md.is_file() {
            continue;
        }
        files.push((
            md.modified().unwrap_or(std::time::UNIX_EPOCH),
            ent.path(),
        ));
    }
    if files.len() <= max {
        return 0;
    }
    files.sort_by_key(|(t, _)| *t);
    let remove = files.len() - max;
    files
        .into_iter()
        .take(remove)
        .filter(|(_, p)| std::fs::remove_file(p).is_ok())
        .count()
}

fn safe_id(id: &str) -> String {
    id.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect()
}

fn ext_of(item: &MemeItem) -> String {
    let f = item.format.to_ascii_lowercase();
    if matches!(f.as_str(), "gif" | "jpg" | "jpeg" | "png" | "webp") {
        return if f == "jpeg" { "jpg".into() } else { f };
    }
    let tail = item
        .url
        .rsplit('.')
        .next()
        .unwrap_or("")
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(tail.as_str(), "gif" | "jpg" | "jpeg" | "png" | "webp") {
        if tail == "jpeg" { "jpg".into() } else { tail }
    } else {
        "img".into()
    }
}

pub fn thumb_cache_path(user: &Path, item: &MemeItem) -> PathBuf {
    cache_dir(user).join(format!("thumb-{}.bin", safe_id(&item.id)))
}

pub fn original_cache_path(user: &Path, item: &MemeItem) -> PathBuf {
    cache_dir(user).join(format!("{}.{}", safe_id(&item.id), ext_of(item)))
}

pub fn load_thumb_cache(user: &Path, item: &MemeItem) -> Option<Vec<u8>> {
    let p = thumb_cache_path(user, item);
    let b = std::fs::read(p).ok()?;
    (!b.is_empty()).then_some(b)
}

pub fn save_thumb_cache(user: &Path, item: &MemeItem, bytes: &[u8]) {
    let p = thumb_cache_path(user, item);
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let _ = std::fs::write(p, bytes);
}

/// 下载原图到本地缓存（保留 GIF 动图），返回文件路径。
pub fn download_original(user: &Path, item: &MemeItem) -> Result<PathBuf, String> {
    let p = original_cache_path(user, item);
    if let Ok(md) = std::fs::metadata(&p) {
        if md.len() > 0 {
            return Ok(p);
        }
    }
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    let bytes = fetch(&item.url)?;
    if bytes.is_empty() {
        return Err("图片为空".into());
    }
    std::fs::write(&p, &bytes).map_err(|e| e.to_string())?;
    Ok(p)
}

fn recent_path(user: &Path) -> PathBuf {
    user.join(".heng/meme_recent.json")
}

pub fn load_recent(user: &Path) -> Vec<MemeItem> {
    let Ok(s) = std::fs::read_to_string(recent_path(user)) else {
        return Vec::new();
    };
    let mut v: Vec<MemeItem> = serde_json::from_str(&s).unwrap_or_default();
    v.truncate(24);
    v
}

pub fn save_recent(user: &Path, items: &[MemeItem]) {
    let p = recent_path(user);
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    if let Ok(s) = serde_json::to_string(items) {
        let _ = std::fs::write(p, s);
    }
}

pub fn push_recent(user: &Path, item: &MemeItem) {
    let mut v = load_recent(user);
    v.retain(|x| x.id != item.id);
    v.insert(0, item.clone());
    v.truncate(24);
    save_recent(user, &v);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    #[test]
    fn trim_cache_only_when_over_limit() {
        let root = std::env::temp_dir().join(format!(
            "heng-meme-trim-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let dir = cache_dir(&root);
        std::fs::create_dir_all(&dir).unwrap();
        let base = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        for i in 0..5u64 {
            let p = dir.join(format!("f{i}.bin"));
            std::fs::write(&p, b"x").unwrap();
            // 显式设 mtime，避免文件系统时间精度导致「最旧」顺序不稳定
            let f = std::fs::File::options().write(true).open(&p).unwrap();
            f.set_times(
                std::fs::FileTimes::new().set_modified(base + Duration::from_secs(i)),
            )
            .unwrap();
        }
        // 未超过上限：一个都不删
        assert_eq!(trim_cache(&root, 10), 0);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 5);
        // 超过上限：删最旧的 2 个
        assert_eq!(trim_cache(&root, 3), 2);
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["f2.bin", "f3.bin", "f4.bin"]);
        let _ = std::fs::remove_dir_all(&root);
    }
}
