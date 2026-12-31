//! 自绘候选窗（M-P1）：Slint 软件渲染 + 平台窗口后端，运行在 core
//! 内部的独立 UI 线程。
//!
//! 职责边界（docs/ROUTE-P.md §2 / M-P1-slint-or-probe.md §5）：
//! - 候选窗行为（悬浮提示、选中语义）完全由 core 定义——classicui 的
//!   hoverIndex_ 歧义在此路线下不存在
//! - 点击候选 → core 内部直接 select + 取走 commit（存入
//!   `PENDING_UI_COMMITS`，外壳经 `heng_take_ui_commit` 取回上屏）
//! - 外壳只调 `heng_ui_sync` / `heng_ui_hide` / `heng_take_ui_commit`
//!
//! 跨端结构：Slint 软渲染产出预乘 ARGB 帧（全端同一份代码），「把帧搬到
//! 屏幕」这一步抽象为 `UiBackend` trait：
//! - Linux   → XWindow（override-redirect X 窗口，x11rb PutImage）
//! - Windows → WinWindow（WS_POPUP 分层窗口，CreateDIBSection + UpdateLayeredWindow）
//!
//! 线程模型：Slint 侧全部对象（platform/window/组件）只在 UI 线程触碰；
//! ABI 线程经 mpsc 命令通道与 UI 线程通信。

use crate::LockExt;
use std::cell::Cell;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use slint::platform::software_renderer::{
    MinimalSoftwareWindow, PhysicalRegion, RepaintBufferType, SoftwareRenderer, TargetPixel,
};
use slint::platform::{Platform, WindowAdapter, WindowEvent};
use slint::{LogicalPosition, ModelRc, PhysicalSize, SharedString, VecModel};

use crate::engine::RimeSessionId;
use crate::capi::LocalCandidates;
use crate::global::{engine, SESSIONS, OP_LOCK};
use crate::meme;
use crate::settings::{
    build_bindings, parse_bindings, Settings, FULL_PRESETS, PATCH_WEASEL, PUNCT_PRESETS,
    SIMP_PRESETS,
};
use crate::Engine;

/// 横排候选栏尺寸：宽度按内容估算（上限截断），高度随字号
const BAR_HEIGHT: u32 = 40;
/// 横条与展开面板统一固定宽度（微信同款：宽度不随内容变化，超长词显示省略号）
const PANEL_WIDTH: u32 = 460;
/// 展开面板最大行数
const FLOW_MAX_ROWS: i32 = 40; // 可滚动，上限放宽
const PANEL_VISIBLE_ROWS: i32 = 5; // 展开态可视行数

// ---- 布局 = 14px 设计稿 × 字号缩放 k（DPI 式等比缩放）----
// k = 字号/14：12→0.857、14→1.0（与历史常量严格一致）、18→1.286。
// 所有尺寸（高/留白/圆角/按钮/行距）统一 设计值×k，比例恒定不跑形；
// 与屏幕 DPI 系数（ui_scale）相乘得到物理像素。宽度按规格保持固定。
fn lay_k() -> f32 {
    current_cand_font() as f32 / 14.0
}
/// 设计稿尺寸 → 当前字号下的逻辑px
fn lay_px(design: f32) -> i32 {
    (design * lay_k()).round() as i32
}
/// 候选格高（设计 26：上下各留 6）
fn lay_cell_h() -> i32 {
    lay_px(26.0)
}
/// 流式/网格行距（设计 34 = 格高 26 + 行间 8）
fn lay_row_h() -> i32 {
    lay_px(34.0)
}
/// 收起条高（设计 34 = 首行上边距 2 + 格高 26 + 下留白 6）
fn lay_bar_h() -> i32 {
    lay_px(34.0)
}
/// 候选窗/字母区窗宽（设计 460 × k）——宽度与高度同为等比缩放，
/// 大字号下每行可容纳的候选数不减少
fn lay_panel_w() -> i32 {
    lay_px(PANEL_WIDTH as f32)
}
/// 顶部字母区窗高（设计 18 = 字号行高 16 + 上下各 1：紧贴候选行且不切字）
fn lay_letters_h() -> i32 {
    lay_px(18.0)
}
/// ☰ 菜单高（设计 = 上留白 2 + 3 行 × 34 + 下留白 6 = 110）
fn lay_menu_h() -> i32 {
    lay_px(110.0)
}
/// 首行 y 基线（设计 2：与字母区一起收紧，避免文字间出现宽缝）
fn lay_flow_top() -> i32 {
    lay_px(2.0)
}
/// 序号字号（设计 11）
fn lay_num_font() -> i32 {
    lay_px(11.0)
}

// ---- 对外接口（capi 调用） ----

/// UI 线程命令
enum UiCmd {
    /// 拉取当前会话 context 并刷新显示；有候选则显示在 (x,y)，无候选则隐藏
    Sync { rime_id: RimeSessionId, x: i32, y: i32, top: i32, local: Option<LocalCandidates> },
    LocalKey { session: u64, revision: u64, key: i32, reply: Option<Sender<i32>> },
    Hide,
    /// 展开箭头：切换「全部候选」面板（内部命令，来自 Slint 回调）
    ToggleExpand,
    /// 键盘 ↑（第一行）触发的收起（内部命令）
    SetExpanded(bool),
    /// 面板内移动视觉高亮（±1 格，内部命令）
    MoveHL(i32),
    /// 面板内按行移动高亮（+1 下一行 / -1 上一行；-1 在首行 → 收起）
    RowMove(i32),
    /// 中英切换瞬态提示（内部命令）；anchor = Some((x, bottom, top)) 时用
    /// 外壳传入的光标坐标（server 端持续上报、始终最新），None 用内部记忆值
    ModeHint {
        ascii: bool,
        anchor: Option<(i32, i32, i32)>,
    },
    /// 键盘空格/回车：选中面板当前高亮项（内部命令）
    SelectHL,
    /// 收起横条：按全局横条下标选词（鼠标点击 / 数字键）
    BarSelect(usize),
    /// 打开 ☰ 菜单（表情 / 符号 / 设置）
    MenuOpen,
    /// ☰ 菜单项点击（0=表情 1=符号 2=设置，内部命令）
    MenuItem(i32),
    /// ☰ 菜单空白处点击 / 其它 dismissal：整窗关闭（不回横条，打字才回）
    MenuDismiss,
    /// 关闭菜单回到横条
    MenuClose,
    /// 展开面板：按「行内序号」选词（数字键 1-9）。
    /// 面板每行序号从 1 重新开始，而 items 是全局连续索引 → 需按行换算：
    /// 目标全局索引 = 该行首项索引 + (行内序号 - 1)
    SelectByRowSeq(i32),
    /// 打开设置窗口（参数 = 初始页索引）
    SettingsShow(i32),
    /// 设置窗已打开时原地刷新（重新读状态并重画当前页），可带一条页头提示
    SettingsReload(Option<String>),
    /// 重读配色/粗细（助手改完 weasel.custom.yaml 后调用）
    ThemeReload,
    /// 关闭设置窗口
    SettingsHide,
    /// 打开 / 关闭工具窗口（参数：0 = 表情窗，1 = 符号窗）
    PaneShow(u8),
    PaneHide(u8),
    /// 工具窗口内部动作：切分类 / 点常用格 / 点网格格 / 滚动（逻辑 px）
    PaneCat(u8, usize),
    PaneCommon(u8, usize),
    PaneCell(u8, usize),
    PaneScroll(u8, f32),
    /// 表情窗底部 tab：0 表情 / 1 斗图
    PaneTab(u8, i32),
    /// 斗图搜索框点击（进入键盘输入态）
    PaneSearchClick(u8),
    /// 搜索框按键（外壳拦截后转来，参数 = keysym）
    PaneSearchKey(u8, i32),
    /// 原生搜索框提交的查询串（macOS NSSearchField 回车）
    PaneSearchQuery(u8, String),
    /// 搜索框失焦（点别处 / 鼠标离开窗口 / 切应用）
    PaneSearchBlur(u8),
    /// 点斗图（可见格号）
    PaneMeme(u8, usize),
    /// 斗图点击翻页：-1 上一页 / +1 下一页
    MemePage(i32),
    /// 斗图搜索结果 / 失败
    /// 斗图一页结果：gen、条目、命中总数、错误、是否追加（翻页）
    MemeResults(u64, Vec<crate::meme::MemeItem>, usize, Option<String>, bool),
    /// 斗图缩略图：下标 + RGBA
    MemeThumbs(u64, Vec<(usize, Option<(u32, u32, Vec<u8>)>)>),
    /// 原图下载并交给外壳复制后的结果
    MemeCopied(u64, Option<String>),
    /// 复制提示自动消失
    MemeCopiedClear(u64),
    /// 软键盘：显示 / 隐藏 / 按键（keysym, mask）
    VkbdShow,
    VkbdHide,
    VkbdKey(i32, i32),
    /// 软键盘背景按下：请求外壳开始拖动
    VkbdDrag,
    /// 截图选区：用冻结的全屏 PNG 打开覆盖窗
    ShotBegin(String),
    /// 截图选区：确认（剪贴板+桌面）
    ShotConfirm,
    /// 截图选区：保存到文件夹（弹目录选择）
    ShotSaveFolder,
    /// 截图选区：取消
    ShotCancel,
    /// 文字工具：在 (x,y) 弹输入框
    /// 尺寸输入条：外壳转来的按键（-1 退格 / -2 回车 / -3 Esc / -4 Tab / 其它=字符）
    ShotEditKey(i32),
    /// 尺寸输入条：开/关键盘捕获窗
    ShotKeyboard(bool),
    /// 取字识别结果：json 或 错误文案（二者其一）
    OcrResult(Option<String>, Option<String>),
    /// 取字：把覆盖窗缩成结果面板（要 backend 改窗口几何）
    OcrBegin,
    /// 取字面板标题栏拖动
    OcrDrag,
    /// 轻量唤醒信号（macOS 指针事件入队后立刻唤醒 UI 线程，避免空转轮询）
    Wake,
}

struct UiThreadHandle {
    tx: Sender<UiCmd>,
    alive: Arc<AtomicBool>,
}

static UI_CMD_TX: LazyLock<Mutex<Option<UiThreadHandle>>> = LazyLock::new(|| Mutex::new(None));
/// 上次拉起 UI 线程的时间戳（ms）：崩溃或无显示服务退出后做冷却节流，防热路径自旋拉线程。
static UI_LAST_SPAWN_MS: AtomicU64 = AtomicU64::new(0);
const UI_RESPAWN_COOLDOWN_MS: u64 = 500;

/// UI 点击产生的待上屏文本：外壳经 heng_take_ui_commit 取走。
///
/// 存成队列而不是「按会话的 map」有两个原因：
/// 1. 连点两个键时同一会话名下的第二条会覆盖第一条，而外壳只来取一次；
/// 2. 软键盘是长驻窗口，点击时 core 只能按外壳登记的焦点会话猜投递目标，
///    而外壳的会话要到首次按键才建、切输入框时还会置空 —— 猜错时文本会
///    永久躺在别的会话名下，表现为「点了没反应，重启输入框才好」。
/// 取用时找不到本会话就退到队首，由前台外壳按当前焦点文档插入。
pub static PENDING_UI_COMMITS: LazyLock<Mutex<Vec<(u64, String)>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));

/// 软键盘按键的送出通路。
///
/// 按键必须落在宿主进程的输入法链上：预编辑要显示在输入框里、上屏要插到
/// 光标处、候选窗锚点要跟着真实光标走 —— 这三件事只有宿主侧的输入法框架
/// 知道。core 在本进程喂 librime 只能形成 core 内部的组合，宿主收不到任何
/// 输入法状态（候选窗停在旧光标、上屏文本无处可插）。
///
/// 跨进程没有函数指针通路，但有系统输入队列：core 用 SendInput 注入一次
/// 按键事件，软键盘窗口是 WS_EX_NOACTIVATE（点击不夺焦点），事件因此落到
/// 用户正在输入的应用上，与真键盘走完全相同的路径，宿主自己完成组合与上屏。
/// macOS 外壳注册了按键回调（heng_set_key_handler），优先走回调。
#[cfg(target_os = "windows")]
fn pass_soft_key(_session: u64, ks: i32, mask: i32) {
    win_backend::send_key(ks, mask);
}

#[cfg(not(target_os = "windows"))]
fn pass_soft_key(session: u64, ks: i32, mask: i32) {
    let _ = crate::capi::shell_handle_key(session, ks, mask);
}

/// 截屏热键（core 拦截后触发）：与软键盘「截屏」键（ks=-6）走同一条路。
/// macOS 是自绘覆盖窗、Linux 是 xdg-desktop-portal、Windows 是同进程消息窗。
pub fn ui_trigger_screenshot(session: u64) {
    #[cfg(target_os = "windows")]
    {
        let _ = session; // Windows 走同进程消息窗，不需要会话号
        win_backend::post_screenshot();
    }
    #[cfg(not(target_os = "windows"))]
    let _ = crate::capi::shell_handle_key(session, -6, 0);
}

/// 上屏回调（C ABI 函数指针 + 外壳上下文），由外壳经
/// `heng_set_commit_handler` 注册。UI 点击选词产生 commit 时**立即**回调，
/// 不等外壳发起下一次请求。
///
/// 为什么必须有回调：鼠标点击这条路径没有任何按键事件伴随，而 weasel 的
/// IPC 是严格请求-响应模型（无server→client 推送通道），`_Respond`
/// 只在按键时被调用 → 点击产生的 commit 永远没人取，候选窗关了但字不上屏。
/// fcitx5 侧原本靠在「下次按键前 drain」兜底，行为是延迟生效，跨端不一致。
pub type CommitHandler = extern "C" fn(ctx: *mut core::ffi::c_void, session: u64, text: *const u8);

/// 服务级动作回调（设置页「服务」页用）。
///
/// 语义：core 无法自己重启/退出宿主进程（WeaselServer 是宿主，core 是它加载的
/// DLL），所以 core 只把「意图」抛给外壳，由外壳执行实际的进程操作。
/// `action` 取值见 [`SERVICE_*`] 常量。
///
/// 实现方只应做投递（post 消息 / 排队），不要在回调里阻塞或反向长时间持有
/// core 锁。
pub type ServiceHandler = extern "C" fn(ctx: *mut core::ffi::c_void, action: i32);

/// 重新部署。**保留值但当前不发**：设置页「重新部署」按钮由 core 直接调
/// `engine.redeploy()`，不经过本回调（无跨线程需求）。保留以固定 API 契约。
#[allow(dead_code)]
pub const SERVICE_REDEPLOY: i32 = 1;
/// 重启算法服务（退出 WeaselServer，TSF 侧会重新拉起）
pub const SERVICE_RESTART: i32 = 2;
/// 退出算法服务（停掉 WeaselServer 进程）
pub const SERVICE_QUIT: i32 = 3;
/// 打开程序目录（宿主可执行文件同级）
pub const SERVICE_OPEN_INSTALL: i32 = 4;
/// 弹出文件选择器挑 .scel/.qcel（core 没有 GUI 能力，交给外壳）
pub const SERVICE_PICK_DICT: i32 = 5;
/// 表情窗切到 / 离开「斗图」tab：macOS 外壳据此显示/隐藏原生搜索框
pub const SERVICE_TOOLS_MEME_ON: i32 = 8;
pub const SERVICE_TOOLS_MEME_OFF: i32 = 9;

/// ctx 以 usize 存（不透明地址）：裸指针非 Send，跨线程静态存储需此包装。
pub static SERVICE_HANDLER: LazyLock<Mutex<Option<(ServiceHandler, usize)>>> =
    LazyLock::new(|| Mutex::new(None));

/// 触发一次服务级动作。未注册回调时静默返回 false（轮询式外壳用不上这些）。
/// 外壳是否注册了服务回调（用来判断能否让外壳代劳）
pub fn service_registered(_action: i32) -> bool {
    SERVICE_HANDLER.lock_unpoisoned().is_some()
}

pub fn fire_service(action: i32) -> bool {
    let handler = SERVICE_HANDLER.lock_unpoisoned();
    let Some((cb, ctx)) = *handler else { return false };
    drop(handler); // 解锁后再调：回调里可能反向调 core（重入）
    cb(ctx as *mut core::ffi::c_void, action);
    true
}

/// 页头提示：复用 `head-text`（页头那一行灰字）承载一次性通知。
///
/// 不新增 toast 机制 —— 页头本来就是每页顶部的说明文字位置，
/// 塞一条临时提示最省事，且不会额外占版面。
fn show_notice(sui: &SettingsWindow, msg: &str) {
    sui.set_head_text(msg.into());
}

/// ctx 以 usize 存（不透明地址）：裸指针非 Send，跨线程静态存储需此包装。
pub static COMMIT_HANDLER: LazyLock<Mutex<Option<(CommitHandler, usize)>>> =
    LazyLock::new(|| Mutex::new(None));

/// 外壳当前有焦点的会话句柄（0 = 无）。工具窗的上屏文本按它投递：
/// 表情/符号窗可以脱离输入法单独打开，core 只有「最近用过的会话」可用，
/// 而用户可能已经把焦点换到另一个应用，字符就会落到上一处。焦点信息
/// 只在宿主侧，由外壳在焦点变化时登记。
static ACTIVE_SESSION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 登记当前焦点会话（0 = 清除）。句柄失效由使用侧校验。
pub fn set_active_session(handle: u64) {
    ACTIVE_SESSION.store(handle, std::sync::atomic::Ordering::Relaxed);
}

/// 会话销毁时清掉登记：外壳不一定再发一次焦点变化，留着会指向死句柄。
pub fn forget_active_session(handle: u64) {
    let _ = ACTIVE_SESSION.compare_exchange(
        handle,
        0,
        std::sync::atomic::Ordering::Relaxed,
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// 上屏一次：优先走回调（即时），无回调时退回 PENDING（外壳轮询取）。
///
/// 回调在 UI 线程同步执行，外壳实现里只应做「投递」而非阻塞操作
/// （Windows 上真正上屏要经 TSF 回到宿主进程，weasel 侧实现为post 消息）。
pub(crate) fn emit_commit(handle: u64, text: &str) {
    let handler = COMMIT_HANDLER.lock_unpoisoned();
    if let Some((cb, ctx)) = *handler {
        drop(handler); // 解锁后再调：回调里可能反向调 core（重入）
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0); // C 字符串结尾
        cb(ctx as *mut core::ffi::c_void, handle, bytes.as_ptr());
    } else {
        PENDING_UI_COMMITS
            .lock_unpoisoned()
            .push((handle, text.to_string()));
    }
}

// ---- 展开面板共享状态（UI 线程写，capi 键盘拦截读） ----
pub static UI_EXPANDED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub static UI_HL: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
pub static UI_TOTAL: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
/// 收起横条词数（capi 判断 → 是否到达最后一个词 → 直接展开）
pub static UI_BAR_COUNT: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
/// 候选窗收起态是否为竖排（`weasel.custom.yaml` `style/horizontal == false`）
pub static UI_BAR_VERTICAL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// 每页候选数覆盖（0 = 自动：横排保持微信式单行尽量铺满、竖排默认 5 个；3..=9 = 用户显式指定）
static UI_PAGE_SIZE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
/// ☰ 菜单是否打开（鼠标点开；←/→ 关闭回横条）
pub static UI_MENU_OPEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 轻量唤醒 UI 线程（不触发拉起；用于 macOS 指针事件入队后立即响应）。
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn wake_ui() {
    let guard = UI_CMD_TX.lock_unpoisoned();
    if let Some(h) = guard.as_ref() {
        if h.alive.load(Ordering::Acquire) {
            let _ = h.tx.send(UiCmd::Wake);
        }
    }
}

fn send_cmd(cmd: UiCmd) -> bool {
    let retry_cmd = {
        let mut guard = UI_CMD_TX.lock_unpoisoned();
        match guard.as_ref() {
            Some(h) if h.alive.load(Ordering::Acquire) => match h.tx.send(cmd) {
                Ok(()) => return true,
                Err(std::sync::mpsc::SendError(c)) => {
                    h.alive.store(false, Ordering::Release);
                    *guard = None;
                    Some(c)
                }
            },
            Some(_) => {
                *guard = None;
                Some(cmd)
            }
            None => return false,
        }
    };
    if let Some(c) = retry_cmd {
        if ensure_started() {
            let guard = UI_CMD_TX.lock_unpoisoned();
            return guard.as_ref().is_some_and(|h| h.tx.send(c).is_ok());
        }
    }
    false
}

/// 同步候选窗（外壳在 process_key_ex / 光标移动后调用）。
/// x/y 为屏幕坐标（通常取输入光标左下角）。UI 线程未启动或无显示时静默跳过。
pub fn ui_sync(rime_id: RimeSessionId, x: i32, y: i32) {
    // 旧路径无行顶信息：按一个横条高（40 逻辑px × DPI）估算行高
    let est_line = (40.0 * ui_scale()).round() as i32;
    send_cmd(UiCmd::Sync { rime_id, x, y, top: y - est_line, local: None });
}

/// 同步候选窗（v8 扩展版）：额外传入光标所在文本行顶边（屏幕坐标），
/// 向上展开时面板底边贴输入行上方、不遮输入行。
pub fn ui_sync_ex(rime_id: RimeSessionId, x: i32, y: i32, top: i32) {
    send_cmd(UiCmd::Sync { rime_id, x, y, top, local: None });
}

pub(crate) fn ui_sync_local(rime_id: RimeSessionId, x: i32, y: i32, top: i32, local: LocalCandidates) -> bool {
    send_cmd(UiCmd::Sync { rime_id, x, y, top, local: Some(local) })
}

pub(crate) fn ui_local_key(session: u64, revision: u64, key: i32) -> i32 {
    // 确认与之前的方向键按同一队列顺序执行，不能从上一帧的 UI_HL 猜下标。
    // 不持有 OP_LOCK，不等待宿主线程的绘制回调。
    match key {
        0x20 | 0xff09 => {
            let (tx, rx) = std::sync::mpsc::channel();
            if !send_cmd(UiCmd::LocalKey { session, revision, key, reply: Some(tx) }) {
                return -1;
            }
            rx.recv_timeout(Duration::from_millis(250)).unwrap_or(-1)
        }
        0xff51..=0xff56 if send_cmd(UiCmd::LocalKey { session, revision, key, reply: None }) => 0,
        _ => -1,
    }
}

pub fn ui_hide() {
    send_cmd(UiCmd::Hide);
}

/// 键盘 ↓（capi 拦截）触发的展开/收起切换
pub fn ui_toggle() {
    send_cmd(UiCmd::ToggleExpand);
}

/// 键盘 ↑（capi 拦截，面板第一行）触发的收起
pub fn ui_set_expanded(v: bool) {
    send_cmd(UiCmd::SetExpanded(v));
}

/// 面板内移动视觉高亮（capi 拦截）
pub fn ui_move_hl(delta: i32) {
    send_cmd(UiCmd::MoveHL(delta));
}

/// 面板内按行移动视觉高亮（capi 拦截；-1 在首行时由 UI 线程收起面板）
pub fn ui_row_move(delta: i32) {
    send_cmd(UiCmd::RowMove(delta));
}

/// 选中面板当前高亮项（capi 拦截：空格/回车）
pub fn ui_select_hl() {
    send_cmd(UiCmd::SelectHL);
}

/// 中英切换瞬态提示（capi：Shift 切换后调用）。无坐标版本回退内部记忆锚点。
pub fn ui_mode_hint(ascii: bool) {
    send_cmd(UiCmd::ModeHint { ascii, anchor: None });
}

/// 中英切换瞬态提示（capi ex）：气泡锚在光标行顶上方。
pub fn ui_mode_hint_ex(ascii: bool, anchor: Option<(i32, i32, i32)>) {
    send_cmd(UiCmd::ModeHint { ascii, anchor });
}

/// 收起横条：按横条下标选词（capi 拦截：数字键 / 鼠标点击）
pub fn ui_bar_select(idx: usize) {
    send_cmd(UiCmd::BarSelect(idx));
}

/// 展开面板按行内序号选词（数字键 1-9）。seq 从 1 起。
pub fn ui_select_by_row_seq(seq: i32) {
    send_cmd(UiCmd::SelectByRowSeq(seq));
}

/// 打开 ☰ 菜单（鼠标点击 ☰）
pub fn ui_menu_open() {
    send_cmd(UiCmd::MenuOpen);
}

/// 关闭菜单回横条（capi 拦截：菜单打开时 ←/→）
pub fn ui_menu_close() {
    send_cmd(UiCmd::MenuClose);
}

/// 打开设置窗口（capi：托盘菜单/快捷键；page = 初始页索引 0-5）
/// 原地刷新设置窗（不重建窗口）：导入词库、外部改动后使用
pub fn ui_settings_reload(notice: Option<String>) {
    send_cmd(UiCmd::SettingsReload(notice));
}

/// 重新打开设置窗并显示一条提示（窗口被临时隐藏过时用）
pub fn ui_settings_show_notice(page: i32, notice: String) {
    send_cmd(UiCmd::SettingsShow(page));
    send_cmd(UiCmd::SettingsReload(Some(notice)));
}

/// 重读主题（配色 + 粗细）并重画候选窗
pub fn ui_theme_reload() {
    send_cmd(UiCmd::ThemeReload);
}

pub fn ui_settings_show(page: i32) {
    ui_log(&format!("ui_settings_show: page={page}"));
    send_cmd(UiCmd::SettingsShow(page));
}

/// 关闭设置窗口
pub fn ui_settings_hide() {
    send_cmd(UiCmd::SettingsHide);
}

/// 打开表情窗口（0）/ 符号窗口（1）
pub fn ui_pane_show(pane: usize) {
    ui_log(&format!("ui_pane_show: pane={pane}"));
    send_cmd(UiCmd::PaneShow(pane.min(1) as u8));
}

/// 关闭某个工具窗口（pane: 0 表情 / 1 符号）
pub fn ui_pane_hide(pane: usize) {
    send_cmd(UiCmd::PaneHide(pane.min(1) as u8));
}

/// 兼容旧入口：0/1 → 表情窗，2 → 符号窗
pub fn ui_tools_show(tab: usize) {
    ui_pane_show(if tab >= 2 { 1 } else { 0 });
}

/// 兼容旧入口：两个窗一起关
pub fn ui_tools_hide() {
    send_cmd(UiCmd::PaneHide(0));
    send_cmd(UiCmd::PaneHide(1));
}

/// 打开 / 关闭软键盘（PC 端自绘）。
/// 打开截图选区覆盖窗（冻结图由外壳经 portal 抓取后传入路径）。
pub fn ui_shot_begin(path: String) {
    if !ensure_started() {
        return;
    }
    send_cmd(UiCmd::ShotBegin(path));
}

/// 尺寸输入条是否在等键盘输入（外壳据此把按键转给 core）。
///
/// 为什么走外壳：覆盖窗是 XWayland 的 override-redirect 窗口，合成器不给它
/// Wayland 键盘焦点，X 侧的 grab 也收不到物理按键（XTest 能过是因为绕过了
/// 合成器）。而 fcitx5 引擎本来就能拿到焦点应用的按键 —— 用这条路最可靠。
/// 表情窗斗图搜索框是否正在接收键盘（外壳 keyEvent 据此拦截按键）
static TOOLS_SEARCH_ACTIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

static SHOT_EDIT_ACTIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub fn ui_shot_editor_active() -> bool {
    SHOT_EDIT_ACTIVE.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn ui_shot_editor_key(code: i32) {
    send_cmd(UiCmd::ShotEditKey(code));
}

/// 表情窗斗图搜索框是否正在接收键盘。
pub fn ui_tools_search_active() -> bool {
    TOOLS_SEARCH_ACTIVE.load(std::sync::atomic::Ordering::Relaxed)
}

/// 外壳上报工具窗屏幕位置（左上原点）：[3]=符号窗、[4]=表情窗。
/// 斗图搜索时候选窗以它为锚；X11 由后端在 ConfigureNotify 里更新，
/// macOS/Windows 由外壳在 configure 之后调用这里。
/// 单位跟平台锚点一致：macOS 点，Windows/Linux 设备像素。
pub fn ui_tools_set_pos(win_id: i32, x: i32, y: i32) {
    let idx = match win_id {
        3 => 0,
        4 => 1,
        _ => return,
    };
    PANE_SCREEN_POS.lock_unpoisoned()[idx] = (x, y);
}

/// 外壳把搜索框的按键转给 UI（只处理 ASCII / 退格 / 回车 / Esc）。
pub fn ui_tools_search_key(keysym: i32) {
    send_cmd(UiCmd::PaneSearchKey(0, keysym));
}

/// macOS 原生搜索框回车：直接把查询串交给 core 发起搜索。
pub fn ui_tools_search_query(text: &str) {
    send_cmd(UiCmd::PaneSearchQuery(0, text.to_string()));
}

/// 失焦（切应用 / 关窗）：取消搜索框键盘态。
pub fn ui_tools_search_cancel() {
    send_cmd(UiCmd::PaneSearchBlur(0));
}


/// 取字结果：外壳识别完把 JSON（或错误文案）送回来
pub fn ui_ocr_result(json: Option<String>, err: Option<String>) {
    send_cmd(UiCmd::OcrResult(json, err));
}

pub fn ui_vkbd_show() {
    let ok = ensure_started();
    VKBD_OPEN_AT.store(now_ms(), std::sync::atomic::Ordering::Relaxed);
    ui_log(&format!("vkbd: show 请求 (ui_thread={ok})"));
    send_cmd(UiCmd::VkbdShow);
}

/// 最近一次「点菜单」的时间戳，用来量菜单到窗口上屏的延迟
static VKBD_OPEN_AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn ui_vkbd_hide() {
    send_cmd(UiCmd::VkbdHide);
}

pub fn ui_vkbd_visible() -> bool {
    VKBD_VISIBLE.load(std::sync::atomic::Ordering::Relaxed)
}

/// 软键盘可见状态（capi 无锁查询用）
pub static VKBD_VISIBLE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// 完整 104 键布局（绝对定位）。
/// x / w 单位 = 1/4 u（1u = 44px）；y / h 单位 = 行（行距 47px）。
/// ks 约定：可打印键直接给**生效后的** ASCII；特殊键用 X keysym；
/// 修饰键用负数占位：-1 ⇧ / -2 ⇪ / -3 ⌃ / -4 ⌥ / -5 ⌘。
fn vk_key(label: String, ks: i32, x: i32, y: i32, w: i32, h: i32) -> VkKey {
    VkKey {
        label: slint::SharedString::from(label),
        ks,
        x,
        y,
        w,
        h,
        fs: 14,
        active: false,
    }
}

/// 导航簇（Ins/Home/PgUp…）标签更长，字号缩到 9 才不挤
fn vk_key_nav(label: String, ks: i32, x: i32, y: i32, w: i32, h: i32) -> VkKey {
    VkKey {
        label: slint::SharedString::from(label),
        ks,
        x,
        y,
        w,
        h,
        fs: 9,
        active: false,
    }
}

/// F 行按键只有 0.5u 宽，字号相应缩到 10
fn vk_key_small(label: String, ks: i32, x: i32, y: i32, w: i32, h: i32) -> VkKey {
    VkKey {
        label: slint::SharedString::from(label),
        ks,
        x,
        y,
        w,
        h,
        fs: 10,
        active: false,
    }
}

/// 可打印键：shift/caps 折算成实际字符
fn vk_ch(plain: char, shifted: char, up: bool, x: i32, y: i32, w: i32, h: i32) -> VkKey {
    let c = if up { shifted } else { plain };
    vk_key(c.to_string(), c as i32, x, y, w, h)
}

fn vk_letter(c: char, up: bool, x: i32, y: i32, w: i32) -> VkKey {
    let (l, k) = if up {
        (c.to_ascii_uppercase(), c.to_ascii_uppercase() as i32)
    } else {
        (c, c as i32)
    };
    vk_key(l.to_string(), k, x, y, w, 1)
}

/// 完整 104 键布局（绝对定位）。
/// x / w 单位 = 1/4 u（1u = 44px）；y / h 单位 = 行（行距 47px）。
/// ks 约定：可打印键给**生效后的** ASCII；特殊键用 X keysym；
/// 修饰键用负数占位：-1 ⇧ / -2 ⇪ / -3 ⌃ / -4 ⌥ / -5 ⌘。
fn vkbd_keys(shift: bool, caps: bool, ctrl: bool, alt: bool, cmd: bool, dark: bool, ascii: bool) -> Vec<VkKey> {
    let up = shift != caps;
    let mut k: Vec<VkKey> = Vec::new();
    // 修饰键锁定态：键帽高亮，避免「按了 ⌃ 忘了关」却看不出来
    let mark = |mut key: VkKey, on: bool| {
        key.active = on;
        key
    };

    // ---- 导航簇上方：截屏 / 主题 / 中英 ----
    k.push(vk_key_nav("截屏".into(), -6, 62, 0, 4, 1));
    k.push(vk_key_nav(if dark { "浅色" } else { "深色" }.to_string(), -7, 66, 0, 4, 1));
    k.push(vk_key_nav(if ascii { "英" } else { "中" }.to_string(), -8, 70, 0, 4, 1));

    // ---- F 行 ----
    // 真实键盘的分组：esc 与 F1 之间留大空档，F1-F4 / F5-F8 / F9-F12 三组之间
    // 各留 2q 空档，F12 右边缘与主键区右边缘（x=60）对齐。
    // 每组 = 4 键 × 2q + 3 个 1q 缝 = 11q；四组 + 3 个 2q 组间缝 = 50q。
    k.push(vk_key("esc".into(), 0xFF1B, 0, 0, 4, 1));
    for i in 0..12 {
        // 标准 104 键位置：组内相邻（1u 一键），组间空 0.5u
        let x = 8 + (i as i32) * 4 + (i as i32 / 4) * 2;
        k.push(vk_key(format!("F{}", i + 1), 0xFFBE + i, x, 0, 4, 1));
    }

    // ---- 主键区 ----
    k.push(vk_ch(char::from(0x60), '~', up, 0, 1, 4, 1));
    let shifted_digits = ['!', '@', '#', '$', '%', '^', '&', '*', '(', ')'];
    for (i, d) in ('1'..='9').enumerate() {
        k.push(vk_ch(d, shifted_digits[i], up, 4 + (i as i32) * 4, 1, 4, 1));
    }
    k.push(vk_ch('0', ')', up, 40, 1, 4, 1));
    k.push(vk_ch('-', '_', up, 44, 1, 4, 1));
    k.push(vk_ch('=', '+', up, 48, 1, 4, 1));
    k.push(vk_key_small("backspace".to_string(), 0xFF08, 52, 1, 8, 1));

    k.push(vk_key_small("tab".into(), 0xFF09, 0, 2, 6, 1));
    for (i, c) in "qwertyuiop".chars().enumerate() {
        k.push(vk_letter(c, up, 6 + (i as i32) * 4, 2, 4));
    }
    k.push(vk_ch('[', '{', up, 46, 2, 4, 1));
    k.push(vk_ch(']', '}', up, 50, 2, 4, 1));
    k.push(vk_ch(char::from(0x5c), '|', up, 54, 2, 6, 1));

    k.push(vk_key_small("caps".into(), -2, 0, 3, 7, 1));
    for (i, c) in "asdfghjkl".chars().enumerate() {
        k.push(vk_letter(c, up, 7 + (i as i32) * 4, 3, 4));
    }
    k.push(vk_ch(';', ':', up, 43, 3, 4, 1));
    k.push(vk_ch(char::from(0x27), '"', up, 47, 3, 4, 1));
    k.push(vk_key_small("return".into(), 0xFF0D, 51, 3, 9, 1));

    k.push(vk_key("Shift".into(), -1, 0, 4, 9, 1));
    for (i, c) in "zxcvbnm".chars().enumerate() {
        k.push(vk_letter(c, up, 9 + (i as i32) * 4, 4, 4));
    }
    k.push(vk_ch(',', '<', up, 37, 4, 4, 1));
    k.push(vk_ch('.', '>', up, 41, 4, 4, 1));
    k.push(vk_ch('/', '?', up, 45, 4, 4, 1));
    k.push(vk_key("Shift".into(), -1, 49, 4, 11, 1));

    // 修饰键用英文缩写而不是 ⌃⌥⌘⇧：Slint 的软件渲染每段文本只取一个字族、
    // 没有逐字回退，这几个符号落在默认字族的 cmap 之外，会被画成空白格。
    // 换成 ASCII 标签的代价是更朴素，换来的是不依赖字体覆盖。
    // 两侧排列随平台走：Windows 是 Ctrl Win Alt，macOS 是 Ctrl Option Command。
    // Win 在 Windows 上**不锁定**——它是「按一下弹开始菜单」的普通键，锁住之后
    // 下一个字符会被拼成 Win 组合键（Win+R 会直接跑命令）。
    #[cfg(target_os = "windows")]
    {
        let _ = cmd;
        k.push(mark(vk_key("Ctrl".into(), -3, 0, 5, 4, 1), ctrl));
        k.push(vk_key("Win".into(), 0xFFEB, 4, 5, 5, 1));
        k.push(mark(vk_key("Alt".into(), -4, 9, 5, 4, 1), alt));
        k.push(vk_key("空格".into(), 0x20, 13, 5, 38, 1));
        k.push(vk_key("Alt".into(), -4, 51, 5, 4, 1));
        k.push(vk_key("Win".into(), 0xFFEB, 55, 5, 5, 1));
    }
    #[cfg(not(target_os = "windows"))]
    {
        k.push(mark(vk_key("Ctrl".into(), -3, 0, 5, 4, 1), ctrl));
        k.push(mark(vk_key("Alt".into(), -4, 4, 5, 4, 1), alt));
        k.push(mark(vk_key("Cmd".into(), -5, 8, 5, 5, 1), cmd));
        k.push(vk_key("空格".into(), 0x20, 13, 5, 38, 1));
        k.push(mark(vk_key("Cmd".into(), -5, 51, 5, 5, 1), cmd));
        k.push(mark(vk_key("Alt".into(), -4, 56, 5, 4, 1), alt));
    }

    // ---- 导航簇 ----
    k.push(vk_key_nav("Ins".into(), 0xFF63, 62, 1, 4, 1));
    k.push(vk_key_nav("Home".into(), 0xFF50, 66, 1, 4, 1));
    k.push(vk_key_nav("PgUp".into(), 0xFF55, 70, 1, 4, 1));
    k.push(vk_key_nav("Del".into(), 0xFFFF, 62, 2, 4, 1));
    k.push(vk_key_nav("End".into(), 0xFF57, 66, 2, 4, 1));
    k.push(vk_key_nav("PgDn".into(), 0xFF56, 70, 2, 4, 1));
    k.push(vk_key("↑".into(), 0xFF52, 66, 4, 4, 1));
    k.push(vk_key("←".into(), 0xFF51, 62, 5, 4, 1));
    k.push(vk_key("↓".into(), 0xFF53, 66, 5, 4, 1));
    k.push(vk_key("→".into(), 0xFF54, 70, 5, 4, 1));

    // ---- 数字键盘 ----
    k.push(vk_key_nav("Num".into(), 0xFF7F, 76, 1, 4, 1));
    k.push(vk_key("/".into(), 0x2F, 80, 1, 4, 1));
    k.push(vk_key("*".into(), 0x2A, 84, 1, 4, 1));
    k.push(vk_key("-".into(), 0x2D, 88, 1, 4, 1));
    k.push(vk_key("7".into(), 0x37, 76, 2, 4, 1));
    k.push(vk_key("8".into(), 0x38, 80, 2, 4, 1));
    k.push(vk_key("9".into(), 0x39, 84, 2, 4, 1));
    k.push(vk_key("+".into(), 0x2B, 88, 2, 4, 2));
    k.push(vk_key("4".into(), 0x34, 76, 3, 4, 1));
    k.push(vk_key("5".into(), 0x35, 80, 3, 4, 1));
    k.push(vk_key("6".into(), 0x36, 84, 3, 4, 1));
    k.push(vk_key("1".into(), 0x31, 76, 4, 4, 1));
    k.push(vk_key("2".into(), 0x32, 80, 4, 4, 1));
    k.push(vk_key("3".into(), 0x33, 84, 4, 4, 1));
    k.push(vk_key_small("enter".into(), 0xFF0D, 88, 4, 4, 2));
    k.push(vk_key("0".into(), 0x30, 76, 5, 8, 1));
    k.push(vk_key(".".into(), 0x2E, 84, 5, 4, 1));

    // 中文模式下把标点键的**标签**换成中文标点，送出的键码不变（仍是对应
    // ASCII 键，由 rime 的 punctuator 决定上屏什么）。取值是 rime 的
    // punctuator/full_shape 首项（`symbols.yaml` 展开后的编译产物），与按下后
    // 实际上屏的字符一致 —— full_shape 与 half_shape 并不相同（`[` 前者的
    // 首项是「，后者是【），键帽写错比不写更糟。用户改过 symbols.yaml 时键帽
    // 不跟随：这张表只管显示，不改上屏行为。
    if !ascii {
        for key in k.iter_mut() {
            key.label = match key.ks {
                0x60 => "｀",
                0x7E => "～",
                0x21 => "！",
                0x40 => "＠",
                0x23 => "＃",
                0x24 => "￥",
                0x25 => "％",
                0x5E => "……",
                0x26 => "＆",
                0x2A => "＊",
                0x28 => "（",
                0x29 => "）",
                0x2D => "－",
                0x5F => "——",
                0x2B => "＋",
                0x3D => "＝",
                0x7B => "『",
                0x7D => "』",
                0x7C => "·",
                0x5B => "「",
                0x5D => "」",
                0x3A => "：",
                0x22 => "“",
                0x3B => "；",
                0x27 => "‘",
                0x2C => "，",
                0x2E => "。",
                0x2F => "／",
                0x3C => "《",
                0x3E => "》",
                0x3F => "？",
                0x5C => "、",
                _ => continue,
            }
            .into();
        }
    }

    k
}

/// 键在窗口内占的矩形（逻辑 px），与 `VkbdWindow` 里 `for k in root.keys` 的
/// 布局公式逐项对应：`x = 8 + k.x*11`、`y = 34 + k.y*47 + (k.y>0 ? 14 : 0)`、
/// `w = k.w*11 - 3`、`h = k.h*47 - 3`。
///
/// Windows 的命中测试用它区分「点键」与「拖窗口」：命中之外全部返回
/// `HTCAPTION` —— 与 macOS 上「除键区外任意位置都能拖」一致。几何只随布局变、
/// 与修饰键/主题/中英无关，每次重算一遍比维护增量缓存省心（七十个矩形）。
#[cfg(target_os = "windows")]
fn vk_key_rects(keys: &[VkKey]) -> Vec<(f32, f32, f32, f32)> {
    keys.iter()
        .map(|k| {
            let y = 34.0 + k.y as f32 * 47.0 + if k.y > 0 { 14.0 } else { 0.0 };
            (
                8.0 + k.x as f32 * 11.0,
                y,
                k.w as f32 * 11.0 - 3.0,
                k.h as f32 * 47.0 - 3.0,
            )
        })
        .collect()
}

/// 惰性启动 UI 线程（首次 ui_sync 时）；线程异常退出或 panic 后再次调用会自动重建。
///
/// 不在调用方线程（宿主应用主线程）做 `sleep`：命令先进入无界通道，UI 线程就绪后立即排空。
/// 若 UI 线程刚退出（如无 X 显示或连续崩溃），在冷却窗口（500ms）内跳过重建，避免每次按键自旋。
pub fn ensure_started() -> bool {
    let mut guard = UI_CMD_TX.lock_unpoisoned();
    if let Some(h) = guard.as_ref() {
        if h.alive.load(Ordering::Acquire) {
            return true;
        }
        ui_log("ensure_started: 检测到旧 UI 线程已退出，准备重建");
        *guard = None;
    }
    let now = now_ms();
    let last = UI_LAST_SPAWN_MS.load(Ordering::Relaxed);
    if last != 0 && now.saturating_sub(last) < UI_RESPAWN_COOLDOWN_MS {
        ui_log("ensure_started: 重启冷却中，暂缓拉起");
        return false;
    }
    UI_LAST_SPAWN_MS.store(now, Ordering::Relaxed);
    ui_log(if last == 0 {
        "ensure_started: 首次，启动 UI 线程"
    } else {
        "ensure_started: 自动重启 UI 线程"
    });
    let (tx, rx) = std::sync::mpsc::channel();
    let tx_for_thread = tx.clone();
    let alive = Arc::new(AtomicBool::new(true));
    let alive_for_thread = alive.clone();
    let spawned = std::panic::catch_unwind(|| {
        std::thread::Builder::new()
            .name("heng-ui".into())
            .spawn(move || ui_thread_main(rx, tx_for_thread, alive_for_thread))
    })
    .ok()
    .and_then(|r| r.ok())
    .is_some();
    if spawned {
        *guard = Some(UiThreadHandle { tx, alive });
        return true;
    }
    false
}

// ---- UI 线程内部 ----

mod scene;
use scene::*;

// 预乘 ARGB 像素（32 位视觉，支持窗口透明圆角）。
// #[repr(C)] 保证 b,g,r,a 内存序 = BGRA：Windows DIB 32bpp top-down 的
// 字节布局与之完全一致，blit 时可整块 memcpy（Linux X PutImage 也按
// BGRA 字节序拼包）。
#[derive(Clone, Copy)]
#[repr(C)]
pub struct Argb {
    b: u8,
    g: u8,
    r: u8,
    a: u8,
}
impl Argb {
    const TRANSPARENT: Self = Self { b: 0, g: 0, r: 0, a: 0 };

    /// 将像素切片零拷贝视为预乘 BGRA 字节切片。
    /// `Argb` 是 `#[repr(C)]` 且四个字段均为 `u8`（大小 4、对齐 1、无填充字节），
    /// 内存布局与 `[b, g, r, a]` 逐字节一致。
    #[inline]
    pub(crate) fn as_bgra_bytes(buf: &[Self]) -> &[u8] {
        const _: () = assert!(
            core::mem::size_of::<Argb>() == 4 && core::mem::align_of::<Argb>() == 1
        );
        // SAFETY: Argb 为 #[repr(C)] 四个 u8，无填充、无未初始化字节；
        // Rust 切片总字节数不超过 isize::MAX，指针满足对齐 1。
        unsafe {
            core::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), core::mem::size_of_val(buf))
        }
    }
}
impl Default for Argb {
    fn default() -> Self {
        Self::TRANSPARENT
    }
}
impl TargetPixel for Argb {
    fn blend(&mut self, color: slint::platform::software_renderer::PremultipliedRgbaColor) {
        let a = (255 - color.alpha) as u16;
        self.b = ((self.b as u16 * a) / 255) as u8 + color.blue;
        self.g = ((self.g as u16 * a) / 255) as u8 + color.green;
        self.r = ((self.r as u16 * a) / 255) as u8 + color.red;
        self.a = ((self.a as u16 + color.alpha as u16).min(255)) as u8;
    }
    fn from_rgb(r: u8, g: u8, b: u8) -> Self {
        Self { b, g, r, a: 255 }
    }
    /// 覆写默认实现（默认 = 不透明黑，会导致透明圆角外留黑角）：
    /// 窗口背景填充用预乘透明，圆角外保持 alpha=0。
    fn background() -> Self {
        Self::TRANSPARENT
    }
}

