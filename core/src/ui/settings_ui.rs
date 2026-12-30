//! 内置 Slint 九页设置窗与 HSV 取色器逻辑。

use super::*;

// ============================ 设置窗口（S0-S3） ============================

/// 设置页左侧导航。顺序即页号：
/// 0 输入方案 / 1 外观 / 2 快捷键 / 3 标点符号 / 4 候选 / 5 词库 / 6 服务 /
/// 7 同步 / 8 关于
pub(super) const SET_NAV: [&str; 9] = [
    "输入方案", "外观", "快捷键", "标点符号", "候选", "词库", "服务", "同步", "关于",
];

/// 页号契约：与 SET_NAV 下标一一对应，也是托盘/语言栏「关于」菜单的跳转目标。
/// 外壳侧按这套数字调 `heng_settings_show(page)`，改 SET_NAV 顺序必须同步改这里。
#[allow(dead_code)]
pub(super) mod page_id {
    pub const SCHEMAS: i32 = 0;
    pub const APPEARANCE: i32 = 1;
    pub const KEYS: i32 = 2;
    pub const PUNCT: i32 = 3;
    pub const CANDIDATE: i32 = 4;
    pub const DICT: i32 = 5;
    pub const SERVICE: i32 = 6;
    pub const SYNC: i32 = 7;
    pub const ABOUT: i32 = 8;
}
pub(super) use page_id::{ABOUT as PAGE_ABOUT, DICT as PAGE_DICT, SYNC as PAGE_SYNC};

/// 托盘/语言栏「关于」菜单要跳的页号（保持与 SET_NAV 下标一致）
pub const PAGE_ABOUT_FOR_MENU: i32 = PAGE_ABOUT;
/// 词库页下标（供 capi 的表层调用使用）
pub const PAGE_DICT_FOR_MENU: i32 = PAGE_DICT;

/// 设置页运行态（打开时从 staging + patch 加载一次，改动后重载）
#[derive(Clone)]
pub(super) struct SettingsState {
    /// 自定义配色四项，顺序 = [容器背景, 选中背景, 选中字体, 候选字体]；
    /// 每项为 `"#rrggbb"` 或 `"transparent"`（四项都允许透明）
    pub(super) colors: [String; 4],
    /// 取色面板是否展开 + 正在编辑第几项（纯 UI 态，不持久化）
    pub(super) picker_open: bool,
    pub(super) picker_target: usize,
    pub(super) inline: bool,
    pub(super) font: i32,
    pub(super) schemas: Vec<(String, String)>, // id, name（顺序 = 启用序，首个 = 默认）
    pub(super) simp: usize,
    pub(super) punct: usize,
    pub(super) full: usize,
    pub(super) ascii_punct: bool,
    pub(super) about: String,
    pub(super) user_files: Vec<(String, u64)>,
    /// 行业词库包（用户目录 cn_dicts/*.dict.yaml）
    pub(super) packs: Vec<crate::dict_pack::PackInfo>,
    /// 自定义短语：条数 + 字节
    pub(super) phrase: Option<(usize, u64)>,
    /// 同步状态快照（打开设置窗时取一次；timer 线程异步推进的值由
    /// 主循环轮询刷新，不走这里）
    pub(super) sync: crate::sync::SyncStatus,
}

// ==================== 自定义配色（替代原 preset_color_schemes 列表） ====================

/// 四项可配色的键名（写 weasel.custom.yaml style/heng_<key>）
pub(super) const COLOR_KEYS: [&str; 4] = [
    "container_back",
    "hilite_back",
    "hilite_text",
    "cand_text",
];
/// 四项的默认色（与原硬编码一致；未配时回退）
pub(super) const COLOR_DEFAULTS: [&str; 4] = ["#f7f8fa", "#2164f1", "#ffffff", "#1f2328"];
/// 设置页显示名
pub(super) const COLOR_LABELS: [&str; 4] = [
    "主预览容器背景色",
    "选中区域背景色",
    "选中区域字体色",
    "候选词字体色",
];
/// 四项全部允许「不填充」。容器背景透明会透出宿主窗口内容（文字叠文字，
/// 看着脏但不崩）；字体透明则是用户自己的选择 —— 配色是自由项，不设闸门。
pub(super) const COLOR_ALLOW_TRANSPARENT: [bool; 4] = [true; 4];

