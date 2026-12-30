# HengIME 架构

> 本文描述系统的当前结构。功能范围与进度见 [FEATURES.md](FEATURES.md)，
> 阶段安排见 [README.md](../README.md)。
> 文中所有数字以代码为准，核对日期 2026-12-28。

---

## 1. 一句话

一套双引擎输入核心（可选 C++ `librime` + 纯 Rust `heng-engine`，支持免重启热切换与纯 Rust 独立构建）+ 桌面端的 Slint 自绘候选窗，收在 Rust 的 `heng-core` 里；
六端外壳只负责把宿主按键/触摸事件转成 core 调用——桌面外壳取 core 产出的帧缓冲
上屏，移动外壳取候选快照填入宿主原生 UI 组件。

---

## 2. 进程模型

```
宿主应用（记事本/浏览器…）
    │  键盘消息
    ▼
宿主输入法框架                 每端不同，但只做事件搬运
TSF / IMK / Fcitx5 / IMS / Custom Keyboard Extension / IME Kit
    │  ①创建会话 ②转发按键 ③提交文本 ④上报光标位置
    ▼
外壳（Rust FFI 或 C++ 薄壳）
    │  heng_* C ABI（同进程直接函数调用）
    ▼
heng-core（Rust，编译成 heng_core.dll / .so / .dylib）
    ├─ engine/     双后端引擎抽象（mod.rs）：
    │              ├─ native.rs（始终编译）：纯 Rust `heng-engine`（.hdict v2 mmap + Viterbi + UserDb + 全拼/7种双拼 + 辅助翻译）
    │              └─ rime_ffi.rs（可选 Cargo feature `librime`）：传统 librime C++ FFI，支持设置页免重启热切
    ├─ ui/         Slint 自绘候选窗 + 九页设置窗（scene / 三端后端 / shot / settings_ui）
    ├─ settings.rs 配置读写（写 patch 文件）
    ├─ settings_http.rs 进程内设置 HTTP 服务（127.0.0.1 随机端口 + token）
    ├─ sync.rs     用户词库同步（timer 线程 + 服务端客户端，无 feature 门控）
    ├─ capi.rs     C ABI（92 个 heng_* 导出，abi_version=11）
    └─ server.rs   本地 HTTP，仅诊断（127.0.0.1:9371）
```

> **纯 Rust 裁剪与移动端零 C++ 依赖**：`heng-core` 的 Cargo features 为 `default = ["ui", "http", "librime"]`。
> - 桌面端默认构建同时包含 `librime` 与纯 Rust `heng-engine`，可在「设置 → 服务 → 原生 Rust 引擎」中免重启热切换（首次切换自动导出并迁移 Rime 老用户词频）；
> - 桌面纯 Rust 构建：`cargo build --release --no-default-features --features ui,http -p heng-core`（零 `librime` 动态库依赖）；
> - 移动端纯 Rust 构建：`cargo build --release --no-default-features -p heng-core`（零 `librime` / `slint` / `axum` / `tokio`，C ABI 符号集合 100% 一致，可直接交叉编译至 Android / iOS / 鸿蒙）。

**关键点：热路径上没有 IPC。** Windows 侧的 `WeaselServer.exe` 在自己进程内
`LoadLibrary` 加载 `heng_core.dll` 并直接调用 `heng_*` —— TSF DLL 只做事件搬运，
候选窗和 librime 都在服务进程里。HTTP 端口 9371 只给 `heng-cli` 诊断用，
不在输入链路上。

### 2.1 Windows 的特殊之处

宿主 TSF DLL（`weaselx64.dll`）**注入到每个前台应用进程**，这是 Windows 输入法的
机制要求。它的职责限于：收按键、开/关会话、提交文本、报光标矩形。
librime 与候选窗都在 `WeaselServer.exe` 内，该进程直接调用 `heng_*`，按键不经过
任何管道。（上游小狼毫用命名管道把每次按键转发到服务进程，本项目未沿用该结构。）

组字串内的插入点（`inline_preedit: true` 时光标画在宿主应用里）走三段数据：
core 的 `cursor_pos`（UTF-8 字节偏移）由 `RimeWithWeasel.cpp` 换算成 UTF-16 字符
下标，随 `ctx.preedit.cursor=start,end,cursor` 发出；`WeaselIPC/ContextUpdater.cpp`
把它存进 `weasel::Text::cursor`；`WeaselTSF/Composition.cpp` 取组字 range 的副本，
收起至起点、活动端右移 `cursor` 个字符后再收成空区间，交给 `SetSelection`。交出空
区间是必须的：非空区间会被宿主画成选区（拼音前几个字符反色），下一次按键还可能被
替换。三端口径一致——macOS 是 `setMarkedText` 的 `selectionRange`，Linux 是
`text.setCursor(cursor_pos)`。

TSF DLL 内没有服务端的 `logf`，唯一的外部观察窗是 `tsf_log` 写
`%TEMP%\heng-tsf.log`（字段为 preedit 文本、`cursor`、属性个数与落点各步 HRESULT）。
该日志默认关闭，排查时把环境变量 `HENG_TSF_LOG` 设为 `1` 再复现；开关是静态变量，
只读一次，已启动的宿主进程需重启才会读到。

插入点与高亮段分开存（`Text::cursor` 独立于 `TextAttribute::range.cursor`）：
preedit 不画选中阴影时 sel 区间是零宽的，`start == end` 的区间按约定不生成
`HIGHLIGHTED` 属性；光标若只挂在高亮段上会随之丢失，TSF 侧拿不到下标只能
`Collapse(TF_ANCHOR_END)`，插入点钉在串尾。librime 在光标跨过分节时会重排
preedit（`nihao` ↔ `ni hao`），此时表现为文字在变、光标不动。

### 2.2 候选窗的 z 带与 uiAccess（Windows）

Windows 8 起顶层窗口按 z 带分组，band 号大的整带压在号小的之上，`SetWindowPos`
只在同一带内调整前后关系。实测数据：

| 窗口 | 带 |
|---|---|
| 任务栏搜索面板（`SearchApp.exe` / `Windows.UI.Core.CoreWindow`） | 13（ZBID_IMMERSIVE_SEARCH） |
| 普通应用窗口、任务栏、输入框宿主 | 1（ZBID_DESKTOP） |
| 带 uiAccess 令牌的进程创建的窗口 | 2（ZBID_UIACCESS） |

带号大小不等于前后关系：band 2 排在各 immersive 带之上。同样落在搜索面板矩形
内的候选窗，band 1 被面板盖住，band 2 正常显示。普通进程用
`CreateWindowInBand` 建 2 带返回 `ACCESS_DENIED`，`SetWindowBand` 调用一律失败。

候选窗与字母区因此优先按 2 带创建（`core/src/ui/backend_win.rs` 的 `window_in_uia_band`），
失败回退桌面带。2 带要求四个条件同时成立：

| 条件 | 由谁满足 |
|---|---|
| 清单 `requestedExecutionLevel uiAccess="true"` | `third_party/src/weasel/uia-sign.ps1`（构建末尾写入） |
| Authenticode 签名且链到机器级受信根 | 同上签名 + `tools/weasel-uia-install.ps1 -CertPath` 导证书 |
| 可执行文件位于普通用户不可写的目录 | 装到 `C:\Program Files\HengIME` |
| 由 shell 启动 | `weaselx64.dll` 拉起服务时经 `explorer.exe` 转发；另有 `HKCU\...\Run\HengServer` 登录自启 |

带 uiAccess 清单的 exe 拒绝由非受信进程启动（`CreateProcess` 直接
`ACCESS_DENIED`，计划任务报 `ERROR_ELEVATION_REQUIRED`），所以 TSF 侧不能直接
拉起 `WeaselServer.exe`。`weaselx64.dll` 与服务的自我重启都先请 `explorer.exe`
转发，只在转发失败（explorer 未运行）时才直接启动；直接启动的服务功能正常，
但令牌落不下来，候选窗留在桌面带，靠改位置避开宿主浮层。

桌面带下的回退：定位候选窗前检查前台窗口是否处于更高的带，若两者矩形相交就把
候选窗挪出该矩形（优先横移到侧边，其次上下，最后夹进显示器工作区）。

---

## 3. core 内部

