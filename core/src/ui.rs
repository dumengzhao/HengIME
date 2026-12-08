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

use std::cell::Cell;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::atomic::Ordering;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use slint::platform::software_renderer::{
    MinimalSoftwareWindow, RepaintBufferType, SoftwareRenderer, TargetPixel,
};
use slint::platform::{Platform, WindowAdapter, WindowEvent};
use slint::{LogicalPosition, ModelRc, PhysicalSize, SharedString, VecModel};

use crate::engine::RimeSessionId;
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
    Sync { rime_id: RimeSessionId, x: i32, y: i32, top: i32 },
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
}

static UI_CMD_TX: LazyLock<Mutex<Option<Sender<UiCmd>>>> = LazyLock::new(|| Mutex::new(None));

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
    SERVICE_HANDLER.lock().map(|g| g.is_some()).unwrap_or(false)
}

pub fn fire_service(action: i32) -> bool {
    let handler = SERVICE_HANDLER.lock().unwrap();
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
    let handler = COMMIT_HANDLER.lock().unwrap();
    if let Some((cb, ctx)) = *handler {
        drop(handler); // 解锁后再调：回调里可能反向调 core（重入）
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0); // C 字符串结尾
        cb(ctx as *mut core::ffi::c_void, handle, bytes.as_ptr());
    } else {
        PENDING_UI_COMMITS
            .lock()
            .unwrap()
            .push((handle, text.to_string()));
    }
}

// ---- 展开面板共享状态（UI 线程写，capi 键盘拦截读） ----
pub static UI_EXPANDED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub static UI_HL: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
pub static UI_TOTAL: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
/// 收起横条词数（capi 判断 → 是否到达最后一个词 → 直接展开）
pub static UI_BAR_COUNT: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
/// ☰ 菜单是否打开（鼠标点开；←/→ 关闭回横条）
pub static UI_MENU_OPEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn send_cmd(cmd: UiCmd) -> bool {
    UI_CMD_TX
        .lock()
        .unwrap()
        .as_ref()
        .map(|tx| tx.send(cmd).is_ok())
        .unwrap_or(false)
}

/// 同步候选窗（外壳在 process_key_ex / 光标移动后调用）。
/// x/y 为屏幕坐标（通常取输入光标左下角）。UI 线程未启动或无显示时静默跳过。
pub fn ui_sync(rime_id: RimeSessionId, x: i32, y: i32) {
    // 旧路径无行顶信息：按一个横条高（40 逻辑px × DPI）估算行高
    let est_line = (40.0 * ui_scale()).round() as i32;
    send_cmd(UiCmd::Sync { rime_id, x, y, top: y - est_line });
}

/// 同步候选窗（v8 扩展版）：额外传入光标所在文本行顶边（屏幕坐标），
/// 向上展开时面板底边贴输入行上方、不遮输入行。
pub fn ui_sync_ex(rime_id: RimeSessionId, x: i32, y: i32, top: i32) {
    send_cmd(UiCmd::Sync { rime_id, x, y, top });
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
    PANE_SCREEN_POS.lock().unwrap()[idx] = (x, y);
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

/// 惰性启动 UI 线程（首次 ui_sync 时）。启动失败（无 X 显示等）返回 false，
/// 外壳可回退到宿主候选窗。
pub fn ensure_started() -> bool {
    let mut guard = UI_CMD_TX.lock().unwrap();
    if guard.is_some() {
        ui_log("ensure_started: 已启动，直接返回");
        return true;
    }
    ui_log("ensure_started: 首次，启动 UI 线程");
    let (tx, rx) = std::sync::mpsc::channel();
    let tx_for_thread = tx.clone();
    let ok = std::panic::catch_unwind(|| {
        std::thread::Builder::new()
            .name("heng-ui".into())
            .spawn(move || ui_thread_main(rx, tx_for_thread))
    })
    .is_ok();
    if ok {
        *guard = Some(tx);
        // 给 UI 线程一点初始化时间（X 连接失败会让它退出，下次 sync 会重试）
        std::thread::sleep(Duration::from_millis(50));
        return true;
    }
    false
}

// ---- UI 线程内部 ----

slint::slint! {
    export struct CandCell {
        num: string,
        nw: int,        // 序号实际宽度（实测，避免固定列宽把正文推远）
        text: string,
        hl: bool,
        x: int,
        y: int,
        w: int,
        // 纯表情候选：Slint 画不了彩色 emoji 字形，改用雪碧图贴图
        img: image,
        has-img: bool,
        // 序号隐藏（透明）而不是删掉：保留占位，切行时正文不会左右跳
        num-hidden: bool,
    }
    // 微信输入法式候选窗（单窗口两态，仅宽高与内容不同）：
    // 收起 = 高 40px，只露出流式格子第一行（页 1 候选），右上 ▾ + 菜单（预留）
    // 展开 = 变高，整窗一行行候选词（第一行原内容 + 真实候选 + 同音词），
    //        Flickable 滚动 + 自绘滚动条，按钮消失
    export component CandWindow inherits Window {
        in property <bool> expanded;
        in property <int> panel-width;
        in property <int> panel-height;   // 展开态可视高度
        in property <int> menu-height;    // ☰ 菜单态窗口高度
        in property <int> content-height; // 展开态内容总高（滚动范围）
        in property <[CandCell]> all-cells;
        in property <bool> menu-open; // ☰ 菜单打开（覆盖层显示 符号/常用语/设置）
        in property <int> hl-y;       // 高亮格 y（逻辑 px），变化时滚动跟随
        in property <bool> ascii;     // true = 英文模式（切换提示用）
        in property <int> hint;       // 中英切换瞬态提示：0=无 1=中 2=英
        in property <bool> hint-only; // hint 独占气泡形态：窗口临时缩成胶囊，候选内容全部隐藏
        in property <string> input-text; // 内嵌关时有值（独立字母窗口显示用）
        // 拼音光标：input-text 里光标左侧的那一段，用它的排版宽度定位竖线
        in property <string> letters-prefix;
        // 字母区是否显示在候选窗上方（无字母区时收起条需自己垂直居中）
        in property <bool> show-letters;
        // 收起态首行下移量：条高 34、格高 26，垂直居中需 y=4 而非设计稿的 2，
        // 即补 2×k。右侧 ▾/☰ 按 (条高-28)/2 居中于条区，候选格若不同步补这 2×k
        // 就会与两个按钮差半个格高（用户看到的「选中区域与按钮没水平对齐」）。
        // 展开态不加：多行网格按行距铺满，content-height 由 Rust 侧按行数算。
        in property <length> bar-y-offset: !root.expanded ? root.font-scale * 2px : 0px;
        in property <int> cand-font;  // 候选字号（7 档刻度：14-20，默认 16 = 第 3 档）
        in property <float> font-scale; // 字号缩放系数 k = 字号/14（DPI 式等比）
        // ===== 字母区已内嵌进本窗口 =====
        // 合并成单窗口的原因：原来字母区(win=2)与候选窗(win=0)是两个独立 NSPanel，
        // 每条指令都 DispatchQueue.main.async 派发，两窗帧在主线程队列交替，
        // 重叠区会出现「新旧帧不一致」的中间态 —— 表现为输入时随机冒出一条缝。
        // 合并后一次贴帧，缝隙从根上消失。
        // 字母行高（0 = 不显示字母区）。
        in property <length> letters-row-h: root.show-letters ? root.font-scale * 18px : 0px;
        // —— 自定义配色（源补丁 style/heng_* 直读，不走 librime 部署语义）——
        // 主预览容器背景色
        in property <color> col-container;
        // 选中区域背景色（alpha=0 = 不填充，露出容器底色）
        in property <color> col-hilite-back;
        // 选中区域字体色
        in property <color> col-hilite-text;
        // 未选中候选词字体色（容器转深色时必需，否则深底深字）
        in property <color> col-cand-text;
        // 文字粗细（400 常规 / 500 中黑 / 600 半粗 / 700 加粗）
        in property <int> weight-text: 400;
        in property <int> weight-hilite: 600;
        // —— 文本测宽探针 ——
        // 候选格宽度必须用"真实排版宽度"而不是估算表：估算系数随字号漂移，
        // 字号一改就全员省略号（历史事故）。探针 Text 与候选格同字号、
        // 置于窗口外不参与渲染；preferred-width 即该文本在此字号下的精确宽。
        in property <string> probe-text;
        in property <int> probe-font;
        // 测宽用的字重：默认按最粗量（800），保证加粗的选中格也不会因
        // 实测偏窄而 elide 出省略号（"ok" 这类短英文最容易踩）
        in property <int> probe-weight: 800;
        out property <length> probe-width: ptx.preferred-width;
        out property <length> win-h: root.height;
        ptx := Text {
            x: 0;
            y: -100px;
            text: root.probe-text;
            font-size: root.probe-font * 1px;
            font-weight: root.probe-weight;
        }
        // 字母区光标定位探针：与字母区同字号，量出光标前缀的排版宽度
        lpx := Text {
            x: 0;
            y: -100px;
            text: root.letters-prefix;
            font-size: root.cand-font * 1px;
        }
        width: root.hint-only ? 30px : root.panel-width * 1px;
        height: root.hint-only ? 30px
            : (root.letters-row-h
            + (root.menu-open ? root.menu-height * 1px
            : (root.expanded ? root.panel-height * 1px
            : root.font-scale * 34px)));
        background: transparent;
        // 外层圆角容器：窗口本身透明，圆角靠这层裁出（三形态共用：候选/展开/气泡）
        // 气泡态 = 深色半透明胶囊（白字大字，明暗背景均可读），与候选浅底区分开
        round := Rectangle {
            x: 0;
            y: 0;
            width: parent.width;
            height: parent.height;
        background: root.hint-only ? #404048E6 : root.col-container;
        // 内嵌字母区：贴在容器顶部（原来它是独立悬浮窗口）
        Text {
            x: 10px;
            y: 0;
            width: parent.width - 20px;
            height: root.letters-row-h;
            text: root.input-text;
            color: root.col-cand-text;
            font-size: root.cand-font * 1px;
            vertical-alignment: center;
            overflow: elide;
            visible: root.letters-row-h > 0px && !root.hint-only;
        }
        // 字母区光标：一条 1px 竖线，标出当前编辑到哪个字母（内嵌关时宿主不画）
        if root.letters-row-h > 0px && !root.hint-only: Rectangle {
            x: (10px + lpx.preferred-width) < (parent.width - 12px) ? (10px + lpx.preferred-width) : (parent.width - 12px);
            y: (root.letters-row-h - root.font-scale * 13px) / 2;
            width: 1px;
            height: root.font-scale * 13px;
            background: root.col-cand-text;
        }
        // 字母区内嵌后整个窗口是一个圆角矩形，不再需要「顶部方角」拼接技巧
        border-top-left-radius: root.hint-only ? 10px : root.font-scale * 8px;
        border-top-right-radius: root.hint-only ? 10px : root.font-scale * 8px;
        border-bottom-left-radius: root.hint-only ? 10px : root.font-scale * 8px;
        border-bottom-right-radius: root.hint-only ? 10px : root.font-scale * 8px;
        // 候选词流式格子（两态共用；收起时 40px 窗口只露出第一行）
        flick := Flickable {
            visible: !root.hint-only;
            x: 0;
            y: root.letters-row-h;
            width: parent.width;
            height: parent.height - root.letters-row-h;
            content-height: root.expanded ? root.content-height * 1px : (root.height - root.letters-row-h);
            Rectangle {
                width: parent.width;
                height: root.expanded ? root.content-height * 1px : (root.height - root.letters-row-h);



                for cell[idx] in root.all-cells: Rectangle {
                    x: cell.x * 1px;
                    // 收起态无字母区时补半格下移：设计稿首行 y=2 是为与字母窗
                    // 收紧拼接用的，独立字母区没起来时条内就只剩下 6px 下留白，
                    // 文字重心偏上、与右上角按 (height-h)/2 居中的 ▾/☰ 对不齐。
                    y: cell.y * 1px + root.bar-y-offset;
                    width: cell.w * 1px;
                    height: root.font-scale * 26px;
                    border-radius: root.font-scale * 8px;
                    // 只有选中项有背景药丸，其余纯文字不加底色区分边界
                    background: cell.hl ? root.col-hilite-back : transparent;
                    // 绝对定位（不用 HorizontalLayout：其对齐语义不好控）。
                    // 序号与正文各自占满格高、垂直居中；间距由实测序号宽 + gap 控制
                    property <length> pad-l: root.font-scale * 6px;
                    property <length> pad-r: root.font-scale * 6px;
                    property <length> gap-in: root.font-scale * 3px;
                    Text {
                        // 序号：宽度按本格实际数字实测，空串即不占宽（正文不被推远）
                        x: pad-l;
                        y: 0;
                        width: cell.nw * 1px;
            height: parent.height;
                        text: cell.num;
                        opacity: cell.num-hidden ? 0 : 1;
                        // 与正文同色（原来浅灰/浅蓝在浅底上不显眼）
                        color: cell.hl ? root.col-hilite-text : root.col-cand-text;
                        font-weight: cell.hl ? root.weight-hilite : root.weight-text;
                        font-size: root.font-scale * 11px;
                        vertical-alignment: center;
                    }
                    if cell.has-img: Image {
                        x: pad-l + cell.nw * 1px + gap-in;
                        y: (parent.height - root.font-scale * 20px) / 2;
                        width: root.font-scale * 20px;
                        height: root.font-scale * 20px;
                        source: cell.img;
                    }
                    if !cell.has-img: Text {
                        // 正文：右边界对称留白
                        x: pad-l + cell.nw * 1px + gap-in;
                        y: 0;
                        width: parent.width - pad-l - pad-r - cell.nw * 1px - gap-in;
            height: parent.height;
                        text: cell.text;
                        color: cell.hl ? root.col-hilite-text : root.col-cand-text;
                        font-weight: cell.hl ? root.weight-hilite : root.weight-text;
                        font-size: root.cand-font * 1px;
                        vertical-alignment: center;
                        overflow: elide;
                    }
                    TouchArea {
                        mouse-cursor: pointer;
                        clicked => { root.candidate_clicked(idx); }
                    }
                }
            }
        }



        // 展开态自绘滚动条（thumb 高 = 轨道高 × 可视/内容；位置 clamp 防负坐标）
        property <length> track-h: Math.max(1px, flick.height - 12px);
        property <length> scroll-range: Math.max(1px, root.content-height * 1px - flick.height);
        property <length> thumb-h: Math.min(track-h,
            Math.max(30px, track-h * flick.height
                / Math.max(1px, root.content-height * 1px)));
        if root.expanded && !root.hint-only: Rectangle {
            x: parent.width - root.font-scale * 5px;
            y: root.letters-row-h + root.font-scale * 6px;
            width: root.font-scale * 3px;
            height: track-h;
            border-radius: root.font-scale * 2px;
            background: #d8dce2;
            Rectangle {
                width: parent.width;
                border-radius: root.font-scale * 2px;
                background: #aeb4bd;
                y: Math.min(track-h - thumb-h,
                    Math.max(0px, (track-h - thumb-h)
                        * ((0px - flick.content-y) / scroll-range)));
                height: thumb-h;
            }
        }
        // 收起态右上按钮（▾ 展开 / ☰ 菜单）：均只响应鼠标点击，键盘不进入
        //（→ 到最后一个预选词即展开，不经过图标焦点）
        // 图标用 Path/色块矢量绘制而非字符 "▾"/"☰"：Windows 默认字体缺
        // 这两个码位的字形，软件渲染器不做逐字形回退，会渲染成空白
        if !root.expanded && !root.hint-only: Rectangle {
            x: parent.width - root.font-scale * 58px;
            y: root.letters-row-h
                + (parent.height - root.letters-row-h - root.font-scale * 28px) / 2;
            width: root.font-scale * 26px;
            height: root.font-scale * 28px;
            border-radius: root.font-scale * 8px;
            background: ta_arrow.has-hover ? #e8ebef : transparent;
            // 图形本身也随字号等比缩放（此前固定 8×5，大字号下显得很小）
            Path {
                width: root.font-scale * 8px;
                height: root.font-scale * 5px;
                x: (parent.width - root.font-scale * 8px) / 2;
                y: (parent.height - root.font-scale * 5px) / 2;
                viewbox-width: 8;
                viewbox-height: 5;
                commands: "M 0 0 L 8 0 L 4 5 Z";
                fill: #666666;
            }
            ta_arrow := TouchArea {
                mouse-cursor: pointer;
                clicked => { root.toggle_expand(); }
            }
        }
        if !root.expanded && !root.hint-only: Rectangle {
            x: parent.width - root.font-scale * 30px;
            y: root.letters-row-h
                + (parent.height - root.letters-row-h - root.font-scale * 28px) / 2;
            width: root.font-scale * 26px;
            height: root.font-scale * 28px;
            border-radius: root.font-scale * 8px;
            background: ta_menu.has-hover ? #e8ebef : transparent;
            Rectangle {
                width: root.font-scale * 12px;
                height: root.font-scale * 8px;
                x: (parent.width - root.font-scale * 12px) / 2;
                y: (parent.height - root.font-scale * 8px) / 2;
                Rectangle { y: 0; width: parent.width; height: root.font-scale * 1.5px; background: #666666; }
                Rectangle { y: root.font-scale * 3.25px; width: parent.width; height: root.font-scale * 1.5px; background: #666666; }
                Rectangle { y: root.font-scale * 6.5px; width: parent.width; height: root.font-scale * 1.5px; background: #666666; }
            }
            ta_menu := TouchArea {
                mouse-cursor: pointer;
                clicked => { root.menu_clicked(); }
            }
        }
        // ☰ 菜单覆盖层（表情 / 符号 打开长驻工具窗，设置打开设置窗）
        if root.menu-open && !root.hint-only: Rectangle {
            x: 0;
            y: root.letters-row-h;
            width: parent.width;
            height: parent.height - root.letters-row-h;
            background: root.col-container;
            border-radius: 8px;
            // 空白处点击 → 整窗关闭；垫底（后声明的元素在上层，放在菜单项
            // 之后会把整窗点击吞掉、菜单项永远点不到）
            TouchArea {
                clicked => { root.menu_dismissed(); }
            }
            VerticalLayout {
                padding: 4px;
                spacing: 2px;
                for name[mi] in ["表情", "符号", "设置"]: Rectangle {
                    height: 34px;
                    border-radius: 6px;
                    background: ta-mi.has-hover ? #e8ebef : transparent;
                    HorizontalLayout {
                        padding-left: 12px;
                        alignment: center;
                        Text {
                            text: name;
                            color: root.col-cand-text;
                            font-size: 14px;
                            vertical-alignment: center;
                        }
                    }
                    ta-mi := TouchArea {
                        mouse-cursor: pointer;
                        clicked => { root.menu_item_clicked(mi); }
                    }
                }
            }
        }
        // ↓/↑ 移动高亮后把高亮行滚进可视区（自绘滚动条由 flick.content-y
        // 驱动，自动跟随）。28px = 格子高，6px = 视区上下呼吸边距。
        // 注意：Slint Flickable 的 content-y ≤ 0（向下滚动为负），
        // 可视区顶偏移 = -content-y，底 = -content-y + flick.height。
        // changed 只能监听本元素属性，故用镜像属性间接观察 root.hl-y
        property <int> hl-y-obs: root.hl-y;
        changed hl-y-obs => {
            if (((hl-y-obs * 1px) + 28px) > ((0px - flick.content-y) + flick.height)) {
                // 高亮在视区下方 → 滚到刚好露出（留 6px 呼吸）
                flick.content-y = Math.max(0px - scroll-range,
                    flick.height - ((hl-y-obs * 1px) + 28px + 6px));
            } else if ((hl-y-obs * 1px) < (0px - flick.content-y)) {
                // 高亮在视区上方
                flick.content-y = Math.min(0px, 6px - (hl-y-obs * 1px));
            }
        }
        }
        // 中英切换瞬态提示：气泡态铺满全窗（大字居中），兼容旧横条内嵌形态
        if root.hint > 0: Rectangle {
            x: root.hint-only ? 0 : (parent.width - 120px) / 2;
            y: root.hint-only ? 0px : (root.letters-row-h + 4px);
            width: root.hint-only ? parent.width : 120px;
            height: root.hint-only ? parent.height : 32px;
            border-radius: 8px;
            background: root.hint-only ? transparent : (root.hint == 1 ? #2164f1 : #9aa3ad);
            Text {
                text: root.hint == 1 ? "中" : "英";
                color: #ffffff;
                font-size: 20px;
                horizontal-alignment: center;
                vertical-alignment: center;
            }
        }
        callback candidate_clicked(int);
        callback menu_item_clicked(int);
        callback menu_dismissed();
        callback toggle_expand();
        callback expanded_clicked(int);
        callback menu_clicked();
    }

    // ============================ 设置窗口（S0-S3） ============================
    // 普通可聚焦窗口（与候选窗不同：可激活、带原生标题栏、不透明）。
    // 无键盘需求：全部交互 = 鼠标点击（行选择/拨杆/步进/按钮）。
    export struct SetRow {
        title: string,  // 左侧标题
        sub: string,    // 右侧当前值/说明
        active: bool,   // 当前选中
    }

    component SetBtn {
        in property <string> text;
        callback clicked();
        min-width: 104px;
        height: 32px;
        Rectangle {
            border-radius: 8px;
            background: ta.has-hover ? #dfe6f5 : #e9ebef;
            Text { text: root.text; font-size: 13px; color: #1f2328; }
            ta := TouchArea { mouse-cursor: pointer; clicked => { root.clicked(); } }
        }
    }

    export component SettingsWindow inherits Window {
        in property <int> page;
        in property <[string]> nav-names;
        in property <string> head-text;
        in property <[SetRow]> page-rows;
        in property <int> pack-count;   // 页5：前几条是词库（带启停胶囊）
        in property <int> font-size;
        in property <bool> inline-preedit;
        in property <bool> ascii-punct;
        // 页4 候选：显示层两个功能位（core 功能位，不是 rime option）
        in property <bool> english-priority;
        in property <bool> emoji-candidates;
        in property <string> about-lines;
        // —— 自定义配色页 ——
        in property <[color]> color-vals;   // 4 项当前色（顺序：容器/选中底/选中字/候选字）
        in property <[string]> color-labels;
        in property <bool> picker-open;     // 取色面板是否展开
        in property <int> picker-target;     // 正在编辑第几项（0-3）
        in property <bool> picker-allow-transparent; // 该项是否允许"不填充"
        // HSV 取色器：色相 0-360，饱和/明度 0-100
        in property <float> pick-h;
        in property <float> pick-s;
        in property <float> pick-v;
        in property <[color]> hue-bar;      // 色相条 24 段（固定，不随 s/v 变）
        in property <[color]> sv-grid;      // SV 方块 COLS×ROWS 格（随色相重算）
        in property <int> sv-cols;
        in property <int> sv-rows;
        in property <color> pick-preview;    // 当前 hsv 合成的预览色
    in property <string> pick-preview-hex; // 同色hex 文本（面板右下角显示）
    in property <bool> picker-is-transparent; // 当前项是否已处于「不填」态
        // —— 同步页（账号录入走 CLI，本页只展示状态/开关/动作）——
        in property <string> sync-server;    // 服务器地址（未配置为空串）
        in property <string> sync-account;   // 账号（未登录为空串）
        in property <string> sync-state;     // 状态人话：未配置/待同步/同步中…/正常/失败/等待空闲
        in property <string> sync-detail;    // 设备号 + 上次同步 + 收发计数 / 错误信息
        in property <bool> sync-enabled;     // 同步开关
        in property <bool> sync-configured;  // 是否已登录（地址 + 令牌俱全）
        callback nav_clicked(int);
        callback row_clicked(int);
        callback pack_toggled(int);      // 点词库行的启用/停用胶囊
        callback toggle_clicked(string);
        callback scale_clicked(float); // 参数 = 点击位置占轨道比例 0-1
        callback action_clicked(string);
        callback close_clicked();
        callback color_row_clicked(int);   // 点某个色块行 → 开取色器
        callback pick_hsv(float, float, float); // 拖拽取色（h/s/v），实时应用
        callback pick_transparent();             // 点「不填充」
        callback color_reset(int);               // 参数 = 行号，恢复该项默认

        width: 640px;
        height: 480px;
        background: #f7f8fa;

        // 左侧导航
        Rectangle {
            x: 0; y: 0; width: 148px; height: parent.height;
            background: #eef0f4;
            VerticalLayout {
                padding: 12px;
                spacing: 6px;
                for nav[n] in root.nav-names: Rectangle {
                    height: 38px;
                    border-radius: 8px;
                    background: root.page == n ? #2164f1 : (nta.has-hover ? #e2e5ea : transparent);
                    HorizontalLayout {
                        padding-left: 14px;
                        alignment: center;
                        Text { text: nav; font-size: 14px; color: root.page == n ? #ffffff : #1f2328; vertical-alignment: center; }
                    }
                    nta := TouchArea { mouse-cursor: pointer; clicked => { root.nav_clicked(n); } }
                }
            }
        }
        // 页头说明
        Text {
            x: 164px; y: 16px; width: parent.width - 216px;
            text: root.head-text; font-size: 13px; color: #888d95;
            overflow: elide; vertical-alignment: center;
        }
        // 关闭（× 为 U+00D7，中文字体必有字形）
        Rectangle {
            x: parent.width - 40px; y: 10px; width: 28px; height: 28px;
            border-radius: 14px;
            background: cta.has-hover ? #e0e3e8 : transparent;
            Text { text: "×"; font-size: 18px; color: #666666; }
            cta := TouchArea { mouse-cursor: pointer; clicked => { root.close_clicked(); } }
        }
        // 内容区（可滚动）
        Flickable {
            x: 164px; y: 46px;
            width: parent.width - 182px;
            height: parent.height - 62px;
            VerticalLayout {
                // 钉死 = 视口宽：否则内容宽度被最宽子行的 preferred 撑宽，
                // 所有行跟着变宽，右侧胶囊被视口裁掉
                width: parent.width;
                spacing: 6px;
                // —— 页2 外观：面板 → 预览 → 四项色块 → 拨杆 → 字号 ——
                // 顺序按「视口高度倒排」：内容区只有 ~418px，取色面板 + 预览 +
                // 四行色块正好放得下，拨杆与字号在下方（可滚动看到）。
                // 反过来排（面板在末位）会溢出到滚动区外 —— 表现为「点改色后
                // 内容错位一下，面板看不到」。
                if root.page == 1 && root.picker-open: Rectangle {
                    // 高度 = 头部 24 + SV 方块 150 + 间隙 8 + 色相条 22 + 间隙 10
                    // + 预览行 28 + 内边距 = 274
                    height: 274px; border-radius: 8px; background: #ffffff;
                    // 头部
                    Text {
                        x: 12px; y: 10px; width: 200px; height: 20px;
                        text: root.color-labels[root.picker-target];
                        font-size: 13px; color: #1f2328;
                        vertical-alignment: center; overflow: elide;
                    }
                    Text {
                        x: parent.width - 148px; y: 10px; width: 112px; height: 20px;
                        text: "拖动取色"; font-size: 12px; color: #999999;
                        horizontal-alignment: right; vertical-alignment: center;
                    }
                    Rectangle {
                        x: parent.width - 32px; y: 10px;
                        width: 20px; height: 20px; border-radius: 10px;
                        background: pct.has-hover ? #e0e3e8 : transparent;
                        Text { text: "×"; font-size: 15px; color: #666666; }
                        pct := TouchArea { clicked => { root.color_row_clicked(-1); } }
                    }
                    // SV 方块：横向 = 饱和度 0→100，纵向 = 明度 100→0。
                    // 格子颜色由 Rust 侧按当前色相算好塞进 model（色相变了整块重算）。
                    Rectangle {
                        x: 12px; y: 36px; width: 348px; height: 150px;
                        border-radius: 6px; border-width: 1px; border-color: #d8dce2;
                        clip: true;
                        for sc[k] in root.sv-grid: Rectangle {
                            x: Math.mod(k, root.sv-cols) * (348px / root.sv-cols);
                            y: Math.floor(k / root.sv-cols) * (150px / root.sv-rows);
                            width: 348px / root.sv-cols + 1px;
                            height: 150px / root.sv-rows + 1px;
                            background: sc;
                        }
                        // 当前位置指示圈（白描边 + 黑描边双层，任何底色上都看得见）
                        Rectangle {
                            x: root.pick-s * 3.48px - 5px;
                            y: (100.0 - root.pick-v) * 1.5px - 5px;
                            width: 10px; height: 10px; border-radius: 5px;
                            border-width: 2px; border-color: #ffffff;
                            background: #00000000;
                        }
                        Rectangle {
                            x: root.pick-s * 3.48px - 6px;
                            y: (100.0 - root.pick-v) * 1.5px - 6px;
                            width: 12px; height: 12px; border-radius: 6px;
                            background: #00000000;
                            border-width: 1px; border-color: #00000060;
                        }
                        sva := TouchArea {
                            mouse-cursor: crosshair;
                            moved => {
                                root.pick_hsv(root.pick-h,
                                    self.mouse-x / self.width * 100.0,
                                    100.0 - self.mouse-y / self.height * 100.0);
                            }
                            clicked => {
                                root.pick_hsv(root.pick-h,
                                    self.mouse-x / self.width * 100.0,
                                    100.0 - self.mouse-y / self.height * 100.0);
                            }
                        }
                    }
                    // 色相条：24 段固定色相
                    Rectangle {
                        x: 12px; y: 194px; width: 348px; height: 22px;
                        border-radius: 5px; border-width: 1px; border-color: #d8dce2;
                        clip: true;
                        for hc[k] in root.hue-bar: Rectangle {
                            x: k * (348px / 36);
                            y: 0;
                            width: 348px / 36 + 1px;
                            height: 22px;
                            background: hc;
                        }
                        // 指示条
                        Rectangle {
                            x: root.pick-h / 360.0 * 348px - 2px; y: 0;
                            width: 4px; height: 22px;
                            border-width: 1px; border-color: #ffffff;
                            background: #00000000;
                        }
                        Rectangle {
                            x: root.pick-h / 360.0 * 348px - 3px; y: 0;
                            width: 6px; height: 22px;
                            border-width: 1px; border-color: #00000080;
                            background: #00000000;
                        }
                        hua := TouchArea {
                            mouse-cursor: crosshair;
                            moved => {
                                root.pick_hsv(self.mouse-x / self.width * 360.0,
                                    root.pick-s, root.pick-v);
                            }
                            clicked => {
                                root.pick_hsv(self.mouse-x / self.width * 360.0,
                                    root.pick-s, root.pick-v);
                            }
                        }
                    }
                    // 底部：当前色预览 + 不填充 + 常用色快捷
                    Rectangle {
                        x: 12px; y: 226px; width: 48px; height: 28px;
                        border-radius: 6px;
                        background: root.pick-preview;
                        border-width: 1px; border-color: #d8dce2;
                    }
                    // 恒为 true（四项都允许透明）—— 保留属性是因为「不填」需要知道当前项
                    // 是否已处于透明态，以便高亮；将来若再收窄某项，这里不用改 UI
                    if root.picker-allow-transparent: Rectangle {
                        x: 68px; y: 226px; width: 56px; height: 28px;
                        border-radius: 6px;
                        background: root.picker-is-transparent ? #2164f1 : #ffffff;
                        border-width: 1px; border-color: #c9ced6;
                        Path {
                            width: 16px; height: 16px; x: 6px; y: 6px;
                            viewbox-width: 16; viewbox-height: 16;
                            commands: "M 0 16 L 16 0";
                            stroke: root.picker-is-transparent ? #ffffff : #b8bec7;
                            stroke-width: 2px;
                        }
                        Text {
                            x: 24px; y: 0; width: 28px; height: parent.height;
                            text: "不填"; font-size: 11px;
                            color: root.picker-is-transparent ? #ffffff : #6b7280;
                            vertical-alignment: center;
                        }
                        ptt := TouchArea {
                            mouse-cursor: pointer;
                            clicked => { root.pick_transparent(); }
                        }
                    }
                    // 当前取到的 hex —— 比重复「拖动取色」提示有用
                    Text {
                        x: parent.width - 132px; y: 226px; width: 120px; height: 28px;
                        text: root.pick-preview-hex; font-size: 11px; color: #9aa0a8;
                        font-family: "Consolas";
                        horizontal-alignment: right; vertical-alignment: center;
                    }
                }
                // —— 页2 外观：自定义配色（预览 + 四项色块 + 固定色板） ——
                // 预览条：等比缩略候选窗（容器底 + 选中格 + 未选中格），
                // 改色即时可见，不必关窗去候选窗核对
                if root.page == 1: Rectangle {
                    height: 76px; border-radius: 8px; background: #e8ebef;
                    // 迷你候选窗容器
                    Rectangle {
                        x: 14px; y: 12px; width: 220px; height: 52px;
                        border-radius: 8px;
                        background: root.color-vals[0];
                        // 选中格（背景 alpha=0 时自然透出容器底 = 不填充）
                        Rectangle {
                            x: 8px; y: 10px; width: 96px; height: 32px;
                            border-radius: 8px;
                            background: root.color-vals[1];
                            Text {
                                text: "1 你好"; font-size: 14px;
                                color: root.color-vals[2];
                                vertical-alignment: center; horizontal-alignment: center;
                            }
                        }
                        // 未选中格
                        Text {
                            x: 116px; y: 10px; width: 96px; height: 32px;
                            text: "2 您好"; font-size: 14px;
                            color: root.color-vals[3];
                            vertical-alignment: center; horizontal-alignment: center;
                        }
                    }
                    Text {
                        x: 248px; y: 12px; width: parent.width - 262px; height: 52px;
                        text: "实时预览"; font-size: 13px; color: #6b7280;
                        vertical-alignment: center; wrap: word-wrap;
                    }
                }
                // 四个可配色项（点击行 → 展开取色面板）。
                // 注意：Slint 的 `if cond: for x in y:` 语法非法，for 只能跟
                // 单个 for/if/repeat 作为子元素，所以守卫必须写成for 自己的
                // 条件表达式 `for x in (cond ? y : [])`——早期漏写 page 判据，
                // 导致这四行出现在所有 6 个页面
                for ci[i] in (root.page == 1 ? 4 : 0): Rectangle {
                    height: 44px; border-radius: 8px;
                    background: cta-ci.has-hover ? #eceef2 : #ffffff;
                    // 绝对定位，不用 HorizontalLayout：布局里Text 的
                    // horizontal-stretch 语义吃掉了显式 width，标题会被推到
                    // 中间（实测 horizontal-stretch:0 + width 仍无效）
                    Text {
                        x: 12px; y: 0; width: 150px; height: parent.height;
                        text: root.color-labels[i];
                        font-size: 14px; color: #1f2328;
                        vertical-alignment: center; overflow: elide;
                    }
                    // 当前色块：透明项画白底（下方无内容 = 不填充）
                    Rectangle {
                        x: parent.width - 116px; y: 10px;
                        width: 40px; height: 24px; border-radius: 6px;
                        background: root.color-vals[i].alpha == 0 ? #ffffff : root.color-vals[i];
                        border-width: 1px; border-color: #d8dce2;
                    }
                    Rectangle {
                        x: parent.width - 66px; y: 10px;
                        width: 44px; height: 24px; border-radius: 6px;
                        background: root.picker-target == i && root.picker-open ? #2164f1 : #e9ebef;
                        Text {
                            text: "改色"; font-size: 12px; color: #ffffff;
                            vertical-alignment: center; horizontal-alignment: center;
                        }
                    }
                    cta-ci := TouchArea { mouse-cursor: pointer; clicked => { root.color_row_clicked(i); } }
                }
                if root.page == 1: Rectangle {
                    height: 44px; border-radius: 8px; background: #ffffff;
                    HorizontalLayout {
                        padding-left: 12px; padding-right: 12px; spacing: 8px;
                        Text { text: "拼音内嵌（编码上屏前显示在输入行）"; font-size: 14px; color: #1f2328; vertical-alignment: center; overflow: elide; }
                        Rectangle { horizontal-stretch: 1; }
                        Rectangle {
                            width: 40px; height: 22px; border-radius: 11px; y: 11px;
                            background: root.inline-preedit ? #2164f1 : #c9ced6;
                            Rectangle {
                                x: root.inline-preedit ? 20px : 2px; y: 2px;
                                width: 18px; height: 18px; border-radius: 9px;
                                background: #ffffff;
                            }
                        }
                    }
                    ita := TouchArea { clicked => { root.toggle_clicked("inline"); } }
                }
                if root.page == 1: Rectangle {
                    height: 68px; border-radius: 8px; background: #ffffff;
                    Text {
                        x: 12px; y: 0; width: 76px; height: parent.height;
                        text: "候选字号"; font-size: 14px; color: #1f2328;
                        vertical-alignment: center;
                    }
                    // 7 档刻度（14-20px），最小/默认/最大标签在 1/3/7 刻度下
                    Rectangle {
                        x: 104px; y: 8px;
                        width: parent.width - 124px; height: 52px;
                        Rectangle { // 轨道
                            y: 12px; width: parent.width; height: 2px;
                            background: #e0e3e8;
                        }
                        for t[i] in 7: Rectangle { // 刻度
                            x: parent.width * i / 6 - 3px;
                            y: 9px; width: 6px; height: 8px; border-radius: 1px;
                            background: #c9ced6;
                        }
                        Rectangle { // 滑块
                            x: parent.width * (root.font-size - 14) / 6 - 8px;
                            y: 5px; width: 16px; height: 16px; border-radius: 8px;
                            background: #2164f1;
                        }
                        Text { x: 0; y: 30px; width: 40px; text: "最小"; font-size: 11px; color: #999999; horizontal-alignment: center; }
                        Text { x: parent.width * 2 / 6 - 20px; y: 30px; width: 40px; text: "默认"; font-size: 11px; color: #999999; horizontal-alignment: center; }
                        Text { x: parent.width - 40px; y: 30px; width: 40px; text: "最大"; font-size: 11px; color: #999999; horizontal-alignment: center; }
                        sta := TouchArea {
                            clicked => { root.scale_clicked(self.mouse-x / self.width); }
                        }
                    }
                }
                for row[r] in root.page-rows: Rectangle {
                    height: 44px;
                    border-radius: 8px;
                    background: row.active ? #dfe9fd : (rta.has-hover ? #eceef2 : #ffffff);
                    HorizontalLayout {
                        padding-left: 12px; padding-right: 12px; spacing: 8px;
                        alignment: center;
                        Text { text: row.title; font-size: 14px; color: #1f2328; vertical-alignment: center; overflow: elide; }
                        Rectangle { horizontal-stretch: 1; }
                        Text { text: row.sub; font-size: 12px; color: #999999; vertical-alignment: center; overflow: elide; }
                        // 布局会把子项纵向拉满行高，所以外层只做占位，内层绝对定位居中
                        if root.page == 5 && r < root.pack-count: Rectangle {
                            width: 52px;
                            Rectangle {
                                y: (parent.height - 22px) / 2;
                                width: 52px; height: 22px; border-radius: 11px;
                                background: row.active ? #2164f1 : #c9ced6;
                                Text {
                                    text: row.active ? "已启用" : "已停用";
                                    font-size: 11px;
                                    color: #ffffff;
                                    horizontal-alignment: center;
                                    vertical-alignment: center;
                                }
                                pta := TouchArea { mouse-cursor: pointer; clicked => { root.pack_toggled(r); } }
                            }
                        }
                    }
                    rta := TouchArea { mouse-cursor: pointer; clicked => { root.row_clicked(r); } }
                }
                // —— 页3 标点：实时切换 ——
                if root.page == 3: Rectangle {
                    height: 44px; border-radius: 8px; background: #ffffff;
                    HorizontalLayout {
                        padding-left: 12px; padding-right: 12px; spacing: 8px;
                        Text { text: "半角标点模式（立即生效）"; font-size: 14px; color: #1f2328; vertical-alignment: center; }
                        Rectangle { horizontal-stretch: 1; }
                        Rectangle {
                            width: 40px; height: 22px; border-radius: 11px; y: 11px;
                            background: root.ascii-punct ? #2164f1 : #c9ced6;
                            Rectangle {
                                x: root.ascii-punct ? 20px : 2px; y: 2px;
                                width: 18px; height: 18px; border-radius: 9px;
                                background: #ffffff;
                            }
                        }
                    }
                    pta3 := TouchArea { clicked => { root.toggle_clicked("punct"); } }
                }
                // —— 页4 候选：两个显示层功能位，拨杆即时生效（不重部署）——
                // 与 macOS 设置助手的「候选」页同名同义，值存 heng_options.yaml 的
                // heng/ 前缀（core 功能位，不灌 librime）。
                if root.page == 4: Rectangle {
                    height: 44px; border-radius: 8px; background: #ffffff;
                    HorizontalLayout {
                        padding-left: 12px; padding-right: 12px; spacing: 8px;
                        Text { text: "英文词优先"; font-size: 14px; color: #1f2328; vertical-alignment: center; }
                        Rectangle { horizontal-stretch: 1; }
                        Text { text: "整串是英文单词时把英文顶到第一"; font-size: 12px; color: #999999; vertical-alignment: center; overflow: elide; }
                        Rectangle {
                            width: 40px; height: 22px; border-radius: 11px; y: 11px;
                            background: root.english-priority ? #2164f1 : #c9ced6;
                            Rectangle {
                                x: root.english-priority ? 20px : 2px; y: 2px;
                                width: 18px; height: 18px; border-radius: 9px;
                                background: #ffffff;
                            }
                        }
                    }
                    epa := TouchArea { mouse-cursor: pointer; clicked => { root.toggle_clicked("english"); } }
                }
                if root.page == 4: Rectangle {
                    height: 44px; border-radius: 8px; background: #ffffff;
                    HorizontalLayout {
                        padding-left: 12px; padding-right: 12px; spacing: 8px;
                        Text { text: "表情候选"; font-size: 14px; color: #1f2328; vertical-alignment: center; }
                        Rectangle { horizontal-stretch: 1; }
                        Text { text: "命中词后插一个对应表情"; font-size: 12px; color: #999999; vertical-alignment: center; overflow: elide; }
                        Rectangle {
                            width: 40px; height: 22px; border-radius: 11px; y: 11px;
                            background: root.emoji-candidates ? #2164f1 : #c9ced6;
                            Rectangle {
                                x: root.emoji-candidates ? 20px : 2px; y: 2px;
                                width: 18px; height: 18px; border-radius: 9px;
                                background: #ffffff;
                            }
                        }
                    }
                    mpa := TouchArea { mouse-cursor: pointer; clicked => { root.toggle_clicked("emoji"); } }
                }
                // —— 页5 词库：只留导入；部署/目录/备份归「服务」页 ——
                if root.page == 5: HorizontalLayout {
                    height: 40px; spacing: 8px;
                    SetBtn { text: "导入词库"; clicked => { root.action_clicked("import-dict"); } }
                    Rectangle { horizontal-stretch: 1; }
                }
                // —— 页6 服务：原托盘/语言栏菜单里搬过来的运维类功能 ——
                // 分三组：服务生命周期 / 数据与部署 / 目录与诊断。
                // 每组一个标题行 + 一行按钮，语义与旧菜单的四组对应。
                if root.page == 6: Rectangle {
                    // 分组标题：裸 Text 放进 VerticalLayout 会被拉伸占满剩余高度
                    // （实测留出大片空白），故显式钉高 + 内部 Text 垂直居中
                    height: 22px;
                    Text {
                        x: 2px; y: 0; width: parent.width; height: parent.height;
                        text: "服务"; font-size: 12px; color: #9aa0a8;
                        vertical-alignment: center;
                    }
                }
                if root.page == 6: HorizontalLayout {
                    height: 40px; spacing: 8px;
                    SetBtn { text: "重启算法服务"; clicked => { root.action_clicked("restart-service"); } }
                    SetBtn { text: "退出算法服务"; clicked => { root.action_clicked("quit-service"); } }
                    Rectangle { horizontal-stretch: 1; }
                }
                if root.page == 6: Rectangle {
                    height: 22px;
                    Text {
                        x: 2px; y: 0; width: parent.width; height: parent.height;
                        text: "数据与部署"; font-size: 12px; color: #9aa0a8;
                        vertical-alignment: center;
                    }
                }
                if root.page == 6: HorizontalLayout {
                    height: 40px; spacing: 8px;
                    SetBtn { text: "重新部署"; clicked => { root.action_clicked("redeploy"); } }
                    SetBtn { text: "备份用户词典"; clicked => { root.action_clicked("backup"); } }
                    SetBtn { text: "词典管理"; clicked => { root.action_clicked("dict"); } }
                    Rectangle { horizontal-stretch: 1; }
                }
                if root.page == 6: Rectangle {
                    height: 22px;
                    Text {
                        x: 2px; y: 0; width: parent.width; height: parent.height;
                        text: "目录与诊断"; font-size: 12px; color: #9aa0a8;
                        vertical-alignment: center;
                    }
                }
                if root.page == 6: HorizontalLayout {
                    height: 40px; spacing: 8px;
                    SetBtn { text: "打开用户目录"; clicked => { root.action_clicked("open-user"); } }
                    SetBtn { text: "打开程序目录"; clicked => { root.action_clicked("open-install"); } }
                    SetBtn { text: "打开日志目录"; clicked => { root.action_clicked("open-log"); } }
                    Rectangle { horizontal-stretch: 1; }
                }
                // —— 页7 同步 ——
                // 账号录入不在设置窗做（设置窗无键盘输入通路）：走 CLI
                // `heng-cli sync login <地址> <用户名>`，密码经 stdin 或第三参数。
                // 本页只承载状态卡、开关、两个动作与登录指引。
                if root.page == 7: Rectangle {
                    height: 118px; border-radius: 8px; background: #ffffff;
                    HorizontalLayout {
                        padding: 12px;
                        spacing: 12px;
                        VerticalLayout {
                            spacing: 6px;
                            Text { text: "服务器"; font-size: 13px; color: #9aa0a8; vertical-alignment: center; }
                            Text { text: "账号"; font-size: 13px; color: #9aa0a8; vertical-alignment: center; }
                            Text { text: "状态"; font-size: 13px; color: #9aa0a8; vertical-alignment: center; }
                        }
                        VerticalLayout {
                            spacing: 6px;
                            Text {
                                text: root.sync-server == "" ? "未配置" : root.sync-server;
                                font-size: 13px; color: #1f2328; vertical-alignment: center;
                                overflow: elide;
                            }
                            Text {
                                // 退出登录后 username 保留作回显，登录态以
                                // sync-configured（地址 + 令牌俱全）为准
                                text: root.sync-configured ? root.sync-account : "未登录";
                                font-size: 13px; color: #1f2328; vertical-alignment: center;
                                overflow: elide;
                            }
                            Text {
                                text: root.sync-state;
                                font-size: 13px; vertical-alignment: center; overflow: elide;
                                color: root.sync-state == "失败" ? #d93025
                                    : (root.sync-state == "正常" ? #1e8e3e : #1f2328);
                            }
                        }
                    }
                }
                if root.page == 7: Rectangle {
                    height: 44px; border-radius: 8px; background: #ffffff;
                    HorizontalLayout {
                        padding-left: 12px; padding-right: 12px; spacing: 8px;
                        alignment: center;
                        Text { text: "启用同步"; font-size: 14px; color: #1f2328; vertical-alignment: center; }
                        Rectangle { horizontal-stretch: 1; }
                        Rectangle {
                            width: 40px; height: 22px; border-radius: 11px; y: 11px;
                            background: root.sync-enabled ? #2164f1 : #c9ced6;
                            Rectangle {
                                x: root.sync-enabled ? 20px : 2px; y: 2px;
                                width: 18px; height: 18px; border-radius: 9px;
                                background: #ffffff;
                            }
                        }
                    }
                    sta6 := TouchArea { clicked => { root.toggle_clicked("sync"); } }
                }
                if root.page == 7: HorizontalLayout {
                    height: 40px; spacing: 8px;
                    SetBtn { text: "立即同步"; clicked => { root.action_clicked("sync-now"); } }
                    SetBtn { text: "退出登录"; clicked => { root.action_clicked("sync-logout"); } }
                    Rectangle { horizontal-stretch: 1; }
                }
                if root.page == 7: Rectangle {
                    min-height: 96px; border-radius: 8px; background: #ffffff;
                    HorizontalLayout {
                        padding: 12px;
                        Text {
                            text: "登录：heng-cli sync login <服务器地址> <用户名>\n密码留空时从 stdin 读取（不回显）。\n\n" + root.sync-detail;
                            font-size: 12px; color: #666666;
                            wrap: word_wrap;
                            vertical-alignment: center;
                        }
                    }
                }
                // —— 页8 关于 ——
                if root.page == 8: Rectangle {
                    min-height: 120px; border-radius: 8px; background: #ffffff;
                    HorizontalLayout {
                        padding: 12px;
                        Text {
                            text: root.about-lines;
                            font-size: 13px; color: #1f2328;
                            wrap: word_wrap;
                            vertical-alignment: center;
                        }
                    }
                }
            }
        }
    }


// 工具面板：长驻独立窗口。表情窗与符号窗共用同一组件，差异全部走属性：
// 列数 / 行数 / 网格位置与尺寸 / 是否显示分类栏 / 是否显示「常用」行。
// 两个窗口都没有一级 tab：每个窗口只放一种内容，顶部固定一行常用（不随滚动）。
// ===== 截图选区覆盖窗（Linux 自绘，对齐 macOS ScreenshotOverlay）=====
// 全屏展示冻结的屏幕截图；拖拽选区后点「完成」保存。窗口 override-redirect、
// 置顶、不参与焦点管理。
export component ShotOverlay inherits Window {
    in property <image> shot;
    in property <bool> has-sel;
    in property <length> sel-x;
    in property <length> sel-y;
    in property <length> sel-w;
    in property <length> sel-h;
    // ---- 选中的注释：蓝色虚线框（对齐 macOS drawSelectionIndicator）----
    in property <bool> ann-sel-on;
    in property <length> ann-sel-x;
    in property <length> ann-sel-y;
    in property <length> ann-sel-w;
    in property <length> ann-sel-h;
    in property <string> size-text;
    // ---- 左上信息条：宽 × 高 + 圆角（对齐 macOS infoBar）----
    in property <bool> info-on;
    in property <length> ib-x;
    in property <length> ib-y;
    in property <int> corner;
    in property <string> corner-text;
    callback size_click();
    callback radius_click(float);
    // ---- 尺寸编辑浮条（macOS sizeEditorRect：信息条上方再弹一条）----
    in property <bool> size-edit-on;
    in property <length> se-x;
    in property <length> se-y;
    in property <string> se-w-text;
    in property <string> se-h-text;
    in property <int> se-field;
    in property <bool> se-caret-on;
    in property <length> se-caret-x;
    callback se_pick_field(int);
    callback se_confirm();
    // ---- 取字结果面板（对齐 macOS TextResultPanel）----
    in property <bool> ocr-on;
    in property <length> ocr-x;
    in property <length> ocr-y;
    in property <length> ocr-w;
    in property <length> ocr-h;
    in property <length> ocr-img-x;
    in property <length> ocr-img-y;
    in property <length> ocr-img-w;
    in property <length> ocr-img-h;
    in property <length> ocr-text-x;
    in property <length> ocr-text-y;
    in property <length> ocr-text-w;
    in property <length> ocr-text-h;
    in property <image> ocr-img;
    in property <string> ocr-text;
    in property <string> ocr-status;
    in property <bool> ocr-status-on;
    in property <bool> ocr-copy-on;
    // 等待识别：右侧文字区显示转圈动画 + 「识别中…」
    in property <bool> ocr-waiting;
    in-out property <float> ocr-spin;
    callback ocr_btn(int);

    // 转圈动画的每点透明度：索引 = 当前「头」时最亮，往后每格暗 0.12
    function ring-opacity(i: int) -> float {
        return 1.0 - Math.mod(root.ocr-spin - i + 8, 8) * 0.12;
    }
    callback panel_drag();
    callback ptr-down(length, length, int);
    callback ptr-move(length, length);
    callback ptr-up(length, length);
    callback confirm();
    callback cancel();
    callback save_folder();
    callback tool_clicked(int);
    in property <int> tool;
    // ---- 二级工具条 ----
    in property <length> sb-x;
    in property <length> sb-y;
    in property <length> sb-w;
    in property <float> lw-ratio;
    in property <float> block-ratio;
    in property <float> font-ratio;
    in property <string> lw-text;
    in property <string> block-text;
    in property <string> font-text;
    in property <int> shape-kind;
    in property <bool> shape-filled;
    in property <bool> mosaic-blur;
    in property <bool> mosaic-brush;
    in property <color> pen-color;
    in property <color> text-color;
    in property <bool> text-fill-on;
    in property <color> text-fill-color;
    // ---- 三级：颜色板 ----
    // ---- 文字工具 ----
    in property <bool> edit-on;
    in property <length> edit-x;
    in property <length> edit-y;
    in property <length> edit-size;
    in property <color> edit-color;
    in property <bool> edit-fill-on;
    in property <color> edit-fill-color;
    in property <length> edit-w;
    in property <length> edit-h;
    in property <string> edit-text;
    // ---- 工具悬浮提示（对齐 macOS updateTip / drawTip）----
    in property <bool> tip-on;
    in property <string> tip-text;
    in property <length> tip-x;
    in property <length> tip-y;
    in property <length> tip-w;
    in property <length> tip-h;
    in property <bool> palette-open;
    in property <length> pal-x;
    in property <length> pal-y;
    in property <[color]> pal-colors;
    in property <int> pal-count;
    in property <int> pal-sel;
    in property <bool> pal-first-none;
    in property <image> img-rainbow;
    in property <image> img-white;
    in property <image> img-black;
    // ---- 自定义取色 ----
    in property <bool> custom-open;
    in property <length> custom-x;
    in property <length> custom-y;
    in property <color> hue-color;
    in property <color> chip-color;
    in property <string> hex-text;
    in property <float> sv-sat;
    in property <float> sv-bright;
    in property <float> hue-ratio;
    callback custom_sv(float, float);
    callback custom_hue(float);
    callback sb_click(int);
    callback sb_slider(int, float);
    callback palette_pick(int);
    // 工具条图标（core/src/icons/*.png，2x 预渲染）
    in property <image> ic-shape;
    in property <image> ic-arrow;
    in property <image> ic-pen;
    in property <image> ic-text;
    in property <image> ic-mosaic;
    in property <image> ic-undo;
    in property <image> ic-ocr;
    in property <image> ic-cancel;
    in property <image> ic-save;
    in property <image> ic-done;
    in property <length> screen-w;
    in property <length> screen-h;

    width: root.screen-w;
    height: root.screen-h;
    background: transparent;

    // 取字面板模式下窗口缩成面板大小，冻结图不画（背后就是桌面，与 macOS 一致）
    if !root.ocr-on: Image {
        source: root.shot;
        x: 0; y: 0;
        width: parent.width;
        height: parent.height;
    }

    // 全屏指针层：必须早于按钮声明（Slint 后声明的元素在上层），
    // 否则会把「完成 / 取消」的点击吞掉。
    ta := TouchArea {
        pointer-event(event) => {
            if (event.kind == PointerEventKind.down) {
                root.ptr-down(ta.mouse-x, ta.mouse-y, 0);
            } else if (event.kind == PointerEventKind.move) {
                root.ptr-move(ta.mouse-x, ta.mouse-y);
            } else if (event.kind == PointerEventKind.up) {
                root.ptr-up(ta.mouse-x, ta.mouse-y);
            }
        }
    }

    // 文字工具：输入中的文字预览（落笔点在 edit-x/edit-y）。
    // 有底色时先铺一块和提交后同样大小的圆角底，所见即所得。
    if root.edit-on && root.edit-fill-on: Rectangle {
        x: root.edit-x - 4px;
        y: root.edit-y - root.edit-size - 4px;
        width: root.edit-w;
        height: root.edit-h;
        border-radius: 2px;
        background: root.edit-fill-color;
    }
    if root.edit-on: Text {
        x: root.edit-x;
        y: root.edit-y - root.edit-size;
        text: root.edit-text + "|";
        font-size: root.edit-size;
        // 和落字用的烘焙字体保持一致，减少提交前后的观感差
        font-family: "Noto Sans CJK SC";
        color: root.edit-color;
    }

    // 选区外压暗（四块，避免整层覆盖把图也压暗）
    if !root.ocr-on: Rectangle {
        x: 0; y: 0;
        width: parent.width;
        height: root.has-sel ? root.sel-y : parent.height;
        background: #00000073;
    }
    Rectangle {
        x: 0; y: root.has-sel ? root.sel-y : 0;
        width: root.has-sel ? root.sel-x : 0;
        height: root.has-sel ? root.sel-h : 0;
        background: #00000073;
    }
    Rectangle {
        x: root.has-sel ? root.sel-x + root.sel-w : parent.width;
        y: root.has-sel ? root.sel-y : 0;
        width: root.has-sel ? parent.width - (root.sel-x + root.sel-w) : 0;
        height: root.has-sel ? root.sel-h : 0;
        background: #00000073;
    }
    Rectangle {
        x: 0; y: root.has-sel ? root.sel-y + root.sel-h : 0;
        width: parent.width;
        height: root.has-sel ? parent.height - (root.sel-y + root.sel-h) : 0;
        background: #00000073;
    }

    if root.has-sel: Rectangle {
        x: root.sel-x; y: root.sel-y;
        width: root.sel-w; height: root.sel-h;
        border-width: 1px;
        border-color: #ffffff;
        border-radius: root.corner * 1px;
        background: transparent;
    }
    // 选中注释的高亮框：macOS 用 1.5px 蓝色虚线，这里用细边 + 半透明底，
    // Slint 软渲染没有虚线描边，实线更稳。
    if root.ann-sel-on: Rectangle {
        x: root.ann-sel-x; y: root.ann-sel-y;
        width: root.ann-sel-w; height: root.ann-sel-h;
        border-width: 1.5px;
        border-color: #4a8fff;
        border-radius: 2px;
        background: #4a8fff1a;
    }

    // 8 个白色缩放把手（四角 + 四边中点），对齐 macOS
    if root.has-sel: Rectangle { x: root.sel-x - 4px; y: root.sel-y - 4px; width: 8px; height: 8px; background: #ffffff; }
    if root.has-sel: Rectangle { x: root.sel-x + root.sel-w * 0.5 - 4px; y: root.sel-y - 4px; width: 8px; height: 8px; background: #ffffff; }
    if root.has-sel: Rectangle { x: root.sel-x + root.sel-w - 4px; y: root.sel-y - 4px; width: 8px; height: 8px; background: #ffffff; }
    if root.has-sel: Rectangle { x: root.sel-x - 4px; y: root.sel-y + root.sel-h * 0.5 - 4px; width: 8px; height: 8px; background: #ffffff; }
    if root.has-sel: Rectangle { x: root.sel-x + root.sel-w - 4px; y: root.sel-y + root.sel-h * 0.5 - 4px; width: 8px; height: 8px; background: #ffffff; }
    if root.has-sel: Rectangle { x: root.sel-x - 4px; y: root.sel-y + root.sel-h - 4px; width: 8px; height: 8px; background: #ffffff; }
    if root.has-sel: Rectangle { x: root.sel-x + root.sel-w * 0.5 - 4px; y: root.sel-y + root.sel-h - 4px; width: 8px; height: 8px; background: #ffffff; }
    if root.has-sel: Rectangle { x: root.sel-x + root.sel-w - 4px; y: root.sel-y + root.sel-h - 4px; width: 8px; height: 8px; background: #ffffff; }

    // 左上信息条（对齐 macOS infoBar）：宽 × 高（可点开编辑）+ 圆角滑杆
    if root.info-on: Rectangle {
        x: root.ib-x; y: root.ib-y;
        width: 228px; height: 30px; border-radius: 8px;
        background: #1f1f1ff0;

        Text {
            x: 10px; y: 0px; width: 98px; height: 30px;
            text: root.size-text;
            color: #f2f2f2; font-size: 12px;
            horizontal-alignment: left; vertical-alignment: center;
        }
        // 圆角滑杆：macOS 里 76 宽、2px 轨道、10px 圆点
        Rectangle {
            x: 112px; y: 14px; width: 76px; height: 2px;
            border-radius: 1px; background: #737373;
        }
        Rectangle {
            x: 112px + root.corner * 0.76px - 5px;
            y: 10px; width: 10px; height: 10px;
            border-radius: 5px; background: #f2f2f2;
        }
        Text {
            x: 194px; y: 0px; width: 26px; height: 30px;
            text: root.corner-text;
            color: #f2f2f2; font-size: 12px;
            horizontal-alignment: center; vertical-alignment: center;
        }
        // 点「宽 × 高」：弹尺寸编辑（zenity 表单，走系统输入法）
        TouchArea {
            x: 0px; y: 0px; width: 108px; height: 30px;
            clicked => { root.size_click(); }
        }
        // 拖圆角滑杆
        TouchArea {
            x: 112px; y: 4px; width: 76px; height: 22px;
            pointer-event(e) => {
                if (e.kind == PointerEventKind.down || e.kind == PointerEventKind.move) {
                    root.radius_click(self.mouse-x / 76px);
                }
            }
        }
    }

    // 尺寸编辑浮条（对齐 macOS sizeEditorRect）：信息条上方再弹一条，
    // 宽 / 高两个输入格 + 确认；键盘输入由覆盖窗自己抓，不再开独立窗口。
    if root.size-edit-on: Rectangle {
        x: root.se-x; y: root.se-y;
        width: 246px; height: 34px; border-radius: 8px;
        background: #212121fa;

        Text {
            x: 10px; y: 0px; width: 18px; height: 34px;
            text: "宽"; color: #e6e6e6; font-size: 11px;
            vertical-alignment: center;
        }
        Rectangle {
            x: 30px; y: 6px; width: 50px; height: 22px;
            border-radius: 4px; background: #383838;
            border-width: root.se-field == 0 ? 1px : 0px;
            border-color: #4d9cff;
        }
        Text {
            x: 30px; y: 6px; width: 50px; height: 22px;
            text: root.se-w-text; color: #f5f5f5; font-size: 12px;
            horizontal-alignment: center; vertical-alignment: center;
        }
        TouchArea {
            x: 30px; y: 6px; width: 50px; height: 22px;
            clicked => { root.se_pick_field(0); }
        }

        Text {
            x: 92px; y: 0px; width: 18px; height: 34px;
            text: "高"; color: #e6e6e6; font-size: 11px;
            vertical-alignment: center;
        }
        Rectangle {
            x: 110px; y: 6px; width: 50px; height: 22px;
            border-radius: 4px; background: #383838;
            border-width: root.se-field == 1 ? 1px : 0px;
            border-color: #4d9cff;
        }
        Text {
            x: 110px; y: 6px; width: 50px; height: 22px;
            text: root.se-h-text; color: #f5f5f5; font-size: 12px;
            horizontal-alignment: center; vertical-alignment: center;
        }
        TouchArea {
            x: 110px; y: 6px; width: 50px; height: 22px;
            clicked => { root.se_pick_field(1); }
        }

        Rectangle {
            x: 194px; y: 6px; width: 44px; height: 22px;
            border-radius: 5px; background: #4d4d4d;
        }
        Text {
            x: 194px; y: 6px; width: 44px; height: 22px;
            text: "确认"; color: #f0f0f0; font-size: 11px;
            horizontal-alignment: center; vertical-alignment: center;
        }
        TouchArea {
            x: 194px; y: 6px; width: 44px; height: 22px;
            clicked => { root.se_confirm(); }
        }

        // 光标（macOS 输入框里的插入符）：按当前格文字长度算位置
        if root.se-caret-on: Rectangle {
            x: root.se-caret-x; y: 10px; width: 1px; height: 14px;
            background: #f5f5f5;
        }
    }

    // 顶部提示条（macOS 同款）
    // 注意：Slint 里 length 不支持除以整数（编译能过，运行时算不出正确位置，
    // 之前提示条就被算到屏幕外，看起来「没有工具条」）。改成乘 0.5。
    if !root.ocr-on: Rectangle {
        x: root.screen-w * 0.5 - 160px; y: 16px;
        width: 320px; height: 34px; border-radius: 17px;
        background: #0000008c;
        Text {
            text: "拖动选区 · 回车确认 · Esc / 右键取消";
            color: #ffffff; font-size: 13px;
            horizontal-alignment: center; vertical-alignment: center;
        }
    }

    // 一级工具条（对齐 macOS primaryBar）：5 工具 ｜ 撤销 / 取字 / 取消 / 保存 / 完成
    if root.has-sel: Rectangle {
        x: root.sel-x + root.sel-w - 356px;
        y: root.sel-y + root.sel-h + 46px > root.screen-h - 8px
            ? root.sel-y + root.sel-h - 44px
            : root.sel-y + root.sel-h + 10px;
        width: 356px; height: 36px; border-radius: 8px;
        background: #1f1f1fef;

        for i in 5: Rectangle {
            x: 7px + i * 34px; y: 4px; width: 28px; height: 28px;
            background: transparent;
            TouchArea { clicked => { root.tool_clicked(i); } }
        }
        if root.tool >= 0 && root.tool < 5: Rectangle {
            x: 8px + root.tool * 34px; y: 9px; width: 26px; height: 18px;
            border-radius: 5px; background: #4d4d4d;
        }

        // 图标：PNG（2x 抗锯齿，形状取自 macOS 同一套矢量）
        Image { x: 7px;  y: 4px; width: 28px; height: 28px; source: root.ic-shape; }
        // 箭头图标的墨迹比其他图标大一圈（56px 画布里占 34×34），
        // 单独缩到 24×24 居中，视觉重量才和邻居一致。
        Image { x: 43px; y: 6px; width: 24px; height: 24px; source: root.ic-arrow; }
        Image { x: 75px; y: 4px; width: 28px; height: 28px; source: root.ic-pen; }
        Image { x: 109px; y: 4px; width: 28px; height: 28px; source: root.ic-text; }
        Image { x: 143px; y: 4px; width: 28px; height: 28px; source: root.ic-mosaic; }

        Rectangle { x: 178px; y: 9px; width: 1px; height: 18px; background: #575757; }

        Image { x: 185px; y: 4px; width: 28px; height: 28px; source: root.ic-undo; }
        Image { x: 219px; y: 4px; width: 28px; height: 28px; source: root.ic-ocr; }
        Image { x: 253px; y: 4px; width: 28px; height: 28px; source: root.ic-cancel; }
        Image { x: 287px; y: 4px; width: 28px; height: 28px; source: root.ic-save; }
        Image { x: 321px; y: 4px; width: 28px; height: 28px; source: root.ic-done; }

        // 动作热区：撤销 / 取字 / 取消 / 保存到文件夹 / 剪贴板+桌面
        for i in 5: Rectangle {
            x: 185px + i * 34px; y: 4px; width: 28px; height: 28px;
            background: transparent;
            TouchArea { clicked => { root.tool_clicked(5 + i); } }
        }
    }


    // ===== 二级工具条（按工具切换）=====
    if root.tool >= 0 && root.sb-w > 0px: Rectangle {
        x: root.sb-x; y: root.sb-y; width: root.sb-w; height: 34px;
        border-radius: 8px;
        background: #292929f2;

        // ---- 形状：矩形 / 圆 / 线 ｜ 外框 / 粗细 / 填充 ----
        if root.tool == 0: Rectangle {
            for i in 3: Rectangle {
                x: 7px + i * 32px; y: 4px; width: 26px; height: 26px; border-radius: 5px;
                background: root.shape-kind == i ? #525252 : transparent;
                TouchArea { clicked => { root.sb_click(i); } }
            }
            Rectangle { x: 13px; y: 11px; width: 13px; height: 13px; border-radius: 2.5px; border-width: 1.6px; border-color: #f2f2f2; background: transparent; }
            Rectangle { x: 45px; y: 11px; width: 13px; height: 13px; border-radius: 6.5px; border-width: 1.6px; border-color: #f2f2f2; background: transparent; }
            Path {
                viewbox-x: 0; viewbox-y: 0; viewbox-width: 26; viewbox-height: 26;
                x: 77px; y: 4px; width: 26px; height: 26px;
                commands: "M 7 19 L 19 7"; stroke: #f2f2f2; stroke-width: 1.6px;
            }
            Rectangle { x: 103px; y: 8px; width: 1px; height: 18px; background: #575757; }

            // 外框
            Rectangle {
                x: 110px; y: 4px; width: 28px; height: 26px; border-radius: 5px;
                background: !root.shape-filled ? #525252 : transparent;
                TouchArea { clicked => { root.sb_click(3); } }
            }
            Rectangle { x: 117px; y: 11px; width: 14px; height: 12px; border-radius: 2px; border-width: 1.8px; border-color: #f2f2f2; background: transparent; }

            // 粗细
            Rectangle {
                x: 144px; y: 7px; width: 76px; height: 20px;
                background: transparent;
                Rectangle { x: 5px; y: 9px; width: 66px; height: 2px; border-radius: 1px; background: root.shape-filled ? #424242 : #737373; }
                Rectangle { x: root.lw-ratio * 66px; y: 5px; width: 10px; height: 10px; border-radius: 5px; background: root.shape-filled ? #616161 : #f2f2f2; }
                TouchArea {
                    pointer-event(e) => {
                        if e.kind == PointerEventKind.down { root.sb_slider(0, (self.mouse-x - 5px) / 66px); }
                    }
                    moved => { root.sb_slider(0, (self.mouse-x - 5px) / 66px); }
                }
            }
            Text {
                x: 226px; y: 7px; width: 26px; height: 20px;
                text: root.lw-text;
                color: root.shape-filled ? #8a8a8a : #f2f2f2; font-size: 11px;
                horizontal-alignment: center; vertical-alignment: center;
            }

            // 填充
            Rectangle {
                x: 258px; y: 4px; width: 28px; height: 26px; border-radius: 5px;
                background: root.shape-filled ? #525252 : transparent;
                TouchArea { clicked => { root.sb_click(4); } }
            }
            Rectangle { x: 265px; y: 11px; width: 14px; height: 12px; border-radius: 2px; background: #f2f2f2; }
        }

        // ---- 箭头 / 画笔：粗细 + 颜色 ----
        if root.tool == 1 || root.tool == 2: Rectangle {
            Rectangle {
                x: 7px; y: 7px; width: 76px; height: 20px;
                background: transparent;
                Rectangle { x: 5px; y: 9px; width: 66px; height: 2px; border-radius: 1px; background: #737373; }
                Rectangle { x: root.lw-ratio * 66px; y: 5px; width: 10px; height: 10px; border-radius: 5px; background: #f2f2f2; }
                TouchArea {
                    pointer-event(e) => {
                        if e.kind == PointerEventKind.down { root.sb_slider(0, (self.mouse-x - 5px) / 66px); }
                    }
                    moved => { root.sb_slider(0, (self.mouse-x - 5px) / 66px); }
                }
            }
            Text {
                x: 89px; y: 7px; width: 26px; height: 20px;
                text: root.lw-text;
                color: #f2f2f2; font-size: 11px;
                horizontal-alignment: center; vertical-alignment: center;
            }
        }

        // ---- 文字：字色 / 填充 / 字号 ----
        if root.tool == 3: Rectangle {
            Rectangle {
                x: 7px; y: 3px; width: 28px; height: 28px; border-radius: 5px;
                background: transparent;
                Text {
                    text: "A"; color: root.text-color; font-size: 17px; font-weight: 600;
                    horizontal-alignment: center; vertical-alignment: center;
                }
                TouchArea { clicked => { root.sb_click(20); } }
            }
            Rectangle {
                x: 41px; y: 3px; width: 28px; height: 28px; border-radius: 5px;
                background: transparent;
                Rectangle {
                    x: 7px; y: 8px; width: 14px; height: 12px; border-radius: 2px;
                    background: root.text-fill-on ? root.text-fill-color : transparent;
                    border-width: 1px; border-color: #a0a0a0;
                }
                if !root.text-fill-on: Path {
                    // 坐标相对当前这个 28×28 的格子，不能再加 41/3：
                    // 加了会被父元素再偏移一次，红线就跑到右边的字号滑杆上了。
                    viewbox-x: 0; viewbox-y: 0; viewbox-width: 28; viewbox-height: 28;
                    x: 0; y: 0; width: 28px; height: 28px;
                    commands: "M 21 8 L 7 20"; stroke: #ff5247; stroke-width: 1.8px;
                }
                TouchArea { clicked => { root.sb_click(21); } }
            }
            Rectangle {
                x: 75px; y: 7px; width: 76px; height: 20px;
                background: transparent;
                Rectangle { x: 5px; y: 9px; width: 66px; height: 2px; border-radius: 1px; background: #737373; }
                Rectangle { x: root.font-ratio * 66px; y: 5px; width: 10px; height: 10px; border-radius: 5px; background: #f2f2f2; }
                TouchArea {
                    pointer-event(e) => {
                        if e.kind == PointerEventKind.down { root.sb_slider(2, (self.mouse-x - 5px) / 66px); }
                    }
                    moved => { root.sb_slider(2, (self.mouse-x - 5px) / 66px); }
                }
            }
            Text {
                x: 157px; y: 7px; width: 26px; height: 20px;
                text: root.font-text;
                color: #f2f2f2; font-size: 11px;
                horizontal-alignment: center; vertical-alignment: center;
            }
        }

        // ---- 马赛克：马赛克 / 模糊 ｜ 涂抹 / 框选 ｜ 像素大小 ----
        if root.tool == 4: Rectangle {
            for i in 4: Rectangle {
                x: (i < 2 ? 7px + i * 50px : 112px + (i - 2) * 50px);
                y: 5px; width: 48px; height: 24px; border-radius: 5px;
                background: (i == 0 && !root.mosaic-blur) || (i == 1 && root.mosaic-blur)
                    || (i == 2 && root.mosaic-brush) || (i == 3 && !root.mosaic-brush)
                    ? #525252 : transparent;
                TouchArea { clicked => { root.sb_click(10 + i); } }
            }
            Text { x: 7px; y: 5px; width: 48px; height: 24px; text: "马赛克"; font-size: 11px; color: !root.mosaic-blur ? #fafafa : #9a9a9a; horizontal-alignment: center; vertical-alignment: center; }
            Text { x: 57px; y: 5px; width: 48px; height: 24px; text: "模糊"; font-size: 11px; color: root.mosaic-blur ? #fafafa : #9a9a9a; horizontal-alignment: center; vertical-alignment: center; }
            Text { x: 112px; y: 5px; width: 48px; height: 24px; text: "涂抹"; font-size: 11px; color: root.mosaic-brush ? #fafafa : #9a9a9a; horizontal-alignment: center; vertical-alignment: center; }
            Text { x: 162px; y: 5px; width: 48px; height: 24px; text: "框选"; font-size: 11px; color: !root.mosaic-brush ? #fafafa : #9a9a9a; horizontal-alignment: center; vertical-alignment: center; }
            Rectangle { x: 107px; y: 8px; width: 1px; height: 18px; background: #575757; }

            Rectangle {
                x: 218px; y: 7px; width: 76px; height: 20px;
                background: transparent;
                Rectangle { x: 5px; y: 9px; width: 66px; height: 2px; border-radius: 1px; background: #737373; }
                Rectangle { x: root.block-ratio * 66px; y: 5px; width: 10px; height: 10px; border-radius: 5px; background: #f2f2f2; }
                TouchArea {
                    pointer-event(e) => {
                        if e.kind == PointerEventKind.down { root.sb_slider(1, (self.mouse-x - 5px) / 66px); }
                    }
                    moved => { root.sb_slider(1, (self.mouse-x - 5px) / 66px); }
                }
            }
            Text {
                x: 300px; y: 7px; width: 26px; height: 20px;
                text: root.block-text;
                color: #f2f2f2; font-size: 11px;
                horizontal-alignment: center; vertical-alignment: center;
            }
        }

        // ---- 颜色块 + ▾（马赛克 / 文字不需要）----
        if root.tool != 4 && root.tool != 3: Rectangle {
            x: root.sb-w - 51px; y: 0; width: 51px; height: 34px;
            background: transparent;
            Rectangle {
                x: 0; y: 5px; width: 24px; height: 24px; border-radius: 4px;
                background: root.pen-color;
                border-width: 1px; border-color: #e6e6e6d9;
                TouchArea { clicked => { root.sb_click(30); } }
            }
            Path {
                viewbox-x: 0; viewbox-y: 0; viewbox-width: 16; viewbox-height: 24;
                x: 28px; y: 5px; width: 16px; height: 24px;
                commands: "M 4 10 L 8 14 L 12 10"; stroke: #e6e6e6; stroke-width: 1.8px;
            }
            Rectangle {
                x: 26px; y: 3px; width: 21px; height: 28px; background: transparent;
                TouchArea { clicked => { root.sb_click(31); } }
            }
        }
    }


    // ===== 工具悬浮提示（macOS 同款：深色小气泡，贴在按钮上方）=====
    if root.tip-on && root.tip-text != "": Rectangle {
        x: root.tip-x; y: root.tip-y;
        width: root.tip-w; height: root.tip-h;
        border-radius: 5px;
        background: #141414f0;
        Text {
            x: 7px; y: 4px;
            width: parent.width - 14px;
            height: parent.height - 8px;
            text: root.tip-text;
            color: #f5f5f5;
            font-size: 11px;
            font-weight: 500;
            font-family: "Noto Sans CJK SC";
            horizontal-alignment: left;
            vertical-alignment: center;
        }
    }

    // ===== 三级：颜色板 =====
    if root.palette-open: Rectangle {
        x: root.pal-x; y: root.pal-y; width: 190px;
        height: root.pal-count > 12 ? 100px : 70px;
        border-radius: 8px;
        background: #1a1a1af7;
        for i in 13: Rectangle {
            x: 8px + Math.mod(i, 6) * 30px; y: 8px + Math.floor(i / 6) * 30px;
            width: 24px; height: 24px; background: transparent;
            if i < root.pal-count - 1: Rectangle {
                x: 0; y: 0; width: 24px; height: 24px; border-radius: 4px;
                background: root.pal-colors[i];
                border-width: root.pal-sel == i ? 2px : 1px;
                border-color: root.pal-sel == i ? #ffffff : #4a4a4a;
                TouchArea { clicked => { root.palette_pick(i); } }
            }
        }
        if root.pal-first-none: Path {
            viewbox-x: 0; viewbox-y: 0; viewbox-width: 24; viewbox-height: 24;
            x: 8px; y: 8px; width: 24px; height: 24px;
            commands: "M 20 4 L 4 20"; stroke: #ff5247; stroke-width: 1.8px;
        }
        // 最后一格：彩虹 → 自定义取色
        Rectangle {
            x: 8px + Math.mod(root.pal-count - 1, 6) * 30px;
            y: 8px + Math.floor((root.pal-count - 1) / 6) * 30px;
            width: 24px; height: 24px; border-radius: 4px;
            background: transparent;
            border-width: root.custom-open ? 2px : 1px;
            border-color: root.custom-open ? #ffffff : #77777799;
            clip: true;
            Image { x: 0; y: 0; width: parent.width; height: parent.height; source: root.img-rainbow; image-fit: fill; }
            TouchArea { clicked => { root.palette_pick(root.pal-count - 1); } }
        }
    }

    // ===== 自定义取色（SV + 色相）=====
    if root.custom-open: Rectangle {
        x: root.custom-x; y: root.custom-y; width: 216px; height: 192px;
        border-radius: 8px;
        background: #1f1f1ff7;

        // 饱和度 / 明度
        Rectangle {
            x: 10px; y: 10px; width: 196px; height: 118px; border-radius: 4px;
            background: root.hue-color;
            clip: true;
            Image { x: 0; y: 0; width: parent.width; height: parent.height; source: root.img-white; image-fit: fill; }
            Image { x: 0; y: 0; width: parent.width; height: parent.height; source: root.img-black; image-fit: fill; }
            Rectangle {
                x: root.sv-sat * 196px - 6px; y: (1 - root.sv-bright) * 118px - 6px;
                width: 12px; height: 12px; border-radius: 6px;
                background: transparent;
                border-width: 2px; border-color: #ffffff;
            }
            TouchArea {
                pointer-event(e) => {
                    if e.kind == PointerEventKind.down {
                        root.custom_sv(Math.max(0, Math.min(1, self.mouse-x / 196px)), Math.max(0, Math.min(1, 1 - self.mouse-y / 118px)));
                    }
                }
                moved => {
                    root.custom_sv(Math.max(0, Math.min(1, self.mouse-x / 196px)), Math.max(0, Math.min(1, 1 - self.mouse-y / 118px)));
                }
            }
        }

        // 色相条
        Rectangle {
            x: 10px; y: 136px; width: 196px; height: 14px; border-radius: 4px;
            background: transparent;
            clip: true;
            Image { x: 0; y: 0; width: parent.width; height: parent.height; source: root.img-rainbow; image-fit: fill; }
            Rectangle {
                x: root.hue-ratio * 196px - 2px; y: -2px;
                width: 5px; height: 18px; border-radius: 2.5px;
                background: transparent; border-width: 2px; border-color: #ffffff;
            }
            TouchArea {
                pointer-event(e) => {
                    if e.kind == PointerEventKind.down {
                        root.custom_hue(Math.max(0, Math.min(1, self.mouse-x / 196px)));
                    }
                }
                moved => {
                    root.custom_hue(Math.max(0, Math.min(1, self.mouse-x / 196px)));
                }
            }
        }

        // 预览 + 色值
        Rectangle {
            x: 10px; y: 160px; width: 22px; height: 22px; border-radius: 4px;
            background: root.chip-color;
            border-width: 1px; border-color: #ffffffb3;
        }
        Text {
            x: 40px; y: 160px; width: 120px; height: 22px;
            text: root.hex-text; color: #d9d9d9; font-size: 11px;
            vertical-alignment: center;
        }
    }
    // 右上角 ✕（点击取消）
    if !root.ocr-on: Rectangle {
        x: parent.width - 56px; y: 16px; width: 40px; height: 40px;
        border-radius: 20px; background: #0000008c;
        Text {
            text: "×"; color: #ffffff; font-size: 20px;
            horizontal-alignment: center; vertical-alignment: center;
        }
        TouchArea { clicked => { root.cancel(); } }
    }

    // ===== 取字结果面板（对齐 macOS TextResultPanel）=====
    // 覆屏窗口此时已缩成面板大小：背后就是桌面，左预览右文字，标题栏可拖动。
    if root.ocr-on: Rectangle {
        x: root.ocr-x; y: root.ocr-y;
        width: root.ocr-w; height: root.ocr-h;
        border-radius: 8px; background: #1f1f1f;
        border-width: 1px; border-color: #3c3c3c;

        // 标题栏（macOS 面板的 title bar）
        Rectangle {
            x: 0; y: 0; width: parent.width; height: 28px;
            border-radius: 8px; background: #2b2b2b;
        }
        Text {
            x: 12px; y: 0; width: 200px; height: 28px;
            text: "文字提取"; color: #d8d8d8; font-size: 12px;
            vertical-alignment: center;
        }
        TouchArea {
            x: 0; y: 0; width: parent.width - 40px; height: 28px;
            pointer-event(e) => {
                if (e.kind == PointerEventKind.down) { root.panel_drag(); }
            }
        }
        Rectangle {
            x: parent.width - 36px; y: 4px; width: 28px; height: 20px;
            border-radius: 4px; background: transparent;
            Text {
                text: "×"; color: #cfcfcf; font-size: 15px;
                horizontal-alignment: center; vertical-alignment: center;
            }
            TouchArea { clicked => { root.ocr_btn(3); } }
        }

        Image {
            x: root.ocr-img-x; y: root.ocr-img-y;
            width: root.ocr-img-w; height: root.ocr-img-h;
            source: root.ocr-img;
        }

        // 文字区（右侧常驻，可滚动——对应 macOS 的 NSScrollView）
        Flickable {
            x: root.ocr-text-x; y: root.ocr-text-y;
            width: root.ocr-text-w; height: root.ocr-text-h;
            viewport-width: self.width;
            viewport-height: max(self.height, ocr-txt.height);
            ocr-txt := Text {
                width: parent.width;
                text: root.ocr-text;
                color: #f0f0f0; font-size: 13px;
                wrap: word-wrap;
                horizontal-alignment: left;
                vertical-alignment: top;
            }
        }
        // 等待识别：右侧文字区居中显示 8 点转圈 + 「识别中…」
        if root.ocr-waiting: Rectangle {
            x: root.ocr-text-x + (root.ocr-text-w - 88px) * 0.5;
            y: root.ocr-text-y + root.ocr-text-h * 0.5 - 10px;
            width: 88px; height: 20px;
            background: transparent;
            Rectangle {
                x: 0; y: 0; width: 20px; height: 20px; background: transparent;
                Rectangle { x: 8px;  y: 1px;  width: 4px; height: 4px; border-radius: 2px; background: #e6e6e6; opacity: root.ring-opacity(0); }
                Rectangle { x: 13px; y: 3px;  width: 4px; height: 4px; border-radius: 2px; background: #e6e6e6; opacity: root.ring-opacity(1); }
                Rectangle { x: 15px; y: 8px;  width: 4px; height: 4px; border-radius: 2px; background: #e6e6e6; opacity: root.ring-opacity(2); }
                Rectangle { x: 13px; y: 13px; width: 4px; height: 4px; border-radius: 2px; background: #e6e6e6; opacity: root.ring-opacity(3); }
                Rectangle { x: 8px;  y: 15px; width: 4px; height: 4px; border-radius: 2px; background: #e6e6e6; opacity: root.ring-opacity(4); }
                Rectangle { x: 3px;  y: 13px; width: 4px; height: 4px; border-radius: 2px; background: #e6e6e6; opacity: root.ring-opacity(5); }
                Rectangle { x: 1px;  y: 8px;  width: 4px; height: 4px; border-radius: 2px; background: #e6e6e6; opacity: root.ring-opacity(6); }
                Rectangle { x: 3px;  y: 3px;  width: 4px; height: 4px; border-radius: 2px; background: #e6e6e6; opacity: root.ring-opacity(7); }
            }
            Text {
                x: 26px; y: 0; width: 62px; height: 20px;
                text: "识别中…";
                color: #9e9e9e; font-size: 12px;
                horizontal-alignment: left; vertical-alignment: center;
            }
        }
        Timer {
            interval: 90ms;
            running: root.ocr-waiting;
            triggered => { root.ocr-spin = Math.mod(root.ocr-spin + 1, 8); }
        }
        if root.ocr-status-on && !root.ocr-waiting: Text {
            x: root.ocr-text-x; y: root.ocr-text-y;
            width: root.ocr-text-w; height: root.ocr-text-h;
            text: root.ocr-status;
            color: #9e9e9e; font-size: 12px;
            horizontal-alignment: center; vertical-alignment: center;
        }

        // 底栏按钮：复制 / 保存 / 重新识别 / 关闭
        Rectangle {
            x: 12px; y: parent.height - 38px; width: 56px; height: 26px;
            border-radius: 5px; background: root.ocr-copy-on ? #3a3a3a : #2a2a2a;
            Text {
                text: "复制"; color: root.ocr-copy-on ? #f0f0f0 : #777; font-size: 12px;
                horizontal-alignment: center; vertical-alignment: center;
            }
            TouchArea { clicked => { root.ocr_btn(0); } }
        }
        Rectangle {
            x: 74px; y: parent.height - 38px; width: 56px; height: 26px;
            border-radius: 5px; background: #3a3a3a;
            Text {
                text: "保存"; color: #f0f0f0; font-size: 12px;
                horizontal-alignment: center; vertical-alignment: center;
            }
            TouchArea { clicked => { root.ocr_btn(1); } }
        }
        Rectangle {
            x: 136px; y: parent.height - 38px; width: 80px; height: 26px;
            border-radius: 5px; background: #3a3a3a;
            Text {
                text: "重新识别"; color: #f0f0f0; font-size: 12px;
                horizontal-alignment: center; vertical-alignment: center;
            }
            TouchArea { clicked => { root.ocr_btn(2); } }
        }
        Rectangle {
            x: 222px; y: parent.height - 38px; width: 56px; height: 26px;
            border-radius: 5px; background: #3a3a3a;
            Text {
                text: "关闭"; color: #f0f0f0; font-size: 12px;
                horizontal-alignment: center; vertical-alignment: center;
            }
            TouchArea { clicked => { root.ocr_btn(3); } }
        }
    }
}

// ===== 软键盘（PC 端自绘）=====
// 绝对定位布局：x/w 以 1/4 u 为单位（1u = 44px），y/h 以行为单位（行距 47px）。
// 这样才能做出真实键盘里「+ / 回车」跨行的键。
// 长驻窗口：不抢焦点、标题栏可拖动、右上角 × 关闭。
export struct VkKey {
    label: string,
    ks: int,
    x: int,
    y: int,
    w: int,
    h: int,
    fs: int,
    active: bool,
}

export component VkbdWindow inherits Window {
    in property <string> caption;
    in property <bool> dark;
    in property <[VkKey]> keys;
    callback key_pressed(int, int);
    callback close_clicked();
    callback drag_requested();

    width: 1028px;
    height: 344px;
    background: root.dark ? #23262b : #eef0f4;

    // 背景拖动层：铺满整窗、位于键之下。点键由键自己的 TouchArea 接走，
    // 点空白（标题栏、键缝、两块之间的留白）就请求拖动。
    TouchArea {
        x: 0; y: 0; width: parent.width; height: parent.height;
        mouse-cursor: default;
        pointer-event(event) => {
            if (event.kind == PointerEventKind.down) {
                root.drag_requested();
            }
        }
    }

    // 标题栏（core 按顶部 30pt 判定拖动带）
    Text {
        x: 10px; y: 0; width: parent.width - 50px; height: 30px;
        text: root.caption; font-size: 12px; color: root.dark ? #aab2bd : #4b5563;
        vertical-alignment: center;
    }
    Rectangle {
        x: parent.width - 36px; y: 4px; width: 26px; height: 22px; border-radius: 5px;
        background: cta.has-hover ? (root.dark ? #363b44 : #dfe3ea) : transparent;
        Text {
            text: "×"; font-size: 18px; color: root.dark ? #c9ced6 : #555b66;
            horizontal-alignment: center; vertical-alignment: center;
        }
        cta := TouchArea { mouse-cursor: pointer; clicked => { root.close_clicked(); } }
    }

    for k in root.keys: Rectangle {
        x: 8px + k.x * 11px;
        y: 34px + k.y * 47px + (k.y > 0 ? 14px : 0px);
        width: k.w * 11px - 3px;
        height: k.h * 47px - 3px;
        border-radius: 6px;
        background: k.active
            ? (root.dark ? #2f4d8a : #c9dcff)
            : (kt.has-hover ? (root.dark ? #454b55 : #d8dfe9) : (root.dark ? #343941 : #ffffff));
        Text {
            text: k.label; font-size: k.fs * 1px; color: root.dark ? #e8eaed : #1f2328;
            horizontal-alignment: center; vertical-alignment: center;
        }
        kt := TouchArea {
            mouse-cursor: pointer;
            clicked => { root.key_pressed(k.ks, 0); }
        }
    }
}

export component ToolsWindow inherits Window {
    in property <string> caption;
    in property <int> cols;
    in property <[[string]]> rows;          // 网格：rows 行 × cols 列
    in property <[string]> common-row;      // 常用行（长度 = cols，空串占位）
    in property <bool> show-common;
    in property <string> range-text;
    in property <bool> empty;
    in property <bool> show-cats;
    in property <[string]> cat-row-a;
    in property <[string]> cat-row-b;
    in property <int> cat-index;
    in property <length> thumb-y;
    in property <length> thumb-h;
    in property <bool> scrollable;
    in property <length> win-w;
    in property <length> win-h;
    in property <length> grid-x;
    in property <length> grid-y;
    in property <length> grid-w;
    in property <length> grid-h;
    in property <length> common-y;
    // 悬浮含义：为空表示光标不在有含义的字符上
    in property <string> tip-text;

    // ---- 表情窗底部 tab / 斗图页（符号窗 tabbed=false，全部隐藏）----
    in property <bool> tabbed;
    in property <int> tab-index;
    in property <bool> meme-mode;
    // macOS 用原生 NSSearchField 盖在搜索框位置，这里就不再画假输入框
    in property <bool> native-search: false;
    in property <string> search-text;
    in property <bool> search-focus;
    in-out property <bool> search-caret: true;
    in property <string> meme-status;
    // 正在拉下一页（底栏显示「加载中…」）
    in property <bool> meme-loading;
    // 复制图片等临时提示：显示在底栏，不遮网格
    in property <string> meme-note;
    in property <[[image]]> meme-rows;
    in property <[bool]> meme-valid;
    // 每行图片数（Rust 侧 MEME_COLS，两处必须一致）
    in property <int> meme-cols: 6;

    callback cell_clicked(int);             // 网格可见格号 = r*cols + c
    callback common_clicked(int);           // 常用行第 i 格
    callback cat_clicked(int);
    callback close_clicked();
    callback tab_clicked(int);
    callback search_clicked();
    callback meme_clicked(int);
    // 斗图翻页：-1 上一页 / +1 下一页（macOS 滚轮不好用时用点击）
    callback meme_page(int);
    // 单元格字族：软件渲染每段文本只用一个字族、不做逐字回退，缺字形画成
    // 空白格。字族按字形是否真的存在来选，由 Rust 侧回答。
    pure callback cell_font(string) -> string;

    width: root.win-w;
    height: root.win-h;
    background: #f7f8fa;

    // 顶栏：标题 + 关闭（无 tab；标题区兼作拖动留白）
    Rectangle {
        x: 0; y: 0; width: parent.width; height: 44px;
        background: #eef0f4;
        Text {
            x: 16px; y: 0; width: parent.width - 80px; height: parent.height;
            text: root.caption; font-size: 13px; color: #4b5563;
            vertical-alignment: center;
        }
    }
    Rectangle {
        x: parent.width - 38px; y: 8px; width: 28px; height: 28px;
        border-radius: 14px;
        background: cta-close.has-hover ? #e0e3e8 : transparent;
        Text { text: "×"; font-size: 18px; color: #666666;
               horizontal-alignment: center; vertical-alignment: center; }
        cta-close := TouchArea {
            mouse-cursor: pointer;
            clicked => { root.close_clicked(); }
        }
    }

    // 常用：固定一行，不随网格滚动（斗图页没有）
    if root.show-common && !root.meme-mode: Rectangle {
        x: 16px; y: root.common-y; width: parent.width - 32px; height: 46px;
        HorizontalLayout {
            spacing: 2px;
            for ccell[cc] in root.common-row: Rectangle {
                width: 43px; height: 46px; border-radius: 6px;
                // 空位（行尾补齐）不参与悬浮反馈：否则看着像有东西
                background: ccell != "" && ta-common.has-hover ? #e3e8f2 : transparent;
                Text {
                    text: ccell; font-size: 22px; color: #1f2328;
                    font-family: root.cell_font(ccell);
                    horizontal-alignment: center; vertical-alignment: center;
                }
                ta-common := TouchArea {
                    mouse-cursor: ccell == "" ? default : pointer;
                    clicked => { root.common_clicked(cc); }
                }
            }
        }
    }

    // 符号分类：网格左侧一列（上下布局中「下」这一行的左半边）
    if root.show-cats: Rectangle {
        x: 12px; y: root.grid-y; width: 104px; height: root.grid-h;
        VerticalLayout {
            spacing: 3px;
            for cname[ci] in root.cat-row-a: Rectangle {
                width: 104px; height: 26px; border-radius: 5px;
                background: root.cat-index == ci ? #2164f1
                    : (ta-cat.has-hover ? #e2e5ea : transparent);
                Text {
                    text: cname; font-size: 12px;
                    color: root.cat-index == ci ? #ffffff : #4b5563;
                    horizontal-alignment: center; vertical-alignment: center;
                }
                ta-cat := TouchArea {
                    mouse-cursor: pointer;
                    clicked => { root.cat_clicked(ci); }
                }
            }
            for cname[ci] in root.cat-row-b: Rectangle {
                width: 104px; height: 26px; border-radius: 5px;
                background: root.cat-index == ci + 5 ? #2164f1
                    : (ta-catb.has-hover ? #e2e5ea : transparent);
                Text {
                    text: cname; font-size: 12px;
                    color: root.cat-index == ci + 5 ? #ffffff : #4b5563;
                    horizontal-alignment: center; vertical-alignment: center;
                }
                ta-catb := TouchArea {
                    mouse-cursor: pointer;
                    clicked => { root.cat_clicked(ci + 5); }
                }
            }
        }
    }

    // 字符网格
    if !root.empty && !root.meme-mode: Rectangle {
        x: root.grid-x; y: root.grid-y; width: root.grid-w; height: root.grid-h;
        VerticalLayout {
            spacing: 2px;
            for row[r] in root.rows: HorizontalLayout {
                spacing: 2px;
                for cell[c] in row: Rectangle {
                    width: 43px; height: 46px;
                    border-radius: 6px;
                    // 常态透明：与窗口底色一体；仅悬停给出可点击反馈。
                    // 末行末尾是补齐用的空串，不能有悬浮/手型，否则像有内容。
                    background: cell != "" && ta-cell.has-hover ? #e3e8f2 : transparent;
                    Text {
                        text: cell; font-size: 22px; color: #1f2328;
                        font-family: root.cell_font(cell);
                        horizontal-alignment: center; vertical-alignment: center;
                    }
                    ta-cell := TouchArea {
                        mouse-cursor: cell == "" ? default : pointer;
                        clicked => { root.cell_clicked(r * root.cols + c); }
                    }
                }
            }
        }
    }
    if root.empty && !root.meme-mode: Text {
        x: root.grid-x; y: root.grid-y; width: root.grid-w; height: root.grid-h;
        text: "暂无数据"; font-size: 14px; color: #888d95;
        horizontal-alignment: center; vertical-alignment: center;
    }

    // ===== 斗图页：顶部搜索框 + 图片网格 =====
    if root.tabbed && root.meme-mode && !root.native-search: Rectangle {
        x: 16px; y: 48px; width: parent.width - 32px; height: 36px;
        border-radius: 8px;
        background: #ffffff;
        border-width: 1px;
        border-color: root.search-focus ? #2164f1 : #d8dce2;
        Text {
            x: 12px; y: 0; width: parent.width - 24px; height: parent.height;
            text: root.search-text == "" && !root.search-focus
                ? "搜索斗图（拼音/英文，如 wuyu）"
                : root.search-text + (root.search-focus && root.search-caret ? "|" : "");
            color: root.search-text == "" && !root.search-focus ? #a6adb8 : #1f2328;
            font-size: 13px;
            vertical-alignment: center;
        }
        TouchArea {
            mouse-cursor: pointer;
            clicked => { root.search_clicked(); }
        }
    }

    if root.tabbed && root.meme-mode: Rectangle {
        // 6 列 × 4 行：6*116 + 5*6 = 726 宽，4*104 + 3*6 = 434 高
        x: 21px; y: 92px; width: 726px; height: 434px;
        background: transparent;
        VerticalLayout {
            spacing: 6px;
            for mrow[ri] in root.meme-rows: HorizontalLayout {
                spacing: 6px;
                for mcell[ci] in mrow: Rectangle {
                    width: 116px; height: 104px;
                    border-radius: 8px;
                    background: root.meme-valid[ri * root.meme-cols + ci]
                        ? (mta.has-hover ? #eef2fb : #ffffff)
                        : transparent;
                    border-width: root.meme-valid[ri * root.meme-cols + ci] ? 1px : 0px;
                    border-color: #e3e7ee;
                    if root.meme-valid[ri * root.meme-cols + ci]: Image {
                        x: 4px; y: 4px; width: parent.width - 8px; height: parent.height - 8px;
                        source: mcell;
                        image-fit: contain;
                    }
                    mta := TouchArea {
                        mouse-cursor: root.meme-valid[ri * root.meme-cols + ci] ? pointer : default;
                        clicked => { root.meme_clicked(ri * root.meme-cols + ci); }
                    }
                }
            }
        }
    }
    if root.tabbed && root.meme-mode && root.meme-status != "": Text {
        x: 21px; y: 92px; width: 726px; height: 434px;
        text: root.meme-status;
        color: #888d95; font-size: 14px;
        horizontal-alignment: center; vertical-alignment: center;
    }

    // 滚动条：纯指示器（滚轮负责滚动）
    if root.scrollable && !root.empty: Rectangle {
        x: root.grid-x + root.grid-w + 4px; y: root.grid-y;
        width: 6px; height: root.grid-h;
        border-radius: 3px; background: #e3e7ee;
        Rectangle {
            x: 0; y: root.thumb-y; width: 6px; height: root.thumb-h;
            border-radius: 3px; background: #b6bfcd;
        }
    }

    // 底栏：符号窗沿用「区间 + 提示」
    if !root.tabbed: Rectangle {
        x: 0; y: parent.height - 44px; width: parent.width; height: 44px;
        background: #eef0f4;
        Text {
            x: 16px; y: 0; width: 340px; height: parent.height;
            text: root.range-text; font-size: 12px; color: #6b7480;
            vertical-alignment: center;
        }
        Text {
            x: parent.width - 280px; y: 0; width: 264px; height: parent.height;
            text: root.tip-text != "" ? root.tip-text
                : (root.scrollable ? "滚轮浏览" : "");
            font-size: 12px;
            color: root.tip-text != "" ? #1f2328 : #a6adb8;
            horizontal-alignment: right; vertical-alignment: center;
        }
    }

    // 表情窗底栏：底部 tab（表情 / 斗图）
    if root.tabbed: Rectangle {
        x: 0; y: parent.height - 44px; width: parent.width; height: 44px;
        background: #eef0f4;
        // 区间文字 + 斗图翻页按钮：用布局按内容宽度自然排开，
        // 避免固定 x 让按钮和区间文字之间留空、甚至压到居中的 tab 上
        HorizontalLayout {
            x: 16px; y: 0; height: parent.height;
            spacing: 12px;
            alignment: start;
            Text {
                text: root.range-text; font-size: 12px; color: #6b7480;
                vertical-alignment: center; horizontal-stretch: 0;
            }
            if root.meme-mode: Text {
                text: "上一页"; font-size: 12px;
                color: ta-prev.has-hover ? #1f2328 : #2164f1;
                vertical-alignment: center; horizontal-stretch: 0;
                ta-prev := TouchArea { mouse-cursor: pointer; clicked => { root.meme_page(-1); } }
            }
            if root.meme-mode: Text {
                text: "下一页"; font-size: 12px;
                color: ta-next.has-hover ? #1f2328 : #2164f1;
                vertical-alignment: center; horizontal-stretch: 0;
                ta-next := TouchArea { mouse-cursor: pointer; clicked => { root.meme_page(1); } }
            }
        }
        // 表情 tab
        Rectangle {
            x: parent.width * 0.5 - 92px; y: 6px; width: 88px; height: 32px;
            border-radius: 8px;
            background: root.tab-index == 0 ? #ffffff : transparent;
            border-width: root.tab-index == 0 ? 1px : 0px;
            border-color: #d8dce2;
            Rectangle {
                x: 12px; y: 8px; width: 16px; height: 16px;
                border-radius: 8px; border-width: 1.6px;
                border-color: root.tab-index == 0 ? #1f2328 : #6b7480;
                background: transparent;
            }
            Rectangle { x: 15px; y: 12px; width: 2px; height: 2px; border-radius: 1px;
                background: root.tab-index == 0 ? #1f2328 : #6b7480; }
            Rectangle { x: 23px; y: 12px; width: 2px; height: 2px; border-radius: 1px;
                background: root.tab-index == 0 ? #1f2328 : #6b7480; }
            Path {
                viewbox-x: 0; viewbox-y: 0; viewbox-width: 12; viewbox-height: 6;
                x: 14px; y: 16px; width: 12px; height: 6px;
                commands: "M 1 1 L 6 5 L 11 1";
                stroke: root.tab-index == 0 ? #1f2328 : #6b7480;
                stroke-width: 1.4px;
            }
            Text {
                x: 34px; y: 0; width: 50px; height: 32px;
                text: "表情"; font-size: 11px;
                color: root.tab-index == 0 ? #1f2328 : #6b7480;
                vertical-alignment: center;
            }
            TouchArea { mouse-cursor: pointer; clicked => { root.tab_clicked(0); } }
        }
        // 斗图 tab
        Rectangle {
            x: parent.width * 0.5 + 4px; y: 6px; width: 88px; height: 32px;
            border-radius: 8px;
            background: root.tab-index == 1 ? #ffffff : transparent;
            border-width: root.tab-index == 1 ? 1px : 0px;
            border-color: #d8dce2;
            Rectangle {
                x: 12px; y: 9px; width: 16px; height: 13px;
                border-radius: 2px; border-width: 1.4px;
                border-color: root.tab-index == 1 ? #1f2328 : #6b7480;
                background: transparent;
            }
            Rectangle { x: 15px; y: 12px; width: 3px; height: 3px; border-radius: 1.5px;
                background: root.tab-index == 1 ? #1f2328 : #6b7480; }
            Path {
                viewbox-x: 0; viewbox-y: 0; viewbox-width: 12; viewbox-height: 6;
                x: 14px; y: 15px; width: 12px; height: 6px;
                commands: "M 1 5 L 4 2 L 7 4 L 10 1 L 11 3";
                stroke: root.tab-index == 1 ? #1f2328 : #6b7480;
                stroke-width: 1.3px;
            }
            Text {
                x: 34px; y: 0; width: 50px; height: 32px;
                text: "斗图"; font-size: 11px;
                color: root.tab-index == 1 ? #1f2328 : #6b7480;
                vertical-alignment: center;
            }
            TouchArea { mouse-cursor: pointer; clicked => { root.tab_clicked(1); } }
        }
        Text {
            x: parent.width - 256px; y: 0; width: 240px; height: parent.height;
            text: root.tip-text != "" ? root.tip-text
                : (root.meme-mode
                    ? (root.meme-loading ? "加载中…"
                        : (root.meme-note != "" ? root.meme-note : ""))
                    : "滚轮浏览");
            font-size: 12px;
            color: root.tip-text != "" ? #1f2328 : #a6adb8;
            horizontal-alignment: right; vertical-alignment: center;
        }
    }
}
}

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
        Duration::ZERO
    }
}

thread_local! {
    static MSW: Rc<MinimalSoftwareWindow> =
        MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    /// 设置窗口（第 2 个组件实例经 XPlatform 计数路由到这里）
    static MSW2: Rc<MinimalSoftwareWindow> =
        MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    /// 符号窗口（第 3 个组件实例；长驻、手动关闭）
    static MSW3: Rc<MinimalSoftwareWindow> =
        MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    /// 表情窗口（第 4 个组件实例；与符号窗互相独立）
    static MSW4: Rc<MinimalSoftwareWindow> =
        MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    /// 软键盘（第 5 个组件实例）
    static MSW5: Rc<MinimalSoftwareWindow> =
        MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    /// 截图覆盖窗（第 6 个组件实例）
    static MSW6: Rc<MinimalSoftwareWindow> =
        MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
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
    if let Ok(g) = CACHE.lock() {
        if let Some((t, v)) = *g {
            if now.duration_since(t) < TTL {
                return v;
            }
        }
    }
    let v = ui_scale_detect();
    if let Ok(mut g) = CACHE.lock() {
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
pub mod mac_backend {
    use super::{ui_scale, Argb, UiBackend};
    use slint::platform::{PointerEventButton, WindowEvent};
    use slint::LogicalPosition;
    use std::sync::Mutex;

    /// 窗口操作类型。
    pub const OP_CONFIGURE: u8 = 0; // 左上原点几何
    pub const OP_SHOW: u8 = 1;
    pub const OP_HIDE: u8 = 2;
    pub const OP_BLIT: u8 = 3; // BGRA 帧
    /// 查询：外壳回填主屏尺寸。要求回调同步返回（不能异步）。
    pub const OP_QUERY_SCREEN: u8 = 5;
    /// 查询：要求外壳回填主屏 backingScaleFactor（存进 buf 的第0 个 f32）。
    pub const OP_QUERY_SCALE: u8 = 6;

    /// 外壳缓存的屏幕信息，由 UI 线程查询时同步读取。
    /// 外壳在主线程首次回调时填好，之后就不再问 —— 避免每次布局都同步往返。
    static SCREEN: Mutex<Option<(i32, i32, f32)>> = Mutex::new(None);

    /// 所在显示器的工作区上下边界（设备 px，**左上原点**，与 core 三端统一坐标系一致）。
    /// 由外壳从 NSScreen.visibleFrame 换算后经 heng_set_work_area 上报。
    ///
    /// 为什么单独存而不是用 SCREEN 的height 代替：visibleFrame 排除了
    /// Dock 与菜单栏，而屏幕整高包含它们。光标贴底时用整高判定会以为
    /// 「下方还有空间」，实际面板会被 Dock 盖住/溢出屏幕。
    static WORK_AREA: Mutex<Option<(i32, i32)>> = Mutex::new(None);

    /// 外壳调用：上报工作区上下边界（设备 px，左上原点）。主线程可随时调
    /// （显示器插拔 / Dock 显隐 / 菜单栏高度变化时重新上报）。
    pub fn set_work_area(top: i32, bottom: i32) {
        *WORK_AREA.lock().unwrap() = Some((top, bottom));
    }

    /// 工作区上下边界；未上报时 None（此时不翻转，维持向下展开）。
    pub fn work_area() -> Option<(i32, i32)> {
        *WORK_AREA.lock().unwrap()
    }

    /// 「字母区内嵌到宿主输入区」开关（inline_preedit）。
    /// 由外壳经 heng_set_inline_preedit 推送，是 macOS 上该开关的唯一真相源。
    ///
    /// 为什么 core 不能自己读 weasel.custom.yaml：那是 Windows weasel 端的
    /// 补丁文件，macOS 上不存在 -> get_path 恒 None -> fallback false ->
    /// core 永远认为「内嵌关」，预览窗条内照显字母；而外壳读 squirrel.yaml
    /// 把字母插进宿主区 -> 同一份字母渲染两遍。推送后 core 与外壳同源。
    static INLINE_PREEDIT: Mutex<Option<bool>> = Mutex::new(None);

    /// 外壳调用：上报 inline_preedit 开关状态（每次会话刷新时推）。
    pub fn set_inline_preedit(on: bool) {
        *INLINE_PREEDIT.lock().unwrap() = Some(on);
    }

    /// 开关状态；未推送时 None（回退到 weasel.custom.yaml 读法）。
    pub fn inline_preedit() -> Option<bool> {
        *INLINE_PREEDIT.lock().unwrap()
    }

    /// 外壳调用：上报主屏尺寸与缩放（主线程，随时可调）。
    pub fn set_screen_info(w: i32, h: i32, scale: f32) {
        *SCREEN.lock().unwrap() = Some((w, h, scale));
    }

    /// 屏幕尺寸（设备像素）。与 Win 的 GetSystemMetrics(SM_CYSCREEN) 同义：取主屏。
    pub fn screen_size() -> Option<(i32, i32)> {
        SCREEN.lock().unwrap().map(|(w, h, _)| (w, h))
    }

    /// 主屏缩放因子（96dpi = 1.0 基准；Retina 返回 2.0）。
    /// 名字带 reported_ 前缀：与本模块 `use super::ui_scale` 引入的全局函数
    /// 同名会撞（E0255），语义也不同—— 这个返回 Option（未上报时为None）。
    pub fn reported_scale() -> Option<f32> {
        SCREEN.lock().unwrap().map(|(_, _, s)| s)
    }

    /// 外壳注册的窗口回调。调用发生在 core 的 UI 线程，
    /// **实现方必须切回主线程再碰 AppKit**（外壳侧用 DispatchQueue.main.async）。
    pub type WindowCb = extern "C" fn(
        ctx: *mut core::ffi::c_void,
        win: u8,
        op: u8,
        // OP_CONFIGURE: [x, y, w, h]；OP_BLIT: 预乘 BGRA 帧
        buf: *const core::ffi::c_void,
        buf_len: usize,
        logical_w: u32,
        logical_h: u32,
    );

    /// ctx 存成 usize 而非裸指针：`*mut c_void` 不满足 `Send`，
    /// 而这个 static 必须能被 UI 线程访问。语义与 `SERVICE_HANDLER` 一致。
    static WINDOW_CB: Mutex<Option<(WindowCb, usize)>> = Mutex::new(None);

    /// 外壳上报的指针事件（**逻辑像素**坐标，DPI 换算 core 侧统一做）。
    #[derive(Clone, Copy)]
    enum RawEvent {
        Moved(f32, f32),
        Pressed(f32, f32),
        Released(f32, f32),
        Wheel(f32, f32, f32, f32),
        Exited,
        CloseRequested,
    }

    static PTR_QUEUE: Mutex<Vec<(u8, RawEvent)>> = Mutex::new(Vec::new());

    /// 上报指针事件类型，供 capi 传参。
    pub const PTR_MOVE: u8 = 0;
    pub const PTR_DOWN: u8 = 1;
    pub const PTR_UP: u8 = 2;
    pub const PTR_WHEEL: u8 = 3;
    pub const PTR_EXIT: u8 = 4;
    pub const PTR_CLOSE: u8 = 5;

    pub fn set_window_handler(cb: Option<WindowCb>, ctx: *mut core::ffi::c_void) {
        *WINDOW_CB.lock().unwrap() = cb.map(|f| (f, ctx as usize));
    }

    /// 外壳在主线程收到鼠标后调用，入队等 UI 线程排空。
    pub fn push_pointer(win: u8, kind: u8, x: f32, y: f32, dx: f32, dy: f32) {
        let ev = match kind {
            PTR_MOVE => RawEvent::Moved(x, y),
            PTR_DOWN => RawEvent::Pressed(x, y),
            PTR_UP => RawEvent::Released(x, y),
            PTR_WHEEL => RawEvent::Wheel(x, y, dx, dy),
            PTR_EXIT => RawEvent::Exited,
            PTR_CLOSE => RawEvent::CloseRequested,
            _ => return,
        };
        PTR_QUEUE.lock().unwrap().push((win, ev));
    }

    pub struct MacWindow {
        /// 各窗口当前尺寸（拖动带 × 排除区计算用）。索引 0=候选 1=设置 2=字母区 3=工具窗
        widths: [u32; 6],
        /// 设置窗拖动中：(拖起时指针x, 指针y, 窗口x, 窗口y)，左上原点
        drag2: Option<(f32, f32, f32, f32)>,
        setting_x: f32,
        setting_y: f32,
        setting_h: u32,
    }

    impl MacWindow {
        pub fn new() -> Option<MacWindow> {
            Some(MacWindow {
                widths: [0; 6],
                drag2: None,
                setting_x: 0.0,
                setting_y: 0.0,
                setting_h: 0,
            })
        }

        fn with_cb<R>(&self, f: impl FnOnce(WindowCb, usize) -> R) -> Option<R> {
            let guard = WINDOW_CB.lock().unwrap();
            guard.map(|(cb, ctx)| f(cb, ctx))
        }
    }

    impl UiBackend for MacWindow {
        fn configure(&mut self, win: u8, x: i32, y: i32, w: u32, h: u32) {
            let idx = (win as usize).min(5);
            self.widths[idx] = w;
            if win == 1 {
                self.setting_x = x as f32;
                self.setting_y = y as f32;
                self.setting_h = h;
            }
            // 几何：4 个 i32 通过 buf 传。buf_len 统一是**字节数**（= 16），
            // 外壳侧直接 memmove，按字节判断长度，不要按元素个数。
            let geo: [i32; 4] = [x, y, w as i32, h as i32];
            self.with_cb(|cb, ctx| {
                cb(
                    ctx as *mut core::ffi::c_void,
                    win,
                    OP_CONFIGURE,
                    geo.as_ptr() as *const core::ffi::c_void,
                    core::mem::size_of_val(&geo),
                    0,
                    0,
                )
            });
        }

        fn set_mapped(&mut self, win: u8, mapped: bool) {
            self.with_cb(|cb, ctx| {
                cb(
                    ctx as *mut core::ffi::c_void,
                    win,
                    if mapped { OP_SHOW } else { OP_HIDE },
                    core::ptr::null(),
                    0,
                    0,
                    0,
                )
            });
            if !mapped && win == 1 {
                self.drag2 = None;
            }
        }

        fn begin_drag(&mut self, win: u8) {
            // 与 mac_backend 内部的顶栏拖动带同一套语义：外壳收到 op=4 后
            // 用屏幕坐标记基准点，后续 leftMouseDragged 直接移动窗口。
            self.with_cb(|cb, ctx| {
                cb(
                    ctx as *mut core::ffi::c_void,
                    win,
                    4,
                    core::ptr::null(),
                    0,
                    0,
                    0,
                )
            });
        }

        fn blit(&mut self, win: u8, buf: &[Argb], w: u32, h: u32) {
            // Argb 是 #[repr(C)] 且字段序 b,g,r,a —— 内存就是预乘 BGRA，
            // 外壳可直接 memcpy 进 CGContext，零转换。
            // buf_len 同样是字节数：Argb 一个4 字节，别传元素个数。
            let bytes = core::mem::size_of_val(buf);
            self.with_cb(|cb, ctx| {
                cb(
                    ctx as *mut core::ffi::c_void,
                    win,
                    OP_BLIT,
                    buf.as_ptr() as *const core::ffi::c_void,
                    bytes,
                    w,
                    h,
                )
            });
        }

        fn poll_events(&mut self, sink: &mut dyn FnMut(u8, WindowEvent)) {
            let queue = std::mem::take(&mut *PTR_QUEUE.lock().unwrap());
            for (win, ev) in queue {
                let tag = win.min(5);
                match ev {
                    RawEvent::Moved(x, y) => sink(tag, WindowEvent::PointerMoved {
                        position: LogicalPosition::new(x, y),
                    }),
                    RawEvent::Pressed(x, y) => {
                        // 设置窗顶部拖动带：另两端分别是 X 的 grab_pointer 与
                        // Win 的 WM_NCHITTEST→HTCAPTION，这里手动判定后移动窗口。
                        if tag == 1 && self.drag2.is_none() && in_drag_band(x, y, self.widths[1])
                        {
                            self.drag2 = Some((x, y, self.setting_x, self.setting_y));
                            // 让外壳进入系统拖动窗口状态（与另两端语义一致）
                            self.with_cb(|cb, ctx| {
                                cb(ctx as *mut core::ffi::c_void, 1, 4, core::ptr::null(), 0, 0, 0)
                            });
                            continue;
                        }
                        // 工具窗顶栏拖动带（顶部 44 逻辑 px，右侧留出 ✕ 按钮）：
                        // 位移只能由外壳按**屏幕坐标**算 —— 窗口内的坐标会随窗口
                        // 一起移动，core 这边按局部坐标算出的位移恒为 0。
                        if (tag == 3 || tag == 4 || tag == 5) && {
                            let sc = ui_scale();
                            // 工具窗顶栏 44pt；软键盘标题栏只有 24pt + 内边距，取 30pt
                            let band = if tag == 5 { 30.0 } else { 44.0 };
                            y < (band * sc).round()
                                && x < self.widths[tag as usize] as f32 - (40.0 * sc).round()
                        } {
                            self.with_cb(|cb, ctx| {
                                cb(
                                    ctx as *mut core::ffi::c_void,
                                    tag,
                                    4,
                                    core::ptr::null(),
                                    0,
                                    0,
                                    0,
                                )
                            });
                            continue;
                        }
                        sink(tag, WindowEvent::PointerPressed {
                            position: LogicalPosition::new(x, y),
                            button: PointerEventButton::Left,
                        });
                    }
                    RawEvent::Released(x, y) => {
                        if tag == 1 && self.drag2.is_some() {
                            self.drag2 = None;
                            continue;
                        }
                        sink(tag, WindowEvent::PointerReleased {
                            position: LogicalPosition::new(x, y),
                            button: PointerEventButton::Left,
                        });
                    }
                    RawEvent::Wheel(x, y, dx, dy) => sink(
                        tag,
                        WindowEvent::PointerScrolled {
                            position: LogicalPosition::new(x, y),
                            delta_x: dx,
                            delta_y: dy,
                        },
                    ),
                    RawEvent::Exited => sink(tag, WindowEvent::PointerExited),
                    RawEvent::CloseRequested => sink(tag, WindowEvent::CloseRequested),
                }
            }
        }
    }

    /// 设置窗顶部拖动带判定。
    /// 与 x11/win 完全一致：顶部 48 逻辑 px，排除左导航列与右侧 × 区。
    ///
    /// 入参 px/py 是**设备像素**（外壳上报的原始量，与 configure/blit 同量级），
    /// 阈值按 scale 换到同一量纲再比。`win_w` 来自 configure，也是设备像素。
    fn in_drag_band(px: f32, py: f32, win_w: u32) -> bool {
        let sc = ui_scale();
        let top = (48.0 * sc).round() as f32;
        let nav_w = (148.0 * sc).round() as f32;
        let excl_x = win_w as f32 - (40.0 * sc).round() as f32;
        py < top && px > nav_w && px < excl_x
    }
}

#[cfg(target_os = "linux")]
mod x11_backend {
    /// 真实屏幕尺寸（设备像素），由 XWindow::new 从 root 几何写入
    pub(super) static SCREEN_PX: std::sync::Mutex<Option<(i32, i32)>> =
        std::sync::Mutex::new(None);
    pub(super) fn screen_px() -> Option<(i32, i32)> {
        *SCREEN_PX.lock().unwrap()
    }
    use super::{Argb, UiBackend, BAR_HEIGHT, X_CONN};
    use slint::platform::WindowEvent;
    use slint::LogicalPosition;
    use std::rc::Rc;
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::*;
    use x11rb::protocol::Event;
    use x11rb::wrapper::ConnectionExt as _;

    pub struct XWindow {
        conn: Rc<x11rb::rust_connection::RustConnection>,
        win: u32,
        gc: u32,
        mapped: bool,
        // 设置窗口（惰性创建；override-redirect 不参与焦点管理）
        win2: Option<u32>,
        gc2: Option<u32>,
        mapped2: bool,
        // 设置窗拖拽状态：(起始root_x, 起始root_y, 窗口x, 窗口y)
        drag2: Option<(i32, i32, i32, i32)>,
        // 设置窗当前宽度（拖动带 × 排除区计算用）
        win2_w: u32,
        // 顶部字母区窗口（惰性创建；无输入事件需求）
        win3: Option<u32>,
        gc3: Option<u32>,
        mapped3: bool,
        // 工具窗口（惰性创建；override-redirect 不参与焦点管理，长驻手动关闭）
        win4: Option<u32>,
        gc4: Option<u32>,
        mapped4: bool,
        drag4: Option<(i32, i32, i32, i32)>,
        win4_w: u32,
        /// 表情窗（第 4 个窗口，独立于符号窗）
        win5: Option<u32>,
        gc5: Option<u32>,
        mapped5: bool,
        drag5: Option<(i32, i32, i32, i32)>,
        win5_w: u32,
        /// 软键盘窗口（第 5 个窗口，独立于工具窗）
        win6: Option<u32>,
        gc6: Option<u32>,
        mapped6: bool,
        drag6: Option<(i32, i32, i32, i32)>,
        win6_w: u32,
        /// 截图覆盖窗（第 6 个窗口，全屏、置顶）
        win7: Option<u32>,
        /// 键盘捕获窗（1×1 普通窗口，只有它能让合成器把物理按键投过来）
        win8: Option<u32>,
        mapped8: bool,
        /// 取字面板（覆盖窗缩小后）拖动状态
        drag7: Option<(i32, i32, i32, i32)>,
        gc7: Option<u32>,
        mapped7: bool,
        /// 截图覆盖窗抓到的按键（X keycode，36=回车 9=Esc）+ Shift 是否按下
        shot_key: Option<(u8, bool)>,
        /// 是否已对 Return/Esc 做了被动抓取
        shot_keys: bool,
        /// 抓焦点前 X 的焦点窗口（关闭文字输入时还回去）
        prev_focus: u32,
        /// _NET_WM_NAME 原子（按标题找窗口用，0 = 未取到）
        net_wm_name: u32,
        /// X 键盘映射（keycode → keysyms），文字工具用
        keymap: Vec<u32>,
        keymap_min: usize,
        keymap_per: usize,
    }

    // void 请求统一校验：失败打印并返回 None（XWindow::new 用 ? 传导）
    macro_rules! check_void {
        ($req:expr, $what:expr) => {
            match $req {
                Ok(cookie) => match cookie.check() {
                    Ok(()) => Some(()),
                    Err(e) => {
                        eprintln!("heng-ui: {} 失败: {e}", $what);
                        None
                    }
                },
                Err(e) => {
                    eprintln!("heng-ui: {} 失败: {e}", $what);
                    None
                }
            }
        };
    }

    impl XWindow {
        /// 截图覆盖窗要被动抓取的键位：回车/Esc/方向键 + 尺寸输入用的
        /// 数字、退格、Tab（X 固定 keycode）。
        const SHOT_KEYS: [u8; 29] = [
            36, 9, 111, 113, 114, 116, // Return / Esc / ↑ ← → ↓
            22, 23, 119, // Backspace / Tab / Delete
            // Delete 用来删掉选中的注释（macOS ⌫/⌦）
            10, 11, 12, 13, 14, 15, 16, 17, 18, 19, // 主键盘数字 1..0
            79, 80, 81, 82, 83, 84, 85, 86, 87, 90, // 小键盘 1..9 / 0
        ];
        pub fn new() -> Option<Self> {
            let (conn, screen_num) = x11rb::connect(None).ok()?;
            let conn = Rc::new(conn);
            // 记录真实屏幕尺寸：core 的 screen_size() 在 Linux 上原先写死 1920x1080，
            // 16:10 屏（1920x1200）会让截图覆盖窗/软键盘少覆盖一截。
            if let Some(root) = conn.setup().roots.get(screen_num) {
                *SCREEN_PX.lock().unwrap() =
                    Some((root.width_in_pixels as i32, root.height_in_pixels as i32));
            }
            // 登记给 work_area_at（屏幕工作区查询）
            X_CONN.with(|c| *c.borrow_mut() = Some(conn.clone()));
            let screen = conn.setup().roots[screen_num].clone();
            // 找 32 位 TrueColor 视觉（ARGB，支持透明圆角）
            let mut visual = None;
            for d in &screen.allowed_depths {
                if d.depth == 32 {
                    for v in &d.visuals {
                        if v.class == VisualClass::TRUE_COLOR {
                            visual = Some(*v);
                            break;
                        }
                    }
                }
            }
            let Some(visual) = visual else {
                eprintln!("heng-ui: 未找到 32 位 TrueColor 视觉");
                return None;
            };
            let win = match conn.generate_id() {
                Ok(v) => v,
                Err(e) => { eprintln!("heng-ui: generate_id win 失败: {e}"); return None; }
            };
            let gc = match conn.generate_id() {
                Ok(v) => v,
                Err(e) => { eprintln!("heng-ui: generate_id gc 失败: {e}"); return None; }
            };
            let cmap = match conn.generate_id() {
                Ok(v) => v,
                Err(e) => { eprintln!("heng-ui: generate_id cmap 失败: {e}"); return None; }
            };
            check_void!(
                conn.create_colormap(ColormapAlloc::NONE, cmap, screen.root, visual.visual_id),
                "create_colormap"
            )?;
            let aux = CreateWindowAux::new()
                .override_redirect(1)
                .colormap(cmap)
                // 深度与父窗口不同时，X 协议要求显式指定 border_pixel（否则 BadMatch）
                .border_pixel(0)
                .event_mask(
                    EventMask::EXPOSURE
                        | EventMask::BUTTON_PRESS
                        | EventMask::BUTTON_RELEASE
                        | EventMask::POINTER_MOTION
                        | EventMask::LEAVE_WINDOW,
                );
            check_void!(
                conn.create_window(
                    32,
                    win,
                    screen.root,
                    200,
                    500,
                    160,
                    BAR_HEIGHT as u16,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    visual.visual_id,
                    &aux,
                ),
                "create_window"
            )?;
            check_void!(conn.create_gc(gc, win, &CreateGCAux::new()), "create_gc")?;
            conn.flush().ok()?;
            Some(Self { conn, win, gc, mapped: false, win2: None, gc2: None, mapped2: false, win3: None, gc3: None, mapped3: false, drag2: None, win2_w: 0, win4: None, gc4: None, mapped4: false, drag4: None, win4_w: 0, win5: None, gc5: None, mapped5: false, drag5: None, win5_w: 0, win6: None, gc6: None, mapped6: false, drag6: None, win6_w: 0, win7: None, gc7: None, mapped7: false, win8: None, mapped8: false, drag7: None, shot_key: None, shot_keys: false, prev_focus: 0, net_wm_name: 0, keymap: Vec::new(), keymap_min: 8, keymap_per: 2 })
        }

        /// 惰性创建顶部字母区窗口（override-redirect、不接收输入，纯展示）
        fn ensure_letters(&mut self) -> u32 {
            if let Some(w3) = self.win3 {
                return w3;
            }
            let conn = &self.conn;
            let screen = conn.setup().roots.first().unwrap().clone();
            let mut visual = None;
            for d in &screen.allowed_depths {
                if d.depth == 32 {
                    for v in &d.visuals {
                        if v.class == VisualClass::TRUE_COLOR {
                            visual = Some(*v);
                            break;
                        }
                    }
                }
            }
            let Some(visual) = visual else {
                eprintln!("heng-ui: 字母区未找到 32 位视觉");
                return self.win;
            };
            let Ok(win3) = conn.generate_id() else {
                return self.win;
            };
            let Ok(gc3) = conn.generate_id() else {
                return self.win;
            };
            let cmap = match conn.generate_id() {
                Ok(v) => v,
                Err(_) => return self.win,
            };
            if check_void!(
                conn.create_colormap(ColormapAlloc::NONE, cmap, screen.root, visual.visual_id),
                "create_colormap3"
            )
            .is_none()
            {
                return self.win;
            }
            // 无输入需求：仅 EXPOSURE；override-redirect 同候选窗
            let aux = CreateWindowAux::new()
                .override_redirect(1)
                .colormap(cmap)
                .border_pixel(0)
                .event_mask(EventMask::EXPOSURE);
            if check_void!(
                conn.create_window(
                    32,
                    win3,
                    screen.root,
                    200,
                    500,
                    (super::lay_panel_w() as f32 * super::ui_scale()).round() as u16,
                    (24.0 * super::ui_scale()).round() as u16,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    visual.visual_id,
                    &aux,
                ),
                "create_window3"
            )
            .is_none()
            {
                return self.win;
            }
            if check_void!(conn.create_gc(gc3, win3, &CreateGCAux::new()), "create_gc3").is_none() {
                return self.win;
            }
            conn.flush().ok();
            self.win3 = Some(win3);
            self.gc3 = Some(gc3);
            win3
        }

        /// 惰性创建设置窗口（override-redirect，不参与焦点管理；同为 32 位视觉）
        fn ensure_set(&mut self) -> u32 {
            if let Some(w2) = self.win2 {
                return w2;
            }
            let conn = &self.conn;
            let screen_num = conn.setup().roots.len() - 1; // 占位，下面重新取根
            let _ = screen_num;
            // 重新取默认屏幕（new 时保存的 screen 已不可用，这里按 root 视觉重查）
            let screen = self.conn.setup().roots.first().unwrap().clone();
            let mut visual = None;
            for d in &screen.allowed_depths {
                if d.depth == 32 {
                    for v in &d.visuals {
                        if v.class == VisualClass::TRUE_COLOR {
                            visual = Some(*v);
                            break;
                        }
                    }
                }
            }
            let Some(visual) = visual else {
                eprintln!("heng-ui: 设置窗口未找到 32 位视觉");
                return self.win; // 兜底：复用候选窗（不理想但可用）
            };
            let win2 = match conn.generate_id() {
                Ok(v) => v,
                Err(_) => return self.win,
            };
            let gc2 = match conn.generate_id() {
                Ok(v) => v,
                Err(_) => return self.win,
            };
            let cmap = match conn.generate_id() {
                Ok(v) => v,
                Err(_) => return self.win,
            };
            if check_void!(
                conn.create_colormap(ColormapAlloc::NONE, cmap, screen.root, visual.visual_id),
                "create_colormap2"
            )
            .is_none()
            {
                return self.win;
            }
            let aux = CreateWindowAux::new()
                .colormap(cmap)
                .border_pixel(0)
                // 必须与候选窗一致：override-redirect 不参与焦点管理——
                // 否则点击设置窗会夺走 X 焦点，关闭后焦点落空（编辑器失焦
                // 打字无反应，且与哪套 IM 无关）
                .override_redirect(1)
                .event_mask(
                    EventMask::EXPOSURE
                        | EventMask::BUTTON_PRESS
                        | EventMask::BUTTON_RELEASE
                        | EventMask::POINTER_MOTION
                        | EventMask::LEAVE_WINDOW,
                );
            if check_void!(
                conn.create_window(
                    32,
                    win2,
                    screen.root,
                    200,
                    500,
                    (640.0 * super::ui_scale()).round() as u16,
                    (480.0 * super::ui_scale()).round() as u16,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    visual.visual_id,
                    &aux,
                ),
                "create_window2"
            )
            .is_none()
            {
                return self.win;
            }
            if check_void!(conn.create_gc(gc2, win2, &CreateGCAux::new()), "create_gc2").is_none() {
                return self.win;
            }
            conn.flush().ok();
            self.win2 = Some(win2);
            self.gc2 = Some(gc2);
            win2
        }

        /// 惰性创建工具窗口（与设置窗同样 override-redirect：点击不夺 X 焦点，
        /// 否则插入的字符送不进宿主应用）。尺寸固定，位置由拖动记忆。
        /// 创建工具窗口：emoji=true 建表情窗（win 4），否则建符号窗（win 3）。
        /// 两者都是 override-redirect + 32 位视觉 + 不夺焦点。
        fn ensure_pane(&mut self, emoji: bool) -> u32 {
            if emoji {
                if let Some(w) = self.win5 {
                    return w;
                }
            } else if let Some(w) = self.win4 {
                return w;
            }
            let conn = &self.conn;
            let screen = self.conn.setup().roots.first().unwrap().clone();
            let mut visual = None;
            for d in &screen.allowed_depths {
                if d.depth == 32 {
                    for v in &d.visuals {
                        if v.class == VisualClass::TRUE_COLOR {
                            visual = Some(*v);
                            break;
                        }
                    }
                }
            }
            let Some(visual) = visual else {
                eprintln!("heng-ui: 工具窗口未找到 32 位视觉");
                return self.win;
            };
            let (Ok(win_id), Ok(gc), Ok(cmap)) =
                (conn.generate_id(), conn.generate_id(), conn.generate_id())
            else {
                return self.win;
            };
            if check_void!(
                conn.create_colormap(ColormapAlloc::NONE, cmap, screen.root, visual.visual_id),
                "create_colormap4"
            )
            .is_none()
            {
                return self.win;
            }
            let aux = CreateWindowAux::new()
                .colormap(cmap)
                .border_pixel(0)
                .override_redirect(1)
                .event_mask(
                    EventMask::EXPOSURE
                        | EventMask::BUTTON_PRESS
                        | EventMask::BUTTON_RELEASE
                        | EventMask::POINTER_MOTION
                        | EventMask::LEAVE_WINDOW,
                );
            let (cw, ch) = if emoji {
                (super::PANE_EMOJI.win_w, super::PANE_EMOJI.win_h)
            } else {
                (super::PANE_SYMBOLS.win_w, super::PANE_SYMBOLS.win_h)
            };
            if check_void!(
                conn.create_window(
                    32,
                    win_id,
                    screen.root,
                    420,
                    180,
                    (cw * super::ui_scale()).round() as u16,
                    (ch * super::ui_scale()).round() as u16,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    visual.visual_id,
                    &aux,
                ),
                "create_window4"
            )
            .is_none()
            {
                return self.win;
            }
            if check_void!(conn.create_gc(gc, win_id, &CreateGCAux::new()), "create_gc4").is_none() {
                return self.win;
            }
            conn.flush().ok();
            if emoji {
                self.win5 = Some(win_id);
                self.gc5 = Some(gc);
            } else {
                self.win4 = Some(win_id);
                self.gc4 = Some(gc);
            }
            win_id
        }

        /// 惰性创建软键盘窗口（1028×344 逻辑px；override-redirect、不夺焦点）。
        /// 与工具窗一样是 32 位 ARGB + 独立 GC；事件走 win6 → tag 5。
        fn ensure_vkbd(&mut self) -> Option<u32> {
            if let Some(w) = self.win6 {
                return Some(w);
            }
            let conn = &self.conn;
            let screen = self.conn.setup().roots.first().unwrap().clone();
            let mut visual = None;
            for d in &screen.allowed_depths {
                if d.depth == 32 {
                    for v in &d.visuals {
                        if v.class == VisualClass::TRUE_COLOR {
                            visual = Some(*v);
                            break;
                        }
                    }
                }
            }
            let Some(visual) = visual else {
                eprintln!("heng-ui: 软键盘窗口未找到 32 位视觉");
                return None;
            };
            let (Ok(win_id), Ok(gc), Ok(cmap)) =
                (conn.generate_id(), conn.generate_id(), conn.generate_id())
            else {
                return None;
            };
            if check_void!(
                conn.create_colormap(ColormapAlloc::NONE, cmap, screen.root, visual.visual_id),
                "create_colormap6"
            )
            .is_none()
            {
                return None;
            }
            let aux = CreateWindowAux::new()
                .colormap(cmap)
                .border_pixel(0)
                .override_redirect(1)
                .event_mask(
                    EventMask::EXPOSURE
                        | EventMask::BUTTON_PRESS
                        | EventMask::BUTTON_RELEASE
                        | EventMask::POINTER_MOTION
                        | EventMask::LEAVE_WINDOW,
                );
            let scale = super::ui_scale();
            let cw = (super::VKBD_WIN_W * scale).round() as u16;
            let ch = (super::VKBD_WIN_H * scale).round() as u16;
            if check_void!(
                conn.create_window(
                    32,
                    win_id,
                    screen.root,
                    420,
                    640,
                    cw,
                    ch,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    visual.visual_id,
                    &aux,
                ),
                "create_window6"
            )
            .is_none()
            {
                return None;
            }
            if check_void!(conn.create_gc(gc, win_id, &CreateGCAux::new()), "create_gc6").is_none() {
                return None;
            }
            conn.flush().ok();
            self.win6 = Some(win_id);
            self.gc6 = Some(gc);
            Some(win_id)
        }

        /// 惰性创建截图覆盖窗：全屏、32 位 ARGB、override-redirect、置顶。
        fn ensure_shot(&mut self) -> Option<u32> {
            if let Some(w) = self.win7 {
                return Some(w);
            }
            let conn = &self.conn;
            let screen = self.conn.setup().roots.first().unwrap().clone();
            let mut visual = None;
            for d in &screen.allowed_depths {
                if d.depth == 32 {
                    for v in &d.visuals {
                        if v.class == VisualClass::TRUE_COLOR {
                            visual = Some(*v);
                            break;
                        }
                    }
                }
            }
            let Some(visual) = visual else {
                eprintln!("heng-ui: 截图窗口未找到 32 位视觉");
                return None;
            };
            let (Ok(win_id), Ok(gc), Ok(cmap)) =
                (conn.generate_id(), conn.generate_id(), conn.generate_id())
            else {
                return None;
            };
            if check_void!(
                conn.create_colormap(ColormapAlloc::NONE, cmap, screen.root, visual.visual_id),
                "create_colormap7"
            )
            .is_none()
            {
                return None;
            }
            let aux = CreateWindowAux::new()
                .colormap(cmap)
                .border_pixel(0)
                .override_redirect(1)
                .event_mask(
                    EventMask::EXPOSURE
                        | EventMask::BUTTON_PRESS
                        | EventMask::BUTTON_RELEASE
                        | EventMask::POINTER_MOTION
                        | EventMask::LEAVE_WINDOW,
                );
            if check_void!(
                conn.create_window(
                    32,
                    win_id,
                    screen.root,
                    0,
                    0,
                    screen.width_in_pixels,
                    screen.height_in_pixels,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    visual.visual_id,
                    &aux,
                ),
                "create_window7"
            )
            .is_none()
            {
                return None;
            }
            if check_void!(conn.create_gc(gc, win_id, &CreateGCAux::new()), "create_gc7").is_none() {
                return None;
            }
            conn.flush().ok();
            self.win7 = Some(win_id);
            self.gc7 = Some(gc);
            Some(win_id)
        }

        /// 键盘捕获窗：1×1 的**普通（非 override-redirect）**窗口。
        ///
        /// 为什么需要它：Wayland 会话里合成器只把物理按键投给「活动窗口」，
        /// 而截图覆盖窗是 override-redirect，合成器不给焦点、X 侧 grab 也
        /// 收不到按键（XTest 能过是因为绕过了合成器）。把 1×1 普通窗口激活，
        /// 合成器就会把 XWayland 当活动客户端，按键经 X 焦点送到这里。
        fn ensure_keywin(&mut self) -> Option<u32> {
            if let Some(w) = self.win8 {
                return Some(w);
            }
            let screen = self.conn.setup().roots.first()?.clone();
            let mut visual = None;
            for d in &screen.allowed_depths {
                if d.depth == 32 {
                    for v in &d.visuals {
                        if v.class == VisualClass::TRUE_COLOR {
                            visual = Some(*v);
                            break;
                        }
                    }
                }
            }
            let Some(visual) = visual else {
                return None;
            };
            let (Ok(win_id), Ok(cmap)) = (self.conn.generate_id(), self.conn.generate_id()) else {
                return None;
            };
            if check_void!(
                self.conn
                    .create_colormap(ColormapAlloc::NONE, cmap, screen.root, visual.visual_id),
                "create_colormap8"
            )
            .is_none()
            {
                return None;
            }
            let aux = CreateWindowAux::new()
                .colormap(cmap)
                .background_pixel(0) // 全透明，1×1 不挡画面
                .border_pixel(0)
                .event_mask(
                    EventMask::KEY_PRESS | EventMask::KEY_RELEASE | EventMask::FOCUS_CHANGE,
                );
            if check_void!(
                self.conn.create_window(
                    32,
                    win_id,
                    screen.root,
                    0,
                    0,
                    1,
                    1,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    visual.visual_id,
                    &aux,
                ),
                "create_window8"
            )
            .is_none()
            {
                return None;
            }
            let _ = self.conn.change_property8(
                PropMode::REPLACE,
                win_id,
                AtomEnum::WM_NAME,
                AtomEnum::STRING,
                b"heng-shot-key",
            );
            self.conn.flush().ok();
            self.win8 = Some(win_id);
            Some(win_id)
        }

        /// 开关键盘捕获窗：mapped 时激活它（拿按键），关闭时收回焦点。
        fn shot_key_window(&mut self, on: bool) {
            if on {
                let Some(w) = self.ensure_keywin() else {
                    return;
                };
                if self.mapped8 {
                    return;
                }
                let _ = self.conn.map_window(w);
                self.conn.flush().ok();
                let root = self
                    .conn
                    .setup()
                    .roots
                    .first()
                    .map(|s| s.root)
                    .unwrap_or(0);
                let atom = self
                    .conn
                    .intern_atom(true, b"_NET_ACTIVE_WINDOW")
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .map(|r| r.atom)
                    .unwrap_or(0);
                if atom != 0 {
                    let ev = ClientMessageEvent::new(32, w, atom, [1u32, 0, 0, 0, 0]);
                    let _ = self.conn.send_event(
                        false,
                        root,
                        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                        ev,
                    );
                }
                let _ = self
                    .conn
                    .set_input_focus(InputFocus::PARENT, w, x11rb::CURRENT_TIME);
                self.conn.flush().ok();
                self.mapped8 = true;
                super::ui_log("shot: 键盘捕获窗已激活");
            } else if self.mapped8 {
                if let Some(w) = self.win8 {
                    let _ = self.conn.unmap_window(w);
                }
                self.conn.flush().ok();
                self.mapped8 = false;
                super::ui_log("shot: 键盘捕获窗已收回");
            }
        }

        fn configure(&mut self, win: u32, x: i32, y: i32, w: u32, h: u32) {
            if Some(win) == self.win2 {
                self.win2_w = w;
            }
            if Some(win) == self.win4 {
                self.win4_w = w;
            }
            if Some(win) == self.win5 {
                self.win5_w = w;
            }
            if Some(win) == self.win6 {
                self.win6_w = w;
            }
            let aux = ConfigureWindowAux::new().x(x).y(y).width(w as u32).height(h as u32);
            let _ = match self.conn.configure_window(win, &aux) {
                Ok(c) => c.check(),
                Err(_) => Err(x11rb::errors::ReplyError::ConnectionError(
                    x11rb::errors::ConnectionError::UnknownError,
                )),
            };
            self.conn.flush().ok();
        }

        fn set_mapped(&mut self, win: u32, mapped: bool) {
            let is_set_win = self.win2 == Some(win);
            let is_letters = self.win3 == Some(win);
            let is_tools = self.win4 == Some(win);
            let is_emoji = self.win5 == Some(win);
            // 软键盘 / 截图覆盖窗必须各自记映射状态：以前没有这两个分支，
            // 它们的状态会落到候选窗的 self.mapped 上 —— 候选窗不可见时
            // 关软键盘会命中 cur == mapped 提前返回，窗口永远留在屏幕上。
            let is_vkbd = self.win6 == Some(win);
            let is_shot = self.win7 == Some(win);
            let cur = if is_set_win {
                self.mapped2
            } else if is_letters {
                self.mapped3
            } else if is_tools {
                self.mapped4
            } else if is_emoji {
                self.mapped5
            } else if is_vkbd {
                self.mapped6
            } else if is_shot {
                self.mapped7
            } else {
                self.mapped
            };
            if cur == mapped {
                return;
            }
            let result = if mapped {
                self.conn.map_window(win).map(|c| c.check()).unwrap_or_else(|e| Err(e.into()))
            } else {
                self.conn.unmap_window(win).map(|c| c.check()).unwrap_or_else(|e| Err(e.into()))
            };
            if result.is_ok() {
                if is_set_win {
                    self.mapped2 = mapped;
                } else if is_letters {
                    self.mapped3 = mapped;
                } else if is_tools {
                    self.mapped4 = mapped;
                } else if is_emoji {
                    self.mapped5 = mapped;
                } else if is_vkbd {
                    self.mapped6 = mapped;
                } else if is_shot {
                    self.mapped7 = mapped;
                } else {
                    self.mapped = mapped;
                }
            }
            self.conn.flush().ok();
        }

        fn blit(&mut self, win: u32, buf: &[Argb], w: u32, h: u32) {
            let gc = if self.win2 == Some(win) {
                self.gc2.unwrap_or(self.gc)
            } else if self.win3 == Some(win) {
                self.gc3.unwrap_or(self.gc)
            } else if self.win4 == Some(win) {
                self.gc4.unwrap_or(self.gc)
            } else if self.win5 == Some(win) {
                self.gc5.unwrap_or(self.gc)
            } else if self.win6 == Some(win) {
                self.gc6.unwrap_or(self.gc)
            } else if self.win7 == Some(win) {
                self.gc7.unwrap_or(self.gc)
            } else {
                self.gc
            };
            let mut data = Vec::with_capacity(buf.len() * 4);
            for p in buf {
                data.push(p.b);
                data.push(p.g);
                data.push(p.r);
                data.push(p.a);
            }
            let result = self
                .conn
                .put_image(
                    ImageFormat::Z_PIXMAP,
                    win,
                    gc,
                    w as u16,
                    h as u16,
                    0,
                    0,
                    0,
                    32,
                    &data,
                )
                .map(|c| c.check())
                .unwrap_or_else(|e| Err(e.into()));
            if let Err(e) = &result {
                eprintln!("heng-ui: put_image 失败: {e:?}");
            }
            self.conn.flush().ok();
        }

        fn poll_events(&mut self, sink: &mut dyn FnMut(u8, WindowEvent)) {
            while let Some(event) = self.conn.poll_for_event().unwrap_or(None) {
                // 按接收窗口分流：候选窗 / 设置窗口
                let ev_win = match &event {
                    Event::MotionNotify(m) => m.event,
                    Event::ButtonPress(b) => b.event,
                    Event::ButtonRelease(b) => b.event,
                    Event::LeaveNotify(l) => l.event,
                    Event::KeyPress(k) => k.event,
                    _ => 0,
                };
                if let Event::KeyPress(k) = &event {
                    let root = self
                        .conn
                        .setup()
                        .roots
                        .first()
                        .map(|s| s.root)
                        .unwrap_or(0);
                    if self.shot_keys && k.event == root {
                        self.shot_key =
                            Some((k.detail, k.state.contains(KeyButMask::SHIFT)));
                        continue;
                    }
                }
                let tag = if Some(ev_win) == self.win2 {
                    1
                } else if ev_win == self.win {
                    0
                } else if Some(ev_win) == self.win4 {
                    3
                } else if Some(ev_win) == self.win5 {
                    4
                } else if Some(ev_win) == self.win6 {
                    5
                } else if Some(ev_win) == self.win7 {
                    6
                } else if Some(ev_win) == self.win8 {
                    6
                } else {
                    continue;
                };
                match event {
                    Event::MotionNotify(m) => {
                        // 拖拽中：指针事件只用于移动窗口，不透传给 UI
                        if tag == 6 {
                            if let Some((sx, sy, wx, wy)) = self.drag7 {
                                let nx = wx + (m.root_x as i32 - sx);
                                let ny = wy + (m.root_y as i32 - sy);
                                let aux = ConfigureWindowAux::new().x(nx).y(ny);
                                let _ = self
                                    .conn
                                    .configure_window(self.win7.unwrap_or(self.win), &aux);
                                self.conn.flush().ok();
                                continue;
                            }
                        }
                        if tag == 3 || tag == 4 || tag == 5 {
                            let (drag, win) = if tag == 5 {
                                (self.drag6, self.win6)
                            } else if tag == 4 {
                                (self.drag5, self.win5)
                            } else {
                                (self.drag4, self.win4)
                            };
                            if let Some((sx, sy, wx, wy)) = drag {
                                let nx = wx + (m.root_x as i32 - sx);
                                let ny = wy + (m.root_y as i32 - sy);
                                // 工具窗拖动：同步候选窗用的屏幕位置（tag 4 = 表情窗）
                                if tag == 3 || tag == 4 {
                                    super::PANE_SCREEN_POS.lock().unwrap()
                                        [if tag == 4 { 1 } else { 0 }] = (nx, ny);
                                }
                                let aux = ConfigureWindowAux::new().x(nx).y(ny);
                                let _ = self.conn.configure_window(win.unwrap_or(self.win), &aux);
                                self.conn.flush().ok();
                                continue;
                            }
                        }
                        if let Some((sx, sy, wx, wy)) = self.drag2 {
                            let nx = wx + (m.root_x as i32 - sx);
                            let ny = wy + (m.root_y as i32 - sy);
                            let aux = ConfigureWindowAux::new().x(nx).y(ny);
                            let _ = self.conn.configure_window(
                                self.win2.unwrap_or(self.win),
                                &aux,
                            );
                            self.conn.flush().ok();
                            continue;
                        }
                        sink(tag, WindowEvent::PointerMoved {
                            position: LogicalPosition::new(m.event_x as f32, m.event_y as f32),
                        });
                    }
                    Event::KeyPress(k) => {
                        if tag == 6 {
                            // 36 = Return，9 = Esc；文字编辑时还要转字符
                            self.shot_key =
                                Some((k.detail, k.state.contains(KeyButMask::SHIFT)));
                        }
                    }
                    Event::ButtonPress(b) => {
                        if tag == 6 && b.detail == 3 {
                            // 右键取消（对齐 macOS 右键取消）
                            self.shot_key = Some((9, false));
                            continue;
                        }
                        // 滚轮：4/5 垂直（上/下），6/7 水平（左/右），每 notch 50 逻辑px
                        if (4..=7).contains(&b.detail) {
                            let (dx, dy) = match b.detail {
                                4 => (0.0, 50.0),
                                5 => (0.0, -50.0),
                                6 => (-50.0, 0.0),
                                _ => (50.0, 0.0),
                            };
                            sink(tag, WindowEvent::PointerScrolled {
                                position: LogicalPosition::new(
                                    b.event_x as f32,
                                    b.event_y as f32,
                                ),
                                delta_x: dx,
                                delta_y: dy,
                            });
                            continue;
                        }
                        // 设置窗顶部拖动带（镜像 Windows WM_NCHITTEST 语义：
                        // 顶部 48 逻辑px，左导航列与 × 按钮区除外）
                        if b.detail == 1 && tag == 1 && self.drag2.is_none() {
                            let scale = super::ui_scale();
                            let top = (48.0 * scale).round() as i32;
                            let nav_w = (148.0 * scale).round() as i32;
                            let excl_x = self.win2_w as i32 - (40.0 * scale).round() as i32;
                            let (ex, ey) = (b.event_x as i32, b.event_y as i32);
                            if ey < top && ex > nav_w && ex < excl_x {
                                // 抓住指针：拖动期间即使指针移出窗口也持续收到事件
                                let grab = self.conn.grab_pointer(
                                    true,
                                    b.event,
                                    EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
                                    GrabMode::ASYNC,
                                    GrabMode::ASYNC,
                                    x11rb::NONE,
                                    x11rb::NONE,
                                    x11rb::CURRENT_TIME,
                                );
                                if let Ok(cookie) = grab {
                                    if let Ok(reply) = cookie.reply() {
                                        if reply.status != GrabStatus::SUCCESS {
                                            eprintln!("heng-ui: 拖动 grab 失败: {:?}", reply.status);
                                        }
                                    }
                                }
                                // 窗口当前位置 = root 指针坐标 - 窗口内坐标
                                self.drag2 = Some((
                                    b.root_x as i32,
                                    b.root_y as i32,
                                    b.root_x as i32 - b.event_x as i32,
                                    b.root_y as i32 - b.event_y as i32,
                                ));
                                continue;
                            }
                        }
                        // 工具窗顶部拖动带（顶部 44 逻辑px；避开左侧 tab 栏
                        // 与右侧 ✕ 按钮，避免拖动吞掉点击）
                        if b.detail == 1 && (tag == 3 || tag == 4) {
                            let is_emoji = tag == 4;
                            let dragging = if is_emoji {
                                self.drag5.is_some()
                            } else {
                                self.drag4.is_some()
                            };
                            let win_w = if is_emoji { self.win5_w } else { self.win4_w };
                            let scale = super::ui_scale();
                            let top = (44.0 * scale).round() as i32;
                            // 顶栏只有标题与 ✕，右边留出关闭按钮宽度即可
                            let excl_x = win_w as i32 - (40.0 * scale).round() as i32;
                            let (ex, ey) = (b.event_x as i32, b.event_y as i32);
                            if !dragging && ey < top && ex < excl_x {
                                let grab = self.conn.grab_pointer(
                                    true,
                                    b.event,
                                    EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
                                    GrabMode::ASYNC,
                                    GrabMode::ASYNC,
                                    x11rb::NONE,
                                    x11rb::NONE,
                                    x11rb::CURRENT_TIME,
                                );
                                if let Ok(cookie) = grab {
                                    if let Ok(reply) = cookie.reply() {
                                        if reply.status != GrabStatus::SUCCESS {
                                            eprintln!("heng-ui: 工具窗拖动 grab 失败: {:?}", reply.status);
                                        }
                                    }
                                }
                                let st = (
                                    b.root_x as i32,
                                    b.root_y as i32,
                                    b.root_x as i32 - ex,
                                    b.root_y as i32 - ey,
                                );
                                if is_emoji {
                                    self.drag5 = Some(st);
                                } else {
                                    self.drag4 = Some(st);
                                }
                                continue;
                            }
                        }
                        if b.detail == 1 {
                            sink(tag, WindowEvent::PointerPressed {
                                position: LogicalPosition::new(b.event_x as f32, b.event_y as f32),
                                button: slint::platform::PointerEventButton::Left,
                            });
                        }
                    }
                    Event::ButtonRelease(b) if b.detail == 1 => {
                        if self.drag2.is_some()
                            || self.drag4.is_some()
                            || self.drag5.is_some()
                            || self.drag6.is_some()
                            || self.drag7.is_some()
                        {
                            self.drag2 = None;
                            self.drag4 = None;
                            self.drag5 = None;
                            self.drag6 = None;
                            self.drag7 = None;
                            let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
                            self.conn.flush().ok();
                            continue;
                        }
                        sink(tag, WindowEvent::PointerReleased {
                            position: LogicalPosition::new(b.event_x as f32, b.event_y as f32),
                            button: slint::platform::PointerEventButton::Left,
                        });
                    }
                    Event::LeaveNotify(_) => {
                        sink(tag, WindowEvent::PointerExited);
                    }
                    _ => {}
                }
            }
        }
    }

    impl UiBackend for XWindow {
        fn configure(&mut self, win: u8, x: i32, y: i32, w: u32, h: u32) {
            if win == 2 {
                let win_id = self.ensure_letters();
                return XWindow::configure(self, win_id, x, y, w, h);
            }
            if win == 3 || win == 4 {
                let emoji = win == 4;
                // 记下窗口当前位置：搜索框候选窗按它换算绝对坐标（拖动后也会更新）
                super::PANE_SCREEN_POS.lock().unwrap()[if emoji { 1 } else { 0 }] = (x, y);
                let win_id = self.ensure_pane(emoji);
                let (cw, ch) = if emoji {
                    (super::PANE_EMOJI.win_w, super::PANE_EMOJI.win_h)
                } else {
                    (super::PANE_SYMBOLS.win_w, super::PANE_SYMBOLS.win_h)
                };
                let w = (cw * super::ui_scale()).round() as u32;
                let h = (ch * super::ui_scale()).round() as u32;
                return XWindow::configure(self, win_id, x, y, w, h);
            }
            if win == 5 {
                if let Some(win_id) = self.ensure_vkbd() {
                    XWindow::configure(self, win_id, x, y, w, h);
                }
                return;
            }
            if win == 6 {
                if let Some(win_id) = self.ensure_shot() {
                    XWindow::configure(self, win_id, x, y, w, h);
                }
                return;
            }
            let w = if win == 1 {
                self.ensure_set();
                (640.0 * super::ui_scale()).round() as u32
            } else {
                w
            };
            let h = if win == 1 {
                (480.0 * super::ui_scale()).round() as u32
            } else {
                h
            };
            let win_id = if win == 1 {
                self.win2.unwrap_or(self.win)
            } else {
                self.win
            };
            XWindow::configure(self, win_id, x, y, w, h)
        }
        fn set_mapped(&mut self, win: u8, mapped: bool) {
            if win == 6 {
                if let Some(win_id) = self.ensure_shot() {
                    // 注意：这里**不能**用 .check()/.reply() 做同步等待。之前用
                    // XGrabKeyboard + reply() 抓整个键盘，一旦别的客户端正持有
                    // 键盘 grab，请求会被挂住，UI 线程直接卡死 → 全屏覆盖窗
                    // 关不掉（真实事故）。改成只对 Return/Esc 做被动抓取，
                    // 且全程 fire-and-forget。
                    if mapped {
                        let _ = self.conn.map_window(win_id);
                        let aux = ConfigureWindowAux::new()
                            .stack_mode(x11rb::protocol::xproto::StackMode::ABOVE);
                        let _ = self.conn.configure_window(win_id, &aux);
                        let root = self
                            .conn
                            .setup()
                            .roots
                            .first()
                            .map(|s| s.root)
                            .unwrap_or(0);
                        // 逐个键位被动抓取（不能用 AnyKey：fcitx5 自己
                        // 占着全局热键，整把抓会 BadAccess 失败，连 Esc 都收
                        // 不到）。回车/Esc/方向键 + 尺寸输入的数码键/退格/Tab
                        // 都走 poll_events 统一收口，不需要真实键盘焦点。
                        for key in Self::SHOT_KEYS {
                            let _ = self.conn.grab_key(
                                false,
                                root,
                                ModMask::ANY,
                                key,
                                GrabMode::ASYNC,
                                GrabMode::ASYNC,
                            );
                        }
                        self.shot_keys = true;
                    } else {
                        let _ = self.conn.unmap_window(win_id);
                        let root = self
                            .conn
                            .setup()
                            .roots
                            .first()
                            .map(|s| s.root)
                            .unwrap_or(0);
                        for key in Self::SHOT_KEYS {
                            let _ = self.conn.ungrab_key(key, root, ModMask::ANY);
                        }
                        self.shot_keys = false;
                    }
                    self.mapped7 = mapped;
                    self.conn.flush().ok();
                }
                return;
            }
            if win == 5 {
                if let Some(win_id) = self.ensure_vkbd() {
                    XWindow::set_mapped(self, win_id, mapped);
                }
                return;
            }
            let win_id = match win {
                1 => self.ensure_set(),
                2 => self.ensure_letters(),
                3 => self.ensure_pane(false),
                4 => self.ensure_pane(true),
                _ => self.win,
            };
            XWindow::set_mapped(self, win_id, mapped)
        }
        fn blit(&mut self, win: u8, buf: &[Argb], w: u32, h: u32) {
            if win == 6 {
                if let Some(win_id) = self.ensure_shot() {
                    XWindow::blit(self, win_id, buf, w, h);
                }
                return;
            }
            if win == 5 {
                if let Some(win_id) = self.ensure_vkbd() {
                    XWindow::blit(self, win_id, buf, w, h);
                }
                return;
            }
            let win_id = match win {
                1 => self.ensure_set(),
                2 => self.ensure_letters(),
                3 => self.ensure_pane(false),
                4 => self.ensure_pane(true),
                _ => self.win,
            };
            XWindow::blit(self, win_id, buf, w, h)
        }
        /// 软键盘拖动：Slint 背景层（键以外区域）按下时发 VkbdDrag。
        /// 与工具窗不同，这里没有固定标题带 —— 键区以外的任何位置都能拖。
        fn begin_drag(&mut self, win: u8) {
            // win 5 = 软键盘；win 6 = 取字面板（覆盖窗缩小后）
            let (target, slot) = if win == 5 {
                (self.win6, 0)
            } else if win == 6 {
                (self.win7, 1)
            } else {
                return;
            };
            let Some(w) = target else { return };
            let root = self
                .conn
                .setup()
                .roots
                .first()
                .map(|s| s.root)
                .unwrap_or(0);
            let (mut wx, mut wy) = (0i32, 0i32);
            if let Ok(cookie) = self.conn.translate_coordinates(w, root, 0, 0) {
                if let Ok(reply) = cookie.reply() {
                    wx = reply.dst_x as i32;
                    wy = reply.dst_y as i32;
                }
            }
            if let Ok(cookie) = self.conn.query_pointer(w) {
                if let Ok(reply) = cookie.reply() {
                    let st = (
                        reply.root_x as i32,
                        reply.root_y as i32,
                        wx,
                        wy,
                    );
                    if slot == 1 {
                        self.drag7 = Some(st);
                    } else {
                        self.drag6 = Some(st);
                    }
                }
            }
            let _ = self
                .conn
                .grab_pointer(
                    true,
                    w,
                    EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                    x11rb::NONE,
                    x11rb::NONE,
                    x11rb::CURRENT_TIME,
                )
                .map(|c| c.reply());
            self.conn.flush().ok();
        }
        fn poll_events(&mut self, sink: &mut dyn FnMut(u8, WindowEvent)) {
            XWindow::poll_events(self, sink)
        }
        fn take_shot_key(&mut self) -> Option<(u8, bool)> {
            self.shot_key.take()
        }
        fn grab_kbd(&mut self, on: bool) {
            let Some(w) = self.ensure_shot() else { return };
            let root = self
                .conn
                .setup()
                .roots
                .first()
                .map(|s| s.root)
                .unwrap_or(0);
            if on {
                // Wayland 会话下 XWayland 的键盘抓取常常不生效，必须先把
                // X 输入焦点抢到覆盖窗，合成器才会把按键投过来。
                // 先记下原来的焦点窗口，结束时还回去。
                if let Ok(c) = self.conn.get_input_focus() {
                    if let Ok(r) = c.reply() {
                        if r.focus != 0 && r.focus != 1 {
                            self.prev_focus = r.focus;
                        }
                    }
                }
                let _ = self
                    .conn
                    .set_input_focus(InputFocus::PARENT, w, x11rb::CURRENT_TIME);
                // 只发请求不等回复：同步等 grab 回复曾在别的客户端持有键盘时把 UI 线程挂死
                let _ = self.conn.grab_keyboard(
                    false,
                    w,
                    x11rb::CURRENT_TIME,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                );
            } else {
                let _ = self.conn.ungrab_keyboard(x11rb::CURRENT_TIME);
                // 焦点还给原来的窗口（PointerRoot 在 XWayland 下不可靠，
                // 会导致关掉截图后应用收不到键盘）
                // 原来的焦点窗口可能已经销毁：确认还映射着再还回去
                let mut back = self.prev_focus;
                if back != 0 {
                    if let Ok(c) = self.conn.get_window_attributes(back) {
                        match c.reply() {
                            Ok(a) if a.map_state == MapState::VIEWABLE => {}
                            _ => back = 0,
                        }
                    } else {
                        back = 0;
                    }
                }
                if back != 0 {
                    let _ = self.conn.set_input_focus(
                        InputFocus::PARENT,
                        back,
                        x11rb::CURRENT_TIME,
                    );
                } else {
                    let _ = self.conn.set_input_focus(
                        InputFocus::POINTER_ROOT,
                        root,
                        x11rb::CURRENT_TIME,
                    );
                }
            }
            self.conn.flush().ok();
        }
        fn focus_window_by_name(&mut self, name: &str) -> bool {
            use x11rb::protocol::xproto::AtomEnum;
            if self.net_wm_name == 0 {
                self.net_wm_name = self
                    .conn
                    .intern_atom(true, b"_NET_WM_NAME")
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .map(|r| r.atom)
                    .unwrap_or(0);
            }
            let root = match self.conn.setup().roots.first() {
                Some(s) => s.root,
                None => return false,
            };
            let mut queue = vec![root];
            for _ in 0..400 {
                let Some(w) = queue.pop() else { break };
                // 名称：优先 _NET_WM_NAME(UTF8)，退回 WM_NAME
                let mut title: Option<String> = None;
                if self.net_wm_name != 0 {
                    let utf8 = self.conn.intern_atom(false, b"UTF8_STRING").ok()
                        .and_then(|c| c.reply().ok())
                        .map(|r| r.atom)
                        .unwrap_or(0);
                    if let Ok(c) =
                        self.conn.get_property(false, w, self.net_wm_name, utf8, 0, 256)
                    {
                        if let Ok(r) = c.reply() {
                            if !r.value.is_empty() {
                                title = Some(String::from_utf8_lossy(&r.value).to_string());
                            }
                        }
                    }
                }
                if title.is_none() {
                    if let Ok(c) = self.conn.get_property(
                        false,
                        w,
                        AtomEnum::WM_NAME,
                        AtomEnum::STRING,
                        0,
                        256,
                    ) {
                        if let Ok(r) = c.reply() {
                            if !r.value.is_empty() {
                                title = Some(String::from_utf8_lossy(&r.value).to_string());
                            }
                        }
                    }
                }
                if let Some(t) = title {
                    if t.contains(name) {
                        // Wayland 会话下 set_input_focus 往往被合成器忽略，
                        // 必须走 EWMH 的 _NET_ACTIVE_WINDOW 请求让 mutter 激活它
                        let atom = |n: &[u8]| -> u32 {
                            self.conn
                                .intern_atom(true, n)
                                .ok()
                                .and_then(|c| c.reply().ok())
                                .map(|r| r.atom)
                                .unwrap_or(0)
                        };
                        let active = atom(b"_NET_ACTIVE_WINDOW");
                        if active != 0 {
                            let data = [2u32, x11rb::CURRENT_TIME, 0, 0, 0];
                            let ev = x11rb::protocol::xproto::ClientMessageEvent::new(
                                32, w, active, data,
                            );
                            let _ = self.conn.send_event(
                                false,
                                root,
                                x11rb::protocol::xproto::EventMask::SUBSTRUCTURE_REDIRECT
                                    | x11rb::protocol::xproto::EventMask::SUBSTRUCTURE_NOTIFY,
                                ev,
                            );
                        }
                        let _ = self.conn
                            .set_input_focus(InputFocus::PARENT, w, x11rb::CURRENT_TIME);
                        self.conn.flush().ok();
                        return true;
                    }
                }
                if let Ok(c) = self.conn.query_tree(w) {
                    if let Ok(r) = c.reply() {
                        queue.extend(r.children);
                    }
                }
            }
            false
        }
        fn shot_key_window(&mut self, on: bool) {
            XWindow::shot_key_window(self, on);
        }
        fn key_char(&mut self, code: u8, shift: bool) -> Option<char> {
            if self.keymap.is_empty() {
                let setup = self.conn.setup();
                let min = setup.min_keycode;
                let max = setup.max_keycode;
                let n = max.saturating_sub(min) as usize + 1;
                if let Ok(cookie) = self.conn.get_keyboard_mapping(min, n as u8) {
                    if let Ok(reply) = cookie.reply() {
                        if n > 0 && !reply.keysyms.is_empty() {
                            self.keymap = reply.keysyms;
                            self.keymap_min = min as usize;
                            self.keymap_per = (self.keymap.len() / n).max(1);
                        }
                    }
                }
            }
            if self.keymap.is_empty() {
                return None;
            }
            let idx = (code as usize).checked_sub(self.keymap_min)? * self.keymap_per
                + usize::from(shift);
            let ks = *self.keymap.get(idx)?;
            if (0x20..=0x7e).contains(&ks) {
                return Some(ks as u8 as char);
            }
            // 小键盘数字（NumLock 开）：XK_KP_0=0xFFB0 .. XK_KP_9=0xFFB9
            if (0xFFB0..=0xFFB9).contains(&ks) {
                return char::from_u32('0' as u32 + (ks - 0xFFB0));
            }
            if ks >= 0x0100_0000 {
                return char::from_u32(ks - 0x0100_0000);
            }
            None
        }
    }
}

// =====================================================================
// Windows 后端：WS_POPUP 分层窗口（CreateDIBSection + UpdateLayeredWindow）
//
// 关键点：
// - DIB 32bpp top-down（biHeight 取负）的内存字节序 = BGRA 预乘，与 Argb
//   （#[repr(C)]）完全一致，帧可直接 memcpy 进 DIB，零转换。
// - UpdateLayeredWindow(ULW_ALPHA, AC_SRC_OVER + AC_SRC_ALPHA) 呈现透明圆角。
// - WS_EX_NOACTIVATE + SW_SHOWNA：显示/点击都不夺前台焦点（M0.5 已真机验证）。
// - PeekMessage 轮询替代 X poll；WndProc 把鼠标事件转成 Slint WindowEvent。
// =====================================================================
#[cfg(target_os = "windows")]
mod win_backend {
    use super::{Argb, UiBackend, BAR_HEIGHT, VKBD_WIN_H, VKBD_WIN_W};
    use slint::platform::{PointerEventButton, WindowEvent};
    use slint::LogicalPosition;
use std::cell::RefCell;
    use std::mem::size_of;
    use windows_sys::Win32::Foundation::{
        GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
    };
    use windows_sys::Win32::Graphics::Gdi::{
        BeginPaint, BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, EndPaint,
        GetDC, GetMonitorInfoW, InvalidateRect, MonitorFromWindow, ReleaseDC, ScreenToClient,
        SelectObject, AC_SRC_ALPHA, AC_SRC_OVER,
        BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP, HDC, MONITORINFO,
        MONITOR_DEFAULTTONEAREST, PAINTSTRUCT, BI_RGB, SRCCOPY,
    };
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, MapVirtualKeyW, SendInput, SetFocus, TME_LEAVE,
        TrackMouseEvent, VkKeyScanW, INPUT, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
        KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, TRACKMOUSEEVENT, VK_BACK, VK_CAPITAL, VK_CONTROL,
        VK_DELETE, VK_DOWN,
        VK_END, VK_ESCAPE, VK_F1, VK_HOME, VK_INSERT, VK_LEFT, VK_LWIN, VK_MENU, VK_NEXT,
        VK_NUMLOCK, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_TAB, VK_UP,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetClientRect, GetForegroundWindow,
        GetWindowRect, HWND_TOPMOST, LoadIconW, SendMessageW,
        LoadCursorW, PeekMessageW, RegisterClassW, SetForegroundWindow, SetWindowPos, ShowWindow,
        TranslateMessage, UpdateLayeredWindow, HTCAPTION, HTCLIENT, HTTRANSPARENT, ICON_BIG,
        ICON_SMALL, IDC_ARROW, MSG, PM_REMOVE, WM_SETICON,
        SW_HIDE, SW_SHOW, SW_SHOWNA, SWP_NOACTIVATE, SWP_NOZORDER,
        ULW_ALPHA, WM_CLOSE, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
        WM_MOUSEWHEEL, WM_NCHITTEST, WM_PAINT,
        WNDCLASSW, WHEEL_DELTA, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
        WS_EX_TRANSPARENT,
        WS_POPUP,
    };

    thread_local! {
        /// WndProc 收集的指针事件，poll_events 时排空（WndProc 与主循环同线程）
        static EVENTS: RefCell<Vec<WindowEvent>> = RefCell::new(Vec::new());
        /// 设置窗口事件队列（独立 WndProc，避免与候选窗混淆）
        static EVENTS2: RefCell<Vec<WindowEvent>> = RefCell::new(Vec::new());
        /// 工具窗口事件队列（tools_wnd_proc → poll_events 标 tag 3）
        static EVENTS3: RefCell<Vec<WindowEvent>> = RefCell::new(Vec::new());
        /// 表情窗口事件队列（emoji_wnd_proc → poll_events 标 tag 4）
        static EVENTS4: RefCell<Vec<WindowEvent>> = RefCell::new(Vec::new());
        /// 软键盘窗口事件队列（vkbd_wnd_proc → poll_events 标 tag 5）
        static EVENTS5: RefCell<Vec<WindowEvent>> = RefCell::new(Vec::new());
        /// 设置窗口绘制状态：(hwnd, memdc, w, h)，WM_PAINT 时 BitBlt
        static SET_DC: RefCell<Option<(HWND, HDC, u32, u32)>> = const { RefCell::new(None) };
        /// 软键盘键的矩形（逻辑 px）：命中测试用，落在这里是因为 WndProc 是
        /// 自由函数，拿不到 VkbdState。
        static VKBD_HITS: RefCell<Vec<(f32, f32, f32, f32)>> = const { RefCell::new(Vec::new()) };
    }

    /// 更新软键盘键矩形（UI 线程每次 refresh 调一次）。
    pub(super) fn set_vkbd_hit_rects(rects: Vec<(f32, f32, f32, f32)>) {
        VKBD_HITS.with(|q| *q.borrow_mut() = rects);
    }

    fn utf16z(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// GetWindowBand：Win8 起窗口按 z 带分组，band 号大的整带压在号小的之上，
    /// SetWindowPos 只在同一带内调整前后关系。user32 不导出该符号的头文件声明，
    /// 运行时按名取；取不到（Win7 及更早）按「无带信息」处理。
    type GetWindowBandFn = unsafe extern "system" fn(HWND, *mut u32) -> i32;
    static BAND_FN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    unsafe fn window_band(hwnd: HWND) -> Option<u32> {
        use std::sync::atomic::Ordering;
        let mut addr = BAND_FN.load(Ordering::Relaxed);
        if addr == 0 {
            let lib = GetModuleHandleW(utf16z("user32.dll").as_ptr());
            addr = if lib.is_null() {
                usize::MAX
            } else {
                match GetProcAddress(lib, b"GetWindowBand\0".as_ptr()) {
                    Some(f) => f as usize,
                    None => usize::MAX,
                }
            };
            BAND_FN.store(addr, Ordering::Relaxed);
        }
        if addr == usize::MAX {
            return None;
        }
        let f: GetWindowBandFn = std::mem::transmute(addr);
        let mut band: u32 = 0;
        if f(hwnd, &mut band) != 0 {
            Some(band)
        } else {
            None
        }
    }

    /// 窗口所在显示器的工作区（设备像素，排除任务栏）。
    unsafe fn work_rect(hwnd: HWND) -> Option<(i32, i32, i32, i32)> {
        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if hmon.is_null() {
            return None;
        }
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(hmon, &mut mi) == 0 {
            return None;
        }
        if mi.rcWork.right <= mi.rcWork.left || mi.rcWork.bottom <= mi.rcWork.top {
            return None;
        }
        Some((
            mi.rcWork.left,
            mi.rcWork.top,
            mi.rcWork.right,
            mi.rcWork.bottom,
        ))
    }

    /// 宿主浮层处在更高 z 带时把窗口挪出它的矩形。
    ///
    /// 例：任务栏搜索框的 SearchApp.exe 在 ZBID_IMMERSIVE_SEARCH(13)，
    /// 本进程窗口在 ZBID_DESKTOP(1)，跨带置顶无效（SetWindowPos 改不动带，
    /// CreateWindowInBand 建 13 带返回 ACCESS_DENIED），候选窗落在面板矩形内
    /// 就必然被盖住。此时只能改位置：优先横移到浮层侧边（保持与输入行同高，
    /// 距离最近），两侧都放不下再往上下让，最后一律夹进显示器工作区。
    unsafe fn avoid_higher_band(hwnd: HWND, w: i32, h: i32, x: i32, y: i32) -> (i32, i32) {
        const GAP: i32 = 4;
        let fg = GetForegroundWindow();
        if fg.is_null() || fg == hwnd {
            return (x, y);
        }
        let (fg_band, my_band) = match (window_band(fg), window_band(hwnd)) {
            (Some(a), Some(b)) => (a, b),
            _ => return (x, y),
        };
        // 2 带排在各 immersive 带之上（带号大小不等于前后关系），已经在 2 带
        // 就没有必要再躲宿主浮层。
        if my_band == ZBID_UIACCESS {
            return (x, y);
        }
        if fg_band <= my_band {
            return (x, y);
        }
        let mut r: RECT = std::mem::zeroed();
        if GetWindowRect(fg, &mut r) == 0 {
            return (x, y);
        }
        if x + w <= r.left || x >= r.right || y + h <= r.top || y >= r.bottom {
            return (x, y);
        }
        let (wl, wt, wr, wb) = match work_rect(hwnd) {
            Some(v) => v,
            None => return (x, y),
        };
        let clamp_y = |v: i32| v.clamp(wt, (wb - h).max(wt));
        // 先横移、保持与输入行同高：浮层贴边的那一侧空间通常更富余。
        let right = r.right + GAP;
        if right + w <= wr {
            return (right, clamp_y(y));
        }
        let left = r.left - GAP - w;
        if left >= wl {
            return (left, clamp_y(y));
        }
        // 两侧都放不下，再往上下让。
        let up = r.top - GAP - h;
        if up >= wt {
            return (x.clamp(wl, (wr - w).max(wl)), up);
        }
        let down = r.bottom + GAP;
        if down + h <= wb {
            return (x.clamp(wl, (wr - w).max(wl)), down);
        }
        (x, clamp_y(y))
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        // 客户区坐标在 lparam 低/高 16 位（有符号）
        let (x, y) = (
            (lparam & 0xffff) as u16 as i16 as f32,
            ((lparam >> 16) & 0xffff) as u16 as i16 as f32,
        );
        match msg {
            WM_MOUSEMOVE => {
                EVENTS.with(|q| {
                    q.borrow_mut().push(WindowEvent::PointerMoved {
                        position: LogicalPosition::new(x, y),
                    })
                });
                // 注册离开跟踪（一次性，每次进窗口都要重注册才能收到 WM_MOUSELEAVE）
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                TrackMouseEvent(&mut tme);
                0
            }
            WM_LBUTTONDOWN => {
                EVENTS.with(|q| {
                    q.borrow_mut().push(WindowEvent::PointerPressed {
                        position: LogicalPosition::new(x, y),
                        button: PointerEventButton::Left,
                    })
                });
                0
            }
            WM_LBUTTONUP => {
                EVENTS.with(|q| {
                    q.borrow_mut().push(WindowEvent::PointerReleased {
                        position: LogicalPosition::new(x, y),
                        button: PointerEventButton::Left,
                    })
                });
                0
            }
            WM_MOUSELEAVE => {
                EVENTS.with(|q| q.borrow_mut().push(WindowEvent::PointerExited));
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    /// 设置窗口 WndProc：鼠标事件入 EVENTS2；非分层窗口，WM_PAINT 从 DIB BitBlt；
    /// WM_CLOSE 转发 WindowClosed（隐藏不销毁，UI 线程收尾）。
    unsafe extern "system" fn set_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let (x, y) = (
            (lparam & 0xffff) as u16 as i16 as f32,
            ((lparam >> 16) & 0xffff) as u16 as i16 as f32,
        );
        match msg {
            WM_MOUSEMOVE => {
                EVENTS2.with(|q| {
                    q.borrow_mut().push(WindowEvent::PointerMoved {
                        position: LogicalPosition::new(x, y),
                    })
                });
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                TrackMouseEvent(&mut tme);
                0
            }
            WM_LBUTTONDOWN => {
                EVENTS2.with(|q| {
                    q.borrow_mut().push(WindowEvent::PointerPressed {
                        position: LogicalPosition::new(x, y),
                        button: PointerEventButton::Left,
                    })
                });
                0
            }
            WM_LBUTTONUP => {
                EVENTS2.with(|q| {
                    q.borrow_mut().push(WindowEvent::PointerReleased {
                        position: LogicalPosition::new(x, y),
                        button: PointerEventButton::Left,
                    })
                });
                0
            }
            WM_MOUSELEAVE => {
                EVENTS2.with(|q| q.borrow_mut().push(WindowEvent::PointerExited));
                0
            }
            WM_MOUSEWHEEL => {
                // 滚轮 → Slint PointerScrolled（delta: 每 notch 120 raw → 50 逻辑px）
                let delta = ((wparam >> 16) & 0xffff) as u16 as i16 as f32;
                let mut pt = POINT {
                    x: (lparam & 0xffff) as u16 as i16 as i32,
                    y: ((lparam >> 16) & 0xffff) as u16 as i16 as i32,
                };
                ScreenToClient(hwnd, &mut pt);
                EVENTS2.with(|q| {
                    q.borrow_mut().push(WindowEvent::PointerScrolled {
                        position: LogicalPosition::new(pt.x as f32, pt.y as f32),
                        delta_x: 0.0,
                        delta_y: delta / WHEEL_DELTA as f32 * 50.0,
                    })
                });
                0
            }
            WM_NCHITTEST => {
                // 无边框窗口的标题栏替代：顶部 48 逻辑px 可拖动（× 按钮区除外）
                let mut pt = POINT {
                    x: (lparam & 0xffff) as u16 as i16 as i32,
                    y: ((lparam >> 16) & 0xffff) as u16 as i16 as i32,
                };
                ScreenToClient(hwnd, &mut pt);
                let mut rc = RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                GetClientRect(hwnd, &mut rc);
                let scale = super::ui_scale();
                let top = (48.0 * scale).round() as i32;
                let nav_w = (148.0 * scale).round() as i32; // 左导航列不可拖（首项在拖动带内）
                let excl_x = rc.right - (40.0 * scale).round() as i32; // × 按钮 x 起点
                if pt.y < top && pt.x > nav_w && pt.x < excl_x {
                    HTCAPTION as isize
                } else {
                    HTCLIENT as isize
                }
            }
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = std::mem::zeroed();
                let hdc = BeginPaint(hwnd, &mut ps);
                SET_DC.with(|c| {
                    if let Some((h, dc, w, hgt)) = &*c.borrow() {
                        if *h == hwnd {
                            BitBlt(hdc, 0, 0, *w as i32, *hgt as i32, *dc, 0, 0, SRCCOPY);
                        }
                    }
                });
                EndPaint(hwnd, &ps);
                0
            }
            WM_CLOSE => {
                EVENTS2.with(|q| q.borrow_mut().push(WindowEvent::CloseRequested));
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    /// 长驻浮动窗 WndProc：符号窗（slot 3）/ 表情窗（slot 4）/ 软键盘（slot 5）
    /// 共用，事件各进独立队列，poll_events 按 slot 标 tag。
    /// 分层窗口（CAND_EX）由 UpdateLayeredWindow 贴帧，WM_PAINT 不需要 BitBlt。
    fn pane_wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM, slot: u8) -> LRESULT {
        let (x, y) = (
            (lparam & 0xffff) as u16 as i16 as f32,
            ((lparam >> 16) & 0xffff) as u16 as i16 as f32,
        );
        let push = |ev: WindowEvent| match slot {
            5 => EVENTS5.with(|q| q.borrow_mut().push(ev)),
            4 => EVENTS4.with(|q| q.borrow_mut().push(ev)),
            _ => EVENTS3.with(|q| q.borrow_mut().push(ev)),
        };
        match msg {
            WM_MOUSEMOVE => {
                push(WindowEvent::PointerMoved {
                    position: LogicalPosition::new(x, y),
                });
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                unsafe { TrackMouseEvent(&mut tme) };
                0
            }
            WM_LBUTTONDOWN => {
                push(WindowEvent::PointerPressed {
                    position: LogicalPosition::new(x, y),
                    button: PointerEventButton::Left,
                });
                0
            }
            WM_LBUTTONUP => {
                push(WindowEvent::PointerReleased {
                    position: LogicalPosition::new(x, y),
                    button: PointerEventButton::Left,
                });
                0
            }
            WM_MOUSELEAVE => {
                push(WindowEvent::PointerExited);
                0
            }
            WM_MOUSEWHEEL => {
                // 一个 notch = 120 raw → ±50 逻辑 px（与 X11 侧一致）
                let delta = ((wparam >> 16) & 0xffff) as u16 as i16 as f32 / 120.0 * 50.0;
                push(WindowEvent::PointerScrolled {
                    position: LogicalPosition::new(x, y),
                    delta_x: 0.0,
                    delta_y: delta,
                });
                0
            }
            WM_NCHITTEST => {
                // 拖动带：软键盘除键区与 ✕ 外整窗可拖（与 macOS 一致）；
                // 其它长驻窗口只有顶栏 44pt 可拖，右侧让给 ✕。
                let mut pt = POINT {
                    x: (lparam & 0xffff) as u16 as i16 as i32,
                    y: ((lparam >> 16) & 0xffff) as u16 as i16 as i32,
                };
                unsafe { ScreenToClient(hwnd, &mut pt) };
                let mut rc: RECT = unsafe { std::mem::zeroed() };
                unsafe { GetClientRect(hwnd, &mut rc) };
                let scale = super::ui_scale();
                if slot == 5 {
                    // 软键盘：只有键与右上角 ✕ 接收点击，其余位置一律交给系统
                    // 拖动窗口 —— 与 macOS 的「除键区外任意位置都能拖」对齐。
                    // 键矩形没准备好时退回全窗可点，绝不把键当成拖动带（那会让
                    // 整个键盘点不动）。
                    let lx = pt.x as f32 / scale;
                    let ly = pt.y as f32 / scale;
                    let ready = VKBD_HITS.with(|q| !q.borrow().is_empty());
                    if !ready {
                        return HTCLIENT as isize;
                    }
                    let on_key = VKBD_HITS.with(|q| {
                        q.borrow().iter().any(|r| {
                            lx >= r.0 && lx < r.0 + r.2 && ly >= r.1 && ly < r.1 + r.3
                        })
                    });
                    // 标题栏右侧的 ✕（Slint 侧 26×22，位于 top 4pt）
                    let on_close = ly < 30.0 && lx >= rc.right as f32 / scale - 40.0;
                    if on_key || on_close {
                        HTCLIENT as isize
                    } else {
                        HTCAPTION as isize
                    }
                } else {
                    let top = (44.0 * scale).round() as i32;
                    let excl_x = rc.right - (40.0 * scale).round() as i32;
                    if pt.y < top && pt.x < excl_x {
                        HTCAPTION as isize
                    } else {
                        HTCLIENT as isize
                    }
                }
            }
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = unsafe { std::mem::zeroed() };
                let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
                unsafe { EndPaint(hwnd, &ps) };
                0
            }
            WM_CLOSE => {
                push(WindowEvent::CloseRequested);
                0
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    unsafe extern "system" fn tools_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        pane_wnd_proc(hwnd, msg, wparam, lparam, 3)
    }

    unsafe extern "system" fn vkbd_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        pane_wnd_proc(hwnd, msg, wparam, lparam, 5)
    }

    unsafe extern "system" fn emoji_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        pane_wnd_proc(hwnd, msg, wparam, lparam, 4)
    }

    /// 单个原生窗口（候选窗 / 设置窗口共用）
    struct SubWin {
        hwnd: HWND,
        memdc: HDC,
        hbmp: HBITMAP,
        bits: *mut u8,
        cur_size: (u32, u32),
        pos: (i32, i32),
        mapped: bool,
    }

    /// CreateWindowInBand：把窗口放进指定 z 带。
    ///
    /// ZBID_UIACCESS(2) 排在各 immersive 带之上——实测 band 2 的窗口可以压在
    /// 任务栏搜索面板（band 13）之上。普通进程调用返回 ACCESS_DENIED，只有带
    /// uiAccess 令牌的进程才建得出来（令牌要求：清单 uiAccess="true" + 有效
    /// Authenticode 签名 + 位于 Program Files + 由 shell 启动）。
    type CreateWindowInBandFn = unsafe extern "system" fn(
        u32,
        *const u16,
        *const u16,
        u32,
        i32,
        i32,
        i32,
        i32,
        HWND,
        *mut core::ffi::c_void,
        HINSTANCE,
        *mut core::ffi::c_void,
        u32,
    ) -> HWND;
    static CWIB_FN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    const ZBID_UIACCESS: u32 = 2;

    /// 建 2 带窗口；取不到导出符号或没有 uiAccess 令牌时返回空，由调用方回退。
    unsafe fn window_in_uia_band(
        ex: u32,
        class: *const u16,
        title: *const u16,
        style: u32,
        w: i32,
        h: i32,
        inst: HINSTANCE,
    ) -> HWND {
        use std::sync::atomic::Ordering;
        let mut addr = CWIB_FN.load(Ordering::Relaxed);
        if addr == 0 {
            let lib = GetModuleHandleW(utf16z("user32.dll").as_ptr());
            addr = if lib.is_null() {
                usize::MAX
            } else {
                match GetProcAddress(lib, b"CreateWindowInBand\0".as_ptr()) {
                    Some(f) => f as usize,
                    None => usize::MAX,
                }
            };
            CWIB_FN.store(addr, Ordering::Relaxed);
        }
        if addr == usize::MAX {
            return std::ptr::null_mut();
        }
        let f: CreateWindowInBandFn = std::mem::transmute(addr);
        f(
            ex,
            class,
            title,
            style,
            0,
            0,
            w,
            h,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            inst,
            std::ptr::null_mut(),
            ZBID_UIACCESS,
        )
    }

    /// 候选窗创建参数（分层 + 置顶 + 不激活 + 工具窗）
    const CAND_EX: u32 = WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
    const CAND_STYLE: u32 = WS_POPUP;
    /// 设置窗口创建参数（无边框：标题栏由自绘 UI 提供，顶部区拖动见 WM_NCHITTEST）
    const SET_EX: u32 = 0;
    const SET_STYLE: u32 = WS_POPUP;

    /// 把一次软键盘按键注入系统输入队列（SendInput）。
    ///
    /// 送的是**虚拟键事件**而不是 Unicode 字符：unicoded 注入抵达宿主时是
    /// VK_PACKET，输入法框架不介入，中文打不出来；虚拟键则与真键盘完全同一条
    /// 路径 —— 宿主自己形成组合、在自己的光标处上屏、候选窗锚点跟着真实光标。
    ///
    /// 软键盘窗口是 WS_EX_NOACTIVATE，点击不改变前台窗口，所以事件落在用户
    /// 正在输入的应用上。目标进程完整性级别高于本进程时 SendInput 会被 UIPI
    /// 丢弃，返回的条数小于期望条数，这里记日志但不重试。
    /// 软键盘「截屏」功能键（ks=-6）：负数命令不进按键链，SendInput 无法表达。
    /// core 与外壳同进程，直接把外壳注册的截图消息投给主线程的消息窗。
    pub(super) fn post_screenshot() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            FindWindowW, PostMessageW, RegisterWindowMessageW,
        };
        let class: Vec<u16> = "heng_shot_host\0".encode_utf16().collect();
        let name: Vec<u16> = "heng.screenshot.open\0".encode_utf16().collect();
        unsafe {
            let hwnd = FindWindowW(class.as_ptr(), std::ptr::null());
            if hwnd as isize != 0 {
                let msg = RegisterWindowMessageW(name.as_ptr());
                if msg != 0 {
                    let _ = PostMessageW(hwnd, msg, 0, 0);
                }
            }
        }
    }

    pub(super) fn send_key(ks: i32, mask: i32) {
        // 修饰位与 librime 一致：1 Shift / 2 Lock / 4 Control / 8 Alt / 0x40 Super
        let mut shift = mask & 1 != 0;
        let mut ctrl = mask & 4 != 0;
        let mut alt = mask & 8 != 0;
        let win_key = mask & 0x40 != 0;

        let mut vk: u16 = 0;
        let mut ext = false;
        let mut uni: Option<u16> = None;

        if ks > 0 && ks < 0x80 {
            let ch = ks as u16;
            let r = unsafe { VkKeyScanW(ch) };
            if r != -1 {
                let r = r as u16;
                vk = r & 0xff;
                let st = (r >> 8) & 0xff;
                shift |= st & 1 != 0;
                ctrl |= st & 2 != 0;
                alt |= st & 4 != 0;
                // 字母的 Shift 位要按系统 CapsLock 取反：VkKeyScanW('a') 不含
                // Shift，而 CapsLock 开着时 VK_A 无 Shift 会打出 'A'。软键盘
                // 自己的 Caps 是独立状态，键帽上按下的字必须真打出来。
                //
                // 读锁存状态用 GetAsyncKeyState 而不是 GetKeyState：后者返回的是
                // 本线程输入队列里最后一次处理消息时的快照，服务进程是后台线程，
                // 可能停在很久以前的状态 —— 实测过 CapsLock 早关了它仍报按下，
                // 于是每个字母都带 Shift 注入，输入法把 Shift+字母当英文大写收走。
                if (ch as u8).is_ascii_alphabetic()
                    && unsafe { GetAsyncKeyState(VK_CAPITAL as i32) } & 1 != 0
                {
                    shift = !shift;
                }
            } else {
                uni = Some(ch);
            }
        } else if (0x80..0xFF00).contains(&ks) {
            // 0xFF00 以上是 X keysym 区（librime 的特殊键约定），不是字符：
            // 分界取 0xFF00 而不是 0x10000，否则 Backspace(0xFF08)、回车(0xFF0D)
            // 会按 U+FF08/U+FF0D 注入，打出「（」「－」而不是删除与换行。
            uni = Some(ks as u16);
        } else {
            // 特殊键：X keysym → 虚拟键（与 librime 的键码约定一致）
            let spec: Option<(u16, bool)> = match ks {
                0xFF1B => Some((VK_ESCAPE, false)),
                0xFF08 => Some((VK_BACK, false)),
                0xFF09 => Some((VK_TAB, false)),
                0xFF0D => Some((VK_RETURN, false)),
                0xFF63 => Some((VK_INSERT, true)),
                0xFFFF => Some((VK_DELETE, true)),
                0xFF50 => Some((VK_HOME, true)),
                0xFF57 => Some((VK_END, true)),
                0xFF55 => Some((VK_PRIOR, true)),
                0xFF56 => Some((VK_NEXT, true)),
                0xFF51 => Some((VK_LEFT, true)),
                0xFF52 => Some((VK_UP, true)),
                0xFF53 => Some((VK_RIGHT, true)),
                0xFF54 => Some((VK_DOWN, true)),
                0xFF7F => Some((VK_NUMLOCK, true)),
                0xFFE1 => Some((VK_SHIFT, false)),
                0xFFE3 => Some((VK_CONTROL, false)),
                0xFFE9 => Some((VK_MENU, false)),
                0xFFEB => Some((VK_LWIN, true)),
                v if (0xFFBE..=0xFFC9).contains(&v) => Some((VK_F1 + (v - 0xFFBE) as u16, false)),
                _ => None,
            };
            match spec {
                Some((v, e)) => {
                    vk = v;
                    ext = e;
                }
                None => {
                    crate::ui::ui_log(&format!("vkbd: ks={ks} 无对应虚拟键"));
                    return;
                }
            }
        }

        let ev = |vk: u16, scan: u16, flags: u32| -> INPUT {
            let mut i: INPUT = unsafe { std::mem::zeroed() };
            i.r#type = INPUT_KEYBOARD;
            i.Anonymous.ki = KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            };
            i
        };
        let vk_ev = |vk: u16, up: bool, extended: bool| -> INPUT {
            let mut flags = 0u32;
            if up {
                flags |= KEYEVENTF_KEYUP;
            }
            if extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            let scan = unsafe { MapVirtualKeyW(vk as u32, 0) } as u16;
            ev(vk, scan, flags)
        };

        let mut evs: Vec<INPUT> = Vec::with_capacity(8);
        match uni {
            Some(c) => {
                // 查不到虚拟键的字符（含非 ASCII）只能按字符注入，输入法不参与
                evs.push(ev(0, c, KEYEVENTF_UNICODE));
                evs.push(ev(0, c, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
            }
            None => {
                if win_key {
                    evs.push(vk_ev(VK_LWIN, false, true));
                }
                if ctrl {
                    evs.push(vk_ev(VK_CONTROL, false, false));
                }
                if alt {
                    evs.push(vk_ev(VK_MENU, false, false));
                }
                let tap_shift = shift && vk != VK_SHIFT;
                if tap_shift {
                    evs.push(vk_ev(VK_SHIFT, false, false));
                }
                evs.push(vk_ev(vk, false, ext));
                evs.push(vk_ev(vk, true, ext));
                if tap_shift {
                    evs.push(vk_ev(VK_SHIFT, true, false));
                }
                if alt {
                    evs.push(vk_ev(VK_MENU, true, false));
                }
                if ctrl {
                    evs.push(vk_ev(VK_CONTROL, true, false));
                }
                if win_key {
                    evs.push(vk_ev(VK_LWIN, true, true));
                }
            }
        }

        let n = evs.len();
        let sent = unsafe { SendInput(n as u32, evs.as_ptr(), size_of::<INPUT>() as i32) };
        if sent as usize != n {
            crate::ui::ui_log(&format!("vkbd: SendInput 只发出 {sent}/{n} ks={ks}"));
        }
    }

    /// 字母区 WndProc：纯显示窗口，不处理指针事件（避免误路由到候选窗的
    /// EVENTS 队列）。WM_NCHITTEST → HTTRANSPARENT 让命中穿透到下层应用，
    /// 该区域覆盖的是用户正在输入的一行文字，点击本应落到应用上。
    /// 注意：这只是命中穿透，与「未响应」无关——系统仍须先派发 WM_NCHITTEST
    /// 才能判定穿透（见 poll_events：漏泵本窗口消息才是未响应的真因）。
    unsafe extern "system" fn letters_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_NCHITTEST => HTTRANSPARENT as isize,
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    fn create_subwin(
        class: &str,
        title: &str,
        ex: u32,
        style: u32,
        w: i32,
        h: i32,
    ) -> Option<SubWin> {
        unsafe {
            let hinstance = GetModuleHandleW(std::ptr::null());
            let classw = utf16z(class);
            let is_set_win = class == "heng_ui_set_win";
            let is_letters_win = class == "heng_ui_letters_win";
            let is_tools_win = class == "heng_ui_tools_win";
            let is_emoji_win = class == "heng_ui_emoji_win";
            let is_vkbd_win = class == "heng_ui_vkbd_win";
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: if is_set_win {
                    Some(set_wnd_proc)
                } else if is_letters_win {
                    Some(letters_wnd_proc)
                } else if is_tools_win {
                    Some(tools_wnd_proc)
                } else if is_emoji_win {
                    Some(emoji_wnd_proc)
                } else if is_vkbd_win {
                    Some(vkbd_wnd_proc)
                } else {
                    Some(wnd_proc)
                },
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: std::ptr::null_mut(),
                hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: classw.as_ptr(),
            };
            // 已注册时返回 0，忽略（同线程每类只建一次）
            RegisterClassW(&wc);
            // 候选窗与字母区优先放进 ZBID_UIACCESS：uiAccess 构建能建出来，
            // 就能压在任务栏搜索面板等 immersive 带之上；普通构建（dev）该调用
            // 返回 ACCESS_DENIED，回退到桌面带创建，行为与改动前一致。
            // 设置窗口是用户主动调出的普通窗口，留在桌面带。
            let mut hwnd = std::ptr::null_mut();
            if !is_set_win {
                hwnd = window_in_uia_band(
                    ex,
                    classw.as_ptr(),
                    utf16z(title).as_ptr(),
                    style,
                    w,
                    h,
                    hinstance,
                );
            }
            if hwnd.is_null() {
                hwnd = CreateWindowExW(
                    ex,
                    classw.as_ptr(),
                    utf16z(title).as_ptr(),
                    style,
                    200,
                    500,
                    w,
                    h,
                    std::ptr::null_mut(), // 无父窗口
                    std::ptr::null_mut(), // 无菜单
                    hinstance,
                    std::ptr::null(),
                );
            }
            if hwnd.is_null() {
                eprintln!(
                    "heng-ui: CreateWindowExW 失败 (GetLastError={})",
                    GetLastError()
                );
                return None;
            }
            // 带标题栏的窗口（设置窗）不设图标就是系统默认的那枚白框。
            // 图标取宿主 exe 的资源（weasel `resource.h` 的 IDI_WEASEL=100，含
            // 16/20/24/32/48/64 多尺寸），与托盘、任务栏同一枚；core 不自带图标资源。
            // 资源号缺失时 LoadIconW 返回空，窗口退回系统默认图标，不影响功能。
            let hicon = LoadIconW(hinstance, 100 as *const u16);
            if !hicon.is_null() {
                SendMessageW(hwnd, WM_SETICON, ICON_BIG as usize, hicon as isize);
                SendMessageW(hwnd, WM_SETICON, ICON_SMALL as usize, hicon as isize);
            }
            let memdc = CreateCompatibleDC(std::ptr::null_mut());
            if memdc.is_null() {
                eprintln!("heng-ui: CreateCompatibleDC 失败");
                return None;
            }
            Some(SubWin {
                hwnd,
                memdc,
                hbmp: std::ptr::null_mut(),
                bits: std::ptr::null_mut(),
                cur_size: (0, 0),
                pos: (200, 500),
                mapped: false,
            })
        }
    }

    pub struct WinWindow {
        cand: SubWin,
        set: Option<SubWin>,
        letters: Option<SubWin>,
        tools: Option<SubWin>,
        emoji: Option<SubWin>,
        vkbd: Option<SubWin>,
    }

    impl WinWindow {
        pub fn new() -> Option<Self> {
            Some(Self {
                cand: create_subwin(
                    "heng_ui_win",
                    "",
                    CAND_EX,
                    CAND_STYLE,
                    160,
                    BAR_HEIGHT as i32,
                )?,
                set: None,
                letters: None,
                tools: None,
                emoji: None,
                vkbd: None,
            })
        }

        /// 惰性创建设置窗口（普通可激活窗口，客户区 640×480 逻辑px × scale）
        fn ensure_set(&mut self) -> &mut SubWin {
            if self.set.is_none() {
                let scale = super::ui_scale();
                let w = (640.0 * scale).round() as i32;
                let h = (480.0 * scale).round() as i32;
                let s = create_subwin(
                    "heng_ui_set_win",
                    "衡 · 设置",
                    SET_EX,
                    SET_STYLE,
                    w,
                    h,
                )
                .expect("heng-ui: 设置窗口创建失败");
                SET_DC.with(|c| {
                    *c.borrow_mut() = Some((s.hwnd, s.memdc, 0, 0));
                });
                self.set = Some(s);
            }
            self.set.as_mut().unwrap()
        }

        /// 惰性创建顶部字母区窗口（分层 + 置顶 + 不激活 + 鼠标穿透，同候选窗；
        /// 纯显示无交互，WndProc 事件直通 DefWindowProc 防误路由到候选窗）
        fn ensure_letters(&mut self) -> &mut SubWin {
            if self.letters.is_none() {
                let s = create_subwin(
                    "heng_ui_letters_win",
                    "",
                    CAND_EX | WS_EX_TRANSPARENT,
                    CAND_STYLE,
                    160,
                    40,
                )
                .expect("heng-ui: 字母区窗口创建失败");
                self.letters = Some(s);
            }
            self.letters.as_mut().unwrap()
        }
        /// 惰性创建工具窗口（分层 + NOACTIVATE：点击不夺前台焦点，插入的
        /// 字符才能送回宿主应用；长驻、由窗口内 ✕ 关闭）
        /// 惰性创建工具窗口：emoji=true 建表情窗，否则建符号窗。
        /// 分层 + NOACTIVATE：点击不夺前台焦点，插入的字符才能送回宿主应用。
        fn ensure_pane(&mut self, emoji: bool) -> &mut SubWin {
            let slot = if emoji { &mut self.emoji } else { &mut self.tools };
            if slot.is_none() {
                let scale = super::ui_scale();
                let (cw, ch, class, title) = if emoji {
                    (
                        super::PANE_EMOJI.win_w,
                        super::PANE_EMOJI.win_h,
                        "heng_ui_emoji_win",
                        "衡 · 表情",
                    )
                } else {
                    (
                        super::PANE_SYMBOLS.win_w,
                        super::PANE_SYMBOLS.win_h,
                        "heng_ui_tools_win",
                        "衡 · 符号",
                    )
                };
                let w = (cw * scale).round() as i32;
                let h = (ch * scale).round() as i32;
                let s = create_subwin(class, title, CAND_EX, CAND_STYLE, w, h)
                    .expect("heng-ui: 工具窗口创建失败");
                *slot = Some(s);
            }
            slot.as_mut().unwrap()
        }

        /// 惰性创建软键盘窗口。与工具窗同为分层 + 置顶 + 不激活：点在键上要
        /// 把字符送回宿主前台，窗口自身不能夺焦点。
        fn ensure_vkbd(&mut self) -> &mut SubWin {
            if self.vkbd.is_none() {
                let scale = super::ui_scale();
                let w = (VKBD_WIN_W * scale).round() as i32;
                let h = (VKBD_WIN_H * scale).round() as i32;
                let s = create_subwin("heng_ui_vkbd_win", "衡 · 软键盘", CAND_EX, CAND_STYLE, w, h)
                    .expect("heng-ui: 软键盘窗口创建失败");
                self.vkbd = Some(s);
            }
            self.vkbd.as_mut().unwrap()
        }
    }

    impl SubWin {
        /// 按 (w,h) 重建 DIB（尺寸变化时）。DIB 变了窗口尺寸也要跟着变，
        /// 否则 WM_PAINT 的 BitBlt 会按旧客户区尺寸拉伸/截断新帧
        /// （用户中途改系统缩放、或把窗口挪到异构 DPI 屏时必现）。
        fn ensure_bitmap(&mut self, w: u32, h: u32) -> bool {
            unsafe {
                if self.cur_size == (w, h) && !self.bits.is_null() {
                    return true;
                }
                let resized = self.cur_size != (0, 0);
                if !self.hbmp.is_null() {
                    DeleteObject(self.hbmp);
                    self.hbmp = std::ptr::null_mut();
                    self.bits = std::ptr::null_mut();
                }
                let mut bi: BITMAPINFO = std::mem::zeroed();
                bi.bmiHeader = BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    biHeight: -(h as i32), // 负值 = top-down，与 Argb 行序一致
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    ..std::mem::zeroed()
                };
                let mut pv: *mut core::ffi::c_void = std::ptr::null_mut();
                let hbmp = CreateDIBSection(
                    self.memdc,
                    &bi,
                    DIB_RGB_COLORS,
                    &mut pv,
                    std::ptr::null_mut(),
                    0,
                );
                if hbmp.is_null() || pv.is_null() {
                    eprintln!(
                        "heng-ui: CreateDIBSection 失败 (GetLastError={})",
                        GetLastError()
                    );
                    return false;
                }
                SelectObject(self.memdc, hbmp);
                self.hbmp = hbmp;
                self.bits = pv as *mut u8;
                self.cur_size = (w, h);
                // 已存在的窗口要同步客户区尺寸（首次创建交给 configure，
                // 那时 cur_size 还是 0/0，DIB 与窗口由create_subwin 同步给出）
                if resized {
                    let (x, y) = self.pos;
                    SetWindowPos(
                        self.hwnd,
                        std::ptr::null_mut(),
                        x,
                        y,
                        w as i32,
                        h as i32,
                        SWP_NOACTIVATE | SWP_NOZORDER,
                    );
                }
                true
            }
        }
    }

    impl Drop for WinWindow {
        fn drop(&mut self) {
            unsafe {
                let mut subs: Vec<&mut SubWin> = vec![&mut self.cand];
                if let Some(s) = self.set.as_mut() {
                    subs.push(s);
                }
                if let Some(s) = self.letters.as_mut() {
                    subs.push(s);
                }
                if let Some(s) = self.tools.as_mut() {
                    subs.push(s);
                }
                if let Some(s) = self.emoji.as_mut() {
                    subs.push(s);
                }
                if let Some(s) = self.vkbd.as_mut() {
                    subs.push(s);
                }
                for s in subs {
                    if !s.hbmp.is_null() {
                        DeleteObject(s.hbmp);
                    }
                    DeleteDC(s.memdc);
                }
            }
        }
    }

    impl UiBackend for WinWindow {
        fn configure(&mut self, win: u8, x: i32, y: i32, w: u32, h: u32) {
            if win > 5 {
                return;
            }
            let s = match win {
                0 => &mut self.cand,
                1 => {
                    self.ensure_set();
                    self.set.as_mut().unwrap()
                }
                2 => self.ensure_letters(),
                3 => self.ensure_pane(false),
                4 => self.ensure_pane(true),
                _ => self.ensure_vkbd(),
            };
            s.pos = (x, y);
            unsafe {
                // 候选窗/字母区/工具窗：先躲更高 z 带的宿主浮层，再定位。
                // 设置窗口不参与（可激活、不置顶、且用户主动调出）。
                let (x, y) = if win == 1 {
                    (x, y)
                } else {
                    avoid_higher_band(s.hwnd, w as i32, h as i32, x, y)
                };
                s.pos = (x, y);
                let (after, flags) = if win == 1 {
                    (std::ptr::null_mut(), SWP_NOACTIVATE | SWP_NOZORDER)
                } else {
                    (HWND_TOPMOST, SWP_NOACTIVATE)
                };
                SetWindowPos(
                    s.hwnd,
                    after,
                    x,
                    y,
                    w as i32,
                    h as i32,
                    flags,
                );
            }
        }

        fn set_mapped(&mut self, win: u8, mapped: bool) {
            if win > 5 {
                return;
            }
            let s = match win {
                0 => &mut self.cand,
                1 => {
                    self.ensure_set();
                    self.set.as_mut().unwrap()
                }
                2 => self.ensure_letters(),
                3 => self.ensure_pane(false),
                4 => self.ensure_pane(true),
                _ => self.ensure_vkbd(),
            };
            if s.mapped == mapped {
                return;
            }
            unsafe {
                if win == 1 {
                    // 设置窗口：激活显示 + 置前台 + 设键盘焦点（滚轮立即生效）
                    ShowWindow(s.hwnd, if mapped { SW_SHOW } else { SW_HIDE });
                    SetForegroundWindow(s.hwnd);
                    SetFocus(s.hwnd);
                } else {
                    // 候选窗/字母区/工具窗：SW_SHOWNA 显示但不激活（不夺前台焦点）
                    ShowWindow(s.hwnd, if mapped { SW_SHOWNA } else { SW_HIDE });
                }
            }
            s.mapped = mapped;
        }

        fn blit(&mut self, win: u8, buf: &[Argb], w: u32, h: u32) {
            if win > 5 {
                return;
            }
            let s = match win {
                0 => &mut self.cand,
                1 => {
                    self.ensure_set();
                    self.set.as_mut().unwrap()
                }
                2 => self.ensure_letters(),
                3 => self.ensure_pane(false),
                4 => self.ensure_pane(true),
                _ => self.ensure_vkbd(),
            };
            if !s.ensure_bitmap(w, h) {
                return;
            }
            if win == 1 {
                SET_DC.with(|c| {
                    if let Some((_, _, bw, bh)) = &mut *c.borrow_mut() {
                        *bw = w;
                        *bh = h;
                    }
                });
            }
            unsafe {
                // Argb(#[repr(C)] b,g,r,a) 内存序 == DIB 32bpp top-down BGRA 预乘，直接拷
                std::ptr::copy_nonoverlapping(
                    buf.as_ptr() as *const u8,
                    s.bits,
                    (w * h * 4) as usize,
                );
                if win == 1 {
                    // 非分层窗口：触发 WM_PAINT → BitBlt
                    InvalidateRect(s.hwnd, std::ptr::null(), 0);
                    return;
                }
                // 候选窗/字母区/工具窗：分层窗口 UpdateLayeredWindow
                let screen_dc = GetDC(std::ptr::null_mut());
                // 位置以窗口矩形为准：工具窗顶栏可拖动（HTCAPTION），拖动后
                // 窗口坐标由系统改写，若仍用 configure 时的旧坐标贴帧，
                // 下一次重绘就会把窗口拉回原处。
                let mut wr: RECT = std::mem::zeroed();
                if GetWindowRect(s.hwnd, &mut wr) != 0 {
                    s.pos = (wr.left, wr.top);
                }
                let pt_dst = POINT { x: s.pos.0, y: s.pos.1 };
                let size = SIZE { cx: w as i32, cy: h as i32 };
                let pt_src = POINT { x: 0, y: 0 };
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                };
                let ok = UpdateLayeredWindow(
                    s.hwnd,
                    screen_dc,
                    &pt_dst,
                    &size,
                    s.memdc,
                    &pt_src,
                    0,
                    &blend,
                    ULW_ALPHA,
                );
                ReleaseDC(std::ptr::null_mut(), screen_dc);
                if ok == 0 {
                    eprintln!(
                        "heng-ui: UpdateLayeredWindow 失败 (GetLastError={})",
                        GetLastError()
                    );
                }
            }
        }

        fn poll_events(&mut self, sink: &mut dyn FnMut(u8, WindowEvent)) {
            unsafe {
                let mut msg: MSG = std::mem::zeroed();
                // 泵整个 UI 线程的消息队列（hwnd 传 null = 不按窗口过滤）。
                //
                // 为什么必须整线程排空：Windows 挂起检测靠 SendMessageTimeout 发
                // WM_NCHITTEST—— 指针移到本线程任一窗口上就会发，若接收线程不
                // 派发，系统判定线程挂起并弹「未响应」。按 hwnd 过滤的 PeekMessage
                // 很容易漏掉某个窗口（原先只有候选窗 + 设置窗，新增的字母区就被
                // 漏掉 → 指针悬停到字母区必现「未响应」）。本线程只拥有这三个
                // 窗口，整线程排空既彻底又不会误吞别人的窗口消息。
                while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            EVENTS.with(|q| {
                for ev in q.borrow_mut().drain(..) {
                    sink(0, ev);
                }
            });
            EVENTS2.with(|q| {
                for ev in q.borrow_mut().drain(..) {
                    sink(1, ev);
                }
            });
            EVENTS3.with(|q| {
                for ev in q.borrow_mut().drain(..) {
                    sink(3, ev);
                }
            });
            EVENTS4.with(|q| {
                for ev in q.borrow_mut().drain(..) {
                    sink(4, ev);
                }
            });
            EVENTS5.with(|q| {
                for ev in q.borrow_mut().drain(..) {
                    sink(5, ev);
                }
            });
        }
    }
}

/// 收起态横条格子：锚定菜单第一页收集（当前页 + 向后借页凑满一行，微信
/// 同款尽量充满，单字≈9 个），取词需翻页调用方须持 OP_LOCK。
/// bar_base = 列表首项的全局序号，点击/空格/数字键选词换算用。
/// 同时登记 bar_items 缓存（横条导航不重取词）与词数/高亮共享状态。
fn set_bar_cells(
    ui: &CandWindow,
    engine: &crate::engine::Engine,
    rime_id: RimeSessionId,
    snapshot: &crate::engine::ContextSnapshot,
    bar_base: &Cell<i32>,
    bar_items: &RefCell<Vec<String>>,
    panel_hl: &Cell<i32>,
) {
    let (mut texts, hl, base) = match engine.get_bar_candidates(rime_id, 10) {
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
            .take(10)
            .map(|c| c.text.clone())
            .collect();
    }
    bar_base.set(base);
    let weasel_inline = crate::settings::Settings::new(engine)
        .get_path(crate::settings::PATCH_WEASEL, "style/inline_preedit")
        .and_then(|v| v.as_bool());
    // macOS：外壳（squirrel.yaml 与 weasel.custom.yaml 覆盖的合并结果）经
    // heng_set_inline_preedit 推送，它是该开关的唯一真相源。core 自己读
    // weasel.custom.yaml 在 macOS 上恒 None（Windows 端补丁文件），曾导致
    // 「开关开 = 预览窗条内与宿主区各显一份字母」。未推送时（启动初期）
    // 退回 weasel 读法，与 Linux 默认关一致。
    #[cfg(target_os = "macos")]
    let inline_on = mac_backend::inline_preedit()
        .or(weasel_inline)
        .unwrap_or(false);
    #[cfg(not(target_os = "macos"))]
    let inline_on = weasel_inline.unwrap_or(false); // Linux 默认关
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
    // 只保留首行可见词：40px 横条只显示一行，放不下的词不显示也不参与
    // 键盘导航（否则 → 要穿过一堆看不见的词才能到图标）
    ensure_emoji_sheet(engine.shared_data_dir());
    let (cells0, _) = build_flow_cells(&texts, hl);
    let visible = cells0.iter().filter(|c| c.y == lay_flow_top()).count().max(1);
    let visible = visible.min(texts.len());
    texts.truncate(visible);
    panel_hl.set(hl.min(visible as i32 - 1).max(0));
    UI_HL.store(panel_hl.get(), Ordering::Relaxed);
    UI_BAR_COUNT.store(visible as i32, Ordering::Relaxed);
    *bar_items.borrow_mut() = texts.clone();
    let (cells, _rows) = build_flow_cells(&texts, panel_hl.get());
    ui.set_all_cells(ModelRc::new(VecModel::from(cells)));
    ui.set_panel_width(lay_panel_w());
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
    if slint::platform::set_platform(Box::new(XPlatform {
        n: std::cell::Cell::new(0),
    }))
    .is_err()
    {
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
            let _ = r.render(&mut buf, w as usize);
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
#[cfg(target_os = "macos")]
mod glyph_probe {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::ffi::{CStr, CString};
    use std::os::raw::{c_char, c_void};

    type CFStringRef = *const c_void;
    type CTFontRef = *const c_void;

    #[repr(C)]
    struct CFRange {
        location: isize,
        length: isize,
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFStringCreateWithCString(
            alloc: *const c_void,
            c_str: *const c_char,
            encoding: u32,
        ) -> CFStringRef;
        fn CFStringCreateWithCharacters(
            alloc: *const c_void,
            chars: *const u16,
            len: isize,
        ) -> CFStringRef;
        fn CFStringGetCString(
            s: CFStringRef,
            buf: *mut c_char,
            size: isize,
            encoding: u32,
        ) -> bool;
        fn CFStringGetMaximumSizeForEncoding(len: isize, encoding: u32) -> isize;
        fn CFStringGetLength(s: CFStringRef) -> isize;
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "CoreText", kind = "framework")]
    extern "C" {
        fn CTFontCreateWithName(name: CFStringRef, size: f64, matrix: *const c_void) -> CTFontRef;
        fn CTFontCreateForString(font: CTFontRef, string: CFStringRef, range: CFRange)
            -> CTFontRef;
        fn CTFontCopyFamilyName(font: CTFontRef) -> CFStringRef;
        fn CTFontGetGlyphsForCharacters(
            font: CTFontRef,
            characters: *const u16,
            glyphs: *mut u16,
            count: usize,
        ) -> bool;
    }

    /// kCFStringEncodingUTF8
    const UTF8: u32 = 0x0800_0100;

    /// 首选字族：界面字族优先（观感统一），其余按覆盖率补。
    /// 都没有时再问系统（见 fallback_family）。
    const CANDIDATES: [&str; 3] = ["PingFang SC", "Apple Symbols", "Hiragino Sans"];

    thread_local! {
        static GLYPH_CACHE: RefCell<HashMap<(&'static str, char), bool>> = RefCell::new(HashMap::new());
        static FAMILY_CACHE: RefCell<HashMap<char, Option<&'static str>>> = RefCell::new(HashMap::new());
    }

    /// 该字符应该用哪个字族；None = 交回默认字族。
    pub fn family_for(ch: char) -> Option<&'static str> {
        if let Some(hit) = FAMILY_CACHE.with(|c| c.borrow().get(&ch).copied()) {
            return hit;
        }
        let got = pick(ch);
        FAMILY_CACHE.with(|c| c.borrow_mut().insert(ch, got));
        got
    }

    fn pick(ch: char) -> Option<&'static str> {
        for fam in CANDIDATES {
            if has_glyph(fam, ch) {
                return Some(fam);
            }
        }
        // 候选都不覆盖（如 〱〲 只在 Arial Unicode MS、〳〴 只在 Hiragino 的
        // 某些字重里）：直接问系统「这个字符该用哪个字体」，把它交给 Slint。
        let fam = fallback_family(ch)?;
        // 彩色 emoji 字体是 CBDT 位图，软渲染画不出来 —— 这类字符走雪碧图。
        if fam == "Apple Color Emoji" || fam == ".AppleColorEmojiUI" {
            return None;
        }
        // 系统级联走到头会落到 LastResort（豆腐块占位字体）：它「有字形」但
        // 画出来是占位符，而且 CoreText 会把它换成 Times New Roman。
        // 这种字符本机根本没有可用字形，直接交回默认字族（空白）。
        if fam.contains("LastResort") || fam.starts_with('.') {
            return None;
        }
        has_glyph(fam, ch).then_some(fam)
    }

    pub fn has_glyph(family: &'static str, ch: char) -> bool {
        if let Some(hit) = GLYPH_CACHE.with(|c| c.borrow().get(&(family, ch)).copied()) {
            return hit;
        }
        let got = query(family, ch);
        GLYPH_CACHE.with(|c| c.borrow_mut().insert((family, ch), got));
        got
    }

    fn query(family: &str, ch: char) -> bool {
        let Ok(name) = CString::new(family) else {
            return false;
        };
        // 用 UTF-16 喂 CoreText：代理对（BMP 外字符）要拆成两个 u16。
        let mut units = [0u16; 2];
        let n = ch.encode_utf16(&mut units).len();
        let mut glyphs = [0u16; 2];
        unsafe {
            let cf = CFStringCreateWithCString(std::ptr::null(), name.as_ptr(), UTF8);
            if cf.is_null() {
                return false;
            }
            let font = CTFontCreateWithName(cf, 16.0, std::ptr::null());
            CFRelease(cf as *const c_void);
            if font.is_null() {
                return false;
            }
            let ok = CTFontGetGlyphsForCharacters(font, units.as_ptr(), glyphs.as_mut_ptr(), n);
            CFRelease(font as *const c_void);
            ok && glyphs[..n].iter().all(|&g| g != 0)
        }
    }

    /// 系统为这个字符挑的回退字族（CTFontCreateForString）。
    /// 名字泄漏成 'static：上限是「不同字族数」，进程内只增不减，可以接受。
    fn fallback_family(ch: char) -> Option<&'static str> {
        let mut units = [0u16; 2];
        let n = ch.encode_utf16(&mut units).len();
        let base_name = CString::new("Helvetica").ok()?;
        unsafe {
            let cf = CFStringCreateWithCharacters(std::ptr::null(), units.as_ptr(), n as isize);
            if cf.is_null() {
                return None;
            }
            let base_cf =
                CFStringCreateWithCString(std::ptr::null(), base_name.as_ptr(), UTF8);
            let base = if base_cf.is_null() {
                std::ptr::null()
            } else {
                let f = CTFontCreateWithName(base_cf, 16.0, std::ptr::null());
                CFRelease(base_cf as *const c_void);
                f
            };
            if base.is_null() {
                CFRelease(cf as *const c_void);
                return None;
            }
            let hit = CTFontCreateForString(
                base,
                cf,
                CFRange {
                    location: 0,
                    length: n as isize,
                },
            );
            CFRelease(cf as *const c_void);
            CFRelease(base as *const c_void);
            if hit.is_null() {
                return None;
            }
            let fam_ref = CTFontCopyFamilyName(hit);
            CFRelease(hit as *const c_void);
            if fam_ref.is_null() {
                return None;
            }
            let len = CFStringGetLength(fam_ref);
            let cap = CFStringGetMaximumSizeForEncoding(len, UTF8) + 1;
            let mut buf = vec![0 as c_char; cap.max(1) as usize];
            let ok = CFStringGetCString(fam_ref, buf.as_mut_ptr(), cap, UTF8);
            CFRelease(fam_ref as *const c_void);
            if !ok {
                return None;
            }
            let name = CStr::from_ptr(buf.as_ptr()).to_str().ok()?;
            Some(Box::leak(name.to_string().into_boxed_str()))
        }
    }
}

/// 查某个字族是否含有某字符的字形：GDI 直接读字体 cmap，与渲染后端无关。
/// 一个内存 DC 加一个字体句柄在进程存活期内复用，不逐个字符建删。
#[cfg(windows)]
mod glyph_probe {
    use std::cell::RefCell;
    use std::collections::HashMap;

    use windows_sys::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateFontW, GetGlyphIndicesW, SelectObject, CLIP_DEFAULT_PRECIS,
        DEFAULT_CHARSET, DEFAULT_PITCH, DEFAULT_QUALITY, FW_NORMAL, GGI_MARK_NONEXISTING_GLYPHS,
        HDC, HGDIOBJ, OUT_DEFAULT_PRECIS,
    };

    thread_local! {
        static DCS: RefCell<HashMap<&'static str, (HDC, HGDIOBJ)>> = RefCell::new(HashMap::new());
        static CACHE: RefCell<HashMap<(&'static str, char), bool>> = RefCell::new(HashMap::new());
    }

    pub fn has_glyph(family: &'static str, ch: char) -> bool {
        if let Some(hit) = CACHE.with(|c| c.borrow().get(&(family, ch)).copied()) {
            return hit;
        }
        let got = query(family, ch);
        CACHE.with(|c| c.borrow_mut().insert((family, ch), got));
        got
    }

    fn query(family: &'static str, ch: char) -> bool {
        DCS.with(|dcs| {
            let mut dcs = dcs.borrow_mut();
            let (dc, _) = *dcs.entry(family).or_insert_with(|| make_dc(family));
            if dc.is_null() {
                return false;
            }
            let mut buf = [0u16; 2];
            let units = ch.encode_utf16(&mut buf);
            let mut idx = [0u16; 2];
            // SAFETY: dc 是已选入该字族字体的内存 DC；idx 容得下 2 个码元。
            let n = unsafe {
                GetGlyphIndicesW(
                    dc,
                    units.as_ptr(),
                    units.len() as i32,
                    idx.as_mut_ptr(),
                    GGI_MARK_NONEXISTING_GLYPHS,
                )
            };
            n != u32::MAX && idx[0] != 0xFFFF
        })
    }

    fn make_dc(family: &'static str) -> (HDC, HGDIOBJ) {
        let mut name: Vec<u16> = family.encode_utf16().collect();
        name.push(0);
        // SAFETY: 只建一个内存 DC 并选入指定字族的字体；任何一步失败即返回空句柄，
        // 调用方据此放弃字族切换（回退默认字族）。
        unsafe {
            let dc = CreateCompatibleDC(std::ptr::null_mut());
            if dc.is_null() {
                return (std::ptr::null_mut(), std::ptr::null_mut());
            }
            let font = CreateFontW(
                0,
                0,
                0,
                0,
                FW_NORMAL as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                OUT_DEFAULT_PRECIS as u32,
                CLIP_DEFAULT_PRECIS as u32,
                DEFAULT_QUALITY as u32,
                DEFAULT_PITCH as u32,
                name.as_ptr(),
            );
            if font.is_null() {
                return (dc, std::ptr::null_mut());
            }
            SelectObject(dc, font);
            (dc, font)
        }
    }
}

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
        let (wx, wy) = { PANE_SCREEN_POS.lock().unwrap()[idx] };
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
        VKBD_VISIBLE.store(false, std::sync::atomic::Ordering::Relaxed);
    }

    fn draw(&self, backend: &mut Box<dyn UiBackend>) {
        if !self.visible.get() {
            return;
        }
        let (w, h) = self.size_px();
        if self.buf.borrow().len() != (w * h) as usize {
            *self.buf.borrow_mut() = vec![Argb::default(); (w * h) as usize];
        }
        let mut tb = self.buf.borrow_mut();
        let drew = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.msw.draw_if_needed(|r: &SoftwareRenderer| {
                let _ = r.render(&mut tb, w as usize);
            })
        }))
        .unwrap_or(false);
        // 长驻窗口空闲时不能每帧贴 1028×330×4≈1.3MB：只有内容真的变了
        // 或刚显示/按键时才 blit。之前无条件贴帧把主线程刷爆，表现为
        // 「越开越慢」——队列里堆着一堆位图拷贝。
        let force = self.needs_paint.replace(false);
        if drew || force {
            backend.blit(Self::WIN, &tb, w, h);
        }
    }
}

// ===== 截图选区状态（Linux 自绘覆盖窗）=====
//
// macOS 的 ScreenshotOverlay 在系统层直接抓屏并画选区；Linux/Wayland 下
// 第三方进程不能读屏，只能先用 xdg-desktop-portal 抓一张全屏 PNG 冻结画面，
// 再由这里显示覆盖窗做选区，确认后裁剪、编码、交给外壳保存到桌面/剪贴板。

/// 选中的注释项：图形注释和文字注释分两个容器存，选择/拖动共用一套状态
/// （macOS 里文字也是 Annotation，这里保持结构不动，只在下标外面套一层）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SelItem {
    Ann(usize),
    Text(usize),
}

/// 已提交的文字注释：落笔点(逻辑 px)、字号、字色、文本、填充色（None = 不填充）
type ShotText = (f32, f32, f32, [u8; 4], String, Option<[u8; 4]>);

struct ShotState {
    comp: Rc<ShotOverlay>,
    msw: Rc<MinimalSoftwareWindow>,
    visible: Cell<bool>,
    buf: RefCell<Vec<Argb>>,
    rgba: RefCell<Vec<u8>>,
    iw: Cell<u32>,
    ih: Cell<u32>,
    drag_start: Cell<Option<(f32, f32)>>,
    sel: Cell<Option<(f32, f32, f32, f32)>>, // x, y, w, h（逻辑 px）
    mode: Cell<u8>,      // 0 新建选区 / 1 移动 / 2..=9 缩放（把手 0..7）
    press: Cell<(f32, f32)>,
    origin: Cell<(f32, f32, f32, f32)>,
    /// 最后一次交互时间：防呆用 —— 覆盖窗全屏置顶，万一 Esc/✕ 都没反应
    /// （焦点/抓取异常），超时自动关闭，绝不能把用户屏幕「锁死」。
    last: Cell<std::time::Instant>,
    /// 覆盖窗显示时刻：硬上限用（即使一直在动，也不能无限期占屏）
    shown_at: Cell<std::time::Instant>,
    dbg_last: Cell<std::time::Instant>,
    /// 注释工具：-1 未选，0 形状 / 1 箭头 / 2 画笔 / 3 文字 / 4 马赛克
    tool: Cell<i32>,
    anns: RefCell<Vec<ShotAnn>>,
    /// 选中的注释（对齐 macOS selectedIndex）：可拖动 / 方向键微调 / 删除
    sel_ann: Cell<Option<SelItem>>,
    /// 正在拖动注释：(选中项, 按下点(逻辑 px), 按下时的原始点集(设备 px))
    ann_drag: RefCell<Option<(SelItem, (f32, f32), Vec<(f32, f32)>)>>,
    /// 这次拖动是否真的移动过（只点一下不重绘整图）
    ann_moved: Cell<bool>,
    /// 双击判定：上一次按下的时刻和位置（逻辑 px）
    last_click: Cell<(std::time::Instant, f32, f32)>,
    /// 正在二次编辑的文字注释下标（macOS editingExistingIndex）
    text_edit_idx: Cell<Option<usize>>,
    /// 当前悬浮提示文案（空 = 不显示）。相同文案不重复写 Slint 属性
    tip_cur: RefCell<String>,
    /// 撤销栈：每次改动注释前压一份（图形 + 文字）快照，最多 40 步
    /// （macOS undoStack 同款；文字也存 Annotation，这里两个容器一起存）
    undo_stack: RefCell<Vec<(Vec<ShotAnn>, Vec<ShotText>)>>,
    draft: RefCell<Option<ShotAnn>>,
    /// 带注释的合成结果（确认时从这里裁剪）
    work: RefCell<Vec<u8>>,
    // ---- 二级工具条参数 ----
    shape_kind: Cell<i32>,
    shape_filled: Cell<bool>,
    line_w: Cell<f32>,
    block: Cell<i32>,
    mosaic_blur: Cell<bool>,
    mosaic_brush: Cell<bool>,
    font_size: Cell<i32>,
    text_fill: Cell<Option<[u8; 4]>>,
    color: Cell<[u8; 4]>,
    text_color: Cell<[u8; 4]>,
    // ---- 三级：颜色板 ----
    pal_open: Cell<bool>,
    pal_target: Cell<i32>,   // 0 画笔/形状色 1 文字色 2 文字填充
    custom_open: Cell<bool>,
    /// 需要贴帧（图像内容变过）
    needs_paint: Cell<bool>,
    /// 上次草稿重绘时刻（拖动时节流到 ~30fps）
    draft_t: Cell<std::time::Instant>,
    /// 上次贴帧时刻（贴帧 ~10-30ms，全屏 1920×1200，节流到 ~30fps）
    blit_t: Cell<std::time::Instant>,
    /// 圆角（0..100，逻辑 px；macOS cornerRadius 同款）
    corner: Cell<i32>,
    /// 正在拖圆角滑杆
    radius_drag: Cell<bool>,
    // ---- 尺寸编辑浮条（对齐 macOS sizeEditorRect）----
    size_edit: Cell<bool>,
    /// 当前输入框：0 宽 / 1 高
    size_field: Cell<i32>,
    size_w: RefCell<String>,
    size_h: RefCell<String>,
    /// 输入光标（每 500ms 闪一次）
    caret_on: Cell<bool>,
    caret_t: Cell<std::time::Instant>,
    // ---- 取字（OCR）----
    ocr_on: Cell<bool>,
    /// 正在等识别结果：右侧显示转圈动画（macOS 面板只有「识别中…」文字）
    ocr_waiting: Cell<bool>,
    /// 选区 PNG（保存 / 重新识别用）
    ocr_png: RefCell<Vec<u8>>,
    /// 识别结果文本（复制用）
    ocr_text: RefCell<String>,
    ocr_w: Cell<u32>,
    ocr_h: Cell<u32>,
    /// 取字面板窗口尺寸（逻辑 px；覆盖窗在面板模式下就缩成这么大）
    panel_w: Cell<f32>,
    panel_h: Cell<f32>,
    /// 点选区外时记住原选区，松手没拖动就还原（macOS 同款）
    sel_before: Cell<Option<(f32, f32, f32, f32)>>,
    /// 本次按下是否是「准备新选区」（还没动）
    new_drag: Cell<bool>,
    // ---- 文字工具 ----
    text_editing: Cell<bool>,
    text_pos: Cell<(f32, f32)>,
    text_buf: RefCell<String>,
    /// 截图文字工具专用的 rime 会话（用衡自己的输入法打中文，和 host 会话隔离）
    text_sess: Cell<u64>,
    /// 该会话当前的组合串 / 候选 / 高亮
    text_preedit: RefCell<String>,
    text_cands: RefCell<Vec<String>>,
    text_hl: Cell<i32>,
    /// 已提交的文字注释，逻辑 px
    text_anns: RefCell<Vec<ShotText>>,
    /// 1 = 请求抓键盘 / -1 = 放 / 0 = 无
    grab_req: Cell<i8>,
    /// 文字输入框弹出后，一直尝试把焦点给它，直到这个时刻
    focus_until: Cell<Option<std::time::Instant>>,
    hue: Cell<f32>,
    sat: Cell<f32>,
    bright: Cell<f32>,
}

/// OCR 引擎返回的 JSON → 纯文本（按行拼，空行丢弃）
fn ocr_json_text(json: &str) -> String {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else {
        return String::new();
    };
    let Some(lines) = v.get("lines").and_then(|l| l.as_array()) else {
        return String::new();
    };
    lines
        .iter()
        .filter_map(|it| it.get("text").and_then(|t| t.as_str()))
        .filter(|t| !t.trim().is_empty())
        .collect::<Vec<_>>()
        .join("
")
}

/// 圆角裁切：把圆角外的像素 alpha 归零（边缘 1px 渐变，近似 CoreGraphics 抗锯齿）
fn apply_round_alpha(buf: &mut [u8], w: u32, h: u32, r: f32) {
    if r <= 0.5 || w == 0 || h == 0 {
        return;
    }
    let (wf, hf) = (w as f32, h as f32);
    let r = r.min(wf * 0.5).min(hf * 0.5);
    for y in 0..h {
        let py = y as f32 + 0.5;
        for x in 0..w {
            let px = x as f32 + 0.5;
            // 角外区域：到最近圆角圆心的距离超半径 → 透明
            if px >= r && px <= wf - r || py >= r && py <= hf - r {
                continue;
            }
            let cx = if px < r { r } else { wf - r };
            let cy = if py < r { r } else { hf - r };
            let d = ((px - cx).powi(2) + (py - cy).powi(2)).sqrt();
            let cov = (r - d + 0.5).clamp(0.0, 1.0);
            if cov < 1.0 {
                let o = ((y * w + x) * 4) as usize;
                buf[o + 3] = (buf[o + 3] as f32 * cov) as u8;
            }
        }
    }
}

fn load_png_rgba(path: &str) -> Option<(Vec<u8>, u32, u32)> {
    let file = std::fs::File::open(path).ok()?;
    let decoder = png::Decoder::new(std::io::BufReader::new(file));
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    let (w, h) = (info.width, info.height);
    let bytes = &buf[..info.buffer_size()];
    let rgba = match info.color_type {
        png::ColorType::Rgba => bytes.to_vec(),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity((w * h * 4) as usize);
            for px in bytes.chunks_exact(3) {
                out.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity((w * h * 4) as usize);
            for &g in bytes {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        _ => return None,
    };
    Some((rgba, w, h))
}

#[derive(Clone)]
struct ShotAnn {
    tool: i32,                 // 0 形状 1 箭头 2 画笔 3 文字 4 马赛克
    pts: Vec<(f32, f32)>,      // 设备像素
    color: [u8; 4],
    width: f32,
    shape: i32,                // 形状工具：0 矩形 / 1 圆 / 2 线
    filled: bool,              // 形状工具：填充
    block: i32,                // 马赛克：块大小
    brush_mode: bool,          // 马赛克：涂抹（true）/ 框选（false）
    blur: bool,                // 马赛克：模糊（true）/ 打码（false）
}

fn ann_blend(buf: &mut [u8], w: u32, h: u32, x: i32, y: i32, c: [u8; 4], alpha: f32) {
    if x < 0 || y < 0 || x >= w as i32 || y >= h as i32 {
        return;
    }
    let o = ((y as u32 * w + x as u32) * 4) as usize;
    let a = (c[3] as f32 / 255.0) * alpha;
    for i in 0..3 {
        buf[o + i] = (buf[o + i] as f32 * (1.0 - a) + c[i] as f32 * a) as u8;
    }
}

/// 填充圆角矩形（文字底块用），坐标是设备 px，radius 也是设备 px。
fn ann_fill_round_rect(
    buf: &mut [u8],
    w: u32,
    h: u32,
    l: f32,
    t: f32,
    r: f32,
    b: f32,
    radius: f32,
    c: [u8; 4],
) {
    if c[3] == 0 || r <= l || b <= t {
        return;
    }
    let rad = radius.max(0.0).min((r - l) * 0.5).min((b - t) * 0.5);
    let (x0, x1) = (l.floor() as i32, r.ceil() as i32);
    let (y0, y1) = (t.floor() as i32, b.ceil() as i32);
    for y in y0..y1 {
        for x in x0..x1 {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            if px < l || px >= r || py < t || py >= b {
                continue;
            }
            // 离最近「圆角圆心」超过半径就落在角外
            let cx = px.clamp(l + rad, r - rad);
            let cy = py.clamp(t + rad, b - rad);
            let (dx, dy) = (px - cx, py - cy);
            if dx * dx + dy * dy > rad * rad {
                continue;
            }
            ann_blend(buf, w, h, x, y, c, 1.0);
        }
    }
}

fn ann_disc(buf: &mut [u8], w: u32, h: u32, cx: f32, cy: f32, r: f32, c: [u8; 4]) {
    let r = r.max(0.5);
    let (x0, x1) = ((cx - r).floor() as i32, (cx + r).ceil() as i32);
    let (y0, y1) = ((cy - r).floor() as i32, (cy + r).ceil() as i32);
    for y in y0..=y1 {
        for x in x0..=x1 {
            let dx = x as f32 + 0.5 - cx;
            let dy = y as f32 + 0.5 - cy;
            if dx * dx + dy * dy <= r * r {
                ann_blend(buf, w, h, x, y, c, 1.0);
            }
        }
    }
}

fn ann_line(buf: &mut [u8], w: u32, h: u32, x0: f32, y0: f32, x1: f32, y1: f32, lw: f32, c: [u8; 4]) {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let len = (dx * dx + dy * dy).sqrt().max(1.0);
    let steps = len.ceil() as i32;
    let r = (lw * 0.5).max(0.6);
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        ann_disc(buf, w, h, x0 + dx * t, y0 + dy * t, r, c);
    }
}

fn ann_mosaic(base: &[u8], buf: &mut [u8], w: u32, h: u32, cx: f32, cy: f32, brush: f32, block: i32) {
    let b = block.max(2);
    let bx = (cx as i32 / b) * b;
    let by = (cy as i32 / b) * b;
    let mut sum = [0u32; 3];
    let mut n = 0u32;
    for y in by..(by + b).min(h as i32) {
        for x in bx..(bx + b).min(w as i32) {
            let o = ((y as u32 * w + x as u32) * 4) as usize;
            for i in 0..3 {
                sum[i] += base[o + i] as u32;
            }
            n += 1;
        }
    }
    if n == 0 {
        return;
    }
    let col = [(sum[0] / n) as u8, (sum[1] / n) as u8, (sum[2] / n) as u8, 255];
    let r = brush * 0.5;
    for y in (cy - r) as i32..=(cy + r) as i32 {
        for x in (cx - r) as i32..=(cx + r) as i32 {
            let dx = x as f32 + 0.5 - cx;
            let dy = y as f32 + 0.5 - cy;
            if dx * dx + dy * dy <= r * r {
                ann_blend(buf, w, h, x, y, col, 1.0);
            }
        }
    }
}

/// 模糊：把点附近 block×block 的均值色铺成一小块（近似毛玻璃）
fn ann_blur(base: &[u8], buf: &mut [u8], w: u32, h: u32, cx: f32, cy: f32, brush: f32, block: i32) {
    let b = (block * 2).max(2);
    let bx = (cx as i32 / b) * b;
    let by = (cy as i32 / b) * b;
    let mut sum = [0u32; 3];
    let mut n = 0u32;
    for y in by..(by + b).min(h as i32) {
        for x in bx..(bx + b).min(w as i32) {
            let o = ((y as u32 * w + x as u32) * 4) as usize;
            for i in 0..3 {
                sum[i] += base[o + i] as u32;
            }
            n += 1;
        }
    }
    if n == 0 {
        return;
    }
    let col = [(sum[0] / n) as u8, (sum[1] / n) as u8, (sum[2] / n) as u8, 255];
    let r = brush * 0.5;
    for y in (cy - r) as i32..=(cy + r) as i32 {
        for x in (cx - r) as i32..=(cx + r) as i32 {
            let dx = x as f32 + 0.5 - cx;
            let dy = y as f32 + 0.5 - cy;
            if dx * dx + dy * dy <= r * r {
                ann_blend(buf, w, h, x, y, col, 1.0);
            }
        }
    }
}

fn draw_ann(buf: &mut [u8], base: &[u8], w: u32, h: u32, a: &ShotAnn) {
    if a.pts.is_empty() {
        return;
    }
    match a.tool {
        0 => {
            if a.pts.len() >= 2 {
                let (x0, y0) = a.pts[0];
                let (x1, y1) = *a.pts.last().unwrap();
                let (l, r) = (x0.min(x1), x0.max(x1));
                let (t, b) = (y0.min(y1), y0.max(y1));
                match a.shape {
                    1 => {
                        // 圆 / 椭圆
                        let (cx, cy) = ((l + r) * 0.5, (t + b) * 0.5);
                        let (rx, ry) = ((r - l) * 0.5, (b - t) * 0.5);
                        if a.filled {
                            for y in t as i32..=b as i32 {
                                for x in l as i32..=r as i32 {
                                    let dx = (x as f32 + 0.5 - cx) / rx.max(0.5);
                                    let dy = (y as f32 + 0.5 - cy) / ry.max(0.5);
                                    if dx * dx + dy * dy <= 1.0 {
                                        ann_blend(buf, w, h, x, y, a.color, 1.0);
                                    }
                                }
                            }
                        } else {
                            let steps = ((rx + ry) * 4.0) as i32;
                            for i in 0..=steps {
                                let ang = i as f32 / steps as f32 * std::f32::consts::TAU;
                                ann_disc(buf, w, h, cx + ang.cos() * rx, cy + ang.sin() * ry,
                                         (a.width * 0.5).max(0.6), a.color);
                            }
                        }
                    }
                    2 => {
                        // 直线
                        ann_line(buf, w, h, x0, y0, x1, y1, a.width, a.color);
                    }
                    _ => {
                        if a.filled {
                            for y in t as i32..=b as i32 {
                                for x in l as i32..=r as i32 {
                                    ann_blend(buf, w, h, x, y, a.color, 1.0);
                                }
                            }
                        } else {
                            ann_line(buf, w, h, l, t, r, t, a.width, a.color);
                            ann_line(buf, w, h, r, t, r, b, a.width, a.color);
                            ann_line(buf, w, h, r, b, l, b, a.width, a.color);
                            ann_line(buf, w, h, l, b, l, t, a.width, a.color);
                        }
                    }
                }
            }
        }
        1 => {
            // 箭头：主杆 + 两条箭头边
            if a.pts.len() >= 2 {
                let (x0, y0) = a.pts[0];
                let (x1, y1) = *a.pts.last().unwrap();
                ann_line(buf, w, h, x0, y0, x1, y1, a.width, a.color);
                let ang = (y1 - y0).atan2(x1 - x0);
                let len = (a.width * 3.0).max(10.0);
                for s in [-0.5f32, 0.5] {
                    let aa = ang + std::f32::consts::PI + s;
                    ann_line(buf, w, h, x1, y1, x1 + aa.cos() * len, y1 + aa.sin() * len, a.width, a.color);
                }
            }
        }
        2 => {
            for i in 1..a.pts.len() {
                ann_line(buf, w, h, a.pts[i - 1].0, a.pts[i - 1].1, a.pts[i].0, a.pts[i].1, a.width, a.color);
            }
        }
        4 => {
            let block = a.block.max(2);
            if a.brush_mode {
                for &(x, y) in &a.pts {
                    if a.blur {
                        ann_blur(base, buf, w, h, x, y, a.width, block);
                    } else {
                        ann_mosaic(base, buf, w, h, x, y, a.width, block);
                    }
                }
            } else if a.pts.len() >= 2 {
                let (x0, y0) = a.pts[0];
                let (x1, y1) = *a.pts.last().unwrap();
                let (l, t) = (x0.min(x1) as i32, y0.min(y1) as i32);
                let (r, b) = (x0.max(x1) as i32, y0.max(y1) as i32);
                for by in (t..b).step_by(block as usize) {
                    for bx in (l..r).step_by(block as usize) {
                        let cx = bx as f32 + block as f32 * 0.5;
                        let cy = by as f32 + block as f32 * 0.5;
                        if a.blur {
                            ann_blur(base, buf, w, h, cx, cy, block as f32, block);
                        } else {
                            ann_mosaic(base, buf, w, h, cx, cy, block as f32, block);
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

/// 截图文字用的字体（系统里挑一个能显示中文的），返回 (数据, 集合索引)
fn text_font() -> Option<&'static (Vec<u8>, u32)> {
    static F: std::sync::OnceLock<Option<(Vec<u8>, u32)>> = std::sync::OnceLock::new();
    F.get_or_init(|| {
        let mut cands: Vec<String> = vec![
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc".into(),
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Medium.ttc".into(),
            "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc".into(),
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf".into(),
            "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf".into(),
        ];
        if let Ok(home) = std::env::var("HOME") {
            for name in ["NotoSansCJK-Regular.ttc", "wqy-microhei.ttc"] {
                cands.push(format!("{home}/.local/share/fonts/{name}"));
            }
        }
        for path in cands {
            if let Ok(data) = std::fs::read(&path) {
                return Some((data, 0));
            }
        }
        None
    })
    .as_ref()
}

/// 量一行文字在给定字号下的宽度（设备 px）。和 bake_text 用同一套字形推进量，
/// 保证命中框、选择框和画出来的字对得上。
fn text_width(size: f32, text: &str) -> f32 {
    let Some((data, index)) = text_font() else {
        return 0.0;
    };
    let Some(font) = swash::FontRef::from_index(data.as_slice(), *index as usize) else {
        return 0.0;
    };
    let charmap = font.charmap();
    let gmetrics = font.glyph_metrics(&[]).scale(size);
    let mut w = 0.0;
    for ch in text.chars() {
        w += gmetrics.advance_width(charmap.map(ch));
    }
    w
}

/// 一行文字的排版高度（ascent + descent，设备 px）。文字注释的纵向范围按它算，
/// 不能按字号：CJK 字体行高约为 1.45 个字号，按字号算出来的框会偏上，
/// 文字看起来就不在框里居中（macOS 用 NSString size.height 也是行高）。
fn text_line_height(size: f32) -> f32 {
    let Some((data, index)) = text_font() else {
        return size;
    };
    let Some(font) = swash::FontRef::from_index(data.as_slice(), *index as usize) else {
        return size;
    };
    let m = font.metrics(&[]).scale(size);
    m.ascent + m.descent
}

/// 把一行文字烘焙到 RGBA 缓冲（设备像素）。返回文本宽度。
fn bake_text(
    dst: &mut [u8],
    w: u32,
    h: u32,
    x: f32,
    y_top: f32,
    size: f32,
    color: [u8; 4],
    text: &str,
) -> f32 {
    use swash::scale::{Render, ScaleContext, Source};
    let Some((data, index)) = text_font() else {
        return 0.0;
    };
    let Some(font) = swash::FontRef::from_index(data.as_slice(), *index as usize) else {
        return 0.0;
    };
    let charmap = font.charmap();
    let mut ctx = ScaleContext::new();
    let mut scaler = ctx.builder(font).size(size).hint(true).build();
    let mut render = Render::new(&[Source::Outline]);
    render.format(swash::zeno::Format::Alpha);
    let metrics = font.metrics(&[]).scale(size);
    let ascent = metrics.ascent;
    let baseline = y_top + ascent;
    let gmetrics = font.glyph_metrics(&[]).scale(size);
    let mut pen = x;
    for ch in text.chars() {
        let gid = charmap.map(ch);
        if let Some(img) = render.render(&mut scaler, gid) {
            let px = pen + img.placement.left as f32;
            let py = baseline - img.placement.top as f32;
            let iw = img.placement.width as i32;
            let ih = img.placement.height as i32;
            for row in 0..ih {
                for col in 0..iw {
                    let a = img.data[(row * iw + col) as usize];
                    if a == 0 {
                        continue;
                    }
                    ann_blend(
                        dst,
                        w,
                        h,
                        px as i32 + col,
                        py as i32 + row,
                        color,
                        a as f32 / 255.0,
                    );
                }
            }
        }
        pen += gmetrics.advance_width(gid);
    }
    pen - x
}

/// 截图注释的预设颜色（对齐 macOS presets，11 色）
const SHOT_PRESETS: [[u8; 4]; 11] = [
    [255, 69, 59, 255],
    [255, 148, 51, 255],
    [255, 214, 51, 255],
    [77, 217, 115, 255],
    [51, 184, 242, 255],
    [74, 115, 255, 255],
    [166, 102, 242, 255],
    [255, 102, 179, 255],
    [255, 255, 255, 255],
    [140, 140, 140, 255],
    [26, 26, 26, 255],
];

/// HSV → RGB（h 0..360，s/v 0..1）
fn shot_hsv_to_rgb(h: f32, s: f32, v: f32) -> [u8; 4] {
    let h = h.rem_euclid(360.0) / 60.0;
    let c = v * s;
    let x = c * (1.0 - ((h % 2.0) - 1.0).abs());
    let (r, g, b) = match h as i32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = v - c;
    [
        ((r + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((g + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((b + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        255,
    ]
}

/// RGB → HSV
fn shot_rgb_to_hsv(c: [u8; 4]) -> (f32, f32, f32) {
    let (r, g, b) = (c[0] as f32 / 255.0, c[1] as f32 / 255.0, c[2] as f32 / 255.0);
    let mx = r.max(g).max(b);
    let mn = r.min(g).min(b);
    let d = mx - mn;
    let h = if d == 0.0 {
        0.0
    } else if mx == r {
        60.0 * (((g - b) / d) % 6.0)
    } else if mx == g {
        60.0 * ((b - r) / d + 2.0)
    } else {
        60.0 * ((r - g) / d + 4.0)
    };
    let s = if mx == 0.0 { 0.0 } else { d / mx };
    (h.rem_euclid(360.0), s, mx)
}

/// 加载内置 PNG 图标（core/src/icons）。Straight alpha，Slint 会自行预乘。
fn load_icon(bytes: &[u8]) -> slint::Image {
    let mut reader = match png::Decoder::new(std::io::Cursor::new(bytes)).read_info() {
        Ok(r) => r,
        Err(_) => return slint::Image::default(),
    };
    let size = match reader.output_buffer_size() {
        Some(s) => s,
        None => return slint::Image::default(),
    };
    let mut buf = vec![0u8; size];
    let Ok(info) = reader.next_frame(&mut buf) else {
        return slint::Image::default();
    };
    let (w, h) = (info.width, info.height);
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf[..info.buffer_size()].to_vec(),
        _ => return slint::Image::default(),
    };
    let mut pb = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(w, h);
    pb.make_mut_bytes().copy_from_slice(&rgba);
    slint::Image::from_rgba8(pb)
}

impl ShotState {
    const WIN: u8 = 6;

    fn new(comp: Rc<ShotOverlay>, msw: Rc<MinimalSoftwareWindow>) -> Self {
        // 工具条图标：一次解码，之后复用
        comp.set_ic_shape(load_icon(include_bytes!("icons/shape.png")));
        comp.set_ic_arrow(load_icon(include_bytes!("icons/arrow.png")));
        comp.set_ic_pen(load_icon(include_bytes!("icons/pen.png")));
        comp.set_ic_text(load_icon(include_bytes!("icons/text.png")));
        comp.set_ic_mosaic(load_icon(include_bytes!("icons/mosaic.png")));
        comp.set_ic_undo(load_icon(include_bytes!("icons/undo.png")));
        comp.set_ic_cancel(load_icon(include_bytes!("icons/cancel.png")));
        comp.set_ic_save(load_icon(include_bytes!("icons/save.png")));
        comp.set_ic_done(load_icon(include_bytes!("icons/done.png")));
        comp.set_ic_ocr(load_icon(include_bytes!("icons/ocr.png")));
        comp.set_img_rainbow(load_icon(include_bytes!("icons/grad-rainbow.png")));
        comp.set_img_white(load_icon(include_bytes!("icons/grad-white.png")));
        comp.set_img_black(load_icon(include_bytes!("icons/grad-black.png")));
        Self {
            comp,
            msw,
            visible: Cell::new(false),
            buf: RefCell::new(Vec::new()),
            rgba: RefCell::new(Vec::new()),
            iw: Cell::new(0),
            ih: Cell::new(0),
            drag_start: Cell::new(None),
            sel: Cell::new(None),
            mode: Cell::new(0),
            press: Cell::new((0.0, 0.0)),
            origin: Cell::new((0.0, 0.0, 0.0, 0.0)),
            last: Cell::new(std::time::Instant::now()),
            shown_at: Cell::new(std::time::Instant::now()),
            dbg_last: Cell::new(std::time::Instant::now()),
            tool: Cell::new(-1),
            anns: RefCell::new(Vec::new()),
            sel_ann: Cell::new(None),
            ann_drag: RefCell::new(None),
            ann_moved: Cell::new(false),
            last_click: Cell::new((std::time::Instant::now(), -1.0e9, -1.0e9)),
            text_edit_idx: Cell::new(None),
            tip_cur: RefCell::new(String::new()),
            undo_stack: RefCell::new(Vec::new()),
            draft: RefCell::new(None),
            work: RefCell::new(Vec::new()),
            shape_kind: Cell::new(0),
            shape_filled: Cell::new(false),
            line_w: Cell::new(4.0),
            block: Cell::new(6),
            mosaic_blur: Cell::new(false),
            mosaic_brush: Cell::new(false),
            font_size: Cell::new(28),
            text_fill: Cell::new(None),
            color: Cell::new([255, 69, 58, 255]),
            text_color: Cell::new([255, 69, 58, 255]),
            pal_open: Cell::new(false),
            pal_target: Cell::new(0),
            custom_open: Cell::new(false),
            needs_paint: Cell::new(true),
            draft_t: Cell::new(std::time::Instant::now() - std::time::Duration::from_secs(1)),
            blit_t: Cell::new(std::time::Instant::now() - std::time::Duration::from_secs(1)),
            corner: Cell::new(0),
            radius_drag: Cell::new(false),
            size_edit: Cell::new(false),
            size_field: Cell::new(0),
            size_w: RefCell::new(String::new()),
            size_h: RefCell::new(String::new()),
            caret_on: Cell::new(true),
            caret_t: Cell::new(std::time::Instant::now()),
            ocr_on: Cell::new(false),
            ocr_waiting: Cell::new(false),
            ocr_png: RefCell::new(Vec::new()),
            ocr_text: RefCell::new(String::new()),
            ocr_w: Cell::new(0),
            ocr_h: Cell::new(0),
            panel_w: Cell::new(0.0),
            panel_h: Cell::new(0.0),
            sel_before: Cell::new(None),
            new_drag: Cell::new(false),
            text_editing: Cell::new(false),
            text_pos: Cell::new((0.0, 0.0)),
            text_buf: RefCell::new(String::new()),
            text_sess: Cell::new(0),
            text_preedit: RefCell::new(String::new()),
            text_cands: RefCell::new(Vec::new()),
            text_hl: Cell::new(0),
            text_anns: RefCell::new(Vec::new()),
            grab_req: Cell::new(0),
            focus_until: Cell::new(None),
            hue: Cell::new(0.0),
            sat: Cell::new(1.0),
            bright: Cell::new(1.0),
        }
    }

    fn show(&self, backend: &mut Box<dyn UiBackend>, path: &str) -> bool {
        let Some((rgba, w, h)) = load_png_rgba(path) else {
            ui_log(&format!("shot: 读图失败 {path}"));
            return false;
        };
        let scale = ui_scale();
        let (sw_pt, sh_pt) = screen_size();
        self.comp.set_screen_w(sw_pt as f32);
        self.comp.set_screen_h(sh_pt as f32);
        // MinimalSoftwareWindow 的尺寸不会跟着组件属性走，必须显式设置，
        // 否则命中测试仍按默认 800x600 算，按钮点不到。
        self.msw
            .window()
            .set_size(slint::LogicalSize::new(sw_pt as f32, sh_pt as f32));
        let mut pb = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(w, h);
        pb.make_mut_bytes().copy_from_slice(&rgba);
        self.comp.set_shot(slint::Image::from_rgba8(pb));
        *self.rgba.borrow_mut() = rgba;
        *self.work.borrow_mut() = self.rgba.borrow().clone();
        self.iw.set(w);
        self.ih.set(h);
        self.anns.borrow_mut().clear();
        self.undo_stack.borrow_mut().clear();
        *self.draft.borrow_mut() = None;
        self.tool.set(-1);
        self.comp.set_tool(-1);
        self.pal_open.set(false);
        self.custom_open.set(false);
        self.text_anns.borrow_mut().clear();
        self.text_editing.set(false);
        self.text_edit_idx.set(None);
        self.text_buf.borrow_mut().clear();
        self.comp.set_edit_on(false);
        self.comp.set_edit_text("".into());
        self.sync_sb();
        ui_log(&format!("shot: 冻结图 {w}x{h}，屏幕 {:?}", screen_size()));
        self.drag_start.set(None);
        self.sel.set(None);
        self.corner.set(0);
        self.radius_drag.set(false);
        self.size_edit.set(false);
        self.sel_ann.set(None);
        self.ann_drag.borrow_mut().take();
        self.comp.set_ann_sel_on(false);
        SHOT_EDIT_ACTIVE.store(false, std::sync::atomic::Ordering::Relaxed);
        self.comp.set_size_edit_on(false);
        self.ocr_on.set(false);
        self.ocr_waiting.set(false);
        self.comp.set_ocr_on(false);
        self.comp.set_ocr_waiting(false);
        self.ocr_png.borrow_mut().clear();
        self.ocr_text.borrow_mut().clear();
        *self.tip_cur.borrow_mut() = String::new();
        self.comp.set_tip_on(false);
        self.last.set(std::time::Instant::now());
        self.shown_at.set(std::time::Instant::now());
        self.comp.set_has_sel(false);
        self.comp.set_info_on(false);
        // 冻结图已读进内存，源文件（portal 落在图片目录里的临时图）删掉
        let _ = std::fs::remove_file(path);
        backend.configure(
            Self::WIN,
            0,
            0,
            (sw_pt as f32 * scale).round() as u32,
            (sh_pt as f32 * scale).round() as u32,
        );
        if !self.visible.get() {
            backend.set_mapped(Self::WIN, true);
            // 覆盖窗是 override-redirect，拿不到键盘：整个截图会话都由
            // 1×1 键盘捕获窗接管，回车确认 / Esc 取消 / 方向键微调才可用。
            backend.shot_key_window(true);
            let _ = self.comp.show();
        }
        self.msw.window().request_redraw();
        self.visible.set(true);
        true
    }

    fn hide(&self, backend: &mut Box<dyn UiBackend>) {
        backend.set_mapped(Self::WIN, false);
        let _ = self.comp.hide();
        self.visible.set(false);
        self.sel.set(None);
        self.drag_start.set(None);
        // 弹层状态不跨会话残留：否则下次打开截图会直接弹出颜色选择器
        self.pal_open.set(false);
        self.custom_open.set(false);
        if self.text_editing.get() {
            self.text_finish(false);
        }
        self.grab_req.set(-1);
        self.comp.set_palette_open(false);
        self.comp.set_custom_open(false);
        self.comp.set_has_sel(false);
        self.comp.set_info_on(false);
        self.radius_drag.set(false);
        self.size_edit.set(false);
        self.sel_ann.set(None);
        self.ann_drag.borrow_mut().take();
        self.comp.set_ann_sel_on(false);
        crate::ui::ui_hide();
        crate::capi::shot_text_end(self.text_sess.replace(0));
        self.text_preedit.borrow_mut().clear();
        self.text_cands.borrow_mut().clear();
        SHOT_EDIT_ACTIVE.store(false, std::sync::atomic::Ordering::Relaxed);
        backend.shot_key_window(false);
        self.comp.set_size_edit_on(false);
        self.ocr_on.set(false);
        self.ocr_waiting.set(false);
        self.comp.set_ocr_on(false);
        self.comp.set_ocr_waiting(false);
        self.ocr_png.borrow_mut().clear();
        self.ocr_text.borrow_mut().clear();
        *self.tip_cur.borrow_mut() = String::new();
        self.comp.set_tip_on(false);
        self.buf.borrow_mut().clear();
        self.rgba.borrow_mut().clear();
    }

    fn draw(&self, backend: &mut Box<dyn UiBackend>) {
        if !self.visible.get() {
            return;
        }
        let scale = ui_scale();
        // 取字面板模式下窗口已被缩成面板大小，渲染尺寸跟着走
        let (bw_pt, bh_pt) = if self.ocr_on.get() {
            (self.panel_w.get(), self.panel_h.get())
        } else {
            let (sw, sh) = screen_size();
            (sw as f32, sh as f32)
        };
        let (w, h) = (
            (bw_pt * scale).round() as u32,
            (bh_pt * scale).round() as u32,
        );
        if self.buf.borrow().len() != (w * h) as usize {
            *self.buf.borrow_mut() = vec![Argb::default(); (w * h) as usize];
        }
        let mut tb = self.buf.borrow_mut();
        let drew = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.msw.draw_if_needed(|r: &SoftwareRenderer| {
                let _ = r.render(&mut tb, w as usize);
            })
        }))
        .unwrap_or(false);
        // 只有内容真的变了才贴帧：全屏 1920×1200 每 tick 贴一次会把
        // X 连接彻底堵死，表现为拖框/画箭头要等两三秒才一次性出现。
        if drew || self.needs_paint.replace(false) {
            // 贴一次全屏 ≈10–30ms，再快也没意义：限到 ~30fps，超出的留到下一 tick。
            if self.blit_t.get().elapsed() < std::time::Duration::from_millis(30) {
                self.needs_paint.set(true);
            } else {
                backend.blit(Self::WIN, &tb, w, h);
                self.blit_t.set(std::time::Instant::now());
            }
        }
    }

    fn apply_sel(&self, x0: f32, y0: f32, x1: f32, y1: f32) {
        let (sw_pt, sh_pt) = screen_size();
        let x0 = x0.clamp(0.0, sw_pt as f32);
        let y0 = y0.clamp(0.0, sh_pt as f32);
        let x1 = x1.clamp(0.0, sw_pt as f32);
        let y1 = y1.clamp(0.0, sh_pt as f32);
        let (lx, ly) = (x0.min(x1), y0.min(y1));
        let (w, h) = ((x1 - x0).abs(), (y1 - y0).abs());
        self.comp.set_sel_x(lx);
        self.comp.set_sel_y(ly);
        self.comp.set_sel_w(w);
        self.comp.set_sel_h(h);
        self.comp.set_has_sel(true);
        let scale = ui_scale();
        self.comp.set_size_text(
            format!(
                "{} × {}",
                (w * scale).round() as i32,
                (h * scale).round() as i32
            )
            .into(),
        );
        self.sel.set(Some((lx, ly, w, h)));
        // 选区变了，工具条（一/二/三级）与左上信息条位置要跟着走
        self.sync_sb();
        self.sync_info();
    }

    fn idle(&self) -> std::time::Duration {
        self.last.get().elapsed()
    }

    fn uptime(&self) -> std::time::Duration {
        self.shown_at.get().elapsed()
    }

    fn dbg_due(&self) -> bool {
        if self.dbg_last.get().elapsed() < std::time::Duration::from_secs(2) {
            return false;
        }
        self.dbg_last.set(std::time::Instant::now());
        true
    }

    /// 方向键微调选区（macOS 覆盖窗也支持）
    fn nudge(&self, dx: f32, dy: f32) {
        if let Some((x, y, w, h)) = self.sel.get() {
            let (sw, sh) = screen_size();
            let nx = (x + dx).clamp(0.0, (sw as f32 - w).max(0.0));
            let ny = (y + dy).clamp(0.0, (sh as f32 - h).max(0.0));
            self.apply_sel(nx, ny, nx + w, ny + h);
            self.last.set(std::time::Instant::now());
        }
    }

    /// 文字工具的 rime 会话（懒创建）：用「衡」自己的输入法，所以能打中文；
    /// 独立会话，不碰宿主应用的输入状态。
    fn text_session(&self) -> u64 {
        let s = self.text_sess.get();
        if s != 0 {
            return s;
        }
        let s = crate::capi::shot_text_start();
        self.text_sess.set(s);
        s
    }

    /// 把「已提交文字 + 组合串」刷新到 Slint。
    /// 覆盖窗在这里扮演宿主文本框（macOS 是 NSTextView）：内联显示组合串，
    /// 候选交给标准候选窗，和 mac 的分工一致。
    fn sync_text_edit(&self) {
        let text = format!("{}{}", self.text_buf.borrow(), self.text_preedit.borrow());
        let scale = ui_scale();
        let size = self.font_size.get() as f32;
        // 底色块和落字用的包围盒同尺寸（text_box_dev），编辑时就是最终样子
        let w = text_width(size * scale, &text) / scale + 8.0;
        let h = text_line_height(size * scale) / scale + 8.0;
        let fill = self.text_fill.get();
        self.comp.set_edit_fill_on(fill.is_some());
        if let Some(f) = fill {
            self.comp
                .set_edit_fill_color(slint::Color::from_argb_u8(f[3], f[0], f[1], f[2]));
        }
        self.comp.set_edit_w(w);
        self.comp.set_edit_h(h);
        self.comp.set_edit_text(text.into());
    }

    /// 把标准候选窗定位到文字插入点（和普通打字同一个窗口/配色/交互）
    fn sync_text_candwin(&self) {
        let rid = crate::global::SESSIONS.rime_id(self.text_sess.get());
        let Some(rid) = rid else { return };
        if self.text_preedit.borrow().is_empty() {
            crate::ui::ui_hide();
            return;
        }
        let (x, y) = self.text_pos.get();
        let size = self.font_size.get() as f32;
        let scale = ui_scale();
        // 与外壳同一套约定：设备像素，y = 光标行底边，top = 光标行顶边
        let top = ((y - size) * scale).round() as i32;
        let bottom = (y * scale).round() as i32;
        let left = (x * scale).round() as i32;
        crate::ui::ui_sync_ex(rid, left, bottom, top);
    }

    /// 喂一个按键给文字会话
    fn text_feed(&self, keysym: i32, shift: bool) {
        let sess = self.text_session();
        if sess == 0 {
            return;
        }
        let snap = crate::capi::shot_text_feed(sess, keysym, i32::from(shift));
        if let Some(c) = snap.commit {
            self.text_buf.borrow_mut().push_str(&c);
        }
        *self.text_preedit.borrow_mut() = snap.preedit;
        *self.text_cands.borrow_mut() = snap.cands;
        self.text_hl.set(snap.hl);
        self.sync_text_edit();
        // 候选/预编辑交给标准候选窗（和普通打字同一个窗口、同一套配色与交互），
        // 组合串为空就把它收起来。
        self.sync_text_candwin();
    }

    fn text_begin(&self, x: f32, y: f32) {
        self.text_begin_at(x, y, None, "");
    }

    /// 进文字编辑。replacing = 双击重编辑已有的第几条（macOS beginTextEditing）
    fn text_begin_at(&self, x: f32, y: f32, replacing: Option<usize>, initial: &str) {
        if self.text_editing.get() {
            self.text_finish(true);
        }
        self.text_editing.set(true);
        self.text_edit_idx.set(replacing);
        self.text_pos.set((x, y));
        self.text_buf.borrow_mut().clear();
        self.text_buf.borrow_mut().push_str(initial);
        self.text_preedit.borrow_mut().clear();
        self.text_cands.borrow_mut().clear();
        self.text_hl.set(0);
        self.comp.set_edit_on(true);
        self.comp.set_edit_x(x);
        self.comp.set_edit_y(y);
        let size = self.font_size.get() as f32;
        self.comp.set_edit_size(size);
        let c = self.text_color.get();
        self.comp
            .set_edit_color(slint::Color::from_argb_u8(c[3], c[0], c[1], c[2]));
        self.sync_text_edit();
        // 建一个独立 rime 会话：中文由「衡」自己打
        self.text_session();
    }

    /// 双击已有文字：用它自己的样式重新进编辑（macOS editExistingText）
    fn text_edit_begin(&self, i: usize) -> bool {
        let Some((x, y, size, color, s, fill)) = self.text_anns.borrow().get(i).cloned() else {
            return false;
        };
        self.text_color.set(color);
        self.font_size.set(size as i32);
        // 填充也带回编辑态，否则二次编辑会莫名其妙丢掉底色
        self.text_fill.set(fill);
        self.sync_sb();
        // 和 macOS 一样：进编辑时先取消选中，避免选择框压着正在打字的文本
        self.ann_deselect();
        self.text_begin_at(x, y, Some(i), &s);
        true
    }

    fn text_backspace(&self) {
        self.text_buf.borrow_mut().pop();
        // 走同一套同步：底色块/预览宽度要跟着文字一起缩，不能只改文本
        self.sync_text_edit();
    }

    fn text_finish(&self, commit: bool) {
        self.text_editing.set(false);
        self.comp.set_edit_on(false);
        self.comp.set_edit_text("".into());
        // 组合串里剩下的东西直接丢掉（Esc 语义），会话用完即销
        crate::capi::shot_text_end(self.text_sess.replace(0));
        self.text_preedit.borrow_mut().clear();
        self.text_cands.borrow_mut().clear();
        self.text_hl.set(0);
        let existing = self.text_edit_idx.replace(None);
        if commit {
            let s = self.text_buf.borrow().clone();
            let (x, y) = self.text_pos.get();
            if !s.is_empty() {
                self.push_undo();
                let size = self.font_size.get() as f32;
                let color = self.text_color.get();
                let fill = self.text_fill.get();
                let idx = match existing {
                    Some(i) if i < self.text_anns.borrow().len() => {
                        // 二次编辑：坐标沿用原落笔点，只换内容/字号/颜色/填充
                        let mut texts = self.text_anns.borrow_mut();
                        texts[i].2 = size;
                        texts[i].3 = color;
                        texts[i].4 = s;
                        texts[i].5 = fill;
                        i
                    }
                    _ => {
                        let mut texts = self.text_anns.borrow_mut();
                        texts.push((x, y, size, color, s, fill));
                        texts.len() - 1
                    }
                };
                // 落字后选中它（macOS finishTextEditing 里 selectedIndex = 新下标）
                self.sel_ann.set(Some(SelItem::Text(idx)));
                self.repaint();
                self.sync_ann_sel();
            } else if let Some(i) = existing {
                // 把文字改空了 = 删掉这条（macOS 同款）
                if i < self.text_anns.borrow().len() {
                    self.push_undo();
                    self.text_anns.borrow_mut().remove(i);
                    self.ann_deselect();
                    self.repaint();
                }
            }
        }
        self.text_buf.borrow_mut().clear();
    }

    fn set_tool(&self, t: i32) {
        self.tool.set(t);
        self.comp.set_tool(t);
        self.pal_open.set(false);
        self.custom_open.set(false);
        self.sync_sb();
    }

    /// 二级工具条矩形（逻辑 px；宽度按工具取 macOS 的三种布局）
    fn sb_rect(&self) -> Option<(f32, f32, f32, f32)> {
        let tool = self.tool.get();
        if tool < 0 {
            return None;
        }
        let (bx, by, bw, _) = self.bar_rect()?;
        let w = match tool {
            0 | 4 => 340.0f32,
            3 => 190.0,
            _ => 176.0,
        };
        let (_, sh_pt) = screen_size();
        let bh = 34.0f32;
        // 默认往下弹（一级条下方 6px）；下方放不下才翻到上面
        let mut y = by + 36.0 + 6.0;
        if y + bh > sh_pt as f32 - 8.0 {
            y = by - bh - 6.0;
        }
        y = y.max(8.0).min(sh_pt as f32 - bh - 8.0);
        Some((bx + bw - w, y, w, bh))
    }

    /// 三级颜色板位置（宽度固定 190）
    fn palette_pos(&self) -> (f32, f32) {
        let (sx, sy, sw, _) = match self.sb_rect() {
            Some(v) => v,
            None => return (8.0, 8.0),
        };
        let w = 190.0f32;
        let h = self.palette_h();
        let mut x = sx + sw - 51.0 + 24.0 - w;
        // 默认从二级条下方弹出；下方放不下才往上
        let mut y = sy + 34.0 + 6.0;
        if y + h > screen_size().1 as f32 - 8.0 {
            y = sy - h - 6.0;
        }
        y = y.max(8.0);
        x = x.max(8.0);
        (x, y)
    }

    /// 颜色板行数：非填充 12 格（11 预设 + 彩虹）/ 填充 13 格（无 + 11 + 彩虹）
    fn palette_h(&self) -> f32 {
        let count = if self.pal_target.get() == 2 { 13 } else { 12 };
        let rows = ((count + 5) / 6) as f32;
        rows * 30.0 + 10.0
    }

    /// 自定义取色面板位置：贴颜色板（或二级条）右缘
    fn custom_pos(&self) -> (f32, f32) {
        let (w, h) = (216.0f32, 192.0f32);
        let (bx, by, bw, bh) = if self.pal_open.get() {
            let (px, py) = self.palette_pos();
            (px, py, 190.0f32, self.palette_h())
        } else {
            match self.sb_rect() {
                Some(v) => v,
                None => return (8.0, 8.0),
            }
        };
        let x = (bx + bw - w).max(8.0);
        let mut y = by + bh + 6.0;
        if y + h > screen_size().1 as f32 - 8.0 {
            y = by - h - 6.0;
        }
        (x, y.max(8.0))
    }

    /// 把二级/三级参数同步到 Slint
    fn sync_sb(&self) {
        if self.sb_rect().is_none() {
            self.comp.set_sb_w(0.0);
            self.comp.set_palette_open(false);
            // 没有工具时必须把自定义取色也收掉，否则下次打开截图会直接弹出来
            self.comp.set_custom_open(false);
            return;
        }
        let (x, y, w, _) = self.sb_rect().unwrap();
        self.comp.set_sb_x(x);
        self.comp.set_sb_y(y);
        self.comp.set_sb_w(w);
        self.comp
            .set_lw_ratio(((self.line_w.get() - 1.0) / 11.0).clamp(0.0, 1.0));
        self.comp
            .set_lw_text(format!("{}", self.line_w.get().round() as i32).into());
        self.comp
            .set_block_ratio(((self.block.get() - 1) as f32 / 9.0).clamp(0.0, 1.0));
        self.comp.set_block_text(format!("{}", self.block.get()).into());
        self.comp
            .set_font_ratio(((self.font_size.get() - 12) as f32 / 108.0).clamp(0.0, 1.0));
        self.comp
            .set_font_text(format!("{}", self.font_size.get()).into());
        self.comp.set_shape_kind(self.shape_kind.get());
        self.comp.set_shape_filled(self.shape_filled.get());
        self.comp.set_mosaic_blur(self.mosaic_blur.get());
        self.comp.set_mosaic_brush(self.mosaic_brush.get());
        let c = self.color.get();
        self.comp
            .set_pen_color(slint::Color::from_argb_u8(c[3], c[0], c[1], c[2]));
        let tc = self.text_color.get();
        self.comp
            .set_text_color(slint::Color::from_argb_u8(tc[3], tc[0], tc[1], tc[2]));
        let tf = self.text_fill.get();
        self.comp.set_text_fill_on(tf.is_some());
        if let Some(f) = tf {
            self.comp
                .set_text_fill_color(slint::Color::from_argb_u8(f[3], f[0], f[1], f[2]));
        }
        let open = self.pal_open.get();
        self.comp.set_palette_open(open);
        if open {
            let (px, py) = self.palette_pos();
            self.comp.set_pal_x(px);
            self.comp.set_pal_y(py);
            let target = self.pal_target.get();
            let mut colors: Vec<slint::Color> = Vec::new();
            if target == 2 {
                colors.push(slint::Color::from_argb_u8(0, 0, 0, 0));
            }
            for p in SHOT_PRESETS.iter() {
                colors.push(slint::Color::from_argb_u8(p[3], p[0], p[1], p[2]));
            }
            // 末位留给「彩虹」格（自定义取色）
            while colors.len() < 12 {
                colors.push(slint::Color::from_argb_u8(255, 255, 255, 255));
            }
            // 13 = 无 + 11 预设 + 彩虹
            let count = if target == 2 { 13 } else { 12 };
            self.comp.set_pal_count(count);
            self.comp
                .set_pal_colors(slint::ModelRc::new(slint::VecModel::from(colors)));
            self.comp.set_pal_first_none(target == 2);
            let cur = match target {
                0 => self.color.get(),
                1 => self.text_color.get(),
                _ => self.text_fill.get().unwrap_or([0, 0, 0, 0]),
            };
            let start = if target == 2 { 1usize } else { 0 };
            let mut sel = -1i32;
            for (i, p) in SHOT_PRESETS.iter().enumerate() {
                if p[0] == cur[0] && p[1] == cur[1] && p[2] == cur[2] {
                    sel = (i + start) as i32;
                }
            }
            if target == 2 && self.text_fill.get().is_none() {
                sel = 0;
            }
            self.comp.set_pal_sel(sel);
        }
        // 自定义取色面板
        let co = self.custom_open.get();
        self.comp.set_custom_open(co);
        if co {
            let (cx, cy) = self.custom_pos();
            self.comp.set_custom_x(cx);
            self.comp.set_custom_y(cy);
            let (h, s, v) = (self.hue.get(), self.sat.get(), self.bright.get());
            let (r, g, b) = (shot_hsv_to_rgb(h, 1.0, 1.0)[0], shot_hsv_to_rgb(h, 1.0, 1.0)[1], shot_hsv_to_rgb(h, 1.0, 1.0)[2]);
            self.comp
                .set_hue_color(slint::Color::from_argb_u8(255, r, g, b));
            self.comp.set_sv_sat(s);
            self.comp.set_sv_bright(v);
            self.comp.set_hue_ratio(h / 360.0);
            let cur = self.active_color();
            self.comp
                .set_chip_color(slint::Color::from_argb_u8(255, cur[0], cur[1], cur[2]));
            self.comp
                .set_hex_text(format!("#{:02X}{:02X}{:02X}", cur[0], cur[1], cur[2]).into());
        }
    }

    /// 当前正在编辑的颜色（按色板目标）
    fn active_color(&self) -> [u8; 4] {
        match self.pal_target.get() {
            0 => self.color.get(),
            1 => self.text_color.get(),
            _ => self.text_fill.get().unwrap_or(self.color.get()),
        }
    }

    fn set_active_color(&self, c: [u8; 4]) {
        match self.pal_target.get() {
            0 => self.color.set(c),
            1 => self.text_color.set(c),
            _ => self.text_fill.set(Some(c)),
        }
    }

    fn sb_click(&self, i: i32) {
        match i {
            0..=2 => self.shape_kind.set(i),
            3 => self.shape_filled.set(false),
            4 => self.shape_filled.set(true),
            10 => self.mosaic_blur.set(false),
            11 => self.mosaic_blur.set(true),
            12 => self.mosaic_brush.set(true),
            13 => self.mosaic_brush.set(false),
            20 => {
                self.pal_target.set(1);
                self.pal_open.set(true);
            }
            21 => {
                self.pal_target.set(2);
                self.pal_open.set(true);
            }
            30 | 31 => {
                self.pal_target.set(0);
                self.pal_open.set(true);
            }
            _ => {}
        }
        self.sync_sb();
    }

    fn sb_slider(&self, which: i32, ratio: f32) {
        let t = ratio.clamp(0.0, 1.0);
        match which {
            0 => self.line_w.set(1.0 + t * 11.0),
            1 => self.block.set(1 + (t * 9.0).round() as i32),
            _ => self.font_size.set(12 + (t * 108.0).round() as i32),
        }
        self.sync_sb();
    }

    fn custom_sv(&self, sat: f32, bright: f32) {
        self.sat.set(sat.clamp(0.0, 1.0));
        self.bright.set(bright.clamp(0.0, 1.0));
        let c = shot_hsv_to_rgb(self.hue.get(), self.sat.get(), self.bright.get());
        self.set_active_color(c);
        self.sync_sb();
    }

    fn custom_hue(&self, ratio: f32) {
        self.hue.set((ratio.clamp(0.0, 1.0) * 360.0).min(359.9));
        let c = shot_hsv_to_rgb(self.hue.get(), self.sat.get(), self.bright.get());
        self.set_active_color(c);
        self.sync_sb();
    }

    fn palette_pick(&self, i: i32) {
        let target = self.pal_target.get();
        let count = if target == 2 { 13 } else { 12 };
        if i == count - 1 {
            // 彩虹格：打开自定义取色，并从当前色同步 HSV
            let (h, s, v) = shot_rgb_to_hsv(self.active_color());
            self.hue.set(h);
            self.sat.set(s);
            self.bright.set(v);
            self.custom_open.set(true);
            self.sync_sb();
            return;
        }
        if target == 2 && i == 0 {
            self.text_fill.set(None);
        } else {
            let idx = if target == 2 { i - 1 } else { i };
            if idx >= 0 && (idx as usize) < SHOT_PRESETS.len() {
                let c = SHOT_PRESETS[idx as usize];
                match target {
                    0 => self.color.set(c),
                    1 => self.text_color.set(c),
                    _ => self.text_fill.set(Some(c)),
                }
            }
        }
        self.pal_open.set(false);
        self.custom_open.set(false);
        self.sync_sb();
    }

    /// 注释的可点选包围盒（设备 px，按线宽外扩，macOS annotationBounds 同款）
    fn ann_bounds_dev(a: &ShotAnn) -> (f32, f32, f32, f32) {
        let pad = (a.width.max(3.0)) / 2.0 + 3.0;
        if a.pts.len() < 2 {
            return (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        }
        let (x0, y0) = a.pts[0];
        let (x1, y1) = a.pts[1];
        (
            x0.min(x1) - pad,
            y0.min(y1) - pad,
            x0.max(x1) + pad,
            y0.max(y1) + pad,
        )
    }

    /// 文字注释的包围盒（设备 px）。存的 (x, y) 是点击落笔点，文字画在它上方
    /// 一个字号的位置，外扩 4 点留出命中余量（macOS textBox 同款）。
    fn text_box_dev(x: f32, y: f32, size: f32, s: &str) -> (f32, f32, f32, f32) {
        let scale = ui_scale();
        let pad = 4.0 * scale;
        let left = x * scale - pad;
        let top = (y - size) * scale - pad;
        let w = text_width(size * scale, s);
        // 纵向用真实行高，上下各留 pad → 文字在框里居中（对齐 macOS textBox）。
        let h = text_line_height(size * scale) + pad * 2.0;
        (left, top, left + w + pad * 2.0, top + h)
    }

    fn text_bounds_dev(t: &ShotText) -> (f32, f32, f32, f32) {
        Self::text_box_dev(t.0, t.1, t.2, &t.4)
    }

    /// 这条注释能不能被点选（画笔、马赛克涂抹是连续落笔，选中会挡住继续画）
    fn ann_selectable(a: &ShotAnn) -> bool {
        match a.tool {
            0 => true,                          // 形状（矩形/圆/线）
            1 => true,                          // 箭头
            4 => !a.brush_mode,                 // 马赛克：只有框选能选
            _ => false,                         // 画笔 / 文字（文字走 text_anns）
        }
    }

    /// 点到某条注释上？后画的优先（macOS annotationHit 同款）。
    /// 文字是在图形之后烘焙的，所以先查文字。
    fn ann_hit(&self, x: f32, y: f32) -> Option<SelItem> {
        let scale = ui_scale();
        let (px, py) = (x * scale, y * scale);
        {
            let texts = self.text_anns.borrow();
            for (i, t) in texts.iter().enumerate().rev() {
                let (l, tp, r, b) = Self::text_bounds_dev(t);
                if px >= l && px <= r && py >= tp && py <= b {
                    return Some(SelItem::Text(i));
                }
            }
        }
        let anns = self.anns.borrow();
        for (i, a) in anns.iter().enumerate().rev() {
            if !Self::ann_selectable(a) {
                continue;
            }
            // 线 / 箭头按「到线段的距离」判定，其余按包围盒
            let is_line = a.tool == 1 || (a.tool == 0 && a.shape == 2);
            if is_line {
                if a.pts.len() < 2 {
                    continue;
                }
                let ((ax, ay), (bx, by)) = (a.pts[0], a.pts[1]);
                let (dx, dy) = (bx - ax, by - ay);
                let len2 = dx * dx + dy * dy;
                let t = if len2 > 0.0001 {
                    (((px - ax) * dx + (py - ay) * dy) / len2).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let (cx, cy) = (ax + t * dx, ay + t * dy);
                let d = ((px - cx).powi(2) + (py - cy).powi(2)).sqrt();
                if d <= (6.0 * scale).max(a.width) {
                    return Some(SelItem::Ann(i));
                }
            } else {
                let (l, t, r, b) = Self::ann_bounds_dev(a);
                if px >= l && px <= r && py >= t && py <= b {
                    return Some(SelItem::Ann(i));
                }
            }
        }
        None
    }

    /// 选中并开始拖动（macOS beginAnnotationDrag）
    fn ann_sel_begin(&self, sel: SelItem, x: f32, y: f32) {
        self.sel_ann.set(Some(sel));
        let pts = match sel {
            SelItem::Ann(i) => self
                .anns
                .borrow()
                .get(i)
                .map(|a| a.pts.clone())
                .unwrap_or_default(),
            SelItem::Text(i) => self
                .text_anns
                .borrow()
                .get(i)
                .map(|t| vec![(t.0, t.1)])
                .unwrap_or_default(),
        };
        *self.ann_drag.borrow_mut() = Some((sel, (x, y), pts));
        self.ann_moved.set(false);
        self.sync_ann_sel();
        self.msw.window().request_redraw();
    }

    /// 拖动中：把按下点到现在点的位移加到原始点集上
    fn ann_drag_to(&self, x: f32, y: f32) {
        let Some((sel, (sx, sy), origin)) = self.ann_drag.borrow().clone() else {
            return;
        };
        let scale = ui_scale();
        let (dx, dy) = ((x - sx) * scale, (y - sy) * scale);
        // 真的动了才记一步撤销，避免「点一下」也占一格（macOS 同款阈值）
        if !self.ann_moved.get() {
            if dx.abs() + dy.abs() <= 1.0 {
                return;
            }
            self.push_undo();
            self.ann_moved.set(true);
        }
        match sel {
            SelItem::Ann(i) => {
                let mut anns = self.anns.borrow_mut();
                let Some(a) = anns.get_mut(i) else { return };
                for (p, o) in a.pts.iter_mut().zip(origin.iter()) {
                    *p = (o.0 + dx, o.1 + dy);
                }
            }
            SelItem::Text(i) => {
                let Some(o) = origin.first().copied() else { return };
                let mut texts = self.text_anns.borrow_mut();
                let Some(t) = texts.get_mut(i) else { return };
                // 文字存的是逻辑 px，直接用逻辑位移
                t.0 = o.0 + (x - sx);
                t.1 = o.1 + (y - sy);
            }
        }
        if self.draft_t.get().elapsed() < std::time::Duration::from_millis(33) {
            return;
        }
        self.repaint();
        self.sync_ann_sel();
    }

    fn ann_drag_end(&self) {
        if self.ann_drag.borrow_mut().take().is_some() {
            // 只是点了一下（没移动）：不重绘整张图
            if self.ann_moved.replace(false) {
                self.repaint();
            }
            self.sync_ann_sel();
        }
    }

    fn ann_deselect(&self) {
        if self.sel_ann.replace(None).is_some() {
            self.sync_ann_sel();
            self.msw.window().request_redraw();
        }
    }

    /// 删除选中的注释（macOS ⌫/⌦）
    fn ann_delete_selected(&self) {
        let Some(sel) = self.sel_ann.get() else { return };
        match sel {
            SelItem::Ann(i) => {
                if i >= self.anns.borrow().len() {
                    self.ann_deselect();
                    return;
                }
                self.push_undo();
                self.anns.borrow_mut().remove(i);
            }
            SelItem::Text(i) => {
                if i >= self.text_anns.borrow().len() {
                    self.ann_deselect();
                    return;
                }
                self.push_undo();
                self.text_anns.borrow_mut().remove(i);
            }
        }
        self.ann_deselect();
        self.repaint();
    }

    /// 方向键微调选中的注释
    fn ann_nudge(&self, dx: f32, dy: f32) {
        let Some(sel) = self.sel_ann.get() else { return };
        // 下标可能因撤销/删除而过期：先确认还在，避免压进一条什么都不改的撤销
        let alive = match sel {
            SelItem::Ann(i) => self.anns.borrow().get(i).is_some(),
            SelItem::Text(i) => self.text_anns.borrow().get(i).is_some(),
        };
        if !alive {
            self.ann_deselect();
            return;
        }
        let scale = ui_scale();
        self.push_undo();
        match sel {
            SelItem::Ann(i) => {
                let mut anns = self.anns.borrow_mut();
                let Some(a) = anns.get_mut(i) else { return };
                for p in a.pts.iter_mut() {
                    *p = (p.0 + dx * scale, p.1 + dy * scale);
                }
            }
            SelItem::Text(i) => {
                let mut texts = self.text_anns.borrow_mut();
                let Some(t) = texts.get_mut(i) else { return };
                t.0 += dx;
                t.1 += dy;
            }
        }
        self.repaint();
        self.sync_ann_sel();
    }

    /// 把选中框（蓝色虚线框）的几何推给 Slint（逻辑 px）
    fn sync_ann_sel(&self) {
        let Some(sel) = self.sel_ann.get() else {
            self.comp.set_ann_sel_on(false);
            return;
        };
        let scale = ui_scale();
        let bounds = match sel {
            SelItem::Ann(i) => self.anns.borrow().get(i).map(Self::ann_bounds_dev),
            SelItem::Text(i) => self
                .text_anns
                .borrow()
                .get(i)
                .map(Self::text_bounds_dev),
        };
        match bounds {
            Some((l, t, r, b)) => {
                self.comp.set_ann_sel_x(l / scale - 3.0);
                self.comp.set_ann_sel_y(t / scale - 3.0);
                self.comp.set_ann_sel_w((r - l) / scale + 6.0);
                self.comp.set_ann_sel_h((b - t) / scale + 6.0);
                self.comp.set_ann_sel_on(true);
            }
            None => self.comp.set_ann_sel_on(false),
        }
    }

    /// 改注释前压快照（macOS pushUndo：图形和文字一起存，撤销才能跨类型）
    fn push_undo(&self) {
        let snap = (self.anns.borrow().clone(), self.text_anns.borrow().clone());
        let mut st = self.undo_stack.borrow_mut();
        st.push(snap);
        if st.len() > 40 {
            st.remove(0);
        }
    }

    /// 撤销一步：恢复上一份快照（macOS undo：选中清空并重绘）
    fn undo(&self) {
        let Some((anns, texts)) = self.undo_stack.borrow_mut().pop() else {
            return;
        };
        *self.anns.borrow_mut() = anns;
        *self.text_anns.borrow_mut() = texts;
        // 撤销后选中下标可能越界
        self.ann_deselect();
        self.repaint();
    }

    /// 重画：底图 + 已提交注释 + 草稿 → 覆盖窗显示（确认时也从这里裁剪）
    fn repaint(&self) {
        let w = self.iw.get();
        let h = self.ih.get();
        if w == 0 || h == 0 {
            return;
        }
        let base = self.rgba.borrow();
        let mut work = base.clone();
        for a in self.anns.borrow().iter() {
            draw_ann(&mut work, &base, w, h, a);
        }
        if let Some(a) = self.draft.borrow().as_ref() {
            draw_ann(&mut work, &base, w, h, a);
        }
        // 文字注释（已提交）：按逻辑 px 存的，这里换到设备像素再烘焙
        let scale = ui_scale();
        let texts: Vec<ShotText> = self.text_anns.borrow().iter().cloned().collect();
        for (tx, ty, size, color, s, fill) in texts {
            let (l, t, r, b) = Self::text_box_dev(tx, ty, size, &s);
            // 有底色就先铺一块圆角底（macOS 先画 fillColor 再落字）
            if let Some(f) = fill {
                ann_fill_round_rect(&mut work, w, h, l, t, r, b, 2.0 * scale, f);
            }
            // 存的 (tx, ty) 是点击点；预览时文字画在点击点「上方」一个字号，
            // 这里按同样的顶边落字，提交前后位置才不会跳。
            bake_text(
                &mut work,
                w,
                h,
                tx * scale,
                (ty - size) * scale,
                size * scale,
                color,
                &s,
            );
        }
        *self.work.borrow_mut() = work.clone();
        let mut pb = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(w, h);
        pb.make_mut_bytes().copy_from_slice(&work);
        self.comp.set_shot(slint::Image::from_rgba8(pb));
        self.needs_paint.set(true);
        self.draft_t.set(std::time::Instant::now());
        self.last.set(std::time::Instant::now());
    }

    /// 一级工具条的矩形（逻辑 px，与 Slint 里的布局一致）
    fn bar_rect(&self) -> Option<(f32, f32, f32, f32)> {
        let (sx, sy, sw, sh) = self.sel.get()?;
        let (_, sh_pt) = screen_size();
        let (w, h) = (356.0f32, 36.0f32);
        let y = if sy + sh + 46.0 > sh_pt as f32 - 8.0 {
            sy + sh - 44.0
        } else {
            sy + sh + 10.0
        };
        Some((sx + sw - w, y, w, h))
    }

    /// 左上信息条的矩形（逻辑 px，与 Slint 里的布局一致）
    fn info_rect(&self) -> Option<(f32, f32, f32, f32)> {
        let (sx, sy, sw, sh) = self.sel.get()?;
        // macOS 只有选区够大才显示信息条
        if sw <= 4.0 || sh <= 4.0 {
            return None;
        }
        let (sw_pt, _) = screen_size();
        let (w, h) = (228.0f32, 30.0f32);
        let x = sx.max(8.0).min((sw_pt as f32 - w - 8.0).max(8.0));
        // 默认在选区上方（框外），上面放不下才落回选区内部顶端
        let y = if sy - h - 8.0 >= 8.0 {
            sy - h - 8.0
        } else {
            sy + 8.0
        };
        Some((x, y, w, h))
    }

    /// 信息条里的圆角滑杆（macOS infoSliderRect：76 宽、20 高，右缘留 26 给数值）
    fn info_slider_rect(&self) -> Option<(f32, f32, f32, f32)> {
        let (bx, by, bw, _) = self.info_rect()?;
        Some((bx + bw - 8.0 - 26.0 - 76.0 - 6.0, by + 5.0, 76.0, 20.0))
    }

    fn sync_info(&self) {
        match self.info_rect() {
            Some((x, y, _, _)) => {
                self.comp.set_info_on(true);
                self.comp.set_ib_x(x);
                self.comp.set_ib_y(y);
            }
            None => self.comp.set_info_on(false),
        }
        self.comp.set_corner(self.corner.get());
        self.comp
            .set_corner_text(format!("{}", self.corner.get()).into());
    }

    fn apply_radius(&self, x: f32) {
        let Some((sx, _, sw, _)) = self.info_slider_rect() else {
            return;
        };
        let t = ((x - sx) / sw).clamp(0.0, 1.0);
        self.apply_radius_ratio(t);
    }

    fn apply_radius_ratio(&self, t: f32) {
        let t = t.clamp(0.0, 1.0);
        self.corner.set((t * 100.0).round() as i32);
        self.sync_info();
        self.msw.window().request_redraw();
    }

    /// 尺寸编辑浮条的矩形（macOS sizeEditorRect：默认在信息条上方，放不下落到下方）
    fn se_rect(&self) -> Option<(f32, f32, f32, f32)> {
        let (ix, iy, _, _) = self.info_rect()?;
        let (sw_pt, _) = screen_size();
        let (w, h) = (246.0f32, 34.0f32);
        let x = ix.max(8.0).min((sw_pt as f32 - w - 8.0).max(8.0));
        let y = if iy - h - 6.0 >= 8.0 {
            iy - h - 6.0
        } else {
            iy + 30.0 + 6.0
        };
        Some((x, y, w, h))
    }

    fn sync_size_edit(&self) {
        let on = self.size_edit.get() && self.se_rect().is_some();
        self.comp.set_size_edit_on(on);
        if let Some((x, y, _, _)) = self.se_rect() {
            self.comp.set_se_x(x);
            self.comp.set_se_y(y);
        }
        self.comp
            .set_se_w_text(self.size_w.borrow().clone().into());
        self.comp
            .set_se_h_text(self.size_h.borrow().clone().into());
        self.comp.set_se_field(self.size_field.get());
        // 光标位置：当前格中心 + 半段文字宽（12px 数字约 6.8px 宽）
        let field_x = if self.size_field.get() == 0 { 30.0 } else { 110.0 };
        let text = if self.size_field.get() == 0 {
            self.size_w.borrow().clone()
        } else {
            self.size_h.borrow().clone()
        };
        let cx = (field_x + 25.0 + text.chars().count() as f32 * 6.8 * 0.5)
            .clamp(field_x + 4.0, field_x + 46.0);
        self.comp.set_se_caret_x(cx);
        self.comp.set_se_caret_on(self.caret_on.get());
    }

    /// 光标闪烁：UI 循环里每 500ms 翻一次
    fn caret_tick(&self) {
        if !self.size_edit.get() {
            return;
        }
        if self.caret_t.get().elapsed() < std::time::Duration::from_millis(500) {
            return;
        }
        self.caret_t.set(std::time::Instant::now());
        self.caret_on.set(!self.caret_on.get());
        self.comp.set_se_caret_on(self.caret_on.get());
        self.msw.window().request_redraw();
    }

    /// 点左上信息条的「宽 × 高」：在信息条上方弹出输入条（macOS 同款），
    /// 键盘由覆盖窗自己抓，不弹独立窗口、不会打断截取状态。
    fn size_edit_begin(&self) {
        let Some((_, _, w, h)) = self.sel.get() else {
            return;
        };
        let scale = ui_scale();
        *self.size_w.borrow_mut() = format!("{}", (w * scale).round() as i32);
        *self.size_h.borrow_mut() = format!("{}", (h * scale).round() as i32);
        self.size_field.set(0);
        self.caret_on.set(true);
        self.caret_t.set(std::time::Instant::now());
        self.size_edit.set(true);
        SHOT_EDIT_ACTIVE.store(true, std::sync::atomic::Ordering::Relaxed);
        ui_log("shot: 尺寸输入条打开");
        // 覆盖窗拿不到物理按键：临时开一个 1×1 普通窗口接管键盘
        send_cmd(UiCmd::ShotKeyboard(true));
        self.sync_size_edit();
        self.last.set(std::time::Instant::now());
        self.msw.window().request_redraw();
    }

    fn size_edit_close(&self) {
        if !self.size_edit.replace(false) {
            return;
        }
        SHOT_EDIT_ACTIVE.store(false, std::sync::atomic::Ordering::Relaxed);
        self.comp.set_size_edit_on(false);
        self.msw.window().request_redraw();
    }

    fn size_edit_apply(&self) {
        let w: f32 = self.size_w.borrow().trim().parse().unwrap_or(0.0);
        let h: f32 = self.size_h.borrow().trim().parse().unwrap_or(0.0);
        if w <= 0.0 || h <= 0.0 {
            return; // 非法值：确认时什么都不做（macOS 同款）
        }
        self.apply_size(w, h);
        self.size_edit_close();
    }

    /// 输入条的按键：只吃数字 / 退格 / Tab / 回车 / Esc，其它忽略。
    /// 数字按 X 固定 keycode 换算（主键盘 10..=19 → 1..9,0；小键盘 79..=87/90），
    /// 不依赖 GetKeyboardMapping —— 覆盖窗拿不到焦点，查表路径实测不可靠。
    fn size_edit_key(&self, key: u8, ch: Option<char>) {
        // 数字一律按实际 keysym 换算（key_char 已处理主键盘/小键盘，
        // 小键盘的 keycode 是按网格排的，硬编码会错位）
        // 小键盘 keycode 是按网格排的（79=KP7 … 87=KP1），
        // keysym 又会随 NumLock 变成 KP_End 之类，所以这里按 keycode 直取。
        let kp = match key {
            79 => Some('7'),
            80 => Some('8'),
            81 => Some('9'),
            83 => Some('4'),
            84 => Some('5'),
            85 => Some('6'),
            87 => Some('1'),
            88 => Some('2'),
            89 => Some('3'),
            90 => Some('0'),
            _ => None,
        };
        let code = match key {
            22 => -1,
            36 | 76 | 104 => -2,
            9 => -3,
            23 => -4,
            _ => kp
                .or(ch.filter(|c| c.is_ascii_digit()))
                .map(|c| c as i32)
                .unwrap_or(-9),
        };
        ui_log(&format!("shot: 键 key={key} ch={ch:?} code={code}"));
        self.size_edit_feed(code);
    }

    /// 统一的输入处理：外壳转来的按键与 X 抓到的按键都走这里
    /// （-1 退格 / -2 回车 / -3 Esc / -4 Tab / 其它 = 字符）
    fn size_edit_feed(&self, code: i32) {
        if !self.size_edit.get() {
            return;
        }
        ui_log(&format!("shot: 尺寸输入 code={code}"));
        self.caret_on.set(true);
        self.caret_t.set(std::time::Instant::now());
        match code {
            -1 => {
                let mut b = if self.size_field.get() == 0 {
                    self.size_w.borrow_mut()
                } else {
                    self.size_h.borrow_mut()
                };
                b.pop();
            }
            -2 => {
                self.size_edit_apply();
                return;
            }
            -3 => {
                self.size_edit_close();
                return;
            }
            -4 => self.size_field.set(1 - self.size_field.get()),
            _ => {
                if let Some(c) = char::from_u32(code as u32) {
                    if c.is_ascii_digit() {
                        let mut b = if self.size_field.get() == 0 {
                            self.size_w.borrow_mut()
                        } else {
                            self.size_h.borrow_mut()
                        };
                        if b.len() < 5 {
                            b.push(c);
                        }
                    }
                }
            }
        }
        self.last.set(std::time::Instant::now());
        self.sync_size_edit();
        self.msw.window().request_redraw();
    }

    /// 按左上角为锚点改选区尺寸（macOS applySizeEditor 同款），参数是设备像素
    fn apply_size(&self, dw: f32, dh: f32) {
        let Some((sx, sy, _, _)) = self.sel.get() else {
            return;
        };
        if dw <= 0.0 || dh <= 0.0 {
            return;
        }
        let scale = ui_scale();
        let (sw_pt, sh_pt) = screen_size();
        let w = (dw / scale)
            .round()
            .min(sw_pt as f32 - sx)
            .max(8.0);
        let h = (dh / scale)
            .round()
            .min(sh_pt as f32 - sy)
            .max(8.0);
        self.apply_sel(sx, sy, sx + w, sy + h);
        self.last.set(std::time::Instant::now());
    }

    /// 点击落在工具条 / 颜色板上：交给 Slint 的按钮处理，绝不能当成「新建/拖动选区」
    fn in_bar(&self, x: f32, y: f32) -> bool {
        let inside = |r: (f32, f32, f32, f32)| {
            x >= r.0 - 2.0 && x <= r.0 + r.2 + 2.0 && y >= r.1 - 2.0 && y <= r.1 + r.3 + 2.0
        };
        if self.info_rect().map(inside).unwrap_or(false) {
            return true;
        }
        if self.size_edit.get() && self.se_rect().map(inside).unwrap_or(false) {
            return true;
        }
        if self.bar_rect().map(inside).unwrap_or(false) {
            return true;
        }
        if self.sb_rect().map(inside).unwrap_or(false) {
            return true;
        }
        if self.pal_open.get() {
            let (px, py) = self.palette_pos();
            if inside((px, py, 190.0, self.palette_h())) {
                return true;
            }
        }
        if self.custom_open.get() {
            let (cx, cy) = self.custom_pos();
            if inside((cx, cy, 216.0, 192.0)) {
                return true;
            }
        }
        false
    }

    /// 鼠标下是哪个工具按钮？（逻辑 px）返回文案 + 按钮矩形（macOS updateTip 同款）
    fn tip_at(&self, x: f32, y: f32) -> Option<(&'static str, (f32, f32, f32, f32))> {
        let hit = |r: (f32, f32, f32, f32)| {
            x >= r.0 - 2.0 && x <= r.0 + r.2 + 2.0 && y >= r.1 - 2.0 && y <= r.1 + r.3 + 2.0
        };
        // 弹层挡住的区域不要再透出下面的工具提示
        if self.pal_open.get() {
            let (px, py) = self.palette_pos();
            if hit((px, py, 190.0, self.palette_h())) {
                return None;
            }
        }
        if self.custom_open.get() {
            let (cx, cy) = self.custom_pos();
            if hit((cx, cy, 216.0, 192.0)) {
                return None;
            }
        }
        // 一级条：5 个工具 + 5 个动作
        if let Some((bx, by, _, _)) = self.bar_rect() {
            const TOOLS: [&str; 5] = ["形状", "箭头", "画笔", "文字", "马赛克"];
            for (i, name) in TOOLS.iter().enumerate() {
                let r = (bx + 7.0 + i as f32 * 34.0, by + 4.0, 28.0, 28.0);
                if hit(r) {
                    return Some((name, r));
                }
            }
            const ACTIONS: [&str; 5] = ["撤销", "提取文字", "取消 Esc", "保存到文件夹", "完成 ⏎"];
            for (i, name) in ACTIONS.iter().enumerate() {
                let r = (bx + 185.0 + i as f32 * 34.0, by + 4.0, 28.0, 28.0);
                if hit(r) {
                    return Some((name, r));
                }
            }
        }
        // 二级条：按当前工具各自的按钮/滑杆
        let Some((sx, sy, sw, _)) = self.sb_rect() else {
            return None;
        };
        let tool = self.tool.get();
        let mut items: Vec<(&'static str, (f32, f32, f32, f32))> = Vec::new();
        match tool {
            0 => {
                items.push(("矩形", (sx + 7.0, sy + 4.0, 26.0, 26.0)));
                items.push(("圆形", (sx + 39.0, sy + 4.0, 26.0, 26.0)));
                items.push(("画线", (sx + 71.0, sy + 4.0, 26.0, 26.0)));
                items.push(("外框", (sx + 110.0, sy + 4.0, 28.0, 26.0)));
                items.push(("粗细", (sx + 144.0, sy + 7.0, 76.0, 20.0)));
                items.push(("填充", (sx + 258.0, sy + 4.0, 28.0, 26.0)));
            }
            1 | 2 => {
                items.push(("粗细", (sx + 7.0, sy + 7.0, 76.0, 20.0)));
            }
            3 => {
                items.push(("字色", (sx + 7.0, sy + 3.0, 28.0, 28.0)));
                items.push(("填充", (sx + 41.0, sy + 3.0, 28.0, 28.0)));
                items.push(("字号", (sx + 75.0, sy + 7.0, 76.0, 20.0)));
            }
            4 => {
                items.push(("马赛克", (sx + 7.0, sy + 5.0, 48.0, 24.0)));
                items.push(("模糊", (sx + 57.0, sy + 5.0, 48.0, 24.0)));
                items.push(("涂抹", (sx + 112.0, sy + 5.0, 48.0, 24.0)));
                items.push(("框选", (sx + 162.0, sy + 5.0, 48.0, 24.0)));
                let name = if self.mosaic_blur.get() {
                    "模糊半径"
                } else {
                    "像素大小"
                };
                items.push((name, (sx + 218.0, sy + 7.0, 76.0, 20.0)));
            }
            _ => {}
        }
        if tool != 3 && tool != 4 {
            items.push(("颜色", (sx + sw - 51.0, sy + 5.0, 24.0, 24.0)));
            items.push(("更多颜色", (sx + sw - 25.0, sy + 3.0, 21.0, 28.0)));
        }
        for (name, r) in items {
            if hit(r) {
                return Some((name, r));
            }
        }
        None
    }

    /// 推悬浮提示给 Slint。相同文案不重复写，避免鼠标移动时每帧重绘。
    fn set_tip(&self, tip: Option<(&'static str, (f32, f32, f32, f32))>) {
        let cur = self.tip_cur.borrow().clone();
        match tip {
            Some((text, (ax, ay, aw, ah))) => {
                if cur == text {
                    return;
                }
                let scale = ui_scale();
                let (sw_pt, _) = screen_size();
                let w = text_width(11.0 * scale, text) / scale + 14.0;
                let h = text_line_height(11.0 * scale) / scale + 8.0;
                // 贴在按钮上方；上方放不下就落到下方（macOS drawTip 同款）
                let x = (ax + aw * 0.5 - w * 0.5).clamp(4.0, (sw_pt as f32 - w - 4.0).max(4.0));
                let mut y = ay - h - 10.0;
                if y < 4.0 {
                    y = ay + ah + 10.0;
                }
                self.comp.set_tip_text(text.into());
                self.comp.set_tip_x(x);
                self.comp.set_tip_y(y);
                self.comp.set_tip_w(w);
                self.comp.set_tip_h(h);
                self.comp.set_tip_on(true);
                *self.tip_cur.borrow_mut() = text.to_string();
                self.msw.window().request_redraw();
            }
            None => {
                if !cur.is_empty() {
                    *self.tip_cur.borrow_mut() = String::new();
                    self.comp.set_tip_on(false);
                    self.msw.window().request_redraw();
                }
            }
        }
    }

    /// 每次指针移动（不按键也算）时更新悬浮提示
    fn hover(&self, x: f32, y: f32) {
        // 拖动选区 / 画注释 / 编辑文字 / 改尺寸时不要冒提示
        if !self.visible.get()
            || self.ocr_on.get()
            || self.text_editing.get()
            || self.size_edit.get()
            || self.radius_drag.get()
            || self.mode.get() != 0
            || self.draft.borrow().is_some()
            || self.ann_drag.borrow().is_some()
        {
            self.set_tip(None);
            return;
        }
        self.set_tip(self.tip_at(x, y));
    }

    fn pointer_down(&self, x: f32, y: f32) {
        self.set_tip(None);
        self.last.set(std::time::Instant::now());
        // 双击判定：350ms 内、同一处（6 逻辑 px）按第二下。Slint 的指针事件
        // 不带 clickCount，只能自己记（macOS event.clickCount 同款用途）。
        let now = std::time::Instant::now();
        let (lt, lx, ly) = self.last_click.get();
        let dbl = now.duration_since(lt) < std::time::Duration::from_millis(350)
            && (x - lx).abs() < 6.0
            && (y - ly).abs() < 6.0;
        self.last_click.set((now, x, y));
        // 取字面板期间：选区/工具条都已收起，只让面板自己的按钮响应
        if self.ocr_on.get() {
            return;
        }
        // 文字编辑中点到别处：这一下只用来「落地」（macOS mouseDown 同款），
        // 不再当落笔，否则会一边编辑一边画。
        if self.text_editing.get() {
            // 点别处 = 落字并继续处理这一下（候选窗的点击由它自己处理）
            self.text_finish(true);
            return;
        }
        // 尺寸编辑浮条优先：点外面只收起输入条（macOS 同款，不落笔）
        if self.size_edit.get() {
            if let Some((ex, ey, ew, eh)) = self.se_rect() {
                if x >= ex && x <= ex + ew && y >= ey && y <= ey + eh {
                    if x >= ex + 194.0 && x <= ex + 238.0 && y >= ey + 6.0 && y <= ey + 28.0 {
                        self.size_edit_apply();
                    } else if x >= ex + 30.0 && x < ex + 80.0 {
                        self.size_field.set(0);
                        self.sync_size_edit();
                    } else if x >= ex + 110.0 && x < ex + 160.0 {
                        self.size_field.set(1);
                        self.sync_size_edit();
                    }
                    return;
                }
            }
            self.size_edit_close();
            return;
        }
        // 自定义取色 > 颜色板：点外面只关闭弹层，不落笔（对齐 macOS）
        if self.custom_open.get() {
            let (cx, cy) = self.custom_pos();
            let inside = x >= cx - 2.0 && x <= cx + 218.0 && y >= cy - 2.0 && y <= cy + 194.0;
            if !inside {
                self.custom_open.set(false);
                self.sync_sb();
            }
            return;
        }
        if self.pal_open.get() {
            let (px, py) = self.palette_pos();
            let inside =
                x >= px - 2.0 && x <= px + 192.0 && y >= py - 2.0 && y <= py + self.palette_h() + 2.0;
            if !inside {
                self.pal_open.set(false);
                self.sync_sb();
            }
            return;
        }
        // 左上信息条：拖圆角滑杆 / 点「宽 × 高」改尺寸
        if let Some((bx, by, bw, bh)) = self.info_rect() {
            if x >= bx - 2.0 && x <= bx + bw + 2.0 && y >= by - 2.0 && y <= by + bh + 2.0 {
                if let Some((sx_, sy_, sw_, sh_)) = self.info_slider_rect() {
                    if x >= sx_ - 2.0
                        && x <= sx_ + sw_ + 2.0
                        && y >= sy_ - 4.0
                        && y <= sy_ + sh_ + 4.0
                    {
                        self.radius_drag.set(true);
                        self.apply_radius(x);
                        return;
                    }
                }
                // 左侧 108px 是「宽 × 高」文字区
                if x <= bx + 108.0 {
                    self.size_edit_begin();
                }
                return;
            }
        }
        if self.in_bar(x, y) {
            return;
        }
        // 点中已有注释：选中并可拖动（对齐 macOS）。画笔 / 马赛克涂抹是连续落笔，
        // 不参与选中，否则在已有图形上就画不下去。文字双击进二次编辑，
        // 所以这一步必须排在「文字工具新建」之前（macOS mouseDown 同序）。
        let tool_now = self.tool.get();
        let freehand = tool_now == 2 || (tool_now == 4 && self.mosaic_brush.get());
        if !freehand {
            if let Some(hit) = self.ann_hit(x, y) {
                if dbl {
                    if let SelItem::Text(i) = hit {
                        if self.text_edit_begin(i) {
                            return;
                        }
                    }
                }
                self.ann_sel_begin(hit, x, y);
                return;
            }
            // 点空白：取消选中，继续走落笔 / 新建选区
            if self.sel_ann.get().is_some() {
                self.ann_deselect();
            }
        }
        // 文字工具：就地进入编辑（macOS 同款：在点击处出现插入符，直接打字，
        // 回车落字、Esc 放弃）。键盘由 1×1 键盘捕获窗接管，不弹任何外部窗口。
        if self.tool.get() == 3 {
            if let Some((sx, sy, sw, sh)) = self.sel.get() {
                if x > sx && x < sx + sw && y > sy && y < sy + sh {
                    self.text_begin(x, y);
                    return;
                }
            }
        }
        // 选了注释工具：在选区内落笔
        if self.tool.get() >= 0 {
            if let Some((sx, sy, sw, sh)) = self.sel.get() {
                if x > sx && x < sx + sw && y > sy && y < sy + sh {
                    let scale = ui_scale();
                    let p = (x * scale, y * scale);
                    let tool = self.tool.get();
                    // 马赛克画笔宽度按粗细的两倍，其它工具直接用线宽
                    let width = if tool == 4 {
                        self.line_w.get() * 2.0 * scale
                    } else {
                        self.line_w.get() * scale
                    };
                    *self.draft.borrow_mut() = Some(ShotAnn {
                        tool,
                        pts: vec![p, p],
                        color: self.color.get(),
                        width,
                        shape: self.shape_kind.get(),
                        filled: self.shape_filled.get(),
                        block: (self.block.get() as f32 * scale).round() as i32,
                        brush_mode: self.mosaic_brush.get(),
                        blur: self.mosaic_blur.get(),
                    });
                    self.repaint();
                    return;
                }
            }
        }
        self.press.set((x, y));
        self.mode.set(0);
        if let Some((sx, sy, sw, sh)) = self.sel.get() {
            self.origin.set((sx, sy, sw, sh));
            // 8 个把手：四角 + 四边中点，命中半径 10 逻辑 px
            let pts = [
                (sx, sy),
                (sx + sw * 0.5, sy),
                (sx + sw, sy),
                (sx, sy + sh * 0.5),
                (sx + sw, sy + sh * 0.5),
                (sx, sy + sh),
                (sx + sw * 0.5, sy + sh),
                (sx + sw, sy + sh),
            ];
            for (i, (px, py)) in pts.iter().enumerate() {
                if (x - px).abs() <= 10.0 && (y - py).abs() <= 10.0 {
                    self.mode.set(2 + i as u8);
                    return;
                }
            }
            if x > sx && x < sx + sw && y > sy && y < sy + sh {
                self.mode.set(1); // 选区内拖动 = 移动
                return;
            }
        }
        // 点选区外：先什么都别动（清空会让选区闪一下），等真的拖过阈值再开始新选区
        self.sel_before.set(self.sel.get());
        self.new_drag.set(true);
        self.drag_start.set(Some((x, y)));
    }

    fn pointer_move(&self, x: f32, y: f32) {
        self.last.set(std::time::Instant::now());
        if self.ocr_on.get() {
            return;
        }
        if self.radius_drag.get() {
            self.apply_radius(x);
            return;
        }
        // 正在拖动注释：只更新它的点集
        if self.ann_drag.borrow().is_some() {
            self.ann_drag_to(x, y);
            return;
        }
        // 正在落笔：更新草稿并重绘
        if self.draft.borrow().is_some() {
            let mut d = self.draft.borrow_mut().take().unwrap();
            let scale = ui_scale();
            let p = (x * scale, y * scale);
            let rect_mode = d.tool == 0 || d.tool == 1 || (d.tool == 4 && !d.brush_mode);
            if rect_mode {
                if d.pts.len() > 1 {
                    d.pts[1] = p;
                } else {
                    d.pts.push(p);
                }
            } else {
                d.pts.push(p);
            }
            let throttle = self.draft_t.get().elapsed() < std::time::Duration::from_millis(33);
            *self.draft.borrow_mut() = Some(d);
            if !throttle {
                self.repaint();
            }
            return;
        }
        match self.mode.get() {
            1 => {
                let (px, py) = self.press.get();
                let (sx, sy, sw, sh) = self.origin.get();
                let (sw_pt, sh_pt) = screen_size();
                let nx = (sx + x - px).clamp(0.0, (sw_pt as f32 - sw).max(0.0));
                let ny = (sy + y - py).clamp(0.0, (sh_pt as f32 - sh).max(0.0));
                self.apply_sel(nx, ny, nx + sw, ny + sh);
            }
            m if m >= 2 => {
                let (sx, sy, sw, sh) = self.origin.get();
                let (mut l, mut t, mut r, mut b) = (sx, sy, sx + sw, sy + sh);
                match (m - 2) as usize {
                    0 => {
                        l = x;
                        t = y;
                    }
                    1 => t = y,
                    2 => {
                        r = x;
                        t = y;
                    }
                    3 => l = x,
                    4 => r = x,
                    5 => {
                        l = x;
                        b = y;
                    }
                    6 => b = y,
                    7 => {
                        r = x;
                        b = y;
                    }
                    _ => {}
                }
                self.apply_sel(l, t, r, b);
            }
            _ => {
                if let Some((sx, sy)) = self.drag_start.get() {
                    if self.new_drag.get() {
                        if (x - sx).abs() < 3.0 && (y - sy).abs() < 3.0 {
                            return;
                        }
                        // 真的开始拖了，这时候才丢掉旧选区
                        self.new_drag.set(false);
                        self.sel.set(None);
                        self.comp.set_has_sel(false);
                    }
                    self.apply_sel(sx, sy, x, y);
                }
            }
        }
    }

    fn pointer_up(&self, x: f32, y: f32) {
        self.radius_drag.set(false);
        self.ann_drag_end();
        if self.ocr_on.get() {
            return;
        }
        // 只是点了一下（没拖动）：保留原选区
        if self.new_drag.get() {
            self.new_drag.set(false);
            self.drag_start.set(None);
            self.mode.set(0);
            self.sel_before.set(None);
            return;
        }
        if self.draft.borrow().is_some() {
            let mut d = self.draft.borrow_mut().take().unwrap();
            if d.pts.len() == 1 {
                d.pts.push(d.pts[0]);
            }
            self.push_undo();
            self.anns.borrow_mut().push(d);
            self.repaint();
            return;
        }
        self.pointer_move(x, y);
        self.drag_start.set(None);
        self.mode.set(0);
        let tiny = match self.sel.get() {
            Some((_, _, w, h)) => w < 4.0 || h < 4.0,
            None => true,
        };
        if tiny {
            // 只是点了一下（没拖动）：还原之前的选区，别让选区凭空消失
            match self.sel_before.take() {
                Some((sx, sy, sw, sh)) => self.apply_sel(sx, sy, sx + sw, sy + sh),
                None => {
                    self.sel.set(None);
                    self.comp.set_has_sel(false);
                }
            }
        } else {
            self.sel_before.set(None);
        }
    }

    /// 裁剪选区 → 编码 PNG → 临时文件路径（外壳负责落到桌面/剪贴板）
    /// 选区 → (PNG 字节, RGBA 像素, 宽, 高)：确认保存与取字共用
    fn render_selection(&self) -> Option<(Vec<u8>, Vec<u8>, u32, u32)> {
        let (x, y, w, h) = self.sel.get()?;
        let scale = ui_scale();
        let iw = self.iw.get();
        let ih = self.ih.get();
        let x0 = ((x * scale).round() as i32).clamp(0, iw as i32) as u32;
        let y0 = ((y * scale).round() as i32).clamp(0, ih as i32) as u32;
        let cw = ((w * scale).round() as i32).clamp(0, iw as i32 - x0 as i32) as u32;
        let ch = ((h * scale).round() as i32).clamp(0, ih as i32 - y0 as i32) as u32;
        if cw == 0 || ch == 0 {
            return None;
        }
        // 有注释时从合成图裁剪，否则用底图
        let rgba = {
            let work = self.work.borrow();
            if work.len() == (iw * ih * 4) as usize {
                work.clone()
            } else {
                self.rgba.borrow().clone()
            }
        };
        let mut out = Vec::with_capacity((cw * ch * 4) as usize);
        for row in 0..ch {
            let start = (((y0 + row) * iw + x0) * 4) as usize;
            out.extend_from_slice(&rgba[start..start + (cw * 4) as usize]);
        }
        // 圆角：把四个角擦成透明（macOS composite 同款）
        let corner = self.corner.get();
        if corner > 0 {
            apply_round_alpha(&mut out, cw, ch, corner as f32 * scale);
        }
        let mut png = Vec::new();
        {
            let mut enc = png::Encoder::new(std::io::Cursor::new(&mut png), cw, ch);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().ok()?;
            writer.write_image_data(&out).ok()?;
        }
        Some((png, out, cw, ch))
    }

    /// 取字面板几何（逻辑 px）：面板 / 预览图 / 文字区
    fn ocr_geom(&self) -> (f32, f32, f32, f32, f32, f32, f32, f32, f32, f32, f32, f32) {
        let (sw, sh) = screen_size();
        let (sw, sh) = (sw as f32, sh as f32);
        let pad = 12.0f32;
        let toolbar = 34.0f32;
        let gap = 8.0f32;
        let prev_w = (sw * 0.46).clamp(520.0, 960.0).round();
        let prev_h = (sh * 0.56).clamp(340.0, 640.0).round();
        let text_w = (prev_w / 3.0).round();
        let title_h = 28.0f32;
        let pw = pad * 2.0 + prev_w + pad * 0.5 + text_w;
        let ph = title_h + pad * 2.0 + toolbar + gap + prev_h;
        let px = ((sw - pw) * 0.5).round();
        let py = ((sh - ph) * 0.5).round();
        // 预览图等比缩放到预览框内并居中（macOS fitRect 同款）
        let (iw, ih) = (self.ocr_w.get().max(1) as f32, self.ocr_h.get().max(1) as f32);
        let s = (prev_w / iw).min(prev_h / ih);
        let dw = (iw * s).max(1.0).round();
        let dh = (ih * s).max(1.0).round();
        // 预览图与文字区是面板内部元素，坐标相对面板（不是屏幕）
        let ix = pad + ((prev_w - dw) * 0.5).round();
        let iy = title_h + pad + ((prev_h - dh) * 0.5).round();
        let tx = pad + prev_w + pad * 0.5;
        (
            px,
            py,
            pw,
            ph,
            ix,
            iy,
            dw,
            dh,
            tx + 6.0,
            title_h + pad + 6.0,
            text_w - 12.0,
            toolbar + gap + prev_h - 12.0,
        )
    }

    fn sync_ocr(&self) {
        let (_px, _py, pw, ph, ix, iy, iw, ih, tx, ty, tw, th) = self.ocr_geom();
        // 面板就是整个窗口（窗口已被移到面板位置），内部坐标从 (0,0) 起
        self.comp.set_ocr_x(0.0);
        self.comp.set_ocr_y(0.0);
        self.comp.set_ocr_w(pw);
        self.comp.set_ocr_h(ph);
        self.comp.set_ocr_img_x(ix);
        self.comp.set_ocr_img_y(iy);
        self.comp.set_ocr_img_w(iw);
        self.comp.set_ocr_img_h(ih);
        self.comp.set_ocr_text_x(tx);
        self.comp.set_ocr_text_y(ty);
        self.comp.set_ocr_text_w(tw);
        self.comp.set_ocr_text_h(th);
    }

    /// 取字：选区合成成图（所见即所得）→ 关掉选区工具条 → 开面板并请求识别
    fn ocr_begin(&self, backend: &mut Box<dyn UiBackend>) {
        let Some((png, rgba, w, h)) = self.render_selection() else {
            ui_log("ocr: 选区无效");
            return;
        };
        ui_log(&format!("ocr: 开始 {}x{}", w, h));
        *self.ocr_png.borrow_mut() = png;
        *self.ocr_text.borrow_mut() = String::new();
        self.ocr_w.set(w);
        self.ocr_h.set(h);
        let mut pb = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(w, h);
        pb.make_mut_bytes().copy_from_slice(&rgba);
        self.comp.set_ocr_img(slint::Image::from_rgba8(pb));
        self.comp.set_ocr_text("".into());
        self.comp.set_ocr_status("识别中…".into());
        self.comp.set_ocr_status_on(true);
        self.comp.set_ocr_copy_on(false);
        self.ocr_waiting.set(true);
        self.comp.set_ocr_waiting(true);
        self.comp.set_ocr_spin(0.0);
        self.ocr_on.set(true);
        self.comp.set_ocr_on(true);
        // 选区框 / 工具条 / 信息条都收起来
        self.comp.set_has_sel(false);
        self.size_edit_close();
        // 覆盖窗缩成面板大小并挪到屏幕中央：背后露出桌面（对齐 macOS 的独立面板）
        let (px, py, pw, ph, _, _, _, _, _, _, _, _) = self.ocr_geom();
        self.panel_w.set(pw);
        self.panel_h.set(ph);
        self.comp.set_screen_w(pw);
        self.comp.set_screen_h(ph);
        self.msw
            .window()
            .set_size(slint::LogicalSize::new(pw, ph));
        let scale = ui_scale();
        backend.configure(
            Self::WIN,
            (px * scale).round() as i32,
            (py * scale).round() as i32,
            (pw * scale).round() as u32,
            (ph * scale).round() as u32,
        );
        self.sync_ocr();
        self.ocr_request();
        self.msw.window().request_redraw();
    }

    fn ocr_request(&self) {
        let png = self.ocr_png.borrow().clone();
        if png.is_empty() {
            return;
        }
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!("heng-ocr-{ts}.png"));
        if std::fs::write(&path, &png).is_err() {
            return;
        }
        crate::capi::fire_ocr_request(&path.to_string_lossy());
    }

    /// 识别结果回填（json = 引擎的 {width,height,lines[]}；err = 失败原因）
    fn ocr_finish(&self, json: Option<String>, err: Option<String>) {
        if !self.ocr_on.get() {
            return;
        }
        self.ocr_waiting.set(false);
        self.comp.set_ocr_waiting(false);
        let mut text = String::new();
        let mut status = String::new();
        let mut err_msg = String::new();
        if let Some(e) = err {
            err_msg = e.clone();
            status = e;
        } else if let Some(j) = json {
            text = ocr_json_text(&j);
            if text.is_empty() {
                status = "未识别到文字".into();
            }
        } else {
            status = "未识别到文字".into();
        }
        ui_log(&format!(
            "ocr: 结果 {} 字 err={}",
            text.chars().count(),
            if err_msg.is_empty() { "-" } else { err_msg.as_str() }
        ));
        *self.ocr_text.borrow_mut() = text.clone();
        self.comp.set_ocr_text(text.clone().into());
        self.comp.set_ocr_status(status.clone().into());
        self.comp.set_ocr_status_on(!status.is_empty());
        self.comp
            .set_ocr_copy_on(status.is_empty() && !text.is_empty());
        self.msw.window().request_redraw();
    }

    fn ocr_button(&self, i: i32) {
        match i {
            0 => {
                let t = self.ocr_text.borrow().clone();
                if !t.is_empty() {
                    crate::capi::fire_copy_text(&t);
                }
            }
            1 => {
                let png = self.ocr_png.borrow().clone();
                if png.is_empty() {
                    return;
                }
                let home = std::env::var("HOME").unwrap_or_default();
                let mut dir = format!("{home}/桌面");
                if !std::path::Path::new(&dir).exists() {
                    dir = format!("{home}/Desktop");
                }
                let ts = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let name = format!("衡取字-{ts}.png");
                let dst = std::path::Path::new(&dir).join(name);
                match std::fs::write(&dst, &png) {
                    Ok(()) => ui_log(&format!("ocr: 已保存 {}", dst.display())),
                    Err(e) => ui_log(&format!("ocr: 保存失败 {e}")),
                }
            }
            2 => {
                *self.ocr_text.borrow_mut() = String::new();
                self.comp.set_ocr_text("".into());
                self.comp.set_ocr_status("识别中…".into());
                self.comp.set_ocr_status_on(true);
                self.comp.set_ocr_copy_on(false);
                self.ocr_waiting.set(true);
                self.comp.set_ocr_waiting(true);
                self.comp.set_ocr_spin(0.0);
                self.ocr_request();
                self.msw.window().request_redraw();
            }
            _ => {
                let _ = send_cmd(UiCmd::ShotCancel);
            }
        }
    }

    fn confirm(&self) -> Option<String> {
        let (png, _, cw, ch) = self.render_selection()?;
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!("heng-shot-{ts}.png"));
        std::fs::write(&path, &png).ok()?;
        ui_log(&format!("shot: 已裁剪 {}x{} -> {}", cw, ch, path.display()));
        Some(path.to_string_lossy().into_owned())
    }
}

fn ui_thread_main(rx: Receiver<UiCmd>, tx: Sender<UiCmd>) {
    // Slint 平台必须先于组件创建注册
    slint::platform::set_platform(Box::new(XPlatform {
        n: std::cell::Cell::new(0),
    }))
    .expect("heng-ui: set_platform 失败");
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
        // 自定义配色与粗细：启动即应用（不走 redeploy，纯 UI 属性）
        let colors = read_theme_colors(&sett);
        apply_theme_colors(&ui, &colors);
        apply_theme_weights(&ui, &sett);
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
    let render_buf: RefCell<Vec<Argb>> = RefCell::new(Vec::new());
    let visible = RefCell::new(false);
    // 收起条物理高：随当前字号实时推导（设置页改字号后立即生效）
    let bar_h_now = || (lay_bar_h() as f32 * scale).round() as u32;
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
        msw.set_size(PhysicalSize { width: w, height: h_total });
        backend.configure(0, x_eff, y_eff, w, h_total);
        if render_buf.borrow().len() != (w * h_total) as usize {
            *render_buf.borrow_mut() = vec![Argb::default(); (w * h_total) as usize];
        }
        if map {
            backend.set_mapped(0, true);
        }
        msw.window().request_redraw();
        {
            let mut buf = render_buf.borrow_mut();
            // 渲染器内部对异常内容可能 panic（如负坐标 Overflow），
            // 捕获以保证 UI 线程存活（最坏丢一帧）
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                msw.draw_if_needed(|r: &SoftwareRenderer| {
                    let _ = r.render(&mut buf, w as usize);
                });
            }));
        }
        {
            let buf = render_buf.borrow();
            if std::env::var_os("HENG_UI_DUMP").is_some() {
                dump_frame(&buf, w, h_total, "bar");
            }
            backend.blit(0, &buf, w, h_total);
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
            let _guard = OP_LOCK.lock().unwrap();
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
                let _guard = OP_LOCK.lock().unwrap();
                engine.get_context(rime_id)
            };
            if let Ok(snapshot) = snapshot {
                if snapshot.candidates.is_empty() {
                    backend.set_mapped(0, false);
                            *visible.borrow_mut() = false;
                } else {
                    let _guard = OP_LOCK.lock().unwrap();
                    set_bar_cells(
                        &ui,
                        &engine,
                        rime_id,
                        &snapshot,
                        &bar_base,
                        &bar_items,
                        &panel_hl,
                    );
                    let w = (lay_panel_w() as f32 * scale).round() as u32;
                    paint(backend, w, bar_h_now(), last_x.get(), last_y.get(), true);
                }
            }
        }
    };

    // ==================== 设置窗口：状态与回调 ====================
    let sstate: Rc<RefCell<Option<SettingsState>>> = Rc::new(RefCell::new(None));
    let settings_visible = Rc::new(Cell::new(false));
    // 设置窗口帧缓冲 + 绘制（每帧循环检查 dirty）
    let sbuf: RefCell<Vec<Argb>> = RefCell::new(Vec::new());
    let draw_settings = |backend: &mut Box<dyn UiBackend>,
                         sbuf: &RefCell<Vec<Argb>>,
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
        if sbuf.borrow().len() != (w * h) as usize {
            *sbuf.borrow_mut() = vec![Argb::default(); (w * h) as usize];
        }
        {
            let mut sb = sbuf.borrow_mut();
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                msw2.draw_if_needed(|renderer: &SoftwareRenderer| {
                    renderer.render(&mut sb, w as usize);
                });
            }));
        }
        let sb = sbuf.borrow();
        if !sb.is_empty() {
            if std::env::var_os("HENG_UI_DUMP").is_some() {
                dump_frame(&sb, w, h, &format!("settings-p{}", sui.get_page()));
            }
            backend.blit(1, &sb, w, h);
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
                .lock()
                .unwrap()
                .push((0, text.to_string()));
            ui_log("tools: 无活动会话，上屏文本进兜底队列");
            return;
        };
        let _guard = OP_LOCK.lock().unwrap();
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
        let tx = tx.clone();
        let panel_hl = panel_hl.clone();
        move |idx| {
            panel_hl.set(idx as i32);
            let _ = tx.send(UiCmd::SelectHL);
        }
    });

    // 点击选词：收起态走 BarSelect（横条跨页换算在命令处理器里统一做），
    // 展开态走 SelectHL（面板快照 + 同音词路径）
    ui.on_candidate_clicked({
        let expanded = expanded.clone();
        let panel_hl = panel_hl.clone();
        let tx = tx.clone();
        move |idx| {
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
            let _guard = OP_LOCK.lock().unwrap();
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
            let _guard = OP_LOCK.lock().unwrap();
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
            let _guard = OP_LOCK.lock().unwrap();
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
            let _guard = OP_LOCK.lock().unwrap();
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
            let _guard = OP_LOCK.lock().unwrap();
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
                "english" | "emoji" => {
                    // core 功能位：只进 heng_options.yaml 的 heng/ 前缀，不灌 librime；
                    // 取值在候选第 1 页合成时读，改完下一次按键就生效。
                    let (key, cur) = if tag == "english" {
                        (
                            crate::global::FEATURE_ENGLISH_PRIORITY,
                            crate::global::feature_enabled(
                                crate::global::FEATURE_ENGLISH_PRIORITY,
                            ),
                        )
                    } else {
                        (
                            crate::global::FEATURE_EMOJI_CANDIDATES,
                            crate::global::feature_enabled(
                                crate::global::FEATURE_EMOJI_CANDIDATES,
                            ),
                        )
                    };
                    let on = !cur;
                    crate::global::record_option_change(&engine, key, on);
                    if tag == "english" {
                        sui.set_english_priority(on);
                    } else {
                        sui.set_emoji_candidates(on);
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
            let _guard = OP_LOCK.lock().unwrap();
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
                    let _guard = OP_LOCK.lock().unwrap();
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
                    let _guard = OP_LOCK.lock().unwrap();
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
        // 1. 命令
        let mut cmd_opt = pending_cmd.take();
        loop {
            let cmd = match cmd_opt.take() {
                Some(c) => c,
                None => match rx.try_recv() {
                    Ok(c) => c,
                    Err(_) => break,
                },
            };
            match cmd {
                UiCmd::Sync { rime_id, x, y, top } => {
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
                            let _g = crate::global::OP_LOCK.lock().unwrap();
                            engine.get_option(rime_id, "ascii_mode").unwrap_or(false)
                        };
                        if on != vkbd.ascii.get() {
                            vkbd.ascii.set(on);
                            vkbd.refresh();
                        }
                    }
                    let snapshot = {
                        let _guard = OP_LOCK.lock().unwrap();
                        engine.get_context(rime_id)
                    };
                    if let Ok(snapshot) = snapshot {
                        last_x.set(x);
                        last_y.set(y);
                        // 行顶合法范围：[y-400, y]（行高 ≤400px；防外壳传脏值）
                        last_caret_top.set(top.clamp(y - 400, y));
                        // 输入串变化才收起面板（↓/↑ 导航不改 preedit，面板保持）
                        let input_changed = *last_preedit.borrow() != snapshot.preedit;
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
                        let no_cand = snapshot.candidates.is_empty();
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
                                    (lay_panel_w() as f32 * scale).round() as u32,
                                    bar_h_now(),
                                    last_x.get(),
                                    last_y.get(),
                                    false,
                                );
                            }
                        } else {
                            // 新输入 / 首次显示：重建横条（借页凑满需持锁翻页）
                            let _guard = OP_LOCK.lock().unwrap();
                            menu_open.set(false);
                            UI_MENU_OPEN.store(false, Ordering::Relaxed);
                            ui.set_menu_open(false);
                            set_bar_cells(
                                &ui,
                                &engine,
                                rime_id,
                                &snapshot,
                                &bar_base,
                                &bar_items,
                                &panel_hl,
                            );
                            let w = (lay_panel_w() as f32 * scale).round() as u32;
                            ui.set_expanded(false);
                            expanded.set(false);
                            UI_EXPANDED.store(false, Ordering::Relaxed);
                            flip.set(false);
                            *panel.borrow_mut() = None;
                            paint(&mut backend, w, bar_h_now(), x, y, true);
                        }
                    }
                }
                UiCmd::Hide => {
                    backend.set_mapped(0, false);
                            *visible.borrow_mut() = false;
                    hint_mode.set(0);
                    ui.set_hint(0);
                    ui.set_hint_only(false);
                    hint_deadline.set(None);
                }
                UiCmd::MenuItem(index) => {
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
                            let _guard = OP_LOCK.lock().unwrap();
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
                        // 字号一起重读：候选窗尺寸由字号推导，改完要重排
                        let f = sett
                            .get_path(crate::settings::PATCH_WEASEL, "style/font_point_size")
                            .and_then(|v| v.as_i64())
                            .map(|v| v.clamp(14, 20) as i32)
                            .unwrap_or(16);
                        ui.set_cand_font(f);
                        ui.set_font_scale(f as f32 / 14.0);
                    }
                }
                UiCmd::SettingsReload(notice) => {
                    if settings_visible.get() {
                        if let Ok(engine) = engine() {
                            let st = {
                                let _guard = OP_LOCK.lock().unwrap();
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
                        let (real, _page_size, snapshot) = {
                            let _guard = OP_LOCK.lock().unwrap();
                            let r = engine.get_all_candidates(rime_id).unwrap_or_default();
                            let snap = engine.get_context(rime_id).ok();
                            (r.0, r.1, snap)
                        };
                        if real.is_empty() {
                            continue;
                        }
                        let real_count = real.len();
                        let homophones = collect_homophones(engine, rime_id, &real);
                        let mut all = real.clone();
                        all.extend(homophones);
                        let total = all.len() as i32;
                        let hl_global = snapshot
                            .as_ref()
                            .map(|s| s.page_no * s.page_size + s.highlighted)
                            .unwrap_or(0);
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
                                let _guard = OP_LOCK.lock().unwrap();
                                if let Ok(snapshot) = engine.get_context(rime_id) {
                                    set_bar_cells(
                                        &ui,
                                        &engine,
                                        rime_id,
                                        &snapshot,
                                        &bar_base,
                                        &bar_items,
                                        &panel_hl,
                                    );
                                }
                            }
                        }
                        let w = (lay_panel_w() as f32 * scale).round() as u32;
                        paint(&mut backend, w, bar_h_now(), last_x.get(), last_y.get(), true);
                        expanded.set(false);
                    }
                }
                UiCmd::MoveHL(delta) => {
                    // 展开态 = 面板快照（6 槽网格）；收起态 = 横条缓存（流式一行）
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
                    let (cells, _rows) = if in_panel {
                        build_grid_cells(&items, new_hl)
                    } else {
                        build_flow_cells(&items, new_hl)
                    };
                    let hl_y = cells.iter().find(|c| c.hl).map(|c| c.y).unwrap_or(0);
                    ui.set_all_cells(ModelRc::new(VecModel::from(cells)));
                    ui.set_hl_y(hl_y);
                    let h = if in_panel { last_panel_h.get() } else { bar_h_now() };
                    paint(
                        &mut backend,
                        (lay_panel_w() as f32 * scale).round() as u32,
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
                                    let _guard = OP_LOCK.lock().unwrap();
                                    if let Ok(snapshot) = engine.get_context(rime_id) {
                                        if !snapshot.candidates.is_empty() {
                                            set_bar_cells(
                                                &ui,
                                                &engine,
                                                rime_id,
                                                &snapshot,
                                                &bar_base,
                                                &bar_items,
                                                &panel_hl,
                                            );
                                        }
                                    }
                                }
                            }
                            let w = (lay_panel_w() as f32 * scale).round() as u32;
                            paint(&mut backend, w, bar_h_now(), last_x.get(), last_y.get(), true);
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
                    // 收起横条选词（鼠标点击 / 空格确认 / 数字键）：
                    // 横条列表锚定菜单第一页，idx + bar_base = 全局序号
                    let Some(rime_id) = *current.borrow() else { continue };
                    let Ok(engine) = engine() else { continue };
                    let _guard = OP_LOCK.lock().unwrap();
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
                                &bar_base,
                                &bar_items,
                                &panel_hl,
                            );
                            let w = (lay_panel_w() as f32 * scale).round() as u32;
                            paint(&mut backend, w, bar_h_now(), last_x.get(), last_y.get(), true);
                        }
                    }
                }
                UiCmd::MenuOpen => {
                    // ☰ 菜单：面板长高显示 表情 / 符号 / 设置
                    menu_open.set(true);
                    UI_MENU_OPEN.store(true, Ordering::Relaxed);
                    ui.set_menu_open(true);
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
                    paint(
                        &mut backend,
                        (lay_panel_w() as f32 * scale).round() as u32,
                        bar_h_now(),
                        last_x.get(),
                        last_y.get(),
                        true,
                    );
                }
                UiCmd::SelectHL => {
                    // 空格/回车：选中面板当前高亮项
                    select_panel_index(&mut backend, panel_hl.get().max(0) as usize);
                }
                UiCmd::SelectByRowSeq(seq) => {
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
                            let _guard = OP_LOCK.lock().unwrap();
                            if let Ok(snapshot) = engine.get_context(rime_id) {
                                if !snapshot.candidates.is_empty() {
                                    set_bar_cells(
                                        &ui,
                                        &engine,
                                        rime_id,
                                        &snapshot,
                                        &bar_base,
                                        &bar_items,
                                        &panel_hl,
                                    );
                                }
                            }
                        }
                    }
                    let w = (lay_panel_w() as f32 * scale).round() as u32;
                    paint(&mut backend, w, bar_h_now(), last_x.get(), last_y.get(), true);
                }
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
                if buf.is_empty() || buf.len() as u32 % h != 0 {
                    return;
                }
                (buf.len() as u32 / h, h)
            };
            {
                let mut buf = render_buf.borrow_mut();
                // 同 paint：捕获渲染 panic，保证 UI 线程存活
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    renderer.render(&mut buf, w as usize)
                }));
            }
            let buf = render_buf.borrow();
            backend.blit(0, &buf, w, h);
        });
        // 3b. 设置窗口渲染（dirty 时才实际绘制 + blit）
        draw_settings(&mut backend, &sbuf, &sui, &msw2, settings_visible.get());
        // 3b-2. 工具窗口渲染（长驻，dirty 时才绘制 + blit）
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
                    let _guard = OP_LOCK.lock().unwrap();
                    if let Ok(snapshot) = engine.get_context(rime_id) {
                        if !snapshot.candidates.is_empty() {
                            restore = true;
                            set_bar_cells(
                                &ui,
                                &engine,
                                rime_id,
                                &snapshot,
                                &bar_base,
                                &bar_items,
                                &panel_hl,
                            );
                        }
                    }
                }
                if restore {
                    let w = (lay_panel_w() as f32 * scale).round() as u32;
                    paint(&mut backend, w, bar_h_now(), last_x.get(), last_y.get(), true);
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

        // 空闲节拍：有窗口可见时保持 8ms（动画与按键响应优先），
        // 全部隐藏时直接阻塞等命令、最多 50ms —— 唤醒频率从 125Hz 降到 20Hz，
        // 空闲时既不吃 CPU 也不妨碍 App Nap。命令一到立刻被唤醒，不影响响应。
        let idle_wait = if *visible.borrow() || settings_visible.get() || hint_deadline.get().is_some() {
            Duration::from_millis(8)
        } else {
            Duration::from_millis(50)
        };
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

// ============================ 设置窗口（S0-S3） ============================

/// 设置页左侧导航。顺序即页号：
/// 0 输入方案 / 1 外观 / 2 快捷键 / 3 标点符号 / 4 候选 / 5 词库 / 6 服务 /
/// 7 同步 / 8 关于
const SET_NAV: [&str; 9] = [
    "输入方案", "外观", "快捷键", "标点符号", "候选", "词库", "服务", "同步", "关于",
];

/// 页号契约：与 SET_NAV 下标一一对应，也是托盘/语言栏「关于」菜单的跳转目标。
/// 外壳侧按这套数字调 `heng_settings_show(page)`，改 SET_NAV 顺序必须同步改这里。
#[allow(dead_code)]
mod page_id {
    pub const SCHEMAS: i32 = 0;
    pub const APPEARANCE: i32 = 1;
    pub const KEYS: i32 = 2;
    pub const PUNCT: i32 = 3;
    pub const CANDIDATE: i32 = 4;
    pub const DICT: i32 = 5;
    pub const SERVICE: i32 = 6;
    pub const SYNC: i32 = 7;
    pub const ABOUT: i32 = 8;
}
use page_id::{ABOUT as PAGE_ABOUT, DICT as PAGE_DICT, SYNC as PAGE_SYNC};

/// 托盘/语言栏「关于」菜单要跳的页号（保持与 SET_NAV 下标一致）
pub const PAGE_ABOUT_FOR_MENU: i32 = PAGE_ABOUT;
/// 词库页下标（供 capi 的表层调用使用）
pub const PAGE_DICT_FOR_MENU: i32 = PAGE_DICT;

/// 设置页运行态（打开时从 staging + patch 加载一次，改动后重载）
#[derive(Clone)]
struct SettingsState {
    /// 自定义配色四项，顺序 = [容器背景, 选中背景, 选中字体, 候选字体]；
    /// 每项为 `"#rrggbb"` 或 `"transparent"`（四项都允许透明）
    colors: [String; 4],
    /// 取色面板是否展开 + 正在编辑第几项（纯 UI 态，不持久化）
    picker_open: bool,
    picker_target: usize,
    inline: bool,
    font: i32,
    schemas: Vec<(String, String)>, // id, name（顺序 = 启用序，首个 = 默认）
    simp: usize,
    punct: usize,
    full: usize,
    ascii_punct: bool,
    about: String,
    user_files: Vec<(String, u64)>,
    /// 行业词库包（用户目录 cn_dicts/*.dict.yaml）
    packs: Vec<crate::dict_pack::PackInfo>,
    /// 自定义短语：条数 + 字节
    phrase: Option<(usize, u64)>,
    /// 同步状态快照（打开设置窗时取一次；timer 线程异步推进的值由
    /// 主循环轮询刷新，不走这里）
    sync: crate::sync::SyncStatus,
}

// ==================== 自定义配色（替代原 preset_color_schemes 列表） ====================

/// 四项可配色的键名（写 weasel.custom.yaml style/heng_<key>）
const COLOR_KEYS: [&str; 4] = [
    "container_back",
    "hilite_back",
    "hilite_text",
    "cand_text",
];
/// 四项的默认色（与原硬编码一致；未配时回退）
const COLOR_DEFAULTS: [&str; 4] = ["#f7f8fa", "#2164f1", "#ffffff", "#1f2328"];
/// 设置页显示名
const COLOR_LABELS: [&str; 4] = [
    "主预览容器背景色",
    "选中区域背景色",
    "选中区域字体色",
    "候选词字体色",
];
/// 四项全部允许「不填充」。容器背景透明会透出宿主窗口内容（文字叠文字，
/// 看着脏但不崩）；字体透明则是用户自己的选择 —— 配色是自由项，不设闸门。
const COLOR_ALLOW_TRANSPARENT: [bool; 4] = [true; 4];

// ==================== HSV 取色器（任意颜色，纯鼠标拖拽） ====================

/// 色相条分段数（越多越平滑；36 段 = 每段 10°）。
/// 注意：slint! 侧色相条格子写的是硬编码 `348px / 36`，改这里要同步改那里。
const HUE_SEGMENTS: usize = 36;
/// SV 方块列数（横向 = 饱和度）。348px / 28列 ≈ 每格 12px，软件渲染下过渡足够平滑
const SV_COLS: usize = 28;
/// SV 方块行数（纵向 = 明度）。150px / 18 行 ≈ 每格 8px
const SV_ROWS: usize = 18;

/// HSV → RGB。h: 0-360，s/v: 0-1
fn hsv_to_rgb(h: f32, s: f32, v: f32) -> (f32, f32, f32) {
    let h = h.rem_euclid(360.0);
    let c = v * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = v - c;
    let (r, g, b) = match (h / 60.0) as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    (r + m, g + m, b + m)
}

fn hsv_color(h: f32, s: f32, v: f32) -> slint::Color {
    let (r, g, b) = hsv_to_rgb(h, s, v);
    slint::Color::from_argb_u8(
        255,
        (r * 255.0).round() as u8,
        (g * 255.0).round() as u8,
        (b * 255.0).round() as u8,
    )
}

/// hsv（s/v 为 0-100）→ "#rrggbb"
fn hex_of(h: f32, s: f32, v: f32) -> String {
    let (r, g, b) = hsv_to_rgb(h, s / 100.0, v / 100.0);
    format!(
        "#{:02x}{:02x}{:02x}",
        (r * 255.0).round() as u8,
        (g * 255.0).round() as u8,
        (b * 255.0).round() as u8
    )
}

/// 色相条各段颜色（固定，不随 s/v 变）
fn hue_bar_colors() -> Vec<slint::Color> {
    (0..HUE_SEGMENTS)
        .map(|i| {
            let h = i as f32 * 360.0 / HUE_SEGMENTS as f32 + 360.0 / HUE_SEGMENTS as f32 / 2.0;
            hsv_color(h, 1.0, 1.0)
        })
        .collect()
}

/// SV 方块各格颜色（随色相变 —— 每次色相改变都要整块重算）
fn sv_grid_colors(h: f32) -> Vec<slint::Color> {
    let mut out = Vec::with_capacity(SV_COLS * SV_ROWS);
    for row in 0..SV_ROWS {
        // 行 0 = 明度 100%（顶部），行末 = 明度 0%（黑）
        let v = 1.0 - row as f32 / (SV_ROWS - 1) as f32;
        for col in 0..SV_COLS {
            let s = col as f32 / (SV_COLS - 1) as f32;
            out.push(hsv_color(h, s, v));
        }
    }
    out
}

/// "#rrggbb" → HSV（打开面板时定位指示圈用；非 hex/透明回退蓝）
fn hex_to_hsv(s: &str) -> (f32, f32, f32) {
    let hex = s.trim().strip_prefix('#').unwrap_or("");
    if hex.len() != 6 {
        return (216.0, 0.887, 0.945); // #2164f1
    }
    let v = u32::from_str_radix(hex, 16).unwrap_or(0);
    let (r, g, b) = (
        ((v >> 16) & 0xff) as f32 / 255.0,
        ((v >> 8) & 0xff) as f32 / 255.0,
        (v & 0xff) as f32 / 255.0,
    );
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    let mut h = if d <= f32::EPSILON {
        0.0
    } else if max == r {
        60.0 * (((g - b) / d) % 6.0)
    } else if max == g {
        60.0 * ((b - r) / d + 2.0)
    } else {
        60.0 * ((r - g) / d + 4.0)
    };
    if h < 0.0 {
        h += 360.0;
    }
    let sat = if max <= 0.0 { 0.0 } else { d / max };
    (h, sat * 100.0, max * 100.0)
}

/// 读四项自定义配色（源补丁直读，缺失回退默认）
fn read_theme_colors(settings: &Settings) -> [String; 4] {
    let mut out: [String; 4] = COLOR_DEFAULTS.map(|s| s.to_string());
    for (i, key) in COLOR_KEYS.iter().enumerate() {
        if let Some(v) = settings
            .get_path(PATCH_WEASEL, &format!("style/heng_{key}"))
            .and_then(|v| v.as_str().map(|s| s.to_string()))
        {
            let v = v.trim().to_string();
            if v == TRANSPARENT_MARK || is_hex_color(&v) {
                out[i] = v;
            }
        }
    }
    out
}

/// 「不填充」保留字
const TRANSPARENT_MARK: &str = "transparent";

/// `"#rgb"` / `"#rrggbb"` → true
fn is_hex_color(s: &str) -> bool {
    let b = s.strip_prefix('#').unwrap_or("");
    matches!(b.len(), 3 | 6) && b.chars().all(|c| c.is_ascii_hexdigit())
}

/// 把四项配色推给候选窗 + 字母区（内嵌关时字母窗也要跟，否则字母区仍白底）
/// 读文字粗细（weasel.custom.yaml style/heng_*），缺省 400 / 600
fn read_theme_weights(settings: &Settings) -> (i32, i32) {
    let get = |key: &str, def: i32| -> i32 {
        settings
            .get_path(PATCH_WEASEL, &format!("style/heng_{key}"))
            .and_then(|v| v.as_i64())
            .map(|n| n.clamp(100, 900) as i32)
            .unwrap_or(def)
    };
    (get("weight", 400), get("hilite_weight", 600))
}

fn apply_theme_weights(ui: &CandWindow, settings: &Settings) {
    let (w, h) = read_theme_weights(settings);
    ui.set_weight_text(w);
    ui.set_weight_hilite(h);
}

fn apply_theme_colors(ui: &CandWindow, colors: &[String; 4]) {
    let container = theme_color(&colors[0]);
    let hl_back = theme_color(&colors[1]);
    let hl_text = theme_color(&colors[2]);
    let cand_text = theme_color(&colors[3]);
    ui.set_col_container(container);
    ui.set_col_hilite_back(hl_back);
    ui.set_col_hilite_text(hl_text);
    ui.set_col_cand_text(cand_text);
}

fn load_settings_state(
    engine: &Engine,
    settings: &Settings,
    cur_session: Option<RimeSessionId>,
) -> SettingsState {
    let mut st = SettingsState {
        colors: COLOR_DEFAULTS.map(|s| s.to_string()),
        picker_open: false,
        picker_target: 0,
        inline: true,
        font: 14,
        schemas: vec![],
        simp: 0,
        punct: 0,
        full: 0,
        ascii_punct: false,
        about: String::new(),
        user_files: vec![],
        packs: vec![],
        phrase: None,
        sync: crate::sync::status_snapshot(),
    };
    if let Ok(mut cfg) = engine.config_open("weasel") {
        st.inline = engine
            .config_get_bool(&cfg, "style/inline_preedit")
            .unwrap_or(false); // Linux 默认关
        st.font = engine
            .config_get_int(&cfg, "style/font_point_size")
            .unwrap_or(16)
            .clamp(14, 20);
        // 样式开关读源补丁覆盖：config_open 读的是部署产物（user/build/），
        // 直接写 weasel.custom.yaml 后未重部署时仍是旧值；样式不参与
        // librime 部署语义，源补丁即真相（避免为显示而 redeploy 杀会话）
        if let Some(v) = settings
            .get_path(PATCH_WEASEL, "style/inline_preedit")
            .and_then(|v| v.as_bool())
        {
            st.inline = v;
        }
        // macOS：外壳推送值是 inline 开关的唯一真相源（渲染行为由它决定），
        // 设置窗显示必须与之一致。weasel 部署配置在 macOS 上没有
        // inline_preedit 键（那是 Windows 端配置），恒读成 false，曾导致
        // 「设置窗显示关、实际却在内嵌」的初始态错位，用户要手拨一次
        // 写入 weasel.custom.yaml 后显示与行为才统一。
        #[cfg(target_os = "macos")]
        if let Some(v) = mac_backend::inline_preedit() {
            st.inline = v;
        }
        if let Some(v) = settings
            .get_path(PATCH_WEASEL, "style/font_point_size")
            .and_then(|v| v.as_i64())
        {
            st.font = v.clamp(10, 32) as i32;
        }
        // 自定义配色：源补丁直读（样式不参与 librime 部署语义，同 inline/font）
        st.colors = read_theme_colors(settings);
        engine.config_close(&mut cfg);
    }
    // 调试钩子：HENG_UI_PICKER=<0-3> 让取色面板默认展开（沙箱无交互桌面，
    // 无法模拟点击验证面板视觉；真机调配色时也可用）
    if let Ok(v) = std::env::var("HENG_UI_PICKER") {
        if let Ok(i) = v.trim().parse::<usize>() {
            if i < COLOR_KEYS.len() {
                st.picker_open = true;
                st.picker_target = i;
            }
        }
    }
    st.schemas = engine.schema_list();
    let (simp, punct, full) = parse_bindings(settings.get_bindings().as_ref());
    st.simp = simp;
    st.punct = punct;
    st.full = full;
    if let Some(sid) = cur_session {
        st.ascii_punct = engine.get_option(sid, "ascii_punct").unwrap_or(false);
    }
    st.about = format!(
        "HengIME 「衡」 v{}\nABI v{}（本设置窗口运行于 core 内部 UI 线程）\n\n用户目录：{}\n日志目录：{}",
        engine.version().unwrap_or_default(),
        crate::capi::HENG_ABI_VERSION,
        settings.user_dir().display(),
        log_dir().display(),
    );
    st.user_files = settings.list_user_files();
    st.packs = crate::dict_pack::list(settings.user_dir(), engine.shared_data_dir());
    st.phrase = crate::dict_pack::phrase_stats(settings.user_dir());
    st
}

/// 日志目录 = `%TEMP%\rime.weasel`
///
/// glog 的落盘目录由**最先初始化它的那次 `rime_setup`** 决定：
/// WeaselServer 在 `heng_create` 之前就以 `app_name="rime.weasel"` 初始化了 glog，
/// core 后面设的 `traits.app_name`（"rime.heng"）已不再影响位置
/// （实测 `%TEMP%\rime.heng` 不存在）。与 weasel 侧 `WeaselLogPath()` 一致。
fn log_dir() -> std::path::PathBuf {
    #[cfg(target_os = "windows")]
    {
        return std::env::temp_dir().join("rime.weasel");
    }
    #[cfg(not(target_os = "windows"))]
    {
        // Linux/macOS：fcitx5-heng.log、heng-ui.log 都直接落在临时目录
        std::env::temp_dir()
    }
}

fn empty_row(title: &str, sub: &str, active: bool) -> SetRow {
    SetRow {
        title: title.into(),
        sub: sub.into(),
        active,
    }
}

/// 配置色值 → slint::Color：`"transparent"` → alpha=0；`"#rgb"`/`"#rrggbb"` → 不透明
fn theme_color(v: &str) -> slint::Color {
    let s = v.trim();
    if s == TRANSPARENT_MARK {
        return slint::Color::from_argb_u8(0, 0, 0, 0);
    }
    let hex = s.strip_prefix('#').unwrap_or("");
    let (r, g, b) = match hex.len() {
        3 => {
            // #abc → #aabbcc
            let d: Vec<u8> = hex
                .chars()
                .filter_map(|c| c.to_digit(16).map(|d| d as u8))
                .collect();
            if d.len() != 3 {
                (0u8, 0u8, 0u8)
            } else {
                (d[0] * 17, d[1] * 17, d[2] * 17)
            }
        }
        6 => {
            let v = u32::from_str_radix(hex, 16).unwrap_or(0);
            (
                ((v >> 16) & 0xff) as u8,
                ((v >> 8) & 0xff) as u8,
                (v & 0xff) as u8,
            )
        }
        _ => (0, 0, 0),
    };
    slint::Color::from_argb_u8(255, r, g, b)
}

/// 把当前状态 + 页码写进 Slint 属性
fn settings_apply_page(sui: &SettingsWindow, st: &SettingsState, page: i32) {
    sui.set_page(page);
    let mut rows: Vec<SetRow> = Vec::new();
    let head: String;
    match page {
        0 => {
            head = "输入方案 · 点击行设为默认方案（自动重新部署）".into();
            for (i, (id, name)) in st.schemas.iter().enumerate() {
                rows.push(empty_row(name, id, i == 0));
            }
        }
        1 => {
            head = "外观 · 配色点色块即生效（不重启、不重部署）".into();
            // 页2 的配色行由 slint! 里的专属块渲染（预览 + 四项 + 色板），
            // 不走通用 page-rows
        }
        2 => {
            head = "快捷键 · 点击行切换预设（自动重新部署）".into();
            rows.push(empty_row("简繁切换键", SIMP_PRESETS[st.simp].0, false));
            rows.push(empty_row("标点切换键", PUNCT_PRESETS[st.punct].0, false));
            rows.push(empty_row("全半角切换键", FULL_PRESETS[st.full].0, false));
        }
        3 => {
            head = "标点符号 · 拨杆立即生效".into();
        }
        4 => {
            // 候选页两个拨杆由 slint! 里的专属块渲染，行点击不参与
            let en = crate::global::feature_enabled(crate::global::FEATURE_ENGLISH_PRIORITY);
            let em = crate::global::feature_enabled(crate::global::FEATURE_EMOJI_CANDIDATES);
            sui.set_english_priority(en);
            sui.set_emoji_candidates(em);
            head = "候选 · 显示层两个开关，拨杆即时生效（不重部署）".into();
        }
        5 => {
            head = format!(
                "词库 · {} 个行业词库，点击可启用/停用",
                st.packs.iter().filter(|p| p.enabled).count()
            );
            for pack in &st.packs {
                let sub = format!(
                    "{} 条 · {:.0} KB · {}",
                    pack.entries,
                    pack.bytes as f64 / 1024.0,
                    if pack.enabled { "已启用" } else { "已停用" }
                );
                rows.push(empty_row(&pack.name, &sub, pack.enabled));
            }
            if let Some((n, bytes)) = st.phrase {
                rows.push(empty_row(
                    "custom_phrase.txt",
                    &format!("{} 条 · {:.0} KB · 自定义短语", n, bytes as f64 / 1024.0),
                    false,
                ));
            }
            if st.packs.is_empty() {
                rows.push(empty_row(
                    "（还没有行业词库）",
                    "把 .scel 放进用户目录后点「导入词库」",
                    false,
                ));
            }
        }
        6 => {
            head = "服务 · 进程运维、数据部署与目录诊断".into();
        }
        7 => {
            head = "同步 · 账号经命令行登录，本页管状态与开关".into();
        }
        _ => {
            head = "关于".into();
        }
    }
    sui.set_head_text(head.into());
    sui.set_page_rows(Rc::new(VecModel::from(rows)).into());
    sui.set_pack_count(st.packs.len() as i32);
    sui.set_font_size(st.font);
    sui.set_inline_preedit(st.inline);
    sui.set_ascii_punct(st.ascii_punct);
    sui.set_about_lines(st.about.clone().into());
    // 配色四项 + 色板 + 取色面板状态
    sui.set_color_vals(Rc::new(VecModel::from(
        st.colors.iter().map(|c| theme_color(c)).collect::<Vec<_>>(),
    ))
    .into());
    sui.set_color_labels(Rc::new(VecModel::from(
        COLOR_LABELS.iter().map(|s| SharedString::from(*s)).collect::<Vec<_>>(),
    ))
    .into());
    // —— HSV 取色器状态 ——
    // 色相条固定；SV 方块随色相整块重算（28×18 = 504 格，纯 CPU 计算可忽略）
    sui.set_sv_cols(SV_COLS as i32);
    sui.set_sv_rows(SV_ROWS as i32);
    sui.set_hue_bar(Rc::new(VecModel::from(hue_bar_colors())).into());
    // 指示圈位置由「目标项当前色」反解，不另存状态 —— 面板收起时不会残留脏值
    let t = st.picker_target.min(COLOR_KEYS.len() - 1);
    let is_transparent = st.colors[t] == TRANSPARENT_MARK;
    let (h, s, v) = if is_transparent {
        // 已是透明态：保留上次取色位置（用默认蓝定位），但显示为不填态
        (216.0, 88.7, 94.5)
    } else {
        hex_to_hsv(&st.colors[t])
    };
    sui.set_pick_h(h);
    sui.set_pick_s(s);
    sui.set_pick_v(v);
    sui.set_sv_grid(Rc::new(VecModel::from(sv_grid_colors(h))).into());
    sui.set_pick_preview(hsv_color(h, s / 100.0, v / 100.0));
    sui.set_pick_preview_hex(if is_transparent {
        TRANSPARENT_MARK.into()
    } else {
        hex_of(h, s, v).into()
    });
    sui.set_picker_is_transparent(is_transparent);
    sui.set_picker_open(st.picker_open);
    sui.set_picker_target(st.picker_target as i32);
    sui.set_picker_allow_transparent(COLOR_ALLOW_TRANSPARENT[t]);
    // 同步页六属性（timer 线程异步推进的值由主循环轮询单独刷新）
    sync_apply_status(sui, &st.sync);
}

/// 同步页状态卡 + 开关 + 详情行（六个 Slint 属性一次写全）
fn sync_apply_status(sui: &SettingsWindow, st: &crate::sync::SyncStatus) {
    sui.set_sync_server(st.server_url.clone().into());
    sui.set_sync_account(st.username.clone().into());
    sui.set_sync_state(sync_state_label(st).into());
    sui.set_sync_detail(sync_detail_text(st).into());
    sui.set_sync_enabled(st.enabled);
    sui.set_sync_configured(st.configured);
}

/// 同步状态人话（`SyncStatus.state` 存的是机读标签）
fn sync_state_label(st: &crate::sync::SyncStatus) -> String {
    match st.state.as_str() {
        "not_configured" => "未配置".into(),
        "idle" => "待同步".into(),
        "running" => "同步中…".into(),
        "ok" => "正常".into(),
        "error" => "失败".into(),
        "deferred" => "等待空闲".into(),
        "skipped" => "已跳过".into(),
        // 服务端把这台设备断开了（管理页「断开」）：令牌已清，重新登录即恢复
        "revoked" => "已被服务端断开".into(),
        other => other.into(),
    }
}

/// 同步页详情行：有错误时错误优先；否则设备号 + 上次同步 + 收发计数
fn sync_detail_text(st: &crate::sync::SyncStatus) -> String {
    if let Some(e) = &st.last_error {
        return format!("上次错误：{e}");
    }
    let mut s = String::new();
    if !st.installation_id.is_empty() {
        s.push_str(&format!("设备 {}", st.installation_id));
    }
    if let Some(t) = st.last_sync_at {
        if !s.is_empty() {
            s.push_str(" · ");
        }
        s.push_str(&format!("上次同步 {}", fmt_elapsed(crate::sync::now_unix() - t)));
    }
    if st.last_downloaded > 0 || st.last_uploaded > 0 {
        if !s.is_empty() {
            s.push_str(" · ");
        }
        s.push_str(&format!(
            "下载 {} / 上传 {}",
            st.last_downloaded, st.last_uploaded
        ));
    }
    if s.is_empty() {
        s.push_str("尚未同步过");
    }
    s
}

/// 秒级间隔 → 「x 秒/分钟/小时/天前」（详情行用，精度到分足够）
fn fmt_elapsed(secs: i64) -> String {
    let s = secs.max(0);
    if s < 60 {
        format!("{s} 秒前")
    } else if s < 3600 {
        format!("{} 分钟前", s / 60)
    } else if s < 86400 {
        format!("{} 小时前", s / 3600)
    } else {
        format!("{} 天前", s / 86400)
    }
}

fn screen_size() -> (i32, i32) {
    #[cfg(target_os = "windows")]
    unsafe {
        (
            windows_sys::Win32::UI::WindowsAndMessaging::GetSystemMetrics(
                windows_sys::Win32::UI::WindowsAndMessaging::SM_CXSCREEN,
            ),
            windows_sys::Win32::UI::WindowsAndMessaging::GetSystemMetrics(
                windows_sys::Win32::UI::WindowsAndMessaging::SM_CYSCREEN,
            ),
        )
    }
    // macOS：走外壳问屏幕尺寸（AppKit 只能主线程调，而这里在 UI 线程）。
    // 拿不到时回落到1920x1080，行为与原先一致（原先是所有非 Win 平台都写死）。
    #[cfg(target_os = "macos")]
    {
        if let Some((w, h)) = mac_backend::screen_size() {
            return (w, h);
        }
        (1920, 1080)
    }
    #[cfg(target_os = "linux")]
    {
        // screen_px() 是设备像素；本函数与 macOS 同语义返回「点」，调用方
        // 再乘 ui_scale 得到设备尺寸（软键盘定位/截图覆盖窗都按这个约定）。
        if let Some((w, h)) = x11_backend::screen_px() {
            let s = ui_scale();
            return ((w as f32 / s).round() as i32, (h as f32 / s).round() as i32);
        }
        (1920, 1080)
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        (1920, 1080)
    }
}

/// 在资源管理器中打开目录（设置页「服务」页的目录按钮走这里）
pub fn open_in_explorer(p: &std::path::Path) {
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer").arg(p).spawn();
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = std::process::Command::new("xdg-open").arg(p).spawn();
    }
}

/// 递归复制目录（备份用户词典用）
fn copy_dir(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for e in std::fs::read_dir(src)? {
        let e = e?;
        let ty = e.file_type()?;
        let target = dst.join(e.file_name());
        if ty.is_dir() {
            copy_dir(&e.path(), &target)?;
        } else {
            std::fs::copy(e.path(), target)?;
        }
    }
    Ok(())
}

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
}
