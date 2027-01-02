//! 有状态输入会话 `Session`：完整支持按键状态机（X11 keysym）、分页、选词学习、
//! 分段自动造词、中英混输、简繁转换、Emoji 滤镜、特殊翻译器（日期/计算器/金额/Unicode/V模式）与标点。

use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use crate::aux_assets::{to_full_shape, AuxAssets, Punctuator};
use crate::decoder::{decode_in_context, Candidate, CandidateKind, DecodeOptions};
use crate::dict::Dict;
use crate::fxhash::FxHashSet;
use crate::shuangpin::InputScheme;
use crate::syllable::{SyllabifyOptions, SyllableGraph, SyllableId};
use crate::userdb::{LastSelection, UserDb};

const CONTEXT_TIMEOUT: Duration = Duration::from_secs(30);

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
pub const XK_SHIFT_L: i32 = 0xffe1;
pub const XK_SHIFT_R: i32 = 0xffe2;
pub const XK_CONTROL_L: i32 = 0xffe3;
pub const XK_CONTROL_R: i32 = 0xffe4;
pub const XK_CAPS_LOCK: i32 = 0xffe5;

pub const MOD_SHIFT: i32 = 1 << 0;
pub const MOD_LOCK: i32 = 1 << 1;
pub const MOD_CONTROL: i32 = 1 << 2;
pub const MOD_ALT: i32 = 1 << 3;
pub const MOD_SUPER: i32 = 1 << 26;
pub const MOD_RELEASE: i32 = 1 << 30;
const MOD_MASK: i32 = MOD_CONTROL | MOD_SHIFT | MOD_ALT | MOD_SUPER;

/// `ascii_composer/switch_key` 切换行为（完全对齐 librime `AsciiComposer`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AsciiSwitchStyle {
    Noop,
    Clear,
    CommitCode,
    CommitText,
    InlineAscii,
    SetAsciiMode,
    UnsetAsciiMode,
}

impl AsciiSwitchStyle {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "noop" => Some(Self::Noop),
            "clear" => Some(Self::Clear),
            "commit_code" => Some(Self::CommitCode),
            "commit_text" => Some(Self::CommitText),
            "inline_ascii" => Some(Self::InlineAscii),
            "set_ascii_mode" => Some(Self::SetAsciiMode),
            "unset_ascii_mode" => Some(Self::UnsetAsciiMode),
            _ => None,
        }
    }
}

/// 中西文切换与 Caps Lock 配置（对齐 `default.yaml` 的 `ascii_composer` 段）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AsciiComposerConfig {
    pub good_old_caps_lock: bool,
    pub switch_key: Vec<(i32, AsciiSwitchStyle)>,
}

impl Default for AsciiComposerConfig {
    fn default() -> Self {
        Self {
            good_old_caps_lock: true,
            switch_key: vec![
                (XK_CAPS_LOCK, AsciiSwitchStyle::Clear),
                (XK_SHIFT_L, AsciiSwitchStyle::CommitCode),
                (XK_SHIFT_R, AsciiSwitchStyle::Noop),
                (XK_CONTROL_L, AsciiSwitchStyle::Noop),
                (XK_CONTROL_R, AsciiSwitchStyle::Noop),
            ],
        }
    }
}

impl AsciiComposerConfig {
    pub fn style_for(&self, keycode: i32) -> AsciiSwitchStyle {
        self.switch_key
            .iter()
            .rev()
            .find(|(k, _)| *k == keycode)
            .map(|(_, s)| *s)
            .unwrap_or(AsciiSwitchStyle::Noop)
    }

