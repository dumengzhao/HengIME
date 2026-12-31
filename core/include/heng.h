/*
 * heng.h —— HengIME 统一能力模块 C ABI（M0）
 *
 * 对应 core/src/capi.rs 的导出。字段顺序与 Rust 侧 #[repr(C)] 严格一致，
 * 修改任一侧必须同步另一侧并更新 heng_describe 的 abi_version。
 *
 * 内存约定：
 * - core 分配的字符串/结构体由调用方用 heng_free_string / heng_free_context 释放
 * - heng_version / heng_describe / heng_last_error 返回的指针归 core，
 *   调用方不得释放；heng_last_error 的指针在下次 heng_* 调用前有效
 *
 * 线程约定：librime 会话操作不保证线程安全，调用方须自行串行化
 * （同一会话的调用应从单一线程或外部加锁发出）。
 */
#ifndef HENG_H
#define HENG_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* ---- 导入/导出标注 ---- */
#if defined(_WIN32)
#  ifdef HENG_CORE_BUILD
#    define HENG_API __declspec(dllexport)
#  else
#    define HENG_API __declspec(dllimport)
#  endif
#else
#  define HENG_API __attribute__((visibility("default")))
#endif

/* 会话句柄：0 表示无效 */
typedef uint64_t heng_session_t;

/* 布尔返回值 */
#define HENG_TRUE  1
#define HENG_FALSE 0

/*
 * 组合串与候选快照。首字段 data_size 供调用方校验 ABI 版本；
 * candidates 与 comments 为平行数组，comments 中无注释的槽位为 NULL。
 * 数组与字符串内存归 core，用 heng_free_context 一次性释放。
 */
typedef struct HengContext {
    int   data_size;              /* sizeof(HengContext) */
    char* preedit;                /* 组合串（UTF-8），无则为 NULL */
    int   cursor_pos;             /* 组合串内光标位置（UTF-8 字节偏移） */
    char** candidates;            /* 候选文本数组，无候选为 NULL */
    char** comments;              /* 候选注释数组（与 candidates 平行） */
    int   candidate_count;
    int   highlighted;            /* 当前页内高亮下标（0 基） */
    int   page_no;                /* 当前页码（0 基） */
    int   is_last_page;           /* HENG_TRUE / HENG_FALSE */
    char* commit_text_preview;    /* 高亮候选对应的预上屏文本，无则为 NULL */
    /* v2：选键标签数组（与 candidates 平行，缺省槽位 NULL；调用方回退 select_keys/序号） */
    char** labels;
    /* v3：组合串高亮区间（已转换部分；sel_start == sel_end 表示无区间） */
    int   sel_start;
    int   sel_end;
    /* v3：选键序列（select_keys，如 "1234567890"；labels 缺省时的回退） */
    char* select_keys;
} HengContext;

/*
 * 会话状态快照（v3）。字符串内存归 core，用 heng_free_status 释放。
 */
typedef struct HengStatus {
    int   data_size;              /* sizeof(HengStatus) */
    char* schema_id;              /* 当前方案 ID（UTF-8），调用方不得修改 */
    char* schema_name;            /* 当前方案名（UTF-8） */
    int   is_ascii_mode;          /* HENG_TRUE / HENG_FALSE */
    int   is_composing;
    int   is_disabled;
    int   is_full_shape;
} HengStatus;

/* ---- 生命周期 ---- */

/* 初始化引擎并按需部署。传 NULL 使用默认运行时目录（环境变量 HENG_RUNTIME 或 ./runtime）。
 * 返回 0 成功，-1 失败（heng_last_error 取详情）。 */
HENG_API int heng_create(const char* shared_data_dir, const char* user_data_dir);

/* 销毁全部会话并 finalize librime。之后不得再调用任何 heng_*（M0 约束）。 */
HENG_API void heng_destroy(void);

/* 版本描述串，如 "heng-core 0.1.0 / librime 1.17.0"。 */
HENG_API const char* heng_version(void);

/* 元数据自省：返回静态 JSON（命令清单、abi_version 等）。 */
HENG_API const char* heng_describe(void);

/* ---- 会话 ---- */

/* 打开会话。app_id 仅用于登记（M0 不做按应用配置）。返回句柄，0 失败。 */
HENG_API heng_session_t heng_start_session(const char* app_id);

/* 关闭会话。 */
HENG_API void heng_end_session(heng_session_t session);

/* ---- 输入 ---- */

/* 处理一个按键。返回 HENG_TRUE=已处理，HENG_FALSE=未处理（应透传给应用）。 */
HENG_API int heng_process_key(heng_session_t session, int keysym, int mask);

/* 模拟一段按键序列（librime 语法，如 "nihao"、"nihao{space}"）。
 * 返回 HENG_TRUE=全部按键已处理。 */
HENG_API int heng_simulate_key_sequence(heng_session_t session, const char* key_sequence);

