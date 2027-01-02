"""Build a sorted, compact next-word index from the bundled Rime dictionaries."""
from collections import defaultdict
from pathlib import Path
import sys

# Common chat openings and chains under-represented in the compound dictionary.
STARTERS = """
今天 天气 下午 晚上 早上 上午 中午 有空 放假 真的 怎么样
明天 早上 下午 晚上 上午 中午 见 再说 有空 上班 天气
昨天 晚上 下午 上午 早上
天气 预报 很好 不错 怎么样 真好
今天/天气 不错 怎么样 很好
明天/天气 怎么样 不错
今天/晚上 吃什么 有空 吗
明天/早上 几点 出发 好
我 想 要 是 在 也 已经 觉得 现在 不 知道
你 好 的 在 是 也 有 现在 还 觉得 什么时候
他 是 的 在 也 说
我们 一起 现在 的 可以 都 明天 今天
你们 好 的 一起 可以
你好 请问 在吗 朋友 谢谢 世界
请问 一下 你 有 怎么 这个
谢谢 你 大家 啦 您
谢谢/你 的 帮助
好的 谢谢 我 知道 了
可以 了 吗 的 啊
知道 了 吗
收到 了 谢谢
现在 是 在 可以 就 有空
马上 到 就 回来
马上/就 到 好 来
公司 地址 名称 电话 的
中国 人 人民 银行 移动 电信 联通 经济
中国/人民 银行 共和国
有点 慢 累 忙 冷 热
输入 法 密码 文字
输入法 设置 词库
晚上 好 吃饭 见
早上 好 起来
什么时候 到 回来 有空
工作 时间 地点 日
医院 地址 电话
生日 快乐
新年 快乐
一路 平安 顺风
辛苦 了
没 问题 关系 有
没有 问题 时间 关系
我/想 去 吃 要 看
我/要 去 睡觉 回家
我/在 家 公司 路上
你/在 干嘛 哪里 吗
我/已经 到 了 收到
我/觉得 可以 不错
"""

def entries(path):
    with path.open(encoding="utf-8") as source:
        for line in source:
            fields = line.rstrip().split("\t")
            if len(fields) != 3 or not fields[2].isdigit():
                continue
            word, reading, weight = fields
            if word and len(word) <= 9 and len(reading.split()) == len(word) and all("\u4e00" <= c <= "\u9fff" for c in word):
                yield word, reading, int(weight)

def build(root, output):
    base = root / "cn_dicts/base.dict.yaml"
    vocab = {}
    for name in ["8105", "base", "ext"]:
        for word, reading, weight in entries(root / f"cn_dicts/{name}.dict.yaml"):
            if len(word) <= 4 and (word not in vocab or weight > vocab[word][0]):
                vocab[word] = weight, reading
    pairs = defaultdict(dict)
    def add(key, word, score):
        if word in vocab:
            pairs[key][word] = max(score, pairs[key].get(word, 0))
    for phrase, _, weight in entries(base):
        if weight < 70:
            continue
        for i in range(1, min(5, len(phrase))):
            left, right = phrase[:i], phrase[i:]
            if left not in vocab or right not in vocab or left == right:
                continue
            if vocab[left][0] < 600 or vocab[right][0] < 100:
                continue
            add(left, right, weight)
    # Split longer phrases at word boundaries to obtain two-word contexts.
    for source in [base, root / "cn_dicts/ext.dict.yaml"]:
        for phrase, _, weight in entries(source):
            if len(phrase) < 5:
                continue
            for i in (2, 3, 1):
                if phrase[:i] not in vocab or vocab[phrase[:i]][0] < 5000:
                    continue
                for j in (i+2, i+3):
                    a, b, c = phrase[:i], phrase[i:j], phrase[j:]
                    if b in vocab and c in vocab and vocab[b][0] >= 3000 and vocab[c][0] >= 1000:
                        add(a+"/"+b, c, weight)
                        break
    for line in STARTERS.strip().splitlines():
        key, *words = line.split()
        pairs[key].clear()
        for rank, word in enumerate(words):
            add(key, word, 10**9 - rank)
    with output.open("w", encoding="utf-8") as out:
        for key, values in sorted(pairs.items()):
            best = sorted(values, key=lambda w: (-values[w], -vocab[w][0], w))[:10]
            out.write(key + "".join("\t"+w+" "+vocab[w][1] for w in best) + "\n")
    print("Prediction contexts:", len(pairs))

if __name__ == "__main__":
    build(Path(sys.argv[1]), Path(sys.argv[2]))
