//! 阶段 3b：纯 Rust 简繁转换（OpenCC 最大正向匹配算法）与 Emoji 滤镜。
//!
//! 零 C++ OpenCC 依赖：
//! - 内置高频简繁字/词歧义对照表（开箱即用，正确区分 后面/皇后、头发/发现、干净/干部、里面/里程 等）；
//! - 自动叠加 `<shared_data_dir>/opencc/STCharacters.txt`、`STPhrases.txt`、`TSCharacters.txt`、`TSPhrases.txt`（如存在）；
//! - 直接读取 `<shared_data_dir>/opencc/emoji.txt` 提供与雾凇一致的表情候选滤镜。

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use crate::fxhash::FxHashMap;

/// 内置高频简→繁词组消歧表（优先于单字映射，解决「一简对多繁」歧义）。
const BUILTIN_S2T_PHRASES: &[(&str, &str)] = &[
    ("后面", "後面"),
    ("以后", "以後"),
    ("之后", "之後"),
    ("然后", "然後"),
    ("最后", "最後"),
    ("后来", "後來"),
    ("后果", "後果"),
    ("后台", "後台"),
    ("皇后", "皇后"),
    ("天后", "天后"),
    ("头发", "頭髮"),
    ("理发", "理髮"),
    ("白发", "白髮"),
    ("发现", "發現"),
    ("开发", "開發"),
    ("发展", "發展"),
    ("发送", "發送"),
    ("发表", "發表"),
    ("发布", "發布"),
    ("发明", "發明"),
    ("发生", "發生"),
    ("出发", "出發"),
    ("干净", "乾淨"),
    ("干燥", "乾燥"),
    ("饼干", "餅乾"),
    ("干部", "幹部"),
    ("干活", "幹活"),
    ("干嘛", "幹嘛"),
    ("干什么", "幹什麼"),
    ("干涉", "干涉"),
    ("里面", "裡面"),
    ("这里", "這裡"),
    ("那里", "那裡"),
    ("哪里", "哪裡"),
    ("心里", "心裡"),
    ("家里", "家裡"),
    ("公里", "公里"),
    ("里程", "里程"),
    ("软件", "軟件"),
    ("硬件", "硬件"),
    ("电脑", "電腦"),
    ("输入法", "輸入法"),
    ("操作系统", "操作系統"),
    ("人工智能", "人工智能"),
    ("计算机", "計算機"),
    ("程序员", "程序員"),
    ("开发者", "開發者"),
    ("简体", "簡體"),
    ("繁体", "繁體"),
    ("台湾", "台灣"),
    ("香港", "香港"),
    ("澳门", "澳門"),
    ("北京", "北京"),
    ("中国", "中國"),
    ("中国人", "中國人"),
    ("中华", "中華"),
    ("人民币", "人民幣"),
    ("为什么", "為什麼"),
    ("什么", "什麼"),
    ("怎么", "怎麼"),
    ("怎么样", "怎麼樣"),
    ("这么", "這麼"),
    ("那么", "那麼"),
    ("这个", "這個"),
    ("那个", "那個"),
    ("时候", "時候"),
    ("时间", "時間"),
    ("今天", "今天"),
    ("明天", "明天"),
    ("天气", "天氣"),
    ("吃饭", "吃飯"),
    ("一起", "一起"),
    ("已经", "已經"),
    ("现在", "現在"),
    ("感谢", "感謝"),
    ("帮助", "幫助"),
    ("开始", "開始"),
    ("方案", "方案"),
    ("金额", "金額"),
    ("反感", "反感"),
    ("海鸥", "海鷗"),
    ("高兴", "高興"),
    ("开心", "開心"),
    ("面条", "麵條"),
    ("面包", "麵包"),
    ("表面", "表面"),
    ("面对", "面對"),
    ("云彩", "雲彩"),
    ("云计算", "雲計算"),
    ("风云", "風雲"),
    ("钟表", "鐘錶"),
    ("手表", "手錶"),
    ("表现", "表現"),
    ("表达", "表達"),
    ("联系", "聯繫"),
    ("关系", "關係"),
    ("系统", "系統"),
    ("系列", "系列"),
    ("复杂", "複雜"),
    ("复习", "複習"),
    ("回复", "回復"),
    ("恢复", "恢復"),
    ("重复", "重複"),
    ("厉害", "厲害"),
    ("历史", "歷史"),
    ("日历", "日曆"),
    ("经历", "經歷"),
    ("简历", "簡歷"),
    ("应该", "應該"),
    ("反应", "反應"),
    ("响应", "響應"),
    ("答应", "答應"),
    ("准时", "準時"),
    ("准备", "準備"),
    ("标准", "標準"),
    ("批准", "批准"),
    ("只见", "只見"),
    ("一只", "一隻"),
    ("只有", "只有"),
    ("只要", "只要"),
    ("只是", "只是"),
    ("必须", "必須"),
    ("胡须", "鬍鬚"),
    ("头发丝", "頭髮絲"),
    ("出丑", "出醜"),
    ("丑陋", "醜陋"),
    ("松树", "松樹"),
    ("放松", "放鬆"),
    ("轻松", "輕鬆"),
    ("出征", "出征"),
    ("象征", "象徵"),
    ("特征", "特徵"),
    ("症结", "癥結"),
    ("症状", "症狀"),
];

