#!/usr/bin/env python3
"""生成 core 内置词表：热词标记 + 表情映射（一次查表，两个字段）。

数据来源：
  - runtime/rime-shared/cn_dicts/*.dict.yaml   中文词权重（hot = 权重 >= 阈值）
  - platforms/macos/data/opencc/emoji.txt      词 → "词 😄 😊"（opencc 词典）
  - runtime/rime-shared/others/emoji-names-zh.json  表情 → 中文名（反查补单字，如 哭 → 😢）
  - 本脚本里的英文关键词表（微信实测：ok/lol 有表情、yes 没有）

输出：core/src/engine/word_attrs.txt
  每行：词 <TAB> hot(0/1) <TAB> 表情（空或一个 emoji）
  按词排序，运行时二分查找。

词库升级后重跑：python3 tools/gen-word-attrs.py
"""
import glob
import json
import os
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
CN_GLOB = os.path.join(ROOT, "runtime/rime-shared/cn_dicts/*.dict.yaml")
EN_DICT = os.path.join(ROOT, "runtime/rime-shared/en_dicts/en.dict.yaml")
EMOJI_TXT = os.path.join(ROOT, "platforms/macos/data/opencc/emoji.txt")
EMOJI_NAMES = os.path.join(ROOT, "runtime/rime-shared/others/emoji-names-zh.json")
EMOJI_SHEET = os.path.join(ROOT, "runtime/rime-shared/others/emoji-sheet.json")
OUT = os.path.join(ROOT, "core/src/engine/word_attrs.txt")

HOT_WEIGHT = 300_000  # 与观测样本卡出来的阈值（116k 英文优先 / 501k 中文优先）

# 人工覆盖：opencc 给的中文词表情有时性别不对（精灵 → 🧝‍♂️，看着就是个男的）。
# 微信里「精灵」是 🧚‍♀️（仙女），照它来；值必须在雪碧图里（生成完会再校一遍）。
WORD_EMOJI_OVERRIDES = {
    "精灵": "🧚‍♀️",
}

# 微信输入法实测：ok/lol 有表情、yes 没有；只收常见口语词
EN_KEYWORDS = {
    "ok": "👌",
    "okay": "👌",
    "lol": "😂",
    "haha": "😂",
    "thanks": "🙏",
    "thx": "🙏",
    "sorry": "😅",
    "hello": "👋",
    "hi": "👋",
    "bye": "👋",
    "good": "👍",
    "nice": "👍",
    "cool": "😎",
    "sad": "😢",
    "love": "❤️",
    "wow": "😮",
}


def load_weights():
    best = {}
    for p in glob.glob(CN_GLOB):
        with open(p, encoding="utf-8", errors="ignore") as f:
            for line in f:
                if line.startswith("#") or "\t" not in line:
                    continue
                parts = line.rstrip("\n").split("\t")
                if len(parts) < 3:
                    continue
                try:
                    w = int(parts[-1])
                except ValueError:
                    continue
                best[parts[0]] = max(best.get(parts[0], 0), w)
    return best


def is_emoji(s: str) -> bool:
    if not s:
        return False
    c = s[0]
    u = ord(c)
    return (0x1F000 <= u <= 0x1FAFF) or (0x2600 <= u <= 0x27BF) or (0x2B00 <= u <= 0x2BFF) or c in "❤️"


def load_en():
    """英文词表（en.dict 单词条目）：判断“整串是不是一个英文词”"""
    out = set()
    try:
        f = open(EN_DICT, encoding="utf-8", errors="ignore")
    except OSError:
        return out
    with f:
        for line in f:
            if line.startswith("#") or "	" not in line:
                continue
            w = line.split("	")[0]
            if 1 < len(w) <= 12 and w.isascii() and w.isalpha() and w.islower():
                out.add(w)
    return out


def load_emoji():
    out = {}
    with open(EMOJI_TXT, encoding="utf-8") as f:
        for line in f:
            parts = line.rstrip("\n").split("\t")
            if len(parts) < 2:
                continue
            key = parts[0]
            toks = parts[1].split()
            if len(toks) < 2:
                continue
            if is_emoji(toks[1]):
                out.setdefault(key, toks[1])  # 只取第一个表情（微信也只给一个）
    try:
        names = json.load(open(EMOJI_NAMES, encoding="utf-8"))
    except Exception:
        names = {}
    for emoji, name in names.items():
        if name and name not in out and is_emoji(emoji):
            out[name] = emoji
    return out, names


def load_sheet():
    """候选窗只认雪碧图里的表情（Slint 画不了字形），拿它做一次收敛"""
    try:
        d = json.load(open(EMOJI_SHEET, encoding="utf-8"))
    except Exception:
        return set()
    items = []
    for g in d.get("groups", []):
        items.extend(g.get("items", []))
    return set(items)


def fix_emoji(out, names):
    """把雪碧图里没有的写法换成同名的可渲染表情；实在没有就留空"""
    sheet = load_sheet()
    if not sheet:
        return out
    by_name = {}
    for em, name in names.items():
        if em in sheet and name:
            by_name.setdefault(name, em)
    fixed = {}
    for word, em in out.items():
        if em in sheet:
            fixed[word] = em
            continue
        name = names.get(em)
        if name and name in by_name:
            fixed[word] = by_name[name]
            continue
        plain = em.replace("️", "")
        if plain in sheet:
            fixed[word] = plain
    return fixed


def main():
    weights = load_weights()
    emoji, names = load_emoji()
    emoji = fix_emoji(emoji, names)
    emoji.update(WORD_EMOJI_OVERRIDES)
    if not weights:
        sys.exit("找不到 cn_dicts，先跑一次部署或检查 runtime/rime-shared")

    en = load_en() | set(EN_KEYWORDS)
    words = set(weights) | set(emoji) | set(EN_KEYWORDS) | en
    # 只保留有意义的：热词、或带表情的词、或英文关键词
    lines = []
    for w in words:
        hot = weights.get(w, 0) >= HOT_WEIGHT
        is_en = w in en
        em = emoji.get(w) or EN_KEYWORDS.get(w) or ""
        if not hot and not em and not is_en:
            continue
        if "\t" in w or "\n" in w or not w:
            continue
        lines.append(f"{w}\t{1 if hot else 0}\t{1 if is_en else 0}\t{em}\n")

    lines.sort()
    with open(OUT, "w", encoding="utf-8") as f:
        f.writelines(lines)

    hot_n = sum(1 for l in lines if l.split("\t")[1] == "1")
    en_n = sum(1 for l in lines if l.split("\t")[2] == "1")
    em_n = sum(1 for l in lines if l.split("\t")[3].strip())
    print(f"写出 {OUT}")
    print(f"  条目 {len(lines)}（热词 {hot_n}，英文 {en_n}，带表情 {em_n}）")
    print(f"  大小 {os.path.getsize(OUT) / 1024:.0f} KB")


if __name__ == "__main__":
    main()