/* 取当前组合串与候选快照。返回 HENG_TRUE 后必须用 heng_free_context 释放。 */
HENG_API int heng_get_context(heng_session_t session, HengContext* out);

/* 取待上屏文本（消费语义：取后清空）。返回 HENG_TRUE 且 *out 非 NULL 表示有文本；
 * *out 为 NULL 表示本次无上屏。文本用 heng_free_string 释放。 */
HENG_API int heng_commit_text(heng_session_t session, char** out);

/* 选中当前页第 index 个候选（0 基）。返回 HENG_TRUE=已选中。 */
HENG_API int heng_select_candidate_on_current_page(heng_session_t session, int index);

/* 高亮当前页第 index 个候选（不提交；候选窗移动光标用）。 */
HENG_API int heng_highlight_candidate_on_current_page(heng_session_t session, int index);

/* 翻页。backward 非 0 表示向前翻。返回 HENG_TRUE=已翻页。 */
HENG_API int heng_change_page(heng_session_t session, int backward);

/* 绑定/改绑会话归属应用（焦点切换时调用；app_options 与开关传播的基础）。
 * 返回 0 成功，-1 失败（会话不存在）。 */
HENG_API int heng_set_session_owner(heng_session_t session, const char* app_id);

/* 清空当前组合串（保持会话与输入状态）。 */
HENG_API void heng_clear(heng_session_t session);

/* 提交当前组合串（上屏）。返回 HENG_TRUE=已产生提交。 */
HENG_API int heng_commit_composition(heng_session_t session);

/* 设置会话选项（ascii_mode / inline_preedit / vim_mode 等）。返回 HENG_TRUE=成功。 */
HENG_API int heng_set_option(heng_session_t session, const char* option, int value);

/* 读取会话选项。返回 0/1；-1 表示失败（会话不存在）。 */
HENG_API int heng_get_option(heng_session_t session, const char* option);

/* 读样式布尔（weasel.custom.yaml style/<key>，源补丁直读，无部署缓存）。
 * 返回 0/1；键不存在或读取失败返回 default_value。外壳用它决定是否
 * 内联推送 preedit（如 "inline_preedit"）。 */
HENG_API int heng_style_flag(const char* key, int default_value);

/* 取会话状态快照。返回 HENG_TRUE 后必须用 heng_free_status 释放。 */
HENG_API int heng_get_status(heng_session_t session, HengStatus* out);

/* 释放 heng_get_status 填充的结构体。 */
HENG_API void heng_free_status(HengStatus* out);

/* ---- 版本握手与热路径合并调用（v5；增量追加，v4 及之前全部不变） ---- */

/*
 * 握手信息。纯值结构，无堆分配，无需专配释放。
 * 调用方在任何会话操作前调用 heng_hello 一次，据 abi_version 决定
 * 能否使用更高版本新增的函数/字段（data_size 校验语义不变）。
 */
typedef struct HengHello {
    int      data_size;        /* sizeof(HengHello) */
    int      abi_version;      /* core 当前 ABI 版本（v5 = 5） */
    int      min_abi_version;  /* core 仍兼容的最低调用方 ABI */
    uint64_t reserved[2];      /* 前向预留，必须全零初始化 */
} HengHello;

/* 版本握手。client_abi_version 传调用方编译时所依的 ABI 版本，core 侧当前不校验
 * （预留：未来 core 放弃兼容旧 ABI 时据此拒绝服务）。返回 HENG_TRUE=已填充。 */
HENG_API int heng_hello(int client_abi_version, HengHello* out);

/*
 * 热路径合并调用：处理一个按键并一次性取回待上屏文本与组合串候选快照，
 * 替代 process_key → commit_text → get_context 的多次跨进程往返
 * （Windows 命名管道下每次按键由 3 次 IPC 降为 1 次）。
 * out_commit / out_ctx 均可传 NULL 表示不需要。
 * 返回 HENG_TRUE=按键已处理；out_commit 采用消费语义（取后清空），
 * 非 NULL 时用 heng_free_string 释放；out_ctx 非 NULL 时用 heng_free_context 释放。
 *
 * mask 位定义沿用 librime/X：1=Shift 2=CapsLock(Lock) 4=Ctrl 8=Alt 64=Super，
 * 1<<30=keyup。CapsLock 置位且无 Ctrl/Alt/Super 时，ASCII 字母一律按大写
 * 直接上屏（Shift 不改变大小写），不进入组字流程，避免大写模式下仍弹候选窗。 */

HENG_API int heng_process_key_ex(heng_session_t session, int keysym, int mask,
                                 char** out_commit, HengContext* out_ctx);

/* ---- 行为统一层（v6；增量追加，v5 及之前全部不变） ----
 *
 * 路线 P 的核心：开关传播、按应用初始选项（app_options）、跨重启选项记忆
 * 全部收进 core，外壳不再各自实现「开关记住范围」。
 * - heng_set_option：按传播策略广播到其它会话，名单内选项（ascii_mode/full_shape/
 *   simplification/ascii_punct）自动持久化到用户目录 heng_options.yaml
 * - heng_start_session：自动应用持久化选项初值
 * - heng_set_session_owner：自动应用 heng.yaml 的 app_options/<app>/ 初始选项
 *   （app 覆盖持久化值；不重放持久化，避免覆盖会话实时状态）
 * 策略初值来自 heng.yaml 的 propagation/policy（per_session | per_app | global）。
 */