| 文件 | 职责 |
|---|---|
| `engine/mod.rs` | librime 绑定封装、会话管理、`redeploy()` |
| `engine/rime_ffi.rs` | 手写 FFI 声明（对照 librime 1.17.0 的 `rime_api.h`） |
| `global.rs` | 全局引擎 + 会话表 + 行为统一层（传播策略/app_options/开关记忆） |
| `capi.rs` | C ABI，92 个 `heng_*` 导出，`abi_version = 11` |
| `ui/` | 候选窗与设置窗的 Slint 场景（`scene.rs`）、平台后端（`backend_{win,x11,mac}.rs`）、截图（`shot.rs`）、设置窗（`settings_ui.rs`）与事件分发 |
| `settings.rs` | 读配置（config API v4）/ 写配置（直接改 patch 文件） |
| `settings_http.rs` | 进程内设置页 HTTP 服务（127.0.0.1 随机端口 + 随机 token，复用 `heng-settings-core`） |
| `sync.rs` | 用户词库同步：配置/状态、`installation_id` 接管、timer 线程、拉取-导出-上传编排 |
| `server.rs` | 本地 HTTP，诊断用 |

**ABI 是手写的**，没有 IDL 代码生成。改 ABI 时必须三处同步：
`core/include/heng.h`、`core/src/capi.rs`、`patches/windows/heng.def`（控制 Windows 导出表），
三者符号集合由单测 `capi::abi_consistency_tests::capi_header_and_def_symbols_match` 自动校验。
导出数变了还要重建 `third_party/src/weasel/lib64/heng.lib`（导入库不跟随 dll 更新）。

### 3.1 UI 后端

候选窗用 Slint **软件渲染**，产出预乘 BGRA 的 `Argb` 帧缓冲，平台后端只负责搬帧：

| 平台 | 后端 | 关键做法 |
|---|---|---|
| Windows | `win_backend` | `WS_POPUP \| NOACTIVATE \| TOOLWINDOW` + `UpdateLayeredWindow(ULW_ALPHA)` |
| Linux | `x11_backend` | X11/XWayland，override-redirect 窗口 |
| macOS | `mac_backend` | NSPanel 贴帧：窗口操作经 `heng_set_window_handler` 回调交 squirrel 主线程执行（AppKit 要求主线程，UI 线程是 core 自 spawn 的 Rust 线程） |
| Android / iOS / 鸿蒙 | 不适用 | 移动端不使用 Slint 后端：候选窗与键盘 UI 由宿主原生框架渲染 |

三个后端都只做两件事：`blit`（搬帧）和 `poll_events`（非阻塞泵事件）。
**没有后端时引擎与会话仍可正常工作**，只是没有自绘候选窗。

移动三端不接入 Slint 后端。键盘 UI 与候选栏由宿主原生框架绘制（Android View、
UIKit、ArkUI），外壳经 `heng_get_context` 取候选快照后填入；`heng_ui_sync` /
`heng_ui_hide` / `heng_settings_show` 等 UI ABI 在移动端编译时不链接平台后端，
调用静默 no-op。

窗口属性（置顶、不抢焦点、点击不激活系统）已真机验证：Windows 用原生窗口样式位
（`NOACTIVATE`），连 `WM_MOUSEACTIVATE` 都不会收到；Linux 靠 override-redirect。

### 3.2 行为统一层

「六端行为一致」不靠各端自觉，靠 `global.rs` 里的三件事：

- **传播策略** `propagation.policy`：`global`（当前分发配置，一次切换广播到
  全部会话）/ `per_app`（同归属应用内广播）/ `per_session`（只改当前会话），
  对齐 fcitx5-rime 的 `SharedStatePolicy` 三档。设一次，六端都听。
- **按应用初始选项** `app_options.<app_id>.<option>`：外壳上报 `app_id` 后，
  core 只在新建会话时套用一次。当前配置为空，六端不做按应用覆盖。
- **跨重启开关记忆**：写入 `<user_data_dir>/heng_options.yaml`，随每次
  `heng_set_option` 更新。

`heng_set_session_owner` 只登记会话归属，不重放选项。Windows 外壳每个窗口
一个会话、每次焦点变化都调这个入口，另两端外壳不调；初值重放放在这一步会让
切换应用时把刚切好的状态覆盖回持久化值。传播只作用于
`APPLICABLE_OPTIONS` 名单内的状态开关，`inline_preedit` / `soft_cursor` 等
显示选项由外壳按会话刷新。

这三项的配置文件是 `config-center/shared/heng.yaml`，由 `config-center/deploy.sh`
分发，Engine 启动时自动部署进 staging。**外壳不实现任何一项。**

### 3.3 软键盘的按键投递

软键盘窗口由 core 自绘（`VkbdWindow`，与候选窗同一套软件渲染 + 分层贴帧），
窗口样式带 `NOACTIVATE`：点击不改变前台窗口，用户正在输入的应用保持前台。
按键投递通路按平台分三种：

| 平台 | 通路 | 实现 |
|---|---|---|
| Windows | 系统输入队列 | `win_backend::send_key` 以 `SendInput` 注入虚拟键事件（按下/释放成对，修饰键按需按下与释放），事件落到前台应用，宿主输入法按普通按键处理 |
| macOS | 外壳按键回调 | `heng_set_key_handler` 注册的回调，按键喂进外壳自己的 `ProcessKeyEvent` 链 |
| Linux | 系统输入队列（uinput） | 插件写 `/dev/uinput` 建虚拟键盘（`HengIME Virtual Keyboard`），按 keysym→evdev keycode 发真实按键；注入事件由合成器投给焦点窗口，Wayland 原生的 Chrome/Electron 也收得到。`/dev/uinput` 不可写时退回 `InputContext::keyEvent` → `forwardKey`：文本类按键（字母/数字/符号/退格）仍可用，方向键/F 区在 Wayland 原生客户端会丢 |

两条通路都让按键经过宿主侧的输入法，于是预编辑显示在输入框内、上屏插在光标处、
候选窗锚点取自宿主的真实光标。core 在本进程喂 librime 得到的是 core 内部的组合，
宿主收不到任何输入法状态：候选窗停在另一个应用留下的旧光标位置，上屏文本也没有
可插入的位置。

注入的是虚拟键而非字符：`KEYEVENTF_UNICODE` 到宿主时是 `VK_PACKET`，输入法不参与，
中文打不出来。布局反查用 `VkKeyScanW`，扫描码用 `MapVirtualKeyW`；字母键的 Shift
位按 `GetKeyState(VK_CAPITAL)` 取反，否则系统 CapsLock 开着时 `VK_A` 无 Shift 会出 `A`。

