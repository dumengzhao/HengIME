//! `.hdict` v2 零拷贝 `mmap` 压缩音节 Trie 词典二进制格式与只读查询引擎。
//!
//! 二进制布局（全部小端序，跨架构无关）：
//! - Header (64 B):
//!   - `[0..8]`   magic = `b"HDICT002"`
//!   - `[8..12]`  version = 2 (`u32`)
//!   - `[12..16]` flags (`u32`, bit 0 = has_tencent, bit 1 = has_rare)
//!   - `[16..20]` node_count (`u32`)
//!   - `[20..24]` entry_count (`u32`)
//!   - `[24..28]` tails_len (`u32`, `u16` 元素个数)
//!   - `[28..32]` strings_len (`u32`, 字节数)
//!   - `[32..40]` total_weight (`u64`)
//!   - `[40..48]` nodes_off (`u64`, 固定 64)
//!   - `[48..56]` tails_off (`u64`)
//!   - `[56..64]` entries_off (`u64`; `strings_off = entries_off + entry_count * 10`)
//! - Nodes (`node_count * 12` B，BFS 铺平，单链叶子做 Radix 尾音节压缩):
//!   - `w0: u32`: bits `0..24` = `child_start`（或叶压缩时的 `tail_off`），bits `24..32` = `subtree_q8`
//!   - `w1: u32`: bits `0..24` = `entry_start`，bits `24..28` = `tail_len`（0..15），bits `28..32` = 保留
//!   - `w2: u32`: bits `0..10` = `syl_id`（0..415，根为 1023），bits `10..20` = `child_count`，bits `20..32` = `entry_count`
//! - Tails (`tails_len * 2` B，`u16` 压缩叶链尾音节表)
//! - Entries (`entry_count * 10` B，同一节点内按 `(非生僻, weight 降序)` 预排)
//! - Strings (`strings_len` B，去重 UTF-8 词串池)

use std::fs::File;
use std::io;
use std::ops::Range;
use std::path::Path;

use memmap2::Mmap;

use crate::syllable::{SyllableId, SYLLABLES};

pub const HDICT_MAGIC: &[u8; 8] = b"HDICT002";
pub const HDICT_VERSION: u32 = 2;
pub const HEADER_SIZE: usize = 64;
pub const NODE_SIZE: usize = 12;
pub const ENTRY_SIZE: usize = 10;

pub const MAX_24BIT: usize = (1 << 24) - 1;
pub const MAX_ENTRY_COUNT_PER_NODE: usize = (1 << 12) - 1;
pub const MAX_TAIL_LEN: usize = 15;

/// Header flags
pub const HEADER_FLAG_TENCENT: u32 = 1 << 0;
pub const HEADER_FLAG_RARE: u32 = 1 << 1;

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
}

impl DictHeader {
    #[inline]
    pub fn strings_off(&self) -> u64 {
        self.entries_off + (self.entry_count as u64) * (ENTRY_SIZE as u64)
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
                "invalid hdict magic (expected HDICT002)",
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

        let file_len = data.len() as u64;
        if nodes_off < HEADER_SIZE as u64
            || nodes_end > file_len
            || tails_end > file_len
            || strings_end > file_len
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
    /// `ln(total_weight.max(1))`，预计算避免解码热路径反复求对数。
    log_total_weight: f32,
    /// 根节点第一层音节直查表（416 个音节 → 子节点索引，`NO_NODE` 表示不存在），O(1) 启动首跳。
    root_children: Vec<u32>,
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
        let log_total_weight = (header.total_weight.max(1) as f64).ln() as f32;

        let mut dict = Self {
            storage,
            header,
            nodes_off,
            tails_off,
            entries_off,
            strings_off,
            log_total_weight,
            root_children: vec![NO_NODE; SYLLABLES.len()],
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
