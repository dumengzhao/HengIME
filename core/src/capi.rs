//! C ABI 导出层 —— 对应 `include/heng.h`，供各端外壳（C++/Swift/Kotlin/ArkTS）调用。
//!
//! 设计要点（docs/ARCHITECTURE.md 第 10.2 节）：
//! - 每个跨边界结构体首字段 `data_size`，配 `heng_free_context` 做调用方侧释放
//! - C99 类型 + C 调用约定；字符串由 core 分配，调用方用 `heng_free_string` / `heng_free_context` 释放
//! - `heng_describe` 返回静态 JSON（Keyman Core 式元数据自省）
//! - 所有导出经 `ffi_guard` 拦截 panic，禁止 Rust panic 穿过 FFI 边界
//!
//! M0 约束：每进程一个引擎；`heng_destroy` 之后的 librime 调用属未定义行为。

#![allow(clippy::not_unsafe_ptr_arg_deref)]

use crate::LockExt;
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;
use std::sync::atomic::Ordering;
use std::sync::{LazyLock, Mutex};

use crate::global::{default_config, engine, engine_with, SESSIONS};

pub type HengSession = u64; // 对应 heng.h 的 heng_session_t（uint64_t），0 表示无效

pub const HENG_TRUE: c_int = 1;
pub const HENG_FALSE: c_int = 0;

/// 当前 C ABI 版本（v11：新增 heng_sync_configure / heng_sync_set_enabled /
/// heng_sync_config / heng_sync_now / heng_sync_status / heng_installation_id）
pub const HENG_ABI_VERSION: c_int = 11;
/// 仍兼容的最低调用方 ABI（v4 起有 config API；更早调用方未验证）
pub const HENG_MIN_ABI_VERSION: c_int = 4;

// ---- 错误传递：最后一次错误的线程安全缓存 ----

static LAST_ERROR: Mutex<Option<CString>> = Mutex::new(None);

pub(crate) fn set_err<E: std::fmt::Display>(e: E) {
    let text = e.to_string();
    *LAST_ERROR.lock_unpoisoned() = Some(CString::new(text).unwrap_or_default());
}

fn clear_err() {
    *LAST_ERROR.lock_unpoisoned() = None;
}

/// 拦截 panic 的 FFI 守卫。`fallback` 在 panic 时作为返回值。
macro_rules! ffi_guard {
    ($fallback:expr, $body:block) => {
        match catch_unwind(AssertUnwindSafe(|| $body)) {
            Ok(v) => v,
            Err(_) => {
                set_err("heng-core 内部 panic（已拦截，未越过 FFI 边界）");
                $fallback
            }
        }
    };
}

// ---- 对外结构体：字段顺序与 include/heng.h 严格一致 ----

/// 与 heng.h 的 `HengContext` 一致。内存归 core，调用方用 `heng_free_context` 释放。
#[repr(C)]
pub struct HengContext {
    pub data_size: c_int,
    pub preedit: *mut c_char,
    pub cursor_pos: c_int,
    pub candidates: *mut *mut c_char, // 与 comments / labels 平行
    pub comments: *mut *mut c_char,   // 无注释的槽位为 NULL
    pub candidate_count: c_int,
    pub highlighted: c_int, // 当前页内高亮
    pub page_no: c_int,
    pub is_last_page: c_int,
    pub commit_text_preview: *mut c_char,
    /// v2 新增：选键标签（select_labels；缺省槽位为 NULL，调用方回退 select_keys/序号）
    pub labels: *mut *mut c_char,
    /// v3 新增：组合串高亮区间（已转换部分；sel_start == sel_end 表示无区间）
    pub sel_start: c_int,
    pub sel_end: c_int,
    /// v3 新增：选键序列（select_keys，如 "1234567890"；labels 缺省时的回退）
    pub select_keys: *mut c_char,
}

impl HengContext {
    fn zeroed() -> Self {
        Self {
            data_size: 0,
            preedit: ptr::null_mut(),
            cursor_pos: 0,
            candidates: ptr::null_mut(),
            comments: ptr::null_mut(),
            candidate_count: 0,
            highlighted: 0,
            page_no: 0,
            is_last_page: 0,
            commit_text_preview: ptr::null_mut(),
            labels: ptr::null_mut(),
            sel_start: 0,
            sel_end: 0,
            select_keys: ptr::null_mut(),
        }
    }
}

/// 与 heng.h 的 `HengStatus` 一致（v3 新增）。字符串内存归 core，用 `heng_free_status` 释放。
#[repr(C)]
pub struct HengStatus {
    pub data_size: c_int,
    pub schema_id: *mut c_char,
    pub schema_name: *mut c_char,
    pub is_ascii_mode: c_int,
    pub is_composing: c_int,
    pub is_disabled: c_int,
    pub is_full_shape: c_int,
}

impl HengStatus {
    fn zeroed() -> Self {
        Self {
            data_size: 0,
            schema_id: ptr::null_mut(),
            schema_name: ptr::null_mut(),
            is_ascii_mode: 0,
            is_composing: 0,
            is_disabled: 0,
            is_full_shape: 0,
        }
    }
}

/// 与 heng.h 的 `HengHello` 一致（v5 新增）。纯值结构，无堆分配。
#[repr(C)]
pub struct HengHello {
    pub data_size: c_int,
    pub abi_version: c_int,
    pub min_abi_version: c_int,
    pub reserved: [u64; 2],
}

/// 拿一个 ContextSnapshot 填充调用方结构体；失败时保持全 NULL 并返回 FALSE。
fn fill_context(out: *mut HengContext, snapshot: crate::engine::ContextSnapshot) -> c_int {
    if out.is_null() {
        return HENG_FALSE;
    }
    let count = snapshot.candidates.len();
    unsafe {
        (*out) = HengContext::zeroed();
        (*out).data_size = std::mem::size_of::<HengContext>() as c_int;
        (*out).cursor_pos = snapshot.cursor_pos;
        (*out).candidate_count = count as c_int;
        (*out).highlighted = snapshot.highlighted;
        (*out).page_no = snapshot.page_no;
        (*out).is_last_page = snapshot.is_last_page as c_int;

        // 这里给的是**原串**（音节间是空格）：cursor_pos / sel_start / sel_end
        // 都是它的字节偏移，外壳要按同一串算完偏移再换显示字符（见 Swift show()）
        (*out).preedit = match CString::new(snapshot.preedit) {
            Ok(c) => c.into_raw(),
            Err(_) => ptr::null_mut(),
        };
        (*out).commit_text_preview = match snapshot.commit_text_preview {
            Some(s) => CString::new(s).map_or(ptr::null_mut(), |c| c.into_raw()),
            None => ptr::null_mut(),
        };
        (*out).sel_start = snapshot.sel_start;
        (*out).sel_end = snapshot.sel_end;
        (*out).select_keys = CString::new(snapshot.select_keys)
            .map_or(ptr::null_mut(), |c| c.into_raw());

        if count == 0 {
            (*out).candidates = ptr::null_mut();
            (*out).comments = ptr::null_mut();
            return HENG_TRUE;
        }

        let mut texts: Vec<*mut c_char> = Vec::with_capacity(count);
        let mut notes: Vec<*mut c_char> = Vec::with_capacity(count);
        let mut labels: Vec<*mut c_char> = Vec::with_capacity(count);
        for c in &snapshot.candidates {
            texts.push(CString::new(c.text.clone()).map_or(ptr::null_mut(), |s| s.into_raw()));
            notes.push(match &c.comment {
                Some(s) => CString::new(s.clone()).map_or(ptr::null_mut(), |s| s.into_raw()),
                None => ptr::null_mut(),
            });
        }
        // labels 数量与 candidates 对齐，缺省槽位 NULL
        for i in 0..count {
            labels.push(
                snapshot
                    .select_labels
                    .get(i)
                    .and_then(|s| CString::new(s.clone()).ok())
                    .map_or(ptr::null_mut(), |s| s.into_raw()),
            );
        }
        (*out).candidates = texts.as_mut_ptr();
        (*out).comments = notes.as_mut_ptr();
        (*out).labels = labels.as_mut_ptr();
        std::mem::forget(texts);
        std::mem::forget(notes);
        std::mem::forget(labels);
    }
    HENG_TRUE
}

// ---- 生命周期 ----

/// 初始化引擎。传 NULL 使用默认运行时目录（`HENG_RUNTIME` 或 ./runtime）。
/// 返回 0 成功，-1 失败（`heng_last_error` 可取详情）。
#[no_mangle]
pub extern "C" fn heng_create(
    shared_data_dir: *const c_char,
    user_data_dir: *const c_char,
) -> c_int {
    ffi_guard!(-1, {
        clear_err();
        let mut config = default_config();
        unsafe {
            if !shared_data_dir.is_null() {
                if let Some(s) = cstr_to_string(shared_data_dir) {
                    config.shared_data_dir = Some(s.into());
                }
            }
            if !user_data_dir.is_null() {
                if let Some(s) = cstr_to_string(user_data_dir) {
                    config.user_data_dir = s.into();
                }
            }
        }
        match engine_with(config) {
            Ok(_) => {
                // 设置助手写完词库会置 reload 标记；这里起常驻监听（1s 一次 stat）
                crate::global::start_dict_watcher();
                0
            }
            Err(e) => {
                set_err(e);
                -1
            }
        }
    })
}

/// 销毁全部会话并 finalize librime。之后不得再调用任何 heng_*（M0 约束）。
#[no_mangle]
pub extern "C" fn heng_destroy() {
    ffi_guard!((), {
        clear_err();
        #[cfg(all(target_os = "windows", not(test)))]
        crate::clip_win::shutdown();
        if let Ok(engine) = engine_with(default_config()) {
            // ids() 快照后再逐个移除，避免遍历中修改自身；gapped ID 也不会漏
            for id in SESSIONS.ids() {
                SESSIONS.remove(engine, id);
            }
            engine.finalize();
        }
    })
}

#[no_mangle]
pub extern "C" fn heng_version() -> *const c_char {
    static VERSION: LazyLock<CString> =
        LazyLock::new(|| CString::new("heng-core 0.1.0").unwrap());
    ffi_guard!(ptr::null(), {
        let _ = &*VERSION; // 静态字符串进程生命周期有效
        match crate::global::engine() {
            Ok(e) => e.version().and_then(|v| CString::new(v).ok()).map_or_else(
                || VERSION.as_ptr(),
                |c| {
                    // 每次泄露一个小字符串以返回有效指针；version 调用频率极低，可接受
                    c.into_raw() as *const c_char
                },
            ),
            Err(_) => VERSION.as_ptr(),
        }
    })
}

/// 元数据自省（Keyman Core 式）：返回静态 JSON，调用方不得释放。
#[no_mangle]
pub extern "C" fn heng_describe() -> *const c_char {
    static DESCRIBE: LazyLock<CString> = LazyLock::new(|| {
        let json = serde_json::json!({
            "name": "heng-core",
            "abi_version": HENG_ABI_VERSION,
            "min_abi_version": HENG_MIN_ABI_VERSION,
            "version": env!("CARGO_PKG_VERSION"),
            "engine": "heng-engine",
            "commands": [
                "heng_create", "heng_destroy", "heng_version", "heng_describe",
                "heng_hello",
                "heng_start_session", "heng_end_session", "heng_set_session_owner",
                "heng_process_key", "heng_process_key_ex", "heng_simulate_key_sequence",
                "heng_get_context", "heng_free_context",
                "heng_commit_text", "heng_select_candidate_on_current_page",
                "heng_highlight_candidate_on_current_page", "heng_change_page",
                "heng_commit_composition", "heng_set_option", "heng_get_option",
                "heng_get_status", "heng_free_status",
                "heng_config_open", "heng_config_close",
                "heng_config_get_string", "heng_config_get_int", "heng_config_get_bool",
                "heng_config_begin_map", "heng_config_next", "heng_config_end",
                "heng_set_propagation_policy", "heng_get_propagation_policy",
                "heng_ui_sync", "heng_ui_hide", "heng_take_ui_commit", "heng_ui_mode_hint",
                "heng_get_input", "heng_get_caret_pos", "heng_set_caret_pos",
                "heng_sync_user_data", "heng_get_state_label_abbreviated",
                "heng_config_open_schema", "heng_config_get_double",
                "heng_clear", "heng_free_string", "heng_last_error",
                "heng_settings_show", "heng_settings_hide", "heng_settings_url",
                "heng_tools_show", "heng_tools_hide",
                "heng_emoji_show", "heng_emoji_hide",
                "heng_symbols_show", "heng_symbols_hide",
                "heng_sync_configure", "heng_sync_set_enabled", "heng_sync_config",
                "heng_sync_now", "heng_sync_status", "heng_installation_id"
            ]
        });
        CString::new(json.to_string()).unwrap()
    });
    DESCRIBE.as_ptr()
}

// ---- 会话 ----

/// 截图文字工具：喂一个按键给独立会话，返回这一轮的结果。
/// 与 heng_process_key_ex 同一套语义（UI 导航、上屏文本、候选快照）。
pub(crate) struct ShotTextSnap {
    pub commit: Option<String>,
    pub preedit: String,
    pub cands: Vec<String>,
    pub hl: i32,
}

pub(crate) fn shot_text_feed(session: HengSession, keysym: c_int, mask: c_int) -> ShotTextSnap {
    let mut commit_ptr: *mut c_char = ptr::null_mut();
    let mut ctx = HengContext::zeroed();
    ctx.data_size = std::mem::size_of::<HengContext>() as c_int;
    let _ = heng_process_key_ex(session, keysym, mask, &mut commit_ptr, &mut ctx);

    let commit = if commit_ptr.is_null() {
        None
    } else {
        let s = unsafe { CStr::from_ptr(commit_ptr) }
            .to_string_lossy()
            .into_owned();
        heng_free_string(commit_ptr);
        Some(s)
    };
    let preedit = if ctx.preedit.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(ctx.preedit) }
            .to_string_lossy()
            .into_owned()
    };
    let mut cands = Vec::new();
    if !ctx.candidates.is_null() {
        for i in 0..ctx.candidate_count.max(0) as usize {
            let p = unsafe { *ctx.candidates.add(i) };
            if p.is_null() {
                continue;
            }
            cands.push(unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned());
        }
    }
    let snap = ShotTextSnap {
        commit,
        preedit,
        cands,
        hl: ctx.highlighted,
    };
    heng_free_context(&mut ctx);
    snap
}

/// 截图文字工具：新建一个专用会话（与宿主会话隔离）。
/// 必须和 watcher 线程的 get_option / 会话遍历串行，否则 librime 会崩
/// （实测直接调 heng_start_session 时 UI 线程与 watcher 竞争 → SIGSEGV）。
pub(crate) fn shot_text_start() -> HengSession {
    aux_text_start("heng-shot-text")
}

/// 自绘控件里的内嵌输入（截图文字、表情窗搜索框）共用的独立会话。
/// app_id 只用于登记与按应用选项，不会碰宿主应用的输入状态。
pub(crate) fn aux_text_start(app: &str) -> HengSession {
    let Ok(engine) = engine() else { return 0 };
    let _gate = crate::sync::SESSION_GATE.lock_unpoisoned();
    let _op = crate::global::OP_LOCK.lock_unpoisoned();
    let Ok(session) = engine.create_session() else {
        return 0;
    };
    let rime_id = session.into_raw();
    let app = app.to_string();
    let handle = SESSIONS.insert(rime_id, Some(app.clone()));
    crate::global::apply_session_initial_state(engine, rime_id, Some(&app));
    handle
}

