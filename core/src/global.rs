//! 进程级共享状态：全局引擎、会话注册表、操作锁。
//!
//! librime 的 api 表进程内唯一、会话操作不保证线程安全，因此：
//! - `Engine` 用 [`OnceLock`] 做单例
//! - 所有 librime 会话操作经 [`OP_LOCK`] 串行化（单次操作亚毫秒级，锁不构成瓶颈）

use crate::LockExt;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};

use crate::engine::{Engine, EngineConfig, EngineError, RimeSessionId};

static ENGINE: OnceLock<Engine> = OnceLock::new();

// ---- v6 行为统一层：传播策略、选项持久化、app_options ----
//
// 责任边界（docs/ROUTE-P.md §2）：前端不再各自实现「开关记住范围/按应用初始
// 选项」，全部收进 core。外壳只调 heng_set_option / heng_set_session_owner。

/// 开关传播策略（对齐 fcitx5-rime 的 SharedStatePolicy 三档 + Weasel 的 global_ascii）
pub const POLICY_PER_SESSION: i32 = 0; // 只作用于当前会话
pub const POLICY_PER_APP: i32 = 1; // 广播到同归属应用的全部会话
pub const POLICY_GLOBAL: i32 = 2; // 广播到全部会话

pub static PROPAGATION_POLICY: AtomicI32 = AtomicI32::new(POLICY_PER_SESSION);

/// 选项应用名单：跨重启记忆 + app_options 初始应用都只走这些选项
pub const APPLICABLE_OPTIONS: &[&str] = &[
    "ascii_mode",
    "full_shape",
    "simplification",
    // rime-ice 的简繁开关叫 traditionalization（开 = 繁体），
    // 与 squirrel 传统的 simplification 不是同一个键，两个都留着以便兼容不同方案
    "traditionalization",
    "ascii_punct",
];

/// 候选行为开关：core 自己用的功能位，不是 rime option。
/// 也存进 heng_options.yaml（键前缀 heng/ 区分），跨重启保留、改动即时生效。
pub const FEATURE_ENGLISH_PRIORITY: &str = "heng/english_priority";
pub const FEATURE_EMOJI_CANDIDATES: &str = "heng/emoji_candidates";
/// 原生引擎邻键换位纠错开关（默认关；开启后纠正 `wozneme` → `我怎么` 等快打手误，即时生效）
pub const FEATURE_TYPO_CORRECTION: &str = "heng/typo_correction";
/// 模糊音 8 组开关（存进 `heng_options.yaml`，改动即时生效）
pub const FEATURE_FUZZY_ZH_Z: &str = "heng/fuzzy_zh_z";
pub const FEATURE_FUZZY_CH_C: &str = "heng/fuzzy_ch_c";
pub const FEATURE_FUZZY_SH_S: &str = "heng/fuzzy_sh_s";
pub const FEATURE_FUZZY_L_N: &str = "heng/fuzzy_l_n";
pub const FEATURE_FUZZY_F_H: &str = "heng/fuzzy_f_h";
pub const FEATURE_FUZZY_AN_ANG: &str = "heng/fuzzy_an_ang";
pub const FEATURE_FUZZY_EN_ENG: &str = "heng/fuzzy_en_eng";
pub const FEATURE_FUZZY_IN_ING: &str = "heng/fuzzy_in_ing";

/// 热路径无锁缓存：供 NativeBackend / display override 每键零锁读取。
static CACHED_ENGLISH_PRIORITY: AtomicBool = AtomicBool::new(true);
static CACHED_EMOJI_CANDIDATES: AtomicBool = AtomicBool::new(true);
static CACHED_TYPO_CORRECTION: AtomicBool = AtomicBool::new(false);
/// 8 组模糊音位图（默认与 `FuzzyConfig::heng_default()` 一致：除 f_h 外全开 = 0b1110_1111）
static CACHED_FUZZY_BITS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0b1110_1111);

fn fuzzy_bit(key: &str) -> Option<u8> {
    match key {
        FEATURE_FUZZY_ZH_Z => Some(1 << 0),
        FEATURE_FUZZY_CH_C => Some(1 << 1),
        FEATURE_FUZZY_SH_S => Some(1 << 2),
        FEATURE_FUZZY_L_N => Some(1 << 3),
        FEATURE_FUZZY_F_H => Some(1 << 4),
        FEATURE_FUZZY_AN_ANG => Some(1 << 5),
        FEATURE_FUZZY_EN_ENG => Some(1 << 6),
        FEATURE_FUZZY_IN_ING => Some(1 << 7),
        _ => None,
    }
}

