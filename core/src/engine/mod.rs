//! 衡输入法核心引擎封装（纯 Rust `heng-engine`）。
//!
//! - 所有按键/取态操作以裸 `RimeSessionId` 为参数放在 `Engine` 上，供 C ABI 与 HTTP 层经
//!   `global::SESSIONS` 调用；`Session` 是给纯 Rust 侧用的便利薄壳。
//! - 保留与旧版兼容的 `RimeSessionId` / `RimeConfig` / `RimeConfigIterator` ABI 类型定义，
//!   使桌面/移动端 C ABI 符号与头文件零破坏性变更。

mod native;

use std::os::raw::{c_char, c_int, c_void};
use std::path::{Path, PathBuf};

/// 会话标识（0 表示无效会话）
pub type RimeSessionId = usize;

/// 配置句柄（纯 Rust YAML 配置表句柄；C ABI 直通）
#[repr(C)]
pub struct RimeConfig {
    pub ptr: *mut c_void,
}

/// 配置 map 迭代器（C ABI `HengConfigIterator` 前 5 字段二进制兼容）
#[repr(C)]
pub struct RimeConfigIterator {
    pub list: *mut c_void,
    pub map: *mut c_void,
    pub index: c_int,
    pub key: *const c_char,
    pub path: *const c_char,
}

#[derive(Debug)]
pub enum EngineError {
    Io(std::io::Error),
    ApiMissing(&'static str),
    ApiCall(&'static str),
    NoSession,
    SessionNotFound(RimeSessionId),
}

impl std::fmt::Display for EngineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EngineError::Io(e) => write!(f, "IO 错误: {e}"),
            EngineError::ApiMissing(name) => write!(f, "引擎缺少接口 {name}"),
            EngineError::ApiCall(name) => write!(f, "引擎调用 {name} 失败"),
            EngineError::NoSession => write!(f, "创建会话失败"),
            EngineError::SessionNotFound(id) => write!(f, "会话不存在: {id}"),
        }
    }
}

