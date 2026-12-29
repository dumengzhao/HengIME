//! 全 7 种雾凇双拼方案（自然码 / 小鹤 / 微软 / 搜狗 / 智能ABC / 拼音加加 / 紫光）的
//! 精确规则编译与双键反查表。
//!
//! 每一套方案都严格逐条转录自 `double_pinyin*.schema.yaml` 的 `speller/algebra`，
//! 在首次使用时对 416 个标准汉语拼音音节一次性建立：
//! 1. `pair_to_syls`: `[u8; 2] -> Vec<SyllableId>`（O(1) 双键精确解码）
//! 2. `first_key_ranges`: `[Vec<Range<SyllableId>>; 26]`（奇数键半拼前缀实时候选）
//!
//! 下游的 Viterbi 整句解码、UserDb 调频造词、模糊音、中英混输、Emoji、OpenCC 简繁、
//! 日期/计算器/金额/Unicode 全套复用零重复代码。

use std::ops::Range;
use std::sync::OnceLock;

use crate::fxhash::FxHashMap;
use crate::syllable::{SyllableId, SYLLABLES};

/// 支持的全部 7 种雾凇双拼方案。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShuangpinScheme {
    /// 自然码双拼（`double_pinyin`）
    Natural,
    /// 小鹤双拼（`double_pinyin_flypy`）
    Flypy,
    /// 微软双拼（`double_pinyin_mspy`）
    Mspy,
    /// 搜狗双拼（`double_pinyin_sogou`）
    Sogou,
    /// 智能 ABC 双拼（`double_pinyin_abc`）
    Abc,
    /// 拼音加加双拼（`double_pinyin_jiajia`）
    Jiajia,
    /// 紫光双拼（`double_pinyin_ziguang`）
    Ziguang,
}

/// 输入法拼音编码方案（全拼、中文九键 T9 或双拼）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum InputScheme {
    #[default]
    Quanpin,
    T9,
    Shuangpin(ShuangpinScheme),
}

impl InputScheme {
    /// 根据 Rime `schema_id` 解析对应的原生编码方案。
    pub fn from_schema_id(id: &str) -> Option<Self> {
        match id {
            "rime_ice" | "luna_pinyin" | "luna_pinyin_simp" | "luna_pinyin_tw"
            | "luna_quanpin" | "terra_pinyin" => Some(Self::Quanpin),
            "t9" => Some(Self::T9),
            "double_pinyin" => Some(Self::Shuangpin(ShuangpinScheme::Natural)),
            "double_pinyin_flypy" => Some(Self::Shuangpin(ShuangpinScheme::Flypy)),
            "double_pinyin_mspy" => Some(Self::Shuangpin(ShuangpinScheme::Mspy)),
            "double_pinyin_sogou" => Some(Self::Shuangpin(ShuangpinScheme::Sogou)),
            "double_pinyin_abc" => Some(Self::Shuangpin(ShuangpinScheme::Abc)),
            "double_pinyin_jiajia" => Some(Self::Shuangpin(ShuangpinScheme::Jiajia)),
            "double_pinyin_ziguang" => Some(Self::Shuangpin(ShuangpinScheme::Ziguang)),
            _ => None,
        }
    }

    pub fn schema_id(self) -> &'static str {
        match self {
            Self::Quanpin => "rime_ice",
            Self::T9 => "t9",
            Self::Shuangpin(s) => s.schema_id(),
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Quanpin => "雾凇拼音 (Native)",
            Self::T9 => "中文九键 (Native)",
            Self::Shuangpin(s) => s.display_name(),
        }
    }

    /// 微软 / 搜狗 / 紫光双拼将 `;` 用作韵母 `ing`。
    #[inline]
    pub fn uses_semicolon(self) -> bool {
        matches!(
            self,
            Self::Shuangpin(
                ShuangpinScheme::Mspy | ShuangpinScheme::Sogou | ShuangpinScheme::Ziguang
            )
        )
    }
}

