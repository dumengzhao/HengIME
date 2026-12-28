//! 有状态输入会话 `Session`：完整支持按键状态机（X11 keysym）、分页、选词学习、
//! 分段自动造词、中英混输、简繁转换、Emoji 滤镜、特殊翻译器（日期/计算器/金额/Unicode/V模式）与标点。

use std::sync::{Arc, RwLock};

use crate::aux::{to_full_shape, AuxAssets, Punctuator};
use crate::decoder::{decode_with_user, Candidate, CandidateKind, DecodeOptions};
use crate::dict::Dict;
use crate::fxhash::FxHashSet;
use crate::shuangpin::InputScheme;
use crate::syllable::{SyllableGraph, SyllabifyOptions, SyllableId};
use crate::userdb::UserDb;

// X11 keysym 常量（与 librime / heng-core 完全一致）
pub const XK_BACKSPACE: i32 = 0xff08;
pub const XK_TAB: i32 = 0xff09;
pub const XK_RETURN: i32 = 0xff0d;
pub const XK_ESCAPE: i32 = 0xff1b;
pub const XK_HOME: i32 = 0xff50;
pub const XK_LEFT: i32 = 0xff51;
pub const XK_UP: i32 = 0xff52;
pub const XK_RIGHT: i32 = 0xff53;
pub const XK_DOWN: i32 = 0xff54;
pub const XK_PAGE_UP: i32 = 0xff55;
pub const XK_PAGE_DOWN: i32 = 0xff56;
pub const XK_END: i32 = 0xff57;
pub const XK_DELETE: i32 = 0xffff;
pub const XK_SPACE: i32 = 0x0020;
pub const XK_KP_ENTER: i32 = 0xff8d;
pub const XK_KP_MULTIPLY: i32 = 0xffaa;
pub const XK_KP_ADD: i32 = 0xffab;
pub const XK_KP_SUBTRACT: i32 = 0xffad;
pub const XK_KP_DECIMAL: i32 = 0xffae;
pub const XK_KP_DIVIDE: i32 = 0xffaf;
pub const XK_KP_0: i32 = 0xffb0;
pub const XK_KP_9: i32 = 0xffb9;

pub const MOD_SHIFT: i32 = 1 << 0;
pub const MOD_CONTROL: i32 = 1 << 2;
pub const MOD_ALT: i32 = 1 << 3;
pub const MOD_SUPER: i32 = 1 << 26;
pub const MOD_RELEASE: i32 = 1 << 30;
const MOD_MASK: i32 = MOD_CONTROL | MOD_SHIFT | MOD_ALT | MOD_SUPER;

/// 快捷键生效时机（对齐 Rime `key_binder/bindings[].when`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyBindingWhen {
    Always,
    Composing,
    HasMenu,
    Paging,
}

/// 快捷键动作（对齐 Rime `key_binder/bindings` 的 `toggle` / `send`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyBindingAction {
    Toggle(String),
    SendKey(i32, i32),
}

/// 单条已解析的快捷键绑定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyBinding {
    pub when: KeyBindingWhen,
    pub keycode: i32,
    pub modifier: i32,
    pub action: KeyBindingAction,
}

impl KeyBinding {
    /// 从 Rime YAML `key_binder/bindings` 条目构造绑定。
    pub fn parse(
        when: &str,
        accept: &str,
        toggle: Option<&str>,
        send: Option<&str>,
    ) -> Option<Self> {
        let when = match when.trim() {
            "always" => KeyBindingWhen::Always,
            "composing" => KeyBindingWhen::Composing,
            "has_menu" => KeyBindingWhen::HasMenu,
            "paging" => KeyBindingWhen::Paging,
            _ => return None,
        };
        let (keycode, modifier) = parse_key_token(accept.trim());
        if keycode == 0 {
            return None;
        }
        let action = if let Some(opt) = toggle.filter(|s| !s.trim().is_empty()) {
            KeyBindingAction::Toggle(opt.trim().to_string())
        } else {
            let s = send.filter(|s| !s.trim().is_empty())?;
            let (sk, sm) = parse_key_token(s.trim());
            if sk == 0 {
                return None;
            }
            KeyBindingAction::SendKey(sk, sm)
        };
        Some(Self {
            when,
            keycode,
            modifier,
            action,
        })
    }

    #[inline]
    fn matches(&self, keycode: i32, modifier: i32) -> bool {
        let m = modifier & MOD_MASK;
        if m != self.modifier {
            return false;
        }
        keysym_equiv(self.keycode, keycode, (m & MOD_SHIFT) != 0)
    }
}

/// 会话级开关选项（完全对齐 `rime_ice.schema.yaml` switches 与衡设置功能位）。
#[derive(Debug, Clone)]
pub struct SessionOptions {
    pub ascii_mode: bool,
    pub ascii_punct: bool,
    pub full_shape: bool,
    pub traditionalization: bool,
    pub emoji: bool,
    pub english_priority: bool,
    pub scheme: InputScheme,
    pub page_size: usize,
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            ascii_mode: false,
            ascii_punct: false,
            full_shape: false,
            traditionalization: false,
            emoji: true,
            english_priority: true,
            scheme: InputScheme::Quanpin,
            page_size: 5,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SessionContext {
    pub confirmed_text: String,
    pub preedit: String,
    pub full_preedit: String,
    pub cursor_pos: usize,
    pub page_size: usize,
    pub page_no: usize,
    pub is_last_page: bool,
    pub highlighted: usize,
    /// 当前页候选切片
    pub page_candidates: Vec<Candidate>,
    /// 全部已解码候选
    pub candidates: Vec<Candidate>,
    pub commit_text_preview: Option<String>,
}

/// 单个已确认的分段选词记录（支持退格撤销 + 上屏时写入 UserDb 自动造词）。
#[derive(Debug, Clone)]
struct ConfirmedSegment {
    display_text: String,
    canonical_text: String,
    syls: Vec<SyllableId>,
    raw_bytes: usize,
}

/// 单个输入法编辑会话。
pub struct Session {
    dict: Arc<Dict>,
    userdb: Option<Arc<RwLock<UserDb>>>,
    aux: Arc<AuxAssets>,
    syllabify_opts: SyllabifyOptions,
    decode_opts: DecodeOptions,
    options: SessionOptions,
    key_bindings: Arc<Vec<KeyBinding>>,
    punctuator: Punctuator,
    raw_input: String,
    /// 光标在 `raw_input` 中的字节偏移（始终在 `confirmed_bytes..=raw_input.len()`）。
    caret_pos: usize,
    confirmed: Vec<ConfirmedSegment>,
    confirmed_bytes: usize,
    /// 上一次选词后新增输入的字符数（0 时按退格优先撤销上一段选词，对齐 Rime `express_editor`）
    typed_since_select: usize,
    /// 当前全量候选列表与预编辑串
    preedit: String,
    candidates: Vec<Candidate>,
    /// 当前页号（0-based）与页内高亮（0-based）
    page_no: usize,
    highlighted: usize,
    /// 待取走的上屏缓冲
    pending_commit: String,
}

impl Session {
    pub fn new(dict: Arc<Dict>) -> Self {
        Self::full(
            dict,
            None,
            Arc::new(AuxAssets::empty()),
            SyllabifyOptions::default(),
            DecodeOptions::default(),
            SessionOptions::default(),
        )
    }

    pub fn with_options(
        dict: Arc<Dict>,
        syllabify_opts: SyllabifyOptions,
        decode_opts: DecodeOptions,
    ) -> Self {
        Self::full(
            dict,
            None,
            Arc::new(AuxAssets::empty()),
            syllabify_opts,
            decode_opts,
            SessionOptions::default(),
        )
    }