中英切换改的是会话的 `ascii_mode` 选项（`heng_set_option`，按传播策略广播），
不是一次按键：软键盘与宿主之间没有回执，送一次 Shift 单击要等宿主处理完、外壳
再 sync 回来才知道新状态，这中间键帽与标点显示都还是旧的。改完当场按 rime 的
`punctuator/full_shape` 首项刷新标点键帽：中文模式下 `[` 显示「、`]` 显示 」、
`\` 显示 、，英文模式下恢复 ASCII 标签。送出的键码不变，上屏字符仍由 rime 的
punctuator 决定。没有可用会话时只改显示，下一次 sync 以 rime 的状态为准覆盖回来。

切换的取值是会话当前的 `ascii_mode`（`heng_get_option`），不是本地标记取反：
`ascii_mode` 会持久化到 `heng_options.yaml`，而 UI 线程新起时本地标记是默认值，
两者可能相反，照本地翻会出现「点「中」反而变英文」。

窗口拖动带：非键区域一律交给系统做窗口移动（`WM_NCHITTEST` 返回 `HTCAPTION`），
键区与右上角 ✕ 返回 `HTCLIENT` 交给 Slint。键矩形按布局常量算出
（`x = 8 + k.x*11`、`y = 34 + k.y*47 + (k.y>0 ? 14 : 0)`、`w = k.w*11 - 3`、
`h = k.h*47 - 3`，逻辑像素），刷新键帽时一并发布给窗口过程；键矩形尚未发布时整窗
返回 `HTCLIENT`，避免把键当成拖动带导致键盘点不动。

Linux 使用 uinput 需要一次系统放行（否则 `[heng] uinput 不可用` 并退回 forwardKey 通路）：

```
echo 'KERNEL=="uinput", MODE="0666", OPTIONS+="static_node=uinput"' | sudo tee /etc/udev/rules.d/99-uinput-heng.rules
sudo udevadm control --reload-rules && sudo udevadm trigger && sudo modprobe uinput
```

keysym 约定：core 软键盘把 ↓/→ 定义成 `0xFF53`/`0xFF54`（与 X11 的 XK_Right/XK_Down 相反，
macOS/Windows 外壳按同一约定映射）；Linux 外壳在入口把这两个值换算成标准 keysym，再做
evdev 映射，否则会出现「右键按下键、下键没反应」。

修饰键行按平台分两套排列：Windows 是 `Ctrl Win Alt … Alt Win`，Win 在 Ctrl 与 Alt
之间；macOS 是 `Ctrl Option Command … Command Option`。锁存（键帽高亮、下一个键拼接
修饰位）在 Windows 上只给 Ctrl 与 Alt，Win 走普通键通路（`0xFFEB` → `VK_LWIN`
按下/释放）：一次点击就是一次 Win 敲击，弹出开始菜单，不会把后续字符拼成 Win
组合键。macOS 的 Command 仍需锁存，`⌘⇧4` 这类组合靠它按出来。

目标进程完整性级别高于服务进程时（例如管理员终端），`SendInput` 被 UIPI 丢弃，
`heng-ui.log` 记录实际发出条数。

### 3.4 区域截图

Linux 走「portal 冻结 + core 自绘选区」：外壳先用 `org.freedesktop.portal.Screenshot`
（`interactive=false`，GDBus 常驻到 Response）抓一张全屏 PNG，交给 core
`heng_shot_begin`；core 显示全屏覆盖窗（第 6 个 Slint 窗口，override-redirect 置顶）
展示冻结画面，拖拽选区后点「完成」裁剪并编码成临时 PNG，回调
`heng_set_shot_handler` 注册的外壳函数；外壳负责复制到桌面
（`~/桌面/衡截图-<时间>.png`）、放剪贴板（优先 `wl-copy`，缺失时退回
`python3-gi` + Gtk 剪贴板常驻 120s）并发通知。Wayland 下第三方进程不能直接读屏，
这是唯一不经过系统截图 UI 的路径。

选区左上角有一条信息条（对齐 macOS `infoBar`）：左边是 `宽 × 高`，右边是圆角滑杆
（0–100），圆角会同时作用到选区描边和导出图的四角（导出时把角外像素 alpha 清零）。
点 `宽 × 高` 会在这条上方再弹一条输入条（宽/高两个输入格 + 确认），按左上角为锚点改尺寸。
输入条和整个截图会话的键盘都由一个 1×1 的**普通窗口**接管：覆盖窗是
override-redirect，合成器不给它键盘焦点，X 侧 grab 也收不到物理按键；临时激活一个 1×1
普通窗口（`_NET_ACTIVE_WINDOW`）就能让 XWayland 成为活动客户端，按键经 X 焦点送到它，
收起时 unmap 焦点自动回到原窗口。

工具条按 macOS `ScreenshotOverlay` 分三级，全部在 Slint 覆盖窗里自绘：

| 级别 | 内容 |
|---|---|
| 一级 | 形状 / 箭头 / 画笔 / 文字 / 马赛克 ｜ 撤销 / 取消 / 保存到文件夹 / 剪贴板+桌面 |
| 二级 | 按工具切换：形状（矩形·圆·线 ＋ 外框/粗细/填充）、箭头与画笔（粗细＋颜色）、文字（字色/填充/字号）、马赛克（马赛克·模糊 ｜ 涂抹·框选 ＋ 像素大小） |
| 三级 | 颜色板（11 个预设色 ＋ 末位彩虹格打开自定义取色；填充目标多一格「无填充」）|
| 四级 | 自定义取色：饱和度/明度方块（底色调 + 白/黑覆盖贴图）、色相条、色块预览与 #RRGGBB 色值 |

渐变不用 Slint 的 `@linear-gradient` —— 本项目的软件渲染路径下它画不出来（实测整块透明），
改为把彩虹 / 白→透明 / 透明→黑三张很小的 PNG 贴在矩形里（`core/src/icons/grad-*.png`）。

#### 截图取字（Linux）

一级条的「取字」把选区按当前注释/圆角合成成图，然后：

- core 把 PNG 写到临时文件，经 `heng_set_ocr_handler` 交给外壳；同时把选区图作为预览放进结果面板
- 外壳 `dlopen` `libheng_ocr.so`（独立 workspace `ocr/`，tract 直接跑 ONNX，PP-OCRv4 det/rec），
  模型目录按 `HENG_OCR_DIR` → `~/.local/share/heng/ocr` → `~/.local/share/fcitx5/heng/ocr` 查找，
  识别结果以 JSON 经 `heng_ocr_result` 送回
- 结果面板把截图覆盖窗**缩成面板大小并挪到屏幕中央**（背后露出桌面，等价 macOS 的独立 NSPanel），
  带标题栏「文字提取」（可拖动）+ 关闭钮；左侧预览图，右侧文字区可滚动（Flickable，对应 NSScrollView），
  左下 复制 / 保存 / 重新识别 / 关闭；Esc 也能关（覆盖窗的键盘捕获窗仍接管着键盘）
- 复制走 `heng_set_text_handler`（action 20）由外壳写剪贴板，保存写到桌面「衡取字-<时间>.png」
- 模型空闲 90 秒自动卸载（对齐 macOS HengOCR），有新的识别请求就顺延
- 模型与 macOS 共用 `platforms/macos/data/ocr`，`dev-install.sh` 会同步到用户目录

图标是编译进 core 的 2x PNG（`core/src/icons/`）：箭头 / 画笔 / 撤销由 macOS 补丁里的
1024 坐标系 NSBezierPath 用 cairo 抗锯齿渲染，形状、A、马赛克、红叉、下载箭头、绿勾按同样
的坐标与线宽绘制 —— 1x 屏上不再是锯齿矢量。注释放笔时把当前二级参数（颜色、线宽、形状
种类、填充、块大小、涂抹/框选、模糊）一起记进 `ShotAnn`，确认时按这些参数合成到裁剪图。

#### 设置助手（Linux）

「设置 / 关于」优先拉起独立助手 `heng-settings`（settings-app，wry + 内嵌 HTML，与 macOS 同一套页面）：
外壳按 `HENG_SETTINGS_APP` → `~/.local/bin/heng-settings` → `PATH` 查找，带
`--user <user_dir> --shared <shared_dir> [--page about]` 拉起，找不到才回落到 core 的 Slint 设置窗。
助手与输入法进程通过 `user/.heng/cmd`（option/theme/service/sync）、`sync_login`/`sync_login_result` 通信；
单实例靠 `user/.heng/settings.sock`：第二次启动把 `show` / `page:<id>` 写进去，已有实例显示并切页后退出。
「个人中心 → 管理后台」不出 IPC 到输入法进程：助手自己读 `.heng/sync.yaml` 的 `server_url` 与
`token`，先向 `POST /api/account/session` 换一枚不绑设备的后台令牌（换不到退回同步令牌），
再拼 `<server>/admin#t=<token>` 交给系统浏览器（Windows 走 `rundll32 url.dll,FileProtocolHandler`，
参数不过 cmd 词法，URL 里的 `#` 不会被截断）。

Linux/WebKitGTK 上要把这套页面跑起来，踩了下面这一串（都已落在 `settings-app` 里）：

1. `GDK_BACKEND=x11` + 清 `WAYLAND_DISPLAY`：Wayland 下 wry 抛 `UnsupportedWindowHandle`
2. `WEBKIT_DISABLE_COMPOSITING_MODE=1` / `WEBKIT_DISABLE_DMABUF_RENDERER=1`：XWayland 没有 DRI3，加速合成失败会整页白底
3. WebView 要挂到 tao 的 `default_vbox`（`build_gtk`），`build(&window)` 在这套环境里挂不上去
4. `load_html` 加载不出内容（整页 about:blank），改成把 HTML + 内联脚本写进临时文件用 `file://` 加载；
   脚本必须插在 `</body>` 之前并等 `DOMContentLoaded` 再跑，否则 `getElementById` 拿到 null
5. **wry 0.58 的 GTK IPC 在 WebKitGTK 2.52 上收不到消息**：JS 侧 `window.ipc.postMessage` 不报错，
   Rust 侧 handler 从不触发（原生 WebKitGTK 的同名接口是好的，问题在 wry 的注册路径）。
   改为自己在 WebView 的 `UserContentManager` 上 `register_script_message_handler("hengipc")` +
   `connect_script_message_received`，并用初始化脚本把 `window.ipc` 指到这条通道；
   回包仍走 wry 的 `evaluate_script`（`window.__reply(id, payload)`，这条是通的）

