//! 416 个标准汉语拼音音节表与 `SyllableGraph` 音节切分 DAG。
//!
//! 核心设计：
//! - 音节按字典序编号为 `SyllableId(u16)`（`0..416`）。
//! - 因为按字典序排列，任意合法拼音前缀（单声母 `"z"`、翘舌 `"zh"`、或半拼 `"zho"`）
//!   都对应一个**单一连续区间** `lo..hi`（左闭右开），词典 Trie 查简拼与半拼前缀
//!   无需额外索引，一次二分即可遍历。
//! - `SyllableGraph` 借鉴 librime `Syllabifier` 的有向无环图模型：节点为输入串字节位置，
//!   边记录 `(目标位置, 音节区间, 边类型)`，统一承载全拼、简拼、半拼前缀、模糊音与邻键纠错。

use std::ops::Range;

/// 紧凑音节编号（0..416，按拼写字典序排列）。
pub type SyllableId = u16;

/// 全量 416 个标准汉语拼音音节（严格按 ASCII 字典序排列，与雾凇 `cn_dicts` 100% 覆盖对齐）。
/// 注：ü 按雾凇惯例用 `v` 表示（`lv`/`lve`/`nv`/`nve`）；`ju/qu/xu/yu` 保持省略两点。
pub const SYLLABLES: &[&str] = &[
    "a", "ai", "an", "ang", "ao",
    "ba", "bai", "ban", "bang", "bao", "bei", "ben", "beng", "bi", "bian", "biang", "biao",
    "bie", "bin", "bing", "bo", "bu",
    "ca", "cai", "can", "cang", "cao", "ce", "cei", "cen", "ceng",
    "cha", "chai", "chan", "chang", "chao", "che", "chen", "cheng", "chi", "chong", "chou",
    "chu", "chua", "chuai", "chuan", "chuang", "chui", "chun", "chuo",
    "ci", "cong", "cou", "cu", "cuan", "cui", "cun", "cuo",
    "da", "dai", "dan", "dang", "dao", "de", "dei", "den", "deng", "di", "dia", "dian", "diao",
    "die", "ding", "diu", "dong", "dou", "du", "duan", "dui", "dun", "duo",
    "e", "ei", "en", "eng", "er",
    "fa", "fan", "fang", "fei", "fen", "feng", "fiao", "fo", "fou", "fu",
    "ga", "gai", "gan", "gang", "gao", "ge", "gei", "gen", "geng", "gong", "gou", "gu", "gua",
    "guai", "guan", "guang", "gui", "gun", "guo",
    "ha", "hai", "han", "hang", "hao", "he", "hei", "hen", "heng", "hong", "hou", "hu", "hua",
    "huai", "huan", "huang", "hui", "hun", "huo",
    "ji", "jia", "jian", "jiang", "jiao", "jie", "jin", "jing", "jiong", "jiu", "ju", "juan",
    "jue", "jun",
    "ka", "kai", "kan", "kang", "kao", "ke", "kei", "ken", "keng", "kong", "kou", "ku", "kua",
    "kuai", "kuan", "kuang", "kui", "kun", "kuo",
    "la", "lai", "lan", "lang", "lao", "le", "lei", "leng", "li", "lia", "lian", "liang",
    "liao", "lie", "lin", "ling", "liu", "lo", "long", "lou", "lu", "luan", "lun", "luo",
    "lv", "lve",
    "ma", "mai", "man", "mang", "mao", "me", "mei", "men", "meng", "mi", "mian", "miao", "mie",
    "min", "ming", "miu", "mo", "mou", "mu",
    "na", "nai", "nan", "nang", "nao", "ne", "nei", "nen", "neng", "ni", "nia", "nian",
    "niang", "niao", "nie", "nin", "ning", "niu", "nong", "nou", "nu", "nuan", "nun", "nuo",
    "nv", "nve",
    "o", "ou",
    "pa", "pai", "pan", "pang", "pao", "pei", "pen", "peng", "pi", "pian", "piao", "pie",
    "pin", "ping", "po", "pou", "pu",
    "qi", "qia", "qian", "qiang", "qiao", "qie", "qin", "qing", "qiong", "qiu", "qu", "quan",
    "que", "qun",
    "ran", "rang", "rao", "re", "ren", "reng", "ri", "rong", "rou", "ru", "rua", "ruan", "rui",
    "run", "ruo",
    "sa", "sai", "san", "sang", "sao", "se", "sen", "seng",
    "sha", "shai", "shan", "shang", "shao", "she", "shei", "shen", "sheng", "shi", "shou",
    "shu", "shua", "shuai", "shuan", "shuang", "shui", "shun", "shuo",
    "si", "song", "sou", "su", "suan", "sui", "sun", "suo",
    "ta", "tai", "tan", "tang", "tao", "te", "tei", "teng", "ti", "tian", "tiao", "tie",
    "ting", "tong", "tou", "tu", "tuan", "tui", "tun", "tuo",
    "wa", "wai", "wan", "wang", "wei", "wen", "weng", "wo", "wu",
    "xi", "xia", "xian", "xiang", "xiao", "xie", "xin", "xing", "xiong", "xiu", "xu", "xuan",
    "xue", "xun",
    "ya", "yan", "yang", "yao", "ye", "yi", "yin", "ying", "yo", "yong", "you", "yu", "yuan",
    "yue", "yun",
    "za", "zai", "zan", "zang", "zao", "ze", "zei", "zen", "zeng",
    "zha", "zhai", "zhan", "zhang", "zhao", "zhe", "zhei", "zhen", "zheng", "zhi", "zhong",
    "zhou", "zhu", "zhua", "zhuai", "zhuan", "zhuang", "zhui", "zhun", "zhuo",
    "zi", "zong", "zou", "zu", "zuan", "zui", "zun", "zuo",
];

