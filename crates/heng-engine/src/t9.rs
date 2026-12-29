//! 原生纯 Rust 中文九键（T9 九宫格）音节反查表与 DAG 构造器。
//!
//! 对齐 `runtime/rime-shared/t9.schema.yaml`：
//! - 2=ABC, 3=DEF, 4=GHI, 5=JKL, 6=MNO, 7=PQRS, 8=TUV, 9=WXYZ；1=分词(`'`)
//! - 支持纯数字整句解码（如 `64426` → `你好`、`94664486` → `中国`、`9674494664486736` → `我是中国人`）
//! - 支持九键声母简拼（如 `976` → `为什么`、`249` → `程序员`）与打字中途前缀补全（如 `644` → `你好`、`9466` → `中国`）
//! - 支持左侧拼音筛选栏锁定音节（混合态如 `mi'426` → `米糕`：已锁定段走精确全拼，剩余数字段走 T9 解码）

use std::ops::Range;
use std::sync::OnceLock;

use crate::fxhash::{FxHashMap, FxHashSet};
use crate::syllable::{
    lookup_syllable, prefix_range, syllable_str, EdgeKind, GraphEdge, SyllabifyOptions,
    SyllableGraph, SyllableId, MAX_SYLLABLE_LEN, SYLLABLES,
};

#[inline]
pub fn char_to_t9_digit(b: u8) -> Option<u8> {
    match b.to_ascii_lowercase() {
        b'a' | b'b' | b'c' => Some(b'2'),
        b'd' | b'e' | b'f' => Some(b'3'),
        b'g' | b'h' | b'i' => Some(b'4'),
        b'j' | b'k' | b'l' => Some(b'5'),
        b'm' | b'n' | b'o' => Some(b'6'),
        b'p' | b'q' | b'r' | b's' => Some(b'7'),
        b't' | b'u' | b'v' => Some(b'8'),
        b'w' | b'x' | b'y' | b'z' => Some(b'9'),
        _ => None,
    }
}

pub fn syllable_to_t9(s: &str) -> String {
    s.bytes()
        .filter_map(char_to_t9_digit)
        .map(|d| d as char)
        .collect()
}

/// 预计算的 416 音节 T9 反查表（首次使用 O(1) 懒初始化，常驻内存 < 64 KB）。
pub struct T9Table {
    /// 精确 T9 数字串（长度 1..=6）→ 匹配的全部标准音节 ID
    exact: FxHashMap<String, Vec<SyllableId>>,
    /// T9 前缀数字串（长度 2..=6）→ 以该数字串为严格前缀的音节 ID 列表（用于串尾未打完时补全）
    prefix: FxHashMap<String, Vec<SyllableId>>,
    /// 单数字键 `'2'..='9'`（下标 `d - b'2'`）对应的声母字母连续区间列表（2..=4 个区间）
    digit_abbrev_ranges: [Vec<Range<SyllableId>>; 8],
}