两个 Linux 特有的坑：WebKitGTK 在 Wayland 下走 wry 会抛 `UnsupportedWindowHandle`，所以启动时强制
`GDK_BACKEND=x11`、清掉 `WAYLAND_DISPLAY`（本项目其余 UI 本来就在 X11 上）；另外 fcitx5 不处理 SIGCHLD，
`posix_spawn` 出来的助手/剪贴板进程退出后会留 `<defunct>`，`spawn_detached` 给每个子进程配一个 `waitpid` 线程回收。

#### Windows 外壳

菜单「截图」的区域截图不经过 core：Windows 侧在 `WeaselServerApp.cpp` 的 `shot`
命名空间，macOS 侧在 `platforms/macos/sources/HengWindowRenderer.swift` 的
`ScreenshotOverlay`，两端各持有一份覆盖窗。core 只提供同进程的候选窗与工具窗，
不参与截屏；软键盘「截屏」功能键（`ks == -6`）由 core 转投同进程外壳的注册消息，
Windows 侧落在消息窗 `heng_shot_host`，macOS 侧直接调用
`ScreenshotOverlay.shared.begin()`。

覆盖窗先冻结整块虚拟屏幕：依次以 `GetDC(NULL)` / `CreateDC(DISPLAY)` /
`GetDC(GetDesktopWindow())` 作源，每源先试 `CAPTUREBLT`（把分层窗口也拍进来）、
被拒则退 `SRCCOPY`；全部失败时延后 250ms 再走一轮。目标位图按物理像素建在虚拟
屏幕矩形上，多屏（含负坐标）一次覆盖。压暗层在建窗时一次生成：1×1 黑色位图经
`AlphaBlend` 的常量 alpha 拉伸铺满整屏。`src_bmp` 与 `dim_bmp` 自建帧起保持选入
各自的内存 DC，直到覆盖窗释放；压暗层、`WM_PAINT` 与确认时的合成输出都以这两个
DC 作为 `BitBlt` 源。重绘时把压暗版铺进合成缓冲、选区按原亮度盖回、绘制注释与
两级界面，最后一次 `BitBlt` 贴到窗口 DC；合成缓冲或压暗层建不出来时分别退回
直接画窗口 DC 与用原图铺底。`shot::layout()` 以 96dpi 设计稿计算全部界面矩形，
返回前按覆盖窗 `GetDpiForWindow` 的结果统一放大到物理像素；圆角半径、Pen 线宽、
字号、图标偏移、SV 取色位图与滑杆内边距走同一套 `U()` / `Uf()` 换算。命中检测、
输入面板矩形与取色比例直接消费放大后的物理矩形，选区与注释仍按屏幕物理像素绘制。

选区支持 8 个把手缩放、选区内整体平移、方向键逐像素微调、信息条里的宽高精确
输入，以及窗口级截图：`GetTopWindow` / `GetWindow(GW_HWNDNEXT)` 枚举可见窗口
矩形，鼠标悬停时高亮并一次框住整个窗口。选区小于 4px 时确认不生效。

界面锚点与 macOS `ScreenshotOverlay` 一致：宽高 / 圆角信息条左对齐选区左边缘，
默认在选区上方外侧，上方空间不足时落回选区内部顶端；一级工具条右对齐选区右
边缘，默认在选区下方外侧，下方空间不足时移入选区内部贴底边；二级工具条默认
在一级条下方，色板与涂抹粗细菜单默认在各自锚点下方，放不下时翻到锚点上方；
自定义取色器贴面板右上角向上弹出，宽高精确输入优先排在信息条上方。mac 侧用
AppKit 左下原点，Windows 侧按 `top = vh - (minY + height)` 换算，两端视觉位置
一致。

注释工具有 8 种：自由笔、箭头、矩形、椭圆、直线、马赛克笔、马赛克框选、文字。
两级工具条按一级分类（形状 / 箭头 / 画笔 / 文字 / 马赛克）展开二级项：形状细类、
描边与填充切换、11 个预设色与自定义 HSV 取色器（显示 hex）、线宽 / 字号 /
马赛克块 / 圆角滑杆、文字颜色与底色、涂抹与框选切换、像素化与模糊切换。
「无填充」在二级条上不铺色块，只画描边加一条红斜线（mac 在 `textFill == nil` 时的画法），
色板里对应第一格；此时选中环画在那一格上，任何一个预设色都不加环。
马赛克在 32bpp DIB 上按块求均值重填，模糊走三次可分离盒式滤波近似高斯；
轨迹用 `HRGN` 裁剪，矩形用 `Gdiplus::Region` 裁剪。40 步撤销 / 重做由
`Ctrl+Z` / `Ctrl+Shift+Z` / `Ctrl+Y` 驱动。

工具条图标与 macOS 共用同一份 1024×1024 SVG 路径数据：箭头、画笔、撤销由两端
各自的绘制后端等比映射填充，其余图标是同一套线稿参数（圆角方框加圆、A 形文字、
3×3 棋盘、红色 ✕、下载箭头、绿色 ✓）。色块、下拉箭头与色板格子按圆角绘制，
选中色外扩白色圆环；鼠标停在工具按钮上时显示名字气泡。

线稿图标的坐标以按钮中心为原点给出，两端各自换算。macOS 用 AppKit 的左下原点、
y 轴向上，GDI+ 用左上原点、y 轴向下，因此同一组偏移在 Windows 侧只对 y 取反、
x 保持不变：A 形的三点为 `(cx-6, cy+6.5) → (cx, cy-6.5) → (cx+6, cy+6.5)`，横杠落在
`cy+1`；放大镜手柄自圆心右下 `(ex+2.6, ey+3.4)` 伸到 `(ex+7.2, ey+8.0)`；✓ 为
`(cx-6, cy) → (cx-1.5, cy+5) → (cx+6.5, cy-5)`；⤓ 的底杠在箭头下方 `cy+6.5`。
左右对称的图元（✕ 的两撇、⤓ 的竖线与底杠）取反后视觉不变。线宽 1.4–2.6、
圆头端点与圆角连接两端一致。

名字气泡的宽度取文字实测宽度加两侧各 7px，高度取文字高度加 8px（下限 20px），
与 macOS `HengWindowRenderer.drawBars` 的 `ts.width + 14`、`ts.height + 8` 同口径；
文字在气泡内上下左右居中。实测用 `Gdiplus::MeasureString` 配
`StringFormat::GenericTypographic()`，后者去掉通用排版附加的行距与字距。

注释命中在工具条命中之后优先于绘制：自由笔与马赛克笔是连续落笔，不参与选中；
其余工具下命中已有注释即选中并拖动，不在该注释内部起新图形。直线与箭头按点到
线段的距离命中，文字按文字实测包围盒命中（左上角取 `pts[0]` 向左上各扩 4px，宽度取 GDI+
实测文字宽、高度取行高，不能用字号倍数估——中文一个字几乎等于字号，估出来的盒子只盖住
前两个字），其它按外扩描边后的包围盒命中，后画的优先。
选中注释画蓝色虚线框。光标按位置切换：工具条与弹层、注释、拖动中的选区为手形，
8 个把手为对应方向的缩放光标，其余为十字。

选区确立后，点选区外的空白只取消注释选中，不塌缩选区、不重新框选，与 macOS
`ScreenshotOverlay.mouseDown` 在该位置直接返回一致；重新框选先按 Esc 取消覆盖窗。
双击只用于二次编辑文字注释，不承担确认：macOS 的 `clickCount >= 2` 只在命中文字注释时
被使用，确认走回车与工具条 ✓。

宽高精确输入面板的两个输入框自绘，`size_buf[2]` 保存宽高文本、`size_focus` 标记
当前编辑的那一个，文本由 `draw_text()` 在圆角深色底板上同时做水平与垂直居中，
与 macOS `NSTextField` 的视图内文本排布一致；当前编辑框用蓝色描边标出。键盘由
覆盖窗的 `WM_KEYDOWN` 统一处理：数字、小键盘数字、小数点、退格、删除、Tab 与
左右方向键切框、回车应用、Esc 关闭。面板布局在 `input_mode` 置位后重算，布局函数
只在该状态下生成输入框矩形。面板开着时按键不穿透到截图确认或取消；点输入框切换
`size_focus`，点面板外宽高面板关闭、文字注释提交。