/// 内置高频简→繁单字对照表（以空格分隔，每项严格为「1 简体字 + 1 繁体字」2 字符，由单测校验）。
const BUILTIN_S2T_PAIRS: &str = "\
万萬 与與 专專 业業 丛叢 东東 丝絲 丢丟 两兩 严嚴 丧喪 个個 丰豐 临臨 为為 丽麗 举舉 么麼 义義 乌烏 乐樂 \
乔喬 习習 乡鄉 书書 买買 乱亂 争爭 于於 亏虧 云雲 亚亞 产產 亩畝 亲親 亿億 仅僅 仆僕 从從 仓倉 \
仪儀 们們 价價 众眾 优優 伙夥 会會 伟偉 传傳 伤傷 伦倫 伪偽 体體 余餘 佣傭 侠俠 侣侶 侦偵 \
侧側 侨僑 俭儉 债債 倾傾 偿償 储儲 儿兒 兑兌 党黨 兰蘭 关關 兴興 兹茲 养養 兽獸 内內 冈岡 册冊 写寫 军軍 农農 \
冯馮 冲沖 决決 况況 冻凍 净淨 凄淒 凉涼 减減 凑湊 几幾 凤鳳 凭憑 凯凱 击擊 凿鑿 划劃 刘劉 则則 刚剛 创創 删刪 \
别別 刹剎 剂劑 剑劍 剥剝 剧劇 劝勸 办辦 务務 励勵 劲勁 劳勞 势勢 勋勳 汇匯 匮匱 区區 医醫 华華 协協 单單 卖賣 \
卢盧 卤鹵 卧臥 卫衛 却卻 厂廠 厅廳 历歷 厉厲 压壓 厌厭 厕廁 厢廂 厦廈 厨廚 县縣 参參 双雙 发發 变變 叙敘 叠疊 \
只隻 台臺 叶葉 号號 叹歎 吁籲 后後 吓嚇 吕呂 吗嗎 吨噸 听聽 启啟 吴吳 员員 呜嗚 咏詠 哑啞 哗嘩 唤喚 啸嘯 喷噴 \
嘱囑 嚣囂 团團 园園 围圍 国國 图圖 圆圓 圣聖 场場 坏壞 块塊 坚堅 坛壇 坝壩 坞塢 坟墳 坠墜 垄壟 垒壘 垦墾 垫墊 \
墙牆 堕墮 壳殼 壶壺 寿壽 够夠 梦夢 夹夾 夺奪 奋奮 奖獎 奥奧 妆妝 妇婦 妈媽 娇嬌 娱娛 婴嬰 婶嬸 孙孫 学學 宁寧 \
宝寶 实實 宠寵 审審 宪憲 宫宮 宽寬 宾賓 寝寢 对對 寻尋 导導 将將 尔爾 尘塵 尧堯 尴尷 尸屍 尽盡 层層 屉屜 届屆 \
属屬 屡屢 屿嶼 岁歲 岂豈 岗崗 岚嵐 岛島 岭嶺 岳嶽 峡峽 峦巒 崭嶄 巅巔 巩鞏 币幣 帅帥 师師 帐帳 帘簾 帜幟 带帶 \
帧幀 帮幫 广廣 庄莊 庆慶 庐廬 库庫 应應 庙廟 庞龐 废廢 开開 异異 弃棄 张張 弥彌 弯彎 弹彈 强強 归歸 当當 录錄 \
彻徹 径徑 御禦 忆憶 忏懺 忧憂 怀懷 态態 怂慫 怜憐 总總 恋戀 恳懇 恶惡 恼惱 悦悅 悬懸 悯憫 惊驚 惧懼 惨慘 惩懲 \
惫憊 惬愜 惭慚 惮憚 惯慣 愤憤 愿願 慑懾 战戰 戏戲 户戶 扑撲 执執 扩擴 扫掃 扬揚 扰擾 抚撫 抛拋 抠摳 抢搶 护護 \
报報 担擔 拟擬 拢攏 拣揀 拥擁 拦攔 拧擰 拨撥 择擇 挂掛 挚摯 挛攣 挟挾 挠撓 挡擋 挣掙 挤擠 挥揮 捞撈 损損 捡撿 \
换換 捣搗 据據 掳擄 掷擲 掸撣 掺摻 揽攬 搀攙 搁擱 搂摟 搅攪 携攜 摄攝 摆擺 摇搖 摊攤 撑撐 撵攆 撷擷 攒攢 敌敵 \
敛斂 数數 斋齋 斗鬥 斩斬 断斷 无無 旧舊 时時 旷曠 昙曇 昼晝 显顯 晋晉 晒曬 晓曉 晕暈 晖暉 暂暫 术術 朴樸 机機 \
杀殺 杂雜 权權 杆桿 杠槓 条條 来來 杨楊 杰傑 板板 极極 构構 枢樞 枣棗 枪槍 枫楓 柜櫃 柠檸 栅柵 标標 栈棧 栋棟 \
栏欄 树樹 栖棲 样樣 档檔 桥橋 桦樺 桨槳 桩樁 检檢 椭橢 楼樓 榄欖 槛檻 槟檳 横橫 樱櫻 橱櫥 橹櫓 檀檀 欢歡 欧歐 \
歼殲 残殘 殒殞 殡殯 殴毆 毁毀 毅毅 毕畢 毙斃 毡氈 气氣 氢氫 氩氬 氧氧 氨氨 汉漢 汤湯 汹洶 沟溝 没沒 沤漚 沥瀝 \
沦淪 沧滄 沪滬 泄洩 泪淚 泻瀉 泼潑 泽澤 洁潔 洒灑 洼窪 浅淺 浆漿 浇澆 浊濁 测測 济濟 浏瀏 浑渾 浒滸 浓濃 浔潯 \
涛濤 涝澇 涞萊 涟漣 涡渦 涣渙 涤滌 润潤 涧澗 涨漲 涩澀 渊淵 渐漸 渔漁 渗滲 温溫 游游 湾灣 湿濕 溃潰 溅濺 滚滾 \
滞滯 满滿 滤濾 滥濫 滦灤 滨濱 滩灘 潇瀟 潍濰 潜潛 澜瀾 濒瀕 灭滅 灯燈 灵靈 灶灶 灾災 灿燦 炉爐 炖燉 点點 炼煉 \
炽熾 烁爍 烂爛 烛燭 烟煙 烦煩 烧燒 烩燴 烫燙 烬燼 热熱 焕煥 爱愛 爷爺 牍牘 牵牽 牺犧 犊犢 状狀 犹猶 狈狽 独獨 \
狭狹 狮獅 狰猙 狱獄 猎獵 猪豬 献獻 獭獺 玛瑪 环環 现現 玺璽 珐琺 珑瓏 琐瑣 琼瓊 瑶瑤 瓮甕 电電 画畫 畅暢 畴疇 \
疗療 疟瘧 疡瘍 疮瘡 疯瘋 痒癢 痨癆 痪瘓 痴癡 痹痺 瘪癟 瘫癱 瘾癮 癞癩 癣癬 癫癲 皱皺 盐鹽 监監 盖蓋 盗盜 盘盤 \
着著 睁睜 睐睞 瞒瞞 瞩矚 瞪瞪 瞬瞬 瞰瞰 瞳瞳 瞻瞻 矫矯 矶磯 矾礬 矿礦 码碼 砖磚 砚硯 砺礪 砾礫 础礎 硕碩 确確 \
碍礙 碱鹼 礼禮 祷禱 祸禍 禄祿 禅禪 离離 秃禿 秆稈 种種 科科 积積 称稱 秽穢 税稅 稳穩 穷窮 窃竊 窍竅 窑窯 窜竄 \
窝窩 窥窺 竖豎 竞競 笃篤 笋筍 笔筆 笺箋 笼籠 筑築 筛篩 筝箏 筹籌 签簽 简簡 算算 箩籮 箫蕭 篮籃 篱籬 籍籍 类類 \
粤粵 粪糞 粮糧 纠糾 红紅 纤纖 约約 级級 纪紀 纫紉 纬緯 纯純 纱紗 纲綱 纳納 纵縱 纶綸 纷紛 纸紙 纹紋 纺紡 纽紐 \
线線 练練 组組 绅紳 细細 织織 终終 绊絆 经經 绑綁 绒絨 结結 绕繞 绘繪 给給 绚絢 绛絳 络絡 绝絕 绞絞 统統 绢絹 \
绣繡 绥綏 继繼 绩績 绪緒 续續 绮綺 绯緋 绰綽 绳繩 维維 绵綿 绷繃 绸綢 综綜 绽綻 绿綠 缀綴 缄緘 缅緬 缆纜 缉緝 \
缎緞 缓緩 缔締 缕縷 编編 缘緣 缚縛 缝縫 缠纏 缨纓 缩縮 缴繳 网網 罗羅 罚罰 罢罷 羁羈 羟羥 羡羨 翘翹 耸聳 耻恥 \
耽耽 聂聶 职職 联聯 聘聘 聪聰 肃肅 肠腸 肤膚 肮骯 肾腎 肿腫 胀脹 胁脅 胆膽 胜勝 脉脈 脱脫 脸臉 腊臘 腌醃 脑腦 \
脚腳 腻膩 腾騰 胶膠 脸臉 临臨 舰艦 舱艙 艰艱 艳豔 艺藝 节節 芦蘆 苇葦 苍蒼 苏蘇 苑苑 苔苔 苹蘋 茁茁 范範 茎莖 \
茧繭 茨茨 荆荊 荐薦 荣榮 药藥 荷荷 莅蒞 莱萊 莲蓮 获獲 莹瑩 莺鶯 菇菇 菊菊 菌菌 菜菜 菠菠 华華 菱菱 萌萌 萎萎 \
萝蘿 萤螢 营營 萧蕭 萨薩 著著 葛葛 葡葡 董董 葫葫 葬葬 葱蔥 葵葵 蒂蒂 蒋蔣 蒙蒙 蒜蒜 蒸蒸 蓄蓄 蓉蓉 蓝藍 蓟薊 \
蓬蓬 蔑蔑 蔓蔓 蔗蔗 蔚蔚 蔡蔡 蔬蔬 蕴蘊 薪薪 薯薯 藏藏 藻藻 虏虜 虑慮 虚虛 虱蝨 虽雖 虾蝦 蚀蝕 蚁蟻 蚂螞 蚕蠶 \
蚜蚜 蚝蠔 蛙蛙 蛛蛛 蛮蠻 蛰蟄 蜕蛻 蜗蝸 蜡蠟 蝇蠅 蝉蟬 蝎蠍 蝶蝶 补補 衬襯 衷衷 袜襪 袭襲 装裝 裤褲 覆覆 见見 \
观觀 规規 觅覓 视視 览覽 觉覺 触觸 誉譽 警警 计計 订訂 认認 讨討 让讓 训訓 议議 讯訊 记記 讲講 讳諱 讶訝 许許 \
讹訛 论論 讼訟 讽諷 设設 访訪 诀訣 证證 评評 诅詛 识識 诈詐 诉訴 诊診 词詞 译譯 试試 诗詩 诚誠 话話 诞誕 询詢 \
该該 详詳 语語 误誤 说說 诵誦 请請 诸諸 诺諾 读讀 课課 谁誰 调調 谅諒 谈談 谊誼 谋謀 谍諜 谎謊 谐諧 谓謂 谚諺 \
谜謎 谢謝 谣謠 谤謗 谦謙 谨謹 谬謬 谭譚 谱譜 谴譴 岂豈 竖豎 贝貝 贞貞 负負 贡貢 财財 责責 贤賢 败敗 账賬 货貨 \
质質 贩販 贪貪 贫貧 贬貶 购購 贮貯 贯貫 贱賤 贴貼 贵貴 贷貸 贸貿 费費 贺賀 贼賊 贾賈 贿賄 资資 赋賦 赌賭 赏賞 \
赐賜 赔賠 赖賴 赘贅 赚賺 赛賽 赞讚 赠贈 赡贍 赢贏 赵趙 赶趕 趋趨 跃躍 践踐 踊踴 躯軀 车車 轧軋 轨軌 轩軒 转轉 \
轮輪 软軟 轰轟 轻輕 载載 较較 辅輔 辆輛 辈輩 辉輝 辑輯 输輸 辖轄 辕轅 辞辭 辟闢 辩辯 辫辮 边邊 辽遼 达達 迁遷 \
过過 迈邁 运運 还還 这這 进進 远遠 违違 连連 迟遲 迹跡 适適 选選 逊遜 递遞 逻邏 遗遺 遥遙 邓鄧 邮郵 邻鄰 郁鬱 \
郑鄭 酿釀 释釋 鉴鑒 针針 钉釘 钓釣 钙鈣 钝鈍 钞鈔 钟鍾 钠鈉 钢鋼 钦欽 钧鈞 铃鈴 钮鈕 钱錢 钻鑽 铁鐵 铂鉑 铅鉛 \
铆鉚 铜銅 铝鋁 铭銘 铬鉻 铮錚 银銀 铸鑄 铺鋪 链鏈 销銷 锁鎖 锅鍋 锋鋒 错錯 锡錫 锣鑼 锤錘 锥錐 锦錦 键鍵 锯鋸 \
镇鎮 镜鏡 长長 门門 闪閃 闭閉 问問 闯闖 闰閏 闲閒 间間 闷悶 闸閘 闹鬧 闻聞 闽閩 阀閥 阁閣 阅閱 阉閹 阎閻 阐闡 \
阔闊 队隊 阳陽 阴陰 阵陣 阶階 际際 陆陸 陈陳 陕陝 险險 随隨 隐隱 隶隸 难難 雏雛 雾霧 静靜 韦韋 韧韌 韩韓 韵韻 \
页頁 顶頂 顷頃 项項 顺順 须須 顽頑 顾顧 顿頓 颁頒 颂頌 预預 颅顱 领領 颇頗 颈頸 颊頰 频頻 颗顆 题題 额額 颜顏 \
颠顛 颤顫 风風 飘飄 飞飛 饥饑 饭飯 饮飲 饰飾 饱飽 饲飼 饶饒 饺餃 饼餅 饿餓 馁餒 馆館 马馬 驭馭 驰馳 驱驅 驳駁 \
驴驢 驶駛 驻駐 驼駝 驾駕 骂罵 骄驕 骆駱 骇駭 验驗 骑騎 骗騙 骚騷 骤驟 鱼魚 鲁魯 鲜鮮 鲸鯨 鸟鳥 鸡雞 鸣鳴 鸥鷗 \
鸦鴉 鸭鴨 鸿鴻 鸽鴿 鹅鵝 鹤鶴 鹰鷹 麦麥 齐齊 齿齒 龄齡 龙龍 龟龜";

