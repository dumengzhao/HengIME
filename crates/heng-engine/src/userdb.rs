//! 阶段 2：纯 Rust 用户动态词库（UserDB），替代 librime 的 LevelDB。
//!
//! 核心能力：
//! 1. **实时调频**：指数衰减动态词频 `dee`（对齐 librime `d' = d * exp(-λ Δt) + 1`）+ 逻辑时钟 `tick`；
//! 2. **自动造词**：分段选词上屏时自动记录组合新词（2..=8 音节）与相邻词二元搭配（Bigram）；
//! 3. **删除/降权**：支持 `Ctrl+Delete` 写墓碑（`deleted = true`），屏蔽误选词或系统低质词；
//! 4. **双层持久化**：快速追加日志 `heng_userdb.wal`（单次上屏 < 20µs，崩溃安全）+ 定期压缩快照；
//! 5. **兼容 Rime `.userdb.txt` 同步格式**：可直接读取/合并/导出 `sync/<device>/rime_ice.userdb.txt`，
//!    与现有 `heng-core::sync` 云同步协议无缝互通。
//! 6. **内存音节前缀树 `UserTrie`**：解码时与静态 `.hdict` 同步遍历，确保简拼（`nh`）、半拼（`nih`）、
//!    模糊音与全拼都能立即享受个人调频与自造词！

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};

use crate::fxhash::FxHashMap;
use crate::shuangpin::InputScheme;
use crate::syllable::{lookup_syllable, syllable_str, SyllableId};

/// 衰减系数 λ（每 10,000 次提交权重衰减至 1/e，与 librime 接近）。
const DECAY_LAMBDA: f64 = 1e-4;
/// 自动造词允许的最大音节数。
const MAX_AUTO_PHRASE_SYLS: usize = 8;
/// WAL 累计超过此行数后自动压缩回快照文件。
const WAL_COMPACT_THRESHOLD: usize = 512;

/// 单条用户词条记录。
#[derive(Debug, Clone)]
pub struct UserEntry {
    pub word: String,
    /// 累计提交次数（`c=`）
    pub commits: u32,
    /// 指数衰减动态权重（`d=`）
    pub dee: f64,
    /// 最后更新时的逻辑时钟（`t=`）
    pub tick: u64,
    /// 墓碑标记：用户显式删除/降权（在 Rime `.userdb.txt` 中记为 `c=-1`）
    pub deleted: bool,
    /// 只读导入词库叠加层标记（来自 `sync/_shared/<other>.userdb.txt`）：
    /// 参与解码候选，但绝不导出回个人主词库，服务端删除文件后客户端可干净移除；
    /// 一旦用户真正选中上屏或删除，会提升为普通个人词条/墓碑。
    pub imported: bool,
}

impl UserEntry {
    /// 计算在当前全局逻辑时钟 `now_tick` 下的有效衰减权重。
    #[inline]
    pub fn effective_dee(&self, now_tick: u64) -> f64 {
        if self.deleted {
            return 0.0;
        }
        if self.imported {
            return self.dee.clamp(0.5, 4.0);
        }
        let dt = now_tick.saturating_sub(self.tick) as f64;
        self.dee * (-DECAY_LAMBDA * dt).exp()
    }

    /// 供解码器使用的对数概率加分（保留供单测与诊断观测）。
    #[inline]
    pub fn log_boost(&self, now_tick: u64) -> f32 {
        if self.deleted {
            return -20.0;
        }
        let d = self.effective_dee(now_tick);
        if d <= 0.0 {
            return 0.0;
        }
        (((1.0 + d).ln() * 1.65) as f32).min(4.8)
    }

    /// 融合静态词频与个人动态词频的有效权重（静态平滑倍增 + 加性个人先验质量）。
    ///
    /// 静态词典中首页高频词多在 `200k~600k`（如 `一是 500k`、`意识 500k`），而大量日常/专业词
    /// 权重仅 `100~30k`（如 `医师 8.6k`、`ext`/`tencent` 词条 `100`）。纯乘法单次 `×3` 根本无法
    /// 把中低频静态词顶入首页，却把不在静态词典的自造词直接赋 `550k` 顶到第一位。
    /// 统一为加性个人权重后：
    /// - 词组（`syl_count >= 2`）：单次选词叠加 `520k` 个人先验，使 `医师 (8.6k)` 等中低频词选过
    ///   1 次即立刻上浮到前列；同时不会一次压垮百万级热词（如 `中国 1.5M`），且与自造词曲线连续无断层；
    /// - 单字（`syl_count <= 1`）：单次选词叠加 `2.5M` 个人先验，可让 `医 (448k)`、`师 (1.58M)`
    ///   或生僻字立刻浮到首页，又不会单次顶掉 `的 (77M)`、`一 (35M)`、`是 (31M)` 等超高频虚词；
    /// - 随逻辑时钟按 `DECAY_LAMBDA` 指数衰减，长期不用会自然回落。
    #[inline]
    pub fn effective_weight(&self, static_weight: u32, syl_count: usize, now_tick: u64) -> u32 {
        if self.deleted {
            return 0;
        }
        let d = self.effective_dee(now_tick);
        if d <= 1e-6 {
            return static_weight;
        }
        let mult = (1.0 + 0.8 * d.ln_1p()).min(4.0);
        let personal_mass = if syl_count <= 1 {
            (2_500_000.0 * d.powf(0.85)).min(35_000_000.0)
        } else {
            (520_000.0 * d.powf(0.85)).min(40_000_000.0)
        };
        let eff = (static_weight as f64) * mult + personal_mass;
        eff.clamp(static_weight.max(1) as f64, 300_000_000.0).round() as u32
    }

    /// 用户自造新词（不在静态词典中）的等效基础权重。
    #[inline]
    pub fn virtual_weight(&self, now_tick: u64) -> u32 {
        if self.deleted {
            return 0;
        }
        self.effective_weight(0, 2, now_tick).max(1_000)
    }
}