/// 结束截图文字工具用过的会话（同样要持锁，避免与 watcher 竞争）
pub(crate) fn shot_text_end(session: HengSession) {
    if session == 0 {
        return;
    }
    let Ok(engine) = engine() else { return };
    let _op = crate::global::OP_LOCK.lock_unpoisoned();
    SESSIONS.remove(engine, session);
}

/// 打开会话。app_id 仅用于登记（M0 不做按应用配置），成功返回会话句柄，0 失败。
///
/// v11：持 `sync::SESSION_GATE`。librime 的 sync 会 `CleanupAllSessions`
/// 摧毁全部会话，会话创建与本地导出合并互斥（网络拉取与上传在门闩外执行），
/// 不会出现「会话被摧毁但外壳仍持旧句柄」（docs/SYNC-PLAN.md §6）。
#[no_mangle]
pub extern "C" fn heng_start_session(app_id: *const c_char) -> HengSession {
    ffi_guard!(0, {
        clear_err();
        let app = unsafe { if app_id.is_null() { None } else { cstr_to_string(app_id) } };
        let engine = match engine() {
            Ok(e) => e,
            Err(e) => {
                set_err(e);
                return 0;
            }
        };
        let _gate = crate::sync::SESSION_GATE.lock_unpoisoned();
        match engine.create_session() {
            Ok(session) => {
                // into_raw 消费 Session 但不触发 Drop 销毁，librime 会话交注册表接管
                let rime_id = session.into_raw();
                let handle = SESSIONS.insert(rime_id, app.filter(|s| !s.is_empty()));
                // v6：新会话应用初始状态（持久化选项 → app_options）
                let owner = SESSIONS.owner(handle);
                let _guard = crate::global::OP_LOCK.lock_unpoisoned();
                crate::global::apply_session_initial_state(engine, rime_id, owner.as_deref());
                handle
            }
            Err(e) => {
                set_err(e);
                0
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn heng_end_session(session: HengSession) {
    ffi_guard!((), {
        if session == 0 {
            return;
        }
        if let Ok(engine) = engine() {
            SESSIONS.remove(engine, session);
        }
        // v11：最后一个会话结束且留有待合并标记 → 立即补跑一轮同步
        if SESSIONS.count() == 0 {
            crate::sync::notify_sessions_idle();
        }
    })
}

// ---- 热路径 ----

/// 截屏热键判定（不含副作用）：Ctrl+Shift+A / Ctrl+Alt+A / Ctrl+Alt+Shift+A。
///
/// 只认 Control 系：macOS 的 ⌘ 组合在应用菜单层就被处理，到不了输入法。
/// keyup 不触发；带 Super 的组合放行（不抢系统键）。
fn is_screenshot_hotkey(keysym: c_int, mask: c_int) -> bool {
    const XK_A: c_int = 0x61;
    const XK_A_UPPER: c_int = 0x41;
    const RELEASE_MASK: c_int = 1 << 30;
    const SHIFT: c_int = 1;
    const CTRL: c_int = 4;
    const ALT: c_int = 8;
    const SUPER: c_int = 0x40;
    if mask & RELEASE_MASK != 0 || (keysym != XK_A && keysym != XK_A_UPPER) {
        return false;
    }
    // Ctrl 必须按、且至少再带 Shift/Alt 之一
    mask & CTRL != 0 && mask & SUPER == 0 && mask & (SHIFT | ALT) != 0
}

/// 命中截屏热键：交给外壳（与软键盘 -6 同一条路）并吞掉按键。
fn screenshot_hotkey(session: HengSession, keysym: c_int, mask: c_int) -> bool {
    if !is_screenshot_hotkey(keysym, mask) {
        return false;
    }
    crate::ui::ui_trigger_screenshot(session);
    true
}

const KEY_TOGGLE_OPTIONS: [&str; 4] = [
    "ascii_mode",
    "traditionalization",
    "ascii_punct",
    "full_shape",
];

#[inline]
fn snapshot_toggle_options(engine: &crate::Engine, rime_id: usize) -> [bool; 4] {
    [
        engine.get_option(rime_id, KEY_TOGGLE_OPTIONS[0]).unwrap_or(false),
        engine.get_option(rime_id, KEY_TOGGLE_OPTIONS[1]).unwrap_or(false),
        engine.get_option(rime_id, KEY_TOGGLE_OPTIONS[2]).unwrap_or(false),
        engine.get_option(rime_id, KEY_TOGGLE_OPTIONS[3]).unwrap_or(false),
    ]
}

#[inline]
fn sync_toggled_options(engine: &crate::Engine, rime_id: usize, keysym: c_int, before: [bool; 4]) {
    const XK_CAPS_LOCK: c_int = 0xffe5;
    for (idx, opt) in KEY_TOGGLE_OPTIONS.iter().enumerate() {
        let after = engine.get_option(rime_id, opt).unwrap_or(false);
        if after != before[idx] {
            if *opt == "ascii_mode" && keysym == XK_CAPS_LOCK {
                // Caps Lock 引起的临时英文态不覆盖跨重启持久化配置
                continue;
            }
            crate::global::propagate_option(engine, rime_id, opt, after);
            crate::global::record_option_change(engine, opt, after);
        }
    }
}

/// 处理一个按键。返回 TRUE=已处理（组合串或上屏有变化），FALSE=未处理。
#[no_mangle]
pub extern "C" fn heng_process_key(session: HengSession, keysym: c_int, mask: c_int) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if session == 0 {
            return HENG_FALSE;
        }
        let engine = match engine() {
            Ok(e) => e,
            Err(e) => {
                set_err(e);
                return HENG_FALSE;
            }
        };
        let Some(rime_id) = SESSIONS.rime_id(session) else {
            set_err(format!("会话 {session} 不存在"));
            return HENG_FALSE;
        };
        crate::global::SESSIONS.touch(session);
        // 截屏热键要在 OP_LOCK 之前处理：外壳截屏会同步回调 UI（隐藏候选窗等），
        // 拿着锁进去有自锁风险
        if screenshot_hotkey(session, keysym, mask) {
            return HENG_TRUE;
        }
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        let opt_before = snapshot_toggle_options(engine, rime_id);
        match engine.process_key(rime_id, keysym, mask) {
            Ok(handled) => {
                sync_toggled_options(engine, rime_id, keysym, opt_before);
                handled as c_int
            }
            Err(e) => {
                set_err(e);
                HENG_FALSE
            }
        }
    })
}

/// 模拟一段按键序列（如 "nihao"、"nihao{space}"）。返回 TRUE=全部按键已处理。
#[no_mangle]
pub extern "C" fn heng_simulate_key_sequence(
    session: HengSession,
    key_sequence: *const c_char,
) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if session == 0 || key_sequence.is_null() {
            return HENG_FALSE;
        }
        let engine = match engine() {
            Ok(e) => e,
            Err(e) => {
                set_err(e);
                return HENG_FALSE;
            }
        };
        let Some(rime_id) = SESSIONS.rime_id(session) else {
            set_err(format!("会话 {session} 不存在"));
            return HENG_FALSE;
        };
        let seq = match unsafe { cstr_to_string(key_sequence) } {
            Some(s) => s,
            None => return HENG_FALSE,
        };
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        match engine.simulate_key_sequence(rime_id, &seq) {
            Ok(handled) => handled as c_int,
            Err(e) => {
                set_err(e);
                HENG_FALSE
            }
        }
    })
}

/// 取当前组合串与候选快照。成功后调用方必须用 `heng_free_context` 释放。
#[no_mangle]
pub extern "C" fn heng_get_context(session: HengSession, out: *mut HengContext) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if session == 0 || out.is_null() {
            return HENG_FALSE;
        }
        let engine = match engine() {
            Ok(e) => e,
            Err(e) => {
                set_err(e);
                return HENG_FALSE;
            }
        };
        let Some(rime_id) = SESSIONS.rime_id(session) else {
            set_err(format!("会话 {session} 不存在"));
            return HENG_FALSE;
        };
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        match engine.get_context(rime_id) {
            Ok(snapshot) => fill_context(out, snapshot),
            Err(e) => {
                set_err(e);
                HENG_FALSE
            }
        }
    })
}

/// 取待上屏文本。返回 TRUE 时 *out 为新分配字符串（`heng_free_string` 释放），无文本时 *out 为 NULL。
#[no_mangle]
pub extern "C" fn heng_commit_text(session: HengSession, out: *mut *mut c_char) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if session == 0 || out.is_null() {
            return HENG_FALSE;
        }
        unsafe { *out = ptr::null_mut() };
        let engine = match engine() {
            Ok(e) => e,
            Err(e) => {
                set_err(e);
                return HENG_FALSE;
            }
        };
        let Some(rime_id) = SESSIONS.rime_id(session) else {
            set_err(format!("会话 {session} 不存在"));
            return HENG_FALSE;
        };
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        match engine.get_commit(rime_id) {
            Ok(text) if !text.is_empty() => match CString::new(text) {
                Ok(c) => {
                    unsafe { *out = c.into_raw() };
                    HENG_TRUE
                }
                Err(e) => {
                    set_err(e);
                    HENG_FALSE
                }
            },
            Ok(_) => HENG_TRUE, // 无待上屏文本，*out 保持 NULL
            Err(e) => {
                set_err(e);
                HENG_FALSE
            }
        }
    })
}

/// 合成候选（原样上屏 / 手误纠正）不走 librime 选词：
/// 纠错项直接上屏它的文本，原样项提交当前输入串。
fn handle_synthetic_candidate(
    engine: &crate::engine::Engine,
    rime_id: crate::engine::RimeSessionId,
    index: usize,
) -> Option<c_int> {
    let snap = engine.get_context(rime_id).ok()?;
    let c = snap.candidates.get(index)?;
    if !(c.fallback || c.commit_text.is_some()) {
        return None;
    }
    if let Some(t) = c.commit_text.clone() {
        let _ = engine.clear_composition(rime_id);
        if let Some(h) = SESSIONS.handle_of(rime_id) {
            crate::ui::emit_commit(h, &t);
        }
        return Some(HENG_TRUE);
    }
    let _ = engine.commit_composition(rime_id);
    Some(HENG_TRUE)
}

/// 选中当前页第 index 个候选（0 基）。
#[no_mangle]
pub extern "C" fn heng_select_candidate_on_current_page(session: HengSession, index: c_int) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if session == 0 || index < 0 {
            return HENG_FALSE;
        }
        let engine = match engine() {
            Ok(e) => e,
            Err(e) => {
                set_err(e);
                return HENG_FALSE;
            }
        };
        let Some(rime_id) = SESSIONS.rime_id(session) else {
            set_err(format!("会话 {session} 不存在"));
            return HENG_FALSE;
        };
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        if let Some(r) = handle_synthetic_candidate(engine, rime_id, index as usize) {
            return r;
        }
        match engine.select_candidate_any(rime_id, index as usize, false) {
            Ok(done) => done as c_int,
            Err(e) => {
                set_err(e);
                HENG_FALSE
            }
        }
    })
}

/// 高亮当前页第 index 个候选（不提交；候选窗移动光标用）。
#[no_mangle]
pub extern "C" fn heng_highlight_candidate_on_current_page(
    session: HengSession,
    index: c_int,
) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if session == 0 || index < 0 {
            return HENG_FALSE;
        }
        let engine = match engine() {
            Ok(e) => e,
            Err(e) => {
                set_err(e);
                return HENG_FALSE;
            }
        };
        let Some(rime_id) = SESSIONS.rime_id(session) else {
            set_err(format!("会话 {session} 不存在"));
            return HENG_FALSE;
        };
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        match engine.highlight_candidate_on_current_page(rime_id, index as usize) {
            Ok(done) => done as c_int,
            Err(e) => {
                set_err(e);
                HENG_FALSE
            }
        }
    })
}

/// 翻页。backward 非 0 表示向前翻。
#[no_mangle]
pub extern "C" fn heng_change_page(session: HengSession, backward: c_int) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if session == 0 {
            return HENG_FALSE;
        }
        let engine = match engine() {
            Ok(e) => e,
            Err(e) => {
                set_err(e);
                return HENG_FALSE;
            }
        };
        let Some(rime_id) = SESSIONS.rime_id(session) else {
            set_err(format!("会话 {session} 不存在"));
            return HENG_FALSE;
        };
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        match engine.change_page(rime_id, backward != 0) {
            Ok(done) => done as c_int,
            Err(e) => {
                set_err(e);
                HENG_FALSE
            }
        }
    })
}

/// 绑定/改绑会话归属应用（焦点切换时调用；app_options 与开关传播的基础）。
/// 返回 0 成功，-1 失败（会话不存在）。
#[no_mangle]
pub extern "C" fn heng_set_session_owner(session: HengSession, app_id: *const c_char) -> c_int {
    ffi_guard!(-1, {
        if session == 0 || app_id.is_null() {
            return -1;
        }
        match unsafe { cstr_to_string(app_id) } {
            Some(app) if !app.is_empty() => {
                // 只登记归属，不重放任何选项。会话初值在新建时应用一次
                // （heng_start_session）；焦点切换是高频事件，Windows 外壳每换
                // 一个窗口都会调本函数，在这里重放会把用户刚切好的中英/简繁/
                // 全半角覆盖回持久化值，表现为「状态跟着应用变」。另两端外壳
                // 不调用本函数，状态由传播策略统一。
                SESSIONS.set_owner(session, app) as c_int - 1
            }
            _ => -1,
        }
    })
}

#[no_mangle]
pub extern "C" fn heng_clear(session: HengSession) {
    ffi_guard!((), {
        if session == 0 {
            return;
        }
        if let Ok(engine) = engine() {
            if let Some(rime_id) = SESSIONS.rime_id(session) {
                let _guard = crate::global::OP_LOCK.lock_unpoisoned();
                let _ = engine.clear_composition(rime_id);
            }
        }
    })
}

/// 提交当前组合串（上屏）。返回 TRUE=已产生提交。
#[no_mangle]
pub extern "C" fn heng_commit_composition(session: HengSession) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if session == 0 {
            return HENG_FALSE;
        }
        let engine = match engine() {
            Ok(e) => e,
            Err(e) => {
                set_err(e);
                return HENG_FALSE;
            }
        };
        let Some(rime_id) = SESSIONS.rime_id(session) else {
            set_err(format!("会话 {session} 不存在"));
            return HENG_FALSE;
        };
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        match engine.commit_composition(rime_id) {
            Ok(done) => done as c_int,
            Err(e) => {
                set_err(e);
                HENG_FALSE
            }
        }
    })
}

/// 设置会话选项。返回 TRUE=成功。
#[no_mangle]
pub extern "C" fn heng_set_option(
    session: HengSession,
    option: *const c_char,
    value: c_int,
) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if session == 0 || option.is_null() {
            return HENG_FALSE;
        }
        let engine = match engine() {
            Ok(e) => e,
            Err(e) => {
                set_err(e);
                return HENG_FALSE;
            }
        };
        let Some(rime_id) = SESSIONS.rime_id(session) else {
            set_err(format!("会话 {session} 不存在"));
            return HENG_FALSE;
        };
        let Some(name) = (unsafe { cstr_to_string(option) }) else {
            return HENG_FALSE;
        };
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        match engine.set_option(rime_id, &name, value != 0) {
            Ok(()) => {
                // v6：按策略广播到其它会话 + 名单内选项持久化（跨重启记忆）
                crate::global::propagate_option(engine, rime_id, &name, value != 0);
                crate::global::record_option_change(engine, &name, value != 0);
                HENG_TRUE
            }
            Err(e) => {
                set_err(e);
                HENG_FALSE
            }
        }
    })
}