struct XPlatform {
    /// 窗口创建计数：第 1 个组件 = 候选窗（MSW），第 2 个 = 设置窗口（MSW2），
    /// 第 3 个 = 工具窗口（MSW3）。字母区已并入候选窗，不占组件实例。
    n: std::cell::Cell<u32>,
    /// 真实时钟起点：Slint 的 Timer（如 OCR 转圈）与 `duration_until_next_timer_update()` 依赖它。
    start: std::time::Instant,
}
impl XPlatform {
    fn new() -> Self {
        Self {
            n: std::cell::Cell::new(0),
            start: std::time::Instant::now(),
        }
    }
}
impl Platform for XPlatform {
    fn create_window_adapter(
        &self,
    ) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        let n = self.n.get();
        self.n.set(n + 1);
        match n {
            0 => Ok(MSW.with(|w| w.clone())),
            1 => Ok(MSW2.with(|w| w.clone())),
            2 => Ok(MSW3.with(|w| w.clone())),
            3 => Ok(MSW4.with(|w| w.clone())),
            4 => Ok(MSW5.with(|w| w.clone())),
            _ => Ok(MSW6.with(|w| w.clone())),
        }
    }
    fn run_event_loop(&self) -> Result<(), slint::PlatformError> {
        unreachable!("由 ui_thread_main 驱动")
    }
    fn duration_since_start(&self) -> core::time::Duration {
        self.start.elapsed()
    }
}

thread_local! {
    /// 候选窗：纯 Slint 渲染 + 持久缓冲，启用局部脏区重绘
    static MSW: Rc<MinimalSoftwareWindow> =
        MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
    /// 设置窗口（第 2 个组件实例经 XPlatform 计数路由到这里）
    static MSW2: Rc<MinimalSoftwareWindow> =
        MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
    /// 符号窗口（第 3 个组件实例；与表情窗共用 PaneState::draw，render 后叠加半透明 emoji 贴图，
    /// 必须用 NewBuffer 避免局部重绘时对未重画区域的贴图重复混合）
    static MSW3: Rc<MinimalSoftwareWindow> =
        MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    /// 表情窗口（第 4 个组件实例；同上，保持 NewBuffer）
    static MSW4: Rc<MinimalSoftwareWindow> =
        MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    /// 软键盘（第 5 个组件实例；纯 Slint 渲染，启用局部脏区重绘）
    static MSW5: Rc<MinimalSoftwareWindow> =
        MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
    /// 截图覆盖窗（第 6 个组件实例；纯 Slint 渲染，启用局部脏区重绘）
    static MSW6: Rc<MinimalSoftwareWindow> =
        MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
}

/// 将 Slint 返回的脏区折算为行区间 `[y_start, y_end)`；空脏区返回 `None`。
/// 按整行带宽传给后端，内存区间在 `buf` 中天然连续，零拷贝且无需逐行拼包。
fn dirty_row_band(region: &PhysicalRegion, h: u32) -> Option<(u32, u32)> {
    let sz = region.bounding_box_size();
    if sz.width == 0 || sz.height == 0 || h == 0 {
        return None;
    }
    let oy = region.bounding_box_origin().y.max(0) as u32;
    let y0 = oy.min(h);
    let y1 = oy.saturating_add(sz.height).min(h);
    (y0 < y1).then_some((y0, y1))
}

fn merge_row_band(a: Option<(u32, u32)>, b: Option<(u32, u32)>) -> Option<(u32, u32)> {
    match (a, b) {
        (Some((a0, a1)), Some((b0, b1))) => Some((a0.min(b0), a1.max(b1))),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

/// 渲染进可复用帧缓冲，返回本次脏行区间。
/// `fresh_buf == true`（首次分配、尺寸变化或 hide 清空后）先清空部分渲染缓存以整帧绘制。
fn render_reused(
    r: &SoftwareRenderer,
    buf: &mut [Argb],
    w: u32,
    h: u32,
    fresh_buf: bool,
) -> Option<(u32, u32)> {
    if w == 0 || h == 0 || buf.len() < (w as usize).saturating_mul(h as usize) {
        return None;
    }
    if fresh_buf {
        r.set_repaint_buffer_type(RepaintBufferType::NewBuffer);
        r.set_repaint_buffer_type(RepaintBufferType::ReusedBuffer);
    }
    let region = r.render(buf, w as usize);
    if fresh_buf {
        Some((0, h))
    } else {
        dirty_row_band(&region, h)
    }
}

/// 计算事件循环下一次阻塞等待时间（替代固定 8ms 轮询）。
///
/// - `needs_event_polling == false`（macOS）：指针事件经 `wake_ui()` 立刻唤醒，
///   空闲可见时无需高频轮询，仅按各截止时间 / 动画 / 兜底上限等待。
/// - `needs_event_polling == true`（Windows/Linux）：OS 窗口消息未接入 `rx`，
///   窗口可见时按 16ms（高交互如截图/动画按 8ms）泵事件；全隐藏时放宽到 250ms。
fn compute_idle_wait(
    any_visible: bool,
    high_rate: bool,
    needs_event_polling: bool,
    has_active_animations: bool,
    next_deadline: Option<Duration>,
) -> Duration {
    const IDLE_CAP: Duration = Duration::from_millis(250);
    const POLL_ACTIVE: Duration = Duration::from_millis(8);
    const POLL_VISIBLE: Duration = Duration::from_millis(16);

    let mut wait = if has_active_animations {
        POLL_ACTIVE
    } else if !any_visible {
        IDLE_CAP
    } else if !needs_event_polling {
        IDLE_CAP
    } else if high_rate {
        POLL_ACTIVE
    } else {
        POLL_VISIBLE
    };
    if let Some(d) = next_deadline {
        wait = wait.min(d.max(Duration::from_millis(1)));
    }
    wait
}

/// 平台窗口后端：把预乘 ARGB 帧呈现到屏幕并回传指针事件。
/// win: 0 = 候选窗，1 = 设置窗口。
trait UiBackend {
    /// 定位 + 调整窗口尺寸（屏幕坐标）
    fn configure(&mut self, win: u8, x: i32, y: i32, w: u32, h: u32);
    /// 显示 / 隐藏（win=0 候选窗不得夺取前台焦点；win=1 设置窗口可激活）
    fn set_mapped(&mut self, win: u8, mapped: bool);
    /// 呈现一帧预乘 ARGB（buf 长度 = w*h，字节序 BGRA）
    fn blit(&mut self, win: u8, buf: &[Argb], w: u32, h: u32);
    /// 呈现脏行区间 `[y_start, y_end)`；默认退回整帧 `blit`（如 macOS 全帧回调）。
    fn blit_rows(&mut self, win: u8, buf: &[Argb], w: u32, h: u32, y_start: u32, y_end: u32) {
        if y_start < y_end {
            self.blit(win, buf, w, h);
        }
    }
    /// 平台指针/窗口事件是否需要定时轮询（macOS 指针事件主动唤醒 UI 线程，返回 false）。
    fn needs_event_polling(&self) -> bool {
        true
    }

    /// 请外壳开始拖动某个窗口（默认不支持）
    fn begin_drag(&mut self, _win: u8) {}
    /// 非阻塞泵平台事件，逐个交给 sink（tag=窗口，PointerMoved/Pressed/Released/Exited/Closed）
    fn poll_events(&mut self, sink: &mut dyn FnMut(u8, WindowEvent));

    /// 截图覆盖窗的键盘：回车确认 / Esc 取消（由后端抓键盘后记录）
    fn take_shot_key(&mut self) -> Option<(u8, bool)> {
        None
    }
    /// 截图文具工具：抓/放键盘（默认不实现）
    fn grab_kbd(&mut self, _on: bool) {}
    /// X keycode → 字符（默认不实现）
    fn key_char(&mut self, _code: u8, _shift: bool) -> Option<char> {
        None
    }
    /// 截图尺寸输入：开/关 1×1 键盘捕获窗（它才能拿到合成器的物理按键）
    fn shot_key_window(&mut self, _on: bool) {}
    /// 按窗口标题找窗口并把输入焦点给它（截图文字输入框用）
    fn focus_window_by_name(&mut self, _name: &str) -> bool {
        false
    }
}

#[cfg(target_os = "linux")]
fn create_backend() -> Option<Box<dyn UiBackend>> {
    Some(Box::new(x11_backend::XWindow::new()?))
}

#[cfg(target_os = "windows")]
fn create_backend() -> Option<Box<dyn UiBackend>> {
    Some(Box::new(win_backend::WinWindow::new()?))
}

// macOS 后端（M-P4）：core 只渲染，窗口操作经 heng_set_window_handler
// 交给外壳在主线程执行 —— AppKit 的窗口调用必须在主线程，而 UI 线程是
// core 自己spawn 的 Rust 线程，不能直接碰 NSPanel。
#[cfg(target_os = "macos")]
fn create_backend() -> Option<Box<dyn UiBackend>> {
    Some(Box::new(mac_backend::MacWindow::new()?))
}

// 其他平台无后端：自绘候选窗不可用，引擎/会话/配置等其余能力不受影响。
#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
fn create_backend() -> Option<Box<dyn UiBackend>> {
    None
}

/// 系统 DPI 缩放因子（96dpi = 1.0）。渲染与窗口尺寸均按此放大；
/// 指针事件坐标反向除回逻辑像素。
///
/// RDP / 无显示面会话会把桌面窗口、系统、显示器 effective DPI 虚拟化成 96，
/// 前台窗口仍返回真实值（本机注册 AppliedDPI=144，前台窗口 144、桌面窗口 96）。
/// 因此先问前台窗口，再回落桌面窗口，最后才用 `LOGPIXELSX`——后者取决于进程
/// DPI 感知状态，未声明感知的宿主进程里会返回虚拟化的 96，缩放静默退化成 1.0。
///
/// `HENG_UI_SCALE` 可显式指定缩放（0.5–4.0），用于多屏异构与无显示面环境。
/// 多屏异构缩放下取的是前台窗口所在屏的 DPI，窗口拖到另一屏后下一次取值才更新。
///
/// 调用点在布局与绘制路径上有十几处，探测结果带 500ms 缓存。
#[cfg(target_os = "windows")]
fn ui_scale() -> f32 {
    if let Some(v) = ui_scale_env() {
        return v;
    }
    ui_scale_probe()
}

/// 平台探测结果，短 TTL 缓存：一帧里被调用多次时不重复问前台窗口与注册表；
/// 窗口拖到另一屏后最多 500ms 跟上。
#[cfg(target_os = "windows")]
fn ui_scale_probe() -> f32 {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    const TTL: Duration = Duration::from_millis(500);
    static CACHE: Mutex<Option<(Instant, f32)>> = Mutex::new(None);

    let now = Instant::now();
    {
        let g = CACHE.lock_unpoisoned();
        if let Some((t, v)) = *g {
            if now.duration_since(t) < TTL {
                return v;
            }
        }
    }
    let v = ui_scale_detect();
    {
        let mut g = CACHE.lock_unpoisoned();
        *g = Some((now, v));
    }
    v
}

#[cfg(target_os = "windows")]
fn ui_scale_detect() -> f32 {
    use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetDesktopWindow, GetForegroundWindow,
    };
    unsafe {
        let fg = GetForegroundWindow();
        if fg as isize != 0 {
            let d = GetDpiForWindow(fg);
            if d >= 96 {
                return d as f32 / 96.0;
            }
        }
    }
    // 无前台窗口（RDP / 锁屏 / 后台服务）时，桌面窗口与系统 DPI 都被
    // 虚拟化成 96；AppliedDPI 是系统主屏缩放设置，不受会话状态影响。
    if let Some(v) = ui_scale_registry() {
        return v;
    }
    unsafe {
        let d = GetDpiForWindow(GetDesktopWindow());
        if d >= 96 {
            return d as f32 / 96.0;
        }
    }
    ui_scale_fallback()
}

/// HKCU\Control Panel\Desktop\WindowMetrics\AppliedDPI：系统主屏缩放。
/// 该项由「显示设置 → 缩放」写入，RDP / 无前台窗口会话里仍保留真实值。
#[cfg(target_os = "windows")]
fn ui_scale_registry() -> Option<f32> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER,
        KEY_READ,
    };
    let subkey: Vec<u16> = "Control Panel\\Desktop\\WindowMetrics\0"
        .encode_utf16().collect();
    let name: Vec<u16> = "AppliedDPI\0".encode_utf16().collect();
    unsafe {
        let mut hkey: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ,
                         &mut hkey) != 0 {
            return None;
        }
        let mut dpi: u32 = 0;
        let mut size = std::mem::size_of::<u32>() as u32;
        let mut kind: u32 = 0;
        let rc = RegQueryValueExW(
            hkey, name.as_ptr(), std::ptr::null_mut(), &mut kind,
            &mut dpi as *mut u32 as *mut u8, &mut size);
        RegCloseKey(hkey);
        if rc == 0 && dpi >= 96 {
            Some(dpi as f32 / 96.0)
        } else {
            None
        }
    }
}

/// `HENG_UI_SCALE` 覆盖平台探测结果。进程内不会变，取一次即可。
#[cfg(target_os = "windows")]
fn ui_scale_env() -> Option<f32> {
    use std::sync::OnceLock;
    static CACHE: OnceLock<Option<f32>> = OnceLock::new();
    *CACHE.get_or_init(|| {
        let v = std::env::var("HENG_UI_SCALE").ok()?.parse::<f32>().ok()?;
        (0.5..=4.0).contains(&v).then_some(v)
    })
}

/// 老系统（< Win10 1607）回落：GetDC(NULL) + LOGPIXELSX
#[cfg(target_os = "windows")]
fn ui_scale_fallback() -> f32 {
    use windows_sys::Win32::Graphics::Gdi::{GetDC, GetDeviceCaps, ReleaseDC, LOGPIXELSX};
    unsafe {
        let dc = GetDC(std::ptr::null_mut());
        if dc.is_null() {
            return 1.0;
        }
        let dpi = GetDeviceCaps(dc, LOGPIXELSX as i32);
        ReleaseDC(std::ptr::null_mut(), dc);
        (dpi.max(96) as f32) / 96.0
    }
}

