//! 跨设备数据融合（词库快照 `.userdb.txt` 词条级合并 + 设备配置 `profile` JSON 选择性合并）。
//!
//! 典型场景：移动设备重装后产生新的 `installation_id`，用户通过控制台「融合确认页」
//! 勾选要从旧设备迁移到新设备的数据项，服务端在同账号内完成无损融合。

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};

/// 单份快照的摘要信息（供融合预览页展示）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserdbSummary {
    pub entry_count: usize,
    pub bigram_count: usize,
    pub tick: Option<i64>,
}

/// 词条级合并后的 `.userdb.txt` 结果。
#[derive(Debug, Clone)]
pub struct MergedUserdb {
    pub bytes: Vec<u8>,
    pub tick: Option<i64>,
    pub entry_count: usize,
    pub bigram_count: usize,
}

#[derive(Debug, Clone)]
struct EntryMeta {
    commits: u32,
    dee: f64,
    tick: u64,
    deleted: bool,
}

#[derive(Debug, Clone, Copy)]
struct BigramMeta {
    count: u32,
    tick: u64,
}

#[derive(Debug, Default)]
struct ParsedUserdb {
    db_name: Option<String>,
    db_type: Option<String>,
    rime_version: Option<String>,
    tick: u64,
    has_tick: bool,
    entries: BTreeMap<(String, String), EntryMeta>,
    bigrams: BTreeMap<(String, String), BigramMeta>,
    extra_lines: BTreeSet<String>,
}

fn parse_entry_line(line: &str) -> Option<(String, String, EntryMeta)> {
    let mut parts = line.split('\t');
    let raw_code = parts.next()?.trim();
    let word = parts.next()?.trim();
    let meta = parts.next().unwrap_or("").trim();
    if raw_code.is_empty() || word.is_empty() {
        return None;
    }
    let code = raw_code
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if code.is_empty() {
        return None;
    }

    let mut commits: i64 = 1;
    let mut dee: f64 = 1.0;
    let mut tick: u64 = 1;
    for kv in meta.split_whitespace() {
        if let Some(v) = kv.strip_prefix("c=") {
            if let Ok(n) = v.parse::<i64>() {
                commits = n;
            }
        } else if let Some(v) = kv.strip_prefix("d=") {
            if let Ok(f) = v.parse::<f64>() {
                if f.is_finite() {
                    dee = f;
                }
            }
        } else if let Some(v) = kv.strip_prefix("t=") {
            if let Ok(t) = v.parse::<u64>() {
                tick = t;
            }
        }
    }
    let deleted = commits < 0;
    Some((
        code,
        word.to_string(),
        EntryMeta {
            commits: if deleted { 0 } else { commits.min(u32::MAX as i64) as u32 },
            dee: if deleted { 0.0 } else { dee.max(0.0) },
            tick,
            deleted,
        },
    ))
}

