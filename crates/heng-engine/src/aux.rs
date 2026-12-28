//! 阶段 3c：纯 Rust 辅助翻译器、自定义短语、置顶候选、V 模式符号与中英标点。
//!
//! 完整替代 `rime-ice` 的高频 Lua 插件：
//! - `date_translator.lua`（`rq` / `sj` / `xq` / `dt` / `ts` / `rqzh` / `rqen`）
//! - `uuid.lua`（`uuid`）
//! - `number_translator.lua`（`R1234.56` → 金额大写与中文数字）
//! - `calc_translator.lua`（`cC1+2*3` / `cCsqrt(144)` / `cC(10+20)/3` 科学计算器）
//! - `unicode.lua`（`U4e2d` → `中`、`U1f600` → `😀`）
//! - `custom_phrase.txt` & `pin_cand_filter.lua` & `long_word_filter.lua`
//! - `symbols_v.yaml`（`vfh`/`vdn`/`vsx`/`vjt`/`va` 等 V 模式符号）
//! - 中英文标点映射（含配对智能引号 `“”`/`‘’`）与全角转换。

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::english::EnglishDict;
use crate::fxhash::FxHashMap;
use crate::opencc::OpenCc;

/// 辅助翻译器产出的轻量候选（带可选注释）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuxCandidate {
    pub text: String,
    pub comment: Option<String>,
}

impl AuxCandidate {
    pub fn new(text: impl Into<String>, comment: Option<&str>) -> Self {
        Self {
            text: text.into(),
            comment: comment.map(str::to_string),
        }
    }
}

/// 聚合所有静态辅助资产（由引擎共享只读 `Arc<AuxAssets>`）。
pub struct AuxAssets {
    pub english: EnglishDict,
    pub opencc: OpenCc,
    pub custom_phrases: FxHashMap<String, Vec<(String, u32)>>,
    pub pinned_cands: FxHashMap<String, Vec<String>>,
    pub symbols_v: FxHashMap<String, Vec<String>>,
}

impl AuxAssets {
    pub fn empty() -> Self {
        let mut pinned_cands = FxHashMap::default();
        pinned_cands.insert("d".to_string(), vec!["的".to_string()]);
        Self {
            english: EnglishDict::empty(),
            opencc: OpenCc::builtin(),
            custom_phrases: FxHashMap::default(),
            pinned_cands,
            symbols_v: FxHashMap::default(),
        }
    }

    /// 从 `shared_dir`（雾凇目录）和可选 `user_dir` 一次性加载全部辅助资产。
    pub fn load(shared_dir: Option<&Path>, user_dir: Option<&Path>) -> Self {
        let mut assets = Self::empty();
        if let Some(shared) = shared_dir {
            assets.english = EnglishDict::load_from_rime_shared(shared);
            assets.opencc = OpenCc::load_from_rime_shared(shared);
            assets.load_custom_phrase_file(&shared.join("custom_phrase.txt"));
            assets.load_symbols_v(&shared.join("symbols_v.yaml"));
        }
        if let Some(user) = user_dir {
            assets.load_custom_phrase_file(&user.join("custom_phrase.txt"));
        }
        // 按权重降序整理每条编码下的自定义短语
        for list in assets.custom_phrases.values_mut() {
            list.sort_by_key(|item| std::cmp::Reverse(item.1));
        }
        assets
    }