impl std::error::Error for EngineError {}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct EngineConfig {
    pub shared_data_dir: Option<PathBuf>,
    pub user_data_dir: PathBuf,
    pub min_log_level: i32,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Candidate {
    pub text: String,
    pub comment: Option<String>,
    /// 引擎给不出候选时补的「原样上屏」项，选中即提交当前输入串
    #[serde(default, skip_serializing)]
    pub fallback: bool,
    /// 纠错/合成候选：选中后直接把这段文本上屏
    #[serde(default, skip_serializing)]
    pub commit_text: Option<String>,
}

/// 显示用拼音：音节空格换成上置短竖线（U+02C8），1 字符换 1 字符，光标偏移无需改。
pub fn display_preedit(preedit: &str) -> String {
    preedit.replace(' ', "ˈ")
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct ContextSnapshot {
    pub preedit: String,
    pub cursor_pos: i32,
    pub sel_start: i32,
    pub sel_end: i32,
    pub page_size: i32,
    pub page_no: i32,
    pub is_last_page: bool,
    pub highlighted: i32,
    pub select_keys: String,
    pub candidates: Vec<Candidate>,
    pub select_labels: Vec<String>,
    pub commit_text_preview: Option<String>,
    #[serde(skip)]
    pub order: Vec<Option<usize>>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct StatusSnapshot {
    pub schema_id: String,
    pub schema_name: String,
    pub is_disabled: bool,
    pub is_composing: bool,
    pub is_ascii_mode: bool,
    pub is_full_shape: bool,
    pub is_simplified: bool,
    pub is_traditional: bool,
    pub is_ascii_punct: bool,
}

/// 衡输入法核心引擎（100% 纯 Rust `heng-engine`，零 C++ 依赖）。
pub struct Engine {
    native: native::NativeBackend,
    user_data_dir: PathBuf,
    shared_data_dir: Option<PathBuf>,
}

unsafe impl Send for Engine {}
unsafe impl Sync for Engine {}

impl Engine {
    pub fn new(config: EngineConfig) -> Result<Engine, EngineError> {
        std::fs::create_dir_all(&config.user_data_dir).map_err(EngineError::Io)?;
        if let Some(dir) = &config.shared_data_dir {
            if !dir.is_dir() {
                std::fs::create_dir_all(dir).map_err(EngineError::Io)?;
            }
        }
        let native = native::NativeBackend::new(&config)?;
        Ok(Engine {
            native,
            user_data_dir: config.user_data_dir,
            shared_data_dir: config.shared_data_dir,
        })
    }

    /// 用户数据目录（选项持久化文件 `heng_options.yaml` 的落点）
    pub fn user_data_dir(&self) -> &Path {
        &self.user_data_dir
    }

    /// 共享数据目录（词库与工具面板静态数据源）
    pub fn shared_data_dir(&self) -> Option<&Path> {
        self.shared_data_dir.as_deref()
    }

    /// 重新部署（配置或词库变更后调用）。
    pub fn redeploy_async(&self) -> bool {
        self.native.redeploy();
        true
    }

    /// 兼容旧异步接口的空等待方法（纯 Rust 部署已同步完成）。
    pub fn join_maintenance(&self) {}

    /// 切换指定会话的活动方案（支持全拼 `rime_ice` 及全 7 种双拼方案）。
    pub fn select_schema(&self, id: RimeSessionId, schema_id: &str) -> Result<bool, EngineError> {
        self.native.select_schema(id, schema_id)
    }

    /// 设置默认方案并同步到全部已有会话（供移动端设置页切换全拼/双拼并持久化）。
    pub fn select_default_schema(&self, schema_id: &str) -> bool {
        self.native.select_default_schema(schema_id)
    }

    /// 刷盘用户词库（不销毁引擎；供移动端后台/退出前落盘 WAL）。
    pub fn flush(&self) {
        self.native.flush();
    }

    /// T9 九键左侧拼音筛选栏的候选音节列表。
    pub fn get_t9_syllables(&self, id: RimeSessionId) -> Vec<String> {
        self.native.get_t9_syllables(id)
    }

    /// 锁定 T9 九键左侧栏选中的拼音音节。
    pub fn pin_t9_syllable(&self, id: RimeSessionId, syl: &str) -> Result<bool, EngineError> {
        self.native.pin_t9_syllable(id, syl)
    }

    /// 原位重建会话（同一个方案 id 重新应用配置，会话 id 不变）。
    pub fn reload_schema(&self, id: RimeSessionId) -> Result<(), EngineError> {
        self.native.reload_schema(id)
    }

    pub fn redeploy(&self) {
        self.native.redeploy();
    }

    /// 轻量热重载自定义短语及辅助资产（免重编 `.hdict`，毫秒级生效）。
    pub fn reload_aux(&self) {
        self.native.reload_aux();
    }

    /// 热更新模糊音配置并即时同步至全部活动会话。
    pub fn set_fuzzy(&self, fuzzy: heng_engine::FuzzyConfig) {
        self.native.set_fuzzy(fuzzy);
    }

    /// 热更新每页候选数并即时同步至全部活动会话。
    pub fn set_page_size(&self, page_size: usize) {
        self.native.set_page_size(page_size);
    }

    pub fn create_session(&self) -> Result<Session<'_>, EngineError> {
        let id = self.native.create_session_id();
        Ok(Session {
            engine: self,
            id,
            closed: false,
        })
        .inspect(|_| {
            crate::sync::notify_session_started();
        })
    }

    /// 直接销毁一个会话（供会话注册表使用，不经过 [`Session`]）。
    pub(crate) fn destroy_session(&self, id: RimeSessionId) {
        self.native.destroy_session(id);
    }

    pub fn version(&self) -> Option<String> {
        self.native.version()
    }

    /// 进程退出前调用，落盘用户词库。
    pub fn finalize(&self) {
        self.native.finalize();
    }

    pub fn schema_list(&self) -> Vec<(String, String)> {
        self.native.schema_list()
    }

    // ---------- 裸会话 ID 操作（C ABI / HTTP 层使用） ----------

    pub fn process_key(
        &self,
        id: RimeSessionId,
        keycode: c_int,
        modifier: c_int,
    ) -> Result<bool, EngineError> {
        self.native.process_key(id, keycode, modifier)
    }

    pub fn simulate_key_sequence(
        &self,
        id: RimeSessionId,
        key_sequence: &str,
    ) -> Result<bool, EngineError> {
        self.native.simulate_key_sequence(id, key_sequence)
    }

    pub fn get_context(&self, id: RimeSessionId) -> Result<ContextSnapshot, EngineError> {
        self.native.get_context(id)
    }

    /// 取回并消费已产生的上屏文本。空字符串表示本次调用无上屏内容。
    pub fn get_commit(&self, id: RimeSessionId) -> Result<String, EngineError> {
        self.native.get_commit(id)
    }

    pub fn get_status(&self, id: RimeSessionId) -> Result<StatusSnapshot, EngineError> {
        self.native.get_status(id)
    }

    pub fn clear_composition(&self, id: RimeSessionId) -> Result<(), EngineError> {
        self.native.clear_composition(id)
    }

    /// 选中当前页第 `index` 个候选。
    pub fn select_candidate_on_current_page(
        &self,
        id: RimeSessionId,
        index: usize,
    ) -> Result<bool, EngineError> {
        self.native.select_candidate_on_current_page(id, index)
    }

    /// 收集全部候选词（自绘候选窗「展开更多」用）。返回 `(候选文本列表, 每页条数)`。
    pub fn get_all_candidates(
        &self,
        id: RimeSessionId,
    ) -> Result<(Vec<String>, i32), EngineError> {
        self.native.get_all_candidates(id)
    }

    /// 单行横条候选。返回 `(候选列表, 高亮全局序号, 列表首项全局序号)`。
    pub fn get_bar_candidates(
        &self,
        id: RimeSessionId,
        want: usize,
    ) -> Result<(Vec<String>, i32, i32), EngineError> {
        self.native.get_bar_candidates(id, want, false)
    }

    pub(crate) fn get_mobile_candidates(
        &self,
        id: RimeSessionId,
        want: usize,
    ) -> Result<(Vec<String>, i32, i32), EngineError> {
        self.native.get_bar_candidates(id, want, true)
    }

    pub(crate) fn reset_context(&self, id: RimeSessionId) {
        self.native.reset_context(id);
    }

    /// 选候选；当候选列表里只有「原样上屏」兜底项时，直接提交当前输入串。
    pub fn select_candidate_any(
        &self,
        id: RimeSessionId,
        index: usize,
        global: bool,
    ) -> Result<bool, EngineError> {
        if let Ok(snap) = self.get_context(id) {
            if snap.candidates.len() == 1 && snap.candidates[0].fallback {
                return self.commit_composition(id);
            }
        }
        if global {
            self.select_candidate_global(id, index)
        } else {
            self.select_candidate_on_current_page(id, index)
        }
    }

    /// 按全局序号选候选（跨页）。
    pub fn select_candidate_global(
        &self,
        id: RimeSessionId,
        index: usize,
    ) -> Result<bool, EngineError> {
        self.native.select_candidate_global(id, index)
    }

    /// 高亮当前页第 `index` 个候选（不提交；候选窗移动光标用）。
    pub fn highlight_candidate_on_current_page(
        &self,
        id: RimeSessionId,
        index: usize,
    ) -> Result<bool, EngineError> {
        self.native.highlight_candidate_on_current_page(id, index)
    }

    /// 高亮全局候选序号（跨页）。
    pub fn highlight_candidate(
        &self,
        id: RimeSessionId,
        index: usize,
    ) -> Result<bool, EngineError> {
        self.native.highlight_candidate(id, index)
    }

    /// 翻页（`backward = true` 向前）。
    pub fn change_page(&self, id: RimeSessionId, backward: bool) -> Result<bool, EngineError> {
        self.native.change_page(id, backward)
    }

    /// 设置会话选项（如 `ascii_mode` / `inline_preedit` / `traditionalization`）。
    pub fn set_option(
        &self,
        id: RimeSessionId,
        option: &str,
        value: bool,
    ) -> Result<(), EngineError> {
        self.native.set_option(id, option, value)
    }

    /// 读取会话选项。
    pub fn get_option(&self, id: RimeSessionId, option: &str) -> Result<bool, EngineError> {
        self.native.get_option(id, option)
    }

    /// 打开配置（如 `"weasel"`、`"default"`、`"heng"`）。
    pub fn config_open(&self, config_id: &str) -> Result<RimeConfig, EngineError> {
        self.native.config_open(config_id)
    }

    /// 关闭配置并释放句柄资源。
    pub fn config_close(&self, config: &mut RimeConfig) {
        self.native.config_close(config);
    }

    /// 读字符串。返回 `Some(len)`：`buf` 足够时已写入并含 NUL；不足时仅返回所需长度。
    pub fn config_get_string(
        &self,
        config: &RimeConfig,
        key: &str,
        buf: &mut [u8],
    ) -> Option<usize> {
        self.native.config_get_string(config, key, buf)
    }

    /// 读整数。`None` = 键不存在。
    pub fn config_get_int(&self, config: &RimeConfig, key: &str) -> Option<i32> {
        self.native.config_get_int(config, key)
    }

    /// 读布尔。`None` = 键不存在。
    pub fn config_get_bool(&self, config: &RimeConfig, key: &str) -> Option<bool> {
        self.native.config_get_bool(config, key)
    }

    /// 读浮点。`None` = 键不存在。
    pub fn config_get_double(&self, config: &RimeConfig, key: &str) -> Option<f64> {
        self.native.config_get_double(config, key)
    }

    /// 打开方案配置。
    pub fn schema_open(&self, schema_id: &str) -> Result<RimeConfig, EngineError> {
        self.native.schema_open(schema_id)
    }

    /// 开始遍历 map 的直属子键。
    ///
    /// # Safety
    /// `iter` 必须指向足够容纳 `RimeConfigIterator` 的可写内存。
    pub unsafe fn config_begin_map(
        &self,
        config: &RimeConfig,
        key: &str,
        iter: *mut RimeConfigIterator,
    ) -> bool {
        self.native.config_begin_map(config, key, iter)
    }

    /// # Safety
    /// `iter` 必须是 `begin_map`/`next` 链上的合法指针。
    pub unsafe fn config_next(&self, iter: *mut RimeConfigIterator) -> bool {
        self.native.config_next(iter)
    }

    /// # Safety
    /// `iter` 必须是 `begin_map`/`next` 链上的合法指针。
    pub unsafe fn config_end(&self, iter: *mut RimeConfigIterator) {
        self.native.config_end(iter);
    }

    /// 提交当前组合串（上屏原始输入或已转换文本）。
    pub fn commit_composition(&self, id: RimeSessionId) -> Result<bool, EngineError> {
        self.native.commit_composition(id)
    }

    /// 当前组合串的原始输入（如拼音串）。
    pub fn get_input(&self, id: RimeSessionId) -> Result<String, EngineError> {
        self.native.get_input(id)
    }

    /// 组合串内光标位置（UTF-8 字节偏移）。
    pub fn get_caret_pos(&self, id: RimeSessionId) -> Result<usize, EngineError> {
        self.native.get_caret_pos(id)
    }

    /// 设置组合串内光标位置（UTF-8 字节偏移）。
    pub fn set_caret_pos(&self, id: RimeSessionId, pos: usize) -> Result<(), EngineError> {
        self.native.set_caret_pos(id, pos)
    }

    /// 用户数据同步导出（兼容 Rime `sync/*.userdb.txt` 格式）。
    pub fn sync_user_data(&self) -> Result<bool, EngineError> {
        self.native.sync_user_data()
    }

    /// 同步用户数据（与 `sync_user_data` 等价，纯 Rust 同步执行）。
    pub fn sync_user_data_blocking(&self) -> Result<bool, EngineError> {
        self.native.sync_user_data()
    }

    /// 选项状态标签（`abbreviated=true` 取短标签，用于菜单栏图标）。
    pub fn get_state_label_abbreviated(
        &self,
        _id: RimeSessionId,
        option: &str,
        state: bool,
        abbreviated: bool,
    ) -> Option<String> {
        self.native
            .get_state_label_abbreviated(option, state, abbreviated)
    }
}

/// 输入会话便利薄壳：所有实际操作委托给 [`Engine`] 的裸 ID 方法。
pub struct Session<'e> {
    engine: &'e Engine,
    id: RimeSessionId,
    closed: bool,
}

impl Session<'_> {
    /// 本会话的裸会话 ID。
    pub fn rime_id(&self) -> RimeSessionId {
        self.id
    }