/// 简繁双向转换器 + Emoji 词典。
pub struct OpenCc {
    s2t_phrases: FxHashMap<String, String>,
    s2t_chars: FxHashMap<char, char>,
    t2s_phrases: FxHashMap<String, String>,
    t2s_chars: FxHashMap<char, char>,
    max_s2t_len: usize,
    max_t2s_len: usize,
    emoji_map: FxHashMap<String, Vec<String>>,
}

impl OpenCc {
    /// 构建含内置高频简繁表的转换器。
    pub fn builtin() -> Self {
        let mut cc = Self {
            s2t_phrases: FxHashMap::default(),
            s2t_chars: FxHashMap::default(),
            t2s_phrases: FxHashMap::default(),
            t2s_chars: FxHashMap::default(),
            max_s2t_len: 1,
            max_t2s_len: 1,
            emoji_map: FxHashMap::default(),
        };

        // 解析内置空格分隔的单字成对表（每项严格 2 字符，防奇偶错位）
        for pair in BUILTIN_S2T_PAIRS.split_whitespace() {
            let mut it = pair.chars();
            if let (Some(s), Some(t), None) = (it.next(), it.next(), it.next()) {
                if s != t {
                    cc.s2t_chars.entry(s).or_insert(t);
                    cc.t2s_chars.entry(t).or_insert(s);
                }
            }
        }

        // 解析内置消歧词组表
        for &(s, t) in BUILTIN_S2T_PHRASES {
            let slen = s.chars().count();
            let tlen = t.chars().count();
            cc.s2t_phrases.insert(s.to_string(), t.to_string());
            if slen > cc.max_s2t_len {
                cc.max_s2t_len = slen;
            }
            cc.t2s_phrases.entry(t.to_string()).or_insert_with(|| s.to_string());
            if tlen > cc.max_t2s_len {
                cc.max_t2s_len = tlen;
            }
        }

        cc
    }

