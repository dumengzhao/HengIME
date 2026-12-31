//! Viterbi 整句 + 多候选词解码器（借鉴 librime `Poet` + `ScriptTranslator`）。
//!
//! 集成阶段 2（`UserDb` 动态词频 / 自造新词 / 墓碑删除 / 二元搭配 Bigram）：
//! 1. 判断 `SyllableGraph` 是否存在纯精确完整路径，避免长全拼串上无意义的中间简拼分支；
//! 2. 同步遍历静态 `.hdict`（带 `subtree_q8` 剪枝 + Radix 叶链匹配）与内存 `UserTrie`，
//!    自动融合用户调频、自造词与删除墓碑；
//! 3. 在 `0..=interpreted_len` 上做 Top-K Beam Viterbi DP（融入用户级 Bigram 搭配加分）；
//! 4. 拼装去重候选列表（整句 → 满长词 → 长前缀词 → 单字），并为每个候选保留精确解析后的
//!    `syls: Vec<SyllableId>`，确保选词学习与删除降权在全拼/简拼/半拼/模糊音下全部精准对齐。

use std::cmp::Ordering;

use crate::dict::Dict;
use crate::fxhash::{FxHashMap, FxHashSet};
use crate::syllable::{EdgeKind, SyllableGraph, SyllableId};
use crate::userdb::{LastSelection, UserDb};

const MAX_SPAN_SYLS: usize = 10;
const BASE_SPAN_WIDTH: usize = 3;
const MAX_TAIL_COMPLETIONS: usize = 2;
const BASE_BEAM_WIDTH: usize = 4;
const ABBREV_FANOUT_DEPTH0: usize = 20;
const ABBREV_FANOUT_DEEP: usize = 10;
const MAX_ABBREV_FRONTIER: usize = 48;
const MAX_ABBREV_PER_WORD: u8 = 5;
const MAX_FUZZY_PER_WORD: u8 = 2;
const MAX_EXACT_FRONTIER: usize = 32;

#[derive(Debug, Clone, Copy)]
pub struct DecodeOptions {
    /// 返回的最大候选词数量。
    pub max_candidates: usize,
    /// 是否输出 `41448` 生僻字候选。
    pub include_rare: bool,
    /// 单个词跨度允许的最大音节数（默认 10）。
    pub max_word_syllables: usize,
}

impl Default for DecodeOptions {
    fn default() -> Self {
        Self {
            max_candidates: 50,
            include_rare: true,
            max_word_syllables: MAX_SPAN_SYLS,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateKind {
    /// Viterbi 拼装的整句（2 个及以上词组成）
    Sentence,
    /// 覆盖完整可解析输入的单词条
    FullWord,
    /// 覆盖前缀跨度的词条（用于逐段选词）
    PrefixWord,
    /// 单音节字候选
    SingleChar,
    /// 英文/中英混输/日期/计算器/Emoji/自定义短语等辅助候选
    Auxiliary,
}

#[derive(Debug, Clone)]
pub struct Candidate {
    pub text: String,
    /// 原始简体文本（繁体开启时用于保持 UserDb 键规范一致）
    pub canonical_text: String,
    /// 可选注释（如日期/计算器/Unicode/错音提示）
    pub comment: Option<String>,
    /// 该候选覆盖的 `graph.input` 字节长度（选择候选后光标推进至此位置）。
    pub consumed_bytes: usize,
    /// 该候选对应的精确音节序列（供选词后写入 `UserDb` 或 `Ctrl+Delete` 删词）。
    pub syls: Vec<SyllableId>,
    /// 综合对数打分（越大越靠前）。
    pub score: f32,
    pub kind: CandidateKind,
}

#[derive(Debug, Clone)]
pub struct DecodeResult {
    /// 带空格切分后的拼音预编辑串（例如 `"zhong guo ren"`）。
    pub preedit: String,
    pub interpreted_len: usize,
    pub candidates: Vec<Candidate>,
}

impl DecodeResult {
    /// 用户选词只影响相同编码的最终排序，不改变其他编码或整句路径的概率。
    pub(crate) fn prefer_selection(
        &mut self,
        graph: &SyllableGraph,
        selection: &LastSelection,
        opts: DecodeOptions,
    ) -> bool {
        let n = graph.len();
        if opts.max_candidates == 0 || self.interpreted_len != n {
            return false;
        }
        // 模糊音、纠错等设置可能已变。重新检查读音，同时对齐西安/先和 T9 的预编辑。
        let Some(segs) = reading_segments(graph, &selection.syls) else {
            return false;
        };
        self.preedit = if graph.input.bytes().any(|b| b.is_ascii_digit()) {
            format_t9_preedit(&graph.input, &selection.syls, &segs, n)
        } else {
            format_preedit(&graph.input, &segs, n)
        };
        let candidates = &mut self.candidates;
        if let Some(i) = candidates.iter().position(|c| {
            c.consumed_bytes == n && c.canonical_text == selection.word && c.syls == selection.syls
        }) {
            candidates[..=i].rotate_right(1);
        } else {
            // 候选上限、束剪枝或同文本去重都可能使上次的精确读音未进入列表。
            candidates.retain(|c| c.canonical_text != selection.word);
            let kind = if selection.syls.len() == 1 {
                CandidateKind::SingleChar
            } else {
                CandidateKind::FullWord
            };
            let choice = RankedCandidate {
                text: &selection.word,
                syls: &selection.syls,
                // 显式置顶，与常规词频排序分开。
                score: 0.0,
                kind,
            };
            candidates.insert(0, choice.materialize(n));
            candidates.truncate(opts.max_candidates);
        }
        true
    }
}

/// 每一层只保留每个终点的一条路径，避免多种简拼切分导致指数回溯。
fn reading_segments(graph: &SyllableGraph, syls: &[SyllableId]) -> Option<Vec<(usize, usize)>> {
    let n = graph.len();
    if syls.is_empty() || syls.len() > n {
        return None;
    }
    let mut paths = Vec::with_capacity(syls.len() + 1);
    paths.push((0usize, 0usize));
    let mut seen = vec![0; n + 1];
    let mut start = 0;
    for (depth, &id) in syls.iter().enumerate() {
        let end = paths.len();
        for i in start..end {
            for e in &graph.edges[paths[i].0] {
                if e.syl_start <= id && id < e.syl_end && seen[e.to] != depth + 1 {
                    seen[e.to] = depth + 1;
                    paths.push((e.to, i));
                }
            }
        }
        if paths.len() == end {
            return None;
        }
        start = end;
    }
    let mut i = start + paths[start..].iter().position(|&(pos, _)| pos == n)?;
    let mut segs = Vec::with_capacity(syls.len());
    while i != 0 {
        let (to, prev) = paths[i];
        segs.push((paths[prev].0, to));
        i = prev;
    }
    segs.reverse();
    Some(segs)
}

/// 排序时借用词典和路径中的文本、音节，只为最终保留的候选分配内存。
struct RankedCandidate<'a> {
    text: &'a str,
    syls: &'a [SyllableId],
    score: f32,
    kind: CandidateKind,
}

impl RankedCandidate<'_> {
    fn materialize(self, consumed_bytes: usize) -> Candidate {
        Candidate {
            text: self.text.to_owned(),
            canonical_text: self.text.to_owned(),
            comment: None,
            consumed_bytes,
            syls: self.syls.to_vec(),
            score: self.score,
            kind: self.kind,
        }
    }
}

/// 单个跨度 `[start, end)` 的最佳词条（供 Viterbi DP 使用）。
#[derive(Debug, Clone)]
struct SpanWord {
    start: usize,
    text: String,
    score: f32,
    seg_ends: [u16; MAX_SPAN_SYLS],
    syls: [SyllableId; MAX_SPAN_SYLS],
    seg_count: u8,
}

/// 从 `pos = 0` 出发命中的静态词典节点（用于直接展开全部同音词与前缀词）。
#[derive(Debug, Clone)]
struct RootNodeMatch {
    completion: bool,
    end: usize,
    node_idx: u32,
    edge_penalty: f32,
    syl_count: u8,
    syls: [SyllableId; MAX_SPAN_SYLS],
}

/// 从 `pos = 0` 出发命中的用户词库候选（含自造词与调频提权词）。
#[derive(Debug, Clone)]
struct UserRootCandidate {
    completion: bool,
    end: usize,
    text: String,
    score: f32,
    syls: Vec<SyllableId>,
}

#[derive(Debug, Clone, Copy)]
struct WalkState {
    completion: bool,
    pos: usize,
    node_idx: u32,
    edge_penalty: f32,
    abbrev_count: u8,
    fuzzy_count: u8,
    syl_count: u8,
    seg_ends: [u16; MAX_SPAN_SYLS],
    syls: [SyllableId; MAX_SPAN_SYLS],
}

/// 同一起点下按终点收集同音词。在看见相邻词之前，长句保留更多备选。
struct SpanPool {
    by_end: FxHashMap<usize, Vec<SpanWord>>,
    width: usize,
    final_pos: usize,
}

impl SpanPool {
    fn bucket(&mut self, end: usize) -> (&mut Vec<SpanWord>, usize) {
        // 末段没有后文可用于消歧，沿用原宽度以免挤出补全词。
        let width = if end == self.final_pos {
            BASE_SPAN_WIDTH
        } else {
            self.width
        };
        (self.by_end.entry(end).or_default(), width)
    }
}

/// Viterbi 路径状态。
#[derive(Debug, Clone)]
struct PathState<'a> {
    score: f32,
    word_count: u16,
    text: String,
    last_word: &'a str,
    syls: Vec<SyllableId>,
    segs: Vec<(usize, usize)>,
}