impl ParsedUserdb {
    fn ingest(&mut self, bytes: &[u8]) {
        let text = String::from_utf8_lossy(bytes);
        for raw in text.lines() {
            let line = raw.trim_end_matches('\r');
            if line.is_empty() {
                continue;
            }
            if let Some(rest) = line.strip_prefix("#@/db_name") {
                let v = rest.trim();
                if !v.is_empty() && self.db_name.is_none() {
                    self.db_name = Some(v.to_string());
                }
                continue;
            }
            if let Some(rest) = line.strip_prefix("#@/db_type") {
                let v = rest.trim();
                if !v.is_empty() && self.db_type.is_none() {
                    self.db_type = Some(v.to_string());
                }
                continue;
            }
            if let Some(rest) = line.strip_prefix("#@/rime_version") {
                let v = rest.trim();
                if !v.is_empty() && self.rime_version.is_none() {
                    self.rime_version = Some(v.to_string());
                }
                continue;
            }
            if let Some(rest) = line.strip_prefix("#@/tick") {
                if let Ok(t) = rest.trim().parse::<u64>() {
                    self.has_tick = true;
                    if t > self.tick {
                        self.tick = t;
                    }
                }
                continue;
            }
            if let Some(rest) = line.strip_prefix("#@heng_bg\t") {
                let mut it = rest.split('\t');
                if let (Some(p), Some(n), Some(c), Some(t)) =
                    (it.next(), it.next(), it.next(), it.next())
                {
                    if let (Ok(count), Ok(tick)) = (c.parse::<u32>(), t.parse::<u64>()) {
                        let key = (p.to_string(), n.to_string());
                        let bg = self
                            .bigrams
                            .entry(key)
                            .or_insert(BigramMeta { count: 0, tick: 0 });
                        if tick >= bg.tick {
                            bg.count = bg.count.max(count);
                            bg.tick = tick;
                        }
                    }
                }
                continue;
            }
            if line.starts_with('#') {
                continue;
            }
            if let Some((code, word, incoming)) = parse_entry_line(line) {
                if incoming.tick > self.tick {
                    self.tick = incoming.tick;
                    self.has_tick = true;
                }
                let key = (code, word);
                match self.entries.get_mut(&key) {
                    Some(existing) => {
                        // 对齐 heng-engine UserDb::merge_entry_in_mem 的 LWW 合并语义
                        if incoming.tick >= existing.tick {
                            let merged_commits = if incoming.deleted {
                                0
                            } else {
                                existing.commits.max(incoming.commits)
                            };
                            existing.commits = merged_commits;
                            existing.dee = incoming.dee;
                            existing.tick = incoming.tick;
                            existing.deleted = incoming.deleted;
                        } else if !existing.deleted && !incoming.deleted {
                            existing.commits = existing.commits.max(incoming.commits);
                            existing.dee = existing.dee.max(incoming.dee);
                        }
                    }
                    None => {
                        self.entries.insert(key, incoming);
                    }
                }
            } else {
                // 非标准行保留原样（去重），避免丢失兼容性或测试夹具中的自定义行
                self.extra_lines.insert(line.to_string());
            }
        }
    }

    fn render(&self, fallback_db_name: &str) -> MergedUserdb {
        let db_name = self.db_name.as_deref().unwrap_or(fallback_db_name);
        let db_type = self.db_type.as_deref().unwrap_or("userdb");
        // 统一规范化版本头，确保多端重复上传相同词条时生成完全一致的字节与 sha256（幂等）
        let rime_ver = "heng-server-shared";
        let mut out = String::with_capacity(
            256 + self.entries.len() * 48 + self.bigrams.len() * 32,
        );
        out.push_str("# Rime user dictionary\n");
        out.push_str(&format!("#@/db_name\t{db_name}\n"));
        out.push_str(&format!("#@/db_type\t{db_type}\n"));
        out.push_str(&format!("#@/rime_version\t{rime_ver}\n"));
        out.push_str(&format!("#@/tick\t{}\n", self.tick));

        for ((code, word), meta) in &self.entries {
            let c_val: i64 = if meta.deleted { -1 } else { meta.commits as i64 };
            out.push_str(&format!(
                "{code} \t{word}\tc={c_val} d={:.6} t={}\n",
                meta.dee, meta.tick
            ));
        }
        for ((prev, next), bg) in &self.bigrams {
            out.push_str(&format!(
                "#@heng_bg\t{prev}\t{next}\t{}\t{}\n",
                bg.count, bg.tick
            ));
        }
        for extra in &self.extra_lines {
            out.push_str(extra);
            out.push('\n');
        }
        let tick = if self.has_tick {
            i64::try_from(self.tick).ok()
        } else {
            None
        };
        MergedUserdb {
            bytes: out.into_bytes(),
            tick,
            entry_count: self.entries.len() + self.extra_lines.len(),
            bigram_count: self.bigrams.len(),
        }
    }
}

