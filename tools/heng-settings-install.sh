#!/bin/bash
# Linux：编译并安装 HTML 设置助手（heng-settings）
#
# 构建依赖（Debian/Ubuntu）：
#   sudo apt install build-essential pkg-config libgtk-3-dev libwebkit2gtk-4.1-dev
# 运行时（词库导入的文件选择框走 xdg-desktop-portal）：
#   桌面环境一般自带；精简系统需 xdg-desktop-portal-gtk
#
# 用法：bash tools/heng-settings-install.sh [--prefix DIR]
# 默认装到 ~/.local/bin/heng-settings。
# fcitx5 插件按 $HENG_SETTINGS_APP → ~/.local/bin → PATH 顺序查找它，
# 找不到才回落到 core 内置的 Slint 设置窗。
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PREFIX="$HOME/.local/bin"

while [ $# -gt 0 ]; do
  case "$1" in
    --prefix)
      PREFIX="$2"
      shift 2
      ;;
    *)
      echo "未知参数：$1"
      exit 1
      ;;
  esac
done

echo "编译 settings-app ..."
cargo build --release --manifest-path "$REPO_ROOT/settings-app/Cargo.toml"

mkdir -p "$PREFIX"
install -m 755 "$REPO_ROOT/settings-app/target/release/heng-settings" "$PREFIX/heng-settings"
echo "已安装：$PREFIX/heng-settings"

case ":$PATH:" in
  *":$PREFIX:"*) ;;
  *) echo "提示：$PREFIX 不在 PATH 里（fcitx5 插件会直接查 ~/.local/bin，一般不影响）" ;;
esac