#define HENG_POLICY_PER_SESSION 0
#define HENG_POLICY_PER_APP     1
#define HENG_POLICY_GLOBAL      2

/* 设置传播策略。返回 0 成功，-1 非法值；运行时设置优先于 heng.yaml 初值。 */
HENG_API int heng_set_propagation_policy(int policy);

/* 读取当前传播策略。返回 HENG_POLICY_*；-1 引擎未初始化。 */
HENG_API int heng_get_propagation_policy(void);

/* ---- 自绘候选窗（v6；运行于 core 内部 UI 线程，X11/XWayland） ----
 *
 * 路线 P 的 L2 候选窗：悬浮提示与选中语义由 core 定义（无 classicui 悬浮
 * 歧义）。点击候选由 core 直接选词，产生的上屏文本经 heng_take_ui_commit
 * 由外壳取走（外壳应在按键处理与周期轮询中调用）。
 * x11 不可用时以下调用静默失败，外壳应回退宿主候选窗。
 */

/* 同步候选窗：取会话 context，有候选则显示于屏幕 (x,y)（光标左下角）并刷新，
 * 无候选则隐藏。返回 HENG_TRUE=已同步，HENG_FALSE=UI 不可用。 */
HENG_API int heng_ui_sync(heng_session_t session, int x, int y);

/* 同步候选窗（v8 扩展版）：额外传入光标所在文本行顶边 caret_top（屏幕坐标）。
 * 展开面板向上翻转时以此为准（面板底边贴输入行上方，不遮输入行）。
 * 未升级的外壳继续用 heng_ui_sync（顶边按底边-40 估算）。 */
HENG_API int heng_ui_sync_ex(heng_session_t session, int x, int caret_bottom,
                             int caret_top);

/* 复用组词候选窗展示宿主提供的候选。titles_json 为显示用字符串数组，
 * 调用期间复制。鼠标选择只回传会话、列表版本和下标（-1 取消），不得在
 * UI 线程直接调用宿主输入接口。回调函数须在进程内长期有效。 */
typedef void (*heng_local_pick_fn)(heng_session_t session, uint64_t revision, int index);
HENG_API int heng_ui_sync_local(heng_session_t session, uint64_t revision, const char *titles_json,
                                int x, int caret_bottom, int caret_top, heng_local_pick_fn pick);
/* 方向键与翻页使用组词候选窗导航。空格或 Tab 同步返回当前高亮下标，
 * 其他按键成功时返回 0，列表已过期或无法处理时返回 -1。 */
HENG_API int heng_ui_local_key(heng_session_t session, uint64_t revision, int keysym);

/* ---- macOS 外壳专用入口（其他平台不调用）----
 *
 * 为什么不复用 heng_process_key_ex：那是 Windows/Linux 的热路径，一次调用完成
 * 「导航 + 按键 + 取 commit + 取 context」，签名与调用时机都绑在那套请求-响应
 * 模型上。macOS 的 IMK 是主线程同步回调、方向键走 didCommand(by:) 而非
 * handle(_:)，塞进 _ex 会让两端时序耦合。内部逻辑与 _ex 共用同一实现
 * （ui_nav_key），两端行为不会漂移。 */

/* 候选窗键盘导航：←/→ 切换预选词，↓ 展开面板，↑/空格/回车/数字按现有语义处理。
 * 返回 HENG_TRUE = 已被候选窗消费（调用方不应再交给 librime）；
 * HENG_FALSE = 未消费，按键应继续走普通输入流程。
 * mask 的 keyup 位（ibus RELEASE_MASK / bit30）非 0 时一律返回 HENG_FALSE，
 * 否则一次按键 = keydown+keyup 两次导航。 */
HENG_API int heng_ui_nav_key(heng_session_t session, int keysym, int mask);

/* 候选格点击选中：index 为**全局候选下标**（与 UI 线程格子模型一致，
 * 横条与展开面板通用）。返回 HENG_TRUE = 已提交上屏。
 * 上屏文本经 heng_take_ui_commit 取走，或由已注册的 heng_set_commit_handler
 * 回调送达 —— 二者必须有一个，否则候选窗关了但字不上屏。 */
HENG_API int heng_ui_click_candidate(heng_session_t session, int index);

/* 隐藏候选窗（焦点离开时调用）。 */
HENG_API int heng_ui_hide(void);

/* 中英切换瞬态提示（Shift 切换后由外壳调用）：候选窗显示大字「中」/「A」
 * 约 1 秒后自动隐藏。ascii 非 0 = 英文。 */
HENG_API int heng_ui_mode_hint(int ascii);