    pub fn parse_key_name(name: &str) -> Option<i32> {
        match name.trim() {
            "Shift_L" => Some(XK_SHIFT_L),
            "Shift_R" => Some(XK_SHIFT_R),
            "Control_L" => Some(XK_CONTROL_L),
            "Control_R" => Some(XK_CONTROL_R),
            "Caps_Lock" => Some(XK_CAPS_LOCK),
            _ => None,
        }
    }
}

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
    scheme: InputScheme,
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
    ascii_composer: Arc<AsciiComposerConfig>,
    pending_switch_key: Option<i32>,
    caps_entered_ascii: bool,
    inline_ascii: bool,
    punctuator: Punctuator,
    raw_input: String,
    /// 光标在 `raw_input` 中的字节偏移（始终在 `confirmed_bytes..=raw_input.len()`）。
    caret_pos: usize,
    confirmed: Vec<ConfirmedSegment>,
    /// 仅限本会话连续上屏的最后一个词。空闲联想不占用组词候选、预编辑或选词键。
    previous_word: String,
    penultimate_word: String,
    previous_at: Option<Instant>,
    predictions: Vec<LastSelection>,
    confirmed_bytes: usize,
    /// 上一次选词后新增输入的字符数（0 时按退格优先撤销上一段选词，对齐 Rime `express_editor`）
    typed_since_select: usize,
    /// 当前全量候选列表与预编辑串
    preedit: String,
    candidates: Vec<Candidate>,
    /// T9 九键左侧拼音筛选栏候选音节（非 T9 方案恒为空）
    t9_syllables: Vec<String>,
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
        Self::full_with_config(
            dict,
            userdb,
            aux,
            syllabify_opts,
            decode_opts,
            options,
            key_bindings,
            Arc::new(AsciiComposerConfig::default()),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn full_with_config(
        dict: Arc<Dict>,
        userdb: Option<Arc<RwLock<UserDb>>>,
        aux: Arc<AuxAssets>,
        syllabify_opts: SyllabifyOptions,
        decode_opts: DecodeOptions,
        options: SessionOptions,
        key_bindings: Arc<Vec<KeyBinding>>,
        ascii_composer: Arc<AsciiComposerConfig>,
    ) -> Self {
        Self {
            dict,
            userdb,
            aux,
            syllabify_opts,
            decode_opts,
            options,
            key_bindings,
            ascii_composer,
            pending_switch_key: None,
            caps_entered_ascii: false,
            inline_ascii: false,
            punctuator: Punctuator::default(),
            raw_input: String::new(),
            caret_pos: 0,
            confirmed: Vec::new(),
            previous_word: String::new(),
            penultimate_word: String::new(),
            previous_at: None,
            predictions: Vec::new(),
            confirmed_bytes: 0,
            typed_since_select: 0,
            preedit: String::new(),
            candidates: Vec::new(),
            t9_syllables: Vec::new(),
            page_no: 0,
            highlighted: 0,
            pending_commit: String::new(),
        }
    }

    pub fn set_scheme(&mut self, scheme: InputScheme) {
        if self.options.scheme != scheme {
            self.reset_context();
            self.options.scheme = scheme;
            if self.is_composing() {
                self.recompute();
            }
        }
    }

    pub fn set_key_bindings(&mut self, bindings: Arc<Vec<KeyBinding>>) {
        self.key_bindings = bindings;
    }

    pub fn set_ascii_composer(&mut self, cfg: Arc<AsciiComposerConfig>) {
        self.ascii_composer = cfg;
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

    pub fn fuzzy(&self) -> crate::syllable::FuzzyConfig {
        self.syllabify_opts.fuzzy
    }

    pub fn set_fuzzy(&mut self, fuzzy: crate::syllable::FuzzyConfig) {
        if self.syllabify_opts.fuzzy != fuzzy {
            self.syllabify_opts.fuzzy = fuzzy;
            if self.is_composing() {
                self.recompute();
            }
        }
    }

    pub fn set_page_size(&mut self, page_size: usize) {
        let ps = page_size.clamp(1, 10);
        if self.options.page_size != ps {
            self.options.page_size = ps;
            let total_pages = self.candidates.len().div_ceil(ps).max(1);
            if self.page_no >= total_pages {
                self.page_no = total_pages - 1;
            }
            let page_len = self.page_candidates_slice().len();
            if page_len == 0 {
                self.highlighted = 0;
            } else if self.highlighted >= page_len {
                self.highlighted = page_len - 1;
            }
        }
    }

    pub fn set_aux(&mut self, aux: Arc<AuxAssets>) {
        self.aux = aux;
        if self.is_composing() {
            self.recompute();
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
                if self.options.ascii_mode != value {
                    self.reset_context();
                }
                self.options.ascii_mode = value;
                if !value {
                    self.caps_entered_ascii = false;
                }
                self.inline_ascii = false;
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
        if !self.is_composing() {
            self.expire_context();
        }
        let pos = self.caret_pos.min(self.raw_input.len());
        self.predictions.clear();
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

    /// 判断在当前组合前缀下是否接受输入字符（支持全拼/双拼/中文九键 T9/大写英文/计算器/金额/Unicode/V模式）。
    fn accepts_input_char(&self, ch: char) -> bool {
        if ch.is_ascii_alphabetic() || ch == '\'' {
            return true;
        }
        if self.options.scheme == InputScheme::T9 && matches!(ch, '2'..='9') {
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
            self.reset_context();
            return false;
        }
        let mut t9_prev_preedit: Option<(String, char)> = None;
        if !self.confirmed.is_empty()
            && (self.caret_pos <= self.confirmed_bytes
                || (self.typed_since_select == 0 && self.caret_pos == self.raw_input.len()))
        {
            if let Some(seg) = self.confirmed.pop() {
                self.confirmed_bytes = self.confirmed_bytes.saturating_sub(seg.raw_bytes);
                self.caret_pos = self.raw_input.len();
            }
        } else if self.caret_pos > 0 {
            // T9 模式下若退格紧邻左侧栏锁定的 `<letters>'`，先解锁还原为对应 T9 数字串
            if self.options.scheme == InputScheme::T9
                && self.caret_pos > self.confirmed_bytes
                && self.raw_input.as_bytes()[self.caret_pos - 1] == b'\''
            {
                let mut start = self.caret_pos - 1;
                while start > self.confirmed_bytes
                    && self.raw_input.as_bytes()[start - 1].is_ascii_alphabetic()
                {
                    start -= 1;
                }
                if start < self.caret_pos - 1 {
                    let digits = crate::t9::syllable_to_t9(&self.raw_input[start..self.caret_pos - 1]);
                    self.raw_input.replace_range(start..self.caret_pos, &digits);
                    self.caret_pos = start + digits.len();
                    self.page_no = 0;
                    self.highlighted = 0;
                    self.recompute();
                    return true;
                }
            }
            let pos = self.caret_pos - 1;
            let at_end = self.caret_pos == self.raw_input.len();
            let removed = self.raw_input.remove(pos);
            if self.options.scheme == InputScheme::T9 && at_end && !self.preedit.is_empty() {
                t9_prev_preedit = Some((self.preedit.clone(), removed));
            }
            self.caret_pos = pos;
            self.typed_since_select = self.typed_since_select.saturating_sub(1);
        }
        self.page_no = 0;
        self.highlighted = 0;
        self.recompute();

        if !self.is_composing() {
            self.reset_context();
        }

        // T9 退格稳定性：删除末尾数字时，若将退格前的预编辑串精确删去末尾 1 个字母后
        // 仍与剩余 T9 数字串逐位对应，则保留该逐字缩短的拼音展示，避免退格时前面的字母来回跳变。
        if let Some((prev, removed)) = t9_prev_preedit {
            if !self.raw_input.is_empty() && self.confirmed_bytes < self.raw_input.len() {
                let candidate_preedit = if removed == '\'' {
                    prev.trim_end().to_string()
                } else {
                    trim_last_non_space_char(&prev)
                };
                if !candidate_preedit.is_empty()
                    && t9_preedit_matches_raw(&candidate_preedit, &self.raw_input[self.confirmed_bytes..])
                {
                    self.preedit = candidate_preedit;
                }
            }
        }
        true
    }

    fn apply_composition_action(&mut self, style: AsciiSwitchStyle) {
        if !self.is_composing() {
            return;
        }
        match style {
            AsciiSwitchStyle::Clear => self.clear(),
            AsciiSwitchStyle::CommitCode => {
                let raw = self.raw_input.clone();
                self.clear();
                self.pending_commit.push_str(&raw);
            }
            AsciiSwitchStyle::CommitText => {
                let _ = self.commit_composition();
            }
            _ => {}
        }
    }

    fn apply_ascii_switch(&mut self, style: AsciiSwitchStyle) -> bool {
        match style {
            AsciiSwitchStyle::Noop => false,
            AsciiSwitchStyle::SetAsciiMode => {
                self.apply_composition_action(AsciiSwitchStyle::CommitCode);
                self.options.ascii_mode = true;
                self.caps_entered_ascii = false;
                self.inline_ascii = false;
                true
            }
            AsciiSwitchStyle::UnsetAsciiMode => {
                self.options.ascii_mode = false;
                self.caps_entered_ascii = false;
                self.inline_ascii = false;
                true
            }
            AsciiSwitchStyle::InlineAscii => {
                if self.is_composing() && !self.options.ascii_mode {
                    self.inline_ascii = !self.inline_ascii;
                    self.recompute();
                } else {
                    self.options.ascii_mode = !self.options.ascii_mode;
                    self.caps_entered_ascii = false;
                    self.inline_ascii = false;
                }
                true
            }
            AsciiSwitchStyle::Clear
            | AsciiSwitchStyle::CommitCode
            | AsciiSwitchStyle::CommitText => {
                self.apply_composition_action(style);
                self.options.ascii_mode = !self.options.ascii_mode;
                self.caps_entered_ascii = false;
                self.inline_ascii = false;
                true
            }
        }
    }

    /// 处理 `ascii_composer` 修饰键（Left/Right Shift、Control、Caps Lock），返回 `Some(handled)`
    /// 表示该事件已由 `ascii_composer` 终结处理；`None` 表示继续走常规按键链路。
    fn process_ascii_composer(&mut self, keycode: i32, modifier: i32) -> Option<bool> {
        let is_release = (modifier & MOD_RELEASE) != 0;

        // 1. Caps Lock 键（macOS Squirrel 在状态翻转前发送 XK_CAPS_LOCK）
        if keycode == XK_CAPS_LOCK {
            self.pending_switch_key = None;
            if is_release {
                return Some(false);
            }
            let style = self.ascii_composer.style_for(XK_CAPS_LOCK);
            if self.ascii_composer.good_old_caps_lock {
                let caps_was_on = (modifier & MOD_LOCK) != 0;
                if !caps_was_on {
                    // 刚开启 Caps Lock：清理/提交当前组词；若配置非 noop 则联动进入 ascii_mode
                    if style != AsciiSwitchStyle::Noop {
                        self.apply_composition_action(style);
                        if !self.options.ascii_mode {
                            self.options.ascii_mode = true;
                            self.caps_entered_ascii = true;
                        }
                    } else if self.is_composing() {
                        self.clear();
                    }
                } else {
                    // 关闭 Caps Lock：仅当本轮是由 Caps Lock 自动切入英文时恢复中文
                    if style != AsciiSwitchStyle::Noop && self.caps_entered_ascii {
                        self.options.ascii_mode = false;
                        self.caps_entered_ascii = false;
                    }
                }
                // 返回 false 让系统正常翻转硬件 Caps Lock 指示灯
                return Some(false);
            } else if style != AsciiSwitchStyle::Noop {
                return Some(self.apply_ascii_switch(style));
            }
            return Some(false);
        }

        // 2. Shift / Control 单键独按切换中英（按下记录，无其他键打断且松开时触发）
        let self_mod_bit = match keycode {
            XK_SHIFT_L | XK_SHIFT_R => Some(MOD_SHIFT),
            XK_CONTROL_L | XK_CONTROL_R => Some(MOD_CONTROL),
            _ => None,
        };
        if let Some(own_bit) = self_mod_bit {
            if is_release {
                let matched = self.pending_switch_key == Some(keycode);
                self.pending_switch_key = None;
                if matched {
                    let style = self.ascii_composer.style_for(keycode);
                    let _ = self.apply_ascii_switch(style);
                }
                // 与 librime AsciiComposer 对齐：修饰键松开一律返回 false（kNoop），
                // 确保修饰键释放事件仍正常流向 macOS/Qt 宿主，外壳通过 rimeUpdate 感知 ascii_mode 变化。
                return Some(false);
            } else {
                // 若同时按着 Caps Lock 或其他修饰键（如 Ctrl+Shift / Cmd+Shift / Shift_L+Shift_R），
                // 视为组合键而非单键独按
                let other_mods = (modifier & (MOD_MASK | MOD_LOCK)) & !own_bit;
                let another_pending =
                    self.pending_switch_key.is_some() && self.pending_switch_key != Some(keycode);
                if other_mods != 0 || another_pending {
                    self.pending_switch_key = None;
                } else if self.ascii_composer.style_for(keycode) != AsciiSwitchStyle::Noop {
                    self.pending_switch_key = Some(keycode);
                }
                return Some(false);
            }
        }

        // 3. 任何非切换键按下都会取消已记录的修饰键独按状态（例如 Shift+A 不应误切中英）
        if !is_release {
            self.pending_switch_key = None;
        }
        None
    }

    /// 处理单个 X11 keysym 按键事件，返回 `true` 表示已消费（不透传给宿主应用）。
    pub fn process_key(&mut self, keycode: i32, modifier: i32) -> bool {
        let was_idle = !self.is_composing();
        let handled = self.process_key_inner(keycode, modifier, true);
        // 松键不打断搭配。空闲下的空格、数字、标点、光标移动等均切断连续输入。
        if self.options.ascii_mode
            || (was_idle && !self.is_composing() && modifier & MOD_RELEASE == 0)
        {
            self.reset_context();
        }
        handled
    }

    fn process_key_inner(&mut self, keycode: i32, modifier: i32, allow_bindings: bool) -> bool {
        // 先经过 ascii_composer 处理修饰键按下/释放与 Caps Lock
        if allow_bindings {
            if let Some(res) = self.process_ascii_composer(keycode, modifier) {
                return res;
            }
        }

        // 忽略其余松键事件
        if (modifier & MOD_RELEASE) != 0 {
            return false;
        }

        let has_ctrl = (modifier & MOD_CONTROL) != 0;
        let has_alt = (modifier & MOD_ALT) != 0;
        let has_super = (modifier & MOD_SUPER) != 0;
        let has_caps = (modifier & MOD_LOCK) != 0;

        // good_old_caps_lock 下，只要硬件 Caps Lock 处于开启状态（MOD_LOCK 置位），
        // 可打印 ASCII 按键一律放行给宿主系统直接输出大写（或 Shift+Caps 的小写），不进入中文组词。
        if has_caps
            && self.ascii_composer.good_old_caps_lock
            && !has_ctrl
            && !has_alt
            && !has_super
            && (0x20..=0x7e).contains(&keycode)
        {
            if self.is_composing() {
                self.clear();
            }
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

        // Alt / Super 快捷键直接透传
        if has_alt || has_super {
            return false;
        }

        // inline_ascii 临时英文模式（Shift_L: inline_ascii 时）
        if self.inline_ascii && !has_ctrl {
            match keycode {
                XK_RETURN => {
                    let raw = self.raw_input.clone();
                    self.clear();
                    self.inline_ascii = false;
                    self.pending_commit.push_str(&raw);
                    return true;
                }
                XK_ESCAPE => {
                    self.clear();
                    self.inline_ascii = false;
                    return true;
                }
                XK_BACKSPACE => {
                    let ok = self.backspace();
                    if !self.is_composing() {
                        self.inline_ascii = false;
                    }
                    return ok;
                }
                0x20..=0x7e => {
                    let ch = (keycode as u8) as char;
                    let pos = self.caret_pos.min(self.raw_input.len());
                    self.raw_input.insert(pos, ch);
                    self.caret_pos = pos + 1;
                    self.preedit = self.raw_input.clone();
                    self.candidates = vec![Candidate {
                        text: self.raw_input.clone(),
                        canonical_text: self.raw_input.clone(),
                        comment: None,
                        consumed_bytes: self.raw_input.len(),
                        syls: Vec::new(),
                        score: 0.0,
                        kind: CandidateKind::Auxiliary,
                    }];
                    return true;
                }
                _ => {}
            }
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

            // T9 中文九键模式：2..=9 为编码输入键，1 为分词符 `'`（对齐 t9.schema.yaml）
            if self.options.scheme == InputScheme::T9 {
                if (b'2' as i32..=b'9' as i32).contains(&keycode) {
                    return self.push_char((keycode as u8) as char);
                }
                if keycode == b'1' as i32 {
                    return self.push_char('\'');
                }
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
            if self.options.scheme == InputScheme::T9 && matches!(ch, '2'..='9') {
                return self.push_char(ch);
            }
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
        self.reset_context();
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
            scheme: self.options.scheme,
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
            self.reset_composition();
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
        if let Ok(mut udb) = self.writable_userdb().write() {
            udb.delete_entry(&cand.syls, &cand.canonical_text);
        } else {
            return false;
        }
        self.recompute();
        true
    }

    /// 独立 Session 没有磁盘词库时，仍保留本次会话的选择和删除。
    fn writable_userdb(&mut self) -> &Arc<RwLock<UserDb>> {
        self.userdb
            .get_or_insert_with(|| Arc::new(RwLock::new(UserDb::new_memory())))
    }

    fn learn_confirmed_segments(&mut self) {
        let segs: Vec<(Vec<SyllableId>, String)> = self
            .confirmed
            .iter()
            .filter(|s| !s.syls.is_empty() && !s.canonical_text.is_empty())
            .map(|s| (s.syls.clone(), s.canonical_text.clone()))
            .collect();
        self.expire_context();
        self.penultimate_word.clear();
        let previous = std::mem::take(&mut self.previous_word);
        self.previous_at = None;
        if segs.is_empty() {
            return;
        }
        let continuous = segs.len() == self.confirmed.len()
            && self
                .confirmed
                .iter()
                .all(|s| s.scheme == self.options.scheme);
        if continuous {
            let (syls, word) = segs.last().unwrap();
            if syls.len() <= 8 {
                self.penultimate_word.clone_from(if segs.len() > 1 {
                    &segs[segs.len() - 2].1
                } else {
                    &previous
                });
                self.previous_word.clone_from(word);
                self.previous_at = Some(Instant::now());
            }
        }
        let db = Arc::clone(self.writable_userdb());
        let Ok(mut udb) = db.write() else {
            return;
        };
        udb.record_segments(&segs);
        if continuous && !previous.is_empty() {
            udb.remember_next(&previous, &segs[0].1, &segs[0].0);
        }

        // 按实际消费的编码记忆分段，不能把“选前缀”误记为整串的首选。
        let mut offset = 0;
        for seg in &self.confirmed {
            let end = offset + seg.raw_bytes;
            let mut code = &self.raw_input[offset..end];
            if end < self.raw_input.len() {
                code = code.trim_end_matches('\'');
            }
            udb.remember_selection(seg.scheme, code, &seg.syls, &seg.canonical_text);
            offset = end;
        }
        // 纯拼音逐段选词后，整串也可以一次空格上屏。混入英文、表情等不拼接。
        if segs.len() > 1 && continuous {
            let syls: Vec<_> = segs.iter().flat_map(|(s, _)| s.iter().copied()).collect();
            let word: String = segs.iter().map(|(_, text)| text.as_str()).collect();
            udb.remember_selection(self.options.scheme, &self.raw_input, &syls, &word);
        }
    }

    /// 宿主切换焦点时丢弃前词，保留正在编辑的拼音和输入方案。
    pub fn reset_context(&mut self) {
        self.previous_word.clear();
        self.penultimate_word.clear();
        self.previous_at = None;
        self.predictions.clear();
    }

    fn expire_context(&mut self) {
        if self
            .previous_at
            .is_some_and(|at| at.elapsed() >= CONTEXT_TIMEOUT)
        {
            self.reset_context();
        }
    }

    /// 触屏键盘主动请求空闲联想。保存这次展示的顺序，避免其他会话更新后点错词。
    pub fn next_words(&mut self) -> Vec<String> {
        self.expire_context();
        if self.is_composing() || self.previous_word.is_empty() || self.options.ascii_mode {
            return Vec::new();
        }
        let Some(db) = self.userdb.as_ref().and_then(|db| db.read().ok()) else {
            return Vec::new();
        };
        // 先保留个人高频和近期搭配。两词上下文细化通用词典排序，
        // 例如“天气”常接“预报”，而“今天 / 天气”优先接“不错”。
        let personal = db.predictions(&self.previous_word);
        let contextual = if self.penultimate_word.is_empty() {
            Vec::new()
        } else {
            self.aux.followers(&format!("{}/{}", self.penultimate_word, self.previous_word))
        };
        let general = self.aux.followers(&self.previous_word);
        let mut display = Vec::with_capacity(10);
        self.predictions.clear();
        for choice in personal.into_iter().chain(contextual).chain(general) {
            if db.get_entry(&choice.syls, &choice.word).is_some_and(|e| e.deleted) {
                continue;
            }
            let word = self.display_word(&choice.word);
            if !display.contains(&word) {
                display.push(word);
                self.predictions.push(choice);
                if display.len() == 10 { break; }
            }
        }
        display
    }

    fn display_word(&self, word: &str) -> String {
        if self.options.traditionalization {
            self.aux.opencc.simp_to_trad(word)
        } else {
            word.to_owned()
        }
    }

    /// 只响应显式点选。没有键入编码，不改写同码首选。
    pub fn select_next_word(&mut self, idx: usize) -> bool {
        self.expire_context();
        let Some(choice) = self.predictions.get(idx) else {
            return false;
        };
        let Some(mut db) = self.userdb.as_ref().and_then(|db| db.write().ok()) else {
            return false;
        };
        if db
            .get_entry(&choice.syls, &choice.word)
            .is_some_and(|e| e.deleted)
        {
            return false;
        }
        db.record_commit(&choice.syls, &choice.word);
        if self
            .previous_at
            .is_some_and(|at| at.elapsed() < CONTEXT_TIMEOUT)
        {
            db.remember_next(&self.previous_word, &choice.word, &choice.syls);
        }
        self.pending_commit
            .push_str(&self.display_word(&choice.word));
        self.penultimate_word.clone_from(&self.previous_word);
        self.previous_word.clone_from(&choice.word);
        self.previous_at = Some(Instant::now());
        self.predictions.clear();
        true
    }

    pub fn clear(&mut self) {
        // 外壳接管组合（例如邮箱里的 Shift+2）或切走焦点后，松键不能再触发独按切换。
        self.pending_switch_key = None;
        self.reset_context();
        self.reset_composition();
    }

    fn reset_composition(&mut self) {
        self.raw_input.clear();
        self.caret_pos = 0;
        self.confirmed.clear();
        self.confirmed_bytes = 0;
        self.typed_since_select = 0;
        self.preedit.clear();
        self.candidates.clear();
        self.t9_syllables.clear();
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

    /// T9 九键左侧拼音筛选栏的候选音节列表。
    #[inline]
    pub fn t9_syllables(&self) -> &[String] {
        &self.t9_syllables
    }

    /// 锁定 T9 九键当前首个未锁定数字段的拼音音节（如 `64426` 点 `mi` → `mi'426`）。
    pub fn pin_t9_syllable(&mut self, syl: &str) -> bool {
        if self.options.scheme != InputScheme::T9 || !self.is_composing() {
            return false;
        }
        let clean: String = syl
            .bytes()
            .filter(|b| b.is_ascii_alphabetic())
            .map(|b| b.to_ascii_lowercase() as char)
            .collect();
        if clean.is_empty() || crate::syllable::lookup_syllable(&clean).is_none() {
            return false;
        }
        let rem = &self.raw_input[self.confirmed_bytes..];
        let bytes = rem.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'\'' {
                i += 1;
                continue;
            }
            if bytes[i].is_ascii_alphabetic() {
                while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                    i += 1;
                }
                continue;
            }
            if matches!(bytes[i], b'2'..=b'9') {
                let d_start = i;
                while i < bytes.len() && matches!(bytes[i], b'2'..=b'9') {
                    i += 1;
                }
                let digits = &rem[d_start..i];
                let code = crate::t9::syllable_to_t9(&clean);
                let replace_len = if digits.starts_with(&code) {
                    code.len()
                } else if code.starts_with(digits) {
                    digits.len()
                } else {
                    return false;
                };
                let abs_start = self.confirmed_bytes + d_start;
                let abs_end = abs_start + replace_len;
                let mut replacement = String::with_capacity(clean.len() + 1);
                replacement.push_str(&clean);
                replacement.push('\'');
                self.raw_input.replace_range(abs_start..abs_end, &replacement);
                self.caret_pos = self.raw_input.len();
                self.page_no = 0;
                self.highlighted = 0;
                self.recompute();
                return true;
            }
            i += 1;
        }
        false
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
        self.t9_syllables.clear();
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

        // 2. 拼音主解码（融合静态 .hdict + 动态 UserDb；自动适配全拼、中文九键 T9 或 7 种双拼方案）
        let graph = match self.options.scheme {
            InputScheme::Quanpin => SyllableGraph::build(rem, self.syllabify_opts),
            InputScheme::T9 => SyllableGraph::build_t9(rem, self.syllabify_opts),
            InputScheme::Shuangpin(sp) => SyllableGraph::build_shuangpin(rem, sp, self.syllabify_opts),
        };
        let (decoded, preferred) = {
            let guard = self.userdb.as_ref().and_then(|lock| lock.read().ok());
            let previous = match self.confirmed.last() {
                Some(s) if !s.syls.is_empty() && s.scheme == self.options.scheme => {
                    s.canonical_text.as_str()
                }
                Some(_) => "",
                None => &self.previous_word,
            };
            let mut result = decode_in_context(
                &self.dict,
                guard.as_deref(),
                &graph,
                self.decode_opts,
                previous,
            );
            let preferred = guard
                .as_deref()
                .and_then(|db| db.last_selection(self.options.scheme, rem))
                .filter(|choice| result.prefer_selection(&graph, choice, self.decode_opts))
                .map(|choice| choice.word.clone());
            (result, preferred)
        };
        let pinyin_full_covered =
            decoded.interpreted_len == graph.len() && !decoded.candidates.is_empty();
        self.preedit = if decoded.preedit.is_empty() {
            rem.to_string()
        } else {
            decoded.preedit
        };

        let mut cands = decoded.candidates;

        if self.options.scheme == InputScheme::T9 {
            let pinned_cnt = crate::t9::count_pinned_prefix_syllables(rem);
            let syl_refs: Vec<&[SyllableId]> = cands.iter().take(12).map(|c| c.syls.as_slice()).collect();
            self.t9_syllables = crate::t9::sidebar_syllables(rem, pinned_cnt, &syl_refs, 12);
        }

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

        // 6. 英文词库 + 中英混输（受设置页 `english_priority` 开关控制；T9 纯数字不走英文查词）
        if self.options.scheme != InputScheme::T9
            && rem.bytes().all(|b| b.is_ascii_alphanumeric())
            && rem.len() >= 2
        {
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

        // 同码最近选词优先于固定置顶和英文。精确的自定义短语在最终去重前单独置顶。
        if let Some(word) = preferred {
            if let Some(i) = cands
                .iter()
                .position(|c| !c.syls.is_empty() && c.canonical_text == word)
            {
                cands[..=i].rotate_right(1);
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

        // 精确短语按设置里的权重排序。即使和拼音同文，也保留不学习的短语候选。
        if let Some(phrases) = self.aux.custom_phrases.get(rem) {
            let mut front = 0;
            for (text, _) in phrases {
                if let Some(i) = cands[front..].iter().position(|c| {
                    c.comment.as_deref() == Some("自定义短语") && c.canonical_text == *text
                }) {
                    cands[front..=front + i].rotate_right(1);
                    front += 1;
                }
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
    // 解码器对双声母简拼已提前保留的长词也占用提位名额。
    let count = count.saturating_sub(
        cands[..insert_idx]
            .iter()
            .filter(|c| c.consumed_bytes == first_consumed && c.text.chars().count() >= 2)
            .count(),
    );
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
    fn idle_timeout_breaks_learning_without_clearing_the_last_choice() {
        let mut s = Session::new(test_dict());
        s.push_str("nihao");
        assert_eq!(s.select_candidate(0).as_deref(), Some("你好"));
        s.previous_at = Some(Instant::now() - Duration::from_secs(31));
        s.push_str("wo");
        assert!(s.previous_word.is_empty());
        assert_eq!(s.select_candidate(0).as_deref(), Some("我"));
        let db = s.userdb.as_ref().unwrap().read().unwrap();
        assert_eq!(db.bigram_bonus("你好", "我"), 0.0);
        assert_eq!(
            db.last_selection(InputScheme::Quanpin, "nihao")
                .unwrap()
                .word,
            "你好"
        );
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

    #[test]
    fn t9_preedit_tracks_exact_length_and_backspaces_letter_by_letter() {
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
        add("mei", "没", 12_000_000);
        add("men", "们", 15_000_000);
        add("zhong", "中", 6_000_000);
        add("guo", "国", 5_000_000);
        add("zhong guo", "中国", 1_500_000);
        add("xin", "新", 9_000_000);
        add("yi", "一", 20_000_000);
        add("wo", "我", 25_000_000);

        let (bytes, _) = b.build_bytes();
        let dict = Arc::new(Dict::from_bytes(bytes).unwrap());
        let mut opts = SessionOptions::default();
        opts.scheme = InputScheme::T9;
        let mut sess = Session::full(
            dict,
            None,
            Arc::new(AuxAssets::empty()),
            SyllabifyOptions::default(),
            DecodeOptions::default(),
            opts,
        );

        // 1. 键入 64426 (ni hao)：每按一个键，非空格长度严格等于已输入位数，不再暴涨为 men/hao
        for (idx, ch) in "64426".chars().enumerate() {
            assert!(sess.push_char(ch));
            let non_space = sess.context().preedit.chars().filter(|c| !c.is_whitespace()).count();
            assert_eq!(non_space, idx + 1, "step {} preedit={}", idx + 1, sess.context().preedit);
        }
        assert_eq!(sess.context().preedit, "ni hao");
        assert_eq!(sess.context().candidates[0].text, "你好");

        // 逐个退格：必须严格逐字母递减 ni hao -> ni ha -> ni h -> ni -> n -> ""
        for expected in ["ni ha", "ni h", "ni", "n", ""] {
            assert!(sess.backspace());
            assert_eq!(sess.context().preedit, expected);
        }

        // 2. 键入 94664486 (zhong guo) 并逐个退格，不得跳变为 xin/yi/w
        sess.push_str("94664486");
        assert_eq!(sess.context().preedit, "zhong guo");
        for expected in ["zhong gu", "zhong g", "zhong", "zhon", "zho", "zh", "z", ""] {
            assert!(sess.backspace());
            assert_eq!(sess.context().preedit, expected);
        }
    }

    #[test]
    fn ascii_composer_handles_shift_toggle_chords_and_caps_lock() {
        let mut b = DictBuilder::new();
        let ni = lookup_syllable("ni").unwrap();
        let hao = lookup_syllable("hao").unwrap();
        b.add_entry(&[ni], "你", 10_000_000, 0);
        b.add_entry(&[hao], "好", 8_000_000, 0);
        b.add_entry(&[ni, hao], "你好", 500_000, 0);
        let (bytes, _) = b.build_bytes();
        let dict = Arc::new(Dict::from_bytes(bytes).unwrap());

        let mut sess = Session::new(dict.clone());
        assert!(!sess.get_option("ascii_mode"));

        // 1. 独按 Left Shift 按下+松开：切换英文模式，再次独按切回中文（松键与 librime 对齐返回 false）
        assert!(!sess.process_key(XK_SHIFT_L, MOD_SHIFT));
        assert!(!sess.process_key(XK_SHIFT_L, MOD_RELEASE));
        assert!(sess.get_option("ascii_mode"));
        // 英文模式下按键放行给宿主系统
        assert!(!sess.process_key('a' as i32, 0));

        assert!(!sess.process_key(XK_SHIFT_L, MOD_SHIFT));
        assert!(!sess.process_key(XK_SHIFT_L, MOD_RELEASE));
        assert!(!sess.get_option("ascii_mode"));

        // 2. Shift+A 组合键输入大写字母：松开 Shift 时绝不能误切英文模式
        assert!(!sess.process_key(XK_SHIFT_L, MOD_SHIFT));
        assert!(sess.process_key('A' as i32, MOD_SHIFT));
        assert!(!sess.process_key(XK_SHIFT_L, MOD_RELEASE));
        assert!(!sess.get_option("ascii_mode"));
        sess.clear();

        // 外壳接管 Shift 组合键后，松键不切换模式。
        sess.push_str("test");
        assert!(!sess.process_key(XK_SHIFT_L, MOD_SHIFT));
        sess.clear(); // 外壳直接提交邮箱前缀及 @
        assert!(!sess.process_key(XK_SHIFT_L, MOD_RELEASE));
        assert!(!sess.get_option("ascii_mode"));
        assert!(sess.take_commit().is_none());

        // 3. 组词中途独按 Left Shift（commit_code）：上屏原始拼音并切入英文模式
        sess.push_str("nihao");
        assert!(!sess.process_key(XK_SHIFT_L, MOD_SHIFT));
        assert!(!sess.process_key(XK_SHIFT_L, MOD_RELEASE));
        assert_eq!(sess.take_commit().as_deref(), Some("nihao"));
        assert!(sess.get_option("ascii_mode"));
        // 切回中文
        assert!(!sess.process_key(XK_SHIFT_L, MOD_SHIFT));
        assert!(!sess.process_key(XK_SHIFT_L, MOD_RELEASE));
        assert!(!sess.get_option("ascii_mode"));

        // 4. Caps Lock (good_old_caps_lock=true, Caps_Lock=clear)：
        //    开启时清组词并切入英文，大写字母直接放行；关闭时自动恢复中文
        sess.push_str("ni");
        assert!(!sess.process_key(XK_CAPS_LOCK, 0)); // 开启前 MOD_LOCK == 0
        assert!(!sess.is_composing());
        assert!(sess.get_option("ascii_mode"));
        assert!(!sess.process_key('A' as i32, MOD_LOCK)); // 放行输出 A
        assert!(!sess.process_key(XK_CAPS_LOCK, MOD_LOCK)); // 关闭前 MOD_LOCK != 0
        assert!(!sess.get_option("ascii_mode"));
        assert!(sess.process_key('n' as i32, 0)); // 恢复中文组词
        sess.clear();

        // 5. Caps_Lock=noop + good_old_caps_lock=true：
        //    即便不切 ascii_mode，只要 MOD_LOCK 置位，按键仍直接放行输出大写
        let noop_caps = Arc::new(AsciiComposerConfig {
            good_old_caps_lock: true,
            switch_key: vec![
                (XK_CAPS_LOCK, AsciiSwitchStyle::Noop),
                (XK_SHIFT_L, AsciiSwitchStyle::CommitCode),
            ],
        });
        sess.set_ascii_composer(noop_caps);
        assert!(!sess.process_key(XK_CAPS_LOCK, 0));
        assert!(!sess.get_option("ascii_mode"));
        assert!(!sess.process_key('A' as i32, MOD_LOCK));
        assert!(!sess.is_composing());
    }
}

fn trim_last_non_space_char(s: &str) -> String {
    let mut trimmed = s.trim_end().to_string();
    trimmed.pop();
    trimmed.trim_end().to_string()
}

fn t9_preedit_matches_raw(preedit: &str, rem_raw: &str) -> bool {
    let mut raw_iter = rem_raw.bytes().filter(|&b| b != b'\'');
    for b in preedit.bytes() {
        if b.is_ascii_whitespace() || b == b'\'' {
            continue;
        }
        let Some(rb) = raw_iter.next() else {
            return false;
        };
        if rb.is_ascii_alphabetic() {
            if !b.eq_ignore_ascii_case(&rb) {
                return false;
            }
        } else if rb.is_ascii_digit() {
            let mapped = if b.is_ascii_digit() {
                Some(b)
            } else {
                crate::t9::char_to_t9_digit(b)
            };
            if mapped != Some(rb) {
                return false;
            }
        } else {
            return false;
        }
    }
    raw_iter.next().is_none()
}
