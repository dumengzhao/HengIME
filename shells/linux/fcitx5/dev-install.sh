#!/usr/bin/env bash
# dev 版安装：hengdev 插件（用户级），与系统级正式版 heng 互不覆盖。
# - 插件目录独立：~/.local/lib/fcitx5-dev（只放 libhengdev.so），
#   不碰 ~/.local/lib/fcitx5（正式版用户级安装位）与系统级目录
# - start-fcitx5.sh 只把 fcitx5-dev 加入插件路径 → 开发模式**仅**加载衡Dev
# - 用户数据隔离：runtime-dev/rime-user（dev 打字/配置不污染正式版词库）
# 用法：./dev-install.sh   （改完 core/插件代码后重新跑一遍即可）
set -e
cd "$(dirname "$0")"
REPO_ROOT="$(cd ../../../ && pwd)"

if [ ! -f "$REPO_ROOT/target/release/libheng_core.so" ]; then
    echo "错误：先在仓库根执行 cargo build --release -p heng-core" >&2
    exit 1
fi

cmake -B build-dev -DHENG_DEV=ON -DCMAKE_BUILD_TYPE=Release >/dev/null
cmake --build build-dev >/dev/null

mkdir -p ~/.local/lib/fcitx5-dev \
         ~/.local/share/fcitx5/addon \
         ~/.local/share/fcitx5/inputmethod
cp build-dev/libhengdev.so ~/.local/lib/fcitx5-dev/
cp conf-dev/addon.conf ~/.local/share/fcitx5/addon/hengdev.conf
cp conf-dev/im.conf ~/.local/share/fcitx5/inputmethod/hengdev.conf

# 截图取字：推理库（独立 workspace）+ 模型。模型与 macOS 共用同一份
# （platforms/macos/data/ocr），装到 ~/.local/share/heng/ocr 供外壳 dlopen 后加载。
echo "构建取字引擎（ocr/，首次较慢）..."
(cd "$REPO_ROOT/ocr" && cargo build --release >/dev/null)
cp "$REPO_ROOT/ocr/target/release/libheng_ocr.so" ~/.local/lib/fcitx5-dev/
mkdir -p ~/.local/share/heng/ocr
cp "$REPO_ROOT"/platforms/macos/data/ocr/det.onnx \
   "$REPO_ROOT"/platforms/macos/data/ocr/rec.onnx \
   "$REPO_ROOT"/platforms/macos/data/ocr/keys.txt \
   ~/.local/share/heng/ocr/

# HTML 设置助手（独立 workspace，wry + 内嵌 HTML）；插件按 ~/.local/bin 查找
echo "构建设置助手（settings-app/，首次较慢）..."
(cd "$REPO_ROOT/settings-app" && cargo build --release >/dev/null)
mkdir -p ~/.local/bin
# 正在运行的助手会占住文件（ETXTBSY），先写临时名再原子替换
cp "$REPO_ROOT/settings-app/target/release/heng-settings" ~/.local/bin/heng-settings.new
mv -f ~/.local/bin/heng-settings.new ~/.local/bin/heng-settings

pkill -x fcitx5 2>/dev/null || true
sleep 2
if [ -x ./start-fcitx5.sh ]; then ./start-fcitx5.sh; else fcitx5 -d 2>/tmp/fcitx5-heng.log; fi
echo "已安装 衡Dev（hengdev → ~/.local/lib/fcitx5-dev）。"
echo "添加输入法：fcitx5-configtool → 输入法 → 搜索「衡Dev」"
echo "开发模式只加载衡Dev；正式版「衡」走系统级目录，互不覆盖。"
