//! librime 的安全封装。
//!
//! 设计要点（对应 docs/ARCHITECTURE.md 第 10.2 节）：
//! - librime 的 api 表进程内全局唯一（`rime_get_api` 幂等），`Engine` 直接持有引用
//! - 字符串内存归 librime：读出后立即转 `String`，再用 `free_commit` / `free_context` 释放
//! - 三段式异步初始化：`setup` → `initialize` → `start_maintenance` + `join_maintenance_thread`
//! - **所有按键/取态操作以裸 `RimeSessionId` 为参数放在 `Engine` 上**：
//!   C ABI 与 HTTP 层手里只有裸会话 ID（配合 `global::SESSIONS` 注册表），
//!   `Session` 只是给纯 Rust 侧用的便利薄壳。

mod native;
mod rime_ffi;

pub(crate) use rime_ffi::{RimeConfig, RimeConfigIterator};

use crate::LockExt;
#[cfg(feature = "librime")]
use std::collections::HashMap;
use std::collections::HashSet;
#[cfg(feature = "librime")]
use std::ffi::{CStr, CString};
#[cfg(feature = "librime")]
use std::os::raw::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};

pub use rime_ffi::RimeSessionId;

/// 引擎核心后端选择：支持在 `librime`（C++）与 `heng-engine`（纯 Rust）之间运行时即时切换。
/// 关闭 `librime` feature 编译时，自动默认并锁定为纯 Rust `Native` 后端。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EngineBackend {
    /// 传统 librime C++ 后端（启用 `librime` feature 时默认）
    #[cfg_attr(feature = "librime", default)]
    Rime,
    /// 纯 Rust `heng-engine` 原生后端（零 C++/Lua/LevelDB/OpenCC 依赖）
    #[cfg_attr(not(feature = "librime"), default)]
    Native,
}

impl EngineBackend {
    #[inline]
    fn as_u8(self) -> u8 {
        match self {
            EngineBackend::Rime => 0,
            EngineBackend::Native => 1,
        }
    }

    #[inline]
    fn from_u8(v: u8) -> Self {
        if v == 1 {
            EngineBackend::Native
        } else {
            EngineBackend::Rime
        }
    }

    /// 按环境变量 `HENG_ENGINE`（`native`/`rust`/`rime`）→ `<user_data_dir>/heng_options.yaml`
    /// (`heng/native_engine: true`) → 默认后端的优先级决定后端。
    /// 当未编译 `librime` feature 时，恒返回 `EngineBackend::Native`。
    pub fn resolve(user_data_dir: &Path) -> Self {
        #[cfg(not(feature = "librime"))]
        {
            let _ = user_data_dir;
            return EngineBackend::Native;
        }
        #[cfg(feature = "librime")]
        {
            if let Ok(v) = std::env::var("HENG_ENGINE") {
                match v.trim().to_ascii_lowercase().as_str() {
                    "native" | "rust" | "heng" => return EngineBackend::Native,
                    "rime" | "librime" => return EngineBackend::Rime,
                    _ => {}
                }
            }
            if let Ok(text) = std::fs::read_to_string(user_data_dir.join("heng_options.yaml")) {
                for line in text.lines() {
                    let line = line.trim();
                    if let Some((k, v)) = line.split_once(':') {
                        if k.trim() == "heng/native_engine"
                            && matches!(v.trim(), "true" | "1" | "yes")
                        {
                            return EngineBackend::Native;
                        }
                    }
                }
            }
            EngineBackend::Rime
        }
    }
}

#[derive(Debug)]
pub enum EngineError {
    Io(std::io::Error),
    ApiMissing(&'static str),
    ApiCall(&'static str),
    NoSession,
    SessionNotFound(RimeSessionId),
}

impl std::fmt::Display for EngineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EngineError::Io(e) => write!(f, "IO 错误: {e}"),
            EngineError::ApiMissing(name) => {
                write!(f, "librime API 缺少 {name}（版本不兼容？）")
            }
            EngineError::ApiCall(name) => write!(f, "librime 调用 {name} 失败"),
            EngineError::NoSession => write!(f, "创建会话失败"),
            EngineError::SessionNotFound(id) => write!(f, "会话不存在: {id}"),
        }
    }
}

impl std::error::Error for EngineError {}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct EngineConfig {
    pub shared_data_dir: Option<PathBuf>,
    pub user_data_dir: PathBuf,
    pub min_log_level: i32,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Candidate {
    pub text: String,
    pub comment: Option<String>,
    /// 引擎给不出候选时补的「原样上屏」项，选中即提交当前输入串
    #[serde(default, skip_serializing)]
    pub fallback: bool,
    /// 纠错候选：选中后直接把这段文本上屏（不经过 librime 选词）
    #[serde(default, skip_serializing)]
    pub commit_text: Option<String>,
}

// ---------- 词表：热词 + 表情（一张表两个字段） ----------
//
// 生成：python3 tools/gen-word-attrs.py
//   hot    = 中文词在 rime 词库里的权重 >= 3e5（≈4.7k 词）
//   emoji  = opencc emoji.txt + 表情中文名反查 + 少量英文关键词
//
// 两个用途：
//   1) 中英竞争：中文首候选不是热词时，把「整词英文」顶到第一（微信实测）
//   2) 表情候选：候选词命中就在它后面插一个独立表情（只插 1~2 个）

#[cfg(feature = "librime")]
pub struct WordAttr {
    /// 中文词在 rime 词库的权重 >= 3e5：中文优先，不把英文顶上来
    pub hot: bool,
    /// en.dict（或人工表）里存在的英文单词：整串命中时可以作为候选上屏
    pub en: bool,
    pub emoji: Option<&'static str>,
}

#[cfg(feature = "librime")]
fn word_table() -> &'static [(&'static str, WordAttr)] {
    static TABLE: std::sync::OnceLock<Vec<(&'static str, WordAttr)>> =
        std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        let mut v: Vec<(&'static str, WordAttr)> = include_str!("word_attrs.txt")
            .lines()
            .filter_map(|line| {
                let mut it = line.split('\t');
                let w = it.next()?;
                let hot = it.next()? == "1";
                let en = it.next()? == "1";
                let emoji = it.next().filter(|s| !s.is_empty());
                if w.is_empty() {
                    return None;
                }
                Some((w, WordAttr { hot, en, emoji }))
            })
            .collect();
        v.sort_unstable_by(|a, b| a.0.cmp(b.0));
        v
    })
}

#[cfg(feature = "librime")]
fn word_attr(w: &str) -> Option<&'static WordAttr> {
    let t = word_table();
    t.binary_search_by(|(k, _)| k.cmp(&w)).ok().map(|i| &t[i].1)
}

/// 输入串去掉音节空格后的纯小写字母形态（2~12 位）
#[cfg(feature = "librime")]
fn latin_input(preedit: &str) -> Option<String> {
    let s: String = preedit.chars().filter(|c| *c != ' ').collect();
    if (2..=12).contains(&s.len()) && s.chars().all(|c| c.is_ascii_lowercase()) {
        Some(s)
    } else {
        None
    }
}

#[cfg(feature = "librime")]
fn synthetic_text(text: &str) -> Candidate {
    Candidate {
        text: text.to_string(),
        comment: None,
        fallback: false,
        commit_text: Some(text.to_string()),
    }
}

/// 第 1 页显示层改造：英文整词优先 + 表情候选。
/// 返回「显示下标 → librime 下标」映射；空 = 没改动（恒等）。
#[cfg(feature = "librime")]
fn apply_word_overrides(cands: &mut Vec<Candidate>, page_no: i32, preedit: &str) -> Vec<Option<usize>> {
    if page_no != 0 || cands.is_empty() {
        return Vec::new();
    }
    // 两个功能位（设置页可关）：只影响显示层，关掉就退回 librime 原序
    let english_on = crate::global::feature_enabled(crate::global::FEATURE_ENGLISH_PRIORITY);
    let emoji_on = crate::global::feature_enabled(crate::global::FEATURE_EMOJI_CANDIDATES);
    if !english_on && !emoji_on {
        return Vec::new();
    }
    let input = latin_input(preedit);
    let mut order: Vec<Option<usize>> = (0..cands.len()).map(Some).collect();
    let mut changed = false;

    // 1) 英文整词优先：中文首候选不是热词、且整串本身是英文词 → 顶到第 0 位。
    //    字的来源是词表（en.dict），不依赖 librime 当前页有没有给出来
    //    ——cat/and 这类英文候选本来在很后面几页，靠页面搜索会漏。
    if let (true, Some(word)) = (english_on, input.as_deref()) {
        let head_hot = cands
            .first()
            .and_then(|c| word_attr(&c.text))
            .map(|a| a.hot)
            .unwrap_or(false);
        let is_en = word_attr(word).map(|a| a.en).unwrap_or(false);
        if !head_hot && is_en {
            let pos = cands.iter().position(|c| c.text.eq_ignore_ascii_case(word));
            if !matches!(pos, Some(0)) {
                if let Some(k) = pos {
                    cands.remove(k);
                    order.remove(k);
                }
                cands.insert(0, synthetic_text(word));
                order.insert(0, None);
                changed = true;
            }
        }
    }

    // 2) 表情候选：扫前 4 个（合成项跳过），命中就紧跟其后插一个，最多 2 个
    if emoji_on {
        let mut inserted = 0usize;
        let mut i = 0usize;
        while i < cands.len() && i < 4 && inserted < 2 {
            if cands[i].commit_text.is_none() {
                if let Some(em) = word_attr(&cands[i].text).and_then(|a| a.emoji) {
                    let dup = cands.iter().any(|c| c.text == em);
                    if !dup {
                        cands.insert(i + 1, synthetic_text(em));
                        order.insert(i + 1, None);
                        inserted += 1;
                        changed = true;
                        i += 1;
                    }
                }
            }
            i += 1;
        }
    }

    // 3) 英文关键词（ok/lol…）：按输入串查表，插在英文词后面
    if let (true, Some(word)) = (emoji_on, input.as_deref()) {
        if let Some(em) = word_attr(word).and_then(|a| a.emoji) {
            if let Some(pos) = cands.iter().position(|c| c.text.eq_ignore_ascii_case(word)) {
                let dup = cands.iter().any(|c| c.text == em);
                if !dup {
                    cands.insert(pos + 1, synthetic_text(em));
                    order.insert(pos + 1, None);
                    changed = true;
                }
            }
        }
    }

    finish(order, changed)
}

#[cfg(feature = "librime")]
fn finish(order: Vec<Option<usize>>, changed: bool) -> Vec<Option<usize>> {
    if changed {
        order
    } else {
        Vec::new()
    }
}

