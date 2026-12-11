#!/bin/sh
# 在给定的 rime_ice.dict.yaml 里启用 41448 大字表（生僻字）。
#
# 为什么用「行内改写」而不是提交整份 dict 文件：词库包装文件跟着上游 full.zip 走，
# 只把那一行的注释去掉，上游以后改 import_tables 也不会被我们的旧副本覆盖。
#
# 用法：enable_rare_dict.sh <rime_ice.dict.yaml> [soft]
#   soft = 找不到那一行时只警告、不退出（安装脚本里对用户自己的覆盖文件用）
set -e
p="$1"
soft="${2:-}"
[ -f "$p" ] || { echo "enable_rare_dict: 找不到 $p" >&2; exit 1; }
perl -0pi -e 's/^  # - cn_dicts\/41448/  - cn_dicts\/41448/m' "$p"
if grep -q '^  - cn_dicts/41448' "$p"; then
  echo "enable_rare_dict: 41448 已启用（$p）"
  exit 0
fi
if [ "$soft" = "soft" ]; then
  echo "enable_rare_dict: 警告：$p 里没有 41448 那一行（上游改了 import_tables？）" >&2
  exit 0
fi
echo "enable_rare_dict: $p 里没有 41448 那一行（上游改了 import_tables？）" >&2
exit 1