/// 纯静态词典解码（无用户词库）。
pub fn decode(dict: &Dict, graph: &SyllableGraph, opts: DecodeOptions) -> DecodeResult {
    decode_with_user(dict, None, graph, opts)
}

/// 联合静态 `.hdict` 与动态 `UserDb` 执行完整解码。
pub fn decode_with_user(
    dict: &Dict,
    userdb: Option<&UserDb>,
    graph: &SyllableGraph,
    opts: DecodeOptions,
) -> DecodeResult {
    decode_in_context(dict, userdb, graph, opts, "")
}

/// 分段选词后，让剩余输入的第一个词也能使用刚确认的前词搭配。
pub(crate) fn decode_in_context(
    dict: &Dict,
    userdb: Option<&UserDb>,
    graph: &SyllableGraph,
    opts: DecodeOptions,
    previous: &str,
) -> DecodeResult {
    let n = graph.interpreted_len;
    if n == 0 {
        return DecodeResult {
            preedit: graph.input.clone(),
            interpreted_len: 0,
            candidates: Vec::new(),
        };
    }

    let max_syls = opts.max_word_syllables.clamp(1, MAX_SPAN_SYLS);
    let syllable_count = min_non_abbrev_syllables(graph);
    let has_exact_full_path = syllable_count.is_some();
    // 中间简拼的词典分支本来就多，保持原预算。全拼、双拼和九键按音节数分档。
    let extra = match syllable_count {
        Some(6..) => 2,
        Some(5) => 1,
        _ => 0,
    };
    let allow_interior_abbrev = !has_exact_full_path;
    let allow_root_abbrev = !has_exact_full_path || n <= 4;

    let mut spans_by_end: Vec<Vec<SpanWord>> = vec![Vec::new(); n + 1];
    let mut root_matches: Vec<RootNodeMatch> = Vec::new();
    let mut user_root_cands: Vec<UserRootCandidate> = Vec::new();
    let mut span_best = SpanPool {
        by_end: FxHashMap::default(),
        width: BASE_SPAN_WIDTH + extra,
        final_pos: n,
    };

    let mut reachable_starts = vec![false; n + 1];
    reachable_starts[0] = true;
    for pos in 0..n {
        if !reachable_starts[pos] {
            continue;
        }
        for e in &graph.edges[pos] {
            if e.to <= n {
                if !allow_interior_abbrev
                    && e.kind == EdgeKind::Abbrev
                    && !(pos == 0 && allow_root_abbrev)
                {
                    continue;
                }
                reachable_starts[e.to] = true;
            }
        }
    }

    let active_user = userdb.filter(|u| !u.is_empty());
    let with_bigram = |score: f32, prev: &str, next: &str| {
        if prev.is_empty() {
            return score;
        }
        score
            + dict.static_bigram_bonus(prev, next)
            + active_user.map_or(0.0, |db| db.bigram_bonus(prev, next))
    };

    for (start, &is_reachable) in reachable_starts.iter().enumerate().take(n) {
        if !is_reachable || graph.edges[start].is_empty() {
            continue;
        }
        let use_abbrev = if start == 0 {
            allow_root_abbrev
        } else {
            allow_interior_abbrev
        };
        span_best.by_end.clear();
        extract_spans_from(
            dict,
            active_user,
            graph,
            start,
            max_syls,
            use_abbrev,
            opts.include_rare,
            &mut span_best,
            if start == 0 {
                Some(&mut root_matches)
            } else {
                None
            },
        );
        if let Some(udb) = active_user {
            extract_user_spans_from(
                dict,
                udb,
                graph,
                start,
                max_syls,
                use_abbrev,
                &mut span_best,
                if start == 0 {
                    Some(&mut user_root_cands)
                } else {
                    None
                },
            );
        }
        for (end, list) in span_best.by_end.drain() {
            spans_by_end[end].extend(list);
        }
    }

    // 2. Top-K Beam Viterbi DP（融入用户级 Bigram 搭配加分）
    let mut dp: Vec<Vec<PathState>> = vec![Vec::new(); n + 1];
    dp[0].push(PathState {
        score: 0.0,
        word_count: 0,
        text: String::new(),
        last_word: previous,
        syls: Vec::new(),
        segs: Vec::new(),
    });

    for end in 1..=n {
        if spans_by_end[end].is_empty() {
            continue;
        }
        // 先按分数稳定排序，避免为随后被束搜索丢弃的路径复制整句。
        let mut next_paths = Vec::new();
        for span in &spans_by_end[end] {
            if dp[span.start].is_empty() {
                continue;
            }
            // 连续多条路径经常以同一个词结尾，只查一次搭配表。
            let mut cached = None;
            for prev in &dp[span.start] {
                // 长句中非虚词单字孤立切分时施加轻微罚分，避免 `高权单字+短语`（如 `感觉有点+满`）
                // 压过更自然的整词组合（如 `感觉+有点慢`）
                let isolated_char_penalty = if span.seg_count == 1
                    && (prev.word_count > 0 || end < n)
                    && !is_common_function_char(&span.text)
                {
                    -1.85
                } else {
                    0.0
                };
                let bonus = match cached {
                    Some((last, bonus)) if last == prev.last_word => bonus,
                    _ => {
                        let bonus = with_bigram(0.0, prev.last_word, &span.text);
                        cached = Some((prev.last_word, bonus));
                        bonus
                    }
                };
                let score = prev.score + span.score + bonus + isolated_char_penalty;
                next_paths.push((score, prev, span));
            }
        }
        if next_paths.is_empty() {
            continue;
        }
        next_paths.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(Ordering::Equal));
        // 扩展名额只保留不同的末词，避免同一末词的多种前缀挤掉下一步所需的搭配。
        // 句末恢复原输出上限，避免额外的整句挤占逐段选词的位置。
        let width = if end < n && spans_by_end[end].len() > BASE_BEAM_WIDTH {
            BASE_BEAM_WIDTH + 2 * extra
        } else {
            BASE_BEAM_WIDTH
        };
        let mut kept: Vec<PathState> = Vec::with_capacity(width);
        for (score, prev, span) in next_paths {
            if kept.iter().any(|k| {
                let same_tail = k.last_word == span.text;
                (kept.len() >= BASE_BEAM_WIDTH && same_tail)
                    || ((end == n || extra == 0 || same_tail)
                        && k.text.strip_prefix(&prev.text) == Some(span.text.as_str()))
            }) {
                continue;
            }
            let mut text = String::with_capacity(prev.text.len() + span.text.len());
            text.push_str(&prev.text);
            text.push_str(&span.text);
            let sc = span.seg_count as usize;
            let mut syls = Vec::with_capacity(prev.syls.len() + sc);
            syls.extend_from_slice(&prev.syls);
            syls.extend_from_slice(&span.syls[..sc]);
            // 同一词条也可能被多个短词重新拼出。整句入选前同样检查删除记录。
            if end == n
                && prev.word_count > 0
                && active_user
                    .and_then(|db| db.get_entry(&syls, &text))
                    .is_some_and(|e| e.deleted)
            {
                continue;
            }
            let mut segs = Vec::with_capacity(prev.segs.len() + sc);
            segs.extend_from_slice(&prev.segs);
            let mut seg_from = span.start;
            for &seg_end in &span.seg_ends[..sc] {
                let seg_to = seg_end as usize;
                segs.push((seg_from, seg_to));
                seg_from = seg_to;
            }
            kept.push(PathState {
                score,
                word_count: prev.word_count + 1,
                text,
                last_word: &span.text,
                syls,
                segs,
            });
            if kept.len() == width {
                break;
            }
        }
        dp[end] = kept;
    }

    let best_end = (1..=n).rev().find(|&e| !dp[e].is_empty()).unwrap_or(0);
    let preedit = if best_end > 0 {
        if graph.input.bytes().any(|b| b.is_ascii_digit()) {
            format_t9_preedit(&graph.input, &dp[best_end][0].syls, &dp[best_end][0].segs, best_end)
        } else {
            format_preedit(&graph.input, &dp[best_end][0].segs, best_end)
        }
    } else {
        graph.input.clone()
    };

    // 3. 拼装候选列表（去重 + 合理排序）
    let mut candidates: Vec<Candidate> = Vec::with_capacity(opts.max_candidates.min(64));
    let mut seen: FxHashSet<&str> = FxHashSet::default();

    // 3a. 满长候选（Viterbi 整句 + 词典满长词 + 用户词库满长词）
    let mut full_cands: Vec<RankedCandidate<'_>> = Vec::new();
    if best_end == n {
        for p in &dp[n] {
            let kind = if p.word_count <= 1 {
                CandidateKind::FullWord
            } else {
                CandidateKind::Sentence
            };
            full_cands.push(RankedCandidate {
                text: &p.text,
                syls: &p.syls,
                score: p.score,
                kind,
            });
        }
    }

    let mut completions = Vec::new();
    for uc in &user_root_cands {
        if uc.end == n {
            let kind = if uc.syls.len() <= 1 {
                CandidateKind::SingleChar
            } else {
                CandidateKind::FullWord
            };
            let dst = if uc.completion {
                &mut completions
            } else {
                &mut full_cands
            };
            dst.push(RankedCandidate {
                text: &uc.text,
                syls: &uc.syls,
                score: with_bigram(uc.score, previous, &uc.text),
                kind,
            });
        }
    }

    let mut full_matches: Vec<&RootNodeMatch> =
        root_matches.iter().filter(|m| m.end == n).collect();
    full_matches.sort_by(|a, b| {
        b.edge_penalty
            .partial_cmp(&a.edge_penalty)
            .unwrap_or(Ordering::Equal)
    });

    let non_exact_cap = if full_matches
        .iter()
        .filter(|m| !m.completion)
        .nth(2)
        .is_none()
    {
        opts.max_candidates
    } else {
        opts.max_candidates.min(24)
    };
    for m in &full_matches {
        // 精确音节匹配始终享受完整候选上限，避免模糊音分支增多时把排在 24 位后的精确词提前截断
        let node_cap = if m.completion {
            MAX_TAIL_COMPLETIONS
        } else if m.edge_penalty == 0.0 {
            opts.max_candidates
        } else {
            non_exact_cap
        };
        let m_syls = &m.syls[..m.syl_count as usize];
        let mut taken = 0usize;
        for entry in dict.node_entries(m.node_idx) {
            if entry.is_rare() && !opts.include_rare {
                continue;
            }
            let Some(score) = score_dict_entry(dict, active_user, m_syls, entry.text, entry.weight, entry.is_rare(), m.edge_penalty) else {
                continue;
            };
            let kind = if m.syl_count <= 1 {
                CandidateKind::SingleChar
            } else {
                CandidateKind::FullWord
            };
            let dst = if m.completion {
                &mut completions
            } else {
                &mut full_cands
            };
            dst.push(RankedCandidate {
                text: entry.text,
                syls: m_syls,
                score: with_bigram(score, previous, entry.text),
                kind,
            });
            taken += 1;
            if taken >= node_cap {
                break;
            }
        }
    }

    full_cands.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(Ordering::Equal));
    if n == graph.len() {
        prioritize_spellings(graph, &mut full_cands);
    }
    for c in full_cands {
        if candidates.len() >= opts.max_candidates {
            break;
        }
        if seen.insert(c.text) {
            candidates.push(c.materialize(n));
        }
    }

    // 已有首选及其预编辑切分不变。其余整词按分数合并，补全词不进入 Viterbi。
    if !completions.is_empty() {
        completions.sort_by(|a, b| b.score.total_cmp(&a.score));
        let mut added = 0;
        for c in completions {
            let first = usize::from(!candidates.is_empty());
            let pos = first + candidates[first..].partition_point(|old| old.score >= c.score);
            if pos >= opts.max_candidates {
                break;
            }
            if seen.insert(c.text) {
                candidates.insert(pos, c.materialize(n));
                candidates.truncate(opts.max_candidates);
                added += 1;
                if added == MAX_TAIL_COMPLETIONS {
                    break;
                }
            }
        }
    }

    // 局部最优整句（当 best_end < n 时）
    if best_end > 0 && best_end < n {
        for p in &dp[best_end] {
            if candidates.len() >= opts.max_candidates {
                break;
            }
            if seen.insert(&p.text) {
                candidates.push(Candidate {
                    text: p.text.clone(),
                    canonical_text: p.text.clone(),
                    comment: None,
                    consumed_bytes: best_end,
                    syls: p.syls.clone(),
                    score: p.score,
                    kind: if p.word_count <= 1 {
                        CandidateKind::PrefixWord
                    } else {
                        CandidateKind::Sentence
                    },
                });
            }
        }
    }

    // 3b. 前缀词与首音节单字候选
    if candidates.len() < opts.max_candidates {
        let mut prefix_by_end: FxHashMap<usize, Vec<&RootNodeMatch>> = FxHashMap::default();
        for m in &root_matches {
            if m.end < n {
                prefix_by_end.entry(m.end).or_default().push(m);
            }
        }
        let mut user_prefix_by_end: FxHashMap<usize, Vec<&UserRootCandidate>> = FxHashMap::default();
        for uc in &user_root_cands {
            if uc.end < n {
                user_prefix_by_end.entry(uc.end).or_default().push(uc);
            }
        }
        let mut ends_set: FxHashSet<usize> = FxHashSet::default();
        ends_set.extend(prefix_by_end.keys().copied());
        ends_set.extend(user_prefix_by_end.keys().copied());
        let mut ends: Vec<usize> = ends_set.into_iter().collect();
        ends.sort_unstable_by(|a, b| b.cmp(a));
        let shortest_end = ends.last().copied().unwrap_or(0);

        for end in ends {
            if candidates.len() >= opts.max_candidates {
                break;
            }
            let per_len_limit = if end == shortest_end {
                opts.max_candidates
            } else {
                8
            };
            let mut bucket: Vec<RankedCandidate<'_>> = Vec::new();
            if let Some(ulist) = user_prefix_by_end.get(&end) {
                for uc in ulist {
                    let kind = if uc.syls.len() <= 1 {
                        CandidateKind::SingleChar
                    } else {
                        CandidateKind::PrefixWord
                    };
                    bucket.push(RankedCandidate {
                        text: &uc.text,
                        syls: &uc.syls,
                        score: with_bigram(uc.score, previous, &uc.text),
                        kind,
                    });
                }
            }
            if let Some(matches) = prefix_by_end.get(&end) {
                for m in matches {
                    let m_syls = &m.syls[..m.syl_count as usize];
                    let mut taken = 0usize;
                    for entry in dict.node_entries(m.node_idx) {
                        if entry.is_rare() && !opts.include_rare {
                            continue;
                        }
                        let Some(score) = score_dict_entry(
                            dict,
                            active_user,
                            m_syls,
                            entry.text,
                            entry.weight,
                            entry.is_rare(),
                            m.edge_penalty,
                        ) else {
                            continue;
                        };
                        let kind = if m.syl_count <= 1 {
                            CandidateKind::SingleChar
                        } else {
                            CandidateKind::PrefixWord
                        };
                        bucket.push(RankedCandidate {
                            text: entry.text,
                            syls: m_syls,
                            score: with_bigram(score, previous, entry.text),
                            kind,
                        });
                        taken += 1;
                        if taken >= per_len_limit {
                            break;
                        }
                    }
                }
            }
            bucket.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(Ordering::Equal));
            let mut added_here = 0usize;
            for c in bucket {
                if candidates.len() >= opts.max_candidates || added_here >= per_len_limit {
                    break;
                }
                if seen.insert(c.text) {
                    candidates.push(c.materialize(end));
                    added_here += 1;
                }
            }
        }
    }

    DecodeResult {
        preedit,
        interpreted_len: n,
        candidates,
    }
}