/* 中英切换瞬态提示（v9 追加，带锚点坐标）：气泡显示在光标行顶上方。
 * x = 光标底边左端，caret_bottom = 光标底边 y，caret_top = 光标行顶边 y
 * （与 heng_ui_sync_ex 同坐标系、同语义）。x < 0 时回退到内部记忆锚点。 */
HENG_API int heng_ui_mode_hint_ex(int ascii, int x, int caret_bottom,
                                  int caret_top);

/* 打开设置窗口（v9；page = 初始页索引 0-6：0=输入方案 1=外观 2=快捷键
 * 3=标点符号 4=词库 5=服务 6=关于）。窗口运行于 core 内部 UI 线程（宿主进程内）。 */
HENG_API int heng_settings_show(int page);
/// 设置页地址（http://127.0.0.1:PORT/?t=TOKEN[&page=...]）；返回串用 heng_free_string 释放
HENG_API char *heng_settings_url(const char *page);

/* ---- macOS 窗口后端（M-P4）----
 *
 * core 只负责 slint 渲染（算出「这一帧长什么样」），窗口的创建/定位/贴帧
 * 交给外壳在**主线程**执行。原因：AppKit 的窗口调用必须在主线程，而 core 的
 * UI 线程是自己 spawn 的 Rust 线程，不能直接碰 NSPanel。
 * 另两端由core 各自的 x11_backend / win_backend 直连平台，无此需求。
 *
 * 窗口编号 win：0 = 候选窗，1 = 设置窗口，2 = 顶部字母区。
 * 操作 op：
 *   0 = CONFIGURE  buf 指向 4 个 i32{x, y, w, h}，buf_len = 4。
 *                坐标系为**左上原点**（三端统一），与鼠标坐标系一致。
 *                AppKit 是左下原点，实现方需自行翻 y：
 *                    y_flipped = screenHeight - (y + h)
 *   1 = SHOW       贴帧由 op=3 完成。
 *   2 = HIDE
 *   3 = BLIT       buf 指向 w*h 个预乘 BGRA 像素（内存序即 BGRA，与 macOS
 *                  CGBitmapContext(kCGImageAlphaPremultipliedFirst) 一致，
 *                  可直接 memcpy，无需逐像素转换）。
 *                  logical_w/logical_h 为逻辑尺寸，缓冲为物理像素。
 *   4 = BEGIN_DRAG 设置窗口进入系统拖动（对应 X11 grab_pointer /
 *                  Win32 HTCAPTION）。仅 win=1 会发。
 *
 * 语义约定：cb 在 core UI 线程被调用，实现方**必须**立即切回主线程
 * （如 DispatchQueue.main.async）再碰 AppKit，不得阻塞，也不要持有 core 锁。
 * buf 仅在本次调用期间有效，需自存副本。传 NULL 注销。 */
typedef void (*heng_window_handler_fn)(void* ctx, unsigned char win, unsigned char op,
                                       const void* buf, size_t buf_len,
                                       unsigned int logical_w, unsigned int logical_h);
HENG_API int heng_set_window_handler(heng_window_handler_fn cb, void* ctx);

/* 外壳上报主屏尺寸与缩放（设备像素 / backingScaleFactor）。
 * core 的 ui_scale() 与 screen_size() 靠它拿到真实值—— AppKit 只能在
 * 主线程查屏幕，而这必须在外壳注册窗口回调时一并喂进来（早于首次布局）。
 * 建议在显示器插拔 / 缩放变化时重新上报。 */
HENG_API void heng_set_screen_info(unsigned int width, unsigned int height, float scale);

/* 外壳上报所在显示器的工作区上下边界（设备像素，**左上原点**，与 core
 * 三端统一坐标系一致）。仅 macOS 需要——另两端能直接查系统 API。
 *
 * 展开候选面板时用它判断「光标下方还放不放下」：放不下就向上翻转。
 * Windows 用 MonitorFromPoint + GetMonitorInfoW 的 rcWork，Linux 用 x11rb
 * randr 查 CRTC；macOS 的等价信息只能在主线程从 AppKit 取，故由外壳喂。
 *
 * 应上报 NSScreen.visibleFrame（已排除 Dock 与菜单栏），不要上报 frame：
 * 整屏高度会让光标贴底时误判「下方还有空间」，面板实际被 Dock 盖住。
 * 显示器插拔 / Dock 显隐 / 菜单栏高度变化时应重新上报。 */
HENG_API void heng_set_work_area(int top, int bottom);

/* 外壳上报 inline_preedit 开关（"字母区内嵌到宿主输入区"）。仅 macOS 有效：
 * Windows/Linux 由 core 直读 weasel.custom.yaml（其正统配置源）。
 * macOS 上 core 读不到该文件（weasel 端补丁），历史上 fallback 成恒关，
 * 于是 squirrel.yaml 开着时外壳把字母插进宿主区、core 的预览窗条内也画，
 * 同一份字母显两处。改为外壳推送后两侧同源：拨开关两边一起变。
 * on 非 0 = 内嵌开（字母进宿主区，预览窗条内不显示）。
 * 应在每次会话刷新时推送（配置可能已被用户改动）。 */