/// 显示用拼音：rime 的 preedit 用空格分音节，UI 上换成上置短竖线
/// （U+02C8，微信/搜狗那种很短的竖线）。1 字符换 1 字符，
/// cursor_pos / sel_start / sel_end 的偏移都不用改。
pub fn display_preedit(preedit: &str) -> String {
    preedit.replace(' ', "ˈ")
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct ContextSnapshot {
    pub preedit: String,
    pub cursor_pos: i32,
    pub sel_start: i32,
    pub sel_end: i32,
    pub page_size: i32,
    pub page_no: i32,
    pub is_last_page: bool,
    pub highlighted: i32,
    pub select_keys: String,
    pub candidates: Vec<Candidate>,
    /// 选键标签（select_labels，librime v0.9.2+；缺省时调用方回退 select_keys/序号）
    pub select_labels: Vec<String>,
    pub commit_text_preview: Option<String>,
    /// 第 1 页的「显示下标 → librime 下标」映射（None = 我们插的合成候选）。
    /// 空 = 没有改造过，显示序与 librime 一致。
    #[serde(skip)]
    pub order: Vec<Option<usize>>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct StatusSnapshot {
    pub schema_id: String,
    pub schema_name: String,
    pub is_disabled: bool,
    pub is_composing: bool,
    pub is_ascii_mode: bool,
    pub is_full_shape: bool,
    pub is_simplified: bool,
    pub is_traditional: bool,
    pub is_ascii_punct: bool,
}

#[cfg(feature = "librime")]
unsafe fn cstr_to_string(p: *const std::os::raw::c_char) -> Option<String> {
    if p.is_null() {
        None
    } else {
        Some(CStr::from_ptr(p).to_string_lossy().into_owned())
    }
}

#[cfg(feature = "librime")]
unsafe extern "C" fn on_notify(
    _context: *mut c_void,
    _session: RimeSessionId,
    message_type: *const std::os::raw::c_char,
    message_value: *const std::os::raw::c_char,
) {
    let t = cstr_to_string(message_type).unwrap_or_default();
    let v = cstr_to_string(message_value).unwrap_or_default();
    eprintln!("[rime] {t}: {v}");
}

/// 衡输入法核心引擎（双后端抽象：支持 `librime` 与纯 Rust `heng-engine` 运行时热切换，免重启；
/// 关闭 `librime` feature 编译时为 100% 纯 Rust 独立引擎）。
pub struct Engine {
    active_backend: AtomicU8,
    #[cfg(feature = "librime")]
    rime_api: OnceLock<usize>,
    #[cfg(feature = "librime")]
    init_rime_lock: Mutex<()>,
    native: OnceLock<native::NativeBackend>,
    #[cfg(feature = "librime")]
    init_native_lock: Mutex<()>,
    #[cfg_attr(not(feature = "librime"), allow(dead_code))]
    min_log_level: i32,
    user_data_dir: std::path::PathBuf,
    /// 共享数据目录（雾凇拼音配置、词表）。工具面板的数据源从这里静态直读。
    shared_data_dir: Option<std::path::PathBuf>,
    /// 进程内仍存活的对外会话 ID（用于热切换时同步迁移会话，已关闭会话绝不复活）
    live_sessions: Mutex<HashSet<RimeSessionId>>,
    /// Native 启动时分配的小整数会话 ID 切回 Rime 时懒映射为真实 librime 会话 ID
    #[cfg(feature = "librime")]
    native_to_rime_sid: Mutex<HashMap<RimeSessionId, RimeSessionId>>,
    /// 追踪 NativeBackend 打开的 config 与 map 迭代器句柄，防止热切后跨后端误释放
    native_config_handles: Mutex<HashSet<usize>>,
    native_iter_handles: Mutex<HashSet<usize>>,
    /// 手误纠正结果缓存（输入串 → 合成候选）。同一串只探测一次，
    /// 否则每次 get_context 都会开一堆临时会话。
    #[cfg(feature = "librime")]
    typo_cache: Mutex<Option<(String, Vec<Candidate>)>>,
    /// 第 1 页的显示映射（会话, 第 1 页显示长度, 插入数, 映射）。
    /// 选词要把界面上的下标还原成 librime 下标；只在看到 page 0 时更新。
    #[cfg(feature = "librime")]
    word_map: Mutex<Option<(RimeSessionId, usize, usize, Vec<Option<usize>>)>>,
}

unsafe impl Send for Engine {}
unsafe impl Sync for Engine {}

#[cfg(feature = "librime")]
fn init_librime_api(
    shared_data_dir: Option<&Path>,
    user_data_dir: &Path,
    min_log_level: i32,
) -> Result<usize, EngineError> {
    let api = unsafe { rime_ffi::rime_get_api() };
    if api.is_null() {
        return Err(EngineError::ApiMissing("rime_get_api"));
    }
    let api_ref = unsafe { &*api };

    fn need<'a, T>(opt: &'a Option<T>, name: &'static str) -> Result<&'a T, EngineError> {
        opt.as_ref().ok_or(EngineError::ApiMissing(name))
    }
    let setup = need(&api_ref.setup, "setup")?;
    let set_notification_handler = need(
        &api_ref.set_notification_handler,
        "set_notification_handler",
    )?;
    let initialize = need(&api_ref.initialize, "initialize")?;
    let start_maintenance = need(&api_ref.start_maintenance, "start_maintenance")?;
    let join_maintenance_thread =
        need(&api_ref.join_maintenance_thread, "join_maintenance_thread")?;
    let _create_session = need(&api_ref.create_session, "create_session")?;

    let shared = shared_data_dir
        .map(|p| CString::new(p.to_string_lossy().as_bytes()))
        .transpose()
        .map_err(|_| EngineError::ApiCall("shared_data_dir 含非法字符"))?;
    let user = CString::new(user_data_dir.to_string_lossy().as_bytes())
        .map_err(|_| EngineError::ApiCall("user_data_dir 含非法字符"))?;
    let dist_name = CString::new("HengIME").unwrap();
    let dist_code = CString::new("heng").unwrap();
    let dist_ver = CString::new(env!("CARGO_PKG_VERSION")).unwrap();
    let app_name = CString::new("rime.heng").unwrap();

    let mut traits = rime_ffi::RimeTraits::zeroed();
    traits.init_data_size();
    traits.shared_data_dir = shared.as_ref().map_or(std::ptr::null(), |c| c.as_ptr());
    traits.user_data_dir = user.as_ptr();
    traits.distribution_name = dist_name.as_ptr();
    traits.distribution_code_name = dist_code.as_ptr();
    traits.distribution_version = dist_ver.as_ptr();
    traits.app_name = app_name.as_ptr();
    traits.min_log_level = min_log_level;

    #[cfg(target_os = "macos")]
    unsafe fn load_rime_plugins() {
        use std::ffi::CString;
        use std::os::raw::{c_char, c_int, c_void};
        extern "C" {
            fn dlopen(path: *const c_char, flag: c_int) -> *mut c_void;
        }
        const RTLD_NOW: c_int = 2;
        const RTLD_GLOBAL: c_int = 8;
        let Ok(exe) = std::env::current_exe() else { return };
        let Some(contents) = exe.parent().and_then(|p| p.parent()) else { return };
        let dir = contents.join("Frameworks/rime-plugins");
        for name in ["librime-lua.dylib"] {
            let path = dir.join(name);
            let Some(p) = path.to_str() else { continue };
            if let Ok(c) = CString::new(p) {
                let _ = dlopen(c.as_ptr(), RTLD_NOW | RTLD_GLOBAL);
            }
        }
    }
    #[cfg(target_os = "macos")]
    unsafe {
        load_rime_plugins();
    }

    unsafe {
        setup(&mut traits);
        set_notification_handler(Some(on_notify), std::ptr::null_mut());
        initialize(&mut traits);
        start_maintenance(rime_ffi::TRUE);
        join_maintenance_thread();
    }

    if let Some(deploy_config_file) = api_ref.deploy_config_file.as_ref() {
        for name in ["weasel.yaml", "squirrel.yaml", "heng.yaml"] {
            let name = CString::new(name).unwrap();
            let version_key = CString::new("config_version").unwrap();
            unsafe { deploy_config_file(name.as_ptr(), version_key.as_ptr()) };
        }
    }

    Ok(api as usize)
}

impl Engine {
    pub fn new(config: EngineConfig) -> Result<Engine, EngineError> {
        let backend = EngineBackend::resolve(&config.user_data_dir);
        Self::new_with_backend(config, backend)
    }

    pub fn new_with_backend(
        config: EngineConfig,
        backend: EngineBackend,
    ) -> Result<Engine, EngineError> {
        std::fs::create_dir_all(&config.user_data_dir).map_err(EngineError::Io)?;
        if let Some(dir) = &config.shared_data_dir {
            if !dir.is_dir() {
                std::fs::create_dir_all(dir).map_err(EngineError::Io)?;
            }
        }

        #[cfg(feature = "librime")]
        let rime_api = OnceLock::new();
        let native = OnceLock::new();
        match backend {
            EngineBackend::Native => {
                let n = native::NativeBackend::new(&config)?;
                let _ = native.set(n);
            }
            EngineBackend::Rime => {
                #[cfg(feature = "librime")]
                {
                    let ptr = init_librime_api(
                        config.shared_data_dir.as_deref(),
                        &config.user_data_dir,
                        config.min_log_level,
                    )?;
                    let _ = rime_api.set(ptr);
                }
                #[cfg(not(feature = "librime"))]
                {
                    return Err(EngineError::ApiMissing(
                        "librime（当前构建未启用 librime feature）",
                    ));
                }
            }
        }

        Ok(Engine {
            active_backend: AtomicU8::new(backend.as_u8()),
            #[cfg(feature = "librime")]
            rime_api,
            #[cfg(feature = "librime")]
            init_rime_lock: Mutex::new(()),
            native,
            #[cfg(feature = "librime")]
            init_native_lock: Mutex::new(()),
            min_log_level: config.min_log_level,
            user_data_dir: config.user_data_dir,
            shared_data_dir: config.shared_data_dir,
            live_sessions: Mutex::new(HashSet::new()),
            #[cfg(feature = "librime")]
            native_to_rime_sid: Mutex::new(HashMap::new()),
            native_config_handles: Mutex::new(HashSet::new()),
            native_iter_handles: Mutex::new(HashSet::new()),
            #[cfg(feature = "librime")]
            typo_cache: Mutex::new(None),
            #[cfg(feature = "librime")]
            word_map: Mutex::new(None),
        })
    }

    #[inline]
    pub fn backend(&self) -> EngineBackend {
        EngineBackend::from_u8(self.active_backend.load(Ordering::Acquire))
    }

    #[inline]
    fn is_native(&self) -> bool {
        #[cfg(not(feature = "librime"))]
        {
            true
        }
        #[cfg(feature = "librime")]
        {
            self.backend() == EngineBackend::Native
        }
    }

    #[cfg(feature = "librime")]
    fn ensure_native(&self) -> Result<&native::NativeBackend, EngineError> {
        if let Some(n) = self.native.get() {
            return Ok(n);
        }
        let _guard = self.init_native_lock.lock_unpoisoned();
        if let Some(n) = self.native.get() {
            return Ok(n);
        }
        let cfg = EngineConfig {
            shared_data_dir: self.shared_data_dir.clone(),
            user_data_dir: self.user_data_dir.clone(),
            min_log_level: self.min_log_level,
        };
        let n = native::NativeBackend::new(&cfg)?;
        let _ = self.native.set(n);
        Ok(self.native.get().unwrap())
    }

    #[cfg(not(feature = "librime"))]
    fn ensure_native(&self) -> Result<&native::NativeBackend, EngineError> {
        Ok(self.native_ref())
    }

    #[cfg(feature = "librime")]
    fn ensure_rime(&self) -> Result<&rime_ffi::RimeApi, EngineError> {
        if let Some(&ptr) = self.rime_api.get() {
            return Ok(unsafe { &*(ptr as *const rime_ffi::RimeApi) });
        }
        let _guard = self.init_rime_lock.lock_unpoisoned();
        if let Some(&ptr) = self.rime_api.get() {
            return Ok(unsafe { &*(ptr as *const rime_ffi::RimeApi) });
        }
        let ptr = init_librime_api(
            self.shared_data_dir.as_deref(),
            &self.user_data_dir,
            self.min_log_level,
        )?;
        let _ = self.rime_api.set(ptr);
        Ok(unsafe { &*(ptr as *const rime_ffi::RimeApi) })
    }

    #[inline]
    fn native_ref(&self) -> &native::NativeBackend {
        self.native.get().expect("native backend not initialized")
    }

    #[cfg(feature = "librime")]
    #[inline]
    fn api(&self) -> &rime_ffi::RimeApi {
        let ptr = *self.rime_api.get().expect("rime backend not initialized");
        unsafe { &*(ptr as *const rime_ffi::RimeApi) }
    }

    /// 将对外会话 ID 解析为 librime 内部会话 ID（原生启动后再切回 Rime 时走映射表）。
    #[cfg(feature = "librime")]
    #[inline]
    fn rime_sid(&self, id: RimeSessionId) -> RimeSessionId {
        self.native_to_rime_sid
            .lock_unpoisoned()
            .get(&id)
            .copied()
            .unwrap_or(id)
    }

    /// 运行时热切换核心引擎（`Rime` ↔ `Native`），免重启、保留现有会话的常用开关状态。
    /// 调用方须持有 `OP_LOCK`。
    pub fn switch_backend(&self, target: EngineBackend) -> Result<(), EngineError> {
        if self.backend() == target {
            return Ok(());
        }
        #[cfg(not(feature = "librime"))]
        if target == EngineBackend::Rime {
            return Err(EngineError::ApiMissing(
                "librime（当前构建未启用 librime feature）",
            ));
        }

        const SYNC_OPTS: &[&str] = &[
            "ascii_mode",
            "ascii_punct",
            "full_shape",
            "traditionalization",
        ];

        let live: Vec<RimeSessionId> = self.live_sessions.lock_unpoisoned().iter().copied().collect();
        let mut saved_opts: Vec<(RimeSessionId, Vec<(&'static str, bool)>)> =
            Vec::with_capacity(live.len());
        for &id in &live {
            let mut opts = Vec::with_capacity(SYNC_OPTS.len());
            for &k in SYNC_OPTS {
                if let Ok(v) = self.get_option(id, k) {
                    opts.push((k, v));
                }
            }
            let _ = self.clear_composition(id);
            saved_opts.push((id, opts));
        }

        match target {
            EngineBackend::Native => {
                // 若首次从 Rime 热切到 Native 且尚未生成原生用户词库，先触发一次 Rime 导出，
                // 让 UserDb::open 自动无缝继承老用户的历史词频。
                #[cfg(feature = "librime")]
                {
                    let snap = self.user_data_dir.join("rime_ice.heng_userdb.txt");
                    let wal = self.user_data_dir.join("rime_ice.heng_userdb.wal");
                    if self.rime_api.get().is_some() && !snap.exists() && !wal.exists() {
                        let _ = self.sync_user_data_blocking();
                    }
                }
                let n = self.ensure_native()?;
                for (id, opts) in saved_opts {
                    n.ensure_session(id);
                    for (k, v) in opts {
                        let _ = n.set_option(id, k, v);
                    }
                }
            }
            EngineBackend::Rime => {
                #[cfg(feature = "librime")]
                {
                    let api = self.ensure_rime()?;
                    let create = api
                        .create_session
                        .ok_or(EngineError::ApiMissing("create_session"))?;
                    for (id, opts) in saved_opts {
                        let rid = {
                            let mut map = self.native_to_rime_sid.lock_unpoisoned();
                            if let Some(&existing) = map.get(&id) {
                                existing
                            } else if id < 0x10000 {
                                let new_rid = unsafe { create() };
                                if new_rid == 0 {
                                    return Err(EngineError::NoSession);
                                }
                                map.insert(id, new_rid);
                                new_rid
                            } else {
                                id
                            }
                        };
                        if let Some(set) = api.set_option.as_ref() {
                            for (k, v) in opts {
                                if let Ok(c) = CString::new(k) {
                                    unsafe { set(rid, c.as_ptr(), v.into()) };
                                }
                            }
                        }
                    }
                }
                #[cfg(not(feature = "librime"))]
                {
                    let _ = saved_opts;
                    return Err(EngineError::ApiMissing(
                        "librime（当前构建未启用 librime feature）",
                    ));
                }
            }
        }

        #[cfg(feature = "librime")]
        {
            *self.word_map.lock_unpoisoned() = None;
            *self.typo_cache.lock_unpoisoned() = None;
        }
        self.active_backend.store(target.as_u8(), Ordering::Release);
        Ok(())
    }

    /// 用户数据目录（选项持久化文件 heng_options.yaml 的落点）
    pub fn user_data_dir(&self) -> &std::path::Path {
        &self.user_data_dir
    }

    /// 共享数据目录（工具面板静态数据源）
    pub fn shared_data_dir(&self) -> Option<&std::path::Path> {
        self.shared_data_dir.as_deref()
    }

    /// 重新部署（full_check）：设置中心写入 custom.yaml patch 后调用。
    ///
    /// 只启动 librime 的 maintenance 线程，不等它结束。Squirrel 官方也是这么用的
    /// ——部署在 librime 自己的线程里跑，输入照常。原来的 redeploy() 会 join，
    /// 把 1~2 秒部署时间全压到调用线程上，设置里改个快捷键就会卡住输入。
    /// 部署**不会**刷新已存在的会话（key_binder 等是建会话时读的），
    /// 需要配合 join_maintenance + reload_schema，见 global::deploy_now。
    pub fn redeploy_async(&self) -> bool {
        if self.is_native() {
            self.native_ref().redeploy();
            return true;
        }
        #[cfg(feature = "librime")]
        {
            match self.api().start_maintenance.as_ref() {
                Some(sm) => unsafe { sm(rime_ffi::TRUE) == rime_ffi::TRUE },
                None => false,
            }
        }
        #[cfg(not(feature = "librime"))]
        {
            false
        }
    }

    /// 等后台 maintenance 线程结束（通常 1~2 秒）。只该在后台线程里调。
    pub fn join_maintenance(&self) {
        if self.is_native() {
            return;
        }
        #[cfg(feature = "librime")]
        if let Some(join) = self.api().join_maintenance_thread.as_ref() {
            unsafe { join() };
        }
    }

    /// 切换指定会话的活动方案（支持全拼 `rime_ice` 及全 7 种雾凇双拼方案）。
    pub fn select_schema(&self, id: RimeSessionId, schema_id: &str) -> Result<bool, EngineError> {
        if self.is_native() {
            return self.native_ref().select_schema(id, schema_id);
        }
        #[cfg(feature = "librime")]
        {
            let rid = self.rime_sid(id);
            let select = self
                .api()
                .select_schema
                .ok_or(EngineError::ApiMissing("select_schema"))?;
            let name =
                CString::new(schema_id).map_err(|_| EngineError::ApiCall("select_schema"))?;
            Ok(unsafe { select(rid, name.as_ptr()) == rime_ffi::TRUE })
        }
        #[cfg(not(feature = "librime"))]
        {
            let _ = (id, schema_id);
            Ok(false)
        }
    }

    /// 设置默认方案并同步到全部已有会话（供移动端设置页切换全拼/双拼并持久化）。
    pub fn select_default_schema(&self, schema_id: &str) -> bool {
        if self.is_native() {
            return self.native_ref().select_default_schema(schema_id);
        }
        false
    }

    /// 刷盘用户词库（不销毁引擎；供移动端后台/退出前落盘 WAL）。
    pub fn flush(&self) {
        if self.is_native() {
            self.native_ref().flush();
        }
    }

    /// T9 九键左侧拼音筛选栏的候选音节列表。
    pub fn get_t9_syllables(&self, id: RimeSessionId) -> Vec<String> {
        if self.is_native() {
            return self.native_ref().get_t9_syllables(id);
        }
        Vec::new()
    }

    /// 锁定 T9 九键左侧栏选中的拼音音节。
    pub fn pin_t9_syllable(&self, id: RimeSessionId, syl: &str) -> Result<bool, EngineError> {
        if self.is_native() {
            return self.native_ref().pin_t9_syllable(id, syl);
        }
        Ok(false)
    }

    /// 原位重建会话（同一个方案 id 重新 ApplySchema，会话 id 不变）。
    pub fn reload_schema(&self, id: RimeSessionId) -> Result<(), EngineError> {
        if self.is_native() {
            return self.native_ref().reload_schema(id);
        }
        #[cfg(feature = "librime")]
        {
            let rid = self.rime_sid(id);
            let select = self
                .api()
                .select_schema
                .ok_or(EngineError::ApiMissing("select_schema"))?;
            let schema_id = self.get_status(id)?.schema_id;
            let name =
                CString::new(schema_id).map_err(|_| EngineError::ApiCall("select_schema"))?;
            if unsafe { select(rid, name.as_ptr()) } == rime_ffi::FALSE {
                return Err(EngineError::ApiCall("select_schema"));
            }
            Ok(())
        }
        #[cfg(not(feature = "librime"))]
        {
            let _ = id;
            Ok(())
        }
    }

    pub fn redeploy(&self) {
        if self.is_native() {
            self.native_ref().redeploy();
            return;
        }
        #[cfg(feature = "librime")]
        if let (Some(sm), Some(join)) = (
            self.api().start_maintenance.as_ref(),
            self.api().join_maintenance_thread.as_ref(),
        ) {
            unsafe {
                sm(rime_ffi::TRUE);
                join();
            }
        }
    }

    pub fn create_session(&self) -> Result<Session<'_>, EngineError> {
        let id = if self.is_native() {
            self.native_ref().create_session_id()
        } else {
            #[cfg(feature = "librime")]
            {
                let create = self
                    .api()
                    .create_session
                    .ok_or(EngineError::ApiMissing("create_session"))?;
                let id = unsafe { create() };
                if id == 0 {
                    return Err(EngineError::NoSession);
                }
                id
            }
            #[cfg(not(feature = "librime"))]
            {
                return Err(EngineError::NoSession);
            }
        };
        self.live_sessions.lock_unpoisoned().insert(id);
        Ok(Session {
            engine: self,
            id,
            closed: false,
        })
        .inspect(|_| {
            crate::sync::notify_session_started();
        })
    }

    /// 探测专用会话：不触发 [`crate::sync::notify_session_started`]。
    #[cfg(feature = "librime")]
    fn create_session_quiet(&self) -> Option<Session<'_>> {
        let id = if self.is_native() {
            self.native_ref().create_session_id()
        } else {
            let create = self.api().create_session.as_ref()?;
            let id = unsafe { create() };
            if id == 0 {
                return None;
            }
            id
        };
        self.live_sessions.lock_unpoisoned().insert(id);
        Some(Session {
            engine: self,
            id,
            closed: false,
        })
    }

    /// 直接销毁一个会话（供会话注册表使用，不经过 [`Session`]）。
    pub(crate) fn destroy_session(&self, id: RimeSessionId) {
        self.live_sessions.lock_unpoisoned().remove(&id);
        if let Some(n) = self.native.get() {
            n.destroy_session(id);
        }
        #[cfg(feature = "librime")]
        {
            let mapped = self.native_to_rime_sid.lock_unpoisoned().remove(&id);
            if let Some(&ptr) = self.rime_api.get() {
                let api = unsafe { &*(ptr as *const rime_ffi::RimeApi) };
                if let Some(destroy) = api.destroy_session.as_ref() {
                    if let Some(rid) = mapped {
                        unsafe { destroy(rid) };
                    } else if id >= 0x10000 {
                        unsafe { destroy(id) };
                    }
                }
            }
        }
    }

    pub fn version(&self) -> Option<String> {
        if self.is_native() {
            return self.native_ref().version();
        }
        #[cfg(feature = "librime")]
        {
            let api = self.api();
            let get_version = api.get_version.as_ref()?;
            unsafe { cstr_to_string(get_version()) }
        }
        #[cfg(not(feature = "librime"))]
        {
            None
        }
    }

    /// 进程退出前调用。调用后本进程内不得再使用任何 librime 接口。
    pub fn finalize(&self) {
        if let Some(n) = self.native.get() {
            n.finalize();
        }
        #[cfg(feature = "librime")]
        if let Some(&ptr) = self.rime_api.get() {
            let api = unsafe { &*(ptr as *const rime_ffi::RimeApi) };
            if let Some(finalize) = api.finalize.as_ref() {
                unsafe { finalize() };
            }
        }
    }

    pub fn schema_list(&self) -> Vec<(String, String)> {
        if self.is_native() {
            return self.native_ref().schema_list();
        }
        #[cfg(feature = "librime")]
        {
            let api = self.api();
            let (Some(get_list), Some(free_list)) =
                (api.get_schema_list.as_ref(), api.free_schema_list.as_ref())
            else {
                return Vec::new();
            };
            unsafe {
                let mut list = rime_ffi::RimeSchemaList {
                    size: 0,
                    list: std::ptr::null_mut(),
                };
                if get_list(&mut list) == rime_ffi::FALSE {
                    return Vec::new();
                }
                let mut out = Vec::with_capacity(list.size);
                for i in 0..list.size {
                    let item = list.list.add(i);
                    let id = cstr_to_string((*item).schema_id).unwrap_or_default();
                    let name = cstr_to_string((*item).name).unwrap_or_default();
                    out.push((id, name));
                }
                free_list(&mut list);
                out
            }
        }
        #[cfg(not(feature = "librime"))]
        {
            Vec::new()
        }
    }

    // ---------- 以下为裸会话 ID 操作（C ABI / HTTP 层使用） ----------

    pub fn process_key(
        &self,
        id: RimeSessionId,
        keycode: std::os::raw::c_int,
        modifier: std::os::raw::c_int,
    ) -> Result<bool, EngineError> {
        if self.is_native() {
            return self.native_ref().process_key(id, keycode, modifier);
        }
        #[cfg(feature = "librime")]
        {
            let rid = self.rime_sid(id);
            let process = self
                .api()
                .process_key
                .ok_or(EngineError::ApiMissing("process_key"))?;
            Ok(unsafe { process(rid, keycode, modifier) == rime_ffi::TRUE })
        }
        #[cfg(not(feature = "librime"))]
        {
            let _ = (id, keycode, modifier);
            Ok(false)
        }
    }

    pub fn simulate_key_sequence(
        &self,
        id: RimeSessionId,
        key_sequence: &str,
    ) -> Result<bool, EngineError> {
        if self.is_native() {
            return self.native_ref().simulate_key_sequence(id, key_sequence);
        }
        #[cfg(feature = "librime")]
        {
            let rid = self.rime_sid(id);
            let simulate = self
                .api()
                .simulate_key_sequence
                .ok_or(EngineError::ApiMissing("simulate_key_sequence"))?;
            let seq = CString::new(key_sequence)
                .map_err(|_| EngineError::ApiCall("按键序列含非法字符"))?;
            Ok(unsafe { simulate(rid, seq.as_ptr()) == rime_ffi::TRUE })
        }
        #[cfg(not(feature = "librime"))]
        {
            let _ = (id, key_sequence);
            Ok(false)
        }
    }

    pub fn get_context(&self, id: RimeSessionId) -> Result<ContextSnapshot, EngineError> {
        if self.is_native() {
            return self.native_ref().get_context(id);
        }
        #[cfg(feature = "librime")]
        {
            let mut snap = self.context_raw(id)?;
            // 只剩「原样上屏」说明整串拼音都翻译不出来（如 ix）：试着按手误纠正
            if snap.candidates.len() == 1 && snap.candidates[0].fallback {
                self.fill_typo_candidates(&mut snap, id);
            }
            // 词表改造（只第 1 页）：英文整词优先 + 表情候选。
            // 结果附带 display→rime 映射，选词时要把界面下标还原回 librime 下标。
            if snap.page_no == 0 {
                let order = apply_word_overrides(&mut snap.candidates, snap.page_no, &snap.preedit);
                if order.is_empty() {
                    *self.word_map.lock_unpoisoned() = None;
                } else {
                    let hl = snap.highlighted.max(0) as usize;
                    if hl > 0 {
                        if let Some(pos) = order.iter().position(|o| *o == Some(hl)) {
                            snap.highlighted = pos as i32;
                        }
                    }
                    let k = order.iter().filter(|o| o.is_none()).count();
                    let len0 = order.len();
                    *self.word_map.lock_unpoisoned() = Some((id, len0, k, order.clone()));
                    snap.order = order;
                    if !snap.select_labels.is_empty() {
                        let old = std::mem::take(&mut snap.select_labels);
                        snap.select_labels = snap
                            .order
                            .iter()
                            .map(|o| o.and_then(|r| old.get(r).cloned()).unwrap_or_default())
                            .collect();
                    }
                }
            }
            Ok(snap)
        }
        #[cfg(not(feature = "librime"))]
        {
            Err(EngineError::SessionNotFound(id))
        }
    }

    #[cfg(feature = "librime")]
    fn context_raw(&self, id: RimeSessionId) -> Result<ContextSnapshot, EngineError> {
        let rid = self.rime_sid(id);
        let api = self.api();
        let get_context = api
            .get_context
            .ok_or(EngineError::ApiMissing("get_context"))?;
        let free_context = api
            .free_context
            .ok_or(EngineError::ApiMissing("free_context"))?;
        unsafe {
            let mut ctx = rime_ffi::RimeContext::zeroed();
            ctx.init_data_size();
            if get_context(rid, &mut ctx) == rime_ffi::FALSE {
                free_context(&mut ctx);
                return Err(EngineError::SessionNotFound(id));
            }
            let snapshot = Self::snapshot_context(&ctx);
            free_context(&mut ctx);
            Ok(snapshot)
        }
    }

    /// 手误纠正：对完全翻译不出来的输入做一次编辑距离变换，用临时会话探测结果。
    #[cfg(feature = "librime")]
    fn fill_typo_candidates(&self, snap: &mut ContextSnapshot, id: RimeSessionId) {
        let input = snap.preedit.trim().to_string();
        if input.is_empty() || input.len() > 24 { return; }
        if !input.chars().all(|c| c.is_ascii_alphabetic() || c == ' ') { return; }
        let Ok(status) = self.get_status(id) else { return };
        let schema_id = status.schema_id;
        let cache_key = format!("{schema_id}\u{1}{input}");
        // 同一串只算一次：get_context 会被调用得很频繁
        {
            let guard = self.typo_cache.lock_unpoisoned();
            if let Some((key, cached)) = guard.as_ref() {
                if *key == cache_key {
                    snap.candidates.extend(cached.iter().cloned());
                    return;
                }
            }
        }
        let mut seen: std::collections::HashSet<String> =
            snap.candidates.iter().map(|c| c.text.clone()).collect();
        let mut generated: Vec<Candidate> = Vec::new();
        for variant in typo_variants(&input) {
            for cand in self.probe_variant(&schema_id, &variant, 3) {
                if !seen.insert(cand.text.clone()) { continue; }
                let text = cand.text.clone();
                generated.push(Candidate {
                    text,
                    comment: Some(variant.clone()),
                    fallback: false,
                    commit_text: Some(cand.text),
                });
                if generated.len() >= 4 { break; }
            }
            if generated.len() >= 4 { break; }
        }
        snap.candidates.extend(generated.iter().cloned());
        {
            let mut guard = self.typo_cache.lock_unpoisoned();
            *guard = Some((cache_key, generated));
        }
    }

    /// 在临时会话里跑一遍候选拼音串（同一个方案），避免污染当前会话
    #[cfg(feature = "librime")]
    fn probe_variant(&self, schema_id: &str, keys: &str, limit: usize) -> Vec<Candidate> {
        let Some(sess) = self.create_session_quiet() else { return Vec::new() };
        let sid = sess.rime_id();
        if let Some(sel) = self.api().select_schema.as_ref() {
            let Ok(c) = CString::new(schema_id) else { return Vec::new() };
            if unsafe { sel(sid, c.as_ptr()) } == rime_ffi::FALSE {
                return Vec::new();
            }
        }
        for ch in keys.chars() {
            let _ = self.process_key(sid, ch as i32, 0);
        }
        let Ok(snap) = self.context_raw(sid) else { return Vec::new() };
        snap.candidates
            .into_iter()
            .filter(|c| !c.text.is_empty())
            .take(limit)
            .collect()
    }

    /// 取回并消费已产生的上屏文本。空字符串表示本次调用无上屏内容。
    pub fn get_commit(&self, id: RimeSessionId) -> Result<String, EngineError> {
        if self.is_native() {
            return self.native_ref().get_commit(id);
        }
        #[cfg(feature = "librime")]
        {
            let rid = self.rime_sid(id);
            let api = self.api();
            let get_commit = api
                .get_commit
                .ok_or(EngineError::ApiMissing("get_commit"))?;
            let free_commit = api
                .free_commit
                .ok_or(EngineError::ApiMissing("free_commit"))?;
            unsafe {
                let mut commit = rime_ffi::RimeCommit::zeroed();
                commit.init_data_size();
                if get_commit(rid, &mut commit) == rime_ffi::FALSE {
                    free_commit(&mut commit);
                    return Ok(String::new());
                }
                let text = cstr_to_string(commit.text).unwrap_or_default();
                free_commit(&mut commit);
                if !text.is_empty() {
                    crate::sync::record_commit(text.chars().count());
                }
                Ok(text)
            }
        }
        #[cfg(not(feature = "librime"))]
        {
            let _ = id;
            Ok(String::new())
        }
    }

    pub fn get_status(&self, id: RimeSessionId) -> Result<StatusSnapshot, EngineError> {
        if self.is_native() {
            return self.native_ref().get_status(id);
        }
        #[cfg(feature = "librime")]
        {
            let rid = self.rime_sid(id);
            let api = self.api();
            let get_status = api
                .get_status
                .ok_or(EngineError::ApiMissing("get_status"))?;
            let free_status = api
                .free_status
                .ok_or(EngineError::ApiMissing("free_status"))?;
            unsafe {
                let mut st = rime_ffi::RimeStatus::zeroed();
                st.init_data_size();
                if get_status(rid, &mut st) == rime_ffi::FALSE {
                    free_status(&mut st);
                    return Err(EngineError::SessionNotFound(id));
                }
                let snapshot = StatusSnapshot {
                    schema_id: cstr_to_string(st.schema_id).unwrap_or_default(),
                    schema_name: cstr_to_string(st.schema_name).unwrap_or_default(),
                    is_disabled: st.is_disabled != rime_ffi::FALSE,
                    is_composing: st.is_composing != rime_ffi::FALSE,
                    is_ascii_mode: st.is_ascii_mode != rime_ffi::FALSE,
                    is_full_shape: st.is_full_shape != rime_ffi::FALSE,
                    is_simplified: st.is_simplified != rime_ffi::FALSE,
                    is_traditional: st.is_traditional != rime_ffi::FALSE,
                    is_ascii_punct: st.is_ascii_punct != rime_ffi::FALSE,
                };
                free_status(&mut st);
                Ok(snapshot)
            }
        }
        #[cfg(not(feature = "librime"))]
        {
            Err(EngineError::SessionNotFound(id))
        }
    }

    pub fn clear_composition(&self, id: RimeSessionId) -> Result<(), EngineError> {
        if self.is_native() {
            return self.native_ref().clear_composition(id);
        }
        #[cfg(feature = "librime")]
        {
            let rid = self.rime_sid(id);
            let clear = self
                .api()
                .clear_composition
                .ok_or(EngineError::ApiMissing("clear_composition"))?;
            unsafe { clear(rid) };
            Ok(())
        }
        #[cfg(not(feature = "librime"))]
        {
            let _ = id;
            Ok(())
        }
    }

    /// 选中当前页第 index 个候选（index 是界面显示序，含合成项）。
    pub fn select_candidate_on_current_page(
        &self,
        id: RimeSessionId,
        index: usize,
    ) -> Result<bool, EngineError> {
        if self.is_native() {
            return self.native_ref().select_candidate_on_current_page(id, index);
        }
        #[cfg(feature = "librime")]
        {
            let target = match self.get_context(id) {
                Ok(snap) if snap.page_no == 0 && !snap.order.is_empty() => {
                    match snap.order.get(index) {
                        Some(Some(r)) => *r,
                        Some(None) => return Ok(false), // 合成项：由 capi 直接上屏
                        None => index,
                    }
                }
                _ => index,
            };
            self.select_rime_page(id, target)
        }
        #[cfg(not(feature = "librime"))]
        {
            let _ = (id, index);
            Ok(false)
        }
    }

    /// 页内按 librime 下标选词（不做显示映射）。
    #[cfg(feature = "librime")]
    fn select_rime_page(&self, id: RimeSessionId, index: usize) -> Result<bool, EngineError> {
        let rid = self.rime_sid(id);
        let select = self
            .api()
            .select_candidate_on_current_page
            .ok_or(EngineError::ApiMissing("select_candidate_on_current_page"))?;
        Ok(unsafe { select(rid, index) == rime_ffi::TRUE })
    }

    /// 遍历全部候选页收集所有候选词，完成后回到原页。
    /// 自绘候选窗「展开更多」用。返回 (候选文本列表, 每页条数)。
    pub fn get_all_candidates(
        &self,
        id: RimeSessionId,
    ) -> Result<(Vec<String>, i32), EngineError> {
        if self.is_native() {
            return self.native_ref().get_all_candidates(id);
        }
        #[cfg(feature = "librime")]
        {
            const XK_PAGE_DOWN: i32 = 0xff56;
            const XK_PAGE_UP: i32 = 0xff55;
            let first = self.get_context(id)?;
            let page_size = if first.page_size > 0 {
                first.page_size
            } else {
                first.candidates.len() as i32
            }
            .max(1);
            let mut all: Vec<String> = first
                .candidates
                .iter()
                .filter(|c| !c.text.is_empty())
                .map(|c| c.text.clone())
                .collect();
            let mut visited: std::collections::HashSet<i32> =
                std::collections::HashSet::from([first.page_no]);
            let mut walked = 0i32;
            loop {
                let snap = self.get_context(id)?;
                if snap.candidates.is_empty() || snap.is_last_page {
                    break;
                }
                if !self.process_key(id, XK_PAGE_DOWN, 0)? {
                    break;
                }
                walked += 1;
                let after = self.get_context(id)?;
                if after.candidates.is_empty() || visited.contains(&after.page_no) {
                    break;
                }
                visited.insert(after.page_no);
                all.extend(
                    after
                        .candidates
                        .iter()
                        .filter(|c| !c.text.is_empty())
                        .map(|c| c.text.clone()),
                );
                if all.len() > 60 {
                    break;
                }
            }
            for _ in 0..walked {
                let _ = self.process_key(id, XK_PAGE_UP, 0)?;
            }
            Ok((all, page_size))
        }
        #[cfg(not(feature = "librime"))]
        {
            Err(EngineError::SessionNotFound(id))
        }
    }

    /// 单行横条候选（微信同款尽量充满一行）：**锚定菜单第一页**收集，凑满
    /// want 个，取完翻回原页。返回 (候选列表, 高亮全局序号, 列表首项全局序号)。
    pub fn get_bar_candidates(
        &self,
        id: RimeSessionId,
        want: usize,
    ) -> Result<(Vec<String>, i32, i32), EngineError> {
        if self.is_native() {
            return self.native_ref().get_bar_candidates(id, want);
        }
        #[cfg(feature = "librime")]
        {
            const XK_PAGE_DOWN: i32 = 0xff56;
            const XK_PAGE_UP: i32 = 0xff55;
            let first = self.get_context(id)?;
            let page_size = if first.page_size > 0 {
                first.page_size
            } else {
                first.candidates.len() as i32
            }
            .max(1);
            let orig_page = first.page_no;
            let hl_page = first.highlighted.max(0);
            let hl_global = orig_page * page_size + hl_page;
            for _ in 0..orig_page {
                if !self.process_key(id, XK_PAGE_UP, 0)? {
                    break;
                }
            }
            let anchor = self.get_context(id)?;
            let base = anchor.page_no * page_size;
            let mut items: Vec<String> = anchor
                .candidates
                .iter()
                .filter(|c| !c.text.is_empty())
                .map(|c| c.text.clone())
                .collect();
            let target = want.max(((orig_page + 2) * page_size) as usize);
            let mut fwd = 0i32;
            while items.len() < target && fwd <= 8 {
                let snap = self.get_context(id)?;
                if snap.is_last_page {
                    break;
                }
                if !self.process_key(id, XK_PAGE_DOWN, 0)? {
                    break;
                }
                fwd += 1;
                let after = self.get_context(id)?;
                if after.candidates.is_empty() {
                    break;
                }
                items.extend(
                    after
                        .candidates
                        .iter()
                        .filter(|c| !c.text.is_empty())
                        .map(|c| c.text.clone()),
                );
            }
            let cur_page = anchor.page_no + fwd;
            if cur_page >= orig_page {
                for _ in 0..(cur_page - orig_page) {
                    let _ = self.process_key(id, XK_PAGE_UP, 0)?;
                }
            } else {
                for _ in 0..(orig_page - cur_page) {
                    let _ = self.process_key(id, XK_PAGE_DOWN, 0)?;
                }
            }
            Ok((items, hl_global, base))
        }
        #[cfg(not(feature = "librime"))]
        {
            let _ = want;
            Err(EngineError::SessionNotFound(id))
        }
    }

    /// 选候选；当候选列表里只有「原样上屏」兜底项时，直接提交当前输入串。
    pub fn select_candidate_any(
        &self,
        id: RimeSessionId,
        index: usize,
        global: bool,
    ) -> Result<bool, EngineError> {
        if let Ok(snap) = self.get_context(id) {
            if snap.candidates.len() == 1 && snap.candidates[0].fallback {
                return self.commit_composition(id);
            }
        }
        if global {
            self.select_candidate_global(id, index)
        } else {
            self.select_candidate_on_current_page(id, index)
        }
    }

    /// 按全局显示序号选候选（跨页）：先把显示序还原成 librime 序号。
    pub fn select_candidate_global(
        &self,
        id: RimeSessionId,
        index: usize,
    ) -> Result<bool, EngineError> {
        if self.is_native() {
            return self.native_ref().select_candidate_global(id, index);
        }
        #[cfg(feature = "librime")]
        {
            if let Ok(snap) = self.get_context(id) {
                if !snap.order.is_empty() {
                    if index < snap.order.len() {
                        return match snap.order[index] {
                            Some(r) => self.select_rime_global(id, r),
                            None => Ok(false), // 合成项：capi 侧直接上屏
                        };
                    }
                    let k = snap.order.iter().filter(|o| o.is_none()).count();
                    return self.select_rime_global(id, index.saturating_sub(k));
                }
            }
            let saved = {
                let guard = self.word_map.lock_unpoisoned();
                guard.as_ref().and_then(|(sid, len0, k, order)| {
                    (*sid == id).then(|| (*len0, *k, order.clone()))
                })
            };
            if let Some((len0, k, order)) = saved {
                if index < len0 {
                    return match order.get(index) {
                        Some(Some(r)) => self.select_rime_global(id, *r),
                        _ => Ok(false),
                    };
                }
                return self.select_rime_global(id, index.saturating_sub(k));
            }
            self.select_rime_global(id, index)
        }
        #[cfg(not(feature = "librime"))]
        {
            let _ = (id, index);
            Ok(false)
        }
    }

    #[cfg(feature = "librime")]
    fn select_rime_global(
        &self,
        id: RimeSessionId,
        index: usize,
    ) -> Result<bool, EngineError> {
        const XK_PAGE_DOWN: i32 = 0xff56;
        const XK_PAGE_UP: i32 = 0xff55;
        let snap = self.get_context(id)?;
        let page_size = if snap.page_size > 0 {
            snap.page_size
        } else {
            snap.candidates.len() as i32
        }
        .max(1);
        let target = (index as i32) / page_size;
        let mut walked = 0i32;
        loop {
            let snap = self.get_context(id)?;
            if snap.page_no == target {
                break;
            }
            let keysym = if target > snap.page_no { XK_PAGE_DOWN } else { XK_PAGE_UP };
            if !self.process_key(id, keysym, 0)? {
                break;
            }
            walked += 1;
            if walked > 100 {
                break;
            }
        }
        self.select_rime_page(id, ((index as i32) % page_size) as usize)
    }

    /// 高亮当前页第 `index` 个候选（不提交；候选窗移动光标用）。
    pub fn highlight_candidate_on_current_page(
        &self,
        id: RimeSessionId,
        index: usize,
    ) -> Result<bool, EngineError> {
        if self.is_native() {
            return self.native_ref().highlight_candidate_on_current_page(id, index);
        }
        #[cfg(feature = "librime")]
        {
            let rid = self.rime_sid(id);
            let highlight = self
                .api()
                .highlight_candidate_on_current_page
                .ok_or(EngineError::ApiMissing("highlight_candidate_on_current_page"))?;
            Ok(unsafe { highlight(rid, index) == rime_ffi::TRUE })
        }
        #[cfg(not(feature = "librime"))]
        {
            let _ = (id, index);
            Ok(false)
        }
    }

    /// 高亮全局候选序号（跨页，librime 内部换页）。
    pub fn highlight_candidate(
        &self,
        id: RimeSessionId,
        index: usize,
    ) -> Result<bool, EngineError> {
        if self.is_native() {
            return self.native_ref().highlight_candidate(id, index);
        }
        #[cfg(feature = "librime")]
        {
            let rid = self.rime_sid(id);
            let highlight = self
                .api()
                .highlight_candidate
                .ok_or(EngineError::ApiMissing("highlight_candidate"))?;
            Ok(unsafe { highlight(rid, index) == rime_ffi::TRUE })
        }
        #[cfg(not(feature = "librime"))]
        {
            let _ = (id, index);
            Ok(false)
        }
    }

    /// 翻页（backward = true 向前）。
    pub fn change_page(&self, id: RimeSessionId, backward: bool) -> Result<bool, EngineError> {
        if self.is_native() {
            return self.native_ref().change_page(id, backward);
        }
        #[cfg(feature = "librime")]
        {
            let rid = self.rime_sid(id);
            let change = self
                .api()
                .change_page
                .ok_or(EngineError::ApiMissing("change_page"))?;
            Ok(unsafe { change(rid, backward.into()) == rime_ffi::TRUE })
        }
        #[cfg(not(feature = "librime"))]
        {
            let _ = (id, backward);
            Ok(false)
        }
    }

    /// 设置会话选项（如 ascii_mode / inline_preedit / vim_mode）。
    pub fn set_option(&self, id: RimeSessionId, option: &str, value: bool) -> Result<(), EngineError> {
        if self.is_native() {
            return self.native_ref().set_option(id, option, value);
        }
        #[cfg(feature = "librime")]
        {
            let rid = self.rime_sid(id);
            let set = self
                .api()
                .set_option
                .ok_or(EngineError::ApiMissing("set_option"))?;
            let name =
                CString::new(option).map_err(|_| EngineError::ApiCall("选项名含非法字符"))?;
            unsafe { set(rid, name.as_ptr(), value.into()) };
            Ok(())
        }
        #[cfg(not(feature = "librime"))]
        {
            let _ = (id, option, value);
            Ok(())
        }
    }

    /// 读取会话选项。
    pub fn get_option(&self, id: RimeSessionId, option: &str) -> Result<bool, EngineError> {
        if self.is_native() {
            return self.native_ref().get_option(id, option);
        }
        #[cfg(feature = "librime")]
        {
            let rid = self.rime_sid(id);
            let get = self
                .api()
                .get_option
                .ok_or(EngineError::ApiMissing("get_option"))?;
            let name =
                CString::new(option).map_err(|_| EngineError::ApiCall("选项名含非法字符"))?;
            Ok(unsafe { get(rid, name.as_ptr()) != rime_ffi::FALSE })
        }
        #[cfg(not(feature = "librime"))]
        {
            let _ = (id, option);
            Ok(false)
        }
    }

    /// 打开一个已部署/原始配置（如 "weasel"、"default"）。
    pub fn config_open(&self, config_id: &str) -> Result<rime_ffi::RimeConfig, EngineError> {
        if self.is_native() {
            let cfg = self.native_ref().config_open(config_id)?;
            self.native_config_handles
                .lock_unpoisoned()
                .insert(cfg.ptr as usize);
            return Ok(cfg);
        }
        #[cfg(feature = "librime")]
        {
            let open = self
                .api()
                .config_open
                .ok_or(EngineError::ApiMissing("config_open"))?;
            let id =
                CString::new(config_id).map_err(|_| EngineError::ApiCall("config_id 含非法字符"))?;
            let mut config = rime_ffi::RimeConfig {
                ptr: std::ptr::null_mut(),
            };
            let ok = unsafe { open(id.as_ptr(), &mut config) == rime_ffi::TRUE };
            if ok {
                Ok(config)
            } else {
                Err(EngineError::ApiCall("config_open"))
            }
        }
        #[cfg(not(feature = "librime"))]
        {
            let _ = config_id;
            Err(EngineError::ApiCall("config_open"))
        }
    }

    /// 关闭配置并释放对应后端资源。
    pub fn config_close(&self, config: &mut rime_ffi::RimeConfig) {
        let ptr = config.ptr as usize;
        if self.native_config_handles.lock_unpoisoned().remove(&ptr) {
            if let Some(n) = self.native.get() {
                n.config_close(config);
            }
            return;
        }
        #[cfg(feature = "librime")]
        if let Some(&api_ptr) = self.rime_api.get() {
            let api = unsafe { &*(api_ptr as *const rime_ffi::RimeApi) };
            if let Some(close) = api.config_close.as_ref() {
                unsafe { close(config) };
            }
        }
        config.ptr = std::ptr::null_mut();
    }

    /// 读字符串。返回 Some(len)：buf 足够时已写入并含 NUL；buf 不足时仅返回所需长度。
    pub fn config_get_string(
        &self,
        config: &rime_ffi::RimeConfig,
        key: &str,
        buf: &mut [u8],
    ) -> Option<usize> {
        if self
            .native_config_handles
            .lock_unpoisoned()
            .contains(&(config.ptr as usize))
        {
            return self.native.get()?.config_get_string(config, key, buf);
        }
        #[cfg(feature = "librime")]
        {
            let get_cstr = self.api().config_get_cstring.as_ref()?;
            let k = CString::new(key).ok()?;
            unsafe {
                let p = get_cstr(config as *const _ as *mut _, k.as_ptr());
                if p.is_null() {
                    return None;
                }
                let len = CStr::from_ptr(p).count_bytes();
                if buf.len() > len {
                    std::ptr::copy_nonoverlapping(p as *const u8, buf.as_mut_ptr(), len + 1);
                }
                Some(len)
            }
        }
        #[cfg(not(feature = "librime"))]
        {
            let _ = (key, buf);
            None
        }
    }

    /// 读整数。None = 键不存在。
    pub fn config_get_int(&self, config: &rime_ffi::RimeConfig, key: &str) -> Option<i32> {
        if self
            .native_config_handles
            .lock_unpoisoned()
            .contains(&(config.ptr as usize))
        {
            return self.native.get()?.config_get_int(config, key);
        }
        #[cfg(feature = "librime")]
        {
            let get = self.api().config_get_int.as_ref()?;
            let k = CString::new(key).ok()?;
            let mut value: std::os::raw::c_int = 0;
            let ok = unsafe { get(config as *const _ as *mut _, k.as_ptr(), &mut value) };
            (ok == rime_ffi::TRUE).then_some(value)
        }
        #[cfg(not(feature = "librime"))]
        {
            let _ = key;
            None
        }
    }

    /// 读布尔。None = 键不存在。
    pub fn config_get_bool(&self, config: &rime_ffi::RimeConfig, key: &str) -> Option<bool> {
        if self
            .native_config_handles
            .lock_unpoisoned()
            .contains(&(config.ptr as usize))
        {
            return self.native.get()?.config_get_bool(config, key);
        }
        #[cfg(feature = "librime")]
        {
            let get = self.api().config_get_bool.as_ref()?;
            let k = CString::new(key).ok()?;
            let mut value: rime_ffi::Bool = 0;
            let ok = unsafe { get(config as *const _ as *mut _, k.as_ptr(), &mut value) };
            (ok == rime_ffi::TRUE).then_some(value != rime_ffi::FALSE)
        }
        #[cfg(not(feature = "librime"))]
        {
            let _ = key;
            None
        }
    }

    /// 读浮点。None = 键不存在。
    pub fn config_get_double(&self, config: &rime_ffi::RimeConfig, key: &str) -> Option<f64> {
        if self
            .native_config_handles
            .lock_unpoisoned()
            .contains(&(config.ptr as usize))
        {
            return self.native.get()?.config_get_double(config, key);
        }
        #[cfg(feature = "librime")]
        {
            let get = self.api().config_get_double.as_ref()?;
            let k = CString::new(key).ok()?;
            let mut value: f64 = 0.0;
            let ok = unsafe { get(config as *const _ as *mut _, k.as_ptr(), &mut value) };
            (ok == rime_ffi::TRUE).then_some(value)
        }
        #[cfg(not(feature = "librime"))]
        {
            let _ = key;
            None
        }
    }

    /// 打开方案的已部署配置。
    pub fn schema_open(&self, schema_id: &str) -> Result<rime_ffi::RimeConfig, EngineError> {
        if self.is_native() {
            let cfg = self.native_ref().schema_open(schema_id)?;
            self.native_config_handles
                .lock_unpoisoned()
                .insert(cfg.ptr as usize);
            return Ok(cfg);
        }
        #[cfg(feature = "librime")]
        {
            let open = self
                .api()
                .schema_open
                .ok_or(EngineError::ApiMissing("schema_open"))?;
            let id =
                CString::new(schema_id).map_err(|_| EngineError::ApiCall("schema_id 含非法字符"))?;
            let mut config = rime_ffi::RimeConfig {
                ptr: std::ptr::null_mut(),
            };
            let ok = unsafe { open(id.as_ptr(), &mut config) == rime_ffi::TRUE };
            if ok {
                Ok(config)
            } else {
                Err(EngineError::ApiCall("schema_open"))
            }
        }
        #[cfg(not(feature = "librime"))]
        {
            let _ = schema_id;
            Err(EngineError::ApiCall("schema_open"))
        }
    }

    /// 开始遍历 map 的直属子键。
    ///
    /// # Safety
    /// `iter` 必须指向足够容纳 `RimeConfigIterator` 的可写内存。
    pub unsafe fn config_begin_map(
        &self,
        config: &rime_ffi::RimeConfig,
        key: &str,
        iter: *mut rime_ffi::RimeConfigIterator,
    ) -> bool {
        if self
            .native_config_handles
            .lock_unpoisoned()
            .contains(&(config.ptr as usize))
        {
            let Some(n) = self.native.get() else {
                return false;
            };
            let ok = n.config_begin_map(config, key, iter);
            if ok && !iter.is_null() && !(*iter).map.is_null() {
                self.native_iter_handles
                    .lock_unpoisoned()
                    .insert((*iter).map as usize);
            }
            return ok;
        }
        #[cfg(feature = "librime")]
        {
            let Some(begin) = self.api().config_begin_map.as_ref() else {
                return false;
            };
            let Ok(k) = CString::new(key) else {
                return false;
            };
            std::ptr::write_bytes(iter, 0, 1);
            begin(iter, config as *const _ as *mut _, k.as_ptr()) == rime_ffi::TRUE
        }
        #[cfg(not(feature = "librime"))]
        {
            let _ = (key, iter);
            false
        }
    }

    /// # Safety
    /// `iter` 必须是 begin_map/next 链上的合法指针。
    pub unsafe fn config_next(&self, iter: *mut rime_ffi::RimeConfigIterator) -> bool {
        if !iter.is_null()
            && self
                .native_iter_handles
                .lock_unpoisoned()
                .contains(&((*iter).map as usize))
        {
            return self.native.get().is_some_and(|n| n.config_next(iter));
        }
        #[cfg(feature = "librime")]
        {
            let Some(next) = self.api().config_next.as_ref() else {
                return false;
            };
            next(iter) == rime_ffi::TRUE
        }
        #[cfg(not(feature = "librime"))]
        {
            false
        }
    }

    /// # Safety
    /// `iter` 必须是 begin_map/next 链上的合法指针。
    pub unsafe fn config_end(&self, iter: *mut rime_ffi::RimeConfigIterator) {
        if !iter.is_null()
            && self
                .native_iter_handles
                .lock_unpoisoned()
                .remove(&((*iter).map as usize))
        {
            if let Some(n) = self.native.get() {
                n.config_end(iter);
            }
            return;
        }
        #[cfg(feature = "librime")]
        if let Some(&api_ptr) = self.rime_api.get() {
            let api = &*(api_ptr as *const rime_ffi::RimeApi);
            if let Some(end) = api.config_end.as_ref() {
                end(iter);
            }
        }
    }

    /// 提交当前组合串（上屏原始输入或已转换文本）。
    pub fn commit_composition(&self, id: RimeSessionId) -> Result<bool, EngineError> {
        if self.is_native() {
            return self.native_ref().commit_composition(id);
        }
        #[cfg(feature = "librime")]
        {
            let rid = self.rime_sid(id);
            let commit = self
                .api()
                .commit_composition
                .ok_or(EngineError::ApiMissing("commit_composition"))?;
            Ok(unsafe { commit(rid) == rime_ffi::TRUE })
        }
        #[cfg(not(feature = "librime"))]
        {
            let _ = id;
            Ok(false)
        }
    }

    // ---------- 会话辅助（v7：Squirrel 外壳所需） ----------

    /// 当前组合串的原始输入（如拼音串）。Err = 无组合。
    pub fn get_input(&self, id: RimeSessionId) -> Result<String, EngineError> {
        if self.is_native() {
            return self.native_ref().get_input(id);
        }
        #[cfg(feature = "librime")]
        {
            let rid = self.rime_sid(id);
            let get = self
                .api()
                .get_input
                .ok_or(EngineError::ApiMissing("get_input"))?;
            let ptr = unsafe { get(rid) };
            if ptr.is_null() {
                return Err(EngineError::ApiCall("get_input"));
            }
            Ok(unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned())
        }
        #[cfg(not(feature = "librime"))]
        {
            Err(EngineError::SessionNotFound(id))
        }
    }

    /// 组合串内光标位置（UTF-8 字节偏移）。
    pub fn get_caret_pos(&self, id: RimeSessionId) -> Result<usize, EngineError> {
        if self.is_native() {
            return self.native_ref().get_caret_pos(id);
        }
        #[cfg(feature = "librime")]
        {
            let rid = self.rime_sid(id);
            let get = self
                .api()
                .get_caret_pos
                .ok_or(EngineError::ApiMissing("get_caret_pos"))?;
            Ok(unsafe { get(rid) })
        }
        #[cfg(not(feature = "librime"))]
        {
            Err(EngineError::SessionNotFound(id))
        }
    }

    /// 设置组合串内光标位置（UTF-8 字节偏移）。
    pub fn set_caret_pos(&self, id: RimeSessionId, pos: usize) -> Result<(), EngineError> {
        if self.is_native() {
            return self.native_ref().set_caret_pos(id, pos);
        }
        #[cfg(feature = "librime")]
        {
            let rid = self.rime_sid(id);
            let set = self
                .api()
                .set_caret_pos
                .ok_or(EngineError::ApiMissing("set_caret_pos"))?;
            unsafe { set(rid, pos) };
            Ok(())
        }
        #[cfg(not(feature = "librime"))]
        {
            let _ = (id, pos);
            Ok(())
        }
    }

    /// 用户数据同步（Rime sync 机制）。返回是否成功。
    pub fn sync_user_data(&self) -> Result<bool, EngineError> {
        if self.is_native() {
            return self.native_ref().sync_user_data();
        }
        #[cfg(feature = "librime")]
        {
            let sync = self
                .api()
                .sync_user_data
                .ok_or(EngineError::ApiMissing("sync_user_data"))?;
            Ok(unsafe { sync() == rime_ffi::TRUE })
        }
        #[cfg(not(feature = "librime"))]
        {
            Ok(false)
        }
    }

    /// 同步用户数据并等待维护线程退出。
    pub fn sync_user_data_blocking(&self) -> Result<bool, EngineError> {
        if self.is_native() {
            return self.native_ref().sync_user_data();
        }
        #[cfg(feature = "librime")]
        {
            let sync = self
                .api()
                .sync_user_data
                .ok_or(EngineError::ApiMissing("sync_user_data"))?;
            let join = self
                .api()
                .join_maintenance_thread
                .ok_or(EngineError::ApiMissing("join_maintenance_thread"))?;
            let ok = unsafe { sync() == rime_ffi::TRUE };
            unsafe { join() };
            Ok(ok)
        }
        #[cfg(not(feature = "librime"))]
        {
            Ok(false)
        }
    }

    /// 选项状态标签（abbreviated=true 取短标签，用于菜单栏图标）。None = 无标签。
    pub fn get_state_label_abbreviated(
        &self,
        id: RimeSessionId,
        option: &str,
        state: bool,
        abbreviated: bool,
    ) -> Option<String> {
        if self.is_native() {
            return self
                .native_ref()
                .get_state_label_abbreviated(option, state, abbreviated);
        }
        #[cfg(feature = "librime")]
        {
            let rid = self.rime_sid(id);
            let get = self.api().get_state_label_abbreviated.as_ref()?;
            let k = CString::new(option).ok()?;
            let slice = unsafe {
                get(
                    rid,
                    k.as_ptr(),
                    state as rime_ffi::Bool,
                    abbreviated as rime_ffi::Bool,
                )
            };
            if slice.str.is_null() || slice.length == 0 {
                return None;
            }
            let bytes =
                unsafe { std::slice::from_raw_parts(slice.str as *const u8, slice.length) };
            Some(String::from_utf8_lossy(bytes).into_owned())
        }
        #[cfg(not(feature = "librime"))]
        {
            let _ = (id, option, state, abbreviated);
            None
        }
    }

    /// 从零化的 `RimeContext` 提取快照（get_context 成功后调用）。
    ///
    /// # Safety
    /// `ctx` 必须是刚被 `get_context` 填充过的合法引用。
    #[cfg(feature = "librime")]
    unsafe fn snapshot_context(ctx: &rime_ffi::RimeContext) -> ContextSnapshot {
        let composition = &ctx.composition;
        let menu = &ctx.menu;

        let mut candidates = Vec::new();
        if !menu.candidates.is_null() {
            for i in 0..menu.num_candidates as usize {
                let c = menu.candidates.add(i);
                candidates.push(Candidate {
                    text: cstr_to_string((*c).text).unwrap_or_default(),
                    comment: cstr_to_string((*c).comment),
                    fallback: false,
                    commit_text: None,
                });
            }
        }

        // 等价 RIME_STRUCT_HAS_MEMBER(var, select_labels) && select_labels：
        // data_size 覆盖到该成员偏移且指针非空时才可读（librime v0.9.2+）
        let labels_end =
            std::mem::size_of::<std::os::raw::c_int>() + ctx.data_size.max(0) as usize;
        let has_labels = labels_end > std::mem::offset_of!(rime_ffi::RimeContext, select_labels)
            && !ctx.select_labels.is_null();
        let mut select_labels = Vec::new();
        if has_labels && menu.num_candidates > 0 {
            for i in 0..menu.num_candidates as usize {
                let label = ctx.select_labels.add(i);
                select_labels.push(cstr_to_string(*label).unwrap_or_default());
            }
        }

        let preedit = cstr_to_string(composition.preedit).unwrap_or_default();
        // 输入串完全没法翻译（比如 "ix"）时，至少给一个「原样上屏」，
        // 否则候选窗会整个消失，用户以为输入法没反应。
        if candidates.is_empty() && !preedit.is_empty() {
            candidates.push(Candidate {
                text: preedit.clone(),
                comment: Some("原样上屏".to_string()),
                fallback: true,
                commit_text: None,
            });
        }

        ContextSnapshot {
            preedit,
            cursor_pos: composition.cursor_pos,
            sel_start: composition.sel_start,
            sel_end: composition.sel_end,
            page_size: menu.page_size,
            page_no: menu.page_no,
            is_last_page: menu.is_last_page != rime_ffi::FALSE,
            highlighted: menu.highlighted_candidate_index,
            select_keys: cstr_to_string(menu.select_keys).unwrap_or_default(),
            candidates,
            select_labels,
            order: Vec::new(),
            commit_text_preview: cstr_to_string(ctx.commit_text_preview),
        }
    }
}

/// 输入会话。librime 的会话持有组合串与候选状态。
///
/// 纯 Rust 侧的便利薄壳：所有实际操作委托给 [`Engine`] 的裸 ID 方法。
pub struct Session<'e> {
    engine: &'e Engine,
    id: RimeSessionId,
    closed: bool,
}

impl Session<'_> {
    /// 本会话在 librime 内部的裸会话 ID。
    pub fn rime_id(&self) -> RimeSessionId {
        self.id
    }

    /// 消费会话但**不销毁** librime 会话，交出裸 ID（供会话注册表接管）。
    pub fn into_raw(mut self) -> RimeSessionId {
        self.closed = true; // Drop 不再销毁
        self.id
    }

    /// 模拟一段按键序列，如 `nihao`、`nihao{space}`、`abc{BackSpace}d`。
    /// 返回 False 表示序列中有按键未被处理。
    pub fn simulate(&self, key_sequence: &str) -> bool {
        self.engine
            .simulate_key_sequence(self.id, key_sequence)
            .unwrap_or(false)
    }

    pub fn context(&self) -> Option<ContextSnapshot> {
        self.engine.get_context(self.id).ok()
    }

    pub fn commit_text(&self) -> Option<String> {
        match self.engine.get_commit(self.id) {
            Ok(text) if !text.is_empty() => Some(text),
            _ => None,
        }
    }

    pub fn status(&self) -> Option<StatusSnapshot> {
        self.engine.get_status(self.id).ok()
    }

    pub fn clear(&self) {
        let _ = self.engine.clear_composition(self.id);
    }

    pub fn select_on_current_page(&self, index: usize) -> bool {
        self.engine
            .select_candidate_on_current_page(self.id, index)
            .unwrap_or(false)
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        if !self.closed {
            self.engine.destroy_session(self.id);
            self.closed = true;
        }
    }
}