    pub fn full(
        dict: Arc<Dict>,
        userdb: Option<Arc<RwLock<UserDb>>>,
        aux: Arc<AuxAssets>,
        syllabify_opts: SyllabifyOptions,
        decode_opts: DecodeOptions,
        options: SessionOptions,
    ) -> Self {
        Self::full_with_bindings(
            dict,
            userdb,
            aux,
            syllabify_opts,
            decode_opts,
            options,
            Arc::new(Vec::new()),
        )
    }

    pub fn full_with_bindings(
        dict: Arc<Dict>,
        userdb: Option<Arc<RwLock<UserDb>>>,
        aux: Arc<AuxAssets>,
        syllabify_opts: SyllabifyOptions,
        decode_opts: DecodeOptions,
        options: SessionOptions,
        key_bindings: Arc<Vec<KeyBinding>>,
    ) -> Self {
        Self {
            dict,
            userdb,
            aux,
            syllabify_opts,
            decode_opts,
            options,
            key_bindings,
            punctuator: Punctuator::default(),
            raw_input: String::new(),
            caret_pos: 0,
            confirmed: Vec::new(),
            confirmed_bytes: 0,
            typed_since_select: 0,
            preedit: String::new(),
            candidates: Vec::new(),
            page_no: 0,
            highlighted: 0,
            pending_commit: String::new(),
        }
    }

    pub fn set_scheme(&mut self, scheme: InputScheme) {
        if self.options.scheme != scheme {
            self.options.scheme = scheme;
            if self.is_composing() {
                self.recompute();
            }
        }
    }

    pub fn set_key_bindings(&mut self, bindings: Arc<Vec<KeyBinding>>) {
        self.key_bindings = bindings;
    }

    pub fn scheme(&self) -> InputScheme {
        self.options.scheme
    }

    pub fn enable_typo(&self) -> bool {
        self.syllabify_opts.enable_typo
    }

    pub fn set_enable_typo(&mut self, enable: bool) {
        if self.syllabify_opts.enable_typo != enable {
            self.syllabify_opts.enable_typo = enable;
            if self.is_composing() {
                self.recompute();
            }
        }
    }

    pub fn is_composing(&self) -> bool {
        !self.raw_input.is_empty()
    }

    pub fn raw_input(&self) -> &str {
        &self.raw_input
    }

    pub fn caret_pos(&self) -> usize {
        self.caret_pos
    }

    pub fn set_caret_pos(&mut self, pos: usize) {
        self.caret_pos = pos.clamp(self.confirmed_bytes, self.raw_input.len());
    }

    pub fn options(&self) -> &SessionOptions {
        &self.options
    }

    pub fn set_option(&mut self, name: &str, value: bool) {
        let mut need_recompute = false;
        match name {
            "ascii_mode" => {
                self.options.ascii_mode = value;
            }
            "ascii_punct" => self.options.ascii_punct = value,
            "full_shape" => self.options.full_shape = value,
            "traditionalization" => {
                if self.options.traditionalization != value {
                    self.options.traditionalization = value;
                    need_recompute = self.is_composing();
                }
            }
            "simplification" => {
                // rime_ice 体系简繁开关为 `traditionalization`（不设 `simplification`），
                // 保持与 librime 同口径避免覆盖简繁状态。
            }
            "emoji" | "heng/emoji_candidates" => {
                if self.options.emoji != value {
                    self.options.emoji = value;
                    need_recompute = self.is_composing();
                }
            }
            "english_priority" | "heng/english_priority"
                if self.options.english_priority != value =>
            {
                self.options.english_priority = value;
                need_recompute = self.is_composing();
            }
            _ => {}
        }
        if need_recompute {
            self.recompute();
        }
    }

    pub fn get_option(&self, name: &str) -> bool {
        match name {
            "ascii_mode" => self.options.ascii_mode,
            "ascii_punct" => self.options.ascii_punct,
            "full_shape" => self.options.full_shape,
            "traditionalization" => self.options.traditionalization,
            // 对齐 librime rime_ice：没有 simplification 开关，固定返回 false，
            // 避免 core::global::write_state 的 `traditionalization || simplification` 误判。
            "simplification" => false,
            "emoji" | "heng/emoji_candidates" => self.options.emoji,
            "english_priority" | "heng/english_priority" => self.options.english_priority,
            _ => false,
        }
    }

    /// 取走并清空待上屏文本。
    pub fn take_commit(&mut self) -> Option<String> {
        if self.pending_commit.is_empty() {
            None
        } else {
            Some(std::mem::take(&mut self.pending_commit))
        }
    }

    /// 追加单个字符并重算候选（保留兼容原简单 API）。
    pub fn push_char(&mut self, ch: char) -> bool {
        if !self.accepts_input_char(ch) {
            return false;
        }
        let pos = self.caret_pos.min(self.raw_input.len());
        self.raw_input.insert(pos, ch);
        self.caret_pos = pos + ch.len_utf8();
        if !self.confirmed.is_empty() {
            self.typed_since_select += 1;
        }
        self.page_no = 0;
        self.highlighted = 0;
        self.recompute();
        true
    }

    pub fn push_str(&mut self, s: &str) {
        for ch in s.chars() {
            let _ = self.push_char(ch);
        }
    }

    /// 判断在当前组合前缀下是否接受输入字符（支持全拼/双拼/大写英文/计算器/金额/Unicode/V模式）。
    fn accepts_input_char(&self, ch: char) -> bool {
        if ch.is_ascii_alphabetic() || ch == '\'' {
            return true;
        }
        // 微软/搜狗/紫光双拼用 `;` 作韵母 `ing`：仅当组合中且当前未分隔尾部段为奇数长度时吸收
        if ch == ';' && self.options.scheme.uses_semicolon() && self.is_composing() {
            let rem = &self.raw_input[self.confirmed_bytes..self.caret_pos.min(self.raw_input.len())];
            let tail = rem.rsplit('\'').next().unwrap_or("");
            if tail.len() % 2 == 1 {
                return true;
            }
        }
        if self.raw_input.starts_with("cC") {
            return ch.is_ascii_digit()
                || matches!(ch, '+' | '-' | '*' | '/' | '%' | '^' | '.' | '(' | ')');
        }
        if self.raw_input.starts_with('R') {
            return ch.is_ascii_digit() || ch == '.';
        }
        if self.raw_input.starts_with('U') {
            return ch.is_ascii_hexdigit();
        }
        if self.raw_input.starts_with('N') {
            return ch.is_ascii_digit() && self.raw_input.len() < 9;
        }
        if self.raw_input.starts_with('v') {
            return ch.is_ascii_alphanumeric();
        }
        false
    }

    /// 退格：刚完成分段选词且光标在末尾时优先撤销上一段选词，否则删除光标前一字节。
    pub fn backspace(&mut self) -> bool {
        if !self.is_composing() {
            return false;
        }
        if !self.confirmed.is_empty()
            && (self.caret_pos <= self.confirmed_bytes
                || (self.typed_since_select == 0 && self.caret_pos == self.raw_input.len()))
        {
            if let Some(seg) = self.confirmed.pop() {
                self.confirmed_bytes = self.confirmed_bytes.saturating_sub(seg.raw_bytes);
                self.caret_pos = self.raw_input.len();
            }
        } else if self.caret_pos > 0 {
            let pos = self.caret_pos - 1;
            self.raw_input.remove(pos);
            self.caret_pos = pos;
            self.typed_since_select = self.typed_since_select.saturating_sub(1);
        }
        self.page_no = 0;
        self.highlighted = 0;
        self.recompute();
        true
    }

    /// 处理单个 X11 keysym 按键事件，返回 `true` 表示已消费（不透传给宿主应用）。
    pub fn process_key(&mut self, keycode: i32, modifier: i32) -> bool {
        self.process_key_inner(keycode, modifier, true)
    }