    fn load_custom_phrase_file(&mut self, path: &Path) {
        let Ok(file) = File::open(path) else { return };
        let reader = BufReader::new(file);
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
            let weight = it
                .next()
                .and_then(|s| s.trim().parse::<u32>().ok())
                .unwrap_or(100);
            let list = self
                .custom_phrases
                .entry(code.to_string())
                .or_default();
            if !list.iter().any(|(t, _)| t == text) {
                list.push((text.to_string(), weight));
            }
        }
    }

    /// 轻量解析 `symbols_v.yaml`（零 `serde_yaml` 依赖，支持 `'vjt': [ ↑, ↓, ... ]` 单行数组格式）。
    fn load_symbols_v(&mut self, path: &Path) {
        let Ok(file) = File::open(path) else { return };
        let reader = BufReader::with_capacity(64 * 1024, file);
        let mut in_symbols = false;
        for line in reader.lines().map_while(Result::ok) {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if trimmed == "symbols:" {
                in_symbols = true;
                continue;
            }
            if !in_symbols {
                continue;
            }
            let Some((raw_k, raw_v)) = trimmed.split_once(':') else {
                continue;
            };
            let key = raw_k.trim().trim_matches(|c| c == '\'' || c == '"');
            let val = raw_v.trim();
            if key.is_empty() || val.is_empty() {
                continue;
            }
            if val.starts_with('[') && val.ends_with(']') {
                let inner = &val[1..val.len() - 1];
                let items = parse_yaml_inline_list(inner);
                if !items.is_empty() {
                    self.symbols_v.insert(key.to_string(), items);
                }
            } else {
                let single = val.trim_matches(|c| c == '\'' || c == '"');
                if !single.is_empty() {
                    self.symbols_v
                        .insert(key.to_string(), vec![single.to_string()]);
                }
            }
        }
    }

    /// 查询所有原生特殊翻译器（日期/时间/星期/UUID/金额大写/计算器/Unicode/V模式/自定义短语）。
    /// 返回 `(是否独占结果, 候选列表)`；独占模式（如 `cC...`/`R...`/`U...`/`v...`）将跳过拼音解码。
    pub fn translate_special(&self, raw_input: &str) -> (bool, Vec<AuxCandidate>) {
        if raw_input.is_empty() {
            return (false, Vec::new());
        }

        // 1. 计算器：`cC<expr>`
        if let Some(expr) = raw_input.strip_prefix("cC") {
            let cands = translate_calc(expr);
            return (true, cands);
        }

        // 2. 金额/数字大写：`R<number>`
        if let Some(num) = raw_input.strip_prefix('R') {
            if !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
                return (true, translate_number(num));
            }
        }

        // 3. Unicode 码点：`U<hex>`
        if let Some(hex) = raw_input.strip_prefix('U') {
            if !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return (true, translate_unicode(hex));
            }
        }

        // 4. V 模式符号：`v...`（如 `vjt`、`vsx`、`va`、`vhelp`）
        if raw_input.starts_with('v') && raw_input.len() >= 2 {
            if let Some(items) = self.symbols_v.get(raw_input) {
                let cands = items
                    .iter()
                    .map(|s| AuxCandidate::new(s.clone(), None))
                    .collect();
                return (true, cands);
            }
        }

        // 5. 非独占特殊触发器（与拼音候选共存并排在前列）：日期/时间/星期/UUID/自定义短语
        let mut out = Vec::new();
        if let Some(phrases) = self.custom_phrases.get(raw_input) {
            for (text, _) in phrases {
                out.push(AuxCandidate::new(text.clone(), None));
            }
        }

        match raw_input {
            "rq" | "sj" | "xq" | "dt" | "ts" | "rqzh" | "rqen" => {
                out.extend(translate_datetime(raw_input));
            }
            "uuid" => {
                out.push(AuxCandidate::new(generate_uuid_v4(), Some("UUID")));
            }
            _ => {}
        }

        (false, out)
    }
}

fn parse_yaml_inline_list(inner: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quote: Option<char> = None;
    let mut chars = inner.chars().peekable();

    while let Some(c) = chars.next() {
        match in_quote {
            Some(q) => {
                if c == '\\' {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    }
                } else if c == q {
                    in_quote = None;
                } else {
                    cur.push(c);
                }
            }
            None => match c {
                '"' | '\'' if cur.trim().is_empty() => {
                    cur.clear();
                    in_quote = Some(c);
                }
                ',' => {
                    let s = cur.trim();
                    if !s.is_empty() {
                        out.push(s.to_string());
                    }
                    cur.clear();
                }
                _ => cur.push(c),
            },
        }
    }
    let s = cur.trim();
    if !s.is_empty() {
        out.push(s.to_string());
    }
    out
}

// ============================================================================
// 1. 日期 / 时间 / 星期 / 时间戳（零外部依赖，Unix 用 localtime_r 精准本地时区）
// ============================================================================

