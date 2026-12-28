//! Slint 桌面自绘 UI 场景定义（候选窗 / 设置窗 / 工具窗 / 软键盘 / 截图覆盖窗）。

slint::slint! {
    export struct CandCell {
        num: string,
        nw: int,        // 序号实际宽度（实测，避免固定列宽把正文推远）
        text: string,
        hl: bool,
        x: int,
        y: int,
        w: int,
        // 纯表情候选：Slint 画不了彩色 emoji 字形，改用雪碧图贴图
        img: image,
        has-img: bool,
        // 序号隐藏（透明）而不是删掉：保留占位，切行时正文不会左右跳
        num-hidden: bool,
    }
    // 微信输入法式候选窗（单窗口两态，仅宽高与内容不同）：
    // 收起 = 高 40px，只露出流式格子第一行（页 1 候选），右上 ▾ + 菜单（预留）
    // 展开 = 变高，整窗一行行候选词（第一行原内容 + 真实候选 + 同音词），
    //        Flickable 滚动 + 自绘滚动条，按钮消失
    export component CandWindow inherits Window {
        in property <bool> expanded;
        in property <int> panel-width;
        in property <int> panel-height;   // 展开态可视高度
        in property <int> menu-height;    // ☰ 菜单态窗口高度
        in property <int> content-height; // 展开态内容总高（滚动范围）
        in property <[CandCell]> all-cells;
        in property <bool> menu-open; // ☰ 菜单打开（覆盖层显示 符号/常用语/设置）
        in property <int> hl-y;       // 高亮格 y（逻辑 px），变化时滚动跟随
        in property <bool> ascii;     // true = 英文模式（切换提示用）
        in property <int> hint;       // 中英切换瞬态提示：0=无 1=中 2=英
        in property <bool> hint-only; // hint 独占气泡形态：窗口临时缩成胶囊，候选内容全部隐藏
        in property <string> input-text; // 内嵌关时有值（独立字母窗口显示用）
        // 拼音光标：input-text 里光标左侧的那一段，用它的排版宽度定位竖线
        in property <string> letters-prefix;
        // 字母区是否显示在候选窗上方（无字母区时收起条需自己垂直居中）
        in property <bool> show-letters;
        // 收起态首行下移量：条高 34、格高 26，垂直居中需 y=4 而非设计稿的 2，
        // 即补 2×k。右侧 ▾/☰ 按 (条高-28)/2 居中于条区，候选格若不同步补这 2×k
        // 就会与两个按钮差半个格高（用户看到的「选中区域与按钮没水平对齐」）。
        // 展开态不加：多行网格按行距铺满，content-height 由 Rust 侧按行数算。
        in property <length> bar-y-offset: !root.expanded ? root.font-scale * 2px : 0px;
        in property <int> cand-font;  // 候选字号（7 档刻度：14-20，默认 16 = 第 3 档）
        in property <float> font-scale; // 字号缩放系数 k = 字号/14（DPI 式等比）
        // ===== 字母区已内嵌进本窗口 =====
        // 合并成单窗口的原因：原来字母区(win=2)与候选窗(win=0)是两个独立 NSPanel，
        // 每条指令都 DispatchQueue.main.async 派发，两窗帧在主线程队列交替，
        // 重叠区会出现「新旧帧不一致」的中间态 —— 表现为输入时随机冒出一条缝。
        // 合并后一次贴帧，缝隙从根上消失。
        // 字母行高（0 = 不显示字母区）。
        in property <length> letters-row-h: root.show-letters ? root.font-scale * 18px : 0px;
        // —— 自定义配色（源补丁 style/heng_* 直读，不走 librime 部署语义）——
        // 主预览容器背景色
        in property <color> col-container;
        // 选中区域背景色（alpha=0 = 不填充，露出容器底色）
        in property <color> col-hilite-back;
        // 选中区域字体色
        in property <color> col-hilite-text;
        // 未选中候选词字体色（容器转深色时必需，否则深底深字）
        in property <color> col-cand-text;
        // 文字粗细（400 常规 / 500 中黑 / 600 半粗 / 700 加粗）
        in property <int> weight-text: 400;
        in property <int> weight-hilite: 600;
        // —— 文本测宽探针 ——
        // 候选格宽度必须用"真实排版宽度"而不是估算表：估算系数随字号漂移，
        // 字号一改就全员省略号（历史事故）。探针 Text 与候选格同字号、
        // 置于窗口外不参与渲染；preferred-width 即该文本在此字号下的精确宽。
        in property <string> probe-text;
        in property <int> probe-font;
        // 测宽用的字重：默认按最粗量（800），保证加粗的选中格也不会因
        // 实测偏窄而 elide 出省略号（"ok" 这类短英文最容易踩）
        in property <int> probe-weight: 800;
        out property <length> probe-width: ptx.preferred-width;
        out property <length> win-h: root.height;
        ptx := Text {
            x: 0;
            y: -100px;
            text: root.probe-text;
            font-size: root.probe-font * 1px;
            font-weight: root.probe-weight;
        }
        // 字母区光标定位探针：与字母区同字号，量出光标前缀的排版宽度
        lpx := Text {
            x: 0;
            y: -100px;
            text: root.letters-prefix;
            font-size: root.cand-font * 1px;
        }
        width: root.hint-only ? 30px : root.panel-width * 1px;
        height: root.hint-only ? 30px
            : (root.letters-row-h
            + (root.menu-open ? root.menu-height * 1px
            : (root.expanded ? root.panel-height * 1px
            : root.font-scale * 34px)));
        background: transparent;
        // 外层圆角容器：窗口本身透明，圆角靠这层裁出（三形态共用：候选/展开/气泡）
        // 气泡态 = 深色半透明胶囊（白字大字，明暗背景均可读），与候选浅底区分开
        round := Rectangle {
            x: 0;
            y: 0;
            width: parent.width;
            height: parent.height;
        background: root.hint-only ? #404048E6 : root.col-container;
        // 内嵌字母区：贴在容器顶部（原来它是独立悬浮窗口）
        Text {
            x: 10px;
            y: 0;
            width: parent.width - 20px;
            height: root.letters-row-h;
            text: root.input-text;
            color: root.col-cand-text;
            font-size: root.cand-font * 1px;
            vertical-alignment: center;
            overflow: elide;
            visible: root.letters-row-h > 0px && !root.hint-only;
        }
        // 字母区光标：一条 1px 竖线，标出当前编辑到哪个字母（内嵌关时宿主不画）
        if root.letters-row-h > 0px && !root.hint-only: Rectangle {
            x: (10px + lpx.preferred-width) < (parent.width - 12px) ? (10px + lpx.preferred-width) : (parent.width - 12px);
            y: (root.letters-row-h - root.font-scale * 13px) / 2;
            width: 1px;
            height: root.font-scale * 13px;
            background: root.col-cand-text;
        }
        // 字母区内嵌后整个窗口是一个圆角矩形，不再需要「顶部方角」拼接技巧
        border-top-left-radius: root.hint-only ? 10px : root.font-scale * 8px;
        border-top-right-radius: root.hint-only ? 10px : root.font-scale * 8px;
        border-bottom-left-radius: root.hint-only ? 10px : root.font-scale * 8px;
        border-bottom-right-radius: root.hint-only ? 10px : root.font-scale * 8px;
        // 候选词流式格子（两态共用；收起时 40px 窗口只露出第一行）
        flick := Flickable {
            visible: !root.hint-only;
            x: 0;
            y: root.letters-row-h;
            width: parent.width;
            height: parent.height - root.letters-row-h;
            content-height: root.expanded ? root.content-height * 1px : (root.height - root.letters-row-h);
            Rectangle {
                width: parent.width;
                height: root.expanded ? root.content-height * 1px : (root.height - root.letters-row-h);



                for cell[idx] in root.all-cells: Rectangle {
                    x: cell.x * 1px;
                    // 收起态无字母区时补半格下移：设计稿首行 y=2 是为与字母窗
                    // 收紧拼接用的，独立字母区没起来时条内就只剩下 6px 下留白，
                    // 文字重心偏上、与右上角按 (height-h)/2 居中的 ▾/☰ 对不齐。
                    y: cell.y * 1px + root.bar-y-offset;
                    width: cell.w * 1px;
                    height: root.font-scale * 26px;
                    border-radius: root.font-scale * 8px;
                    // 只有选中项有背景药丸，其余纯文字不加底色区分边界
                    background: cell.hl ? root.col-hilite-back : transparent;
                    // 绝对定位（不用 HorizontalLayout：其对齐语义不好控）。
                    // 序号与正文各自占满格高、垂直居中；间距由实测序号宽 + gap 控制
                    property <length> pad-l: root.font-scale * 6px;
                    property <length> pad-r: root.font-scale * 6px;
                    property <length> gap-in: root.font-scale * 3px;
                    Text {
                        // 序号：宽度按本格实际数字实测，空串即不占宽（正文不被推远）
                        x: pad-l;
                        y: 0;
                        width: cell.nw * 1px;
            height: parent.height;
                        text: cell.num;
                        opacity: cell.num-hidden ? 0 : 1;
                        // 与正文同色（原来浅灰/浅蓝在浅底上不显眼）
                        color: cell.hl ? root.col-hilite-text : root.col-cand-text;
                        font-weight: cell.hl ? root.weight-hilite : root.weight-text;
                        font-size: root.font-scale * 11px;
                        vertical-alignment: center;
                    }
                    if cell.has-img: Image {
                        x: pad-l + cell.nw * 1px + gap-in;
                        y: (parent.height - root.font-scale * 20px) / 2;
                        width: root.font-scale * 20px;
                        height: root.font-scale * 20px;
                        source: cell.img;
                    }
                    if !cell.has-img: Text {
                        // 正文：右边界对称留白
                        x: pad-l + cell.nw * 1px + gap-in;
                        y: 0;
                        width: parent.width - pad-l - pad-r - cell.nw * 1px - gap-in;
            height: parent.height;
                        text: cell.text;
                        color: cell.hl ? root.col-hilite-text : root.col-cand-text;
                        font-weight: cell.hl ? root.weight-hilite : root.weight-text;
                        font-size: root.cand-font * 1px;
                        vertical-alignment: center;
                        overflow: elide;
                    }
                    TouchArea {
                        mouse-cursor: pointer;
                        clicked => { root.candidate_clicked(idx); }
                    }
                }
            }
        }



        // 展开态自绘滚动条（thumb 高 = 轨道高 × 可视/内容；位置 clamp 防负坐标）
        property <length> track-h: Math.max(1px, flick.height - 12px);
        property <length> scroll-range: Math.max(1px, root.content-height * 1px - flick.height);
        property <length> thumb-h: Math.min(track-h,
            Math.max(30px, track-h * flick.height
                / Math.max(1px, root.content-height * 1px)));
        if root.expanded && !root.hint-only: Rectangle {
            x: parent.width - root.font-scale * 5px;
            y: root.letters-row-h + root.font-scale * 6px;
            width: root.font-scale * 3px;
            height: track-h;
            border-radius: root.font-scale * 2px;
            background: #d8dce2;
            Rectangle {
                width: parent.width;
                border-radius: root.font-scale * 2px;
                background: #aeb4bd;
                y: Math.min(track-h - thumb-h,
                    Math.max(0px, (track-h - thumb-h)
                        * ((0px - flick.content-y) / scroll-range)));
                height: thumb-h;
            }
        }
        // 收起态右上按钮（▾ 展开 / ☰ 菜单）：均只响应鼠标点击，键盘不进入
        //（→ 到最后一个预选词即展开，不经过图标焦点）
        // 图标用 Path/色块矢量绘制而非字符 "▾"/"☰"：Windows 默认字体缺
        // 这两个码位的字形，软件渲染器不做逐字形回退，会渲染成空白
        if !root.expanded && !root.hint-only: Rectangle {
            x: parent.width - root.font-scale * 58px;
            y: root.letters-row-h
                + (parent.height - root.letters-row-h - root.font-scale * 28px) / 2;
            width: root.font-scale * 26px;
            height: root.font-scale * 28px;
            border-radius: root.font-scale * 8px;
            background: ta_arrow.has-hover ? #e8ebef : transparent;
            // 图形本身也随字号等比缩放（此前固定 8×5，大字号下显得很小）
            Path {
                width: root.font-scale * 8px;
                height: root.font-scale * 5px;
                x: (parent.width - root.font-scale * 8px) / 2;
                y: (parent.height - root.font-scale * 5px) / 2;
                viewbox-width: 8;
                viewbox-height: 5;
                commands: "M 0 0 L 8 0 L 4 5 Z";
                fill: #666666;
            }
            ta_arrow := TouchArea {
                mouse-cursor: pointer;
                clicked => { root.toggle_expand(); }
            }
        }
        if !root.expanded && !root.hint-only: Rectangle {
            x: parent.width - root.font-scale * 30px;
            y: root.letters-row-h
                + (parent.height - root.letters-row-h - root.font-scale * 28px) / 2;
            width: root.font-scale * 26px;
            height: root.font-scale * 28px;
            border-radius: root.font-scale * 8px;
            background: ta_menu.has-hover ? #e8ebef : transparent;
            Rectangle {
                width: root.font-scale * 12px;
                height: root.font-scale * 8px;
                x: (parent.width - root.font-scale * 12px) / 2;
                y: (parent.height - root.font-scale * 8px) / 2;
                Rectangle { y: 0; width: parent.width; height: root.font-scale * 1.5px; background: #666666; }
                Rectangle { y: root.font-scale * 3.25px; width: parent.width; height: root.font-scale * 1.5px; background: #666666; }
                Rectangle { y: root.font-scale * 6.5px; width: parent.width; height: root.font-scale * 1.5px; background: #666666; }
            }
            ta_menu := TouchArea {
                mouse-cursor: pointer;
                clicked => { root.menu_clicked(); }
            }
        }
        // ☰ 菜单覆盖层（表情 / 符号 打开长驻工具窗，设置打开设置窗）
        if root.menu-open && !root.hint-only: Rectangle {
            x: 0;
            y: root.letters-row-h;
            width: parent.width;
            height: parent.height - root.letters-row-h;
            background: root.col-container;
            border-radius: 8px;
            // 空白处点击 → 整窗关闭；垫底（后声明的元素在上层，放在菜单项
            // 之后会把整窗点击吞掉、菜单项永远点不到）
            TouchArea {
                clicked => { root.menu_dismissed(); }
            }
            VerticalLayout {
                padding: 4px;
                spacing: 2px;
                for name[mi] in ["表情", "符号", "设置"]: Rectangle {
                    height: 34px;
                    border-radius: 6px;
                    background: ta-mi.has-hover ? #e8ebef : transparent;
                    HorizontalLayout {
                        padding-left: 12px;
                        alignment: center;
                        Text {
                            text: name;
                            color: root.col-cand-text;
                            font-size: 14px;
                            vertical-alignment: center;
                        }
                    }
                    ta-mi := TouchArea {
                        mouse-cursor: pointer;
                        clicked => { root.menu_item_clicked(mi); }
                    }
                }
            }
        }
        // ↓/↑ 移动高亮后把高亮行滚进可视区（自绘滚动条由 flick.content-y
        // 驱动，自动跟随）。28px = 格子高，6px = 视区上下呼吸边距。
        // 注意：Slint Flickable 的 content-y ≤ 0（向下滚动为负），
        // 可视区顶偏移 = -content-y，底 = -content-y + flick.height。
        // changed 只能监听本元素属性，故用镜像属性间接观察 root.hl-y
        property <int> hl-y-obs: root.hl-y;
        changed hl-y-obs => {
            if (((hl-y-obs * 1px) + 28px) > ((0px - flick.content-y) + flick.height)) {
                // 高亮在视区下方 → 滚到刚好露出（留 6px 呼吸）
                flick.content-y = Math.max(0px - scroll-range,
                    flick.height - ((hl-y-obs * 1px) + 28px + 6px));
            } else if ((hl-y-obs * 1px) < (0px - flick.content-y)) {
                // 高亮在视区上方
                flick.content-y = Math.min(0px, 6px - (hl-y-obs * 1px));
            }
        }
        }
        // 中英切换瞬态提示：气泡态铺满全窗（大字居中），兼容旧横条内嵌形态
        if root.hint > 0: Rectangle {
            x: root.hint-only ? 0 : (parent.width - 120px) / 2;
            y: root.hint-only ? 0px : (root.letters-row-h + 4px);
            width: root.hint-only ? parent.width : 120px;
            height: root.hint-only ? parent.height : 32px;
            border-radius: 8px;
            background: root.hint-only ? transparent : (root.hint == 1 ? #2164f1 : #9aa3ad);
            Text {
                text: root.hint == 1 ? "中" : "英";
                color: #ffffff;
                font-size: 20px;
                horizontal-alignment: center;
                vertical-alignment: center;
            }
        }
        callback candidate_clicked(int);
        callback menu_item_clicked(int);
        callback menu_dismissed();
        callback toggle_expand();
        callback expanded_clicked(int);
        callback menu_clicked();
    }

    // ============================ 设置窗口（S0-S3） ============================
    // 普通可聚焦窗口（与候选窗不同：可激活、带原生标题栏、不透明）。
    // 无键盘需求：全部交互 = 鼠标点击（行选择/拨杆/步进/按钮）。
    export struct SetRow {
        title: string,  // 左侧标题
        sub: string,    // 右侧当前值/说明
        active: bool,   // 当前选中
    }

    component SetBtn {
        in property <string> text;
        callback clicked();
        min-width: 104px;
        height: 32px;
        Rectangle {
            border-radius: 8px;
            background: ta.has-hover ? #dfe6f5 : #e9ebef;
            Text { text: root.text; font-size: 13px; color: #1f2328; }
            ta := TouchArea { mouse-cursor: pointer; clicked => { root.clicked(); } }
        }
    }

    export component SettingsWindow inherits Window {
        in property <int> page;
        in property <[string]> nav-names;
        in property <string> head-text;
        in property <[SetRow]> page-rows;
        in property <int> pack-count;   // 页5：前几条是词库（带启停胶囊）
        in property <int> font-size;
        in property <bool> inline-preedit;
        in property <bool> ascii-punct;
        // 页4 候选：显示层与原生引擎拼写纠错功能位（core 功能位，不是 rime option）
        in property <bool> english-priority;
        in property <bool> emoji-candidates;
        in property <bool> typo-correction;
        // 页6 服务：核心引擎切换（false = librime, true = 纯 Rust heng-engine）
        in property <bool> native-engine;
        in property <string> about-lines;
        // —— 自定义配色页 ——
        in property <[color]> color-vals;   // 4 项当前色（顺序：容器/选中底/选中字/候选字）
        in property <[string]> color-labels;
        in property <bool> picker-open;     // 取色面板是否展开
        in property <int> picker-target;     // 正在编辑第几项（0-3）
        in property <bool> picker-allow-transparent; // 该项是否允许"不填充"
        // HSV 取色器：色相 0-360，饱和/明度 0-100
        in property <float> pick-h;
        in property <float> pick-s;
        in property <float> pick-v;
        in property <[color]> hue-bar;      // 色相条 24 段（固定，不随 s/v 变）
        in property <[color]> sv-grid;      // SV 方块 COLS×ROWS 格（随色相重算）
        in property <int> sv-cols;
        in property <int> sv-rows;
        in property <color> pick-preview;    // 当前 hsv 合成的预览色
    in property <string> pick-preview-hex; // 同色hex 文本（面板右下角显示）
    in property <bool> picker-is-transparent; // 当前项是否已处于「不填」态
        // —— 同步页（账号录入走 CLI，本页只展示状态/开关/动作）——
        in property <string> sync-server;    // 服务器地址（未配置为空串）
        in property <string> sync-account;   // 账号（未登录为空串）
        in property <string> sync-state;     // 状态人话：未配置/待同步/同步中…/正常/失败/等待空闲
        in property <string> sync-detail;    // 设备号 + 上次同步 + 收发计数 / 错误信息
        in property <bool> sync-enabled;     // 同步开关
        in property <bool> sync-configured;  // 是否已登录（地址 + 令牌俱全）
        callback nav_clicked(int);
        callback row_clicked(int);
        callback pack_toggled(int);      // 点词库行的启用/停用胶囊
        callback toggle_clicked(string);
        callback scale_clicked(float); // 参数 = 点击位置占轨道比例 0-1
        callback action_clicked(string);
        callback close_clicked();
        callback color_row_clicked(int);   // 点某个色块行 → 开取色器
        callback pick_hsv(float, float, float); // 拖拽取色（h/s/v），实时应用
        callback pick_transparent();             // 点「不填充」
        callback color_reset(int);               // 参数 = 行号，恢复该项默认

        width: 640px;
        height: 480px;
        background: #f7f8fa;

        // 左侧导航
        Rectangle {
            x: 0; y: 0; width: 148px; height: parent.height;
            background: #eef0f4;
            VerticalLayout {
                padding: 12px;
                spacing: 6px;
                for nav[n] in root.nav-names: Rectangle {
                    height: 38px;
                    border-radius: 8px;
                    background: root.page == n ? #2164f1 : (nta.has-hover ? #e2e5ea : transparent);
                    HorizontalLayout {
                        padding-left: 14px;
                        alignment: center;
                        Text { text: nav; font-size: 14px; color: root.page == n ? #ffffff : #1f2328; vertical-alignment: center; }
                    }
                    nta := TouchArea { mouse-cursor: pointer; clicked => { root.nav_clicked(n); } }
                }
            }
        }
        // 页头说明
        Text {
            x: 164px; y: 16px; width: parent.width - 216px;
            text: root.head-text; font-size: 13px; color: #888d95;
            overflow: elide; vertical-alignment: center;
        }
        // 关闭（× 为 U+00D7，中文字体必有字形）
        Rectangle {
            x: parent.width - 40px; y: 10px; width: 28px; height: 28px;
            border-radius: 14px;
            background: cta.has-hover ? #e0e3e8 : transparent;
            Text { text: "×"; font-size: 18px; color: #666666; }
            cta := TouchArea { mouse-cursor: pointer; clicked => { root.close_clicked(); } }
        }
        // 内容区（可滚动）
        Flickable {
            x: 164px; y: 46px;
            width: parent.width - 182px;
            height: parent.height - 62px;
            VerticalLayout {
                // 钉死 = 视口宽：否则内容宽度被最宽子行的 preferred 撑宽，
                // 所有行跟着变宽，右侧胶囊被视口裁掉
                width: parent.width;
                spacing: 6px;
                // —— 页2 外观：面板 → 预览 → 四项色块 → 拨杆 → 字号 ——
                // 顺序按「视口高度倒排」：内容区只有 ~418px，取色面板 + 预览 +
                // 四行色块正好放得下，拨杆与字号在下方（可滚动看到）。
                // 反过来排（面板在末位）会溢出到滚动区外 —— 表现为「点改色后
                // 内容错位一下，面板看不到」。
                if root.page == 1 && root.picker-open: Rectangle {
                    // 高度 = 头部 24 + SV 方块 150 + 间隙 8 + 色相条 22 + 间隙 10
                    // + 预览行 28 + 内边距 = 274
                    height: 274px; border-radius: 8px; background: #ffffff;
                    // 头部
                    Text {
                        x: 12px; y: 10px; width: 200px; height: 20px;
                        text: root.color-labels[root.picker-target];
                        font-size: 13px; color: #1f2328;
                        vertical-alignment: center; overflow: elide;
                    }
                    Text {
                        x: parent.width - 148px; y: 10px; width: 112px; height: 20px;
                        text: "拖动取色"; font-size: 12px; color: #999999;
                        horizontal-alignment: right; vertical-alignment: center;
                    }
                    Rectangle {
                        x: parent.width - 32px; y: 10px;
                        width: 20px; height: 20px; border-radius: 10px;
                        background: pct.has-hover ? #e0e3e8 : transparent;
                        Text { text: "×"; font-size: 15px; color: #666666; }
                        pct := TouchArea { clicked => { root.color_row_clicked(-1); } }
                    }
                    // SV 方块：横向 = 饱和度 0→100，纵向 = 明度 100→0。
                    // 格子颜色由 Rust 侧按当前色相算好塞进 model（色相变了整块重算）。
                    Rectangle {
                        x: 12px; y: 36px; width: 348px; height: 150px;
                        border-radius: 6px; border-width: 1px; border-color: #d8dce2;
                        clip: true;
                        for sc[k] in root.sv-grid: Rectangle {
                            x: Math.mod(k, root.sv-cols) * (348px / root.sv-cols);
                            y: Math.floor(k / root.sv-cols) * (150px / root.sv-rows);
                            width: 348px / root.sv-cols + 1px;
                            height: 150px / root.sv-rows + 1px;
                            background: sc;
                        }
                        // 当前位置指示圈（白描边 + 黑描边双层，任何底色上都看得见）
                        Rectangle {
                            x: root.pick-s * 3.48px - 5px;
                            y: (100.0 - root.pick-v) * 1.5px - 5px;
                            width: 10px; height: 10px; border-radius: 5px;
                            border-width: 2px; border-color: #ffffff;
                            background: #00000000;
                        }
                        Rectangle {
                            x: root.pick-s * 3.48px - 6px;
                            y: (100.0 - root.pick-v) * 1.5px - 6px;
                            width: 12px; height: 12px; border-radius: 6px;
                            background: #00000000;
                            border-width: 1px; border-color: #00000060;
                        }
                        sva := TouchArea {
                            mouse-cursor: crosshair;
                            moved => {
                                root.pick_hsv(root.pick-h,
                                    self.mouse-x / self.width * 100.0,
                                    100.0 - self.mouse-y / self.height * 100.0);
                            }
                            clicked => {
                                root.pick_hsv(root.pick-h,
                                    self.mouse-x / self.width * 100.0,
                                    100.0 - self.mouse-y / self.height * 100.0);
                            }
                        }
                    }
                    // 色相条：24 段固定色相
                    Rectangle {
                        x: 12px; y: 194px; width: 348px; height: 22px;
                        border-radius: 5px; border-width: 1px; border-color: #d8dce2;
                        clip: true;
                        for hc[k] in root.hue-bar: Rectangle {
                            x: k * (348px / 36);
                            y: 0;
                            width: 348px / 36 + 1px;
                            height: 22px;
                            background: hc;
                        }
                        // 指示条
                        Rectangle {
                            x: root.pick-h / 360.0 * 348px - 2px; y: 0;
                            width: 4px; height: 22px;
                            border-width: 1px; border-color: #ffffff;
                            background: #00000000;
                        }
                        Rectangle {
                            x: root.pick-h / 360.0 * 348px - 3px; y: 0;
                            width: 6px; height: 22px;
                            border-width: 1px; border-color: #00000080;
                            background: #00000000;
                        }
                        hua := TouchArea {
                            mouse-cursor: crosshair;
                            moved => {
                                root.pick_hsv(self.mouse-x / self.width * 360.0,
                                    root.pick-s, root.pick-v);
                            }
                            clicked => {
                                root.pick_hsv(self.mouse-x / self.width * 360.0,
                                    root.pick-s, root.pick-v);
                            }
                        }
                    }
                    // 底部：当前色预览 + 不填充 + 常用色快捷
                    Rectangle {
                        x: 12px; y: 226px; width: 48px; height: 28px;
                        border-radius: 6px;
                        background: root.pick-preview;
                        border-width: 1px; border-color: #d8dce2;
                    }
                    // 恒为 true（四项都允许透明）—— 保留属性是因为「不填」需要知道当前项
                    // 是否已处于透明态，以便高亮；将来若再收窄某项，这里不用改 UI
                    if root.picker-allow-transparent: Rectangle {
                        x: 68px; y: 226px; width: 56px; height: 28px;
                        border-radius: 6px;
                        background: root.picker-is-transparent ? #2164f1 : #ffffff;
                        border-width: 1px; border-color: #c9ced6;
                        Path {
                            width: 16px; height: 16px; x: 6px; y: 6px;
                            viewbox-width: 16; viewbox-height: 16;
                            commands: "M 0 16 L 16 0";
                            stroke: root.picker-is-transparent ? #ffffff : #b8bec7;
                            stroke-width: 2px;
                        }
                        Text {
                            x: 24px; y: 0; width: 28px; height: parent.height;
                            text: "不填"; font-size: 11px;
                            color: root.picker-is-transparent ? #ffffff : #6b7280;
                            vertical-alignment: center;
                        }
                        ptt := TouchArea {
                            mouse-cursor: pointer;
                            clicked => { root.pick_transparent(); }
                        }
                    }
                    // 当前取到的 hex —— 比重复「拖动取色」提示有用
                    Text {
                        x: parent.width - 132px; y: 226px; width: 120px; height: 28px;
                        text: root.pick-preview-hex; font-size: 11px; color: #9aa0a8;
                        font-family: "Consolas";
                        horizontal-alignment: right; vertical-alignment: center;
                    }
                }
                // —— 页2 外观：自定义配色（预览 + 四项色块 + 固定色板） ——
                // 预览条：等比缩略候选窗（容器底 + 选中格 + 未选中格），
                // 改色即时可见，不必关窗去候选窗核对
                if root.page == 1: Rectangle {
                    height: 76px; border-radius: 8px; background: #e8ebef;
                    // 迷你候选窗容器
                    Rectangle {
                        x: 14px; y: 12px; width: 220px; height: 52px;
                        border-radius: 8px;
                        background: root.color-vals[0];
                        // 选中格（背景 alpha=0 时自然透出容器底 = 不填充）
                        Rectangle {
                            x: 8px; y: 10px; width: 96px; height: 32px;
                            border-radius: 8px;
                            background: root.color-vals[1];
                            Text {
                                text: "1 你好"; font-size: 14px;
                                color: root.color-vals[2];
                                vertical-alignment: center; horizontal-alignment: center;
                            }
                        }
                        // 未选中格
                        Text {
                            x: 116px; y: 10px; width: 96px; height: 32px;
                            text: "2 您好"; font-size: 14px;
                            color: root.color-vals[3];
                            vertical-alignment: center; horizontal-alignment: center;
                        }
                    }
                    Text {
                        x: 248px; y: 12px; width: parent.width - 262px; height: 52px;
                        text: "实时预览"; font-size: 13px; color: #6b7280;
                        vertical-alignment: center; wrap: word-wrap;
                    }
                }
                // 四个可配色项（点击行 → 展开取色面板）。
                // 注意：Slint 的 `if cond: for x in y:` 语法非法，for 只能跟
                // 单个 for/if/repeat 作为子元素，所以守卫必须写成for 自己的
                // 条件表达式 `for x in (cond ? y : [])`——早期漏写 page 判据，
                // 导致这四行出现在所有 6 个页面
                for ci[i] in (root.page == 1 ? 4 : 0): Rectangle {
                    height: 44px; border-radius: 8px;
                    background: cta-ci.has-hover ? #eceef2 : #ffffff;
                    // 绝对定位，不用 HorizontalLayout：布局里Text 的
                    // horizontal-stretch 语义吃掉了显式 width，标题会被推到
                    // 中间（实测 horizontal-stretch:0 + width 仍无效）
                    Text {
                        x: 12px; y: 0; width: 150px; height: parent.height;
                        text: root.color-labels[i];
                        font-size: 14px; color: #1f2328;
                        vertical-alignment: center; overflow: elide;
                    }
                    // 当前色块：透明项画白底（下方无内容 = 不填充）
                    Rectangle {
                        x: parent.width - 116px; y: 10px;
                        width: 40px; height: 24px; border-radius: 6px;
                        background: root.color-vals[i].alpha == 0 ? #ffffff : root.color-vals[i];
                        border-width: 1px; border-color: #d8dce2;
                    }
                    Rectangle {
                        x: parent.width - 66px; y: 10px;
                        width: 44px; height: 24px; border-radius: 6px;
                        background: root.picker-target == i && root.picker-open ? #2164f1 : #e9ebef;
                        Text {
                            text: "改色"; font-size: 12px; color: #ffffff;
                            vertical-alignment: center; horizontal-alignment: center;
                        }
                    }
                    cta-ci := TouchArea { mouse-cursor: pointer; clicked => { root.color_row_clicked(i); } }
                }
                if root.page == 1: Rectangle {
                    height: 44px; border-radius: 8px; background: #ffffff;
                    HorizontalLayout {
                        padding-left: 12px; padding-right: 12px; spacing: 8px;
                        Text { text: "拼音内嵌（编码上屏前显示在输入行）"; font-size: 14px; color: #1f2328; vertical-alignment: center; overflow: elide; }
                        Rectangle { horizontal-stretch: 1; }
                        Rectangle {
                            width: 40px; height: 22px; border-radius: 11px; y: 11px;
                            background: root.inline-preedit ? #2164f1 : #c9ced6;
                            Rectangle {
                                x: root.inline-preedit ? 20px : 2px; y: 2px;
                                width: 18px; height: 18px; border-radius: 9px;
                                background: #ffffff;
                            }
                        }
                    }
                    ita := TouchArea { clicked => { root.toggle_clicked("inline"); } }
                }
                if root.page == 1: Rectangle {
                    height: 68px; border-radius: 8px; background: #ffffff;
                    Text {
                        x: 12px; y: 0; width: 76px; height: parent.height;
                        text: "候选字号"; font-size: 14px; color: #1f2328;
                        vertical-alignment: center;
                    }
                    // 7 档刻度（14-20px），最小/默认/最大标签在 1/3/7 刻度下
                    Rectangle {
                        x: 104px; y: 8px;
                        width: parent.width - 124px; height: 52px;
                        Rectangle { // 轨道
                            y: 12px; width: parent.width; height: 2px;
                            background: #e0e3e8;
                        }
                        for t[i] in 7: Rectangle { // 刻度
                            x: parent.width * i / 6 - 3px;
                            y: 9px; width: 6px; height: 8px; border-radius: 1px;
                            background: #c9ced6;
                        }
                        Rectangle { // 滑块
                            x: parent.width * (root.font-size - 14) / 6 - 8px;
                            y: 5px; width: 16px; height: 16px; border-radius: 8px;
                            background: #2164f1;
                        }
                        Text { x: 0; y: 30px; width: 40px; text: "最小"; font-size: 11px; color: #999999; horizontal-alignment: center; }
                        Text { x: parent.width * 2 / 6 - 20px; y: 30px; width: 40px; text: "默认"; font-size: 11px; color: #999999; horizontal-alignment: center; }
                        Text { x: parent.width - 40px; y: 30px; width: 40px; text: "最大"; font-size: 11px; color: #999999; horizontal-alignment: center; }
                        sta := TouchArea {
                            clicked => { root.scale_clicked(self.mouse-x / self.width); }
                        }
                    }
                }
                for row[r] in root.page-rows: Rectangle {
                    height: 44px;
                    border-radius: 8px;
                    background: row.active ? #dfe9fd : (rta.has-hover ? #eceef2 : #ffffff);
                    HorizontalLayout {
                        padding-left: 12px; padding-right: 12px; spacing: 8px;
                        alignment: center;
                        Text { text: row.title; font-size: 14px; color: #1f2328; vertical-alignment: center; overflow: elide; }
                        Rectangle { horizontal-stretch: 1; }
                        Text { text: row.sub; font-size: 12px; color: #999999; vertical-alignment: center; overflow: elide; }
                        // 布局会把子项纵向拉满行高，所以外层只做占位，内层绝对定位居中
                        if root.page == 5 && r < root.pack-count: Rectangle {
                            width: 52px;
                            Rectangle {
                                y: (parent.height - 22px) / 2;
                                width: 52px; height: 22px; border-radius: 11px;
                                background: row.active ? #2164f1 : #c9ced6;
                                Text {
                                    text: row.active ? "已启用" : "已停用";
                                    font-size: 11px;
                                    color: #ffffff;
                                    horizontal-alignment: center;
                                    vertical-alignment: center;
                                }
                                pta := TouchArea { mouse-cursor: pointer; clicked => { root.pack_toggled(r); } }
                            }
                        }
                    }
                    rta := TouchArea { mouse-cursor: pointer; clicked => { root.row_clicked(r); } }
                }
                // —— 页3 标点：实时切换 ——
                if root.page == 3: Rectangle {
                    height: 44px; border-radius: 8px; background: #ffffff;
                    HorizontalLayout {
                        padding-left: 12px; padding-right: 12px; spacing: 8px;
                        Text { text: "半角标点模式（立即生效）"; font-size: 14px; color: #1f2328; vertical-alignment: center; }
                        Rectangle { horizontal-stretch: 1; }
                        Rectangle {
                            width: 40px; height: 22px; border-radius: 11px; y: 11px;
                            background: root.ascii-punct ? #2164f1 : #c9ced6;
                            Rectangle {
                                x: root.ascii-punct ? 20px : 2px; y: 2px;
                                width: 18px; height: 18px; border-radius: 9px;
                                background: #ffffff;
                            }
                        }
                    }
                    pta3 := TouchArea { clicked => { root.toggle_clicked("punct"); } }
                }
                // —— 页4 候选：两个显示层功能位，拨杆即时生效（不重部署）——
                // 与 macOS 设置助手的「候选」页同名同义，值存 heng_options.yaml 的
                // heng/ 前缀（core 功能位，不灌 librime）。
                if root.page == 4: Rectangle {
                    height: 44px; border-radius: 8px; background: #ffffff;
                    HorizontalLayout {
                        padding-left: 12px; padding-right: 12px; spacing: 8px;
                        Text { text: "英文词优先"; font-size: 14px; color: #1f2328; vertical-alignment: center; }
                        Rectangle { horizontal-stretch: 1; }
                        Text { text: "整串是英文单词时把英文顶到第一"; font-size: 12px; color: #999999; vertical-alignment: center; overflow: elide; }
                        Rectangle {
                            width: 40px; height: 22px; border-radius: 11px; y: 11px;
                            background: root.english-priority ? #2164f1 : #c9ced6;
                            Rectangle {
                                x: root.english-priority ? 20px : 2px; y: 2px;
                                width: 18px; height: 18px; border-radius: 9px;
                                background: #ffffff;
                            }
                        }
                    }
                    epa := TouchArea { mouse-cursor: pointer; clicked => { root.toggle_clicked("english"); } }
                }
                if root.page == 4: Rectangle {
                    height: 44px; border-radius: 8px; background: #ffffff;
                    HorizontalLayout {
                        padding-left: 12px; padding-right: 12px; spacing: 8px;
                        Text { text: "表情候选"; font-size: 14px; color: #1f2328; vertical-alignment: center; }
                        Rectangle { horizontal-stretch: 1; }
                        Text { text: "命中词后插一个对应表情"; font-size: 12px; color: #999999; vertical-alignment: center; overflow: elide; }
                        Rectangle {
                            width: 40px; height: 22px; border-radius: 11px; y: 11px;
                            background: root.emoji-candidates ? #2164f1 : #c9ced6;
                            Rectangle {
                                x: root.emoji-candidates ? 20px : 2px; y: 2px;
                                width: 18px; height: 18px; border-radius: 9px;
                                background: #ffffff;
                            }
                        }
                    }
                    mpa := TouchArea { mouse-cursor: pointer; clicked => { root.toggle_clicked("emoji"); } }
                }
                if root.page == 4: Rectangle {
                    height: 44px; border-radius: 8px; background: #ffffff;
                    HorizontalLayout {
                        padding-left: 12px; padding-right: 12px; spacing: 8px;
                        Text { text: "快打拼写纠错"; font-size: 14px; color: #1f2328; vertical-alignment: center; }
                        Rectangle { horizontal-stretch: 1; }
                        Text { text: "原生引擎纠正相邻字母误敲（wozneme → 我怎么）"; font-size: 12px; color: #999999; vertical-alignment: center; overflow: elide; }
                        Rectangle {
                            width: 40px; height: 22px; border-radius: 11px; y: 11px;
                            background: root.typo-correction ? #2164f1 : #c9ced6;
                            Rectangle {
                                x: root.typo-correction ? 20px : 2px; y: 2px;
                                width: 18px; height: 18px; border-radius: 9px;
                                background: #ffffff;
                            }
                        }
                    }
                    tpa := TouchArea { mouse-cursor: pointer; clicked => { root.toggle_clicked("typo"); } }
                }
                // —— 页5 词库：只留导入；部署/目录/备份归「服务」页 ——
                if root.page == 5: HorizontalLayout {
                    height: 40px; spacing: 8px;
                    SetBtn { text: "导入词库"; clicked => { root.action_clicked("import-dict"); } }
                    Rectangle { horizontal-stretch: 1; }
                }
                // —— 页6 服务：原托盘/语言栏菜单里搬过来的运维类功能 ——
                // 首组：核心引擎切换（librime ↔ 纯 Rust heng-engine，即时热切换免重启）
                if root.page == 6: Rectangle {
                    height: 22px;
                    Text {
                        x: 2px; y: 0; width: parent.width; height: parent.height;
                        text: "引擎核心"; font-size: 12px; color: #9aa0a8;
                        vertical-alignment: center;
                    }
                }
                if root.page == 6: Rectangle {
                    height: 46px; border-radius: 8px; background: #ffffff;
                    HorizontalLayout {
                        padding-left: 12px; padding-right: 12px; spacing: 8px;
                        Text { text: "原生 Rust 引擎"; font-size: 14px; color: #1f2328; vertical-alignment: center; }
                        Rectangle { horizontal-stretch: 1; }
                        Text {
                            text: root.native-engine ? "当前：纯 Rust heng-engine（即时生效）" : "当前：librime C++（拨杆即时切换）";
                            font-size: 12px; color: #999999; vertical-alignment: center; overflow: elide;
                        }
                        Rectangle {
                            width: 40px; height: 22px; border-radius: 11px; y: 12px;
                            background: root.native-engine ? #2164f1 : #c9ced6;
                            Rectangle {
                                x: root.native-engine ? 20px : 2px; y: 2px;
                                width: 18px; height: 18px; border-radius: 9px;
                                background: #ffffff;
                            }
                        }
                    }
                    nea := TouchArea { mouse-cursor: pointer; clicked => { root.toggle_clicked("native-engine"); } }
                }
                if root.page == 6: Rectangle {
                    // 分组标题：裸 Text 放进 VerticalLayout 会被拉伸占满剩余高度
                    // （实测留出大片空白），故显式钉高 + 内部 Text 垂直居中
                    height: 22px;
                    Text {
                        x: 2px; y: 0; width: parent.width; height: parent.height;
                        text: "服务"; font-size: 12px; color: #9aa0a8;
                        vertical-alignment: center;
                    }
                }
                if root.page == 6: HorizontalLayout {
                    height: 40px; spacing: 8px;
                    SetBtn { text: "重启算法服务"; clicked => { root.action_clicked("restart-service"); } }
                    SetBtn { text: "退出算法服务"; clicked => { root.action_clicked("quit-service"); } }
                    Rectangle { horizontal-stretch: 1; }
                }
                if root.page == 6: Rectangle {
                    height: 22px;
                    Text {
                        x: 2px; y: 0; width: parent.width; height: parent.height;
                        text: "数据与部署"; font-size: 12px; color: #9aa0a8;
                        vertical-alignment: center;
                    }
                }
                if root.page == 6: HorizontalLayout {
                    height: 40px; spacing: 8px;
                    SetBtn { text: "重新部署"; clicked => { root.action_clicked("redeploy"); } }
                    SetBtn { text: "备份用户词典"; clicked => { root.action_clicked("backup"); } }
                    SetBtn { text: "词典管理"; clicked => { root.action_clicked("dict"); } }
                    Rectangle { horizontal-stretch: 1; }
                }
                if root.page == 6: Rectangle {
                    height: 22px;
                    Text {
                        x: 2px; y: 0; width: parent.width; height: parent.height;
                        text: "目录与诊断"; font-size: 12px; color: #9aa0a8;
                        vertical-alignment: center;
                    }
                }
                if root.page == 6: HorizontalLayout {
                    height: 40px; spacing: 8px;
                    SetBtn { text: "打开用户目录"; clicked => { root.action_clicked("open-user"); } }
                    SetBtn { text: "打开程序目录"; clicked => { root.action_clicked("open-install"); } }
                    SetBtn { text: "打开日志目录"; clicked => { root.action_clicked("open-log"); } }
                    Rectangle { horizontal-stretch: 1; }
                }
                // —— 页7 同步 ——
                // 账号录入不在设置窗做（设置窗无键盘输入通路）：走 CLI
                // `heng-cli sync login <地址> <用户名>`，密码经 stdin 或第三参数。
                // 本页只承载状态卡、开关、两个动作与登录指引。
                if root.page == 7: Rectangle {
                    height: 118px; border-radius: 8px; background: #ffffff;
                    HorizontalLayout {
                        padding: 12px;
                        spacing: 12px;
                        VerticalLayout {
                            spacing: 6px;
                            Text { text: "服务器"; font-size: 13px; color: #9aa0a8; vertical-alignment: center; }
                            Text { text: "账号"; font-size: 13px; color: #9aa0a8; vertical-alignment: center; }
                            Text { text: "状态"; font-size: 13px; color: #9aa0a8; vertical-alignment: center; }
                        }
                        VerticalLayout {
                            spacing: 6px;
                            Text {
                                text: root.sync-server == "" ? "未配置" : root.sync-server;
                                font-size: 13px; color: #1f2328; vertical-alignment: center;
                                overflow: elide;
                            }
                            Text {
                                // 退出登录后 username 保留作回显，登录态以
                                // sync-configured（地址 + 令牌俱全）为准
                                text: root.sync-configured ? root.sync-account : "未登录";
                                font-size: 13px; color: #1f2328; vertical-alignment: center;
                                overflow: elide;
                            }
                            Text {
                                text: root.sync-state;
                                font-size: 13px; vertical-alignment: center; overflow: elide;
                                color: root.sync-state == "失败" ? #d93025
                                    : (root.sync-state == "正常" ? #1e8e3e : #1f2328);
                            }
                        }
                    }
                }
                if root.page == 7: Rectangle {
                    height: 44px; border-radius: 8px; background: #ffffff;
                    HorizontalLayout {
                        padding-left: 12px; padding-right: 12px; spacing: 8px;
                        alignment: center;
                        Text { text: "启用同步"; font-size: 14px; color: #1f2328; vertical-alignment: center; }
                        Rectangle { horizontal-stretch: 1; }
                        Rectangle {
                            width: 40px; height: 22px; border-radius: 11px; y: 11px;
                            background: root.sync-enabled ? #2164f1 : #c9ced6;
                            Rectangle {
                                x: root.sync-enabled ? 20px : 2px; y: 2px;
                                width: 18px; height: 18px; border-radius: 9px;
                                background: #ffffff;
                            }
                        }
                    }
                    sta6 := TouchArea { clicked => { root.toggle_clicked("sync"); } }
                }
                if root.page == 7: HorizontalLayout {
                    height: 40px; spacing: 8px;
                    SetBtn { text: "立即同步"; clicked => { root.action_clicked("sync-now"); } }
                    SetBtn { text: "退出登录"; clicked => { root.action_clicked("sync-logout"); } }
                    Rectangle { horizontal-stretch: 1; }
                }
                if root.page == 7: Rectangle {
                    min-height: 96px; border-radius: 8px; background: #ffffff;
                    HorizontalLayout {
                        padding: 12px;
                        Text {
                            text: "登录：heng-cli sync login <服务器地址> <用户名>\n密码留空时从 stdin 读取（不回显）。\n\n" + root.sync-detail;
                            font-size: 12px; color: #666666;
                            wrap: word_wrap;
                            vertical-alignment: center;
                        }
                    }
                }
                // —— 页8 关于 ——
                if root.page == 8: Rectangle {
                    min-height: 120px; border-radius: 8px; background: #ffffff;
                    HorizontalLayout {
                        padding: 12px;
                        Text {
                            text: root.about-lines;
                            font-size: 13px; color: #1f2328;
                            wrap: word_wrap;
                            vertical-alignment: center;
                        }
                    }
                }
            }
        }
    }


// 工具面板：长驻独立窗口。表情窗与符号窗共用同一组件，差异全部走属性：
// 列数 / 行数 / 网格位置与尺寸 / 是否显示分类栏 / 是否显示「常用」行。
// 两个窗口都没有一级 tab：每个窗口只放一种内容，顶部固定一行常用（不随滚动）。
// ===== 截图选区覆盖窗（Linux 自绘，对齐 macOS ScreenshotOverlay）=====
// 全屏展示冻结的屏幕截图；拖拽选区后点「完成」保存。窗口 override-redirect、
// 置顶、不参与焦点管理。
export component ShotOverlay inherits Window {
    in property <image> shot;
    in property <bool> has-sel;
    in property <length> sel-x;
    in property <length> sel-y;
    in property <length> sel-w;
    in property <length> sel-h;
    // ---- 选中的注释：蓝色虚线框（对齐 macOS drawSelectionIndicator）----
    in property <bool> ann-sel-on;
    in property <length> ann-sel-x;
    in property <length> ann-sel-y;
    in property <length> ann-sel-w;
    in property <length> ann-sel-h;
    in property <string> size-text;
    // ---- 左上信息条：宽 × 高 + 圆角（对齐 macOS infoBar）----
    in property <bool> info-on;
    in property <length> ib-x;
    in property <length> ib-y;
    in property <int> corner;
    in property <string> corner-text;
    callback size_click();
    callback radius_click(float);
    // ---- 尺寸编辑浮条（macOS sizeEditorRect：信息条上方再弹一条）----
    in property <bool> size-edit-on;
    in property <length> se-x;
    in property <length> se-y;
    in property <string> se-w-text;
    in property <string> se-h-text;
    in property <int> se-field;
    in property <bool> se-caret-on;
    in property <length> se-caret-x;
    callback se_pick_field(int);
    callback se_confirm();
    // ---- 取字结果面板（对齐 macOS TextResultPanel）----
    in property <bool> ocr-on;
    in property <length> ocr-x;
    in property <length> ocr-y;
    in property <length> ocr-w;
    in property <length> ocr-h;
    in property <length> ocr-img-x;
    in property <length> ocr-img-y;
    in property <length> ocr-img-w;
    in property <length> ocr-img-h;
    in property <length> ocr-text-x;
    in property <length> ocr-text-y;
    in property <length> ocr-text-w;
    in property <length> ocr-text-h;
    in property <image> ocr-img;
    in property <string> ocr-text;
    in property <string> ocr-status;
    in property <bool> ocr-status-on;
    in property <bool> ocr-copy-on;
    // 等待识别：右侧文字区显示转圈动画 + 「识别中…」
    in property <bool> ocr-waiting;
    in-out property <float> ocr-spin;
    callback ocr_btn(int);

    // 转圈动画的每点透明度：索引 = 当前「头」时最亮，往后每格暗 0.12
    function ring-opacity(i: int) -> float {
        return 1.0 - Math.mod(root.ocr-spin - i + 8, 8) * 0.12;
    }
    callback panel_drag();
    callback ptr-down(length, length, int);
    callback ptr-move(length, length);
    callback ptr-up(length, length);
    callback confirm();
    callback cancel();
    callback save_folder();
    callback tool_clicked(int);
    in property <int> tool;
    // ---- 二级工具条 ----
    in property <length> sb-x;
    in property <length> sb-y;
    in property <length> sb-w;
    in property <float> lw-ratio;
    in property <float> block-ratio;
    in property <float> font-ratio;
    in property <string> lw-text;
    in property <string> block-text;
    in property <string> font-text;
    in property <int> shape-kind;
    in property <bool> shape-filled;
    in property <bool> mosaic-blur;
    in property <bool> mosaic-brush;
    in property <color> pen-color;
    in property <color> text-color;
    in property <bool> text-fill-on;
    in property <color> text-fill-color;
    // ---- 三级：颜色板 ----
    // ---- 文字工具 ----
    in property <bool> edit-on;
    in property <length> edit-x;
    in property <length> edit-y;
    in property <length> edit-size;
    in property <color> edit-color;
    in property <bool> edit-fill-on;
    in property <color> edit-fill-color;
    in property <length> edit-w;
    in property <length> edit-h;
    in property <string> edit-text;
    // ---- 工具悬浮提示（对齐 macOS updateTip / drawTip）----
    in property <bool> tip-on;
    in property <string> tip-text;
    in property <length> tip-x;
    in property <length> tip-y;
    in property <length> tip-w;
    in property <length> tip-h;
    in property <bool> palette-open;
    in property <length> pal-x;
    in property <length> pal-y;
    in property <[color]> pal-colors;
    in property <int> pal-count;
    in property <int> pal-sel;
    in property <bool> pal-first-none;
    in property <image> img-rainbow;
    in property <image> img-white;
    in property <image> img-black;
    // ---- 自定义取色 ----
    in property <bool> custom-open;
    in property <length> custom-x;
    in property <length> custom-y;
    in property <color> hue-color;
    in property <color> chip-color;
    in property <string> hex-text;
    in property <float> sv-sat;
    in property <float> sv-bright;
    in property <float> hue-ratio;
    callback custom_sv(float, float);
    callback custom_hue(float);
    callback sb_click(int);
    callback sb_slider(int, float);
    callback palette_pick(int);
    // 工具条图标（core/src/icons/*.png，2x 预渲染）
    in property <image> ic-shape;
    in property <image> ic-arrow;
    in property <image> ic-pen;
    in property <image> ic-text;
    in property <image> ic-mosaic;
    in property <image> ic-undo;
    in property <image> ic-ocr;
    in property <image> ic-cancel;
    in property <image> ic-save;
    in property <image> ic-done;
    in property <length> screen-w;
    in property <length> screen-h;

    width: root.screen-w;
    height: root.screen-h;
    background: transparent;

    // 取字面板模式下窗口缩成面板大小，冻结图不画（背后就是桌面，与 macOS 一致）
    if !root.ocr-on: Image {
        source: root.shot;
        x: 0; y: 0;
        width: parent.width;
        height: parent.height;
    }

    // 全屏指针层：必须早于按钮声明（Slint 后声明的元素在上层），
    // 否则会把「完成 / 取消」的点击吞掉。
    ta := TouchArea {
        pointer-event(event) => {
            if (event.kind == PointerEventKind.down) {
                root.ptr-down(ta.mouse-x, ta.mouse-y, 0);
            } else if (event.kind == PointerEventKind.move) {
                root.ptr-move(ta.mouse-x, ta.mouse-y);
            } else if (event.kind == PointerEventKind.up) {
                root.ptr-up(ta.mouse-x, ta.mouse-y);
            }
        }
    }

    // 文字工具：输入中的文字预览（落笔点在 edit-x/edit-y）。
    // 有底色时先铺一块和提交后同样大小的圆角底，所见即所得。
    if root.edit-on && root.edit-fill-on: Rectangle {
        x: root.edit-x - 4px;
        y: root.edit-y - root.edit-size - 4px;
        width: root.edit-w;
        height: root.edit-h;
        border-radius: 2px;
        background: root.edit-fill-color;
    }
    if root.edit-on: Text {
        x: root.edit-x;
        y: root.edit-y - root.edit-size;
        text: root.edit-text + "|";
        font-size: root.edit-size;
        // 和落字用的烘焙字体保持一致，减少提交前后的观感差
        font-family: "Noto Sans CJK SC";
        color: root.edit-color;
    }

    // 选区外压暗（四块，避免整层覆盖把图也压暗）
    if !root.ocr-on: Rectangle {
        x: 0; y: 0;
        width: parent.width;
        height: root.has-sel ? root.sel-y : parent.height;
        background: #00000073;
    }
    Rectangle {
        x: 0; y: root.has-sel ? root.sel-y : 0;
        width: root.has-sel ? root.sel-x : 0;
        height: root.has-sel ? root.sel-h : 0;
        background: #00000073;
    }
    Rectangle {
        x: root.has-sel ? root.sel-x + root.sel-w : parent.width;
        y: root.has-sel ? root.sel-y : 0;
        width: root.has-sel ? parent.width - (root.sel-x + root.sel-w) : 0;
        height: root.has-sel ? root.sel-h : 0;
        background: #00000073;
    }
    Rectangle {
        x: 0; y: root.has-sel ? root.sel-y + root.sel-h : 0;
        width: parent.width;
        height: root.has-sel ? parent.height - (root.sel-y + root.sel-h) : 0;
        background: #00000073;
    }

    if root.has-sel: Rectangle {
        x: root.sel-x; y: root.sel-y;
        width: root.sel-w; height: root.sel-h;
        border-width: 1px;
        border-color: #ffffff;
        border-radius: root.corner * 1px;
        background: transparent;
    }
    // 选中注释的高亮框：macOS 用 1.5px 蓝色虚线，这里用细边 + 半透明底，
    // Slint 软渲染没有虚线描边，实线更稳。
    if root.ann-sel-on: Rectangle {
        x: root.ann-sel-x; y: root.ann-sel-y;
        width: root.ann-sel-w; height: root.ann-sel-h;
        border-width: 1.5px;
        border-color: #4a8fff;
        border-radius: 2px;
        background: #4a8fff1a;
    }

    // 8 个白色缩放把手（四角 + 四边中点），对齐 macOS
    if root.has-sel: Rectangle { x: root.sel-x - 4px; y: root.sel-y - 4px; width: 8px; height: 8px; background: #ffffff; }
    if root.has-sel: Rectangle { x: root.sel-x + root.sel-w * 0.5 - 4px; y: root.sel-y - 4px; width: 8px; height: 8px; background: #ffffff; }
    if root.has-sel: Rectangle { x: root.sel-x + root.sel-w - 4px; y: root.sel-y - 4px; width: 8px; height: 8px; background: #ffffff; }
    if root.has-sel: Rectangle { x: root.sel-x - 4px; y: root.sel-y + root.sel-h * 0.5 - 4px; width: 8px; height: 8px; background: #ffffff; }
    if root.has-sel: Rectangle { x: root.sel-x + root.sel-w - 4px; y: root.sel-y + root.sel-h * 0.5 - 4px; width: 8px; height: 8px; background: #ffffff; }
    if root.has-sel: Rectangle { x: root.sel-x - 4px; y: root.sel-y + root.sel-h - 4px; width: 8px; height: 8px; background: #ffffff; }
    if root.has-sel: Rectangle { x: root.sel-x + root.sel-w * 0.5 - 4px; y: root.sel-y + root.sel-h - 4px; width: 8px; height: 8px; background: #ffffff; }
    if root.has-sel: Rectangle { x: root.sel-x + root.sel-w - 4px; y: root.sel-y + root.sel-h - 4px; width: 8px; height: 8px; background: #ffffff; }

    // 左上信息条（对齐 macOS infoBar）：宽 × 高（可点开编辑）+ 圆角滑杆
    if root.info-on: Rectangle {
        x: root.ib-x; y: root.ib-y;
        width: 228px; height: 30px; border-radius: 8px;
        background: #1f1f1ff0;

        Text {
            x: 10px; y: 0px; width: 98px; height: 30px;
            text: root.size-text;
            color: #f2f2f2; font-size: 12px;
            horizontal-alignment: left; vertical-alignment: center;
        }
        // 圆角滑杆：macOS 里 76 宽、2px 轨道、10px 圆点
        Rectangle {
            x: 112px; y: 14px; width: 76px; height: 2px;
            border-radius: 1px; background: #737373;
        }
        Rectangle {
            x: 112px + root.corner * 0.76px - 5px;
            y: 10px; width: 10px; height: 10px;
            border-radius: 5px; background: #f2f2f2;
        }
        Text {
            x: 194px; y: 0px; width: 26px; height: 30px;
            text: root.corner-text;
            color: #f2f2f2; font-size: 12px;
            horizontal-alignment: center; vertical-alignment: center;
        }
        // 点「宽 × 高」：弹尺寸编辑（zenity 表单，走系统输入法）
        TouchArea {
            x: 0px; y: 0px; width: 108px; height: 30px;
            clicked => { root.size_click(); }
        }
        // 拖圆角滑杆
        TouchArea {
            x: 112px; y: 4px; width: 76px; height: 22px;
            pointer-event(e) => {
                if (e.kind == PointerEventKind.down || e.kind == PointerEventKind.move) {
                    root.radius_click(self.mouse-x / 76px);
                }
            }
        }
    }

    // 尺寸编辑浮条（对齐 macOS sizeEditorRect）：信息条上方再弹一条，
    // 宽 / 高两个输入格 + 确认；键盘输入由覆盖窗自己抓，不再开独立窗口。
    if root.size-edit-on: Rectangle {
        x: root.se-x; y: root.se-y;
        width: 246px; height: 34px; border-radius: 8px;
        background: #212121fa;

        Text {
            x: 10px; y: 0px; width: 18px; height: 34px;
            text: "宽"; color: #e6e6e6; font-size: 11px;
            vertical-alignment: center;
        }
        Rectangle {
            x: 30px; y: 6px; width: 50px; height: 22px;
            border-radius: 4px; background: #383838;
            border-width: root.se-field == 0 ? 1px : 0px;
            border-color: #4d9cff;
        }
        Text {
            x: 30px; y: 6px; width: 50px; height: 22px;
            text: root.se-w-text; color: #f5f5f5; font-size: 12px;
            horizontal-alignment: center; vertical-alignment: center;
        }
        TouchArea {
            x: 30px; y: 6px; width: 50px; height: 22px;
            clicked => { root.se_pick_field(0); }
        }

        Text {
            x: 92px; y: 0px; width: 18px; height: 34px;
            text: "高"; color: #e6e6e6; font-size: 11px;
            vertical-alignment: center;
        }
        Rectangle {
            x: 110px; y: 6px; width: 50px; height: 22px;
            border-radius: 4px; background: #383838;
            border-width: root.se-field == 1 ? 1px : 0px;
            border-color: #4d9cff;
        }
        Text {
            x: 110px; y: 6px; width: 50px; height: 22px;
            text: root.se-h-text; color: #f5f5f5; font-size: 12px;
            horizontal-alignment: center; vertical-alignment: center;
        }
        TouchArea {
            x: 110px; y: 6px; width: 50px; height: 22px;
            clicked => { root.se_pick_field(1); }
        }

        Rectangle {
            x: 194px; y: 6px; width: 44px; height: 22px;
            border-radius: 5px; background: #4d4d4d;
        }
        Text {
            x: 194px; y: 6px; width: 44px; height: 22px;
            text: "确认"; color: #f0f0f0; font-size: 11px;
            horizontal-alignment: center; vertical-alignment: center;
        }
        TouchArea {
            x: 194px; y: 6px; width: 44px; height: 22px;
            clicked => { root.se_confirm(); }
        }

        // 光标（macOS 输入框里的插入符）：按当前格文字长度算位置
        if root.se-caret-on: Rectangle {
            x: root.se-caret-x; y: 10px; width: 1px; height: 14px;
            background: #f5f5f5;
        }
    }

    // 顶部提示条（macOS 同款）
    // 注意：Slint 里 length 不支持除以整数（编译能过，运行时算不出正确位置，
    // 之前提示条就被算到屏幕外，看起来「没有工具条」）。改成乘 0.5。
    if !root.ocr-on: Rectangle {
        x: root.screen-w * 0.5 - 160px; y: 16px;
        width: 320px; height: 34px; border-radius: 17px;
        background: #0000008c;
        Text {
            text: "拖动选区 · 回车确认 · Esc / 右键取消";
            color: #ffffff; font-size: 13px;
            horizontal-alignment: center; vertical-alignment: center;
        }
    }

    // 一级工具条（对齐 macOS primaryBar）：5 工具 ｜ 撤销 / 取字 / 取消 / 保存 / 完成
    if root.has-sel: Rectangle {
        x: root.sel-x + root.sel-w - 356px;
        y: root.sel-y + root.sel-h + 46px > root.screen-h - 8px
            ? root.sel-y + root.sel-h - 44px
            : root.sel-y + root.sel-h + 10px;
        width: 356px; height: 36px; border-radius: 8px;
        background: #1f1f1fef;

        for i in 5: Rectangle {
            x: 7px + i * 34px; y: 4px; width: 28px; height: 28px;
            background: transparent;
            TouchArea { clicked => { root.tool_clicked(i); } }
        }
        if root.tool >= 0 && root.tool < 5: Rectangle {
            x: 8px + root.tool * 34px; y: 9px; width: 26px; height: 18px;
            border-radius: 5px; background: #4d4d4d;
        }

        // 图标：PNG（2x 抗锯齿，形状取自 macOS 同一套矢量）
        Image { x: 7px;  y: 4px; width: 28px; height: 28px; source: root.ic-shape; }
        // 箭头图标的墨迹比其他图标大一圈（56px 画布里占 34×34），
        // 单独缩到 24×24 居中，视觉重量才和邻居一致。
        Image { x: 43px; y: 6px; width: 24px; height: 24px; source: root.ic-arrow; }
        Image { x: 75px; y: 4px; width: 28px; height: 28px; source: root.ic-pen; }
        Image { x: 109px; y: 4px; width: 28px; height: 28px; source: root.ic-text; }
        Image { x: 143px; y: 4px; width: 28px; height: 28px; source: root.ic-mosaic; }

        Rectangle { x: 178px; y: 9px; width: 1px; height: 18px; background: #575757; }

        Image { x: 185px; y: 4px; width: 28px; height: 28px; source: root.ic-undo; }
        Image { x: 219px; y: 4px; width: 28px; height: 28px; source: root.ic-ocr; }
        Image { x: 253px; y: 4px; width: 28px; height: 28px; source: root.ic-cancel; }
        Image { x: 287px; y: 4px; width: 28px; height: 28px; source: root.ic-save; }
        Image { x: 321px; y: 4px; width: 28px; height: 28px; source: root.ic-done; }

        // 动作热区：撤销 / 取字 / 取消 / 保存到文件夹 / 剪贴板+桌面
        for i in 5: Rectangle {
            x: 185px + i * 34px; y: 4px; width: 28px; height: 28px;
            background: transparent;
            TouchArea { clicked => { root.tool_clicked(5 + i); } }
        }
    }


    // ===== 二级工具条（按工具切换）=====
    if root.tool >= 0 && root.sb-w > 0px: Rectangle {
        x: root.sb-x; y: root.sb-y; width: root.sb-w; height: 34px;
        border-radius: 8px;
        background: #292929f2;

        // ---- 形状：矩形 / 圆 / 线 ｜ 外框 / 粗细 / 填充 ----
        if root.tool == 0: Rectangle {
            for i in 3: Rectangle {
                x: 7px + i * 32px; y: 4px; width: 26px; height: 26px; border-radius: 5px;
                background: root.shape-kind == i ? #525252 : transparent;
                TouchArea { clicked => { root.sb_click(i); } }
            }
            Rectangle { x: 13px; y: 11px; width: 13px; height: 13px; border-radius: 2.5px; border-width: 1.6px; border-color: #f2f2f2; background: transparent; }
            Rectangle { x: 45px; y: 11px; width: 13px; height: 13px; border-radius: 6.5px; border-width: 1.6px; border-color: #f2f2f2; background: transparent; }
            Path {
                viewbox-x: 0; viewbox-y: 0; viewbox-width: 26; viewbox-height: 26;
                x: 77px; y: 4px; width: 26px; height: 26px;
                commands: "M 7 19 L 19 7"; stroke: #f2f2f2; stroke-width: 1.6px;
            }
            Rectangle { x: 103px; y: 8px; width: 1px; height: 18px; background: #575757; }

            // 外框
            Rectangle {
                x: 110px; y: 4px; width: 28px; height: 26px; border-radius: 5px;
                background: !root.shape-filled ? #525252 : transparent;
                TouchArea { clicked => { root.sb_click(3); } }
            }
            Rectangle { x: 117px; y: 11px; width: 14px; height: 12px; border-radius: 2px; border-width: 1.8px; border-color: #f2f2f2; background: transparent; }

            // 粗细
            Rectangle {
                x: 144px; y: 7px; width: 76px; height: 20px;
                background: transparent;
                Rectangle { x: 5px; y: 9px; width: 66px; height: 2px; border-radius: 1px; background: root.shape-filled ? #424242 : #737373; }
                Rectangle { x: root.lw-ratio * 66px; y: 5px; width: 10px; height: 10px; border-radius: 5px; background: root.shape-filled ? #616161 : #f2f2f2; }
                TouchArea {
                    pointer-event(e) => {
                        if e.kind == PointerEventKind.down { root.sb_slider(0, (self.mouse-x - 5px) / 66px); }
                    }
                    moved => { root.sb_slider(0, (self.mouse-x - 5px) / 66px); }
                }
            }
            Text {
                x: 226px; y: 7px; width: 26px; height: 20px;
                text: root.lw-text;
                color: root.shape-filled ? #8a8a8a : #f2f2f2; font-size: 11px;
                horizontal-alignment: center; vertical-alignment: center;
            }

            // 填充
            Rectangle {
                x: 258px; y: 4px; width: 28px; height: 26px; border-radius: 5px;
                background: root.shape-filled ? #525252 : transparent;
                TouchArea { clicked => { root.sb_click(4); } }
            }
            Rectangle { x: 265px; y: 11px; width: 14px; height: 12px; border-radius: 2px; background: #f2f2f2; }
        }

        // ---- 箭头 / 画笔：粗细 + 颜色 ----
        if root.tool == 1 || root.tool == 2: Rectangle {
            Rectangle {
                x: 7px; y: 7px; width: 76px; height: 20px;
                background: transparent;
                Rectangle { x: 5px; y: 9px; width: 66px; height: 2px; border-radius: 1px; background: #737373; }
                Rectangle { x: root.lw-ratio * 66px; y: 5px; width: 10px; height: 10px; border-radius: 5px; background: #f2f2f2; }
                TouchArea {
                    pointer-event(e) => {
                        if e.kind == PointerEventKind.down { root.sb_slider(0, (self.mouse-x - 5px) / 66px); }
                    }
                    moved => { root.sb_slider(0, (self.mouse-x - 5px) / 66px); }
                }
            }
            Text {
                x: 89px; y: 7px; width: 26px; height: 20px;
                text: root.lw-text;
                color: #f2f2f2; font-size: 11px;
                horizontal-alignment: center; vertical-alignment: center;
            }
        }

        // ---- 文字：字色 / 填充 / 字号 ----
        if root.tool == 3: Rectangle {
            Rectangle {
                x: 7px; y: 3px; width: 28px; height: 28px; border-radius: 5px;
                background: transparent;
                Text {
                    text: "A"; color: root.text-color; font-size: 17px; font-weight: 600;
                    horizontal-alignment: center; vertical-alignment: center;
                }
                TouchArea { clicked => { root.sb_click(20); } }
            }
            Rectangle {
                x: 41px; y: 3px; width: 28px; height: 28px; border-radius: 5px;
                background: transparent;
                Rectangle {
                    x: 7px; y: 8px; width: 14px; height: 12px; border-radius: 2px;
                    background: root.text-fill-on ? root.text-fill-color : transparent;
                    border-width: 1px; border-color: #a0a0a0;
                }
                if !root.text-fill-on: Path {
                    // 坐标相对当前这个 28×28 的格子，不能再加 41/3：
                    // 加了会被父元素再偏移一次，红线就跑到右边的字号滑杆上了。
                    viewbox-x: 0; viewbox-y: 0; viewbox-width: 28; viewbox-height: 28;
                    x: 0; y: 0; width: 28px; height: 28px;
                    commands: "M 21 8 L 7 20"; stroke: #ff5247; stroke-width: 1.8px;
                }
                TouchArea { clicked => { root.sb_click(21); } }
            }
            Rectangle {
                x: 75px; y: 7px; width: 76px; height: 20px;
                background: transparent;
                Rectangle { x: 5px; y: 9px; width: 66px; height: 2px; border-radius: 1px; background: #737373; }
                Rectangle { x: root.font-ratio * 66px; y: 5px; width: 10px; height: 10px; border-radius: 5px; background: #f2f2f2; }
                TouchArea {
                    pointer-event(e) => {
                        if e.kind == PointerEventKind.down { root.sb_slider(2, (self.mouse-x - 5px) / 66px); }
                    }
                    moved => { root.sb_slider(2, (self.mouse-x - 5px) / 66px); }
                }
            }
            Text {
                x: 157px; y: 7px; width: 26px; height: 20px;
                text: root.font-text;
                color: #f2f2f2; font-size: 11px;
                horizontal-alignment: center; vertical-alignment: center;
            }
        }

        // ---- 马赛克：马赛克 / 模糊 ｜ 涂抹 / 框选 ｜ 像素大小 ----
        if root.tool == 4: Rectangle {
            for i in 4: Rectangle {
                x: (i < 2 ? 7px + i * 50px : 112px + (i - 2) * 50px);
                y: 5px; width: 48px; height: 24px; border-radius: 5px;
                background: (i == 0 && !root.mosaic-blur) || (i == 1 && root.mosaic-blur)
                    || (i == 2 && root.mosaic-brush) || (i == 3 && !root.mosaic-brush)
                    ? #525252 : transparent;
                TouchArea { clicked => { root.sb_click(10 + i); } }
            }
            Text { x: 7px; y: 5px; width: 48px; height: 24px; text: "马赛克"; font-size: 11px; color: !root.mosaic-blur ? #fafafa : #9a9a9a; horizontal-alignment: center; vertical-alignment: center; }
            Text { x: 57px; y: 5px; width: 48px; height: 24px; text: "模糊"; font-size: 11px; color: root.mosaic-blur ? #fafafa : #9a9a9a; horizontal-alignment: center; vertical-alignment: center; }
            Text { x: 112px; y: 5px; width: 48px; height: 24px; text: "涂抹"; font-size: 11px; color: root.mosaic-brush ? #fafafa : #9a9a9a; horizontal-alignment: center; vertical-alignment: center; }
            Text { x: 162px; y: 5px; width: 48px; height: 24px; text: "框选"; font-size: 11px; color: !root.mosaic-brush ? #fafafa : #9a9a9a; horizontal-alignment: center; vertical-alignment: center; }
            Rectangle { x: 107px; y: 8px; width: 1px; height: 18px; background: #575757; }

            Rectangle {
                x: 218px; y: 7px; width: 76px; height: 20px;
                background: transparent;
                Rectangle { x: 5px; y: 9px; width: 66px; height: 2px; border-radius: 1px; background: #737373; }
                Rectangle { x: root.block-ratio * 66px; y: 5px; width: 10px; height: 10px; border-radius: 5px; background: #f2f2f2; }
                TouchArea {
                    pointer-event(e) => {
                        if e.kind == PointerEventKind.down { root.sb_slider(1, (self.mouse-x - 5px) / 66px); }
                    }
                    moved => { root.sb_slider(1, (self.mouse-x - 5px) / 66px); }
                }
            }
            Text {
                x: 300px; y: 7px; width: 26px; height: 20px;
                text: root.block-text;
                color: #f2f2f2; font-size: 11px;
                horizontal-alignment: center; vertical-alignment: center;
            }
        }

        // ---- 颜色块 + ▾（马赛克 / 文字不需要）----
        if root.tool != 4 && root.tool != 3: Rectangle {
            x: root.sb-w - 51px; y: 0; width: 51px; height: 34px;
            background: transparent;
            Rectangle {
                x: 0; y: 5px; width: 24px; height: 24px; border-radius: 4px;
                background: root.pen-color;
                border-width: 1px; border-color: #e6e6e6d9;
                TouchArea { clicked => { root.sb_click(30); } }
            }
            Path {
                viewbox-x: 0; viewbox-y: 0; viewbox-width: 16; viewbox-height: 24;
                x: 28px; y: 5px; width: 16px; height: 24px;
                commands: "M 4 10 L 8 14 L 12 10"; stroke: #e6e6e6; stroke-width: 1.8px;
            }
            Rectangle {
                x: 26px; y: 3px; width: 21px; height: 28px; background: transparent;
                TouchArea { clicked => { root.sb_click(31); } }
            }
        }
    }


    // ===== 工具悬浮提示（macOS 同款：深色小气泡，贴在按钮上方）=====
    if root.tip-on && root.tip-text != "": Rectangle {
        x: root.tip-x; y: root.tip-y;
        width: root.tip-w; height: root.tip-h;
        border-radius: 5px;
        background: #141414f0;
        Text {
            x: 7px; y: 4px;
            width: parent.width - 14px;
            height: parent.height - 8px;
            text: root.tip-text;
            color: #f5f5f5;
            font-size: 11px;
            font-weight: 500;
            font-family: "Noto Sans CJK SC";
            horizontal-alignment: left;
            vertical-alignment: center;
        }
    }

    // ===== 三级：颜色板 =====
    if root.palette-open: Rectangle {
        x: root.pal-x; y: root.pal-y; width: 190px;
        height: root.pal-count > 12 ? 100px : 70px;
        border-radius: 8px;
        background: #1a1a1af7;
        for i in 13: Rectangle {
            x: 8px + Math.mod(i, 6) * 30px; y: 8px + Math.floor(i / 6) * 30px;
            width: 24px; height: 24px; background: transparent;
            if i < root.pal-count - 1: Rectangle {
                x: 0; y: 0; width: 24px; height: 24px; border-radius: 4px;
                background: root.pal-colors[i];
                border-width: root.pal-sel == i ? 2px : 1px;
                border-color: root.pal-sel == i ? #ffffff : #4a4a4a;
                TouchArea { clicked => { root.palette_pick(i); } }
            }
        }
        if root.pal-first-none: Path {
            viewbox-x: 0; viewbox-y: 0; viewbox-width: 24; viewbox-height: 24;
            x: 8px; y: 8px; width: 24px; height: 24px;
            commands: "M 20 4 L 4 20"; stroke: #ff5247; stroke-width: 1.8px;
        }
        // 最后一格：彩虹 → 自定义取色
        Rectangle {
            x: 8px + Math.mod(root.pal-count - 1, 6) * 30px;
            y: 8px + Math.floor((root.pal-count - 1) / 6) * 30px;
            width: 24px; height: 24px; border-radius: 4px;
            background: transparent;
            border-width: root.custom-open ? 2px : 1px;
            border-color: root.custom-open ? #ffffff : #77777799;
            clip: true;
            Image { x: 0; y: 0; width: parent.width; height: parent.height; source: root.img-rainbow; image-fit: fill; }
            TouchArea { clicked => { root.palette_pick(root.pal-count - 1); } }
        }
    }

    // ===== 自定义取色（SV + 色相）=====
    if root.custom-open: Rectangle {
        x: root.custom-x; y: root.custom-y; width: 216px; height: 192px;
        border-radius: 8px;
        background: #1f1f1ff7;

        // 饱和度 / 明度
        Rectangle {
            x: 10px; y: 10px; width: 196px; height: 118px; border-radius: 4px;
            background: root.hue-color;
            clip: true;
            Image { x: 0; y: 0; width: parent.width; height: parent.height; source: root.img-white; image-fit: fill; }
            Image { x: 0; y: 0; width: parent.width; height: parent.height; source: root.img-black; image-fit: fill; }
            Rectangle {
                x: root.sv-sat * 196px - 6px; y: (1 - root.sv-bright) * 118px - 6px;
                width: 12px; height: 12px; border-radius: 6px;
                background: transparent;
                border-width: 2px; border-color: #ffffff;
            }
            TouchArea {
                pointer-event(e) => {
                    if e.kind == PointerEventKind.down {
                        root.custom_sv(Math.max(0, Math.min(1, self.mouse-x / 196px)), Math.max(0, Math.min(1, 1 - self.mouse-y / 118px)));
                    }
                }
                moved => {
                    root.custom_sv(Math.max(0, Math.min(1, self.mouse-x / 196px)), Math.max(0, Math.min(1, 1 - self.mouse-y / 118px)));
                }
            }
        }

        // 色相条
        Rectangle {
            x: 10px; y: 136px; width: 196px; height: 14px; border-radius: 4px;
            background: transparent;
            clip: true;
            Image { x: 0; y: 0; width: parent.width; height: parent.height; source: root.img-rainbow; image-fit: fill; }
            Rectangle {
                x: root.hue-ratio * 196px - 2px; y: -2px;
                width: 5px; height: 18px; border-radius: 2.5px;
                background: transparent; border-width: 2px; border-color: #ffffff;
            }
            TouchArea {
                pointer-event(e) => {
                    if e.kind == PointerEventKind.down {
                        root.custom_hue(Math.max(0, Math.min(1, self.mouse-x / 196px)));
                    }
                }
                moved => {
                    root.custom_hue(Math.max(0, Math.min(1, self.mouse-x / 196px)));
                }
            }
        }

        // 预览 + 色值
        Rectangle {
            x: 10px; y: 160px; width: 22px; height: 22px; border-radius: 4px;
            background: root.chip-color;
            border-width: 1px; border-color: #ffffffb3;
        }
        Text {
            x: 40px; y: 160px; width: 120px; height: 22px;
            text: root.hex-text; color: #d9d9d9; font-size: 11px;
            vertical-alignment: center;
        }
    }
    // 右上角 ✕（点击取消）
    if !root.ocr-on: Rectangle {
        x: parent.width - 56px; y: 16px; width: 40px; height: 40px;
        border-radius: 20px; background: #0000008c;
        Text {
            text: "×"; color: #ffffff; font-size: 20px;
            horizontal-alignment: center; vertical-alignment: center;
        }
        TouchArea { clicked => { root.cancel(); } }
    }

    // ===== 取字结果面板（对齐 macOS TextResultPanel）=====
    // 覆屏窗口此时已缩成面板大小：背后就是桌面，左预览右文字，标题栏可拖动。
    if root.ocr-on: Rectangle {
        x: root.ocr-x; y: root.ocr-y;
        width: root.ocr-w; height: root.ocr-h;
        border-radius: 8px; background: #1f1f1f;
        border-width: 1px; border-color: #3c3c3c;

        // 标题栏（macOS 面板的 title bar）
        Rectangle {
            x: 0; y: 0; width: parent.width; height: 28px;
            border-radius: 8px; background: #2b2b2b;
        }
        Text {
            x: 12px; y: 0; width: 200px; height: 28px;
            text: "文字提取"; color: #d8d8d8; font-size: 12px;
            vertical-alignment: center;
        }
        TouchArea {
            x: 0; y: 0; width: parent.width - 40px; height: 28px;
            pointer-event(e) => {
                if (e.kind == PointerEventKind.down) { root.panel_drag(); }
            }
        }
        Rectangle {
            x: parent.width - 36px; y: 4px; width: 28px; height: 20px;
            border-radius: 4px; background: transparent;
            Text {
                text: "×"; color: #cfcfcf; font-size: 15px;
                horizontal-alignment: center; vertical-alignment: center;
            }
            TouchArea { clicked => { root.ocr_btn(3); } }
        }

        Image {
            x: root.ocr-img-x; y: root.ocr-img-y;
            width: root.ocr-img-w; height: root.ocr-img-h;
            source: root.ocr-img;
        }

        // 文字区（右侧常驻，可滚动——对应 macOS 的 NSScrollView）
        Flickable {
            x: root.ocr-text-x; y: root.ocr-text-y;
            width: root.ocr-text-w; height: root.ocr-text-h;
            viewport-width: self.width;
            viewport-height: max(self.height, ocr-txt.height);
            ocr-txt := Text {
                width: parent.width;
                text: root.ocr-text;
                color: #f0f0f0; font-size: 13px;
                wrap: word-wrap;
                horizontal-alignment: left;
                vertical-alignment: top;
            }
        }
        // 等待识别：右侧文字区居中显示 8 点转圈 + 「识别中…」
        if root.ocr-waiting: Rectangle {
            x: root.ocr-text-x + (root.ocr-text-w - 88px) * 0.5;
            y: root.ocr-text-y + root.ocr-text-h * 0.5 - 10px;
            width: 88px; height: 20px;
            background: transparent;
            Rectangle {
                x: 0; y: 0; width: 20px; height: 20px; background: transparent;
                Rectangle { x: 8px;  y: 1px;  width: 4px; height: 4px; border-radius: 2px; background: #e6e6e6; opacity: root.ring-opacity(0); }
                Rectangle { x: 13px; y: 3px;  width: 4px; height: 4px; border-radius: 2px; background: #e6e6e6; opacity: root.ring-opacity(1); }
                Rectangle { x: 15px; y: 8px;  width: 4px; height: 4px; border-radius: 2px; background: #e6e6e6; opacity: root.ring-opacity(2); }
                Rectangle { x: 13px; y: 13px; width: 4px; height: 4px; border-radius: 2px; background: #e6e6e6; opacity: root.ring-opacity(3); }
                Rectangle { x: 8px;  y: 15px; width: 4px; height: 4px; border-radius: 2px; background: #e6e6e6; opacity: root.ring-opacity(4); }
                Rectangle { x: 3px;  y: 13px; width: 4px; height: 4px; border-radius: 2px; background: #e6e6e6; opacity: root.ring-opacity(5); }
                Rectangle { x: 1px;  y: 8px;  width: 4px; height: 4px; border-radius: 2px; background: #e6e6e6; opacity: root.ring-opacity(6); }
                Rectangle { x: 3px;  y: 3px;  width: 4px; height: 4px; border-radius: 2px; background: #e6e6e6; opacity: root.ring-opacity(7); }
            }
            Text {
                x: 26px; y: 0; width: 62px; height: 20px;
                text: "识别中…";
                color: #9e9e9e; font-size: 12px;
                horizontal-alignment: left; vertical-alignment: center;
            }
        }
        Timer {
            interval: 90ms;
            running: root.ocr-waiting;
            triggered => { root.ocr-spin = Math.mod(root.ocr-spin + 1, 8); }
        }
        if root.ocr-status-on && !root.ocr-waiting: Text {
            x: root.ocr-text-x; y: root.ocr-text-y;
            width: root.ocr-text-w; height: root.ocr-text-h;
            text: root.ocr-status;
            color: #9e9e9e; font-size: 12px;
            horizontal-alignment: center; vertical-alignment: center;
        }

        // 底栏按钮：复制 / 保存 / 重新识别 / 关闭
        Rectangle {
            x: 12px; y: parent.height - 38px; width: 56px; height: 26px;
            border-radius: 5px; background: root.ocr-copy-on ? #3a3a3a : #2a2a2a;
            Text {
                text: "复制"; color: root.ocr-copy-on ? #f0f0f0 : #777; font-size: 12px;
                horizontal-alignment: center; vertical-alignment: center;
            }
            TouchArea { clicked => { root.ocr_btn(0); } }
        }
        Rectangle {
            x: 74px; y: parent.height - 38px; width: 56px; height: 26px;
            border-radius: 5px; background: #3a3a3a;
            Text {
                text: "保存"; color: #f0f0f0; font-size: 12px;
                horizontal-alignment: center; vertical-alignment: center;
            }
            TouchArea { clicked => { root.ocr_btn(1); } }
        }
        Rectangle {
            x: 136px; y: parent.height - 38px; width: 80px; height: 26px;
            border-radius: 5px; background: #3a3a3a;
            Text {
                text: "重新识别"; color: #f0f0f0; font-size: 12px;
                horizontal-alignment: center; vertical-alignment: center;
            }
            TouchArea { clicked => { root.ocr_btn(2); } }
        }
        Rectangle {
            x: 222px; y: parent.height - 38px; width: 56px; height: 26px;
            border-radius: 5px; background: #3a3a3a;
            Text {
                text: "关闭"; color: #f0f0f0; font-size: 12px;
                horizontal-alignment: center; vertical-alignment: center;
            }
            TouchArea { clicked => { root.ocr_btn(3); } }
        }
    }
}

// ===== 软键盘（PC 端自绘）=====
// 绝对定位布局：x/w 以 1/4 u 为单位（1u = 44px），y/h 以行为单位（行距 47px）。
// 这样才能做出真实键盘里「+ / 回车」跨行的键。
// 长驻窗口：不抢焦点、标题栏可拖动、右上角 × 关闭。
export struct VkKey {
    label: string,
    ks: int,
    x: int,
    y: int,
    w: int,
    h: int,
    fs: int,
    active: bool,
}

export component VkbdWindow inherits Window {
    in property <string> caption;
    in property <bool> dark;
    in property <[VkKey]> keys;
    callback key_pressed(int, int);
    callback close_clicked();
    callback drag_requested();

    width: 1028px;
    height: 344px;
    background: root.dark ? #23262b : #eef0f4;

    // 背景拖动层：铺满整窗、位于键之下。点键由键自己的 TouchArea 接走，
    // 点空白（标题栏、键缝、两块之间的留白）就请求拖动。
    TouchArea {
        x: 0; y: 0; width: parent.width; height: parent.height;
        mouse-cursor: default;
        pointer-event(event) => {
            if (event.kind == PointerEventKind.down) {
                root.drag_requested();
            }
        }
    }

    // 标题栏（core 按顶部 30pt 判定拖动带）
    Text {
        x: 10px; y: 0; width: parent.width - 50px; height: 30px;
        text: root.caption; font-size: 12px; color: root.dark ? #aab2bd : #4b5563;
        vertical-alignment: center;
    }
    Rectangle {
        x: parent.width - 36px; y: 4px; width: 26px; height: 22px; border-radius: 5px;
        background: cta.has-hover ? (root.dark ? #363b44 : #dfe3ea) : transparent;
        Text {
            text: "×"; font-size: 18px; color: root.dark ? #c9ced6 : #555b66;
            horizontal-alignment: center; vertical-alignment: center;
        }
        cta := TouchArea { mouse-cursor: pointer; clicked => { root.close_clicked(); } }
    }

    for k in root.keys: Rectangle {
        x: 8px + k.x * 11px;
        y: 34px + k.y * 47px + (k.y > 0 ? 14px : 0px);
        width: k.w * 11px - 3px;
        height: k.h * 47px - 3px;
        border-radius: 6px;
        background: k.active
            ? (root.dark ? #2f4d8a : #c9dcff)
            : (kt.has-hover ? (root.dark ? #454b55 : #d8dfe9) : (root.dark ? #343941 : #ffffff));
        Text {
            text: k.label; font-size: k.fs * 1px; color: root.dark ? #e8eaed : #1f2328;
            horizontal-alignment: center; vertical-alignment: center;
        }
        kt := TouchArea {
            mouse-cursor: pointer;
            clicked => { root.key_pressed(k.ks, 0); }
        }
    }
}

export component ToolsWindow inherits Window {
    in property <string> caption;
    in property <int> cols;
    in property <[[string]]> rows;          // 网格：rows 行 × cols 列
    in property <[string]> common-row;      // 常用行（长度 = cols，空串占位）
    in property <bool> show-common;
    in property <string> range-text;
    in property <bool> empty;
    in property <bool> show-cats;
    in property <[string]> cat-row-a;
    in property <[string]> cat-row-b;
    in property <int> cat-index;
    in property <length> thumb-y;
    in property <length> thumb-h;
    in property <bool> scrollable;
    in property <length> win-w;
    in property <length> win-h;
    in property <length> grid-x;
    in property <length> grid-y;
    in property <length> grid-w;
    in property <length> grid-h;
    in property <length> common-y;
    // 悬浮含义：为空表示光标不在有含义的字符上
    in property <string> tip-text;

    // ---- 表情窗底部 tab / 斗图页（符号窗 tabbed=false，全部隐藏）----
    in property <bool> tabbed;
    in property <int> tab-index;
    in property <bool> meme-mode;
    // macOS 用原生 NSSearchField 盖在搜索框位置，这里就不再画假输入框
    in property <bool> native-search: false;
    in property <string> search-text;
    in property <bool> search-focus;
    in-out property <bool> search-caret: true;
    in property <string> meme-status;
    // 正在拉下一页（底栏显示「加载中…」）
    in property <bool> meme-loading;
    // 复制图片等临时提示：显示在底栏，不遮网格
    in property <string> meme-note;
    in property <[[image]]> meme-rows;
    in property <[bool]> meme-valid;
    // 每行图片数（Rust 侧 MEME_COLS，两处必须一致）
    in property <int> meme-cols: 6;

    callback cell_clicked(int);             // 网格可见格号 = r*cols + c
    callback common_clicked(int);           // 常用行第 i 格
    callback cat_clicked(int);
    callback close_clicked();
    callback tab_clicked(int);
    callback search_clicked();
    callback meme_clicked(int);
    // 斗图翻页：-1 上一页 / +1 下一页（macOS 滚轮不好用时用点击）
    callback meme_page(int);
    // 单元格字族：软件渲染每段文本只用一个字族、不做逐字回退，缺字形画成
    // 空白格。字族按字形是否真的存在来选，由 Rust 侧回答。
    pure callback cell_font(string) -> string;

    width: root.win-w;
    height: root.win-h;
    background: #f7f8fa;

    // 顶栏：标题 + 关闭（无 tab；标题区兼作拖动留白）
    Rectangle {
        x: 0; y: 0; width: parent.width; height: 44px;
        background: #eef0f4;
        Text {
            x: 16px; y: 0; width: parent.width - 80px; height: parent.height;
            text: root.caption; font-size: 13px; color: #4b5563;
            vertical-alignment: center;
        }
    }
    Rectangle {
        x: parent.width - 38px; y: 8px; width: 28px; height: 28px;
        border-radius: 14px;
        background: cta-close.has-hover ? #e0e3e8 : transparent;
        Text { text: "×"; font-size: 18px; color: #666666;
               horizontal-alignment: center; vertical-alignment: center; }
        cta-close := TouchArea {
            mouse-cursor: pointer;
            clicked => { root.close_clicked(); }
        }
    }

    // 常用：固定一行，不随网格滚动（斗图页没有）
    if root.show-common && !root.meme-mode: Rectangle {
        x: 16px; y: root.common-y; width: parent.width - 32px; height: 46px;
        HorizontalLayout {
            spacing: 2px;
            for ccell[cc] in root.common-row: Rectangle {
                width: 43px; height: 46px; border-radius: 6px;
                // 空位（行尾补齐）不参与悬浮反馈：否则看着像有东西
                background: ccell != "" && ta-common.has-hover ? #e3e8f2 : transparent;
                Text {
                    text: ccell; font-size: 22px; color: #1f2328;
                    font-family: root.cell_font(ccell);
                    horizontal-alignment: center; vertical-alignment: center;
                }
                ta-common := TouchArea {
                    mouse-cursor: ccell == "" ? default : pointer;
                    clicked => { root.common_clicked(cc); }
                }
            }
        }
    }

    // 符号分类：网格左侧一列（上下布局中「下」这一行的左半边）
    if root.show-cats: Rectangle {
        x: 12px; y: root.grid-y; width: 104px; height: root.grid-h;
        VerticalLayout {
            spacing: 3px;
            for cname[ci] in root.cat-row-a: Rectangle {
                width: 104px; height: 26px; border-radius: 5px;
                background: root.cat-index == ci ? #2164f1
                    : (ta-cat.has-hover ? #e2e5ea : transparent);
                Text {
                    text: cname; font-size: 12px;
                    color: root.cat-index == ci ? #ffffff : #4b5563;
                    horizontal-alignment: center; vertical-alignment: center;
                }
                ta-cat := TouchArea {
                    mouse-cursor: pointer;
                    clicked => { root.cat_clicked(ci); }
                }
            }
            for cname[ci] in root.cat-row-b: Rectangle {
                width: 104px; height: 26px; border-radius: 5px;
                background: root.cat-index == ci + 5 ? #2164f1
                    : (ta-catb.has-hover ? #e2e5ea : transparent);
                Text {
                    text: cname; font-size: 12px;
                    color: root.cat-index == ci + 5 ? #ffffff : #4b5563;
                    horizontal-alignment: center; vertical-alignment: center;
                }
                ta-catb := TouchArea {
                    mouse-cursor: pointer;
                    clicked => { root.cat_clicked(ci + 5); }
                }
            }
        }
    }

    // 字符网格
    if !root.empty && !root.meme-mode: Rectangle {
        x: root.grid-x; y: root.grid-y; width: root.grid-w; height: root.grid-h;
        VerticalLayout {
            spacing: 2px;
            for row[r] in root.rows: HorizontalLayout {
                spacing: 2px;
                for cell[c] in row: Rectangle {
                    width: 43px; height: 46px;
                    border-radius: 6px;
                    // 常态透明：与窗口底色一体；仅悬停给出可点击反馈。
                    // 末行末尾是补齐用的空串，不能有悬浮/手型，否则像有内容。
                    background: cell != "" && ta-cell.has-hover ? #e3e8f2 : transparent;
                    Text {
                        text: cell; font-size: 22px; color: #1f2328;
                        font-family: root.cell_font(cell);
                        horizontal-alignment: center; vertical-alignment: center;
                    }
                    ta-cell := TouchArea {
                        mouse-cursor: cell == "" ? default : pointer;
                        clicked => { root.cell_clicked(r * root.cols + c); }
                    }
                }
            }
        }
    }
    if root.empty && !root.meme-mode: Text {
        x: root.grid-x; y: root.grid-y; width: root.grid-w; height: root.grid-h;
        text: "暂无数据"; font-size: 14px; color: #888d95;
        horizontal-alignment: center; vertical-alignment: center;
    }

    // ===== 斗图页：顶部搜索框 + 图片网格 =====
    if root.tabbed && root.meme-mode && !root.native-search: Rectangle {
        x: 16px; y: 48px; width: parent.width - 32px; height: 36px;
        border-radius: 8px;
        background: #ffffff;
        border-width: 1px;
        border-color: root.search-focus ? #2164f1 : #d8dce2;
        Text {
            x: 12px; y: 0; width: parent.width - 24px; height: parent.height;
            text: root.search-text == "" && !root.search-focus
                ? "搜索斗图（拼音/英文，如 wuyu）"
                : root.search-text + (root.search-focus && root.search-caret ? "|" : "");
            color: root.search-text == "" && !root.search-focus ? #a6adb8 : #1f2328;
            font-size: 13px;
            vertical-alignment: center;
        }
        TouchArea {
            mouse-cursor: pointer;
            clicked => { root.search_clicked(); }
        }
    }

    if root.tabbed && root.meme-mode: Rectangle {
        // 6 列 × 4 行：6*116 + 5*6 = 726 宽，4*104 + 3*6 = 434 高
        x: 21px; y: 92px; width: 726px; height: 434px;
        background: transparent;
        VerticalLayout {
            spacing: 6px;
            for mrow[ri] in root.meme-rows: HorizontalLayout {
                spacing: 6px;
                for mcell[ci] in mrow: Rectangle {
                    width: 116px; height: 104px;
                    border-radius: 8px;
                    background: root.meme-valid[ri * root.meme-cols + ci]
                        ? (mta.has-hover ? #eef2fb : #ffffff)
                        : transparent;
                    border-width: root.meme-valid[ri * root.meme-cols + ci] ? 1px : 0px;
                    border-color: #e3e7ee;
                    if root.meme-valid[ri * root.meme-cols + ci]: Image {
                        x: 4px; y: 4px; width: parent.width - 8px; height: parent.height - 8px;
                        source: mcell;
                        image-fit: contain;
                    }
                    mta := TouchArea {
                        mouse-cursor: root.meme-valid[ri * root.meme-cols + ci] ? pointer : default;
                        clicked => { root.meme_clicked(ri * root.meme-cols + ci); }
                    }
                }
            }
        }
    }
    if root.tabbed && root.meme-mode && root.meme-status != "": Text {
        x: 21px; y: 92px; width: 726px; height: 434px;
        text: root.meme-status;
        color: #888d95; font-size: 14px;
        horizontal-alignment: center; vertical-alignment: center;
    }

    // 滚动条：纯指示器（滚轮负责滚动）
    if root.scrollable && !root.empty: Rectangle {
        x: root.grid-x + root.grid-w + 4px; y: root.grid-y;
        width: 6px; height: root.grid-h;
        border-radius: 3px; background: #e3e7ee;
        Rectangle {
            x: 0; y: root.thumb-y; width: 6px; height: root.thumb-h;
            border-radius: 3px; background: #b6bfcd;
        }
    }

    // 底栏：符号窗沿用「区间 + 提示」
    if !root.tabbed: Rectangle {
        x: 0; y: parent.height - 44px; width: parent.width; height: 44px;
        background: #eef0f4;
        Text {
            x: 16px; y: 0; width: 340px; height: parent.height;
            text: root.range-text; font-size: 12px; color: #6b7480;
            vertical-alignment: center;
        }
        Text {
            x: parent.width - 280px; y: 0; width: 264px; height: parent.height;
            text: root.tip-text != "" ? root.tip-text
                : (root.scrollable ? "滚轮浏览" : "");
            font-size: 12px;
            color: root.tip-text != "" ? #1f2328 : #a6adb8;
            horizontal-alignment: right; vertical-alignment: center;
        }
    }

    // 表情窗底栏：底部 tab（表情 / 斗图）
    if root.tabbed: Rectangle {
        x: 0; y: parent.height - 44px; width: parent.width; height: 44px;
        background: #eef0f4;
        // 区间文字 + 斗图翻页按钮：用布局按内容宽度自然排开，
        // 避免固定 x 让按钮和区间文字之间留空、甚至压到居中的 tab 上
        HorizontalLayout {
            x: 16px; y: 0; height: parent.height;
            spacing: 12px;
            alignment: start;
            Text {
                text: root.range-text; font-size: 12px; color: #6b7480;
                vertical-alignment: center; horizontal-stretch: 0;
            }
            if root.meme-mode: Text {
                text: "上一页"; font-size: 12px;
                color: ta-prev.has-hover ? #1f2328 : #2164f1;
                vertical-alignment: center; horizontal-stretch: 0;
                ta-prev := TouchArea { mouse-cursor: pointer; clicked => { root.meme_page(-1); } }
            }
            if root.meme-mode: Text {
                text: "下一页"; font-size: 12px;
                color: ta-next.has-hover ? #1f2328 : #2164f1;
                vertical-alignment: center; horizontal-stretch: 0;
                ta-next := TouchArea { mouse-cursor: pointer; clicked => { root.meme_page(1); } }
            }
        }
        // 表情 tab
        Rectangle {
            x: parent.width * 0.5 - 92px; y: 6px; width: 88px; height: 32px;
            border-radius: 8px;
            background: root.tab-index == 0 ? #ffffff : transparent;
            border-width: root.tab-index == 0 ? 1px : 0px;
            border-color: #d8dce2;
            Rectangle {
                x: 12px; y: 8px; width: 16px; height: 16px;
                border-radius: 8px; border-width: 1.6px;
                border-color: root.tab-index == 0 ? #1f2328 : #6b7480;
                background: transparent;
            }
            Rectangle { x: 15px; y: 12px; width: 2px; height: 2px; border-radius: 1px;
                background: root.tab-index == 0 ? #1f2328 : #6b7480; }
            Rectangle { x: 23px; y: 12px; width: 2px; height: 2px; border-radius: 1px;
                background: root.tab-index == 0 ? #1f2328 : #6b7480; }
            Path {
                viewbox-x: 0; viewbox-y: 0; viewbox-width: 12; viewbox-height: 6;
                x: 14px; y: 16px; width: 12px; height: 6px;
                commands: "M 1 1 L 6 5 L 11 1";
                stroke: root.tab-index == 0 ? #1f2328 : #6b7480;
                stroke-width: 1.4px;
            }
            Text {
                x: 34px; y: 0; width: 50px; height: 32px;
                text: "表情"; font-size: 11px;
                color: root.tab-index == 0 ? #1f2328 : #6b7480;
                vertical-alignment: center;
            }
            TouchArea { mouse-cursor: pointer; clicked => { root.tab_clicked(0); } }
        }
        // 斗图 tab
        Rectangle {
            x: parent.width * 0.5 + 4px; y: 6px; width: 88px; height: 32px;
            border-radius: 8px;
            background: root.tab-index == 1 ? #ffffff : transparent;
            border-width: root.tab-index == 1 ? 1px : 0px;
            border-color: #d8dce2;
            Rectangle {
                x: 12px; y: 9px; width: 16px; height: 13px;
                border-radius: 2px; border-width: 1.4px;
                border-color: root.tab-index == 1 ? #1f2328 : #6b7480;
                background: transparent;
            }
            Rectangle { x: 15px; y: 12px; width: 3px; height: 3px; border-radius: 1.5px;
                background: root.tab-index == 1 ? #1f2328 : #6b7480; }
            Path {
                viewbox-x: 0; viewbox-y: 0; viewbox-width: 12; viewbox-height: 6;
                x: 14px; y: 15px; width: 12px; height: 6px;
                commands: "M 1 5 L 4 2 L 7 4 L 10 1 L 11 3";
                stroke: root.tab-index == 1 ? #1f2328 : #6b7480;
                stroke-width: 1.3px;
            }
            Text {
                x: 34px; y: 0; width: 50px; height: 32px;
                text: "斗图"; font-size: 11px;
                color: root.tab-index == 1 ? #1f2328 : #6b7480;
                vertical-alignment: center;
            }
            TouchArea { mouse-cursor: pointer; clicked => { root.tab_clicked(1); } }
        }
        Text {
            x: parent.width - 256px; y: 0; width: 240px; height: parent.height;
            text: root.tip-text != "" ? root.tip-text
                : (root.meme-mode
                    ? (root.meme-loading ? "加载中…"
                        : (root.meme-note != "" ? root.meme-note : ""))
                    : "滚轮浏览");
            font-size: 12px;
            color: root.tip-text != "" ? #1f2328 : #a6adb8;
            horizontal-alignment: right; vertical-alignment: center;
        }
    }
}
}