impl T9Table {
    pub fn global() -> &'static Self {
        static TABLE: OnceLock<T9Table> = OnceLock::new();
        TABLE.get_or_init(Self::build)
    }

    fn build() -> Self {
        let mut exact: FxHashMap<String, Vec<SyllableId>> = FxHashMap::default();
        let mut prefix: FxHashMap<String, Vec<SyllableId>> = FxHashMap::default();

        for (i, &syl) in SYLLABLES.iter().enumerate() {
            let id = i as SyllableId;
            let code = syllable_to_t9(syl);
            exact.entry(code.clone()).or_default().push(id);
            for plen in 2..code.len() {
                prefix
                    .entry(code[..plen].to_string())
                    .or_default()
                    .push(id);
            }
        }

        let digit_letters: [&[&str]; 8] = [
            &["a", "b", "c"],      // 2
            &["d", "e", "f"],      // 3
            &["g", "h"],           // 4 (i 无声母音节)
            &["j", "k", "l"],      // 5
            &["m", "n", "o"],      // 6
            &["p", "q", "r", "s"], // 7
            &["t"],                // 8 (u/v 无声母音节)
            &["w", "x", "y", "z"], // 9
        ];

        let mut digit_abbrev_ranges: [Vec<Range<SyllableId>>; 8] = Default::default();
        for (idx, letters) in digit_letters.iter().enumerate() {
            let mut ranges = Vec::with_capacity(4);
            for &l in *letters {
                if let Some(mut rng) = prefix_range(l) {
                    // 排除单字母自身 exact（a/e/o），避免与 Full 边重复
                    if matches!(l, "a" | "e" | "o") {
                        rng.start = rng.start.saturating_add(1);
                    }
                    if rng.start < rng.end {
                        ranges.push(rng);
                    }
                }
            }
            digit_abbrev_ranges[idx] = ranges;
        }

        Self {
            exact,
            prefix,
            digit_abbrev_ranges,
        }
    }

    #[inline]
    pub fn exact_syls(&self, digits: &str) -> &[SyllableId] {
        self.exact.get(digits).map(|v| v.as_slice()).unwrap_or(&[])
    }

    #[inline]
    pub fn prefix_syls(&self, digits: &str) -> &[SyllableId] {
        self.prefix.get(digits).map(|v| v.as_slice()).unwrap_or(&[])
    }
}

#[inline]
fn skip_apostrophes(bytes: &[u8], mut pos: usize) -> usize {
    while pos < bytes.len() && bytes[pos] == b'\'' {
        pos += 1;
    }
    pos
}

