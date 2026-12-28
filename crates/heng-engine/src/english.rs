//! 阶段 3a：纯 Rust 英文词库 + 中英混输 + 自动大小写 + 短英文降权（替代 `melt_eng` / `cn_en` / `autocap_filter.lua` / `reduce_english_filter.lua`）。

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use crate::fxhash::FxHashSet;

#[derive(Debug, Clone)]
pub struct EnEntry {
    /// 小写索引键（用于二分检索与前缀补全）
    pub key: String,
    /// 词库规范拼写（如 `iPhone` / `macOS` / `README.md` / `X光` / `T恤`）
    pub text: String,
    /// 词频排名权重（越大越靠前）
    pub weight: u32,
    /// 是否来自 `cn_en.txt` 中英混输词表
    pub is_cn_en: bool,
}

/// 英文与中英混输词典（有序数组，O(log N) 精确/前缀查词，< 2 µs）。
pub struct EnglishDict {
    entries: Vec<EnEntry>,
    reduced_words: FxHashSet<&'static str>,
}

/// 与 `rime_ice.schema.yaml` `reduce_english_filter` 一致的短英文降权集合。
const REDUCED_ENGLISH_WORDS: &[&str] = &[
    "aid", "ann", "bail", "bait", "bam", "band", "bans", "bat", "bay", "bend", "bent", "benz",
    "bib", "bid", "bien", "biz", "boc", "bop", "bos", "bud", "buf", "bus", "bach", "bench",
    "bush", "bog", "cab", "cad", "cain", "cam", "cans", "cap", "cef", "chad", "chan", "chap",
    "chef", "cher", "chew", "chic", "chime", "chin", "chip", "chit", "coup", "cum", "cunt",
    "cur", "couch", "dab", "dag", "dal", "dam", "dent", "dew", "dial", "diet", "dim", "din",
    "dip", "dis", "dit", "doug", "dub", "dug", "dunn", "don", "fab", "fax", "fob", "fog",
    "foul", "fur", "fend", "gag", "gail", "gain", "gal", "gam", "gaol", "ged", "gel", "ger",
    "guam", "gus", "gut", "hail", "ham", "hank", "hans", "hat", "hay", "heil", "heir", "hem",
    "hep", "hex", "hud", "hum", "hung", "hunk", "hut", "hush", "jim", "jug", "kat", "lab",
    "lad", "lag", "laid", "lam", "laos", "lap", "lat", "lax", "lay", "led", "leg", "lex",
    "liam", "lib", "lichen", "lid", "lied", "lien", "lies", "linn", "lip", "lit", "liz", "lob",
    "lug", "lund", "lung", "lux", "lash", "loch", "lush", "mag", "maid", "mann", "mar", "mat",
    "med", "mel", "mend", "mens", "ment", "mil", "mins", "mint", "mob", "moc", "mop", "mos",
    "mot", "mud", "mug", "mum", "mesh", "nap", "nat", "nay", "neil", "nib", "nip", "noun",
    "nous", "nun", "nut", "nail", "nash", "pac", "paid", "pail", "pain", "pair", "pak", "pal",
    "pam", "pans", "pant", "pap", "par", "pat", "paw", "pax", "pens", "pic", "pier", "pies",
    "pins", "pint", "pit", "pix", "pod", "pop", "pos", "posh", "pot", "pour", "pow", "pub",
    "pinch", "pouch", "rand", "rant", "rent", "rep", "res", "ret", "rex", "rib", "rid", "rig",
    "rim", "rub", "rug", "rum", "runc", "runs", "ranch", "sac", "sail", "sal", "sam", "sans",
    "sap", "saw", "sax", "sew", "sham", "shaw", "shin", "sig", "sin", "sip", "sis", "suit",
    "sung", "suns", "sup", "sur", "sus", "tad", "tail", "taj", "tar", "tax", "tec", "ted",
    "tel", "ter", "tex", "tic", "tied", "tier", "ties", "tim", "tin", "tit", "tour", "tout",
    "tum", "wag", "wand", "womens", "wap", "wax", "weir", "won", "went", "yan", "yen", "zach",
    "my", "mt", "dj", "as", "js", "cs", "ak", "ps", "cd", "cn", "hk", "bt", "pk", "ml",
];

