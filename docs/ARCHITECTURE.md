# HengIME 架构

> 本文描述系统的当前结构。功能范围与进度见 [FEATURES.md](FEATURES.md)，
> 阶段安排见 [README.md](../README.md)。
> 文中所有数字以代码为准，核对日期 2026-10-11。

---

## 1. 一句话

一份 librime 引擎 + 桌面端的 Slint 自绘候选窗，收在 Rust 的 `heng-core` 里；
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
    ├─ engine/     librime FFI + 会话封装
    ├─ ui.rs       Slint 自绘候选窗 + 八页设置窗
    ├─ settings.rs 配置读写（写 patch 文件）
    ├─ sync.rs     用户词库同步（timer 线程 + 服务端客户端，无 feature 门控）
    ├─ capi.rs     C ABI（66 个 heng_* 导出，abi_version=11）
    └─ server.rs   本地 HTTP，仅诊断（127.0.0.1:9371）
```

**关键点：热路径上没有 IPC。** Windows 侧的 `WeaselServer.exe` 在自己进程内
`LoadLibrary` 加载 `heng_core.dll` 并直接调用 `heng_*` —— TSF DLL 只做事件搬运，
候选窗和 librime 都在服务进程里。HTTP 端口 9371 只给 `heng-cli` 诊断用，
不在输入链路上。

### 2.1 Windows 的特殊之处

宿主 TSF DLL（`weaselx64.dll`）**注入到每个前台应用进程**，这是 Windows 输入法的
机制要求。它的职责限于：收按键、开/关会话、提交文本、报光标矩形。
librime 与候选窗都在 `WeaselServer.exe` 内，该进程直接调用 `heng_*`，按键不经过
任何管道。（上游小狼毫用命名管道把每次按键转发到服务进程，本项目未沿用该结构。）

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

候选窗与字母区因此优先按 2 带创建（`core/src/ui.rs` 的 `window_in_uia_band`），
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
| `capi.rs` | C ABI，66 个 `heng_*` 导出，`abi_version = 11` |
| `ui.rs` | 候选窗与设置窗的 Slint 场景、平台后端、事件分发 |
| `settings.rs` | 读配置（config API v4）/ 写配置（直接改 patch 文件） |
| `sync.rs` | 用户词库同步：配置/状态、`installation_id` 接管、timer 线程、拉取-导出-上传编排 |
| `server.rs` | 本地 HTTP，诊断用 |

**ABI 是手写的**，没有 IDL 代码生成。改 ABI 时必须三处同步：
`core/include/heng.h`、`core/src/capi.rs`、`patches/windows/heng.def`（控制 Windows 导出表）。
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

「五端行为一致」不靠各端自觉，靠 `global.rs` 里的三件事：

- **传播策略** `propagation.policy`：`per_session` / `per_app` / `global`，
  对齐 fcitx5-rime 的 `SharedStatePolicy` 三档。设一次，五端都听。
- **按应用初始选项** `app_options.<app_id>.<option>`：外壳上报 `app_id`，
  core 按应用套用初始开关（如 `abitest.exe` 默认全角）。
- **跨重启开关记忆**：写入 `<user_data_dir>/heng_options.yaml`。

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
命名空间，macOS 侧是 squirrel 补丁里的 `ScreenshotOverlay`，两端各持有一份覆盖窗。
core 只提供同进程的候选窗与工具窗，不参与截屏。

覆盖窗先用 `GetDC(NULL)` + `BitBlt` 冻结整块虚拟屏幕（`CAPTUREBLT` 让分层窗口也进
图），再以 `WS_EX_TOOLWINDOW | WS_EX_TOPMOST` 的 `WS_POPUP` 铺满。压暗层在建窗时
一次生成：1×1 黑色位图经 `AlphaBlend` 的常量 alpha 拉伸铺满整屏。拖动时每帧把压暗
版铺进合成缓冲、选区按原亮度盖回、画 2px 边框与尺寸标签，最后一次 `BitBlt` 贴到
窗口 DC；合成缓冲或压暗层建不出来时分别退回直接画窗口 DC 与用原图铺底。

松开鼠标即完成：选区以 24 位 `CF_DIB` 进剪贴板（32 位 DIB 的全零 alpha 会被多数
接收方当透明图），并由 GDI+ 编码 PNG 存到 `桌面\衡截图-<年月日-时分秒>.png`；
右键或 Esc 取消，选区小于 4px 按误触丢弃。

菜单命令经命名管道在 IPC 的 IO 线程上派发，那条线程处理完一次命令就结束，线程
退出连带着销毁它创建的窗口（`WM_DESTROY` 也不再投递）。`shot::request()` 因此
把命令以 `RegisterWindowMessage` 投递到主线程的消息窗 `heng_shot_host`，由主线程
建窗并泵消息。抓屏失败时（远程桌面无显示面、会话锁屏等）不显示覆盖窗，命令直接
返回，`%TEMP%\heng-shot.log` 记录每一步的返回值。

---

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

core 内的 Slint 原生窗口，`heng_settings_show(page)` 唤起。八页，页号是外壳契约：

| 页 | 名称 | 内容 |
|---|---|---|
| 0 | 输入方案 | schema 列表、默认方案 |
| 1 | 外观 | 四项配色 + HSV 取色器、字号、inline preedit |
| 2 | 快捷键 | 左右键行为、翻页键、简繁/标点/全半角切换键 |
| 3 | 标点符号 | 半角标点模式拨杆 |
| 4 | 词库 | 用户词典文件列表、打开用户目录、备份用户词典 |
| 5 | 服务 | 重启/退出服务、重新部署、词典管理、三个目录按钮 |
| 6 | 同步 | 状态卡（服务器/账号/状态）、启用开关、立即同步、退出登录、CLI 登录指引 |
| 7 | 关于 | 版本、ABI、目录信息 |

同步页的账号录入走 CLI（`heng-cli sync login <地址> <用户名>`，密码经第三
参数或 stdin）：设置窗没有键盘输入通路。状态由 timer 线程异步推进，UI 主循环
在页面停留期间约 500ms 轮询刷新。

改 `SET_NAV` 顺序必须同步改 `page_id` 常量，否则外壳调 `heng_settings_show(5)`
会跳错页。

**配置读写不对称**，这点要知道：

- **读**：config API v4（`heng_config_*`），读 staging 编译结果，即生效值。
- **写**：不走 ABI，直接改 patch 源文件（`*.custom.yaml`），
  因为设置 UI 本身就在 core 内，没有跨进程调用需求。
- 例外：配色读 patch 源文件而非 staging —— 样式不参与 librime 部署语义，
  源 patch 即真相。

---

## 6. 目录结构（实际存在的）

```
core/                heng-core：引擎 + 自绘 UI + ABI
  include/heng.h     C ABI 头文件（外壳唯一定价面）
  src/{engine,ui,settings,sync,capi,global,server}.rs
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
  macos/             squirrel 补丁
  rime/              雾凇基础上叠加的 rime yaml
