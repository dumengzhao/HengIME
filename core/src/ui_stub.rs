//! feature `ui` 关闭时的占位实现。
//!
//! 移动三端（Android / iOS / 鸿蒙）用宿主原生框架绘制键盘与候选窗，不需要
//! Slint 软件渲染器；`--no-default-features` 构建时整个 `ui.rs` 与 slint
//! 依赖都不进产物。本模块提供与 `ui.rs` 同名同签名的空实现，让
//! `capi.rs` 的导出函数保持逐字不变——C ABI 的符号集合与平台无关，
//! 各端外壳不需要知道自己链接的是完整实现还是占位实现。
//!
//! 语义：状态量照常读写（外壳可能查询），绘制与窗口操作一律不做事。
//! `ensure_started` 返回 false，`capi.rs` 据此让候选窗相关导出失败。

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

use crate::engine::RimeSessionId;
use crate::LockExt;

pub type CommitHandler = extern "C" fn(ctx: *mut core::ffi::c_void, session: u64, text: *const u8);
pub type ServiceHandler = extern "C" fn(ctx: *mut core::ffi::c_void, action: i32);

pub const SERVICE_REDEPLOY: i32 = 1;
pub const SERVICE_RESTART: i32 = 2;
pub const SERVICE_QUIT: i32 = 3;
pub const SERVICE_OPEN_INSTALL: i32 = 4;
pub const SERVICE_PICK_DICT: i32 = 5;
pub const SERVICE_TOOLS_MEME_ON: i32 = 8;
pub const SERVICE_TOOLS_MEME_OFF: i32 = 9;

pub const PAGE_DICT_FOR_MENU: i32 = 5;

pub static PENDING_UI_COMMITS: LazyLock<Mutex<Vec<(u64, String)>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));
pub static SERVICE_HANDLER: LazyLock<Mutex<Option<(ServiceHandler, usize)>>> =
    LazyLock::new(|| Mutex::new(None));
pub static COMMIT_HANDLER: LazyLock<Mutex<Option<(CommitHandler, usize)>>> =
    LazyLock::new(|| Mutex::new(None));

static ACTIVE_SESSION: AtomicU64 = AtomicU64::new(0);

pub fn set_active_session(handle: u64) {
    ACTIVE_SESSION.store(handle, Ordering::Relaxed);
}

pub fn forget_active_session(handle: u64) {
    let _ = ACTIVE_SESSION.compare_exchange(handle, 0, Ordering::Relaxed, Ordering::Relaxed);
}

pub(crate) fn emit_commit(handle: u64, text: &str) {
    let handler = COMMIT_HANDLER.lock_unpoisoned();
    if let Some((cb, ctx)) = *handler {
        drop(handler);
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        cb(ctx as *mut core::ffi::c_void, handle, bytes.as_ptr());
    } else {
        PENDING_UI_COMMITS
            .lock_unpoisoned()
            .push((handle, text.to_string()));
    }
}

pub(crate) fn ui_log(_msg: &str) {}

pub static UI_EXPANDED: AtomicBool = AtomicBool::new(false);
pub static UI_HL: AtomicI32 = AtomicI32::new(-1);
pub static UI_TOTAL: AtomicI32 = AtomicI32::new(0);
pub static UI_BAR_COUNT: AtomicI32 = AtomicI32::new(0);
pub static UI_BAR_VERTICAL: AtomicBool = AtomicBool::new(false);
pub static UI_MENU_OPEN: AtomicBool = AtomicBool::new(false);

/// UI 后端未编入。`capi.rs` 据此让候选窗相关导出返回失败。
pub fn ensure_started() -> bool {
    false
}

