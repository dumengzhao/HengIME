//! `.hdict` v3 零拷贝 `mmap` 压缩音节 Trie + 静态 Bigram 词典二进制格式与只读查询引擎。
//!
//! 二进制布局（全部小端序，跨架构无关）：
//! - Header (72 B):
//!   - `[0..8]`   magic = `b"HDICT003"`
//!   - `[8..12]`  version = 3 (`u32`)
//!   - `[12..16]` flags (`u32`, bit 0 = has_tencent, bit 1 = has_rare, bit 2 = has_bigram)
//!   - `[16..20]` node_count (`u32`)
//!   - `[20..24]` entry_count (`u32`)
//!   - `[24..28]` tails_len (`u32`, `u16` 元素个数)
//!   - `[28..32]` strings_len (`u32`, 字节数)
//!   - `[32..40]` total_weight (`u64`)
//!   - `[40..48]` nodes_off (`u64`, 固定 72)
//!   - `[48..56]` tails_off (`u64`)
//!   - `[56..64]` entries_off (`u64`; `strings_off = entries_off + entry_count * 10`)
//!   - `[64..68]` bigram_count (`u32`; `bigrams_off = align8(strings_off + strings_len)`)
//!   - `[68..72]` reserved (`u32`, 固定 0)
//! - Nodes (`node_count * 12` B，BFS 铺平，单链叶子做 Radix 尾音节压缩)
//! - Tails (`tails_len * 2` B，`u16` 压缩叶链尾音节表)
//! - Entries (`entry_count * 10` B，同一节点内按 `(非生僻, weight 降序)` 预排)
//! - Strings (`strings_len` B，去重 UTF-8 词串池)
//! - Padding (0..7 B，8 字节对齐)
//! - Bigram Hashes (`bigram_count * 8` B，按升序排列的 `u64` FNV-1a 哈希，支持零拷贝二分)
//! - Bigram Bonuses (`bigram_count * 1` B，`u8` 量化对数搭配加分，`q * 0.025`)

use std::fs::File;
use std::io;
use std::ops::Range;
use std::path::Path;
use std::sync::OnceLock;

use memmap2::Mmap;

use crate::fxhash::FxHashMap;
use crate::syllable::{syllable_str, SyllableId, SYLLABLES};

pub const HDICT_MAGIC: &[u8; 8] = b"HDICT003";
pub const HDICT_VERSION: u32 = 3;
pub const HEADER_SIZE: usize = 72;
pub const NODE_SIZE: usize = 12;
pub const ENTRY_SIZE: usize = 10;
pub const BIGRAM_BONUS_SCALE: f32 = 0.025;

pub const MAX_24BIT: usize = (1 << 24) - 1;
pub const MAX_ENTRY_COUNT_PER_NODE: usize = (1 << 12) - 1;
pub const MAX_TAIL_LEN: usize = 15;

/// Header flags
pub const HEADER_FLAG_TENCENT: u32 = 1 << 0;
pub const HEADER_FLAG_RARE: u32 = 1 << 1;
pub const HEADER_FLAG_BIGRAM: u32 = 1 << 2;