#[inline]
pub fn fuzzy_config() -> heng_engine::FuzzyConfig {
    let bits = CACHED_FUZZY_BITS.load(Ordering::Relaxed);
    heng_engine::FuzzyConfig {
        zh_z: (bits & (1 << 0)) != 0,
        ch_c: (bits & (1 << 1)) != 0,
        sh_s: (bits & (1 << 2)) != 0,
        l_n: (bits & (1 << 3)) != 0,
        f_h: (bits & (1 << 4)) != 0,
        an_ang: (bits & (1 << 5)) != 0,
        en_eng: (bits & (1 << 6)) != 0,
        in_ing: (bits & (1 << 7)) != 0,
    }
}

fn is_feature_key(key: &str) -> bool {
    key.starts_with("heng/")
}

#[inline]
pub fn english_priority_enabled() -> bool {
    CACHED_ENGLISH_PRIORITY.load(Ordering::Relaxed)
}

#[inline]
pub fn emoji_candidates_enabled() -> bool {
    CACHED_EMOJI_CANDIDATES.load(Ordering::Relaxed)
}

#[inline]
pub fn typo_correction_enabled() -> bool {
    CACHED_TYPO_CORRECTION.load(Ordering::Relaxed)
}

fn sync_cached_feature(key: &str, value: bool) {
    if key == FEATURE_ENGLISH_PRIORITY {
        CACHED_ENGLISH_PRIORITY.store(value, Ordering::Relaxed);
    } else if key == FEATURE_EMOJI_CANDIDATES {
        CACHED_EMOJI_CANDIDATES.store(value, Ordering::Relaxed);
    } else if key == FEATURE_TYPO_CORRECTION {
        CACHED_TYPO_CORRECTION.store(value, Ordering::Relaxed);
    } else if let Some(bit) = fuzzy_bit(key) {
        if value {
            CACHED_FUZZY_BITS.fetch_or(bit, Ordering::Relaxed);
        } else {
            CACHED_FUZZY_BITS.fetch_and(!bit, Ordering::Relaxed);
        }
    }
}

/// 功能开关取值（`heng/typo_correction` 与 `heng/fuzzy_f_h` 默认关；其余功能位默认开）
pub fn feature_enabled(key: &str) -> bool {
    let default_val = key != FEATURE_TYPO_CORRECTION && key != FEATURE_FUZZY_F_H;
    PERSISTED_OPTIONS
        .lock_unpoisoned()
        .get(key)
        .copied()
        .unwrap_or(default_val)
}

/// 持久化选项存储：新会话创建时应用初值；文件 <user_data_dir>/heng_options.yaml。
/// 手写平面 YAML（仅 bool 键值），不引新依赖。
static PERSISTED_OPTIONS: LazyLock<Mutex<BTreeMap<String, bool>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

fn options_file(engine: &Engine) -> PathBuf {
    engine.user_data_dir().join("heng_options.yaml")
}

/// 引擎初始化后调用：读持久化文件 + 从 heng.yaml 读传播策略初值。
/// 全部容错：缺文件/缺键都走默认值，不阻塞启动。
pub fn init_behavior_layer(engine: &Engine) {
    // 1. 选项持久化文件（形如 "  ascii_mode: true" 的平面键值）
    if let Ok(text) = std::fs::read_to_string(options_file(engine)) {
        let mut map = PERSISTED_OPTIONS.lock_unpoisoned();
        map.clear();
        for line in text.lines() {
            let line = line.trim();
            if let Some((k, v)) = line.split_once(':') {
                let k = k.trim();
                if k.is_empty() || k.starts_with('#') {
                    continue;
                }
                if let Some(b) = parse_bool(v.trim()) {
                    map.insert(k.to_string(), b);
                    sync_cached_feature(k, b);
                }
            }
        }
        // 启动时把持久化模糊音立即同步到引擎
        engine.set_fuzzy(fuzzy_config());
    }
    // 2. heng.yaml 的传播策略（config 组件只读 staging，Engine::new 已部署 heng.yaml）
    if let Ok(mut config) = engine.config_open("heng") {
        let mut buf = [0u8; 32];
        if let Some(len) = engine.config_get_string(&config, "propagation/policy", &mut buf) {
            let policy = std::str::from_utf8(&buf[..len]).unwrap_or("");
            let p = match policy.trim() {
                "per_app" => POLICY_PER_APP,
                "global" => POLICY_GLOBAL,
                _ => POLICY_PER_SESSION,
            };
            PROPAGATION_POLICY.store(p, Ordering::Relaxed);
        }
        engine.config_close(&mut config);
    }
}