/// 最长单个拼音音节字节数（`zhuang` / `chuang` / `shuang` = 6）。
pub const MAX_SYLLABLE_LEN: usize = 6;

/// 精确查找音节编号（支持 `lue`/`nue` 及 `jv`/`qv`/`xv`/`yv` 自动归一化）。
#[inline]
pub fn lookup_syllable(s: &str) -> Option<SyllableId> {
    let norm = match s {
        "lue" | "lüe" => "lve",
        "nue" | "nüe" => "nve",
        "lü" => "lv",
        "nü" => "nv",
        "jv" => "ju",
        "jvan" => "juan",
        "jve" => "jue",
        "jvn" => "jun",
        "qv" => "qu",
        "qvan" => "quan",
        "qve" => "que",
        "qvn" => "qun",
        "xv" => "xu",
        "xvan" => "xuan",
        "xve" => "xue",
        "xvn" => "xun",
        "yv" => "yu",
        "yvan" => "yuan",
        "yve" => "yue",
        "yvn" => "yun",
        other => other,
    };
    SYLLABLES.binary_search(&norm).ok().map(|i| i as SyllableId)
}

/// 返回音节拼写字符串。
#[inline]
pub fn syllable_str(id: SyllableId) -> &'static str {
    SYLLABLES.get(id as usize).copied().unwrap_or("")
}

/// 查找所有以 `prefix` 开头的音节的连续 ID 区间 `[lo, hi)`。
/// 无匹配时返回 `None`。
#[inline]
pub fn prefix_range(prefix: &str) -> Option<Range<SyllableId>> {
    if prefix.is_empty() {
        return None;
    }
    let lo = SYLLABLES.partition_point(|&s| s < prefix);
    if lo >= SYLLABLES.len() || !SYLLABLES[lo].starts_with(prefix) {
        return None;
    }
    let mut hi = lo + 1;
    while hi < SYLLABLES.len() && SYLLABLES[hi].starts_with(prefix) {
        hi += 1;
    }
    Some((lo as SyllableId)..(hi as SyllableId))
}

/// 模糊音配置（按需开关，零成本）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FuzzyConfig {
    /// 平翘舌：z↔zh, c↔ch, s↔sh
    pub zh_z: bool,
    pub ch_c: bool,
    pub sh_s: bool,
    /// 鼻边音：l↔n
    pub l_n: bool,
    /// f↔h
    pub f_h: bool,
    /// 前后鼻音：an↔ang, en↔eng, in↔ing, ian↔iang, uan↔uang
    pub an_ang: bool,
    pub en_eng: bool,
    pub in_ing: bool,
}