#[derive(Debug, Clone, Copy)]
struct LocalDateTime {
    year: i32,
    month: u32,  // 1..=12
    day: u32,    // 1..=31
    hour: u32,   // 0..=23
    minute: u32, // 0..=59
    second: u32, // 0..=59
    wday: u32,   // 0=周日 .. 6=周六
    tz_offset_secs: i64,
    unix_secs: i64,
}

fn now_local_datetime() -> LocalDateTime {
    let unix_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    #[cfg(unix)]
    {
        let t = unix_secs as libc::time_t;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        unsafe {
            libc::localtime_r(&t, &mut tm);
        }
        LocalDateTime {
            year: tm.tm_year + 1900,
            month: (tm.tm_mon + 1) as u32,
            day: tm.tm_mday as u32,
            hour: tm.tm_hour as u32,
            minute: tm.tm_min as u32,
            second: tm.tm_sec as u32,
            wday: tm.tm_wday as u32,
            tz_offset_secs: tm.tm_gmtoff as i64,
            unix_secs,
        }
    }

    #[cfg(not(unix))]
    {
        // 非 Unix 平台按 UTC+8（北京时间）用 Howard Hinnant 历法公式推算
        let tz_offset_secs = 8 * 3600;
        let local = unix_secs + tz_offset_secs;
        let days = local.div_euclid(86_400);
        let sod = local.rem_euclid(86_400) as u32;
        let (year, month, day) = civil_from_days(days);
        let wday = ((days + 4).rem_euclid(7)) as u32;
        LocalDateTime {
            year,
            month,
            day,
            hour: sod / 3600,
            minute: (sod % 3600) / 60,
            second: sod % 60,
            wday,
            tz_offset_secs,
            unix_secs,
        }
    }
}

#[allow(dead_code)]
fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y as i32, m as u32, d as u32)
}

pub fn translate_datetime(trigger: &str) -> Vec<AuxCandidate> {
    let dt = now_local_datetime();
    let w_zh = ["日", "一", "二", "三", "四", "五", "六"][(dt.wday as usize).min(6)];
    let m_en = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ][(dt.month.saturating_sub(1) as usize).min(11)];

    match trigger {
        "rq" => vec![
            AuxCandidate::new(
                format!("{:04}-{:02}-{:02}", dt.year, dt.month, dt.day),
                Some("日期"),
            ),
            AuxCandidate::new(
                format!("{}年{}月{}日", dt.year, dt.month, dt.day),
                None,
            ),
            AuxCandidate::new(
                format!("{:04}/{:02}/{:02}", dt.year, dt.month, dt.day),
                None,
            ),
            AuxCandidate::new(
                format!("{:04}.{:02}.{:02}", dt.year, dt.month, dt.day),
                None,
            ),
        ],
        "sj" => vec![
            AuxCandidate::new(format!("{:02}:{:02}", dt.hour, dt.minute), Some("时间")),
            AuxCandidate::new(
                format!("{:02}:{:02}:{:02}", dt.hour, dt.minute, dt.second),
                None,
            ),
        ],
        "xq" => vec![
            AuxCandidate::new(format!("星期{w_zh}"), Some("星期")),
            AuxCandidate::new(format!("周{w_zh}"), None),
            AuxCandidate::new(format!("礼拜{w_zh}"), None),
        ],
        "dt" => {
            let sign = if dt.tz_offset_secs >= 0 { '+' } else { '-' };
            let abs = dt.tz_offset_secs.unsigned_abs();
            let tzh = abs / 3600;
            let tzm = (abs % 3600) / 60;
            vec![
                AuxCandidate::new(
                    format!(
                        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{sign}{:02}:{:02}",
                        dt.year, dt.month, dt.day, dt.hour, dt.minute, dt.second, tzh, tzm
                    ),
                    Some("ISO"),
                ),
                AuxCandidate::new(
                    format!(
                        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                        dt.year, dt.month, dt.day, dt.hour, dt.minute, dt.second
                    ),
                    None,
                ),
            ]
        }
        "ts" => vec![AuxCandidate::new(dt.unix_secs.to_string(), Some("时间戳"))],
        "rqzh" => {
            let y1 = year_to_zh(dt.year, '〇');
            let y2 = year_to_zh(dt.year, '零');
            let m = small_num_to_zh(dt.month);
            let d = small_num_to_zh(dt.day);
            vec![
                AuxCandidate::new(format!("{y1}年{m}月{d}日"), Some("中文日期")),
                AuxCandidate::new(format!("{y2}年{m}月{d}日"), None),
            ]
        }
        "rqen" => vec![
            AuxCandidate::new(format!("{} {m_en} {}", dt.day, dt.year), Some("英式")),
            AuxCandidate::new(format!("{m_en} {}, {}", dt.day, dt.year), Some("美式")),
        ],
        _ => Vec::new(),
    }
}