fn parse_bool(v: &str) -> Option<bool> {
    match v {
        "true" | "1" | "yes" => Some(true),
        "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

fn save_persisted_options(engine: &Engine) {
    let map = PERSISTED_OPTIONS.lock_unpoisoned();
    let mut text = String::from("# HengIME 跨重启选项记忆（core 自动维护，勿手改）\noptions:\n");
    for (k, v) in map.iter() {
        text.push_str(&format!("  {k}: {v}\n"));
    }
    let path = options_file(engine);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&path, text);
}

/// 选项值变化（用户经 heng_set_option 触发）：名单内则更新存储并落盘
pub fn record_option_change(engine: &Engine, option: &str, value: bool) {
    if !APPLICABLE_OPTIONS.contains(&option) && !is_feature_key(option) {
        return;
    }
    sync_cached_feature(option, value);
    PERSISTED_OPTIONS
        .lock_unpoisoned()
        .insert(option.to_string(), value);
    save_persisted_options(engine);
}

/// 新会话初始状态：持久化选项 → app_options（后者覆盖前者，对齐 Weasel 语义）。
/// 调用方须持有 OP_LOCK。
pub fn apply_session_initial_state(engine: &Engine, rime_id: RimeSessionId, owner: Option<&str>) {
    // 1. 跨重启记忆
    let store = PERSISTED_OPTIONS.lock_unpoisoned().clone();
    for (name, value) in &store {
        // heng/ 开头的是 core 自己的功能开关，不能当 rime option 灌给会话
        if is_feature_key(name) {
            continue;
        }
        let _ = engine.set_option(rime_id, name, *value);
    }
    // 2. 按应用初始选项（app_options/<owner>/<option>，仅名单内选项）
    if let Some(app) = owner {
        if let Ok(mut config) = engine.config_open("heng") {
            for opt in APPLICABLE_OPTIONS {
                if let Some(v) =
                    engine.config_get_bool(&config, &format!("app_options/{app}/{opt}"))
                {
                    let _ = engine.set_option(rime_id, opt, v);
                }
            }
            engine.config_close(&mut config);
        }
    }
}

/// 开关传播：按策略把一次 set_option 广播到其它会话。调用方须持有 OP_LOCK，
/// 且源会话已完成本次 set_option。
pub fn propagate_option(engine: &Engine, source_rime_id: RimeSessionId, option: &str, value: bool) {
    let policy = PROPAGATION_POLICY.load(Ordering::Relaxed);
    if policy == POLICY_PER_SESSION {
        return;
    }
    // 只广播状态开关。inline_preedit / soft_cursor 这类显示选项由外壳按会话
    // 每轮刷新，广播会让一次焦点切换把所有会话的显示配置一起改掉。
    if !APPLICABLE_OPTIONS.contains(&option) {
        return;
    }
    let source_owner = SESSIONS.owner_of(source_rime_id);
    for (rime_id, owner) in SESSIONS.entries() {
        if rime_id == source_rime_id {
            continue;
        }
        let hit = match policy {
            POLICY_GLOBAL => true,
            POLICY_PER_APP => source_owner.is_some() && source_owner == owner,
            _ => false,
        };
        if hit {
            let _ = engine.set_option(rime_id, option, value);
        }
    }
}
static INIT_LOCK: Mutex<()> = Mutex::new(());

/// 运行时根目录：`HENG_RUNTIME` 环境变量优先，默认 `./runtime`。
pub fn runtime_dir() -> PathBuf {
    std::env::var_os("HENG_RUNTIME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("runtime"))
}

pub fn default_config() -> EngineConfig {
    let base = runtime_dir();
    EngineConfig {
        shared_data_dir: Some(base.join("rime-shared")),
        user_data_dir: base.join("rime-user"),
        min_log_level: 2, // 0=INFO 1=WARNING 2=ERROR 3=FATAL
    }
}

/// 取进程级引擎，首次调用时初始化并触发部署。
pub fn engine() -> Result<&'static Engine, EngineError> {
    engine_with(default_config())
}

/// 引擎单例的只读视图（未初始化返回 None）。同步模块的定时器线程与
/// 状态查询走这里：它们不能触发 librime 初始化（那会部署整个用户目录），
/// 只能等 `engine_with` 就绪后被动驱动。
pub fn engine_opt() -> Option<&'static Engine> {
    ENGINE.get()
}

pub fn engine_with(config: EngineConfig) -> Result<&'static Engine, EngineError> {
    if let Some(e) = ENGINE.get() {
        return Ok(e);
    }
    // 防并发双初始化：librime 全局状态只能 setup/initialize 一次
    let _guard = INIT_LOCK.lock_unpoisoned();
    if let Some(e) = ENGINE.get() {
        return Ok(e);
    }
    let engine = Engine::new(config)?;
    init_behavior_layer(&engine);
    let e = ENGINE.get_or_init(|| engine);
    // 同步模块就位：接管 installation_id、读配置、按需拉起定时器。
    // 放在 get_or_init 之后，保证定时器线程能看到已初始化的引擎。
    crate::sync::init(e.user_data_dir());
    Ok(e)
}