/// macOS：向外壳问主屏 backingScaleFactor（Retina=2.0）。
/// 问不到时回落到 1.0（与原行为一致）。
#[cfg(target_os = "macos")]
fn ui_scale() -> f32 {
    mac_backend::reported_scale().unwrap_or(1.0)
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn ui_scale() -> f32 {
    1.0
}

/// HENG_UI_WORK="top,bottom" 覆盖工作区（测试钩子，优先于平台实现）
fn work_area_env() -> Option<(i32, i32)> {
    let env = std::env::var("HENG_UI_WORK").ok()?;
    let parts: Vec<&str> = env.splitn(2, ',').collect();
    if parts.len() == 2 {
        if let (Ok(top), Ok(bottom)) = (parts[0].trim().parse(), parts[1].trim().parse()) {
            return Some((top, bottom));
        }
    }
    None
}

/// 光标锚点坐标的域：Windows 外壳把 Win32 的 `RECT` 原样上报，是**设备像素**；
/// macOS 外壳按 IMK 屏幕坐标直传、Linux 外壳取 fcitx5 的 `cursorRect`，都是**逻辑点**。
/// 定位参数必须与锚点同域（Windows 的 SetWindowPos 要设备像素，macOS 的
/// setFrameOrigin 要点），而 `work_area_at` 的返回与窗口高 `h_total` 恒为设备像素。
/// 跨域的换算集中在这两个函数里，避免就近乘一个 scale 造成双重缩放。
#[inline]
fn caret_in_device_px() -> bool {
    cfg!(target_os = "windows")
}

/// 光标锚点值 → 设备像素
#[inline]
fn caret_to_dev(v: i32, scale: f32) -> i32 {
    if caret_in_device_px() {
        v
    } else {
        (v as f32 * scale).round() as i32
    }
}

/// 设备像素 → 光标锚点域
#[inline]
fn dev_to_caret(v: i32, scale: f32) -> i32 {
    if caret_in_device_px() {
        v
    } else {
        (v as f32 / scale).round() as i32
    }
}

/// 查询指定点所在显示器的工作区（任务栏除外）的上下边界（设备 px）。
/// 用于展开面板的向上翻转判断：光标下方放不下时朝上展开。
/// 返回 (top, bottom)；查不到返回 None（此时不翻转，维持向下展开）。
/// 测试钩子：HENG_UI_WORK="top,bottom" 可覆盖（沙箱无真实显示器）。
#[cfg(target_os = "windows")]
fn work_area_at(x: i32, y: i32) -> Option<(i32, i32)> {
    if let Some(v) = work_area_env() {
        return Some(v);
    }
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    unsafe {
        let pt = POINT { x, y };
        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        if hmon.is_null() {
            return None;
        }
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(hmon, &mut mi) == 0 {
            return None;
        }
        Some((mi.rcWork.top, mi.rcWork.bottom))
    }
}

/// Linux：经 x11rb randr 查所在显示器的 CRTC 工作区（对标 Windows 的
/// MonitorFromPoint + GetMonitorInfo）。展开面板放不下时据此向上翻转。
#[cfg(target_os = "linux")]
fn work_area_at(x: i32, y: i32) -> Option<(i32, i32)> {
    if let Some(v) = work_area_env() {
        return Some(v);
    }
    use x11rb::connection::Connection;
    use x11rb::protocol::randr::ConnectionExt as _;
    let conn = X_CONN.with(|c| c.borrow().clone())?;
    let root = conn.setup().roots.first()?.root;
    if let Some(res) = conn
        .randr_get_screen_resources(root)
        .ok()
        .and_then(|c| c.reply().ok())
    {
        for crtc in res.crtcs {
            let Some(info) = res
                .outputs
                .iter()
                .find_map(|&out| {
                    conn.randr_get_crtc_info(out, crtc)
                        .ok()
                        .and_then(|c| c.reply().ok())
                })
            else {
                continue;
            };
            if info.mode == 0 {
                continue; // 该输出未启用
            }
            let (rx, ry) = (info.x as i32, info.y as i32);
            let (cw, ch) = (info.width as i32, info.height as i32);
            if cw > 0 && ch > 0 && x >= rx && x < rx + cw && y >= ry && y < ry + ch {
                return Some((ry, ry + ch));
            }
        }
    }
    // 回退：整个屏幕范围（无 randr / 单屏异常时仍能防止溢出屏幕）
    let screen = conn.setup().roots.first()?;
    Some((0, screen.height_in_pixels as i32))
}

/// macOS：工作区由外壳经 heng_set_work_area 上报（取 NSScreen.visibleFrame，
/// 已排除 Dock 与菜单栏），语义对标 Windows 的 rcWork / Linux 的 CRTC。
/// 未上报时返回 None —— 此时维持向下展开，与其余平台「查不到就不翻转」的约定一致。
#[cfg(target_os = "macos")]
fn work_area_at(_x: i32, _y: i32) -> Option<(i32, i32)> {
    work_area_env().or_else(|| mac_backend::work_area())
}

/// 其余未适配的平台：恒不可用（维持向下展开）。
#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
fn work_area_at(_x: i32, _y: i32) -> Option<(i32, i32)> {
    None
}

/// UI 线程持有的 X 连接：供 work_area_at 查显示器工作区（避免另开连接）
#[cfg(target_os = "linux")]
thread_local! {
    static X_CONN: RefCell<Option<Rc<x11rb::rust_connection::RustConnection>>> =
        const { RefCell::new(None) };
}

// =====================================================================
// Linux 后端：override-redirect X 窗口（x11rb）
// =====================================================================
// =====================================================================
// macOS 后端（M-P4）：渲染留在 core，窗口操作投递到主线程
//
// 为什么是这个形状（架构决定，别改）：
//
// AppKit 的窗口操作**必须在主线程**，而 core 的 UI 线程是自己 spawn 的
// `heng-ui` Rust 线程。在这里面直接碰 NSPanel 会崩或无响应。
// 另两条路都更差：
//   - 让 UI 线程变主线程 → 要改 core 的 ensure_started 语义，另两端也在用；
//   - Rust 侧自己跑一个 NSApp → 一个进程只能有一个 run loop，与外壳冲突。
//
// 所以：core 只负责「算出这一帧长什么样」（slint 渲染，平台无关，三端共用），
// 窗口这一公里交给外壳 —— 外壳本来就知道 macOS 的窗口长什么样，
// 而且那是 AppKit 的主线程，天经地义。
//
// 两个回调（范式照 `heng_set_service_handler`）：
//   1. 窗口回调：core → 外壳。几何与贴帧分开两个 op，参数类型各自贴切，
//      不像「把 i32 塞进 Argb*」那样 hacky。
//   2. 指针上报：外壳 → core。外壳在主线程收到鼠标后调用，
//      core 排空队列转成 Slint WindowEvent（复用既有契约，不新增事件模型）。
//
// 坐标系：core 三端统一传**左上原点**（X11 原生如此，Win 在后端里翻）。
// AppKit 是**左下原点**，翻转在外壳侧做（`screenH - (y + h)`），
// core 这边一律保持左上原点，不做平台相关变换。
// =====================================================================
#[cfg(target_os = "macos")]
#[path = "backend_mac.rs"]
pub mod mac_backend;

#[cfg(target_os = "linux")]
#[path = "backend_x11.rs"]
mod x11_backend;

#[cfg(target_os = "windows")]
#[path = "backend_win.rs"]
mod win_backend;

/// 从用户补丁刷新候选窗排布方向与每页候选数（启动与 ThemeReload 时调用，热路径零磁盘 IO）。
fn reload_layout_prefs(sett: &Settings) {
    let horizontal = sett
        .get_path(crate::settings::PATCH_WEASEL, "style/horizontal")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    // 0 表示未显式配置：横排按原样尽量铺满一行（最多 10 个），竖排默认 5 个
    let page_size = sett
        .get_path(crate::settings::PATCH_DEFAULT, "menu/page_size")
        .and_then(|v| v.as_i64())
        .map(|n| n.clamp(3, 9) as i32)
        .unwrap_or(0);
    UI_BAR_VERTICAL.store(!horizontal, Ordering::Relaxed);
    UI_PAGE_SIZE.store(page_size, Ordering::Relaxed);
}

/// 竖排候选列表布局：每条候选独占一行，首行右侧为 ▾/☰ 按钮留白；宽度按内容自适应并封顶于面板宽。
/// 返回 `(cells, 逻辑宽, 逻辑高)`。
fn build_vertical_bar_cells(all: &[String], hl_global: i32) -> (Vec<CandCell>, i32, i32) {
    let margin = lay_px(6.0);
    let font = current_cand_font();
    let num_font = lay_num_font();
    let (pad_l, pad_s, pad_r) = (lay_px(6.0), lay_px(3.0), lay_px(6.0));
    let btn_band = lay_px(58.0);
    let max_panel_w = lay_panel_w();
    let min_panel_w = lay_px(180.0);
    let row_h = lay_row_h();
    let top = lay_flow_top();

    // 第一遍：测量最长候选，推导出紧凑而舒展的竖排窗口宽度
    let mut need_w = min_panel_w;
    for (i, t) in all.iter().enumerate() {
        let emoji_img = emoji_image_for(t);
        let text_w = if emoji_img.is_some() {
            lay_px(20.0)
        } else {
            measure_w(t, font)
        };
        let num_str = (i + 1).to_string();
        let nw = measure_w(&num_str, num_font);
        let cell_w = pad_l + nw + pad_s + text_w + pad_r;
        let row_need = margin * 2 + cell_w + if i == 0 { btn_band } else { lay_px(8.0) };
        if row_need > need_w {
            need_w = row_need;
        }
    }
    let panel_w = need_w.min(max_panel_w);

    // 第二遍：生成逐行竖排格子（首行避开右侧 ▾/☰ 按钮）
    let mut cells = Vec::with_capacity(all.len());
    for (i, t) in all.iter().enumerate() {
        let num_str = (i + 1).to_string();
        let nw = measure_w(&num_str, num_font);
        let emoji_img = emoji_image_for(t);
        let row_w = if i == 0 {
            (panel_w - margin * 2 - btn_band).max(lay_px(80.0))
        } else {
            (panel_w - margin * 2).max(lay_px(80.0))
        };
        let disp = if emoji_img.is_none() {
            let avail = (row_w - pad_l - nw - pad_s - pad_r).max(0);
            if measure_w(t, font) > avail {
                let mut cap = ((avail as usize) / 12).max(1);
                let mut d = mid_ellipsis(t, cap);
                while cap > 1 && measure_w(&d, font) > avail {
                    cap -= 1;
                    d = mid_ellipsis(t, cap);
                }
                d
            } else {
                t.clone()
            }
        } else {
            String::new()
        };
        let (cell_text, cell_img, cell_has_img) = match emoji_img {
            Some(img) => (String::new(), img, true),
            None => (disp, slint::Image::default(), false),
        };
        cells.push(CandCell {
            num: SharedString::from(num_str),
            nw,
            text: SharedString::from(cell_text),
            hl: (i as i32) == hl_global,
            x: margin,
            y: top + (i as i32) * row_h,
            w: row_w,
            img: cell_img,
            has_img: cell_has_img,
            num_hidden: false,
        });
    }
    let rows = (all.len() as i32).max(1);
    let total_h = (top + (rows - 1) * row_h + lay_cell_h() + lay_px(6.0)).max(lay_bar_h());
    (cells, panel_w, total_h)
}

/// 收起态候选条/列表格子：支持横排流式与竖排列表，受 `menu/page_size`（3..=9）约束。
/// bar_base = 列表首项的全局序号，点击/空格/数字键选词换算用。
/// 同时登记 bar_items 缓存（导航不重取词）与词数/高亮/尺寸共享状态。
fn set_bar_cells(
    ui: &CandWindow,
    engine: &crate::engine::Engine,
    rime_id: RimeSessionId,
    snapshot: &crate::engine::ContextSnapshot,
    local: Option<&LocalCandidates>,
    bar_base: &Cell<i32>,
    bar_items: &RefCell<Vec<String>>,
    panel_hl: &Cell<i32>,
    bar_dim: &Cell<(i32, i32)>,
) {
    let vertical = UI_BAR_VERTICAL.load(Ordering::Relaxed);
    let custom_ps = UI_PAGE_SIZE.load(Ordering::Relaxed);
    // 横排默认尽量铺满一行（最多 10 个，保持微信式最优横排体验）；
    // 仅当用户在设置页显式配置了 menu/page_size (3..=9) 时才按该上限截断。
    // 竖排未显式配置时默认显示 5 个。
    let page_limit: usize = if custom_ps >= 3 {
        custom_ps.clamp(3, 9) as usize
    } else if vertical {
        5
    } else {
        10
    };
    let source = match local {
        Some(list) => Ok((list.titles.iter().take(page_limit).cloned().collect(), panel_hl.get(), 0)),
        None => engine.get_bar_candidates(rime_id, page_limit),
    };
    let (mut texts, hl, base) = match source {
        Ok((t, hl, base)) => (t, hl, base),
        Err(_) => (
            snapshot
                .candidates
                .iter()
                .filter(|c| !c.text.is_empty())
                .map(|c| c.text.clone())
                .collect(),
            snapshot.highlighted,
            snapshot.page_no * snapshot.page_size.max(1),
        ),
    };
    // 引擎完全给不出候选（比如 "ix"）：用快照里的合成候选补齐
    // （「原样上屏」+ 手误纠正出来的字），否则横条是个空窗。
    if texts.is_empty() {
        texts = snapshot
            .candidates
            .iter()
            .filter(|c| !c.text.is_empty())
            .take(page_limit)
            .map(|c| c.text.clone())
            .collect();
    } else if texts.len() > page_limit {
        texts.truncate(page_limit);
    }
    bar_base.set(base);
    // macOS：外壳推送的 inline_preedit 是唯一真相源，已推送时直接命中内存，
    // 避免每键重读磁盘解析 weasel.custom.yaml。
    #[cfg(target_os = "macos")]
    let inline_on = mac_backend::inline_preedit()
        .or_else(|| {
            crate::settings::Settings::new(engine)
                .get_path(crate::settings::PATCH_WEASEL, "style/inline_preedit")
                .and_then(|v| v.as_bool())
        })
        .unwrap_or(false);
    #[cfg(not(target_os = "macos"))]
    let inline_on = crate::settings::Settings::new(engine)
        .get_path(crate::settings::PATCH_WEASEL, "style/inline_preedit")
        .and_then(|v| v.as_bool())
        .unwrap_or(false); // Linux 默认关
    // 内嵌关：字母区由本窗口画，光标位置也要自己画（宿主没有 marked text 可依托）。
    // cursor_pos 是原串（纯 ASCII）的字节偏移，与显示串的字符下标一一对应。
    let (input_text, letters_prefix) = if !inline_on {
        let display = crate::engine::display_preedit(&snapshot.preedit);
        let caret = (snapshot.cursor_pos.max(0) as usize).min(display.chars().count());
        let prefix: String = display.chars().take(caret).collect();
        (display, prefix)
    } else {
        (String::new(), String::new())
    };
    ui.set_input_text(input_text.into());
    ui.set_letters_prefix(letters_prefix.into());
    ensure_emoji_sheet(engine.shared_data_dir());

    if vertical {
        let visible = texts.len().max(1);
        let clamped_hl = hl.min(visible as i32 - 1).max(0);
        panel_hl.set(clamped_hl);
        UI_HL.store(clamped_hl, Ordering::Relaxed);
        UI_BAR_COUNT.store(texts.len() as i32, Ordering::Relaxed);
        *bar_items.borrow_mut() = texts.clone();
        let (cells, vw, vh) = build_vertical_bar_cells(&texts, clamped_hl);
        bar_dim.set((vw, vh));
        ui.set_bar_vertical(true);
        ui.set_bar_height(vh);
        ui.set_panel_width(vw);
        ui.set_all_cells(ModelRc::new(VecModel::from(cells)));
    } else {
        // 横排收起条：只保留首行可见词且不超过 page_limit
        let (cells0, _) = build_flow_cells(&texts, hl);
        let visible = cells0.iter().filter(|c| c.y == lay_flow_top()).count().max(1);
        let visible = visible.min(texts.len());
        texts.truncate(visible);
        let clamped_hl = hl.min(visible as i32 - 1).max(0);
        panel_hl.set(clamped_hl);
        UI_HL.store(clamped_hl, Ordering::Relaxed);
        UI_BAR_COUNT.store(visible as i32, Ordering::Relaxed);
        *bar_items.borrow_mut() = texts.clone();
        let (cells, _rows) = build_flow_cells(&texts, clamped_hl);
        let bw = lay_panel_w();
        let bh = lay_bar_h();
        bar_dim.set((bw, bh));
        ui.set_bar_vertical(false);
        ui.set_bar_height(bh);
        ui.set_panel_width(bw);
        ui.set_all_cells(ModelRc::new(VecModel::from(cells)));
    }
    // 中英角标：状态来自 get_status（ContextSnapshot 已不含 ascii 位）
    if let Ok(st) = engine.get_status(rime_id) {
        ui.set_ascii(st.is_ascii_mode);
    }
}


/// 中间省略：字符数超 cap 时保留前半 + … + 后半（微信同款截断样式）
fn mid_ellipsis(t: &str, cap: usize) -> String {
    let chars: Vec<char> = t.chars().collect();
    if chars.len() <= cap {
        return t.to_string();
    }
    if cap < 1 {
        return "…".into();
    }
    let front = (cap - 1 + 1) / 2; // 前半多留一位
    let back = cap - 1 - front;
    let mut s: String = chars[..front].iter().collect();
    s.push('…');
    if back > 0 {
        s.extend(chars[chars.len() - back..].iter());
    }
    s
}

/// 字符宽度估算（宁可估宽绝不估窄）——候选格与条内字母区共用。
/// 基准：14px DejaVu Sans 实测（PIL getlength），系数含 ~15% 余量。
/// 估算偏小的后果：slint Text 在格内 elide 出省略号（用户红线：只有
/// 单词挤满整行才允许省略号）。
/// ① 0x1F000+ / 0x2600-0x27BF / 0x2B00-0x2BFF：原生 emoji 区 → 22px
/// ② 后跟 FE0F 的符号强制 emoji 呈现（⬆️⏰⌚▶️ 等散布各符号区）→ 22px
/// ③ 0x2000 以上全部 → 15px：CJK 实渲染 ≈ 字号宽（14），留 1px 余量
/// ④ 变体选择符 0xFE00-0xFE0F / ZWJ 0x200D → 0；ASCII → 10px
///   （"windows" 实测 60.4px/7 字 ≈ 8.6px/字，10px 覆盖大写与宽字母）
fn estimate_w(text: &str) -> i32 {
    let chs: Vec<char> = text.chars().collect();
    chs.iter()
        .enumerate()
        .map(|(i, &c)| {
            let u = c as u32;
            if (0xFE00..=0xFE0F).contains(&u) || u == 0x200D {
                0
            } else if u >= 0x1F000
                || (0x2600..=0x27BF).contains(&u)
                || (0x2B00..=0x2BFF).contains(&u)
            {
                22
            } else if chs
                .get(i + 1)
                .is_some_and(|&n| (0xFE00..=0xFE0F).contains(&(n as u32)) || n as u32 == 0x200D)
            {
                22
            } else if u >= 0x2000 {
                15
            } else {
                10
            }
        })
        .sum()
}

/// 候选窗探针句柄：UI 线程创建组件后登记，供 measure_w 实测文本宽。
thread_local! {
    static PROBE: RefCell<Option<Rc<CandWindow>>> = const { RefCell::new(None) };
}

/// 实测文本排版宽（逻辑px，含 1px 防舍入余量）：用候选窗里的隐藏探针 Text
/// 按指定字号测量，任何字号/字符集（CJK/ASCII/emoji）都精确——取代随字号
/// 漂移的估算系数表（估算偏窄 = slint elide = 全员省略号事故）。
/// 探针未登记（UI 线程外/启动早期）时退回估算表。
fn measure_w(text: &str, font: i32) -> i32 {
    measure_w_weight(text, font, 800)
}

/// 同 measure_w，但可指定字重：候选格按最粗量，搜索框等普通正文按 400 量，
/// 否则粗体宽度会把插入点算偏。
fn measure_w_weight(text: &str, font: i32, weight: i32) -> i32 {
    if text.is_empty() {
        return 0;
    }
    // 预留 1px 舍入余量（下面 ceil + 1）
    PROBE.with(|p| {
        if let Some(ui) = p.borrow().as_ref() {
            ui.set_probe_text(text.into());
            ui.set_probe_font(font);
            ui.set_probe_weight(weight);
            ui.get_probe_width().ceil() as i32 + 1
        } else {
            estimate_w(text)
        }
    })
}

thread_local! {
    /// 表情雪碧图（与 tool 面板共用 same 资源，懒加载一次）
    static EMOJI_SHEET: RefCell<Option<std::rc::Rc<crate::tools_data::EmojiSheet>>> =
        const { RefCell::new(None) };
    /// emoji 字符 → 裁好的贴图（Slint 画不了彩色 emoji 字形）
    static EMOJI_IMGS: RefCell<std::collections::HashMap<String, slint::Image>> =
        RefCell::new(std::collections::HashMap::new());
}

/// 进程内唯一的一份雪碧图：候选贴图和工具面板共用，避免解码两份（约 11.5MB）
fn emoji_sheet_rc(
    dir: Option<&std::path::Path>,
) -> Option<std::rc::Rc<crate::tools_data::EmojiSheet>> {
    ensure_emoji_sheet(dir);
    EMOJI_SHEET.with(|s| s.borrow().clone())
}

fn ensure_emoji_sheet(dir: Option<&std::path::Path>) {
    let loaded = EMOJI_SHEET.with(|s| s.borrow().is_some());
    if loaded {
        return;
    }
    let Some(d) = dir else { return };
    if let Some(sheet) = crate::tools_data::load_emoji_sheet(d) {
        EMOJI_SHEET.with(|s| *s.borrow_mut() = Some(std::rc::Rc::new(sheet)));
    }
}

/// 取 emoji 贴图（按需裁剪并缓存）
fn emoji_image_for(t: &str) -> Option<slint::Image> {
    if let Some(img) = EMOJI_IMGS.with(|m| m.borrow().get(t).cloned()) {
        return Some(img);
    }
    let sheet = EMOJI_SHEET.with(|s| s.borrow().clone())?;
    let idx = sheet.lookup(t)?;
    let cell = sheet.cell;
    let (x0, y0) = ((idx % sheet.cols) * cell, (idx / sheet.cols) * cell);
    if x0 + cell > sheet.w || y0 + cell > sheet.h {
        return None;
    }
    let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(cell as u32, cell as u32);
    {
        let dst = buf.make_mut_slice();
        for row in 0..cell {
            let src = ((y0 + row) * sheet.w + x0) * 4;
            for col in 0..cell {
                let p = src + col * 4;
                dst[row * cell + col] = slint::Rgba8Pixel {
                    r: sheet.pixels[p],
                    g: sheet.pixels[p + 1],
                    b: sheet.pixels[p + 2],
                    a: sheet.pixels[p + 3],
                };
            }
        }
    }
    let img = slint::Image::from_rgba8(buf);
    EMOJI_IMGS.with(|m| {
        m.borrow_mut().insert(t.to_string(), img.clone());
    });
    Some(img)
}

/// 当前候选字号（探针未登记时回默认 16）
fn current_cand_font() -> i32 {
    PROBE.with(|p| {
        p.borrow()
            .as_ref()
            .map(|u| u.get_cand_font())
            .unwrap_or(16)
    })
}

/// 内容自适应流式排布（收起单行同款）：格子宽度随词长走，一行能塞几个塞几个，
/// 不限个数；超长词封顶整行宽并中间省略。序号每行从 1 开始。
/// 返回 (cells, 行数)。hl_global 为当前选中候选的全局序号。
/// 宽度一律实测（measure_w），估算表仅作探针未就绪的兜底。
fn build_flow_cells(all: &[String], hl_global: i32) -> (Vec<CandCell>, i32) {
    let margin = lay_px(6.0);
    let gap = lay_px(3.0);
    let font = current_cand_font();
    let num_font = lay_num_font();
    // 格内水平留白等比且左右对称（与 slint HorizontalLayout 的 padding/spacing 一致）
    let (pad_l, pad_s, pad_r) = (lay_px(6.0), lay_px(3.0), lay_px(6.0));
    let panel_w = lay_panel_w();
    // 首行右侧给 ▾/☰ 两个按钮留位（按钮带设计 58）；展开行给滚动条留位
    let first_row_right = panel_w - margin - lay_px(58.0);
    let row_right = panel_w - margin - lay_px(8.0);
    let mut cells: Vec<CandCell> = Vec::new();
    let (mut x, mut y) = (margin, lay_flow_top());
    let mut num = 0i32;
    for (i, t) in all.iter().enumerate() {
        let disp = t.clone();
        // 是否表情以雪碧图为准：ZWJ 组合（🧝‍♂️ 这类）用字符范围判断会漏，
        // 漏了就走 Text 渲染，Slint 画不出彩色 emoji → 候选格一片空白
        let emoji_img = emoji_image_for(&disp);
        // 表情走贴图，宽度固定，不用文字实测（Slint 量不到 emoji 字形）
        let text_w = if emoji_img.is_some() {
            lay_px(20.0)
        } else {
            measure_w(&disp, font)
        };
        // 序号按实际数字实测宽度（两位数自然更宽，序号与正文不再离太远）
        let num_str = (num + 1).to_string();
        let nw = measure_w(&num_str, num_font);
        let full_w = pad_l + nw + pad_s + text_w + pad_r;
        // 当前装不下完整一词 → 换行（每词完整显示，绝不截断塞边角）
        let top = lay_flow_top();
        let right = if y == top { first_row_right } else { row_right };
        if x + full_w > right && num > 0 {
            y += lay_row_h();
            x = margin;
            num = 0;
        }
        // 只有当一个词连一整行可填宽度都放不下（超长句）才中间省略
        let right = if y == top { first_row_right } else { row_right };
        let max_w = right - margin;
        let full_w = pad_l + nw + pad_s + text_w + pad_r;
        let (w, disp) = if full_w > max_w {
            // 真正放不下一整行才省略；截断后实测收敛，保证任何字号都装得下
            let avail = (max_w - pad_l - nw - pad_s - pad_r).max(0) as usize;
            let mut cap = (avail / 12).max(1);
            let mut d = mid_ellipsis(t, cap);
            while cap > 1 && measure_w(&d, font) > avail as i32 {
                cap -= 1;
                d = mid_ellipsis(t, cap);
            }
            (max_w, d)
        } else {
            (full_w, disp)
        };
        if y > lay_flow_top() + FLOW_MAX_ROWS * lay_row_h() {
            break; // 行数封顶，超出部分后续做滚动
        }
        let (cell_text, cell_img, cell_has_img) = match emoji_img {
            Some(img) => (String::new(), img, true),
            None => (disp, slint::Image::default(), false),
        };
        cells.push(CandCell {
            num: SharedString::from(num_str),
            nw,
            text: SharedString::from(cell_text),
            hl: (i as i32) == hl_global,
            x,
            y,
            w,
            img: cell_img,
            has_img: cell_has_img,
            num_hidden: false,
        });
        x += w + gap;
        num += 1;
    }
    let rows = ((y - lay_flow_top()) / lay_row_h()) + 1;
    (cells, rows)
}

/// 固定 6 槽网格排布（展开面板同款）：每槽容纳 3 字 + 序号；
/// 词的槽位跨度 = ceil(字数/3)（4 字占 2 格、7 字占 3 格），占满 6 槽换行；
/// 槽内容纳不下时中间省略。序号每行从 1 开始。返回 (cells, 行数)。
fn build_grid_cells(all: &[String], hl_global: i32) -> (Vec<CandCell>, i32) {
    let margin = lay_px(6.0);
    let gap = lay_px(4.0);
    let panel_w = lay_panel_w();
    // 每行 6 槽（宽度随字号等比放大 → 槽宽自然等比放大，"序号 + 3 字"始终放得下）
    const SLOTS_PER_ROW: i32 = 6;
    let slots_per_row = SLOTS_PER_ROW;
    let slot_w = (panel_w - margin * 2) / slots_per_row;
    let font = current_cand_font();
    let num_font = lay_num_font();
    let (pad_l, pad_s, pad_r) = (lay_px(6.0), lay_px(3.0), lay_px(6.0));
    let mut cells: Vec<CandCell> = Vec::new();
    let (mut x, mut y) = (margin, lay_flow_top());
    let mut used_slots = 0i32;
    let mut num = 0i32;
    let mut hl_row: Option<i32> = None;
    for (i, t) in all.iter().enumerate() {
        let chars = t.chars().count() as i32;
        let spans = (((chars + 2) / 3).max(1)).min(slots_per_row);
        if used_slots + spans > slots_per_row {
            // 换行：序号从 1 重新开始
            y += lay_row_h();
            x = margin;
            used_slots = 0;
            num = 0;
        }
        if y > lay_flow_top() + FLOW_MAX_ROWS * lay_row_h() {
            break; // 行数封顶，超出部分后续做滚动
        }
        let num_str = (num + 1).to_string();
        let nw = measure_w(&num_str, num_font);
        // 正文可用宽（实测收敛）：保证任何字号下槽内都放得下，不出现省略号
        let budget = spans * slot_w - gap - pad_l - pad_r - nw - pad_s;
        let mut cap = (spans * 3) as usize;
        let mut disp = mid_ellipsis(t, cap);
        while cap > 1 && measure_w(&disp, font) > budget {
            cap -= 1;
            disp = mid_ellipsis(t, cap);
        }
        let (cell_text, cell_img, cell_has_img) = match emoji_image_for(&disp) {
            Some(img) => (String::new(), img, true),
            None => (disp, slint::Image::default(), false),
        };
        cells.push(CandCell {
            nw,
            num: SharedString::from(num_str),
            text: SharedString::from(cell_text),
            hl: (i as i32) == hl_global,
            x,
            y,
            w: spans * slot_w - gap,
            img: cell_img,
            has_img: cell_has_img,
            num_hidden: false,
        });
        if (i as i32) == hl_global {
            hl_row = Some(y);
        }
        x += spans * slot_w;
        used_slots += spans;
        num += 1;
    }
    // 微信同款：只有选中项所在行显示序号（数字键选词）。
    // 但保留序号占位（opacity=0），否则切行时正文会被推一下。
    if let Some(hy) = hl_row {
        for c in cells.iter_mut() {
            if c.y != hy {
                c.num_hidden = true;
            }
        }
    }
    let rows = ((y - lay_flow_top()) / lay_row_h()) + 1;
    (cells, rows)
}

/// 拼音音节表（声母+韵母组合，贪心最长匹配用）
const SYLLABLES: &[&str] = &[
    "a","ai","an","ang","ao","bai","ban","bang","bao","bei","ben","beng","bi","bian","biao",
    "bie","bin","bing","bo","bu","ca","cai","can","cang","cao","ce","cen","ceng","cha","chai",
    "chan","chang","chao","che","chen","cheng","chi","chong","chou","chu","chua","chuai","chuan",
    "chuang","chui","chun","chuo","ci","cong","cou","cu","cuan","cui","cun","cuo","da","dai",
    "dan","dang","dao","de","deng","di","dia","dian","diao","die","ding","diu","dong","dou",
    "du","duan","dui","dun","duo","e","ei","en","er","fa","fan","fang","fei","fen","feng","fo",
    "fou","fu","ga","gai","gan","gang","gao","ge","gei","gen","geng","gong","gou","gu","gua",
    "guai","guan","guang","gui","gun","guo","ha","hai","han","hang","hao","he","hei","hen",
    "heng","hong","hou","hu","hua","huai","huan","huang","hui","hun","huo","ji","jia","jian",
    "jiang","jiao","jie","jin","jing","jiong","jiu","ju","juan","jue","jun","ka","kai","kan",
    "kang","kao","ke","ken","keng","kong","kou","ku","kua","kuai","kuan","kuang","kui","kun",
    "kuo","la","lai","lan","lang","lao","le","lei","leng","li","lia","lian","liang","liao",
    "lie","lin","ling","liu","lo","long","lou","lu","luan","lun","luo","ma","mai","man","mang",
    "mao","me","mei","men","meng","mi","mian","miao","mie","min","ming","miu","mo","mou","mu",
    "na","nai","nan","nang","nao","ne","nei","nen","neng","ni","nian","niang","niao","nie",
    "nin","ning","niu","nong","nou","nu","nuan","nuo","o","ou","pa","pai","pan","pang","pao",
    "pei","pen","peng","pi","pian","piao","pie","pin","ping","po","pou","pu","qi","qia","qian",
    "qiang","qiao","qie","qin","qing","qiong","qiu","qu","quan","que","qun","ran","rang","rao",
    "re","ren","reng","ri","rong","rou","ru","rua","ruan","rui","run","ruo","sa","sai","san",
    "sang","sao","se","sen","seng","sha","shai","shan","shang","shao","she","shei","shen",
    "sheng","shi","shou","shu","shua","shuai","shuan","shuang","shui","shun","shuo","si","song",
    "sou","su","suan","sui","sun","suo","ta","tai","tan","tang","tao","te","teng","ti","tian",
    "tiao","tie","ting","tong","tou","tu","tuan","tui","tun","tuo","wa","wai","wan","wang",
    "wei","wen","weng","wo","wu","xi","xia","xian","xiang","xiao","xie","xin","xing","xiong",
    "xiu","xu","xuan","xue","xun","ya","yan","yang","yao","ye","yi","yin","ying","yo","yong",
    "you","yu","yuan","yue","yun","za","zai","zan","zang","zao","ze","zei","zen","zeng","zha",
    "zhai","zhan","zhang","zhao","zhe","zhen","zheng","zhi","zhong","zhou","zhu","zhua","zhuai",
    "zhuan","zhuang","zhui","zhun","zhuo","zi","zong","zou","zu","zuan","zui","zun","zuo",
];

/// 从原始输入提取第一个音节（贪心最长匹配）
fn first_syllable(raw: &str) -> String {
    let letters: String = raw.chars().filter(|c| c.is_ascii_lowercase()).collect();
    let chars: Vec<char> = letters.chars().collect();
    for len in (1..=chars.len().min(6)).rev() {
        let candidate: String = chars[..len].iter().collect();
        if SYLLABLES.contains(&candidate.as_str()) {
            return candidate;
        }
    }
    String::new()
}

/// 轻量诊断日志（%TEMP%\heng-ui.log）：WeaselServer 是 GUI 进程无 stderr，
/// 展开面板内容异常（候选少/同音词空）时靠它定位是哪一环
pub(crate) fn ui_log(msg: &str) {
    use std::io::Write;
    let path = std::env::temp_dir().join("heng-ui.log");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let _ = writeln!(f, "{ts:.6} {msg}");
    }
}

/// 同音词填充：临时会话输入首音节，收集其候选（排除已展示的）
fn collect_homophones(engine: &crate::engine::Engine, rime_id: RimeSessionId, existing: &[String]) -> Vec<String> {
    let raw = engine.get_input(rime_id).unwrap_or_default();
    let mut syl = first_syllable(&raw);
    // 简拼（如 "nh"）提不出完整音节 → 回退用首字母作查询，保证展开面板不空
    if syl.is_empty() {
        syl = raw.chars().find(|c| c.is_ascii_lowercase()).map(String::from).unwrap_or_default();
    }
    ui_log(&format!("homophones: raw={raw:?} 音节={syl:?}"));
    if syl.is_empty() {
        return vec![];
    }
    let Ok(session) = engine.create_session() else {
        return vec![];
    };
    let tid = session.into_raw();
    let mut out = Vec::new();
    if engine.simulate_key_sequence(tid, &syl).unwrap_or(false) {
        // 首页 + 多翻几页（微信可滚很久，这里尽量多给）
        for _ in 0..6 {
            let Ok(snap) = engine.get_context(tid) else { break };
            if snap.candidates.is_empty() {
                break;
            }
            for c in &snap.candidates {
                if !c.text.is_empty()
                    && !existing.contains(&c.text)
                    && !out.contains(&c.text)
                {
                    out.push(c.text.clone());
                }
            }
            if snap.is_last_page || !engine.process_key(tid, 0xff56, 0).unwrap_or(false) {
                break;
            }
        }
    }
    engine.destroy_session(tid);
    ui_log(&format!("homophones: 音节={syl:?} 取得={}（去重后）", out.len()));
    out
}

/// 调试用：导出当前帧为 PPM（HENG_UI_DUMP 环境变量开启）。
/// name 用于区分来源（bar = 候选窗，settings = 设置窗口）。
pub fn dump_frame(buf: &[Argb], w: u32, h: u32, name: &str) {
    let path = if cfg!(target_os = "windows") {
        std::env::temp_dir().join(format!("heng-{name}.ppm"))
    } else {
        std::path::PathBuf::from(format!("/tmp/heng-{name}.ppm"))
    };
    let mut ppm = format!("P6\n{w} {h}\n255\n").into_bytes();
    for p in buf.iter() {
        ppm.push(p.r);
        ppm.push(p.g);
        ppm.push(p.b);
    }
    let _ = std::fs::write(path, &ppm);
    // 角像素 alpha 诊断：四角应为 0（透明），若为 255 说明透明圆角失效
    let (lw, lh) = (w as usize, h as usize);
    eprintln!(
        "heng-ui: 角像素 alpha = 左上{} 右上{} 左下{} 右下{} | 首行中点 a={} rgb=({},{},{})",
        buf[0].a,
        buf[lw - 1].a,
        buf[lh * lw - lw].a,
        buf[lh * lw - 1].a,
        buf[lw >> 1].a,
        buf[lw >> 1].r,
        buf[lw >> 1].g,
        buf[lw >> 1].b,
    );
}

/// 离屏渲染候选窗当前状态并 dump 成 PPM（不接任何平台窗口）。
/// 只给开发期布局排查用：跑 `cargo run --example cand_probe` 出图，
/// 用看图工具量格子实际落点，避免靠公式反推被 scale/舍入带偏。
pub fn debug_render_cand(
    input_text: &str,
    cells: &[(i32, i32, i32, bool, String)],
    panel_width: i32,
    font: i32,
    scale: f32,
    out_name: &str,
) -> bool {
    if slint::platform::set_platform(Box::new(XPlatform::new())).is_err() {
        eprintln!("debug_render_cand: set_platform 失败");
        return false;
    }
    let msw = MSW.with(|w| w.clone());
    let ui = match CandWindow::new() {
        Ok(u) => u,
        Err(e) => {
            eprintln!("debug_render_cand: 组件创建失败 {e:?}");
            return false;
        }
    };
    let ui = Rc::new(ui);
    PROBE.with(|p| *p.borrow_mut() = Some(ui.clone()));
    ui.set_cand_font(font);
    ui.set_font_scale(font as f32 / 14.0);
    ui.set_panel_width(panel_width);
    // 配色必须显式给：默认值全透明，dump 出来是全黑，看不出布局
    ui.set_col_container(slint::Color::from_rgb_u8(0xf7, 0xf8, 0xfa));
    ui.set_col_hilite_back(slint::Color::from_rgb_u8(0x21, 0x64, 0xf1));
    ui.set_col_hilite_text(slint::Color::from_rgb_u8(0xff, 0xff, 0xff));
    ui.set_col_cand_text(slint::Color::from_rgb_u8(0x1f, 0x23, 0x28));
    ui.set_input_text(input_text.into());
    // show-letters 由 paint 设置，这里与paint 同规则
    ui.set_show_letters(!input_text.is_empty());
    let model: Vec<CandCell> = cells
        .iter()
        .map(|(x, y, w, hl, t)| CandCell {
            x: *x,
            y: *y,
            w: *w,
            hl: *hl,
            num: SharedString::from("1"),
            nw: lay_num_font(),
            text: SharedString::from(t.as_str()),
            img: slint::Image::default(),
            has_img: false,
            num_hidden: false,
        })
        .collect();
    ui.set_all_cells(ModelRc::new(VecModel::from(model)));
    let letters_px = if input_text.is_empty() {
        0
    } else {
        (lay_letters_h() as f32 * scale).round() as u32
    };
    let h = ((lay_bar_h() as f32 * scale).round() as u32) + letters_px;
    let w = (lay_panel_w() as f32 * scale).round() as u32;
    msw.window()
        .dispatch_event(slint::platform::WindowEvent::ScaleFactorChanged {
            scale_factor: scale,
        });
    if ui.show().is_err() {
        eprintln!("debug_render_cand: show 失败");
        return false;
    }
    msw.set_size(PhysicalSize { width: w, height: h });
    msw.window().request_redraw();
    let mut buf = vec![Argb::default(); (w * h) as usize];
    let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        msw.draw_if_needed(|r: &SoftwareRenderer| {
            let _ = render_reused(r, &mut buf, w, h, true);
        });
    }))
    .is_ok();
    if ok {
        dump_frame(&buf, w, h, out_name);
        eprintln!(
            "debug_render_cand: out=/tmp/heng-{out_name}.ppm  {w}x{h}  letters_px={letters_px}"
        );
    } else {
        eprintln!("debug_render_cand: 渲染 panic");
    }
    ok
}

/// 工具窗口的几何与内容差异（逻辑 px；实际像素 = × scale）。
#[derive(Clone, Copy, PartialEq, Eq)]
enum PaneKind {
    Emoji,
    Symbols,
}

impl PaneKind {
    fn title(self) -> &'static str {
        match self {
            PaneKind::Emoji => "表情",
            PaneKind::Symbols => "符号",
        }
    }
}

#[derive(Clone, Copy)]
struct PaneCfg {
    kind: PaneKind,
    cols: usize,
    rows: usize,
    /// 平台窗口编号：3 = 符号窗（沿用原工具窗），4 = 表情窗
    win_id: u8,
    win_w: f32,
    win_h: f32,
    grid_x: f32,
    grid_y: f32,
    grid_w: f32,
    grid_h: f32,
    /// 「常用」行顶边（固定显示，不随滚动）
    common_y: f32,
}

/// 软键盘窗口逻辑尺寸，与 VkbdWindow 组件的 width/height 一致。
/// 后端建窗、Slint 侧设定尺寸与贴帧都按这一对数值走。
pub const VKBD_WIN_W: f32 = 1028.0;
pub const VKBD_WIN_H: f32 = 344.0;

/// 表情窗：16 列，无分类栏，常用行与网格同宽。
/// Linux/macOS 加高到 580 是为了斗图页（6 列 × 4 行），表情页顺手多显示 3 行；
/// Windows 没有斗图 tab，保持原来的 432 × 6 行。
const PANE_EMOJI: PaneCfg = PaneCfg {
    kind: PaneKind::Emoji,
    cols: 16,
    rows: if cfg!(any(target_os = "linux", target_os = "macos")) { 9 } else { 6 },
    win_id: 4,
    win_w: 768.0,
    win_h: if cfg!(any(target_os = "linux", target_os = "macos")) { 580.0 } else { 432.0 },
    grid_x: 25.0,
    grid_y: 100.0,
    grid_w: 718.0,
    grid_h: if cfg!(any(target_os = "linux", target_os = "macos")) { 432.0 } else { 288.0 },
    common_y: 48.0,
};

/// 符号窗：10 列 × 6 行，左侧 10 个分类
const PANE_SYMBOLS: PaneCfg = PaneCfg {
    kind: PaneKind::Symbols,
    cols: 10,
    rows: 6,
    win_id: 3,
    win_w: 600.0,
    win_h: 432.0,
    grid_x: 128.0,
    grid_y: 100.0,
    grid_w: 448.0,
    grid_h: 288.0,
    common_y: 48.0,
};

/// 行高（格 46 + 间距 2）：滚动按像素累积，一档滚轮 ≈ 1 行
const TOOLS_ROW_PITCH: f32 = 48.0;
/// 列宽步长（格 43 + 间距 2），两个窗口一致，所以位图贴图共用一套算法
const TOOLS_COL_PITCH: f32 = 45.0;

/// 斗图页网格：6 列 × 4 行（窗口 768×580，格子 116×104、间距 6）。
/// Slint 侧的格子尺寸/索引基数与这里必须一致。
const MEME_COLS: usize = 6;
const MEME_ROWS: usize = 4;
const MEME_CELL_H: f32 = 104.0;
const MEME_GAP: f32 = 6.0;
/// 滚动一步 = 一行的实际高度（格子 + 间距）
const MEME_ROW_PITCH: f32 = MEME_CELL_H + MEME_GAP;
/// 斗图每次取多少条：服务端 limit 上限 50。取满 50（≈2.5 屏）—— 匿名
/// 无 key 时服务端不分页（只有第一页），多拿一点才有东西可滚/可点下一页。
const MEME_PAGE: usize = 50;

/// 工具窗当前屏幕位置：[0] = 符号窗(win3)，[1] = 表情窗(win4)。
/// 顶栏拖动会直接移动窗口、不经过 PaneState，所以搜索框候选窗定位必须读
/// 最新值。用全局锁而不是 thread_local：macOS 外壳在主线程上报位置，
/// 搜索候选窗却在 core 的 UI 线程读，thread_local 两边不是同一份。
static PANE_SCREEN_POS: std::sync::Mutex<[(i32, i32); 2]> =
    std::sync::Mutex::new([(0, 0), (0, 0)]);

/// 视口边界（唯一真相源）：返回 (实际首行, 总行数, 起始下标, 结束下标)。
/// 首行按「最后一屏正好铺到底」收敛，拉到底不留整屏空白。
fn view_bounds(
    flat_len: usize,
    row: usize,
    cols: usize,
    rows: usize,
) -> (usize, usize, usize, usize) {
    let cols = cols.max(1);
    let rows = rows.max(1);
    let total_rows = ((flat_len + cols - 1) / cols).max(1);
    let max_row = total_rows.saturating_sub(rows);
    let r = row.min(max_row);
    let start = r * cols;
    (r, total_rows, start, flat_len.min(start + rows * cols))
}

/// 单元格字族。软件渲染每段文本只用单一字族、不做逐字回退，缺字形直接画成
/// 空白格（不是豆腐块）。因此只能按「这个字在该字族里有没有字形」来选：
/// 有覆盖的字族就用它，否则返回空串交回默认字族（汉字、假名、韩文、俄文等）。
fn cell_font(text: &str) -> SharedString {
    let mut chars = text.chars();
    let (Some(ch), None) = (chars.next(), chars.next()) else {
        return SharedString::default();
    };
    match wide_family_for(ch) {
        Some(fam) => SharedString::from(fam),
        None => SharedString::default(),
    }
}