fn year_to_zh(year: i32, zero: char) -> String {
    let digits = [zero, '一', '二', '三', '四', '五', '六', '七', '八', '九'];
    year.to_string()
        .bytes()
        .filter(|&b| b.is_ascii_digit())
        .map(|b| digits[(b - b'0') as usize])
        .collect()
}

fn small_num_to_zh(n: u32) -> String {
    const D: [&str; 10] = ["零", "一", "二", "三", "四", "五", "六", "七", "八", "九"];
    match n {
        0..=9 => D[n as usize].to_string(),
        10 => "十".to_string(),
        11..=19 => format!("十{}", D[(n - 10) as usize]),
        20 | 30 => format!("{}十", D[(n / 10) as usize]),
        _ => format!("{}十{}", D[(n / 10) as usize], D[(n % 10) as usize]),
    }
}

// ============================================================================
// 2. UUID v4（零外部依赖）
// ============================================================================

static UUID_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn generate_uuid_v4() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = UUID_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id() as u64;

    let mut s0 = splitmix64((nanos as u64) ^ seq.wrapping_mul(0x9e3779b97f4a7c15));
    let mut s1 = splitmix64(((nanos >> 64) as u64) ^ pid.rotate_left(17) ^ seq);
    // 尝试从 /dev/urandom 混入真随机字节（Unix 零依赖）
    #[cfg(unix)]
    if let Ok(mut f) = File::open("/dev/urandom") {
        use std::io::Read;
        let mut buf = [0u8; 16];
        if f.read_exact(&mut buf).is_ok() {
            s0 ^= u64::from_le_bytes(buf[0..8].try_into().unwrap());
            s1 ^= u64::from_le_bytes(buf[8..16].try_into().unwrap());
        }
    }

    let mut b = [0u8; 16];
    b[0..8].copy_from_slice(&s0.to_le_bytes());
    b[8..16].copy_from_slice(&s1.to_le_bytes());
    b[6] = (b[6] & 0x0f) | 0x40; // version 4
    b[8] = (b[8] & 0x3f) | 0x80; // RFC 4122 variant

    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e3779b97f4a7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    x ^ (x >> 31)
}

// ============================================================================
// 3. Unicode 码点翻译器（`U4e2d` → `中`）
// ============================================================================

pub fn translate_unicode(hex: &str) -> Vec<AuxCandidate> {
    let Ok(code) = u32::from_str_radix(hex, 16) else {
        return Vec::new();
    };
    let Some(ch) = char::from_u32(code) else {
        return Vec::new();
    };
    if ch.is_control() {
        return Vec::new();
    }
    vec![AuxCandidate::new(
        ch.to_string(),
        Some(&format!("U+{:04X}", code)),
    )]
}

// ============================================================================
// 4. 数字与人民币金额大写翻译器（`R1234.56`）
// ============================================================================

pub fn translate_number(num_str: &str) -> Vec<AuxCandidate> {
    let mut parts = num_str.split('.');
    let int_part = parts.next().unwrap_or("");
    let frac_part = parts.next().unwrap_or("");
    if parts.next().is_some() || (int_part.is_empty() && frac_part.is_empty()) {
        return Vec::new();
    }
    if int_part.len() > 16 {
        return Vec::new();
    }

    let rmb = format_rmb(int_part, frac_part);
    let zh_lower = format_zh_number(int_part, frac_part, false);
    let zh_upper = format_zh_number(int_part, frac_part, true);

    let mut out = Vec::new();
    if !rmb.is_empty() {
        out.push(AuxCandidate::new(rmb, Some("金额大写")));
    }
    if !zh_lower.is_empty() {
        out.push(AuxCandidate::new(zh_lower, Some("小写")));
    }
    if !zh_upper.is_empty() {
        out.push(AuxCandidate::new(zh_upper, Some("大写")));
    }
    out
}

