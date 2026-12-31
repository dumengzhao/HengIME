//! 阶段 4：纯 Rust `heng-engine` 在 `heng-core` 中的原生后端适配器。
//!
//! 实现与 `librime` 后端完全同构的全部能力（会话、按键、分页、选词、状态、选项、
//! 光标、YAML 配置读取与 map 遍历、用户词库同步与热重部署），在 `Native` 模式下零 C++ FFI 调用。

use std::collections::HashMap;
use std::ffi::CString;
use std::os::raw::{c_int, c_void};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, RwLock};

use heng_engine::{
    AsciiComposerConfig, AsciiSwitchStyle, FuzzyConfig, InputScheme, KeyBinding, NativeEngine,
    NativeEngineConfig, Session as NativeSession,
};

use super::{
    Candidate, ContextSnapshot, EngineConfig, EngineError, RimeConfig, RimeConfigIterator,
    RimeSessionId, StatusSnapshot,
};
use crate::LockExt;

pub(super) struct NativeBackend {
    engine: NativeEngine,
    schemas: RwLock<Vec<(String, String)>>,
    next_session_id: AtomicUsize,
    sessions: Mutex<HashMap<RimeSessionId, NativeSession>>,
    next_config_id: AtomicUsize,
    configs: Mutex<HashMap<usize, serde_yaml::Value>>,
    shared_dir: Option<PathBuf>,
    user_dir: PathBuf,
}

struct NativeMapIter {
    keys: Vec<CString>,
    paths: Vec<CString>,
    cur: usize,
}

/// 从 `default.yaml` / `default.custom.yaml` 一次性解析原生引擎所需的全部运行时配置：
/// 方案列表、默认活跃方案（支持全拼 + 全 7 种双拼）、每页候选数与快捷键绑定。
struct ParsedRuntimeConfig {
    schemas: Vec<(String, String)>,
    active_scheme: InputScheme,
    page_size: usize,
    key_bindings: Vec<KeyBinding>,
    ascii_composer: AsciiComposerConfig,
}

fn parse_runtime_config(shared_dir: Option<&Path>, user_dir: &Path) -> ParsedRuntimeConfig {
    let default_yaml = load_merged_yaml("default", shared_dir, user_dir);

    let page_size = yaml_get_path(&default_yaml, "menu/page_size")
        .and_then(|v| v.as_u64())
        .filter(|&ps| (1..=10).contains(&ps))
        .map(|ps| ps as usize)
        .unwrap_or(5);

    // 解析 schema_list：保留原生引擎支持的全部方案（全拼 + 7 种双拼）
    let mut schemas: Vec<(String, String)> = Vec::new();
    let mut active_scheme = InputScheme::Quanpin;
    let mut active_set = false;

    if let Some(serde_yaml::Value::Sequence(seq)) = yaml_get_path(&default_yaml, "schema_list") {
        for item in seq {
            let Some(id) = item
                .get(serde_yaml::Value::String("schema".to_string()))
                .and_then(|v| v.as_str())
            else {
                continue;
            };
            let Some(scheme) = InputScheme::from_schema_id(id) else {
                continue;
            };
            if !active_set {
                active_scheme = scheme;
                active_set = true;
            }
            if !schemas.iter().any(|(existing, _)| existing == id) {
                let name = read_schema_display_name(id, shared_dir, user_dir)
                    .unwrap_or_else(|| scheme.display_name().to_string());
                schemas.push((id.to_string(), name));
            }
        }
    }
    if schemas.is_empty() {
        schemas.push((
            InputScheme::Quanpin.schema_id().to_string(),
            InputScheme::Quanpin.display_name().to_string(),
        ));
    }

    // 移动端持久化方案选择（<user_dir>/heng_schema.txt），跨重启与 iOS App Group 进程共享
    if let Ok(saved) = std::fs::read_to_string(user_dir.join("heng_schema.txt")) {
        if let Some(scheme) = InputScheme::from_schema_id(saved.trim()) {
            active_scheme = scheme;
        }
    }

    // 解析 key_binder/bindings：若未配置则使用与设置页一致的默认预设
    let bindings_val = yaml_get_path(&default_yaml, "key_binder/bindings")
        .cloned()
        .unwrap_or_else(|| heng_dict::key_bindings::build_bindings(0, 0, 0));
    let key_bindings = parse_key_bindings(&bindings_val);

    // 解析 ascii_composer（Shift / Control / Caps Lock 中英与大小写切换）
    let ascii_composer = parse_ascii_composer(&default_yaml);

    ParsedRuntimeConfig {
        schemas,
        active_scheme,
        page_size,
        key_bindings,
        ascii_composer,
    }
}