pub fn ui_trigger_screenshot(_session: u64) {}
pub fn ui_shot_begin(_path: String) {}
pub fn ui_shot_editor_active() -> bool {
    false
}
pub fn ui_shot_editor_key(_code: i32) {}
pub fn ui_tools_set_pos(_win_id: i32, _x: i32, _y: i32) {}
pub fn ui_tools_search_active() -> bool {
    false
}
pub fn ui_tools_search_key(_keysym: i32) {}
pub fn ui_tools_search_query(_text: &str) {}
pub fn ui_tools_search_cancel() {}
pub fn ui_ocr_result(_json: Option<String>, _err: Option<String>) {}
pub fn ui_vkbd_show() {}
pub fn ui_vkbd_hide() {}
pub fn ui_vkbd_visible() -> bool {
    false
}
pub fn ui_sync(_rime_id: RimeSessionId, _x: i32, _y: i32) {}
pub fn ui_sync_ex(_rime_id: RimeSessionId, _x: i32, _y: i32, _top: i32) {}
pub(crate) fn ui_sync_local(_: RimeSessionId, _: i32, _: i32, _: i32, _: crate::capi::LocalCandidates) -> bool { false }
pub(crate) fn ui_local_key(_: u64, _: u64, _: i32) -> i32 { -1 }
pub fn ui_hide() {}
pub fn ui_toggle() {}
pub fn ui_set_expanded(_v: bool) {}
pub fn ui_move_hl(_delta: i32) {}
pub fn ui_row_move(_delta: i32) {}
pub fn ui_select_hl() {}
pub fn ui_mode_hint(_ascii: bool) {}
pub fn ui_mode_hint_ex(_ascii: bool, _anchor: Option<(i32, i32, i32)>) {}
pub fn ui_bar_select(_idx: usize) {}
pub fn ui_select_by_row_seq(_seq: i32) {}
pub fn ui_menu_open() {}
pub fn ui_menu_close() {}
pub fn ui_settings_show(_page: i32) {}
pub fn ui_settings_show_notice(_page: i32, _notice: String) {}
pub fn ui_settings_hide() {}
pub fn ui_theme_reload() {}
/// 工具窗口仅桌面端有（自绘 UI）；移动端外壳自行处理，保持空实现。
pub fn ui_tools_show(_tab: usize) {}
pub fn ui_tools_hide() {}
pub fn ui_pane_show(_pane: usize) {}
pub fn ui_pane_hide(_pane: usize) {}
pub fn service_registered(_action: i32) -> bool {
    SERVICE_HANDLER.lock_unpoisoned().is_some()
}
pub fn fire_service(action: i32) -> bool {
    let handler = *SERVICE_HANDLER.lock_unpoisoned();
    if let Some((cb, ctx)) = handler {
        cb(ctx as *mut core::ffi::c_void, action);
        true
    } else {
        false
    }
}

/// 打开资源管理器。桌面端才需要；移动端外壳自行处理。
pub fn open_in_explorer(_p: &std::path::Path) {}

/// macOS 的窗口与屏幕几何回调。桌面 macOS 外壳使用，其余平台是空壳。
pub mod mac_backend {
    use crate::LockExt;
    use std::sync::Mutex;

    /// 与 `ui.rs` 同签名的窗口回调类型。占位实现存下来但从不调用。
    pub type WindowCb = extern "C" fn(
        ctx: *mut core::ffi::c_void,
        win: u8,
        op: u8,
        buf: *const core::ffi::c_void,
        buf_len: usize,
        logical_w: u32,
        logical_h: u32,
    );

    static WINDOW_CB: Mutex<Option<(WindowCb, usize)>> = Mutex::new(None);
    static WORK_AREA: Mutex<Option<(i32, i32)>> = Mutex::new(None);
    static INLINE_PREEDIT: Mutex<Option<bool>> = Mutex::new(None);
    static SCREEN: Mutex<Option<(i32, i32, f32)>> = Mutex::new(None);

    pub fn set_work_area(top: i32, bottom: i32) {
        *WORK_AREA.lock_unpoisoned() = Some((top, bottom));
    }

    pub fn work_area() -> Option<(i32, i32)> {
        *WORK_AREA.lock_unpoisoned()
    }

    pub fn set_inline_preedit(on: bool) {
        *INLINE_PREEDIT.lock_unpoisoned() = Some(on);
    }

    pub fn set_screen_info(w: i32, h: i32, scale: f32) {
        *SCREEN.lock_unpoisoned() = Some((w, h, scale));
    }

    pub fn reported_scale() -> Option<f32> {
        SCREEN.lock_unpoisoned().map(|(_, _, s)| s)
    }

    pub fn set_window_handler(cb: Option<WindowCb>, ctx: *mut core::ffi::c_void) {
        *WINDOW_CB.lock_unpoisoned() = cb.map(|f| (f, ctx as usize));
    }

    pub fn push_pointer(_win: u8, _kind: u8, _x: f32, _y: f32, _dx: f32, _dy: f32) {}
}