/// 统计单份 `.userdb.txt` 快照中的词条数、二元搭配数与逻辑时钟。
pub fn inspect_userdb_bytes(bytes: &[u8]) -> UserdbSummary {
    let mut parsed = ParsedUserdb::default();
    parsed.ingest(bytes);
    UserdbSummary {
        entry_count: parsed.entries.len() + parsed.extra_lines.len(),
        bigram_count: parsed.bigrams.len(),
        tick: if parsed.has_tick {
            i64::try_from(parsed.tick).ok()
        } else {
            None
        },
    }
}

/// 将单份 `.userdb.txt` 规范化输出（与 `merge_userdb_bytes` 同一格式，确保首次上传即幂等）。
pub fn normalize_userdb_bytes(bytes: &[u8], file_name: &str) -> MergedUserdb {
    merge_userdb_bytes(None, bytes, file_name)
}

/// 将源快照与目标快照按词条级 LWW 合并（保留两端独有词条与二元词频）。
pub fn merge_userdb_bytes(
    target_bytes: Option<&[u8]>,
    source_bytes: &[u8],
    file_name: &str,
) -> MergedUserdb {
    let fallback_db_name = file_name
        .strip_suffix(".userdb.txt")
        .filter(|s| !s.is_empty())
        .unwrap_or("rime_ice");
    let mut parsed = ParsedUserdb::default();
    if let Some(tb) = target_bytes {
        parsed.ingest(tb);
    }
    parsed.ingest(source_bytes);
    parsed.render(fallback_db_name)
}

// ---- 设备配置备份（profile JSON）预览与按文件选择性融合 ----

#[derive(Debug, Clone, Default)]
pub struct ProfileSummary {
    pub files: BTreeMap<String, usize>,
    pub open_mode: Option<String>,
}

/// 解析一份 `profile.payload` JSON，提取其中的配置文件清单与 `open_mode`。
pub fn inspect_profile_json(payload: &str) -> ProfileSummary {
    let Ok(val) = serde_json::from_str::<Value>(payload) else {
        return ProfileSummary::default();
    };
    let mut files = BTreeMap::new();
    if let Some(map) = val.get("files").and_then(|v| v.as_object()) {
        for (k, v) in map {
            if let Some(s) = v.as_str() {
                files.insert(k.clone(), s.len());
            }
        }
    }
    let open_mode = val
        .get("open_mode")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    ProfileSummary { files, open_mode }
}

/// 将源设备 `profile` 中勾选的配置文件与 `open_mode` 融合到目标设备 `profile`（未勾选项保持目标原样）。
/// 返回 `(融合后的 JSON, 实际融合的文件数, 是否融合了 open_mode)`。
pub fn merge_profile_json(
    target_payload: Option<&str>,
    source_payload: &str,
    selected_files: &[String],
    merge_open_mode: bool,
    max_bytes: usize,
) -> Result<(String, usize, bool), String> {
    let src: Value = serde_json::from_str(source_payload)
        .map_err(|_| "源设备配置备份不是合法 JSON".to_string())?;
    let src_files = src.get("files").and_then(|v| v.as_object());

    let mut dst_obj: Map<String, Value> = match target_payload {
        Some(tp) => serde_json::from_str::<Value>(tp)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default(),
        None => Map::new(),
    };
    if !dst_obj.contains_key("version") {
        let ver = src
            .get("version")
            .cloned()
            .unwrap_or_else(|| Value::Number(1.into()));
        dst_obj.insert("version".into(), ver);
    }

    let mut dst_files: Map<String, Value> = dst_obj
        .get("files")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();

    let mut merged_files = 0usize;
    let mut seen = BTreeSet::new();
    for name in selected_files {
        if !seen.insert(name.as_str()) {
            continue;
        }
        let Some(val) = src_files.and_then(|m| m.get(name)) else {
            return Err(format!("源设备配置备份中不存在文件「{name}」"));
        };
        dst_files.insert(name.clone(), val.clone());
        merged_files += 1;
    }
    dst_obj.insert("files".into(), Value::Object(dst_files));

    let mut merged_open_mode = false;
    if merge_open_mode {
        if let Some(mode) = src.get("open_mode").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            dst_obj.insert("open_mode".into(), Value::String(mode.to_string()));
            merged_open_mode = true;
        }
    }

    let out = serde_json::to_string(&Value::Object(dst_obj))
        .map_err(|e| format!("序列化融合配置失败：{e}"))?;
    if out.len() > max_bytes {
        return Err(format!("融合后的配置备份超出上限（最大 {} KB）", max_bytes / 1024));
    }
    Ok((out, merged_files, merged_open_mode))
}

