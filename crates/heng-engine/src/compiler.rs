//! 离线词典编译器：将雾凇拼音 `cn_dicts/*.dict.yaml` 直接编译为单文件 `.hdict`。
//!
//! 严格对齐 Rime 词典语义：
//! 1. 按 `rime_ice.dict.yaml` 的导入顺序加载（`8105` → `41448` → `base` → `ext` → `tencent` → `others`）；
//! 2. 相同 `(音节序列, 词条)` 重复出现时，**先出现者权重生效**；
//! 3. `41448` 大字表默认标记 `ENTRY_FLAG_RARE` 且权重为 0，排序自然殿后；
//! 4. `tencent` 等无注音词库使用 Rime 相同的 **5% 多音字阈值规则**（读音权重 ≥ 该字最高读音权重的 5% 才参与自动注音）。

use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::fxhash::{FxHashMap, FxHashSet};

use crate::dict::{
    bigram_key_hash, weight_to_q8, DictHeader, RawEntry, TrieNode, BIGRAM_BONUS_SCALE,
    ENTRY_FLAG_RARE, ENTRY_FLAG_TENCENT, HEADER_FLAG_BIGRAM, HEADER_FLAG_RARE,
    HEADER_FLAG_TENCENT, HEADER_SIZE, HDICT_VERSION, MAX_ENTRY_COUNT_PER_NODE, MAX_TAIL_LEN,
    NODE_SIZE, ROOT_SYL_ID,
};
use crate::syllable::{lookup_syllable, SyllableId};

#[derive(Debug, Clone)]
pub struct CompileOptions {
    /// 是否包含 `cn_dicts/tencent.dict.yaml`（98 万条 3 字及以上长词；关闭后体积减半，适合移动端）。
    pub include_tencent: bool,
    /// 是否包含 `cn_dicts/41448.dict.yaml` 生僻大字表。
    pub include_rare: bool,
    /// 自动注音时单个词最多保留的多音字组合数（防止多音长词组合爆炸）。
    pub max_polyphone_combos: usize,
    /// 单个词允许的最大音节数（超过则跳过）。
    pub max_word_syllables: usize,
}