impl FuzzyConfig {
    /// 与衡输入法当前 `rime_ice.schema.yaml` 一致的默认模糊音配置
    /// （平翘舌 zh/ch/sh + 鼻边音 l/n + 前后鼻音 an/en/in，含 ian/uan）。
    pub fn heng_default() -> Self {
        Self {
            zh_z: true,
            ch_c: true,
            sh_s: true,
            l_n: true,
            f_h: false,
            an_ang: true,
            en_eng: true,
            in_ing: true,
        }
    }

    pub fn any_enabled(&self) -> bool {
        self.zh_z
            || self.ch_c
            || self.sh_s
            || self.l_n
            || self.f_h
            || self.an_ang
            || self.en_eng
            || self.in_ing
    }

    /// 生成一个标准音节的所有模糊音等价音节（不含自身）。
    pub fn fuzzy_variants(&self, id: SyllableId, out: &mut Vec<SyllableId>) {
        if !self.any_enabled() {
            return;
        }
        let s = syllable_str(id);
        let mut cands: Vec<String> = Vec::with_capacity(4);
        cands.push(s.to_string());

        // 声母模糊
        let initial_pairs: &[(bool, &str, &str)] = &[
            (self.zh_z, "zh", "z"),
            (self.ch_c, "ch", "c"),
            (self.sh_s, "sh", "s"),
            (self.l_n, "l", "n"),
            (self.f_h, "f", "h"),
        ];
        for &(on, a, b) in initial_pairs {
            if !on {
                continue;
            }
            let len = cands.len();
            for i in 0..len {
                let cur = &cands[i];
                if let Some(rest) = cur.strip_prefix(a) {
                    cands.push(format!("{b}{rest}"));
                } else if let Some(rest) = cur.strip_prefix(b) {
                    // 防止 z->zh 时把已有的 zh 变成 zhh
                    if !(a.starts_with(b) && cur.starts_with(a)) {
                        cands.push(format!("{a}{rest}"));
                    }
                }
            }
        }

        // 韵母前后鼻音模糊
        let final_pairs: &[(bool, &str, &str)] = &[
            (self.an_ang, "ang", "an"),
            (self.en_eng, "eng", "en"),
            (self.in_ing, "ing", "in"),
        ];
        for &(on, a, b) in final_pairs {
            if !on {
                continue;
            }
            let len = cands.len();
            for i in 0..len {
                let cur = &cands[i];
                if let Some(stem) = cur.strip_suffix(a) {
                    cands.push(format!("{stem}{b}"));
                } else if let Some(stem) = cur.strip_suffix(b) {
                    cands.push(format!("{stem}{a}"));
                }
            }
        }

        for cand in cands.iter().skip(1) {
            if let Some(fid) = lookup_syllable(cand) {
                if fid != id && !out.contains(&fid) {
                    out.push(fid);
                }
            }
        }
    }
}

/// 音节图边类型（决定打分罚分与显示样式）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeKind {
    /// 完整全拼音节（如 `ni`、`zhong`）
    Full,
    /// 模糊音匹配（如开启 zh↔z 后 `zong` → `zhong`）
    Fuzzy,
    /// 末尾未打完的半拼前缀（如 `nih` 中末尾的 `h` 或 `zhong` 敲到 `zho`）
    Prefix,
    /// 全拼末音节已完整，同时也是更长音节的前缀（如 bei ji → bei jing）。
    /// 只用于补充整词，不参与整句解码。
    Completion,
    /// 声母简拼（如 `zgr` 中的 `z`/`g`/`r`，`zh` 也作翘舌简拼）
    Abbrev,
    /// 原生邻键纠错（如相邻字符对调 `nhiao`/`na` 等）
    Typo,
}

impl EdgeKind {
    /// 解码时的对数概率罚分（越大越偏好精确全拼）。
    #[inline]
    pub fn penalty(self) -> f32 {
        match self {
            EdgeKind::Full => 0.0,
            EdgeKind::Fuzzy => -1.6,
            EdgeKind::Prefix => -2.2,
            // 完整音节另有合法读音，按简拼的代价补充，减少对低频精确词的挤占。
            EdgeKind::Abbrev | EdgeKind::Completion => -4.8,
            EdgeKind::Typo => -5.5,
        }
    }
}