    fn process_key_inner(&mut self, keycode: i32, modifier: i32, allow_bindings: bool) -> bool {
        // 忽略松键事件
        if (modifier & MOD_RELEASE) != 0 {
            return false;
        }

        // 0. 优先匹配已配置的 `key_binder/bindings`（简繁/标点/全半角切换 + Tab/小键盘编辑键）
        if allow_bindings && !self.key_bindings.is_empty() {
            let composing = self.is_composing();
            let has_menu = composing && !self.candidates.is_empty();
            let paging = composing && self.page_no > 0;
            let matched = self.key_bindings.iter().find(|b| {
                let when_ok = match b.when {
                    KeyBindingWhen::Always => true,
                    KeyBindingWhen::Composing => composing,
                    KeyBindingWhen::HasMenu => has_menu,
                    KeyBindingWhen::Paging => paging,
                };
                when_ok && b.matches(keycode, modifier)
            });
            if let Some(binding) = matched.cloned() {
                match binding.action {
                    KeyBindingAction::Toggle(opt) => {
                        let cur = self.get_option(&opt);
                        self.set_option(&opt, !cur);
                        return true;
                    }
                    KeyBindingAction::SendKey(sk, sm) => {
                        if sk == XK_LEFT && (sm & MOD_SHIFT) != 0 {
                            self.move_caret_syllable(false);
                            return true;
                        }
                        if sk == XK_RIGHT && (sm & MOD_SHIFT) != 0 {
                            self.move_caret_syllable(true);
                            return true;
                        }
                        return self.process_key_inner(sk, sm, false);
                    }
                }
            }
        }

        let has_ctrl = (modifier & MOD_CONTROL) != 0;
        let has_alt = (modifier & MOD_ALT) != 0;
        let has_super = (modifier & MOD_SUPER) != 0;

        // Alt / Super 快捷键直接透传
        if has_alt || has_super {
            return false;
        }

        // Ctrl 组合键：仅拦截组合中的 Ctrl+Return / Ctrl+Delete / Ctrl+BackSpace
        if has_ctrl {
            if !self.is_composing() {
                return false;
            }
            match keycode {
                XK_RETURN => {
                    let text = self.context().full_preedit;
                    self.clear();
                    self.pending_commit.push_str(&text);
                    return true;
                }
                XK_DELETE => {
                    let global_idx = self.current_global_index();
                    self.delete_candidate_global(global_idx);
                    return true;
                }
                XK_BACKSPACE => {
                    self.clear();
                    return true;
                }
                _ => return false,
            }
        }

        // 英文模式：非全角直接透传；全角则转换 ASCII 可见字符
        if self.options.ascii_mode {
            if self.options.full_shape && (0x20..=0x7e).contains(&keycode) {
                if let Some(ch) = char::from_u32(keycode as u32) {
                    self.pending_commit.push(to_full_shape(ch));
                    return true;
                }
            }
            return false;
        }

        // --- 正在组合态 ---
        if self.is_composing() {
            match keycode {
                XK_SPACE => {
                    let idx = self.current_global_index();
                    if let Some(commit) = self.select_candidate(idx) {
                        self.pending_commit.push_str(&commit);
                    }
                    return true;
                }
                XK_RETURN => {
                    let raw = self.raw_input.clone();
                    self.clear();
                    self.pending_commit.push_str(&raw);
                    return true;
                }
                XK_BACKSPACE => {
                    return self.backspace();
                }
                XK_ESCAPE => {
                    self.clear();
                    return true;
                }
                XK_PAGE_DOWN => {
                    self.change_page(false);
                    return true;
                }
                XK_PAGE_UP => {
                    self.change_page(true);
                    return true;
                }
                XK_DOWN => {
                    let g = self.current_global_index();
                    if g + 1 < self.candidates.len() {
                        self.highlight_global(g + 1);
                    }
                    return true;
                }
                XK_UP => {
                    let g = self.current_global_index();
                    if g > 0 {
                        self.highlight_global(g - 1);
                    }
                    return true;
                }
                XK_LEFT => {
                    if self.caret_pos > self.confirmed_bytes {
                        self.caret_pos -= 1;
                    }
                    return true;
                }
                XK_RIGHT => {
                    if self.caret_pos < self.raw_input.len() {
                        self.caret_pos += 1;
                    }
                    return true;
                }
                XK_HOME => {
                    self.caret_pos = self.confirmed_bytes;
                    return true;
                }
                XK_END => {
                    self.caret_pos = self.raw_input.len();
                    return true;
                }
                XK_DELETE => {
                    if self.caret_pos < self.raw_input.len() {
                        self.raw_input.remove(self.caret_pos);
                        self.recompute();
                    }
                    return true;
                }
                _ => {}
            }

            // 特殊计算器/金额/Unicode/公历转农历模式优先吸收数字与运算符
            if let Some(ch) = char::from_u32(keycode as u32) {
                if (self.raw_input.starts_with("cC")
                    || self.raw_input.starts_with('R')
                    || self.raw_input.starts_with('U')
                    || self.raw_input.starts_with('N'))
                    && self.accepts_input_char(ch)
                {
                    return self.push_char(ch);
                }
            }

            // 翻页键 `-` / `=` / `,` / `.`
            match keycode as u32 {
                0x2d | 0x2c => {
                    // `-` 或 `,`：若在首页且按 `,`，提交首候选+逗号；否则向前翻页
                    if keycode == b',' as i32 && self.page_no == 0 {
                        self.commit_highlighted_plus_punct(',');
                    } else {
                        self.change_page(true);
                    }
                    return true;
                }
                0x3d | 0x2e => {
                    if keycode == b'.' as i32 && self.is_last_page() && self.page_no == 0 {
                        self.commit_highlighted_plus_punct('.');
                    } else {
                        self.change_page(false);
                    }
                    return true;
                }
                _ => {}
            }

            // 数字选词 1..=9
            if (b'1' as i32..=b'9' as i32).contains(&keycode) {
                let page_idx = (keycode - b'1' as i32) as usize;
                let ps = self.options.page_size.max(1);
                if page_idx < ps && self.select_on_current_page(page_idx) {
                    return true;
                }
                return true;
            }

            // 常规可输入字符（字母、`'`）
            if let Some(ch) = char::from_u32(keycode as u32) {
                if self.accepts_input_char(ch) {
                    return self.push_char(ch);
                }
                // 标点：确认高亮候选并附带标点一起上屏
                if ch.is_ascii_punctuation() {
                    self.commit_highlighted_plus_punct(ch);
                    return true;
                }
            }
            return false;
        }

        // --- 空闲非组合态 ---
        if let Some(ch) = char::from_u32(keycode as u32) {
            if ch.is_ascii_alphabetic() {
                return self.push_char(ch);
            }
            if !self.options.ascii_punct {
                if let Some(mapped) = self.punctuator.map_zh(ch) {
                    self.pending_commit.push_str(mapped);
                    return true;
                }
            }
            if self.options.full_shape && (0x20..=0x7e).contains(&keycode) {
                self.pending_commit.push(to_full_shape(ch));
                return true;
            }
        }
        false
    }

    /// 模拟 Rime 格式按键序列（支持 `{space}`、`{Return}`、`{BackSpace}`、`{Escape}`、`{Page_Down}`、`{Page_Up}` 等）。
    pub fn simulate_key_sequence(&mut self, seq: &str) -> bool {
        let mut all_ok = true;
        let bytes = seq.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'{' {
                if let Some(rel_end) = seq[i + 1..].find('}') {
                    let token = &seq[i + 1..i + 1 + rel_end];
                    let (kc, md) = parse_key_token(token);
                    if kc != 0 {
                        if !self.process_key(kc, md) {
                            all_ok = false;
                        }
                    } else {
                        all_ok = false;
                    }
                    i += rel_end + 2;
                    continue;
                }
            }
            if let Some(ch) = seq[i..].chars().next() {
                if !self.process_key(ch as i32, 0) {
                    all_ok = false;
                }
                i += ch.len_utf8();
            } else {
                break;
            }
        }
        all_ok
    }