    /// 加载内置表，并叠加 `<shared_dir>/opencc/` 中的 `emoji.txt` 及可选 OpenCC `.txt` 简繁表。
    pub fn load_from_rime_shared(shared_dir: &Path) -> Self {
        let mut cc = Self::builtin();
        let opencc_dir = shared_dir.join("opencc");
        if !opencc_dir.is_dir() {
            return cc;
        }
        cc.load_emoji_txt(&opencc_dir.join("emoji.txt"));
        cc.load_s2t_txt(&opencc_dir.join("STCharacters.txt"), false);
        cc.load_s2t_txt(&opencc_dir.join("STPhrases.txt"), true);
        cc.load_t2s_txt(&opencc_dir.join("TSCharacters.txt"), false);
        cc.load_t2s_txt(&opencc_dir.join("TSPhrases.txt"), true);
        cc
    }

    fn load_emoji_txt(&mut self, path: &Path) {
        let Ok(file) = File::open(path) else { return };
        let reader = BufReader::with_capacity(64 * 1024, file);
        for line in reader.lines().map_while(Result::ok) {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let Some((key, vals)) = line.split_once('\t') else {
                continue;
            };
            let key = key.trim();
            if key.is_empty() {
                continue;
            }
            let mut emojis = Vec::new();
            for tok in vals.split_whitespace() {
                // `emoji.txt` 格式为 `词\t词 😄 😁`，跳过与原词相同的首项
                if tok != key && !emojis.iter().any(|e| e == tok) {
                    emojis.push(tok.to_string());
                }
            }
            if !emojis.is_empty() {
                self.emoji_map.insert(key.to_string(), emojis);
            }
        }
    }