文字注释在覆盖窗里就地编辑，按键不经过 TSF，而是走 core 自己的会话。覆盖窗所在的
进程同时是 librime 所在的服务端，TSF 一旦被注入进来，宿主的取词请求（阻塞式管道
请求-响应）与同进程的管道线程互相等待，主线程回不到消息泵，服务进程停摆，加载该 TSF 的
宿主一并卡在请求上。文字编辑因此不进 TSF：覆盖窗开一个专用会话
（`heng_start_session("heng-shot-text")`），按键喂给 `heng_process_key_ex`，组合串与候选
由 core 直接返回，候选窗交给 `heng_ui_sync_ex` 由 core 的 UI 线程绘制。Linux 端同一套做法。

按键映射按 librime 的 X 键码：字母取小写键码、Shift 走掩码位，标点取未加 Shift 的字符，
Return / BackSpace / Tab / Escape / Delete / Home / End / 方向键取 `0xFFxx` 区。组字期间
所有键都先进核心，选词、翻页、退格由 librime 决定；未组字时方向键与退格由外壳处理，
可打印键先问核心、核心不接再按当前键盘布局的字符直接插入。Esc 有组字串时先撤组字，
再按一次才退出编辑。

编辑框按 macOS 的 NSTextView 配置——字号与提交后渲染同一个值（`max(12, font_size)`，
`UnitPixel`），高度是行高加 8px、下限 20px，宽度取已上屏文字与组字串的实测宽度加 8px
内缩加 10px 余量（下限 90px），随输入实时重算。文字的左上角就是点击锚点，编辑框从这个
锚点向外扩 4px，与已落地注释的绘制矩形是同一个：注释的文本用 `DrawString` 的 `PointF`
重载落笔在 `pts[0]`，填充块取 `pts[0]` 向外扩 4px，命中盒同尺寸，三者重合，提交前后文字
不移位。文字用 GDI+ 的 `MeasureString` / `DrawString` 度量与绘制，与落地的注释同一口径。
有填充色时按填充色铺底，无填充时直接压在压暗后的画面上。组字串画在插入点并加
下划线，光标是一条实心竖条（宽 2px 逻辑值，按 DPI 放大，取当前字色）。竖条而非 1px
线：1px 线在 `AntiAlias` 下会被摊成两列半透明像素，150% 缩放下比字形笔画细一半，
压在压暗的画面上几乎与背景融在一起，光标横移十几像素视觉上也像没动。组字期间光标
位置取自 core 的 `cursor_pos`（组合串的 UTF-8 字节偏移，取前 N 字节转成 UTF-16 后
按字符数定位），左右键因此能在拼音串内部移动，候选窗锚点也跟这个位置走；不读这个
字段时 preedit 内的光标没有视觉反馈，按左键看起来像「移到第一个就卡住」。macOS 侧是
`stringIndex(utf8Offset:)` 换算、Linux 侧 `text.setCursor(cursor_pos)`，三端口径相同。
librime 在移动光标时会把组合串重新格式化——光标所在的分节处插入分隔空格（`nihao`
与 `ni hao` 互相切换），所以按键后 `preedit` 字符串本身也可能变，不能只当 `cursor_pos`
在动而按旧串定位。组字串按光标拆成前后两段分别绘制、光标落在分段处的那个 x 上；
`MeasureString` 会吃掉串尾空格（`"ni "` 与 `"ni"` 同宽），分段推进与光标落点共用同一个
度量，两段因此不会错开。

编辑期间正在编辑的那条注释不参与常规注释绘制（`draw_annotations` 按 `editing_index`
跳过），只由编辑态绘制一次。注释里的文本此时仍是旧内容，两处同画会出现一份旧文本与
一份编辑框内文本重叠、落点又差几像素的双影。

中英切换由外壳自己判：Shift 按下期间没按过别的键、松开时取反会话的 `ascii_mode`
（该选项全局传播，取值先问会话再取反，不按本地镜像猜），切换时作废尚未上屏的组字串。

回车提交（组字中回车先把组合串原样上屏）、Esc 取消、点编辑框外提交；提交时组字串若有剩
余先按其首选上屏。点编辑框外的那一次点击在提交之后继续按原位置分派——工具条、色板、选区
都按这次点击处理，不额外消耗一次点击（macOS 的 `mouseDown` 先 `finishTextEditing` 再走
后续分支）。落地后该条进入选中态，原本有文字而改空则删除该条，连点两次已有文字（同一条注释、位置相差 5px 内、间隔在系统双击时间内）按它自己
的字色 / 字号 / 填充重新进入编辑。这次判定不走系统 `WM_LBUTTONDBLCLK`：第一次按下会起
拖动并 `SetCapture`，捕获状态下的第二次按下不保证收到双击消息，所以由外壳按
「时间 + 位置 + 同一条注释」自己判。点编辑框内部移动光标（按字符前缀宽度取最近边界）。

确认、保存到文件夹、文字提取三个动作在合成之前先把编辑态落地（`text_apply`）：合成读的是
注释列表，编辑中的文本还在编辑缓冲区里，不落地会按旧内容出图。

服务进程保留启动时的 `ImmDisableIME(-1)`：文本输入不经过该进程的 TSF，无需放开。

确认（回车或工具条 ✓）时把选区合成为一张 32bpp top-down DIB：铺原图、叠加注释、
按圆角半径把四角 alpha 清零，再以 24 位 `CF_DIB` 与 32 位 `CF_DIBV5` 两种格式
进剪贴板（32 位 DIB 的全零 alpha 会被多数接收方当透明图，`CF_DIBV5` 保留圆角
透明区域），由 GDI+ 编码 PNG 存到 `桌面\衡截图-<年月日-时分秒>.png`（桌面路径取
`SHGetSpecialFolderPathW`，兼容 OneDrive 重定向）。工具条的 ⤓ 走「保存到文件夹」，
只写选定目录，不进剪贴板也不写桌面。剪贴板所有权挂在常驻消息窗上，覆盖窗随即
销毁。Esc 分级退出（先收起二级面板，再取消覆盖窗），右键 / 右上角 ✕ 直接取消；
3 分钟看门狗保证覆盖窗一定退出。