HENG_API void heng_set_inline_preedit(int on);

/* 外壳在主线程收到指针事件后调用，core 排空队列转成 Slint 事件。
 * x/y/dx/dy 均为**逻辑像素**（DPI 换算由 core 统一做）。
 * kind 取值：0=移动 1=按下 2=抬起 3=滚轮 4=指针离开 5=窗口关闭请求。
 * 仅 win=1 的kind=5 会被转成 CloseRequested（关闭设置窗口）。 */
HENG_API void heng_push_pointer_event(unsigned char win, unsigned char kind,
                                      float x, float y, float dx, float dy);

/* 打开工具窗口（v12；tab = 0 最近使用 / 1 表情 / 2 符号；「最近」为空时
 * 自动落到表情）。长驻、手动关闭：窗口不夺焦点，点击格子连续上屏并记入
 * 最近使用，宿主可绑快捷键调起。 */
HENG_API int heng_tools_show(int tab);

/* 关闭工具窗口（v12）。 */
HENG_API int heng_tools_hide(void);

/* 打开表情窗口（v13）。与符号窗互相独立，可同时打开；不夺焦点、手动关闭。 */
HENG_API int heng_emoji_show(void);
/* 打开符号窗口（v13）。左侧分类栏（10 类）。 */
HENG_API int heng_symbols_show(void);
/* 关闭表情窗口（v13）。 */
HENG_API int heng_emoji_hide(void);
/* 关闭符号窗口（v13）。 */
HENG_API int heng_symbols_hide(void);

/* 登记当前有焦点的会话（v13）。工具窗（表情/符号）的上屏文本投给该会话：
 * 窗口可以脱离输入法单独打开，core 只有「最近用过的会话」可用，焦点换到
 * 别的应用后字符就会落到上一处。传 0 表示无焦点，退回上述兜底。 */
HENG_API void heng_ui_set_active_session(heng_session_t session);

/* 软键盘按键转交外壳（v15）。core 收到软键盘点击后回调这里，外壳按真实按键
 * 处理（processKey + rimeUpdate），内联预编辑与候选窗定位才能正常。
 * 传 NULL 注销，退回 core 内部直接注入。 */
typedef void (*heng_key_handler_fn)(void* ctx, heng_session_t session,
    int keysym, int mask);
HENG_API void heng_set_key_handler(heng_key_handler_fn cb, void* ctx);

/* 打开软键盘（v14；PC 端自绘，长驻、不抢焦点，可拖动）。 */
HENG_API int heng_vkbd_show(void);
/* 关闭软键盘（v14）。 */
HENG_API int heng_vkbd_hide(void);
/* 切换软键盘（v14）：菜单项用，可见则关、否则开。 */
HENG_API int heng_vkbd_toggle(void);

/* ---- 截图选区（v16，Linux 自绘）----
 * 外壳先用 xdg-desktop-portal 抓一张全屏 PNG（冻结画面），交给 core 显示选区
 * 覆盖窗；用户拖选并确认后，core 裁剪并编码成临时 PNG，再回调 shot handler，
 * 由外壳负责落到桌面 / 剪贴板。 */
HENG_API int heng_shot_begin(const char* png_path);

/* 截图尺寸输入条（v16）：active 非 0 时外壳应把按键转给 core，不要上屏。 */
HENG_API int heng_shot_editor_active(void);
/* code：-1 退格 / -2 回车 / -3 Esc / -4 Tab / 其它 = 字符码 */
HENG_API int heng_shot_editor_key(int code);

/* 工具窗屏幕位置（v17）：斗图搜索时候选窗贴着搜索框显示。
 * win_id：3 = 符号窗，4 = 表情窗；坐标左上原点，单位同平台锚点
 * （macOS 点，Windows/Linux 设备像素）。外壳在窗口 configure/show 后调用。 */
HENG_API int heng_tools_set_pos(int win_id, int x, int y);

/* 表情窗「斗图」搜索框（v17）：active 非 0 时外壳把按键转给 core。
 * keysym：可打印 ASCII、BackSpace(0xFF08)、Return(0xFF0D)、Escape(0xFF1B)、
 * Tab(0xFF09)、Delete(0xFFFF)、方向键/翻页键(0xFF50–0xFF57)。 */
HENG_API int heng_tools_search_active(void);
HENG_API int heng_tools_search_key(int keysym);
/* 原生搜索框（macOS NSSearchField）回车：把查询串交给 core 发起搜索。 */
HENG_API int heng_tools_search_query(const char* text);
/* 切应用 / 窗口失焦时取消搜索框键盘态（不清搜索内容）。 */
HENG_API int heng_tools_search_cancel(void);