/// 读取会话选项。返回 0/1；-1 表示失败（会话不存在或 API 缺失）。
#[no_mangle]
pub extern "C" fn heng_get_option(session: HengSession, option: *const c_char) -> c_int {
    ffi_guard!(-1, {
        if session == 0 || option.is_null() {
            return -1;
        }
        let engine = match engine() {
            Ok(e) => e,
            Err(e) => {
                set_err(e);
                return -1;
            }
        };
        let Some(rime_id) = SESSIONS.rime_id(session) else {
            set_err(format!("会话 {session} 不存在"));
            return -1;
        };
        let Some(name) = (unsafe { cstr_to_string(option) }) else {
            return -1;
        };
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        match engine.get_option(rime_id, &name) {
            Ok(v) => v as c_int,
            Err(e) => {
                set_err(e);
                -1
            }
        }
    })
}

/// 读样式布尔（weasel.custom.yaml style/<key>，源补丁直读）。
/// 返回 0/1；键不存在或读取失败返回 default_value。
/// 外壳用它决定是否内联推送 preedit（如 "inline_preedit"）——
/// 不读部署产物缓存，避免"改了开关但不重部署就读到旧值"。
#[no_mangle]
pub extern "C" fn heng_style_flag(key: *const c_char, default_value: c_int) -> c_int {
    ffi_guard!(default_value, {
        let Some(key) = (unsafe { cstr_to_string(key) }) else {
            return default_value;
        };
        let Ok(engine) = engine() else {
            return default_value;
        };
        let settings = crate::settings::Settings::new(engine);
        match settings.get_path(crate::settings::PATCH_WEASEL, &format!("style/{key}")) {
            Some(serde_yaml::Value::Bool(b)) => {
                if b {
                    1
                } else {
                    0
                }
            }
            _ => default_value,
        }
    })
}

/// 取会话状态快照。返回 TRUE 后调用方必须用 `heng_free_status` 释放。
#[no_mangle]
pub extern "C" fn heng_get_status(session: HengSession, out: *mut HengStatus) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if session == 0 || out.is_null() {
            return HENG_FALSE;
        }
        let engine = match engine() {
            Ok(e) => e,
            Err(e) => {
                set_err(e);
                return HENG_FALSE;
            }
        };
        let Some(rime_id) = SESSIONS.rime_id(session) else {
            set_err(format!("会话 {session} 不存在"));
            return HENG_FALSE;
        };
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        match engine.get_status(rime_id) {
            Ok(st) => unsafe {
                (*out) = HengStatus::zeroed();
                (*out).data_size = std::mem::size_of::<HengStatus>() as c_int;
                (*out).schema_id = CString::new(st.schema_id)
                    .map_or(ptr::null_mut(), |c| c.into_raw());
                (*out).schema_name = CString::new(st.schema_name)
                    .map_or(ptr::null_mut(), |c| c.into_raw());
                (*out).is_ascii_mode = st.is_ascii_mode as c_int;
                (*out).is_composing = st.is_composing as c_int;
                (*out).is_disabled = st.is_disabled as c_int;
                (*out).is_full_shape = st.is_full_shape as c_int;
                HENG_TRUE
            },
            Err(e) => {
                set_err(e);
                HENG_FALSE
            }
        }
    })
}

/// 释放 `heng_get_status` 填充的结构体。
#[no_mangle]
pub extern "C" fn heng_free_status(out: *mut HengStatus) {
    if out.is_null() {
        return;
    }
    unsafe {
        let st = &mut *out;
        if !st.schema_id.is_null() {
            drop(CString::from_raw(st.schema_id));
            st.schema_id = ptr::null_mut();
        }
        if !st.schema_name.is_null() {
            drop(CString::from_raw(st.schema_name));
            st.schema_name = ptr::null_mut();
        }
    }
}

// ---- v5：版本握手与热路径合并调用 ----

/// 版本握手。client_abi_version 当前不校验（预留）。返回 TRUE=已填充。
#[no_mangle]
pub extern "C" fn heng_hello(client_abi_version: c_int, out: *mut HengHello) -> c_int {
    ffi_guard!(HENG_FALSE, {
        let _ = client_abi_version; // 预留：未来 core 收窄兼容范围时据此拒绝
        if out.is_null() {
            return HENG_FALSE;
        }
        unsafe {
            (*out) = HengHello {
                data_size: std::mem::size_of::<HengHello>() as c_int,
                abi_version: HENG_ABI_VERSION,
                min_abi_version: HENG_MIN_ABI_VERSION,
                reserved: [0; 2],
            };
        }
        HENG_TRUE
    })
}

/// 热路径合并调用：process_key → commit_text → get_context 三合一，
/// 单次跨进程往返。out_commit / out_ctx 均可为 NULL。
#[no_mangle]
pub extern "C" fn heng_process_key_ex(
    session: HengSession,
    keysym: c_int,
    mask: c_int,
    out_commit: *mut *mut c_char,
    out_ctx: *mut HengContext,
) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if session == 0 {
            return HENG_FALSE;
        }
        if !out_commit.is_null() {
            unsafe { *out_commit = ptr::null_mut() };
        }
        let engine = match engine() {
            Ok(e) => e,
            Err(e) => {
                set_err(e);
                return HENG_FALSE;
            }
        };
        let Some(rime_id) = SESSIONS.rime_id(session) else {
            set_err(format!("会话 {session} 不存在"));
            return HENG_FALSE;
        };
        crate::global::SESSIONS.touch(session);
        // 截屏热键：和 heng_process_key 同一条判断，锁外触发（见那里的注释）
        if screenshot_hotkey(session, keysym, mask) {
            return HENG_TRUE;
        }
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        // 0. Caps Lock 开启时字母一律大写直出：不进组字流程，也就不会弹候选窗。
        //    锁定位沿用 librime/X 的 LockMask(1<<1)，外壳把 CapsLock 状态并入 mask。
        //    大写锁定期间 Shift 不改变大小写（中英切换也由外壳禁用），故只让
        //    Ctrl/Alt/Super 组合键绕开；其余输入一律大写。
        const LOCK_MASK: c_int = 1 << 1;
        const BLOCK_MODS: c_int = (1 << 2) | (1 << 3) | (1 << 6);
        if mask & LOCK_MASK != 0 && mask & BLOCK_MODS == 0 {
            if let Ok(b) = u8::try_from(keysym) {
                if b.is_ascii_alphabetic() {
                    // 大写字母不参与组字：丢掉未完成的组合串，直接上屏
                    let _ = engine.clear_composition(rime_id);
                    if !out_commit.is_null() {
                        if let Ok(c) = CString::new(vec![b.to_ascii_uppercase()]) {
                            unsafe { *out_commit = c.into_raw() };
                        }
                    }
                    return HENG_TRUE;
                }
            }
        }
        // 1. 自绘候选窗键盘语义（微信同款）。整段逻辑抽在 ui_nav_key 里，
        //    与 heng_ui_nav_key（macOS 专用入口）共用同一实现，避免两端漂移。
        //    keyup（RELEASE_MASK）不拦截，否则一次按键 = keydown+keyup 两次导航。
        let ui_nav = if mask & (1 << 30) == 0 {
            ui_nav_key(&engine, rime_id, keysym, mask)
        } else {
            false
        };
        // 2. 按键
        let opt_before = snapshot_toggle_options(engine, rime_id);
        let handled = if ui_nav {
            true
        } else {
            match engine.process_key(rime_id, keysym, mask) {
                Ok(h) => {
                    sync_toggled_options(engine, rime_id, keysym, opt_before);
                    h
                }
                Err(e) => {
                    set_err(e);
                    return HENG_FALSE;
                }
            }
        };
        // 3. 取走待上屏文本（消费语义）
        if !out_commit.is_null() {
            match engine.get_commit(rime_id) {
                Ok(text) if !text.is_empty() => match CString::new(text) {
                    Ok(c) => unsafe { *out_commit = c.into_raw() },
                    Err(e) => {
                        set_err(e);
                        return HENG_FALSE;
                    }
                },
                Ok(_) => {} // 无待上屏，*out_commit 保持 NULL
                Err(e) => {
                    set_err(e);
                    return HENG_FALSE;
                }
            }
        }
        // 4. 组合串与候选快照
        if !out_ctx.is_null() {
            match engine.get_context(rime_id) {
                Ok(snapshot) => {
                    if fill_context(out_ctx, snapshot) != HENG_TRUE {
                        return HENG_FALSE;
                    }
                }
                Err(e) => {
                    set_err(e);
                    return HENG_FALSE;
                }
            }
        }
        handled as c_int
    })
}

// ---- v6：行为统一层（传播策略；app_options 与持久化经既有入口生效） ----

/// 设置开关传播策略。policy: 0=per_session 1=per_app 2=global。
/// 返回 0 成功，-1 非法值。运行时设置优先于 heng.yaml 的初值。
#[no_mangle]
pub extern "C" fn heng_set_propagation_policy(policy: c_int) -> c_int {
    use crate::global::{POLICY_GLOBAL, POLICY_PER_APP, POLICY_PER_SESSION};
    ffi_guard!(-1, {
        match policy {
            POLICY_PER_SESSION | POLICY_PER_APP | POLICY_GLOBAL => {
                crate::global::PROPAGATION_POLICY.store(policy, Ordering::Relaxed);
                0
            }
            _ => -1,
        }
    })
}

/// 读取当前传播策略。返回 0/1/2；-1 引擎未初始化。
#[no_mangle]
pub extern "C" fn heng_get_propagation_policy() -> c_int {
    ffi_guard!(-1, {
        match engine() {
            Ok(_) => crate::global::PROPAGATION_POLICY.load(Ordering::Relaxed),
            Err(e) => {
                set_err(e);
                -1
            }
        }
    })
}

// ---- v6：自绘候选窗（M-P1；运行于 core 内部 UI 线程） ----

/// 同步候选窗：拉取会话 context，有候选则在屏幕 (x,y)（光标左下角）显示并刷新，
/// 无候选则隐藏。x11 不可用时静默失败（外壳可回退宿主候选窗）。
/// 返回 HENG_TRUE=已同步（显示或隐藏），HENG_FALSE=UI 不可用。
#[no_mangle]
pub extern "C" fn heng_ui_sync(session: HengSession, x: c_int, y: c_int) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if session == 0 {
            return HENG_FALSE;
        }
        let Some(rime_id) = SESSIONS.rime_id(session) else {
            return HENG_FALSE;
        };
        if !crate::ui::ensure_started() {
            return HENG_FALSE;
        }
        crate::ui::ui_sync(rime_id, x, y);
        HENG_TRUE
    })
}

/// 同步候选窗（扩展版，v8）：额外传入光标所在文本行的顶边 y（屏幕坐标）。
/// 展开面板向上翻转时以此为准（面板底边贴输入行上方，不遮输入行）。
/// 外壳未升级时仍用 heng_ui_sync（顶边按底边-40 估算）。
#[no_mangle]
pub extern "C" fn heng_ui_sync_ex(
    session: HengSession,
    x: c_int,
    caret_bottom: c_int,
    caret_top: c_int,
) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if session == 0 {
            return HENG_FALSE;
        }
        let Some(rime_id) = SESSIONS.rime_id(session) else {
            return HENG_FALSE;
        };
        if !crate::ui::ensure_started() {
            return HENG_FALSE;
        }
        crate::ui::ui_sync_ex(rime_id, x, caret_bottom, caret_top);
        HENG_TRUE
    })
}

/// 临时显示列表不会进入引擎候选、提交队列或学习记录。
pub(crate) struct LocalCandidates {
    pub session: HengSession,
    pub revision: u64,
    pub titles: Vec<String>,
    pub pick: extern "C" fn(HengSession, u64, c_int),
}

#[no_mangle]
pub extern "C" fn heng_ui_sync_local(
    session: HengSession, revision: u64, titles_json: *const c_char,
    x: c_int, bottom: c_int, top: c_int,
    pick: Option<extern "C" fn(HengSession, u64, c_int)>,
) -> c_int {
    ffi_guard!(HENG_FALSE, {
        let Some(rime_id) = SESSIONS.rime_id(session) else { return HENG_FALSE };
        let Some(pick) = pick else { return HENG_FALSE };
        if titles_json.is_null() { return HENG_FALSE; }
        let bytes = unsafe { CStr::from_ptr(titles_json) }.to_bytes();
        let Ok(titles) = serde_json::from_slice::<Vec<String>>(bytes) else { return HENG_FALSE };
        if titles.is_empty() || titles.iter().any(String::is_empty) || !crate::ui::ensure_started() {
            return HENG_FALSE;
        }
        let list = LocalCandidates { session, revision, titles, pick };
        crate::ui::ui_sync_local(rime_id, x, bottom, top, list) as c_int
    })
}

#[no_mangle]
pub extern "C" fn heng_ui_local_key(session: HengSession, revision: u64, keysym: c_int) -> c_int {
    ffi_guard!(-1, {
        if session == 0 || SESSIONS.rime_id(session).is_none() { return -1; }
        crate::ui::ui_local_key(session, revision, keysym)
    })
}

/// 打开设置窗口（v9；运行于 core 内部 UI 线程，窗口属于宿主进程）。
/// page = 初始页索引 0-5（0=输入方案 1=外观 2=快捷键 3=标点 4=词库 5=关于）。
#[no_mangle]
pub extern "C" fn heng_settings_show(page: c_int) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if !crate::ui::ensure_started() {
            return HENG_FALSE;
        }
        crate::ui::ui_settings_show(page);
        HENG_TRUE
    })
}

/// 软键盘按键转交外壳（v15）。
///
/// core 收到软键盘点击后不自己喂 librime，而是回调外壳，让外壳走「真实按键」
/// 那条链：内联预编辑（setMarkedText）、光标锚点、候选窗定位都挂在外壳的
/// 按键处理 + rimeUpdate 上。绕过去就会出现「字母不内联、候选窗不跟光标」。
pub type KeyHandler =
    extern "C" fn(ctx: *mut core::ffi::c_void, session: u64, keysym: c_int, mask: c_int);

static KEY_HANDLER: std::sync::Mutex<Option<(KeyHandler, usize)>> = std::sync::Mutex::new(None);

/// UI 线程调用：把按键交给外壳。返回 false = 外壳没注册，调用方自行兜底。
/// Windows 侧软键盘按键走系统输入队列（见 ui.rs 的 send_key），不经这条回调。
#[cfg_attr(target_os = "windows", allow(dead_code))]
pub(crate) fn shell_handle_key(session: u64, keysym: i32, mask: i32) -> bool {
    let cb = *KEY_HANDLER.lock_unpoisoned();
    match cb {
        Some((f, ctx)) => {
            f(ctx as *mut core::ffi::c_void, session, keysym, mask);
            true
        }
        None => false,
    }
}