/// 序列化所有 librime 会话操作。
pub static OP_LOCK: Mutex<()> = Mutex::new(());

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);
static SESSION_MAP: LazyLock<Mutex<HashMap<u64, RimeSessionId>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
/// 会话归属应用（M0.5-Q3：SetSessionOwner 语义，app_options 应用与开关传播的基础）
static OWNER_MAP: LazyLock<Mutex<HashMap<u64, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
/// 最近一次登记的会话句柄：工具窗口点击上屏用。候选窗 `current` 只在
/// 打字触发 Sync 时才有值，而工具窗常在"打完一段话后"使用，此时若
/// 焦点仍在宿主编辑器，会话仍活着但未必被 Sync 记过 —— 用最近句柄兜底。
static LAST_SESSION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub struct SessionRegistry;

impl SessionRegistry {
    /// 登记一个已创建的 librime 会话及其归属应用，返回对外句柄。
    pub fn insert(&self, rime_id: RimeSessionId, owner: Option<String>) -> u64 {
        let id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        SESSION_MAP.lock_unpoisoned().insert(id, rime_id);
        LAST_SESSION.store(id, Ordering::Relaxed);
        if let Some(app) = owner {
            OWNER_MAP.lock_unpoisoned().insert(id, app);
        }
        id
    }

    /// 标记「刚有按键进来」的会话：多应用各有一个会话时，只有它代表用户当前在打的那个。
    pub fn touch(&self, id: u64) {
        if SESSION_MAP.lock_unpoisoned().contains_key(&id) {
            LAST_ACTIVE.store(id, Ordering::Relaxed);
        }
    }

    /// 最近活跃的会话句柄（没有就退回最近登记的）。
    pub fn active_handle(&self) -> Option<u64> {
        let id = LAST_ACTIVE.load(Ordering::Relaxed);
        if id != 0 && SESSION_MAP.lock_unpoisoned().contains_key(&id) {
            return Some(id);
        }
        self.last_handle()
    }

    /// 最近登记的会话句柄（工具窗口点击上屏兜底）。
    pub fn last_handle(&self) -> Option<u64> {
        let id = LAST_SESSION.load(Ordering::Relaxed);
        if id != 0 && SESSION_MAP.lock_unpoisoned().contains_key(&id) {
            Some(id)
        } else {
            None
        }
    }

    pub fn rime_id(&self, id: u64) -> Option<RimeSessionId> {
        SESSION_MAP.lock_unpoisoned().get(&id).copied()
    }

    /// 归属应用名（未绑定过则 None）。
    pub fn owner(&self, id: u64) -> Option<String> {
        OWNER_MAP.lock_unpoisoned().get(&id).cloned()
    }

    /// 按 librime 会话 ID 反查归属应用。
    pub fn owner_of(&self, rime_id: RimeSessionId) -> Option<String> {
        let map = SESSION_MAP.lock_unpoisoned();
        map.iter()
            .find(|(_, &rid)| rid == rime_id)
            .and_then(|(&hid, _)| OWNER_MAP.lock_unpoisoned().get(&hid).cloned())
    }

    /// 按 librime 会话 ID 反查外壳句柄。
    pub fn handle_of(&self, rime_id: RimeSessionId) -> Option<u64> {
        SESSION_MAP
            .lock_unpoisoned()
            .iter()
            .find(|(_, &rid)| rid == rime_id)
            .map(|(&hid, _)| hid)
    }

    /// 全部会话的 (librime ID, 归属应用) 快照（传播遍历用）。
    pub fn entries(&self) -> Vec<(RimeSessionId, Option<String>)> {
        let map = SESSION_MAP.lock_unpoisoned();
        let owners = OWNER_MAP.lock_unpoisoned();
        map.iter()
            .map(|(&hid, &rid)| (rid, owners.get(&hid).cloned()))
            .collect()
    }

    /// 绑定/改绑归属应用（焦点切换时由前端调用）。
    pub fn set_owner(&self, id: u64, owner: String) -> bool {
        let Some(rime_id) = self.rime_id(id) else {
            return false;
        };
        if self.owner(id).as_deref() != Some(owner.as_str()) {
            if let Some(engine) = engine_opt() {
                engine.reset_context(rime_id);
            }
        }
        OWNER_MAP.lock_unpoisoned().insert(id, owner);
        true
    }

    /// 注销并销毁 librime 会话。
    pub fn remove(&self, engine: &Engine, id: u64) -> bool {
        let rime_id = SESSION_MAP.lock_unpoisoned().remove(&id);
        OWNER_MAP.lock_unpoisoned().remove(&id);
        crate::ui::forget_active_session(id);
        match rime_id {
            Some(rid) => {
                engine.destroy_session(rid);
                true
            }
            None => false,
        }
    }