    fn load_s2t_txt(&mut self, path: &Path, is_phrase: bool) {
        let Ok(file) = File::open(path) else { return };
        let reader = BufReader::new(file);
        for line in reader.lines().map_while(Result::ok) {
            let Some((k, v)) = line.split_once('\t') else {
                continue;
            };
            let k = k.trim();
            let first_val = v.split_whitespace().next().unwrap_or("").trim();
            if k.is_empty() || first_val.is_empty() {
                continue;
            }
            let klen = k.chars().count();
            if is_phrase || klen > 1 {
                self.s2t_phrases.insert(k.to_string(), first_val.to_string());
                if klen > self.max_s2t_len {
                    self.max_s2t_len = klen;
                }
            } else if let (Some(kc), Some(vc)) = (k.chars().next(), first_val.chars().next()) {
                self.s2t_chars.insert(kc, vc);
            }
        }
    }

    fn load_t2s_txt(&mut self, path: &Path, is_phrase: bool) {
        let Ok(file) = File::open(path) else { return };
        let reader = BufReader::new(file);
        for line in reader.lines().map_while(Result::ok) {
            let Some((k, v)) = line.split_once('\t') else {
                continue;
            };
            let k = k.trim();
            let first_val = v.split_whitespace().next().unwrap_or("").trim();
            if k.is_empty() || first_val.is_empty() {
                continue;
            }
            let klen = k.chars().count();
            if is_phrase || klen > 1 {
                self.t2s_phrases.insert(k.to_string(), first_val.to_string());
                if klen > self.max_t2s_len {
                    self.max_t2s_len = klen;
                }
            } else if let (Some(kc), Some(vc)) = (k.chars().next(), first_val.chars().next()) {
                self.t2s_chars.insert(kc, vc);
            }
        }
    }