// ==================== HSV 取色器（任意颜色，纯鼠标拖拽） ====================

/// 色相条分段数（越多越平滑；36 段 = 每段 10°）。
/// 注意：slint! 侧色相条格子写的是硬编码 `348px / 36`，改这里要同步改那里。
pub(super) const HUE_SEGMENTS: usize = 36;
/// SV 方块列数（横向 = 饱和度）。348px / 28列 ≈ 每格 12px，软件渲染下过渡足够平滑
pub(super) const SV_COLS: usize = 28;
/// SV 方块行数（纵向 = 明度）。150px / 18 行 ≈ 每格 8px
pub(super) const SV_ROWS: usize = 18;

/// HSV → RGB。h: 0-360，s/v: 0-1
pub(super) fn hsv_to_rgb(h: f32, s: f32, v: f32) -> (f32, f32, f32) {
    let h = h.rem_euclid(360.0);
    let c = v * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = v - c;
    let (r, g, b) = match (h / 60.0) as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    (r + m, g + m, b + m)
}

pub(super) fn hsv_color(h: f32, s: f32, v: f32) -> slint::Color {
    let (r, g, b) = hsv_to_rgb(h, s, v);
    slint::Color::from_argb_u8(
        255,
        (r * 255.0).round() as u8,
        (g * 255.0).round() as u8,
        (b * 255.0).round() as u8,
    )
}

/// hsv（s/v 为 0-100）→ "#rrggbb"
pub(super) fn hex_of(h: f32, s: f32, v: f32) -> String {
    let (r, g, b) = hsv_to_rgb(h, s / 100.0, v / 100.0);
    format!(
        "#{:02x}{:02x}{:02x}",
        (r * 255.0).round() as u8,
        (g * 255.0).round() as u8,
        (b * 255.0).round() as u8
    )
}

/// 色相条各段颜色（固定，不随 s/v 变）
pub(super) fn hue_bar_colors() -> Vec<slint::Color> {
    (0..HUE_SEGMENTS)
        .map(|i| {
            let h = i as f32 * 360.0 / HUE_SEGMENTS as f32 + 360.0 / HUE_SEGMENTS as f32 / 2.0;
            hsv_color(h, 1.0, 1.0)
        })
        .collect()
}

/// SV 方块各格颜色（随色相变 —— 每次色相改变都要整块重算）
pub(super) fn sv_grid_colors(h: f32) -> Vec<slint::Color> {
    let mut out = Vec::with_capacity(SV_COLS * SV_ROWS);
    for row in 0..SV_ROWS {
        // 行 0 = 明度 100%（顶部），行末 = 明度 0%（黑）
        let v = 1.0 - row as f32 / (SV_ROWS - 1) as f32;
        for col in 0..SV_COLS {
            let s = col as f32 / (SV_COLS - 1) as f32;
            out.push(hsv_color(h, s, v));
        }
    }
    out
}

/// "#rrggbb" → HSV（打开面板时定位指示圈用；非 hex/透明回退蓝）
pub(super) fn hex_to_hsv(s: &str) -> (f32, f32, f32) {
    let hex = s.trim().strip_prefix('#').unwrap_or("");
    if hex.len() != 6 {
        return (216.0, 0.887, 0.945); // #2164f1
    }
    let v = u32::from_str_radix(hex, 16).unwrap_or(0);
    let (r, g, b) = (
        ((v >> 16) & 0xff) as f32 / 255.0,
        ((v >> 8) & 0xff) as f32 / 255.0,
        (v & 0xff) as f32 / 255.0,
    );
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    let mut h = if d <= f32::EPSILON {
        0.0
    } else if max == r {
        60.0 * (((g - b) / d) % 6.0)
    } else if max == g {
        60.0 * ((b - r) / d + 2.0)
    } else {
        60.0 * ((r - g) / d + 4.0)
    };
    if h < 0.0 {
        h += 360.0;
    }
    let sat = if max <= 0.0 { 0.0 } else { d / max };
    (h, sat * 100.0, max * 100.0)
}