工具条的第 2 个动作是取字。覆盖窗先把选区按所见即所得合成（原图、注释、马赛克、
圆角，与确认导出同一份 `composite`），编码成内存 PNG，再关覆盖窗、开结果面板。
推理在 `ocr/` 这个独立 Rust workspace 里完成：`tract-onnx` 解释 Paddle det / rec
两个 ONNX 模型，`cdylib` 导出纯 C ABI（`heng_ocr_load` / `heng_ocr_ready` /
`heng_ocr_recognize` / `heng_ocr_free` / `heng_ocr_unload` / `heng_ocr_error`）。
它不能并进根 workspace —— `tract-onnx` 对 `half` 的版本要求与 slint 1.18 冲突。
Windows 与 macOS 加载同一份推理代码和同一套模型文件（`platforms/macos/data/ocr`，
构建时复制到 `data\ocr\`），结果 JSON 为
`{"width","height","lines":[{"text","x","y","w","h","conf","dconf"}]}`。

外壳按需加载：覆盖窗建好后 300ms 触发一次预热（错开建窗的 I/O 高峰，模型加载放在
后台线程，不挡覆盖窗的绘制与鼠标响应），面板关闭后起 90 秒计时，到点卸载模型并
`FreeLibrary`，下次取字重新映射 dll 与模型。识别同样在后台线程，整段持有 dll 的锁，
结果以 `WM_APP + 0x51` 投回主线程；面板持有一个递增的作业号，换图或重新识别时按号
丢弃过期结果。

结果面板与 macOS `TextResultPanel` 对应：左栏图片等比居中预览、下方是复制 / 保存 /
重新识别 / 关闭四个按钮，右栏是只读文字区（`ES_MULTILINE | ES_READONLY`），识别
期间藏起文字区，改在文字区居中显示 8 点转圈 + 「识别中…」——转圈是 20×20 盒内的
8 个 4px 圆点，90ms 顺时针走一格、越靠前的点越亮（每格暗 0.12），整组 88×20 居中，
与 macOS `DotSpinnerView`、Linux 的 Slint `ocr-waiting` 同一组坐标与节奏；空结果与失败同样在文字区居中显示一行灰字。复制优先取文字区里选中的范围，
没有选中则取全部；保存写 `桌面\文字提取-<年月日-时分秒>.png`，存的是选区图而不是
文字；Esc 关闭。面板尺寸按客户区口径计算（预览区宽度取工作区的 46%，夹在 520 与
960 之间；高度取 56%，夹在 340 与 640 之间，与 macOS 同一组系数），再经
`AdjustWindowRectExForDpi` 反算窗口尺寸居中显示。

面板是标准窗口加系统控件，浅色主题下标题栏、按钮、只读编辑框的滚动条全是白底，
与深色内容区割裂。标题栏走 DWM 的沉浸式深色（Win10 1809+ 用属性 20，失败退回 19；
Win11 另用 `DWMWA_CAPTION_COLOR` / `DWMWA_TEXT_COLOR` / `DWMWA_BORDER_COLOR` 指定
纯色，与内容区同一个底色），四个按钮改自绘（`BS_OWNERDRAW` + `WM_DRAWITEM`：先把
按钮矩形整块刷成内容区底色，否则圆角外侧会露出系统用浅色背景刷擦过的四个白角；再
画圆角深色块、细边框与居中文字，按下比常态更暗、悬停更亮。系统按钮没有 hot 状态，
hover 靠子类化追踪 `WM_MOUSEMOVE` / `WM_MOUSELEAVE`）。

只读编辑框的滚动条自绘：EDIT 不带 `WS_VSCROLL`，文字区右缘留一条空白由面板画。
系统的滚动条由视觉样式绘制，`DarkMode_Explorer` 只把滑槽与滑块换成深色，上下两个
箭头仍是旧主题的浅色位图；在非客户区上覆盖绘制又会被系统的后续重绘冲掉。因此改成
在客户区里画：槽 `RGB(24,24,27)`、滑块 `RGB(96,96,106)` 圆角、没有箭头，与 macOS 的
overlay 滚动条一致。几何按 `EM_GETLINECOUNT` / `EM_GETFIRSTVISIBLELINE` 与字体行高
换算可见行数，滚动交给 `EM_LINESCROLL`（该 API 不需要 `WS_VSCROLL` 也生效，已用
Win32 探针验证）；点滑槽空白翻页，拖滑块由面板的 `WM_LBUTTONDOWN` / `WM_MOUSEMOVE`
处理，滚轮在 EDIT 的子类化回调里按行滚动，键盘与光标引起的滚动同样在回调里让面板
重画那一条。`dwmapi` 与 `uxtheme` 各只用到一两个函数，按需 `LoadLibrary` +
`GetProcAddress`，不改链接项。

面板整帧画在离屏位图（`back_dc` / `back_bmp`，按客户区尺寸重建）上，画完一次性
`BitBlt` 到窗口 DC。转圈每 90ms 推进一格，直接画到窗口 DC 时「填底 → 缩放预览图 →
画点」三步依次呈现，中间态可见即为闪烁；离屏缓冲让每帧原子呈现。定时器只失效转圈
占的那一条（`panel_wait_rect`：88×20 居中盒加右侧标签），不整块文字区重绘，预览图的
bicubic 缩放因此不必每 90ms 重跑一遍。

菜单命令经命名管道在 IPC 的 IO 线程上派发，那条线程处理完一次命令就结束，线程
退出连带着销毁它创建的窗口（`WM_DESTROY` 也不再投递）。`shot::request()` 因此
把命令以 `RegisterWindowMessage` 投递到主线程的消息窗 `heng_shot_host`，由主线程
建窗并泵消息。抓屏失败时（远程桌面断开、屏幕关闭、会话锁屏等）弹 4 秒自动消失的
「衡 · 截图」提示后放弃，不显示覆盖窗；`%TEMP%\heng-shot.log` 记录每一步返回值。

---

#### 设置助手（Windows）

托盘「设置 / 关于 / 词典管理」先试 HTML 助手，取不到才回落 Slint 设置窗（页号见 §5）。
判定按顺序做三步：

1. **运行时**：`HKLM\SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-…}\pv`
   或 64 位视图、HKCU 同名键有值。缺 WebView2 时助手窗口建不出来，直接走回落。
2. **exe**：`HENG_SETTINGS_APP` 环境变量 → `WeaselServer.exe` 同级的 `heng-settings.exe`。
3. **参数**：`--user <WeaselUserDataPath>`、`--shared <exe 目录>\data`、
   `--page about|dict`（菜单项要落的页）。

助手用 `CreateProcessW` + `CREATE_NEW_PROCESS_GROUP` 拉起：服务重启或退出不带走它；
关窗只是隐藏，进程按 60 秒空闲保活，超时才退出。

助手必须链成 **GUI 子系统**（`#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]`），
console 子系统会随进程带出一个黑色控制台窗口；代价是没有 stderr，启动失败改记
`%TEMP%\heng-settings.log`。WebView2 的用户数据目录同样显式指到
`%LOCALAPPDATA%\HengIME\settings-webview`：默认位置在 exe 同级，装进 Program Files
后不可写，环境建不起来会得到一片空白窗口。

单实例两套实现：macOS/Linux 用 `.heng/settings.sock`（unix socket），Windows 用环回
TCP —— 进程启动时绑定 `127.0.0.1:0`，端口写进 `.heng/settings.port`，后启动的实例读
该文件连上去、发 `show` 或 `page:<id>` 后退出。缺这一步时托盘点两次会开出两个设置窗。

## 4. 候选窗视觉

**配色不走 `style/color_scheme`** —— 那个键是 weasel 原生 UI 用的，
自绘窗根本不读它。四项颜色存在 patch 文件里，键名带 `heng_` 前缀
（weasel 不认识会忽略，不与上游样式语义打架）：

```
weasel.custom.yaml
  style/heng_container_back   容器背景
  style/heng_hilite_back      选中项背景
  style/heng_hilite_text      选中项文字
  style/heng_cand_text        候选词文字
```

值格式是 `#rrggbb` 或字面量 `transparent`。不用 librime 的 `0xBBGGRR`，
因为该格式没有 alpha 通道，`0x000000` 与透明无法区分。

四项而非三项：容器背景可配到深色后，未选中文字若仍为硬编码颜色会形成深底深字，
「候选词文字」因此必须可配。

**取色器是 HSV 取色器**（SV 方块 28×18 格 + 色相条 36 段），
四项均支持「不填」= 透明。`patches/rime/rime-weasel.yaml` 里的
`preset_color_schemes`（39 套）不参与自绘窗渲染。

配色改动**不触发 redeploy**（会作废活动会话），写完 patch 直接 `set_*` + 重绘。

---

## 5. 设置窗口

两条路径，三个桌面端都是「HTML 助手优先、Slint 回落」：

1. **`heng-settings`（settings-app，wry + 内嵌 HTML）**：macOS 打包成
   `Contents/Helpers/HengSettings.app`，Linux 装到 `~/.local/bin`，Windows 与外壳同目录的
   `heng-settings.exe`。外壳把 `--user` / `--shared` 显式传过去（dev 与正式两套用户目录共用
   一个 exe，助手自己按 APPDATA 猜会猜错），`--page <id>` 落到指定页。
2. **core 内的 Slint 窗口**（`heng_settings_show(page)`）：助手缺失时的回落 ——
   Windows 上还多一个前提，WebView2 运行时不在（`EdgeUpdate\Clients` 下查不到 pv）时直接走这条。

两套都是九页，页的切分不同。HTML 助手用字符串 id，账号与同步合在「个人中心」一页：
`profile`（个人中心：账号卡、同步状态、自动同步开关、立即同步、退出登录、带令牌打开
管理后台）/ `schemas` / `look` / `cand` / `keys` / `punct` / `dict` / `service` / `about`。
Slint 窗口没有个人中心页，同步独立成页，页号是外壳契约（`heng_settings_show(page)` 的入参）：

| 页 | 名称 | 内容 |
|---|---|---|
| 0 | 输入方案 | schema 列表、默认方案 |
| 1 | 外观 | 四项配色 + HSV 取色器、字号、inline preedit |
| 2 | 快捷键 | 左右键行为、翻页键、简繁/标点/全半角切换键 |
| 3 | 标点符号 | 半角标点模式拨杆 |
| 4 | 候选 | 英文词优先、表情候选两个拨杆（core 功能位） |
| 5 | 词库 | 用户词典文件列表、打开用户目录、备份用户词典 |
| 6 | 服务 | 重启/退出服务、重新部署、词典管理、三个目录按钮 |
| 7 | 同步 | 状态卡（服务器/账号/状态）、启用开关、立即同步、退出登录、CLI 登录指引 |
| 8 | 关于 | 版本、ABI、目录信息 |

