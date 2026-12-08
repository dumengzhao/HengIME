//! 行业词库包管理：列出、启用/停用、导入细胞词库。
//!
//! 目录约定：
//! - 用户目录/cn_dicts/<name>.dict.yaml   词库本体（用户可写，优先于共享目录）
//! - 用户目录/rime_ice.dict.yaml          主词典覆盖版（import_tables 决定启用哪些包）
//! - 用户目录/imported/                   导入过的 .scel 归档，避免重复扫描

use std::path::{Path, PathBuf};

use crate::dict_import::{self, OutFormat};

#[derive(Debug, Clone)]
pub struct PackInfo {
    pub name: String,
    pub entries: usize,
    pub bytes: u64,
    pub enabled: bool,
}

pub fn packs_dir(user: &Path) -> PathBuf {
    user.join("cn_dicts")
}

fn overlay_path(user: &Path) -> PathBuf {
    user.join("rime_ice.dict.yaml")
}

/// 用户目录的覆盖版优先；没有就用共享目录里的原件
fn master_dict(user: &Path, shared: Option<&Path>) -> Option<PathBuf> {
    let p = overlay_path(user);
    if p.is_file() {
        return Some(p);
    }
    shared
        .map(|s| s.join("rime_ice.dict.yaml"))
        .filter(|p| p.is_file())
}

/// 取出 import_tables 里的条目名（形如 cn_dicts/base）
fn import_names(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_block = false;
    for line in text.lines() {
        let t = line.trim();
        if !in_block {
            if t == "import_tables:" {
                in_block = true;
            }
            continue;
        }
        if line.starts_with('-') {
            break;
        }
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if let Some(rest) = t.strip_prefix("- ") {
            let name = rest.split_whitespace().next().unwrap_or("");
            if !name.is_empty() {
                out.push(name.to_string());
            }
        } else if !line.starts_with(' ') && !line.starts_with('\t') {
            break;
        }
    }
    out
}

fn count_entries(path: &Path) -> (usize, u64) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return (0, 0);
    };
    let bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let n = text
        .lines()
        .filter(|l| !l.starts_with('#') && l.contains('\t'))
        .count();
    (n, bytes)
}

/// 列出用户目录里的行业词库包（不含共享目录里的 rime-ice 自带词库）
pub fn list(user: &Path, shared: Option<&Path>) -> Vec<PackInfo> {
    let enabled = import_names(
        &master_dict(user, shared)
            .and_then(|p| std::fs::read_to_string(p).ok())
            .unwrap_or_default(),
    );
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(packs_dir(user)) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(stem) = name.strip_suffix(".dict.yaml") else { continue };
            if stem == "rime_ice" {
                continue;
            }
            let path = e.path();
            let (entries, bytes) = count_entries(&path);
            let key = format!("cn_dicts/{stem}");
            out.push(PackInfo {
                name: stem.to_string(),
                entries,
                bytes,
                enabled: enabled.iter().any(|n| *n == key),
            });
        }
    }
    out.sort_by(|a, b| b.enabled.cmp(&a.enabled).then(a.name.cmp(&b.name)));
    out
}

/// 自定义短语表（custom_phrase.txt）的条数与大小
pub fn phrase_stats(user: &Path) -> Option<(usize, u64)> {
    let p = user.join("custom_phrase.txt");
    if !p.is_file() {
        return None;
    }
    let (n, bytes) = count_entries(&p);
    Some((n, bytes))
}

/// 启用/停用一个包：改写 import_tables。返回是否真的改了。
pub fn set_enabled(
    user: &Path,
    shared: Option<&Path>,
    name: &str,
    on: bool,
) -> Result<bool, String> {
    let src = master_dict(user, shared).ok_or("找不到 rime_ice.dict.yaml")?;
    let text = std::fs::read_to_string(&src).map_err(|e| format!("读词典失败: {e}"))?;
    let key = format!("cn_dicts/{name}");
    let names = import_names(&text);
    let present = names.iter().any(|n| *n == key);
    if present == on {
        return Ok(false);
    }

    let mut lines: Vec<String> = text.lines().map(|s| s.to_string()).collect();
    if on {
        let mut last = None;
        let mut in_block = false;
        for (i, line) in lines.iter().enumerate() {
            let t = line.trim();
            if t == "import_tables:" {
                in_block = true;
                continue;
            }
            if !in_block {
                continue;
            }
            if line.starts_with('-') {
                break;
            }
            if t.is_empty() || t.starts_with('#') {
                continue;
            }
            if t.starts_with("- ") {
                last = Some(i);
            } else if !line.starts_with(' ') && !line.starts_with('\t') {
                break;
            }
        }
        let at = last.map(|i| i + 1).ok_or("import_tables 为空")?;
        lines.insert(at, format!("  - {key}"));
    } else {
        lines.retain(|l| {
            let t = l.trim();
            match t.strip_prefix("- ") {
                Some(rest) => rest.split_whitespace().next() != Some(key.as_str()),
                None => true,
            }
        });
    }

    let out = lines.join("\n") + "\n";
    std::fs::write(overlay_path(user), out).map_err(|e| format!("写词典失败: {e}"))?;
    Ok(true)
}