// ---- 手误纠正用的编辑距离变换 ----

/// QWERTY 相邻键（用于按键打偏的替换）
#[cfg(feature = "librime")]
fn key_neighbors(c: char) -> &'static [char] {
    match c {
        'q' => &['w', 'a'],
        'w' => &['q', 'e', 's'],
        'e' => &['w', 'r', 'd'],
        'r' => &['e', 't', 'f'],
        't' => &['r', 'y', 'g'],
        'y' => &['t', 'u', 'h'],
        'u' => &['y', 'i', 'j'],
        'i' => &['u', 'o', 'k'],
        'o' => &['i', 'p', 'l'],
        'p' => &['o'],
        'a' => &['q', 'w', 's', 'z'],
        's' => &['a', 'w', 'e', 'd', 'x', 'z'],
        'd' => &['s', 'e', 'r', 'f', 'c', 'x'],
        'f' => &['d', 'r', 't', 'g', 'v', 'c'],
        'g' => &['f', 't', 'y', 'h', 'b', 'v'],
        'h' => &['g', 'y', 'u', 'j', 'n', 'b'],
        'j' => &['h', 'u', 'i', 'k', 'm', 'n'],
        'k' => &['j', 'i', 'o', 'l', 'm'],
        'l' => &['k', 'o', 'p'],
        'z' => &['a', 's', 'x'],
        'x' => &['z', 's', 'd', 'c'],
        'c' => &['x', 'd', 'f', 'v'],
        'v' => &['c', 'f', 'g', 'b'],
        'b' => &['v', 'g', 'h', 'n'],
        'n' => &['b', 'h', 'j', 'm'],
        'm' => &['n', 'j', 'k'],
        _ => &[],
    }
}