/// 检测操作系统当前是否为深色模式。
/// 优先读取外壳实时写入的 `<user_dir>/.heng/system_dark`（`1`/`0`，零进程启动开销）；
/// 文件不存在时在 macOS 回落检查系统偏好 `AppleInterfaceStyle`。
pub(super) fn system_is_dark(user_dir: &std::path::Path) -> bool {
    if let Ok(s) = std::fs::read_to_string(user_dir.join(".heng/system_dark")) {
        let t = s.trim();
        if t == "1" || t.eq_ignore_ascii_case("true") || t.eq_ignore_ascii_case("dark") {
            return true;
        }
        if t == "0" || t.eq_ignore_ascii_case("false") || t.eq_ignore_ascii_case("light") {
            return false;
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = std::process::Command::new("/usr/bin/defaults")
            .args(["read", "-g", "AppleInterfaceStyle"])
            .output()
        {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout);
                return s.trim().eq_ignore_ascii_case("Dark");
            }
        }
    }
    false
}

/// 读四项自定义配色（源补丁直读，缺失回退默认；若启用 `style/heng_follow_system` 则随系统深浅色切换容器与候选字色，保留强调色）
pub(super) fn read_theme_colors(settings: &Settings) -> [String; 4] {
    let mut out: [String; 4] = COLOR_DEFAULTS.map(|s| s.to_string());
    for (i, key) in COLOR_KEYS.iter().enumerate() {
        if let Some(v) = settings
            .get_path(PATCH_WEASEL, &format!("style/heng_{key}"))
            .and_then(|v| v.as_str().map(|s| s.to_string()))
        {
            let v = v.trim().to_string();
            if v == TRANSPARENT_MARK || is_hex_color(&v) {
                out[i] = v;
            }
        }
    }
    let follow_system = settings
        .get_path(PATCH_WEASEL, "style/heng_follow_system")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if follow_system {
        let dark = system_is_dark(settings.user_dir());
        if out[0] != TRANSPARENT_MARK {
            out[0] = if dark { "#1e2128" } else { "#f7f8fa" }.to_string();
        }
        if out[3] != TRANSPARENT_MARK {
            out[3] = if dark { "#e8ecf2" } else { "#1f2328" }.to_string();
        }
    }
    out
}

/// 「不填充」保留字
pub(super) const TRANSPARENT_MARK: &str = "transparent";

/// `"#rgb"` / `"#rrggbb"` → true
pub(super) fn is_hex_color(s: &str) -> bool {
    let b = s.strip_prefix('#').unwrap_or("");
    matches!(b.len(), 3 | 6) && b.chars().all(|c| c.is_ascii_hexdigit())
}

/// 把四项配色推给候选窗 + 字母区（内嵌关时字母窗也要跟，否则字母区仍白底）
/// 读文字粗细（weasel.custom.yaml style/heng_*），缺省 400 / 600
pub(super) fn read_theme_weights(settings: &Settings) -> (i32, i32) {
    let get = |key: &str, def: i32| -> i32 {
        settings
            .get_path(PATCH_WEASEL, &format!("style/heng_{key}"))
            .and_then(|v| v.as_i64())
            .map(|n| n.clamp(100, 900) as i32)
            .unwrap_or(def)
    };
    (get("weight", 400), get("hilite_weight", 600))
}

pub(super) fn apply_theme_weights(ui: &CandWindow, settings: &Settings) {
    let (w, h) = read_theme_weights(settings);
    ui.set_weight_text(w);
    ui.set_weight_hilite(h);
}

pub(super) fn apply_theme_colors(ui: &CandWindow, colors: &[String; 4]) {
    let container = theme_color(&colors[0]);
    let hl_back = theme_color(&colors[1]);
    let hl_text = theme_color(&colors[2]);
    let cand_text = theme_color(&colors[3]);
    ui.set_col_container(container);
    ui.set_col_hilite_back(hl_back);
    ui.set_col_hilite_text(hl_text);
    ui.set_col_cand_text(cand_text);
}