fn format_int_zh(int_str: &str, upper: bool) -> String {
    let digits = if upper {
        ['零', '壹', '贰', '叁', '肆', '伍', '陆', '柒', '捌', '玖']
    } else {
        ['零', '一', '二', '三', '四', '五', '六', '七', '八', '九']
    };
    let units = if upper {
        ["", "拾", "佰", "仟"]
    } else {
        ["", "十", "百", "千"]
    };
    let big_units = ["", "万", "亿", "兆"];

    let trimmed = int_str.trim_start_matches('0');
    if trimmed.is_empty() {
        return "零".to_string();
    }

    let bytes = trimmed.as_bytes();
    let len = bytes.len();
    let group_count = len.div_ceil(4);
    let mut out = String::new();
    let mut need_zero = false;

    for g in 0..group_count {
        let rev_g = group_count - 1 - g;
        let start = if g == 0 {
            0
        } else {
            len - (rev_g + 1) * 4
        };
        let end = len - rev_g * 4;
        let slice = &bytes[start..end];

        let mut group_str = String::new();
        let mut zero_in_group = false;
        for (idx, &b) in slice.iter().enumerate() {
            let d = (b - b'0') as usize;
            let pos = slice.len() - 1 - idx;
            if d == 0 {
                zero_in_group = true;
            } else {
                if (zero_in_group && !group_str.is_empty()) || (need_zero && group_str.is_empty()) {
                    group_str.push('零');
                }
                zero_in_group = false;
                need_zero = false;
                // 小写「一十二」在最高位惯例简化为「十二」
                if !upper && g == 0 && slice.len() == 2 && idx == 0 && d == 1 {
                    group_str.push_str(units[pos]);
                } else {
                    group_str.push(digits[d]);
                    group_str.push_str(units[pos]);
                }
            }
        }
        if !group_str.is_empty() {
            out.push_str(&group_str);
            out.push_str(big_units[rev_g.min(3)]);
            if slice.last() == Some(&b'0') {
                need_zero = true;
            }
        } else {
            need_zero = true;
        }
    }
    out
}

fn format_zh_number(int_str: &str, frac_str: &str, upper: bool) -> String {
    let digits = if upper {
        ['零', '壹', '贰', '叁', '肆', '伍', '陆', '柒', '捌', '玖']
    } else {
        ['零', '一', '二', '三', '四', '五', '六', '七', '八', '九']
    };
    let mut out = format_int_zh(int_str, upper);
    if !frac_str.is_empty() {
        out.push('点');
        for b in frac_str.bytes() {
            out.push(digits[(b - b'0') as usize]);
        }
    }
    out
}

fn format_rmb(int_str: &str, frac_str: &str) -> String {
    let digits = ['零', '壹', '贰', '叁', '肆', '伍', '陆', '柒', '捌', '玖'];
    let int_zh = format_int_zh(int_str, true);
    let int_is_zero = int_str.trim_start_matches('0').is_empty();

    let jiao = frac_str.as_bytes().first().map(|&b| (b - b'0') as usize).unwrap_or(0);
    let fen = frac_str.as_bytes().get(1).map(|&b| (b - b'0') as usize).unwrap_or(0);

    let mut out = String::new();
    if !int_is_zero || (jiao == 0 && fen == 0) {
        out.push_str(&int_zh);
        out.push('元');
    }
    if jiao == 0 && fen == 0 {
        out.push('整');
    } else {
        if jiao > 0 {
            out.push(digits[jiao]);
            out.push('角');
        } else if !int_is_zero && fen > 0 {
            out.push('零');
        }
        if fen > 0 {
            out.push(digits[fen]);
            out.push('分');
        }
    }
    out
}

// ============================================================================
// 5. 递归下降计算器翻译器（`cC1+2*3`, `cCsqrt(144)`, `cC2^10`）
// ============================================================================