/// `SyllableGraph` 中的一条有向边：覆盖输入串 `[from, to)`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GraphEdge {
    pub to: usize,
    /// 匹配的音节 ID 区间：`Full/Fuzzy/Typo` 为单元素 `id..id+1`；`Abbrev/Prefix/Completion` 为连续范围 `lo..hi`。
    pub syl_start: SyllableId,
    pub syl_end: SyllableId,
    pub kind: EdgeKind,
}

impl GraphEdge {
    #[inline]
    pub fn exact(to: usize, id: SyllableId, kind: EdgeKind) -> Self {
        Self {
            to,
            syl_start: id,
            syl_end: id + 1,
            kind,
        }
    }

    #[inline]
    pub fn range(to: usize, range: Range<SyllableId>, kind: EdgeKind) -> Self {
        Self {
            to,
            syl_start: range.start,
            syl_end: range.end,
            kind,
        }
    }

    #[inline]
    pub fn is_exact(&self) -> bool {
        self.syl_end == self.syl_start + 1
    }

    #[inline]
    pub fn exact_id(&self) -> Option<SyllableId> {
        self.is_exact().then_some(self.syl_start)
    }

    #[inline]
    pub fn range_ids(&self) -> Range<SyllableId> {
        self.syl_start..self.syl_end
    }
}

/// 音节切分有向无环图（SyllableGraph）。
///
/// 节点 `0..=input.len()` 表示规范化小写 ASCII 输入串中的字节位置。
/// 撇号 `'` 会作为显式分隔点：边不会跨越 `'`，但在 `'` 位置允许零代价跳过 1 字节。
#[derive(Debug, Clone)]
pub struct SyllableGraph {
    pub input: String,
    /// `edges[pos]` 为从字节位置 `pos` 出发的所有音节边。
    pub edges: Vec<Vec<GraphEdge>>,
    /// 最远可达字节位置（遇到无法解析的尾字符时可能小于 `input.len()`）。
    pub interpreted_len: usize,
}

#[derive(Debug, Clone, Copy)]
pub struct SyllabifyOptions {
    pub fuzzy: FuzzyConfig,
    /// 是否允许声母简拼（`zgr` → 中国人）及完整末音节的额外整词补全
    pub enable_abbrev: bool,
    /// 是否允许相邻字母对调纠错（如 `nihao` 误打 `niaho`、`zhong` 误打 `zohng`）
    pub enable_typo: bool,
}

impl Default for SyllabifyOptions {
    fn default() -> Self {
        Self {
            fuzzy: FuzzyConfig::default(),
            enable_abbrev: true,
            enable_typo: false,
        }
    }
}