impl Default for CompileOptions {
    fn default() -> Self {
        Self {
            include_tencent: true,
            include_rare: true,
            max_polyphone_combos: 8,
            max_word_syllables: 12,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct CompileStats {
    pub files_loaded: usize,
    pub raw_lines: usize,
    pub inserted_entries: usize,
    pub skipped_duplicates: usize,
    pub skipped_invalid: usize,
    pub unique_strings: usize,
    pub node_count: usize,
    pub compressed_tail_syls: usize,
    pub bigram_count: usize,
    pub total_weight: u64,
    pub output_bytes: usize,
    pub elapsed_ms: u128,
}

/// 紧凑连续字节串池 + 开放寻址去重表（零每词堆分配）。
struct StringPool {
    bytes: Vec<u8>,
    /// 槽位存 `(str_off, str_len)`，空槽位 `str_len == 0`
    buckets: Vec<(u32, u8)>,
    count: usize,
}

impl StringPool {
    fn with_capacity(cap_strings: usize, cap_bytes: usize) -> Self {
        let table_len = (cap_strings * 2).next_power_of_two().max(1024);
        Self {
            bytes: Vec::with_capacity(cap_bytes),
            buckets: vec![(0, 0); table_len],
            count: 0,
        }
    }

    #[inline]
    fn hash_bytes(s: &[u8]) -> u64 {
        // FNV-1a 64-bit，短 UTF-8 词串分布极佳
        let mut h: u64 = 0xcbf29ce484222325;
        for &b in s {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        h
    }

    fn grow(&mut self) {
        let new_len = self.buckets.len() * 2;
        let mask = new_len - 1;
        let mut new_buckets = vec![(0u32, 0u8); new_len];
        for &(off, len) in &self.buckets {
            if len == 0 {
                continue;
            }
            let slice = &self.bytes[off as usize..off as usize + len as usize];
            let mut slot = (Self::hash_bytes(slice) as usize) & mask;
            while new_buckets[slot].1 != 0 {
                slot = (slot + 1) & mask;
            }
            new_buckets[slot] = (off, len);
        }
        self.buckets = new_buckets;
    }

    /// 驻留一个非空 UTF-8 词串（最长 255 字节），返回 `(str_off, str_len)`。
    fn intern(&mut self, s: &str) -> Option<(u32, u8)> {
        let b = s.as_bytes();
        if b.is_empty() || b.len() > u8::MAX as usize {
            return None;
        }
        if (self.count + 1) * 10 >= self.buckets.len() * 7 {
            self.grow();
        }
        let mask = self.buckets.len() - 1;
        let mut slot = (Self::hash_bytes(b) as usize) & mask;
        loop {
            let (off, len) = self.buckets[slot];
            if len == 0 {
                let new_off = u32::try_from(self.bytes.len()).ok()?;
                let new_len = b.len() as u8;
                self.bytes.extend_from_slice(b);
                self.buckets[slot] = (new_off, new_len);
                self.count += 1;
                return Some((new_off, new_len));
            }
            if len as usize == b.len()
                && &self.bytes[off as usize..off as usize + len as usize] == b
            {
                return Some((off, len));
            }
            slot = (slot + 1) & mask;
        }
    }
}

#[derive(Default)]
struct BuildNode {
    syl_id: SyllableId,
    /// `(child_syl_id, child_build_node_idx)`
    children: Vec<(SyllableId, u32)>,
    entries: Vec<RawEntry>,
    /// 仅深度 1 节点（单音节字表，可能含上千生僻字）使用去重集合加速。
    dedup_set: Option<FxHashSet<(u32, u8)>>,
}

/// 增量词典构建器，既可从内存词条构造（便于单测），也可从雾凇 `rime-shared` 目录批量编译。
pub struct DictBuilder {
    pool: StringPool,
    nodes: Vec<BuildNode>,
    /// 供自动注音用的单字读音表（从 8105 与 41448 采集）
    primary_readings: FxHashMap<char, Vec<(SyllableId, u32)>>,
    rare_readings: FxHashMap<char, Vec<SyllableId>>,
    /// 经过 5% 阈值裁剪后的最终自动注音表（延迟构造）
    auto_encode_map: Option<FxHashMap<char, Vec<(SyllableId, u32)>>>,
    header_flags: u32,
    stats: CompileStats,
}

impl DictBuilder {
    pub fn new() -> Self {
        let mut nodes = Vec::with_capacity(65_536);
        nodes.push(BuildNode {
            syl_id: ROOT_SYL_ID,
            children: Vec::with_capacity(416),
            entries: Vec::new(),
            dedup_set: None,
        });
        Self {
            pool: StringPool::with_capacity(65_536, 1024 * 1024),
            nodes,
            primary_readings: FxHashMap::default(),
            rare_readings: FxHashMap::default(),
            auto_encode_map: None,
            header_flags: 0,
            stats: CompileStats::default(),
        }
    }

    /// 添加一条显式注音词条；若 `(syls, word)` 已存在则忽略（先出现者权重生效）。
    pub fn add_entry(
        &mut self,
        syls: &[SyllableId],
        word: &str,
        weight: u32,
        flags: u8,
    ) -> bool {
        if syls.is_empty() {
            self.stats.skipped_invalid += 1;
            return false;
        }
        let Some((str_off, str_len)) = self.pool.intern(word) else {
            self.stats.skipped_invalid += 1;
            return false;
        };

        let mut cur = 0usize;
        for (depth, &syl) in syls.iter().enumerate() {
            let next = match self.nodes[cur]
                .children
                .binary_search_by_key(&syl, |&(s, _)| s)
            {
                Ok(pos) => self.nodes[cur].children[pos].1 as usize,
                Err(ins_pos) => {
                    let new_idx = self.nodes.len() as u32;
                    let dedup_set = if depth == 0 {
                        Some(FxHashSet::default())
                    } else {
                        None
                    };
                    self.nodes.push(BuildNode {
                        syl_id: syl,
                        children: Vec::new(),
                        entries: Vec::new(),
                        dedup_set,
                    });
                    self.nodes[cur].children.insert(ins_pos, (syl, new_idx));
                    new_idx as usize
                }
            };
            cur = next;
        }

        let node = &mut self.nodes[cur];
        // 去重（先到先得）
        if let Some(ref mut set) = node.dedup_set {
            if !set.insert((str_off, str_len)) {
                self.stats.skipped_duplicates += 1;
                return false;
            }
        } else if node.entries.len() >= 32 {
            // 极少数高频双音节节点自动升级为 HashSet 去重
            let mut set = FxHashSet::default();
            for e in &node.entries {
                set.insert((e.str_off, e.str_len));
            }
            let inserted = set.insert((str_off, str_len));
            node.dedup_set = Some(set);
            if !inserted {
                self.stats.skipped_duplicates += 1;
                return false;
            }
        } else if node
            .entries
            .iter()
            .any(|e| e.str_off == str_off && e.str_len == str_len)
        {
            self.stats.skipped_duplicates += 1;
            return false;
        }

        // 单节点词条数上限 4095 (12 bit)
        if node.entries.len() >= MAX_ENTRY_COUNT_PER_NODE {
            self.stats.skipped_invalid += 1;
            return false;
        }

        node.entries.push(RawEntry {
            str_off,
            weight,
            str_len,
            flags,
        });
        self.stats.inserted_entries += 1;
        true
    }

    /// 登记单字读音（供后续无注音词库按 5% 规则自动注音）。
    fn record_char_reading(&mut self, word: &str, syl: SyllableId, weight: u32, is_rare: bool) {
        let mut chars = word.chars();
        let Some(ch) = chars.next() else { return };
        if chars.next().is_some() {
            return;
        }
        self.auto_encode_map = None;
        if is_rare {
            let list = self.rare_readings.entry(ch).or_default();
            if !list.contains(&syl) && list.len() < 4 {
                list.push(syl);
            }
        } else {
            let list = self.primary_readings.entry(ch).or_default();
            if let Some(existing) = list.iter_mut().find(|(s, _)| *s == syl) {
                if weight > existing.1 {
                    existing.1 = weight;
                }
            } else {
                list.push((syl, weight));
            }
        }
    }

    /// 按 Rime 5% 规则生成单字自动注音表。
    fn ensure_auto_encode_map(&mut self) {
        if self.auto_encode_map.is_some() {
            return;
        }
        let mut map: FxHashMap<char, Vec<(SyllableId, u32)>> =
            FxHashMap::with_capacity_and_hasher(self.primary_readings.len() + 4096, Default::default());

        for (&ch, readings) in &self.primary_readings {
            let max_w = readings.iter().map(|&(_, w)| w).max().unwrap_or(0);
            let mut kept: Vec<(SyllableId, u32)> = readings
                .iter()
                .copied()
                .filter(|&(_, w)| {
                    if max_w == 0 {
                        true
                    } else {
                        (w as u64) * 20 >= (max_w as u64)
                    }
                })
                .collect();
            kept.sort_unstable_by_key(|item| std::cmp::Reverse(item.1));
            kept.truncate(4);
            if !kept.is_empty() {
                map.insert(ch, kept);
            }
        }

        // 对 8105 未收录但 41448 收录的字提供兜底读音（最多保留前 2 个）
        for (&ch, readings) in &self.rare_readings {
            map.entry(ch).or_insert_with(|| {
                readings.iter().take(2).map(|&s| (s, 1)).collect()
            });
        }

        self.auto_encode_map = Some(map);
    }

    /// 对无注音词条进行自动注音并写入 Trie。
    pub fn add_unannotated_word(
        &mut self,
        word: &str,
        weight: u32,
        flags: u8,
        max_combos: usize,
        max_syls: usize,
    ) -> usize {
        let chars: Vec<char> = word.chars().collect();
        if chars.is_empty() || chars.len() > max_syls {
            self.stats.skipped_invalid += 1;
            return 0;
        }
        self.ensure_auto_encode_map();

        let map = self.auto_encode_map.as_ref().unwrap();
        // 收集每个字的可选读音
        let mut per_char: Vec<&[(SyllableId, u32)]> = Vec::with_capacity(chars.len());
        for &ch in &chars {
            let Some(list) = map.get(&ch) else {
                self.stats.skipped_invalid += 1;
                return 0;
            };
            per_char.push(list.as_slice());
        }

        // 用小规模 beam 扩展笛卡尔积，按读音对数权重和从高到低保留前 max_combos 组
        let mut combos: Vec<(Vec<SyllableId>, f64)> = vec![(Vec::with_capacity(chars.len()), 0.0)];
        for readings in per_char {
            if readings.len() == 1 {
                let (syl, w) = readings[0];
                let lw = ((w as f64) + 1.0).ln();
                for (seq, score) in &mut combos {
                    seq.push(syl);
                    *score += lw;
                }
            } else {
                let mut next = Vec::with_capacity((combos.len() * readings.len()).min(max_combos * 4));
                for (seq, score) in &combos {
                    for &(syl, w) in readings {
                        let mut nseq = seq.clone();
                        nseq.push(syl);
                        next.push((nseq, *score + ((w as f64) + 1.0).ln()));
                    }
                }
                if next.len() > max_combos {
                    next.sort_unstable_by(|a, b| {
                        b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal)
                    });
                    next.truncate(max_combos);
                }
                combos = next;
            }
        }

        let mut added = 0;
        for (seq, _) in combos {
            if self.add_entry(&seq, word, weight, flags) {
                added += 1;
            }
        }
        added
    }

    /// 加载单个 Rime `.dict.yaml` 文件。
    pub fn load_rime_yaml(
        &mut self,
        path: &Path,
        is_rare_table: bool,
        is_tencent_table: bool,
        record_char_table: bool,
        opts: &CompileOptions,
    ) -> io::Result<()> {
        let file = File::open(path)?;
        let reader = BufReader::with_capacity(256 * 1024, file);

        let mut in_header = false;
        let mut header_done = false;
        let mut in_columns = false;
        let mut columns: Vec<String> = Vec::new();
        let mut syl_buf: Vec<SyllableId> = Vec::with_capacity(16);

        for line_res in reader.lines() {
            let line = line_res?;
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
                if in_header {
                    if trimmed.starts_with("columns:") {
                        in_columns = true;
                    } else if in_columns {
                        if let Some(rest) = trimmed.strip_prefix('-') {
                            columns.push(rest.trim().to_string());
                        } else if !trimmed.is_empty() && !trimmed.starts_with('#') {
                            in_columns = false;
                        }
                    }
                    continue;
                }
                // 无 YAML header 的裸文本词表：直接当作正文处理
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                header_done = true;
            }

            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            self.stats.raw_lines += 1;

            let mut parts = line.split('\t');
            let Some(word) = parts.next().map(str::trim) else {
                continue;
            };
            if word.is_empty() {
                continue;
            }
            let col1 = parts.next().map(str::trim);
            let col2 = parts.next().map(str::trim);

            let has_code_col = if columns.is_empty() {
                true
            } else {
                columns.iter().any(|c| c == "code")
            };

            let flags = (if is_rare_table { ENTRY_FLAG_RARE } else { 0 })
                | (if is_tencent_table { ENTRY_FLAG_TENCENT } else { 0 });

            if !has_code_col {
                // `columns: [text, weight]`（例如 tencent.dict.yaml）
                let weight = col1
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap_or(100);
                self.add_unannotated_word(
                    word,
                    weight,
                    flags,
                    opts.max_polyphone_combos,
                    opts.max_word_syllables,
                );
                continue;
            }

            // 默认 `[text, code, weight]`，但也兼容无 code 列（如 others.dict.yaml 里的裸词或 `word\tweight`）
            let (code_opt, weight_opt) = match (col1, col2) {
                (Some(c1), Some(c2)) => (Some(c1), c2.parse::<u32>().ok()),
                (Some(c1), None) => {
                    if let Ok(w) = c1.parse::<u32>() {
                        (None, Some(w))
                    } else {
                        (Some(c1), None)
                    }
                }
                (None, _) => (None, None),
            };

            let default_weight = if is_rare_table { 0 } else { 100 };
            let weight = weight_opt.unwrap_or(default_weight);

            match code_opt {
                Some(code) if !code.is_empty() => {
                    syl_buf.clear();
                    let mut ok = true;
                    for tok in code.split_whitespace() {
                        if let Some(id) = lookup_syllable(tok) {
                            syl_buf.push(id);
                        } else {
                            ok = false;
                            break;
                        }
                    }
                    if !ok || syl_buf.is_empty() || syl_buf.len() > opts.max_word_syllables {
                        self.stats.skipped_invalid += 1;
                        continue;
                    }
                    if record_char_table && syl_buf.len() == 1 {
                        self.record_char_reading(word, syl_buf[0], weight, is_rare_table);
                    }
                    self.add_entry(&syl_buf, word, weight, flags);
                }
                _ => {
                    self.add_unannotated_word(
                        word,
                        weight,
                        flags,
                        opts.max_polyphone_combos,
                        opts.max_word_syllables,
                    );
                }
            }
        }

        if is_rare_table {
            self.header_flags |= HEADER_FLAG_RARE;
        }
        if is_tencent_table {
            self.header_flags |= HEADER_FLAG_TENCENT;
        }
        self.stats.files_loaded += 1;
        Ok(())
    }

    /// 铺平 Trie 并序列化为 `.hdict` 字节流（返回字节内容及编译统计）。
    pub fn build_bytes(mut self) -> (Vec<u8>, CompileStats) {
        let t0 = Instant::now();
        let node_count = self.nodes.len();

        // 1. 排序各节点词条（非生僻优先、权重降序、再按 str_off 确定性排序），并计算 total_weight
        let mut total_weight: u64 = 0;
        let mut total_entries: usize = 0;
        for node in &mut self.nodes {
            node.dedup_set = None;
            node.entries.sort_by(|a, b| {
                let a_rare = (a.flags & ENTRY_FLAG_RARE) != 0;
                let b_rare = (b.flags & ENTRY_FLAG_RARE) != 0;
                a_rare
                    .cmp(&b_rare)
                    .then_with(|| b.weight.cmp(&a.weight))
                    .then_with(|| a.str_off.cmp(&b.str_off))
            });
            for e in &node.entries {
                total_weight += e.weight as u64;
            }
            total_entries += node.entries.len();
        }

        // 2. 自底向上计算每个节点的 subtree_max_weight（子节点索引恒大于父节点，逆序即后序！）
        let mut subtree_max = vec![0u32; node_count];
        for idx in (0..node_count).rev() {
            let mut mx = self.nodes[idx]
                .entries
                .first()
                .map(|e| e.weight)
                .unwrap_or(0);
            for &(_, child_idx) in &self.nodes[idx].children {
                let cmx = subtree_max[child_idx as usize];
                if cmx > mx {
                    mx = cmx;
                }
            }
            subtree_max[idx] = mx;
        }

        // 3. BFS 铺平节点顺序，同时对纯单链叶子做 Radix 尾音节压缩：
        //    凡是无词条且仅 1 个子节点的链条，若终点是叶节点（child_count == 0），
        //    将整条链折叠进首个节点的 `tails` 尾音节切片中，消除冗余中间节点！
        enum BfsItem {
            Normal(u32),
            CollapsedLeaf {
                first_syl: SyllableId,
                leaf_bidx: u32,
                tail_off: u32,
                tail_len: u8,
            },
        }

        let mut bfs_order: Vec<BfsItem> = Vec::with_capacity(node_count / 2 + 1024);
        let mut flat_nodes: Vec<TrieNode> = Vec::with_capacity(node_count / 2 + 1024);
        let mut flat_tails: Vec<u16> = Vec::with_capacity(node_count / 2);
        let mut flat_entries: Vec<RawEntry> = Vec::with_capacity(total_entries);
        let mut tail_scratch: Vec<u16> = Vec::with_capacity(MAX_TAIL_LEN);

        bfs_order.push(BfsItem::Normal(0));
        let mut head = 0usize;
        while head < bfs_order.len() {
            match bfs_order[head] {
                BfsItem::Normal(bidx_u32) => {
                    head += 1;
                    let bidx = bidx_u32 as usize;
                    let child_start = bfs_order.len() as u32;
                    let child_count = self.nodes[bidx].children.len() as u16;
                    let children_snapshot: Vec<(SyllableId, u32)> =
                        self.nodes[bidx].children.clone();

                    for (first_syl, cidx) in children_snapshot {
                        // 检测是否构成指向叶节点的单链（根节点的第 1 层不压缩也可，但统一支持更简洁）
                        tail_scratch.clear();
                        let mut cur = cidx as usize;
                        while self.nodes[cur].entries.is_empty()
                            && self.nodes[cur].children.len() == 1
                            && tail_scratch.len() < MAX_TAIL_LEN
                        {
                            let (next_syl, next_idx) = self.nodes[cur].children[0];
                            tail_scratch.push(next_syl);
                            cur = next_idx as usize;
                        }
                        if !tail_scratch.is_empty() && self.nodes[cur].children.is_empty() {
                            let tail_off = flat_tails.len() as u32;
                            let tail_len = tail_scratch.len() as u8;
                            flat_tails.extend_from_slice(&tail_scratch);
                            bfs_order.push(BfsItem::CollapsedLeaf {
                                first_syl,
                                leaf_bidx: cur as u32,
                                tail_off,
                                tail_len,
                            });
                        } else {
                            bfs_order.push(BfsItem::Normal(cidx));
                        }
                    }

                    let node = &self.nodes[bidx];
                    let entry_start = flat_entries.len() as u32;
                    let entry_count = node.entries.len() as u16;
                    flat_entries.extend_from_slice(&node.entries);

                    flat_nodes.push(TrieNode {
                        syl_id: node.syl_id,
                        subtree_q8: weight_to_q8(subtree_max[bidx]),
                        child_or_tail_off: if child_count > 0 { child_start } else { 0 },
                        child_count,
                        tail_len: 0,
                        entry_start,
                        entry_count,
                    });
                }
                BfsItem::CollapsedLeaf {
                    first_syl,
                    leaf_bidx,
                    tail_off,
                    tail_len,
                } => {
                    head += 1;
                    let leaf = &self.nodes[leaf_bidx as usize];
                    let entry_start = flat_entries.len() as u32;
                    let entry_count = leaf.entries.len() as u16;
                    flat_entries.extend_from_slice(&leaf.entries);

                    flat_nodes.push(TrieNode {
                        syl_id: first_syl,
                        subtree_q8: weight_to_q8(subtree_max[leaf_bidx as usize]),
                        child_or_tail_off: tail_off,
                        child_count: 0,
                        tail_len,
                        entry_start,
                        entry_count,
                    });
                }
            }
        }

        debug_assert_eq!(flat_entries.len(), total_entries);

        // 4. 从词典多字短语（3..=6 字）中自动挖掘高频静态二元搭配（Bigram）
        let bigrams = self.extract_static_bigrams();
        if !bigrams.is_empty() {
            self.header_flags |= HEADER_FLAG_BIGRAM;
        }

        // 5. 组装二进制文件（.hdict v3）
        let nodes_off = HEADER_SIZE as u64;
        let tails_off = nodes_off + (flat_nodes.len() as u64) * (NODE_SIZE as u64);
        let entries_off = tails_off + (flat_tails.len() as u64) * 2;
        let strings_len = self.pool.bytes.len() as u32;
        let bigram_count = bigrams.len() as u32;

        let header = DictHeader {
            version: HDICT_VERSION,
            flags: self.header_flags,
            node_count: flat_nodes.len() as u32,
            entry_count: flat_entries.len() as u32,
            tails_len: flat_tails.len() as u32,
            strings_len,
            total_weight,
            nodes_off,
            tails_off,
            entries_off,
            bigram_count,
        };

        let bigrams_off = header.bigrams_off() as usize;
        let total_size = bigrams_off + bigrams.len() * 9;
        let mut out = Vec::with_capacity(total_size);
        out.extend_from_slice(&header.to_bytes());
        for n in &flat_nodes {
            out.extend_from_slice(&n.to_bytes());
        }
        for &t in &flat_tails {
            out.extend_from_slice(&t.to_le_bytes());
        }
        for e in &flat_entries {
            out.extend_from_slice(&e.to_bytes());
        }
        out.extend_from_slice(&self.pool.bytes);
        while out.len() < bigrams_off {
            out.push(0);
        }
        for &(hash, _) in &bigrams {
            out.extend_from_slice(&hash.to_le_bytes());
        }
        for &(_, q) in &bigrams {
            out.push(q);
        }

        self.stats.unique_strings = self.pool.count;
        self.stats.node_count = flat_nodes.len();
        self.stats.compressed_tail_syls = flat_tails.len();
        self.stats.bigram_count = bigrams.len();
        self.stats.total_weight = total_weight;
        self.stats.output_bytes = out.len();
        self.stats.elapsed_ms += t0.elapsed().as_millis();

        (out, self.stats)
    }

    /// 从当前已载入的多字词条（3..=6 字）中按阻尼 PMI 提取最多 25 万条静态二元搭配，
    /// 无需外部 `.gram` 文件即可大幅提升长句 Viterbi 消歧能力（如 `有点+慢`、`感觉+有点`）。
    fn extract_static_bigrams(&self) -> Vec<(u64, u8)> {
        const MAX_STATIC_BIGRAMS: usize = 250_000;
        let pool = &self.pool.bytes;

        // 1. 收集所有高频原子词（1..=4 字）的最大词频
        let mut word_max: FxHashMap<&str, u32> = FxHashMap::default();
        for node in &self.nodes {
            for e in &node.entries {
                if (e.flags & ENTRY_FLAG_RARE) != 0 || e.weight < 50 {
                    continue;
                }
                let start = e.str_off as usize;
                let end = start + e.str_len as usize;
                let Ok(s) = std::str::from_utf8(&pool[start..end]) else {
                    continue;
                };
                let ccnt = s.chars().count();
                if !(1..=4).contains(&ccnt) {
                    continue;
                }
                let slot = word_max.entry(s).or_insert(0);
                if e.weight > *slot {
                    *slot = e.weight;
                }
            }
        }
        if word_max.is_empty() {
            return Vec::new();
        }

        // 2. 扫描所有 3..=6 字有效短语，按词典原子词边界拆分为 (left, right) 累加共现权重
        // value = (sum_pair_weight, left_max_weight, right_max_weight)
        let mut pairs: FxHashMap<u64, (u64, u32, u32)> = FxHashMap::default();
        let mut char_pos = [0usize; 8];
        for node in &self.nodes {
            for e in &node.entries {
                if (e.flags & ENTRY_FLAG_RARE) != 0 || e.weight < 100 {
                    continue;
                }
                let start = e.str_off as usize;
                let end = start + e.str_len as usize;
                let Ok(s) = std::str::from_utf8(&pool[start..end]) else {
                    continue;
                };
                let mut ccnt = 0usize;
                for (bi, _) in s.char_indices() {
                    if ccnt < 7 {
                        char_pos[ccnt] = bi;
                    }
                    ccnt += 1;
                }
                if !(3..=6).contains(&ccnt) {
                    continue;
                }
                char_pos[ccnt] = s.len();

                let w = e.weight as u64;
                for (split, &byte_mid) in char_pos.iter().enumerate().take(ccnt).skip(1) {
                    let lc = split;
                    let rc = ccnt - split;
                    if lc > 4 || rc > 4 {
                        continue;
                    }
                    let left = &s[..byte_mid];
                    let right = &s[byte_mid..];
                    let (Some(&lw), Some(&rw)) = (word_max.get(left), word_max.get(right)) else {
                        continue;
                    };
                    let key = bigram_key_hash(left, right);
                    let entry = pairs.entry(key).or_insert((0, lw, rw));
                    entry.0 = entry.0.saturating_add(w);
                }
            }
        }

        // 3. 计算阻尼 PMI（避免低频项过早顶满上限，按连续得分保留最强的 25 万条搭配）
        let mut scored: Vec<(u64, u8, f32)> = Vec::with_capacity(pairs.len().min(MAX_STATIC_BIGRAMS));
        for (hash, (sum_w, lw, rw)) in pairs {
            let denom = ((lw as f64) + 20_000.0).sqrt() * ((rw as f64) + 20_000.0).sqrt();
            let ratio = (sum_w as f64) * 8_000.0 / denom;
            if ratio <= 1.15 {
                continue;
            }
            let pmi = ratio.ln();
            let rank = (pmi * (1.0 + (sum_w as f64).ln() * 0.15)) as f32;
            let bonus = (pmi * 0.36).clamp(0.15, 2.8) as f32;
            let q = (bonus / BIGRAM_BONUS_SCALE).round().clamp(1.0, 255.0) as u8;
            scored.push((hash, q, rank));
        }

        if scored.len() > MAX_STATIC_BIGRAMS {
            scored.sort_unstable_by(|a, b| {
                b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal)
            });
            scored.truncate(MAX_STATIC_BIGRAMS);
        }
        scored.sort_unstable_by_key(|&(h, _, _)| h);
        scored.into_iter().map(|(h, q, _)| (h, q)).collect()
    }
}

impl Default for DictBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// 解析出的单张词典表计划。
#[derive(Debug, Clone)]
pub struct DictTableSpec {
    pub path: PathBuf,
    pub is_rare: bool,
    pub is_tencent: bool,
    pub record_chars: bool,
    pub required: bool,
}

/// 解析 `rime_ice.dict.yaml` 中的 `import_tables:` 列表（忽略注释和空行）。
pub fn parse_import_tables(dict_yaml_path: &Path) -> Vec<String> {
    let Ok(text) = fs::read_to_string(dict_yaml_path) else {
        return Vec::new();
    };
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
        if t == "..." || line.starts_with('-') {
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

/// 按 `user_dir/rime_ice.dict.yaml` → `shared_dir/rime_ice.dict.yaml` → 默认 6 表顺序
/// 解析实际需要编译的全部词典文件（支持用户导入的行业词库包 `user/cn_dicts/*.dict.yaml`）。
pub fn resolve_dict_tables(
    rime_shared_dir: &Path,
    user_data_dir: Option<&Path>,
    opts: &CompileOptions,
) -> Vec<DictTableSpec> {
    let master_tables = user_data_dir
        .map(|u| u.join("rime_ice.dict.yaml"))
        .filter(|p| p.is_file())
        .map(|p| parse_import_tables(&p))
        .filter(|v| !v.is_empty())
        .or_else(|| {
            let p = rime_shared_dir.join("rime_ice.dict.yaml");
            p.is_file()
                .then(|| parse_import_tables(&p))
                .filter(|v| !v.is_empty())
        });

    let mut specs = Vec::new();
    if let Some(tables) = master_tables {
        for raw_name in tables {
            let rel = if raw_name.ends_with(".dict.yaml") {
                raw_name.clone()
            } else {
                format!("{raw_name}.dict.yaml")
            };
            let stem = Path::new(&raw_name)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&raw_name)
                .trim_end_matches(".dict.yaml");
            let is_rare = stem == "41448";
            let is_tencent = stem == "tencent";
            if (is_rare && !opts.include_rare) || (is_tencent && !opts.include_tencent) {
                continue;
            }
            let record_chars = stem == "8105" || stem == "41448";
            let required = stem == "8105" || stem == "base";

            // 用户目录覆盖版优先，其次共享目录
            let resolved = user_data_dir
                .map(|u| u.join(&rel))
                .filter(|p| p.is_file())
                .unwrap_or_else(|| rime_shared_dir.join(&rel));

            specs.push(DictTableSpec {
                path: resolved,
                is_rare,
                is_tencent,
                record_chars,
                required,
            });
        }
        if !specs.is_empty() {
            return specs;
        }
    }

    // 兜底：无 rime_ice.dict.yaml（例如最小单测目录）时按雾凇标准顺序加载
    let plan: &[(&str, bool, bool, bool, bool, bool)] = &[
        ("8105.dict.yaml", true, false, false, true, true),
        ("41448.dict.yaml", opts.include_rare, true, false, true, false),
        ("base.dict.yaml", true, false, false, false, true),
        ("ext.dict.yaml", true, false, false, false, false),
        ("tencent.dict.yaml", opts.include_tencent, false, true, false, false),
        ("others.dict.yaml", true, false, false, false, false),
    ];
    for &(fname, enabled, is_rare, is_tencent, record_chars, required) in plan {
        if !enabled {
            continue;
        }
        let path = user_data_dir
            .map(|u| u.join("cn_dicts").join(fname))
            .filter(|p| p.is_file())
            .unwrap_or_else(|| rime_shared_dir.join("cn_dicts").join(fname));
        specs.push(DictTableSpec {
            path,
            is_rare,
            is_tencent,
            record_chars,
            required,
        });
    }
    specs
}

/// 将 `rime-shared` 与可选 `user_data_dir`（含用户启用的行业词库包）一键编译为 `.hdict` 文件。
pub fn compile_rime_ice_with_user(
    rime_shared_dir: &Path,
    user_data_dir: Option<&Path>,
    output_path: &Path,
    opts: &CompileOptions,
) -> io::Result<CompileStats> {
    let t0 = Instant::now();
    let cn_dir = rime_shared_dir.join("cn_dicts");
    if !cn_dir.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("cn_dicts directory not found under {}", rime_shared_dir.display()),
        ));
    }

    let specs = resolve_dict_tables(rime_shared_dir, user_data_dir, opts);
    let mut builder = DictBuilder::new();

    for spec in &specs {
        if !spec.path.exists() {
            if spec.required {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("required dictionary not found: {}", spec.path.display()),
                ));
            }
            continue;
        }
        builder.load_rime_yaml(
            &spec.path,
            spec.is_rare,
            spec.is_tencent,
            spec.record_chars,
            opts,
        )?;
    }

    let (bytes, mut stats) = builder.build_bytes();
    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let tmp_path = output_path.with_extension("hdict.tmp");
    {
        let f = File::create(&tmp_path)?;
        let mut w = BufWriter::with_capacity(1024 * 1024, f);
        w.write_all(&bytes)?;
        w.flush()?;
    }
    fs::rename(&tmp_path, output_path)?;

    stats.elapsed_ms = t0.elapsed().as_millis();
    Ok(stats)
}