/* action: 0 = 剪贴板 + 桌面（macOS 默认「剪贴板+桌面」），1 = 保存到文件夹 */
typedef void (*heng_shot_handler_fn)(void* ctx, const char* png_path, int action);
HENG_API void heng_set_shot_handler(heng_shot_handler_fn cb, void* ctx);

/* 截图取字（v16）。core 把选区 PNG 临时文件交给外壳识别（外壳 dlopen
 * libheng_ocr.so，模型见 HENG_OCR_DIR），识别完用 heng_ocr_result 送回。 */
typedef void (*heng_ocr_handler_fn)(void* ctx, const char* png_path);
HENG_API void heng_set_ocr_handler(heng_ocr_handler_fn cb, void* ctx);
/* json = {"lines":[{"text":...}]}；err = 失败原因；另一个传 NULL。 */
HENG_API int heng_ocr_result(const char* json, const char* err);

/* 文本动作（v16，core → 外壳）：action 20 = 复制到剪贴板。 */
typedef void (*heng_text_handler_fn)(void* ctx, int action, const char* text);
HENG_API void heng_set_text_handler(heng_text_handler_fn cb, void* ctx);

/* 关闭设置窗口（v9）。 */
HENG_API int heng_settings_hide(void);

/* 服务级动作回调（v10 追加）：cb(ctx, action)。
 *
 * 设置页「服务」页的「重启算法服务 / 退出算法服务 / 打开程序目录」三个动作
 * core 自己做不到—— core 是宿主（WeaselServer）加载的 DLL，要重启/退出的
 * 恰恰是宿主进程本身；程序目录也在宿主 exe 同级。故 core 只抛意图，
 * 由外壳执行实际操作。
 *
 * action 取值：
 *   1 = SERVICE_REDEPLOY     重新部署
 *   2 = SERVICE_RESTART      重启算法服务
 *   3 = SERVICE_QUIT         退出算法服务
 *   4 = SERVICE_OPEN_INSTALL 打开程序目录
 *
 * 语义约定：在发起请求的线程同步执行，实现方只应做投递（post 消息 / 排队），
 * 不要阻塞，也不要反向外调 core 后长时间持有 core 锁。传 NULL 注销。 */
typedef void (*heng_service_handler_fn)(void* ctx, int action);
HENG_API int heng_set_service_handler(heng_service_handler_fn cb, void* ctx);

/* 本机个人信息补全设置页 API 桥接（macOS 等宿主注册）：
 * 设置窗口内嵌「个人信息」页通过本地 HTTP `/api` 发起 `personal.*` 命令，
 * core 直接同步转交给宿主处理，由宿主调用 `reply(reply_ctx, ok, json_utf8)`
 * 回写结果（`ok != 0` 时 `json_utf8` 为 JSON 数据，否则为 UTF-8 错误提示）。
 * 传 NULL 注销。 */
typedef void (*heng_personal_reply_fn)(void* reply_ctx, int ok, const char* json);
typedef void (*heng_personal_handler_fn)(void* ctx, const char* cmd, const char* args_json,
                                         heng_personal_reply_fn reply, void* reply_ctx);
HENG_API int heng_set_personal_handler(heng_personal_handler_fn cb, void* ctx);

/* 在资源管理器中打开某个目录（v10 追加）。dir 为 UTF-8 路径。
 * 目录不存在或参数非法返回 HENG_FALSE。 */
HENG_API int heng_open_dir(const char* dir);

/* 导入一个细胞词库文件（v16 追加）。外壳弹出文件选择器后回调本函数。
 * path 为 UTF-8 路径；成功返回导入的词条数，失败返回 -1。
 * 结果提示通过设置窗页头显示，无需调用方处理。 */
HENG_API int heng_dict_import(const char* path);

/* 上屏回调（v10 追加）：cb(ctx, session, text)。
 *
 * 注册后 UI 内的鼠标点击选词**立即**回调通知外壳上屏，不再等外壳来取。
 * 必要性：点击这条路径没有任何按键事件伴随，而 weasel 的 IPC 是严格
 * 请求-响应模型（无 server→client 推送通道），_Respond 只在按键时被调用
 * → 不注册本回调则点击产生的 commit 永远没人取，候选窗关了但字不上屏。
 *
 * 语义约定：
 * - 在 core UI 线程同步执行，实现方只应做投递（post 消息 / 排队），
 *   不要阻塞，也不要反向外调 core 后长时间持有 core 锁；
 * - text 为 UTF-8、以 NUL 结尾，仅在回调期间有效，需自存；
 * - 传NULL 注销，退回轮询取语义（heng_take_ui_commit 才有内容）。 */
typedef void (*heng_commit_handler_fn)(void* ctx, heng_session_t session,
    const char* text);
HENG_API int heng_set_commit_handler(heng_commit_handler_fn cb, void* ctx);

/* 取走 UI 点击产生的待上屏文本（消费语义）。返回 HENG_TRUE 且 *out 非 NULL
 * 表示有文本（heng_free_string 释放）；否则 *out 为 NULL。
 *
 * 仅在外壳未注册 heng_set_commit_handler 时才有内容（注册后 core 直接回调，
 * 此接口返回空）。保留供轮询式外壳与调试使用。 */
