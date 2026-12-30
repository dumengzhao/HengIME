//! 设置数据层：只写 *.custom.yaml patch（与 core/src/settings.rs 同语义），
//! 以及给 core 留的命令文件（运行时选项、服务动作只能由输入法进程执行）。

use std::path::{Path, PathBuf};

use serde_yaml::{Mapping, Value};

pub const PATCH_DEFAULT: &str = "default.custom.yaml";
pub const PATCH_WEASEL: &str = "weasel.custom.yaml";

/// 配色四项，必须与 core 的 COLOR_KEYS 完全一致（core/src/ui.rs）。
/// 键名是写进 weasel.custom.yaml 的 style/heng_<key>，写错就两边各说各话：
/// 设置页显示不出当前颜色，改色也不生效（曾经就是 back/text 对不上）。
pub const COLOR_KEYS: [&str; 4] = ["container_back", "hilite_back", "hilite_text", "cand_text"];
pub const COLOR_LABELS: [&str; 4] = [
    "主预览容器背景色",
    "选中区域背景色",
    "选中区域字体色",
    "候选词字体色",
];
/// 未自定义时的实际生效色（与 core 的 COLOR_DEFAULTS 同值）
pub const COLOR_DEFAULTS: [&str; 4] = ["#f7f8fa", "#2164f1", "#ffffff", "#1f2328"];

/// 5 套精选内置主题预设（顺序对应 COLOR_KEYS：容器背景 / 选中底 / 选中字 / 候选字）
pub const THEME_PRESETS: &[(&str, &str, [&str; 4])] = &[
    ("heng_light", "衡蓝浅色", ["#f7f8fa", "#2164f1", "#ffffff", "#1f2328"]),
    ("midnight", "曜石深空", ["#1c1f26", "#3b82f6", "#ffffff", "#e6edf3"]),
    ("wechat_green", "青竹护眼", ["#f6faf7", "#07c160", "#ffffff", "#1a2420"]),
    ("paper_warm", "暖纸米白", ["#faf6ef", "#d97706", "#ffffff", "#332b22"]),
    ("rose_dark", "暮紫微光", ["#221d2b", "#a855f7", "#ffffff", "#efe9f7"]),
];

/// 模糊音 8 组配置项：(前端短键, heng_options.yaml 完整键, 默认开启)
pub const FUZZY_KEYS: &[(&str, &str, bool)] = &[
    ("zh_z", "heng/fuzzy_zh_z", true),
    ("ch_c", "heng/fuzzy_ch_c", true),
    ("sh_s", "heng/fuzzy_sh_s", true),
    ("l_n", "heng/fuzzy_l_n", true),
    ("f_h", "heng/fuzzy_f_h", false),
    ("an_ang", "heng/fuzzy_an_ang", true),
    ("en_eng", "heng/fuzzy_en_eng", true),
    ("in_ing", "heng/fuzzy_in_ing", true),
];

/// "#rgb" / "#rrggbb" 且都是十六进制
fn is_hex_color(s: &str) -> bool {
    let b = s.strip_prefix('#').unwrap_or("");
    matches!(b.len(), 3 | 6) && b.chars().all(|c| c.is_ascii_hexdigit())
}

// 快捷键预设与 bindings 组装放在 heng-dict，core 与这里共用（以前各写一份，漂移过）
pub use heng_dict::key_bindings::{
    build_bindings, parse_bindings, FULL_PRESETS, PUNCT_PRESETS, SIMP_PRESETS,
};