    fn commit_highlighted_plus_punct(&mut self, ch: char) {
        let idx = self.current_global_index();
        let mut text = if let Some(c) = self.select_candidate(idx) {
            c
        } else {
            let mut s: String = self
                .confirmed
                .iter()
                .map(|seg| seg.display_text.as_str())
                .collect();
            if let Some(cand) = self.candidates.get(idx) {
                s.push_str(&cand.text);
            } else {
                s.push_str(&self.raw_input[self.confirmed_bytes..]);
            }
            self.clear();
            s
        };
        if !self.options.ascii_punct {
            if let Some(mapped) = self.punctuator.map_zh(ch) {
                text.push_str(mapped);
            } else {
                text.push(ch);
            }
        } else if self.options.full_shape {
            text.push(to_full_shape(ch));
        } else {
            text.push(ch);
        }
        self.pending_commit.push_str(&text);
    }

    #[inline]
    fn current_global_index(&self) -> usize {
        self.page_no * self.options.page_size.max(1) + self.highlighted
    }

    pub fn is_last_page(&self) -> bool {
        let ps = self.options.page_size.max(1);
        (self.page_no + 1) * ps >= self.candidates.len()
    }

    pub fn change_page(&mut self, backward: bool) -> bool {
        let ps = self.options.page_size.max(1);
        if self.candidates.is_empty() {
            return false;
        }
        let max_page = (self.candidates.len() - 1) / ps;
        if backward {
            if self.page_no == 0 {
                return false;
            }
            self.page_no -= 1;
        } else {
            if self.page_no >= max_page {
                return false;
            }
            self.page_no += 1;
        }
        let page_len = self.current_page_len();
        if self.highlighted >= page_len {
            self.highlighted = page_len.saturating_sub(1);
        }
        true
    }

    fn current_page_len(&self) -> usize {
        let ps = self.options.page_size.max(1);
        let start = self.page_no * ps;
        self.candidates.len().saturating_sub(start).min(ps)
    }

    pub fn highlight_on_current_page(&mut self, idx: usize) -> bool {
        if idx < self.current_page_len() {
            self.highlighted = idx;
            true
        } else {
            false
        }
    }

    pub fn highlight_global(&mut self, global_idx: usize) -> bool {
        if global_idx >= self.candidates.len() {
            return false;
        }
        let ps = self.options.page_size.max(1);
        self.page_no = global_idx / ps;
        self.highlighted = global_idx % ps;
        true
    }

    /// 选中当前页第 `page_idx` 个候选（自动处理上屏缓冲写入）。
    pub fn select_on_current_page(&mut self, page_idx: usize) -> bool {
        let ps = self.options.page_size.max(1);
        let global_idx = self.page_no * ps + page_idx;
        if global_idx >= self.candidates.len() {
            return false;
        }
        if let Some(committed) = self.select_candidate(global_idx) {
            self.pending_commit.push_str(&committed);
        }
        true
    }

    /// 选中全局第 `idx` 个候选（0-based）。
    /// - 覆盖完剩余全部输入：写入 `UserDb`（含分段自动造词），清空会话并返回 `Some(commit)`；
    /// - 仅覆盖前缀：压入 `confirmed` 并重算剩余拼音候选，返回 `None`。
    pub fn select_candidate(&mut self, idx: usize) -> Option<String> {
        let cand = self.candidates.get(idx)?.clone();
        let rem_raw = &self.raw_input[self.confirmed_bytes..];
        let consumed = advance_raw_bytes(rem_raw, cand.consumed_bytes);
        self.confirmed.push(ConfirmedSegment {
            display_text: cand.text,
            canonical_text: cand.canonical_text,
            syls: cand.syls,
            raw_bytes: consumed,
        });
        self.confirmed_bytes = (self.confirmed_bytes + consumed).min(self.raw_input.len());

        while self.confirmed_bytes < self.raw_input.len()
            && self.raw_input.as_bytes()[self.confirmed_bytes] == b'\''
        {
            self.confirmed_bytes += 1;
        }

        if self.confirmed_bytes >= self.raw_input.len() {
            let committed: String = self
                .confirmed
                .iter()
                .map(|s| s.display_text.as_str())
                .collect();
            self.learn_confirmed_segments();
            self.clear();
            Some(committed)
        } else {
            self.caret_pos = self.raw_input.len();
            self.typed_since_select = 0;
            self.page_no = 0;
            self.highlighted = 0;
            self.recompute();
            None
        }
    }

    /// 立即提交当前组合串（优先上屏已确认 + 当前高亮候选，否则原样上屏）。
    pub fn commit_composition(&mut self) -> bool {
        if !self.is_composing() {
            return false;
        }
        let idx = self.current_global_index();
        if let Some(c) = self.select_candidate(idx) {
            self.pending_commit.push_str(&c);
            return true;
        }
        let mut s: String = self
            .confirmed
            .iter()
            .map(|seg| seg.display_text.as_str())
            .collect();
        s.push_str(&self.raw_input[self.confirmed_bytes..]);
        self.clear();
        self.pending_commit.push_str(&s);
        true
    }

    /// 删除/降权当前候选（`Ctrl+Delete`）。
    pub fn delete_candidate_global(&mut self, idx: usize) -> bool {
        let Some(cand) = self.candidates.get(idx).cloned() else {
            return false;
        };
        if cand.syls.is_empty() {
            return false;
        }
        if let Some(ref udb_lock) = self.userdb {
            if let Ok(mut udb) = udb_lock.write() {
                udb.delete_entry(&cand.syls, &cand.canonical_text);
            }
        }
        self.recompute();
        true
    }

    fn learn_confirmed_segments(&self) {
        let Some(ref udb_lock) = self.userdb else {
            return;
        };
        let segs: Vec<(Vec<SyllableId>, String)> = self
            .confirmed
            .iter()
            .filter(|s| !s.syls.is_empty() && !s.canonical_text.is_empty())
            .map(|s| (s.syls.clone(), s.canonical_text.clone()))
            .collect();
        if segs.is_empty() {
            return;
        }
        if let Ok(mut udb) = udb_lock.write() {
            udb.record_segments(&segs);
        }
    }

    pub fn clear(&mut self) {
        self.raw_input.clear();
        self.caret_pos = 0;
        self.confirmed.clear();
        self.confirmed_bytes = 0;
        self.typed_since_select = 0;
        self.preedit.clear();
        self.candidates.clear();
        self.page_no = 0;
        self.highlighted = 0;
    }

    /// 零拷贝只读访问器（供 `heng-core` 高频读取当前页/横条候选，避免每键反复 clone 全部 50 条候选）。
    #[inline]
    pub fn page_size(&self) -> usize {
        self.options.page_size.max(1)
    }

    #[inline]
    pub fn page_no(&self) -> usize {
        self.page_no
    }

    #[inline]
    pub fn highlighted(&self) -> usize {
        self.highlighted
            .min(self.current_page_len().saturating_sub(1))
    }

    #[inline]
    pub fn all_candidates(&self) -> &[Candidate] {
        &self.candidates
    }

    #[inline]
    pub fn page_candidates_slice(&self) -> &[Candidate] {
        let ps = self.page_size();
        let start = self.page_no * ps;
        let end = (start + ps).min(self.candidates.len());
        if start < self.candidates.len() {
            &self.candidates[start..end]
        } else {
            &[]
        }
    }

    pub fn full_preedit(&self) -> String {
        if self.confirmed.is_empty() {
            return self.preedit.clone();
        }
        let mut s: String = self
            .confirmed
            .iter()
            .map(|seg| seg.display_text.as_str())
            .collect();
        s.push_str(&self.preedit);
        s
    }