impl ShuangpinScheme {
    pub const ALL: [Self; 7] = [
        Self::Natural,
        Self::Flypy,
        Self::Mspy,
        Self::Sogou,
        Self::Abc,
        Self::Jiajia,
        Self::Ziguang,
    ];

    pub fn schema_id(self) -> &'static str {
        match self {
            Self::Natural => "double_pinyin",
            Self::Flypy => "double_pinyin_flypy",
            Self::Mspy => "double_pinyin_mspy",
            Self::Sogou => "double_pinyin_sogou",
            Self::Abc => "double_pinyin_abc",
            Self::Jiajia => "double_pinyin_jiajia",
            Self::Ziguang => "double_pinyin_ziguang",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Natural => "自然码双拼 (Native)",
            Self::Flypy => "小鹤双拼 (Native)",
            Self::Mspy => "微软双拼 (Native)",
            Self::Sogou => "搜狗双拼 (Native)",
            Self::Abc => "智能ABC双拼 (Native)",
            Self::Jiajia => "拼音加加双拼 (Native)",
            Self::Ziguang => "紫光双拼 (Native)",
        }
    }

    #[inline]
    pub fn uses_semicolon(self) -> bool {
        matches!(self, Self::Mspy | Self::Sogou | Self::Ziguang)
    }

    /// 获取该方案预计算好的静态双键反查表。
    pub fn table(self) -> &'static ShuangpinTable {
        match self {
            Self::Natural => {
                static T: OnceLock<ShuangpinTable> = OnceLock::new();
                T.get_or_init(|| ShuangpinTable::build(Self::Natural))
            }
            Self::Flypy => {
                static T: OnceLock<ShuangpinTable> = OnceLock::new();
                T.get_or_init(|| ShuangpinTable::build(Self::Flypy))
            }
            Self::Mspy => {
                static T: OnceLock<ShuangpinTable> = OnceLock::new();
                T.get_or_init(|| ShuangpinTable::build(Self::Mspy))
            }
            Self::Sogou => {
                static T: OnceLock<ShuangpinTable> = OnceLock::new();
                T.get_or_init(|| ShuangpinTable::build(Self::Sogou))
            }
            Self::Abc => {
                static T: OnceLock<ShuangpinTable> = OnceLock::new();
                T.get_or_init(|| ShuangpinTable::build(Self::Abc))
            }
            Self::Jiajia => {
                static T: OnceLock<ShuangpinTable> = OnceLock::new();
                T.get_or_init(|| ShuangpinTable::build(Self::Jiajia))
            }
            Self::Ziguang => {
                static T: OnceLock<ShuangpinTable> = OnceLock::new();
                T.get_or_init(|| ShuangpinTable::build(Self::Ziguang))
            }
        }
    }
}

/// 双拼双键反查与单键前缀区间表。
pub struct ShuangpinTable {
    pair_to_syls: FxHashMap<[u8; 2], Vec<SyllableId>>,
    /// 按首键 `b'a'..=b'z'` 分组的有序连续 `SyllableId` 区间（每键通常仅 1~3 段）。
    first_key_ranges: [Vec<Range<SyllableId>>; 26],
}

impl ShuangpinTable {
    fn build(scheme: ShuangpinScheme) -> Self {
        let mut pair_to_syls: FxHashMap<[u8; 2], Vec<SyllableId>> = FxHashMap::default();
        let mut by_first: [Vec<SyllableId>; 26] = std::array::from_fn(|_| Vec::new());

        for (idx, &syl) in SYLLABLES.iter().enumerate() {
            let id = idx as SyllableId;
            for code in encode_syllable(scheme, syl) {
                let entry = pair_to_syls.entry(code).or_default();
                if !entry.contains(&id) {
                    entry.push(id);
                }
                if code[0].is_ascii_lowercase() {
                    by_first[(code[0] - b'a') as usize].push(id);
                }
            }
        }

        for list in pair_to_syls.values_mut() {
            list.sort_unstable();
            list.dedup();
        }

        let first_key_ranges = std::array::from_fn(|i| {
            let ids = &mut by_first[i];
            ids.sort_unstable();
            ids.dedup();
            compress_id_ranges(ids)
        });

        Self {
            pair_to_syls,
            first_key_ranges,
        }
    }

