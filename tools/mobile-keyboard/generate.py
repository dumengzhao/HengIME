"""Generate offline tables. Pass https://www.unicode.org/Public/17.0.0/emoji/emoji-test.txt as argv[1]."""
from pathlib import Path
import sys
import string
import unicodedata

here = Path(__file__).parent
groups = {}
def add(name, items):
    groups[name] = list(dict.fromkeys(items))

def block(name, spans, preferred=""):
    result = list(preferred)
    for span in spans.split():
        first, last = span.split("-")
        for cp in range(int(first,16),int(last,16)+1):
            ch = chr(cp)
            if unicodedata.category(ch)[0] in "LNPS":
                result.append(ch)
    add(name, result)

def write(name):
    with (here/name).open("w",encoding="utf8") as out:
        for group, items in groups.items():
            print(group, *items, sep="\t", file=out)
    print(name, len(groups),len(set(x for v in groups.values() for x in v)))
    groups.clear()

add("常用",list("，。？！、：；“”‘’（）《》") + ["——","……"] + list("～·￥@#%&*/+-=~…—「」【】✓×★☆♥→"))
block("中文","3001-301F FE10-FE19 FE30-FE4F","，。？！、：；“”‘’（）《》「」『』【】〔〕〈〉—…·～￥﹏﹑﹔﹖﹗")
add("英文", string.punctuation+"‘’“”‹›«»—–…•©®™")
add("成对",'“” ‘’ （） 《》 〈〉 【】 「」 『』 〔〕 〖〗 〘〙 〚〛 ｛｝ ［］ 〝〞 "" \'\' () [] {} <> «» ‹› ⌈⌉ ⌊⌋ —— ……'.split())
block("数学","2200-22FF 27C0-27EF","+-×÷=≠≈≤≥±%‰‱°℃√∞∑π²³½¼¾∏∫∂∇∈∩∪∧∨∠⊥∥∴∵⇒⇔")
block("序号","2460-24FF 2776-2793 3251-325F 32B1-32BF 3220-3229 3280-3289","①②③④⑤⑥⑦⑧⑨⑩")
block("数字","2150-218B 2070-209F","0123456789零〇一二三四五六七八九十百千万亿兆两壹贰叁肆伍陆柒捌玖拾佰仟萬億圆角分点第初廿卅卌¹²³")
block("箭头","2190-21FF 27F0-27FF 2900-297F 2B00-2B11","←↑→↓↖↗↘↙↔↕⇐⇑⇒⇓⇔")
block("图形","25A0-25FF 2B12-2B57","■□●○▲△▼▽◆◇★☆♥♡")
block("特殊","2600-26FF 2700-2775 2794-27BF","✓✔✕✗✘✦✧★☆♥♡♠♣♦♤♧♢♂♀☀☁☂☃☎☏")
block("单位","3300-33FF","℃℉°′″‰％㎡㎥㎞㎝㎜㎏㎎㎖㎗㏄ΩμÅℓ")
block("货币","20A0-20C0","￥$€£¥¢₩₹₽₿฿₫₱₺₴₦₨₪¤元圆角分")
block("标点","2010-205E 2E00-2E52 FE50-FE6B","·•…‥—–―※†‡§¶№©®™")
block("全角","FF01-FF60 FFE0-FFE6")
block("拼音","3105-312F 31A0-31BF","āáǎàēéěèīíǐìōóǒòūúǔùǖǘǚǜüêńňǹḿĀÁǍÀĒÉĚÈĪÍǏÌŌÓǑÒŪÚǓÙǕǗǙǛÜÊˉˊˇˋ˙")
block("音标","0250-02AF 02B0-02FF","ɑɒæʌəɜɛɪɔʊθðʃʒŋːˈˌ")
block("希腊","0370-03FF","αβγδεζηθικλμνξοπρστυφχψωΑΒΓΔΕΖΗΘΙΚΛΜΝΞΟΠΡΣΤΥΦΧΨΩ")
block("俄文","0400-045F","АБВГДЕЁЖЗИЙКЛМНОПРСТУФХЦЧШЩЪЫЬЭЮЯабвгдеёжзийклмнопрстуфхцчшщъыьэюя")
block("日文","3041-309F 30A0-30FF FF61-FF9F")
block("韩文","3131-318E")
block("拉丁","00C0-017F 0180-024F")
block("制表","2500-259F")
block("技术","2300-23FF 2100-214F","⌘⌥⇧⌃⎋⇥⇪↩⌫⌦⏎⌂⌚⌛⌨")
block("音乐","2669-266F 1D100-1D12F","♪♫♬♩♭♮♯")
block("偏旁","2E80-2EF3 2F00-2FD5 31C0-31E3","亻彳扌氵冫忄纟艹宀辶阝讠钅饣礻衤灬刂犭疒攵")
add("表情", ":-) :-) :) :( :D ;) ^_^ ^ω^ >_< T_T QAQ QwQ Orz =_= (笑) (哭) (≧▽≦) (•‿•) (◕‿◕) (╥﹏╥) (ง'̀-'́)ง (｡•́︿•̀｡) (๑•̀ㅂ•́)و✧ (づ￣³￣)づ".split())
write("symbols.tsv")

names = dict(zip(["Smileys & Emotion","People & Body","Animals & Nature","Food & Drink","Travel & Places","Activities","Objects","Symbols","Flags"],
                 ["笑脸","人物","自然","食物","旅行","活动","物品","符号","旗帜"]))
add("常用","😂 🤣 😊 🥰 😍 😘 😄 😁 😅 🤔 😏 😭 🥹 🥺 😎 🤭 👍 👏 🙏 🤝 👌 💪 ✌️ ❤️ 💕 🌹 🎉 🔥 💯 ✅ 👀 🙃 😆 😋 😴 😡 😱 🤗 😜 🤩".split())
variants = {}
for line in Path(sys.argv[1]).read_text(encoding="utf8").splitlines():
    if line.startswith("# group: "):
        group = line[9:]
    if "; fully-qualified" not in line:
        continue
    seq = "".join(chr(int(cp,16)) for cp in line.split(";")[0].split())
    tones = [ord(c)-0x1F3FB for c in seq if 0x1F3FB<=ord(c)<=0x1F3FF]
    if tones:
        title = ["浅肤","较浅","中肤","较深","深肤"][tones[0]] if len(set(tones))==1 else "混合"
        variants.setdefault(title,[]).append(seq)
    else:
        groups.setdefault(names[group],[]).append(seq)
groups.update(variants)
write("emoji.tsv")
