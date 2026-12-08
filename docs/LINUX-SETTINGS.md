# Linux：设置界面（HTML 助手）

## 现状

- fcitx5 状态栏的「设置 / 关于」优先拉起独立助手 `heng-settings`（wry + 内嵌 HTML，
  与 macOS 的 `HengSettings.app` 同一套页面）。
- 查找顺序：`$HENG_SETTINGS_APP` → `~/.local/bin/heng-settings` → `PATH`。
- 都找不到时才回落到 core 内置的 Slint 设置窗（`heng_settings_show`）。
- 拉起参数：`--user <HENG_USER_DIR> --shared <HENG_SHARED_DIR>`，
  「关于」额外带 `--page about`。
- 「个人中心」可配置「图片表情接口API Key」（斗图搜索）：保存到
  `<user>/.heng/memecub.key`（0600），不写进配置文件；core 优先读
  `MEMECUB_API_KEY` 环境变量，其次读该文件。

## 构建与安装

```bash
# 构建依赖（Debian/Ubuntu）
sudo apt install build-essential pkg-config libgtk-3-dev libwebkit2gtk-4.1-dev

# 编译并安装到 ~/.local/bin/heng-settings
bash tools/heng-settings-install.sh

# 重启 fcitx5 使插件重新加载
fcitx5 -r -d
```

## 验证

1. fcitx5 状态栏 → 设置：应弹出独立窗口，默认停在「个人中心」。
2. 关于：同一窗口，落在「关于」页。
3. 词库 → 导入：走 xdg-desktop-portal 的文件选择框（精简系统需装
   `xdg-desktop-portal-gtk`）。
4. 若窗口没出现而弹出了旧式设置窗：说明助手没找到，检查
   `ls -l ~/.local/bin/heng-settings`，或显式设 `HENG_SETTINGS_APP`。

## 本机验证（Ubuntu 24.04，GNOME Wayland + XWayland，WebKitGTK 2.52）

- 托盘「设置」→ 弹出独立窗口（约 988×702，居中），默认停在「个人中心」，
  账号/同步状态、词库数量都来自 `.heng/state.json` 的真实数据
- 侧栏切页、`--page about` 落到「关于」（已有实例时走 socket 的 `page:about`，不新开进程）
- 设置项写回：切「半角标点模式」后 `user/.heng/cmd` → core 应用 → `state.json` 的
  `ascii_punct` 变 true，页面同时提示「已切到半角标点」

## Linux 特有的适配（都已在代码里）

启动时强制 `GDK_BACKEND=x11`、清 `WAYLAND_DISPLAY`，并关掉 WebKit 的合成/DMABUF 渲染；
WebView 挂 tao 的 `default_vbox`；页面落成临时文件用 `file://` 加载（`load_html` 在这套环境里加载不出来），
脚本插在 `</body>` 前等 `DOMContentLoaded` 再跑。

wry 0.58 的 GTK IPC 在 WebKitGTK 2.52 上收不到消息（JS 侧 postMessage 不报错，Rust 侧不触发），
所以助手自己在 `UserContentManager` 上注册 `hengipc` 通道，并用初始化脚本把 `window.ipc` 指向它；
回包仍用 wry 的 `evaluate_script` 调 `window.__reply(id, payload)`。