/// 计算静态二元搭配 `(prev_word, next_word)` 的跨平台 64 位 FNV-1a 哈希键。
#[inline]
pub fn bigram_key_hash(prev: &str, next: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in prev.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h ^= b'\t' as u64;
    h = h.wrapping_mul(0x0100_0000_01b3);
    for &b in next.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

#[inline]
pub fn align8(n: u64) -> u64 {
    (n + 7) & !7
}

/// Entry flags
pub const ENTRY_FLAG_RARE: u8 = 1 << 0;
pub const ENTRY_FLAG_TENCENT: u8 = 1 << 1;

pub const ROOT_SYL_ID: u16 = 0x3FF;
const NO_NODE: u32 = u32::MAX;

/// 将非负词频转为严格单调保序的 8 位对数量化值（0..=255）。
/// 基于 IEEE-754 `f32` 指数（5 bit）+ 尾数高 3 bit，步进精度 ~9%，零分支查表。
#[inline]
pub fn weight_to_q8(w: u32) -> u8 {
    if w == 0 {
        return 0;
    }
    let bits = (w as f32).to_bits();
    let delta = bits.saturating_sub(0x3f80_0000); // 1.0f32
    let q = (delta >> 20) + 1;
    q.min(255) as u8
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DictHeader {
    pub version: u32,
    pub flags: u32,
    pub node_count: u32,
    pub entry_count: u32,
    pub tails_len: u32,
    pub strings_len: u32,
    pub total_weight: u64,
    pub nodes_off: u64,
    pub tails_off: u64,
    pub entries_off: u64,
    pub bigram_count: u32,
}

impl DictHeader {
    #[inline]
    pub fn strings_off(&self) -> u64 {
        self.entries_off + (self.entry_count as u64) * (ENTRY_SIZE as u64)
    }

    #[inline]
    pub fn bigrams_off(&self) -> u64 {
        align8(self.strings_off() + self.strings_len as u64)
    }

    #[inline]
    pub fn bigram_bonuses_off(&self) -> u64 {
        self.bigrams_off() + (self.bigram_count as u64) * 8
    }

    pub fn to_bytes(&self) -> [u8; HEADER_SIZE] {
        let mut buf = [0u8; HEADER_SIZE];
        buf[0..8].copy_from_slice(HDICT_MAGIC);
        buf[8..12].copy_from_slice(&self.version.to_le_bytes());
        buf[12..16].copy_from_slice(&self.flags.to_le_bytes());
        buf[16..20].copy_from_slice(&self.node_count.to_le_bytes());
        buf[20..24].copy_from_slice(&self.entry_count.to_le_bytes());
        buf[24..28].copy_from_slice(&self.tails_len.to_le_bytes());
        buf[28..32].copy_from_slice(&self.strings_len.to_le_bytes());
        buf[32..40].copy_from_slice(&self.total_weight.to_le_bytes());
        buf[40..48].copy_from_slice(&self.nodes_off.to_le_bytes());
        buf[48..56].copy_from_slice(&self.tails_off.to_le_bytes());
        buf[56..64].copy_from_slice(&self.entries_off.to_le_bytes());
        buf[64..68].copy_from_slice(&self.bigram_count.to_le_bytes());
        buf
    }

    pub fn parse(data: &[u8]) -> io::Result<Self> {
        if data.len() < HEADER_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "hdict file too small for header",
            ));
        }
        if &data[0..8] != HDICT_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid hdict magic (expected HDICT003)",
            ));
        }
        let version = u32::from_le_bytes(data[8..12].try_into().unwrap());
        if version != HDICT_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported hdict version: {version}"),
            ));
        }
        let flags = u32::from_le_bytes(data[12..16].try_into().unwrap());
        let node_count = u32::from_le_bytes(data[16..20].try_into().unwrap());
        let entry_count = u32::from_le_bytes(data[20..24].try_into().unwrap());
        let tails_len = u32::from_le_bytes(data[24..28].try_into().unwrap());
        let strings_len = u32::from_le_bytes(data[28..32].try_into().unwrap());
        let total_weight = u64::from_le_bytes(data[32..40].try_into().unwrap());
        let nodes_off = u64::from_le_bytes(data[40..48].try_into().unwrap());
        let tails_off = u64::from_le_bytes(data[48..56].try_into().unwrap());
        let entries_off = u64::from_le_bytes(data[56..64].try_into().unwrap());
        let bigram_count = u32::from_le_bytes(data[64..68].try_into().unwrap());

        if node_count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "hdict has zero nodes",
            ));
        }
        let nodes_end = nodes_off
            .checked_add((node_count as u64) * (NODE_SIZE as u64))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "nodes overflow"))?;
        let tails_end = tails_off
            .checked_add((tails_len as u64) * 2)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "tails overflow"))?;
        let entries_end = entries_off
            .checked_add((entry_count as u64) * (ENTRY_SIZE as u64))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "entries overflow"))?;
        let strings_end = entries_end
            .checked_add(strings_len as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "strings overflow"))?;
        let bigrams_end = if bigram_count > 0 {
            align8(strings_end)
                .checked_add((bigram_count as u64) * 9)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bigrams overflow"))?
        } else {
            strings_end
        };

        let file_len = data.len() as u64;
        if nodes_off < HEADER_SIZE as u64
            || nodes_end > file_len
            || tails_end > file_len
            || strings_end > file_len
            || bigrams_end > file_len
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "hdict section bounds exceed file length",
            ));
        }

        Ok(Self {
            version,
            flags,
            node_count,
            entry_count,
            tails_len,
            strings_len,
            total_weight,
            nodes_off,
            tails_off,
            entries_off,
            bigram_count,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrieNode {
    pub syl_id: SyllableId,
    pub subtree_q8: u8,
    /// `child_count > 0` 时为子节点起始索引；`child_count == 0 && tail_len > 0` 时为 `tails` 起始下标。
    pub child_or_tail_off: u32,
    pub child_count: u16,
    pub tail_len: u8,
    pub entry_start: u32,
    pub entry_count: u16,
}

impl TrieNode {
    #[inline]
    pub fn to_bytes(&self) -> [u8; NODE_SIZE] {
        debug_assert!(self.child_or_tail_off <= MAX_24BIT as u32);
        debug_assert!(self.entry_start <= MAX_24BIT as u32);
        debug_assert!(self.syl_id <= 0x3FF);
        debug_assert!(self.child_count <= 0x3FF);
        debug_assert!(self.entry_count <= 0xFFF);
        debug_assert!(self.tail_len <= 0xF);

        let w0: u32 = (self.child_or_tail_off & 0x00FF_FFFF) | ((self.subtree_q8 as u32) << 24);
        let w1: u32 = (self.entry_start & 0x00FF_FFFF) | (((self.tail_len as u32) & 0xF) << 24);
        let w2: u32 = ((self.syl_id as u32) & 0x3FF)
            | (((self.child_count as u32) & 0x3FF) << 10)
            | (((self.entry_count as u32) & 0xFFF) << 20);

        let mut b = [0u8; NODE_SIZE];
        b[0..4].copy_from_slice(&w0.to_le_bytes());
        b[4..8].copy_from_slice(&w1.to_le_bytes());
        b[8..12].copy_from_slice(&w2.to_le_bytes());
        b
    }

    #[inline]
    pub fn from_bytes(b: &[u8]) -> Self {
        let w0 = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        let w1 = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
        let w2 = u32::from_le_bytes([b[8], b[9], b[10], b[11]]);
        Self {
            child_or_tail_off: w0 & 0x00FF_FFFF,
            subtree_q8: (w0 >> 24) as u8,
            entry_start: w1 & 0x00FF_FFFF,
            tail_len: ((w1 >> 24) & 0xF) as u8,
            syl_id: (w2 & 0x3FF) as SyllableId,
            child_count: ((w2 >> 10) & 0x3FF) as u16,
            entry_count: ((w2 >> 20) & 0xFFF) as u16,
        }
    }

    #[inline]
    pub fn has_tail(&self) -> bool {
        self.child_count == 0 && self.tail_len > 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawEntry {
    pub str_off: u32,
    pub weight: u32,
    pub str_len: u8,
    pub flags: u8,
}

impl RawEntry {
    #[inline]
    pub fn to_bytes(&self) -> [u8; ENTRY_SIZE] {
        let mut b = [0u8; ENTRY_SIZE];
        b[0..4].copy_from_slice(&self.str_off.to_le_bytes());
        b[4..8].copy_from_slice(&self.weight.to_le_bytes());
        b[8] = self.str_len;
        b[9] = self.flags;
        b
    }

    #[inline]
    pub fn from_bytes(b: &[u8]) -> Self {
        Self {
            str_off: u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            weight: u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
            str_len: b[8],
            flags: b[9],
        }
    }
}

/// 词典查询返回的零拷贝词条视图。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DictEntry<'a> {
    pub text: &'a str,
    pub weight: u32,
    pub flags: u8,
}

impl<'a> DictEntry<'a> {
    #[inline]
    pub fn is_rare(&self) -> bool {
        (self.flags & ENTRY_FLAG_RARE) != 0
    }

    #[inline]
    pub fn is_tencent(&self) -> bool {
        (self.flags & ENTRY_FLAG_TENCENT) != 0
    }
}

enum DictStorage {
    Mmap(Mmap),
    Owned(Vec<u8>),
}

impl DictStorage {
    #[inline]
    fn as_slice(&self) -> &[u8] {
        match self {
            DictStorage::Mmap(m) => m.as_ref(),
            DictStorage::Owned(v) => v.as_slice(),
        }
    }
}

/// 零拷贝只读词典（支持 `mmap` 瞬间冷启动，线程安全 `Send + Sync`）。
pub struct Dict {
    storage: DictStorage,
    header: DictHeader,
    nodes_off: usize,
    tails_off: usize,
    entries_off: usize,
    strings_off: usize,
    bigrams_off: usize,
    bigram_bonuses_off: usize,
    bigram_count: usize,
    /// 搭配检索的负向过滤器。每条约 8 bit，上限 256 KiB，命中仍检索原表。
    bigram_filter: Vec<u64>,
    /// `ln(total_weight.max(1))`，预计算避免解码热路径反复求对数。
    log_total_weight: f32,
    /// 根节点第一层音节直查表（416 个音节 → 子节点索引，`NO_NODE` 表示不存在），O(1) 启动首跳。
    root_children: Vec<u32>,
    /// 单字 → 读音反查表（供 `uU` 部件拆字注释使用，首次触发时懒构建，平时零内存开销）。
    char_pinyins_cache: OnceLock<FxHashMap<char, Vec<SyllableId>>>,
}

impl Dict {
    /// 通过 `mmap` 打开 `.hdict` 文件（亚毫秒冷启动；在 Unix 下发出异步 `MADV_WILLNEED` 预读热 Trie 页，避免首分钟缺页抖动）。
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let file = File::open(path)?;
        // SAFETY: `.hdict` 为只读不可变二进制词典文件；解析时做完整边界检查。
        let mmap = unsafe { Mmap::map(&file)? };
        let dict = Self::from_storage(DictStorage::Mmap(mmap))?;
        #[cfg(unix)]
        {
            // 仅对 nodes + tails 区域（前 ~24MB）发异步预读提示，不阻塞 open() 返回
            let hot_len = (dict.header.entries_off as usize).min(dict.byte_len());
            if hot_len > 0 {
                let ptr = dict.storage.as_slice().as_ptr() as *mut libc::c_void;
                unsafe {
                    libc::madvise(ptr, hot_len, libc::MADV_WILLNEED);
                }
            }
        }
        Ok(dict)
    }

    /// 从内存字节构造词典（适用于单测或嵌入式场景）。
    pub fn from_bytes(bytes: Vec<u8>) -> io::Result<Self> {
        Self::from_storage(DictStorage::Owned(bytes))
    }

    fn from_storage(storage: DictStorage) -> io::Result<Self> {
        let header = DictHeader::parse(storage.as_slice())?;
        let nodes_off = header.nodes_off as usize;
        let tails_off = header.tails_off as usize;
        let entries_off = header.entries_off as usize;
        let strings_off = header.strings_off() as usize;
        let bigrams_off = header.bigrams_off() as usize;
        let bigram_bonuses_off = header.bigram_bonuses_off() as usize;
        let bigram_count = header.bigram_count as usize;
        let mut bigram_filter = Vec::new();
        if bigram_count > 0 {
            let slots = bigram_count.div_ceil(8).min(32768).next_power_of_two();
            bigram_filter.resize(slots, 0);
            for bytes in storage.as_slice()[bigrams_off..bigram_bonuses_off].chunks_exact(8) {
                let key = u64::from_le_bytes(bytes.try_into().unwrap());
                bigram_filter[key as usize & (slots - 1)] |= Self::bigram_mask(key);
            }
        }
        let log_total_weight = (header.total_weight.max(1) as f64).ln() as f32;

        let mut dict = Self {
            storage,
            header,
            nodes_off,
            tails_off,
            entries_off,
            strings_off,
            bigrams_off,
            bigram_bonuses_off,
            bigram_count,
            bigram_filter,
            log_total_weight,
            root_children: vec![NO_NODE; SYLLABLES.len()],
            char_pinyins_cache: OnceLock::new(),
        };

        let root = dict.node(0);
        let start = root.child_or_tail_off;
        let end = start
            .saturating_add(root.child_count as u32)
            .min(header.node_count);
        for idx in start..end {
            let child = dict.node(idx);
            if (child.syl_id as usize) < dict.root_children.len() {
                dict.root_children[child.syl_id as usize] = idx;
            }
        }
        Ok(dict)
    }

    #[inline]
    pub fn header(&self) -> DictHeader {
        self.header
    }

    #[inline]
    pub fn byte_len(&self) -> usize {
        self.storage.as_slice().len()
    }

    #[inline]
    pub fn total_weight(&self) -> u64 {
        self.header.total_weight
    }

    /// 计算词条的一元对数概率 `ln((w + 1) / N)`。
    /// 41448 生僻字（`weight == 0 && is_rare`）给予极低基线 `ln(0.05 / N)`，确保排在 8105 之后。
    #[inline]
    pub fn word_log_prob(&self, weight: u32, is_rare: bool) -> f32 {
        let eff = if is_rare && weight == 0 {
            0.05_f32
        } else {
            (weight as f32) + 1.0
        };
        eff.ln() - self.log_total_weight
    }

    #[inline]
    pub fn node(&self, idx: u32) -> TrieNode {
        debug_assert!(idx < self.header.node_count);
        let data = self.storage.as_slice();
        let off = self.nodes_off + (idx as usize) * NODE_SIZE;
        TrieNode::from_bytes(&data[off..off + NODE_SIZE])
    }

    #[inline]
    fn node_syl_id(&self, idx: u32) -> SyllableId {
        let data = self.storage.as_slice();
        let off = self.nodes_off + (idx as usize) * NODE_SIZE + 8;
        let w2 = u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]]);
        (w2 & 0x3FF) as SyllableId
    }

    /// 读取压缩叶节点的第 `i` 个尾音节。
    #[inline]
    pub fn tail_syl(&self, node: &TrieNode, i: usize) -> SyllableId {
        debug_assert!(node.has_tail() && i < node.tail_len as usize);
        let idx = (node.child_or_tail_off as usize) + i;
        let off = self.tails_off + idx * 2;
        let data = self.storage.as_slice();
        u16::from_le_bytes([data[off], data[off + 1]])
    }

    /// 查找节点 `parent_idx` 下对应音节 `syl` 的子节点索引。
    #[inline]
    pub fn child_of(&self, parent_idx: u32, syl: SyllableId) -> Option<u32> {
        if parent_idx == 0 {
            let idx = *self.root_children.get(syl as usize)?;
            return (idx != NO_NODE).then_some(idx);
        }
        let parent = self.node(parent_idx);
        let count = parent.child_count as usize;
        if count == 0 {
            return None;
        }
        let start = parent.child_or_tail_off;
        let mut lo = 0usize;
        let mut hi = count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let mid_syl = self.node_syl_id(start + mid as u32);
            if mid_syl < syl {
                lo = mid + 1;
            } else if mid_syl > syl {
                hi = mid;
            } else {
                return Some(start + mid as u32);
            }
        }
        None
    }

    /// 顺序遍历节点 `parent_idx` 下音节 ID 落在 `range` (`lo..hi`) 内的全部子节点。
    pub fn children_in_range(
        &self,
        parent_idx: u32,
        range: Range<SyllableId>,
    ) -> ChildRangeIter<'_> {
        if range.start >= range.end {
            return ChildRangeIter {
                dict: self,
                cur: 0,
                end: 0,
                hi_syl: range.end,
            };
        }
        let parent = self.node(parent_idx);
        let count = parent.child_count as usize;
        if count == 0 {
            return ChildRangeIter {
                dict: self,
                cur: 0,
                end: 0,
                hi_syl: range.end,
            };
        }
        let start = parent.child_or_tail_off;
        let end = start + parent.child_count as u32;
        let mut lo = 0usize;
        let mut hi = count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.node_syl_id(start + mid as u32) < range.start {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        ChildRangeIter {
            dict: self,
            cur: start + lo as u32,
            end,
            hi_syl: range.end,
        }
    }

    /// 精确按音节序列查找对应 Trie 节点（支持压缩叶链校验）。
    pub fn lookup_node(&self, syls: &[SyllableId]) -> Option<u32> {
        let mut cur = 0u32;
        let mut i = 0usize;
        while i < syls.len() {
            cur = self.child_of(cur, syls[i])?;
            i += 1;
            let n = self.node(cur);
            if n.has_tail() {
                let rem = &syls[i..];
                if rem.len() != n.tail_len as usize {
                    return None;
                }
                for (j, &s) in rem.iter().enumerate() {
                    if self.tail_syl(&n, j) != s {
                        return None;
                    }
                }
                return Some(cur);
            }
        }
        let n = self.node(cur);
        if n.has_tail() {
            return None;
        }
        Some(cur)
    }

    #[inline]
    fn read_entry(&self, entry_idx: u32) -> DictEntry<'_> {
        debug_assert!(entry_idx < self.header.entry_count);
        let data = self.storage.as_slice();
        let off = self.entries_off + (entry_idx as usize) * ENTRY_SIZE;
        let raw = RawEntry::from_bytes(&data[off..off + ENTRY_SIZE]);
        let s_start = self.strings_off + raw.str_off as usize;
        let s_end = s_start + raw.str_len as usize;
        let text = data
            .get(s_start..s_end)
            .and_then(|b| std::str::from_utf8(b).ok())
            .unwrap_or("");
        DictEntry {
            text,
            weight: raw.weight,
            flags: raw.flags,
        }
    }

    /// 返回节点下所有词条的零拷贝迭代器（已按非生僻优先、权重降序排列）。
    #[inline]
    pub fn node_entries(&self, node_idx: u32) -> EntryIter<'_> {
        let n = self.node(node_idx);
        let start = n.entry_start;
        let end = start
            .saturating_add(n.entry_count as u32)
            .min(self.header.entry_count);
        EntryIter {
            dict: self,
            cur: start,
            end,
        }
    }

    /// 获取节点下权重最高的单条词条（O(1)）。
    #[inline]
    pub fn top_entry(&self, node_idx: u32) -> Option<DictEntry<'_>> {
        let n = self.node(node_idx);
        if n.entry_count == 0 {
            return None;
        }
        Some(self.read_entry(n.entry_start))
    }

    #[inline]
    fn bigram_mask(key: u64) -> u64 {
        (1 << ((key >> 32) & 63)) | (1 << (key >> 58))
    }

    /// 先用位图跳过大部分不存在的搭配，再对可能命中的哈希执行零拷贝二分查询。
    #[inline]
    pub fn static_bigram_bonus(&self, prev: &str, next: &str) -> f32 {
        if self.bigram_count == 0 || prev.is_empty() || next.is_empty() {
            return 0.0;
        }
        let target = bigram_key_hash(prev, next);
        let slot = target as usize & (self.bigram_filter.len() - 1);
        let mask = Self::bigram_mask(target);
        if self.bigram_filter[slot] & mask != mask {
            return 0.0;
        }
        let data = self.storage.as_slice();
        let mut lo = 0usize;
        let mut hi = self.bigram_count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let off = self.bigrams_off + mid * 8;
            let val = u64::from_le_bytes([
                data[off],
                data[off + 1],
                data[off + 2],
                data[off + 3],
                data[off + 4],
                data[off + 5],
                data[off + 6],
                data[off + 7],
            ]);
            if val < target {
                lo = mid + 1;
            } else if val > target {
                hi = mid;
            } else {
                let q = data[self.bigram_bonuses_off + mid];
                return (q as f32) * BIGRAM_BONUS_SCALE;
            }
        }
        0.0
    }

    /// 懒构建单字读音反查表并返回某汉字的读音列表（最多 3 个常用读音，供 `uU` 拆字注释）。
    pub fn char_pinyins(&self, ch: char) -> Vec<&'static str> {
        let map = self.char_pinyins_cache.get_or_init(|| {
            let mut m: FxHashMap<char, Vec<(SyllableId, u32)>> = FxHashMap::default();
            for (syl_idx, &node_idx) in self.root_children.iter().enumerate() {
                if node_idx == NO_NODE {
                    continue;
                }
                let syl_id = syl_idx as SyllableId;
                for entry in self.node_entries(node_idx) {
                    let mut chars = entry.text.chars();
                    if let (Some(c), None) = (chars.next(), chars.next()) {
                        let list = m.entry(c).or_default();
                        if !list.iter().any(|&(s, _)| s == syl_id) {
                            list.push((syl_id, entry.weight));
                        }
                    }
                }
            }
            let mut out: FxHashMap<char, Vec<SyllableId>> =
                FxHashMap::with_capacity_and_hasher(m.len(), Default::default());
            for (c, mut list) in m {
                list.sort_unstable_by_key(|item| std::cmp::Reverse(item.1));
                list.truncate(3);
                out.insert(c, list.into_iter().map(|(s, _)| s).collect());
            }
            out
        });
        map.get(&ch)
            .map(|ids| ids.iter().map(|&id| syllable_str(id)).collect())
            .unwrap_or_default()
    }
}