/// 注册软键盘按键回调（v15）。传 NULL 注销，退回 core 内部直接注入。
#[no_mangle]
pub extern "C" fn heng_set_key_handler(cb: Option<KeyHandler>, ctx: *mut core::ffi::c_void) {
    *KEY_HANDLER.lock_unpoisoned() = cb.map(|f| (f, ctx as usize));
}

/// 截图完成回调（v16）：core 已裁剪并编码好 PNG（临时文件），外壳负责落盘/剪贴板。
/// action: 0 = 剪贴板+桌面（macOS 默认），1 = 保存到文件夹
pub type ShotHandler =
    extern "C" fn(ctx: *mut core::ffi::c_void, png_path: *const c_char, action: c_int);
static SHOT_HANDLER: std::sync::Mutex<Option<(ShotHandler, usize)>> =
    std::sync::Mutex::new(None);

pub(crate) fn fire_shot_done(path: &str, action: c_int) {
    let cb = *SHOT_HANDLER.lock_unpoisoned();
    if let Some((f, ctx)) = cb {
        if let Ok(c) = CString::new(path) {
            f(ctx as *mut core::ffi::c_void, c.as_ptr(), action);
        }
    }
}

/// 注册截图完成回调（v16）。传 NULL 注销。
#[no_mangle]
pub extern "C" fn heng_set_shot_handler(cb: Option<ShotHandler>, ctx: *mut core::ffi::c_void) {
    *SHOT_HANDLER.lock_unpoisoned() = cb.map(|f| (f, ctx as usize));
}

/// 打开截图选区覆盖窗（v16）。参数 = 冻结的全屏 PNG 路径（外壳用 portal 抓取）。
#[no_mangle]
pub extern "C" fn heng_shot_begin(png_path: *const c_char) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if png_path.is_null() {
            return HENG_FALSE;
        }
        let Ok(s) = (unsafe { CStr::from_ptr(png_path) }).to_str() else {
            return HENG_FALSE;
        };
        if !crate::ui::ensure_started() {
            return HENG_FALSE;
        }
        crate::ui::ui_shot_begin(s.to_string());
        HENG_TRUE
    })
}

/// 尺寸输入条是否在等键盘（v16）。外壳在 keyEvent 里先问这个，
/// 为真时把按键用 heng_shot_editor_key 转给 core，不上屏给应用。
#[no_mangle]
pub extern "C" fn heng_shot_editor_active() -> c_int {
    ffi_guard!(HENG_FALSE, {
        if crate::ui::ui_shot_editor_active() {
            HENG_TRUE
        } else {
            HENG_FALSE
        }
    })
}

/// 把按键转给尺寸输入条（v16）。
/// code：-1 退格 / -2 回车（应用）/ -3 Esc（收起）/ -4 Tab（切换宽高）/ 其它 = 字符码。
#[no_mangle]
pub extern "C" fn heng_shot_editor_key(code: c_int) -> c_int {
    ffi_guard!(HENG_FALSE, {
        crate::ui::ui_shot_editor_key(code);
        HENG_TRUE
    })
}

/// 外壳上报工具窗屏幕位置（v17）：斗图搜索时候选窗贴着搜索框显示。
/// win_id：3 = 符号窗，4 = 表情窗；坐标左上原点，单位与平台锚点一致
/// （macOS 点，Windows/Linux 设备像素）。
#[no_mangle]
pub extern "C" fn heng_tools_set_pos(win_id: c_int, x: c_int, y: c_int) -> c_int {
    ffi_guard!(HENG_FALSE, {
        crate::ui::ui_tools_set_pos(win_id, x, y);
        HENG_TRUE
    })
}

/// 表情窗斗图搜索框是否正在接收键盘（外壳 keyEvent 据此拦截）。
#[no_mangle]
pub extern "C" fn heng_tools_search_active() -> c_int {
    ffi_guard!(HENG_FALSE, {
        if crate::ui::ui_tools_search_active() {
            HENG_TRUE
        } else {
            HENG_FALSE
        }
    })
}

/// 把搜索框按键转给 core（keysym：ASCII / BackSpace / Return / Escape）。
#[no_mangle]
pub extern "C" fn heng_tools_search_key(keysym: c_int) -> c_int {
    ffi_guard!(HENG_FALSE, {
        crate::ui::ui_tools_search_key(keysym);
        HENG_TRUE
    })
}

/// 原生搜索框（macOS NSSearchField）回车提交查询串。
#[no_mangle]
pub extern "C" fn heng_tools_search_query(text: *const c_char) -> c_int {
    ffi_guard!(HENG_FALSE, {
        let Some(s) = (unsafe { cstr_to_string(text) }) else {
            return HENG_FALSE;
        };
        crate::ui::ui_tools_search_query(&s);
        HENG_TRUE
    })
}

/// 取消搜索框键盘态（切应用 / 窗口失焦时调用）。
#[no_mangle]
pub extern "C" fn heng_tools_search_cancel() -> c_int {
    ffi_guard!(HENG_FALSE, {
        crate::ui::ui_tools_search_cancel();
        HENG_TRUE
    })
}

/// 取字请求（core → 外壳）：参数 = 选区 PNG 临时文件路径（外壳识别完调 heng_ocr_result）。
pub type OcrHandler = extern "C" fn(ctx: *mut core::ffi::c_void, png_path: *const c_char);
static OCR_HANDLER: std::sync::Mutex<Option<(OcrHandler, usize)>> =
    std::sync::Mutex::new(None);

/// 通用文本动作（core → 外壳）：action 20 = 复制文本到剪贴板。
pub type TextHandler =
    extern "C" fn(ctx: *mut core::ffi::c_void, action: c_int, text: *const c_char);
static TEXT_HANDLER: std::sync::Mutex<Option<(TextHandler, usize)>> =
    std::sync::Mutex::new(None);

pub(crate) fn fire_ocr_request(path: &str) {
    let cb = *OCR_HANDLER.lock_unpoisoned();
    if let Some((f, ctx)) = cb {
        if let Ok(c) = CString::new(path) {
            f(ctx as *mut core::ffi::c_void, c.as_ptr());
        }
    }
}

pub(crate) fn fire_copy_text(text: &str) {
    let cb = *TEXT_HANDLER.lock_unpoisoned();
    if let Some((f, ctx)) = cb {
        if let Ok(c) = CString::new(text) {
            f(ctx as *mut core::ffi::c_void, 20, c.as_ptr());
        }
    }
}

/// 图片复制（action 21）：参数 = 本地图片文件路径，外壳按扩展名选 MIME。
pub(crate) fn fire_copy_image(path: &str) {
    let cb = *TEXT_HANDLER.lock_unpoisoned();
    if let Some((f, ctx)) = cb {
        if let Ok(c) = CString::new(path) {
            f(ctx as *mut core::ffi::c_void, 21, c.as_ptr());
        }
    }
}

/// 注册取字请求回调（v16）。传 NULL 注销。
#[no_mangle]
pub extern "C" fn heng_set_ocr_handler(cb: Option<OcrHandler>, ctx: *mut core::ffi::c_void) {
    *OCR_HANDLER.lock_unpoisoned() = cb.map(|f| (f, ctx as usize));
}

/// 注册文本动作回调（v16）：action 20 = 复制文本。
#[no_mangle]
pub extern "C" fn heng_set_text_handler(cb: Option<TextHandler>, ctx: *mut core::ffi::c_void) {
    *TEXT_HANDLER.lock_unpoisoned() = cb.map(|f| (f, ctx as usize));
}

/// 取字结果回填（v16，外壳 → core）：json 或 err 二选一，另一个传 NULL。
#[no_mangle]
pub extern "C" fn heng_ocr_result(json: *const c_char, err: *const c_char) -> c_int {
    ffi_guard!(HENG_FALSE, {
        let read = |p: *const c_char| -> Option<String> {
            if p.is_null() {
                return None;
            }
            unsafe { CStr::from_ptr(p) }
                .to_str()
                .ok()
                .map(|s| s.to_string())
        };
        let j = read(json);
        let e = read(err);
        crate::ui::ui_ocr_result(j, e);
        HENG_TRUE
    })
}

/// 打开软键盘（v14；PC 端自绘，长驻、不抢焦点）。
#[no_mangle]
pub extern "C" fn heng_vkbd_show() -> c_int {
    ffi_guard!(HENG_FALSE, {
        if !crate::ui::ensure_started() {
            return HENG_FALSE;
        }
        crate::ui::ui_vkbd_show();
        HENG_TRUE
    })
}

/// 关闭软键盘（v14）。
#[no_mangle]
pub extern "C" fn heng_vkbd_hide() -> c_int {
    ffi_guard!(HENG_FALSE, {
        crate::ui::ui_vkbd_hide();
        HENG_TRUE
    })
}

/// 切换软键盘（v14）：菜单项用，可见则关、否则开。
#[no_mangle]
pub extern "C" fn heng_vkbd_toggle() -> c_int {
    ffi_guard!(HENG_FALSE, {
        if !crate::ui::ensure_started() {
            return HENG_FALSE;
        }
        if crate::ui::ui_vkbd_visible() {
            crate::ui::ui_vkbd_hide();
        } else {
            crate::ui::ui_vkbd_show();
        }
        HENG_TRUE
    })
}

/// 关闭设置窗口（v9）。
#[no_mangle]
pub extern "C" fn heng_settings_hide() -> c_int {
    ffi_guard!(HENG_FALSE, {
        crate::ui::ui_settings_hide();
        HENG_TRUE
    })
}

/// 打开工具窗口（v12；长驻、手动关闭，宿主可绑快捷键）。
/// tab = 0 最近使用 / 1 表情 / 2 符号（最近为空时 UI 侧自动落到表情）。
/// 窗口不夺焦点，点击格子连续上屏。
#[no_mangle]
pub extern "C" fn heng_tools_show(tab: c_int) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if !crate::ui::ensure_started() {
            return HENG_FALSE;
        }
        crate::ui::ui_tools_show(tab.max(0) as usize);
        HENG_TRUE
    })
}

/// 打开表情窗口（v13）。长驻、手动关闭、不夺焦点。
#[no_mangle]
pub extern "C" fn heng_emoji_show() -> c_int {
    ffi_guard!(HENG_FALSE, {
        if !crate::ui::ensure_started() {
            return HENG_FALSE;
        }
        crate::ui::ui_pane_show(0);
        HENG_TRUE
    })
}

/// 打开符号窗口（v13）。与表情窗互相独立，可同时打开。
#[no_mangle]
pub extern "C" fn heng_symbols_show() -> c_int {
    ffi_guard!(HENG_FALSE, {
        if !crate::ui::ensure_started() {
            return HENG_FALSE;
        }
        crate::ui::ui_pane_show(1);
        HENG_TRUE
    })
}

/// 关闭表情窗口（v13）。
#[no_mangle]
pub extern "C" fn heng_emoji_hide() -> c_int {
    ffi_guard!(HENG_FALSE, {
        crate::ui::ui_pane_hide(0);
        HENG_TRUE
    })
}

/// 关闭符号窗口（v13）。
#[no_mangle]
pub extern "C" fn heng_symbols_hide() -> c_int {
    ffi_guard!(HENG_FALSE, {
        crate::ui::ui_pane_hide(1);
        HENG_TRUE
    })
}

/// 登记当前有焦点的会话（v13）：工具窗点击的上屏文本投给它，传 0 表示无焦点。
/// 焦点信息只在宿主侧存在，core 自己拿不到 —— 不登记时退回「最近用过的会话」，
/// 焦点换到别的应用后字符就会落到上一处。
#[no_mangle]
pub extern "C" fn heng_ui_set_active_session(session: HengSession) {
    ffi_guard!((), {
        crate::ui::set_active_session(session);
    })
}

#[no_mangle]
pub extern "C" fn heng_tools_hide() -> c_int {
    ffi_guard!(HENG_FALSE, {
        crate::ui::ui_tools_hide();
        HENG_TRUE
    })
}

/// 注册 macOS 窗口后端回调（M-P4）。cb 为空指针时注销。
///
/// core 只负责 slint 渲染，窗口创建/定位/贴帧交给外壳在主线程执行
/// （AppKit 的窗口调用必须在主线程，而 UI 线程是 core 自己 spawn 的 Rust 线程）。
/// 仅 macOS 有效；另两端由 core 各自的 backend 直连平台，不经过这里。
#[cfg(target_os = "macos")]
#[no_mangle]
pub extern "C" fn heng_set_window_handler(
    cb: Option<crate::ui::mac_backend::WindowCb>,
    ctx: *mut core::ffi::c_void,
) -> c_int {
    ffi_guard!(HENG_FALSE, {
        crate::ui::mac_backend::set_window_handler(cb, ctx);
        HENG_TRUE
    })
}

#[cfg(not(target_os = "macos"))]
#[no_mangle]
pub extern "C" fn heng_set_window_handler(
    _cb: *const core::ffi::c_void,
    _ctx: *mut core::ffi::c_void,
) -> c_int {
    HENG_FALSE
}

/// 外壳上报主屏尺寸与缩放（M-P4）。仅 macOS 有效。
#[cfg(target_os = "macos")]
#[no_mangle]
pub extern "C" fn heng_set_screen_info(width: u32, height: u32, scale: f32) {
    crate::ui::mac_backend::set_screen_info(width as i32, height as i32, scale);
}

#[cfg(not(target_os = "macos"))]
#[no_mangle]
pub extern "C" fn heng_set_screen_info(_width: u32, _height: u32, _scale: f32) {}

/// 外壳上报所在显示器的工作区上下边界（设备像素，**左上原点**，与 core
/// 三端统一坐标系一致）。仅 macOS 有效。
///
/// 用途：展开候选面板时判断「光标下方还放不放下」——放不下就向上翻转
/// （微信同款）。Windows 与 Linux 各自能直接查系统 API
/// （`MonitorFromPoint`+`GetMonitorInfoW` / x11rb randr CRTC），
/// macOS 的等价信息只能在主线程从 AppKit 取，故由外壳上报。
///
/// 取 `NSScreen.visibleFrame` 而非 `frame`：前者已排除 Dock 与菜单栏，
/// 语义与 Windows 的 `rcWork` 一致；用整屏高度会在光标贴底时误判
/// 「下方还有空间」，面板实际会被 Dock 盖住。
///
/// 显示器插拔 / Dock 显隐 / 菜单栏高度变化时应重新上报。
#[cfg(target_os = "macos")]
#[no_mangle]
pub extern "C" fn heng_set_work_area(top: i32, bottom: i32) {
    crate::ui::mac_backend::set_work_area(top, bottom);
}

#[cfg(not(target_os = "macos"))]
#[no_mangle]
pub extern "C" fn heng_set_work_area(_top: i32, _bottom: i32) {}

/// 外壳上报 inline_preedit 开关（"字母区内嵌到宿主输入区"）。
/// macOS 专用：core 不能自己读 weasel.custom.yaml（Windows 端补丁文件，
/// macOS 上不存在），否则外壳插宿主区、core 条内也画，一份字母显两处。
/// 其他平台继续由 core 直读 weasel.custom.yaml（weasel/fcitx5 正统配置源）。
#[cfg(target_os = "macos")]
#[no_mangle]
pub extern "C" fn heng_set_inline_preedit(on: c_int) {
    crate::ui::mac_backend::set_inline_preedit(on != 0);
}

#[cfg(not(target_os = "macos"))]
#[no_mangle]
pub extern "C" fn heng_set_inline_preedit(_on: c_int) {}