fn parse_ascii_composer(default_yaml: &serde_yaml::Value) -> AsciiComposerConfig {
    let mut cfg = AsciiComposerConfig::default();
    if let Some(b) = yaml_get_path(default_yaml, "ascii_composer/good_old_caps_lock")
        .and_then(|v| v.as_bool())
    {
        cfg.good_old_caps_lock = b;
    }
    if let Some(serde_yaml::Value::Mapping(m)) =
        yaml_get_path(default_yaml, "ascii_composer/switch_key")
    {
        for (k, v) in m {
            let Some(ks) = k.as_str() else { continue };
            let Some(vs) = v.as_str() else { continue };
            let Some(kc) = AsciiComposerConfig::parse_key_name(ks) else {
                continue;
            };
            let Some(style) = AsciiSwitchStyle::parse(vs) else {
                continue;
            };
            if let Some(slot) = cfg.switch_key.iter_mut().find(|(existing, _)| *existing == kc) {
                slot.1 = style;
            } else {
                cfg.switch_key.push((kc, style));
            }
        }
    }
    cfg
}

fn read_schema_display_name(
    schema_id: &str,
    shared_dir: Option<&Path>,
    user_dir: &Path,
) -> Option<String> {
    let val = load_merged_yaml(&format!("{schema_id}.schema"), shared_dir, user_dir);
    let name = yaml_get_path(&val, "schema/name")?.as_str()?.trim();
    if name.is_empty() {
        None
    } else {
        Some(format!("{name} (Native)"))
    }
}

fn parse_key_bindings(val: &serde_yaml::Value) -> Vec<KeyBinding> {
    let Some(serde_yaml::Value::Sequence(seq)) = Some(val) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(seq.len());
    for item in seq {
        let serde_yaml::Value::Mapping(m) = item else {
            continue;
        };
        let get = |k: &str| {
            m.get(serde_yaml::Value::String(k.to_string()))
                .and_then(|v| v.as_str())
        };
        let Some(when) = get("when") else { continue };
        let Some(accept) = get("accept") else { continue };
        if let Some(kb) = KeyBinding::parse(when, accept, get("toggle"), get("send")) {
            out.push(kb);
        }
    }
    out
}

#[inline]
fn sync_feature_flags(sess: &mut NativeSession) {
    let en = crate::global::english_priority_enabled();
    let em = crate::global::emoji_candidates_enabled();
    let typo = crate::global::typo_correction_enabled();
    let fuzzy = crate::global::fuzzy_config();
    if sess.get_option("english_priority") != en {
        sess.set_option("english_priority", en);
    }
    if sess.get_option("emoji") != em {
        sess.set_option("emoji", em);
    }
    if sess.enable_typo() != typo {
        sess.set_enable_typo(typo);
    }
    if sess.fuzzy() != fuzzy {
        sess.set_fuzzy(fuzzy);
    }
}

impl NativeBackend {
    pub(super) fn new(config: &EngineConfig) -> Result<Self, EngineError> {
        let parsed = parse_runtime_config(config.shared_data_dir.as_deref(), &config.user_data_dir);
        let mut ncfg =
            NativeEngineConfig::new(config.shared_data_dir.clone(), config.user_data_dir.clone());
        ncfg.page_size = parsed.page_size;
        ncfg.scheme = parsed.active_scheme;
        ncfg.key_bindings = parsed.key_bindings;
        ncfg.ascii_composer = parsed.ascii_composer;
        ncfg.fuzzy = crate::global::fuzzy_config();

        let engine = NativeEngine::open(ncfg).map_err(EngineError::Io)?;
        Ok(Self {
            engine,
            schemas: RwLock::new(parsed.schemas),
            next_session_id: AtomicUsize::new(1),
            sessions: Mutex::new(HashMap::new()),
            next_config_id: AtomicUsize::new(1),
            configs: Mutex::new(HashMap::new()),
            shared_dir: config.shared_data_dir.clone(),
            user_dir: config.user_data_dir.clone(),
        })
    }

    pub(super) fn version(&self) -> Option<String> {
        Some(self.engine.version().to_string())
    }