/// 内存音节前缀树节点（供解码器与静态 `.hdict` 并行检索，支持全拼/简拼/半拼/模糊音）。
#[derive(Debug, Default, Clone)]
pub struct UserTrieNode {
    /// 按 `syl_id` 升序排列的子节点列表
    pub children: Vec<(SyllableId, u32)>,
    pub entries: Vec<UserEntry>,
    /// 子树最大 `commits`（用于剪枝）
    pub subtree_max_commits: u32,
}

#[derive(Debug, Clone)]
pub struct BigramEntry {
    pub count: u32,
    pub tick: u64,
}

impl BigramEntry {
    fn effective_count(&self, now: u64) -> f64 {
        self.count as f64 * (-DECAY_LAMBDA * now.saturating_sub(self.tick) as f64).exp()
    }
}

/// 跨次上屏的搭配只保留在本机，和可同步的分段搭配分开。
struct LocalPair {
    stats: BigramEntry,
    reading: Vec<SyllableId>,
}

/// 本机最后一次确认的拼音候选。保留真实读音以区分多音字和不同切分。
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct LastSelection {
    pub word: String,
    pub syls: Vec<SyllableId>,
}

/// 纯 Rust 用户动态词库。
pub struct UserDb {
    db_name: String,
    snapshot_path: Option<PathBuf>,
    wal_path: Option<PathBuf>,
    tick: u64,
    wal_ops: usize,
    nodes: Vec<UserTrieNode>,
    /// 简易二元搭配统计：`(前词, 后词) -> 频次与逻辑时钟`
    bigrams: FxHashMap<String, FxHashMap<String, BigramEntry>>,
    local_pairs: FxHashMap<String, FxHashMap<String, LocalPair>>,
    // 方案 → 实际键入的编码 → 最近选词。查询时可以直接借用输入串。
    selections: FxHashMap<InputScheme, FxHashMap<String, LastSelection>>,
}

impl UserDb {
    /// 创建纯内存用户词库（适用于单元测试）。
    pub fn new_memory() -> Self {
        Self {
            db_name: "rime_ice".to_string(),
            snapshot_path: None,
            wal_path: None,
            tick: 0,
            wal_ops: 0,
            nodes: vec![UserTrieNode::default()],
            bigrams: FxHashMap::default(),
            local_pairs: FxHashMap::default(),
            selections: FxHashMap::default(),
        }
    }

    /// 打开或创建落盘于 `user_dir` 下的用户词库（先读快照，再重放 WAL）。
    pub fn open(user_dir: &Path, db_name: &str) -> io::Result<Self> {
        fs::create_dir_all(user_dir)?;
        let snapshot_path = user_dir.join(format!("{db_name}.heng_userdb.txt"));
        let wal_path = user_dir.join(format!("{db_name}.heng_userdb.wal"));

        let mut db = Self {
            db_name: db_name.to_string(),
            snapshot_path: Some(snapshot_path.clone()),
            wal_path: Some(wal_path.clone()),
            ..Self::new_memory()
        };

        if snapshot_path.exists() {
            let _ = db.read_userdb_txt(&snapshot_path, true);
        }
        if wal_path.exists() {
            let _ = db.replay_wal(&wal_path);
        }
        // 首次切换到纯 Rust 引擎时，自动继承已有 Rime `.userdb.txt` / `sync/*/*.userdb.txt` 个人词频
        if !snapshot_path.exists() && !wal_path.exists() {
            let imported = db.migrate_legacy_rime_userdb(user_dir);
            if imported > 0 {
                let _ = db.flush();
            }
        }
        // 加载服务端导入的只读扩展词库叠加层（sync/_shared/<other>.userdb.txt）
        let _ = db.reload_imported_overlays(&user_dir.join("sync"));
        Ok(db)
    }

    /// 一次性扫描并导入 `user_dir/<db>.userdb.txt` 与 `user_dir/sync/*/<db>.userdb.txt` 中的 Rime 用户词频。
    pub fn migrate_legacy_rime_userdb(&mut self, user_dir: &Path) -> usize {
        let mut candidates: Vec<PathBuf> = Vec::new();
        let file_name = format!("{}.userdb.txt", self.db_name);
        let direct = user_dir.join(&file_name);
        if direct.is_file() {
            candidates.push(direct);
        }
        let sync_root = user_dir.join("sync");
        if let Ok(rd) = fs::read_dir(&sync_root) {
            let mut dirs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
            dirs.sort();
            for d in dirs {
                let f = d.join(&file_name);
                if f.is_file() {
                    candidates.push(f);
                }
            }
        }
        let mut total = 0usize;
        for path in candidates {
            if let Ok(n) = self.import_rime_userdb_txt(&path) {
                total += n;
            }
        }
        total
    }

    #[inline]
    pub fn tick(&self) -> u64 {
        self.tick
    }

    #[inline]
    pub fn db_name(&self) -> &str {
        &self.db_name
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.nodes.len() <= 1 && self.nodes[0].entries.is_empty()
    }

    /// 统计有效词条总数（不含墓碑）。
    pub fn entry_count(&self) -> usize {
        self.nodes
            .iter()
            .map(|n| n.entries.iter().filter(|e| !e.deleted).count())
            .sum()
    }

    // ---------- 音节前缀树查询接口（与 `Dict` 对称） ----------

    #[inline]
    pub fn node(&self, idx: u32) -> &UserTrieNode {
        &self.nodes[idx as usize]
    }

    #[inline]
    pub fn child_of(&self, parent_idx: u32, syl: SyllableId) -> Option<u32> {
        let children = &self.nodes[parent_idx as usize].children;
        children
            .binary_search_by_key(&syl, |&(s, _)| s)
            .ok()
            .map(|pos| children[pos].1)
    }