// ---- 服务端多格式词库导入（.scel / .qcel / .dict.yaml / .userdb.txt） ----

/// 单次导入最大保留词条数（与桌面端 `dict_pack.rs` 上限保持一致，同时保护手机端内存）。
pub const MAX_IMPORT_ENTRIES: usize = 50_000;

#[derive(Debug, Clone)]
pub struct ImportedDict {
    pub suggested_file_name: String,
    pub suggested_display_name: String,
    pub userdb_bytes: Vec<u8>,
    pub entry_count: usize,
    pub format: &'static str,
}

/// 读取搜狗/QQ `.scel`/`.qcel` 文件头 0x0130 处的 UTF-16LE 词库中文名。
fn read_scel_title(bytes: &[u8]) -> Option<String> {
    let slice = bytes.get(0x0130..0x0338)?;
    let mut units = Vec::with_capacity(64);
    for chunk in slice.chunks_exact(2) {
        let u = u16::from_le_bytes([chunk[0], chunk[1]]);
        if u == 0 {
            break;
        }
        units.push(u);
    }
    let s = String::from_utf16_lossy(&units).trim().to_string();
    if s.is_empty() || s.chars().any(char::is_control) {
        None
    } else {
        Some(s.chars().take(64).collect())
    }
}

/// 将任意原始文件名（可含中文）转为安全合法的 ASCII `*.userdb.txt` 槽位文件名。
pub fn safe_userdb_file_name(raw_stem: &str, seed_bytes: &[u8]) -> String {
    let mut slug = String::new();
    let mut prev_us = false;
    for ch in raw_stem.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_us = false;
        } else if (ch == '-' || ch == '_' || ch == ' ') && !slug.is_empty() && !prev_us {
            slug.push('_');
            prev_us = true;
        }
        if slug.len() >= 40 {
            break;
        }
    }
    let slug = slug.trim_matches('_').to_string();
    let stem = if slug.is_empty() || slug == "rime_ice" {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(raw_stem.as_bytes());
        h.update(b":");
        h.update(&seed_bytes[..seed_bytes.len().min(4096)]);
        let hex: String = h.finalize()[..4].iter().map(|b| format!("{b:02x}")).collect();
        if slug == "rime_ice" {
            format!("imported_{hex}")
        } else {
            format!("pack_{hex}")
        }
    } else {
        slug
    };
    format!("{stem}.userdb.txt")
}

fn is_valid_pinyin_code(code: &str) -> bool {
    let mut any = false;
    for tok in code.split_whitespace() {
        if !tok.bytes().all(|b| b.is_ascii_lowercase()) || tok.len() > 8 {
            return false;
        }
        any = true;
    }
    any
}

type ParsedDictYaml = (Option<String>, Vec<(String, String, u32)>);