impl SyllableGraph {
    /// 将原始输入串（可含 `'` 分隔符与大写字母）构造成音节 DAG。
    pub fn build(raw_input: &str, opts: SyllabifyOptions) -> Self {
        let raw_clean: String = raw_input
            .bytes()
            .filter(|b| b.is_ascii_alphabetic() || *b == b'\'')
            .map(|b| b.to_ascii_lowercase() as char)
            .collect();
        let input = raw_clean.trim_start_matches('\'').to_string();
        let n = input.len();
        let bytes = input.as_bytes();
        let mut edges = vec![Vec::<GraphEdge>::new(); n + 1];
        let mut reachable = vec![false; n + 1];
        reachable[0] = true;

        let mut fuzzy_buf = Vec::with_capacity(8);

        for pos in 0..n {
            if !reachable[pos] {
                continue;
            }
            // 显式分隔符 `'`：不允许跨过，只推进起点
            if bytes[pos] == b'\'' {
                reachable[pos + 1] = true;
                continue;
            }
            // 计算当前段到下一个 `'` 的最大连续字母长度
            let mut seg_end = pos;
            while seg_end < n && bytes[seg_end] != b'\'' {
                seg_end += 1;
            }
            let max_len = (seg_end - pos).min(MAX_SYLLABLE_LEN);

            // 1. 精确全拼音节（长度 1..=max_len）
            for len in 1..=max_len {
                let sub = &input[pos..pos + len];
                if let Some(id) = lookup_syllable(sub) {
                    let to = skip_apostrophes(bytes, pos + len);
                    edges[pos].push(GraphEdge::exact(to, id, EdgeKind::Full));
                    reachable[to] = true;

                    // 2. 模糊音扩展
                    if opts.fuzzy.any_enabled() {
                        fuzzy_buf.clear();
                        opts.fuzzy.fuzzy_variants(id, &mut fuzzy_buf);
                        for &fid in &fuzzy_buf {
                            edges[pos].push(GraphEdge::exact(to, fid, EdgeKind::Fuzzy));
                        }
                    }
                } else {
                    // 2b. 前后鼻音模糊音派生出的非标准拼写（如 `yuang`→`yuan`、`tiang`→`tian`、`duang`→`duan`，
                    // 对齐 rime_ice `derive/uan$/uang/` / `derive/ian$/iang/` / `derive/an$/ang/`）
                    if let Some(fid) = lookup_fuzzy_nonstandard(sub, opts.fuzzy) {
                        let to = skip_apostrophes(bytes, pos + len);
                        let dup = edges[pos]
                            .iter()
                            .any(|e| e.to == to && e.exact_id() == Some(fid));
                        if !dup {
                            edges[pos].push(GraphEdge::exact(to, fid, EdgeKind::Fuzzy));
                            reachable[to] = true;
                        }
                    }
                    // 2c. 雾凇内置零副作用拼写纠错（如 `qui`→`qiu`、`agn`→`ang`、`hoa`→`hao`、`zih`→`zhi`）
                    if len >= 3 {
                        if let Some(tid) = lookup_rime_ice_typo(sub) {
                            let to = skip_apostrophes(bytes, pos + len);
                            let dup = edges[pos]
                                .iter()
                                .any(|e| e.to == to && e.exact_id() == Some(tid));
                            if !dup {
                                edges[pos].push(GraphEdge::exact(to, tid, EdgeKind::Typo));
                                reachable[to] = true;
                            }
                        }
                    }
                }
            }

            // 3. 声母简拼边（所有合法首字母，含 zh/ch/sh；a/e/o 排除自身单字母全拼，避免重复）
            if opts.enable_abbrev {
                let b0 = bytes[pos];
                if !matches!(b0, b'i' | b'u' | b'v') {
                    if let Some(mut rng) = prefix_range(&input[pos..pos + 1]) {
                        if matches!(b0, b'a' | b'e' | b'o') {
                            rng.start = rng.start.saturating_add(1);
                        }
                        if rng.start < rng.end {
                            let to = skip_apostrophes(bytes, pos + 1);
                            // 若恰好位于串尾，单字母更像半拼前缀而非中间简拼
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
                if max_len >= 2 {
                    let p2 = &input[pos..pos + 2];
                    if matches!(p2, "zh" | "ch" | "sh") {
                        if let Some(rng) = prefix_range(p2) {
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

            // 4. 串尾未输入完的半拼前缀（例如 `zhong` 打到 `zhon`、`tian` 打到 `tia`）
            if seg_end == n {
                let tail_len = n - pos;
                if (2..=MAX_SYLLABLE_LEN).contains(&tail_len) {
                    let tail = &input[pos..n];
                    if let Some(mut rng) = prefix_range(tail) {
                        let kind = if syllable_str(rng.start) == tail {
                            // 纯单音节输入保持原样。排除已有的精确读音，只补全更长的音节。
                            rng.start += 1;
                            EdgeKind::Completion
                        } else {
                            EdgeKind::Prefix
                        };
                        let enabled =
                            kind != EdgeKind::Completion || (pos > 0 && opts.enable_abbrev);
                        if enabled
                            && !rng.is_empty()
                            && !edges[pos].iter().any(|e| {
                                e.to == n && e.syl_start == rng.start && e.syl_end == rng.end
                            })
                        {
                            edges[pos].push(GraphEdge::range(n, rng, kind));
                            reachable[n] = true;
                        }
                    }
                }
            }

            // 5. 可选原生纠错：相邻字母对调（仅在当前长度不是合法全拼时尝试，避免污染正常词）
            if opts.enable_typo {
                for len in 3..=max_len {
                    let sub = &bytes[pos..pos + len];
                    if lookup_syllable(&input[pos..pos + len]).is_some() {
                        continue;
                    }
                    let mut swapped = [0u8; MAX_SYLLABLE_LEN];
                    swapped[..len].copy_from_slice(sub);
                    for k in 0..(len - 1) {
                        if swapped[k] == swapped[k + 1] {
                            continue;
                        }
                        swapped.swap(k, k + 1);
                        if let Ok(cand_str) = std::str::from_utf8(&swapped[..len]) {
                            if let Some(id) = lookup_syllable(cand_str) {
                                let to = skip_apostrophes(bytes, pos + len);
                                let dup = edges[pos]
                                    .iter()
                                    .any(|e| e.to == to && e.exact_id() == Some(id));
                                if !dup {
                                    edges[pos].push(GraphEdge::exact(to, id, EdgeKind::Typo));
                                    reachable[to] = true;
                                }
                            }
                        }
                        swapped.swap(k, k + 1);
                    }
                }
            }
        }

        let interpreted_len = (0..=n).rev().find(|&i| reachable[i]).unwrap_or(0);
        Self {
            input,
            edges,
            interpreted_len,
        }
    }

    /// 将 T9 九宫格数字串（可混合左侧栏锁定的小写拼音音节与 `'` 分词符）构造成音节 DAG。
    pub fn build_t9(raw_input: &str, opts: SyllabifyOptions) -> Self {
        crate::t9::build_t9_graph(raw_input, opts)
    }

    /// 构造双拼输入串的音节 DAG（全 7 种雾凇双拼方案通用）。
    ///
    /// - 每组 2 字节双拼键生成 `EdgeKind::Full`（及模糊音 `EdgeKind::Fuzzy`）边；
    /// - 串尾多出的单个首键生成 `EdgeKind::Prefix` 区间边，确保每敲一键盘实时出候选；
    /// - 支持 `'` 手动分隔及微软/搜狗/紫光方案中的 `;` (`ing`) 韵母键。
    pub fn build_shuangpin(
        raw_input: &str,
        scheme: crate::shuangpin::ShuangpinScheme,
        opts: SyllabifyOptions,
    ) -> Self {
        let allow_semi = scheme.uses_semicolon();
        let raw_clean: String = raw_input
            .bytes()
            .filter(|b| b.is_ascii_alphabetic() || *b == b'\'' || (allow_semi && *b == b';'))
            .map(|b| b.to_ascii_lowercase() as char)
            .collect();
        let input = raw_clean.trim_start_matches('\'').to_string();
        let n = input.len();
        let bytes = input.as_bytes();
        let mut edges = vec![Vec::<GraphEdge>::new(); n + 1];
        let mut reachable = vec![false; n + 1];
        reachable[0] = true;

        let table = scheme.table();
        let mut fuzzy_buf = Vec::with_capacity(8);

        for pos in 0..n {
            if !reachable[pos] {
                continue;
            }
            if bytes[pos] == b'\'' {
                reachable[pos + 1] = true;
                continue;
            }
            // 1. 双键完整音节
            if pos + 2 <= n && bytes[pos + 1] != b'\'' {
                let pair = [bytes[pos], bytes[pos + 1]];
                let matched = table.lookup_pair(pair);
                if !matched.is_empty() {
                    let to = skip_apostrophes(bytes, pos + 2);
                    reachable[to] = true;
                    for &id in matched {
                        edges[pos].push(GraphEdge::exact(to, id, EdgeKind::Full));
                    }
                    if opts.fuzzy.any_enabled() {
                        for &id in matched {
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
            // 2. 串尾奇数单键前缀（如刚敲完声母 `n`，等待敲韵母 `i`）
            if pos + 1 == n && bytes[pos].is_ascii_lowercase() {
                let ranges = table.prefix_ranges(bytes[pos]);
                if !ranges.is_empty() {
                    for rng in ranges {
                        edges[pos].push(GraphEdge::range(n, rng.clone(), EdgeKind::Prefix));
                    }
                    reachable[n] = true;
                }
            }
        }

        let interpreted_len = (0..=n).rev().find(|&i| reachable[i]).unwrap_or(0);
        Self {
            input,
            edges,
            interpreted_len,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.input.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.input.is_empty()
    }

    /// 是否存在从 `0` 到 `input.len()` 的严格完整音节通路（仅走 `Full`/`Fuzzy`，不含半拼 `Prefix` 或简拼 `Abbrev`）。
    pub fn has_strict_full_path(&self) -> bool {
        let n = self.input.len();
        if n == 0 {
            return false;
        }
        let mut reach = vec![false; n + 1];
        reach[0] = true;
        for pos in 0..n {
            if !reach[pos] {
                continue;
            }
            for e in &self.edges[pos] {
                if matches!(e.kind, EdgeKind::Full | EdgeKind::Fuzzy) && e.to <= n {
                    reach[e.to] = true;
                }
            }
        }
        reach[n]
    }
}

#[inline]
fn skip_apostrophes(bytes: &[u8], mut pos: usize) -> usize {
    while pos < bytes.len() && bytes[pos] == b'\'' {
        pos += 1;
    }
    pos
}

/// 识别开启前后鼻音模糊音时产生的非标准多 `g` 拼写（如 `yuang`→`yuan`、`tiang`→`tian`、`duang`→`duan`）。
fn lookup_fuzzy_nonstandard(sub: &str, fuzzy: FuzzyConfig) -> Option<SyllableId> {
    if !fuzzy.any_enabled() || sub.len() < 4 || !sub.ends_with('g') {
        return None;
    }
    let trimmed = &sub[..sub.len() - 1];
    let ok = (fuzzy.an_ang && trimmed.ends_with("an"))
        || (fuzzy.en_eng && trimmed.ends_with("en"))
        || (fuzzy.in_ing && trimmed.ends_with("in"));
    if ok {
        lookup_syllable(trimmed)
    } else {
        None
    }
}

/// 雾凇 `rime_ice.schema.yaml` 内置的零副作用拼写纠错（仅当原串不是合法音节时触发）。
/// 覆盖：`qui`→`qiu`、`agn/nag`→`ang`、`egn/neg`→`eng`、`ign/nig`→`ing`、`ogn/nog`→`ong`、
/// `hoa`→`hao`、`wie`→`wei`、`wia`→`wai`、`jei`→`jie`、`yuo`→`you`、`ioa/oia`→`iao`、`zih/hzi`→`zhi`。
fn lookup_rime_ice_typo(sub: &str) -> Option<SyllableId> {
    let b = sub.as_bytes();
    let n = b.len();
    if !(3..=MAX_SYLLABLE_LEN).contains(&n) {
        return None;
    }
    // 1. hzi / hci / hsi -> zhi / chi / shi
    if b[0] == b'h' && matches!(b[1], b'z' | b'c' | b's') {
        let mut buf = [0u8; MAX_SYLLABLE_LEN];
        buf[0] = b[1];
        buf[1] = b'h';
        buf[2..n].copy_from_slice(&b[2..n]);
        if let Ok(s) = std::str::from_utf8(&buf[..n]) {
            if let Some(id) = lookup_syllable(s) {
                return Some(id);
            }
        }
    }
    // 2. zih/zah/zeh/zuh -> zhi/zha/zhe/zhu (z/c/s)
    if n == 3 && matches!(b[0], b'z' | b'c' | b's') && matches!(b[1], b'a' | b'e' | b'i' | b'u') && b[2] == b'h' {
        let buf = [b[0], b'h', b[1]];
        if let Ok(s) = std::str::from_utf8(&buf) {
            if let Some(id) = lookup_syllable(s) {
                return Some(id);
            }
        }
    }
    // 3. 韵母尾部常见倒序：ui<->iu, oa->ao, ie->ei, ei->ie, ia->ai, uo->ou,
    //    agn/nag->ang, egn/neg->eng, ign/nig->ing, ogn/nog->ong, ioa/oia->iao
    let tail_replacements: &[(&str, &str)] = &[
        ("ui", "iu"),
        ("iu", "ui"),
        ("oa", "ao"),
        ("ie", "ei"),
        ("ei", "ie"),
        ("ia", "ai"),
        ("uo", "ou"),
        ("agn", "ang"),
        ("nag", "ang"),
        ("egn", "eng"),
        ("neg", "eng"),
        ("ign", "ing"),
        ("nig", "ing"),
        ("ogn", "ong"),
        ("nog", "ong"),
        ("ioa", "iao"),
        ("oia", "iao"),
    ];
    for &(from, to) in tail_replacements {
        if let Some(stem) = sub.strip_suffix(from) {
            if !stem.is_empty() {
                let mut buf = [0u8; MAX_SYLLABLE_LEN];
                let sl = stem.len();
                let tl = to.len();
                if sl + tl <= MAX_SYLLABLE_LEN {
                    buf[..sl].copy_from_slice(stem.as_bytes());
                    buf[sl..sl + tl].copy_from_slice(to.as_bytes());
                    if let Ok(s) = std::str::from_utf8(&buf[..sl + tl]) {
                        if let Some(id) = lookup_syllable(s) {
                            return Some(id);
                        }
                    }
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn syllables_are_strictly_sorted_and_unique() {
        assert_eq!(SYLLABLES.len(), 416);
        for w in SYLLABLES.windows(2) {
            assert!(w[0] < w[1], "not sorted: {} >= {}", w[0], w[1]);
        }
        assert_eq!(lookup_syllable("a"), Some(0));
        assert_eq!(lookup_syllable("zuo"), Some(415));
        assert_eq!(lookup_syllable("lue"), lookup_syllable("lve"));
        assert_eq!(lookup_syllable("nue"), lookup_syllable("nve"));
    }

    #[test]
    fn prefix_range_matches_exact_contiguous_subset() {
        for pfx in ["z", "zh", "ch", "sh", "ni", "zho", "biang", "x"] {
            let r = prefix_range(pfx).unwrap();
            let lo = r.start as usize;
            let hi = r.end as usize;
            assert!(lo < hi);
            for (i, &s) in SYLLABLES.iter().enumerate() {
                assert_eq!(
                    s.starts_with(pfx),
                    i >= lo && i < hi,
                    "prefix {pfx} mismatch on {s}"
                );
            }
        }
        assert!(prefix_range("v").is_none());
        assert!(prefix_range("zzz").is_none());
    }

    #[test]
    fn syllable_graph_handles_ambiguity_and_apostrophe() {
        // xian 可切为 [xian] 或 [xi, an]
        let g = SyllableGraph::build("xian", SyllabifyOptions::default());
        assert_eq!(g.interpreted_len, 4);
        assert!(g.edges[0]
            .iter()
            .any(|e| e.to == 4 && e.exact_id() == lookup_syllable("xian")));
        assert!(g.edges[0]
            .iter()
            .any(|e| e.to == 2 && e.exact_id() == lookup_syllable("xi")));
        assert!(g.edges[2]
            .iter()
            .any(|e| e.to == 4 && e.exact_id() == lookup_syllable("an")));

        // xi'an 强制分词：不能跨过 `'` 拼成 xian
        let g2 = SyllableGraph::build("xi'an", SyllabifyOptions::default());
        assert_eq!(g2.interpreted_len, 5);
        assert!(!g2.edges[0]
            .iter()
            .any(|e| e.exact_id() == lookup_syllable("xian")));
        assert!(g2.edges[0]
            .iter()
            .any(|e| e.to == 3 && e.exact_id() == lookup_syllable("xi")));
        assert!(g2.edges[3]
            .iter()
            .any(|e| e.to == 5 && e.exact_id() == lookup_syllable("an")));
    }

    #[test]
    fn syllable_graph_supports_abbrev_prefix_fuzzy_and_typo() {
        // 简拼 zgr
        let g = SyllableGraph::build("zgr", SyllabifyOptions::default());
        assert_eq!(g.interpreted_len, 3);
        assert!(g.edges[0].iter().any(|e| e.to == 1 && e.kind == EdgeKind::Abbrev));
        assert!(g.edges[1].iter().any(|e| e.to == 2 && e.kind == EdgeKind::Abbrev));
        assert!(g.edges[2].iter().any(|e| e.to == 3 && e.kind == EdgeKind::Prefix));

        // 模糊音 zong <-> zhong
        let fuzzy = FuzzyConfig {
            zh_z: true,
            ..Default::default()
        };
        let gf = SyllableGraph::build(
            "zong",
            SyllabifyOptions {
                fuzzy,
                ..Default::default()
            },
        );
        assert!(gf.edges[0]
            .iter()
            .any(|e| e.to == 4 && e.exact_id() == lookup_syllable("zhong") && e.kind == EdgeKind::Fuzzy));

        // 纠错 zohng -> zhong
        let gt = SyllableGraph::build(
            "zohng",
            SyllabifyOptions {
                enable_typo: true,
                ..Default::default()
            },
        );
        assert!(gt.edges[0]
            .iter()
            .any(|e| e.to == 5 && e.exact_id() == lookup_syllable("zhong") && e.kind == EdgeKind::Typo));
    }
}