config-center/       配置真源与分发
  shared/heng.yaml   行为统一层的配置
  deploy.sh
server/               heng-sync-server：词库同步服务端（axum + SQLite）
third_party/src/     上游源码浅克隆（weasel/squirrel/fcitx5-rime/trime，gitignored）
runtime/             正式版用户数据（shared data + user dir）
runtime-dev/         dev 版用户数据
experiments/         slint-or-probe / slint-probe 实验
docs/                文档
```

**没有** `core/idl/`（ABI 手写）、`settings-web/`、`skins/`。
设置界面从 HTTP+Web 改成了 Slint 原生窗口，Web 方案已废弃。

---

## 7. 各端现状

| 端 | 宿主 | 外壳位置 | 候选窗 | 状态 |
|---|---|---|---|---|
| Windows | TSF | `third_party/src/weasel`（改动在 `patches/windows/`） | core 自绘（Win32 分层窗口） | 可用 |
| Linux | Fcitx5 | `shells/linux/fcitx5`（310 行） | core 自绘（X11） | 可用 |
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
不解析快照内容。一轮同步全程持 `SESSION_GATE`，`heng_start_session` 持同一
把锁，会话创建最多被推迟一轮；有活动会话时整轮推迟并写待合并标记，
由引擎启动与会话计数归零两条路径补跑。

账号经 `heng-cli sync login <地址> <用户名>` 录入（密码走第三参数或 stdin；
设置窗没有键盘输入通路），配置连 token 落 `<user_dir>/.heng/sync.yaml`。
设置窗第 6 页管状态与开关，`heng-cli sync status|now|on|off` 为等价 CLI。
失败静默退避重试，不弹窗、不阻塞输入。

方案、接口与数据模型见 [SYNC-PLAN.md](SYNC-PLAN.md)。

---

## 9. 构建与验证

| 环节 | 命令 |
|---|---|
| 构建 core | `cargo build -p heng-core --release` |
| core 单测 | `cargo test -p heng-core --lib`（20 项） |
| 同步服务端 | `cargo test -p heng-sync-server`（17 单测 + 4 集成） |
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

`.github/workflows/ci.yml` 六个 job，只由 `workflow_dispatch` 手动触发（Actions
页面「Run workflow」，或 `POST /repos/dumengzhao/HengIME/actions/workflows/ci.yml/dispatches`
带 `{"ref":"main"}`）。`push` 与 `pull_request` 不建运行：本地构建链覆盖同样的步骤，
CI 的用途是换一台干净机器复验。

| job | runner | 内容 |
|---|---|---|
| `core` | ubuntu / windows / macos 三平台矩阵 | 编 core、跑单测、过 ABI 全链路 |
| `shell-windows` | windows-2022 | 重放 weasel 补丁、装 boost 1.84、编 weasel 全链 |
| `shell-linux` | ubuntu-24.04 | 编 fcitx5 addon |
| `shell-macos` | macos-15 | 重放 squirrel 补丁、`xcodebuild` 编 Squirrel.app |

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

改 ABI 的完整流程见 `.workbuddy/tools/rebuild_heng_lib.py` 的文档字符串。
weasel 侧改动的固化与验证流程见 [patches/README.md](../patches/README.md)。

---

## 10. 已知局限

1. **UI 线程死亡不重建** —— `ensure_started()` 只在命令通道为空时 spawn，
   线程崩溃后通道仍存在，候选窗永久失效。需要手动重启。
2. **UI 线程 8ms 常驻轮询** —— 没有走事件驱动，是已知的 CPU 开销来源。
3. **X11 全量 blit** —— 没做 DirtyRegion 局部刷新。
4. **多屏异构缩放** —— 取主屏 DPI，副屏窗口尺寸会偏差。
5. **窗口不可缩放** —— 设置窗固定 640×480（乘 DPI 缩放），无最小/最大尺寸约束。
6. **`installation_id` 随用户目录重建而变** —— core 接管的可读 id 落在
   `installation.yaml`，同一目录内稳定；重装/迁移生成新 id，服务端视为新
   设备，旧槽位需在管理页面手动解绑。