    /// 查找 `parent_idx` 下 `syl_id` 落在 `range` 内的全部子节点 `(syl_id, node_idx)`。
    pub fn children_in_range(
        &self,
        parent_idx: u32,
        range: Range<SyllableId>,
    ) -> &[(SyllableId, u32)] {
        if range.start >= range.end {
            return &[];
        }
        let children = &self.nodes[parent_idx as usize].children;
        let lo = children.partition_point(|&(s, _)| s < range.start);
        let hi = children[lo..].partition_point(|&(s, _)| s < range.end) + lo;
        &children[lo..hi]
    }

    /// 精确查询某音节序列的用户词条列表。
    pub fn lookup_entries(&self, syls: &[SyllableId]) -> &[UserEntry] {
        let mut cur = 0u32;
        for &s in syls {
            let Some(next) = self.child_of(cur, s) else {
                return &[];
            };
            cur = next;
        }
        &self.nodes[cur as usize].entries
    }

    /// 查询某音节序列 + 词文本的精确条目。
    pub fn get_entry(&self, syls: &[SyllableId], word: &str) -> Option<&UserEntry> {
        self.lookup_entries(syls).iter().find(|e| e.word == word)
    }

    pub(crate) fn last_selection(&self, scheme: InputScheme, code: &str) -> Option<&LastSelection> {
        let choice = self.selections.get(&scheme)?.get(code)?;
        if self
            .get_entry(&choice.syls, &choice.word)
            .is_some_and(|e| e.deleted)
        {
            return None;
        }
        Some(choice)
    }