    /// 简体 → 繁体（OpenCC 最大正向匹配）。
    pub fn simp_to_trad(&self, text: &str) -> String {
        convert_max_match(text, &self.s2t_phrases, &self.s2t_chars, self.max_s2t_len)
    }

    /// 繁体 → 简体（OpenCC 最大正向匹配）。
    pub fn trad_to_simp(&self, text: &str) -> String {
        convert_max_match(text, &self.t2s_phrases, &self.t2s_chars, self.max_t2s_len)
    }

    /// 查询词条关联的 Emoji 列表（来自 `opencc/emoji.txt`）。
    #[inline]
    pub fn lookup_emoji(&self, word: &str) -> Option<&[String]> {
        self.emoji_map.get(word).map(|v| v.as_slice())
    }

    #[inline]
    pub fn emoji_count(&self) -> usize {
        self.emoji_map.len()
    }
}

fn convert_max_match(
    text: &str,
    phrases: &FxHashMap<String, String>,
    chars_map: &FxHashMap<char, char>,
    max_len: usize,
) -> String {
    if text.is_ascii() {
        return text.to_string();
    }
    let char_indices: Vec<(usize, char)> = text.char_indices().collect();
    let n = char_indices.len();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;

    while i < n {
        let mut matched = false;
        let max_try = (n - i).min(max_len);
        if max_try >= 2 {
            let start_byte = char_indices[i].0;
            for len in (2..=max_try).rev() {
                let end_byte = if i + len < n {
                    char_indices[i + len].0
                } else {
                    text.len()
                };
                let slice = &text[start_byte..end_byte];
                if let Some(rep) = phrases.get(slice) {
                    out.push_str(rep);
                    i += len;
                    matched = true;
                    break;
                }
            }
        }
        if !matched {
            let ch = char_indices[i].1;
            out.push(chars_map.get(&ch).copied().unwrap_or(ch));
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simp_to_trad_disambiguates_phrases_and_chars() {
        for pair in BUILTIN_S2T_PAIRS.split_whitespace() {
            assert_eq!(pair.chars().count(), 2, "invalid S2T pair: {pair}");
        }
        let cc = OpenCc::builtin();
        assert_eq!(cc.simp_to_trad("中国输入法"), "中國輸入法");
        assert_eq!(cc.simp_to_trad("后面和皇后"), "後面和皇后");
        assert_eq!(cc.simp_to_trad("头发被发现"), "頭髮被發現");
        assert_eq!(cc.simp_to_trad("干净的干部"), "乾淨的幹部");
        assert_eq!(cc.trad_to_simp("中國輸入法"), "中国输入法");
    }
}
