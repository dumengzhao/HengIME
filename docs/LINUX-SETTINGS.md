# Linux：设置界面（HTML 助手）

## 现状

- fcitx5 状态栏的「设置 / 关于」优先拉起独立助手 `heng-settings`（wry + 内嵌 HTML，
  与 macOS 的 `HengSettings.app` 同一套页面）。
- 查找顺序：`$HENG_SETTINGS_APP` → `~/.local/bin/heng-settings` → `PATH`。
- 都找不到时才回落到 core 内置的 Slint 设置窗（`heng_settings_show`）。
- 拉起参数：`--user <HENG_USER_DIR> --shared <HENG_SHARED_DIR>`，
  「关于」额外带 `--page about`。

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

## 尚未验证的点

- X11 下助手是普通 GTK 窗、core 候选窗是 override-redirect 自绘窗：
  层级/焦点、`--page` 定位、与输入法的焦点抢占都还没在真机跑过。
- Wayland 会话下同上（tao 走 Wayland 后端，位置/置顶行为可能不同）。