pub fn translate_calc(expr: &str) -> Vec<AuxCandidate> {
    let trimmed = expr.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let Some(val) = eval_expr(trimmed) else {
        return Vec::new();
    };
    if !val.is_finite() {
        return Vec::new();
    }
    let formatted = format_float_clean(val);
    vec![
        AuxCandidate::new(formatted.clone(), Some("计算结果")),
        AuxCandidate::new(format!("{trimmed}={formatted}"), Some("算式")),
    ]
}

fn format_float_clean(v: f64) -> String {
    if (v - v.round()).abs() < 1e-10 && v.abs() < 1e15 {
        format!("{}", v.round() as i64)
    } else {
        let s = format!("{v:.8}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

struct CalcParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

fn eval_expr(input: &str) -> Option<f64> {
    let mut p = CalcParser {
        bytes: input.as_bytes(),
        pos: 0,
    };
    let val = p.parse_add_sub()?;
    p.skip_ws();
    (p.pos == p.bytes.len()).then_some(val)
}

impl<'a> CalcParser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn parse_add_sub(&mut self) -> Option<f64> {
        let mut lhs = self.parse_mul_div()?;
        while let Some(op) = self.peek() {
            match op {
                b'+' => {
                    self.pos += 1;
                    lhs += self.parse_mul_div()?;
                }
                b'-' => {
                    self.pos += 1;
                    lhs -= self.parse_mul_div()?;
                }
                _ => break,
            }
        }
        Some(lhs)
    }

    fn parse_mul_div(&mut self) -> Option<f64> {
        let mut lhs = self.parse_pow()?;
        while let Some(op) = self.peek() {
            match op {
                b'*' => {
                    self.pos += 1;
                    lhs *= self.parse_pow()?;
                }
                b'/' => {
                    self.pos += 1;
                    let rhs = self.parse_pow()?;
                    if rhs == 0.0 {
                        return None;
                    }
                    lhs /= rhs;
                }
                b'%' => {
                    self.pos += 1;
                    let rhs = self.parse_pow()?;
                    if rhs == 0.0 {
                        return None;
                    }
                    lhs %= rhs;
                }
                _ => break,
            }
        }
        Some(lhs)
    }

    fn parse_pow(&mut self) -> Option<f64> {
        let base = self.parse_unary()?;
        if self.peek() == Some(b'^') {
            self.pos += 1;
            let exp = self.parse_pow()?;
            Some(base.powf(exp))
        } else {
            Some(base)
        }
    }

    fn parse_unary(&mut self) -> Option<f64> {
        match self.peek()? {
            b'+' => {
                self.pos += 1;
                self.parse_unary()
            }
            b'-' => {
                self.pos += 1;
                Some(-self.parse_unary()?)
            }
            _ => self.parse_primary(),
        }
    }

    fn parse_primary(&mut self) -> Option<f64> {
        let ch = self.peek()?;
        if ch == b'(' {
            self.pos += 1;
            let v = self.parse_add_sub()?;
            if self.peek() != Some(b')') {
                return None;
            }
            self.pos += 1;
            return Some(v);
        }
        if ch.is_ascii_digit() || ch == b'.' {
            let start = self.pos;
            while self.pos < self.bytes.len()
                && (self.bytes[self.pos].is_ascii_digit() || self.bytes[self.pos] == b'.')
            {
                self.pos += 1;
            }
            let s = std::str::from_utf8(&self.bytes[start..self.pos]).ok()?;
            return s.parse::<f64>().ok();
        }
        if ch.is_ascii_alphabetic() {
            let start = self.pos;
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_alphanumeric() {
                self.pos += 1;
            }
            let ident = std::str::from_utf8(&self.bytes[start..self.pos])
                .ok()?
                .to_ascii_lowercase();
            match ident.as_str() {
                "pi" => return Some(std::f64::consts::PI),
                "e" => return Some(std::f64::consts::E),
                _ => {}
            }
            if self.peek() != Some(b'(') {
                return None;
            }
            self.pos += 1;
            let arg = self.parse_add_sub()?;
            if self.peek() != Some(b')') {
                return None;
            }
            self.pos += 1;
            return match ident.as_str() {
                "sqrt" => Some(arg.sqrt()),
                "abs" => Some(arg.abs()),
                "sin" => Some(arg.sin()),
                "cos" => Some(arg.cos()),
                "tan" => Some(arg.tan()),
                "ln" => Some(arg.ln()),
                "log" | "log10" => Some(arg.log10()),
                "log2" => Some(arg.log2()),
                "floor" => Some(arg.floor()),
                "ceil" => Some(arg.ceil()),
                "round" => Some(arg.round()),
                "exp" => Some(arg.exp()),
                _ => None,
            };
        }
        None
    }
}

// ============================================================================
// 6. 中英文标点映射与全角转换
// ============================================================================

/// 中文标点映射（支持成对智能引号 `“”`/`‘’`）。
#[derive(Debug, Default, Clone)]
pub struct Punctuator {
    in_double_quote: bool,
    in_single_quote: bool,
}

impl Punctuator {
    pub fn reset(&mut self) {
        self.in_double_quote = false;
        self.in_single_quote = false;
    }

    /// 将 ASCII 标点字符转为中文全角标点；非标点返回 `None`。
    pub fn map_zh(&mut self, ch: char) -> Option<&'static str> {
        let s = match ch {
            ',' => "，",
            '.' => "。",
            '?' => "？",
            '!' => "！",
            ':' => "：",
            ';' => "；",
            '(' => "（",
            ')' => "）",
            '<' => "《",
            '>' => "》",
            '[' => "【",
            ']' => "】",
            '\\' => "、",
            '^' => "……",
            '_' => "——",
            '~' => "～",
            '$' => "￥",
            '"' => {
                self.in_double_quote = !self.in_double_quote;
                if self.in_double_quote { "“" } else { "”" }
            }
            '\'' => {
                self.in_single_quote = !self.in_single_quote;
                if self.in_single_quote { "‘" } else { "’" }
            }
            _ => return None,
        };
        Some(s)
    }
}