pub(super) fn load_settings_state(
    engine: &Engine,
    settings: &Settings,
    cur_session: Option<RimeSessionId>,
) -> SettingsState {
    let mut st = SettingsState {
        colors: COLOR_DEFAULTS.map(|s| s.to_string()),
        picker_open: false,
        picker_target: 0,
        inline: true,
        font: 14,
        schemas: vec![],
        simp: 0,
        punct: 0,
        full: 0,
        ascii_punct: false,
        about: String::new(),
        user_files: vec![],
        packs: vec![],
        phrase: None,
        sync: crate::sync::status_snapshot(),
    };
    if let Ok(mut cfg) = engine.config_open("weasel") {
        st.inline = engine
            .config_get_bool(&cfg, "style/inline_preedit")
            .unwrap_or(false); // Linux 默认关
        st.font = engine
            .config_get_int(&cfg, "style/font_point_size")
            .unwrap_or(16)
            .clamp(14, 20);
        // 样式开关读源补丁覆盖：config_open 读的是部署产物（user/build/），
        // 直接写 weasel.custom.yaml 后未重部署时仍是旧值；样式不参与
        // librime 部署语义，源补丁即真相（避免为显示而 redeploy 杀会话）
        if let Some(v) = settings
            .get_path(PATCH_WEASEL, "style/inline_preedit")
            .and_then(|v| v.as_bool())
        {
            st.inline = v;
        }
        // macOS：外壳推送值是 inline 开关的唯一真相源（渲染行为由它决定），
        // 设置窗显示必须与之一致。weasel 部署配置在 macOS 上没有
        // inline_preedit 键（那是 Windows 端配置），恒读成 false，曾导致
        // 「设置窗显示关、实际却在内嵌」的初始态错位，用户要手拨一次
        // 写入 weasel.custom.yaml 后显示与行为才统一。
        #[cfg(target_os = "macos")]
        if let Some(v) = mac_backend::inline_preedit() {
            st.inline = v;
        }
        if let Some(v) = settings
            .get_path(PATCH_WEASEL, "style/font_point_size")
            .and_then(|v| v.as_i64())
        {
            st.font = v.clamp(10, 32) as i32;
        }
        // 自定义配色：源补丁直读（样式不参与 librime 部署语义，同 inline/font）
        st.colors = read_theme_colors(settings);
        engine.config_close(&mut cfg);
    }
    // 调试钩子：HENG_UI_PICKER=<0-3> 让取色面板默认展开（沙箱无交互桌面，
    // 无法模拟点击验证面板视觉；真机调配色时也可用）
    if let Ok(v) = std::env::var("HENG_UI_PICKER") {
        if let Ok(i) = v.trim().parse::<usize>() {
            if i < COLOR_KEYS.len() {
                st.picker_open = true;
                st.picker_target = i;
            }
        }
    }
    st.schemas = engine.schema_list();
    let (simp, punct, full) = parse_bindings(settings.get_bindings().as_ref());
    st.simp = simp;
    st.punct = punct;
    st.full = full;
    if let Some(sid) = cur_session {
        st.ascii_punct = engine.get_option(sid, "ascii_punct").unwrap_or(false);
    }
    st.about = format!(
        "HengIME 「衡」 v{}\nABI v{}（本设置窗口运行于 core 内部 UI 线程）\n\n用户目录：{}\n日志目录：{}",
        engine.version().unwrap_or_default(),
        crate::capi::HENG_ABI_VERSION,
        settings.user_dir().display(),
        log_dir().display(),
    );
    st.user_files = settings.list_user_files();
    st.packs = crate::dict_pack::list(settings.user_dir(), engine.shared_data_dir());
    st.phrase = crate::dict_pack::phrase_stats(settings.user_dir());
    st
}