impl EnglishDict {
    pub fn empty() -> Self {
        Self {
            entries: Vec::new(),
            reduced_words: REDUCED_ENGLISH_WORDS.iter().copied().collect(),
        }
    }

    /// 从 `rime-shared/en_dicts/` 加载 `en.dict.yaml`、`en_ext.dict.yaml` 与 `cn_en.txt`。
    pub fn load_from_rime_shared(shared_dir: &Path) -> Self {
        let mut dict = Self::empty();
        let en_dir = shared_dir.join("en_dicts");
        if !en_dir.is_dir() {
            return dict;
        }
        let mut seen: FxHashSet<(String, String)> = FxHashSet::default();
        // en.dict.yaml 越靠前越常见，赋予递减词频
        dict.load_yaml_dict(&en_dir.join("en.dict.yaml"), 30_000, &mut seen);
        dict.load_yaml_dict(&en_dir.join("en_ext.dict.yaml"), 10_000, &mut seen);
        dict.load_cn_en_table(&en_dir.join("cn_en.txt"), &mut seen);

        dict.entries.sort_unstable_by(|a, b| {
            a.key
                .cmp(&b.key)
                .then_with(|| b.weight.cmp(&a.weight))
                .then_with(|| a.text.cmp(&b.text))
        });
        dict
    }

    /// 供单元测试手动添加词条。
    pub fn push_test_entry(&mut self, code: &str, text: &str, weight: u32, is_cn_en: bool) {
        self.entries.push(EnEntry {
            key: code.to_ascii_lowercase(),
            text: text.to_string(),
            weight,
            is_cn_en,
        });
        self.entries.sort_unstable_by(|a, b| {
            a.key
                .cmp(&b.key)
                .then_with(|| b.weight.cmp(&a.weight))
                .then_with(|| a.text.cmp(&b.text))
        });
    }

    fn load_yaml_dict(
        &mut self,
        path: &Path,
        base_weight: u32,
        seen: &mut FxHashSet<(String, String)>,
    ) {
        let Ok(file) = File::open(path) else { return };
        let reader = BufReader::with_capacity(64 * 1024, file);
        let mut in_header = false;
        let mut header_done = false;
        let mut rank = 0u32;

        for line in reader.lines().map_while(Result::ok) {
            let trimmed = line.trim();
            if !header_done {
                if trimmed == "---" {
                    in_header = true;
                    continue;
                }
                if trimmed == "..." {
                    header_done = true;
                    continue;
                }
                if in_header || trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                header_done = true;
            }
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let mut it = line.split('\t');
            let Some(text) = it.next().map(str::trim) else {
                continue;
            };
            let code = it.next().map(str::trim).filter(|s| !s.is_empty()).unwrap_or(text);
            let explicit_w = it.next().and_then(|s| s.trim().parse::<u32>().ok());
            if text.is_empty() || code.is_empty() {
                continue;
            }
            let key = code.to_ascii_lowercase();
            if !seen.insert((key.clone(), text.to_string())) {
                continue;
            }
            let weight = explicit_w.unwrap_or_else(|| base_weight.saturating_sub(rank).max(10));
            rank = rank.saturating_add(1);
            self.entries.push(EnEntry {
                key,
                text: text.to_string(),
                weight,
                is_cn_en: false,
            });
        }
    }