两套页面的设置项是同一组，落点也相同：选项类写 `heng_options.yaml`，配色与样式写
`weasel.custom.yaml`，键位写 `default.custom.yaml`。差别只在页面分组上（HTML 多「个人
中心」，Slint 多独立的「同步」页），以及 `--page` 取字符串 id、`heng_settings_show`
取下标。

同步页的账号录入走 CLI（`heng-cli sync login <地址> <用户名>`，密码经第三
参数或 stdin）：设置窗没有键盘输入通路。状态由 timer 线程异步推进，UI 主循环
在页面停留期间约 500ms 轮询刷新。

改 `SET_NAV` 顺序必须同步改 `page_id` 常量，否则外壳调 `heng_settings_show(5)`
会跳错页。

**配置读写不对称**，这点要知道：

- **读**：config API v4（`heng_config_*`），读 staging 编译结果，即生效值。
- **写**：不走 ABI，直接改 patch 源文件（`*.custom.yaml`）。`heng-settings` 自带同一套
  读写实现（`settings-app/src/config.rs`），与 core 各改各的文件，没有跨进程调用。
- 运行时选项（`ascii_punct`、`heng/english_priority` 这类）不进 patch：写
  `<user_dir>/.heng/cmd` 的 `option <name> <0|1>` 交给输入法进程，core 落在
  `heng_options.yaml` 并即时生效。
- 例外：配色读 patch 源文件而非 staging —— 样式不参与 librime 部署语义，
  源 patch 即真相。

---

## 6. 目录结构（实际存在的）

```
core/                heng-core：引擎 + 自绘 UI + ABI
  include/heng.h     C ABI 头文件（外壳唯一对接面）
  src/{engine/,ui/,capi,global,settings,settings_http,sync,server,tools_data,meme}.rs
crates/
  heng-dict/         细胞词库与词库包
  heng-settings-core/ 设置页配置读写与命令分发（settings-app 与 settings_http 共用）
settings-app/        独立 HTML 设置助手（wry + 内嵌 HTML/JS）
ocr/                 独立 ONNX OCR 推理动态库（tract-onnx，PP-OCRv4）
platforms/
  macos/             macOS 外壳（Squirrel 改造，源码直接入库）
shells/
  linux/fcitx5/      Fcitx5 addon（唯一已建的 shells 子目录）
tools/
  heng-cli/          调试 CLI：version cand commit bench serve abitest
                             uitest pagetest bartest settings sync
  weasel-dev-install.ps1   Windows dev 版注册/启动/卸载
  squirrel-dev-install.sh  macOS dev 版部署
  icons/
patches/             按平台分组的外壳补丁与配置
  windows/           weasel 补丁 + heng.def + 编译配置
  rime/              雾凇基础上叠加的 rime yaml
config-center/       配置真源与分发
  shared/heng.yaml   行为统一层的配置
  deploy.sh
server/               heng-server：账号 / 词库同步 / 配置备份服务端（axum + SQLite）
third_party/src/     上游源码浅克隆（weasel/squirrel/fcitx5-rime/trime，gitignored）
runtime/             正式版用户数据（shared data + user dir）
runtime-dev/         dev 版用户数据
experiments/         slint-or-probe / slint-probe 实验
docs/                文档
```

**没有** `core/idl/`（ABI 手写）、`skins/`。
设置界面采用「HTML 设置页优先（`settings-app` / 进程内 `settings_http`）、core 内置九页 Slint 窗口回落」（见 §5）。

---

## 7. 各端现状

| 端 | 宿主 | 外壳位置 | 候选窗 | 状态 |
|---|---|---|---|---|
| Windows | TSF | `third_party/src/weasel`（改动在 `patches/windows/`） | core 自绘（Win32 分层窗口） | 可用 |
| Linux | Fcitx5 | `shells/linux/fcitx5`（约 1,500 行） | core 自绘（X11） | 可用 |
| macOS | IMK | `platforms/macos`（源码入库） | core 自绘（NSPanel 贴帧） | 可用 |
| Android | IMS | 未建 | 原生 View | 未开始 |
| iOS | Custom Keyboard Extension | 未建 | 原生 UIKit | 未开始 |
| 鸿蒙 | IME Kit | 未建 | 原生 ArkUI | 未开始 |

Windows 外壳是**上游 C++ 改造**，源码在 gitignored 目录里，改动靠 `patches/windows/*.patch` 固化。
macOS 外壳（Squirrel 改造）已入库在 `platforms/macos/`，直接改、直接提交，不再走补丁。
Linux 外壳为自研 fcitx5 addon；Android / iOS / 鸿蒙三端外壳尚未建目录，
计划均自研（Android 参考 Trime 的 IMS 骨架但数据源换成内嵌 heng_core，
iOS 走 Custom Keyboard Extension 直链 C 静态库，鸿蒙走 NAPI）。

---

## 8. 词库与用户资料同步

librime 的 sync 机制只做一件事：把 userdb 导出成文本快照（头部带 `#@/tick`、
`#@/user_id`）写到一个目录，**不含网络代码**。