/// 外壳上报指针事件（M-P4）。仅 macOS 有效。
#[cfg(target_os = "macos")]
#[no_mangle]
pub extern "C" fn heng_push_pointer_event(
    win: u8,
    kind: u8,
    x: f32,
    y: f32,
    dx: f32,
    dy: f32,
) {
    crate::ui::mac_backend::push_pointer(win, kind, x, y, dx, dy);
}

#[cfg(not(target_os = "macos"))]
#[no_mangle]
pub extern "C" fn heng_push_pointer_event(
    _win: u8,
    _kind: u8,
    _x: f32,
    _y: f32,
    _dx: f32,
    _dy: f32,
) {
}

/// 注册「服务级动作」回调（v10）。cb 为空指针时注销。
///
/// 设置页「服务」页的重启服务 / 退出服务 / 打开程序目录这三个动作 core 自己
/// 做不了（core 是宿主加载的 DLL，重启/退出的是宿主进程），只能把意图抛给
/// 外壳。`action` 取值见 `SERVICE_*`。
///
/// 回调在 core UI 线程同步执行，实现方只应做投递（post 消息 / 排队）。
#[no_mangle]
pub extern "C" fn heng_set_service_handler(
    cb: Option<crate::ui::ServiceHandler>,
    ctx: *mut core::ffi::c_void,
) -> c_int {
    ffi_guard!(HENG_FALSE, {
        *crate::ui::SERVICE_HANDLER.lock_unpoisoned() = cb.map(|f| (f, ctx as usize));
        HENG_TRUE
    })
}

pub type PersonalReplyFn =
    extern "C" fn(reply_ctx: *mut core::ffi::c_void, ok: c_int, json: *const c_char);
pub type PersonalHandlerFn = extern "C" fn(
    ctx: *mut core::ffi::c_void,
    cmd: *const c_char,
    args_json: *const c_char,
    reply: Option<PersonalReplyFn>,
    reply_ctx: *mut core::ffi::c_void,
);

static PERSONAL_HANDLER: std::sync::LazyLock<std::sync::Mutex<Option<(PersonalHandlerFn, usize)>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(None));

/// 注册本机个人信息补全的设置页 API 处理器（由 macOS 外壳注册，设置窗口内嵌页面直接读写）。
#[no_mangle]
pub extern "C" fn heng_set_personal_handler(
    cb: Option<PersonalHandlerFn>,
    ctx: *mut core::ffi::c_void,
) -> c_int {
    ffi_guard!(HENG_FALSE, {
        *PERSONAL_HANDLER.lock_unpoisoned() = cb.map(|f| (f, ctx as usize));
        HENG_TRUE
    })
}

pub(crate) fn has_personal_handler() -> bool {
    PERSONAL_HANDLER.lock_unpoisoned().is_some()
}

pub(crate) fn call_personal_handler(
    cmd: &str,
    args: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let handler = *PERSONAL_HANDLER.lock_unpoisoned();
    let Some((cb, ctx)) = handler else {
        return Err("当前平台未启用个人信息补全".to_string());
    };
    let c_cmd = CString::new(cmd).map_err(|_| "命令非法".to_string())?;
    let args_str = serde_json::to_string(args).unwrap_or_else(|_| "{}".to_string());
    let c_args = CString::new(args_str).map_err(|_| "参数非法".to_string())?;

    struct ReplySlot {
        result: Option<Result<serde_json::Value, String>>,
    }
    extern "C" fn on_reply(reply_ctx: *mut core::ffi::c_void, ok: c_int, json: *const c_char) {
        if reply_ctx.is_null() {
            return;
        }
        let slot = unsafe { &mut *(reply_ctx as *mut ReplySlot) };
        let text = if json.is_null() {
            String::new()
        } else {
            unsafe { CStr::from_ptr(json) }.to_string_lossy().into_owned()
        };
        if ok != 0 {
            slot.result = Some(
                serde_json::from_str(&text)
                    .map_err(|e| format!("个人信息接口返回格式错误: {e}")),
            );
        } else {
            slot.result = Some(Err(if text.is_empty() {
                "操作失败".to_string()
            } else {
                text
            }));
        }
    }

    let mut slot = ReplySlot { result: None };
    cb(
        ctx as *mut core::ffi::c_void,
        c_cmd.as_ptr(),
        c_args.as_ptr(),
        Some(on_reply),
        (&mut slot as *mut ReplySlot).cast(),
    );
    slot.result.unwrap_or_else(|| Err("宿主未返回结果".to_string()))
}

/// 导入一个细胞词库文件（v16）：外壳弹文件选择器后回调此函数。
///
/// 成功返回导入的词条数；失败返回 -1，失败原因通过设置窗页头提示给出。
#[no_mangle]
pub extern "C" fn heng_dict_import(path: *const c_char) -> c_int {
    ffi_guard!(-1, {
        if path.is_null() {
            return -1;
        }
        let Ok(s) = (unsafe { CStr::from_ptr(path) }).to_str() else {
            return -1;
        };
        if s.is_empty() {
            return -1;
        }
        let Ok(eng) = engine() else { return -1 };
        let user = eng.user_data_dir().to_path_buf();
        let files = [std::path::PathBuf::from(s)];
        crate::ui::ui_log(&format!("heng_dict_import: {s}"));
        match crate::dict_pack::import_files(&user, eng.shared_data_dir(), &files) {
            Ok(v) if !v.is_empty() => {
                // 部署要 1~2 秒，不能压在外壳主线程（会卡输入）；后台跑并重建会话
                std::thread::spawn(|| {
                    if let Ok(e) = crate::global::engine() {
                        crate::global::deploy_and_reload(e);
                    }
                });
                let r = &v[0];
                let (name, n, skipped) = (&r.name, r.entries, r.skipped);
                crate::ui::ui_log(&format!(
                    "heng_dict_import ok: {name} {n} 条 skipped={skipped}"
                ));
                crate::ui::ui_settings_show_notice(
                    crate::ui::PAGE_DICT_FOR_MENU,
                    if skipped {
                        format!("词库「{name}」之前导入过，已跳过")
                    } else {
                        format!("已导入 {name}（{n} 条）")
                    },
                );
                n as c_int
            }
            Ok(_) => {
                crate::ui::ui_settings_show_notice(
                    crate::ui::PAGE_DICT_FOR_MENU,
                    "没有可导入的词条".into(),
                );
                -1
            }
            Err(e) => {
                crate::ui::ui_settings_show_notice(
                    crate::ui::PAGE_DICT_FOR_MENU,
                    format!("导入失败：{e}"),
                );
                -1
            }
        }
    })
}

/// 在资源管理器中打开某个目录（v10）。
///
/// 供设置页「服务」页的「打开用户目录 / 程序目录 / 日志目录」使用。
/// `dir` 为 UTF-8 路径。目录不存在则返回 FALSE。
#[no_mangle]
pub extern "C" fn heng_open_dir(dir: *const c_char) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if dir.is_null() {
            return HENG_FALSE;
        }
        let Ok(s) = (unsafe { std::ffi::CStr::from_ptr(dir) }).to_str() else {
            return HENG_FALSE;
        };
        let p = std::path::Path::new(s);
        if s.is_empty() || !p.is_dir() {
            return HENG_FALSE;
        }
        crate::ui::open_in_explorer(p);
        HENG_TRUE
    })
}

/// 隐藏候选窗（焦点离开/清空组合串时调用）。始终返回 HENG_TRUE。
#[no_mangle]
pub extern "C" fn heng_ui_hide() -> c_int {
    ffi_guard!(HENG_TRUE, {
        crate::ui::ui_hide();
        HENG_TRUE
    })
}

/// 候选窗键盘导航（**仅 macOS 外壳使用**）。
///
/// 返回 HENG_TRUE 表示该按键已被候选窗导航消费（调用方不应再交给 librime），
/// HENG_FALSE 表示未消费、按键应继续走普通输入流程。
///
/// 为什么不复用 heng_process_key_ex：那个是 Windows/Linux 的热路径，一次调用
/// 就完成「导航 + 按键 + 取commit + 取 context」，签名与调用时机都绑在那套
/// 请求-响应模型上。macOS 的 IMK 是同步回调、没有跨进程往返，且方向键走
/// didCommand(by:) 而非 handle(_:)，塞进 _ex 会让两端时序耦合。
/// 内部逻辑与 _ex 共用 ui_nav_key，两端行为不会漂移。
#[no_mangle]
pub extern "C" fn heng_ui_nav_key(session: HengSession, keysym: c_int, mask: c_int) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if session == 0 {
            return HENG_FALSE;
        }
        if !crate::ui::ensure_started() {
            return HENG_FALSE;
        }
        let Ok(engine) = engine() else {
            return HENG_FALSE;
        };
        let Some(rime_id) = SESSIONS.rime_id(session) else {
            return HENG_FALSE;
        };
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        // keyup 不消费：否则一次按键 = keydown+keyup 两次导航（跳两格）
        if mask & (1 << 30) != 0 {
            return HENG_FALSE;
        }
        if ui_nav_key(&engine, rime_id, keysym, mask) {
            HENG_TRUE
        } else {
            HENG_FALSE
        }
    })
}

/// 候选格点击选中（**仅 macOS 外壳使用**）。
///
/// 外壳在候选窗上做完自己的命中测试后，把全局候选下标传进来；
/// 返回 HENG_TRUE 表示已提交上屏。外壳负责在返回后调用
/// heng_take_ui_commit 或依赖已注册的 heng_set_commit_handler 取文本。
///
/// 与 heng_select_candidate_on_current_page 的区别：那个按「页内序号」，
/// 本函数按**全局下标**（横条/面板的格子顺序），与 UI 线程的格子模型一致。
#[no_mangle]
pub extern "C" fn heng_ui_click_candidate(session: HengSession, index: c_int) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if session == 0 || index < 0 {
            return HENG_FALSE;
        }
        if !crate::ui::ensure_started() {
            return HENG_FALSE;
        }
        let Ok(engine) = engine() else {
            return HENG_FALSE;
        };
        let Some(rime_id) = SESSIONS.rime_id(session) else {
            return HENG_FALSE;
        };
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        if let Some(r) = handle_synthetic_candidate(engine, rime_id, index as usize) {
            return r;
        }
        match engine.select_candidate_any(rime_id, index as usize, true) {
            Ok(true) => HENG_TRUE,
            Ok(false) => HENG_FALSE,
            Err(e) => {
                set_err(e);
                HENG_FALSE
            }
        }
    })
}

/// 中英切换瞬态提示（Shift 切换后调用）：显示大字「中」/「A」约 1 秒。
#[no_mangle]
pub extern "C" fn heng_ui_mode_hint(ascii: c_int) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if !crate::ui::ensure_started() {
            return HENG_FALSE;
        }
        crate::ui::ui_mode_hint(ascii != 0);
        HENG_TRUE
    })
}

/// 中英切换瞬态提示（v9 追加，带锚点坐标）：气泡显示在光标行顶上方。
/// x < 0 时回退到内部记忆锚点（与 heng_ui_sync_ex 同坐标系）。
#[no_mangle]
pub extern "C" fn heng_ui_mode_hint_ex(
    ascii: c_int,
    x: c_int,
    caret_bottom: c_int,
    caret_top: c_int,
) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if !crate::ui::ensure_started() {
            return HENG_FALSE;
        }
        crate::ui::ui_mode_hint_ex(
            ascii != 0,
            if x < 0 { None } else { Some((x, caret_bottom, caret_top)) },
        );
        HENG_TRUE
    })
}

/// 注册「UI 点击上屏」回调。cb 为空指针时注销（退回轮询取语义）。
///
/// 鼠标点击选词这条路径没有任何按键事件伴随，而 weasel 的 IPC 是严格
/// 请求-响应模型（无server→client 推送通道），`_Respond` 只在按键时被
/// 调用 → 点击产生的 commit 永远没人取，候选窗关了但字不上屏。注册本回调
/// 后 core 选词完立即调用，跨端行为一致。
///
/// 回调在 core UI 线程同步执行，实现方只应做投递（post 消息 / 排队），
/// 不要阻塞或反向长时间持有 core 锁。text 为 UTF-8、以 NUL 结尾，
/// 仅在回调期间有效，需自存。
#[no_mangle]
pub extern "C" fn heng_set_commit_handler(
    cb: Option<crate::ui::CommitHandler>,
    ctx: *mut core::ffi::c_void,
) -> c_int {
    ffi_guard!(HENG_FALSE, {
        *crate::ui::COMMIT_HANDLER.lock_unpoisoned() = cb.map(|f| (f, ctx as usize));
        HENG_TRUE
    })
}

/// 取走 UI 点击产生的待上屏文本（消费语义）。返回 HENG_TRUE 且 *out 非 NULL
/// 表示有文本（heng_free_string 释放）；否则 *out 为 NULL。
///
/// 仅在外壳未注册 heng_set_commit_handler 时才有内容（注册后 core 直接回调，
/// 此接口返回空）。保留供轮询式外壳与调试使用。
#[no_mangle]
pub extern "C" fn heng_take_ui_commit(session: HengSession, out: *mut *mut c_char) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if session == 0 || out.is_null() {
            return HENG_FALSE;
        }
        unsafe { *out = ptr::null_mut() };
        let mut pend = crate::ui::PENDING_UI_COMMITS.lock_unpoisoned();
        // 先按会话找；找不到就退到队首（最老的一条）。软键盘点击时 core 只能
        // 猜投递目标，猜错会让文本躺在别的会话名下，退队首才能保证取用方
        // （前台外壳）把它插进当前焦点文档，而不是留下一条永远取不走的记录。
        let idx = pend
            .iter()
            .position(|(h, _)| *h == session)
            .or(if pend.is_empty() { None } else { Some(0) });
        if let Some(i) = idx {
            let (_, text) = pend.remove(i);
            drop(pend);
            if let Ok(c) = CString::new(text) {
                unsafe { *out = c.into_raw() };
                return HENG_TRUE;
            }
        }
        HENG_FALSE
    })
}

// ---- 配置读取（librime RimeConfig 直通；句柄 = RimeConfig 内部指针） ----

/// 与 librime `RimeConfigIterator` 二进制兼容（前 5 字段同序同型），
/// 尾部 reserved 供前向扩展；key/path 指向 librime 内部内存，close/end 前有效。
#[repr(C)]
pub struct HengConfigIterator {
    pub list: *mut c_void,
    pub map: *mut c_void,
    pub index: c_int,
    pub key: *const c_char,
    pub path: *const c_char,
    pub reserved: [u64; 4],
}

/// 打开配置（如 "weasel"、"default"）。返回句柄，NULL 失败（引擎未初始化或配置不存在）。
#[no_mangle]
pub extern "C" fn heng_config_open(config_id: *const c_char) -> *mut c_void {
    ffi_guard!(ptr::null_mut(), {
        if let Err(e) = engine() {
            set_err(e);
            return ptr::null_mut();
        }
        let Some(id) = (unsafe { cstr_to_string(config_id) }) else {
            return ptr::null_mut();
        };
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        match engine().unwrap().config_open(&id) {
            Ok(config) => config.ptr,
            Err(e) => {
                set_err(e);
                ptr::null_mut()
            }
        }
    })
}

/// 关闭配置。之后句柄失效。
#[no_mangle]
pub extern "C" fn heng_config_close(config: *mut c_void) {
    ffi_guard!((), {
        if config.is_null() {
            return;
        }
        if let Ok(engine) = engine() {
            let _guard = crate::global::OP_LOCK.lock_unpoisoned();
            let mut cfg = crate::engine::RimeConfig { ptr: config };
            engine.config_close(&mut cfg);
        }
    })
}