HENG_API int heng_take_ui_commit(heng_session_t session, char** out);

/* ---- 配置读取（v4；librime RimeConfig 直通） ----
 *
 * 用途：外壳加载 UI 样式（weasel.yaml 的 preset_color_schemes）与
 * app_options（default.yaml）等部署配置。句柄 0/NULL 表示无效。
 * 所有调用应从同一线程发出（与 heng 会话操作一致）。
 */

/* 遍历器：前 5 字段与 librime RimeConfigIterator 二进制兼容；
 * key/path 指向 librime 内部内存，heng_config_end/next 前有效。 */
typedef struct HengConfigIterator {
    void* list;
    void* map;
    int   index;
    const char* key;
    const char* path;
    uint64_t reserved[4];   /* 前向预留，必须全零初始化 */
} HengConfigIterator;

/* 配置句柄（librime RimeConfig 内部指针直通）；NULL 表示无效。 */
typedef void* heng_config_t;

/* 打开配置（如 "weasel"、"default"）。返回句柄，NULL 失败。 */
HENG_API heng_config_t heng_config_open(const char* config_id);

/* 关闭配置。之后句柄失效。 */
HENG_API void heng_config_close(heng_config_t config);

/* 读字符串。
 * 返回 >0 且 < buf_len：已写入 buf 的字节数（不含 NUL）；
 * 返回 > buf_len：键存在但缓冲不足（未写入；返回所需长度含 NUL）；
 * 返回 0：键不存在或参数无效。 */
HENG_API int heng_config_get_string(heng_config_t config, const char* key,
                                    char* buf, int buf_len);

/* 读整数。返回 HENG_TRUE=命中（*out 已填），HENG_FALSE=未命中。 */
HENG_API int heng_config_get_int(heng_config_t config, const char* key, int* out);

/* 读布尔。返回 HENG_TRUE=命中（*out 已填 0/1），HENG_FALSE=未命中。 */
HENG_API int heng_config_get_bool(heng_config_t config, const char* key, int* out);

/* 开始遍历 key 下直属子键（map）。返回 HENG_TRUE=成功（iter 已初始化）。
 * iter 须由调用方分配并全零初始化。 */
HENG_API int heng_config_begin_map(heng_config_t config, const char* key,
                                   HengConfigIterator* iter);

/* 遍历下一项。返回 HENG_TRUE=有项（iter.key/iter.path 可读）。 */
HENG_API int heng_config_next(HengConfigIterator* iter);

/* 结束遍历，释放迭代器资源。 */
HENG_API void heng_config_end(HengConfigIterator* iter);

/* ---- Squirrel 外壳所需（v7；增量追加，v6 及之前全部不变） ---- */

/* 取当前组合串的原始输入（如拼音串，只读快照）。返回 TRUE 且 *out 非 NULL
 * 表示有输入（heng_free_string 释放）；*out 为 NULL 表示无组合。 */
HENG_API int heng_get_input(heng_session_t session, char** out);

/* 组合串内光标位置（UTF-8 字节偏移）。无组合/失败返回 0。 */
HENG_API int heng_get_caret_pos(heng_session_t session);

/* 设置组合串内光标位置（UTF-8 字节偏移）。返回 HENG_TRUE=已设置。 */
HENG_API int heng_set_caret_pos(heng_session_t session, int pos);

/* 用户数据同步（Rime sync 机制）。返回 HENG_TRUE=成功。 */
HENG_API int heng_sync_user_data(void);

/* 选项状态标签（abbreviated 非 0 取短标签；菜单栏图标/浮窗用）。
 * 返回 >0 且 < buf_len：已写入字节数（不含 NUL）；
 * 返回 > buf_len：缓冲不足（返回所需长度含 NUL）；
 * 返回 0：无标签 / 参数无效。 */
HENG_API int heng_get_state_label_abbreviated(heng_session_t session,
                                              const char* option, int state,
                                              int abbreviated, char* buf,
                                              int buf_len);

/* 打开方案的已部署配置（如 "luna_pinyin"，方案级样式覆盖）。返回句柄，NULL 失败。 */
HENG_API heng_config_t heng_config_open_schema(const char* schema_id);

/* 读浮点。返回 HENG_TRUE=命中（*out 已填），HENG_FALSE=未命中。 */
HENG_API int heng_config_get_double(heng_config_t config, const char* key,
                                    double* out);

/* ---- 用户词库同步（v11；docs/SYNC-PLAN.md） ---- */

/* 登录同步服务端并保存账号（server_url/username/password 均为 UTF-8）。
 * 成功后启用同步并立即唤醒定时器线程。返回 HENG_TRUE=成功，
 * 失败原因经 heng_last_error 读取。含网络 IO（秒级），勿在输入热路径调用。 */
HENG_API int heng_sync_configure(const char* server_url, const char* username,
                                 const char* password);

