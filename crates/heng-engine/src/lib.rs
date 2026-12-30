//! `heng-engine` — 衡输入法纯 Rust 拼音核心引擎。
//!
//! 借鉴 `librime` 的核心算法（`SyllableGraph` 音节 DAG + Viterbi 整句/多候选解码），
//! 去掉 C++ FFI、LevelDB、Lua、OpenCC 与部署编译链路，完整实现：
//! - 阶段 1：`.hdict` v2 零拷贝 `mmap` Radix 压缩词典 + Viterbi 整句解码
//! - 阶段 2：`UserDb` 个人动态调频、自动造词、Bigram、WAL 持久化与 Rime `.userdb.txt` 同步
//! - 阶段 3：纯 Rust 中英混输、自动大小写、Emoji、OpenCC 简繁、日期/计算器/金额/Unicode/V模式符号

pub(crate) mod fxhash {
    use std::collections::{HashMap, HashSet};
    use std::hash::{BuildHasherDefault, Hasher};

    /// 极简 FxHash（与 `rustc-hash` 同算法），零外部依赖。
    #[derive(Default)]
    pub struct FxHasher {
        hash: u64,
    }

    impl Hasher for FxHasher {
        #[inline]
        fn write(&mut self, bytes: &[u8]) {
            const K: u64 = 0x517cc1b727220a95;
            let mut h = self.hash;
            let mut chunks = bytes.chunks_exact(8);
            for chunk in &mut chunks {
                let v = u64::from_ne_bytes(chunk.try_into().unwrap());
                h = (h.rotate_left(5) ^ v).wrapping_mul(K);
            }
            for &b in chunks.remainder() {
                h = (h.rotate_left(5) ^ (b as u64)).wrapping_mul(K);
            }
            self.hash = h;
        }

        #[inline]
        fn write_u32(&mut self, i: u32) {
            self.hash = (self.hash.rotate_left(5) ^ (i as u64)).wrapping_mul(0x517cc1b727220a95);
        }

        #[inline]
        fn write_usize(&mut self, i: usize) {
            self.hash = (self.hash.rotate_left(5) ^ (i as u64)).wrapping_mul(0x517cc1b727220a95);
        }

        #[inline]
        fn finish(&self) -> u64 {
            self.hash
        }
    }

    pub type FxHashMap<K, V> = HashMap<K, V, BuildHasherDefault<FxHasher>>;
    pub type FxHashSet<K> = HashSet<K, BuildHasherDefault<FxHasher>>;
}

pub mod aux_assets;
pub mod compiler;
pub mod decoder;
pub mod dict;
pub mod engine;
pub mod english;
pub mod lunar;
pub mod opencc;
pub mod session;
pub mod shuangpin;
pub mod syllable;
pub mod t9;
pub mod userdb;

pub use aux_assets::{AuxAssets, AuxCandidate, Punctuator};
pub use compiler::{
    compile_rime_ice_dir, compile_rime_ice_with_user, resolve_dict_tables, CompileOptions,
    CompileStats, DictBuilder, DictTableSpec,
};
pub use decoder::{
    decode, decode_with_user, Candidate, CandidateKind, DecodeOptions, DecodeResult,
};
pub use dict::{Dict, DictEntry, DictHeader, ENTRY_FLAG_RARE, ENTRY_FLAG_TENCENT};
pub use engine::{NativeEngine, NativeEngineConfig, ENGINE_VERSION};
pub use english::EnglishDict;
pub use lunar::{gregorian_to_lunar, LunarDate};
pub use opencc::OpenCc;
pub use session::{
    AsciiComposerConfig, AsciiSwitchStyle, KeyBinding, KeyBindingAction, Session, SessionContext,
    SessionOptions, MOD_LOCK, XK_CAPS_LOCK, XK_CONTROL_L, XK_CONTROL_R, XK_SHIFT_L, XK_SHIFT_R,
};
pub use shuangpin::{InputScheme, ShuangpinScheme, ShuangpinTable};
pub use syllable::{
    lookup_syllable, prefix_range, syllable_str, EdgeKind, FuzzyConfig, GraphEdge,
    SyllabifyOptions, SyllableGraph, SyllableId, SYLLABLES,
};
pub use userdb::{UserDb, UserEntry};