fn parse_dict_yaml(bytes: &[u8], max_entries: usize) -> Result<ParsedDictYaml, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "dict.yaml 文件不是合法的 UTF-8 文本".to_string())?;
    let mut in_body = false;
    let mut yaml_name: Option<String> = None;
    let mut has_yaml_header = false;
    let mut col_text = 0usize;
    let mut col_code: Option<usize> = Some(1);
    let mut col_weight: Option<usize> = Some(2);
    let mut in_columns = false;
    let mut col_idx = 0usize;

    let mut rows: Vec<(String, String, u32)> = Vec::new();
    let mut seen: BTreeMap<(String, String), usize> = BTreeMap::new();

    for raw in text.lines() {
        let line = raw.trim_end_matches('\r');
        let trimmed = line.trim();
        if !in_body {
            if trimmed == "---" {
                has_yaml_header = true;
                continue;
            }
            if trimmed == "..." {
                in_body = true;
                continue;
            }
            if has_yaml_header {
                if trimmed == "columns:" {
                    in_columns = true;
                    col_idx = 0;
                    col_code = None;
                    col_weight = None;
                    continue;
                }
                if in_columns {
                    if let Some(rest) = trimmed.strip_prefix("- ") {
                        match rest.trim() {
                            "text" => col_text = col_idx,
                            "code" => col_code = Some(col_idx),
                            "weight" => col_weight = Some(col_idx),
                            _ => {}
                        }
                        col_idx += 1;
                        continue;
                    } else if !trimmed.is_empty() && !trimmed.starts_with('#') {
                        in_columns = false;
                    }
                }
                if let Some(rest) = trimmed.strip_prefix("name:") {
                    let n = rest.trim().trim_matches('"').trim_matches('\'').trim();
                    if !n.is_empty() {
                        yaml_name = Some(n.to_string());
                    }
                }
                continue;
            }
            // 无 `---` 头的纯词表也可直接按正文解析
            if !trimmed.is_empty() && !trimmed.starts_with('#') && line.contains('\t') {
                in_body = true;
            } else {
                continue;
            }
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        let Some(word) = cols.get(col_text).map(|s| s.trim()).filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(code_raw) = col_code.and_then(|i| cols.get(i)).map(|s| s.trim()) else {
            continue;
        };
        let code = code_raw
            .split_whitespace()
            .map(|t| t.to_ascii_lowercase())
            .collect::<Vec<_>>()
            .join(" ");
        if !is_valid_pinyin_code(&code) {
            continue;
        }
        let weight = col_weight
            .and_then(|i| cols.get(i))
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(1)
            .clamp(1, 100);
        let key = (code.clone(), word.to_string());
        if let Some(&idx) = seen.get(&key) {
            rows[idx].2 = rows[idx].2.max(weight);
        } else {
            if rows.len() >= max_entries {
                break;
            }
            seen.insert(key, rows.len());
            rows.push((code, word.to_string(), weight));
        }
    }
    if rows.is_empty() {
        return Err("未解析到带有效拼音编码的词条（需为 词<TAB>空格分隔拼音 格式）".into());
    }
    Ok((yaml_name, rows))
}

fn render_imported_entries(db_name: &str, entries: &[(String, String, u32)], tick: u64) -> Vec<u8> {
    let mut parsed = ParsedUserdb {
        db_name: Some(db_name.to_string()),
        db_type: Some("userdb".to_string()),
        tick,
        has_tick: true,
        ..Default::default()
    };
    for (code, word, weight) in entries {
        let c = (*weight).clamp(1, 100);
        parsed.entries.insert(
            (code.clone(), word.clone()),
            EntryMeta {
                commits: c,
                dee: c as f64,
                tick,
                deleted: false,
            },
        );
    }
    parsed.render(db_name).bytes
}