/// 将 T9 输入串（可含数字 `2..9`、分词符 `'` 及左侧栏锁定的小写拼音字母 `a..z`）构造成 `SyllableGraph`。
pub fn build_t9_graph(raw_input: &str, opts: SyllabifyOptions) -> SyllableGraph {
    let raw_clean: String = raw_input
        .bytes()
        .filter(|b| matches!(b, b'2'..=b'9' | b'\'') || b.is_ascii_alphabetic())
        .map(|b| b.to_ascii_lowercase() as char)
        .collect();
    let input = raw_clean.trim_start_matches('\'').to_string();
    let n = input.len();
    let bytes = input.as_bytes();
    let mut edges = vec![Vec::<GraphEdge>::new(); n + 1];
    let mut reachable = vec![false; n + 1];
    reachable[0] = true;

    let table = T9Table::global();
    let mut fuzzy_buf = Vec::with_capacity(8);

    for pos in 0..n {
        if !reachable[pos] {
            continue;
        }
        if bytes[pos] == b'\'' {
            reachable[pos + 1] = true;
            continue;
        }

        // 1. 已锁定的小写拼音字母段（如左侧栏点选 `mi` 后形成的 `mi'426`）：精确全拼匹配
        if bytes[pos].is_ascii_alphabetic() {
            let mut seg_end = pos;
            while seg_end < n && bytes[seg_end].is_ascii_alphabetic() {
                seg_end += 1;
            }
            let max_len = (seg_end - pos).min(MAX_SYLLABLE_LEN);
            let mut any_full = false;
            for len in 1..=max_len {
                let sub = &input[pos..pos + len];
                if let Some(id) = lookup_syllable(sub) {
                    any_full = true;
                    let to = skip_apostrophes(bytes, pos + len);
                    edges[pos].push(GraphEdge::exact(to, id, EdgeKind::Full));
                    reachable[to] = true;
                }
            }
            if !any_full && seg_end == n {
                if let Some(rng) = prefix_range(&input[pos..seg_end]) {
                    edges[pos].push(GraphEdge::range(n, rng, EdgeKind::Prefix));
                    reachable[n] = true;
                }
            }
            continue;
        }

        // 2. T9 数字段（连续 `2..9`）
        let mut seg_end = pos;
        while seg_end < n && matches!(bytes[seg_end], b'2'..=b'9') {
            seg_end += 1;
        }
        let max_len = (seg_end - pos).min(MAX_SYLLABLE_LEN);
        let mut any_exact = false;

        // 2a. 精确 T9 音节（长度 1..=max_len）
        for len in 1..=max_len {
            let sub = &input[pos..pos + len];
            let ids = table.exact_syls(sub);
            if !ids.is_empty() {
                any_exact = true;
                let to = skip_apostrophes(bytes, pos + len);
                reachable[to] = true;
                for &id in ids {
                    edges[pos].push(GraphEdge::exact(to, id, EdgeKind::Full));
                    if opts.fuzzy.any_enabled() {
                        fuzzy_buf.clear();
                        opts.fuzzy.fuzzy_variants(id, &mut fuzzy_buf);
                        for &fid in &fuzzy_buf {
                            let dup = edges[pos]
                                .iter()
                                .any(|e| e.to == to && e.exact_id() == Some(fid));
                            if !dup {
                                edges[pos].push(GraphEdge::exact(to, fid, EdgeKind::Fuzzy));
                            }
                        }
                    }
                }
            }
        }

        // 2b. 单数字与翘舌双数字声母简拼（`976` → 为什么、`94` → zh*、`24` → ch*、`74` → sh*）
        if opts.enable_abbrev {
            let d = bytes[pos];
            if (b'2'..=b'9').contains(&d) {
                let to = skip_apostrophes(bytes, pos + 1);
                let kind = if to == n {
                    EdgeKind::Prefix
                } else {
                    EdgeKind::Abbrev
                };
                for rng in &table.digit_abbrev_ranges[(d - b'2') as usize] {
                    edges[pos].push(GraphEdge::range(to, rng.clone(), kind));
                    reachable[to] = true;
                }
            }
            if max_len >= 2 {
                let p2 = &input[pos..pos + 2];
                let zh_ch_sh = match p2 {
                    "94" => Some("zh"),
                    "24" => Some("ch"),
                    "74" => Some("sh"),
                    _ => None,
                };
                if let Some(ini) = zh_ch_sh {
                    if let Some(rng) = prefix_range(ini) {
                        let to = skip_apostrophes(bytes, pos + 2);
                        let kind = if to == n {
                            EdgeKind::Prefix
                        } else {
                            EdgeKind::Abbrev
                        };
                        edges[pos].push(GraphEdge::range(to, rng, kind));
                        reachable[to] = true;
                    }
                }
            }
        }

        // 2c. 串尾未打完的 T9 多位前缀补全（如 `9466` → `zhong`、`644` 的尾 `4` 由 2b 覆盖）
        if seg_end == n {
            let tail_len = n - pos;
            if (2..=MAX_SYLLABLE_LEN).contains(&tail_len) {
                let tail = &input[pos..n];
                let pfxs = table.prefix_syls(tail);
                if !pfxs.is_empty() && (!any_exact || table.exact_syls(tail).is_empty()) {
                    // 限制前缀扇出，保证每个按键 < 1ms
                    for &id in pfxs.iter().take(24) {
                        let dup = edges[pos]
                            .iter()
                            .any(|e| e.to == n && e.exact_id() == Some(id));
                        if !dup {
                            edges[pos].push(GraphEdge::exact(n, id, EdgeKind::Prefix));
                            reachable[n] = true;
                        }
                    }
                }
            }
        }
    }

    let interpreted_len = (0..=n).rev().find(|&i| reachable[i]).unwrap_or(0);
    SyllableGraph {
        input,
        edges,
        interpreted_len,
    }
}