    /// 当前登记的全部对外句柄（顺序任意，供全量销毁遍历）。
    pub fn ids(&self) -> Vec<u64> {
        SESSION_MAP.lock_unpoisoned().keys().copied().collect()
    }

    pub fn count(&self) -> usize {
        SESSION_MAP.lock_unpoisoned().len()
    }
}

/// 最近一次有按键进的会话句柄（write_state / 设置助手读的「当前会话」）
static LAST_ACTIVE: AtomicU64 = AtomicU64::new(0);

pub static SESSIONS: SessionRegistry = SessionRegistry;
/// 词典重载监听（设置助手写完文件后置 reload 标记）。
///
/// 独立进程改不了 librime，只能写标记；这里每秒 stat 一次，mtime 变化就重新部署。
/// 只有 1 个线程 + 1 次 stat/秒，且不依赖 UI 线程（UI 线程只有打字时才启动）。
pub fn start_dict_watcher() {
    use std::sync::Once;
    use std::time::Duration;

    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        std::thread::Builder::new()
            .name("heng-dict-watch".into())
            .spawn(|| {
                // 上次进程没来得及消费的登录请求（里面有明文密码）：过期即弃，
                // 否则下次启动会用旧口令偷偷登录一次
                if let Ok(e) = engine() {
                    let dir = e.user_data_dir().join(".heng");
                    let _ = std::fs::remove_file(dir.join("sync_login"));
                    // 上次没被设置助手取走的登录结果：留着只会在下次登录时误导
                    let _ = std::fs::remove_file(dir.join("sync_login_result"));
                    let _ = std::fs::remove_file(dir.join("clip_config"));
                }
                // None = 还没建立基线。启动后第一次只记录当前状态、不部署：
                // 上一次会话留下的标记不能算「刚变化」，否则每次启动都要白跑一次部署。
                let mut seen: Option<Option<std::time::SystemTime>> = None;
                // 合并连续改动：标记变化后等 2 个心跳再部署。
                // 连点快捷键/切方案时只部署最后那一次，避免每点一下都卡 1~2 秒。
                let mut pending: u32 = 0;

                loop {
                    std::thread::sleep(Duration::from_secs(1));
                    let Ok(eng) = engine() else { continue };
                    // 命令文件每轮都消费：theme / option / service / sync 不依赖 reload 标记
                    run_cmds(eng);
                    handle_sync_login(eng);
                    handle_clip_config(eng);
                    // 每秒回写一次运行时状态（内容不变不落盘），供设置助手展示
                    write_state(eng);
                    // 上次部署时有会话正在打字 → 空闲了再补重建（新键位才会生效）
                    if PENDING_RELOAD.load(Ordering::Relaxed) && !any_composing(eng) {
                        PENDING_RELOAD.store(false, Ordering::SeqCst);
                        reload_sessions(eng);
                    }

                    let marker = eng.user_data_dir().join(".heng/reload");
                    let mtime = std::fs::metadata(&marker)
                        .ok()
                        .and_then(|m| m.modified().ok());

                    match seen {
                        None => {
                            seen = Some(mtime);
                            continue;
                        }
                        Some(prev) if prev == mtime => {
                            // 没有新标记：倒计时到了就部署
                            if pending > 0 {
                                pending -= 1;
                                if pending == 0 {
                                    deploy_now(eng, &marker);
                                }
                            }
                            continue;
                        }
                        _ => {}
                    }

                    // 有新标记：消费掉、重新开始倒计时（不立刻部署）
                    seen = Some(None);
                    let _ = std::fs::remove_file(&marker);
                    pending = 2;
                }
            })
            .ok();
    });
}

/// 部署重入保护：watcher 和「导入词库」等后台线程可能同时触发
static DEPLOYING: AtomicBool = AtomicBool::new(false);
/// 有会话因为正在打字而没能重建：等它空闲再补
static PENDING_RELOAD: AtomicBool = AtomicBool::new(false);

/// 部署进行中又来了新请求：收尾后再补一轮，不能直接丢掉
/// （否则「导入词库」撞上正在跑的部署时，那次 reload 标记就白消费了）
static DEPLOY_AGAIN: AtomicBool = AtomicBool::new(false);

/// 出作用域清标志：中途 panic 也不会把 DEPLOYING 永久卡住
struct DeployGuard;
impl Drop for DeployGuard {
    fn drop(&mut self) {
        DEPLOYING.store(false, Ordering::SeqCst);
    }
}

/// 供其它线程调用：部署 + 重建会话（阻塞调用线程约 1~2 秒）
pub fn deploy_and_reload(eng: &Engine) {
    deploy_now(eng, &eng.user_data_dir().join(".heng/reload"));
}