/// 将 `rime-shared` 目录下的雾凇 `cn_dicts` 一键编译为 `.hdict` 文件。
pub fn compile_rime_ice_dir(
    rime_shared_dir: &Path,
    output_path: &Path,
    opts: &CompileOptions,
) -> io::Result<CompileStats> {
    compile_rime_ice_with_user(rime_shared_dir, None, output_path, opts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dict::Dict;
    use crate::syllable::prefix_range;

    #[test]
    fn builder_dedups_with_first_seen_precedence_and_roundtrips() {
        let mut b = DictBuilder::new();
        let ni = lookup_syllable("ni").unwrap();
        let hao = lookup_syllable("hao").unwrap();
        let zhong = lookup_syllable("zhong").unwrap();
        let guo = lookup_syllable("guo").unwrap();

        assert!(b.add_entry(&[ni], "你", 5_000_000, 0));
        // 同音同字再次写入，应保留先出现的 5_000_000
        assert!(!b.add_entry(&[ni], "你", 10, ENTRY_FLAG_RARE));
        // 生僻字排在常规字后
        assert!(b.add_entry(&[ni], "𠇍", 0, ENTRY_FLAG_RARE));
        assert!(b.add_entry(&[ni], "拟", 10_000, 0));
        assert!(b.add_entry(&[ni, hao], "你好", 300_000, 0));
        assert!(b.add_entry(&[zhong, guo], "中国", 1_000_000, 0));

        let (bytes, stats) = b.build_bytes();
        assert_eq!(stats.inserted_entries, 5);
        assert_eq!(stats.skipped_duplicates, 1);

        let dict = Dict::from_bytes(bytes).unwrap();
        let ni_node = dict.lookup_node(&[ni]).unwrap();
        let entries: Vec<_> = dict.node_entries(ni_node).collect();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].text, "你");
        assert_eq!(entries[0].weight, 5_000_000);
        assert_eq!(entries[1].text, "拟");
        assert_eq!(entries[2].text, "𠇍");
        assert!(entries[2].is_rare());

        let nihao_node = dict.lookup_node(&[ni, hao]).unwrap();
        assert_eq!(dict.top_entry(nihao_node).unwrap().text, "你好");

        // 验证前缀区间查询 z* 可以直接命中被 Radix 压缩的叶链 zhong -> guo
        let z_range = prefix_range("z").unwrap();
        let z_children: Vec<_> = dict.children_in_range(0, z_range).collect();
        assert_eq!(z_children.len(), 1);
        assert_eq!(z_children[0].1.syl_id, zhong);
        assert!(z_children[0].1.has_tail());
        assert_eq!(dict.tail_syl(&z_children[0].1, 0), guo);
        let zg_node = dict.lookup_node(&[zhong, guo]).unwrap();
        assert_eq!(dict.top_entry(zg_node).unwrap().text, "中国");
    }

    #[test]
    fn polyphone_five_percent_rule_filters_minor_readings() {
        let mut b = DictBuilder::new();
        let de = lookup_syllable("de").unwrap();
        let di = lookup_syllable("di").unwrap();
        let chang = lookup_syllable("chang").unwrap();
        let zhang = lookup_syllable("zhang").unwrap();
        let ren = lookup_syllable("ren").unwrap();

        // 「的」de=10_000_000, di=100_000 (1% < 5%) → 只用 de 自动注音
        b.record_char_reading("的", de, 10_000_000, false);
        b.record_char_reading("的", di, 100_000, false);
        // 「长」chang=1_000_000, zhang=600_000 (60% >= 5%) → 两者均参与自动注音
        b.record_char_reading("长", chang, 1_000_000, false);
        b.record_char_reading("长", zhang, 600_000, false);
        b.record_char_reading("人", ren, 5_000_000, false);

        let added = b.add_unannotated_word("的人", 100, ENTRY_FLAG_TENCENT, 8, 12);
        assert_eq!(added, 1);
        let added2 = b.add_unannotated_word("长人", 100, ENTRY_FLAG_TENCENT, 8, 12);
        assert_eq!(added2, 2);

        let (bytes, _) = b.build_bytes();
        let dict = Dict::from_bytes(bytes).unwrap();
        assert!(dict.lookup_node(&[de, ren]).is_some());
        assert!(dict.lookup_node(&[di, ren]).is_none());
        assert!(dict.lookup_node(&[chang, ren]).is_some());
        assert!(dict.lookup_node(&[zhang, ren]).is_some());
    }

    #[test]
    fn compile_with_user_loads_enabled_user_dict_packs() {
        let root = std::env::temp_dir().join(format!(
            "heng_compiler_pack_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let shared = root.join("shared");
        let user = root.join("user");
        fs::create_dir_all(shared.join("cn_dicts")).unwrap();
        fs::create_dir_all(user.join("cn_dicts")).unwrap();

        fs::write(
            shared.join("cn_dicts/8105.dict.yaml"),
            "---\nname: 8105\n...\n衡\theng\t500000\n药\tyao\t400000\n方\tfang\t400000\n",
        )
        .unwrap();
        fs::write(
            shared.join("cn_dicts/base.dict.yaml"),
            "---\nname: base\n...\n药方\tyao fang\t10000\n",
        )
        .unwrap();
        // 用户目录启用自定义医学词库包（含无注音词条，测试自动注音 + 用户包加载）
        fs::write(
            user.join("rime_ice.dict.yaml"),
            "---\nname: rime_ice\nimport_tables:\n  - cn_dicts/8105\n  - cn_dicts/base\n  - cn_dicts/medical\n...\n",
        )
        .unwrap();
        fs::write(
            user.join("cn_dicts/medical.dict.yaml"),
            "---\nname: medical\n...\n衡药方\theng yao fang\t50000\n",
        )
        .unwrap();

        let out = root.join("rime_ice.hdict");
        let stats =
            compile_rime_ice_with_user(&shared, Some(&user), &out, &CompileOptions::default())
                .unwrap();
        assert!(stats.files_loaded >= 3);
        let dict = Dict::open(&out).unwrap();
        let syls = [
            lookup_syllable("heng").unwrap(),
            lookup_syllable("yao").unwrap(),
            lookup_syllable("fang").unwrap(),
        ];
        let node = dict.lookup_node(&syls).expect("user pack entry must exist");
        assert_eq!(dict.top_entry(node).unwrap().text, "衡药方");

        let _ = fs::remove_dir_all(&root);
    }
}