/// 为 T9 左侧拼音筛选栏生成当前首个未锁定数字段的候选拼音列表（最多 `limit` 项）。
/// 排序策略：优先放解码器主候选链上的对应音节，再按精确匹配（长音节优先）与前缀补全补齐。
pub fn sidebar_syllables(
    rem_raw: &str,
    pinned_syl_count: usize,
    candidate_syls: &[&[SyllableId]],
    limit: usize,
) -> Vec<String> {
    let digits = first_unpinned_digits(rem_raw);
    if digits.is_empty() {
        return Vec::new();
    }
    let table = T9Table::global();
    let mut out: Vec<String> = Vec::with_capacity(limit);
    let mut seen: FxHashSet<&'static str> = FxHashSet::default();

    // 1. 优先把顶部候选在该位置实际切分出的音节排到最前面（保证所见即所得）
    for syls in candidate_syls {
        if let Some(&id) = syls.get(pinned_syl_count) {
            let s = syllable_str(id);
            let code = syllable_to_t9(s);
            if !s.is_empty()
                && (digits.starts_with(&code) || code.starts_with(digits))
                && seen.insert(s)
            {
                out.push(s.to_string());
                if out.len() >= limit {
                    return out;
                }
            }
        }
    }

    // 2. 按数字段前缀长度从长到短枚举所有合法精确音节（如 `64426` → `ni`, `mi`, `o`）
    let max_len = digits.len().min(MAX_SYLLABLE_LEN);
    for len in (1..=max_len).rev() {
        for &id in table.exact_syls(&digits[..len]) {
            let s = syllable_str(id);
            if !s.is_empty() && seen.insert(s) {
                out.push(s.to_string());
                if out.len() >= limit {
                    return out;
                }
            }
        }
    }

    // 3. 若仍在输入半截音节（如 `9466`），补充前缀补全音节（如 `zhong`）
    if digits.len() >= 2 && digits.len() <= MAX_SYLLABLE_LEN {
        for &id in table.prefix_syls(digits) {
            let s = syllable_str(id);
            if !s.is_empty() && seen.insert(s) {
                out.push(s.to_string());
                if out.len() >= limit {
                    return out;
                }
            }
        }
    }

    out
}

/// 跳过已锁定的 `<letters>'` 段，返回剩余首个连续 T9 数字段（`2..9`）。
pub fn first_unpinned_digits(rem: &str) -> &str {
    let bytes = rem.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\'' {
            i += 1;
            continue;
        }
        if bytes[i].is_ascii_alphabetic() {
            while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            continue;
        }
        if matches!(bytes[i], b'2'..=b'9') {
            let start = i;
            while i < bytes.len() && matches!(bytes[i], b'2'..=b'9') {
                i += 1;
            }
            return &rem[start..i];
        }
        i += 1;
    }
    ""
}

/// 计算 `rem` 开头已经通过左侧栏锁定的拼音段个数（用于对齐候选 `syls` 下标）。
pub fn count_pinned_prefix_syllables(rem: &str) -> usize {
    let bytes = rem.as_bytes();
    let mut i = 0;
    let mut count = 0;
    while i < bytes.len() {
        if bytes[i] == b'\'' {
            i += 1;
            continue;
        }
        if bytes[i].is_ascii_alphabetic() {
            while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            count += 1;
            continue;
        }
        break;
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t9_mapping_and_graph_decode_exact_and_mixed_pinned() {
        assert_eq!(syllable_to_t9("nihao"), "64426");
        assert_eq!(syllable_to_t9("zhongguo"), "94664486");

        let g = build_t9_graph("64426", SyllabifyOptions::default());
        assert_eq!(g.interpreted_len, 5);
        assert!(g.edges[0]
            .iter()
            .any(|e| e.to == 2 && e.exact_id() == lookup_syllable("ni")));
        assert!(g.edges[0]
            .iter()
            .any(|e| e.to == 2 && e.exact_id() == lookup_syllable("mi")));
        assert!(g.edges[2]
            .iter()
            .any(|e| e.to == 5 && e.exact_id() == lookup_syllable("hao")));

        // 锁定前缀 `mi'426` 后，位置 0 只保留 `mi` 不再出现 `ni`
        let gm = build_t9_graph("mi'426", SyllabifyOptions::default());
        assert_eq!(gm.interpreted_len, 6);
        assert!(gm.edges[0]
            .iter()
            .any(|e| e.to == 3 && e.exact_id() == lookup_syllable("mi")));
        assert!(!gm.edges[0]
            .iter()
            .any(|e| e.exact_id() == lookup_syllable("ni")));
    }
}
