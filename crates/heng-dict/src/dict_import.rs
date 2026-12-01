//! 搜狗 / QQ 细胞词库（.scel / .qcel）解析与格式转换。
//!
//! 文件结构（小端序，UTF-16LE 文本）：
//! - 0x0000-0x153F 基本信息：0x0124 总词条数、0x0130 词库名
//! - 0x1540        拼音表：count(u32) + [索引(u16)][字节长(u16)][拼音] × count
//! - 0x2628        词条表：每组 [同音词数(u16)][拼音索引表长(u16,字节)][索引…]
//!                       再跟「同音词数」条 [词长(u16,字节)][词][附加长(u16)][附加]
//!                       附加段前 4 字节是词频
//!
//! 输出两种格式：
//! - Phrase：词<TAB>拼音连写<TAB>权重，给 custom_phrase.txt（精确匹配）
//! - Dict  ：词<TAB>拼音空格分隔<TAB>权重，给 *.dict.yaml（参与组句与调频）

use std::collections::HashMap;

const MAGIC: &[u8] = b"DCS\x01";
const PY_OFFSET: usize = 0x1540;
const WORD_OFFSET: usize = 0x2628;

/// 一条词条：词、逐字拼音、词频
#[derive(Debug, Clone)]
pub struct DictEntry {
    pub word: String,
    pub syllables: Vec<String>,
    pub weight: u32,
}

fn u16_at(d: &[u8], off: usize) -> Option<u16> {
    d.get(off..off + 2).map(|b| u16::from_le_bytes([b[0], b[1]]))
}

fn u32_at(d: &[u8], off: usize) -> Option<u32> {
    d.get(off..off + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// UTF-16LE 字节 → String（长度单位是字节，需为偶数）
fn utf16_at(d: &[u8], off: usize, len: usize) -> Option<String> {
    if len % 2 != 0 {
        return None;
    }
    let bytes = d.get(off..off + len)?;
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    Some(String::from_utf16_lossy(&units))
}

/// 解析拼音表，返回按索引排列的音节表
fn read_syllables(d: &[u8]) -> Result<Vec<String>, String> {
    let count = u32_at(d, PY_OFFSET).ok_or("拼音表越界")? as usize;
    if count == 0 || count > 10_000 {
        return Err(format!("拼音表条目数异常: {count}"));
    }
    let mut syl = vec![String::new(); count];
    let mut off = PY_OFFSET + 4;
    for _ in 0..count {
        let idx = u16_at(d, off).ok_or("拼音表越界")? as usize;
        let len = u16_at(d, off + 2).ok_or("拼音表越界")? as usize;
        off += 4;
        let s = utf16_at(d, off, len).ok_or("拼音内容越界")?;
        off += len;
        if idx >= count {
            return Err(format!("拼音索引 {idx} 超出 {count}"));
        }
        syl[idx] = s;
    }
    Ok(syl)
}

/// 解析词条表；遇到截断就返回已读到的部分（与官方工具一致）
fn read_entries(d: &[u8], syl: &[String]) -> Vec<DictEntry> {
    let mut out = Vec::new();
    let mut off = WORD_OFFSET;
    while off + 4 <= d.len() {
        let Some(same) = u16_at(d, off) else { break };
        let Some(py_len) = u16_at(d, off + 2) else { break };
        off += 4;
        let py_len = py_len as usize;
        if py_len % 2 != 0 || off + py_len > d.len() {
            break;
        }
        let mut syllables = Vec::with_capacity(py_len / 2);
        let mut bad = false;
        for i in 0..py_len / 2 {
            match u16_at(d, off + i * 2) {
                Some(v) if (v as usize) < syl.len() => syllables.push(syl[v as usize].clone()),
                _ => {
                    bad = true;
                    break;
                }
            }
        }
        off += py_len;
        if bad || same == 0 || syllables.is_empty() {
            break;
        }
        for _ in 0..same {
            let Some(wlen) = u16_at(d, off) else { return out };
            off += 2;
            let Some(word) = utf16_at(d, off, wlen as usize) else { return out };
            off += wlen as usize;
            let Some(elen) = u16_at(d, off) else { return out };
            off += 2;
            let elen = elen as usize;
            if off + elen > d.len() {
                return out;
            }
            let weight = u32_at(d, off).unwrap_or(0);
            off += elen;
            out.push(DictEntry {
                word,
                syllables: syllables.clone(),
                weight,
            });
        }
    }
    out
}

pub fn parse_scel(d: &[u8]) -> Result<Vec<DictEntry>, String> {
    if d.len() < WORD_OFFSET || d.get(4..8) != Some(MAGIC) {
        return Err("不是细胞词库（未找到 DCS 头）".into());
    }
    let syl = read_syllables(d)?;
    let entries = read_entries(d, &syl);
    if entries.is_empty() {
        return Err("没解析出词条".into());
    }
    Ok(entries)
}

pub fn parse_file(path: &std::path::Path) -> Result<Vec<DictEntry>, String> {
    let data = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    parse_scel(&data)
}

/// 输出样式
pub enum OutFormat {
    /// custom_phrase.txt：拼音连写，权重上限 99
    Phrase,
    /// *.dict.yaml：拼音空格分隔，权重上限 100
    Dict { name: String },
}

impl OutFormat {
    fn cap(&self) -> u32 {
        match self {
            OutFormat::Phrase => 99,
            OutFormat::Dict { .. } => 100,
        }
    }
}

/// 多文件合并去重 → 渲染文本
pub fn render(
    files: &[(String, Vec<DictEntry>)],
    format: &OutFormat,
    min_weight: u32,
    max: usize,
    keep_single: bool,
) -> String {
    // 保留首次出现顺序（与 Python dict 语义一致），重复词条取更高词频
    let mut order: Vec<(String, Vec<String>, u32)> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for (_, entries) in files {
        for e in entries {
            if !keep_single && e.word.chars().count() < 2 {
                continue;
            }
            if e.weight < min_weight {
                continue;
            }
            match index.get(&e.word) {
                Some(&i) => {
                    if e.weight > order[i].2 {
                        order[i].1 = e.syllables.clone();
                        order[i].2 = e.weight;
                    }
                }
                None => {
                    index.insert(e.word.clone(), order.len());
                    order.push((e.word.clone(), e.syllables.clone(), e.weight));
                }
            }
        }
    }

    // 按词频降序，稳定排序保持同权重的原顺序
    order.sort_by(|a, b| b.2.cmp(&a.2));
    order.truncate(max);

    let top = order.first().map(|e| e.2).unwrap_or(1).max(1);
    let cap = format.cap() as f64;
    let mut body = String::new();
    for (word, syllables, weight) in &order {
        let w = ((*weight as f64 / top as f64) * cap).round().max(1.0);
        let code = match format {
            OutFormat::Phrase => syllables.concat(),
            OutFormat::Dict { .. } => syllables.join(" "),
        };
        body.push_str(word);
        body.push('\t');
        body.push_str(&code);
        body.push('\t');
        body.push_str(&(w as u32).to_string());
        body.push('\n');
    }

    match format {
        OutFormat::Phrase => body,
        OutFormat::Dict { name } => {
            let head = format!(
                "# Rime dictionary\n# encoding: utf-8\n#\n# 由 heng-cli dict-import 从细胞词库生成\n---\nname: {name}\nversion: \"1.0\"\nsort: by_weight\n...\n"
            );
            head + &body
        }
    }
}