    pub(super) fn schema_list(&self) -> Vec<(String, String)> {
        self.schemas
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(super) fn select_schema(
        &self,
        id: RimeSessionId,
        schema_id: &str,
    ) -> Result<bool, EngineError> {
        let Some(scheme) = InputScheme::from_schema_id(schema_id) else {
            return Ok(false);
        };
        let mut map = self.sessions.lock_unpoisoned();
        let sess = map.get_mut(&id).ok_or(EngineError::SessionNotFound(id))?;
        sess.set_scheme(scheme);
        self.engine.set_scheme(scheme);
        let _ = std::fs::write(self.user_dir.join("heng_schema.txt"), scheme.schema_id());
        Ok(true)
    }

    pub(super) fn select_default_schema(&self, schema_id: &str) -> bool {
        let Some(scheme) = InputScheme::from_schema_id(schema_id) else {
            return false;
        };
        self.engine.set_scheme(scheme);
        let mut map = self.sessions.lock_unpoisoned();
        for sess in map.values_mut() {
            sess.set_scheme(scheme);
        }
        let _ = std::fs::write(self.user_dir.join("heng_schema.txt"), scheme.schema_id());
        true
    }

    pub(super) fn create_session_id(&self) -> RimeSessionId {
        let id = self.next_session_id.fetch_add(1, Ordering::Relaxed);
        let mut sess = self.engine.create_session();
        sync_feature_flags(&mut sess);
        self.sessions.lock_unpoisoned().insert(id, sess);
        id
    }

    pub(super) fn destroy_session(&self, id: RimeSessionId) {
        self.sessions.lock_unpoisoned().remove(&id);
    }

    pub(super) fn reload_schema(&self, id: RimeSessionId) -> Result<(), EngineError> {
        let mut map = self.sessions.lock_unpoisoned();
        let Some(old) = map.get(&id) else {
            return Err(EngineError::SessionNotFound(id));
        };
        let opts = old.options().clone();
        let mut fresh = self.engine.create_session();
        fresh.set_option("ascii_mode", opts.ascii_mode);
        fresh.set_option("ascii_punct", opts.ascii_punct);
        fresh.set_option("full_shape", opts.full_shape);
        fresh.set_option("traditionalization", opts.traditionalization);
        sync_feature_flags(&mut fresh);
        map.insert(id, fresh);
        Ok(())
    }

    pub(super) fn redeploy(&self) {
        let parsed = parse_runtime_config(self.shared_dir.as_deref(), &self.user_dir);
        let active_scheme = parsed.active_scheme;
        self.engine.update_runtime_config(
            active_scheme,
            parsed.page_size,
            parsed.key_bindings,
            parsed.ascii_composer,
            None,
        );
        *self.schemas.write().unwrap_or_else(|e| e.into_inner()) = parsed.schemas;
        let _ = self.engine.redeploy();
        let bindings = self.engine.key_bindings_arc();
        let ascii_composer = self.engine.ascii_composer_arc();
        let new_aux = self.engine.aux();
        let mut map = self.sessions.lock_unpoisoned();
        for sess in map.values_mut() {
            sess.set_scheme(active_scheme);
            sess.set_page_size(parsed.page_size);
            sess.set_key_bindings(bindings.clone());
            sess.set_ascii_composer(ascii_composer.clone());
            sess.set_aux(new_aux.clone());
            sync_feature_flags(sess);
        }
    }

    pub(super) fn reload_aux(&self) {
        let new_aux = self.engine.reload_aux();
        let mut map = self.sessions.lock_unpoisoned();
        for sess in map.values_mut() {
            sess.set_aux(new_aux.clone());
        }
    }

    pub(super) fn set_fuzzy(&self, fuzzy: FuzzyConfig) {
        self.engine.set_fuzzy(fuzzy);
        let mut map = self.sessions.lock_unpoisoned();
        for sess in map.values_mut() {
            sess.set_fuzzy(fuzzy);
        }
    }

    pub(super) fn set_page_size(&self, page_size: usize) {
        let ps = page_size.clamp(1, 10);
        self.engine.set_page_size(ps);
        let mut map = self.sessions.lock_unpoisoned();
        for sess in map.values_mut() {
            sess.set_page_size(ps);
        }
    }

    pub(super) fn flush(&self) {
        let _ = self.engine.flush();
    }

    pub(super) fn finalize(&self) {
        let _ = self.engine.flush();
    }

    pub(super) fn process_key(
        &self,
        id: RimeSessionId,
        keycode: c_int,
        modifier: c_int,
    ) -> Result<bool, EngineError> {
        let mut map = self.sessions.lock_unpoisoned();
        let sess = map.get_mut(&id).ok_or(EngineError::SessionNotFound(id))?;
        sync_feature_flags(sess);
        Ok(sess.process_key(keycode, modifier))
    }

    pub(super) fn simulate_key_sequence(
        &self,
        id: RimeSessionId,
        seq: &str,
    ) -> Result<bool, EngineError> {
        let mut map = self.sessions.lock_unpoisoned();
        let sess = map.get_mut(&id).ok_or(EngineError::SessionNotFound(id))?;
        sync_feature_flags(sess);
        Ok(sess.simulate_key_sequence(seq))
    }

    pub(super) fn get_context(&self, id: RimeSessionId) -> Result<ContextSnapshot, EngineError> {
        let mut map = self.sessions.lock_unpoisoned();
        let sess = map.get_mut(&id).ok_or(EngineError::SessionNotFound(id))?;
        sync_feature_flags(sess);
        let ps = sess.page_size();
        let page_slice = sess.page_candidates_slice();
        let candidates: Vec<Candidate> = page_slice
            .iter()
            .map(|c| Candidate {
                text: c.text.clone(),
                comment: c.comment.clone(),
                fallback: c.comment.as_deref() == Some("原样上屏"),
                commit_text: None,
            })
            .collect();
        let select_keys: String = (1..=ps.min(9))
            .map(|i| char::from(b'0' + i as u8))
            .collect();
        let select_labels: Vec<String> = (1..=candidates.len())
            .map(|i| i.to_string())
            .collect();
        let full_preedit = sess.full_preedit();
        let cursor_pos = full_preedit.len() as i32;

        Ok(ContextSnapshot {
            preedit: full_preedit,
            cursor_pos,
            sel_start: 0,
            sel_end: cursor_pos,
            page_size: ps as i32,
            page_no: sess.page_no() as i32,
            is_last_page: sess.is_last_page(),
            highlighted: sess.highlighted() as i32,
            select_keys,
            candidates,
            select_labels,
            commit_text_preview: sess.commit_text_preview(),
            order: Vec::new(),
        })
    }

    /// O(1) 零翻页、零冗余拷贝直取全部候选。
    pub(super) fn get_all_candidates(
        &self,
        id: RimeSessionId,
    ) -> Result<(Vec<String>, i32), EngineError> {
        let mut map = self.sessions.lock_unpoisoned();
        let sess = map.get_mut(&id).ok_or(EngineError::SessionNotFound(id))?;
        sync_feature_flags(sess);
        let all: Vec<String> = sess
            .all_candidates()
            .iter()
            .filter(|c| !c.text.is_empty())
            .take(60)
            .map(|c| c.text.clone())
            .collect();
        Ok((all, sess.page_size() as i32))
    }

    /// O(1) 零翻页、零冗余拷贝直取横条候选列表。
    pub(super) fn get_bar_candidates(
        &self,
        id: RimeSessionId,
        want: usize,
        include_predictions: bool,
    ) -> Result<(Vec<String>, i32, i32), EngineError> {
        let mut map = self.sessions.lock_unpoisoned();
        let sess = map.get_mut(&id).ok_or(EngineError::SessionNotFound(id))?;
        sync_feature_flags(sess);
        if include_predictions && !sess.is_composing() {
            let mut words = sess.next_words();
            words.truncate(want);
            return Ok((words, 0, 0));
        }
        let ps = sess.page_size();
        let hl_global = (sess.page_no() * ps + sess.highlighted()) as i32;
        let limit = want.max((sess.page_no() + 2) * ps);
        let items: Vec<String> = sess
            .all_candidates()
            .iter()
            .filter(|c| !c.text.is_empty())
            .take(limit)
            .map(|c| c.text.clone())
            .collect();
        Ok((items, hl_global, 0))
    }

    pub(super) fn get_t9_syllables(&self, id: RimeSessionId) -> Vec<String> {
        let map = self.sessions.lock_unpoisoned();
        map.get(&id)
            .map(|s| s.t9_syllables().to_vec())
            .unwrap_or_default()
    }

    pub(super) fn pin_t9_syllable(&self, id: RimeSessionId, syl: &str) -> Result<bool, EngineError> {
        let mut map = self.sessions.lock_unpoisoned();
        let sess = map.get_mut(&id).ok_or(EngineError::SessionNotFound(id))?;
        Ok(sess.pin_t9_syllable(syl))
    }

    pub(super) fn get_commit(&self, id: RimeSessionId) -> Result<String, EngineError> {
        let mut map = self.sessions.lock_unpoisoned();
        let sess = map.get_mut(&id).ok_or(EngineError::SessionNotFound(id))?;
        let text = sess.take_commit().unwrap_or_default();
        if !text.is_empty() {
            crate::sync::record_commit(text.chars().count());
        }
        Ok(text)
    }

    pub(super) fn get_status(&self, id: RimeSessionId) -> Result<StatusSnapshot, EngineError> {
        let map = self.sessions.lock_unpoisoned();
        let sess = map.get(&id).ok_or(EngineError::SessionNotFound(id))?;
        let opts = sess.options();
        let scheme = sess.scheme();
        Ok(StatusSnapshot {
            schema_id: scheme.schema_id().to_string(),
            schema_name: scheme.display_name().to_string(),
            is_disabled: false,
            is_composing: sess.is_composing(),
            is_ascii_mode: opts.ascii_mode,
            is_full_shape: opts.full_shape,
            is_simplified: !opts.traditionalization,
            is_traditional: opts.traditionalization,
            is_ascii_punct: opts.ascii_punct,
        })
    }

    pub(super) fn clear_composition(&self, id: RimeSessionId) -> Result<(), EngineError> {
        let mut map = self.sessions.lock_unpoisoned();
        let sess = map.get_mut(&id).ok_or(EngineError::SessionNotFound(id))?;
        sess.clear();
        Ok(())
    }

    pub(super) fn reset_context(&self, id: RimeSessionId) {
        if let Some(sess) = self.sessions.lock_unpoisoned().get_mut(&id) {
            sess.reset_context();
        }
    }

    pub(super) fn select_candidate_on_current_page(
        &self,
        id: RimeSessionId,
        index: usize,
    ) -> Result<bool, EngineError> {
        let mut map = self.sessions.lock_unpoisoned();
        let sess = map.get_mut(&id).ok_or(EngineError::SessionNotFound(id))?;
        Ok(sess.select_on_current_page(index))
    }

    pub(super) fn select_candidate_global(
        &self,
        id: RimeSessionId,
        index: usize,
    ) -> Result<bool, EngineError> {
        let mut map = self.sessions.lock_unpoisoned();
        let sess = map.get_mut(&id).ok_or(EngineError::SessionNotFound(id))?;
        if !sess.is_composing() {
            return Ok(sess.select_next_word(index));
        }
        if !sess.highlight_global(index) {
            return Ok(false);
        }
        let page_idx = sess.highlighted();
        Ok(sess.select_on_current_page(page_idx))
    }

    pub(super) fn highlight_candidate_on_current_page(
        &self,
        id: RimeSessionId,
        index: usize,
    ) -> Result<bool, EngineError> {
        let mut map = self.sessions.lock_unpoisoned();
        let sess = map.get_mut(&id).ok_or(EngineError::SessionNotFound(id))?;
        Ok(sess.highlight_on_current_page(index))
    }

    pub(super) fn highlight_candidate(
        &self,
        id: RimeSessionId,
        index: usize,
    ) -> Result<bool, EngineError> {
        let mut map = self.sessions.lock_unpoisoned();
        let sess = map.get_mut(&id).ok_or(EngineError::SessionNotFound(id))?;
        Ok(sess.highlight_global(index))
    }

    pub(super) fn change_page(
        &self,
        id: RimeSessionId,
        backward: bool,
    ) -> Result<bool, EngineError> {
        let mut map = self.sessions.lock_unpoisoned();
        let sess = map.get_mut(&id).ok_or(EngineError::SessionNotFound(id))?;
        Ok(sess.change_page(backward))
    }

    pub(super) fn set_option(
        &self,
        id: RimeSessionId,
        option: &str,
        value: bool,
    ) -> Result<(), EngineError> {
        let mut map = self.sessions.lock_unpoisoned();
        let sess = map.get_mut(&id).ok_or(EngineError::SessionNotFound(id))?;
        sess.set_option(option, value);
        Ok(())
    }

    pub(super) fn get_option(
        &self,
        id: RimeSessionId,
        option: &str,
    ) -> Result<bool, EngineError> {
        let map = self.sessions.lock_unpoisoned();
        let sess = map.get(&id).ok_or(EngineError::SessionNotFound(id))?;
        Ok(sess.get_option(option))
    }

    pub(super) fn commit_composition(&self, id: RimeSessionId) -> Result<bool, EngineError> {
        let mut map = self.sessions.lock_unpoisoned();
        let sess = map.get_mut(&id).ok_or(EngineError::SessionNotFound(id))?;
        Ok(sess.commit_composition())
    }

    pub(super) fn get_input(&self, id: RimeSessionId) -> Result<String, EngineError> {
        let map = self.sessions.lock_unpoisoned();
        let sess = map.get(&id).ok_or(EngineError::SessionNotFound(id))?;
        Ok(sess.raw_input().to_string())
    }

    pub(super) fn get_caret_pos(&self, id: RimeSessionId) -> Result<usize, EngineError> {
        let map = self.sessions.lock_unpoisoned();
        let sess = map.get(&id).ok_or(EngineError::SessionNotFound(id))?;
        Ok(sess.caret_pos())
    }

    pub(super) fn set_caret_pos(
        &self,
        id: RimeSessionId,
        pos: usize,
    ) -> Result<(), EngineError> {
        let mut map = self.sessions.lock_unpoisoned();
        let sess = map.get_mut(&id).ok_or(EngineError::SessionNotFound(id))?;
        sess.set_caret_pos(pos);
        Ok(())
    }

    pub(super) fn sync_user_data(&self) -> Result<bool, EngineError> {
        self.engine
            .sync_user_data()
            .map(|_| true)
            .map_err(EngineError::Io)
    }

    pub(super) fn get_state_label_abbreviated(
        &self,
        option: &str,
        state: bool,
        abbreviated: bool,
    ) -> Option<String> {
        let label = match option {
            "ascii_mode" => {
                if state {
                    if abbreviated { "Ａ" } else { "英文" }
                } else if abbreviated {
                    "中"
                } else {
                    "中文"
                }
            }
            "traditionalization" => {
                if state {
                    if abbreviated { "繁" } else { "繁体" }
                } else if abbreviated {
                    "简"
                } else {
                    "简体"
                }
            }
            "full_shape" => {
                if state {
                    if abbreviated { "全" } else { "全角" }
                } else if abbreviated {
                    "半"
                } else {
                    "半角"
                }
            }
            "ascii_punct" => {
                if state { "$" } else { "¥" }
            }
            _ => return None,
        };
        Some(label.to_string())
    }

    // ---------- 原生 YAML 配置读取（兼容 librime RimeConfig 句柄语义） ----------

    pub(super) fn config_open(&self, config_id: &str) -> Result<RimeConfig, EngineError> {
        let val = load_merged_yaml(config_id, self.shared_dir.as_deref(), &self.user_dir);
        let cid = self.next_config_id.fetch_add(1, Ordering::Relaxed);
        self.configs.lock_unpoisoned().insert(cid, val);
        Ok(RimeConfig {
            ptr: cid as *mut c_void,
        })
    }

    pub(super) fn schema_open(&self, schema_id: &str) -> Result<RimeConfig, EngineError> {
        let name = format!("{schema_id}.schema");
        let val = load_merged_yaml(&name, self.shared_dir.as_deref(), &self.user_dir);
        let cid = self.next_config_id.fetch_add(1, Ordering::Relaxed);
        self.configs.lock_unpoisoned().insert(cid, val);
        Ok(RimeConfig {
            ptr: cid as *mut c_void,
        })
    }

    pub(super) fn config_close(&self, config: &mut RimeConfig) {
        let cid = config.ptr as usize;
        if cid != 0 {
            self.configs.lock_unpoisoned().remove(&cid);
            config.ptr = std::ptr::null_mut();
        }
    }

    pub(super) fn config_get_string(
        &self,
        config: &RimeConfig,
        key: &str,
        buf: &mut [u8],
    ) -> Option<usize> {
        let cid = config.ptr as usize;
        let map = self.configs.lock_unpoisoned();
        let root = map.get(&cid)?;
        let val = yaml_get_path(root, key)?;
        let s = match val {
            serde_yaml::Value::String(s) => s.clone(),
            serde_yaml::Value::Number(n) => n.to_string(),
            serde_yaml::Value::Bool(b) => b.to_string(),
            _ => return None,
        };
        let bytes = s.as_bytes();
        if buf.len() > bytes.len() {
            buf[..bytes.len()].copy_from_slice(bytes);
            buf[bytes.len()] = 0;
        }
        Some(bytes.len())
    }

    pub(super) fn config_get_int(&self, config: &RimeConfig, key: &str) -> Option<i32> {
        let cid = config.ptr as usize;
        let map = self.configs.lock_unpoisoned();
        let root = map.get(&cid)?;
        let val = yaml_get_path(root, key)?;
        val.as_i64()
            .map(|n| n as i32)
            .or_else(|| val.as_f64().map(|f| f as i32))
            .or_else(|| val.as_str().and_then(|s| s.parse::<i32>().ok()))
    }

    pub(super) fn config_get_bool(&self, config: &RimeConfig, key: &str) -> Option<bool> {
        let cid = config.ptr as usize;
        let map = self.configs.lock_unpoisoned();
        let root = map.get(&cid)?;
        let val = yaml_get_path(root, key)?;
        val.as_bool().or_else(|| match val.as_str() {
            Some("true" | "1" | "yes") => Some(true),
            Some("false" | "0" | "no") => Some(false),
            _ => None,
        })
    }

    pub(super) fn config_get_double(&self, config: &RimeConfig, key: &str) -> Option<f64> {
        let cid = config.ptr as usize;
        let map = self.configs.lock_unpoisoned();
        let root = map.get(&cid)?;
        let val = yaml_get_path(root, key)?;
        val.as_f64()
            .or_else(|| val.as_i64().map(|n| n as f64))
            .or_else(|| val.as_str().and_then(|s| s.parse::<f64>().ok()))
    }

    pub(super) unsafe fn config_begin_map(
        &self,
        config: &RimeConfig,
        key: &str,
        iter: *mut RimeConfigIterator,
    ) -> bool {
        if iter.is_null() {
            return false;
        }
        std::ptr::write_bytes(iter, 0, 1);
        let cid = config.ptr as usize;
        let map = self.configs.lock_unpoisoned();
        let Some(root) = map.get(&cid) else {
            return false;
        };
        let Some(serde_yaml::Value::Mapping(m)) = yaml_get_path(root, key) else {
            return false;
        };

        let mut keys = Vec::with_capacity(m.len());
        let mut paths = Vec::with_capacity(m.len());
        for (k, _) in m {
            let Some(ks) = k.as_str() else { continue };
            let path = if key.is_empty() {
                ks.to_string()
            } else {
                format!("{key}/{ks}")
            };
            if let (Ok(ck), Ok(cp)) = (CString::new(ks), CString::new(path)) {
                keys.push(ck);
                paths.push(cp);
            }
        }
        let state = Box::new(NativeMapIter { keys, paths, cur: 0 });
        (*iter).map = Box::into_raw(state) as *mut c_void;
        (*iter).index = -1;
        true
    }

    pub(super) unsafe fn config_next(&self, iter: *mut RimeConfigIterator) -> bool {
        if iter.is_null() || (*iter).map.is_null() {
            return false;
        }
        let state = &mut *((*iter).map as *mut NativeMapIter);
        if state.cur >= state.keys.len() {
            return false;
        }
        let idx = state.cur;
        (*iter).key = state.keys[idx].as_ptr();
        (*iter).path = state.paths[idx].as_ptr();
        (*iter).index = idx as c_int;
        state.cur += 1;
        true
    }

    pub(super) unsafe fn config_end(&self, iter: *mut RimeConfigIterator) {
        if iter.is_null() {
            return;
        }
        if !(*iter).map.is_null() {
            let _ = Box::from_raw((*iter).map as *mut NativeMapIter);
        }
        std::ptr::write_bytes(iter, 0, 1);
    }
}

/// 加载并合并 `<shared>/<id>.yaml` → `<user>/<id>.yaml` → `<user>/<id>.custom.yaml` 的 `patch:`。
fn load_merged_yaml(
    config_id: &str,
    shared_dir: Option<&Path>,
    user_dir: &Path,
) -> serde_yaml::Value {
    let mut root = serde_yaml::Value::Mapping(serde_yaml::Mapping::new());
    if let Some(shared) = shared_dir {
        let p = shared.join(format!("{config_id}.yaml"));
        if let Some(v) = read_yaml_file(&p) {
            merge_yaml(&mut root, v);
        }
    }
    let user_base = user_dir.join(format!("{config_id}.yaml"));
    if let Some(v) = read_yaml_file(&user_base) {
        merge_yaml(&mut root, v);
    }
    let custom = user_dir.join(format!("{config_id}.custom.yaml"));
    if let Some(serde_yaml::Value::Mapping(m)) = read_yaml_file(&custom) {
        if let Some(serde_yaml::Value::Mapping(patch)) =
            m.get(serde_yaml::Value::String("patch".to_string()))
        {
            for (k, v) in patch {
                if let Some(ks) = k.as_str() {
                    yaml_set_path(&mut root, ks, v.clone());
                }
            }
        }
    }
    root
}

fn read_yaml_file(path: &Path) -> Option<serde_yaml::Value> {
    let text = std::fs::read_to_string(path).ok()?;
    parse_yaml_tolerant(&text)
}

/// 兼容 `yaml-cpp` / Rime 的 YAML 解析：允许映射中出现重复键（例如 `squirrel.yaml`
/// 底部追加第二段 `preset_color_schemes:` 时）并按后者合并覆盖前者，
/// 避免 `serde_yaml::Value` 默认严格拒收重复键导致整份配置被静默丢弃。
fn parse_yaml_tolerant(text: &str) -> Option<serde_yaml::Value> {
    use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
    use std::fmt;

    struct MergingValue(serde_yaml::Value);

    impl<'de> Deserialize<'de> for MergingValue {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct MergingVisitor;

            impl<'de> Visitor<'de> for MergingVisitor {
                type Value = MergingValue;

                fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                    f.write_str("any YAML value")
                }

                fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
                    Ok(MergingValue(serde_yaml::Value::Bool(v)))
                }

                fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                    Ok(MergingValue(serde_yaml::Value::Number(v.into())))
                }

                fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                    Ok(MergingValue(serde_yaml::Value::Number(v.into())))
                }

                fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
                    Ok(MergingValue(serde_yaml::Value::Number(v.into())))
                }

                fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                    Ok(MergingValue(serde_yaml::Value::String(v.to_string())))
                }

                fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                    Ok(MergingValue(serde_yaml::Value::String(v)))
                }

                fn visit_none<E>(self) -> Result<Self::Value, E> {
                    Ok(MergingValue(serde_yaml::Value::Null))
                }

                fn visit_unit<E>(self) -> Result<Self::Value, E> {
                    Ok(MergingValue(serde_yaml::Value::Null))
                }

                fn visit_some<D: Deserializer<'de>>(
                    self,
                    deserializer: D,
                ) -> Result<Self::Value, D::Error> {
                    MergingValue::deserialize(deserializer)
                }

                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                    let mut vec = Vec::new();
                    while let Some(elem) = seq.next_element::<MergingValue>()? {
                        vec.push(elem.0);
                    }
                    Ok(MergingValue(serde_yaml::Value::Sequence(vec)))
                }

                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    let mut m = serde_yaml::Mapping::new();
                    while let Some((k, v)) = map.next_entry::<MergingValue, MergingValue>()? {
                        if let Some(existing) = m.get_mut(&k.0) {
                            merge_yaml(existing, v.0);
                        } else {
                            m.insert(k.0, v.0);
                        }
                    }
                    Ok(MergingValue(serde_yaml::Value::Mapping(m)))
                }
            }

            deserializer.deserialize_any(MergingVisitor)
        }
    }

    serde_yaml::from_str::<MergingValue>(text)
        .ok()
        .map(|mv| mv.0)
}