/// 日志目录 = `%TEMP%\rime.weasel`
///
/// glog 的落盘目录由**最先初始化它的那次 `rime_setup`** 决定：
/// WeaselServer 在 `heng_create` 之前就以 `app_name="rime.weasel"` 初始化了 glog，
/// core 后面设的 `traits.app_name`（"rime.heng"）已不再影响位置
/// （实测 `%TEMP%\rime.heng` 不存在）。与 weasel 侧 `WeaselLogPath()` 一致。
pub(super) fn log_dir() -> std::path::PathBuf {
    #[cfg(target_os = "windows")]
    {
        return std::env::temp_dir().join("rime.weasel");
    }
    #[cfg(not(target_os = "windows"))]
    {
        // Linux/macOS：fcitx5-heng.log、heng-ui.log 都直接落在临时目录
        std::env::temp_dir()
    }
}

pub(super) fn empty_row(title: &str, sub: &str, active: bool) -> SetRow {
    SetRow {
        title: title.into(),
        sub: sub.into(),
        active,
    }
}

/// 配置色值 → slint::Color：`"transparent"` → alpha=0；`"#rgb"`/`"#rrggbb"` → 不透明
pub(super) fn theme_color(v: &str) -> slint::Color {
    let s = v.trim();
    if s == TRANSPARENT_MARK {
        return slint::Color::from_argb_u8(0, 0, 0, 0);
    }
    let hex = s.strip_prefix('#').unwrap_or("");
    let (r, g, b) = match hex.len() {
        3 => {
            // #abc → #aabbcc
            let d: Vec<u8> = hex
                .chars()
                .filter_map(|c| c.to_digit(16).map(|d| d as u8))
                .collect();
            if d.len() != 3 {
                (0u8, 0u8, 0u8)
            } else {
                (d[0] * 17, d[1] * 17, d[2] * 17)
            }
        }
        6 => {
            let v = u32::from_str_radix(hex, 16).unwrap_or(0);
            (
                ((v >> 16) & 0xff) as u8,
                ((v >> 8) & 0xff) as u8,
                (v & 0xff) as u8,
            )
        }
        _ => (0, 0, 0),
    };
    slint::Color::from_argb_u8(255, r, g, b)
}