/// 覆盖字形的字族。Windows 用 Segoe UI Symbol（GBK 之外的符号只有它全）。
#[cfg(windows)]
const CELL_FONT_WIDE: &str = "Segoe UI Symbol";

#[cfg(windows)]
fn wide_family_for(ch: char) -> Option<&'static str> {
    glyph_probe::has_glyph(CELL_FONT_WIDE, ch).then_some(CELL_FONT_WIDE)
}

/// macOS：默认字族覆盖不到的那批符号分别在 PingFang SC 与 Apple Symbols 里。
/// 先试 PingFang（与界面其余部分观感一致），缺字形再退 Apple Symbols
/// —— Slint 软渲染没有逐字回退，选中哪个字族就只能用哪个。
#[cfg(target_os = "macos")]
fn wide_family_for(ch: char) -> Option<&'static str> {
    glyph_probe::family_for(ch)
}

/// 其余平台不做字族切换：字形覆盖由系统字体决定，空串即沿用默认字族。
#[cfg(not(any(windows, target_os = "macos")))]
fn wide_family_for(_ch: char) -> Option<&'static str> {
    None
}

/// 查字体是否含某字符的字形（CoreText 直接读字体，与渲染后端无关）。
/// 结果按 (字族, 字符) 缓存：符号窗一屏几十格，重复查询很多。
#[cfg(any(target_os = "macos", windows))]
mod glyph_probe;

/// 把当前视口写进组件，返回 (首行, 总行数, 起始下标, 位图索引表)。
/// base = 本列表在雪碧图里的起始扁平下标（表情窗有；符号靠字符查表为 None）。
fn pane_apply_view(
    comp: &ToolsWindow,
    flat: &[String],
    row: usize,
    cols: usize,
    rows: usize,
    sheet: Option<&crate::tools_data::EmojiSheet>,
    base: Option<usize>,
) -> (usize, usize, usize, Vec<Option<usize>>) {
    let (r, total_rows, start, end) = view_bounds(flat.len(), row, cols, rows);
    let slice = &flat[start..end];
    let cells = rows * cols;

    let mut images: Vec<Option<usize>> = vec![None; cells];
    for k in 0..cells {
        let Some(text) = slice.get(k) else { continue };
        images[k] = sheet.and_then(|s| match base {
            Some(b) => s.index_of_flat(b + start + k),
            None => s.lookup(text),
        });
    }

    let mut model: Vec<ModelRc<SharedString>> = Vec::with_capacity(rows);
    for vr in 0..rows {
        let row_cells: Vec<SharedString> = (0..cols)
            .map(|c| {
                let k = vr * cols + c;
                // 有位图的格子留空串 → Text 不渲染，位图叠在帧缓冲上
                let text = if images[k].is_some() {
                    ""
                } else {
                    slice.get(k).map(|s| s.as_str()).unwrap_or("")
                };
                SharedString::from(text)
            })
            .collect();
        model.push(ModelRc::new(VecModel::from(row_cells)));
    }
    comp.set_rows(ModelRc::new(VecModel::from(model)));

    let range = if flat.is_empty() {
        "暂无数据".to_string()
    } else {
        format!("{}–{} / 共 {} 项", start + 1, end, flat.len())
    };
    comp.set_range_text(SharedString::from(range));

    let scrollable = total_rows > rows;
    let track = rows as f32 * TOOLS_ROW_PITCH;
    let thumb_h = if scrollable {
        (track * rows as f32 / total_rows as f32).clamp(18.0, track)
    } else {
        track
    };
    let max_row = total_rows.saturating_sub(rows) as f32;
    let thumb_y = if max_row > 0.0 {
        (track - thumb_h) * r as f32 / max_row
    } else {
        0.0
    };
    comp.set_scrollable(scrollable);
    comp.set_thumb_y(thumb_y);
    comp.set_thumb_h(thumb_h);
    comp.set_empty(flat.is_empty());
    (r, total_rows, start, images)
}

/// 取当前视口某格的文本（与 pane_apply_view 同一套切片规则）。
fn pane_cell_text(
    flat: &[String],
    row: usize,
    cols: usize,
    rows: usize,
    cell: usize,
) -> Option<String> {
    let (_, _, start, _) = view_bounds(flat.len(), row, cols, rows);
    flat.get(start + cell).cloned()
}
/// 把彩色 emoji 位图叠到预乘 ARGB 帧缓冲（绕开 Slint 文字渲染）。
/// 坐标与 slint! 里的格子布局绑定：格 (r,c) 中心 =
/// (grid_x + c*45 + 21.5, grid_y + r*48 + 23) 逻辑 px；位图按 scale 最近邻放大后
/// source-over 混合。cols/rows 由调用方给（常用行是 1 行）。
fn pane_blit_images(
    buf: &mut [Argb],
    buf_w: usize,
    scale: f32,
    sheet: &crate::tools_data::EmojiSheet,
    images: &[Option<usize>],
    cols: usize,
    rows: usize,
    grid_x: f32,
    grid_y: f32,
) {
    let buf_h = buf.len() / buf_w.max(1);
    let cell = sheet.cell;
    let dst_cell = ((cell as f32) * scale).round() as usize;
    for r in 0..rows {
        for c in 0..cols {
            let Some(idx) = images.get(r * cols + c).copied().flatten() else {
                continue;
            };
            let Some((sx, sy)) = sheet.origin(idx) else { continue };
            let x0 = ((grid_x + (c as f32) * TOOLS_COL_PITCH + 21.5 - cell as f32 / 2.0)
                * scale)
                .round() as i32;
            let y0 = ((grid_y + (r as f32) * TOOLS_ROW_PITCH + 23.0 - cell as f32 / 2.0)
                * scale)
                .round() as i32;
            for dy in 0..dst_cell {
                let sy_px = sy + ((dy as f32 / scale) as usize).min(cell - 1);
                if sy_px >= sheet.h {
                    continue;
                }
                let y = y0 + dy as i32;
                if y < 0 || y as usize >= buf_h {
                    continue;
                }
                for dx in 0..dst_cell {
                    let sx_px = sx + ((dx as f32 / scale) as usize).min(cell - 1);
                    if sx_px >= sheet.w {
                        continue;
                    }
                    let x = x0 + dx as i32;
                    if x < 0 || x as usize >= buf_w {
                        continue;
                    }
                    let off = (sy_px * sheet.w + sx_px) * 4;
                    if off + 3 >= sheet.pixels.len() {
                        continue;
                    }
                    let (r8, g8, b8, a8) = (
                        sheet.pixels[off] as u32,
                        sheet.pixels[off + 1] as u32,
                        sheet.pixels[off + 2] as u32,
                        sheet.pixels[off + 3] as u32,
                    );
                    if a8 == 0 {
                        continue;
                    }
                    let inv = 255 - a8;
                    let d = &mut buf[y as usize * buf_w + x as usize];
                    d.r = ((r8 * a8 + d.r as u32 * inv) / 255) as u8;
                    d.g = ((g8 * a8 + d.g as u32 * inv) / 255) as u8;
                    d.b = ((b8 * a8 + d.b as u32 * inv) / 255) as u8;
                    d.a = ((255 * a8 + d.a as u32 * inv) / 255) as u8;
                }
            }
        }
    }
}
/// 一个工具窗口的完整状态：数据、滚动、常用行、帧缓冲、显隐。
/// 两个窗口各持一份，逻辑完全共用。
struct PaneState {
    cfg: PaneCfg,
    comp: Rc<ToolsWindow>,
    msw: Rc<MinimalSoftwareWindow>,
    buf: RefCell<Vec<Argb>>,
    /// 分类表：表情窗是 1 个「全部」，符号窗是 10 个分类。
    /// 用 Rc 包一层：刷新只递增引用计数，不复制上千条字符
    cats: RefCell<Vec<Rc<crate::tools_data::ToolCat>>>,
    cat: Cell<usize>,
    row: Cell<usize>,
    scroll_px: Cell<f32>,
    images: RefCell<Vec<Option<usize>>>,
    /// 常用行内容与位图（各窗口独立，持久化到各自文件）
    common: RefCell<Vec<String>>,
    common_images: RefCell<Vec<Option<usize>>>,
    recent: RefCell<Option<crate::tools_data::RecentStore>>,
    visible: Cell<bool>,
    positioned: Cell<bool>,
    // ---- 表情窗底部 tab / 斗图页（符号窗不用）----
    /// 0 = 表情，1 = 斗图
    tab: Cell<i32>,
    /// 当前展示的斗图（最近使用或搜索结果）
    meme_items: RefCell<Vec<meme::MemeItem>>,
    meme_thumbs: RefCell<Vec<Option<slint::Image>>>,
    meme_row: Cell<usize>,
    meme_scroll: Cell<f32>,
    /// 搜索中 / 无结果 / 错误提示；空 = 正常显示网格
    meme_status: RefCell<String>,
    /// 搜索框已上屏的内容（中文/英文/数字；拼音组合串另存 search_preedit）
    search_text: RefCell<String>,
    search_focus: Cell<bool>,
    /// 每次搜索/加载最近递增，旧 worker 的结果直接丢弃
    meme_gen: Cell<u64>,
    /// 最近使用是否已经加载过（避免每次切 tab 都读盘）
    recent_loaded: Cell<bool>,
    /// 当前搜索词（空 = 最近使用，不翻页）
    meme_query: RefCell<String>,
    /// 下一页的 offset（服务端按 offset + limit 分页）
    meme_offset: Cell<usize>,
    /// 命中总数（服务端 total，上限 5000）
    meme_total: Cell<usize>,
    /// 正在拉下一页（防重复请求）
    meme_loading: Cell<bool>,
    /// 点「下一页」但因还有服务端分页而先拉取：结果回来后自动前进一屏
    meme_page_pending: Cell<bool>,
    /// 复制图片等临时提示（显示在底栏，不遮图片网格）
    meme_note: RefCell<String>,
    /// 用户数据目录（缓存 / 最近使用 / API key 都在这里）
    user_dir: RefCell<Option<std::path::PathBuf>>,
    /// 搜索框的独立 rime 会话（懒创建）：拼音/中文由「衡」自己转，
    /// 候选走标准候选窗，和截图文字工具同一套做法。
    search_sess: Cell<u64>,
    /// 搜索框当前的组合串（未上屏部分），和已提交内容一起内联显示
    search_preedit: RefCell<String>,
}

impl PaneState {
    fn new(
        cfg: PaneCfg,
        comp: Rc<ToolsWindow>,
        msw: Rc<MinimalSoftwareWindow>,
    ) -> Self {
        // 几何只设一次：两个窗口尺寸/网格位置不同，全部走属性
        comp.set_caption(SharedString::from(cfg.kind.title()));
        comp.set_cols(cfg.cols as i32);
        comp.set_win_w(cfg.win_w);
        comp.set_win_h(cfg.win_h);
        comp.set_grid_x(cfg.grid_x);
        comp.set_grid_y(cfg.grid_y);
        comp.set_grid_w(cfg.grid_w);
        comp.set_grid_h(cfg.grid_h);
        comp.set_common_y(cfg.common_y);
        comp.set_tabbed(
            cfg!(any(target_os = "linux", target_os = "macos"))
                && matches!(cfg.kind, PaneKind::Emoji),
        );
        // macOS：搜索框由外壳用原生 NSSearchField 画（焦点/光标/输入法都是系统行为）
        comp.set_native_search(cfg!(target_os = "macos") && matches!(cfg.kind, PaneKind::Emoji));
        comp.set_tab_index(0);
        comp.set_meme_mode(false);
        comp.set_meme_cols(MEME_COLS as i32);
        let s = Self {
            cfg,
            comp,
            msw,
            buf: RefCell::new(Vec::new()),
            cats: RefCell::new(Vec::new()),
            cat: Cell::new(0),
            row: Cell::new(0),
            scroll_px: Cell::new(0.0),
            images: RefCell::new(Vec::new()),
            common: RefCell::new(Vec::new()),
            common_images: RefCell::new(Vec::new()),
            recent: RefCell::new(None),
            visible: Cell::new(false),
            positioned: Cell::new(false),
            tab: Cell::new(0),
            meme_items: RefCell::new(Vec::new()),
            meme_thumbs: RefCell::new(Vec::new()),
            meme_row: Cell::new(0),
            meme_scroll: Cell::new(0.0),
            meme_status: RefCell::new(String::new()),
            search_text: RefCell::new(String::new()),
            search_focus: Cell::new(false),
            meme_gen: Cell::new(0),
            recent_loaded: Cell::new(false),
            meme_query: RefCell::new(String::new()),
            meme_offset: Cell::new(0),
            meme_total: Cell::new(0),
            meme_loading: Cell::new(false),
            meme_page_pending: Cell::new(false),
            meme_note: RefCell::new(String::new()),
            user_dir: RefCell::new(None),
            search_sess: Cell::new(0),
            search_preedit: RefCell::new(String::new()),
        };
        s.sync_meme();
        s
    }

    /// 斗图页接在 Linux 与 macOS：Linux 外壳把搜索框按键转给 core，macOS 用原生
    /// NSSearchField（不走按键转发，回车/清空由外壳直接调 heng_tools_search_query）。
    /// Windows 保持原来的纯表情窗，避免出现一个点不动的 tab。
    fn is_tabbed(&self) -> bool {
        cfg!(any(target_os = "linux", target_os = "macos"))
            && matches!(self.cfg.kind, PaneKind::Emoji)
    }

    fn set_user_dir(&self, dir: std::path::PathBuf) {
        *self.user_dir.borrow_mut() = Some(dir);
    }

    /// 切 tab：0 表情 / 1 斗图。切到斗图首次会读最近使用。
    fn set_tab(&self, tab: i32) {
        if !self.is_tabbed() {
            return;
        }
        let tab = tab.clamp(0, 1);
        if self.tab.get() == tab {
            return;
        }
        if tab == 0 {
            self.set_search_focus(false);
        }
        // 切页时清掉上一页残留的悬浮含义（斗图页没有 emoji 网格）
        self.comp.set_tip_text(SharedString::from(""));
        self.tab.set(tab);
        let _ = fire_service(if tab == 1 {
            SERVICE_TOOLS_MEME_ON
        } else {
            SERVICE_TOOLS_MEME_OFF
        });
        if tab == 1 && !self.recent_loaded.get() && self.meme_items.borrow().is_empty() {
            self.load_recent();
        }
        self.sync_meme();
        self.msw.window().request_redraw();
    }

    /// 只刷新搜索框文字/焦点：每敲一个字母都走这里。
    /// 不走 sync_meme —— 那会把 24 张缩略图模型重设一遍，输入明显发卡。
    fn sync_search_text(&self) {
        if !self.is_tabbed() {
            return;
        }
        let shown = format!(
            "{}{}",
            self.search_text.borrow(),
            self.search_preedit.borrow()
        );
        self.comp.set_search_text(shown.into());
        self.comp.set_search_focus(self.search_focus.get());
    }

    /// 把 tab / 搜索 / 斗图模型推给 Slint。
    fn sync_meme(&self) {
        if !self.is_tabbed() {
            return;
        }
        let meme = self.tab.get() == 1;
        self.comp.set_tab_index(self.tab.get());
        self.comp.set_meme_mode(meme);
        // 已提交内容 + 组合串一起显示：拼音在输入法里，看起来就是即时输入
        let shown = format!(
            "{}{}",
            self.search_text.borrow(),
            self.search_preedit.borrow()
        );
        self.comp.set_search_text(shown.into());
        self.comp.set_search_focus(self.search_focus.get());
        self.comp
            .set_meme_status(self.meme_status.borrow().clone().into());
        self.comp.set_meme_loading(self.meme_loading.get());
        self.comp
            .set_meme_note(self.meme_note.borrow().clone().into());

        let items = self.meme_items.borrow();
        let thumbs = self.meme_thumbs.borrow();
        let cols = MEME_COLS;
        let rows = MEME_ROWS;
        let (r, _total, start, end) = view_bounds(items.len(), self.meme_row.get(), cols, rows);
        self.meme_row.set(r);
        let mut img_rows: Vec<ModelRc<slint::Image>> = Vec::with_capacity(rows);
        let mut valid = vec![false; cols * rows];
        for vr in 0..rows {
            let mut row: Vec<slint::Image> = Vec::with_capacity(cols);
            for c in 0..cols {
                let idx = start + vr * cols + c;
                let img = if idx < items.len() {
                    thumbs.get(idx).cloned().flatten()
                } else {
                    None
                };
                valid[vr * cols + c] = img.is_some();
                row.push(img.unwrap_or_default());
            }
            img_rows.push(ModelRc::new(VecModel::from(row)));
        }
        self.comp
            .set_meme_rows(ModelRc::new(VecModel::from(img_rows)));
        self.comp
            .set_meme_valid(ModelRc::new(VecModel::from(valid)));
        if meme {
            let range = if items.is_empty() {
                String::new()
            } else {
                format!("{}–{} / 共 {} 张", start + 1, end, items.len())
            };
            self.comp.set_range_text(range.into());
            // 斗图没有共用 emoji 网格的滚动条，隐藏它避免错位
            self.comp.set_scrollable(false);
        }
        self.msw.window().request_redraw();
    }

    fn set_search_focus(&self, on: bool) {
        let want = on && self.is_tabbed() && self.tab.get() == 1;
        if self.search_focus.get() == want {
            return;
        }
        if !want {
            // 退出前取消未上屏的组合串，否则会残留到下一次输入
            self.search_cancel_compose();
        }
        self.search_focus.set(want);
        TOOLS_SEARCH_ACTIVE.store(want, std::sync::atomic::Ordering::Relaxed);
        self.comp.set_search_focus(want);
        self.comp.set_search_caret(true);
        if want {
            // 重新聚焦时把上一轮提示清掉，避免挡住空网格
            self.meme_status.borrow_mut().clear();
        }
        self.sync_meme();
        self.msw.window().request_redraw();
    }

    /// 搜索框的独立 rime 会话（懒创建）：用「衡」自己的输入法转中文，
    /// 与宿主会话隔离，候选走标准候选窗。
    fn search_session(&self) -> u64 {
        let s = self.search_sess.get();
        if s != 0 {
            return s;
        }
        let s = crate::capi::aux_text_start("heng-meme-search");
        self.search_sess.set(s);
        s
    }

    /// 喂一个按键给搜索会话：上屏内容并进搜索框，组合串内联显示。
    fn search_feed(&self, sym: i32) {
        let sess = self.search_session();
        if sess == 0 {
            return;
        }
        // 字母统一小写：拼音解析和搜索接口都不区分大小写
        let sym = if (0x41..=0x5A).contains(&sym) {
            sym + 0x20
        } else {
            sym
        };
        let snap = crate::capi::shot_text_feed(sess, sym, 0);
        if let Some(c) = snap.commit {
            self.search_text.borrow_mut().push_str(&c);
        }
        *self.search_preedit.borrow_mut() = snap.preedit;
        self.sync_search_candwin();
        self.sync_search_text();
        self.msw.window().request_redraw();
    }

    /// 把标准候选窗定位到搜索框文字末尾（屏幕坐标，设备 px）。
    fn sync_search_candwin(&self) {
        if self.search_preedit.borrow().is_empty() {
            crate::ui::ui_hide();
            return;
        }
        let Some(rid) = crate::global::SESSIONS.rime_id(self.search_sess.get()) else {
            return;
        };
        // 几何偏移的单位：macOS 的锚点/窗口坐标都是点（scale 已在 ui_scale 里报 2，
        // 再乘一次会把候选窗推远）；Windows/Linux 是设备像素。
        let s = if cfg!(target_os = "macos") { 1.0 } else { ui_scale() };
        // 窗口可能被顶栏拖动过：位置以 X 后端的实时记录为准，不能用 show() 时的缓存
        let idx = if self.cfg.win_id == 4 { 1 } else { 0 };
        let (wx, wy) = { PANE_SCREEN_POS.lock_unpoisoned()[idx] };
        let shown = format!(
            "{}{}",
            self.search_text.borrow(),
            self.search_preedit.borrow()
        );
        // 搜索框逻辑几何：x=16 / y=48 / 高 36，文字左内边距 12，字号 13。
        // 宽度必须用 Slint 探针实测（和搜索框同字体、同字号、常规字重），
        // 不能用 text_width：那个走的是 CJK 字体，拉丁字母按全角推进，
        // 打几个字母就把插入点算偏几十像素，候选窗看起来「飘在右边」。
        let text_w = measure_w_weight(&shown, 13, 400) as f32;
        let left = wx + ((16.0 + 12.0 + text_w) * s).round() as i32;
        let bottom = wy + (84.0 * s).round() as i32;
        let top = wy + (48.0 * s).round() as i32;
        crate::ui::ui_sync_ex(rid, left, bottom, top);
    }

    /// 取消当前组合串（不退出搜索框）
    fn search_cancel_compose(&self) {
        if !self.search_preedit.borrow().is_empty() {
            self.search_feed(0xFF1B);
        }
    }

    /// 关窗 / 复位时结束搜索会话并收起候选窗
    fn search_end(&self) {
        *self.search_preedit.borrow_mut() = String::new();
        let s = self.search_sess.replace(0);
        if s != 0 {
            crate::capi::shot_text_end(s);
        }
        crate::ui::ui_hide();
    }

    /// 点击搜索框
    fn search_click(&self) {
        if self.tab.get() == 1 {
            self.set_search_focus(true);
        }
    }

    /// 搜索框按键（外壳 keyEvent 拦截后转来）。
    /// 可打印字符先进 rime 会话：拼音/中文由「衡」转，未组字时英文/数字/标点
    /// 会直接上屏；组字时数字、空格、方向键用来选候选。
    /// 原生搜索框回车提交的查询串（macOS）
    fn search_query(&self, text: &str) {
        *self.search_text.borrow_mut() = text.trim().to_string();
        self.sync_search_text();
        self.start_search();
    }

    fn search_key(&self, sym: i32) {
        if !self.search_focus.get() {
            return;
        }
        let composing = !self.search_preedit.borrow().is_empty();
        match sym {
            0xFF1B => {
                if composing {
                    self.search_feed(0xFF1B); // 先取消组字
                } else {
                    self.set_search_focus(false);
                }
            }
            0xFF0D | 0xFF8D => {
                if composing {
                    self.search_feed(0xFF0D); // 提交组合串
                }
                if self.search_preedit.borrow().is_empty() {
                    self.start_search();
                }
            }
            0xFF08 => {
                if composing {
                    self.search_feed(0xFF08);
                } else if self.search_text.borrow_mut().pop().is_some() {
                    self.sync_search_text();
                    self.msw.window().request_redraw();
                }
            }
            0xFF09 => {} // Tab 不参与搜索
            _ => self.search_feed(sym),
        }
    }

    /// 发起搜索（空串 = 回到最近使用）
    fn start_search(&self) {
        let q = self.search_text.borrow().trim().to_lowercase();
        let Some(user) = self.user_dir.borrow().clone() else {
            return;
        };
        if q.is_empty() {
            self.recent_loaded.set(false);
            self.load_recent();
            return;
        }
        // API Key 可选：没配也能匿名搜索（meme::search 会省略 Authorization）
        let key = meme::api_key(&user).unwrap_or_default();
        // 回车可能同时从 keyDown 和 didCommand 两条路进来：同一串还在搜就直接忽略
        if self.meme_loading.get() && *self.meme_query.borrow() == q {
            return;
        }
        let gen = self.meme_gen.get().wrapping_add(1);
        self.meme_gen.set(gen);
        *self.meme_query.borrow_mut() = q.clone();
        self.meme_offset.set(0);
        self.meme_total.set(0);
        self.meme_loading.set(true);
        self.meme_page_pending.set(false);
        self.meme_items.borrow_mut().clear();
        self.meme_thumbs.borrow_mut().clear();
        self.meme_row.set(0);
        self.meme_scroll.set(0.0);
        *self.meme_status.borrow_mut() = "搜索中…".into();
        self.meme_note.borrow_mut().clear();
        self.sync_meme();
        std::thread::spawn(move || {
            let cmd = match meme::search(&key, &q, 0, MEME_PAGE) {
                Ok((items, total)) => UiCmd::MemeResults(gen, items, total, None, false),
                Err(e) => UiCmd::MemeResults(gen, Vec::new(), 0, Some(e), false),
            };
            let _ = send_cmd(cmd);
        });
    }

    /// 读最近使用（默认页）；空列表保持留空。
    fn load_recent(&self) {
        let Some(user) = self.user_dir.borrow().clone() else {
            return;
        };
        let items = meme::load_recent(&user);
        let gen = self.meme_gen.get().wrapping_add(1);
        self.meme_gen.set(gen);
        self.meme_query.borrow_mut().clear();
        self.meme_offset.set(0);
        self.meme_total.set(0);
        self.meme_loading.set(false);
        self.meme_page_pending.set(false);
        *self.meme_items.borrow_mut() = items.clone();
        *self.meme_thumbs.borrow_mut() = vec![None; items.len()];
        self.meme_row.set(0);
        self.meme_scroll.set(0.0);
        self.meme_status.borrow_mut().clear();
        self.meme_note.borrow_mut().clear();
        self.recent_loaded.set(true);
        self.sync_meme();
        if !items.is_empty() {
            self.spawn_thumbs(gen, 0, items);
        }
    }

    /// 一页结果：首页替换列表，翻页追加（按 id 去重）。
    fn apply_results(
        &self,
        gen: u64,
        items: Vec<meme::MemeItem>,
        total: usize,
        err: Option<String>,
        append: bool,
    ) {
        if !self.visible.get() || gen != self.meme_gen.get() {
            return;
        }
        self.meme_loading.set(false);
        if append {
            if let Some(e) = err {
                // 翻页失败不遮住网格：保持现状，再滚一次会重试
                crate::ui::ui_log(&format!("meme: 翻页失败 {e}"));
                self.meme_page_pending.set(false);
                self.sync_meme();
                return;
            }
            let page_len = items.len();
            if page_len == 0 {
                // 服务端没货了：总数收到当前偏移，停止继续翻页
                self.meme_total.set(self.meme_offset.get());
                self.sync_meme();
                return;
            }
            let old_len = self.meme_items.borrow().len();
            let mut added = Vec::new();
            {
                let mut list = self.meme_items.borrow_mut();
                let mut seen: std::collections::HashSet<String> =
                    list.iter().map(|x| x.id.clone()).collect();
                for it in items {
                    if seen.insert(it.id.clone()) {
                        list.push(it.clone());
                        added.push(it);
                    }
                }
            }
            if added.is_empty() {
                // 这一页全是已存在的（服务端重复返回同一页）：当作到底，
                // 否则点「下一页」会无限拉同一批、界面毫无变化
                self.meme_offset.set(self.meme_offset.get() + page_len);
                self.meme_total.set(self.meme_offset.get());
                self.meme_page_pending.set(false);
                *self.meme_note.borrow_mut() = "没有更多了".into();
                self.sync_meme();
                return;
            }
            let new_len = self.meme_items.borrow().len();
            self.meme_thumbs.borrow_mut().resize(new_len, None);
            // offset 按服务端返回条数推进（去重不影响翻页位置）
            self.meme_offset.set(self.meme_offset.get() + page_len);
            self.meme_total.set(total.max(self.meme_offset.get()));
            self.sync_meme();
            if !added.is_empty() {
                self.spawn_thumbs(gen, old_len, added);
            }
            // 点「下一页」触发的拉取：新一屏到了就前进一屏
            if self.meme_page_pending.get() {
                self.meme_page_pending.set(false);
                if !self.meme_items.borrow().is_empty() {
                    self.page_meme(1);
                }
            }
            return;
        }
        if let Some(e) = &err {
            ui_log(&format!("meme: 搜索失败 {e}"));
        }
        let status = match err {
            Some(e) => format!("搜索失败：{e}"),
            None if items.is_empty() => "没有找到相关斗图".to_string(),
            None => String::new(),
        };
        let len = items.len();
        *self.meme_items.borrow_mut() = items.clone();
        *self.meme_thumbs.borrow_mut() = vec![None; len];
        self.meme_row.set(0);
        self.meme_scroll.set(0.0);
        self.meme_offset.set(len);
        self.meme_total.set(total.max(len));
        self.meme_page_pending.set(false);
        *self.meme_status.borrow_mut() = status;
        self.sync_meme();
        if !items.is_empty() {
            self.spawn_thumbs(gen, 0, items);
        }
    }

    /// 滚到底继续往下：拉下一页并追加到列表末尾。
    fn load_more(&self) {
        if self.tab.get() != 1 || self.meme_loading.get() {
            return;
        }
        let q = self.meme_query.borrow().clone();
        if q.is_empty() {
            return; // 最近使用不分页
        }
        let offset = self.meme_offset.get();
        let total = self.meme_total.get();
        if total > 0 && offset >= total {
            return;
        }
        let Some(user) = self.user_dir.borrow().clone() else {
            return;
        };
        let Some(key) = meme::api_key(&user) else {
            return;
        };
        let gen = self.meme_gen.get();
        self.meme_loading.set(true);
        self.sync_meme();
        std::thread::spawn(move || {
            let cmd = match meme::search(&key, &q, offset, MEME_PAGE) {
                Ok((items, total)) => UiCmd::MemeResults(gen, items, total, None, true),
                Err(e) => UiCmd::MemeResults(gen, Vec::new(), 0, Some(e), true),
            };
            let _ = send_cmd(cmd);
        });
    }

    /// 并发拉缩略图（先读本地缓存），解码后回 UI 线程建 Image。
    /// base = 这批条目在列表里的起始下标（翻页追加时不是 0）。
    fn spawn_thumbs(&self, gen: u64, base: usize, items: Vec<meme::MemeItem>) {
        let Some(user) = self.user_dir.borrow().clone() else {
            return;
        };
        // 下载/解码全放后台：以前在这里 join 会把 UI 线程卡住到整页图片下完
        std::thread::spawn(move || {
            let work: Vec<(usize, meme::MemeItem)> = items
                .into_iter()
                .enumerate()
                .map(|(i, it)| (base + i, it))
                .collect();
            let chunks: Vec<Vec<(usize, meme::MemeItem)>> =
                work.chunks(6).map(|c| c.to_vec()).collect();
            let mut handles = Vec::new();
            for chunk in chunks {
                let user = user.clone();
                handles.push(std::thread::spawn(move || {
                    let mut out: Vec<(usize, Option<(u32, u32, Vec<u8>)>)> = Vec::new();
                    for (idx, item) in chunk {
                        let bytes = meme::load_thumb_cache(&user, &item).or_else(|| {
                            let url = item
                                .thumb_url
                                .as_deref()
                                .or(item.preview_url.as_deref())
                                .unwrap_or(item.url.as_str());
                            let b = meme::fetch(url).ok()?;
                            meme::save_thumb_cache(&user, &item, &b);
                            Some(b)
                        });
                        let rgba = bytes.and_then(|b| meme::decode_rgba(&b).ok());
                        out.push((idx, rgba));
                    }
                    out
                }));
            }
            // 每块完成就回 UI 线程贴一批（渐进显示，也不阻塞界面）
            for h in handles {
                if let Ok(v) = h.join() {
                    let _ = send_cmd(UiCmd::MemeThumbs(gen, v));
                }
            }
        });
    }

    fn apply_thumbs(&self, gen: u64, batch: Vec<(usize, Option<(u32, u32, Vec<u8>)>)>) {
        if !self.visible.get() || gen != self.meme_gen.get() {
            return;
        }
        {
            let mut thumbs = self.meme_thumbs.borrow_mut();
            for (idx, rgba) in batch {
                if idx >= thumbs.len() {
                    continue;
                }
                let Some((w, h, raw)) = rgba else { continue };
                if raw.len() != (w * h * 4) as usize {
                    continue;
                }
                let mut pb = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(w, h);
                pb.make_mut_bytes().copy_from_slice(&raw);
                thumbs[idx] = Some(slint::Image::from_rgba8(pb));
            }
        }
        self.sync_meme();
    }

    /// 点斗图：下载原图 → 交给外壳复制到剪贴板，并记进最近使用。
    fn meme_click(&self, idx: usize) {
        if self.tab.get() != 1 {
            return;
        }
        self.set_search_focus(false);
        // Slint 传的是「可见格号」，加上当前首行偏移才是列表下标
        let idx = self.meme_row.get() * MEME_COLS + idx;
        let Some(item) = self.meme_items.borrow().get(idx).cloned() else {
            return;
        };
        let Some(user) = self.user_dir.borrow().clone() else {
            return;
        };
        let gen = self.meme_gen.get();
        // 复制提示走底栏，不占用盖住网格的状态文案
        *self.meme_note.borrow_mut() = "正在复制…".into();
        self.sync_meme();
        std::thread::spawn(move || {
            let cmd = match meme::download_original(&user, &item) {
                Ok(path) => {
                    crate::capi::fire_copy_image(&path.to_string_lossy());
                    meme::push_recent(&user, &item);
                    UiCmd::MemeCopied(gen, None)
                }
                Err(e) => UiCmd::MemeCopied(gen, Some(e)),
            };
            let _ = send_cmd(cmd);
        });
    }