/// 读字符串。
/// 返回：>0 且 < buf_len = 已写入 buf 的字节数（不含 NUL）；
///       > buf_len = 键存在但缓冲不足（未写入，返回所需长度含 NUL）；
///       0 = 键不存在 / 参数无效。
#[no_mangle]
pub extern "C" fn heng_config_get_string(
    config: *mut c_void,
    key: *const c_char,
    buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    ffi_guard!(0, {
        if config.is_null() || key.is_null() || buf_len <= 0 {
            return 0;
        }
        let Ok(engine) = engine() else {
            return 0;
        };
        let Some(k) = (unsafe { cstr_to_string(key) }) else {
            return 0;
        };
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        let cfg = crate::engine::RimeConfig { ptr: config };
        let mut tmp = vec![0u8; buf_len as usize];
        match engine.config_get_string(&cfg, &k, &mut tmp) {
            // 缓冲足够（含 NUL 后仍放得下）：tmp 已填充，拷给调用方
            Some(len) if (len as c_int) < buf_len => {
                unsafe {
                    std::ptr::copy_nonoverlapping(tmp.as_ptr(), buf as *mut u8, len + 1);
                }
                len as c_int
            }
            // 键存在但缓冲不足：不写入，返回所需长度（含 NUL）
            Some(len) => (len + 1) as c_int,
            None => 0,
        }
    })
}

/// 读整数。返回 1 命中（*out 已填），0 未命中 / 参数无效。
#[no_mangle]
pub extern "C" fn heng_config_get_int(
    config: *mut c_void,
    key: *const c_char,
    out: *mut c_int,
) -> c_int {
    ffi_guard!(0, {
        if config.is_null() || key.is_null() || out.is_null() {
            return 0;
        }
        let Ok(engine) = engine() else {
            return 0;
        };
        let Some(k) = (unsafe { cstr_to_string(key) }) else {
            return 0;
        };
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        let cfg = crate::engine::RimeConfig { ptr: config };
        match engine.config_get_int(&cfg, &k) {
            Some(v) => unsafe {
                *out = v;
                1
            },
            None => 0,
        }
    })
}

/// 读布尔。返回 1 命中（*out 已填 0/1），0 未命中 / 参数无效。
#[no_mangle]
pub extern "C" fn heng_config_get_bool(
    config: *mut c_void,
    key: *const c_char,
    out: *mut c_int,
) -> c_int {
    ffi_guard!(0, {
        if config.is_null() || key.is_null() || out.is_null() {
            return 0;
        }
        let Ok(engine) = engine() else {
            return 0;
        };
        let Some(k) = (unsafe { cstr_to_string(key) }) else {
            return 0;
        };
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        let cfg = crate::engine::RimeConfig { ptr: config };
        match engine.config_get_bool(&cfg, &k) {
            Some(v) => unsafe {
                *out = v as c_int;
                1
            },
            None => 0,
        }
    })
}

/// 开始遍历 `key` 下直属子键（map）。返回 1 成功（iter 已初始化），0 失败。
#[no_mangle]
pub extern "C" fn heng_config_begin_map(
    config: *mut c_void,
    key: *const c_char,
    iter: *mut HengConfigIterator,
) -> c_int {
    ffi_guard!(0, {
        if config.is_null() || key.is_null() || iter.is_null() {
            return 0;
        }
        let Ok(engine) = engine() else {
            return 0;
        };
        let Some(k) = (unsafe { cstr_to_string(key) }) else {
            return 0;
        };
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        let cfg = crate::engine::RimeConfig { ptr: config };
        let rime_iter = iter as *mut crate::engine::RimeConfigIterator;
        unsafe { engine.config_begin_map(&cfg, &k, rime_iter) as c_int }
    })
}

/// 遍历下一项。返回 1 有项（iter.key/iter.path 可读），0 结束。
#[no_mangle]
pub extern "C" fn heng_config_next(iter: *mut HengConfigIterator) -> c_int {
    ffi_guard!(0, {
        if iter.is_null() {
            return 0;
        }
        let Ok(engine) = engine() else {
            return 0;
        };
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        let rime_iter = iter as *mut crate::engine::RimeConfigIterator;
        unsafe { engine.config_next(rime_iter) as c_int }
    })
}

/// 结束遍历（释放迭代器资源）。
#[no_mangle]
pub extern "C" fn heng_config_end(iter: *mut HengConfigIterator) {
    ffi_guard!((), {
        if iter.is_null() {
            return;
        }
        if let Ok(engine) = engine() {
            let _guard = crate::global::OP_LOCK.lock_unpoisoned();
            let rime_iter = iter as *mut crate::engine::RimeConfigIterator;
            unsafe { engine.config_end(rime_iter) };
        }
    })
}

// ---- v7：Squirrel 外壳所需增量 ----

/// 取当前组合串的原始输入（消费不适用：只读快照）。
/// 返回 TRUE 且 *out 非 NULL 表示有输入（heng_free_string 释放）；否则 *out 为 NULL。
#[no_mangle]
pub extern "C" fn heng_get_input(session: HengSession, out: *mut *mut c_char) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if session == 0 || out.is_null() {
            return HENG_FALSE;
        }
        unsafe { *out = std::ptr::null_mut() };
        let engine = match engine() {
            Ok(e) => e,
            Err(e) => {
                set_err(e);
                return HENG_FALSE;
            }
        };
        let Some(rime_id) = SESSIONS.rime_id(session) else {
            set_err(format!("会话 {session} 不存在"));
            return HENG_FALSE;
        };
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        match engine.get_input(rime_id) {
            Ok(input) if !input.is_empty() => match CString::new(input) {
                Ok(s) => {
                    unsafe { *out = s.into_raw() };
                    HENG_TRUE
                }
                Err(_) => HENG_FALSE,
            },
            _ => HENG_FALSE, // 无组合串属正常情形，不视为错误
        }
    })
}

/// 组合串内光标位置（UTF-8 字节偏移）。无组合/失败返回 0。
#[no_mangle]
pub extern "C" fn heng_get_caret_pos(session: HengSession) -> c_int {
    ffi_guard!(0, {
        if session == 0 {
            return 0;
        }
        let engine = match engine() {
            Ok(e) => e,
            Err(_) => return 0,
        };
        let Some(rime_id) = SESSIONS.rime_id(session) else {
            return 0;
        };
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        engine.get_caret_pos(rime_id).unwrap_or(0) as c_int
    })
}

/// 设置组合串内光标位置（UTF-8 字节偏移）。返回 TRUE=已设置。
#[no_mangle]
pub extern "C" fn heng_set_caret_pos(session: HengSession, pos: c_int) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if session == 0 || pos < 0 {
            return HENG_FALSE;
        }
        let engine = match engine() {
            Ok(e) => e,
            Err(e) => {
                set_err(e);
                return HENG_FALSE;
            }
        };
        let Some(rime_id) = SESSIONS.rime_id(session) else {
            set_err(format!("会话 {session} 不存在"));
            return HENG_FALSE;
        };
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        match engine.set_caret_pos(rime_id, pos as usize) {
            Ok(()) => HENG_TRUE,
            Err(e) => {
                set_err(e);
                HENG_FALSE
            }
        }
    })
}

/// 用户数据同步（Rime sync 机制）。返回 TRUE=成功。
///
/// **注意**：设置页「服务」栏的「用户资料同步」入口已移除 —— 该功能与未来的
/// 「服务端 + 账号」资料同步方案重合，且 librime 的 sync **不含任何网络代码**
/// （未配 `sync_dir` 时只把快照写到 `user_dir\sync\<installation_id>\`，
/// 是本地镜像、零传输）。
///
/// 但**本导出不要删**：「导出快照」正是未来服务端方案的底座 ——
/// 账号登录后上传的就是这份文本快照（带 `#@/tick`、`#@/user_id` 头），
/// 服务端只需存文件 + 合并 tick 回传。届时 UI 入口会在新的「账号」页重建。
#[no_mangle]
pub extern "C" fn heng_sync_user_data() -> c_int {
    ffi_guard!(HENG_FALSE, {
        let engine = match engine() {
            Ok(e) => e,
            Err(e) => {
                set_err(e);
                return HENG_FALSE;
            }
        };
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        match engine.sync_user_data() {
            Ok(done) => done as c_int,
            Err(e) => {
                set_err(e);
                HENG_FALSE
            }
        }
    })
}

// ---- v11：用户词库同步（docs/SYNC-PLAN.md） ----

/// 登录同步服务端并保存账号（server_url / username / password）。
/// 成功后启用同步、落盘 `<user_dir>/.heng/sync.yaml` 并立即唤醒定时器。
/// 返回 TRUE 成功；失败原因经 `heng_last_error` 读取。
///
/// 本调用含网络 IO（秒级），不得在输入热路径调用。令牌只落在本机
/// `.heng/sync.yaml`，不回显给调用方（`heng_sync_config` 不含 token）。
#[no_mangle]
pub extern "C" fn heng_sync_configure(
    server_url: *const c_char,
    username: *const c_char,
    password: *const c_char,
) -> c_int {
    ffi_guard!(HENG_FALSE, {
        clear_err();
        let (Some(url), Some(user), Some(pass)) = (
            unsafe { cstr_to_string(server_url) },
            unsafe { cstr_to_string(username) },
            unsafe { cstr_to_string(password) },
        ) else {
            set_err("server_url/username/password 有空指针");
            return HENG_FALSE;
        };
        // 引擎未就位时同步模块无处落盘：先确保初始化（幂等）
        if let Err(e) = engine() {
            set_err(e);
            return HENG_FALSE;
        }
        match crate::sync::configure(&url, &user, &pass) {
            Ok(()) => HENG_TRUE,
            Err(e) => {
                set_err(e);
                HENG_FALSE
            }
        }
    })
}

/// 同步总开关（设置页拨杆）。返回 TRUE 成功。
#[no_mangle]
pub extern "C" fn heng_sync_set_enabled(enabled: c_int) -> c_int {
    ffi_guard!(HENG_FALSE, {
        clear_err();
        match crate::sync::set_enabled(enabled != 0) {
            Ok(()) => HENG_TRUE,
            Err(e) => {
                set_err(e);
                HENG_FALSE
            }
        }
    })
}

/// 「立即同步」：唤醒定时器线程跑一轮（同步含网络 IO，不卡调用方）。
/// 返回 TRUE = 已唤醒；FALSE = 未配置 / 已停用 / 引擎未初始化。
#[no_mangle]
pub extern "C" fn heng_sync_now() -> c_int {
    ffi_guard!(HENG_FALSE, {
        clear_err();
        crate::sync::request_sync_now() as c_int
    })
}

/// 同步配置快照（JSON，不含令牌）：`{"server_url","username","enabled",
/// "interval_secs","configured"}`。内存归 core，调用方用 `heng_free_string`
/// 释放；*out 恒非 NULL（未配置时为默认值 JSON）。
#[no_mangle]
pub extern "C" fn heng_sync_config(out: *mut *mut c_char) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if out.is_null() {
            return HENG_FALSE;
        }
        unsafe { *out = std::ptr::null_mut() };
        let cfg = crate::sync::config_snapshot();
        let json = serde_json::json!({
            "server_url": cfg.server_url,
            "username": cfg.username,
            "enabled": cfg.enabled,
            "interval_secs": cfg.interval_secs,
            "configured": !cfg.server_url.is_empty() && !cfg.token.is_empty(),
        });
        match CString::new(json.to_string()) {
            Ok(s) => {
                unsafe { *out = s.into_raw() };
                HENG_TRUE
            }
            Err(_) => HENG_FALSE,
        }
    })
}

/// 同步状态快照（JSON）：`{"state","last_sync_at","last_error",
/// "last_downloaded","last_uploaded","pending_merge","next_attempt_at",
/// "consecutive_failures","installation_id","configured","enabled"}`。
/// 内存归 core，调用方用 `heng_free_string` 释放。
#[no_mangle]
pub extern "C" fn heng_sync_status(out: *mut *mut c_char) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if out.is_null() {
            return HENG_FALSE;
        }
        unsafe { *out = std::ptr::null_mut() };
        let st = crate::sync::status_snapshot();
        match CString::new(serde_json::to_string(&st).unwrap_or_default()) {
            Ok(s) => {
                unsafe { *out = s.into_raw() };
                HENG_TRUE
            }
            Err(_) => HENG_FALSE,
        }
    })
}

/// 本机 installation_id（`<platform>-<hostname>-<6位随机>`，已写回
/// `installation.yaml`）。内存归 core，调用方用 `heng_free_string` 释放；
/// 引擎未初始化时为空串。
#[no_mangle]
pub extern "C" fn heng_installation_id(out: *mut *mut c_char) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if out.is_null() {
            return HENG_FALSE;
        }
        unsafe { *out = std::ptr::null_mut() };
        match CString::new(crate::sync::installation_id()) {
            Ok(s) => {
                unsafe { *out = s.into_raw() };
                HENG_TRUE
            }
            Err(_) => HENG_FALSE,
        }
    })
}

/// 选项状态标签（abbreviated 非 0 取短标签）。
/// 返回 >0 且 < buf_len：已写入字节数（不含 NUL）；
/// 返回 > buf_len：缓冲不足（返回所需长度含 NUL）；
/// 返回 0：无标签 / 参数无效。
#[no_mangle]
pub extern "C" fn heng_get_state_label_abbreviated(
    session: HengSession,
    option: *const c_char,
    state: c_int,
    abbreviated: c_int,
    buf: *mut c_char,
    buf_len: c_int,
) -> c_int {
    ffi_guard!(0, {
        if session == 0 || option.is_null() || buf.is_null() || buf_len <= 0 {
            return 0;
        }
        let engine = match engine() {
            Ok(e) => e,
            Err(_) => return 0,
        };
        let Some(rime_id) = SESSIONS.rime_id(session) else {
            return 0;
        };
        let Some(name) = (unsafe { cstr_to_string(option) }) else {
            return 0;
        };
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        let label = engine.get_state_label_abbreviated(
            rime_id,
            &name,
            state != 0,
            abbreviated != 0,
        );
        let Some(label) = label else {
            return 0;
        };
        let bytes = label.as_bytes();
        if (bytes.len() as c_int) < buf_len {
            unsafe {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf as *mut u8, bytes.len());
                *buf.add(bytes.len()) = 0;
            }
            bytes.len() as c_int
        } else {
            (bytes.len() + 1) as c_int
        }
    })
}

/// 打开方案的已部署配置（如 "luna_pinyin"）。返回句柄，NULL 失败。
#[no_mangle]
pub extern "C" fn heng_config_open_schema(schema_id: *const c_char) -> *mut c_void {
    ffi_guard!(ptr::null_mut(), {
        if let Err(e) = engine() {
            set_err(e);
            return ptr::null_mut();
        }
        let Some(id) = (unsafe { cstr_to_string(schema_id) }) else {
            return ptr::null_mut();
        };
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        match engine().unwrap().schema_open(&id) {
            Ok(config) => config.ptr,
            Err(e) => {
                set_err(e);
                ptr::null_mut()
            }
        }
    })
}