/// 将用户上传的词库文件（支持客户端既有格式：`.scel` / `.qcel` / `.dict.yaml` / `.userdb.txt`）
/// 解析并转换为标准账号共享 `.userdb.txt` 格式。
pub fn import_dictionary_bytes(
    raw_bytes: &[u8],
    original_filename: &str,
    now_tick: u64,
    max_entries: usize,
) -> Result<ImportedDict, String> {
    if raw_bytes.is_empty() {
        return Err("上传的词库文件为空".into());
    }
    let clean_orig = original_filename
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("imported")
        .trim();
    let lower = clean_orig.to_ascii_lowercase();
    let is_scel = lower.ends_with(".scel")
        || lower.ends_with(".qcel")
        || raw_bytes.get(4..8) == Some(b"DCS\x01");

    if is_scel {
        let raw_entries = heng_dict::dict_import::parse_scel(raw_bytes)?;
        let stem = clean_orig
            .strip_suffix(".scel")
            .or_else(|| clean_orig.strip_suffix(".SCEL"))
            .or_else(|| clean_orig.strip_suffix(".qcel"))
            .or_else(|| clean_orig.strip_suffix(".QCEL"))
            .unwrap_or("cell_dict")
            .trim();
        let display_name = read_scel_title(raw_bytes)
            .unwrap_or_else(|| if stem.is_empty() { "导入细胞词库".to_string() } else { stem.to_string() });

        let mut dedup: BTreeMap<(String, String), u32> = BTreeMap::new();
        for e in raw_entries {
            if e.word.chars().count() < 2 || e.syllables.is_empty() {
                continue;
            }
            let code = e
                .syllables
                .iter()
                .map(|s| s.trim().to_ascii_lowercase())
                .collect::<Vec<_>>()
                .join(" ");
            if !is_valid_pinyin_code(&code) {
                continue;
            }
            let w = e.weight.clamp(1, 100);
            let key = (code, e.word);
            if let Some(prev) = dedup.get_mut(&key) {
                if w > *prev {
                    *prev = w;
                }
            } else if dedup.len() < max_entries {
                dedup.insert(key, w);
            }
        }
        if dedup.is_empty() {
            return Err("细胞词库中未解析出有效词条".into());
        }
        let rows: Vec<(String, String, u32)> = dedup
            .into_iter()
            .map(|((c, w), weight)| (c, w, weight))
            .collect();
        let file_name = safe_userdb_file_name(stem, raw_bytes);
        let db_name = file_name.strip_suffix(".userdb.txt").unwrap_or("imported");
        let userdb_bytes = render_imported_entries(db_name, &rows, now_tick);
        return Ok(ImportedDict {
            suggested_file_name: file_name,
            suggested_display_name: display_name,
            userdb_bytes,
            entry_count: rows.len(),
            format: "scel",
        });
    }

    if lower.ends_with(".userdb.txt") {
        let stem = clean_orig.strip_suffix(".userdb.txt").unwrap_or("imported");
        let normalized = normalize_userdb_bytes(raw_bytes, clean_orig);
        if normalized.entry_count == 0 {
            return Err("userdb.txt 中未解析到有效词条".into());
        }
        if normalized.entry_count > max_entries {
            return Err(format!("单份词库词条数超出上限（最多 {max_entries} 条）"));
        }
        let file_name = safe_userdb_file_name(stem, raw_bytes);
        let display_name = if stem.is_empty() {
            "导入用户词库".to_string()
        } else {
            crate::db::default_userdb_display_name(clean_orig)
        };
        return Ok(ImportedDict {
            suggested_file_name: file_name,
            suggested_display_name: display_name,
            userdb_bytes: normalized.bytes,
            entry_count: normalized.entry_count,
            format: "userdb",
        });
    }

    if lower.ends_with(".dict.yaml") || lower.ends_with(".yaml") || lower.ends_with(".txt") {
        let (yaml_name, rows) = parse_dict_yaml(raw_bytes, max_entries)?;
        let stem = clean_orig
            .strip_suffix(".dict.yaml")
            .or_else(|| clean_orig.strip_suffix(".yaml"))
            .or_else(|| clean_orig.strip_suffix(".txt"))
            .unwrap_or("imported")
            .trim();
        let display_name = if !stem.is_empty() {
            stem.to_string()
        } else {
            yaml_name.clone().unwrap_or_else(|| "导入词典".to_string())
        };
        let file_name = safe_userdb_file_name(yaml_name.as_deref().unwrap_or(stem), raw_bytes);
        let db_name = file_name.strip_suffix(".userdb.txt").unwrap_or("imported");
        let userdb_bytes = render_imported_entries(db_name, &rows, now_tick);
        return Ok(ImportedDict {
            suggested_file_name: file_name,
            suggested_display_name: display_name,
            userdb_bytes,
            entry_count: rows.len(),
            format: "dict_yaml",
        });
    }

    Err("不支持的文件格式，请上传 .scel / .qcel / .dict.yaml / .userdb.txt 文件".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn userdb_merge_preserves_unique_entries_resolves_lww_tombstones_and_bigrams() {
        let target = concat!(
            "# Rime user dictionary\n",
            "#@/db_name\trime_ice\n",
            "#@/db_type\tuserdb\n",
            "#@/rime_version\theng-engine-0.1.0\n",
            "#@/tick\t100\n",
            "ni hao \t你好\tc=5 d=4.500000 t=100\n",
            "jiu ci \t旧词\tc=3 d=2.000000 t=50\n",
            "xin ci \t新词\tc=2 d=2.000000 t=90\n",
            "#@heng_bg\t你\t好\t4\t95\n",
        );
        let source = concat!(
            "# Rime user dictionary\n",
            "#@/db_name\trime_ice\n",
            "#@/db_type\tuserdb\n",
            "#@/rime_version\theng-engine-0.1.0\n",
            "#@/tick\t150\n",
            "ni hao \t你好\tc=8 d=6.000000 t=80\n",
            "jiu ci \t旧词\tc=-1 d=0.000000 t=120\n",
            "lao ci \t老词\tc=9 d=7.250000 t=140\n",
            "#@heng_bg\t你\t好\t7\t120\n",
            "#@heng_bg\t衡\t输入法\t3\t130\n",
        );

        let merged = merge_userdb_bytes(Some(target.as_bytes()), source.as_bytes(), "rime_ice.userdb.txt");
        let text = String::from_utf8(merged.bytes).unwrap();
        assert_eq!(merged.tick, Some(150));
        assert_eq!(merged.entry_count, 4);
        assert_eq!(merged.bigram_count, 2);
        // ni hao: target tick=100 > source tick=80, retains higher commits=8 and dee=6.0
        assert!(text.contains("ni hao \t你好\tc=8 d=6.000000 t=100\n"));
        // jiu ci: source tombstone t=120 > target t=50
        assert!(text.contains("jiu ci \t旧词\tc=-1 d=0.000000 t=120\n"));
        // both unique entries preserved
        assert!(text.contains("xin ci \t新词\tc=2 d=2.000000 t=90\n"));
        assert!(text.contains("lao ci \t老词\tc=9 d=7.250000 t=140\n"));
        // bigrams merged
        assert!(text.contains("#@heng_bg\t你\t好\t7\t120\n"));
        assert!(text.contains("#@heng_bg\t衡\t输入法\t3\t130\n"));
    }

    #[test]
    fn profile_selective_merge_keeps_unselected_target_files() {
        let target = r#"{"version":1,"files":{"heng_options.yaml":"a: 1","keep.custom.yaml":"k: 1"},"open_mode":"window"}"#;
        let source = r#"{"version":1,"files":{"heng_options.yaml":"a: 2","added.custom.yaml":"b: 3","skip.custom.yaml":"s: 9"},"open_mode":"browser"}"#;

        let (out, n_files, merged_mode) = merge_profile_json(
            Some(target),
            source,
            &["added.custom.yaml".into()],
            false,
            512 * 1024,
        )
        .unwrap();
        assert_eq!(n_files, 1);
        assert!(!merged_mode);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["files"]["heng_options.yaml"], "a: 1");
        assert_eq!(v["files"]["keep.custom.yaml"], "k: 1");
        assert_eq!(v["files"]["added.custom.yaml"], "b: 3");
        assert!(v["files"].get("skip.custom.yaml").is_none());
        assert_eq!(v["open_mode"], "window");
    }

    fn build_synthetic_scel(title: &str, syls: &[&str], entries: &[(&[u16], &str, u32)]) -> Vec<u8> {
        let mut buf = vec![0u8; 0x2628];
        buf[4..8].copy_from_slice(b"DCS\x01");
        let title_bytes: Vec<u8> = title
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        buf[0x0130..0x0130 + title_bytes.len()].copy_from_slice(&title_bytes);

        let mut off = 0x1540;
        buf[off..off + 4].copy_from_slice(&(syls.len() as u32).to_le_bytes());
        off += 4;
        for (i, s) in syls.iter().enumerate() {
            let sb: Vec<u8> = s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
            buf[off..off + 2].copy_from_slice(&(i as u16).to_le_bytes());
            buf[off + 2..off + 4].copy_from_slice(&(sb.len() as u16).to_le_bytes());
            off += 4;
            buf[off..off + sb.len()].copy_from_slice(&sb);
            off += sb.len();
        }

        for (py_idx, word, weight) in entries {
            buf.extend_from_slice(&1u16.to_le_bytes());
            buf.extend_from_slice(&((py_idx.len() * 2) as u16).to_le_bytes());
            for &idx in *py_idx {
                buf.extend_from_slice(&idx.to_le_bytes());
            }
            let wb: Vec<u8> = word.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
            buf.extend_from_slice(&(wb.len() as u16).to_le_bytes());
            buf.extend_from_slice(&wb);
            buf.extend_from_slice(&10u16.to_le_bytes());
            buf.extend_from_slice(&weight.to_le_bytes());
            buf.extend_from_slice(&[0u8; 6]);
        }
        buf
    }

    #[test]
    fn import_dictionary_supports_scel_dict_yaml_and_userdb() {
        // 1. 搜狗 .scel：自动提取 UTF-16LE 内置中文名 + 生成安全 ASCII 文件名
        let scel = build_synthetic_scel(
            "医学常用词库",
            &["a", "mo", "xi", "lin", "tou", "bao"],
            &[
                (&[0, 1, 2, 3], "阿莫西林", 42),
                (&[4, 5], "头孢", 18),
            ],
        );
        let imp_scel = import_dictionary_bytes(&scel, "医学常用.scel", 1000, MAX_IMPORT_ENTRIES).unwrap();
        assert_eq!(imp_scel.format, "scel");
        assert_eq!(imp_scel.suggested_display_name, "医学常用词库");
        assert!(imp_scel.suggested_file_name.ends_with(".userdb.txt"));
        assert!(imp_scel.suggested_file_name.starts_with("pack_"));
        assert_eq!(imp_scel.entry_count, 2);
        let scel_txt = String::from_utf8(imp_scel.userdb_bytes).unwrap();
        assert!(scel_txt.contains("a mo xi lin \t阿莫西林\t"));
        assert!(scel_txt.contains("tou bao \t头孢\t"));

        // 2. Rime .dict.yaml
        let yaml = concat!(
            "---\n",
            "name: finance_terms\n",
            "version: \"1.0\"\n",
            "...\n",
            "量化交易\tliang hua jiao yi\t50\n",
            "回撤\thui che\t20\n",
        );
        let imp_yaml = import_dictionary_bytes(yaml.as_bytes(), "金融术语.dict.yaml", 2000, MAX_IMPORT_ENTRIES).unwrap();
        assert_eq!(imp_yaml.format, "dict_yaml");
        assert_eq!(imp_yaml.suggested_display_name, "金融术语");
        assert_eq!(imp_yaml.suggested_file_name, "finance_terms.userdb.txt");
        assert_eq!(imp_yaml.entry_count, 2);

        // 3. 标准 .userdb.txt
        let udb = "# Rime user dictionary\n#@/db_name\tlegal\n#@/tick\t5\nfa lv \t法律\tc=3 d=2.0 t=5\n";
        let imp_udb = import_dictionary_bytes(udb.as_bytes(), "legal.userdb.txt", 3000, MAX_IMPORT_ENTRIES).unwrap();
        assert_eq!(imp_udb.format, "userdb");
        assert_eq!(imp_udb.suggested_file_name, "legal.userdb.txt");
        assert_eq!(imp_udb.entry_count, 1);
    }
}