/// 生成手误候选串：相邻换位 / 漏键 / 打偏。按"最可能是手误"的顺序排。
#[cfg(feature = "librime")]
fn typo_variants(input: &str) -> Vec<String> {
    let chars: Vec<char> = input.chars().collect();
    let mut out: Vec<String> = Vec::new();
    let push = |v: Vec<char>, out: &mut Vec<String>| {
        let s: String = v.into_iter().collect();
        if !out.contains(&s) { out.push(s); }
    };
    // 1. 相邻换位（ix → xi）
    for i in 0..chars.len().saturating_sub(1) {
        let mut v = chars.clone();
        v.swap(i, i + 1);
        push(v, &mut out);
    }
    // 2. 漏键：删掉一个字母
    for i in 0..chars.len() {
        let mut v = chars.clone();
        v.remove(i);
        push(v, &mut out);
    }
    // 3. 打偏：替换成相邻键
    for (i, ch) in chars.iter().enumerate() {
        for n in key_neighbors(*ch) {
            let mut v = chars.clone();
            v[i] = *n;
            push(v, &mut out);
        }
    }
    out.truncate(10);
    out
}

#[cfg(all(test, feature = "librime"))]
mod word_override_tests {
    use super::*;

    fn cand(t: &str) -> Candidate {
        Candidate { text: t.to_string(), comment: None, fallback: false, commit_text: None }
    }