/// 一次导入的结果
pub struct ImportOutcome {
    pub name: String,
    pub entries: usize,
    /// 内容之前已经导入过（按 sha256 判重），本次跳过
    pub skipped: bool,
}

/// 扫描用户目录下的 .scel / .qcel，逐个转成 dict.yaml 并启用。
/// 源文件移到 imported/ 归档。
pub fn import_scels(user: &Path, shared: Option<&Path>) -> Result<Vec<ImportOutcome>, String> {
    let mut done = Vec::new();
    let archive = user.join("imported");
    let rd = std::fs::read_dir(user).map_err(|e| format!("读用户目录失败: {e}"))?;
    let mut sources: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            matches!(
                p.extension().and_then(|s| s.to_str()),
                Some("scel") | Some("SCEL") | Some("qcel")
            )
        })
        .collect();
    sources.sort();
    if sources.is_empty() {
        // 没有可导入的文件不算失败：上层据此提示「先放文件」
        return Ok(done);
    }

    for src in sources {
        done.push(import_one(user, shared, &src, &archive)?);
    }
    Ok(done)
}

/// 导入指定的文件（文件选择器用），不扫描目录
pub fn import_files(
    user: &Path,
    shared: Option<&Path>,
    files: &[PathBuf],
) -> Result<Vec<ImportOutcome>, String> {
    let mut done = Vec::new();
    let archive = user.join("imported");
    std::fs::create_dir_all(packs_dir(user)).map_err(|e| format!("建目录失败: {e}"))?;
    for f in files {
        done.push(import_one(user, shared, f, &archive)?);
    }
    Ok(done)
}

/// 单个细胞词库 → dict.yaml + 启用 + 归档
fn import_one(
    user: &Path,
    shared: Option<&Path>,
    src: &Path,
    archive: &Path,
) -> Result<ImportOutcome, String> {
    std::fs::create_dir_all(packs_dir(user)).map_err(|e| format!("建目录失败: {e}"))?;
    let stem = src
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("pack")
        .to_string();

    // 判重：同样的内容导入过就不再生成一份，免得词库列表里出现重复包
    let hash = hash_file(src)?;
    if let Some(prev) = imported_before(user, &hash) {
        archive_source(src, archive);
        return Ok(ImportOutcome { name: prev, entries: 0, skipped: true });
    }

    let entries = dict_import::parse_file(src)?;
    let n = entries.len();
    let fmt = OutFormat::Dict { name: stem.clone() };
    let text = dict_import::render(&[(stem.clone(), entries)], &fmt, 1, 50_000, false);
    let dst = packs_dir(user).join(format!("{stem}.dict.yaml"));
    std::fs::write(&dst, text).map_err(|e| format!("写 {} 失败: {e}", dst.display()))?;
    set_enabled(user, shared, &stem, true)?;
    archive_source(src, archive);
    record_import(user, &hash, &stem);
    Ok(ImportOutcome { name: stem, entries: n, skipped: false })
}

/// 源文件内容 sha256（判重用）
fn hash_file(p: &Path) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    let data = std::fs::read(p).map_err(|e| format!("读 {} 失败: {e}", p.display()))?;
    let mut h = Sha256::new();
    h.update(&data);
    Ok(format!("{:x}", h.finalize()))
}

fn hash_manifest(user: &Path) -> PathBuf {
    user.join("imported/.imported-hashes")
}

/// 之前导入过同样内容？返回当时的包名
fn imported_before(user: &Path, hash: &str) -> Option<String> {
    let text = std::fs::read_to_string(hash_manifest(user)).ok()?;
    for line in text.lines() {
        let mut it = line.splitn(2, ' ');
        if it.next() == Some(hash) {
            return it.next().map(|s| s.trim().to_string());
        }
    }
    None
}

fn record_import(user: &Path, hash: &str, name: &str) {
    use std::io::Write;
    let p = hash_manifest(user);
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&p) {
        let _ = writeln!(f, "{hash} {name}");
    }
}