    fn load_cn_en_table(&mut self, path: &Path, seen: &mut FxHashSet<(String, String)>) {
        let Ok(file) = File::open(path) else { return };
        let reader = BufReader::with_capacity(64 * 1024, file);
        for line in reader.lines().map_while(Result::ok) {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let mut it = line.split('\t');
            let Some(text) = it.next().map(str::trim) else {
                continue;
            };
            let Some(code) = it.next().map(str::trim) else {
                continue;
            };
            if text.is_empty() || code.is_empty() {
                continue;
            }
            let key = code.to_ascii_lowercase();
            if !seen.insert((key.clone(), text.to_string())) {
                continue;
            }
            self.entries.push(EnEntry {
                key,
                text: text.to_string(),
                weight: 80_000,
                is_cn_en: true,
            });
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 是否属于 `reduce_english_filter` 降权词表（如 `rug`/`bus`/`my`）。
    #[inline]
    pub fn is_reduced(&self, input_lower: &str) -> bool {
        self.reduced_words.contains(input_lower)
    }

    /// 查询精确匹配与前缀补全候选（自动套用 `autocap` 大小写规则）。
    /// 返回 `(显示词, 是否精确匹配, 是否中英混输, 权重)`。
    pub fn query(&self, raw_input: &str, max_results: usize) -> Vec<(String, bool, bool, u32)> {
        if raw_input.len() < 2 || self.entries.is_empty() || max_results == 0 {
            return Vec::new();
        }
        let lower = raw_input.to_ascii_lowercase();
        let lo = self.entries.partition_point(|e| e.key.as_str() < lower.as_str());
        if lo >= self.entries.len() {
            return Vec::new();
        }

        let mut exact: Vec<(&EnEntry, String)> = Vec::new();
        let mut prefix: Vec<(&EnEntry, String)> = Vec::new();

        // 扫描以 lower 为前缀的连续区间（最多扫描 256 条以保亚微秒延迟）
        let scan_end = (lo + 256).min(self.entries.len());
        for e in &self.entries[lo..scan_end] {
            if !e.key.starts_with(lower.as_str()) {
                break;
            }
            let formatted = apply_autocap(raw_input, &e.text, e.is_cn_en);
            if e.key == lower {
                exact.push((e, formatted));
            } else if raw_input.len() >= 3 {
                prefix.push((e, formatted));
            }
        }

        exact.sort_by_key(|item| std::cmp::Reverse(item.0.weight));
        prefix.sort_by(|a, b| {
            b.0.is_cn_en
                .cmp(&a.0.is_cn_en)
                .then_with(|| a.0.key.len().cmp(&b.0.key.len()))
                .then_with(|| b.0.weight.cmp(&a.0.weight))
        });

        let mut out = Vec::with_capacity(max_results.min(16));
        let mut seen: FxHashSet<String> = FxHashSet::default();
        for (e, text) in exact {
            if out.len() >= max_results {
                break;
            }
            if seen.insert(text.clone()) {
                out.push((text, true, e.is_cn_en, e.weight));
            }
        }
        for (e, text) in prefix {
            if out.len() >= max_results {
                break;
            }
            if seen.insert(text.clone()) {
                out.push((text, false, e.is_cn_en, e.weight));
            }
        }
        out
    }
}

/// 英文自动大小写（对齐 `autocap_filter.lua`）：
/// - `HELLO`（前两字母均大写且非混输）→ 全部大写
/// - `Hello`（首字母大写、第二字母小写且词条本身纯小写）→ 首字母大写
/// - 其它情况保留词库规范大小写（如 `iPhone` / `macOS` / `T恤`）。
pub fn apply_autocap(raw_input: &str, dict_text: &str, is_cn_en: bool) -> String {
    if is_cn_en || dict_text.is_empty() || !dict_text.is_ascii() {
        return dict_text.to_string();
    }
    let bytes = raw_input.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_uppercase() && bytes[1].is_ascii_uppercase() {
        return dict_text.to_ascii_uppercase();
    }
    if bytes.first().is_some_and(|b| b.is_ascii_uppercase())
        && dict_text.bytes().all(|b| !b.is_ascii_uppercase())
    {
        let mut chars = dict_text.chars();
        if let Some(first) = chars.next() {
            let mut s = String::with_capacity(dict_text.len());
            s.push(first.to_ascii_uppercase());
            s.push_str(chars.as_str());
            return s;
        }
    }
    dict_text.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn english_lookup_autocap_cn_en_and_reduce_filter() {
        let mut d = EnglishDict::empty();
        d.push_test_entry("hello", "hello", 25_000, false);
        d.push_test_entry("helloworld", "HelloWorld", 10_000, false);
        d.push_test_entry("iphone", "iPhone", 20_000, false);
        d.push_test_entry("txu", "T恤", 80_000, true);

        let r1 = d.query("Hello", 5);
        assert_eq!(r1[0].0, "Hello");
        assert!(r1[0].1);

        let r2 = d.query("HELLO", 5);
        assert_eq!(r2[0].0, "HELLO");

        let r3 = d.query("iphone", 5);
        assert_eq!(r3[0].0, "iPhone");

        let r4 = d.query("txu", 5);
        assert_eq!(r4[0].0, "T恤");
        assert!(r4[0].2);

        assert!(d.is_reduced("rug"));
        assert!(d.is_reduced("bus"));
        assert!(!d.is_reduced("hello"));
    }
}