    /// 只在确认上屏时调用。词频仍由 record_segments 统一更新，不重复计数。
    pub(crate) fn remember_selection(
        &mut self,
        scheme: InputScheme,
        code: &str,
        syls: &[SyllableId],
        word: &str,
    ) {
        if code.is_empty()
            || syls.is_empty()
            || word.is_empty()
            || code.contains(['\t', '\n', '\r'])
            || word.contains(['\t', '\n', '\r'])
        {
            return;
        }
        let choices = self.selections.entry(scheme).or_default();
        if choices
            .get(code)
            .is_some_and(|s| s.word == word && s.syls == syls)
        {
            return;
        }
        choices.insert(
            code.to_owned(),
            LastSelection {
                word: word.to_owned(),
                syls: syls.to_vec(),
            },
        );
        if let Some(path) = &self.wal_path {
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
                let _ = writeln!(
                    f,
                    "S\t{}\t{code}\t{}\t{word}",
                    scheme.schema_id(),
                    format_syls(syls)
                );
                self.wal_ops += 1;
            }
        }
        self.maybe_compact_wal();
    }

    fn restore_selection(&mut self, record: &str) {
        let mut parts = record.split('\t');
        let Some(scheme) = parts.next().and_then(InputScheme::from_schema_id) else {
            return;
        };
        let (Some(code), Some(reading), Some(word), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return;
        };
        let Some(syls) = reading
            .split_ascii_whitespace()
            .map(lookup_syllable)
            .collect::<Option<Vec<_>>>()
        else {
            return;
        };
        if !code.is_empty() && !word.is_empty() && !syls.is_empty() {
            self.selections.entry(scheme).or_default().insert(
                code.to_owned(),
                LastSelection {
                    word: word.to_owned(),
                    syls,
                },
            );
        }
    }

    fn forget_selection(&mut self, syls: &[SyllableId], word: &str) {
        for choices in self.selections.values_mut() {
            choices.retain(|_, s| s.word != word || s.syls != syls);
        }
        self.local_pairs.remove(word);
        self.local_pairs.retain(|_, words| {
            if words.get(word).is_some_and(|pair| pair.reading == syls) {
                words.remove(word);
            }
            !words.is_empty()
        });
    }

    /// 查询用户级二元搭配加分（用于 Viterbi 相邻词拼接）。
    #[inline]
    pub fn bigram_bonus(&self, prev_word: &str, next_word: &str) -> f32 {
        let shared = self.bigrams.get(prev_word).and_then(|m| m.get(next_word));
        let local = self
            .local_pairs
            .get(prev_word)
            .and_then(|m| m.get(next_word));
        let eff = shared.map_or(0.0, |bg| bg.effective_count(self.tick))
            + local.map_or(0.0, |pair| pair.stats.effective_count(self.tick));
        if eff <= 0.05 {
            return 0.0;
        }
        (((1.0 + eff).ln() * 1.1) as f32).min(2.5)
    }

    /// 跨次上屏不自动造整词，也不再增加词频或推进逻辑时钟。
    pub(crate) fn remember_next(&mut self, prev: &str, word: &str, syls: &[SyllableId]) {
        if prev.is_empty()
            || prev == word
            || word.is_empty()
            || !(1..=8).contains(&syls.len())
            || prev.contains(['\t', '\n', '\r'])
            || word.contains(['\t', '\n', '\r'])
        {
            return;
        }
        let count = self
            .local_pairs
            .get(prev)
            .and_then(|m| m.get(word))
            .map_or(1, |pair| pair.stats.count.saturating_add(1));
        self.insert_pair(prev, word, syls.to_vec(), count, self.tick);
        if let Some(path) = &self.wal_path {
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
                let _ = writeln!(
                    f,
                    "N\t{prev}\t{word}\t{count}\t{}\t{}",
                    self.tick,
                    format_syls(syls)
                );
                self.wal_ops += 1;
            }
        }
        self.maybe_compact_wal();
    }

    fn insert_pair(
        &mut self,
        prev: &str,
        word: &str,
        reading: Vec<SyllableId>,
        count: u32,
        tick: u64,
    ) {
        const MAX_FOLLOWERS: usize = 32;
        let words = self.local_pairs.entry(prev.to_owned()).or_default();
        words.insert(
            word.to_owned(),
            LocalPair {
                stats: BigramEntry { count, tick },
                reading,
            },
        );
        if words.len() > MAX_FOLLOWERS {
            let oldest = words
                .iter()
                .min_by_key(|(word, pair)| (pair.stats.tick, *word))
                .map(|(word, _)| word.clone())
                .unwrap();
            words.remove(&oldest);
        }
    }

    fn restore_pair(&mut self, record: &str) {
        let mut fields = record.split('\t');
        let (Some(prev), Some(word), Some(count), Some(tick), Some(code), None) = (
            fields.next(),
            fields.next(),
            fields.next().and_then(|s| s.parse().ok()),
            fields.next().and_then(|s| s.parse().ok()),
            fields.next(),
            fields.next(),
        ) else {
            return;
        };
        let Some(reading) = code
            .split_ascii_whitespace()
            .map(lookup_syllable)
            .collect::<Option<Vec<_>>>()
        else {
            return;
        };
        if !prev.is_empty() && !word.is_empty() && (1..=8).contains(&reading.len()) {
            self.insert_pair(prev, word, reading, count, tick);
        }
    }

    /// 高频搭配优先，其次是最近 128 次提交内的新搭配。
    pub(crate) fn predictions(&self, prev: &str) -> Vec<LastSelection> {
        let Some(words) = self.local_pairs.get(prev) else {
            return Vec::new();
        };
        let mut ranked: Vec<_> = words
            .iter()
            .filter_map(|(word, pair)| {
                let score = pair.stats.effective_count(self.tick);
                if (score < 1.5 && self.tick.saturating_sub(pair.stats.tick) > 128)
                    || self.get_entry(&pair.reading, word)?.deleted
                {
                    return None;
                }
                Some((score >= 1.5, score, pair.stats.tick, word, &pair.reading))
            })
            .collect();
        ranked.sort_unstable_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| if a.0 { b.1.total_cmp(&a.1) } else { b.2.cmp(&a.2) })
                .then(a.3.cmp(b.3))
        });
        ranked
            .into_iter()
            .take(10)
            .map(|(_, _, _, word, syls)| LastSelection {
                word: word.clone(),
                syls: syls.clone(),
            })
            .collect()
    }

    // ---------- 写入与学习 ----------

    /// 记录一次选词/整词上屏（递增逻辑时钟、更新衰减频次、写 WAL）。
    pub fn record_commit(&mut self, syls: &[SyllableId], word: &str) {
        if syls.is_empty() || word.is_empty() || syls.len() > 12 {
            return;
        }
        self.tick += 1;
        let now = self.tick;
        let entry = self.upsert_commit_in_mem(syls, word, now);
        self.append_wal_entry(syls, &entry);
        self.maybe_compact_wal();
    }

    /// 记录多段连续选词上屏：
    /// 1. 每段分别累计频次；
    /// 2. 相邻段记录 Bigram 搭配；
    /// 3. 若总音节数在 `2..=8` 之间，自动造出整条组合新词并写入词库！
    pub fn record_segments(&mut self, segments: &[(Vec<SyllableId>, String)]) {
        if segments.is_empty() {
            return;
        }
        if segments.len() == 1 {
            self.record_commit(&segments[0].0, &segments[0].1);
            return;
        }

        self.tick += 1;
        let now = self.tick;

        // 1. 各段单独调频
        for (syls, word) in segments {
            if !syls.is_empty() && !word.is_empty() && syls.len() <= 12 {
                let e = self.upsert_commit_in_mem(syls, word, now);
                self.append_wal_entry(syls, &e);
            }
        }

        // 2. 相邻段记录 Bigram
        for pair in segments.windows(2) {
            let prev = &pair[0].1;
            let next = &pair[1].1;
            if !prev.is_empty() && !next.is_empty() {
                let bg_count = {
                    let bg = self
                        .bigrams
                        .entry(prev.clone())
                        .or_default()
                        .entry(next.clone())
                        .or_insert(BigramEntry {
                            count: 0,
                            tick: now,
                        });
                    bg.count = bg.count.saturating_add(1);
                    bg.tick = now;
                    bg.count
                };
                self.append_wal_bigram(prev, next, bg_count, now);
            }
        }

        // 3. 自动造词（拼接全部片段）
        let total_syls: usize = segments.iter().map(|(s, _)| s.len()).sum();
        if (2..=MAX_AUTO_PHRASE_SYLS).contains(&total_syls) {
            let mut joined_syls = Vec::with_capacity(total_syls);
            let mut joined_word = String::new();
            for (syls, word) in segments {
                joined_syls.extend_from_slice(syls);
                joined_word.push_str(word);
            }
            if !joined_syls.is_empty() && !joined_word.is_empty() {
                let e = self.upsert_commit_in_mem(&joined_syls, &joined_word, now);
                self.append_wal_entry(&joined_syls, &e);
            }
        }

        self.maybe_compact_wal();
    }

    /// 显式删除/降权词条（对应 `Ctrl+Delete`）。
    pub fn delete_entry(&mut self, syls: &[SyllableId], word: &str) {
        if syls.is_empty() || word.is_empty() {
            return;
        }
        self.forget_selection(syls, word);
        self.tick += 1;
        let now = self.tick;
        let node_idx = self.ensure_node(syls);
        let node = &mut self.nodes[node_idx as usize];
        let entry = if let Some(existing) = node.entries.iter_mut().find(|e| e.word == word) {
            existing.deleted = true;
            existing.dee = 0.0;
            existing.tick = now;
            existing.imported = false;
            existing.clone()
        } else {
            let e = UserEntry {
                word: word.to_string(),
                commits: 0,
                dee: 0.0,
                tick: now,
                deleted: true,
                imported: false,
            };
            node.entries.push(e.clone());
            e
        };
        self.append_wal_entry(syls, &entry);
        self.maybe_compact_wal();
    }

    fn ensure_node(&mut self, syls: &[SyllableId]) -> u32 {
        let mut cur = 0u32;
        for &syl in syls {
            let next = match self.nodes[cur as usize]
                .children
                .binary_search_by_key(&syl, |&(s, _)| s)
            {
                Ok(pos) => self.nodes[cur as usize].children[pos].1,
                Err(ins) => {
                    let new_idx = self.nodes.len() as u32;
                    self.nodes.push(UserTrieNode::default());
                    self.nodes[cur as usize].children.insert(ins, (syl, new_idx));
                    new_idx
                }
            };
            cur = next;
        }
        cur
    }

    fn upsert_commit_in_mem(&mut self, syls: &[SyllableId], word: &str, now: u64) -> UserEntry {
        let mut path = Vec::with_capacity(syls.len() + 1);
        let mut cur = 0u32;
        path.push(cur);
        for &syl in syls {
            let next = match self.nodes[cur as usize]
                .children
                .binary_search_by_key(&syl, |&(s, _)| s)
            {
                Ok(pos) => self.nodes[cur as usize].children[pos].1,
                Err(ins) => {
                    let new_idx = self.nodes.len() as u32;
                    self.nodes.push(UserTrieNode::default());
                    self.nodes[cur as usize].children.insert(ins, (syl, new_idx));
                    new_idx
                }
            };
            cur = next;
            path.push(cur);
        }

        let node = &mut self.nodes[cur as usize];
        let result = if let Some(existing) = node.entries.iter_mut().find(|e| e.word == word) {
            if existing.imported {
                existing.imported = false;
                existing.commits = 1;
                existing.dee = 1.0;
                existing.tick = now;
                existing.deleted = false;
            } else {
                let dt = now.saturating_sub(existing.tick) as f64;
                let decayed = if existing.deleted {
                    0.0
                } else {
                    existing.dee * (-DECAY_LAMBDA * dt).exp()
                };
                existing.commits = existing.commits.saturating_add(1);
                existing.dee = decayed + 1.0;
                existing.tick = now;
                existing.deleted = false;
            }
            existing.clone()
        } else {
            let e = UserEntry {
                word: word.to_string(),
                commits: 1,
                dee: 1.0,
                tick: now,
                deleted: false,
                imported: false,
            };
            node.entries.push(e.clone());
            e
        };

        // 维护节点内部按动态权重降序，方便解码器快速取前 K 条
        node.entries.sort_by(|a, b| {
            a.deleted
                .cmp(&b.deleted)
                .then_with(|| {
                    b.effective_dee(now)
                        .partial_cmp(&a.effective_dee(now))
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| b.commits.cmp(&a.commits))
        });

        let commits = result.commits;
        for idx in path {
            let n = &mut self.nodes[idx as usize];
            if commits > n.subtree_max_commits {
                n.subtree_max_commits = commits;
            }
        }
        result
    }

    fn merge_entry_in_mem(&mut self, syls: &[SyllableId], incoming: UserEntry) {
        if !incoming.imported
            && incoming.deleted
            && (!self.selections.is_empty() || !self.local_pairs.is_empty())
            && self
                .get_entry(syls, &incoming.word)
                .is_none_or(|e| e.imported || incoming.tick >= e.tick)
        {
            self.forget_selection(syls, &incoming.word);
        }
        if !incoming.imported && incoming.tick > self.tick {
            self.tick = incoming.tick;
        }
        let mut path = Vec::with_capacity(syls.len() + 1);
        let mut cur = 0u32;
        path.push(cur);
        for &syl in syls {
            let next = match self.nodes[cur as usize]
                .children
                .binary_search_by_key(&syl, |&(s, _)| s)
            {
                Ok(pos) => self.nodes[cur as usize].children[pos].1,
                Err(ins) => {
                    let new_idx = self.nodes.len() as u32;
                    self.nodes.push(UserTrieNode::default());
                    self.nodes[cur as usize].children.insert(ins, (syl, new_idx));
                    new_idx
                }
            };
            cur = next;
            path.push(cur);
        }

        let node = &mut self.nodes[cur as usize];
        let keep_commits = if let Some(existing) =
            node.entries.iter_mut().find(|e| e.word == incoming.word)
        {
            if incoming.imported {
                // 只读导入词库绝不覆盖已有个人词条或个人删除墓碑
                if existing.imported {
                    existing.commits = existing.commits.max(incoming.commits);
                    existing.dee = existing.dee.max(incoming.dee);
                }
                existing.commits
            } else if existing.imported {
                // 个人词条（或墓碑）始终优胜于只读导入层
                *existing = incoming;
                existing.commits
            } else {
                // 按逻辑时钟取较新，同时保留更高的 commits（对齐 Rime userdb 合并语义）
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
                existing.commits
            }
        } else {
            let c = incoming.commits;
            node.entries.push(incoming);
            c
        };

        let now = self.tick;
        node.entries.sort_by(|a, b| {
            a.deleted.cmp(&b.deleted).then_with(|| {
                b.effective_dee(now)
                    .partial_cmp(&a.effective_dee(now))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
        });

        for idx in path {
            let n = &mut self.nodes[idx as usize];
            if keep_commits > n.subtree_max_commits {
                n.subtree_max_commits = keep_commits;
            }
        }
    }

    // ---------- 持久化：WAL + Rime `.userdb.txt` 快照 ----------

    fn append_wal_entry(&mut self, syls: &[SyllableId], e: &UserEntry) {
        let Some(ref path) = self.wal_path else {
            return;
        };
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
            let code = format_syls(syls);
            let c_val: i64 = if e.deleted { -1 } else { e.commits as i64 };
            let _ = writeln!(f, "E\t{code}\t{}\tc={c_val} d={:.6} t={}", e.word, e.dee, e.tick);
            self.wal_ops += 1;
        }
    }

    fn append_wal_bigram(&mut self, prev: &str, next: &str, count: u32, tick: u64) {
        let Some(ref path) = self.wal_path else {
            return;
        };
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "B\t{prev}\t{next}\t{count}\t{tick}");
            self.wal_ops += 1;
        }
    }

    fn maybe_compact_wal(&mut self) {
        if self.wal_ops >= WAL_COMPACT_THRESHOLD {
            let _ = self.flush();
        }
    }

    fn replay_wal(&mut self, path: &Path) -> io::Result<()> {
        let f = File::open(path)?;
        let reader = BufReader::new(f);
        for line in reader.lines().map_while(Result::ok) {
            let line = line.trim_end_matches(&['\r', '\n'][..]);
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(rest) = line.strip_prefix("N\t") {
                self.restore_pair(rest);
            } else if let Some(rest) = line.strip_prefix("S\t") {
                self.restore_selection(rest);
            } else if let Some(rest) = line.strip_prefix("E\t") {
                if let Some((syls, entry)) = parse_rime_userdb_line(rest) {
                    self.merge_entry_in_mem(&syls, entry);
                }
            } else if let Some(rest) = line.strip_prefix("B\t") {
                let mut it = rest.split('\t');
                if let (Some(p), Some(n), Some(c), Some(t)) =
                    (it.next(), it.next(), it.next(), it.next())
                {
                    if let (Ok(count), Ok(tick)) = (c.parse::<u32>(), t.parse::<u64>()) {
                        if tick > self.tick {
                            self.tick = tick;
                        }
                        let bg = self
                            .bigrams
                            .entry(p.to_owned())
                            .or_default()
                            .entry(n.to_owned())
                            .or_insert(BigramEntry { count: 0, tick: 0 });
                        if tick >= bg.tick {
                            bg.count = bg.count.max(count);
                            bg.tick = tick;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// 原子刷盘快照并清空 WAL。
    pub fn flush(&mut self) -> io::Result<()> {
        let Some(ref snap) = self.snapshot_path else {
            return Ok(());
        };
        self.write_userdb_txt(snap, true)?;
        if let Some(ref wal) = self.wal_path {
            let _ = fs::remove_file(wal);
        }
        self.wal_ops = 0;
        Ok(())
    }

    /// 导出标准 Rime `.userdb.txt` 格式（可用于本机快照，也可直接写入 `sync/<id>/rime_ice.userdb.txt` 跨端同步）。
    pub fn export_rime_userdb_txt(&self, out_path: &Path) -> io::Result<()> {
        self.write_userdb_txt(out_path, false)
    }

    fn write_userdb_txt(&self, out_path: &Path, local_snapshot: bool) -> io::Result<()> {
        if let Some(parent) = out_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let tmp = out_path.with_extension("userdb.tmp");
        {
            let f = File::create(&tmp)?;
            let mut w = BufWriter::with_capacity(64 * 1024, f);
            writeln!(w, "# Rime user dictionary")?;
            writeln!(w, "#@/db_name\t{}", self.db_name)?;
            writeln!(w, "#@/db_type\tuserdb")?;
            writeln!(w, "#@/rime_version\theng-engine-0.1.0")?;
            writeln!(w, "#@/tick\t{}", self.tick)?;

            let mut syl_stack = Vec::with_capacity(12);
            self.write_subtree_txt(0, &mut syl_stack, &mut w)?;

            // 将 Bigram 以注释扩展行保存（librime 解析器忽略 `#` 开头行，保持 100% 向前兼容）
            for (prev, words) in &self.bigrams {
                for (next, bg) in words {
                    writeln!(w, "#@heng_bg\t{prev}\t{next}\t{}\t{}", bg.count, bg.tick)?;
                }
            }
            // 原始输入编码只写本地快照，不随 Rime 词频导出或上传。
            if local_snapshot {
                for (prev, words) in &self.local_pairs {
                    for (word, pair) in words {
                        writeln!(
                            w,
                            "#@heng_next\t{prev}\t{word}\t{}\t{}\t{}",
                            pair.stats.count,
                            pair.stats.tick,
                            format_syls(&pair.reading)
                        )?;
                    }
                }
                for (scheme, choices) in &self.selections {
                    for (code, choice) in choices {
                        writeln!(
                            w,
                            "#@heng_last\t{}\t{code}\t{}\t{}",
                            scheme.schema_id(),
                            format_syls(&choice.syls),
                            choice.word
                        )?;
                    }
                }
            }
            w.flush()?;
        }
        fs::rename(&tmp, out_path)?;
        Ok(())
    }

    fn write_subtree_txt<W: Write>(
        &self,
        node_idx: u32,
        syl_stack: &mut Vec<SyllableId>,
        w: &mut W,
    ) -> io::Result<()> {
        let node = &self.nodes[node_idx as usize];
        if !syl_stack.is_empty() && !node.entries.is_empty() {
            let code = format_syls(syl_stack);
            for e in &node.entries {
                if e.imported {
                    continue;
                }
                let c_val: i64 = if e.deleted { -1 } else { e.commits as i64 };
                // Rime 标准 `.userdb.txt` 习惯在编码列尾带一个空格
                writeln!(
                    w,
                    "{code} \t{}\tc={c_val} d={:.6} t={}",
                    e.word, e.dee, e.tick
                )?;
            }
        }
        for &(syl, cidx) in &node.children {
            syl_stack.push(syl);
            self.write_subtree_txt(cidx, syl_stack, w)?;
            syl_stack.pop();
        }
        Ok(())
    }

    /// 导入并合并一个标准 Rime `.userdb.txt` 文件（支持词条级 LWW 合并 + `#@heng_bg` 二元扩展）。
    pub fn import_rime_userdb_txt(&mut self, path: &Path) -> io::Result<usize> {
        self.read_userdb_txt(path, false)
    }

    fn read_userdb_txt(&mut self, path: &Path, local_snapshot: bool) -> io::Result<usize> {
        let f = File::open(path)?;
        let reader = BufReader::new(f);
        let mut merged = 0usize;

        for line in reader.lines().map_while(Result::ok) {
            let line = line.trim_end_matches(&['\r', '\n'][..]);
            if line.is_empty() {
                continue;
            }
            if let Some(rest) = line.strip_prefix("#@heng_next\t") {
                if local_snapshot {
                    self.restore_pair(rest);
                }
                continue;
            }
            if let Some(rest) = line.strip_prefix("#@heng_last\t") {
                if local_snapshot {
                    self.restore_selection(rest);
                }
                continue;
            }
            if let Some(rest) = line.strip_prefix("#@/tick\t") {
                if let Ok(t) = rest.trim().parse::<u64>() {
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
                        let bg = self
                            .bigrams
                            .entry(p.to_owned())
                            .or_default()
                            .entry(n.to_owned())
                            .or_insert(BigramEntry { count: 0, tick: 0 });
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
            if let Some((syls, entry)) = parse_rime_userdb_line(line) {
                self.merge_entry_in_mem(&syls, entry);
                merged += 1;
            }
        }
        Ok(merged)
    }

    /// 重载 `sync/_shared/` 下除主词库（`<db_name>.userdb.txt`）以外的只读导入词库叠加层。
    /// 先清除旧叠加层，再重新扫描当前存在的文件——服务端删除某份导入词库后，客户端立刻干净移除。
    pub fn reload_imported_overlays(&mut self, sync_root: &Path) -> io::Result<usize> {
        for node in &mut self.nodes {
            node.entries.retain(|e| !e.imported);
        }
        self.recompute_subtree_max_commits(0);

        let shared_dir = sync_root.join("_shared");
        if !shared_dir.is_dir() {
            return Ok(0);
        }
        let primary_name = format!("{}.userdb.txt", self.db_name);
        let mut files: Vec<PathBuf> = fs::read_dir(&shared_dir)?
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.ends_with(".userdb.txt") && n != primary_name)
            })
            .collect();
        files.sort();

        let mut loaded = 0usize;
        for path in files {
            let Ok(f) = File::open(&path) else { continue };
            let reader = BufReader::new(f);
            for line in reader.lines().map_while(Result::ok) {
                let line = line.trim_end_matches(&['\r', '\n'][..]);
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                if let Some((syls, mut entry)) = parse_rime_userdb_line(line) {
                    if entry.deleted {
                        continue;
                    }
                    entry.imported = true;
                    entry.commits = entry.commits.max(1);
                    self.merge_entry_in_mem(&syls, entry);
                    loaded += 1;
                }
            }
        }
        Ok(loaded)
    }

    fn recompute_subtree_max_commits(&mut self, node_idx: u32) -> u32 {
        let children: Vec<u32> = self.nodes[node_idx as usize]
            .children
            .iter()
            .map(|&(_, c)| c)
            .collect();
        let mut max_c = self.nodes[node_idx as usize]
            .entries
            .iter()
            .filter(|e| !e.deleted)
            .map(|e| e.commits)
            .max()
            .unwrap_or(0);
        for c in children {
            let child_max = self.recompute_subtree_max_commits(c);
            if child_max > max_c {
                max_c = child_max;
            }
        }
        self.nodes[node_idx as usize].subtree_max_commits = max_c;
        max_c
    }

    /// 扫描 Rime `sync/` 目录合并所有设备的 `*.userdb.txt`，再把合并结果导出到本机设备目录，
    /// 并重载 `sync/_shared/` 下除主词库之外的只读导入词库叠加层。
    /// 完全对齐 `core/src/sync.rs` 的「合并 + 导出」契约！
    pub fn sync_with_dir(&mut self, sync_root: &Path, self_id: &str) -> io::Result<usize> {
        let mut merged_total = 0usize;
        if sync_root.is_dir() {
            for ent in fs::read_dir(sync_root)?.flatten() {
                let p = ent.path();
                if !p.is_dir() {
                    continue;
                }
                let candidate = p.join(format!("{}.userdb.txt", self.db_name));
                if candidate.is_file() {
                    merged_total += self.import_rime_userdb_txt(&candidate).unwrap_or(0);
                }
            }
        }
        let self_dir = sync_root.join(self_id);
        fs::create_dir_all(&self_dir)?;
        let export_path = self_dir.join(format!("{}.userdb.txt", self.db_name));
        self.export_rime_userdb_txt(&export_path)?;
        let _ = self.flush();
        let _ = self.reload_imported_overlays(sync_root);
        Ok(merged_total)
    }
}

fn format_syls(syls: &[SyllableId]) -> String {
    let mut out = String::with_capacity(syls.len() * 5);
    for (i, &s) in syls.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(syllable_str(s));
    }
    out
}

fn parse_rime_userdb_line(line: &str) -> Option<(Vec<SyllableId>, UserEntry)> {
    let mut parts = line.split('\t');
    let code_str = parts.next()?.trim();
    let word = parts.next()?.trim();
    let meta = parts.next().unwrap_or("").trim();
    if code_str.is_empty() || word.is_empty() {
        return None;
    }

    let mut syls = Vec::new();
    for tok in code_str.split_whitespace() {
        let id = lookup_syllable(tok)?;
        syls.push(id);
    }
    if syls.is_empty() {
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
                dee = f;
            }
        } else if let Some(v) = kv.strip_prefix("t=") {
            if let Ok(t) = v.parse::<u64>() {
                tick = t;
            }
        }
    }

    let deleted = commits < 0;
    Some((
        syls,
        UserEntry {
            word: word.to_string(),
            commits: if deleted { 0 } else { commits as u32 },
            dee: if deleted { 0.0 } else { dee.max(0.0) },
            tick,
            deleted,
            imported: false,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn syls(s: &str) -> Vec<SyllableId> {
        s.split_whitespace()
            .map(|t| lookup_syllable(t).unwrap())
            .collect()
    }

    #[test]
    fn commit_learning_auto_phrase_and_delete() {
        let mut db = UserDb::new_memory();
        db.record_commit(&syls("ni hao"), "你好");
        let e = db.get_entry(&syls("ni hao"), "你好").unwrap();
        assert_eq!(e.commits, 1);
        assert!(e.log_boost(db.tick()) > 1.0);

        // 分段选词自动造词 + 记录 bigram
        db.record_segments(&[
            (syls("heng"), "衡".to_string()),
            (syls("shu ru fa"), "输入法".to_string()),
        ]);
        let coined = db
            .get_entry(&syls("heng shu ru fa"), "衡输入法")
            .expect("auto phrase should be created");
        assert_eq!(coined.commits, 1);
        assert!(db.bigram_bonus("衡", "输入法") > 0.5);

        // 删除墓碑生效
        db.delete_entry(&syls("heng shu ru fa"), "衡输入法");
        let del = db.get_entry(&syls("heng shu ru fa"), "衡输入法").unwrap();
        assert!(del.deleted);
        assert!(del.log_boost(db.tick()) < -10.0);
    }

    #[test]
    fn wal_persistence_and_rime_sync_merge_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "heng_userdb_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        {
            let mut db = UserDb::open(&dir, "rime_ice").unwrap();
            db.record_commit(&syls("ni hao"), "你好");
            db.record_commit(&syls("ni hao"), "你好");
            db.record_segments(&[
                (syls("wo"), "我".to_string()),
                (syls("ai"), "爱".to_string()),
            ]);
            // 不调用 flush，测试重启后 WAL 重放恢复
        }

        let mut db2 = UserDb::open(&dir, "rime_ice").unwrap();
        assert_eq!(db2.get_entry(&syls("ni hao"), "你好").unwrap().commits, 2);
        assert!(db2.get_entry(&syls("wo ai"), "我爱").is_some());
        assert!(db2.bigram_bonus("我", "爱") > 0.5);

        // 模拟另一台设备的 Rime `.userdb.txt` 快照合并
        let sync_dir = dir.join("sync");
        let other_dir = sync_dir.join("other-mac");
        fs::create_dir_all(&other_dir).unwrap();
        fs::write(
            other_dir.join("rime_ice.userdb.txt"),
            "# Rime user dictionary\n#@/db_name\trime_ice\n#@/tick\t99\nzhong guo \t中国\tc=7 d=6.5 t=99\n",
        )
        .unwrap();

        let merged = db2.sync_with_dir(&sync_dir, "this-mac").unwrap();
        assert!(merged >= 1);
        assert_eq!(db2.get_entry(&syls("zhong guo"), "中国").unwrap().commits, 7);
        assert!(sync_dir.join("this-mac/rime_ice.userdb.txt").is_file());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_auto_migrates_legacy_rime_userdb_on_first_launch() {
        let dir = std::env::temp_dir().join(format!(
            "heng_userdb_migrate_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let legacy_sync = dir.join("sync/old-mac");
        fs::create_dir_all(&legacy_sync).unwrap();
        fs::write(
            legacy_sync.join("rime_ice.userdb.txt"),
            "# Rime user dictionary\n#@/db_name\trime_ice\n#@/tick\t42\nheng shu ru fa \t衡输入法\tc=9 d=8.2 t=42\n",
        )
        .unwrap();

        let db = UserDb::open(&dir, "rime_ice").unwrap();
        let entry = db
            .get_entry(&syls("heng shu ru fa"), "衡输入法")
            .expect("legacy sync userdb should be migrated automatically");
        assert_eq!(entry.commits, 9);
        assert!(dir.join("rime_ice.heng_userdb.txt").is_file());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn imported_overlay_loads_without_polluting_personal_export_and_cleans_up_on_delete() {
        let dir = std::env::temp_dir().join(format!(
            "heng_userdb_overlay_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let shared = dir.join("sync/_shared");
        fs::create_dir_all(&shared).unwrap();
        fs::write(
            shared.join("medical.userdb.txt"),
            "# Rime user dictionary\n#@/db_name\tmedical\n#@/tick\t10\na mo xi lin \t阿莫西林\tc=1 d=1.0 t=10\ntou bao \t头孢\tc=1 d=1.0 t=10\n",
        )
        .unwrap();

        let mut db = UserDb::open(&dir, "rime_ice").unwrap();
        // 导入词条在启动时即作为只读叠加层生效，且不推进主词库 tick
        let overlay = db
            .get_entry(&syls("a mo xi lin"), "阿莫西林")
            .expect("imported overlay should be loaded on open");
        assert!(overlay.imported);
        assert!(overlay.effective_dee(999_999) >= 0.5);
        assert_eq!(db.tick(), 0);

        // 用户实际选了一次「头孢」→ 提升为个人词条
        db.record_commit(&syls("tou bao"), "头孢");
        assert!(!db.get_entry(&syls("tou bao"), "头孢").unwrap().imported);

        // 同步导出：个人主词库文件里只能有「头孢」，不能混入未用过的只读词「阿莫西林」
        db.sync_with_dir(&dir.join("sync"), "this-mac").unwrap();
        let exported = fs::read_to_string(dir.join("sync/this-mac/rime_ice.userdb.txt")).unwrap();
        assert!(exported.contains("头孢"));
        assert!(!exported.contains("阿莫西林"));

        // 服务端删除 medical.userdb.txt 后，客户端再次同步即可干净移除只读词，保留已提升的个人词
        fs::remove_file(shared.join("medical.userdb.txt")).unwrap();
        db.sync_with_dir(&dir.join("sync"), "this-mac").unwrap();
        assert!(db.get_entry(&syls("a mo xi lin"), "阿莫西林").is_none());
        assert!(db.get_entry(&syls("tou bao"), "头孢").is_some());

        let _ = fs::remove_dir_all(&dir);
    }
}