/// 把当前状态 + 页码写进 Slint 属性
pub(super) fn settings_apply_page(sui: &SettingsWindow, st: &SettingsState, page: i32) {
    sui.set_page(page);
    let mut rows: Vec<SetRow> = Vec::new();
    let head: String;
    match page {
        0 => {
            head = "输入方案 · 点击行设为默认方案（自动重新部署）".into();
            for (i, (id, name)) in st.schemas.iter().enumerate() {
                rows.push(empty_row(name, id, i == 0));
            }
        }
        1 => {
            head = "外观 · 配色点色块即生效（不重启、不重部署）".into();
            // 页2 的配色行由 slint! 里的专属块渲染（预览 + 四项 + 色板），
            // 不走通用 page-rows
        }
        2 => {
            head = "快捷键 · 点击行切换预设（自动重新部署）".into();
            rows.push(empty_row("简繁切换键", SIMP_PRESETS[st.simp].0, false));
            rows.push(empty_row("标点切换键", PUNCT_PRESETS[st.punct].0, false));
            rows.push(empty_row("全半角切换键", FULL_PRESETS[st.full].0, false));
        }
        3 => {
            head = "标点符号 · 拨杆立即生效".into();
        }
        4 => {
            // 候选页三个拨杆由 slint! 里的专属块渲染，行点击不参与
            let en = crate::global::feature_enabled(crate::global::FEATURE_ENGLISH_PRIORITY);
            let em = crate::global::feature_enabled(crate::global::FEATURE_EMOJI_CANDIDATES);
            let tp = crate::global::feature_enabled(crate::global::FEATURE_TYPO_CORRECTION);
            sui.set_english_priority(en);
            sui.set_emoji_candidates(em);
            sui.set_typo_correction(tp);
            head = "候选 · 英文/表情与快打拼写纠错开关，拨杆即时生效（不重部署）".into();
        }
        5 => {
            head = format!(
                "词库 · {} 个行业词库，点击可启用/停用",
                st.packs.iter().filter(|p| p.enabled).count()
            );
            for pack in &st.packs {
                let sub = format!(
                    "{} 条 · {:.0} KB · {}",
                    pack.entries,
                    pack.bytes as f64 / 1024.0,
                    if pack.enabled { "已启用" } else { "已停用" }
                );
                rows.push(empty_row(&pack.name, &sub, pack.enabled));
            }
            if let Some((n, bytes)) = st.phrase {
                rows.push(empty_row(
                    "custom_phrase.txt",
                    &format!("{} 条 · {:.0} KB · 自定义短语", n, bytes as f64 / 1024.0),
                    false,
                ));
            }
            if st.packs.is_empty() {
                rows.push(empty_row(
                    "（还没有行业词库）",
                    "把 .scel 放进用户目录后点「导入词库」",
                    false,
                ));
            }
        }
        6 => {
            head = "服务 · 进程运维、数据部署与目录诊断".into();
        }
        7 => {
            head = "同步 · 账号经命令行登录，本页管状态与开关".into();
        }
        _ => {
            head = "关于".into();
        }
    }
    sui.set_head_text(head.into());
    sui.set_page_rows(Rc::new(VecModel::from(rows)).into());
    sui.set_pack_count(st.packs.len() as i32);
    sui.set_font_size(st.font);
    sui.set_inline_preedit(st.inline);
    sui.set_ascii_punct(st.ascii_punct);
    sui.set_about_lines(st.about.clone().into());
    // 配色四项 + 色板 + 取色面板状态
    sui.set_color_vals(Rc::new(VecModel::from(
        st.colors.iter().map(|c| theme_color(c)).collect::<Vec<_>>(),
    ))
    .into());
    sui.set_color_labels(Rc::new(VecModel::from(
        COLOR_LABELS.iter().map(|s| SharedString::from(*s)).collect::<Vec<_>>(),
    ))
    .into());
    // —— HSV 取色器状态 ——
    // 色相条固定；SV 方块随色相整块重算（28×18 = 504 格，纯 CPU 计算可忽略）
    sui.set_sv_cols(SV_COLS as i32);
    sui.set_sv_rows(SV_ROWS as i32);
    sui.set_hue_bar(Rc::new(VecModel::from(hue_bar_colors())).into());
    // 指示圈位置由「目标项当前色」反解，不另存状态 —— 面板收起时不会残留脏值
    let t = st.picker_target.min(COLOR_KEYS.len() - 1);
    let is_transparent = st.colors[t] == TRANSPARENT_MARK;
    let (h, s, v) = if is_transparent {
        // 已是透明态：保留上次取色位置（用默认蓝定位），但显示为不填态
        (216.0, 88.7, 94.5)
    } else {
        hex_to_hsv(&st.colors[t])
    };
    sui.set_pick_h(h);
    sui.set_pick_s(s);
    sui.set_pick_v(v);
    sui.set_sv_grid(Rc::new(VecModel::from(sv_grid_colors(h))).into());
    sui.set_pick_preview(hsv_color(h, s / 100.0, v / 100.0));
    sui.set_pick_preview_hex(if is_transparent {
        TRANSPARENT_MARK.into()
    } else {
        hex_of(h, s, v).into()
    });
    sui.set_picker_is_transparent(is_transparent);
    sui.set_picker_open(st.picker_open);
    sui.set_picker_target(st.picker_target as i32);
    sui.set_picker_allow_transparent(COLOR_ALLOW_TRANSPARENT[t]);
    // 同步页六属性（timer 线程异步推进的值由主循环轮询单独刷新）
    sync_apply_status(sui, &st.sync);
}

/// 同步页状态卡 + 开关 + 详情行（六个 Slint 属性一次写全）
pub(super) fn sync_apply_status(sui: &SettingsWindow, st: &crate::sync::SyncStatus) {
    sui.set_sync_server(st.server_url.clone().into());
    sui.set_sync_account(st.username.clone().into());
    sui.set_sync_state(sync_state_label(st).into());
    sui.set_sync_detail(sync_detail_text(st).into());
    sui.set_sync_enabled(st.enabled);
    sui.set_sync_configured(st.configured);
}