    fn apply_copied(&self, gen: u64, err: Option<String>) {
        if gen != self.meme_gen.get() {
            return;
        }
        *self.meme_note.borrow_mut() = match err {
            Some(e) => format!("复制失败：{e}"),
            None => "已复制到剪贴板".to_string(),
        };
        self.sync_meme();
        if !self.meme_note.borrow().starts_with("复制失败") {
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(1500));
                let _ = send_cmd(UiCmd::MemeCopiedClear(gen));
            });
        }
    }

    fn clear_copied_note(&self, gen: u64) {
        if gen != self.meme_gen.get() {
            return;
        }
        if self.meme_note.borrow().starts_with("已复制") {
            self.meme_note.borrow_mut().clear();
            self.sync_meme();
        }
    }

    /// 点「上一页 / 下一页」：整屏翻页（一屏 = MEME_ROWS 行）。
    ///
    /// 斗图页只认这两个按钮，滚轮不再参与（PaneScroll 在斗图 tab 直接忽略）：
    /// 滚轮在 macOS 上本来也到不了 core，两套并存只会让页面对不上。
    /// 已经是最后一屏时要先去拉下一页，等结果回来再前进。
    fn page_meme(&self, dir: i32) {
        if self.tab.get() != 1 {
            return;
        }
        let n = self.meme_items.borrow().len();
        if n == 0 {
            return;
        }
        let total_rows = ((n + MEME_COLS - 1) / MEME_COLS).max(1);
        let max_row = total_rows.saturating_sub(MEME_ROWS);
        let cur = self.meme_row.get().min(max_row);
        if dir > 0 {
            if cur < max_row {
                let to = (cur + MEME_ROWS).min(max_row);
                self.meme_note.borrow_mut().clear();
                self.meme_row.set(to);
                self.meme_scroll.set(to as f32 * MEME_ROW_PITCH);
                self.sync_meme();
                return;
            }
            // 已经在最后一屏：还没拉完就继续要下一页，回来后自动前进一屏
            let offset = self.meme_offset.get();
            let total = self.meme_total.get();
            let can_more = !self.meme_query.borrow().is_empty()
                && total > offset
                && !self.meme_loading.get();
            if can_more {
                self.meme_page_pending.set(true);
                self.load_more();
            } else {
                *self.meme_note.borrow_mut() = "没有更多了".into();
                self.sync_meme();
            }
            return;
        }
        let to = cur.saturating_sub(MEME_ROWS);
        if to != cur {
            self.meme_note.borrow_mut().clear();
            self.meme_row.set(to);
            self.meme_scroll.set(to as f32 * MEME_ROW_PITCH);
            self.sync_meme();
        }
    }

    fn search_blur(&self) {
        self.set_search_focus(false);
    }

    fn size_px(&self) -> (u32, u32) {
        let s = ui_scale();
        (
            (self.cfg.win_w * s).round() as u32,
            (self.cfg.win_h * s).round() as u32,
        )
    }

    /// 装载分类（浅色数据，只在首次打开时做）
    fn set_cats(&self, cats: Vec<crate::tools_data::ToolCat>) {
        let cats: Vec<Rc<crate::tools_data::ToolCat>> = cats.into_iter().map(Rc::new).collect();
        let names: Vec<SharedString> =
            cats.iter().map(|c| SharedString::from(c.name.as_str())).collect();
        // 侧栏两列属性：前 5 个 / 其余（表情窗只有 1 个分类，不走侧栏）
        let a: Vec<SharedString> = names.iter().take(5).cloned().collect();
        let b: Vec<SharedString> = names.iter().skip(5).cloned().collect();
        self.comp.set_cat_row_a(ModelRc::new(VecModel::from(a)));
        self.comp.set_cat_row_b(ModelRc::new(VecModel::from(b)));
        *self.cats.borrow_mut() = cats;
    }

    fn cats_len(&self) -> usize {
        self.cats.borrow().len()
    }

    /// 当前分类（Rc 克隆，O(1)）；无分类时返回 None。
    /// 刷新热路径只借 slice，不做整表复制。
    fn cur_cat(&self) -> Option<Rc<crate::tools_data::ToolCat>> {
        self.cats.borrow().get(self.cat.get()).cloned()
    }

    /// 重算视口 → 写组件 → 记录首行与位图索引。返回 clamp 后的首行。
    fn refresh(&self, sheet: Option<&crate::tools_data::EmojiSheet>) -> usize {
        let cat = self.cur_cat();
        let flat: &[String] = cat.as_ref().map(|c| c.items.as_slice()).unwrap_or(&[]);
        let base = cat.as_ref().and_then(|c| c.base);
        let (r, _, _, images) = pane_apply_view(
            &self.comp,
            flat,
            self.row.get(),
            self.cfg.cols,
            self.cfg.rows,
            sheet,
            base,
        );
        self.row.set(r);
        *self.images.borrow_mut() = images;
        self.comp.set_show_cats(self.cats_len() > 1);
        self.comp.set_cat_index(self.cat.get() as i32);
        self.sync_meme();
        r
    }

    /// 常用行：取最近使用的前 cols 个，固定显示在网格上方
    fn sync_common(&self, sheet: Option<&crate::tools_data::EmojiSheet>) {
        let cols = self.cfg.cols;
        let items: Vec<String> = self
            .recent
            .borrow()
            .as_ref()
            .map(|r| r.items().iter().take(cols).cloned().collect())
            .unwrap_or_default();
        let show = !items.is_empty();
        let mut imgs: Vec<Option<usize>> = vec![None; cols];
        for (i, t) in items.iter().enumerate() {
            imgs[i] = sheet.and_then(|s| s.lookup(t));
        }
        let mut cells: Vec<SharedString> = (0..cols)
            .map(|i| SharedString::from(items.get(i).map(|s| s.as_str()).unwrap_or("")))
            .collect();
        // 有位图的格子留空串，位图由 pane_blit_images 叠上去
        for (i, img) in imgs.iter().enumerate() {
            if img.is_some() && i < cells.len() {
                cells[i] = SharedString::from("");
            }
        }
        self.comp.set_common_row(ModelRc::new(VecModel::from(cells)));
        self.comp.set_show_common(show);
        *self.common.borrow_mut() = items;
        *self.common_images.borrow_mut() = imgs;
    }

    fn cell_text(&self, cell: usize) -> Option<String> {
        let cat = self.cur_cat();
        let flat: &[String] = cat.as_ref().map(|c| c.items.as_slice()).unwrap_or(&[]);
        pane_cell_text(flat, self.row.get(), self.cfg.cols, self.cfg.rows, cell)
    }

    fn common_text(&self, i: usize) -> Option<String> {
        self.common.borrow().get(i).cloned()
    }

    /// 记一次使用：置顶、去重、落盘，并刷新常用行
    fn push_recent(&self, text: &str, sheet: Option<&crate::tools_data::EmojiSheet>) {
        if let Some(r) = self.recent.borrow_mut().as_mut() {
            r.push(text);
        }
        self.sync_common(sheet);
    }


    /// 光标处的字符含义；不在格子上、或该字符没有词条时返回 None。
    /// 显示位置是底栏（不做浮动气泡：网格里的位图是后贴到帧缓冲的，
    /// Slint 画的浮层会被位图盖住）。
    fn tip_at(
        &self,
        lx: f32,
        ly: f32,
        meanings: &std::collections::HashMap<String, String>,
    ) -> Option<String> {
        // 斗图页没有 emoji 网格：不能再用网格几何去猜字符，
        // 否则空白处悬浮会命中上一个表情页同坐标的格子、冒出它的含义。
        if self.tab.get() == 1 {
            return None;
        }
        let cols = self.cfg.cols;
        let pitch = TOOLS_COL_PITCH;

        // 常用行（x 从 16 起，格宽 43，行高 46）
        let cy = self.cfg.common_y;
        if ly >= cy && ly < cy + 46.0 && lx >= 16.0 {
            let i = ((lx - 16.0) / pitch).floor();
            if i >= 0.0 && (i as usize) < cols && (lx - 16.0) - i * pitch <= 43.0 {
                let text = self.common_text(i as usize)?;
                return crate::tools_data::meaning_of(meanings, &text).cloned();
            }
            return None;
        }

        // 网格
        let (gx, gy) = (self.cfg.grid_x, self.cfg.grid_y);
        if lx < gx || ly < gy {
            return None;
        }
        let (cf, rf) = ((lx - gx) / pitch, (ly - gy) / TOOLS_ROW_PITCH);
        let (c, r) = (cf.floor(), rf.floor());
        if c < 0.0 || r < 0.0 || c as usize >= cols || r as usize >= self.cfg.rows {
            return None;
        }
        // 落在格子之间的缝隙里不算
        if (lx - gx) - c * pitch > 43.0 || (ly - gy) - r * TOOLS_ROW_PITCH > 46.0 {
            return None;
        }
        let text = self.cell_text(r as usize * cols + c as usize)?;
        crate::tools_data::meaning_of(meanings, &text).cloned()
    }
    /// 按像素滚动；余量收进本行区间，底部不累积欠账。
    /// 行号没变（触控板的小增量、或已在两端继续滚）时直接返回 —— 不重建模型、
    /// 不重绘，这是滚动手感与 CPU 都受益的一条早退。
    fn scroll(&self, dy: f32, sheet: Option<&crate::tools_data::EmojiSheet>) {
        let px = (self.scroll_px.get() + dy).max(0.0);
        let want = (px / TOOLS_ROW_PITCH).floor() as usize;
        if want == self.row.get() {
            let lo = self.row.get() as f32 * TOOLS_ROW_PITCH;
            self.scroll_px
                .set(px.clamp(lo, lo + TOOLS_ROW_PITCH - 0.01));
            return;
        }
        self.row.set(want);
        let r = self.refresh(sheet);
        let lo = r as f32 * TOOLS_ROW_PITCH;
        self.scroll_px
            .set(px.clamp(lo, lo + TOOLS_ROW_PITCH - 0.01));
    }

    fn draw(
        &self,
        backend: &mut Box<dyn UiBackend>,
        sheet: Option<&crate::tools_data::EmojiSheet>,
    ) {
        if !self.visible.get() {
            return;
        }
        let scale = ui_scale();
        let (w, h) = self.size_px();
        if self.buf.borrow().len() != (w * h) as usize {
            *self.buf.borrow_mut() = vec![Argb::default(); (w * h) as usize];
        }
        let mut tb = self.buf.borrow_mut();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.msw.draw_if_needed(|renderer: &SoftwareRenderer| {
                let _ = renderer.render(&mut tb, w as usize);
                if let Some(s) = sheet {
                    // 斗图页不能叠 emoji 贴图：Slint 已经把字符网格藏了，
                    // 这里再贴会把表情画到图片上面（实测 meme 页满屏 emoji）。
                    if self.tab.get() == 0 {
                        // 常用行（1 行）→ 网格（rows 行）；两段共用同一套贴图算法
                        pane_blit_images(
                            &mut tb, w as usize, scale, s,
                            &self.common_images.borrow(),
                            self.cfg.cols, 1, 16.0, self.cfg.common_y,
                        );
                        pane_blit_images(
                            &mut tb, w as usize, scale, s,
                            &self.images.borrow(),
                            self.cfg.cols, self.cfg.rows, self.cfg.grid_x, self.cfg.grid_y,
                        );
                    }
                }
                if std::env::var_os("HENG_UI_DUMP").is_some() {
                    dump_frame(&tb, w, h, "tools");
                }
                // 只在 dirty 时贴帧：窗口长驻，空闲不能每帧刷 600×432 / 768×580 的整帧
                backend.blit(self.cfg.win_id, &tb, w, h);
            });
        }));
    }

    fn show(
        &self,
        backend: &mut Box<dyn UiBackend>,
        sheet: Option<&crate::tools_data::EmojiSheet>,
    ) {
        let (w, h) = self.size_px();
        if !self.positioned.get() {
            let (sw, sh) = screen_size();
            let mut x = ((sw - w as i32) / 2).max(8);
            let mut y = ((sh - h as i32) / 3).max(8);
            // 两个工具窗默认都居中会几乎完全重叠：上层那个挡住下层，
            // 下层连标题栏都点不到。第二个窗错开一格（外壳按点击置前兜底）。
            if self.cfg.win_id == 4 {
                x += 48;
                y += 48;
            }
            backend.configure(self.cfg.win_id, x, y, w, h);
            self.positioned.set(true);
        }
        // 每次打开默认回到表情页
        self.tab.set(0);
        self.comp.set_tip_text(SharedString::from(""));
        self.set_search_focus(false);
        self.refresh(sheet);
        self.sync_common(sheet);
        if !self.visible.get() {
            // 每次打开表情窗顺手清一次斗图缓存：文件数超过上限才删最旧的，
            // 没超过就不动。放后台线程，不拖慢开窗。
            if self.is_tabbed() {
                if let Some(user) = self.user_dir.borrow().clone() {
                    std::thread::spawn(move || {
                        let n = meme::trim_cache(&user, meme::CACHE_MAX_FILES);
                        if n > 0 {
                            crate::ui::ui_log(&format!("meme: 缓存清理 {n} 个"));
                        }
                    });
                }
            }
            backend.set_mapped(self.cfg.win_id, true);
            // hide() 之后必须显式 show()，否则 Slint 不再产生重绘帧
            let _ = self.comp.show();
            self.visible.set(true);
        }
    }

    fn hide(&self, backend: &mut Box<dyn UiBackend>) {
        // 幂等：状态位可能已经失配（例如重复的关闭命令），只要窗口还映射着
        // 就必须真的 unmap，否则 HWND 会永久留在屏幕上且再也关不掉。
        let was_meme = self.tab.get() == 1;
        self.set_search_focus(false);
        self.search_end();
        if was_meme {
            let _ = fire_service(SERVICE_TOOLS_MEME_OFF);
        }
        self.comp.set_tip_text(SharedString::from(""));
        self.tab.set(0);
        // 让还在路上的搜索/翻页结果失效，避免关窗再开后追加到新列表
        self.meme_gen.set(self.meme_gen.get().wrapping_add(1));
        self.meme_query.borrow_mut().clear();
        self.meme_offset.set(0);
        self.meme_total.set(0);
        self.meme_loading.set(false);
        self.meme_note.borrow_mut().clear();
        self.search_text.borrow_mut().clear();
        self.meme_items.borrow_mut().clear();
        self.meme_thumbs.borrow_mut().clear();
        self.meme_status.borrow_mut().clear();
        self.meme_row.set(0);
        self.meme_scroll.set(0.0);
        self.recent_loaded.set(false);
        backend.set_mapped(self.cfg.win_id, false);
        let _ = self.comp.hide();
        self.visible.set(false);
        // 关窗即释放帧缓冲（768×580×4 ≈ 1.8MB）；下次打开按需重分配
        let mut b = self.buf.borrow_mut();
        b.clear();
        b.shrink_to_fit();
    }
}

/// 软键盘窗口状态（PC 自绘）。语义同工具窗：长驻、不抢焦点、手动关闭。
struct VkbdState {
    comp: Rc<VkbdWindow>,
    msw: Rc<MinimalSoftwareWindow>,
    buf: RefCell<Vec<Argb>>,
    buf_dim: Cell<(u32, u32)>,
    visible: Cell<bool>,
    /// 修饰键：⇧ 与 ⌃⌥⌘ 是一次性的（按下一个键后自动复位），⇪ 是锁定
    shift: Cell<bool>,
    caps: Cell<bool>,
    /// 显示/按键后强制贴一帧（其余空闲帧不贴，避免 125Hz 刷 1.3MB 位图）
    needs_paint: Cell<bool>,
    ctrl: Cell<bool>,
    alt: Cell<bool>,
    cmd: Cell<bool>,
    /// 键盘自身主题（深/浅），与系统外观无关
    dark: Cell<bool>,
    /// 当前是否英文模式（只影响标点键的**显示**，送出的仍是 ASCII 键码，
    /// 由 rime 的 punctuator 按 ascii_punct 决定上屏什么）
    ascii: Cell<bool>,
}

impl VkbdState {
    /// 平台窗口编号：0 候选 / 1 设置 / 2 字母区 / 3 符号 / 4 表情 / 5 软键盘
    const WIN: u8 = 5;

    fn new(comp: Rc<VkbdWindow>, msw: Rc<MinimalSoftwareWindow>) -> Self {
        Self {
            comp,
            msw,
            buf: RefCell::new(Vec::new()),
            buf_dim: Cell::new((0, 0)),
            visible: Cell::new(false),
            shift: Cell::new(false),
            caps: Cell::new(false),
            needs_paint: Cell::new(true),
            ctrl: Cell::new(false),
            alt: Cell::new(false),
            cmd: Cell::new(false),
            dark: Cell::new(false),
            ascii: Cell::new(false),
        }
    }

    fn size_px(&self) -> (u32, u32) {
        let s = ui_scale();
        (
            (VKBD_WIN_W * s).round() as u32,
            (VKBD_WIN_H * s).round() as u32,
        )
    }

    fn refresh(&self) {
        self.comp.set_dark(self.dark.get());
        let keys = vkbd_keys(
            self.shift.get(),
            self.caps.get(),
            self.ctrl.get(),
            self.alt.get(),
            self.cmd.get(),
            self.dark.get(),
            self.ascii.get(),
        );
        // Windows 的 WM_NCHITTEST 要知道哪些位置落在键上：命中键交给 Slint 处理，
        // 其余位置返回 HTCAPTION 让系统拖动（与 macOS 的「除键区外都能拖」对齐）。
        #[cfg(target_os = "windows")]
        win_backend::set_vkbd_hit_rects(vk_key_rects(&keys));
        self.comp.set_keys(ModelRc::new(VecModel::from(keys)));
        self.needs_paint.set(true);
    }

    fn mod_mask(&self) -> i32 {
        (if self.caps.get() { 1 << 1 } else { 0 })
            | (if self.ctrl.get() { 1 << 2 } else { 0 })
            | (if self.alt.get() { 1 << 3 } else { 0 })
            | (if self.cmd.get() { 1 << 6 } else { 0 })
    }

    /// 处理一次按键：修饰键返回 None（只改状态），普通键返回 (keysym, mask)。
    /// 一次性修饰键在送出按键后复位，与物理键盘「松开即失效」一致。
    fn press(&self, ks: i32) -> Option<(i32, i32)> {
        match ks {
            -1 => self.shift.set(!self.shift.get()),
            -2 => self.caps.set(!self.caps.get()),
            -3 => self.ctrl.set(!self.ctrl.get()),
            -4 => self.alt.set(!self.alt.get()),
            -5 => self.cmd.set(!self.cmd.get()),
            // 主题切换只在键盘内部生效，不送按键
            -7 => {
                self.dark.set(!self.dark.get());
                self.refresh();
                return None;
            }
            // 中英切换：本地标记由调用方按 rime 的 ascii_mode 结果回写
            // （见 UiCmd::VkbdKey），这里只把命令透出去。
            -8 => return Some((ks, 0)),
            // 截屏由外壳执行
            -6 => return Some((ks, 0)),
            _ => {
                let mask = self.mod_mask();
                let out = Some((ks, mask));
                // ⇧ 一次性；⌃⌥⌘ 保持锁定，否则多键组合（⌘⇧4、⌘⌥I）按不出来。
                // 锁定态在键帽上有高亮，再点一次即可解除。
                self.shift.set(false);
                self.refresh();
                return out;
            }
        }
        self.refresh();
        None
    }

    fn show(&self, backend: &mut Box<dyn UiBackend>) {
        let (w, h) = self.size_px();
        let scale_f = ui_scale();
        let (sw_raw, sh_raw) = screen_size();
        // screen_size 的域两平台不同：Windows 是 SM_CXSCREEN（设备像素），
        // macOS 是 AppKit 的点。位置一律先折到设备像素算，再按后端要的域交出。
        #[cfg(target_os = "windows")]
        let (sw_dev, sh_dev) = (sw_raw as f32, sh_raw as f32);
        #[cfg(not(target_os = "windows"))]
        let (sw_dev, sh_dev) = (sw_raw as f32 * scale_f, sh_raw as f32 * scale_f);
        #[cfg(target_os = "macos")]
        let bottom_dev = mac_backend::work_area()
            .map(|(_, b)| b)
            .unwrap_or(sh_dev.round() as i32);
        #[cfg(not(target_os = "macos"))]
        let bottom_dev = sh_dev.round() as i32;
        let x_dev = (sw_dev - w as f32) / 2.0;
        // 离底边留 60pt：贴死屏幕底边既难点也不好看
        let y_dev = bottom_dev as f32 - h as f32 - 60.0 * scale_f;
        // 量纲约定：geo.x / geo.y 与锚点同域 —— macOS 外壳按点制定位（自己乘
        // scale），Win32 与 X11 后端直接 SetWindowPos/configure，要设备像素。
        #[cfg(target_os = "macos")]
        let (x, y) = (
            (x_dev / scale_f).round().max(8.0) as i32,
            (y_dev / scale_f).round().max(8.0) as i32,
        );
        #[cfg(not(target_os = "macos"))]
        let (x, y) = (
            x_dev.round().max(8.0) as i32,
            y_dev.round().max(8.0) as i32,
        );
        backend.configure(Self::WIN, x, y, w, h);
        if !self.visible.get() {
            backend.set_mapped(Self::WIN, true);
            let _ = self.comp.show();
            self.msw.window().request_redraw();
            self.needs_paint.set(true);
            self.visible.set(true);
        }
        VKBD_VISIBLE.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    fn hide(&self, backend: &mut Box<dyn UiBackend>) {
        backend.set_mapped(Self::WIN, false);
        let _ = self.comp.hide();
        self.visible.set(false);
        self.buf.borrow_mut().clear();
        self.buf_dim.set((0, 0));
        VKBD_VISIBLE.store(false, std::sync::atomic::Ordering::Relaxed);
    }

    fn draw(&self, backend: &mut Box<dyn UiBackend>) {
        if !self.visible.get() {
            return;
        }
        let (w, h) = self.size_px();
        let fresh = self.buf_dim.get() != (w, h) || self.buf.borrow().len() != (w * h) as usize;
        if fresh {
            *self.buf.borrow_mut() = vec![Argb::default(); (w * h) as usize];
            self.buf_dim.set((w, h));
            self.msw.window().request_redraw();
        }
        let mut tb = self.buf.borrow_mut();
        let mut dirty: Option<(u32, u32)> = None;
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.msw.draw_if_needed(|r: &SoftwareRenderer| {
                dirty = render_reused(r, &mut tb, w, h, fresh);
            });
        }));
        // 长驻窗口空闲时不能每帧贴 1028×330×4≈1.3MB：只有内容真的变了
        // 或刚显示/按键时才 blit。之前无条件贴帧把主线程刷爆，表现为
        // 「越开越慢」——队列里堆着一堆位图拷贝。
        let force = self.needs_paint.replace(false);
        if force || fresh {
            backend.blit_rows(Self::WIN, &tb, w, h, 0, h);
        } else if let Some((y0, y1)) = dirty {
            backend.blit_rows(Self::WIN, &tb, w, h, y0, y1);
        }
    }
}

mod shot;
use shot::*;