fn merge_yaml(dst: &mut serde_yaml::Value, src: serde_yaml::Value) {
    match (dst, src) {
        (serde_yaml::Value::Mapping(dm), serde_yaml::Value::Mapping(sm)) => {
            for (k, v) in sm {
                if let Some(existing) = dm.get_mut(&k) {
                    merge_yaml(existing, v);
                } else {
                    dm.insert(k, v);
                }
            }
        }
        (dst_slot, src_val) => *dst_slot = src_val,
    }
}

fn yaml_get_path<'a>(root: &'a serde_yaml::Value, path: &str) -> Option<&'a serde_yaml::Value> {
    let mut cur = root;
    if path.is_empty() {
        return Some(cur);
    }
    for seg in path.split('/') {
        if seg.is_empty() {
            continue;
        }
        match cur {
            serde_yaml::Value::Mapping(m) => {
                cur = m.get(serde_yaml::Value::String(seg.to_string()))?;
            }
            _ => return None,
        }
    }
    Some(cur)
}

fn yaml_set_path(root: &mut serde_yaml::Value, path: &str, val: serde_yaml::Value) {
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if segs.is_empty() {
        return;
    }
    let mut cur = root;
    for seg in &segs[..segs.len() - 1] {
        if !matches!(cur, serde_yaml::Value::Mapping(_)) {
            *cur = serde_yaml::Value::Mapping(serde_yaml::Mapping::new());
        }
        let serde_yaml::Value::Mapping(m) = cur else {
            return;
        };
        let key = serde_yaml::Value::String((*seg).to_string());
        if !m.contains_key(&key) {
            m.insert(key.clone(), serde_yaml::Value::Mapping(serde_yaml::Mapping::new()));
        }
        cur = m.get_mut(&key).unwrap();
    }
    if !matches!(cur, serde_yaml::Value::Mapping(_)) {
        *cur = serde_yaml::Value::Mapping(serde_yaml::Mapping::new());
    }
    if let serde_yaml::Value::Mapping(m) = cur {
        let key = serde_yaml::Value::String(segs[segs.len() - 1].to_string());
        if let Some(existing) = m.get_mut(&key) {
            merge_yaml(existing, val);
        } else {
            m.insert(key, val);
        }
    }
}

#[cfg(test)]
mod yaml_compat_tests {
    use super::*;

    #[test]
    fn parse_yaml_tolerant_merges_duplicate_top_level_keys() {
        let sample = r#"
keyboard_layout: default
style:
  inline_preedit: true
preset_color_schemes:
  aqua:
    name: Aqua
preset_color_schemes:
  heng_blue:
    name: Heng Blue
"#;
        let val = parse_yaml_tolerant(sample).expect("duplicate YAML keys must parse");
        assert_eq!(
            yaml_get_path(&val, "keyboard_layout").and_then(|v| v.as_str()),
            Some("default")
        );
        assert_eq!(
            yaml_get_path(&val, "style/inline_preedit").and_then(|v| v.as_bool()),
            Some(true)
        );
        assert_eq!(
            yaml_get_path(&val, "preset_color_schemes/aqua/name").and_then(|v| v.as_str()),
            Some("Aqua")
        );
        assert_eq!(
            yaml_get_path(&val, "preset_color_schemes/heng_blue/name").and_then(|v| v.as_str()),
            Some("Heng Blue")
        );
    }
}