/* 同步总开关（设置页拨杆）。返回 HENG_TRUE=成功。 */
HENG_API int heng_sync_set_enabled(int enabled);

/* 「立即同步」：唤醒定时器跑一轮（不卡调用方）。返回 HENG_TRUE=已唤醒，
 * HENG_FALSE=未配置 / 已停用 / 引擎未初始化。 */
HENG_API int heng_sync_now(void);

/* 同步配置快照 JSON（不含令牌）：
 * {"server_url","username","enabled","interval_secs","configured"}。
 * 内存归 core，调用方用 heng_free_string 释放；*out 恒非 NULL。 */
HENG_API int heng_sync_config(char** out);

/* 同步状态快照 JSON：
 * {"state","last_sync_at","last_error","last_downloaded","last_uploaded",
 *  "pending_merge","next_attempt_at","consecutive_failures",
 *  "installation_id","configured","enabled"}。
 * 内存归 core，调用方用 heng_free_string 释放。 */
HENG_API int heng_sync_status(char** out);

/* 本机 installation_id（`<platform>-<hostname>-<6位随机>`）。
 * 内存归 core，调用方用 heng_free_string 释放；引擎未初始化时为空串。 */
HENG_API int heng_installation_id(char** out);

/* ---- 内存释放 ---- */

HENG_API void heng_free_string(char* s);
HENG_API void heng_free_context(HengContext* out);

/* ---- 移动端增强接口（v18；增量追加，兼容旧 ABI） ---- */

/* 返回可用方案列表 JSON（[{"id":"rime_ice","name":"..."},...]）；用 heng_free_string 释放。 */
HENG_API int heng_get_schemas(char** out_json);

/* 切换输入方案（全拼 rime_ice 或 7 种双拼）。session==0 时更新默认方案并广播至已有会话。 */
HENG_API int heng_select_schema(heng_session_t session, const char* schema_id);

/* 一次性取当前会话的全部候选 JSON（横条滚动与展开面板共用）：
 * {"preedit":"...","input":"...","highlighted":0,"candidates":["你好",...],"t9_syllables":["ni","mi",...]}。
 * input 和 preedit 同时为空时，candidates 为可点选的联想词，不处于组词状态。
 * 用 heng_free_string 释放。 */
HENG_API int heng_get_candidates(heng_session_t session, int max_count, char** out_json);

/* 锁定 T9 九键左侧拼音栏选中的音节（如 "64426" 点 "mi" 变为 "mi'426"）。 */
HENG_API int heng_pin_t9_syllable(heng_session_t session, const char* syllable);

/* 按全局下标选词并取回待上屏文本（消费语义，out_commit 可为 NULL，非 NULL 时用 heng_free_string 释放）。 */
HENG_API int heng_select_candidate_global(heng_session_t session, int index, char** out_commit);

/* 设置/读取全局功能开关（如 "heng/english_priority"、"heng/emoji_candidates"、"heng/typo_correction"）。 */
HENG_API int heng_set_feature(const char* key, int value);
HENG_API int heng_get_feature(const char* key);

/* 热重载共享/用户配置与持久化开关（跨进程设置同步）。 */
HENG_API int heng_redeploy(void);

/* 将用户词库 WAL 立即刷盘（不销毁引擎）。 */
HENG_API int heng_flush_user_data(void);

/* ---- 跨设备端到端加密剪贴板同步（v19；增量追加，兼容旧 ABI） ---- */

/* 配置剪贴板同步开关与本地端到端加密口令（passphrase 传 NULL 保留现有口令）。 */
HENG_API int heng_clipboard_set_config(int enabled, const char* passphrase);

/* 读取剪贴板同步配置快照 JSON（不含口令明文），用 heng_free_string 释放。 */
HENG_API int heng_clipboard_config(char** out_json);

/* 端到端加密并推送纯文本到云剪贴板（含防回环指纹去重）。 */
HENG_API int heng_clipboard_push(const char* text);

/* 拉取并本地解密云剪贴板列表 JSON 数组，用 heng_free_string 释放。 */
HENG_API int heng_clipboard_list(int limit, char** out_json);

/* 置顶/取消置顶、删除单条、清空所有非置顶记录。 */
HENG_API int heng_clipboard_pin(int64_t id, int pinned);
HENG_API int heng_clipboard_delete(int64_t id);
HENG_API int heng_clipboard_clear(void);

/* 注册远程剪贴板到达回调（桌面端用于自动写入系统剪贴板）；传 NULL 注销。 */
typedef void (*heng_clipboard_handler_fn)(void* ctx, const char* text,
    const char* device_name, const char* platform);
HENG_API void heng_set_clipboard_handler(heng_clipboard_handler_fn cb, void* ctx);

/* ---- 错误 ---- */

/* 最后一次错误的描述（UTF-8）。无错误时返回 NULL。 */
HENG_API const char* heng_last_error(void);

#ifdef __cplusplus
} /* extern "C" */
#endif

#endif /* HENG_H */