/// 读浮点。返回 TRUE=命中（*out 已填），FALSE=未命中。
#[no_mangle]
pub extern "C" fn heng_config_get_double(
    config: *mut c_void,
    key: *const c_char,
    out: *mut f64,
) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if config.is_null() || key.is_null() || out.is_null() {
            return HENG_FALSE;
        }
        let Ok(engine) = engine() else {
            return HENG_FALSE;
        };
        let Some(k) = (unsafe { cstr_to_string(key) }) else {
            return HENG_FALSE;
        };
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        let cfg = crate::engine::RimeConfig { ptr: config };
        match engine.config_get_double(&cfg, &k) {
            Some(value) => {
                unsafe { *out = value };
                HENG_TRUE
            }
            None => HENG_FALSE,
        }
    })
}

// ---- 内存释放 ----

/// 设置页地址（带 token）：跑在输入法进程里的 HTTP 服务，懒启动。
/// page 可传 "about" / "dict" / NULL；返回串用 heng_free_string 释放。
#[no_mangle]
pub extern "C" fn heng_settings_url(page: *const c_char) -> *mut c_char {
    let p = crate::settings_http::page_from_cstr(page);
    match crate::settings_http::url(p.as_deref()) {
        Some(u) => CString::new(u)
            .map(|c| c.into_raw())
            .unwrap_or(std::ptr::null_mut()),
        None => std::ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "C" fn heng_free_string(s: *mut c_char) {
    if !s.is_null() {
        unsafe { drop(CString::from_raw(s)) };
    }
}

#[no_mangle]
pub extern "C" fn heng_free_context(out: *mut HengContext) {
    if out.is_null() {
        return;
    }
    unsafe {
        let ctx = &mut *out;
        heng_free_string(ctx.preedit);
        heng_free_string(ctx.commit_text_preview);
        heng_free_string(ctx.select_keys);
        let count = ctx.candidate_count as usize;
        // 三组数组独立判空释放：兼容 labels 未填充的旧调用方
        if count > 0 && !ctx.candidates.is_null() {
            for i in 0..count {
                let p = *ctx.candidates.add(i);
                if !p.is_null() {
                    drop(CString::from_raw(p));
                }
            }
            // len == capacity == count，与 fill_context 的 forget 配对
            drop(Vec::from_raw_parts(ctx.candidates, count, count));
        }
        if count > 0 && !ctx.comments.is_null() {
            for i in 0..count {
                let p = *ctx.comments.add(i);
                if !p.is_null() {
                    drop(CString::from_raw(p));
                }
            }
            drop(Vec::from_raw_parts(ctx.comments, count, count));
        }
        if count > 0 && !ctx.labels.is_null() {
            for i in 0..count {
                let p = *ctx.labels.add(i);
                if !p.is_null() {
                    drop(CString::from_raw(p));
                }
            }
            drop(Vec::from_raw_parts(ctx.labels, count, count));
        }
        *ctx = HengContext::zeroed();
    }
}

/// 取最后一次错误的描述。返回指针在下次 heng_* 调用前有效，不得释放。
#[no_mangle]
pub extern "C" fn heng_last_error() -> *const c_char {
    LAST_ERROR
        .lock_unpoisoned()
        .as_ref()
        .map_or(ptr::null(), |c| c.as_ptr())
}

// ---- 移动端增强接口（v18；纯增量追加，零破坏旧 ABI）----

/// 返回可用输入方案列表 JSON：`[{"id":"rime_ice","name":"雾凇拼音"},...]`。
/// 返回串由调用方用 `heng_free_string` 释放。
#[no_mangle]
pub extern "C" fn heng_get_schemas(out_json: *mut *mut c_char) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if out_json.is_null() {
            return HENG_FALSE;
        }
        unsafe { *out_json = ptr::null_mut() };
        let engine = match engine() {
            Ok(e) => e,
            Err(e) => {
                set_err(e);
                return HENG_FALSE;
            }
        };
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        let list: Vec<serde_json::Value> = engine
            .schema_list()
            .into_iter()
            .map(|(id, name)| serde_json::json!({ "id": id, "name": name }))
            .collect();
        let json = serde_json::to_string(&list).unwrap_or_else(|_| "[]".to_string());
        if let Ok(c) = CString::new(json) {
            unsafe { *out_json = c.into_raw() };
            return HENG_TRUE;
        }
        HENG_FALSE
    })
}

/// 切换方案（支持全拼 `rime_ice` 及全 7 种雾凇双拼方案）。
/// `session == 0` 时更新默认方案并同步至全部已有会话；`session != 0` 时切换该会话并持久化为默认方案。
#[no_mangle]
pub extern "C" fn heng_select_schema(session: HengSession, schema_id: *const c_char) -> c_int {
    ffi_guard!(HENG_FALSE, {
        let Some(id_str) = (unsafe { cstr_to_string(schema_id) }) else {
            return HENG_FALSE;
        };
        let engine = match engine() {
            Ok(e) => e,
            Err(e) => {
                set_err(e);
                return HENG_FALSE;
            }
        };
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        if session == 0 {
            return engine.select_default_schema(&id_str) as c_int;
        }
        let Some(rime_id) = SESSIONS.rime_id(session) else {
            set_err(format!("会话 {session} 不存在"));
            return HENG_FALSE;
        };
        match engine.select_schema(rime_id, &id_str) {
            Ok(ok) => ok as c_int,
            Err(e) => {
                set_err(e);
                HENG_FALSE
            }
        }
    })
}

/// 一次性取当前会话的全部候选（移动端横条滚动 + 展开面板用）。
/// 返回 JSON：`{"preedit":"...","input":"...","highlighted":0,"candidates":["你好",...]}`。
/// 返回串由调用方用 `heng_free_string` 释放。
#[no_mangle]
pub extern "C" fn heng_get_candidates(
    session: HengSession,
    max_count: c_int,
    out_json: *mut *mut c_char,
) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if session == 0 || out_json.is_null() {
            return HENG_FALSE;
        }
        unsafe { *out_json = ptr::null_mut() };
        let engine = match engine() {
            Ok(e) => e,
            Err(e) => {
                set_err(e);
                return HENG_FALSE;
            }
        };
        let Some(rime_id) = SESSIONS.rime_id(session) else {
            set_err(format!("会话 {session} 不存在"));
            return HENG_FALSE;
        };
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        let limit = if max_count > 0 {
            (max_count as usize).min(120)
        } else {
            60
        };
        let (items, hl, _) = match engine.get_mobile_candidates(rime_id, limit) {
            Ok(v) => v,
            Err(e) => {
                set_err(e);
                return HENG_FALSE;
            }
        };
        let snap = engine.get_context(rime_id).ok();
        let preedit = snap
            .as_ref()
            .map(|s| s.preedit.as_str())
            .unwrap_or("");
        let raw_input = engine.get_input(rime_id).unwrap_or_default();
        let t9_syllables = engine.get_t9_syllables(rime_id);
        let payload = serde_json::json!({
            "preedit": preedit,
            "input": raw_input,
            "highlighted": hl.max(0),
            "candidates": items,
            "t9_syllables": t9_syllables,
        });
        if let Ok(c) = CString::new(payload.to_string()) {
            unsafe { *out_json = c.into_raw() };
            return HENG_TRUE;
        }
        HENG_FALSE
    })
}

/// 锁定 T9 九键左侧拼音栏选中的音节（如 `64426` 点 `mi` → `mi'426`）。
#[no_mangle]
pub extern "C" fn heng_pin_t9_syllable(session: HengSession, syllable: *const c_char) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if session == 0 {
            return HENG_FALSE;
        }
        let Some(syl) = (unsafe { cstr_to_string(syllable) }) else {
            return HENG_FALSE;
        };
        let engine = match engine() {
            Ok(e) => e,
            Err(e) => {
                set_err(e);
                return HENG_FALSE;
            }
        };
        let Some(rime_id) = SESSIONS.rime_id(session) else {
            set_err(format!("会话 {session} 不存在"));
            return HENG_FALSE;
        };
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        match engine.pin_t9_syllable(rime_id, &syl) {
            Ok(ok) => ok as c_int,
            Err(e) => {
                set_err(e);
                HENG_FALSE
            }
        }
    })
}

/// 按全局下标选词（与 `heng_get_candidates` 的列表索引一一对应），并一次取回待上屏文本。
/// `out_commit` 可为 NULL；非 NULL 且写回非空指针时须用 `heng_free_string` 释放。
#[no_mangle]
pub extern "C" fn heng_select_candidate_global(
    session: HengSession,
    index: c_int,
    out_commit: *mut *mut c_char,
) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if !out_commit.is_null() {
            unsafe { *out_commit = ptr::null_mut() };
        }
        if session == 0 || index < 0 {
            return HENG_FALSE;
        }
        let engine = match engine() {
            Ok(e) => e,
            Err(e) => {
                set_err(e);
                return HENG_FALSE;
            }
        };
        let Some(rime_id) = SESSIONS.rime_id(session) else {
            set_err(format!("会话 {session} 不存在"));
            return HENG_FALSE;
        };
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        match engine.select_candidate_any(rime_id, index as usize, true) {
            Ok(true) => {
                if !out_commit.is_null() {
                    if let Ok(text) = engine.get_commit(rime_id) {
                        if !text.is_empty() {
                            if let Ok(c) = CString::new(text) {
                                unsafe { *out_commit = c.into_raw() };
                            }
                        }
                    }
                }
                HENG_TRUE
            }
            Ok(false) => HENG_FALSE,
            Err(e) => {
                set_err(e);
                HENG_FALSE
            }
        }
    })
}

/// 设置全局功能开关（如 `heng/english_priority`、`heng/emoji_candidates`、`heng/typo_correction`），
/// 即时生效并持久化到 `<user_data_dir>/heng_options.yaml`。
#[no_mangle]
pub extern "C" fn heng_set_feature(key: *const c_char, value: c_int) -> c_int {
    ffi_guard!(HENG_FALSE, {
        let Some(k) = (unsafe { cstr_to_string(key) }) else {
            return HENG_FALSE;
        };
        let engine = match engine() {
            Ok(e) => e,
            Err(e) => {
                set_err(e);
                return HENG_FALSE;
            }
        };
        crate::global::record_option_change(engine, &k, value != 0);
        HENG_TRUE
    })
}

/// 读取全局功能开关（返回 0/1）。
#[no_mangle]
pub extern "C" fn heng_get_feature(key: *const c_char) -> c_int {
    ffi_guard!(0, {
        let Some(k) = (unsafe { cstr_to_string(key) }) else {
            return 0;
        };
        crate::global::feature_enabled(&k) as c_int
    })
}

/// 热重载配置与持久化选项（供移动端宿主设置页改动后，键盘扩展进程重新读取共享目录）。
#[no_mangle]
pub extern "C" fn heng_redeploy() -> c_int {
    ffi_guard!(HENG_FALSE, {
        let engine = match engine() {
            Ok(e) => e,
            Err(e) => {
                set_err(e);
                return HENG_FALSE;
            }
        };
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        crate::global::init_behavior_layer(engine);
        engine.redeploy();
        HENG_TRUE
    })
}

/// 将用户词库 WAL 立即刷盘（不销毁引擎；供移动端键盘隐藏/内存告警前调用）。
#[no_mangle]
pub extern "C" fn heng_flush_user_data() -> c_int {
    ffi_guard!(HENG_FALSE, {
        let engine = match engine() {
            Ok(e) => e,
            Err(e) => {
                set_err(e);
                return HENG_FALSE;
            }
        };
        let _guard = crate::global::OP_LOCK.lock_unpoisoned();
        engine.flush();
        HENG_TRUE
    })
}

// ---- 跨设备端到端加密剪贴板同步（v19；纯增量追加，零破坏旧 ABI） ----

/// 配置剪贴板同步开关与本地端到端加密口令。
/// `passphrase` 传 NULL 表示保留现有口令、仅更新开关。返回 HENG_TRUE=成功。
#[no_mangle]
pub extern "C" fn heng_clipboard_set_config(
    enabled: c_int,
    passphrase: *const c_char,
) -> c_int {
    ffi_guard!(HENG_FALSE, {
        clear_err();
        let pass_opt = if passphrase.is_null() {
            None
        } else {
            Some(unsafe { CStr::from_ptr(passphrase) }.to_string_lossy().into_owned())
        };
        match crate::sync::clipboard_set_config(enabled != 0, pass_opt.as_deref()) {
            Ok(()) => HENG_TRUE,
            Err(e) => {
                set_err(e);
                HENG_FALSE
            }
        }
    })
}

/// 读取剪贴板同步配置快照 JSON（不含口令明文）：
/// `{"enabled":bool,"has_passphrase":bool,"sync_ready":bool,"username":"...","installation_id":"..."}`。
/// 调用方用 `heng_free_string` 释放。
#[no_mangle]
pub extern "C" fn heng_clipboard_config(out_json: *mut *mut c_char) -> c_int {
    ffi_guard!(HENG_FALSE, {
        if out_json.is_null() {
            return HENG_FALSE;
        }
        unsafe { *out_json = ptr::null_mut() };
        let snap = crate::sync::clipboard_config_snapshot();
        match CString::new(serde_json::to_string(&snap).unwrap_or_default()) {
            Ok(s) => {
                unsafe { *out_json = s.into_raw() };
                HENG_TRUE
            }
            Err(_) => HENG_FALSE,
        }
    })
}

/// 端到端加密并推送一条纯文本到云剪贴板（含防回环指纹去重）。
/// 返回 HENG_TRUE=成功（含去重跳过），HENG_FALSE=失败（原因经 `heng_last_error` 读取）。
#[no_mangle]
pub extern "C" fn heng_clipboard_push(text: *const c_char) -> c_int {
    ffi_guard!(HENG_FALSE, {
        clear_err();
        let Some(s) = (unsafe { cstr_to_string(text) }) else {
            set_err("text 为空指针");
            return HENG_FALSE;
        };
        match crate::sync::clipboard_push(&s) {
            Ok(_) => HENG_TRUE,
            Err(e) => {
                set_err(e);
                HENG_FALSE
            }
        }
    })
}

/// 拉取并本地解密云剪贴板列表，返回 JSON 数组：
/// `[{"id":1,"installation_id":"...","device_name":"...","platform":"...","text":"...","decrypt_ok":true,"pinned":false,"created_at":...,"expires_at":...,"is_self":false},...]`。
/// 调用方用 `heng_free_string` 释放。
#[no_mangle]
pub extern "C" fn heng_clipboard_list(limit: c_int, out_json: *mut *mut c_char) -> c_int {
    ffi_guard!(HENG_FALSE, {
        clear_err();
        if out_json.is_null() {
            return HENG_FALSE;
        }
        unsafe { *out_json = ptr::null_mut() };
        let lim = if limit > 0 { limit as usize } else { 50 };
        match crate::sync::clipboard_list(lim) {
            Ok(items) => {
                let json = serde_json::to_string(&items).unwrap_or_else(|_| "[]".into());
                match CString::new(json) {
                    Ok(s) => {
                        unsafe { *out_json = s.into_raw() };
                        HENG_TRUE
                    }
                    Err(_) => HENG_FALSE,
                }
            }
            Err(e) => {
                set_err(e);
                HENG_FALSE
            }
        }
    })
}