pub struct ChildRangeIter<'a> {
    dict: &'a Dict,
    cur: u32,
    end: u32,
    hi_syl: SyllableId,
}

impl<'a> Iterator for ChildRangeIter<'a> {
    type Item = (u32, TrieNode);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.cur >= self.end {
            return None;
        }
        let node = self.dict.node(self.cur);
        if node.syl_id >= self.hi_syl {
            self.cur = self.end;
            return None;
        }
        let idx = self.cur;
        self.cur += 1;
        Some((idx, node))
    }
}

pub struct EntryIter<'a> {
    dict: &'a Dict,
    cur: u32,
    end: u32,
}

impl<'a> Iterator for EntryIter<'a> {
    type Item = DictEntry<'a>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.cur >= self.end {
            return None;
        }
        let e = self.dict.read_entry(self.cur);
        self.cur += 1;
        Some(e)
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let rem = (self.end - self.cur) as usize;
        (rem, Some(rem))
    }
}

impl<'a> ExactSizeIterator for EntryIter<'a> {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn q8_is_monotone_across_weights() {
        let samples = [
            0u32, 1, 2, 10, 100, 1_000, 50_000, 1_000_000, 76_938_354, u32::MAX,
        ];
        for w in samples.windows(2) {
            assert!(
                weight_to_q8(w[0]) <= weight_to_q8(w[1]),
                "q8 not monotone: {} -> {} vs {} -> {}",
                w[0],
                weight_to_q8(w[0]),
                w[1],
                weight_to_q8(w[1])
            );
        }
        assert_eq!(weight_to_q8(0), 0);
        assert!(weight_to_q8(100) < weight_to_q8(100_000));
    }

    #[test]
    fn trie_node_12byte_roundtrip() {
        let n = TrieNode {
            syl_id: 415,
            subtree_q8: 210,
            child_or_tail_off: 12_345_678,
            child_count: 416,
            tail_len: 7,
            entry_start: 9_876_543,
            entry_count: 1800,
        };
        let b = n.to_bytes();
        assert_eq!(b.len(), 12);
        assert_eq!(TrieNode::from_bytes(&b), n);
    }
}