    pub fn commit_text_preview(&self) -> Option<String> {
        if !self.is_composing() {
            return None;
        }
        let mut prev: String = self
            .confirmed
            .iter()
            .map(|seg| seg.display_text.as_str())
            .collect();
        if let Some(hl) = self.page_candidates_slice().get(self.highlighted()) {
            prev.push_str(&hl.text);
        }
        (!prev.is_empty()).then_some(prev)
    }

    /// 获取当前组合上下文（含分页切片、高亮与上屏预览）。
    pub fn context(&self) -> SessionContext {
        let confirmed_text: String = self
            .confirmed
            .iter()
            .map(|s| s.display_text.as_str())
            .collect();
        let full_preedit = if confirmed_text.is_empty() {
            self.preedit.clone()
        } else if self.preedit.is_empty() {
            confirmed_text.clone()
        } else {
            format!("{confirmed_text}{}", self.preedit)
        };

        let ps = self.options.page_size.max(1);
        let start = self.page_no * ps;
        let end = (start + ps).min(self.candidates.len());
        let page_candidates = if start < self.candidates.len() {
            self.candidates[start..end].to_vec()
        } else {
            Vec::new()
        };

        let commit_text_preview = if !self.is_composing() {
            None
        } else {
            let mut prev = confirmed_text.clone();
            if let Some(hl) = page_candidates.get(self.highlighted) {
                prev.push_str(&hl.text);
            }
            (!prev.is_empty()).then_some(prev)
        };

        SessionContext {
            confirmed_text,
            preedit: self.preedit.clone(),
            full_preedit: full_preedit.clone(),
            cursor_pos: full_preedit.len(),
            page_size: ps,
            page_no: self.page_no,
            is_last_page: self.is_last_page(),
            highlighted: self.highlighted.min(page_candidates.len().saturating_sub(1)),
            page_candidates,
            candidates: self.candidates.clone(),
            commit_text_preview,
        }
    }

    fn recompute(&mut self) {
        if self.raw_input.is_empty() || self.confirmed_bytes >= self.raw_input.len() {
            self.preedit.clear();
            self.candidates.clear();
            self.page_no = 0;
            self.highlighted = 0;
            return;
        }
        let rem = &self.raw_input[self.confirmed_bytes..];

        // 0. 部件拆字反查：`uU<部件拼音>`（对齐雾凇 `radical_lookup` + 词典读音反查注释）
        if let Some(rad_code) = rem.strip_prefix("uU") {
            if rad_code.is_empty() || rad_code.bytes().all(|b| b.is_ascii_lowercase()) {
                self.preedit = if rad_code.is_empty() {
                    "uU".to_string()
                } else {
                    rad_code.to_string()
                };
                let mut cands = Vec::new();
                if rad_code.is_empty() {
                    cands.push(Candidate {
                        text: "部件拆字".to_string(),
                        canonical_text: "部件拆字".to_string(),
                        comment: Some("输入部件拼音，如 uUmumumu → 森".to_string()),
                        consumed_bytes: rem.len(),
                        syls: Vec::new(),
                        score: 0.0,
                        kind: CandidateKind::Auxiliary,
                    });
                } else {
                    for text in self.aux.lookup_radical(rad_code, 30) {
                        let comment = text
                            .chars()
                            .next()
                            .filter(|_| text.chars().count() == 1)
                            .map(|ch| self.dict.char_pinyins(ch))
                            .filter(|p| !p.is_empty())
                            .map(|p| p.join(" "));
                        cands.push(Candidate {
                            canonical_text: text.clone(),
                            text,
                            comment,
                            consumed_bytes: rem.len(),
                            syls: Vec::new(),
                            score: 0.0,
                            kind: CandidateKind::Auxiliary,
                        });
                    }
                    if cands.is_empty() {
                        cands.push(Candidate {
                            text: rem.to_string(),
                            canonical_text: rem.to_string(),
                            comment: Some("原样上屏".to_string()),
                            consumed_bytes: rem.len(),
                            syls: Vec::new(),
                            score: -100.0,
                            kind: CandidateKind::Auxiliary,
                        });
                    }
                }
                self.candidates = cands;
                self.clamp_pagination();
                return;
            }
        }

        // 1. 特殊翻译器（计算器/金额/Unicode/农历/V模式/日期/时间/UUID/自定义短语）
        let (exclusive, special_cands) = self.aux.translate_special(rem);
        if exclusive {
            self.preedit = rem.to_string();
            let mut cands: Vec<Candidate> = special_cands
                .into_iter()
                .map(|a| Candidate {
                    canonical_text: a.text.clone(),
                    text: a.text,
                    comment: a.comment,
                    consumed_bytes: rem.len(),
                    syls: Vec::new(),
                    score: 0.0,
                    kind: CandidateKind::Auxiliary,
                })
                .collect();
            if cands.is_empty() {
                cands.push(Candidate {
                    text: rem.to_string(),
                    canonical_text: rem.to_string(),
                    comment: Some("原样上屏".to_string()),
                    consumed_bytes: rem.len(),
                    syls: Vec::new(),
                    score: -100.0,
                    kind: CandidateKind::Auxiliary,
                });
            }
            self.candidates = cands;
            self.clamp_pagination();
            return;
        }

        // 2. 拼音主解码（融合静态 .hdict + 动态 UserDb；自动适配全拼或 7 种双拼方案）
        let graph = match self.options.scheme {
            InputScheme::Quanpin => SyllableGraph::build(rem, self.syllabify_opts),
            InputScheme::Shuangpin(sp) => SyllableGraph::build_shuangpin(rem, sp, self.syllabify_opts),
        };
        let decoded = match &self.userdb {
            Some(lock) => {
                let guard = lock.read().ok();
                decode_with_user(&self.dict, guard.as_deref(), &graph, self.decode_opts)
            }
            None => decode_with_user(&self.dict, None, &graph, self.decode_opts),
        };
        let pinyin_full_covered =
            decoded.interpreted_len == graph.len() && !decoded.candidates.is_empty();
        self.preedit = if decoded.preedit.is_empty() {
            rem.to_string()
        } else {
            decoded.preedit
        };

        let mut cands = decoded.candidates;

        // 3. 长词优先滤镜（对齐 rime_ice `long_word_filter`: count=2, idx=4）
        apply_long_word_filter(&mut cands, 2, 3);

        // 4. 合并非独占特殊候选（自定义短语 / 日期 / 时间 / 星期 / UUID）
        if !special_cands.is_empty() {
            let mut prefix: Vec<Candidate> = special_cands
                .into_iter()
                .map(|a| Candidate {
                    canonical_text: a.text.clone(),
                    text: a.text,
                    comment: a.comment,
                    consumed_bytes: rem.len(),
                    syls: Vec::new(),
                    score: 10.0,
                    kind: CandidateKind::Auxiliary,
                })
                .collect();
            prefix.extend(cands);
            cands = prefix;
        }

        // 5. 置顶候选项（pin_cand_filter，例如全拼 `d` → `的`）
        if self.options.scheme == InputScheme::Quanpin {
            if let Some(pins) = self.aux.pinned_cands.get(rem) {
                for (pin_pos, pin_word) in pins.iter().enumerate() {
                    if let Some(cur_pos) = cands.iter().position(|c| &c.text == pin_word) {
                        if cur_pos != pin_pos && pin_pos < cands.len() {
                            let item = cands.remove(cur_pos);
                            cands.insert(pin_pos, item);
                        }
                    }
                }
            }
        }

        // 6. 英文词库 + 中英混输（受设置页 `english_priority` 开关控制）
        if rem.bytes().all(|b| b.is_ascii_alphanumeric()) && rem.len() >= 2 {
            let en_hits = self.aux.english.query(rem, 6);
            if !en_hits.is_empty() {
                let lower = rem.to_ascii_lowercase();
                let has_upper = rem.bytes().any(|b| b.is_ascii_uppercase());
                let is_reduced = self.aux.english.is_reduced(&lower);

                // 判断拼音首候选是否覆盖完整输入且属于高置信度常用词：
                // - 完整全拼（无半拼/简拼）的高分词（如 `man`/`he`/`wo`），或
                // - 单条词典/用户高频整词（如 `bus`→`不是`、`nh`→`你好`）；
                // 避免把 `and`→`安地`、`cat`→`擦他` 这类纯 Viterbi 拼凑结果误判为强中文热词。
                let strong_zh_head = pinyin_full_covered
                    && cands.first().is_some_and(|c| {
                        let is_single_dict_entry =
                            matches!(c.kind, CandidateKind::FullWord | CandidateKind::SingleChar);
                        let strict_full_pinyin = graph.has_strict_full_path();
                        c.consumed_bytes == graph.len()
                            && c.score > -11.5
                            && (is_single_dict_entry || strict_full_pinyin)
                    });

                let mut insert_cursor = 0usize;
                for (text, is_exact, is_cn_en, _w) in en_hits {
                    if cands.iter().any(|c| c.text == text) {
                        continue;
                    }
                    let ec = Candidate {
                        canonical_text: text.clone(),
                        text,
                        comment: None,
                        consumed_bytes: rem.len(),
                        syls: Vec::new(),
                        score: -5.0,
                        kind: CandidateKind::Auxiliary,
                    };
                    if is_cn_en && is_exact {
                        let pos = insert_cursor.min(cands.len());
                        cands.insert(pos, ec);
                        insert_cursor += 1;
                    } else if is_exact {
                        if has_upper {
                            let pos = insert_cursor.min(cands.len());
                            cands.insert(pos, ec);
                            insert_cursor += 1;
                        } else if !self.options.english_priority {
                            // 用户关闭「英文词优先」：仅当拼音无法覆盖或作为次级候选展示，不抢中文首位
                            if !pinyin_full_covered {
                                let pos = insert_cursor.min(cands.len());
                                cands.insert(pos, ec);
                                insert_cursor += 1;
                            } else {
                                cands.push(ec);
                            }
                        } else if !strong_zh_head && !is_reduced {
                            let pos = insert_cursor.min(cands.len());
                            cands.insert(pos, ec);
                            insert_cursor += 1;
                        } else if self.options.scheme == InputScheme::Quanpin
                            && crate::syllable::lookup_syllable(&lower).is_some()
                        {
                            // 合法单音节全拼（如 `man` 满/慢、`can`、`fan`）且中文热词优先时，
                            // 英文排在高频常用单字之后，不把「慢」顶出前 3 位
                            let pos = (insert_cursor + 4).min(cands.len());
                            cands.insert(pos, ec);
                        } else {
                            // reduce_english 或中文热词优先时，放到第 2~3 位
                            let pos = (insert_cursor + 1).min(cands.len());
                            cands.insert(pos, ec);
                        }
                    } else if !pinyin_full_covered {
                        cands.push(ec);
                    }
                }
            }
        }

        // 7. 简繁转换（OpenCC 最大正向匹配，保留 `canonical_text` 供 UserDb 学习）
        if self.options.traditionalization {
            for c in &mut cands {
                if !c.text.is_ascii() {
                    c.text = self.aux.opencc.simp_to_trad(&c.canonical_text);
                }
            }
        }

        // 8. Emoji 滤镜（扫描前 4 个候选，命中则紧跟插入，最多插 2 个）
        if self.options.emoji && self.aux.opencc.emoji_count() > 0 {
            let mut inserted = 0usize;
            let mut i = 0usize;
            while i < cands.len() && i < 4 && inserted < 2 {
                let lookup_key = cands[i].canonical_text.clone();
                if let Some(emojis) = self.aux.opencc.lookup_emoji(&lookup_key) {
                    if let Some(em) = emojis.first() {
                        if !cands.iter().any(|c| &c.text == em) {
                            cands.insert(
                                i + 1,
                                Candidate {
                                    text: em.clone(),
                                    canonical_text: em.clone(),
                                    comment: None,
                                    consumed_bytes: cands[i].consumed_bytes,
                                    syls: Vec::new(),
                                    score: cands[i].score - 0.01,
                                    kind: CandidateKind::Auxiliary,
                                },
                            );
                            inserted += 1;
                            i += 1;
                        }
                    }
                }
                i += 1;
            }
        }

        // 9. 去重 + 兜底原样上屏
        let mut seen: FxHashSet<String> = FxHashSet::default();
        cands.retain(|c| seen.insert(c.text.clone()));
        if cands.is_empty() {
            cands.push(Candidate {
                text: rem.to_string(),
                canonical_text: rem.to_string(),
                comment: Some("原样上屏".to_string()),
                consumed_bytes: rem.len(),
                syls: Vec::new(),
                score: -100.0,
                kind: CandidateKind::Auxiliary,
            });
        }
        cands.truncate(self.decode_opts.max_candidates.max(10));

        self.candidates = cands;
        self.clamp_pagination();
    }