/// 真正执行一次部署（带 watch.log 便于排查）
fn deploy_now(eng: &Engine, marker: &std::path::Path) {
    // 已经在部署：记一个「再来一轮」，等当前这次收尾后补跑
    if DEPLOYING.swap(true, Ordering::SeqCst) {
        DEPLOY_AGAIN.store(true, Ordering::SeqCst);
        return;
    }
    let _guard = DeployGuard;
    let log_path = marker.with_file_name("watch.log");
    loop {
        DEPLOY_AGAIN.store(false, Ordering::SeqCst);
        let _ = std::fs::write(
            &log_path,
            format!("{:?} redeploy start\n", std::time::SystemTime::now()),
        );
        // 部署跑在 librime 自己的 maintenance 线程里，输入线程不受影响
        // （官方 Squirrel 也是这么做的）；下面的 join 压在后台线程上
        let started = eng.redeploy_async();
        let _ = std::fs::write(
            &log_path,
            format!(
                "{:?} redeploy spawned={started}\n",
                std::time::SystemTime::now()
            ),
        );
        // 等部署写完再重建会话：key_binder、schema_list 都是建会话时读一次，
        // 后台部署本身不刷新老会话。join 只压在后台线程上，输入不受影响。
        if started {
            eng.join_maintenance();
            let n = reload_sessions(eng);
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(&log_path)
            {
                let _ = writeln!(f, "{:?} sessions reloaded={n}", std::time::SystemTime::now());
            }
        }
        // 部署期间又来了请求 → 再补一轮
        if !DEPLOY_AGAIN.swap(false, Ordering::SeqCst) {
            break;
        }
    }
}

/// 是否有会话正在组字（有拼音串）——用来推迟会话重建
fn any_composing(eng: &Engine) -> bool {
    let ids = SESSIONS.ids();
    let _guard = OP_LOCK.lock_unpoisoned();
    ids.into_iter()
        .any(|h| eng.get_status(h as usize).map(|s| s.is_composing).unwrap_or(false))
}

/// 部署完成后让现有会话按新产物重建（会话 id 不变，拼音上下文会被清空）。
/// 返回重建成功的会话数，供 watch.log 排查「部署了但键位没变」。
fn reload_sessions(eng: &Engine) -> usize {
    // ApplySchema 会重跑 InitializeOptions，会话里的开关会被打回方案默认值，
    // 重建前后手动搬一次，免得改个快捷键把「中文标点/简繁」悄悄改掉。
    // 正在打字的会话（有拼音串）先跳过：重建会把候选和拼音一起清掉，
    // 等它空闲了再补（watcher 每秒检查一次）。
    const KEEP: &[&str] = &[
        "ascii_mode",
        "ascii_punct",
        "simplification",
        "traditionalization",
        "full_shape",
    ];
    let ids = SESSIONS.ids();
    let _guard = OP_LOCK.lock_unpoisoned();
    let mut ok = 0;
    for id in ids {
        let id = id as usize;
        if eng.get_status(id).map(|s| s.is_composing).unwrap_or(false) {
            PENDING_RELOAD.store(true, Ordering::SeqCst);
            continue;
        }
        let opts: Vec<(&str, bool)> = KEEP
            .iter()
            .filter_map(|k| eng.get_option(id, k).ok().map(|v| (*k, v)))
            .collect();
        if eng.reload_schema(id).is_ok() {
            for (k, v) in opts {
                let _ = eng.set_option(id, k, v);
            }
            ok += 1;
        }
    }
    ok
}

/// 设置助手投递的登录请求（.heng/sync_login）：登录要发 HTTP 并更新
/// 本进程的同步配置/定时器，助手进程做不到，只能由这里执行。
/// 结果写回 .heng/sync_login_result，前端轮询取走。
/// HTTP 放在临时线程里跑：ureq 超时可能几十秒，不能卡住 watcher（部署/状态回写都靠它）。
fn handle_sync_login(eng: &Engine) {
    let dir = eng.user_data_dir().join(".heng");
    let path = dir.join("sync_login");
    let Ok(text) = std::fs::read_to_string(&path) else { return };
    let _ = std::fs::remove_file(&path);
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { return };
    let get = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let (server, username, password) = (get("server"), get("username"), get("password"));
    std::thread::spawn(move || {
        let out = match crate::sync::configure(&server, &username, &password) {
            Ok(()) => serde_json::json!({ "ok": true }),
            Err(e) => serde_json::json!({ "ok": false, "error": e }),
        };
        let _ = std::fs::write(dir.join("sync_login_result"), out.to_string());
    });
}

/// 消费设置助手投递的剪贴板端到端加密配置（.heng/clip_config），读完即删。
fn handle_clip_config(eng: &Engine) {
    let path = eng.user_data_dir().join(".heng/clip_config");
    let Ok(text) = std::fs::read_to_string(&path) else { return };
    let _ = std::fs::remove_file(&path);
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { return };
    let enabled = v.get("enabled").and_then(|x| x.as_bool()).unwrap_or(false);
    let passphrase = v.get("passphrase").and_then(|x| x.as_str());
    let _ = crate::sync::clipboard_set_config(enabled, passphrase);
}