    fn run(preedit: &str, texts: &[&str]) -> (Vec<String>, Vec<Option<usize>>) {
        let mut c: Vec<Candidate> = texts.iter().map(|t| cand(t)).collect();
        let order = apply_word_overrides(&mut c, 0, preedit);
        (c.into_iter().map(|x| x.text).collect(), order)
    }

    #[test]
    fn english_wins_when_head_is_cold() {
        let (out, order) = run("what", &["我还爱他", "我很爱她"]);
        assert_eq!(out[0], "what");
        assert_eq!(order[0], None, "合成项没有 librime 下标");
        assert_eq!(order[1], Some(0));
    }

    #[test]
    fn hot_head_blocks_english() {
        let (out, _) = run("bus", &["不是", "不少"]);
        assert_eq!(out[0], "不是");
    }

    #[test]
    fn emoji_goes_after_matched_word() {
        let (out, order) = run("xiao", &["小", "笑", "消"]);
        assert_eq!(out[..3], ["小", "笑", "😄"]);
        assert_eq!(order[2], None, "表情是合成项");
        assert_eq!(order[3], Some(2), "消 的 librime 下标仍是 2");
    }

    #[test]
    fn english_keyword_emoji_after_word() {
        let (out, _) = run("ok", &["偶看", "欧卡"]);
        assert_eq!(out[..3], ["ok", "👌", "偶看"]);
    }