/// ASCII 半角字符转全角（`full_shape` 开启时使用）。
pub fn to_full_shape(ch: char) -> char {
    match ch {
        ' ' => '\u{3000}',
        '!'..='~' => char::from_u32(ch as u32 + 0xFEE0).unwrap_or(ch),
        _ => ch,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calculator_number_unicode_uuid_and_datetime_work() {
        let c = translate_calc("(10+20)*3/2+2^3");
        assert_eq!(c[0].text, "53");
        assert_eq!(c[1].text, "(10+20)*3/2+2^3=53");

        assert_eq!(translate_calc("sqrt(144)")[0].text, "12");
        assert!(translate_calc("1/0").is_empty());

        let n = translate_number("1234.56");
        assert_eq!(n[0].text, "壹仟贰佰叁拾肆元伍角陆分");
        assert_eq!(n[1].text, "一千二百三十四点五六");
        assert_eq!(translate_number("10000")[0].text, "壹万元整");

        assert_eq!(translate_unicode("4e2d")[0].text, "中");
        assert_eq!(translate_unicode("1f600")[0].text, "😀");

        let u = generate_uuid_v4();
        assert_eq!(u.len(), 36);
        assert_eq!(u.as_bytes()[14], b'4');

        assert!(!translate_datetime("rq").is_empty());
        assert!(!translate_datetime("sj").is_empty());
        assert!(!translate_datetime("xq").is_empty());
        assert!(!translate_datetime("dt").is_empty());
        assert!(!translate_datetime("ts").is_empty());
        assert!(!translate_datetime("rqzh").is_empty());
        assert!(!translate_datetime("rqen").is_empty());
    }

    #[test]
    fn punctuator_and_full_shape_work() {
        let mut p = Punctuator::default();
        assert_eq!(p.map_zh(','), Some("，"));
        assert_eq!(p.map_zh('.'), Some("。"));
        assert_eq!(p.map_zh('"'), Some("“"));
        assert_eq!(p.map_zh('"'), Some("”"));
        assert_eq!(p.map_zh('\''), Some("‘"));
        assert_eq!(p.map_zh('\''), Some("’"));
        assert_eq!(to_full_shape('A'), 'Ａ');
        assert_eq!(to_full_shape('1'), '１');
    }
}