- 默认落点是 `user_dir\sync\<installation_id>\`，即本地镜像。
- 同步目录另含配置目录**根目录**的 `*.custom.yaml` 与 `installation.yaml`，
  两者不参与同步；`sync.rs` 只挑 `*.userdb.txt` 传输。

`sync.rs` 在其上实现「服务端 + 账号」方案。`installation_id` 由 core 接管
生成（`<platform>-<hostname>-<6 位大写十六进制>`，写回 `installation.yaml`，
librime 的 `InstallationUpdate` 只认已存在的值）。进程内 timer 线程默认
30 分钟一轮，顺序为：注册设备 → 拉取其他设备快照到 `sync/<other_id>/` →
`sync_user_data_blocking()`（librime 内部完成导出、合并、deploy）→
上传本机快照。**词条级合并由各端 librime 完成**，服务端按设备分槽存储，
不解析快照内容。`SESSION_GATE` 仅包住本地导出合并（`sync_user_data_blocking()`），
网络注册、拉取、上传都在门闩之外执行，`heng_start_session` 不会被慢网或断网阻塞；
有活动会话时整轮推迟并写待合并标记，由引擎启动与会话计数归零两条路径补跑。

设置另有独立的**设备配置备份**通道（每设备一份，不随词库合并）：备份
`*.custom.yaml`、`custom_phrase.txt`、`heng_options.yaml` 与 `.heng/open_mode`，设置改动后异步上传；
重装后在设置页「配置备份」里按旧设备挑一份恢复。服务端只存 JSON 文本、不解析，
恢复时客户端写白名单文件并重新部署。

账号经 `heng-cli sync login <地址> <用户名>` 录入（密码走第三参数或 stdin；
设置窗没有键盘输入通路），配置连 token 落 `<user_dir>/.heng/sync.yaml`。
设置窗第 7 页管状态与开关，`heng-cli sync status|now|on|off` 为等价 CLI。
失败静默退避重试，不弹窗、不阻塞输入。

方案、接口与数据模型见 [SYNC-PLAN.md](SYNC-PLAN.md)。

---

## 9. 构建与验证

| 环节 | 命令 |
|---|---|
| 构建 core | `cargo build -p heng-core --release` |
| core 单测 | `cargo test -p heng-core --lib`（47 项，含 ABI 一致性校验） |
| 移动端裁剪校验 | `cargo test -p heng-core --no-default-features --lib`（35 项） |
| 服务端 | `cargo test -p heng-server` |
| ABI 全链路 | `cargo run --release -p heng-cli -- abitest` |
| 视觉验证 | `HENG_UI_DUMP=1 heng-cli settings <page>` 抓帧到 `%TEMP%/*.ppm` |
| Windows 外壳 | `third_party/src/weasel/build-x64.bat`（正式）/ `build-x64-dev.bat`（dev） |
| Windows 正式安装 | `tools/weasel-uia-install.ps1`（管理员；装到 `Program Files` 并注册） |
| 只换 core dll | 同上加 `-CoreOnly`（停服务 → 解占用 → 覆盖 `heng_core.dll` → 重启） |
| dev 身份装到正式位置 | 同上加 `-Dev`（源换 `output-dev`，补签名，迁移 `runtime-user`） |
| Windows dev 部署 | `tools/weasel-dev-install.ps1`（注册需管理员） |
| 候选窗带号自检 | `python tools/heng-bandcheck.py`（打印服务令牌的 uiAccess 与候选窗 band） |

正式构建需要环境变量 `HENG_SIGN_THUMBPRINT` 指向签名证书指纹，构建末尾会把
`uiAccess` 写进清单并签名（见 §2.2）。未设置时该步骤整段跳过，产出的 exe 仍可
运行，只是候选窗留在桌面带。

## 9.1 GitHub Actions

`.github/workflows/ci.yml` 包含轻量检查与全量构建两类 job：
- `push`（main）与 `pull_request` 自动运行 `quick-check`（Ubuntu）：跑 `heng-core` 单测（含 ABI 一致性）、
  `--no-default-features` 移动端裁剪校验、其余 workspace crate 单测与 `clippy`。
- 其余三平台全量构建与外壳打包 job 仍由 `workflow_dispatch` 手动触发（Actions 页面「Run workflow」，
  或 `POST /repos/dumengzhao/HengIME/actions/workflows/ci.yml/dispatches` 带 `{"ref":"main"}`）。

| job | runner | 内容 |
|---|---|---|
| `quick-check` | ubuntu-24.04 | push/PR 自动运行：单测、移动端裁剪校验、ABI 一致性、`clippy` |
| `core` | ubuntu / windows / macos 三平台矩阵 | 编 core、跑单测、过 ABI 全链路 |
| `shell-windows` | windows-2022 | 重放 weasel 补丁、装 boost 1.84、编 weasel 全链 |
| `shell-linux` | ubuntu-24.04 | 编 fcitx5 addon |
| `shell-macos` | macos-26 | 直接用入库的 `platforms/macos` 跑 `xcodebuild` 编 Squirrel.app |

**librime 的获取三条路**（`core/build.rs` 按target_os 分支）：Windows 与 macOS
强制要求 `third_party/librime/dist/lib` 下有官方预编译产物，CI 从 librime release
下载对应平台的包；Linux 有本地产物就用，没有则链发行版包 `librime-dev`。

**CI 的运行时配置来自雾凇的 `full.zip`**。`runtime/` 被 gitignore，CI 上不存在，
而 `abitest` 的断言要读配置与词库。雾凇原版的文件（词典、`lua/`、符号表、
双拼 schema）不入库也不该入库——实测 `full.zip` 里 63 个文件与本机逐文件
md5 相同，且词典跟随上游更新是期望行为；入库的是本项目改过的四个文件
（见 `third_party/README.md` 的「配置来源的分工」）。

`default.yaml` 的 `schema_list` 在 CI 上裁剪到只剩 `rime_ice`：其余 8 个方案
（t9 + 7 个双拼）本机在用但未单独入库，librime 遇到缺失的 schema 会让整个
部署以 `failure` 收场。裁剪由 `tools/ci/make_ci_default.py` 完成。

**Windows job 里导入库必须重建**：`lib64/heng.lib` 是 core 的导入库，core 每新增
导出后它不会自动更新，链接期报 `LNK2001`。CI 在编完 core 之后、msbuild 之前从
dll 的 PE 导出表生成 `.def` 再 `lib /def`，这一步不能用仓库内的工具脚本
（`.workbuddy/` 是 gitignored 的）。

**`weasel.props` 由 CI 生成**：该文件被上游 `.gitignore` 忽略，不在补丁里，
入库的模板中 `BOOST_ROOT` 是绝对路径，CI 按 runner 上的实际路径重写。

产物以 artifact 形式上传（`heng-windows` / `heng-linux` / `heng-macos`），
不做发布——项目自用不上架。

**两套工具链不自动同步。** cargo 与 msbuild 互不知晓对方的存在，
`heng_core.dll` 由 cargo 产出、由 msbuild 链接进 exe，两者之间靠
`build-core.bat` 显式拷贝。该脚本由两个 `build-x64*.bat` 在 msbuild 之前调用，
依次完成 `cargo build --release`、结束占用 `heng_core.dll` 的 server 进程、
把产物复制到 `output/` 或 `output-dev/`。

跳过这一步的后果是 exe 链接当前 ABI、运行时加载旧版 core：服务能启动、
管道能建立、`heng-cli` 能连上引擎，但 TSF 输入到不了编辑器。静态检查全过，
不一致只在真机打字时暴露。

**运行时外部依赖由 `sync-deps.bat` 补齐**，由两个 `build-x64*.bat` 在
msbuild 之后调用。`WinSparkle.dll`、`rime.dll`、共享数据目录 `data/` 都不是
msbuild 产物，清空 `output/` 后必须恢复，否则服务在加载阶段退出且早于第一条日志。
它们的来源集中放在 `third_party/externals/`，缺什么补什么、已存在则跳过。
`data/` 只在缺失时整目录拷贝，不做镜像同步——引擎运行时会写入 `data/build/`，
镜像会在每次构建时抹掉它并触发重新部署。

**`weaselx64.dll` 编译前须让位。** 它是 TSF 进程内服务器，被每个激活过输入法的
宿主（explorer、记事本、各编辑器）加载，同时作为 COM InprocServer32 注册。
link.exe 写输出前先 unlink，而 `DeleteFile` 对已映射为映像的文件失败，
报 `LNK1104`。改文件名则可行——宿主继续用重命名后文件的映射，链接器发现
路径已空。`unlock-tsf.bat` 做这件事，不需要管理员权限，也不需要
`regsvr32 /u`：COM 注册存的是路径而非文件身份，链接产物写回同名即生效。

让位的文件带随机后缀（`weaselx64.dll.parked<rand>`），每次运行顺带清扫遗留：
已释放映射的删得掉，仍被占用的删不掉并留到下次——这正是需要的行为。

四个脚本按此顺序串在两个 `build-x64*.bat` 里：

```
build-core.bat   (msbuild 前)  cargo build + 停 server + 部署 heng_core.dll
unlock-tsf.bat   (msbuild 前)  让出 weaselx64.dll 路径
msbuild                      编译全部项目
sync-deps.bat   (msbuild 后)  补 WinSparkle.dll / rime.dll / data\
```

**并行开发隔离**（`HENG_DEV` 编译期宏）：dev 版与正式版共用一个进程空间会互相抢占，
锚点有五处——TSF GUID 组、IPC 管道名、显示名、数据路径、单实例互斥锁。
**漏掉互斥锁会导致第二个 server 静默退出（code=-1）**，编译产物分别落在
`output/` 与 `output-dev/`。

改 ABI 需同步更新 `core/src/capi.rs`、`core/include/heng.h`、`patches/windows/heng.def`
（由 `capi::abi_consistency_tests` 自动校验），Windows 侧再以
`lib /def:patches/windows/heng.def /machine:x64 /out:third_party/src/weasel/lib64/heng.lib` 重建导入库。
weasel 侧改动的固化与验证流程见 [patches/README.md](../patches/README.md)。

---

## 10. 已知局限

1. **Windows / Linux 仍未接入 OS 原生多路事件唤醒** —— macOS 指针事件已改为直接唤醒 UI 线程
   （空闲 250ms 兜底），但 Windows / Linux 的窗口事件仍需在窗口可见时以 16ms（高交互 8ms）泵取；
   后续可接入 `MsgWaitForMultipleObjects` / X11 fd `poll`。
2. **X11 尚未启用 MIT-SHM 共享内存传输** —— 已切到 `ReusedBuffer` + 脏行区间零拷贝 `put_image`，
   大幅降低了局部重绘带宽，但全屏截图首帧仍经 X socket 传输，待 Linux 真机接入 MIT-SHM。
3. **DPI 变化不即时重算** —— `ui_scale()` 的探测结果带 500ms 缓存，`HENG_UI_SCALE`
   在进程内只读一次；运行中改系统缩放或把窗口拖到另一屏，最多半秒后更新，未处理
   `WM_DPICHANGED`。无前台窗口的会话回落注册表 `AppliedDPI`（主屏缩放设置）。
4. **窗口不可缩放** —— 设置窗固定 640×480（乘 DPI 缩放），无最小/最大尺寸约束。
5. **`installation_id` 随用户目录重建而变** —— core 接管的可读 id 落在
   `installation.yaml`，同一目录内稳定；重装/迁移生成新 id，服务端视为新
   设备，旧槽位需在管理页面手动解绑。