/// 截断前处理单个声母或音节的歧义，不改变多音节的整句搜索。
fn prioritize_spellings(graph: &SyllableGraph, cands: &mut [RankedCandidate<'_>]) {
    let Some(head) = cands.first() else { return };
    if head.syls.len() != 1 || graph.input.bytes().any(|b| b.is_ascii_digit()) {
        return;
    }
    let edges = &graph.edges[0];
    let n = graph.len();
    // 仅当一个完整音节被模糊读音抢占时，恢复得分最高的精确候选。
    if edges
        .iter()
        .any(|e| e.to == n && e.kind == EdgeKind::Fuzzy && e.exact_id() == Some(head.syls[0]))
    {
        if let Some(i) = cands.iter().position(|c| {
            c.syls.len() == 1
                && edges.iter().any(|e| {
                    e.to == n && e.kind == EdgeKind::Full && e.exact_id() == Some(c.syls[0])
                })
        }) {
            cands[..=i].rotate_right(1);
        }
    }
    // sh/ch/zh 既是翘舌声母，也可能是两个首字母。保留前两个单字，
    // 再给两种不同的双字词留位置，避免它们在会话长词滤镜之前被截断。
    if n == 2
        && edges
            .iter()
            .any(|e| e.to == n && e.kind == EdgeKind::Prefix)
        && edges
            .iter()
            .any(|e| e.to == 1 && e.kind == EdgeKind::Abbrev)
    {
        // DP 和词典常会同时命中首字，两个不同的单字可能占据三个或更多位置。
        let Some(second) = cands.iter().position(|c| c.text != cands[0].text) else {
            return;
        };
        if cands[second].syls.len() != 1 {
            return;
        }
        let start = second + 1;
        for slot in start..(start + 2).min(cands.len()) {
            let Some(offset) = cands[slot..].iter().position(|c| {
                c.kind == CandidateKind::FullWord
                    && c.syls.len() == 2
                    && !cands[..slot].iter().any(|prior| prior.text == c.text)
            }) else {
                break;
            };
            cands[slot..=slot + offset].rotate_right(1);
        }
    }
}

/// 计算静态词条得分并融合 `UserDb` 个人动态词频；若被用户标记删除墓碑则返回 `None`。
#[inline]
fn score_dict_entry(
    dict: &Dict,
    userdb: Option<&UserDb>,
    syls: &[SyllableId],
    text: &str,
    weight: u32,
    is_rare: bool,
    edge_penalty: f32,
) -> Option<f32> {
    if let Some(udb) = userdb {
        if let Some(ue) = udb.get_entry(syls, text) {
            if ue.deleted {
                return None;
            }
            let now_tick = udb.tick();
            if ue.effective_dee(now_tick) > 1e-6 {
                let eff_w = ue.effective_weight(weight, syls.len(), now_tick);
                return Some(dict.word_log_prob(eff_w, false) + edge_penalty);
            }
        }
    }
    Some(dict.word_log_prob(weight, is_rare) + edge_penalty)
}

/// 计算无需中间简拼（仅用 Full / Fuzzy / Typo 以及串尾半拼 Prefix）即可到达 `interpreted_len` 的最少音节数。
/// 关键：`Prefix` 边仅出现在串尾，纳入判定后可彻底消除长句打字中途（如 `jintiantianqizhenh`）
/// 误触发全串中间简拼束搜索导致的 10–25ms 延迟尖刺。
fn min_non_abbrev_syllables(graph: &SyllableGraph) -> Option<usize> {
    let n = graph.interpreted_len;
    let mut steps = vec![usize::MAX; n + 1];
    steps[0] = 0;
    for pos in 0..n {
        if steps[pos] == usize::MAX {
            continue;
        }
        for e in &graph.edges[pos] {
            if e.kind != EdgeKind::Abbrev && e.to <= n {
                steps[e.to] = steps[e.to].min(steps[pos] + 1);
            }
        }
    }
    (steps[n] != usize::MAX).then_some(steps[n])
}

#[inline]
fn edge_penalty_for(graph: &SyllableGraph, kind: EdgeKind) -> f32 {
    if graph.input.bytes().any(|b| b.is_ascii_digit()) {
        match kind {
            EdgeKind::Abbrev => -1.6,
            EdgeKind::Prefix => -1.4,
            other => other.penalty(),
        }
    } else {
        kind.penalty()
    }
}

#[allow(clippy::too_many_arguments)]
fn extract_spans_from(
    dict: &Dict,
    userdb: Option<&UserDb>,
    graph: &SyllableGraph,
    start: usize,
    max_syls: usize,
    use_abbrev: bool,
    include_rare: bool,
    span_best: &mut SpanPool,
    mut root_matches: Option<&mut Vec<RootNodeMatch>>,
) {
    let n = graph.interpreted_len;
    let mut frontier: Vec<WalkState> = vec![WalkState {
        completion: false,
        pos: start,
        node_idx: 0,
        edge_penalty: 0.0,
        abbrev_count: 0,
        fuzzy_count: 0,
        syl_count: 0,
        seg_ends: [0; MAX_SPAN_SYLS],
        syls: [0; MAX_SPAN_SYLS],
    }];

    let mut next_exact: Vec<WalkState> = Vec::new();
    let mut next_abbrev: Vec<(WalkState, u8)> = Vec::new();
    let mut range_buf: Vec<(u32, u8)> = Vec::with_capacity(32);

    for depth in 0..max_syls {
        if frontier.is_empty() {
            break;
        }
        next_exact.clear();
        next_abbrev.clear();

        let fanout_cap = if depth == 0 {
            ABBREV_FANOUT_DEPTH0
        } else {
            ABBREV_FANOUT_DEEP
        };

        for state in &frontier {
            if state.pos >= n {
                continue;
            }
            for edge in &graph.edges[state.pos] {
                if edge.to > n {
                    continue;
                }
                if edge.kind == EdgeKind::Completion && (start != 0 || state.edge_penalty != 0.0) {
                    continue;
                }
                if edge.kind == EdgeKind::Abbrev && !use_abbrev {
                    continue;
                }
                let is_non_exact_kind = matches!(edge.kind, EdgeKind::Abbrev | EdgeKind::Prefix);
                if is_non_exact_kind && state.abbrev_count >= MAX_ABBREV_PER_WORD {
                    continue;
                }
                let is_fuzzy_kind = matches!(edge.kind, EdgeKind::Fuzzy | EdgeKind::Typo);
                if is_fuzzy_kind && state.fuzzy_count >= MAX_FUZZY_PER_WORD {
                    continue;
                }

                let new_penalty = state.edge_penalty + edge_penalty_for(graph, edge.kind);
                let new_abbrev = state.abbrev_count + u8::from(is_non_exact_kind);
                let new_fuzzy = state.fuzzy_count + u8::from(is_fuzzy_kind);
                let mut new_segs = state.seg_ends;
                new_segs[depth] = edge.to as u16;
                let new_syl_count = (depth + 1) as u8;

                if let Some(syl_id) = edge.exact_id() {
                    if let Some(child_idx) = dict.child_of(state.node_idx, syl_id) {
                        let child_node = dict.node(child_idx);
                        let mut new_syls = state.syls;
                        new_syls[depth] = syl_id;
                        let ns = WalkState {
                            completion: edge.kind == EdgeKind::Completion,
                            pos: edge.to,
                            node_idx: child_idx,
                            edge_penalty: new_penalty,
                            abbrev_count: new_abbrev,
                            fuzzy_count: new_fuzzy,
                            syl_count: new_syl_count,
                            seg_ends: new_segs,
                            syls: new_syls,
                        };
                        if child_node.has_tail() {
                            match_compressed_tail(
                                dict,
                                userdb,
                                graph,
                                start,
                                &ns,
                                &child_node,
                                0,
                                max_syls,
                                use_abbrev,
                                include_rare,
                                span_best,
                                root_matches.as_deref_mut(),
                            );
                        } else {
                            record_hit(
                                dict,
                                userdb,
                                start,
                                &ns,
                                include_rare,
                                span_best,
                                root_matches.as_deref_mut(),
                            );
                            if edge.to < n && depth + 1 < max_syls && child_node.child_count > 0 {
                                next_exact.push(ns);
                            }
                        }
                    }
                } else {
                    range_buf.clear();
                    for (child_idx, child_node) in
                        dict.children_in_range(state.node_idx, edge.range_ids())
                    {
                        range_buf.push((child_idx, child_node.subtree_q8));
                    }
                    if range_buf.len() > fanout_cap {
                        range_buf.sort_unstable_by_key(|item| std::cmp::Reverse(item.1));
                        range_buf.truncate(fanout_cap);
                    }
                    for &(child_idx, q8) in &range_buf {
                        let child_node = dict.node(child_idx);
                        let mut new_syls = state.syls;
                        new_syls[depth] = child_node.syl_id;
                        let ns = WalkState {
                            completion: edge.kind == EdgeKind::Completion,
                            pos: edge.to,
                            node_idx: child_idx,
                            edge_penalty: new_penalty,
                            abbrev_count: new_abbrev,
                            fuzzy_count: new_fuzzy,
                            syl_count: new_syl_count,
                            seg_ends: new_segs,
                            syls: new_syls,
                        };
                        if child_node.has_tail() {
                            match_compressed_tail(
                                dict,
                                userdb,
                                graph,
                                start,
                                &ns,
                                &child_node,
                                0,
                                max_syls,
                                use_abbrev,
                                include_rare,
                                span_best,
                                root_matches.as_deref_mut(),
                            );
                        } else {
                            record_hit(
                                dict,
                                userdb,
                                start,
                                &ns,
                                include_rare,
                                span_best,
                                root_matches.as_deref_mut(),
                            );
                            if edge.to < n && depth + 1 < max_syls && child_node.child_count > 0 {
                                next_abbrev.push((ns, q8));
                            }
                        }
                    }
                }
            }
        }

        // 限制精确/模糊展开宽度，避免 7 组模糊音在长词上指数爆炸
        if next_exact.len() > MAX_EXACT_FRONTIER {
            next_exact.sort_unstable_by(|a, b| {
                b.edge_penalty
                    .partial_cmp(&a.edge_penalty)
                    .unwrap_or(Ordering::Equal)
            });
            next_exact.truncate(MAX_EXACT_FRONTIER);
        }

        if next_abbrev.len() > MAX_ABBREV_FRONTIER {
            next_abbrev.sort_unstable_by(|a, b| {
                let sa = a.0.edge_penalty + (a.1 as f32) * 0.087;
                let sb = b.0.edge_penalty + (b.1 as f32) * 0.087;
                sb.partial_cmp(&sa).unwrap_or(Ordering::Equal)
            });
            next_abbrev.truncate(MAX_ABBREV_FRONTIER);
        }

        frontier.clear();
        frontier.extend_from_slice(&next_exact);
        for (st, _) in &next_abbrev {
            frontier.push(*st);
        }
    }
}

/// 同步遍历内存 `UserTrie`，注入用户自造新词及被简拼束剪枝漏掉的高频个人词条。
#[allow(clippy::too_many_arguments)]
fn extract_user_spans_from(
    dict: &Dict,
    userdb: &UserDb,
    graph: &SyllableGraph,
    start: usize,
    max_syls: usize,
    use_abbrev: bool,
    span_best: &mut SpanPool,
    mut user_root_cands: Option<&mut Vec<UserRootCandidate>>,
) {
    let n = graph.interpreted_len;
    let mut frontier: Vec<WalkState> = vec![WalkState {
        completion: false,
        pos: start,
        node_idx: 0,
        edge_penalty: 0.0,
        abbrev_count: 0,
        fuzzy_count: 0,
        syl_count: 0,
        seg_ends: [0; MAX_SPAN_SYLS],
        syls: [0; MAX_SPAN_SYLS],
    }];
    let mut next_frontier: Vec<WalkState> = Vec::new();
    let now_tick = userdb.tick();

    for depth in 0..max_syls {
        if frontier.is_empty() {
            break;
        }
        next_frontier.clear();

        for state in &frontier {
            if state.pos >= n {
                continue;
            }
            for edge in &graph.edges[state.pos] {
                if edge.to > n {
                    continue;
                }
                if edge.kind == EdgeKind::Completion && (start != 0 || state.edge_penalty != 0.0) {
                    continue;
                }
                if edge.kind == EdgeKind::Abbrev && !use_abbrev {
                    continue;
                }
                let is_non_exact_kind = matches!(edge.kind, EdgeKind::Abbrev | EdgeKind::Prefix);
                if is_non_exact_kind && state.abbrev_count >= MAX_ABBREV_PER_WORD {
                    continue;
                }
                let is_fuzzy_kind = matches!(edge.kind, EdgeKind::Fuzzy | EdgeKind::Typo);
                if is_fuzzy_kind && state.fuzzy_count >= MAX_FUZZY_PER_WORD {
                    continue;
                }
                let new_penalty = state.edge_penalty + edge_penalty_for(graph, edge.kind);
                let new_abbrev = state.abbrev_count + u8::from(is_non_exact_kind);
                let new_fuzzy = state.fuzzy_count + u8::from(is_fuzzy_kind);
                let mut new_segs = state.seg_ends;
                new_segs[depth] = edge.to as u16;
                let new_syl_count = (depth + 1) as u8;

                if let Some(syl_id) = edge.exact_id() {
                    if let Some(cidx) = userdb.child_of(state.node_idx, syl_id) {
                        let mut new_syls = state.syls;
                        new_syls[depth] = syl_id;
                        let ns = WalkState {
                            completion: edge.kind == EdgeKind::Completion,
                            pos: edge.to,
                            node_idx: cidx,
                            edge_penalty: new_penalty,
                            abbrev_count: new_abbrev,
                            fuzzy_count: new_fuzzy,
                            syl_count: new_syl_count,
                            seg_ends: new_segs,
                            syls: new_syls,
                        };
                        record_user_hit(
                            dict,
                            userdb,
                            now_tick,
                            start,
                            &ns,
                            span_best,
                            user_root_cands.as_deref_mut(),
                        );
                        if edge.to < n
                            && depth + 1 < max_syls
                            && !userdb.node(cidx).children.is_empty()
                        {
                            next_frontier.push(ns);
                        }
                    }
                } else {
                    for &(syl_id, cidx) in
                        userdb.children_in_range(state.node_idx, edge.range_ids())
                    {
                        let mut new_syls = state.syls;
                        new_syls[depth] = syl_id;
                        let ns = WalkState {
                            completion: edge.kind == EdgeKind::Completion,
                            pos: edge.to,
                            node_idx: cidx,
                            edge_penalty: new_penalty,
                            abbrev_count: new_abbrev,
                            fuzzy_count: new_fuzzy,
                            syl_count: new_syl_count,
                            seg_ends: new_segs,
                            syls: new_syls,
                        };
                        record_user_hit(
                            dict,
                            userdb,
                            now_tick,
                            start,
                            &ns,
                            span_best,
                            user_root_cands.as_deref_mut(),
                        );
                        if edge.to < n
                            && depth + 1 < max_syls
                            && !userdb.node(cidx).children.is_empty()
                        {
                            next_frontier.push(ns);
                        }
                    }
                }
            }
        }

        if next_frontier.len() > MAX_ABBREV_FRONTIER {
            next_frontier.sort_unstable_by(|a, b| {
                b.edge_penalty
                    .partial_cmp(&a.edge_penalty)
                    .unwrap_or(Ordering::Equal)
            });
            next_frontier.truncate(MAX_ABBREV_FRONTIER);
        }
        std::mem::swap(&mut frontier, &mut next_frontier);
    }
}

fn record_user_hit(
    dict: &Dict,
    userdb: &UserDb,
    now_tick: u64,
    start: usize,
    state: &WalkState,
    span_best: &mut SpanPool,
    mut user_root_cands: Option<&mut Vec<UserRootCandidate>>,
) {
    let unode = userdb.node(state.node_idx);
    if unode.entries.is_empty() {
        return;
    }
    let sc = state.syl_count as usize;
    let syl_slice = &state.syls[..sc];
    let dict_node = dict.lookup_node(syl_slice);

    let (bucket, width) = span_best.bucket(state.pos);
    for ue in &unode.entries {
        if ue.deleted {
            continue;
        }
        // 与 `score_dict_entry` 使用同一套静态+个人融合权重公式，确保全词候选与 Viterbi 整句打分完全一致
        let score = if let Some(didx) = dict_node {
            if let Some(de) = dict.node_entries(didx).find(|e| e.text == ue.word) {
                if ue.effective_dee(now_tick) > 1e-6 {
                    let eff_w = ue.effective_weight(de.weight, sc, now_tick);
                    dict.word_log_prob(eff_w, false) + state.edge_penalty
                } else {
                    dict.word_log_prob(de.weight, de.is_rare()) + state.edge_penalty
                }
            } else {
                let eff_w = ue.effective_weight(0, sc, now_tick).max(1_000);
                dict.word_log_prob(eff_w, false) + state.edge_penalty
            }
        } else {
            let eff_w = ue.effective_weight(0, sc, now_tick).max(1_000);
            dict.word_log_prob(eff_w, false) + state.edge_penalty
        };

        if let Some(ref mut rc) = user_root_cands {
            rc.push(UserRootCandidate {
                completion: state.completion,
                end: state.pos,
                text: ue.word.clone(),
                score,
                syls: syl_slice.to_vec(),
            });
        }
        if !state.completion {
            upsert_span_word(bucket, width, start, &ue.word, score, state);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn match_compressed_tail(
    dict: &Dict,
    userdb: Option<&UserDb>,
    graph: &SyllableGraph,
    start: usize,
    state: &WalkState,
    leaf_node: &crate::dict::TrieNode,
    tail_idx: usize,
    max_syls: usize,
    use_abbrev: bool,
    include_rare: bool,
    span_best: &mut SpanPool,
    mut root_matches: Option<&mut Vec<RootNodeMatch>>,
) {
    let total_tail = leaf_node.tail_len as usize;
    if tail_idx >= total_tail {
        record_hit(
            dict,
            userdb,
            start,
            state,
            include_rare,
            span_best,
            root_matches,
        );
        return;
    }
    let n = graph.interpreted_len;
    let syl_depth = state.syl_count as usize;
    if state.pos >= n || syl_depth >= max_syls {
        return;
    }
    let want_syl = dict.tail_syl(leaf_node, tail_idx);
    for edge in &graph.edges[state.pos] {
        if edge.to > n {
            continue;
        }
        if edge.kind == EdgeKind::Abbrev && !use_abbrev {
            continue;
        }
        if edge.kind == EdgeKind::Completion && (start != 0 || state.edge_penalty != 0.0) {
            continue;
        }
        if want_syl < edge.syl_start || want_syl >= edge.syl_end {
            continue;
        }
        let is_non_exact_kind = matches!(edge.kind, EdgeKind::Abbrev | EdgeKind::Prefix);
        if is_non_exact_kind && state.abbrev_count >= MAX_ABBREV_PER_WORD {
            continue;
        }
        let is_fuzzy_kind = matches!(edge.kind, EdgeKind::Fuzzy | EdgeKind::Typo);
        if is_fuzzy_kind && state.fuzzy_count >= MAX_FUZZY_PER_WORD {
            continue;
        }
        let mut new_segs = state.seg_ends;
        new_segs[syl_depth] = edge.to as u16;
        let mut new_syls = state.syls;
        new_syls[syl_depth] = want_syl;
        let ns = WalkState {
            completion: edge.kind == EdgeKind::Completion,
            pos: edge.to,
            node_idx: state.node_idx,
            edge_penalty: state.edge_penalty + edge_penalty_for(graph, edge.kind),
            abbrev_count: state.abbrev_count + u8::from(is_non_exact_kind),
            fuzzy_count: state.fuzzy_count + u8::from(is_fuzzy_kind),
            syl_count: (syl_depth + 1) as u8,
            seg_ends: new_segs,
            syls: new_syls,
        };
        match_compressed_tail(
            dict,
            userdb,
            graph,
            start,
            &ns,
            leaf_node,
            tail_idx + 1,
            max_syls,
            use_abbrev,
            include_rare,
            span_best,
            root_matches.as_deref_mut(),
        );
    }
}

fn record_hit(
    dict: &Dict,
    userdb: Option<&UserDb>,
    start: usize,
    state: &WalkState,
    include_rare: bool,
    span_best: &mut SpanPool,
    root_matches: Option<&mut Vec<RootNodeMatch>>,
) {
    let node = dict.node(state.node_idx);
    if node.entry_count == 0 {
        return;
    }

    if let Some(rm) = root_matches {
        rm.push(RootNodeMatch {
            completion: state.completion,
            end: state.pos,
            node_idx: state.node_idx,
            edge_penalty: state.edge_penalty,
            syl_count: state.syl_count,
            syls: state.syls,
        });
    }

    // 已完整的音节只补充单个词条，不能改变既有整句的拼装和切分。
    if state.completion {
        return;
    }

    let syl_slice = &state.syls[..state.syl_count as usize];
    let (bucket, width) = span_best.bucket(state.pos);
    let mut inserted = 0usize;
    for entry in dict.node_entries(state.node_idx) {
        if entry.is_rare() && !include_rare {
            continue;
        }
        let Some(score) = score_dict_entry(
            dict,
            userdb,
            syl_slice,
            entry.text,
            entry.weight,
            entry.is_rare(),
            state.edge_penalty,
        ) else {
            continue;
        };
        if !upsert_span_word(bucket, width, start, entry.text, score, state)
            && userdb.is_none()
        {
            break;
        }
        inserted += 1;
        if inserted >= width {
            break;
        }
    }
}

fn upsert_span_word(
    bucket: &mut Vec<SpanWord>,
    width: usize,
    start: usize,
    text: &str,
    score: f32,
    state: &WalkState,
) -> bool {
    if let Some(existing) = bucket.iter_mut().find(|w| w.text == text) {
        if score > existing.score {
            existing.score = score;
            existing.seg_ends = state.seg_ends;
            existing.syls = state.syls;
            existing.seg_count = state.syl_count;
            return true;
        }
        return false;
    }
    if bucket.len() < width {
        bucket.push(SpanWord {
            start,
            text: text.to_string(),
            score,
            seg_ends: state.seg_ends,
            syls: state.syls,
            seg_count: state.syl_count,
        });
        return true;
    }
    if let Some((min_i, min_w)) = bucket
        .iter()
        .enumerate()
        .min_by(|a, b| a.1.score.partial_cmp(&b.1.score).unwrap_or(Ordering::Equal))
    {
        if score > min_w.score {
            bucket[min_i] = SpanWord {
                start,
                text: text.to_string(),
                score,
                seg_ends: state.seg_ends,
                syls: state.syls,
                seg_count: state.syl_count,
            };
            return true;
        }
    }
    false
}

/// 汉语高频虚词/代词/介词/语气助词单字集合（在整句 Viterbi 中天然独立成词，不施加孤立单字罚分）。
#[inline]
fn is_common_function_char(s: &str) -> bool {
    let mut chars = s.chars();
    let (Some(c), None) = (chars.next(), chars.next()) else {
        return false;
    };
    matches!(
        c,
        '的' | '了' | '地' | '得' | '着' | '过' | '在' | '是' | '有' | '不' | '没'
            | '也' | '就' | '都' | '和' | '与' | '及' | '或' | '给' | '把' | '被'
            | '让' | '向' | '从' | '到' | '对' | '为' | '于' | '而' | '但' | '却'
            | '又' | '再' | '还' | '很' | '太' | '更' | '最' | '真' | '我' | '你'
            | '他' | '她' | '它' | '这' | '那' | '哪' | '谁' | '吗' | '呢' | '吧'
            | '啊' | '呀' | '哦' | '嗯' | '一' | '二' | '三' | '四' | '五' | '六'
            | '七' | '八' | '九' | '十' | '个' | '去' | '来' | '上' | '下' | '中'
            | '大' | '小' | '多' | '少' | '好' | '说' | '看' | '用' | '写' | '做'
            | '想' | '要' | '能' | '会' | '可' | '请' | '帮'
    )
}

fn format_preedit(input: &str, segs: &[(usize, usize)], interpreted_len: usize) -> String {
    let mut out = String::with_capacity(input.len() + segs.len());
    for &(from, to) in segs {
        let slice = input[from..to].trim_matches('\'');
        if slice.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(slice);
    }
    if interpreted_len < input.len() {
        let tail = input[interpreted_len..].trim_start_matches('\'');
        if !tail.is_empty() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(tail);
        }
    }
    out
}

/// T9 九键预编辑格式化：按每个切分段实际键入的字符数精确截断音节（1 按键 = 1 字母），
/// 避免 1 位声母简拼或半截前缀被展开成完整多字母音节导致输入/退格时字母跳变或变长。
fn format_t9_preedit(
    input: &str,
    syls: &[SyllableId],
    segs: &[(usize, usize)],
    interpreted_len: usize,
) -> String {
    let mut out = String::with_capacity(input.len() + segs.len());
    for (&id, &(from, to)) in syls.iter().zip(segs.iter()) {
        let raw_seg = input[from..to].trim_matches('\'');
        if raw_seg.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        if raw_seg.bytes().all(|b| b.is_ascii_alphabetic()) {
            out.push_str(raw_seg);
            continue;
        }
        let typed_len = raw_seg.bytes().filter(|&b| b != b'\'').count();
        let syl = crate::syllable::syllable_str(id);
        let take = typed_len.min(syl.len());
        out.push_str(&syl[..take]);
    }
    if interpreted_len < input.len() {
        let tail = input[interpreted_len..].trim_start_matches('\'');
        if !tail.is_empty() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(tail);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::DictBuilder;
    use crate::dict::ENTRY_FLAG_RARE;
    use crate::syllable::{lookup_syllable, FuzzyConfig, SyllabifyOptions};

    fn sample_dict() -> Dict {
        let mut b = DictBuilder::new();
        let add = |b: &mut DictBuilder, py: &str, w: &str, weight: u32, flags: u8| {
            let syls: Vec<_> = py
                .split_whitespace()
                .map(|s| lookup_syllable(s).unwrap())
                .collect();
            b.add_entry(&syls, w, weight, flags);
        };
        add(&mut b, "ni", "你", 10_000_000, 0);
        add(&mut b, "de", "的", 2_000_000_000, 0); // 贴近真实 7.6B 词库总权重尺度
        add(&mut b, "ni", "拟", 10_000, 0);
        add(&mut b, "ni", "𠇍", 0, ENTRY_FLAG_RARE);
        add(&mut b, "hao", "好", 8_000_000, 0);
        add(&mut b, "hui", "会", 8_000_000, 0);
        add(&mut b, "nv", "女", 5_000_000, 0);
        add(&mut b, "hai", "孩", 4_000_000, 0);
        add(&mut b, "wo", "我", 15_000_000, 0);
        add(&mut b, "shi", "是", 20_000_000, 0);
        add(&mut b, "zhong", "中", 6_000_000, 0);
        add(&mut b, "guo", "国", 5_000_000, 0);
        add(&mut b, "ren", "人", 8_000_000, 0);
        add(&mut b, "xi", "西", 2_000_000, 0);
        add(&mut b, "an", "安", 2_000_000, 0);
        add(&mut b, "xian", "先", 3_000_000, 0);
        add(&mut b, "xian", "现", 2_500_000, 0);
        add(&mut b, "zong", "总", 2_000_000, 0);
        add(&mut b, "heng", "衡", 500_000, 0);
        add(&mut b, "shu", "输", 1_000_000, 0);
        add(&mut b, "ru", "入", 1_000_000, 0);
        add(&mut b, "fa", "法", 1_000_000, 0);
        // 词组（还原雾凇真实权重：女孩 500k > 你会 450k > 你好 332k）
        add(&mut b, "ni hao", "你好", 332_885, 0);
        add(&mut b, "ni hui", "你会", 449_705, 0);
        add(&mut b, "nv hai", "女孩", 500_470, 0);
        add(&mut b, "wo shi", "我是", 400_000, 0);
        add(&mut b, "zhong guo", "中国", 1_500_000, 0);
        add(&mut b, "zhong guo ren", "中国人", 600_000, 0);
        add(&mut b, "xi an", "西安", 800_000, 0);
        add(&mut b, "shu ru fa", "输入法", 500_000, 0);
        add(&mut b, "ren gong zhi neng", "人工智能", 700_000, 0);

        let (bytes, stats) = b.build_bytes();
        assert!(stats.compressed_tail_syls >= 2, "expected leaf-chain compression");
        Dict::from_bytes(bytes).unwrap()
    }

    #[test]
    fn decodes_phrase_sentence_ambiguity_abbrev_prefix_fuzzy_and_typo() {
        let dict = sample_dict();

        let g = SyllableGraph::build("nihao", SyllabifyOptions::default());
        let r = decode(&dict, &g, DecodeOptions::default());
        assert_eq!(r.preedit, "ni hao");
        assert_eq!(r.candidates[0].text, "你好");

        let g = SyllableGraph::build("woshizhongguoren", SyllabifyOptions::default());
        let r = decode(&dict, &g, DecodeOptions::default());
        assert_eq!(r.preedit, "wo shi zhong guo ren");
        assert_eq!(r.candidates[0].text, "我是中国人");

        let g = SyllableGraph::build("xian", SyllabifyOptions::default());
        let r = decode(&dict, &g, DecodeOptions::default());
        assert_eq!(r.candidates[0].text, "先");
        assert!(r.candidates.iter().any(|c| c.text == "西安"));

        let g = SyllableGraph::build("xi'an", SyllabifyOptions::default());
        let r = decode(&dict, &g, DecodeOptions::default());
        assert_eq!(r.candidates[0].text, "西安");

        let g = SyllableGraph::build("zgr", SyllabifyOptions::default());
        let r = decode(&dict, &g, DecodeOptions::default());
        assert_eq!(r.candidates[0].text, "中国人");

        let fuzzy = FuzzyConfig {
            zh_z: true,
            ..Default::default()
        };
        let g = SyllableGraph::build(
            "zongguo",
            SyllabifyOptions {
                fuzzy,
                ..Default::default()
            },
        );
        let r = decode(&dict, &g, DecodeOptions::default());
        assert_eq!(r.candidates[0].text, "中国");

        let g = SyllableGraph::build(
            "zohngguo",
            SyllabifyOptions {
                enable_typo: true,
                ..Default::default()
            },
        );
        let r = decode(&dict, &g, DecodeOptions::default());
        assert_eq!(r.candidates[0].text, "中国");

        let g = SyllableGraph::build("rengongzhineng", SyllabifyOptions::default());
        let r = decode(&dict, &g, DecodeOptions::default());
        assert_eq!(r.preedit, "ren gong zhi neng");
        assert_eq!(r.candidates[0].text, "人工智能");

        let g = SyllableGraph::build("rgzn", SyllabifyOptions::default());
        let r = decode(&dict, &g, DecodeOptions::default());
        assert_eq!(r.candidates[0].text, "人工智能");
    }

    #[test]
    fn userdb_boosts_abbrev_and_prefix_and_auto_phrases() {
        let dict = sample_dict();
        let mut udb = UserDb::new_memory();

        // 静态词典下 nh -> 女孩, nih -> 你会
        let g_nh = SyllableGraph::build("nh", SyllabifyOptions::default());
        assert_eq!(decode_with_user(&dict, Some(&udb), &g_nh, DecodeOptions::default()).candidates[0].text, "女孩");
        let g_nih = SyllableGraph::build("nih", SyllabifyOptions::default());
        assert_eq!(decode_with_user(&dict, Some(&udb), &g_nih, DecodeOptions::default()).candidates[0].text, "你会");

        // 提交 1 次「你好」后，nh 与 nih 都应立即把「你好」顶到 #1！
        let ni_hao = vec![lookup_syllable("ni").unwrap(), lookup_syllable("hao").unwrap()];
        udb.record_commit(&ni_hao, "你好");
        assert_eq!(decode_with_user(&dict, Some(&udb), &g_nh, DecodeOptions::default()).candidates[0].text, "你好");
        assert_eq!(decode_with_user(&dict, Some(&udb), &g_nih, DecodeOptions::default()).candidates[0].text, "你好");

        // 自造新词「衡输入法」（静态词典里无此整词）在简拼 hsrf 与全拼均应命中 #1
        udb.record_segments(&[
            (vec![lookup_syllable("heng").unwrap()], "衡".to_string()),
            (
                vec![
                    lookup_syllable("shu").unwrap(),
                    lookup_syllable("ru").unwrap(),
                    lookup_syllable("fa").unwrap(),
                ],
                "输入法".to_string(),
            ),
        ]);
        let g_hsrf = SyllableGraph::build("hsrf", SyllabifyOptions::default());
        assert_eq!(
            decode_with_user(&dict, Some(&udb), &g_hsrf, DecodeOptions::default()).candidates[0].text,
            "衡输入法"
        );
    }

    #[test]
    fn userdb_promotes_medium_and_low_freq_static_words_like_yishi() {
        let mut b = DictBuilder::new();
        let add = |b: &mut DictBuilder, py: &str, w: &str, weight: u32, flags: u8| {
            let syls: Vec<_> = py
                .split_whitespace()
                .map(|s| lookup_syllable(s).unwrap())
                .collect();
            b.add_entry(&syls, w, weight, flags);
        };
        // 贴近真实 7.6B 词典总权重尺度 + 还原 rime_ice 真实权重
        add(&mut b, "de", "的", 76_938_354, 0);
        add(&mut b, "le", "了", 2_000_000_000, 0);
        add(&mut b, "yi", "一", 35_278_860, 0);
        add(&mut b, "yi", "以", 6_523_162, 0);
        add(&mut b, "yi", "已", 3_720_796, 0);
        add(&mut b, "yi", "意", 3_668_831, 0);
        add(&mut b, "yi", "衣", 974_727, 0);
        add(&mut b, "yi", "医", 448_630, 0);
        add(&mut b, "shi", "是", 31_422_712, 0);
        add(&mut b, "shi", "时", 8_207_119, 0);
        add(&mut b, "shi", "师", 1_581_750, 0);
        add(&mut b, "wo", "我", 25_000_000, 0);
        add(&mut b, "zhao", "找", 5_000_000, 0);
        add(&mut b, "zhong guo", "中国", 1_500_000, 0);
        add(&mut b, "zhong guo", "忠国", 500, 0);
        // 还原 base.dict.yaml 中 yi shi 的前排词与第 24 位「医师」
        add(&mut b, "yi shi", "一是", 500_552, 0);
        add(&mut b, "yi shi", "意识", 500_520, 0);
        add(&mut b, "yi shi", "一时", 343_745, 0);
        add(&mut b, "yi shi", "已是", 255_555, 0);
        add(&mut b, "yi shi", "仪式", 239_870, 0);
        add(&mut b, "yi shi", "一事", 101_910, 0);
        add(&mut b, "yi shi", "医师", 8_630, 0);
        add(&mut b, "yi shi", "蚁狮", 3, 0);
        // 模拟 ext.dict.yaml 低权重词条（weight=100）
        add(&mut b, "a ba te", "阿巴特", 100, 0);

        let (bytes, _) = b.build_bytes();
        let dict = Dict::from_bytes(bytes).unwrap();
        let mut udb = UserDb::new_memory();

        let g_yishi = SyllableGraph::build("yishi", SyllabifyOptions::default());
        let before = decode_with_user(&dict, Some(&udb), &g_yishi, DecodeOptions::default());
        assert_eq!(before.candidates[0].text, "一是");
        let pos_before = before.candidates.iter().position(|c| c.text == "医师").unwrap();
        assert!(pos_before >= 6, "static rank of 医师 should start behind top words");

        // 选中 1 次「医师」后，下次输入 yishi 立即上浮到 #1；整句 wozhaoyishi 也同步识别出「我找医师」
        let yi_shi = vec![lookup_syllable("yi").unwrap(), lookup_syllable("shi").unwrap()];
        udb.record_commit(&yi_shi, "医师");
        let after = decode_with_user(&dict, Some(&udb), &g_yishi, DecodeOptions::default());
        assert_eq!(after.candidates[0].text, "医师");

        let g_sent = SyllableGraph::build("wozhaoyishi", SyllabifyOptions::default());
        let sent = decode_with_user(&dict, Some(&udb), &g_sent, DecodeOptions::default());
        assert_eq!(sent.candidates[0].text, "我找医师");

        // 若「意识」之前也选过 1 次，则「意识」仍排 #1，「医师」稳居 #2（前排可见）
        udb.record_commit(&yi_shi, "意识");
        let both = decode_with_user(&dict, Some(&udb), &g_yishi, DecodeOptions::default());
        assert_eq!(both.candidates[0].text, "意识");
        assert_eq!(both.candidates[1].text, "医师");

        // 极低权静态词「蚁狮 (3)」选 1 次也能直接冲进前排（#2~#3，不落回末尾）
        udb.record_commit(&yi_shi, "蚁狮");
        let rare_word = decode_with_user(&dict, Some(&udb), &g_yishi, DecodeOptions::default());
        let rare_pos = rare_word.candidates.iter().position(|c| c.text == "蚁狮").unwrap();
        assert!(rare_pos <= 2, "蚁狮 should reach top 3 after 1 selection, got #{rare_pos}");

        // 百万级热词「中国 (1.5M)」不会被单次选「忠国 (500)」顶掉 #1，但「忠国」会上浮到 #2
        let zhong_guo = vec![lookup_syllable("zhong").unwrap(), lookup_syllable("guo").unwrap()];
        udb.record_commit(&zhong_guo, "忠国");
        let g_zg = SyllableGraph::build("zhongguo", SyllabifyOptions::default());
        let zg = decode_with_user(&dict, Some(&udb), &g_zg, DecodeOptions::default());
        assert_eq!(zg.candidates[0].text, "中国");
        assert_eq!(zg.candidates[1].text, "忠国");

        // 单字提权：「医 (448k)」选 1 次后进入首页前 5，但不顶掉超高频虚词「一 (35M)」
        let yi = vec![lookup_syllable("yi").unwrap()];
        udb.record_commit(&yi, "医");
        let g_yi = SyllableGraph::build("yi", SyllabifyOptions::default());
        let yi_res = decode_with_user(&dict, Some(&udb), &g_yi, DecodeOptions::default());
        assert_eq!(yi_res.candidates[0].text, "一");
        let yi_pos = yi_res.candidates.iter().position(|c| c.text == "医").unwrap();
        assert!(yi_pos <= 4, "医 should rise into top 5 after 1 selection, got #{yi_pos}");
    }
}