    fn move_caret_syllable(&mut self, forward: bool) {
        if !self.is_composing() {
            return;
        }
        // 按 preedit 的空格分节推算原始输入中的音节边界
        let mut boundaries = vec![self.confirmed_bytes];
        let mut cursor = self.confirmed_bytes;
        for part in self.preedit.split(' ') {
            if part.is_empty() {
                continue;
            }
            cursor = (cursor + part.len()).min(self.raw_input.len());
            while cursor < self.raw_input.len() && self.raw_input.as_bytes()[cursor] == b'\'' {
                cursor += 1;
            }
            if boundaries.last().copied() != Some(cursor) {
                boundaries.push(cursor);
            }
        }
        if boundaries.last().copied() != Some(self.raw_input.len()) {
            boundaries.push(self.raw_input.len());
        }
        if forward {
            if let Some(&next) = boundaries.iter().find(|&&b| b > self.caret_pos) {
                self.caret_pos = next;
            }
        } else if let Some(&prev) = boundaries.iter().rev().find(|&&b| b < self.caret_pos) {
            self.caret_pos = prev;
        }
    }

    fn clamp_pagination(&mut self) {
        let ps = self.options.page_size.max(1);
        if self.candidates.is_empty() {
            self.page_no = 0;
            self.highlighted = 0;
            return;
        }
        let max_page = (self.candidates.len() - 1) / ps;
        if self.page_no > max_page {
            self.page_no = max_page;
        }
        let plen = self.current_page_len();
        if self.highlighted >= plen {
            self.highlighted = plen.saturating_sub(1);
        }
    }
}

/// 长词优先滤镜（对齐 `rime_ice` `long_word_filter.lua`）：
/// 当首候选为单字时，把后面排在较靠后的多字满长词（最多 `count` 个）提前到 `insert_idx`（默认第 4 位）。
fn apply_long_word_filter(cands: &mut Vec<Candidate>, count: usize, insert_idx: usize) {
    if cands.len() <= insert_idx + 1 {
        return;
    }
    let first_is_single = cands[0].text.chars().count() == 1;
    if !first_is_single {
        return;
    }
    let first_consumed = cands[0].consumed_bytes;
    let mut promoted = Vec::with_capacity(count);
    let mut i = insert_idx;
    while i < cands.len() && promoted.len() < count {
        if cands[i].consumed_bytes == first_consumed && cands[i].text.chars().count() >= 2 {
            promoted.push(cands.remove(i));
        } else {
            i += 1;
        }
    }
    for (offset, item) in promoted.into_iter().enumerate() {
        let pos = (insert_idx + offset).min(cands.len());
        cands.insert(pos, item);
    }
}

fn advance_raw_bytes(rem_raw: &str, consumed_norm: usize) -> usize {
    let leading = rem_raw.bytes().take_while(|&b| b == b'\'').count();
    (leading + consumed_norm).min(rem_raw.len())
}