/// 同步状态人话（`SyncStatus.state` 存的是机读标签）
pub(super) fn sync_state_label(st: &crate::sync::SyncStatus) -> String {
    match st.state.as_str() {
        "not_configured" => "未配置".into(),
        "idle" => "待同步".into(),
        "running" => "同步中…".into(),
        "ok" => "正常".into(),
        "error" => "失败".into(),
        "deferred" => "等待空闲".into(),
        "skipped" => "已跳过".into(),
        // 服务端把这台设备断开了（管理页「断开」）：令牌已清，重新登录即恢复
        "revoked" => "已被服务端断开".into(),
        other => other.into(),
    }
}

/// 同步页详情行：有错误时错误优先；否则设备号 + 上次同步 + 收发计数
pub(super) fn sync_detail_text(st: &crate::sync::SyncStatus) -> String {
    if let Some(e) = &st.last_error {
        return format!("上次错误：{e}");
    }
    let mut s = String::new();
    if !st.installation_id.is_empty() {
        s.push_str(&format!("设备 {}", st.installation_id));
    }
    if let Some(t) = st.last_sync_at {
        if !s.is_empty() {
            s.push_str(" · ");
        }
        s.push_str(&format!("上次同步 {}", fmt_elapsed(crate::sync::now_unix() - t)));
    }
    if st.last_downloaded > 0 || st.last_uploaded > 0 {
        if !s.is_empty() {
            s.push_str(" · ");
        }
        s.push_str(&format!(
            "下载 {} / 上传 {}",
            st.last_downloaded, st.last_uploaded
        ));
    }
    if s.is_empty() {
        s.push_str("尚未同步过");
    }
    s
}

/// 秒级间隔 → 「x 秒/分钟/小时/天前」（详情行用，精度到分足够）
pub(super) fn fmt_elapsed(secs: i64) -> String {
    let s = secs.max(0);
    if s < 60 {
        format!("{s} 秒前")
    } else if s < 3600 {
        format!("{} 分钟前", s / 60)
    } else if s < 86400 {
        format!("{} 小时前", s / 3600)
    } else {
        format!("{} 天前", s / 86400)
    }
}

pub(super) fn screen_size() -> (i32, i32) {
    #[cfg(target_os = "windows")]
    unsafe {
        (
            windows_sys::Win32::UI::WindowsAndMessaging::GetSystemMetrics(
                windows_sys::Win32::UI::WindowsAndMessaging::SM_CXSCREEN,
            ),
            windows_sys::Win32::UI::WindowsAndMessaging::GetSystemMetrics(
                windows_sys::Win32::UI::WindowsAndMessaging::SM_CYSCREEN,
            ),
        )
    }
    // macOS：走外壳问屏幕尺寸（AppKit 只能主线程调，而这里在 UI 线程）。
    // 拿不到时回落到1920x1080，行为与原先一致（原先是所有非 Win 平台都写死）。
    #[cfg(target_os = "macos")]
    {
        if let Some((w, h)) = mac_backend::screen_size() {
            return (w, h);
        }
        (1920, 1080)
    }
    #[cfg(target_os = "linux")]
    {
        // screen_px() 是设备像素；本函数与 macOS 同语义返回「点」，调用方
        // 再乘 ui_scale 得到设备尺寸（软键盘定位/截图覆盖窗都按这个约定）。
        if let Some((w, h)) = x11_backend::screen_px() {
            let s = ui_scale();
            return ((w as f32 / s).round() as i32, (h as f32 / s).round() as i32);
        }
        (1920, 1080)
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        (1920, 1080)
    }
}

/// 在资源管理器中打开目录（设置页「服务」页的目录按钮走这里）
pub fn open_in_explorer(p: &std::path::Path) {
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer").arg(p).spawn();
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = std::process::Command::new("xdg-open").arg(p).spawn();
    }
}

/// 递归复制目录（备份用户词典用）
pub(super) fn copy_dir(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for e in std::fs::read_dir(src)? {
        let e = e?;
        let ty = e.file_type()?;
        let target = dst.join(e.file_name());
        if ty.is_dir() {
            copy_dir(&e.path(), &target)?;
        } else {
            std::fs::copy(e.path(), target)?;
        }
    }
    Ok(())
}