    /// 消费会话但不销毁，交出裸 ID（供会话注册表接管）。
    pub fn into_raw(mut self) -> RimeSessionId {
        self.closed = true;
        self.id
    }

    /// 模拟一段按键序列，如 `nihao`、`nihao{space}`、`abc{BackSpace}d`。
    pub fn simulate(&self, key_sequence: &str) -> bool {
        self.engine
            .simulate_key_sequence(self.id, key_sequence)
            .unwrap_or(false)
    }

    pub fn context(&self) -> Option<ContextSnapshot> {
        self.engine.get_context(self.id).ok()
    }

    pub fn commit_text(&self) -> Option<String> {
        match self.engine.get_commit(self.id) {
            Ok(text) if !text.is_empty() => Some(text),
            _ => None,
        }
    }

    pub fn status(&self) -> Option<StatusSnapshot> {
        self.engine.get_status(self.id).ok()
    }

    pub fn clear(&self) {
        let _ = self.engine.clear_composition(self.id);
    }

    pub fn select_on_current_page(&self, index: usize) -> bool {
        self.engine
            .select_candidate_on_current_page(self.id, index)
            .unwrap_or(false)
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        if !self.closed {
            self.engine.destroy_session(self.id);
            self.closed = true;
        }
    }
}

#[cfg(test)]
mod native_backend_tests {
    use super::*;