fn keysym_equiv(expected: i32, actual: i32, shifted: bool) -> bool {
    if expected == actual {
        return true;
    }
    if (0x20..=0x7e).contains(&expected) && (0x20..=0x7e).contains(&actual) {
        let a = expected as u8;
        let b = actual as u8;
        if a.eq_ignore_ascii_case(&b) {
            return true;
        }
        if shifted {
            let shifted_of = |c: u8| match c {
                b'1' => Some(b'!'),
                b'2' => Some(b'@'),
                b'3' => Some(b'#'),
                b'4' => Some(b'$'),
                b'5' => Some(b'%'),
                b'6' => Some(b'^'),
                b'7' => Some(b'&'),
                b'8' => Some(b'*'),
                b'9' => Some(b'('),
                b'0' => Some(b')'),
                b'-' => Some(b'_'),
                b'=' => Some(b'+'),
                b',' => Some(b'<'),
                b'.' => Some(b'>'),
                b'/' => Some(b'?'),
                b';' => Some(b':'),
                b'[' => Some(b'{'),
                b']' => Some(b'}'),
                _ => None,
            };
            if shifted_of(a) == Some(b) || shifted_of(b) == Some(a) {
                return true;
            }
        }
    }
    false
}

fn parse_key_token(token: &str) -> (i32, i32) {
    let mut modifier = 0i32;
    let mut key = token;
    while let Some((prefix, rest)) = key.split_once('+') {
        match prefix.to_ascii_lowercase().as_str() {
            "control" | "ctrl" => modifier |= MOD_CONTROL,
            "shift" => modifier |= MOD_SHIFT,
            "alt" => modifier |= MOD_ALT,
            "super" => modifier |= MOD_SUPER,
            _ => break,
        }
        key = rest;
    }
    let kc = match key.to_ascii_lowercase().as_str() {
        "space" => XK_SPACE,
        "return" | "enter" => XK_RETURN,
        "backspace" => XK_BACKSPACE,
        "escape" | "esc" => XK_ESCAPE,
        "tab" => XK_TAB,
        "page_down" | "pagedown" => XK_PAGE_DOWN,
        "page_up" | "pageup" => XK_PAGE_UP,
        "left" => XK_LEFT,
        "right" => XK_RIGHT,
        "up" => XK_UP,
        "down" => XK_DOWN,
        "home" => XK_HOME,
        "end" => XK_END,
        "delete" => XK_DELETE,
        "period" => b'.' as i32,
        "comma" => b',' as i32,
        "minus" => b'-' as i32,
        "equal" => b'=' as i32,
        "plus" => b'+' as i32,
        "asterisk" => b'*' as i32,
        "slash" => b'/' as i32,
        "bracketleft" => b'[' as i32,
        "bracketright" => b']' as i32,
        "semicolon" => b';' as i32,
        "kp_enter" => XK_KP_ENTER,
        "kp_decimal" => XK_KP_DECIMAL,
        "kp_multiply" => XK_KP_MULTIPLY,
        "kp_add" => XK_KP_ADD,
        "kp_subtract" => XK_KP_SUBTRACT,
        "kp_divide" => XK_KP_DIVIDE,
        "kp_0" => XK_KP_0,
        "kp_1" => XK_KP_0 + 1,
        "kp_2" => XK_KP_0 + 2,
        "kp_3" => XK_KP_0 + 3,
        "kp_4" => XK_KP_0 + 4,
        "kp_5" => XK_KP_0 + 5,
        "kp_6" => XK_KP_0 + 6,
        "kp_7" => XK_KP_0 + 7,
        "kp_8" => XK_KP_0 + 8,
        "kp_9" => XK_KP_9,
        other if other.len() == 1 => other.as_bytes()[0] as i32,
        _ => 0,
    };
    (kc, modifier)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::DictBuilder;
    use crate::syllable::lookup_syllable;

    fn test_dict() -> Arc<Dict> {
        let mut b = DictBuilder::new();
        let mut add = |py: &str, w: &str, wt: u32| {
            let syls: Vec<_> = py
                .split_whitespace()
                .map(|s| lookup_syllable(s).unwrap())
                .collect();
            b.add_entry(&syls, w, wt, 0);
        };
        add("wo", "我", 15_000_000);
        add("shi", "是", 20_000_000);
        add("wo shi", "我是", 500_000);
        add("ni", "你", 10_000_000);
        add("hao", "好", 8_000_000);
        add("ni hao", "你好", 332_885);
        add("nv hai", "女孩", 500_470);
        add("zhong guo", "中国", 1_500_000);
        add("heng", "衡", 400_000);
        add("shu ru fa", "输入法", 500_000);
        let (bytes, _) = b.build_bytes();
        Arc::new(Dict::from_bytes(bytes).unwrap())
    }

    #[test]
    fn session_supports_partial_selection_and_backspace_undo() {
        let dict = test_dict();
        let mut sess = Session::new(dict);

        sess.push_str("woshinihao");
        let ctx = sess.context();
        assert_eq!(ctx.candidates[0].text, "我是你好");

        let prefix_idx = ctx
            .candidates
            .iter()
            .position(|c| c.text == "我是")
            .expect("prefix candidate '我是' should exist");
        assert_eq!(sess.select_candidate(prefix_idx), None);

        let ctx2 = sess.context();
        assert_eq!(ctx2.confirmed_text, "我是");
        assert_eq!(ctx2.preedit, "ni hao");
        assert_eq!(ctx2.candidates[0].text, "你好");

        assert!(sess.backspace());
        assert_eq!(sess.context().confirmed_text, "");
        assert_eq!(sess.context().preedit, "wo shi ni hao");

        let p2 = sess
            .context()
            .candidates
            .iter()
            .position(|c| c.text == "我是")
            .unwrap();
        assert_eq!(sess.select_candidate(p2), None);
        assert_eq!(sess.select_candidate(0), Some("我是你好".to_string()));
        assert!(!sess.is_composing());
    }

    #[test]
    fn session_learns_userdb_and_supports_aux_translators_and_traditional() {
        let dict = test_dict();
        let udb = Arc::new(RwLock::new(UserDb::new_memory()));
        let mut aux = AuxAssets::empty();
        aux.english.push_test_entry("hello", "hello", 25_000, false);
        aux.english.push_test_entry("txu", "T恤", 80_000, true);
        let aux = Arc::new(aux);

        let mut sess = Session::full(
            dict,
            Some(udb),
            aux,
            SyllabifyOptions::default(),
            DecodeOptions::default(),
            SessionOptions::default(),
        );

        // 1. 模拟按键上屏「你好」后，简拼 nh 立即顶到 #1
        assert!(sess.simulate_key_sequence("nihao{space}"));
        assert_eq!(sess.take_commit().as_deref(), Some("你好"));
        sess.push_str("nh");
        assert_eq!(sess.context().candidates[0].text, "你好");
        sess.clear();

        // 2. 中英混输与英文自动大写
        sess.push_str("txu");
        assert_eq!(sess.context().candidates[0].text, "T恤");
        sess.clear();

        sess.push_str("Hello");
        assert_eq!(sess.context().candidates[0].text, "Hello");
        sess.clear();

        // 3. 计算器 / 金额大写 / Unicode / 日期
        sess.push_str("cC(2+3)*4");
        assert_eq!(sess.context().candidates[0].text, "20");
        sess.clear();

        sess.push_str("R100");
        assert_eq!(sess.context().candidates[0].text, "壹佰元整");
        sess.clear();

        sess.push_str("U4e2d");
        assert_eq!(sess.context().candidates[0].text, "中");
        sess.clear();

        // 4. 简繁切换
        sess.set_option("traditionalization", true);
        sess.push_str("zhongguo");
        assert_eq!(sess.context().candidates[0].text, "中國");
        sess.clear();

        // 5. 中文标点与智能成对引号
        assert!(sess.process_key(',' as i32, 0));
        assert_eq!(sess.take_commit().as_deref(), Some("，"));
        assert!(sess.process_key('"' as i32, 0));
        assert_eq!(sess.take_commit().as_deref(), Some("“"));
        assert!(sess.process_key('"' as i32, 0));
        assert_eq!(sess.take_commit().as_deref(), Some("”"));
    }

    #[test]
    fn shuangpin_key_bindings_and_english_priority_toggle() {
        use crate::shuangpin::ShuangpinScheme;

        let mut b = DictBuilder::new();
        let mut add = |py: &str, w: &str, wt: u32| {
            let syls: Vec<_> = py
                .split_whitespace()
                .map(|s| lookup_syllable(s).unwrap())
                .collect();
            b.add_entry(&syls, w, wt, 0);
        };
        add("ni", "你", 10_000_000);
        add("hao", "好", 8_000_000);
        add("ni hao", "你好", 500_000);
        add("zhong guo", "中国", 1_500_000);
        add("ming", "明", 5_000_000);
        add("tian", "天", 5_000_000);
        add("ming tian", "明天", 800_000);
        add("wo", "我", 15_000_000);
        add("he", "和", 2_000_000);
        add("an", "安", 500_000);
        add("di", "地", 1_000_000);
        let (bytes, _) = b.build_bytes();
        let dict = Arc::new(Dict::from_bytes(bytes).unwrap());

        let mut aux = AuxAssets::empty();
        aux.english.push_test_entry("and", "and", 50_000, false);
        let aux = Arc::new(aux);

        let bindings = Arc::new(vec![
            KeyBinding::parse("always", "Control+Shift+4", Some("traditionalization"), None)
                .unwrap(),
            KeyBinding::parse("always", "Control+period", Some("ascii_punct"), None).unwrap(),
            KeyBinding::parse("always", "Shift+space", Some("full_shape"), None).unwrap(),
            KeyBinding::parse("composing", "KP_1", None, Some("1")).unwrap(),
        ]);

        let mut sess = Session::full_with_bindings(
            dict,
            None,
            aux,
            SyllabifyOptions::default(),
            DecodeOptions::default(),
            SessionOptions::default(),
            bindings,
        );

        // 1. 快捷键切换简繁（Control+Shift+4，含 Shift 后的 '$' keysym）
        assert!(!sess.get_option("traditionalization"));
        assert!(sess.process_key(b'$' as i32, MOD_CONTROL | MOD_SHIFT));
        assert!(sess.get_option("traditionalization"));
        assert!(sess.process_key(b'4' as i32, MOD_CONTROL | MOD_SHIFT));
        assert!(!sess.get_option("traditionalization"));

        // 标点与全半角快捷键
        assert!(sess.process_key(b'.' as i32, MOD_CONTROL));
        assert!(sess.get_option("ascii_punct"));
        assert!(sess.process_key(b'.' as i32, MOD_CONTROL));
        assert!(!sess.get_option("ascii_punct"));
        assert!(sess.process_key(XK_SPACE, MOD_SHIFT));
        assert!(sess.get_option("full_shape"));
        assert!(sess.process_key(XK_SPACE, MOD_SHIFT));
        assert!(!sess.get_option("full_shape"));

        // 2. 小鹤双拼：nihc -> 你好，vsgo -> 中国，KP_1 选词上屏
        sess.set_scheme(InputScheme::Shuangpin(ShuangpinScheme::Flypy));
        assert!(sess.simulate_key_sequence("nihc"));
        assert_eq!(sess.context().candidates[0].text, "你好");
        assert!(sess.process_key(XK_KP_0 + 1, 0));
        assert_eq!(sess.take_commit().as_deref(), Some("你好"));

        assert!(sess.simulate_key_sequence("vsgo"));
        assert_eq!(sess.context().candidates[0].text, "中国");
        sess.clear();

        // 3. 微软双拼：`m;` = ming，`m;tm` = 明天，偶数位后再按 `;` 输出中文分号
        sess.set_scheme(InputScheme::Shuangpin(ShuangpinScheme::Mspy));
        assert!(sess.simulate_key_sequence("m;tm"));
        assert_eq!(sess.context().candidates[0].text, "明天");
        assert!(sess.process_key(b';' as i32, 0));
        assert_eq!(sess.take_commit().as_deref(), Some("明天；"));

        // 4. 关闭「英文词优先」开关：英文不再顶到中文前面
        sess.set_scheme(InputScheme::Quanpin);
        sess.set_option("english_priority", true);
        sess.push_str("and");
        assert_eq!(sess.context().candidates[0].text, "and");
        sess.set_option("english_priority", false);
        assert_ne!(sess.context().candidates[0].text, "and");
    }

    #[test]
    fn lunar_radical_bigram_and_typo_correction_end_to_end() {
        let mut b = DictBuilder::new();
        let mut add = |py: &str, w: &str, wt: u32| {
            let syls: Vec<_> = py
                .split_whitespace()
                .map(|s| lookup_syllable(s).unwrap())
                .collect();
            b.add_entry(&syls, w, wt, 0);
        };
        add("wo", "我", 15_000_000);
        add("zen", "怎", 3_000_000);
        add("me", "么", 8_000_000);
        add("zen me", "怎么", 2_000_000);
        add("sen", "森", 500_000);
        add("gan jue", "感觉", 500_000);
        add("you dian", "有点", 500_000);
        add("gan jue you dian", "感觉有点", 14_000);
        add("man", "满", 1_200_000);
        add("man", "慢", 800_000);
        add("you dian man", "有点慢", 6_500);
        let (bytes, stats) = b.build_bytes();
        assert!(stats.bigram_count > 0, "static bigrams should be extracted");
        let dict = Arc::new(Dict::from_bytes(bytes).unwrap());
        assert!(dict.static_bigram_bonus("有点", "慢") > 0.0);
        assert_eq!(dict.char_pinyins('森'), vec!["sen"]);

        let mut aux = AuxAssets::empty();
        aux.set_test_radicals(vec![("mumumu", "森", 3000)]);
        let aux = Arc::new(aux);

        let mut sess = Session::full(
            dict,
            None,
            aux,
            SyllabifyOptions::default(),
            DecodeOptions::default(),
            SessionOptions::default(),
        );

        // 1. 农历触发与指定日期转换
        assert!(sess.simulate_key_sequence("N20260217"));
        let ctx = sess.context();
        assert_eq!(ctx.candidates[0].text, "丙午马年正月初一");
        assert_eq!(ctx.candidates[0].comment.as_deref(), Some("星期二"));
        sess.clear();

        assert!(sess.simulate_key_sequence("N2026"));
        assert_eq!(sess.context().candidates[0].text, "输入完整的日期");
        sess.clear();

        assert!(sess.simulate_key_sequence("lunar"));
        assert!(sess.context().candidates[0].text.contains('年'));
        sess.clear();

        // 2. uU 部件拆字反查（带词典读音注释）
        assert!(sess.simulate_key_sequence("uUmumumu"));
        let uctx = sess.context();
        assert_eq!(uctx.candidates[0].text, "森");
        assert_eq!(uctx.candidates[0].comment.as_deref(), Some("sen"));
        sess.clear();

        // 3. 静态 Bigram 消歧：感觉有点慢 胜过 感觉有点满
        assert!(sess.simulate_key_sequence("ganjueyoudianman"));
        assert_eq!(sess.context().candidates[0].text, "感觉有点慢");
        sess.clear();

        // 4. 动态开启快打邻键纠错：wozneme -> 我怎么
        sess.set_enable_typo(true);
        assert!(sess.simulate_key_sequence("wozneme"));
        assert_eq!(sess.context().candidates[0].text, "我怎么");
    }
}