/// 置顶或取消置顶一条云剪贴板记录。
#[no_mangle]
pub extern "C" fn heng_clipboard_pin(id: i64, pinned: c_int) -> c_int {
    ffi_guard!(HENG_FALSE, {
        clear_err();
        match crate::sync::clipboard_pin(id, pinned != 0) {
            Ok(()) => HENG_TRUE,
            Err(e) => {
                set_err(e);
                HENG_FALSE
            }
        }
    })
}

/// 删除一条云剪贴板记录。
#[no_mangle]
pub extern "C" fn heng_clipboard_delete(id: i64) -> c_int {
    ffi_guard!(HENG_FALSE, {
        clear_err();
        match crate::sync::clipboard_delete(id) {
            Ok(()) => HENG_TRUE,
            Err(e) => {
                set_err(e);
                HENG_FALSE
            }
        }
    })
}

/// 清空所有非置顶的云剪贴板记录（保留置顶项）。
#[no_mangle]
pub extern "C" fn heng_clipboard_clear() -> c_int {
    ffi_guard!(HENG_FALSE, {
        clear_err();
        match crate::sync::clipboard_clear() {
            Ok(_) => HENG_TRUE,
            Err(e) => {
                set_err(e);
                HENG_FALSE
            }
        }
    })
}

/// 注册远程剪贴板到达回调（v19；桌面端用于自动写入系统剪贴板）。传 NULL 注销。
/// 回调在 core 后台长轮询线程触发，外壳须切回主线程操作 UI/系统剪贴板。
#[no_mangle]
pub extern "C" fn heng_set_clipboard_handler(
    cb: Option<crate::sync::ClipboardHandler>,
    ctx: *mut core::ffi::c_void,
) {
    ffi_guard!((), {
        crate::sync::set_clipboard_handler(cb, ctx);
    })
}

// ---- 内部辅助 ----

unsafe fn cstr_to_string(p: *const c_char) -> Option<String> {
    if p.is_null() {
        None
    } else {
        Some(std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned())
    }
}

/// 自绘候选窗的键盘导航语义（微信同款）。返回 true = 该按键已被 UI 消费，
/// 调用方**不应**再把它交给 librime。调用方需已持有 OP_LOCK。
///
/// ↓ 未展开 → 打开面板；面板内 ↑↓ = 行间移动、←→ = 格间移动
/// （纯面板视觉高亮，不碰 librime）；↑ 在第一行 → 收起；
/// 收起单行时 ←→ = 横排候选左右移；到边界后放行给 librime——
/// 高亮已在首词再按 ←、拼音光标还没回末尾时按 →，都变成移拼音光标。
/// 空格/回车 → 选中面板当前高亮项（真实候选翻页选中 / 同音词清串直上屏）
///
/// mask 的 keyup 检查由调用方负责：ibus RELEASE_MASK（weasel 的 bit14 经
/// expand_ibus_modifier 映到 bit30，fcitx5 原生 bit30）下必须放行，否则
/// 一次按键 = keydown+keyup 两次导航（跳两格）/ 两次选中。
/// 在拼音串里把光标左右挪一格（rime-ice 把 has_menu 下的 ←/→ 绑成了 Up/Down，
/// 交给 librime 只会动高亮/翻页，永远移不到光标，所以自己调 caret API）。
/// 返回 true 表示这次按键被这里消费。
fn nav_caret(engine: &crate::engine::Engine, rime_id: crate::engine::RimeSessionId, delta: i32) -> bool {
    let Ok(snapshot) = engine.get_context(rime_id) else {
        return false;
    };
    let end = snapshot.preedit.len();
    let pos = engine.get_caret_pos(rime_id).unwrap_or(0);
    let next = (pos as i32 + delta).clamp(0, end as i32) as usize;
    if next != pos {
        let _ = engine.set_caret_pos(rime_id, next);
    }
    true
}

fn ui_nav_key(
    engine: &crate::engine::Engine,
    rime_id: crate::engine::RimeSessionId,
    keysym: c_int,
    mask: c_int,
) -> bool {
    const XK_UP: i32 = 0xff52;
    const XK_DOWN: i32 = 0xff54;
    const XK_LEFT: i32 = 0xff51;
    const XK_RIGHT: i32 = 0xff53;
    const XK_RETURN: i32 = 0xff0b;

    // 带修饰键的按键一律放行给 librime：Shift+空格 切全半角、Ctrl+←/→ 单词移动、
    // Alt+←/→ 等都在 key_binder/editor 里，被这里按「空格=选词、←→=导航」吃掉就失效。
    // 锁定位（CapsLock，bit1）不算修饰键。
    const MOD_MASK: c_int = 1 | (1 << 2) | (1 << 3) | (1 << 6);
    if mask & MOD_MASK != 0 {
        return false;
    }

    let mut ui_nav = false;
    let expanded = crate::ui::UI_EXPANDED.load(Ordering::Relaxed);
    if expanded {
        // ↓/↑ 按行移动（行内格数不定，收起/到底的边界判断在 UI 线程，
        // 那里有格子几何）；←→ 按格；空格/回车选中
        match keysym {
            XK_DOWN => {
                crate::ui::ui_row_move(1);
                ui_nav = true;
            }
            XK_UP => {
                crate::ui::ui_row_move(-1);
                ui_nav = true;
            }
            XK_RIGHT => {
                crate::ui::ui_move_hl(1);
                ui_nav = true;
            }
            XK_LEFT => {
                crate::ui::ui_move_hl(-1);
                ui_nav = true;
            }
            0x20 | XK_RETURN => {
                crate::ui::ui_select_hl();
                ui_nav = true;
            }
            // 数字键 1-9：选「当前高亮所在行」的第 N 个。
            // 面板每行序号独立从 1 起排，而候选索引是全局连续的——
            // 不做行换算就会永远选中第一行的第 N 个（已修）。
            0x31..=0x39 => {
                crate::ui::ui_select_by_row_seq((keysym - 0x30) as i32);
                ui_nav = true;
            }
            _ => {}
        }
    } else {
        // 收起单行：不分页，←→/空格/回车/数字 全部本地处理（↑ 吞掉）。
        // 键盘**不进入右侧图标**（☰ 选中态要画硬编码蓝底，自定义配色下
        // 与容器色打架）：→ 到最后一个预选词即展开，☰ 只响应鼠标点击。
        let ctx = engine.get_context(rime_id).ok();
        let has_menu = ctx
            .as_ref()
            .map(|s| !s.candidates.is_empty())
            .unwrap_or(false);
        // 拼音光标是否停在末尾：preedit 里音节用空格分隔，cursor_pos 按同一串计
        let caret_mid = ctx
            .as_ref()
            .map(|s| s.cursor_pos >= 0 && (s.cursor_pos as usize) < s.preedit.chars().count())
            .unwrap_or(false);
        // UI_BAR_COUNT>0 = 横条状态已建立（UI 线程在跑且 sync 过）；
        // 否则（HTTP/CLI/测试等无 UI 线程场景）全部回落 librime 原行为
        let bar_ready = crate::ui::UI_BAR_COUNT.load(Ordering::Relaxed) > 0;
        if has_menu && bar_ready {
            let menu_open = crate::ui::UI_MENU_OPEN.load(Ordering::Relaxed);
            let hl = crate::ui::UI_HL.load(Ordering::Relaxed);
            let bar_last = crate::ui::UI_BAR_COUNT.load(Ordering::Relaxed) - 1;
            if menu_open {
                // ☰ 菜单打开（鼠标点开）：←/→ 关闭回横条；空格/回车暂吞
                //（菜单功能未做）
                match keysym {
                    XK_LEFT | XK_RIGHT => {
                        crate::ui::ui_menu_close();
                        ui_nav = true;
                    }
                    0x20 | XK_RETURN => {
                        ui_nav = true;
                    }
                    _ => {}
                }
            } else {
                let vertical = crate::ui::UI_BAR_VERTICAL.load(Ordering::Relaxed);
                match keysym {
                    XK_DOWN => {
                        if vertical {
                            if hl >= bar_last {
                                crate::ui::ui_toggle();
                            } else {
                                crate::ui::ui_move_hl(1);
                            }
                        } else {
                            crate::ui::ui_toggle();
                        }
                        ui_nav = true;
                    }
                    XK_UP => {
                        if vertical && hl > 0 {
                            crate::ui::ui_move_hl(-1);
                        }
                        ui_nav = true;
                    }
                    XK_RIGHT => {
                        if caret_mid {
                            nav_caret(&engine, rime_id, 1);
                            ui_nav = true;
                        } else if vertical || hl >= bar_last {
                            // 竖排按 → 或横排末词再 → = 直接展开面板
                            crate::ui::ui_toggle();
                            ui_nav = true;
                        } else {
                            crate::ui::ui_move_hl(1);
                            ui_nav = true;
                        }
                    }
                    XK_LEFT => {
                        if !vertical && hl > 0 {
                            crate::ui::ui_move_hl(-1);
                            ui_nav = true;
                        } else {
                            nav_caret(&engine, rime_id, -1);
                            ui_nav = true;
                        }
                    }
                    0x20 | XK_RETURN => {
                        // 内联同步选词（横条锚定菜单第一页，高亮序号
                        // 即全局序号）：commit 由本次调用方直接取走，
                        // 不能走异步 BarSelect（会错过本轮响应）
                        let idx = hl.max(0) as usize;
                        if handle_synthetic_candidate(engine, rime_id, idx).is_none() {
                            let _ = engine.select_candidate_any(rime_id, idx, true);
                        }
                        ui_nav = true;
                    }
                    c if (0x30..=0x39).contains(&c) => {
                        // 数字键按横条序号选词：'1'-'9' → 0-8，'0' → 9
                        let n = if c == 0x30 { 9 } else { (c - 0x31) as i32 };
                        if n <= bar_last {
                            let idx = n.max(0) as usize;
                            if handle_synthetic_candidate(engine, rime_id, idx).is_none() {
                                let _ = engine.select_candidate_any(rime_id, idx, true);
                            }
                            ui_nav = true;
                        }
                        // 超出横条词数：不拦，交给 librime（页内选词）
                    }
                    _ => {}
                }
            }
        } else if has_menu {
            // 没有横条（CLI/HTTP/测试）：←/→ 仍然是在拼音串里移光标
            match keysym {
                XK_LEFT => ui_nav = nav_caret(&engine, rime_id, -1),
                XK_RIGHT => ui_nav = nav_caret(&engine, rime_id, 1),
                _ => {}
            }
        }
    }
    ui_nav
}

#[cfg(test)]
mod screenshot_hotkey_tests {
    use super::is_screenshot_hotkey;

    const A: i32 = 0x61;
    const A_UPPER: i32 = 0x41;
    const SHIFT: i32 = 1;
    const CTRL: i32 = 4;
    const ALT: i32 = 8;
    const SUPER: i32 = 0x40;
    const RELEASE: i32 = 1 << 30;

    #[test]
    fn three_combos_are_hotkeys() {
        assert!(is_screenshot_hotkey(A, CTRL | SHIFT));
        assert!(is_screenshot_hotkey(A, CTRL | ALT));
        assert!(is_screenshot_hotkey(A, CTRL | ALT | SHIFT));
        // Shift 下外壳可能给大写 keysym
        assert!(is_screenshot_hotkey(A_UPPER, CTRL | SHIFT));
    }

    #[test]
    fn plain_letters_and_other_modifiers_pass_through() {
        assert!(!is_screenshot_hotkey(A, 0));
        assert!(!is_screenshot_hotkey(A, SHIFT));
        assert!(!is_screenshot_hotkey(A, CTRL)); // Ctrl+A 是应用的全选
        assert!(!is_screenshot_hotkey(A, ALT | SHIFT));
        assert!(!is_screenshot_hotkey(A, CTRL | SUPER)); // 不抢系统键
    }

    #[test]
    fn keyup_and_other_keys_ignored() {
        assert!(!is_screenshot_hotkey(A, CTRL | SHIFT | RELEASE));
        assert!(!is_screenshot_hotkey(0x62, CTRL | SHIFT)); // b
    }
}

/// 校验 C ABI 三处手写契约（`capi.rs`、`include/heng.h`、`patches/windows/heng.def`）
/// 的导出符号集合完全一致：防漏改一处导致静态检查全过、真机链接或运行时才暴露。
#[cfg(test)]
mod abi_consistency_tests {
    use std::collections::BTreeSet;
    use std::path::Path;

    fn is_ident(b: u8) -> bool {
        b.is_ascii_alphanumeric() || b == b'_'
    }

    fn strip_c_comments(src: &str) -> String {
        let b = src.as_bytes();
        let mut out = String::with_capacity(src.len());
        let mut i = 0;
        while i < b.len() {
            if i + 1 < b.len() && b[i] == b'/' && b[i + 1] == b'*' {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(b.len());
                out.push(' ');
            } else if i + 1 < b.len() && b[i] == b'/' && b[i + 1] == b'/' {
                i += 2;
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            } else {
                out.push(b[i] as char);
                i += 1;
            }
        }
        out
    }

    fn parse_capi_exports(src: &str) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for line in src.lines() {
            let t = line.trim();
            let rest = t
                .strip_prefix("pub extern \"C\" fn ")
                .or_else(|| t.strip_prefix("pub unsafe extern \"C\" fn "));
            if let Some(rest) = rest {
                let name: String = rest
                    .bytes()
                    .take_while(|&b| is_ident(b))
                    .map(|b| b as char)
                    .collect();
                if name.starts_with("heng_") {
                    out.insert(name);
                }
            }
        }
        out
    }

    fn parse_header_exports(src: &str) -> BTreeSet<String> {
        let clean = strip_c_comments(src);
        let bytes = clean.as_bytes();
        let mut out = BTreeSet::new();
        let mut i = 0;
        while i + 5 < bytes.len() {
            if &bytes[i..i + 5] == b"heng_"
                && (i == 0 || !is_ident(bytes[i - 1]))
            {
                let start = i;
                while i < bytes.len() && is_ident(bytes[i]) {
                    i += 1;
                }
                let mut j = i;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'(' {
                    out.insert(clean[start..i].to_string());
                }
            } else {
                i += 1;
            }
        }
        out
    }

    fn parse_def_exports(src: &str) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for line in src.lines() {
            let t = line.trim();
            if t.starts_with("heng_") && t.bytes().all(is_ident) {
                out.insert(t.to_string());
            }
        }
        out
    }

    #[test]
    fn capi_header_and_def_symbols_match() {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let capi_src = std::fs::read_to_string(manifest.join("src/capi.rs")).unwrap();
        let hdr_src = std::fs::read_to_string(manifest.join("include/heng.h")).unwrap();
        let def_src = std::fs::read_to_string(manifest.join("../patches/windows/heng.def")).unwrap();

        let capi = parse_capi_exports(&capi_src);
        let hdr = parse_header_exports(&hdr_src);
        let def = parse_def_exports(&def_src);

        assert!(!capi.is_empty());
        assert_eq!(
            capi, hdr,
            "capi.rs 与 include/heng.h 符号不一致:\n  仅 capi: {:?}\n  仅 heng.h: {:?}",
            capi.difference(&hdr).collect::<Vec<_>>(),
            hdr.difference(&capi).collect::<Vec<_>>()
        );
        assert_eq!(
            capi, def,
            "capi.rs 与 patches/windows/heng.def 符号不一致:\n  仅 capi: {:?}\n  仅 heng.def: {:?}",
            capi.difference(&def).collect::<Vec<_>>(),
            def.difference(&capi).collect::<Vec<_>>()
        );
    }
}