/// 归档：先复制再删除。跨设备（U 盘/外接盘）时 rename 会返回 EXDEV
fn archive_source(src: &Path, archive: &Path) {
    if std::fs::create_dir_all(archive).is_err() {
        return;
    }
    if let Some(name) = src.file_name() {
        let dst = archive.join(name);
        if std::fs::copy(src, &dst).is_ok() {
            let _ = std::fs::remove_file(src);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("heng-dictpack-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    const MASTER: &str = "---\nname: rime_ice\nimport_tables:\n  - cn_dicts/8105\n  - cn_dicts/base\n\nbody\n";

    #[test]
    fn enable_and_disable_pack() {
        let user = tmp("toggle");
        let shared = tmp("toggle-shared");
        fs::write(shared.join("rime_ice.dict.yaml"), MASTER).unwrap();
        fs::create_dir_all(packs_dir(&user)).unwrap();
        fs::write(packs_dir(&user).join("demo.dict.yaml"), "词\tshi\t1\n").unwrap();

        let packs = list(&user, Some(&shared));
        assert_eq!(packs.len(), 1);
        assert!(!packs[0].enabled);
        assert_eq!(packs[0].entries, 1);

        // 启用：生成用户目录覆盖版，并插到 import_tables 末尾
        assert!(set_enabled(&user, Some(&shared), "demo", true).unwrap());
        let overlay = fs::read_to_string(user.join("rime_ice.dict.yaml")).unwrap();
        assert!(overlay.contains("- cn_dicts/demo"));
        assert!(overlay.contains("body")); // 正文保留
        assert!(list(&user, Some(&shared))[0].enabled);
        // 重复启用不再改
        assert!(!set_enabled(&user, Some(&shared), "demo", true).unwrap());

        // 停用
        assert!(set_enabled(&user, Some(&shared), "demo", false).unwrap());
        let overlay = fs::read_to_string(user.join("rime_ice.dict.yaml")).unwrap();
        assert!(!overlay.contains("cn_dicts/demo"));
        assert!(overlay.contains("- cn_dicts/base"));
    }

    #[test]
    fn import_scel_writes_pack_and_archives() {
        // 用真实词库文件（存在才跑）
        let scel = PathBuf::from("/tmp/t2.scel");
        if !scel.exists() {
            return;
        }
        let user = tmp("import");
        let shared = tmp("import-shared");
        fs::write(shared.join("rime_ice.dict.yaml"), MASTER).unwrap();
        fs::copy(&scel, user.join("test.scel")).unwrap();

        let done = import_scels(&user, Some(&shared)).unwrap();
        assert_eq!(done.len(), 1);
        assert!(done[0].entries > 1000);
        assert!(packs_dir(&user).join("test.dict.yaml").is_file());
        assert!(user.join("imported/test.scel").is_file());
        assert!(list(&user, Some(&shared))[0].enabled);
    }

    #[test]
    fn remove_pack_disables_then_deletes() {
        let user = tmp("remove");
        let shared = tmp("remove-shared");
        fs::write(shared.join("rime_ice.dict.yaml"), MASTER).unwrap();
        fs::create_dir_all(packs_dir(&user)).unwrap();
        fs::write(packs_dir(&user).join("demo.dict.yaml"), "词\tshi\t1\n").unwrap();
        set_enabled(&user, Some(&shared), "demo", true).unwrap();

        assert!(remove_pack(&user, Some(&shared), "demo").unwrap());
        assert!(!packs_dir(&user).join("demo.dict.yaml").exists());
        let overlay = fs::read_to_string(user.join("rime_ice.dict.yaml")).unwrap();
        assert!(!overlay.contains("cn_dicts/demo"));
        assert!(overlay.contains("- cn_dicts/base"));

        // 非法包名要拒绝
        assert!(remove_pack(&user, Some(&shared), "../etc/passwd").is_err());
        assert!(remove_pack(&user, Some(&shared), "not-there").is_err());
    }
}

/// 删除一个词库包：若在启用状态，先从 import_tables 摘掉，再删文件。
/// 返回是否真的删了文件。
pub fn remove_pack(user: &Path, shared: Option<&Path>, name: &str) -> Result<bool, String> {
    // 防路径穿越：包名只允许普通文件名
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err(format!("非法词库名：{name}"));
    }
    set_enabled(user, shared, name, false)?;
    let path = packs_dir(user).join(format!("{name}.dict.yaml"));
    if !path.is_file() {
        return Err(format!("词库文件不存在：{name}"));
    }
    std::fs::remove_file(&path).map_err(|e| format!("删除失败：{e}"))?;
    Ok(true)
}