    #[inline]
    pub fn lookup_pair(&self, pair: [u8; 2]) -> &[SyllableId] {
        self.pair_to_syls
            .get(&pair)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    #[inline]
    pub fn prefix_ranges(&self, first_key: u8) -> &[Range<SyllableId>] {
        if first_key.is_ascii_lowercase() {
            &self.first_key_ranges[(first_key - b'a') as usize]
        } else {
            &[]
        }
    }
}

fn compress_id_ranges(ids: &[SyllableId]) -> Vec<Range<SyllableId>> {
    let mut ranges = Vec::new();
    let mut i = 0usize;
    while i < ids.len() {
        let start = ids[i];
        let mut end = start + 1;
        i += 1;
        while i < ids.len() && ids[i] == end {
            end += 1;
            i += 1;
        }
        ranges.push(start..end);
    }
    ranges
}

// ---------- 严格对齐 Rime algebra 的编码器（使用大写哨兵字节防止二次替换） ----------

fn derive_jqxy_u_to_v(forms: &mut Vec<String>) {
    let len = forms.len();
    for i in 0..len {
        let b = forms[i].as_bytes();
        if b.len() == 2 && matches!(b[0], b'j' | b'q' | b'x' | b'y') && b[1] == b'u' {
            let mut s = forms[i].clone();
            s.pop();
            s.push('v');
            if !forms.contains(&s) {
                forms.push(s);
            }
        }
    }
}

fn derive_aoe_double(forms: &mut Vec<String>) {
    // derive/^([aoe])([ioun])$/$1$1$2/
    let len = forms.len();
    for i in 0..len {
        let b = forms[i].as_bytes();
        if b.len() == 2 && matches!(b[0], b'a' | b'o' | b'e') && matches!(b[1], b'i' | b'o' | b'u' | b'n') {
            let s = format!("{}{}", b[0] as char, forms[i]);
            if !forms.contains(&s) {
                forms.push(s);
            }
        }
    }
}

fn xform_aoe_ng_double(forms: &mut [String]) {
    // xform/^([aoe])(ng)?$/$1$1$2/
    for s in forms.iter_mut() {
        let b = s.as_bytes();
        if (b.len() == 1 && matches!(b[0], b'a' | b'o' | b'e'))
            || (b.len() == 3 && matches!(b[0], b'a' | b'o' | b'e') && &b[1..] == b"ng")
        {
            s.insert(0, b[0] as char);
        }
    }
}

fn derive_aoe_prefix_o(forms: &mut Vec<String>) {
    // derive/^([aoe].*)$/o$1/
    let len = forms.len();
    for i in 0..len {
        let b = forms[i].as_bytes();
        if !b.is_empty() && matches!(b[0], b'a' | b'o' | b'e') {
            let s = format!("o{}", forms[i]);
            if !forms.contains(&s) {
                forms.push(s);
            }
        }
    }
}

fn xform_ae_double(forms: &mut [String]) {
    // xform/^([ae])(.*)$/$1$1$2/
    for s in forms.iter_mut() {
        let b = s.as_bytes();
        if !b.is_empty() && matches!(b[0], b'a' | b'e') {
            s.insert(0, b[0] as char);
        }
    }
}

fn xform_prefix(forms: &mut [String], pfx: &str, repl: &str) {
    for s in forms.iter_mut() {
        if let Some(rest) = s.strip_prefix(pfx) {
            *s = format!("{repl}{rest}");
        }
    }
}

fn xform_suffix(forms: &mut [String], sfx: &str, repl: &str, need_leading_char: bool) {
    for s in forms.iter_mut() {
        if let Some(stem) = s.strip_suffix(sfx) {
            if !need_leading_char || !stem.is_empty() {
                *s = format!("{stem}{repl}");
            }
        }
    }
}

fn xform_suffix_any(forms: &mut [String], sfxs: &[&str], repl: &str, need_leading_char: bool) {
    for s in forms.iter_mut() {
        for &sfx in sfxs {
            if let Some(stem) = s.strip_suffix(sfx) {
                if !need_leading_char || !stem.is_empty() {
                    *s = format!("{stem}{repl}");
                    break;
                }
            }
        }
    }
}

fn derive_suffix(forms: &mut Vec<String>, sfx: &str, repl: &str) {
    let len = forms.len();
    for i in 0..len {
        if let Some(stem) = forms[i].strip_suffix(sfx) {
            let s = format!("{stem}{repl}");
            if !forms.contains(&s) {
                forms.push(s);
            }
        }
    }
}

/// 将标准汉语拼音音节编码为该双拼方案下的所有合法 2 字节按键组合。
pub fn encode_syllable(scheme: ShuangpinScheme, syl: &str) -> Vec<[u8; 2]> {
    let mut forms = vec![syl.to_string()];

    match scheme {
        ShuangpinScheme::Natural => {
            derive_jqxy_u_to_v(&mut forms);
            derive_aoe_double(&mut forms);
            xform_aoe_ng_double(&mut forms);
            xform_suffix(&mut forms, "iu", "Q", false);
            xform_suffix_any(&mut forms, &["ia", "ua"], "W", false);
            xform_suffix_any(&mut forms, &["uan", "van"], "R", false);
            xform_suffix_any(&mut forms, &["ue", "ve"], "T", false);
            xform_suffix_any(&mut forms, &["ing", "uai"], "Y", false);
            xform_prefix(&mut forms, "sh", "U");
            xform_prefix(&mut forms, "ch", "I");
            xform_prefix(&mut forms, "zh", "V");
            xform_suffix(&mut forms, "uo", "O", false);
            xform_suffix_any(&mut forms, &["un", "vn"], "P", false);
            xform_suffix_any(&mut forms, &["iong", "ong"], "S", true);
            xform_suffix_any(&mut forms, &["iang", "uang"], "D", false);
            xform_suffix(&mut forms, "en", "F", true);
            xform_suffix(&mut forms, "eng", "G", true);
            xform_suffix(&mut forms, "ang", "H", true);
            xform_suffix(&mut forms, "ian", "M", false);
            xform_suffix(&mut forms, "an", "J", true);
            xform_suffix(&mut forms, "iao", "C", false);
            xform_suffix(&mut forms, "ao", "K", true);
            xform_suffix(&mut forms, "ai", "L", true);
            xform_suffix(&mut forms, "ei", "Z", true);
            xform_suffix(&mut forms, "ie", "X", false);
            xform_suffix(&mut forms, "ui", "V", false);
            xform_suffix(&mut forms, "ou", "B", true);
            xform_suffix(&mut forms, "in", "N", false);
        }
        ShuangpinScheme::Flypy => {
            derive_jqxy_u_to_v(&mut forms);
            derive_aoe_double(&mut forms);
            xform_aoe_ng_double(&mut forms);
            xform_suffix(&mut forms, "iu", "Q", false);
            xform_suffix(&mut forms, "ei", "W", true);
            xform_suffix(&mut forms, "uan", "R", false);
            xform_suffix_any(&mut forms, &["ue", "ve"], "T", false);
            xform_suffix(&mut forms, "un", "Y", false);
            xform_prefix(&mut forms, "sh", "U");
            xform_prefix(&mut forms, "ch", "I");
            xform_prefix(&mut forms, "zh", "V");
            xform_suffix(&mut forms, "uo", "O", false);
            xform_suffix(&mut forms, "ie", "P", false);
            xform_suffix_any(&mut forms, &["iong", "ong"], "S", true);
            xform_suffix_any(&mut forms, &["ing", "uai"], "K", false);
            xform_suffix(&mut forms, "ai", "D", true);
            xform_suffix(&mut forms, "en", "F", true);
            xform_suffix(&mut forms, "eng", "G", true);
            xform_suffix_any(&mut forms, &["iang", "uang"], "L", false);
            xform_suffix(&mut forms, "ang", "H", true);
            xform_suffix(&mut forms, "ian", "M", false);
            xform_suffix(&mut forms, "an", "J", true);
            xform_suffix(&mut forms, "ou", "Z", true);
            xform_suffix_any(&mut forms, &["ia", "ua"], "X", false);
            xform_suffix(&mut forms, "iao", "N", false);
            xform_suffix(&mut forms, "ao", "C", true);
            xform_suffix(&mut forms, "ui", "V", false);
            xform_suffix(&mut forms, "in", "B", false);
        }
        ShuangpinScheme::Mspy | ShuangpinScheme::Sogou => {
            derive_jqxy_u_to_v(&mut forms);
            derive_aoe_prefix_o(&mut forms);
            xform_ae_double(&mut forms);
            xform_suffix(&mut forms, "iu", "Q", false);
            xform_suffix_any(&mut forms, &["ia", "ua"], "W", false);
            xform_suffix_any(&mut forms, &["er", "uan", "van"], "R", false);
            xform_suffix_any(&mut forms, &["ue", "ve"], "T", false);
            xform_suffix_any(&mut forms, &["uai", "v"], "Y", false);
            xform_prefix(&mut forms, "sh", "U");
            xform_prefix(&mut forms, "ch", "I");
            xform_prefix(&mut forms, "zh", "V");
            xform_suffix(&mut forms, "uo", "O", false);
            xform_suffix_any(&mut forms, &["un", "vn"], "P", false);
            xform_suffix_any(&mut forms, &["iong", "ong"], "S", true);
            xform_suffix_any(&mut forms, &["iang", "uang"], "D", false);
            xform_suffix(&mut forms, "en", "F", true);
            xform_suffix(&mut forms, "eng", "G", true);
            xform_suffix(&mut forms, "ang", "H", true);
            xform_suffix(&mut forms, "ian", "M", false);
            xform_suffix(&mut forms, "an", "J", true);
            xform_suffix(&mut forms, "iao", "C", false);
            xform_suffix(&mut forms, "ao", "K", true);
            xform_suffix(&mut forms, "ai", "L", true);
            xform_suffix(&mut forms, "ei", "Z", true);
            xform_suffix(&mut forms, "ie", "X", false);
            xform_suffix(&mut forms, "ui", "V", false);
            if scheme == ShuangpinScheme::Mspy {
                derive_suffix(&mut forms, "T", "V");
            }
            xform_suffix(&mut forms, "ou", "B", true);
            xform_suffix(&mut forms, "in", "N", false);
            xform_suffix(&mut forms, "ing", ";", false);
        }
        ShuangpinScheme::Abc => {
            xform_prefix(&mut forms, "zh", "A");
            xform_prefix(&mut forms, "ch", "E");
            xform_prefix(&mut forms, "sh", "V");
            for s in forms.iter_mut() {
                if let Some(&b0) = s.as_bytes().first() {
                    if matches!(b0, b'a' | b'o' | b'e') {
                        s.insert(0, 'O');
                    }
                }
            }
            xform_suffix(&mut forms, "ei", "Q", false);
            xform_suffix(&mut forms, "ian", "W", false);
            xform_suffix_any(&mut forms, &["er", "iu"], "R", false);
            xform_suffix_any(&mut forms, &["iang", "uang"], "T", false);
            xform_suffix(&mut forms, "ing", "Y", false);
            xform_suffix(&mut forms, "uo", "O", false);
            xform_suffix(&mut forms, "uan", "P", false);
            xform_suffix_any(&mut forms, &["iong", "ong"], "S", true);
            xform_suffix_any(&mut forms, &["ia", "ua"], "D", false);
            xform_suffix(&mut forms, "en", "F", false);
            xform_suffix(&mut forms, "eng", "G", false);
            xform_suffix(&mut forms, "ang", "H", false);
            xform_suffix(&mut forms, "an", "J", false);
            xform_suffix(&mut forms, "iao", "Z", false);
            xform_suffix(&mut forms, "ao", "K", false);
            xform_suffix_any(&mut forms, &["in", "uai"], "C", false);
            xform_suffix(&mut forms, "ai", "L", false);
            xform_suffix(&mut forms, "ie", "X", false);
            xform_suffix(&mut forms, "ou", "B", false);
            xform_suffix(&mut forms, "un", "N", false);
            xform_suffix_any(&mut forms, &["ue", "ve", "ui"], "M", false);
        }
        ShuangpinScheme::Jiajia => {
            derive_jqxy_u_to_v(&mut forms);
            derive_aoe_prefix_o(&mut forms);
            xform_ae_double(&mut forms);
            xform_suffix(&mut forms, "iu", "N", false);
            xform_suffix_any(&mut forms, &["ia", "ua"], "B", false);
            xform_suffix_any(&mut forms, &["er", "ing"], "Q", false);
            xform_suffix_any(&mut forms, &["uan", "van"], "C", false);
            xform_suffix_any(&mut forms, &["ue", "ve", "uai"], "X", false);
            xform_prefix(&mut forms, "sh", "I");
            xform_prefix(&mut forms, "ch", "U");
            xform_prefix(&mut forms, "zh", "V");
            xform_suffix(&mut forms, "uo", "O", false);
            xform_suffix_any(&mut forms, &["un", "vn"], "Z", false);
            xform_suffix_any(&mut forms, &["iong", "ong"], "Y", false);
            xform_suffix_any(&mut forms, &["iang", "uang"], "H", false);
            xform_suffix(&mut forms, "en", "R", true);
            xform_suffix(&mut forms, "eng", "T", true);
            xform_suffix(&mut forms, "ang", "G", true);
            xform_suffix(&mut forms, "ian", "J", false);
            xform_suffix(&mut forms, "an", "F", true);
            xform_suffix(&mut forms, "iao", "K", false);
            xform_suffix(&mut forms, "ao", "D", true);
            xform_suffix(&mut forms, "ai", "S", true);
            xform_suffix(&mut forms, "ei", "W", true);
            xform_suffix(&mut forms, "ie", "M", false);
            xform_suffix(&mut forms, "ui", "V", false);
            xform_suffix(&mut forms, "ou", "P", true);
            xform_suffix(&mut forms, "in", "L", false);
        }
        ShuangpinScheme::Ziguang => {
            derive_jqxy_u_to_v(&mut forms);
            for s in forms.iter_mut() {
                if let Some(&b0) = s.as_bytes().first() {
                    if matches!(b0, b'a' | b'o' | b'e') {
                        s.insert(0, 'O');
                    }
                }
            }
            xform_suffix(&mut forms, "en", "W", false);
            xform_suffix(&mut forms, "eng", "T", false);
            xform_suffix_any(&mut forms, &["in", "uai"], "Y", false);
            xform_prefix(&mut forms, "zh", "U");
            xform_prefix(&mut forms, "sh", "I");
            xform_suffix(&mut forms, "uo", "O", false);
            xform_suffix(&mut forms, "ai", "P", false);
            xform_prefix(&mut forms, "ch", "A");
            xform_suffix_any(&mut forms, &["iang", "uang"], "G", false);
            xform_suffix(&mut forms, "ang", "S", false);
            xform_suffix(&mut forms, "ie", "D", false);
            xform_suffix(&mut forms, "ian", "F", false);
            xform_suffix_any(&mut forms, &["iong", "ong"], "H", true);
            xform_suffix_any(&mut forms, &["er", "iu"], "J", false);
            xform_suffix(&mut forms, "ei", "K", false);
            xform_suffix(&mut forms, "uan", "L", false);
            xform_suffix(&mut forms, "ing", ";", false);
            xform_suffix(&mut forms, "ou", "Z", false);
            xform_suffix_any(&mut forms, &["ia", "ua"], "X", false);
            xform_suffix(&mut forms, "iao", "B", false);
            xform_suffix_any(&mut forms, &["ue", "ui", "ve"], "N", false);
            xform_suffix(&mut forms, "un", "M", false);
            xform_suffix(&mut forms, "ao", "Q", false);
            xform_suffix(&mut forms, "an", "R", false);
        }
    }

    let mut out = Vec::with_capacity(forms.len());
    for s in forms {
        let lower = s.to_ascii_lowercase();
        let b = lower.as_bytes();
        if b.len() == 2 && b[0].is_ascii_lowercase() && (b[1].is_ascii_lowercase() || b[1] == b';') {
            let pair = [b[0], b[1]];
            if !out.contains(&pair) {
                out.push(pair);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syllable::lookup_syllable;

    #[test]
    fn all_416_syllables_have_valid_two_key_codes_in_all_seven_schemes() {
        for scheme in ShuangpinScheme::ALL {
            let table = scheme.table();
            for &syl in SYLLABLES {
                let codes = encode_syllable(scheme, syl);
                assert!(
                    !codes.is_empty(),
                    "scheme {scheme:?} produced no 2-key code for syllable {syl:?}"
                );
                let id = lookup_syllable(syl).unwrap();
                for pair in codes {
                    assert!(
                        table.lookup_pair(pair).contains(&id),
                        "reverse table missing {syl} for {pair:?} in {scheme:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn flypy_and_mspy_and_natural_spot_checks() {
        // 小鹤双拼：你好 = nihc，中国 = vsgo，双 = ul，微软 = wwrj，零声母 ang = ah
        assert!(encode_syllable(ShuangpinScheme::Flypy, "hao").contains(b"hc"));
        assert!(encode_syllable(ShuangpinScheme::Flypy, "zhong").contains(b"vs"));
        assert!(encode_syllable(ShuangpinScheme::Flypy, "guo").contains(b"go"));
        assert!(encode_syllable(ShuangpinScheme::Flypy, "shuang").contains(b"ul"));
        assert!(encode_syllable(ShuangpinScheme::Flypy, "ang").contains(b"ah"));
        assert!(encode_syllable(ShuangpinScheme::Flypy, "ai").contains(b"ai"));
        assert!(encode_syllable(ShuangpinScheme::Flypy, "ai").contains(b"ad"));

        // 微软双拼：明 = m;，略 = lt & lv，女 = ny，尔 = er & or
        assert!(encode_syllable(ShuangpinScheme::Mspy, "ming").contains(b"m;"));
        assert!(encode_syllable(ShuangpinScheme::Mspy, "lve").contains(b"lt"));
        assert!(encode_syllable(ShuangpinScheme::Mspy, "lve").contains(b"lv"));
        assert!(encode_syllable(ShuangpinScheme::Mspy, "nv").contains(b"ny"));
        assert!(encode_syllable(ShuangpinScheme::Mspy, "er").contains(b"or"));

        // 搜狗双拼：明 = m;，略 = lt（不含 lv）
        assert!(encode_syllable(ShuangpinScheme::Sogou, "ming").contains(b"m;"));
        assert!(encode_syllable(ShuangpinScheme::Sogou, "lve").contains(b"lt"));
        assert!(!encode_syllable(ShuangpinScheme::Sogou, "lve").contains(b"lv"));

        // 自然码：你好 = nihk，中国 = vsgo，小 = xc
        assert!(encode_syllable(ShuangpinScheme::Natural, "hao").contains(b"hk"));
        assert!(encode_syllable(ShuangpinScheme::Natural, "xiao").contains(b"xc"));

        // 智能ABC：中国 = asgo，输入 = vvru
        assert!(encode_syllable(ShuangpinScheme::Abc, "zhong").contains(b"as"));
        assert!(encode_syllable(ShuangpinScheme::Abc, "shu").contains(b"vu"));

        // 紫光双拼：明 = m;，中国 = uhgo
        assert!(encode_syllable(ShuangpinScheme::Ziguang, "ming").contains(b"m;"));
        assert!(encode_syllable(ShuangpinScheme::Ziguang, "zhong").contains(b"uh"));
    }
}