/// 消费 user/.heng/cmd：一行一条命令，读完即清空。
///
/// 支持：
/// - option <name> <0|1>   运行时选项（ascii_punct 等），作用于最近会话
/// - service redeploy|backup|open-install|open-log|restart|quit
/// - sync now|on|off|logout|check
fn run_cmds(eng: &Engine) {
    let path = eng.user_data_dir().join(".heng/cmd");
    let Ok(text) = std::fs::read_to_string(&path) else { return };
    let _ = std::fs::remove_file(&path);

    // 设置页通过 cmd 改的运行时选项（标点/功能位）：改完顺手备份配置。
    // 键盘路径的 heng_set_option 不写 cmd，不会触发这里的备份。
    let mut touched_option = false;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let mut it = line.split_whitespace();
        let Some(kind) = it.next() else { continue };
        match kind {
            "option" => {
                let (Some(name), Some(val)) = (it.next(), it.next()) else { continue };
                let on = val == "1" || val.eq_ignore_ascii_case("true");
                // heng/ 前缀是 core 功能位（英文优先 / 表情候选），只记录不灌引擎会话
                if !is_feature_key(name) {
                    if let Some(id) = SESSIONS.active_handle().and_then(|h| SESSIONS.rime_id(h)) {
                        let _guard = OP_LOCK.lock_unpoisoned();
                        let _ = eng.set_option(id, name, on);
                    }
                }
                // 记进 heng_options.yaml：设置页改的选项要和快捷键路径（heng_set_option）
                // 一样跨重启保留；没有活跃会话时也要记，新会话建起来才会按它初始化。
                record_option_change(eng, name, on);
                if fuzzy_bit(name).is_some() {
                    let _guard = OP_LOCK.lock_unpoisoned();
                    eng.set_fuzzy(fuzzy_config());
                }
                touched_option = true;
            }
            // 自定义短语增删改 → 毫秒级热重载辅助资产（免重编 .hdict）
            "phrases" => {
                let _guard = OP_LOCK.lock_unpoisoned();
                eng.reload_aux();
            }
            // 每页候选数改动 → 同步到引擎与候选窗（0 = 恢复自动，引擎用默认 5、横排按宽度铺满）
            "page_size" => {
                if let Some(n) = it.next().and_then(|s| s.parse::<usize>().ok()) {
                    let eng_ps = if n == 0 { 5 } else { n.clamp(3, 9) };
                    {
                        let _guard = OP_LOCK.lock_unpoisoned();
                        eng.set_page_size(eng_ps);
                    }
                    crate::ui::ui_theme_reload();
                }
            }
            // 助手改完 weasel.custom.yaml 的配色/粗细/布局 → 让 UI 重读
            "theme" => crate::ui::ui_theme_reload(),
            "service" => match it.next().unwrap_or("") {
                "redeploy" => {
                    // 与改配置同一条路径，但丢到后台线程：部署要 1~2 秒，
                    // 占住 watcher 会让同批命令（theme/option…）跟着延后
                    std::thread::spawn(|| {
                        if let Ok(e) = engine() {
                            deploy_and_reload(e);
                        }
                    });
                }
                "backup" => backup_userdb(eng.user_data_dir()),
                "open-install" => {
                    // 外壳知道「程序目录」是哪（Linux 是插件所在目录，dladdr 求得）；
                    // 直接开 current_exe 只会打开 /usr/bin。没注册外壳时再退回可执行文件同级。
                    if !crate::ui::fire_service(crate::ui::SERVICE_OPEN_INSTALL) {
                        if let Ok(exe) = std::env::current_exe() {
                            if let Some(dir) = exe.parent() {
                                open_path(dir);
                            }
                        }
                    }
                }
                "open-log" => open_path(&std::env::temp_dir()),
                "restart" => {
                    crate::ui::fire_service(crate::ui::SERVICE_RESTART);
                }
                "quit" => {
                    crate::ui::fire_service(crate::ui::SERVICE_QUIT);
                }
                _ => {}
            },
            "sync" => match it.next().unwrap_or("") {
                "now" => {
                    crate::sync::request_sync_now();
                }
                // 只校验登录态（不碰 librime）：设置页定时叫它，被断开的设备
                // 才能在几十秒内退出登录
                "check" => {
                    crate::sync::check_login();
                }
                "on" => {
                    let _ = crate::sync::set_enabled(true);
                }
                "off" => {
                    let _ = crate::sync::set_enabled(false);
                }
                "logout" => {
                    let _ = crate::sync::logout();
                }
                _ => {}
            },
            _ => {}
        }
    }
    if touched_option {
        // 这里落了盘，再异步上传（没登录 / 网络失败都静默）
        heng_settings_core::profile::spawn_save(&eng.user_data_dir());
    }
}