    #[test]
    fn page_two_is_untouched() {
        let mut c = vec![cand("甲"), cand("乙")];
        assert!(apply_word_overrides(&mut c, 1, "what").is_empty());
    }
}

#[cfg(test)]
mod native_backend_tests {
    use super::*;

    #[test]
    fn native_backend_end_to_end_typing_learning_aux_config_and_sync() {
        let root = std::env::temp_dir().join(format!(
            "heng_core_native_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let shared = root.join("shared");
        let user = root.join("user");
        std::fs::create_dir_all(shared.join("cn_dicts")).unwrap();
        std::fs::create_dir_all(shared.join("en_dicts")).unwrap();
        std::fs::create_dir_all(shared.join("opencc")).unwrap();
        std::fs::create_dir_all(&user).unwrap();

        // 构造极简雾凇目录（<1ms 编译）
        std::fs::write(
            shared.join("cn_dicts/8105.dict.yaml"),
            "---\nname: 8105\n...\n的\tde\t2000000000\n你\tni\t10000000\n好\thao\t8000000\n女\tnv\t5000000\n孩\thai\t4000000\n中\tzhong\t6000000\n国\tguo\t5000000\n",
        )
        .unwrap();
        std::fs::write(
            shared.join("cn_dicts/base.dict.yaml"),
            "---\nname: base\n...\n你好\tni hao\t332885\n女孩\tnv hai\t500470\n中国\tzhong guo\t1500000\n",
        )
        .unwrap();
        std::fs::write(
            shared.join("en_dicts/en.dict.yaml"),
            "---\nname: en\n...\nhello\thello\n",
        )
        .unwrap();
        std::fs::write(
            shared.join("en_dicts/cn_en.txt"),
            "T恤\ttxu\n",
        )
        .unwrap();
        std::fs::write(
            shared.join("opencc/emoji.txt"),
            "你好\t你好 👋\n",
        )
        .unwrap();
        std::fs::write(
            shared.join("weasel.yaml"),
            "style:\n  color_scheme: aqua\n  font_point: 14\n  inline_preedit: true\npreset_color_schemes:\n  aqua:\n    name: aqua\n  dark:\n    name: dark\n",
        )
        .unwrap();

        let cfg = EngineConfig {
            shared_data_dir: Some(shared.clone()),
            user_data_dir: user.clone(),
            min_log_level: 2,
        };
        let engine = Engine::new_with_backend(cfg, EngineBackend::Native).unwrap();
        assert_eq!(engine.backend(), EngineBackend::Native);
        assert!(engine.version().unwrap().contains("heng-engine"));

        let sess = engine.create_session().unwrap();
        let sid = sess.rime_id();

        // 1. 拼音 + Emoji 滤镜 + 空格上屏 + UserDb 学习
        assert!(sess.simulate("nihao"));
        let ctx = sess.context().unwrap();
        assert_eq!(ctx.candidates[0].text, "你好");
        assert!(ctx.candidates.iter().any(|c| c.text == "👋"));
        assert!(sess.simulate("{space}"));
        assert_eq!(sess.commit_text().as_deref(), Some("你好"));

        // 刚提交一次「你好」，简拼 nh 立即顶到首位
        assert!(sess.simulate("nh"));
        assert_eq!(sess.context().unwrap().candidates[0].text, "你好");
        sess.clear();

        // 2. 英文与中英混输 + 计算器 + 金额大写 + Unicode
        assert!(sess.simulate("txu"));
        assert_eq!(sess.context().unwrap().candidates[0].text, "T恤");
        sess.clear();

        assert!(sess.simulate("cC6*7"));
        assert_eq!(sess.context().unwrap().candidates[0].text, "42");
        sess.clear();

        assert!(sess.simulate("R123.45"));
        assert_eq!(sess.context().unwrap().candidates[0].text, "壹佰贰拾叁元肆角伍分");
        sess.clear();

        assert!(sess.simulate("U4e2d"));
        assert_eq!(sess.context().unwrap().candidates[0].text, "中");
        sess.clear();

        // 3. 简繁切换
        engine.set_option(sid, "traditionalization", true).unwrap();
        assert!(engine.get_status(sid).unwrap().is_traditional);
        assert!(sess.simulate("zhongguo"));
        assert_eq!(sess.context().unwrap().candidates[0].text, "中國");
        sess.clear();
        engine.set_option(sid, "traditionalization", false).unwrap();

        // 4. O(1) 横条候选与全部候选
        assert!(sess.simulate("ni"));
        let (all, ps) = engine.get_all_candidates(sid).unwrap();
        assert!(!all.is_empty() && ps == 5);
        let (bar, hl, base) = engine.get_bar_candidates(sid, 10).unwrap();
        assert!(!bar.is_empty() && hl == 0 && base == 0);
        sess.clear();

        // 5. YAML 配置与 map 遍历（不依赖 librime）
        let mut wcfg = engine.config_open("weasel").unwrap();
        let mut buf = [0u8; 64];
        let n = engine.config_get_string(&wcfg, "style/color_scheme", &mut buf).unwrap();
        assert_eq!(&buf[..n], b"aqua");
        assert_eq!(engine.config_get_int(&wcfg, "style/font_point"), Some(14));
        assert_eq!(engine.config_get_bool(&wcfg, "style/inline_preedit"), Some(true));
        unsafe {
            let mut iter: rime_ffi::RimeConfigIterator = std::mem::zeroed();
            assert!(engine.config_begin_map(&wcfg, "preset_color_schemes", &mut iter));
            let mut cnt = 0;
            while engine.config_next(&mut iter) {
                cnt += 1;
            }
            engine.config_end(&mut iter);
            assert_eq!(cnt, 2);
        }
        engine.config_close(&mut wcfg);

        // 6. Rime 兼容同步导出
        assert!(engine.sync_user_data_blocking().unwrap());
        assert!(user.join("sync/heng-native/rime_ice.userdb.txt").is_file());

        drop(sess);
        engine.finalize();
        let _ = std::fs::remove_dir_all(&root);
    }
}