pub struct Config {
    user: PathBuf,
    shared: Option<PathBuf>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SchemaRow {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThemePresetRow {
    pub id: String,
    pub name: String,
    pub colors: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PhraseRow {
    /// 对应 `custom_phrase.txt` 中的 0-based 行号（保留注释行与空行）
    pub id: usize,
    pub text: String,
    pub code: String,
    pub weight: u32,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppearanceRow {
    pub inline: bool,
    /// true = 横排，false = 竖排（`weasel.custom.yaml` `style/horizontal`）
    pub horizontal: bool,
    /// 每页候选数（0 = 自动：横排单行铺满 / 竖排 5 个；3..=9 = 显式条数）
    pub page_size: i64,
    /// 跟随系统深浅色（`weasel.custom.yaml` `style/heng_follow_system`）
    pub follow_system: bool,
    pub font: i64,
    /// 四项的实际生效色（"#rrggbb" 或 "transparent"）
    pub colors: Vec<String>,
    pub labels: Vec<String>,
    /// 四项的配置键名（前端回写时原样带回，避免再硬编码一份）
    pub keys: Vec<String>,
    /// 5 套内置主题预设
    pub presets: Vec<ThemePresetRow>,
    /// 默认文字粗细 / 选中文字粗细（400 常规、500 中黑、600 半粗、700 加粗）
    pub weight_text: i64,
    pub weight_hilite: i64,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyRow {
    pub simp: usize,
    pub punct: usize,
    pub full: usize,
    pub simp_labels: Vec<String>,
    pub punct_labels: Vec<String>,
    pub full_labels: Vec<String>,
}

impl Config {
    pub fn new(user: &Path, shared: Option<&Path>) -> Self {
        Self { user: user.to_path_buf(), shared: shared.map(|p| p.to_path_buf()) }
    }

    // ---------- patch 读写（与 core 同语义） ----------
    //
    // librime 只认根节点带 `patch:` 的 *.custom.yaml，缺了它整份文件被静默忽略
    // （症状：改了翻页键、逗号照样上屏，部署产物 build/default.yaml 里没有新键）。
    // 这里对内仍用「补丁正文」的扁平路径，读写时由下面两层加/剥 patch 根。

    fn load(&self, file: &str) -> Mapping {
        std::fs::read_to_string(self.user.join(file))
            .ok()
            .and_then(|t| serde_yaml::from_str::<Value>(&t).ok())
            .and_then(|v| v.as_mapping().cloned())
            .map(patch_body)
            .unwrap_or_default()
    }

    fn save(&self, file: &str, map: &Mapping) -> Result<(), String> {
        let text = serde_yaml::to_string(&patch_root(map))
            .map_err(|e| format!("序列化失败：{e}"))?;
        std::fs::write(self.user.join(file), text).map_err(|e| format!("写入失败：{e}"))
    }

    pub fn set_path(&self, file: &str, path: &str, value: Value) -> Result<(), String> {
        let mut map = self.load(file);
        merge_at(&mut map, &path.split('/').collect::<Vec<_>>(), value);
        self.save(file, &map)
    }

    pub fn get_path(&self, file: &str, path: &str) -> Option<Value> {
        let mut node = Value::Mapping(self.load(file));
        for seg in path.split('/') {
            node = node.get(seg)?.clone();
        }
        Some(node)
    }

    // ---------- 输入方案 ----------

    /// 用户配置的方案顺序；没有配置就扫目录
    pub fn schemas(&self) -> Vec<SchemaRow> {
        let mut ids: Vec<String> = self
            .get_path(PATCH_DEFAULT, "schema_list")
            .and_then(|v| v.as_sequence().cloned())
            .map(|seq| {
                seq.iter()
                    .filter_map(|it| it.get("schema").and_then(|s| s.as_str()).map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();

        if ids.is_empty() {
            ids = self.scan_schema_ids();
        }
        ids.into_iter()
            .map(|id| {
                let name = self.schema_name(&id).unwrap_or_else(|| id.clone());
                SchemaRow { id, name }
            })
            .collect()
    }

    fn schema_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = vec![self.user.clone()];
        if let Some(s) = &self.shared {
            dirs.push(s.clone());
        }
        dirs
    }

    fn scan_schema_ids(&self) -> Vec<String> {
        let mut out = Vec::new();
        for dir in self.schema_dirs() {
            let Ok(rd) = std::fs::read_dir(&dir) else { continue };
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if let Some(id) = name.strip_suffix(".schema.yaml") {
                    if !out.iter().any(|x| x == id) {
                        out.push(id.to_string());
                    }
                }
            }
        }
        out.sort();
        out
    }

    fn schema_name(&self, id: &str) -> Option<String> {
        for dir in self.schema_dirs() {
            let p = dir.join(format!("{id}.schema.yaml"));
            let Ok(text) = std::fs::read_to_string(&p) else { continue };
            let Ok(v) = serde_yaml::from_str::<Value>(&text) else { continue };
            if let Some(name) = v.get("schema").and_then(|s| s.get("name")).and_then(|n| n.as_str()) {
                return Some(name.to_string());
            }
        }
        None
    }

    pub fn set_schema_order(&self, ids: &[String]) -> Result<(), String> {
        let list: Vec<Value> = ids
            .iter()
            .map(|id| {
                let mut m = Mapping::new();
                m.insert(Value::from("schema"), Value::from(id.clone()));
                Value::Mapping(m)
            })
            .collect();
        self.set_path(PATCH_DEFAULT, "schema_list", Value::from(list))
    }

    // ---------- 快捷键 ----------

    /// 生效的 key_binder bindings。
    ///
    /// 设置页显示必须和「实际按键行为」一致：只读补丁文件时，没显式配置的项
    /// （左右键、简繁热键…）会被默认成「禁用」，用户改个翻页键就把上游键位全顶掉。
    /// 部署产物 default.yaml 是合并后的真值；补丁比产物新（刚改完还没部署）时用补丁。
    fn effective_bindings(&self) -> Vec<Value> {
        let patch = self.user.join(PATCH_DEFAULT);
        let build = self.user.join("build").join("default.yaml");
        let mtime = |p: &Path| std::fs::metadata(p).ok().and_then(|m| m.modified().ok());
        let patch_seq = || {
            self.get_path(PATCH_DEFAULT, "key_binder/bindings")
                .and_then(|v| v.as_sequence().cloned())
        };
        if let (Some(p), Some(b)) = (mtime(&patch), mtime(&build)) {
            if p > b {
                if let Some(seq) = patch_seq() {
                    return seq;
                }
            }
        }
        let mut files = vec![build];
        if let Some(s) = &self.shared {
            files.push(s.join("default.yaml"));
        }
        for f in files {
            let Ok(text) = std::fs::read_to_string(&f) else { continue };
            let Ok(v) = serde_yaml::from_str::<Value>(&text) else { continue };
            if let Some(seq) = v
                .get("key_binder")
                .and_then(|k| k.get("bindings"))
                .and_then(|b| b.as_sequence())
            {
                return seq.clone();
            }
        }
        patch_seq().unwrap_or_default()
    }

    pub fn keys(&self) -> KeyRow {
        // 解析逻辑与 core 共用（heng-dict::key_bindings），不在这里再写一份
        let seq = Value::Sequence(self.effective_bindings());
        let (simp, punct, full) = parse_bindings(Some(&seq));
        let labels = |v: &[(&str, &str)]| v.iter().map(|(n, _)| n.to_string()).collect::<Vec<_>>();
        KeyRow {
            simp,
            punct,
            full,
            simp_labels: labels(SIMP_PRESETS),
            punct_labels: labels(PUNCT_PRESETS),
            full_labels: labels(FULL_PRESETS),
        }
    }

    pub fn set_keys(&self, simp: usize, punct: usize, full: usize) -> Result<(), String> {
        self.set_path(
            PATCH_DEFAULT,
            "key_binder/bindings",
            build_bindings(simp, punct, full),
        )
    }

    // ---------- 外观 ----------

    pub fn appearance(&self) -> AppearanceRow {
        // 默认值要和 core 的实际默认一致：Linux 版 core 读不到就按「内嵌关」处理
        // （字母区由候选窗自己画），macOS 默认开。默认值写反会让开关显示「已开启」
        // 而实际是关的。
        let inline_default = cfg!(target_os = "macos");
        let inline = self
            .get_path(PATCH_WEASEL, "style/inline_preedit")
            .and_then(|v| v.as_bool())
            .unwrap_or(inline_default);
        let horizontal = self
            .get_path(PATCH_WEASEL, "style/horizontal")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let page_size = self
            .get_path(PATCH_DEFAULT, "menu/page_size")
            .and_then(|v| v.as_i64())
            .map(|n| n.clamp(3, 9))
            .unwrap_or(0);
        let follow_system = self
            .get_path(PATCH_WEASEL, "style/heng_follow_system")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let font = self
            .get_path(PATCH_WEASEL, "style/font_point_size")
            .and_then(|v| v.as_i64())
            .unwrap_or(16)
            .clamp(14, 20);
        // 返回「实际生效色」：有合法自定义值就用，否则回落到默认色。
        // 这样色块画出来的就是候选窗正在用的颜色，而不是一片灰。
        let colors = COLOR_KEYS
            .iter()
            .zip(COLOR_DEFAULTS.iter())
            .map(|(k, def)| {
                self.get_path(PATCH_WEASEL, &format!("style/heng_{k}"))
                    .and_then(|v| v.as_str().map(|s| s.trim().to_string()))
                    .filter(|v| v == "transparent" || is_hex_color(v))
                    .unwrap_or_else(|| (*def).to_string())
            })
            .collect();
        let presets = THEME_PRESETS
            .iter()
            .map(|(id, name, cols)| ThemePresetRow {
                id: (*id).to_string(),
                name: (*name).to_string(),
                colors: cols.iter().map(|c| (*c).to_string()).collect(),
            })
            .collect();
        let weight = |key: &str, def: i64| -> i64 {
            self.get_path(PATCH_WEASEL, &format!("style/heng_{key}"))
                .and_then(|v| v.as_i64())
                .map(|n| n.clamp(100, 900))
                .unwrap_or(def)
        };
        AppearanceRow {
            inline,
            horizontal,
            page_size,
            follow_system,
            font,
            colors,
            labels: COLOR_LABELS.iter().map(|s| s.to_string()).collect(),
            keys: COLOR_KEYS.iter().map(|s| s.to_string()).collect(),
            presets,
            weight_text: weight("weight", 400),
            weight_hilite: weight("hilite_weight", 600),
        }
    }

    pub fn set_inline(&self, on: bool) -> Result<(), String> {
        self.set_path(PATCH_WEASEL, "style/inline_preedit", Value::from(on))
    }

    pub fn set_horizontal(&self, on: bool) -> Result<(), String> {
        self.set_path(PATCH_WEASEL, "style/horizontal", Value::from(on))
    }

    pub fn set_page_size(&self, n: i64) -> Result<(), String> {
        if n <= 0 {
            let mut map = self.load(PATCH_DEFAULT);
            if let Some(Value::Mapping(m)) = map.get_mut(Value::from("menu")) {
                m.remove(Value::from("page_size"));
                if m.is_empty() {
                    map.remove(Value::from("menu"));
                }
            }
            return self.save(PATCH_DEFAULT, &map);
        }
        self.set_path(PATCH_DEFAULT, "menu/page_size", Value::from(n.clamp(3, 9)))
    }

    pub fn set_follow_system(&self, on: bool) -> Result<(), String> {
        self.set_path(PATCH_WEASEL, "style/heng_follow_system", Value::from(on))
    }

    pub fn apply_preset(&self, id: &str) -> Result<(), String> {
        let (_, _, cols) = THEME_PRESETS
            .iter()
            .find(|(pid, _, _)| *pid == id)
            .ok_or_else(|| format!("未知主题预设：{id}"))?;
        let mut map = self.load(PATCH_WEASEL);
        for (k, hex) in COLOR_KEYS.iter().zip(cols.iter()) {
            let path = format!("style/heng_{k}");
            merge_at(&mut map, &path.split('/').collect::<Vec<_>>(), Value::from(*hex));
        }
        self.save(PATCH_WEASEL, &map)
    }

    pub fn set_font(&self, n: i64) -> Result<(), String> {
        self.set_path(PATCH_WEASEL, "style/font_point_size", Value::from(n))
    }

    pub fn set_weight(&self, which: &str, value: i64) -> Result<(), String> {
        let key = if which == "hilite" { "hilite_weight" } else { "weight" };
        self.set_path(
            PATCH_WEASEL,
            &format!("style/heng_{key}"),
            Value::from(value.clamp(100, 900)),
        )
    }

    pub fn set_color(&self, key: &str, hex: &str) -> Result<(), String> {
        if !COLOR_KEYS.contains(&key) {
            return Err(format!("未知颜色项：{key}"));
        }
        // 与 core 的 COLOR_ALLOW_TRANSPARENT 一致：四项都允许「不填充」
        let transparent_ok = hex == "transparent";
        if !is_hex_color(hex) && !transparent_ok {
            return Err(format!("非法颜色：{hex}"));
        }
        self.set_path(PATCH_WEASEL, &format!("style/heng_{key}"), Value::from(hex))
    }

    // ---------- 标点 ----------

    /// 半角标点是否开启：以输入法进程回写的运行时状态为准（每秒刷新），
    /// 它没在跑时回落到 core 的持久化记忆 heng_options.yaml。
    /// 以前读的是 default.custom.yaml 根上的 ascii_punct —— 没有任何一处会写那个键。
    pub fn ascii_punct(&self) -> bool {
        if let Ok(t) = std::fs::read_to_string(self.user.join(".heng/state.json")) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) {
                if let Some(b) = v.get("ascii_punct").and_then(|x| x.as_bool()) {
                    return b;
                }
            }
        }
        self.get_path("heng_options.yaml", "options/ascii_punct")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    // ---------- 模糊音（8 组开关） ----------

    pub fn fuzzy(&self) -> serde_json::Map<String, serde_json::Value> {
        let rt_fuzzy = std::fs::read_to_string(self.user.join(".heng/state.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .and_then(|v| v.get("fuzzy").and_then(|f| f.as_object()).cloned());
        let opts_text = std::fs::read_to_string(self.user.join("heng_options.yaml")).ok();
        let mut out = serde_json::Map::new();
        for &(short, full, def) in FUZZY_KEYS {
            let val = rt_fuzzy
                .as_ref()
                .and_then(|m| m.get(short).and_then(|v| v.as_bool()))
                .or_else(|| {
                    opts_text.as_deref().and_then(|txt| {
                        txt.lines().find_map(|line| {
                            let (k, v) = line.trim().split_once(':')?;
                            if k.trim() == full {
                                match v.trim() {
                                    "true" | "1" | "yes" => Some(true),
                                    "false" | "0" | "no" => Some(false),
                                    _ => None,
                                }
                            } else {
                                None
                            }
                        })
                    })
                })
                .unwrap_or(def);
            out.insert(short.to_string(), serde_json::Value::Bool(val));
        }
        out
    }

    // ---------- 自定义短语（custom_phrase.txt） ----------

    fn phrase_file(&self) -> PathBuf {
        self.user.join("custom_phrase.txt")
    }

    fn parse_phrase_line(line: &str) -> Option<(String, String, u32)> {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            return None;
        }
        let mut it = line.split('\t');
        let text = it.next()?.trim();
        let code = it.next()?.trim();
        if text.is_empty() || code.is_empty() {
            return None;
        }
        let weight = it
            .next()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(100);
        Some((text.to_string(), code.to_string(), weight))
    }

    pub fn list_phrases(&self) -> Vec<PhraseRow> {
        let Ok(content) = std::fs::read_to_string(self.phrase_file()) else {
            return Vec::new();
        };
        content
            .lines()
            .enumerate()
            .filter_map(|(idx, line)| {
                let (text, code, weight) = Self::parse_phrase_line(line)?;
                Some(PhraseRow { id: idx, text, code, weight })
            })
            .collect()
    }

    pub fn save_phrase(
        &self,
        id: Option<usize>,
        text: &str,
        code: &str,
        weight: u32,
    ) -> Result<Vec<PhraseRow>, String> {
        let text = text.trim();
        let code = code.trim().to_ascii_lowercase();
        if text.is_empty() {
            return Err("短语内容不能为空".into());
        }
        if code.is_empty() {
            return Err("编码不能为空".into());
        }
        if text.contains('\t') || text.contains('\n') || text.contains('\r') {
            return Err("短语内容不能包含制表符或换行".into());
        }
        if !code.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'\'') {
            return Err("编码仅支持字母、数字及下划线/连字符".into());
        }
        let weight = weight.clamp(1, 999_999);
        let entry_line = format!("{text}\t{code}\t{weight}");
        let path = self.phrase_file();
        let mut lines: Vec<String> = match std::fs::read_to_string(&path) {
            Ok(s) => s.lines().map(|l| l.to_string()).collect(),
            Err(_) => vec![
                "# HengIME 自定义短语（格式：短语<Tab>编码<Tab>权重）".to_string(),
            ],
        };
        if let Some(line_idx) = id {
            if line_idx < lines.len() && Self::parse_phrase_line(&lines[line_idx]).is_some() {
                lines[line_idx] = entry_line;
            } else {
                return Err("待修改的短语不存在，请刷新后重试".into());
            }
        } else {
            lines.push(entry_line);
        }
        let mut out = lines.join("\n");
        out.push('\n');
        std::fs::write(&path, out).map_err(|e| format!("保存自定义短语失败：{e}"))?;
        Ok(self.list_phrases())
    }

    pub fn delete_phrase(&self, id: usize) -> Result<Vec<PhraseRow>, String> {
        let path = self.phrase_file();
        let content = std::fs::read_to_string(&path).map_err(|_| "未找到 custom_phrase.txt".to_string())?;
        let mut lines: Vec<String> = content.lines().map(|l| l.to_string()).collect();
        if id >= lines.len() || Self::parse_phrase_line(&lines[id]).is_none() {
            return Err("待删除的短语不存在".into());
        }
        lines.remove(id);
        let mut out = lines.join("\n");
        if !out.is_empty() {
            out.push('\n');
        }
        std::fs::write(&path, out).map_err(|e| format!("删除自定义短语失败：{e}"))?;
        Ok(self.list_phrases())
    }

    // ---------- 服务动作：写命令文件，由 core 消费 ----------

    pub fn push_cmd(&self, cmd: &str) -> Result<(), String> {
        use std::io::Write;
        let dir = self.user.join(".heng");
        std::fs::create_dir_all(&dir).map_err(|e| format!("建目录失败：{e}"))?;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("cmd"))
            .map_err(|e| format!("写命令失败：{e}"))?;
        writeln!(f, "{cmd}").map_err(|e| format!("写命令失败：{e}"))
    }
}

/// 取补丁正文：根有 `patch:` 就用它，否则整份当正文（兼容早期没有 patch 根的旧文件）
fn patch_body(root: Mapping) -> Mapping {
    match root.get(Value::from("patch")) {
        Some(Value::Mapping(m)) => m.clone(),
        _ => root,
    }
}

/// 包成 librime 能识别的补丁文件：`patch:` 为根
fn patch_root(body: &Mapping) -> Value {
    let mut root = Mapping::new();
    root.insert(Value::from("patch"), Value::Mapping(body.clone()));
    Value::Mapping(root)
}

fn merge_at(map: &mut Mapping, segs: &[&str], value: Value) {
    let Some(first) = segs.first() else { return };
    let key = Value::from(*first);
    if segs.len() == 1 {
        map.insert(key, value);
        return;
    }
    let child = map.entry(key).or_insert_with(|| Value::Mapping(Mapping::new()));
    if !child.is_mapping() {
        *child = Value::Mapping(Mapping::new());
    }
    if let Value::Mapping(m) = child {
        merge_at(m, &segs[1..], value);
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("heng-cfg-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn color_keys_match_core_and_show_effective_colors() {
        let user = tmp("color");
        let cfg = Config::new(&user, None);

        // 键名必须和 core/src/ui.rs 的 COLOR_KEYS 一致，否则改了不生效、
        // 页面也读不到当前颜色（曾经写成 back / text）。
        assert_eq!(COLOR_KEYS, ["container_back", "hilite_back", "hilite_text", "cand_text"]);

        // 什么都没配时，页面要显示 core 实际在用的默认色，而不是空
        let a = cfg.appearance();
        assert_eq!(a.colors, COLOR_DEFAULTS.to_vec());
        assert_eq!(a.keys, COLOR_KEYS.map(|k| k.to_string()).to_vec());

        // 自定义值生效并被读回；四项都允许「不填充」
        assert!(cfg.set_color("hilite_back", "transparent").is_ok());
        assert!(cfg.set_color("cand_text", "#123456").is_ok());
        assert!(cfg.set_color("container_back", "transparent").is_ok());
        let a = cfg.appearance();
        assert_eq!(a.colors[0], "transparent");
        assert_eq!(a.colors[1], "transparent");
        assert_eq!(a.colors[3], "#123456");

        // 落盘用的是 style/heng_<key>（core 的读法）
        let raw = std::fs::read_to_string(user.join(PATCH_WEASEL)).unwrap();
        assert!(raw.contains("heng_cand_text"), "写错键名：\n{raw}");
        assert!(raw.contains("#123456"), "颜色没写进去：\n{raw}");

        // 非法值 / 未知键一律拒绝
        assert!(cfg.set_color("cand_text", "red").is_err());
        assert!(cfg.set_color("back", "#ffffff").is_err());
        assert!(cfg.set_color("unknown", "#ffffff").is_err());
    }
    #[test]
    fn ascii_punct_follows_runtime_then_persisted_options() {
        let user = tmp("punct");
        let cfg = Config::new(&user, None);
        assert!(!cfg.ascii_punct(), "默认应是全角标点");

        // core 没在跑时：读它的持久化记忆
        std::fs::write(user.join("heng_options.yaml"), "# x\noptions:\n  ascii_punct: true\n").unwrap();
        assert!(cfg.ascii_punct(), "应跟随 heng_options.yaml");

        // 运行时状态优先（每秒回写，含会话内切换）
        std::fs::create_dir_all(user.join(".heng")).unwrap();
        std::fs::write(user.join(".heng/state.json"), "{\"ascii_punct\":false}").unwrap();
        assert!(!cfg.ascii_punct(), "运行时状态应覆盖持久化值");
    }

    #[test]
    fn writes_patch_root_and_reads_legacy_without_it() {
        let user = tmp("patchroot");
        let cfg = Config::new(&user, None);
        cfg.set_keys(0, 0, 0).unwrap();

        // librime 只认带 patch 根的补丁文件
        let raw = std::fs::read_to_string(user.join(PATCH_DEFAULT)).unwrap();
        assert!(raw.starts_with("patch:"), "缺 patch 根：\n{raw}");
        assert!(raw.contains("traditionalization"), "简繁键没写进去：\n{raw}");
        // 整键覆盖要把上游的编辑键/小键盘键原样写回
        assert!(raw.contains("KP_0"), "上游编辑键被顶掉了：\n{raw}");
        assert_eq!(cfg.keys().simp, 0);

        // 早期没有 patch 根的旧文件仍能读
        std::fs::write(user.join(PATCH_DEFAULT), "menu:\n  page_size: 9\n").unwrap();
        assert_eq!(
            cfg.get_path(PATCH_DEFAULT, "menu/page_size")
                .unwrap()
                .as_i64(),
            Some(9)
        );
    }

    #[test]
    fn keys_default_to_upstream_when_patch_absent() {
        let user = tmp("keysbase");
        std::fs::create_dir_all(user.join("build")).unwrap();
        std::fs::write(
            user.join("build/default.yaml"),
            "key_binder:\n  bindings:\n  - {when: has_menu, accept: Left, send: Up}\n  - {when: has_menu, accept: minus, send: Page_Up}\n  - {when: always, accept: Control+Shift+4, toggle: traditionalization}\n  - {when: always, accept: Control+Shift+3, toggle: ascii_punct}\n",
        )
        .unwrap();
        let cfg = Config::new(&user, None);
        let k = cfg.keys();
        // 没写过补丁时，设置页要显示上游默认，而不是「全部禁用」
        assert_eq!(k.simp, 0, "简繁应为 Ctrl+Shift+4");
        assert_eq!(k.punct, 0, "标点应为 Ctrl+Shift+3");
        assert_eq!(k.full, FULL_PRESETS.len() - 1, "全半角上游没绑，应显示禁用");
    }

    #[test]
    fn keys_parse_toggle_presets() {
        let user = tmp("keys");
        std::fs::write(
            user.join(PATCH_DEFAULT),
            r#"key_binder:
  bindings:
  - when: has_menu
    accept: minus
    send: Page_Up
  - when: has_menu
    accept: equal
    send: Page_Down
  - when: always
    accept: Control+Shift+4
    toggle: traditionalization
"#,
        )
        .unwrap();
        let cfg = Config::new(&user, None);
        let k = cfg.keys();
        assert_eq!(k.simp, 0, "简繁应解析为 Ctrl+Shift+4");
        assert_eq!(k.punct, PUNCT_PRESETS.len() - 1, "未配置标点 → 禁用");
    }

    #[test]
    fn custom_phrases_crud_preserves_comments() {
        let user = tmp("phrases");
        std::fs::write(
            user.join("custom_phrase.txt"),
            "# 头部注释\nhello@example.com\tyx\t200\n# 中间注释\n北京市海淀区\tdz\t150\n",
        )
        .unwrap();
        let cfg = Config::new(&user, None);
        let list = cfg.list_phrases();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].code, "yx");
        assert_eq!(list[0].text, "hello@example.com");
        assert_eq!(list[0].weight, 200);

        // 编辑第一条
        let list2 = cfg
            .save_phrase(Some(list[0].id), "new@example.com", "yx", 300)
            .unwrap();
        assert_eq!(list2.len(), 2);
        assert_eq!(list2[0].text, "new@example.com");
        assert_eq!(list2[0].weight, 300);

        // 新增一条
        let list3 = cfg.save_phrase(None, "谢谢支持", "xx", 120).unwrap();
        assert_eq!(list3.len(), 3);
        assert_eq!(list3[2].code, "xx");

        // 删除第二条并确认注释完整保留
        let list4 = cfg.delete_phrase(list3[1].id).unwrap();
        assert_eq!(list4.len(), 2);
        let raw = std::fs::read_to_string(user.join("custom_phrase.txt")).unwrap();
        assert!(raw.contains("# 头部注释"));
        assert!(raw.contains("# 中间注释"));
    }

    #[test]
    fn appearance_layout_page_size_presets_and_fuzzy_defaults() {
        let user = tmp("look");
        let cfg = Config::new(&user, None);
        let a = cfg.appearance();
        assert!(a.horizontal);
        assert_eq!(a.page_size, 0);
        assert!(!a.follow_system);
        assert_eq!(a.presets.len(), 5);

        cfg.set_horizontal(false).unwrap();
        cfg.set_page_size(8).unwrap();
        cfg.set_follow_system(true).unwrap();
        cfg.apply_preset("midnight").unwrap();

        let a2 = cfg.appearance();
        assert!(!a2.horizontal);
        assert_eq!(a2.page_size, 8);
        assert!(a2.follow_system);
        assert_eq!(a2.colors[0], "#1c1f26");
        assert_eq!(a2.colors[1], "#3b82f6");

        let f = cfg.fuzzy();
        assert_eq!(f.get("zh_z").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(f.get("f_h").and_then(|v| v.as_bool()), Some(false));
    }
}