    #[test]
    fn native_backend_end_to_end_typing_learning_aux_config_and_sync() {
        let root = std::env::temp_dir().join(format!(
            "heng_core_native_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let shared = root.join("shared");
        let user = root.join("user");
        std::fs::create_dir_all(shared.join("cn_dicts")).unwrap();
        std::fs::create_dir_all(shared.join("en_dicts")).unwrap();
        std::fs::create_dir_all(shared.join("opencc")).unwrap();
        std::fs::create_dir_all(&user).unwrap();

        std::fs::write(
            shared.join("cn_dicts/8105.dict.yaml"),
            "---\nname: 8105\n...\n的\tde\t2000000000\n你\tni\t10000000\n好\thao\t8000000\n女\tnv\t5000000\n孩\thai\t4000000\n中\tzhong\t6000000\n国\tguo\t5000000\n",
        )
        .unwrap();
        std::fs::write(
            shared.join("cn_dicts/base.dict.yaml"),
            "---\nname: base\n...\n你好\tni hao\t332885\n女孩\tnv hai\t500470\n中国\tzhong guo\t1500000\n",
        )
        .unwrap();
        std::fs::write(
            shared.join("en_dicts/en.dict.yaml"),
            "---\nname: en\n...\nhello\thello\n",
        )
        .unwrap();
        std::fs::write(shared.join("en_dicts/cn_en.txt"), "T恤\ttxu\n").unwrap();
        std::fs::write(shared.join("opencc/emoji.txt"), "你好\t你好 👋\n").unwrap();
        std::fs::write(
            shared.join("weasel.yaml"),
            "style:\n  color_scheme: aqua\n  font_point: 14\n  inline_preedit: true\npreset_color_schemes:\n  aqua:\n    name: aqua\n  dark:\n    name: dark\n",
        )
        .unwrap();

        let cfg = EngineConfig {
            shared_data_dir: Some(shared.clone()),
            user_data_dir: user.clone(),
            min_log_level: 2,
        };
        let engine = Engine::new(cfg).unwrap();
        assert!(engine.version().unwrap().contains("heng-engine"));

        let sess = engine.create_session().unwrap();
        let sid = sess.rime_id();

        // 1. 拼音 + Emoji 滤镜 + 空格上屏 + UserDb 学习
        assert!(sess.simulate("nihao"));
        let ctx = sess.context().unwrap();
        assert_eq!(ctx.candidates[0].text, "你好");
        assert!(ctx.candidates.iter().any(|c| c.text == "👋"));
        assert!(sess.simulate("{space}"));
        assert_eq!(sess.commit_text().as_deref(), Some("你好"));

        // 刚提交一次「你好」，简拼 nh 立即顶到首位
        assert!(sess.simulate("nh"));
        assert_eq!(sess.context().unwrap().candidates[0].text, "你好");
        sess.clear();

        // 2. 英文与中英混输 + 计算器 + 金额大写 + Unicode
        assert!(sess.simulate("txu"));
        assert_eq!(sess.context().unwrap().candidates[0].text, "T恤");
        sess.clear();

        assert!(sess.simulate("cC6*7"));
        assert_eq!(sess.context().unwrap().candidates[0].text, "42");
        sess.clear();

        assert!(sess.simulate("R123.45"));
        assert_eq!(
            sess.context().unwrap().candidates[0].text,
            "壹佰贰拾叁元肆角伍分"
        );
        sess.clear();

        assert!(sess.simulate("U4e2d"));
        assert_eq!(sess.context().unwrap().candidates[0].text, "中");
        sess.clear();

        // 3. 简繁切换
        engine.set_option(sid, "traditionalization", true).unwrap();
        assert!(engine.get_status(sid).unwrap().is_traditional);
        assert!(sess.simulate("zhongguo"));
        assert_eq!(sess.context().unwrap().candidates[0].text, "中國");
        sess.clear();
        engine.set_option(sid, "traditionalization", false).unwrap();

        // 4. O(1) 横条候选与全部候选
        assert!(sess.simulate("ni"));
        let (all, ps) = engine.get_all_candidates(sid).unwrap();
        assert!(!all.is_empty() && ps == 5);
        let (bar, hl, base) = engine.get_bar_candidates(sid, 10).unwrap();
        assert!(!bar.is_empty() && hl == 0 && base == 0);
        sess.clear();

        // 5. YAML 配置与 map 遍历
        let mut wcfg = engine.config_open("weasel").unwrap();
        let mut buf = [0u8; 64];
        let n = engine
            .config_get_string(&wcfg, "style/color_scheme", &mut buf)
            .unwrap();
        assert_eq!(&buf[..n], b"aqua");
        assert_eq!(engine.config_get_int(&wcfg, "style/font_point"), Some(14));
        assert_eq!(
            engine.config_get_bool(&wcfg, "style/inline_preedit"),
            Some(true)
        );
        unsafe {
            let mut iter: RimeConfigIterator = std::mem::zeroed();
            assert!(engine.config_begin_map(&wcfg, "preset_color_schemes", &mut iter));
            let mut cnt = 0;
            while engine.config_next(&mut iter) {
                cnt += 1;
            }
            engine.config_end(&mut iter);
            assert_eq!(cnt, 2);
        }
        engine.config_close(&mut wcfg);

        // 6. Rime 兼容同步导出
        assert!(engine.sync_user_data_blocking().unwrap());
        assert!(user.join("sync/heng-native/rime_ice.userdb.txt").is_file());

        drop(sess);
        engine.finalize();
        let _ = std::fs::remove_dir_all(&root);
    }
}
