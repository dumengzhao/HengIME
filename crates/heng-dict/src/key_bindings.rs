//! 快捷键预设与 key_binder bindings 组装。
//!
//! core（Slint 兜底设置窗）和 settings-app（HTML 设置助手）两边都要用；
//! 以前各写一份、靠人工同步，已经漂移过（toggle 名、send 变量），统一放这里。
//! 约定：bindings 整个列表归我们所有（覆盖式 patch），所以上游 default.yaml 里
//! 光标/Tab/小键盘这些条目必须原样写回，见 EDIT_BINDINGS。

use serde_yaml::{Mapping, Value};

/// 简繁切换键预设：[(显示名, accept 或 空=禁用)]
pub const SIMP_PRESETS: &[(&str, &str)] = &[
    ("Ctrl+Shift+4（默认）", "Control+Shift+4"),
    ("Ctrl+Shift+F", "Control+Shift+F"),
    ("禁用", ""),
];
/// 标点切换键预设：[(显示名, accept 或 空=禁用)]
pub const PUNCT_PRESETS: &[(&str, &str)] = &[
    ("Ctrl+Shift+3（默认）", "Control+Shift+3"),
    ("Ctrl+句号", "Control+period"),
    ("Ctrl+Shift+P", "Control+Shift+P"),
    ("禁用", ""),
];
/// 全半角切换键预设：[(显示名, accept 或 空=禁用)]
pub const FULL_PRESETS: &[(&str, &str)] = &[
    ("Shift+空格", "Shift+space"),
    ("禁用（默认）", ""),
];

/// 光标移动 / Tab / 小键盘：上游 default.yaml 自带，整键覆盖 patch 会顶掉，原样写回
pub const EDIT_BINDINGS: &[(&str, &str, &str)] = &[
    ("composing", "Shift+Tab", "Shift+Left"),
    ("composing", "Tab", "Shift+Right"),
    ("composing", "Alt+Left", "Shift+Left"),
    ("composing", "Alt+Right", "Shift+Right"),
    ("composing", "KP_0", "0"),
    ("composing", "KP_1", "1"),
    ("composing", "KP_2", "2"),
    ("composing", "KP_3", "3"),
    ("composing", "KP_4", "4"),
    ("composing", "KP_5", "5"),
    ("composing", "KP_6", "6"),
    ("composing", "KP_7", "7"),
    ("composing", "KP_8", "8"),
    ("composing", "KP_9", "9"),
    ("composing", "KP_Decimal", "period"),
    ("composing", "KP_Multiply", "asterisk"),
    ("composing", "KP_Add", "plus"),
    ("composing", "KP_Subtract", "minus"),
    ("composing", "KP_Divide", "slash"),
    ("composing", "KP_Enter", "Return"),
];

fn push_toggle(out: &mut Vec<Value>, accept: &str, option: &str) {
    if accept.is_empty() {
        return;
    }
    let mut m = Mapping::new();
    m.insert(Value::from("when"), Value::from("always"));
    m.insert(Value::from("accept"), Value::from(accept));
    m.insert(Value::from("toggle"), Value::from(option));
    out.push(Value::Mapping(m));
}

/// 组装整键 bindings：保留的上游编辑键 + 简繁/标点/全半角切换键。
///
/// 左右键切候选不写进配置，由 core 的按键导航（capi::ui_nav_key）写死实现，
/// 这样才能做「首词再按 ← 回到拼音光标」的边界行为。
/// 翻页键也不写：候选条是「单行 + ↓ 展开面板」，没有按页翻的界面。
pub fn build_bindings(simp: usize, punct: usize, full: usize) -> Value {
    let mut out: Vec<Value> = Vec::new();
    for (when, accept, send) in EDIT_BINDINGS {
        let mut m = Mapping::new();
        m.insert(Value::from("when"), Value::from(*when));
        m.insert(Value::from("accept"), Value::from(*accept));
        m.insert(Value::from("send"), Value::from(*send));
        out.push(Value::Mapping(m));
    }
    if let Some((_, accept)) = SIMP_PRESETS.get(simp) {
        // rime-ice 的简繁开关是 traditionalization（开 = 繁体），
        // 写成 simplification 方案里没这个 option，热键是死的
        push_toggle(&mut out, accept, "traditionalization");
    }
    if let Some((_, accept)) = PUNCT_PRESETS.get(punct) {
        push_toggle(&mut out, accept, "ascii_punct");
    }
    if let Some((_, accept)) = FULL_PRESETS.get(full) {
        push_toggle(&mut out, accept, "full_shape");
    }
    Value::from(out)
}

/// 从整键 bindings 反推各预设索引（设置页初始态）。
/// bindings 键存在时我们总是写全 toggle，缺失 = 禁用；
/// 键不存在 = 从未配置过 → 全部取默认（索引 0）。
pub fn parse_bindings(v: Option<&Value>) -> (usize, usize, usize) {
    let Some(Value::Sequence(seq)) = v else {
        return (0, 0, 0);
    };
    let disabled = |t: &[(&str, &str)]| t.iter().position(|(_, a)| a.is_empty()).unwrap_or(0);
    let mut simp = disabled(SIMP_PRESETS);
    let mut punct = disabled(PUNCT_PRESETS);
    let mut full = disabled(FULL_PRESETS);
    for item in seq {
        let Value::Mapping(m) = item else { continue };
        let get = |k: &str| m.get(Value::from(k)).and_then(|v| v.as_str()).unwrap_or("");
        let (accept, toggle) = (get("accept"), get("toggle"));
        if toggle == "traditionalization" {
            simp = SIMP_PRESETS
                .iter()
                .position(|(_, a)| !a.is_empty() && *a == accept)
                .unwrap_or(0);
        } else if toggle == "ascii_punct" {
            punct = PUNCT_PRESETS
                .iter()
                .position(|(_, a)| !a.is_empty() && *a == accept)
                .unwrap_or(0);
        } else if toggle == "full_shape" {
            full = FULL_PRESETS
                .iter()
                .position(|(_, a)| !a.is_empty() && *a == accept)
                .unwrap_or(0);
        }
    }
    (simp, punct, full)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bindings_roundtrip() {
        let v = build_bindings(1, 0, 0);
        let (simp, punct, full) = parse_bindings(Some(&v));
        assert!(simp == 1 && punct == 0 && full == 0);
        let v = build_bindings(0, 2, 1);
        let (simp, punct, full) = parse_bindings(Some(&v));
        assert!(simp == 0 && punct == 2 && full == 1);
    }

    #[test]
    fn upstream_edit_keys_are_written_back() {
        let v = build_bindings(0, 0, 0);
        let text = format!("{v:?}");
        assert!(text.contains("KP_0"));
        assert!(text.contains("Shift+Tab"));
    }
}