/// 备份用户词典（*.userdb 复制成 backup-userdb-<时间戳>）
fn backup_userdb(user_dir: &std::path::Path) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let dst = user_dir.join(format!("backup-userdb-{secs}"));
    let _ = std::fs::create_dir_all(&dst);
    let Ok(rd) = std::fs::read_dir(user_dir) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.ends_with(".userdb") && e.path().is_dir() {
            let _ = copy_dir(&e.path(), &dst.join(&name));
        } else if (name.ends_with(".heng_userdb.txt") || name.ends_with(".heng_userdb.wal"))
            && e.path().is_file()
        {
            let _ = std::fs::copy(e.path(), dst.join(&name));
        }
    }
}

fn copy_dir(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for e in std::fs::read_dir(src)?.flatten() {
        let to = dst.join(e.file_name());
        if e.path().is_dir() {
            copy_dir(&e.path(), &to)?;
        } else {
            std::fs::copy(e.path(), to)?;
        }
    }
    Ok(())
}

fn open_path(p: &std::path::Path) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(p).spawn();
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("explorer").arg(p).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(p).spawn();
}

/// 把运行时状态写回 user/.heng/state.json，供设置助手展示
/// （选项只存在于会话里，助手进程拿不到；同步状态在内存里）。
fn write_state(eng: &Engine) {
    use serde_json::json;

    let (ascii_punct, simplification, full_shape, ascii_mode) = {
        let _guard = OP_LOCK.lock_unpoisoned();
        match SESSIONS.active_handle().and_then(|h| SESSIONS.rime_id(h)) {
            Some(id) => (
                eng.get_option(id, "ascii_punct").unwrap_or(false),
                // rime-ice 的简繁开关叫 traditionalization，老方案用 simplification
                eng.get_option(id, "traditionalization").unwrap_or(false)
                    || eng.get_option(id, "simplification").unwrap_or(false),
                eng.get_option(id, "full_shape").unwrap_or(false),
                eng.get_option(id, "ascii_mode").unwrap_or(false),
            ),
            // 没有活跃会话时（比如刚开机、还没点进任何输入框）用持久化记忆，
            // 否则设置页会显示成「全角」而实际新会话会按半角起来。
            None => {
                let store = PERSISTED_OPTIONS.lock_unpoisoned();
                let get = |k: &str| store.get(k).copied().unwrap_or(false);
                (
                    get("ascii_punct"),
                    get("traditionalization") || get("simplification"),
                    get("full_shape"),
                    get("ascii_mode"),
                )
            }
        }
    };

    let sync = crate::sync::status_snapshot();
    let clip = crate::sync::clipboard_config_snapshot();
    let payload = json!({
        "ascii_punct": ascii_punct,
        "simplification": simplification,
        "full_shape": full_shape,
        "ascii_mode": ascii_mode,
        // 候选行为开关（core 功能位，设置页展示用）
        "english_priority": feature_enabled(FEATURE_ENGLISH_PRIORITY),
        "emoji_candidates": feature_enabled(FEATURE_EMOJI_CANDIDATES),
        "typo_correction": feature_enabled(FEATURE_TYPO_CORRECTION),
        "fuzzy": {
            "zh_z": feature_enabled(FEATURE_FUZZY_ZH_Z),
            "ch_c": feature_enabled(FEATURE_FUZZY_CH_C),
            "sh_s": feature_enabled(FEATURE_FUZZY_SH_S),
            "l_n": feature_enabled(FEATURE_FUZZY_L_N),
            "f_h": feature_enabled(FEATURE_FUZZY_F_H),
            "an_ang": feature_enabled(FEATURE_FUZZY_AN_ANG),
            "en_eng": feature_enabled(FEATURE_FUZZY_EN_ENG),
            "in_ing": feature_enabled(FEATURE_FUZZY_IN_ING),
        },
        "sync": {
            "configured": sync.configured,
            "enabled": sync.enabled,
            "state": sync.state,
            "server": sync.server_url,
            "account": sync.username,
            "installation_id": sync.installation_id,
            "last_error": sync.last_error,
            "last_sync_at": sync.last_sync_at,
            "clipboard_enabled": clip.enabled,
            "clipboard_has_passphrase": clip.has_passphrase,
        }
    });

    let dir = eng.user_data_dir().join(".heng");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("state.json");
    let text = payload.to_string();
    // 内容没变就不写盘
    if std::fs::read_to_string(&path).ok().as_deref() == Some(text.as_str()) {
        return;
    }
    let _ = std::fs::write(&path, text);
}