fn ui_thread_main(rx: Receiver<UiCmd>, tx: Sender<UiCmd>, alive: Arc<AtomicBool>) {
    // 线程退出（含 panic 展开）时自动清掉通道句柄，确保下次请求可自动重建 UI 线程。
    struct UiExitGuard(Arc<AtomicBool>);
    impl Drop for UiExitGuard {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
            let mut guard = UI_CMD_TX.lock_unpoisoned();
            if guard.as_ref().is_some_and(|h| Arc::ptr_eq(&h.alive, &self.0)) {
                *guard = None;
            }
            UI_EXPANDED.store(false, Ordering::Relaxed);
            UI_MENU_OPEN.store(false, Ordering::Relaxed);
            VKBD_VISIBLE.store(false, Ordering::Relaxed);
            if std::thread::panicking() {
                ui_log("ui_thread_main: 检测到 panic，已清理句柄，下次请求将自动重启");
            } else {
                ui_log("ui_thread_main: 线程已退出，已清理句柄");
            }
        }
    }
    let _exit_guard = UiExitGuard(alive);

    // Slint 平台必须先于组件创建注册；若同线程已注册（AlreadySet）则沿用，避免重启时 panic
    if let Err(e) = slint::platform::set_platform(Box::new(XPlatform::new())) {
        ui_log(&format!("ui_thread_main: set_platform 返回 {e:?}（沿用已有平台）"));
    }
    let expanded = Rc::new(Cell::new(false));
    // 展开面板快照：内容在展开瞬间固定，导航只动视觉高亮，不碰 rime
    struct PanelSnap {
        items: Vec<String>,
        real_count: usize, // 真实候选数（其后为同音词）
        geo: Vec<(i32, i32, i32)>, // 每格 (x,y,w)，按行导航用
        /// 合成项（英文原样上屏 / 表情 / 手误纠正）的上屏文本；
        /// 这些项没有 librime 下标，选它只能"清组合串 + 直接提交"。
        syn: Vec<Option<String>>,
    }
    let panel: Rc<RefCell<Option<PanelSnap>>> = Rc::new(RefCell::new(None));
    let panel_hl = Rc::new(Cell::new(0i32));
    // 收起横条列表首项的全局序号（点击/键盘选词换算用）
    let bar_base = Rc::new(Cell::new(0i32));
    // 收起横条词表缓存（←→ 移动视觉高亮时不重取词）
    let bar_items: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    // 收起横条：☰ 菜单打开态
    let menu_open = Rc::new(Cell::new(false));
    let last_panel_h = Cell::new(0u32);
    let last_x = Cell::new(200);
    let last_y = Cell::new(500);
    ui_log("ui_thread_main: 准备创建 backend");
    let Some(mut backend) = create_backend() else {
        eprintln!("heng-ui: 平台窗口创建失败，自绘候选窗不可用（外壳回退宿主候选窗）");
        ui_log("ui_thread_main: create_backend 返回 None，UI 线程退出");
        return;
    };
    ui_log("ui_thread_main: backend 就绪，进入事件循环");
    let msw = MSW.with(|w| w.clone());
    let ui = Rc::new(CandWindow::new().expect("heng-ui: 组件创建失败"));
    // 登记测宽探针（measure_w 用）；此后所有候选格宽度走实测
    PROBE.with(|p| *p.borrow_mut() = Some(ui.clone()));
    // 第 2 个组件实例 → MSW2（XPlatform 计数路由）
    let msw2 = MSW2.with(|w| w.clone());
    let sui = Rc::new(SettingsWindow::new().expect("heng-ui: 设置组件创建失败"));
    // 第 3 个组件实例 → MSW3（长驻工具窗）
    let msw3 = MSW3.with(|w| w.clone());
    let msw4 = MSW4.with(|w| w.clone());
    // 两个工具窗口各一个组件实例（第 3、4 个实例 → MSW3 / MSW4）
    let tui = Rc::new(ToolsWindow::new().expect("heng-ui: 符号窗口组件创建失败"));
    let eui = Rc::new(ToolsWindow::new().expect("heng-ui: 表情窗口组件创建失败"));
    // 第 5 个组件实例 → MSW5（软键盘）
    let msw5 = MSW5.with(|w| w.clone());
    let vui = Rc::new(VkbdWindow::new().expect("heng-ui: 软键盘组件创建失败"));
    vui.set_caption(SharedString::from("软键盘"));
    // 初始布局：软键盘窗口在第一次 show 之前就会收到 WM_NCHITTEST（鼠标划过
    // 未映射窗口不会，但映射后第一帧可能早于第一次 refresh），先把几何交给
    // 后端，缺了它整窗都会退化成「不可拖动」。
    let vk_init = vkbd_keys(false, false, false, false, false, false, false);
    #[cfg(target_os = "windows")]
    win_backend::set_vkbd_hit_rects(vk_key_rects(&vk_init));
    vui.set_keys(ModelRc::new(VecModel::from(vk_init)));
    // 工具窗同样要登记 DPI 缩放：候选窗/设置窗都有这一步，漏掉会让 Slint 按
    // 1.0 布局（768 逻辑宽画进 1200 物理宽的位图）→ 内容只占左侧 2/3，
    // 指针坐标除以 scale 后与布局对不上，悬浮提示偏左上。
    let scale = ui_scale();
    msw3.window()
        .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: scale });
    msw3.set_size(PhysicalSize {
        width: (PANE_SYMBOLS.win_w * scale).round() as u32,
        height: (PANE_SYMBOLS.win_h * scale).round() as u32,
    });
    msw4.window()
        .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: scale });
    msw4.set_size(PhysicalSize {
        width: (PANE_EMOJI.win_w * scale).round() as u32,
        height: (PANE_EMOJI.win_h * scale).round() as u32,
    });
    msw5
        .window()
        .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: scale });
    msw5.set_size(PhysicalSize {
        width: (VKBD_WIN_W * scale).round() as u32,
        height: (VKBD_WIN_H * scale).round() as u32,
    });
    // 启动时先应用候选字号（7 档刻度 14-20，默认 16 = 第 3 档）——
    // 布局尺寸全部由此推导，必须在算高度之前
    if let Ok(eng) = engine() {
        let sett = Settings::new(eng);
        let f = sett
            .get_path(crate::settings::PATCH_WEASEL, "style/font_point_size")
            .and_then(|v| v.as_i64())
            .map(|v| v.clamp(14, 20) as i32)
            .unwrap_or(16);
        ui.set_cand_font(f);
        let k = f as f32 / 14.0;
        ui.set_font_scale(k);
        // 自定义配色、粗细与横竖排/每页候选数：启动即应用（纯 UI 属性）
        let colors = read_theme_colors(&sett);
        apply_theme_colors(&ui, &colors);
        apply_theme_weights(&ui, &sett);
        reload_layout_prefs(&sett);
    }
    // DPI 缩放：布局用逻辑像素，渲染/窗口尺寸放大到物理像素
    let scale = ui_scale();
    if std::env::var_os("HENG_UI_DUMP").is_some() {
        eprintln!(
            "heng-ui: dpi scale = {scale} → 设置窗物理 {}x{}",
            (640.0 * scale).round() as u32,
            (480.0 * scale).round() as u32
        );
    }
    let bar_h = (lay_bar_h() as f32 * scale).round() as u32;
    msw.window()
        .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: scale });
    msw.set_size(PhysicalSize { width: (160.0 * scale) as u32, height: bar_h });
    ui.show().unwrap(); // 不调用则 Slint 认为窗口不可见，永远不渲染
    // 设置窗口：尺寸/DPI 一次性登记（show 推迟到打开时）
    msw2.window()
        .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: scale });
    msw2.set_size(PhysicalSize {
        width: (640.0 * scale).round() as u32,
        height: (480.0 * scale).round() as u32,
    });
    sui.set_nav_names(
        Rc::new(VecModel::from(
            SET_NAV.iter().map(|s| SharedString::from(*s)).collect::<Vec<_>>(),
        ))
        .into(),
    );

    // 当前展示的会话（Sync 时登记；点击选词用）
    let current: Rc<RefCell<Option<RimeSessionId>>> = Rc::new(RefCell::new(None));
    let local = Rc::new(RefCell::new(None::<LocalCandidates>));
    let render_buf: RefCell<Vec<Argb>> = RefCell::new(Vec::new());
    let render_dim: Cell<(u32, u32)> = Cell::new((0, 0));
    let visible = RefCell::new(false);
    // 收起态当前逻辑尺寸（横排 = panel_w × bar_h，竖排 = 自适应宽 × 多行高）
    let bar_dim: Cell<(i32, i32)> = Cell::new((lay_panel_w(), lay_bar_h()));
    let bar_w_now = || (bar_dim.get().0 as f32 * scale).round() as u32;
    let bar_h_now = || (bar_dim.get().1 as f32 * scale).round() as u32;
    let cur_h = Cell::new(bar_h); // 当前物理高度（展开态会变）
    // 向上展开状态：光标下方放不下时翻转，窗口底边锚定输入行顶边、面板向上长。
    // flip_top = 所在显示器工作区顶（防向上越出屏幕）
    let flip = Cell::new(false);
    let flip_top = Cell::new(0);
    // 光标所在文本行顶边（外壳经 heng_ui_sync_ex 传入；旧路径按底边-40 估算）
    let last_caret_top = Cell::new(0);
    let last_preedit: RefCell<String> = RefCell::new(String::new());
    // 拼音光标位置：拼音串没变、只是在音节内挪光标时，也要让字母区的光标线跟上
    let last_cursor: std::cell::Cell<i32> = std::cell::Cell::new(-1);
    let hint_mode = Cell::new(0i32);
    // 气泡态自动恢复期限：到期后按输入上下文决定回横条还是藏窗（不误杀候选）
    let hint_deadline: Cell<Option<std::time::Instant>> = Cell::new(None);
    // 同步页状态轮询节流（timer 线程异步推进状态，UI 侧 ~500ms 刷一次）
    let sync_poll_at = Cell::new(std::time::Instant::now());
    // 渲染并上屏（Sync / 展开 / 收起共用）。w,h 物理像素；map=true 时确保已映射
    // （XWayland：未映射窗口的 PutImage 会被静默丢弃，必须先 map 再画）
    let last_geo: Cell<Option<(i32, i32, u32, u32)>> = Cell::new(None);
    let paint = |backend: &mut Box<dyn UiBackend>,
                 w: u32,
                 h: u32,
                 x: i32,
                 y: i32,
                 map: bool| {
        // 字母区已并入本窗口顶部（单窗口）：窗口整体变高 letters_px，
        // 但**顶边不再上移** —— y 已是光标行的 flip 底边（外壳按
        // screenMaxY - rect.minY 换算过），窗口顶边就贴在这条线上、向下长。
        //
        // 此前这里写的是 `y - letters_pt`（双窗口时代的遗留：字母窗独立悬浮时
        // 需要把顶边抬高一个字母区高度）。合并成单窗口后字母区已经算在
        // h_total 里，再减一次等于凭空上移 21 点 —— 整个窗口盖住输入行，
        // 正好是「多了一个字母区域的高度」的偏差来源。
        //
        // 翻转态（展开面板向上长）时字母区无处安放 → 隐藏，与翻转互斥。
        let letters_ok =
            !ui.get_input_text().is_empty() && hint_mode.get() == 0 && !flip.get();
        ui.set_show_letters(letters_ok);
        // 缓冲高度直接取 slint 布局出的窗口高：Rust 侧再按 lay_px 重算一遍会与
        // slint 的未取整长度差 1px，底部留一条透明行（圆角处可见白缝）。
        let h_total = (ui.get_win_h() * scale).round() as u32;
        let _ = h;
        // 翻转态：面板/菜单底边 = 输入行顶边（整体悬在输入行上面、不遮输入行，
        // 微信同款）。flip_top 防向上越出屏幕
        // y 是光标行的 flip 底边，窗口顶边从这条线再往下挪 CARET_GAP 点，
        // 让候选窗和输入文字之间留一条呼吸缝（完全贴住看着像粘连）。
        const CARET_GAP: i32 = 4;
        // 向上翻转时窗口底边与输入行顶边之间的缝。向下展开时靠 CARET_GAP 留缝，
        // 向上时若贴死行顶，视觉上会像压在文字上（圆角与字形上缘只差几像素）。
        const FLIP_GAP: i32 = 5;
        // 窗口高折到锚点域：锚点是设备像素时直接取 h_total，是逻辑点时取
        // h_total/scale。两者混用会让翻转后的底边少退 (1-1/scale)×条高，
        // 1.5625 缩放下正好把窗口压进输入行约 21px。
        let bar_in = if caret_in_device_px() {
            h_total as i32
        } else {
            (h_total as f32 / scale).round() as i32
        };
        let y_eff = if flip.get() {
            (last_caret_top.get() - bar_in - FLIP_GAP).max(dev_to_caret(flip_top.get(), scale))
        } else {
            let y0 = y + CARET_GAP;
            // 贴底场景（任务栏搜索框、屏幕下沿的输入行）：光标下方放不下时
            // 抬到光标行上方。Win32 后端只做 SetWindowPos、不夹紧，不处理时
            // 窗口落在任务栏之后或屏幕下缘之外，表现为「能上屏但看不到候选窗」。
            // bottom 是设备像素，所以比较前把 y0+条高折到设备域。
            match work_area_at(last_x.get(), last_y.get()) {
                Some((top, bottom))
                    if bottom > top
                        && bottom > 0
                        && last_caret_top.get() > 0
                        && caret_to_dev(y0 + bar_in, scale) > bottom =>
                {
                    (last_caret_top.get() - bar_in - FLIP_GAP).max(dev_to_caret(top, scale))
                }
                _ => y0,
            }
        };
        // x 不做水平夹紧：x 是外壳报的**点**，窗口宽 w 是**设备像素**，
        // 两者不同域，夹紧必然算错。越界由外壳侧（知道真实屏幕点制尺寸）解决。
        let x_eff = x;
        cur_h.set(h_total);
        let newly_mapped = map && !*visible.borrow();
        let geo = (x_eff, y_eff, w, h_total);
        let geo_changed = last_geo.get() != Some(geo);
        if geo_changed || newly_mapped {
            msw.set_size(PhysicalSize { width: w, height: h_total });
            backend.configure(0, x_eff, y_eff, w, h_total);
            last_geo.set(Some(geo));
        }
        let fresh = render_dim.get() != (w, h_total)
            || render_buf.borrow().len() != (w * h_total) as usize;
        if fresh {
            *render_buf.borrow_mut() = vec![Argb::default(); (w * h_total) as usize];
            render_dim.set((w, h_total));
        }
        if newly_mapped {
            backend.set_mapped(0, true);
        }
        msw.window().request_redraw();
        let mut dirty: Option<(u32, u32)> = None;
        {
            let mut buf = render_buf.borrow_mut();
            // 渲染器内部对异常内容可能 panic（如负坐标 Overflow），
            // 捕获以保证 UI 线程存活（最坏丢一帧）
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                msw.draw_if_needed(|r: &SoftwareRenderer| {
                    dirty = render_reused(r, &mut buf, w, h_total, fresh);
                });
            }));
        }
        {
            let buf = render_buf.borrow();
            if std::env::var_os("HENG_UI_DUMP").is_some() {
                dump_frame(&buf, w, h_total, "bar");
            }
            if fresh || newly_mapped {
                backend.blit_rows(0, &buf, w, h_total, 0, h_total);
            } else if let Some((y0, y1)) = dirty {
                backend.blit_rows(0, &buf, w, h_total, y0, y1);
            }
        }
        // map=false 只代表「本次不唤醒」，不代表窗口该被标记为隐藏 ——
        // 早期版本写成 `*visible = map` 会把一次 map=false 变成永久不可见，
        // 之后任何 KeepVisible 分支都进不去（条件含 *visible.borrow()），
        // 窗口再也回不来。现在只在真正 map=true 时置位。
        if map {
            *visible.borrow_mut() = true;
        }
    };

    // ==================== 面板选词（空格/回车 与 数字键共用） ====================
    // 按面板全局索引选中一项：真实候选走 select_candidate_global + 取引擎
    // commit；同音词走清组合串 + 文本直上屏。之后统一收面板恢复横条。
    let select_panel_index = |backend: &mut Box<dyn UiBackend>, idx: usize| {
        let Some(rime_id) = *current.borrow() else { return };
        let Ok(engine) = engine() else { return };
        let item = panel.borrow().as_ref().and_then(|snap| {
            let real = idx < snap.real_count;
            snap.items
                .get(idx)
                .cloned()
                .map(|t| (t, real, snap.syn.get(idx).cloned().flatten()))
        });
        let Some((text, is_real, syn_text)) = item else { return };
        // 合成项（英文原样上屏 / 表情 / 手误纠正）没有 librime 下标：
        // 不能走 select_candidate_global（会返回 false → 面板收起但没上屏）。
        // 和横条一致：清组合串 + 直接提交文本。
        let direct = !is_real || syn_text.is_some();
        {
            let _guard = OP_LOCK.lock_unpoisoned();
            let ok = if let Some(t) = syn_text {
                let _ = engine.clear_composition(rime_id);
                if let Some(h) = SESSIONS.handle_of(rime_id) {
                    emit_commit(h, &t);
                }
                true
            } else if is_real {
                let sel_ok = engine.select_candidate_global(rime_id, idx).unwrap_or(false);
                if sel_ok {
                    // select 产生的上屏文本在 librime 的 commit 队列里，
                    // 必须显式取出交给外壳（否则应用收不到——正常按键
                    // 路径由 heng_process_key_ex 返回值携带，此路径没有）
                    match engine.get_commit(rime_id) {
                        Ok(t) if !t.is_empty() => {
                            if let Some(h) = SESSIONS.handle_of(rime_id) {
                                emit_commit(h, &t);
                            }
                        }
                        _ => {}
                    }
                }
                sel_ok
            } else {
                // 同音词：清组合串 + 文本直接上屏
                let _ = engine.clear_composition(rime_id);
                if let Some(h) = SESSIONS.handle_of(rime_id) {
                    emit_commit(h, &text);
                }
                true
            };
            if ok && direct {
                // 同音词/合成项上屏后组合串已清，直接收起
                ui.set_expanded(false);
                expanded.set(false);
                UI_EXPANDED.store(false, Ordering::Relaxed);
                flip.set(false);
                *panel.borrow_mut() = None;
                backend.set_mapped(0, false);
                    *visible.borrow_mut() = false;
            }
        }
        if !direct {
            // 真实候选：可能仍在组句（如首词后继续），收面板恢复横条
            ui.set_expanded(false);
            expanded.set(false);
            UI_EXPANDED.store(false, Ordering::Relaxed);
            flip.set(false);
            *panel.borrow_mut() = None;
            let snapshot = {
                let _guard = OP_LOCK.lock_unpoisoned();
                engine.get_context(rime_id)
            };
            if let Ok(snapshot) = snapshot {
                if snapshot.candidates.is_empty() {
                    backend.set_mapped(0, false);
                            *visible.borrow_mut() = false;
                } else {
                    let _guard = OP_LOCK.lock_unpoisoned();
                    set_bar_cells(
                        &ui,
                        &engine,
                        rime_id,
                        &snapshot,
                        local.borrow().as_ref(),
                        &bar_base,
                        &bar_items,
                        &panel_hl,
                        &bar_dim,
                    );
                    paint(backend, bar_w_now(), bar_h_now(), last_x.get(), last_y.get(), true);
                }
            }
        }
    };

    // ==================== 设置窗口：状态与回调 ====================
    let sstate: Rc<RefCell<Option<SettingsState>>> = Rc::new(RefCell::new(None));
    let settings_visible = Rc::new(Cell::new(false));
    let settings_force_blit = Cell::new(false);
    // 设置窗口帧缓冲 + 绘制（每帧循环检查 dirty）
    let sbuf: RefCell<Vec<Argb>> = RefCell::new(Vec::new());
    let sbuf_dim: Cell<(u32, u32)> = Cell::new((0, 0));
    let draw_settings = |backend: &mut Box<dyn UiBackend>,
                         sbuf: &RefCell<Vec<Argb>>,
                         sbuf_dim: &Cell<(u32, u32)>,
                         force_blit: &Cell<bool>,
                         sui: &Rc<SettingsWindow>,
                         msw2: &Rc<MinimalSoftwareWindow>,
                         open: bool| {
        if !open {
            return;
        }
        // 与 SettingsShow 同理：按当前 DPI 实时算（用户中途改缩放后，
        // 帧缓冲尺寸要跟着变，否则 BitBlt 会拉伸/截断）
        let scale = ui_scale();
        let w = (640.0 * scale).round() as u32;
        let h = (480.0 * scale).round() as u32;
        let fresh = sbuf_dim.get() != (w, h) || sbuf.borrow().len() != (w * h) as usize;
        if fresh {
            *sbuf.borrow_mut() = vec![Argb::default(); (w * h) as usize];
            sbuf_dim.set((w, h));
            msw2.window().request_redraw();
        }
        let mut dirty: Option<(u32, u32)> = None;
        {
            let mut sb = sbuf.borrow_mut();
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                msw2.draw_if_needed(|renderer: &SoftwareRenderer| {
                    dirty = render_reused(renderer, &mut sb, w, h, fresh);
                });
            }));
        }
        let force = force_blit.replace(false);
        let band = if fresh || force { Some((0, h)) } else { dirty };
        if let Some((y0, y1)) = band {
            let sb = sbuf.borrow();
            if !sb.is_empty() {
                if std::env::var_os("HENG_UI_DUMP").is_some() {
                    dump_frame(&sb, w, h, &format!("settings-p{}", sui.get_page()));
                }
                backend.blit_rows(1, &sb, w, h, y0, y1);
            }
        }
    };

    // ---- 两个工具窗口（表情 / 符号）----
    // 各自持有组件实例、帧缓冲、滚动状态与常用列表；逻辑完全共用 PaneState。
    // 彩色 emoji 雪碧图：与候选窗贴图共用同一份解码结果（见 emoji_sheet_rc）
    let emoji_sheet: RefCell<Option<std::rc::Rc<crate::tools_data::EmojiSheet>>> =
        RefCell::new(None);
    // 表情 → 中文含义（悬停提示用）；符号没有词表，查不到就不提示
    let emoji_meanings: Rc<RefCell<std::collections::HashMap<String, String>>> =
        Rc::new(RefCell::new(std::collections::HashMap::new()));
    let symbol_pane = Rc::new(PaneState::new(PANE_SYMBOLS, tui.clone(), msw3.clone()));
    let emoji_pane = Rc::new(PaneState::new(PANE_EMOJI, eui.clone(), msw4.clone()));
    let panes = [emoji_pane.clone(), symbol_pane.clone()];
    let tools_loaded = Rc::new(Cell::new(false));

    // 首次打开时装载数据：共享目录（表情雪碧图 / 符号分类）+ 用户目录（两套常用）
    let load_tools_data = {
        let panes = [emoji_pane.clone(), symbol_pane.clone()];
        let loaded = tools_loaded.clone();
        let sheet_slot = &emoji_sheet;
        let meanings_slot = &emoji_meanings;
        move || {
            if loaded.get() {
                return;
            }
            let Ok(eng) = engine() else { return };
            let dir = eng.shared_data_dir().map(|p| p.to_path_buf());

            if let Some(d) = dir.as_ref() {
                *sheet_slot.borrow_mut() = emoji_sheet_rc(Some(d));
                // 表情窗：去掉分组，单一「全部」列表（位图下标 == 扁平下标）
                // 直接从雪碧图元数据取列表：不再调 load_tools（那会把
                // symbols_v.yaml 解析一遍，随后 load_symbol_cats 又解析一遍）
                let all = crate::tools_data::emoji_all_items(d);
                *meanings_slot.borrow_mut() = crate::tools_data::load_emoji_meanings(d);
                ui_log(&format!("tools: meanings={}", meanings_slot.borrow().len()));
                panes[0].set_cats(vec![crate::tools_data::ToolCat {
                    name: "全部".into(),
                    items: all,
                    base: Some(0),
                }]);
                // 符号窗：10 个分类（左侧栏）
                panes[1].set_cats(crate::tools_data::load_symbol_cats(
                    &d.join("symbols_v.yaml"),
                ));
            }
            // 常用：先把旧版共用文件拆成两套，再各装各的
            crate::tools_data::migrate_recent(eng.user_data_dir(), sheet_slot.borrow().as_deref());
            *panes[0].recent.borrow_mut() = Some(crate::tools_data::RecentStore::new(
                eng.user_data_dir(),
                crate::tools_data::RecentKind::Emoji,
            ));
            *panes[1].recent.borrow_mut() = Some(crate::tools_data::RecentStore::new(
                eng.user_data_dir(),
                crate::tools_data::RecentKind::Symbols,
            ));
            let user_dir = eng.user_data_dir().to_path_buf();
            panes[0].set_user_dir(user_dir.clone());
            panes[1].set_user_dir(user_dir);
            loaded.set(true);
        }
    };

    // 组件回调 → 内部命令（pane: 0 表情 / 1 符号）
    {
        let tx = tx.clone();
        tui.on_cell_clicked({
            let tx = tx.clone();
            move |i| { let _ = tx.send(UiCmd::PaneCell(1, i as usize)); }
        });
        tui.on_common_clicked({
            let tx = tx.clone();
            move |i| { let _ = tx.send(UiCmd::PaneCommon(1, i as usize)); }
        });
        tui.on_cat_clicked({
            let tx = tx.clone();
            move |i| { let _ = tx.send(UiCmd::PaneCat(1, i as usize)); }
        });
        tui.on_close_clicked({
            let tx = tx.clone();
            move || { let _ = tx.send(UiCmd::PaneHide(1)); }
        });
        tui.on_cell_font(|s| cell_font(s.as_str()));
    }
    {
        let tx = tx.clone();
        eui.on_cell_clicked({
            let tx = tx.clone();
            move |i| { let _ = tx.send(UiCmd::PaneCell(0, i as usize)); }
        });
        eui.on_common_clicked({
            let tx = tx.clone();
            move |i| { let _ = tx.send(UiCmd::PaneCommon(0, i as usize)); }
        });
        eui.on_cat_clicked({
            let tx = tx.clone();
            move |i| { let _ = tx.send(UiCmd::PaneCat(0, i as usize)); }
        });
        eui.on_close_clicked({
            let tx = tx.clone();
            move || { let _ = tx.send(UiCmd::PaneHide(0)); }
        });
        eui.on_tab_clicked({
            let tx = tx.clone();
            move |i| { let _ = tx.send(UiCmd::PaneTab(0, i)); }
        });
        eui.on_search_clicked({
            let tx = tx.clone();
            move || { let _ = tx.send(UiCmd::PaneSearchClick(0)); }
        });
        eui.on_meme_clicked({
            let tx = tx.clone();
            move |i| { let _ = tx.send(UiCmd::PaneMeme(0, i as usize)); }
        });
        // 点翻页：一页 = MEME_ROWS 行；到末尾时 scroll_meme 会自动 load_more
        eui.on_meme_page({
            let tx = tx.clone();
            move |dir| {
                ui_log(&format!("meme_page dir={dir}"));
                let _ = tx.send(UiCmd::MemePage(dir));
            }
        });
        eui.on_cell_font(|s| cell_font(s.as_str()));
    }

    // 软键盘：回调转内部命令
    {
        let tx = tx.clone();
        vui.on_key_pressed({
            let tx = tx.clone();
            move |ks, mask| {
                let _ = tx.send(UiCmd::VkbdKey(ks, mask));
            }
        });
    }
    {
        let tx = tx.clone();
        vui.on_drag_requested({
            let tx = tx.clone();
            move || {
                let _ = tx.send(UiCmd::VkbdDrag);
            }
        });
    }
    {
        let tx = tx.clone();
        vui.on_close_clicked({
            let tx = tx.clone();
            move || {
                let _ = tx.send(UiCmd::VkbdHide);
            }
        });
    }

    // 工具窗点击上屏：与「点击候选上屏」走同一条通道
    // （commit handler 优先，无回调时 PENDING 供外壳轮询）
    let commit_tool_text = |text: &str| {
        let rime = *current.borrow();
        // 投递目标决定字符落到哪个应用：外壳在焦点变化时登记当前会话，
        // 工具窗可以脱离输入法单独打开，仅靠「最近用过的会话」会串台。
        let active = ACTIVE_SESSION.load(std::sync::atomic::Ordering::Relaxed);
        let handle = if active != 0 && SESSIONS.rime_id(active).is_some() {
            Some(active)
        } else {
            rime.and_then(|rid| SESSIONS.handle_of(rid))
                .or_else(|| SESSIONS.last_handle())
        };
        let Some(h) = handle else {
            // 一个外壳会话都没有（切到还没打过字的输入框，或旧会话已销毁）：
            // 文本进兜底队列，由前台外壳取走后插进当前焦点文档。直接丢弃会
            // 让「没打过字的输入框里点软键盘」永远没反应。
            PENDING_UI_COMMITS
                .lock_unpoisoned()
                .push((0, text.to_string()));
            ui_log("tools: 无活动会话，上屏文本进兜底队列");
            return;
        };
        let _guard = OP_LOCK.lock_unpoisoned();
        // 有未上屏的拼音串时先清掉，否则字符会被 librime 吞进组合串
        if let (Some(rime_id), Ok(eng)) = (rime, engine()) {
            let _ = eng.clear_composition(rime_id);
        }
        emit_commit(h, text);
    };

    // 展开箭头 / 展开列表点击 → 内部命令（在循环里统一处理，避免借用冲突）
    ui.on_toggle_expand({
        let tx = tx.clone();
        move || {
            let _ = tx.send(UiCmd::ToggleExpand);
        }
    });
    ui.on_menu_clicked({
        let tx = tx.clone();
        move || {
            let _ = tx.send(UiCmd::MenuOpen); // ☰ 菜单（表情 / 符号 / 设置）
        }
    });
    ui.on_menu_item_clicked({
        let tx = tx.clone();
        move |idx| {
            let _ = tx.send(UiCmd::MenuItem(idx as i32));
        }
    });
    ui.on_menu_dismissed({
        let tx = tx.clone();
        move || {
            let _ = tx.send(UiCmd::MenuDismiss);
        }
    });
    ui.on_expanded_clicked({
        let local = local.clone();
        let tx = tx.clone();
        let panel_hl = panel_hl.clone();
        move |idx| {
            if let Some(list) = local.borrow().as_ref() {
                (list.pick)(list.session, list.revision, idx);
                return;
            }
            panel_hl.set(idx as i32);
            let _ = tx.send(UiCmd::SelectHL);
        }
    });

    // 点击选词：收起态走 BarSelect（横条跨页换算在命令处理器里统一做），
    // 展开态走 SelectHL（面板快照 + 同音词路径）
    ui.on_candidate_clicked({
        let local = local.clone();
        let expanded = expanded.clone();
        let panel_hl = panel_hl.clone();
        let tx = tx.clone();
        move |idx| {
            if let Some(list) = local.borrow().as_ref() {
                (list.pick)(list.session, list.revision, idx);
                return;
            }
            if expanded.get() {
                panel_hl.set(idx as i32);
                let _ = tx.send(UiCmd::SelectHL);
            } else {
                let _ = tx.send(UiCmd::BarSelect(idx as usize));
            }
        }
    });

    // ==================== 设置窗口回调（UI 线程内直执行） ====================
    // 模式：写 patch → redeploy（阻塞 1-2s，可接受）→ 重载状态 → 刷新页面
    sui.on_nav_clicked({
        let sui = sui.clone();
        let sstate = sstate.clone();
        move |p| {
            if let Some(st) = sstate.borrow().as_ref() {
                settings_apply_page(&sui, st, p);
            }
        }
    });
    sui.on_row_clicked({
        let sui = sui.clone();
        let sstate = sstate.clone();
        let tx = tx.clone();
        move |r| {
            let Some(st) = sstate.borrow().as_ref().map(|s| s.clone()) else { return };
            let page = sui.get_page();
            let Ok(engine) = engine() else { return };
            let _guard = OP_LOCK.lock_unpoisoned();
            let settings = Settings::new(&engine);
            let mut changed = false;
            let mut notice: Option<String> = None;
            match page {
                0 => {
                    if let Some((id, _)) = st.schemas.get(r as usize) {
                        let mut ids: Vec<String> =
                            st.schemas.iter().map(|(i, _)| i.clone()).collect();
                        let id = id.clone();
                        ids.retain(|x| *x != id);
                        ids.insert(0, id);
                        changed = settings.set_schema_list(&ids).is_ok();
                    }
                }
                1 => {
                    // 页2（外观）行由专属块处理，行点击不再切预设配色
                }
                2 => {
                    let (si, pu, fu) = (st.simp, st.punct, st.full);
                    let (si, pu, fu) = match r {
                        0 => ((si + 1) % SIMP_PRESETS.len(), pu, fu),
                        1 => (si, (pu + 1) % PUNCT_PRESETS.len(), fu),
                        _ => (si, pu, (fu + 1) % FULL_PRESETS.len()),
                    };
                    changed = settings.set_bindings(build_bindings(si, pu, fu)).is_ok();
                }
                // 页5 的启停走行内胶囊（pack_toggled），整行点击不切换
                _ => {}
            }
            if changed {
                engine.redeploy();
                let ns = load_settings_state(&engine, &settings, None);
                *sstate.borrow_mut() = Some(ns);
                if let Some(ns) = sstate.borrow().as_ref() {
                    settings_apply_page(&sui, ns, page);
                }
                // 会话已重建：候选窗回初始态
                let _ = tx.send(UiCmd::Hide);
            }
            if let Some(m) = notice {
                show_notice(&sui, &m);
            }
        }
    });
    // —— 词库：行内胶囊切换启用/停用 ——
    sui.on_pack_toggled({
        let sui = sui.clone();
        let sstate = sstate.clone();
        let tx = tx.clone();
        move |r| {
            let Some(st) = sstate.borrow().as_ref().map(|s| s.clone()) else { return };
            let Ok(engine) = engine() else { return };
            let _guard = OP_LOCK.lock_unpoisoned();
            let settings = Settings::new(&engine);
            let Some(pack) = st.packs.get(r as usize) else { return };
            let on = !pack.enabled;
            let name = pack.name.clone();
            match crate::dict_pack::set_enabled(
                settings.user_dir(),
                engine.shared_data_dir(),
                &name,
                on,
            ) {
                Ok(true) => {
                    engine.redeploy();
                    let ns = load_settings_state(&engine, &settings, None);
                    *sstate.borrow_mut() = Some(ns);
                    if let Some(ns) = sstate.borrow().as_ref() {
                        settings_apply_page(&sui, ns, page_id::DICT);
                    }
                    let _ = tx.send(UiCmd::Hide);
                    show_notice(&sui, &format!("{name} 已{}", if on { "启用" } else { "停用" }));
                }
                Ok(false) => {}
                Err(e) => show_notice(&sui, &format!("切换失败：{e}")),
            }
        }
    });

    // —— 自定义配色：点行开取色器 / 点色块即生效 ——
    // 不走 redeploy（配色只喂 Slint 属性，librime 不参与），故不杀会话、
    // 不 Hide 候选窗；写 patch 成功即推属性 + 重绘。
    sui.on_color_row_clicked({
        let sui = sui.clone();
        let sstate = sstate.clone();
        move |idx| {
            let Some(st) = sstate.borrow().as_ref().map(|s| s.clone()) else { return };
            let mut ns = st;
            // idx = -1 是面板上的 ×（收起）
            if idx < 0 {
                ns.picker_open = false;
            } else {
                let i = idx as usize;
                if i >= COLOR_KEYS.len() {
                    return;
                }
                ns.picker_open = true;
                ns.picker_target = i;
            }
            *sstate.borrow_mut() = Some(ns.clone());
            settings_apply_page(&sui, &ns, sui.get_page());
        }
    });
    // HSV 拖拽取色：写 patch + 推属性。
    // 色相变 → SV 方块整块重算（280 格，拖动时每帧都做也够快）。
    sui.on_pick_hsv({
        let sui = sui.clone();
        let sstate = sstate.clone();
        let ui = ui.clone();
        let tx = tx.clone();
        move |h, s, v| {
            let Ok(engine) = engine() else { return };
            let _guard = OP_LOCK.lock_unpoisoned();
            let settings = Settings::new(&engine);
            let Some(st) = sstate.borrow().as_ref().map(|s| s.clone()) else { return };
            let t = st.picker_target.min(COLOR_KEYS.len() - 1);
            let hex = hex_of(h, s, v);
            if settings.set_custom_color(COLOR_KEYS[t], &hex).is_err() {
                return;
            }
            let mut ns = st;
            ns.colors[t] = hex;
            *sstate.borrow_mut() = Some(ns.clone());
            apply_theme_colors(&ui, &ns.colors);
            // 面板自身的 HSV 状态：SV 方块跟色相走，预览块跟指针走
            sui.set_pick_h(h);
            sui.set_pick_s(s);
            sui.set_pick_v(v);
            sui.set_sv_grid(Rc::new(VecModel::from(sv_grid_colors(h))).into());
            sui.set_pick_preview(hsv_color(h, s / 100.0, v / 100.0));
            sui.set_pick_preview_hex(hex_of(h, s, v).into());
            sui.set_picker_is_transparent(false);
            sui.set_color_vals(Rc::new(VecModel::from(
                ns.colors.iter().map(|c| theme_color(c)).collect::<Vec<_>>(),
            ))
            .into());
            // 候选窗需要重绘才能看到新配色
            let _ = tx.send(UiCmd::Hide);
        }
    });
    sui.on_pick_transparent({
        let sui = sui.clone();
        let sstate = sstate.clone();
        let ui = ui.clone();
        let tx = tx.clone();
        move || {
            let Ok(engine) = engine() else { return };
            let _guard = OP_LOCK.lock_unpoisoned();
            let settings = Settings::new(&engine);
            let Some(st) = sstate.borrow().as_ref().map(|s| s.clone()) else { return };
            let t = st.picker_target.min(COLOR_KEYS.len() - 1);
            // 「不填充」；仅选中背景允许
            if !COLOR_ALLOW_TRANSPARENT[t] {
                return;
            }
            if settings
                .set_custom_color(COLOR_KEYS[t], TRANSPARENT_MARK)
                .is_err()
            {
                return;
            }
            let mut ns = st;
            ns.colors[t] = TRANSPARENT_MARK.to_string();
            *sstate.borrow_mut() = Some(ns.clone());
            apply_theme_colors(&ui, &ns.colors);
            sui.set_picker_is_transparent(true);
            sui.set_pick_preview_hex(TRANSPARENT_MARK.into());
            sui.set_color_vals(Rc::new(VecModel::from(
                ns.colors.iter().map(|c| theme_color(c)).collect::<Vec<_>>(),
            ))
            .into());
            let _ = tx.send(UiCmd::Hide);
        }
    });
    sui.on_toggle_clicked({
        let sui = sui.clone();
        let sstate = sstate.clone();
        let current = current.clone();
        let tx = tx.clone();
        move |tag| {
            ui_log(&format!("toggle_clicked: tag={tag}"));
            let Ok(engine) = engine() else {
                ui_log("toggle_clicked: engine() 不可用");
                return;
            };
            let _guard = OP_LOCK.lock_unpoisoned();
            let settings = Settings::new(&engine);
            let Some(st) = sstate.borrow().as_ref().map(|s| s.clone()) else {
                ui_log("toggle_clicked: sstate 为空");
                return;
            };
            match tag.as_str() {
                "inline" => {
                    match settings.set_inline_preedit(!st.inline) {
                        Ok(()) => {
                            ui_log("toggle_clicked: inline 写入成功");
                            // 同上：样式开关不走 redeploy、不重读部署缓存
                            let mut ns = st.clone();
                            ns.inline = !st.inline;
                            *sstate.borrow_mut() = Some(ns.clone());
                            settings_apply_page(&sui, &ns, sui.get_page());
                            let _ = tx.send(UiCmd::Hide);
                        }
                        Err(e) => ui_log(&format!("toggle_clicked: inline 写入失败: {e}")),
                    }
                }
                "punct" => {
                    // 会话内即时生效（librime 自行持久化开关状态）
                    if let Some(sid) = *current.borrow() {
                        if engine.set_option(sid, "ascii_punct", !st.ascii_punct).is_ok() {
                            let on = engine.get_option(sid, "ascii_punct").unwrap_or(false);
                            sui.set_ascii_punct(on);
                            let mut ns = sstate.borrow().as_ref().map(|s| s.clone());
                            if let Some(ref mut ns) = ns {
                                ns.ascii_punct = on;
                            }
                            *sstate.borrow_mut() = ns;
                        }
                    }
                }
                "english" | "emoji" | "typo" => {
                    // core 功能位：只进 heng_options.yaml 的 heng/ 前缀，不灌 librime；
                    // 改完下一次按键即生效。
                    let (key, cur) = match tag.as_str() {
                        "english" => (
                            crate::global::FEATURE_ENGLISH_PRIORITY,
                            crate::global::feature_enabled(
                                crate::global::FEATURE_ENGLISH_PRIORITY,
                            ),
                        ),
                        "emoji" => (
                            crate::global::FEATURE_EMOJI_CANDIDATES,
                            crate::global::feature_enabled(
                                crate::global::FEATURE_EMOJI_CANDIDATES,
                            ),
                        ),
                        _ => (
                            crate::global::FEATURE_TYPO_CORRECTION,
                            crate::global::feature_enabled(
                                crate::global::FEATURE_TYPO_CORRECTION,
                            ),
                        ),
                    };
                    let on = !cur;
                    crate::global::record_option_change(&engine, key, on);
                    match tag.as_str() {
                        "english" => sui.set_english_priority(on),
                        "emoji" => sui.set_emoji_candidates(on),
                        _ => sui.set_typo_correction(on),
                    }
                    ui_log(&format!("toggle_clicked: {key}={on}"));
                }
                "sync" => {
                    // 未登录时不给开（没有令牌，timer 起了也只能空转）
                    if !st.sync.configured {
                        show_notice(
                            &sui,
                            "尚未登录：heng-cli sync login <服务器地址> <用户名>",
                        );
                        return;
                    }
                    match crate::sync::set_enabled(!st.sync.enabled) {
                        Ok(()) => {
                            let snap = crate::sync::status_snapshot();
                            if let Some(ref mut ns) = sstate.borrow_mut().as_mut() {
                                ns.sync = snap.clone();
                            }
                            sync_apply_status(&sui, &snap);
                        }
                        Err(e) => show_notice(&sui, &format!("同步开关失败: {e}")),
                    }
                }
                _ => {}
            }
        }
    });
    sui.on_scale_clicked({
        let sui = sui.clone();
        let sstate = sstate.clone();
        let ui_c = ui.clone();
        let tx_c = tx.clone();
        move |ratio: f32| {
            ui_log(&format!("scale_clicked: ratio={ratio}"));
            let Ok(engine) = engine() else {
                ui_log("scale_clicked: engine() 不可用");
                return;
            };
            let _guard = OP_LOCK.lock_unpoisoned();
            let settings = Settings::new(&engine);
            let Some(st) = sstate.borrow().as_ref().map(|s| s.clone()) else {
                ui_log("scale_clicked: sstate 为空");
                return;
            };
            // 点击位置 → 7 档刻度（0-6），字号 = 14 + 档位（默认 16 = 第 3 档）
            let level = ((ratio * 6.0) + 0.5).floor().clamp(0.0, 6.0) as i32;
            let n = 14 + level;
            if n == st.font {
                ui_log(&format!("scale_clicked: 字号未变 n={n}"));
            } else if let Err(e) = settings.set_font_point_size(n as i64) {
                ui_log(&format!("scale_clicked: 写入失败: {e}"));
            } else {
                ui_log(&format!("scale_clicked: 写入成功 n={n}"));
                // 样式改动不走 redeploy（会作废活动会话）；字号实时应用到
                // 候选窗与字母区，容器尺寸（格高/条高/字母区高）一起缩放
                ui_c.set_cand_font(n);
                let k = n as f32 / 14.0;
                ui_c.set_font_scale(k);
                let sc = ui_scale();
                MSW.with(|w| {
                    w.set_size(PhysicalSize {
                        width: (lay_panel_w() as f32 * sc).round() as u32,
                        height: ((lay_bar_h() as f32) * sc).round() as u32,
                    })
                });
                let mut ns = st.clone();
                ns.font = n;
                *sstate.borrow_mut() = Some(ns.clone());
                settings_apply_page(&sui, &ns, sui.get_page());
                // 收起当前条：下一次按键以新尺寸重新布局绘制
                let _ = tx_c.send(UiCmd::Hide);
            }
        }
    });
    sui.on_action_clicked({
        let sui = sui.clone();
        let sstate = sstate.clone();
        move |tag| {
            let Ok(engine) = engine() else { return };
            let settings = Settings::new(&engine);
            match tag.as_str() {
                "redeploy" => {
                    let _guard = OP_LOCK.lock_unpoisoned();
                    engine.redeploy();
                    let ns = load_settings_state(&engine, &settings, None);
                    *sstate.borrow_mut() = Some(ns);
                    if let Some(ns) = sstate.borrow().as_ref() {
                        settings_apply_page(&sui, ns, sui.get_page());
                    }
                }
                "open-user" => open_in_explorer(settings.user_dir()),
                // 词库页「导入词库」：扫用户目录下的 .scel/.qcel，转成 dict.yaml 并启用
                "import-dict" => {
                    ui_log("action import-dict");
                    // 先请外壳弹文件选择器；外壳不支持时退回「扫描用户目录」。
                    // 交给外壳弹文件选择器（macOS 上做成设置窗的 sheet，
                    // 天然在父窗口之上；外壳没注册时退回扫描用户目录）
                    if fire_service(SERVICE_PICK_DICT) {
                        return;
                    }
                    let _guard = OP_LOCK.lock_unpoisoned();
                    match crate::dict_pack::import_scels(
                        settings.user_dir(),
                        engine.shared_data_dir(),
                    ) {
                        Ok(v) if !v.is_empty() => {
                            engine.redeploy();
                            let ns = load_settings_state(&engine, &settings, None);
                            *sstate.borrow_mut() = Some(ns);
                            if let Some(ns) = sstate.borrow().as_ref() {
                                settings_apply_page(&sui, ns, page_id::DICT);
                            }
                            let names: Vec<String> = v
                                .iter()
                                .map(|r| {
                                    if r.skipped {
                                        format!("{}（已存在，跳过）", r.name)
                                    } else {
                                        format!("{}（{} 条）", r.name, r.entries)
                                    }
                                })
                                .collect();
                            show_notice(
                                &sui,
                                &format!("已导入 {} 个词库：{}", v.len(), names.join("、")),
                            );
                        }
                        Ok(_) => {
                            // 没有可导入的文件：把用户目录打开，引导放文件后重试
                            open_in_explorer(settings.user_dir());
                            show_notice(
                                &sui,
                                "把 .scel / .qcel 文件放进弹出的目录，再点一次「导入词库」",
                            );
                        }
                        Err(e) => show_notice(&sui, &format!("导入失败：{e}")),
                    }
                }
                // 日志目录 = %TEMP%\rime.weasel（见 log_dir() 处的说明）
                "open-log" => open_in_explorer(&log_dir()),
                // 程序目录 = WeaselServer.exe 同级。外壳未注册服务回调时，
                // core 只能靠自己的可执行文件位置猜 —— 那不是程序目录，
                // 故静默失败并在页头提示
                "open-install" => {
                    if !fire_service(SERVICE_OPEN_INSTALL) {
                        show_notice(&sui, "无法定位程序目录：请从语言栏菜单打开");
                    }
                }
                // —— 服务页：进程级动作一律抛给外壳（core 是宿主加载的 DLL，
                // 自己重启/退出没有意义）——
                "restart-service" => {
                    if !fire_service(SERVICE_RESTART) {
                        show_notice(&sui, "重启服务需要外壳支持");
                    }
                }
                "quit-service" => {
                    if !fire_service(SERVICE_QUIT) {
                        show_notice(&sui, "退出服务需要外壳支持");
                    }
                }
                // 词典管理 = 词库页（本页按钮的等价入口，跳过去即可）
                "dict" => {
                    sui.set_page(PAGE_DICT);
                    if let Some(cur) = sstate.borrow().as_ref() {
                        settings_apply_page(&sui, cur, PAGE_DICT);
                    }
                }
                "backup" => {
                    let secs = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    let dst = settings.user_dir().join(format!("backup-userdb-{secs}"));
                    let _ = std::fs::create_dir_all(&dst);
                    if let Ok(rd) = std::fs::read_dir(settings.user_dir()) {
                        for e in rd.flatten() {
                            let name = e.file_name().to_string_lossy().into_owned();
                            if name.ends_with(".userdb") {
                                let _ = copy_dir(&e.path(), &dst.join(&name));
                            }
                        }
                    }
                }
                // —— 同步页：立即同步只唤醒 timer 线程（网络 IO 不占 UI 线程），
                //    状态由主循环轮询自动刷；退出登录即清令牌 + 停用 ——
                "sync-now" => {
                    if crate::sync::request_sync_now() {
                        show_notice(&sui, "已触发同步，状态自动刷新");
                    } else {
                        show_notice(&sui, "同步未配置或已停用");
                    }
                }
                "sync-logout" => {
                    match crate::sync::logout() {
                        Ok(()) => {
                            let snap = crate::sync::status_snapshot();
                            if let Some(ref mut ns) = sstate.borrow_mut().as_mut() {
                                ns.sync = snap.clone();
                            }
                            sync_apply_status(&sui, &snap);
                            show_notice(&sui, "已退出登录");
                        }
                        Err(e) => show_notice(&sui, &format!("退出登录失败: {e}")),
                    }
                }
                _ => {}
            }
        }
    });
    sui.on_close_clicked({
        let tx = tx.clone();
        move || {
            let _ = tx.send(UiCmd::SettingsHide);
        }
    });

    let vkbd = VkbdState::new(vui.clone(), msw5.clone());

    // 截图覆盖窗（第 6 个组件实例 → MSW6）
    let msw6 = MSW6.with(|w| w.clone());
    let sui_shot = Rc::new(ShotOverlay::new().expect("heng-ui: 截图覆盖窗组件创建失败"));
    let shot = Rc::new(ShotState::new(sui_shot.clone(), msw6.clone()));
    {
        let shot = shot.clone();
        sui_shot.on_ptr_down(move |x, y, _btn| shot.pointer_down(x, y));
    }
    {
        let shot = shot.clone();
        sui_shot.on_ptr_move(move |x, y| shot.pointer_move(x, y));
    }
    {
        let shot = shot.clone();
        sui_shot.on_ptr_up(move |x, y| shot.pointer_up(x, y));
    }
    {
        let tx = tx.clone();
        sui_shot.on_confirm(move || {
            let _ = tx.send(UiCmd::ShotConfirm);
        });
    }
    {
        let tx = tx.clone();
        sui_shot.on_cancel(move || {
            let _ = tx.send(UiCmd::ShotCancel);
        });
    }
    {
        let tx = tx.clone();
        sui_shot.on_save_folder(move || {
            let _ = tx.send(UiCmd::ShotSaveFolder);
        });
    }
    {
        let shot = shot.clone();
        let tx = tx.clone();
        {
            let shot = shot.clone();
            sui_shot.on_sb_click(move |i| shot.sb_click(i));
        }
        {
            let shot = shot.clone();
            sui_shot.on_sb_slider(move |which, ratio| shot.sb_slider(which, ratio));
        }
        {
            let shot = shot.clone();
            sui_shot.on_palette_pick(move |i| shot.palette_pick(i));
        }
        {
            let shot = shot.clone();
            sui_shot.on_custom_sv(move |s, v| shot.custom_sv(s, v));
        }
        {
            let shot = shot.clone();
            sui_shot.on_custom_hue(move |r| shot.custom_hue(r));
        }
        {
            let s1 = shot.clone();
            sui_shot.on_size_click(move || s1.size_edit_begin());
            let s2 = shot.clone();
            sui_shot.on_se_pick_field(move |i| {
                s2.size_field.set(i);
                s2.sync_size_edit();
                s2.msw.window().request_redraw();
            });
            let s3 = shot.clone();
            sui_shot.on_se_confirm(move || {
                s3.size_edit_apply();
                s3.msw.window().request_redraw();
            });
            let s4 = shot.clone();
            sui_shot.on_radius_click(move |t| s4.apply_radius_ratio(t));
            let s5 = shot.clone();
            sui_shot.on_ocr_btn(move |i| s5.ocr_button(i));
            sui_shot.on_panel_drag(move || {
                let _ = send_cmd(UiCmd::OcrDrag);
            });
        }
        sui_shot.on_tool_clicked(move |i| {
            match i {
            0..=4 => shot.set_tool(i),
            5 => shot.undo(),
            6 => {
                let _ = tx.send(UiCmd::OcrBegin);
            }
            7 => {
                let _ = tx.send(UiCmd::ShotCancel);
            }
            8 => {
                let _ = tx.send(UiCmd::ShotSaveFolder);
            }
            _ => {
                let _ = tx.send(UiCmd::ShotConfirm);
            }
            }
        });
    }

    // 空闲时把「等下一条命令」交给 channel 阻塞（见循环末尾），
    // 这样窗口全隐藏时不必每 8ms 醒一次。
    let mut pending_cmd: Option<UiCmd> = None;
    // 斗图搜索框光标闪烁：自己驱动，不依赖 Slint Timer（软件渲染 + 自定义
    // 平台下 Timer 不一定触发，之前就表现成「光标一直不闪」）
    let mut search_caret_at = std::time::Instant::now();
    loop {
        // 0. 动画/定时器心跳：自定义平台必须显式驱动，否则所有 animate
        //    （设置页开关白点等）永远停在初始值
        slint::platform::update_timers_and_animations();
        if eui.get_search_focus() {
            let now = std::time::Instant::now();
            if now.duration_since(search_caret_at) >= Duration::from_millis(500) {
                search_caret_at = now;
                eui.set_search_caret(!eui.get_search_caret());
            }
        } else {
            search_caret_at = std::time::Instant::now();
        }
        // 1. 命令（连打合并：队列中连续积压多条 UiCmd::Sync 时跳过过时中间帧，直接渲染最新状态）
        let mut cmd_opt = pending_cmd.take();
        loop {
            let mut cmd = match cmd_opt.take() {
                Some(c) => c,
                None => match rx.try_recv() {
                    Ok(c) => c,
                    Err(_) => break,
                },
            };
            if matches!(cmd, UiCmd::Sync { .. }) {
                loop {
                    match rx.try_recv() {
                        Ok(next @ UiCmd::Sync { .. }) => cmd = next,
                        Ok(other) => {
                            cmd_opt = Some(other);
                            break;
                        }
                        Err(_) => break,
                    }
                }
            }
            match cmd {
                UiCmd::LocalKey { session, revision, key, reply } => {
                    let list = local.borrow();
                    let Some(list) = list.as_ref().filter(|l| {
                        l.session == session && l.revision == revision && *visible.borrow()
                    }) else {
                        if let Some(tx) = reply {
                            let _ = tx.send(-1);
                        }
                        continue;
                    };
                    let hl = panel_hl.get().max(0);
                    if let Some(tx) = reply {
                        let out = if !menu_open.get() && (hl as usize) < list.titles.len() {
                            hl
                        } else {
                            -1
                        };
                        let _ = tx.send(out);
                        continue;
                    }
                    // 与普通候选复用同一套几何、展开、逐行移动和高亮命令。
                    let vertical = UI_BAR_VERTICAL.load(Ordering::Relaxed);
                    let last = UI_BAR_COUNT.load(Ordering::Relaxed) - 1;
                    cmd_opt = match key {
                        _ if menu_open.get() => Some(UiCmd::MenuClose),
                        0xff52 if expanded.get() => Some(UiCmd::RowMove(-1)),
                        0xff54 if expanded.get() => Some(UiCmd::RowMove(1)),
                        0xff55 if expanded.get() => Some(UiCmd::MoveHL(-PANEL_VISIBLE_ROWS)),
                        0xff56 if expanded.get() => Some(UiCmd::MoveHL(PANEL_VISIBLE_ROWS)),
                        0xff55 => Some(UiCmd::MoveHL(-hl)),
                        0xff56 => Some(UiCmd::ToggleExpand),
                        0xff53 if !expanded.get() && (vertical || hl >= last) => Some(UiCmd::ToggleExpand),
                        0xff54 if !vertical || hl >= last => Some(UiCmd::ToggleExpand),
                        0xff51 | 0xff52 => Some(UiCmd::MoveHL(-1)),
                        0xff53 | 0xff54 => Some(UiCmd::MoveHL(1)),
                        _ => None,
                    };
                }
                UiCmd::Sync { rime_id, x, y, top, local: next } => {
                    let changed_list = local.borrow().as_ref().map(|l| (l.session, l.revision))
                        != next.as_ref().map(|l| (l.session, l.revision));
                    if changed_list {
                        panel_hl.set(0);
                        bar_items.borrow_mut().clear();
                        *panel.borrow_mut() = None;
                        ui.set_all_cells(ModelRc::default());
                    }
                    let has_local = next.is_some();
                    *local.borrow_mut() = next;
                    // 气泡显示期间来了输入 → 立即退出气泡态，走正常候选渲染
                    if hint_mode.get() != 0 {
                        hint_mode.set(0);
                        ui.set_hint(0);
                        ui.set_hint_only(false);
                        hint_deadline.set(None);
                    }
                    *current.borrow_mut() = Some(rime_id);
                    let Ok(engine) = engine() else { continue };
                    // 软键盘键帽的中英标签以 rime 的 ascii_mode 为准：Shift 单击、
                    // 物理 Shift 键、外壳菜单都会改它，本地标记只是显示态。
                    {
                        let on = {
                            let _g = crate::global::OP_LOCK.lock_unpoisoned();
                            engine.get_option(rime_id, "ascii_mode").unwrap_or(false)
                        };
                        if on != vkbd.ascii.get() {
                            vkbd.ascii.set(on);
                            vkbd.refresh();
                        }
                    }
                    let snapshot = {
                        let _guard = OP_LOCK.lock_unpoisoned();
                        engine.get_context(rime_id)
                    };
                    if let Ok(snapshot) = snapshot {
                        last_x.set(x);
                        last_y.set(y);
                        // 行顶合法范围：[y-400, y]（行高 ≤400px；防外壳传脏值）
                        last_caret_top.set(top.clamp(y - 400, y));
                        // 输入串变化才收起面板（↓/↑ 导航不改 preedit，面板保持）
                        let input_changed = changed_list || *last_preedit.borrow() != snapshot.preedit;
                        *last_preedit.borrow_mut() = snapshot.preedit.clone();
                        let caret_changed = last_cursor.get() != snapshot.cursor_pos;
                        last_cursor.set(snapshot.cursor_pos);
                        // 只有「既无候选又无组合串」才藏窗。
                        // 拼音输入存在合法的「有组合串、无候选」中间态（某些字母
                        // 前缀匹配不到任何词），此时上游 Squirrel/weasel 保留窗口、
                        // 只显示字母区。此前一律按 candidates.is_empty() 藏窗
                        // → 窗口连字母区一起闪没，打下一个字母才回来，
                        // 就是「打某个字母时预览窗消失」的根因。
                        let composing = !snapshot.preedit.trim().is_empty();
                        let no_cand = !has_local && snapshot.candidates.is_empty();
                        if no_cand && !composing {
                            backend.set_mapped(0, false);
                            *visible.borrow_mut() = false;
                            expanded.set(false);
                            UI_EXPANDED.store(false, Ordering::Relaxed);
                            flip.set(false);
                        } else if !input_changed && !no_cand && *visible.borrow() {
                            // 视觉态保持，什么都不做：
                            // - 展开面板：内容 = 展开瞬间快照（导航键不碰 rime）
                            // - 收起横条：高亮是视觉态（bar_items + panel_hl），
                            //   ←→/空格/数字键被 core 拦截后外壳仍会 sync，
                            //   重建会把药丸打回 librime 高亮位置（选错词的根源）
                            // 两个必要条件：
                            // - no_cand：候选为空时必须重建，否则 UI_BAR_COUNT
                            //   残留旧值，ui_nav_key 的 bar_ready 会误判成
                            //   「横条已建立」，方向键被本地拦截却无格子可移动
                            // - visible：窗口可能已被 hidePalettes / 上屏等
                            //   路径 orderOut 过，此时 preedit 没变也不能什么都不做，
                            //   否则窗口再也回不来
                            //
                            // 例外：拼音光标在音节内挪动时 preedit 不变，但字母区的
                            // 光标竖线要跟着走。这种情况只更新光标前缀重绘一帧，
                            // 不重建候选格子（重建会把本地视觉高亮打回 rime 的值）。
                            if caret_changed && ui.get_show_letters() && panel.borrow().is_none() {
                                let display = crate::engine::display_preedit(&snapshot.preedit);
                                let n = (snapshot.cursor_pos.max(0) as usize)
                                    .min(display.chars().count());
                                ui.set_letters_prefix(display.chars().take(n).collect::<String>().into());
                                paint(
                                    &mut backend,
                                    bar_w_now(),
                                    bar_h_now(),
                                    last_x.get(),
                                    last_y.get(),
                                    false,
                                );
                            }
                        } else {
                            // 新输入 / 首次显示：重建横条/竖排列表
                            let _guard = OP_LOCK.lock_unpoisoned();
                            menu_open.set(false);
                            UI_MENU_OPEN.store(false, Ordering::Relaxed);
                            ui.set_menu_open(false);
                            set_bar_cells(
                                &ui,
                                &engine,
                                rime_id,
                                &snapshot,
                                local.borrow().as_ref(),
                                &bar_base,
                                &bar_items,
                                &panel_hl,
                                &bar_dim,
                            );
                            ui.set_expanded(false);
                            expanded.set(false);
                            UI_EXPANDED.store(false, Ordering::Relaxed);
                            flip.set(false);
                            *panel.borrow_mut() = None;
                            paint(&mut backend, bar_w_now(), bar_h_now(), x, y, true);
                        }
                    }
                }
                UiCmd::Hide => {
                    if local.borrow_mut().take().is_some() {
                        bar_items.borrow_mut().clear();
                        *panel.borrow_mut() = None;
                        ui.set_all_cells(ModelRc::default());
                        ui.set_expanded(false);
                        expanded.set(false);
                        UI_EXPANDED.store(false, Ordering::Relaxed);
                        UI_BAR_COUNT.store(0, Ordering::Relaxed);
                        UI_HL.store(-1, Ordering::Relaxed);
                        flip.set(false);
                    }
                    backend.set_mapped(0, false);
                            *visible.borrow_mut() = false;
                    hint_mode.set(0);
                    ui.set_hint(0);
                    ui.set_hint_only(false);
                    hint_deadline.set(None);
                }
                UiCmd::MenuItem(index) => {
                    if let Some(list) = local.borrow().as_ref() {
                        (list.pick)(list.session, list.revision, -1);
                    }
                    // ☰ 菜单项：点击后整个预览窗关闭（不回横条，打字才回）
                    menu_open.set(false);
                    UI_MENU_OPEN.store(false, Ordering::Relaxed);
                    ui.set_menu_open(false);
                    backend.set_mapped(0, false);
                            *visible.borrow_mut() = false;
                    if index == 2 {
                        // 设置：弹出设置窗口（独立窗）
                        let _ = tx.send(UiCmd::SettingsShow(1));
                    } else {
                        // 表情 / 符号：长驻工具窗。tab 0=最近 1=表情 2=符号，
                        // 菜单项 0/1 对应 1/2（「最近」通过 tab 栏或快捷键进入）
                        let pane: u8 = if index == 1 { 1 } else { 0 };
                        let _ = tx.send(UiCmd::PaneShow(pane));
                    }
                }
                UiCmd::MenuDismiss => {
                    if let Some(list) = local.borrow().as_ref() {
                        (list.pick)(list.session, list.revision, -1);
                    }
                    // 菜单空白处点击：整个预览窗关闭
                    menu_open.set(false);
                    UI_MENU_OPEN.store(false, Ordering::Relaxed);
                    ui.set_menu_open(false);
                    backend.set_mapped(0, false);
                            *visible.borrow_mut() = false;
                }
                UiCmd::SettingsShow(page) => {
                    ui_log(&format!("UI 线程收到 SettingsShow({page})"));
                    let Ok(engine) = engine() else {
                        ui_log("SettingsShow: engine() 不可用，跳过");
                        continue;
                    };
                    if !settings_visible.get() {
                        let st = {
                            let _guard = OP_LOCK.lock_unpoisoned();
                            let cur = *current.borrow();
                            load_settings_state(&engine, &Settings::new(&engine), cur)
                        };
                        *sstate.borrow_mut() = Some(st);
                        let (sw, sh) = screen_size();
                        // 尺寸按**显示这一刻**的 DPI 算，不复用启动时捕获的 scale：
                        // 用户可能在会话期间改过系统缩放，或把输入法跑在缩放不同的屏上。
                        // 候选窗尺寸由每次 Sync 的 paint 重算，无需在此处理。
                        let sc = ui_scale();
                        let w = (640.0 * sc).round() as u32;
                        let h = (480.0 * sc).round() as u32;
                        ui_log(&format!(
                            "SettingsShow: scale={sc} size={}x{} user_dir={}",
                            w,
                            h,
                            Settings::new(&engine).user_dir().display()
                        ));
                        backend.configure(1, (sw - w as i32) / 2, (sh - h as i32) / 2, w, h);
                        backend.set_mapped(1, true);
                        let _ = sui.show();
                        msw2.window().request_redraw();
                        settings_force_blit.set(true);
                        settings_visible.set(true);
                    }
                    if let Some(st) = sstate.borrow().as_ref() {
                        // 页号契约 = SET_NAV 下标，9 页（0-8）。原来写死 clamp(0, 5)，
                        // 会让第 6 页「关于」永远打不开。
                        let max_page = (SET_NAV.len() - 1) as i32;
                        settings_apply_page(&sui, st, page.clamp(0, max_page));
                    }
                }
                UiCmd::ThemeReload => {
                    if let Ok(eng) = engine() {
                        let sett = Settings::new(&eng);
                        let colors = read_theme_colors(&sett);
                        apply_theme_colors(&ui, &colors);
                        apply_theme_weights(&ui, &sett);
                        reload_layout_prefs(&sett);
                        // 字号一起重读：候选窗尺寸由字号推导，改完要重排
                        let f = sett
                            .get_path(crate::settings::PATCH_WEASEL, "style/font_point_size")
                            .and_then(|v| v.as_i64())
                            .map(|v| v.clamp(14, 20) as i32)
                            .unwrap_or(16);
                        ui.set_cand_font(f);
                        ui.set_font_scale(f as f32 / 14.0);
                        // 若候选窗正在显示，立刻按新主题/排布重绘一帧
                        if *visible.borrow() && !expanded.get() && !menu_open.get() {
                            if let Some(rime_id) = *current.borrow() {
                                let _guard = OP_LOCK.lock_unpoisoned();
                                if let Ok(snapshot) = eng.get_context(rime_id) {
                                    if local.borrow().is_some() || !snapshot.candidates.is_empty() {
                                        set_bar_cells(
                                            &ui,
                                            &eng,
                                            rime_id,
                                            &snapshot,
                                            local.borrow().as_ref(),
                                            &bar_base,
                                            &bar_items,
                                            &panel_hl,
                                            &bar_dim,
                                        );
                                        paint(
                                            &mut backend,
                                            bar_w_now(),
                                            bar_h_now(),
                                            last_x.get(),
                                            last_y.get(),
                                            false,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                UiCmd::SettingsReload(notice) => {
                    if settings_visible.get() {
                        if let Ok(engine) = engine() {
                            let st = {
                                let _guard = OP_LOCK.lock_unpoisoned();
                                let cur = *current.borrow();
                                load_settings_state(&engine, &Settings::new(&engine), cur)
                            };
                            *sstate.borrow_mut() = Some(st);
                            if let Some(st) = sstate.borrow().as_ref() {
                                settings_apply_page(&sui, st, sui.get_page());
                            }
                            if let Some(msg) = notice {
                                show_notice(&sui, &msg);
                            }
                        }
                    }
                }
                UiCmd::SettingsHide => {
                    if settings_visible.get() {
                        backend.set_mapped(1, false);
                        let _ = sui.hide();
                        settings_visible.set(false);
                    }
                }
                // ---- 工具窗口（长驻、手动关闭） ----
                UiCmd::PaneShow(p) => {
                    load_tools_data();
                    // 雪碧图在两窗都关时会释放；再打开时按需重载（约 10–30ms）
                    if emoji_sheet.borrow().is_none() {
                        if let Ok(eng) = engine() {
                            if let Some(dir) = eng.shared_data_dir() {
                                *emoji_sheet.borrow_mut() = emoji_sheet_rc(Some(dir));
                            }
                        }
                    }
                    let pane = &panes[(p as usize).min(1)];
                    let sheet = emoji_sheet.borrow();
                    pane.show(&mut backend, sheet.as_deref());
                }
                UiCmd::PaneHide(p) => {
                    let pane = &panes[(p as usize).min(1)];
                    pane.comp.set_tip_text(SharedString::from(""));
                    pane.hide(&mut backend);
                    // 关窗只放掉面板自己的引用；若候选贴图还在用，雪碧图由那边持有
                    // （两边共用同一份解码结果，不再各留一份 11.5MB）
                    if !panes[0].visible.get() && !panes[1].visible.get() {
                        *emoji_sheet.borrow_mut() = None;
                    }
                }
                UiCmd::PaneCat(p, cat) => {
                    let pane = &panes[(p as usize).min(1)];
                    let n = pane.cats_len().max(1);
                    pane.cat.set(cat.min(n - 1));
                    pane.row.set(0);
                    pane.scroll_px.set(0.0);
                    let sheet = emoji_sheet.borrow();
                    pane.refresh(sheet.as_deref());
                }
                UiCmd::PaneScroll(p, dy) => {
                    let pane = &panes[(p as usize).min(1)];
                    if pane.tab.get() == 1 {
                        // 斗图页不吃滚轮：翻页只走底栏「上一页 / 下一页」按钮
                    } else {
                        let sheet = emoji_sheet.borrow();
                        pane.scroll(dy, sheet.as_deref());
                    }
                }
                UiCmd::PaneTab(_p, tab) => {
                    panes[0].set_tab(tab);
                    if tab == 0 {
                        // 切回表情页：恢复 emoji 网格的区间文字（斗图模式改写过）
                        let sheet = emoji_sheet.borrow();
                        panes[0].refresh(sheet.as_deref());
                    }
                }
                UiCmd::PaneSearchClick(p) => {
                    panes[(p as usize).min(1)].search_click();
                }
                UiCmd::PaneSearchKey(p, sym) => {
                    panes[(p as usize).min(1)].search_key(sym);
                }
                UiCmd::PaneSearchQuery(p, text) => {
                    panes[(p as usize).min(1)].search_query(&text);
                }
                UiCmd::PaneSearchBlur(p) => {
                    panes[(p as usize).min(1)].search_blur();
                }
                UiCmd::PaneMeme(p, idx) => {
                    panes[(p as usize).min(1)].meme_click(idx);
                }
                UiCmd::MemePage(dir) => {
                    panes[0].page_meme(dir);
                }
                UiCmd::MemeResults(gen, items, total, err, append) => {
                    panes[0].apply_results(gen, items, total, err, append);
                }
                UiCmd::MemeThumbs(gen, batch) => {
                    panes[0].apply_thumbs(gen, batch);
                }
                UiCmd::MemeCopied(gen, err) => {
                    panes[0].apply_copied(gen, err);
                }
                UiCmd::MemeCopiedClear(gen) => {
                    panes[0].clear_copied_note(gen);
                }
                UiCmd::PaneCell(p, cell) => {
                    let pane = &panes[(p as usize).min(1)];
                    let Some(text) = pane.cell_text(cell) else { continue };
                    if text.is_empty() {
                        continue;
                    }
                    {
                        let sheet = emoji_sheet.borrow();
                        pane.push_recent(&text, sheet.as_deref());
                    }
                    commit_tool_text(&text);
                }
                UiCmd::PaneCommon(p, i) => {
                    let pane = &panes[(p as usize).min(1)];
                    let Some(text) = pane.common_text(i) else { continue };
                    if text.is_empty() {
                        continue;
                    }
                    // 常用行里点选只上屏，不重排：原本就在常用里的东西
                    // 再被顶到第一个会让列表随手一点就整体错位。
                    // 只有网格（非常用区）点选才写进「最近使用」。
                    commit_tool_text(&text);
                }
                UiCmd::VkbdShow => {
                    let t0 = std::time::Instant::now();
                    let queued = now_ms().saturating_sub(
                        VKBD_OPEN_AT.load(std::sync::atomic::Ordering::Relaxed),
                    );
                    // 中英标签必须跟 rime 的真实状态对齐：窗口长驻，上一次关窗时
                    // 的显示态可能早就与当前会话不符（切过 app、按过 Shift）。
                    if let (Some(rid), Ok(eng)) = (*current.borrow(), engine()) {
                        let on = eng.get_option(rid, "ascii_mode").unwrap_or(false);
                        if on != vkbd.ascii.get() {
                            vkbd.ascii.set(on);
                            vkbd.refresh();
                        }
                    }
                    vkbd.show(&mut backend);
                    ui_log(&format!(
                        "vkbd: show 完成 queue={queued}ms inner={:?}",
                        t0.elapsed()
                    ));
                }
                UiCmd::VkbdHide => {
                    vkbd.hide(&mut backend);
                }
                UiCmd::VkbdDrag => {
                    backend.begin_drag(VkbdState::WIN);
                }
                UiCmd::ShotBegin(path) => {
                    shot.show(&mut backend, &path);
                }
                UiCmd::ShotConfirm => {
                    if let Some(tmp) = shot.confirm() {
                        shot.hide(&mut backend);
                        crate::capi::fire_shot_done(&tmp, 0);
                    }
                }
                UiCmd::ShotSaveFolder => {
                    if let Some(tmp) = shot.confirm() {
                        shot.hide(&mut backend);
                        crate::capi::fire_shot_done(&tmp, 1);
                    }
                }
                UiCmd::ShotCancel => {
                    shot.hide(&mut backend);
                }
                UiCmd::ShotEditKey(code) => {
                    shot.size_edit_feed(code);
                }
                UiCmd::ShotKeyboard(on) => {
                    backend.shot_key_window(on);
                }
                UiCmd::OcrResult(json, err) => {
                    shot.ocr_finish(json, err);
                }
                UiCmd::OcrBegin => {
                    shot.ocr_begin(&mut backend);
                }
                UiCmd::OcrDrag => {
                    backend.begin_drag(ShotState::WIN);
                }
                UiCmd::VkbdKey(ks, _mask) => {
                    // 修饰键只改状态（Shift/Caps/Ctrl/Alt/Win），普通键才送出
                    let Some((ks, mask)) = vkbd.press(ks) else {
                        continue;
                    };
                    let active = ACTIVE_SESSION.load(std::sync::atomic::Ordering::Relaxed);
                    let handle = if active != 0 && crate::global::SESSIONS.rime_id(active).is_some() {
                        Some(active)
                    } else {
                        (*current.borrow())
                            .and_then(|rid| crate::global::SESSIONS.handle_of(rid))
                            .or_else(|| crate::global::SESSIONS.last_handle())
                    };
                    // 中英切换改的是会话的 ascii_mode，不是一次按键：软键盘与宿主
                    // 之间没有回执，送 Shift 单击后要等宿主处理完、外壳再 sync 回来
                    // 才能知道新状态，中间这段键帽与标点显示都是旧的。这里直接翻
                    // 会话选项并按传播策略广播，键帽当场跟着变。
                    if ks == -8 {
                        // 取值以会话为准而不是翻本地标记：窗口长驻，本地标记可能
                        // 还停在旧状态（新起的 UI 线程默认 false，可 rime 侧已经是
                        // ascii_mode=true），照本地翻会「点了中文反而变英文」。
                        let cur = handle
                            .map(|h| {
                                crate::capi::heng_get_option(
                                    h,
                                    b"ascii_mode\0".as_ptr() as *const _,
                                ) > 0
                            })
                            .unwrap_or_else(|| vkbd.ascii.get());
                        let want = !cur;
                        let applied = handle.is_some_and(|h| {
                            crate::capi::heng_set_option(
                                h,
                                b"ascii_mode\0".as_ptr() as *const _,
                                if want { 1 } else { 0 },
                            ) != 0
                        });
                        vkbd.ascii.set(want);
                        vkbd.refresh();
                        ui_log(&format!(
                            "vkbd: 中英切换 ascii={want} 会话{}",
                            if applied { "已同步" } else { "缺失（只改显示）" }
                        ));
                        continue;
                    }
                    // 截屏（-6）必须交给外壳：Linux 走 xdg-desktop-portal、macOS 走
                    // 自绘覆盖窗、Windows 走同进程消息窗，core 自己不做截图。
                    // 不能当纯内部命令吞掉。
                    if ks == -6 {
                        #[cfg(target_os = "windows")]
                        win_backend::post_screenshot();
                        #[cfg(not(target_os = "windows"))]
                        let _ = crate::capi::shell_handle_key(handle.unwrap_or(0), ks, 0);
                        continue;
                    }
                    // 其余负数是 UI 内部命令（主题等），不进按键链
                    if ks < 0 {
                        // 截屏键投给同进程外壳的消息窗；其余负数命令只改键盘自身状态。
                        #[cfg(target_os = "windows")]
                        if ks == -6 {
                            win_backend::post_screenshot();
                            ui_log("vkbd: ks=-6 已转投外壳截图");
                        }
                        #[cfg(not(target_os = "windows"))]
                        ui_log(&format!("vkbd: ks={ks} 由外壳处理"));
                        continue;
                    }
                    ui_log(&format!("vkbd: 送出 ks={ks} mask={mask}"));
                    pass_soft_key(handle.unwrap_or(0), ks, mask);
                }
                UiCmd::ToggleExpand => {
                    if !*visible.borrow() {
                        continue;
                    }
                    let expanding = !expanded.get();
                    if expanding {
                        // 展开：真实候选（跨页）+ 首音节同音词填充。
                        // 面板内容 = 展开瞬间的快照，导航不碰 rime
                        let Some(rime_id) = *current.borrow() else { continue };
                        let Ok(engine) = engine() else { continue };
                        let source = local.borrow();
                        let (mut all, hl_global, snapshot) = if let Some(list) = source.as_ref() {
                            (list.titles.clone(), panel_hl.get(), None)
                        } else {
                            let _guard = OP_LOCK.lock_unpoisoned();
                            let r = engine.get_all_candidates(rime_id).unwrap_or_default();
                            let snap = engine.get_context(rime_id).ok();
                            let hl = snap.as_ref().map(|s| s.page_no * s.page_size + s.highlighted).unwrap_or(0);
                            (r.0, hl, snap)
                        };
                        if all.is_empty() {
                            continue;
                        }
                        let real_count = all.len();
                        if source.is_none() {
                            let homophones = collect_homophones(engine, rime_id, &all);
                            all.extend(homophones);
                        }
                        let total = all.len() as i32;
                        // 诊断日志（%TEMP%\heng-ui.log）：展开内容不足时定位
                        // 是真实候选收集少还是同音词没取到
                        panel_hl.set(hl_global.max(0));
                        let (cells, rows) = build_grid_cells(&all, hl_global);
                        let hl_y = cells.iter().find(|c| c.hl).map(|c| c.y).unwrap_or(0);
                        // 合成项（第 1 页里带 commit_text 的）→ 记下上屏文本。
                        // 面板 items 的前 N 项就是第 1 页的显示序列，和快照一一对应；
                        // 其后的翻页候选/同音词没有合成项。
                        let first_syn: Vec<Option<String>> = snapshot
                            .as_ref()
                            .map(|s| {
                                s.candidates
                                    .iter()
                                    .filter(|c| !c.text.is_empty())
                                    .map(|c| c.commit_text.clone())
                                    .collect()
                            })
                            .unwrap_or_default();
                        let syn: Vec<Option<String>> =
                            (0..all.len()).map(|i| first_syn.get(i).cloned().flatten()).collect();
                        *panel.borrow_mut() = Some(PanelSnap {
                            items: all,
                            real_count,
                            geo: cells
                                .iter()
                                .map(|c| (c.x, c.y, c.w))
                                .collect(),
                            syn,
                        });
                        ui.set_all_cells(ModelRc::new(VecModel::from(cells)));
                        // 滚动跟随：先置 -1 强制触发 changed（顺带把展开前残留的
                        // flick.content-y 归零），再写入真实高亮 y
                        ui.set_hl_y(-1);
                        ui.set_hl_y(hl_y);
                        ui.set_panel_width(lay_panel_w());
                        let content_h = lay_flow_top() + (rows - 1) * lay_row_h() + lay_cell_h() + lay_px(4.0);
                        let h_logical =
                            (lay_px(4.0) + PANEL_VISIBLE_ROWS * lay_row_h() + lay_px(4.0)).max(lay_bar_h());
                        ui.set_content_height(content_h);
                        ui.set_panel_height(h_logical);
                        last_panel_h.set((h_logical as f32 * scale).round() as u32);
                        // 展开方向：光标下方放不下 → 向上展开（微信同款，
                        // 面板底边贴输入行上方，整体悬在输入行上面）
                        let panel_h_phys = last_panel_h.get();
                        match work_area_at(last_x.get(), last_y.get()) {
                            Some((top, bottom)) if bottom > top && bottom > 0 => {
                                // 量纲对齐：bottom 与 panel_h_phys 是**设备像素**，
                                // last_y 的域随平台而变（见 caret_to_dev）。
                                let caret_y_phys = caret_to_dev(last_y.get(), scale);
                                if caret_y_phys + panel_h_phys as i32 + 8 > bottom {
                                    flip.set(true);
                                    flip_top.set(top);
                                } else {
                                    flip.set(false);
                                }
                            }
                            _ => flip.set(false),
                        }
                        ui.set_expanded(true);
                        UI_EXPANDED.store(true, Ordering::Relaxed);
                        menu_open.set(false);
                        UI_MENU_OPEN.store(false, Ordering::Relaxed);
                        ui.set_menu_open(false);
                        UI_HL.store(hl_global, Ordering::Relaxed);
                        UI_TOTAL.store(total, Ordering::Relaxed);
                        let w = (lay_panel_w() as f32 * scale).round() as u32;
                        paint(&mut backend, w, last_panel_h.get(), last_x.get(), last_y.get(), true);
                        expanded.set(true);
                    } else {
                        // 收起：重建横条（展开网格布局 ≠ 横条流式布局，直接缩窗会错位）
                        ui.set_expanded(false);
                        UI_EXPANDED.store(false, Ordering::Relaxed);
                        *panel.borrow_mut() = None;
                        if let Some(rime_id) = *current.borrow() {
                            if let Ok(engine) = engine() {
                                let _guard = OP_LOCK.lock_unpoisoned();
                                if let Ok(snapshot) = engine.get_context(rime_id) {
                                    set_bar_cells(
                                        &ui,
                                        &engine,
                                        rime_id,
                                        &snapshot,
                                        local.borrow().as_ref(),
                                        &bar_base,
                                        &bar_items,
                                        &panel_hl,
                                        &bar_dim,
                                    );
                                }
                            }
                        }
                        paint(&mut backend, bar_w_now(), bar_h_now(), last_x.get(), last_y.get(), true);
                        expanded.set(false);
                    }
                }
                UiCmd::MoveHL(delta) => {
                    // 展开态 = 面板快照（6 槽网格）；收起态 = 横条或竖排缓存
                    let in_panel = panel.borrow().as_ref().is_some();
                    let (items, total) = if in_panel {
                        let p = panel.borrow();
                        let snap = p.as_ref().unwrap();
                        (snap.items.clone(), snap.items.len() as i32)
                    } else {
                        let b = bar_items.borrow();
                        (b.clone(), b.len() as i32)
                    };
                    if total == 0 {
                        continue;
                    }
                    let new_hl = (panel_hl.get() + delta).clamp(0, total - 1);
                    if new_hl == panel_hl.get() {
                        continue;
                    }
                    panel_hl.set(new_hl);
                    UI_HL.store(new_hl, Ordering::Relaxed);
                    let cells = if in_panel {
                        build_grid_cells(&items, new_hl).0
                    } else if UI_BAR_VERTICAL.load(Ordering::Relaxed) {
                        build_vertical_bar_cells(&items, new_hl).0
                    } else {
                        build_flow_cells(&items, new_hl).0
                    };
                    let hl_y = cells.iter().find(|c| c.hl).map(|c| c.y).unwrap_or(0);
                    ui.set_all_cells(ModelRc::new(VecModel::from(cells)));
                    ui.set_hl_y(hl_y);
                    let (w, h) = if in_panel {
                        ((lay_panel_w() as f32 * scale).round() as u32, last_panel_h.get())
                    } else {
                        (bar_w_now(), bar_h_now())
                    };
                    paint(
                        &mut backend,
                        w,
                        h,
                        last_x.get(),
                        last_y.get(),
                        false,
                    );
                }
                UiCmd::RowMove(delta) => {
                    // 行感知导航：↓ 下一行 / ↑ 上一行，列位置取中心最近的一格。
                    // 行内容自适应宽度后每行格数不定，固定 ±6 格会直接跳飞
                    let Some((geo, items)) = panel.borrow().as_ref().map(|s| {
                        (s.geo.clone(), s.items.clone())
                    }) else {
                        continue;
                    };
                    let hl = panel_hl.get();
                    let Some(&(_, cy, _)) = geo.get(hl.max(0) as usize) else {
                        continue;
                    };
                    let target_row = if delta < 0 {
                        let first_row = geo.iter().map(|g| g.1).min().unwrap_or(cy);
                        if cy <= first_row {
                            // 首行 ↑ → 收起面板（重建横条：网格≠流式布局，
                            // 直接缩窗会把网格第一行留在横条里、文字压到图标下）
                            ui.set_expanded(false);
                            expanded.set(false);
                            UI_EXPANDED.store(false, Ordering::Relaxed);
                            flip.set(false);
                            *panel.borrow_mut() = None;
                            if let Some(rime_id) = *current.borrow() {
                                if let Ok(engine) = engine() {
                                    let _guard = OP_LOCK.lock_unpoisoned();
                                    if let Ok(snapshot) = engine.get_context(rime_id) {
                                        if local.borrow().is_some() || !snapshot.candidates.is_empty() {
                                            set_bar_cells(
                                                &ui,
                                                &engine,
                                                rime_id,
                                                &snapshot,
                                                local.borrow().as_ref(),
                                                &bar_base,
                                                &bar_items,
                                                &panel_hl,
                                                &bar_dim,
                                            );
                                        }
                                    }
                                }
                            }
                            paint(&mut backend, bar_w_now(), bar_h_now(), last_x.get(), last_y.get(), true);
                            continue;
                        }
                        geo.iter().map(|g| g.1).filter(|&y| y < cy).max()
                    } else {
                        geo.iter().map(|g| g.1).filter(|&y| y > cy).min()
                    };
                    let Some(target_row) = target_row else { continue };
                    // 同序位移动：选中本行第 N 个 → 目标行第 N 个；
                    // 目标行更短（不足 N 个）→ 选该行最后一个
                    let cur_pos = geo
                        .iter()
                        .enumerate()
                        .filter(|(_, &(_, gy, _))| gy == cy)
                        .position(|(i, _)| i == hl.max(0) as usize)
                        .unwrap_or(0);
                    let target_items: Vec<usize> = geo
                        .iter()
                        .enumerate()
                        .filter(|(_, &(_, gy, _))| gy == target_row)
                        .map(|(i, _)| i)
                        .collect();
                    let Some(&new_hl) = target_items
                        .get(cur_pos)
                        .or_else(|| target_items.last())
                    else {
                        continue;
                    };
                    panel_hl.set(new_hl as i32);
                    UI_HL.store(new_hl as i32, Ordering::Relaxed);
                    let (cells, _rows) = build_grid_cells(&items, new_hl as i32);
                    let hl_y = cells.iter().find(|c| c.hl).map(|c| c.y).unwrap_or(0);
                    ui.set_all_cells(ModelRc::new(VecModel::from(cells)));
                    ui.set_hl_y(hl_y);
                    paint(
                        &mut backend,
                        (lay_panel_w() as f32 * scale).round() as u32,
                        last_panel_h.get(),
                        last_x.get(),
                        last_y.get(),
                        false,
                    );
                }
                UiCmd::BarSelect(idx) => {
                    if local.borrow().is_some() { continue; }
                    // 收起横条选词（鼠标点击 / 空格确认 / 数字键）：
                    // 横条列表锚定菜单第一页，idx + bar_base = 全局序号
                    let Some(rime_id) = *current.borrow() else { continue };
                    let Ok(engine) = engine() else { continue };
                    let _guard = OP_LOCK.lock_unpoisoned();
                    // 横条第 0 位可能是「原样上屏」合成项（如 ok）：直接提交字面串，
                    // 不走 librime 选词（与空格/数字键路径一致）
                    let synthetic = engine.get_context(rime_id).ok().and_then(|s| {
                        s.candidates.get(idx).and_then(|c| c.commit_text.clone())
                    });
                    let selected = if let Some(text) = synthetic {
                        let _ = engine.clear_composition(rime_id);
                        if let Some(h) = SESSIONS.handle_of(rime_id) {
                            emit_commit(h, &text);
                        }
                        true
                    } else {
                        engine
                            .select_candidate_global(rime_id, bar_base.get().max(0) as usize + idx)
                            .unwrap_or(false)
                    };
                    if !selected {
                        continue;
                    }
                    if let Ok(text) = engine.get_commit(rime_id) {
                        if !text.is_empty() {
                            // 挂到对应外壳会话句柄（反向查 handle），通知外壳上屏
                            if let Some(h) = SESSIONS.handle_of(rime_id) {
                                emit_commit(h, &text);
                            } else {
                            }
                        }
                    }
                    // 刷新横条（选词后组合串可能仍在：继续输入下一个字母）
                    if let Ok(snapshot) = engine.get_context(rime_id) {
                        // 同Sync：选词后若仍有组合串（首词后接着打）就保留窗口，
                        // 只在组合串也空了才藏。
                        let composing = !snapshot.preedit.trim().is_empty();
                        if snapshot.candidates.is_empty() && !composing {
                            backend.set_mapped(0, false);
                            *visible.borrow_mut() = false;
                            expanded.set(false);
                            UI_EXPANDED.store(false, Ordering::Relaxed);
                            flip.set(false);
                        } else {
                            set_bar_cells(
                                &ui,
                                &engine,
                                rime_id,
                                &snapshot,
                                local.borrow().as_ref(),
                                &bar_base,
                                &bar_items,
                                &panel_hl,
                                &bar_dim,
                            );
                            paint(&mut backend, bar_w_now(), bar_h_now(), last_x.get(), last_y.get(), true);
                        }
                    }
                }
                UiCmd::MenuOpen => {
                    // ☰ 菜单：面板长高显示 表情 / 符号 / 设置
                    menu_open.set(true);
                    UI_MENU_OPEN.store(true, Ordering::Relaxed);
                    ui.set_menu_open(true);
                    ui.set_panel_width(lay_panel_w());
                    ui.set_menu_height(lay_menu_h());
                    let h = (lay_menu_h() as f32 * scale).round() as u32;
                    paint(
                        &mut backend,
                        (lay_panel_w() as f32 * scale).round() as u32,
                        h,
                        last_x.get(),
                        last_y.get(),
                        true,
                    );
                }
                UiCmd::MenuClose => {
                    menu_open.set(false);
                    UI_MENU_OPEN.store(false, Ordering::Relaxed);
                    ui.set_menu_open(false);
                    ui.set_panel_width(bar_dim.get().0);
                    paint(
                        &mut backend,
                        bar_w_now(),
                        bar_h_now(),
                        last_x.get(),
                        last_y.get(),
                        true,
                    );
                }
                UiCmd::SelectHL => {
                    if local.borrow().is_some() { continue; }
                    // 空格/回车：选中面板当前高亮项
                    select_panel_index(&mut backend, panel_hl.get().max(0) as usize);
                }
                UiCmd::SelectByRowSeq(seq) => {
                    if local.borrow().is_some() { continue; }
                    // 展开面板数字键：按「行内序号」选词（每行序号从 1 重排，
                    // 而 items 是全局连续索引 → 必须按行换算，否则任何行都选
                    // 到第一行的第 N 个）。
                    let seq = seq.max(1) as usize;
                    // 以当前高亮所在行为锚：用户在第几行按数字，就选那一行
                    let snap_ref = panel.borrow();
                    let Some(snap) = snap_ref.as_ref() else { continue };
                    let hl_idx = panel_hl.get().max(0) as usize;
                    let Some(anchor_y) = snap.geo.get(hl_idx).map(|g| g.1) else {
                        continue;
                    };
                    // 锚点行首项 = 该 y 的第一个出现位置
                    let row_start = snap.geo.iter().position(|g| g.1 == anchor_y).unwrap_or(0);
                    let target = row_start + seq - 1;
                    let total = snap.items.len();
                    let real_count = snap.real_count;
                    drop(snap_ref);
                    if target >= total {
                        continue;  // 该行没这么长
                    }
                    // 同音词（真实候选之后）走清串直上屏，不能按 global 选
                    if target >= real_count {
                        continue;
                    }
                    panel_hl.set(target as i32);
                    UI_HL.store(target as i32, Ordering::Relaxed);
                    select_panel_index(&mut backend, target);
                }
                UiCmd::ModeHint { ascii, anchor } => {
                    // 中英切换瞬态气泡：窗口独占切到胶囊形态（124x48 物理像素由
                    // hint-only 驱动），锚在光标行顶上方；到期恢复，不动候选窗状态
                    let hv = if ascii { 2 } else { 1 };
                    hint_mode.set(hv);
                    ui.set_hint(hv);
                    ui.set_hint_only(true);
                    if let Some((x, _bottom, top)) = anchor {
                        // 外壳传入的坐标始终最新（UpdateInputPos 持续上报），
                        // 顺带刷新记忆值，到期恢复/后续 fallback 也在正确位置
                        last_x.set(x);
                        last_y.set(_bottom);
                        last_caret_top.set(top.clamp(_bottom - 400, _bottom));
                    }
                    let bw = (30.0 * scale).round() as u32;
                    let bh = (30.0 * scale).round() as u32;
                    let (sw, sh) = screen_size();
                    // 从未获得过光标位置（last_caret_top 为 0 = 外壳未上报过）
                    // → 兜底屏幕右下角（通知风格），否则锚光标行顶上方
                    let (hx, hy) = if last_caret_top.get() <= 0 {
                        (sw - bw as i32 - 24, (sh - bh as i32 - 96).max(8))
                    } else {
                        (
                            (last_x.get() + 16).max(8).min(sw - bw as i32 - 8),
                            (last_caret_top.get() - bh as i32 - 8).max(8),
                        )
                    };
                    paint(&mut backend, bw, bh, hx, hy, true);
                    // 停留 1000ms：900ms 观感是「闪一下就没了」，1400ms 又太长。
                    // 气泡是给余光看的，尺寸 30×30、字号 20px（原 36/24 偏大）。
                    hint_deadline
                        .set(Some(std::time::Instant::now() + Duration::from_millis(1000)));
                }
                UiCmd::SetExpanded(v) => {
                    if v || !*visible.borrow() {
                        continue;
                    }
                    // 键盘 ↑（面板第一行）触发的收起
                    ui.set_expanded(false);
                    expanded.set(false);
                    UI_EXPANDED.store(false, Ordering::Relaxed);
                    flip.set(false);
                    *panel.borrow_mut() = None;
                    // 重建横条（原格子是展开网格布局，直接缩窗会错位）
                    if let Some(rime_id) = *current.borrow() {
                        if let Ok(engine) = engine() {
                            let _guard = OP_LOCK.lock_unpoisoned();
                            if let Ok(snapshot) = engine.get_context(rime_id) {
                                if local.borrow().is_some() || !snapshot.candidates.is_empty() {
                                    set_bar_cells(
                                        &ui,
                                        &engine,
                                        rime_id,
                                        &snapshot,
                                        local.borrow().as_ref(),
                                        &bar_base,
                                        &bar_items,
                                        &panel_hl,
                                        &bar_dim,
                                    );
                                }
                            }
                        }
                    }
                    paint(&mut backend, bar_w_now(), bar_h_now(), last_x.get(), last_y.get(), true);
                }
                UiCmd::Wake => {}
            }
        }

        // 2. 平台事件（仅窗口可见时有意义，但轮询保持廉价）
        //    物理像素坐标 → 逻辑像素（Slint 指针事件约定逻辑坐标）
        let tx_close = tx.clone();
        let tx_tools = tx.clone();
        let shot_ev = shot.clone();
        backend.poll_events(&mut |tag, event| {
            if tag == 1 {
                // 设置窗口事件
                if matches!(event, WindowEvent::CloseRequested) {
                    let _ = tx_close.send(UiCmd::SettingsHide);
                    return;
                }
                if !settings_visible.get() {
                    return;
                }
                let event = scale_pointer_event(event, scale);
                msw2.window().dispatch_event(event);
                return;
            }
            if tag == 5 {
                if !vkbd.visible.get() {
                    return;
                }
                let event = scale_pointer_event(event, scale);
                msw5.window().dispatch_event(event);
                return;
            }
            if tag == 6 {
                if !shot_ev.visible.get() {
                    return;
                }
                let event = scale_pointer_event(event, scale);
                // 工具悬浮提示：和表情格一样，在 Rust 侧直接按指针位置算，
                // 不走 Slint 的 pressed-only move 事件（那样悬停根本收不到）。
                match &event {
                    WindowEvent::PointerMoved { position } => {
                        shot_ev.hover(position.x, position.y)
                    }
                    WindowEvent::PointerExited => shot_ev.set_tip(None),
                    _ => {}
                }
                msw6.window().dispatch_event(event);
                return;
            }
            if tag == 3 || tag == 4 {
                // tag 3 = 符号窗（panes[1]），tag 4 = 表情窗（panes[0]）
                let pane_idx = if tag == 4 { 0usize } else { 1usize };
                // 工具窗口事件：CloseRequested 只在系统级关闭时兜底，
                // 正常关闭走窗口内 ✕ 按钮（不因失焦 / 打字自动关）
                if matches!(event, WindowEvent::CloseRequested) {
                    let _ = tx_close.send(UiCmd::PaneHide(pane_idx as u8));
                    return;
                }
                if !panes[pane_idx].visible.get() {
                    return;
                }
                // 悬浮提示：光标落在表情格上时显示其中文含义（符号没有词表，
                // 查不到就保持不显示）。这里直接写组件属性，不经过命令队列。
                match &event {
                    WindowEvent::PointerMoved { position } => {
                        let pane = &panes[pane_idx];
                        let hit = {
                            let m = emoji_meanings.borrow();
                            if m.is_empty() {
                                None
                            } else {
                                pane.tip_at(position.x / scale, position.y / scale, &m)
                            }
                        };
                        let comp = &pane.comp;
                        match hit {
                            Some(t) => comp.set_tip_text(SharedString::from(t)),
                            None => comp.set_tip_text(SharedString::from("")),
                        }
                    }
                    WindowEvent::PointerExited => {
                        panes[pane_idx].comp.set_tip_text(SharedString::from(""));
                        // 鼠标离开工具窗：退出搜索键盘态，免得之后在应用里
                        // 打字还被搜索框吞掉（窗口不抢焦点，收不到失焦事件）
                        panes[pane_idx].search_blur();
                    }
                    _ => {}
                }
                // 滚轮：视口只有 5 行，Slint 侧不持有全量模型，滚动在 Rust 里
                // 换算成「行偏移」重写模型（真正的虚拟化）。
                // 一个 notch = dy ±50 → 3 行 ≈ 30 个格子；触控板的小增量退化为 1 行。
                if let WindowEvent::PointerScrolled { delta_y, .. } = event {
                    // dy > 0 = 滚轮向上 → 看前面的内容；像素量交给命令处理累积，
                    // 触控板的小增量因此也能平滑推进（不会被 round 成 0 吃掉）
                    if delta_y != 0.0 {
                        let _ = tx_tools.send(UiCmd::PaneScroll(pane_idx as u8, -delta_y));
                    }
                    return;
                }
                let event = scale_pointer_event(event, scale);
                if tag == 4 {
                    msw4.window().dispatch_event(event);
                } else {
                    msw3.window().dispatch_event(event);
                }
                return;
            }
            if !*visible.borrow() {
                return;
            }
            let event = scale_pointer_event(event, scale);
            msw.window().dispatch_event(event);
        });

        // 防呆：覆盖窗全屏置顶，60 秒无交互自动退出（绝不锁死屏幕）
        if shot.visible.get()
            // macOS 的外壳 watchdog 是 180s；这里与之对齐（另有 5 分钟硬上限）
            && (shot.idle() > std::time::Duration::from_secs(180)
                || shot.uptime() > std::time::Duration::from_secs(300))
        {
            ui_log("shot: 超时自动关闭");
            let _ = tx.send(UiCmd::ShotCancel);
        }

        // 键盘抓取请求（文字工具）
        match shot.grab_req.replace(0) {
            1 => backend.grab_kbd(true),
            -1 => backend.grab_kbd(false),
            _ => {}
        }

        // 截图覆盖窗抓到的键盘：尺寸输入 > 文字编辑 > 回车确认 / Esc 取消
        if let Some((key, shift)) = backend.take_shot_key() {
            if shot.size_edit.get() {
                let ch = backend.key_char(key, shift);
                shot.size_edit_key(key, ch);
            } else if shot.text_editing.get() {
                // 文字编辑：按键全部喂给「衡」的独立会话，能打中文
                let composing = !shot.text_preedit.borrow().is_empty();
                match key {
                    9 => {
                        if composing {
                            shot.text_feed(0xFF1B, false); // 先取消组字
                        } else {
                            shot.text_finish(false);
                        }
                    }
                    36 | 76 | 104 => {
                        if composing {
                            shot.text_feed(0xFF0D, false); // 回车确认候选
                        }
                        if shot.text_preedit.borrow().is_empty() {
                            shot.text_finish(true);
                        }
                    }
                    22 => {
                        if composing {
                            shot.text_feed(0xFF08, false);
                        } else {
                            shot.text_backspace();
                        }
                    }
                    23 => {} // Tab 忽略
                    _ => {
                        if let Some(ch) = backend.key_char(key, shift) {
                            shot.text_feed(ch as i32, false);
                        }
                    }
                }
            } else {
                // 选中注释时：方向键微调它（Shift 细调）、⌦ 删除、Esc 只取消选中。
                // 与 macOS keyDown 的顺序一致。
                let ann_step = if shift { 1.0 } else { 5.0 };
                match key {
                    36 => {
                        let _ = tx.send(UiCmd::ShotConfirm);
                    }
                    9 => {
                        if shot.sel_ann.get().is_some() {
                            shot.ann_deselect();
                        } else {
                            let _ = tx.send(UiCmd::ShotCancel);
                        }
                    }
                    // Delete（111 是↑，119 是 Delete，别混）
                    119 => shot.ann_delete_selected(),
                    111 => {
                        if shot.sel_ann.get().is_some() {
                            shot.ann_nudge(0.0, -ann_step);
                        } else {
                            shot.nudge(0.0, -1.0);
                        }
                    }
                    116 => {
                        if shot.sel_ann.get().is_some() {
                            shot.ann_nudge(0.0, ann_step);
                        } else {
                            shot.nudge(0.0, 1.0);
                        }
                    }
                    113 => {
                        if shot.sel_ann.get().is_some() {
                            shot.ann_nudge(-ann_step, 0.0);
                        } else {
                            shot.nudge(-1.0, 0.0);
                        }
                    }
                    114 => {
                        if shot.sel_ann.get().is_some() {
                            shot.ann_nudge(ann_step, 0.0);
                        } else {
                            shot.nudge(1.0, 0.0);
                        }
                    }
                    _ => {}
                }
            }
        }

        // 尺寸输入条的光标闪烁
        if shot.size_edit.get() {
            shot.caret_tick();
        }

        // 3. Slint 推进 + 渲染
        slint::platform::update_timers_and_animations();
        msw.draw_if_needed(|renderer: &SoftwareRenderer| {
            // 首次 Sync 前缓冲尚未按内容尺寸分配，跳过渲染
            let (w, h) = {
                let buf = render_buf.borrow();
                let h = cur_h.get();
                if buf.is_empty() || h == 0 || buf.len() as u32 % h != 0 {
                    return;
                }
                (buf.len() as u32 / h, h)
            };
            let fresh = render_dim.get() != (w, h);
            if fresh {
                render_dim.set((w, h));
            }
            let mut dirty: Option<(u32, u32)> = None;
            {
                let mut buf = render_buf.borrow_mut();
                // 同 paint：捕获渲染 panic，保证 UI 线程存活
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    dirty = render_reused(renderer, &mut buf, w, h, fresh);
                }));
            }
            if let Some((y0, y1)) = dirty {
                let buf = render_buf.borrow();
                backend.blit_rows(0, &buf, w, h, y0, y1);
            }
        });
        // 3b. 设置窗口渲染（dirty 时才实际绘制 + blit）
        draw_settings(
            &mut backend,
            &sbuf,
            &sbuf_dim,
            &settings_force_blit,
            &sui,
            &msw2,
            settings_visible.get(),
        );
        // 3b-2. 工具窗口渲染（长驻，dirty 时才实际绘制 + blit）
        {
            let sheet = emoji_sheet.borrow();
            for pane in panes.iter() {
                pane.draw(&mut backend, sheet.as_deref());
            }
        }
        // 3b-3. 软键盘（长驻，可见才绘制）
        vkbd.draw(&mut backend);
        shot.draw(&mut backend);

        // 3c. 气泡到期恢复：有输入上下文 → 重建横条；否则藏窗（不误杀打字中的候选）
        if let Some(deadline) = hint_deadline.get() {
            if std::time::Instant::now() >= deadline {
                hint_deadline.set(None);
                hint_mode.set(0);
                ui.set_hint(0);
                ui.set_hint_only(false);
                let mut restore = false;
                if let (Some(rime_id), Ok(engine)) = (*current.borrow(), engine()) {
                    let _guard = OP_LOCK.lock_unpoisoned();
                    if let Ok(snapshot) = engine.get_context(rime_id) {
                        if local.borrow().is_some() || !snapshot.candidates.is_empty() {
                            restore = true;
                            set_bar_cells(
                                &ui,
                                &engine,
                                rime_id,
                                &snapshot,
                                local.borrow().as_ref(),
                                &bar_base,
                                &bar_items,
                                &panel_hl,
                                &bar_dim,
                            );
                        }
                    }
                }
                if restore {
                    paint(&mut backend, bar_w_now(), bar_h_now(), last_x.get(), last_y.get(), true);
                } else {
                    backend.set_mapped(0, false);
                    *visible.borrow_mut() = false;
                }
            }
        }

        // 3d. 同步页状态轮询：sync 的状态由 timer 线程异步写入，设置窗停在
        //     同步页时约 500ms 拉一次快照刷六个属性（只刷属性不重排版，
        //     页头的一次性通知不被覆盖）
        if settings_visible.get() && sui.get_page() == PAGE_SYNC {
            let now = std::time::Instant::now();
            if now >= sync_poll_at.get() + Duration::from_millis(500) {
                sync_poll_at.set(now);
                sync_apply_status(&sui, &crate::sync::status_snapshot());
            }
        }

        // 3e. 置顶维持已取消：宿主浮层处在更高的 z 带（任务栏搜索面板
        //     SearchApp.exe = ZBID_IMMERSIVE_SEARCH），跨带重申 topmost 无效，
        //     改为定位时把候选窗挪出该浮层矩形（见 win_backend::avoid_higher_band）。

        // 4. 智能唤醒节拍：汇总各类到期时间、Slint 定时器与动画态，替代固定 8ms 轮询。
        let now = std::time::Instant::now();
        let any_pane_visible = panes.iter().any(|p| p.visible.get());
        let any_visible = *visible.borrow()
            || settings_visible.get()
            || any_pane_visible
            || vkbd.visible.get()
            || shot.visible.get();
        let has_anim = (*visible.borrow() && msw.window().has_active_animations())
            || (settings_visible.get() && msw2.window().has_active_animations())
            || (panes[0].visible.get() && msw4.window().has_active_animations())
            || (panes[1].visible.get() && msw3.window().has_active_animations())
            || (vkbd.visible.get() && msw5.window().has_active_animations())
            || (shot.visible.get() && msw6.window().has_active_animations());
        let mut next_deadline: Option<Duration> = slint::platform::duration_until_next_timer_update();
        let mut push_wait = |d: Duration| {
            next_deadline = Some(next_deadline.map_or(d, |cur| cur.min(d)));
        };
        if let Some(dl) = hint_deadline.get() {
            push_wait(dl.saturating_duration_since(now));
        }
        if settings_visible.get() && sui.get_page() == PAGE_SYNC {
            let due = sync_poll_at.get() + Duration::from_millis(500);
            push_wait(due.saturating_duration_since(now));
        }
        if eui.get_search_focus() {
            let due = search_caret_at + Duration::from_millis(500);
            push_wait(due.saturating_duration_since(now));
        }
        if let Some(d) = shot.next_wait(now) {
            push_wait(d);
        }
        let idle_wait = compute_idle_wait(
            any_visible,
            shot.visible.get(),
            backend.needs_event_polling(),
            has_anim,
            next_deadline,
        );
        pending_cmd = rx.recv_timeout(idle_wait).ok();
    }
}

/// 指针事件物理像素 → 逻辑像素（其余事件原样）
fn scale_pointer_event(event: WindowEvent, scale: f32) -> WindowEvent {
    match event {
        WindowEvent::PointerMoved { position } => WindowEvent::PointerMoved {
            position: LogicalPosition::new(position.x / scale, position.y / scale),
        },
        WindowEvent::PointerPressed { position, button } => WindowEvent::PointerPressed {
            position: LogicalPosition::new(position.x / scale, position.y / scale),
            button,
        },
        WindowEvent::PointerReleased { position, button } => WindowEvent::PointerReleased {
            position: LogicalPosition::new(position.x / scale, position.y / scale),
            button,
        },
        WindowEvent::PointerScrolled {
            position,
            delta_x,
            delta_y,
        } => WindowEvent::PointerScrolled {
            position: LogicalPosition::new(position.x / scale, position.y / scale),
            delta_x,
            delta_y,
        },
        other => other,
    }
}

mod settings_ui;
pub use settings_ui::{open_in_explorer, PAGE_ABOUT_FOR_MENU, PAGE_DICT_FOR_MENU};
use settings_ui::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_color_parsing() {
        assert!(is_hex_color("#fff"));
        assert!(is_hex_color("#f7f8fa"));
        assert!(!is_hex_color("#ff"));
        assert!(!is_hex_color("f7f8fa"));
        assert!(!is_hex_color("transparent"));
        // #rgb 展开：f→ff
        let c = theme_color("#abc");
        assert_eq!((c.red(), c.green(), c.blue()), (0xaa, 0xbb, 0xcc));
        assert_eq!(c.alpha(), 255u8);
        // 透明保留字 → alpha=0
        let t = theme_color(TRANSPARENT_MARK);
        assert_eq!(t.alpha(), 0u8);
        // 非法值按黑（不崩）
        let bad = theme_color("nonsense");
        assert_eq!((bad.red(), bad.green(), bad.blue()), (0u8, 0u8, 0u8));
    }

    #[test]
    fn theme_color_read_defaults_and_ignore_garbage() {
        let dir = std::env::temp_dir().join("heng-theme-test");
        std::fs::create_dir_all(&dir).unwrap();
        let s = Settings::with_dir(dir.clone());
        // 无 patch → 全默认
        let c = read_theme_colors(&s);
        assert_eq!(c, COLOR_DEFAULTS.map(|x| x.to_string()));
        // 合法 hex + transparent 都接受
        s.set_custom_color("container_back", "#222222").unwrap();
        s.set_custom_color("hilite_back", TRANSPARENT_MARK).unwrap();
        let c = read_theme_colors(&s);
        assert_eq!(c[0], "#222222");
        assert_eq!(c[1], TRANSPARENT_MARK);
        // 非法值被忽略（回落默认），不崩
        s.set_custom_color("cand_text", "definitely-not-a-color").unwrap();
        let c = read_theme_colors(&s);
        assert_eq!(c[3], COLOR_DEFAULTS[3]);
        std::fs::remove_file(dir.join(PATCH_WEASEL)).unwrap();
    }

    #[test]
    fn all_four_colors_allow_transparent() {
        // 四项都允许「不填」—— 配色是自由项，不设闸门
        assert_eq!(COLOR_ALLOW_TRANSPARENT, [true; 4]);
        // 透明保留字不会被当成非法 hex 拒掉
        assert!(!is_hex_color(TRANSPARENT_MARK));
        assert_eq!(theme_color(TRANSPARENT_MARK).alpha(), 0u8);
        // 每项写「transparent」都要能落盘并读回（模拟四项依次设透明）
        let dir = std::env::temp_dir().join("heng-trans-all-test");
        std::fs::create_dir_all(&dir).unwrap();
        let s = Settings::with_dir(dir.clone());
        for key in COLOR_KEYS {
            s.set_custom_color(key, TRANSPARENT_MARK).unwrap();
        }
        let c = read_theme_colors(&s);
        for v in c.iter() {
            assert_eq!(v, TRANSPARENT_MARK);
        }
        std::fs::remove_file(dir.join(PATCH_WEASEL)).unwrap();
    }

    #[test]
    fn hsv_conversion_roundtrip() {
        // hex → hsv → rgb 必须回到原色（±1/255 容差）
        for hex in ["#000000", "#ffffff", "#ff0000", "#00ff00", "#0000ff", "#2164f1"] {
            let (h, s, v) = hex_to_hsv(hex);
            let (r, g, b) = hsv_to_rgb(h, s / 100.0, v / 100.0);
            let got = (
                (r * 255.0).round() as u8,
                (g * 255.0).round() as u8,
                (b * 255.0).round() as u8,
            );
            let want = (
                u8::from_str_radix(&hex[1..3], 16).unwrap(),
                u8::from_str_radix(&hex[3..5], 16).unwrap(),
                u8::from_str_radix(&hex[5..7], 16).unwrap(),
            );
            assert_eq!(got, want, "hex {}", hex);
        }
    }

    #[test]
    fn hsv_picker_models_are_complete() {
        // 面板一次要画满：色相 24 段、SV 方块 20×14=280 格，一格不能少
        assert_eq!(hue_bar_colors().len(), HUE_SEGMENTS);
        assert_eq!(sv_grid_colors(210.0).len(), SV_COLS * SV_ROWS);
        // 色相变了方块必须真变（否则拖色相时 SV 区不刷新）
        assert_ne!(sv_grid_colors(0.0), sv_grid_colors(180.0));
        // SV 方块四角：左上=白(s=0,v=1)、右上=纯色相(s=1,v=1)、
        // 左下=黑(s=0,v=0)、右下=色相最暗
        let g = sv_grid_colors(0.0);
        assert_eq!((g[0].red(), g[0].green(), g[0].blue()), (255u8, 255, 255));
        assert_eq!(
            (g[SV_COLS - 1].red(), g[SV_COLS - 1].green(), g[SV_COLS - 1].blue()),
            (255u8, 0, 0)
        );
        let bottom = g[(SV_ROWS - 1) * SV_COLS];
        assert_eq!(
            (bottom.red(), bottom.green(), bottom.blue()),
            (0u8, 0, 0)
        );
    }

    #[test]
    fn sync_page_labels_and_detail() {
        // 机读 state → 人话（含未知值原样透出，不崩）
        let mut st = crate::sync::SyncStatus::default();
        st.state = "not_configured".into();
        assert_eq!(sync_state_label(&st), "未配置");
        st.state = "idle".into();
        assert_eq!(sync_state_label(&st), "待同步");
        st.state = "running".into();
        assert_eq!(sync_state_label(&st), "同步中…");
        st.state = "ok".into();
        assert_eq!(sync_state_label(&st), "正常");
        st.state = "error".into();
        assert_eq!(sync_state_label(&st), "失败");
        st.state = "deferred".into();
        assert_eq!(sync_state_label(&st), "等待空闲");
        st.state = "revoked".into();
        assert_eq!(sync_state_label(&st), "已被服务端断开");
        st.state = "weird-new-state".into();
        assert_eq!(sync_state_label(&st), "weird-new-state");
        // 详情行：错误优先于一切统计
        st.state = "error".into();
        st.last_error = Some("连不上服务器".into());
        st.installation_id = "windows-desktop-abc123-DEADBE".into();
        st.last_sync_at = Some(crate::sync::now_unix() - 90);
        st.last_downloaded = 3;
        st.last_uploaded = 1;
        assert_eq!(sync_detail_text(&st), "上次错误：连不上服务器");
        // 无错误：设备号 + 相对时间 + 收发计数
        st.last_error = None;
        let d = sync_detail_text(&st);
        assert!(d.contains("设备 windows-desktop-abc123-DEADBE"), "{d}");
        assert!(d.contains("下载 3 / 上传 1"), "{d}");
        assert!(d.contains("上次同步"), "{d}");
        // 从未同步过 + 无错误 → 兜底文案
        let fresh = crate::sync::SyncStatus::default();
        assert_eq!(sync_detail_text(&fresh), "尚未同步过");
    }

    #[test]
    fn fmt_elapsed_scales_units() {
        assert_eq!(fmt_elapsed(0), "0 秒前");
        assert_eq!(fmt_elapsed(59), "59 秒前");
        assert_eq!(fmt_elapsed(60), "1 分钟前");
        assert_eq!(fmt_elapsed(3599), "59 分钟前");
        assert_eq!(fmt_elapsed(3600), "1 小时前");
        assert_eq!(fmt_elapsed(86399), "23 小时前");
        assert_eq!(fmt_elapsed(86400), "1 天前");
        // 时钟回跳（负数差值）不崩，按 0 处理
        assert_eq!(fmt_elapsed(-5), "0 秒前");
    }

    /// 工具窗视口：空数据、一屏内、跨屏、滚到底 clamp、cell 换算。
    #[test]
    fn tools_view_bounds_cases() {
        use crate::tools_data::{VIEW_CELLS, VIEW_COLS, VIEW_ROWS};
        let (cols, rows) = (VIEW_COLS, VIEW_ROWS);
        assert_eq!(view_bounds(0, 0, cols, rows), (0, 1, 0, 0));
        assert_eq!(view_bounds(VIEW_CELLS, 0, cols, rows), (0, rows, 0, VIEW_CELLS));
        assert_eq!(
            view_bounds(VIEW_CELLS, 99, cols, rows),
            (0, rows, 0, VIEW_CELLS)
        );
        assert_eq!(
            view_bounds(VIEW_CELLS + 1, 0, cols, rows),
            (0, rows + 1, 0, VIEW_CELLS)
        );
        assert_eq!(
            view_bounds(VIEW_CELLS + 1, 1, cols, rows),
            (1, rows + 1, VIEW_COLS, VIEW_CELLS + 1)
        );
        let (r, _, start, end) = view_bounds(VIEW_CELLS + 5, 999, cols, rows);
        assert_eq!(r, 1);
        assert_eq!(start, VIEW_COLS);
        assert_eq!(end, VIEW_CELLS + 5);
        // 表情窗 16 列：一屏 96 项，行数按列数重算
        assert_eq!(view_bounds(96, 0, 16, 6), (0, 6, 0, 96));
        assert_eq!(view_bounds(100, 99, 16, 6), (1, 7, 16, 100));
        // cell 换算与 bounds 同源
        let flat: Vec<String> = (0..VIEW_CELLS + 3).map(|i| i.to_string()).collect();
        assert_eq!(
            pane_cell_text(&flat, 1, cols, rows, 0).as_deref(),
            Some(VIEW_COLS.to_string().as_str())
        );
        assert_eq!(
            pane_cell_text(&flat, 1, cols, rows, VIEW_CELLS + 3 - VIEW_COLS - 1).as_deref(),
            Some((VIEW_CELLS + 2).to_string().as_str())
        );
        assert_eq!(pane_cell_text(&flat, 1, cols, rows, VIEW_CELLS + 3 - VIEW_COLS), None);
        assert_eq!(pane_cell_text(&[], 0, cols, rows, 0), None);
    }

    #[test]
    fn argb_as_bgra_bytes_layout() {
        assert!(Argb::as_bgra_bytes(&[]).is_empty());
        let px = [
            Argb { b: 0x11, g: 0x22, r: 0x33, a: 0x44 },
            Argb { b: 0xaa, g: 0xbb, r: 0xcc, a: 0xdd },
        ];
        let bytes = Argb::as_bgra_bytes(&px);
        assert_eq!(bytes, &[0x11, 0x22, 0x33, 0x44, 0xaa, 0xbb, 0xcc, 0xdd]);
        assert_eq!(bytes.as_ptr(), px.as_ptr().cast::<u8>());
    }

    #[test]
    fn merge_row_band_unions_intervals() {
        assert_eq!(merge_row_band(None, None), None);
        assert_eq!(merge_row_band(Some((10, 20)), None), Some((10, 20)));
        assert_eq!(merge_row_band(None, Some((5, 15))), Some((5, 15)));
        assert_eq!(merge_row_band(Some((10, 20)), Some((5, 15))), Some((5, 20)));
    }

    #[test]
    fn compute_idle_wait_avoids_polling_when_event_driven() {
        // macOS 事件驱动后端：有窗口可见且无动画/定时器时放宽到 250ms
        assert_eq!(
            compute_idle_wait(true, false, false, false, None),
            Duration::from_millis(250)
        );
        // 存在更早截止时间（如 90ms 转圈定时器）时精准按截止时间唤醒
        assert_eq!(
            compute_idle_wait(true, false, false, false, Some(Duration::from_millis(90))),
            Duration::from_millis(90)
        );
        // 到期为 0 时至少等 1ms，避免空转自旋
        assert_eq!(
            compute_idle_wait(true, false, false, false, Some(Duration::ZERO)),
            Duration::from_millis(1)
        );
        // 活动动画优先 8ms
        assert_eq!(
            compute_idle_wait(true, false, false, true, Some(Duration::from_millis(90))),
            Duration::from_millis(8)
        );
        // Windows/Linux 轮询后端：普通可见 16ms、截图等高交互 8ms、全隐藏 250ms
        assert_eq!(
            compute_idle_wait(true, false, true, false, None),
            Duration::from_millis(16)
        );
        assert_eq!(
            compute_idle_wait(true, true, true, false, None),
            Duration::from_millis(8)
        );
        assert_eq!(
            compute_idle_wait(false, false, true, false, None),
            Duration::from_millis(250)
        );
    }
}
