//! 用户词库同步（docs/SYNC-PLAN.md）。
//!
//! 一轮同步四个动作，顺序有讲究：
//!
//! 1. **拉取** —— 取 manifest，按 sha256 比对，把其他设备的快照下载到
//!    `sync/<other_id>/`
//! 2. **导出 + 合并** —— `heng_sync_user_data()`。librime 的 sync 会把
//!    `sync/` 下**所有**设备子目录的快照合并进本机 userdb（词条级、按每条
//!    `t=` 取新），再把本机 userdb 重新导出为 `sync/<self>/` 下的快照
//! 3. **上传** —— 把本机快照逐个 PUT（整份覆盖）
//! 4. **收尾** —— 成功清退避；有活动会话时整轮推迟（librime 的 sync 会
//!    `CleanupAllSessions`，输入中执行会打断会话），只留待合并标记
//!
//! 下载必须早于导出：librime 只合并「sync 目录里已存在的文件」，先导出后
//! 下载意味着新快照要等到下一轮才合并。
//!
//! 触发（§7）：桌面三端进程内定时器（默认 30 分钟）；移动端会话启动时惰性
//! 检查；另有设置页「立即同步」与 `heng-cli sync`。未到间隔不起任何请求。

use crate::LockExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::global::SESSIONS;

// ---- 常量 ----

/// 同步配置与状态标记的落点：`<user_dir>/.heng/`。
const CONFIG_DIR: &str = ".heng";
const CONFIG_FILE: &str = "sync.yaml";
/// 待合并标记：拉取到变更但因活动会话未能合并时写下，下次引擎就绪即补跑。
const PENDING_MERGE: &str = "pending-merge";
const DEFAULT_INTERVAL_SECS: i64 = 1800;
/// 被跳过/被推迟时的重试间隔（活动会话随时可能结束，不宜等满一个周期）。
const RETRY_SOON_SECS: i64 = 60;
const MAX_BACKOFF_SECS: i64 = 6 * 3600;
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
/// 定时器睡眠上限：保证 run_asap 能在 30 秒内被唤醒。
const MAX_SLEEP_SECS: u64 = 30;
/// 登录态校验是否正在进行（防止设置页轮询叠加出一串请求）。
static CHECK_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

// ---- 事件触发阈值（docs/SYNC-PLAN.md §6.1）----
/// 上屏字数触发阈值：200 字 ≈ 3~6 分钟持续输入（30~60 字/分钟）。
/// 过阈值后仍受 MIN_TRIGGER_INTERVAL_SECS 节流；未触发前计数持续累计。
pub const COMMIT_TRIGGER_CHARS: u32 = 200;
/// 触发节流闸（秒）：两次网络往返之间的最小间隔，防触发风暴。
pub const MIN_TRIGGER_INTERVAL_SECS: i64 = 120;
/// 会话启动轻拉取的最小间隔（秒）：会话创建随焦点切换高频发生，
/// 不能每次都拉。300s = 换设备场景下最坏 5 分钟新鲜度。
pub const SESSION_PULL_INTERVAL_SECS: i64 = 300;

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ---- 平台标识与 installation_id ----

pub fn platform_tag() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "ios") {
        "ios"
    } else if cfg!(target_os = "android") {
        "android"
    } else if cfg!(target_env = "ohos") {
        // OpenHarmony：target_os 为 linux，靠 target_env 区分
        "harmony"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        "unknown"
    }
}

/// 主机名（小写、仅保留字母数字与 `-_`）。Windows 只有 COMPUTERNAME，
/// Unix 惯例 HOSTNAME；都取不到时 "unknown"。
pub fn hostname() -> String {
    for var in ["HOSTNAME", "COMPUTERNAME"] {
        if let Ok(v) = std::env::var(var) {
            if !v.trim().is_empty() {
                return sanitize_host(&v);
            }
        }
    }
    "unknown".into()
}

fn sanitize_host(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_dash = false;
    for c in s.trim().chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
            out.push(c);
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.len() > 24 {
        trimmed[..24].trim_end_matches('-').to_string()
    } else if trimmed.is_empty() {
        "unknown".into()
    } else {
        trimmed
    }
}

/// `<platform>-<hostname>-<6位大写十六进制>`。
/// 取代 librime 自生成的 UUID：可读，且管理页面与本地同步目录都能直接看出
/// 是哪台机器（SYNC-PLAN §3）。
pub fn generate_installation_id() -> String {
    let mut bytes = [0u8; 4];
    getrandom::fill(&mut bytes).expect("系统随机数源不可用");
    let n = u32::from_be_bytes(bytes) & 0x00ff_ffff;
    format!("{}-{}-{:06X}", platform_tag(), hostname(), n)
}

/// 是否已是 core 生成的格式（末段 6 位十六进制、至少三段）。
/// 用于把 librime 遗留的 UUID 换成可读 id，且不反复重写。
fn is_heng_installation_id(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    parts.len() >= 3
        && parts
            .last()
            .map(|t| t.len() == 6 && t.bytes().all(|b| b.is_ascii_hexdigit()))
            .unwrap_or(false)
}

/// 读 installation.yaml 的 `installation_id`；是 librime UUID 或缺格式时
/// 生成可读 id 并写回（保留文件其余键）。librime 的 InstallationUpdate 任务
/// 每次 sync 都会重读该文件并用作 `user_id`，快照即落到
/// `sync/<installation_id>/`。
pub fn ensure_installation_id(user_dir: &Path) -> String {
    let path = user_dir.join("installation.yaml");
    let mut map: serde_yaml::Mapping = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_yaml::from_str::<serde_yaml::Value>(&t).ok())
        .and_then(|v| v.as_mapping().cloned())
        .unwrap_or_default();
    let existing = map
        .get(serde_yaml::Value::from("installation_id"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if is_heng_installation_id(&existing) {
        return existing;
    }
    let id = generate_installation_id();
    map.insert(
        serde_yaml::Value::from("installation_id"),
        serde_yaml::Value::from(id.clone()),
    );
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_yaml::to_string(&serde_yaml::Value::Mapping(map)) {
        let _ = std::fs::write(&path, text);
    }
    id
}

// ---- 配置与状态 ----

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SyncConfig {
    #[serde(default)]
    pub server_url: String,
    #[serde(default)]
    pub username: String,
    /// 登录后签发的长期令牌。
    #[serde(default)]
    pub token: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_interval")]
    pub interval_secs: i64,
}

fn default_true() -> bool {
    true
}
fn default_interval() -> i64 {
    DEFAULT_INTERVAL_SECS
}

impl SyncConfig {
    fn is_ready(&self) -> bool {
        !self.server_url.is_empty() && !self.token.is_empty()
    }
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct SyncStatus {
    pub configured: bool,
    pub enabled: bool,
    pub server_url: String,
    pub username: String,
    pub installation_id: String,
    /// idle | running | ok | error | deferred | skipped | not_configured
    pub state: String,
    pub last_sync_at: Option<i64>,
    pub last_error: Option<String>,
    pub last_downloaded: i64,
    pub last_uploaded: i64,
    pub pending_merge: bool,
    /// 距上次成功同步累计的上屏字数（事件触发的进度信号，观测用）
    pub pending_chars: u32,
    pub next_attempt_at: i64,
    pub consecutive_failures: i64,
}

/// 同步结果（供 UI 与 CLI 区分「跳过」与「失败」）。
#[derive(Debug, Clone)]
pub enum SyncOutcome {
    Skipped,
    Deferred,
    Ok { downloaded: usize, uploaded: usize },
    Failed(String),
}

// ---- manifest（GET /api/sync/manifest 的响应） ----

#[derive(Debug, Clone, Deserialize)]
pub struct ManifestFile {
    pub name: String,
    #[serde(default)]
    pub sha256: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ManifestDevice {
    pub installation_id: String,
    #[serde(default)]
    pub files: Vec<ManifestFile>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Manifest {
    #[serde(default)]
    pub devices: Vec<ManifestDevice>,
}

// ---- 共享状态 ----

struct TimerCtl {
    next_due: i64,
    run_asap: bool,
}

struct Shared {
    user_dir: PathBuf,
    config: Mutex<SyncConfig>,
    status: Mutex<SyncStatus>,
    ctl: Mutex<TimerCtl>,
    cv: Condvar,
    running: AtomicBool,
    timer_started: AtomicBool,
    /// 距上次成功同步累计的上屏字数（事件触发的原信号；成功一轮后清零）
    pending_chars: AtomicU32,
    /// 上次网络往返（完整轮或轻拉取）时刻：事件触发间隔闸的基准。
    /// 0 = 从未往返（首次必过闸）。
    last_round_at: Mutex<i64>,
}

static SHARED: OnceLock<Shared> = OnceLock::new();

impl Shared {
    fn new(user_dir: PathBuf) -> Self {
        // interval_secs 不能依赖 derive(Default)（i64 零值）：serde 的
        // `default = "default_interval"` 只在反序列化缺字段时生效
        let config = SyncConfig {
            interval_secs: DEFAULT_INTERVAL_SECS,
            ..SyncConfig::default()
        };
        Self {
            user_dir,
            config: Mutex::new(config),
            status: Mutex::new(SyncStatus::default()),
            ctl: Mutex::new(TimerCtl {
                next_due: now_unix(),
                run_asap: false,
            }),
            cv: Condvar::new(),
            running: AtomicBool::new(false),
            timer_started: AtomicBool::new(false),
            pending_chars: AtomicU32::new(0),
            last_round_at: Mutex::new(0),
        }
    }

    fn config_path(&self) -> PathBuf {
        self.user_dir.join(CONFIG_DIR).join(CONFIG_FILE)
    }

    fn pending_path(&self) -> PathBuf {
        self.user_dir.join(CONFIG_DIR).join(PENDING_MERGE)
    }

    fn load_config(&self) {
        if let Ok(text) = std::fs::read_to_string(self.config_path()) {
            if let Ok(cfg) = serde_yaml::from_str::<SyncConfig>(&text) {
                *self.config.lock_unpoisoned() = cfg;
            }
        }
    }

    fn save_config(&self) -> std::io::Result<()> {
        let cfg = self.config.lock_unpoisoned().clone();
        let path = self.config_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // 手写平面 YAML：字段少且稳定，不必为一次落盘引 toml/JSON 双写。
        let text = format!(
            "# HengIME 同步配置（core 自动维护，勿手改）\nserver_url: {}\nusername: {}\ntoken: {}\nenabled: {}\ninterval_secs: {}\n",
            yaml_quote(&cfg.server_url),
            yaml_quote(&cfg.username),
            yaml_quote(&cfg.token),
            cfg.enabled,
            cfg.interval_secs.max(60),
        );
        std::fs::write(path, text)
    }

    fn sync_root(&self) -> PathBuf {
        self.user_dir.join("sync")
    }

    /// 扣掉本轮已导出进快照的上屏字数；上传期间新上屏的字数保留给下一轮。
    fn debit_pending_chars(&self, merged: u32) {
        let _ = self
            .pending_chars
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                Some(n.saturating_sub(merged))
            });
    }

    /// 字数触发闸（纯逻辑，可测）：累计 chars 并判定是否应唤醒一轮同步。
    /// 返回 true 时调用方负责清零计数、刷新 last_round_at 并 request_run。
    /// 间隔闸未过时计数保留——闸一过，下次上屏即触发。
    fn commit_gate(&self, chars: usize) -> bool {
        let total =
            self.pending_chars.fetch_add(chars as u32, Ordering::Relaxed) as usize + chars;
        if total < COMMIT_TRIGGER_CHARS as usize {
            return false;
        }
        now_unix() - *self.last_round_at.lock_unpoisoned() >= MIN_TRIGGER_INTERVAL_SECS
    }

    /// 会话启动拉取闸（纯逻辑，可测）：距上次网络往返是否超过间隔。
    /// 返回 true 时调用方负责刷新 last_round_at。
    fn pull_gate(&self) -> bool {
        now_unix() - *self.last_round_at.lock_unpoisoned() >= SESSION_PULL_INTERVAL_SECS
    }

    fn status_snapshot(&self) -> SyncStatus {
        let mut st = self.status.lock_unpoisoned().clone();
        let cfg = self.config.lock_unpoisoned();
        st.configured = cfg.is_ready();
        st.enabled = cfg.enabled;
        st.server_url = cfg.server_url.clone();
        st.username = cfg.username.clone();
        st.pending_merge = self.pending_path().exists();
        st.pending_chars = self.pending_chars.load(Ordering::Relaxed);
        st.next_attempt_at = self.ctl.lock_unpoisoned().next_due;
        st
    }

    fn set_state(&self, state: &str, err: Option<String>) {
        let mut st = self.status.lock_unpoisoned();
        st.state = state.into();
        st.last_error = err;
    }

    /// 服务端撤掉了这台设备的登录态（401，或 403 `device_revoked`）。
    ///
    /// 清令牌、停自动同步，`server_url`/`username` 保留供重新登录回显；状态写
    /// `revoked`，设置页据此提示「已被服务端断开，请重新登录」。与 `logout()`
    /// 的差别只在状态文案：一个是用户自己点的，一个是被服务端踢的。
    fn drop_login(&self, reason: &str) {
        {
            let mut cfg = self.config.lock_unpoisoned();
            cfg.token.clear();
            cfg.enabled = false;
        }
        let _ = self.save_config();
        self.set_state("revoked", Some(reason.to_string()));
    }

    /// 一轮同步失败的统一出口：登录态没了就清令牌（状态 `revoked`），其余按
    /// 普通失败记账。两者都返回 `Failed`，区别只在本地怎么收场。
    fn note_failure(&self, e: SyncError) -> SyncOutcome {
        match e {
            SyncError::AuthLost(msg) => {
                self.drop_login(&msg);
                SyncOutcome::Failed(msg)
            }
            SyncError::Other(msg) => {
                self.set_state("error", Some(msg.clone()));
                SyncOutcome::Failed(msg)
            }
        }
    }

    /// 请求定时器尽快跑一轮（设置页「立即同步」/ CLI / 活动会话结束补跑）。
    fn request_run(&self) {
        self.ctl.lock_unpoisoned().run_asap = true;
        self.cv.notify_all();
    }
}

/// YAML 标量加引号：token/URL 含 `:` `//` 等字符，不引号会被解析成映射。
fn yaml_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

// ---- 对外入口 ----

/// 引擎初始化后调用一次（幂等）。加载配置、接管 installation_id、
/// 按需拉起定时器线程；有待合并标记时立即补跑一轮。
pub fn init(user_dir: &Path) {
    let shared = SHARED.get_or_init(|| Shared::new(user_dir.to_path_buf()));
    shared.load_config();
    let id = ensure_installation_id(&shared.user_dir);
    let (ready, enabled) = {
        let cfg = shared.config.lock_unpoisoned();
        (cfg.is_ready(), cfg.enabled)
    };
    {
        let mut st = shared.status.lock_unpoisoned();
        st.installation_id = id;
        // 未登录时是「未配置」而不是「待同步」；上一次如果是被服务端断开，
        // 沿用那条说明 —— 令牌已经清掉，重启后光看 `configured` 分不清
        // 「没登录过」和「被踢下线了」。
        st.state = if ready {
            "idle".into()
        } else if last_state_was_revoked(&shared.user_dir) {
            "revoked".into()
        } else {
            "not_configured".into()
        };
    }
    if ready && enabled {
        start_timer(shared);
    }
    // 上次因活动会话留下的未合并快照：启动即补
    if shared.pending_path().exists() {
        shared.request_run();
    }
}

/// 上一轮写下的 state.json 里是不是 `revoked`（见 `global::write_state`）。
fn last_state_was_revoked(user_dir: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(user_dir.join(CONFIG_DIR).join("state.json")) else {
        return false;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    v.get("sync").and_then(|s| s.get("state")).and_then(|s| s.as_str()) == Some("revoked")
}

fn shared() -> Option<&'static Shared> {
    SHARED.get()
}

/// 当前 installation_id（未初始化时返回空串）。
pub fn installation_id() -> String {
    shared()
        .map(|s| s.status.lock_unpoisoned().installation_id.clone())
        .unwrap_or_default()
}

/// 当前配置（未初始化返回默认值）。
pub fn config_snapshot() -> SyncConfig {
    shared()
        .map(|s| s.config.lock_unpoisoned().clone())
        .unwrap_or_default()
}

/// 当前状态（未初始化返回默认值，state = not_configured）。
pub fn status_snapshot() -> SyncStatus {
    match shared() {
        Some(s) => s.status_snapshot(),
        None => SyncStatus {
            state: "not_configured".into(),
            ..Default::default()
        },
    }
}

/// 登录并保存账号（设置页/CLI 调）。成功后启用同步并拉起定时器。
pub fn configure(server_url: &str, username: &str, password: &str) -> Result<(), String> {
    let base = normalize_base(server_url)?;
    // init() 可能尚未跑过（CLI 不经 heng_create 时）：先拿到 user_dir 补一次
    let user_dir = match shared() {
        Some(s) => s.user_dir.clone(),
        None => return Err("引擎未初始化".into()),
    };
    let shared = SHARED.get_or_init(|| Shared::new(user_dir.clone()));
    // 登录时带上 installation_id：管理端断开过的设备靠这一步恢复绑定。
    // 自动同步那条路径只会收到 403 `device_revoked`，它不会自己解绑。
    let id = ensure_installation_id(&user_dir);

    let agent = http_agent();
    let res: serde_json::Value = agent
        .post(&format!("{base}/api/auth/login"))
        .send_json(serde_json::json!({
            "username": username,
            "password": password,
            "installation_id": id,
        }))
        .map_err(|e| format!("登录失败: {e}"))?
        .into_json()
        .map_err(|e| format!("登录响应解析失败: {e}"))?;
    let token = res
        .get("token")
        .and_then(|t| t.as_str())
        .filter(|t| !t.is_empty())
        .ok_or_else(|| "登录响应无 token".to_string())?
        .to_string();

    {
        let mut cfg = shared.config.lock_unpoisoned();
        cfg.server_url = base;
        cfg.username = username.to_string();
        cfg.token = token;
        cfg.enabled = true;
    }
    shared.save_config().map_err(|e| format!("配置保存失败: {e}"))?;
    {
        let mut st = shared.status.lock_unpoisoned();
        st.installation_id = id;
        st.state = "idle".into();
    }
    start_timer(shared);
    shared.request_run();
    Ok(())
}

/// 启用/停用同步开关（设置页拨杆）。
pub fn set_enabled(enabled: bool) -> Result<(), String> {
    let shared = shared().ok_or("引擎未初始化")?;
    {
        let mut cfg = shared.config.lock_unpoisoned();
        cfg.enabled = enabled;
    }
    shared.save_config().map_err(|e| format!("配置保存失败: {e}"))?;
    if enabled && shared.config.lock_unpoisoned().is_ready() {
        start_timer(shared);
        shared.request_run();
    }
    Ok(())
}

/// 退出登录：清令牌并停用同步，`server_url`/`username` 保留供下次登录回显。
/// 本地已下载的他人快照与 `sync/` 目录不动（属于用户数据，不是登录态）。
pub fn logout() -> Result<(), String> {
    let shared = shared().ok_or("引擎未初始化")?;
    {
        let mut cfg = shared.config.lock_unpoisoned();
        cfg.token.clear();
        cfg.enabled = false;
    }
    shared.save_config().map_err(|e| format!("配置保存失败: {e}"))?;
    shared.set_state("not_configured", None);
    Ok(())
}

/// 「立即同步」：只负责唤醒定时器（同步含网络 IO，不能卡调用方线程）。
/// 返回 false = 未配置/已停用/定时器未起。
pub fn request_sync_now() -> bool {
    let Some(shared) = shared() else {
        return false;
    };
    let cfg = shared.config.lock_unpoisoned();
    if !cfg.is_ready() || !cfg.enabled {
        return false;
    }
    drop(cfg);
    shared.request_run();
    true
}

/// 只校验登录态：发一次设备注册，命中 401 / 403 `device_revoked` 就清令牌退出
/// 登录，其它结果（网络不通、5xx）一律不动。
///
/// 为什么单开一条路：完整一轮同步要碰 librime（导出 + 合并 + 部署），只为知道
/// 「我是不是被服务端断开了」代价太大，而且有活动会话时整轮会被推迟。设置页
/// 每隔几十秒叫一次这个，管理端断开才能很快反映到界面上，而不是等 30 分钟。
pub fn check_login() {
    // 网络请求不能占着调用线程：这条命令由 cmd 心跳线程消费，同一线程还要
    // 回写 state.json、补部署；一次超时就能把界面刷新一起卡住。
    if CHECK_IN_FLIGHT.swap(true, Ordering::SeqCst) {
        return; // 上一次还没回来，不叠加
    }
    let spawned = std::thread::Builder::new()
        .name("heng-sync-check".into())
        .spawn(|| {
            check_login_once();
            CHECK_IN_FLIGHT.store(false, Ordering::SeqCst);
        })
        .is_ok();
    if !spawned {
        CHECK_IN_FLIGHT.store(false, Ordering::SeqCst);
    }
}

fn check_login_once() {
    let Some(shared) = shared() else { return };
    let cfg = shared.config.lock_unpoisoned().clone();
    if !cfg.is_ready() {
        return; // 本来就没登录，没什么可校验的
    }
    let id = shared.status.lock_unpoisoned().installation_id.clone();
    if id.is_empty() {
        return;
    }
    let base = cfg.server_url.trim_end_matches('/').to_string();
    let auth = format!("Bearer {}", cfg.token);
    if let Err(SyncError::AuthLost(msg)) = register_device(&http_agent(), &base, &auth, &id) {
        shared.drop_login(&msg);
    }
}

/// 会话计数归零（`heng_end_session` 末尾调用）：有待合并标记则补跑一轮。
/// 无标记或定时器未起时什么都不做。
pub fn notify_sessions_idle() {
    if let Some(s) = shared() {
        // 两条补跑理由：
        // ① pending-merge 标记（defer / 会话启动轻拉取的遗留）
        // ② 有未上云的上屏字数（会话结束 flush：换设备前保证数据落服务端）
        if s.pending_path().exists() || s.pending_chars.load(Ordering::Relaxed) > 0 {
            s.request_run();
        }
    }
}

// ---- 事件触发（§6.1：上传侧字数阈值 + 拉取侧会话启动） ----

/// 上屏路径调用（`Engine::get_commit` 钩子，所有上屏路径的唯一汇合点）。
///
/// 热路径只做一次原子加；过阈值才碰锁。真正的同步在后台线程执行，
/// 打字进行中会被会话门闩 defer 到停顿——本函数永远不阻塞输入。
/// 未配置/停用时过阈值即清账（防陈旧计数在配置就绪后突发触发）。
pub fn record_commit(chars: usize) {
    if chars == 0 {
        return;
    }
    let Some(shared) = shared() else { return };
    if !shared.commit_gate(chars) {
        return;
    }
    // 罕见路径（过阈值）：以下才有配置锁
    {
        let cfg = shared.config.lock_unpoisoned();
        if !cfg.is_ready() || !cfg.enabled {
            drop(cfg);
            shared.pending_chars.store(0, Ordering::Relaxed);
            return;
        }
    }
    *shared.last_round_at.lock_unpoisoned() = now_unix();
    shared.pending_chars.store(0, Ordering::Relaxed);
    shared.request_run();
}

/// 会话创建路径调用（`Engine::create_session` 钩子）：距上一轮网络往返
/// 超过 SESSION_PULL_INTERVAL_SECS → 后台轻拉取。
///
/// 轻拉取 = 注册 + manifest + 下载他人槽位，**不含** librime 导出/合并/上传：
/// - 不需要会话门闩（不碰 librime），打字进行中也能安全执行
/// - 拉到新数据写 pending-merge 标记；合并仍走门闩路径——无会话立即补跑，
///   有会话由 `heng_end_session` → `notify_sessions_idle` 补跑
pub fn notify_session_started() {
    let Some(shared) = shared() else { return };
    {
        let cfg = shared.config.lock_unpoisoned();
        if !cfg.is_ready() || !cfg.enabled {
            return;
        }
    }
    if !shared.pull_gate() {
        return;
    }
    *shared.last_round_at.lock_unpoisoned() = now_unix();
    std::thread::Builder::new()
        .name("heng-sync-pull".into())
        .spawn(session_pull)
        .ok();
}

/// 轻拉取主体（后台线程）。全程不碰 librime：纯 HTTP + 原子落盘。
fn session_pull() {
    let Some(shared) = shared() else { return };
    let cfg = shared.config.lock_unpoisoned().clone();
    if !cfg.is_ready() || !cfg.enabled {
        return;
    }
    let id = shared.status.lock_unpoisoned().installation_id.clone();
    if id.is_empty() {
        return;
    }
    let base = cfg.server_url.trim_end_matches('/').to_string();
    let agent = http_agent();
    let auth = format!("Bearer {}", cfg.token);
    // 注册幂等，顺带刷新 last_seen_at（管理页"在线"语义 = 最近联系）
    if let Err(e) = register_device(&agent, &base, &auth, &id) {
        // 会话启动这条轻量路径也可能撞上「已被断开」：同样清登录态，
        // 否则用户要等到下一轮定时同步才会看到提示
        if let SyncError::AuthLost(msg) = e {
            shared.drop_login(&msg);
        }
        return;
    }
    let Ok(n) = pull_snapshots(&agent, &base, &auth, &id, shared) else {
        return;
    };
    if n == 0 {
        return;
    }
    // 有新数据 → 标记待合并。窗口期竞争说明：若此刻恰有完整轮在收尾清标记，
    // 那一轮自己的 pull 已拉到同样的文件并合并——标记丢了也不丢数据
    //（每轮完整同步都会重合并 sync/ 下全部外来文件）。
    if let Some(parent) = shared.pending_path().parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(
        shared.pending_path(),
        format!("session-pull {} files at {}", n, now_unix()),
    );
    if SESSIONS.count() == 0 {
        shared.request_run();
    }
}

// ---- 定时器 ----

fn start_timer(shared: &'static Shared) {
    if shared.timer_started.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::Builder::new()
        .name("heng-sync".into())
        .spawn(move || timer_loop(shared))
        .ok();
}

fn timer_loop(shared: &'static Shared) {
    // 启动后先尽快跑一轮：刚配好账号的用户期望立刻同步；
    // 之后按 interval / 退避节奏。
    shared.ctl.lock_unpoisoned().next_due = now_unix();
    loop {
        let (sleep, asap) = {
            let ctl = shared.ctl.lock_unpoisoned();
            if ctl.run_asap {
                (Duration::ZERO, true)
            } else {
                let wait = (ctl.next_due - now_unix()).max(0) as u64;
                (Duration::from_secs(wait.min(MAX_SLEEP_SECS)), false)
            }
        };
        if asap || sleep.is_zero() {
            shared.ctl.lock_unpoisoned().run_asap = false;
            let enabled = shared.config.lock_unpoisoned().enabled;
            let outcome = if enabled {
                run_sync(shared, false)
            } else {
                SyncOutcome::Skipped
            };
            let now = now_unix();
            let interval = shared.config.lock_unpoisoned().interval_secs.max(60);
            // 没有登录态（退出登录 / 被服务端断开）：没有可轮询的东西，
            // 直接睡到最长间隔，等「登录」或「立即同步」唤醒 —— 否则每
            // RETRY_SOON_SECS 醒一次空转
            let ready = shared.config.lock_unpoisoned().is_ready();
            let mut ctl = shared.ctl.lock_unpoisoned();
            let mut st = shared.status.lock_unpoisoned();
            match outcome {
                SyncOutcome::Skipped => {
                    ctl.next_due = now + if ready { RETRY_SOON_SECS } else { MAX_SLEEP_SECS as i64 }
                }
                SyncOutcome::Deferred => ctl.next_due = now + RETRY_SOON_SECS,
                SyncOutcome::Ok { downloaded, uploaded } => {
                    ctl.next_due = now + interval;
                    st.last_sync_at = Some(now);
                    st.last_downloaded = downloaded as i64;
                    st.last_uploaded = uploaded as i64;
                    st.consecutive_failures = 0;
                }
                SyncOutcome::Failed(e) => {
                    st.consecutive_failures += 1;
                    st.last_error = Some(e);
                    let backoff = backoff_secs(interval, st.consecutive_failures);
                    ctl.next_due = now + backoff;
                }
            }
        } else {
            let ctl = shared.ctl.lock_unpoisoned();
            let _ = shared.cv.wait_timeout(ctl, sleep);
        }
    }
}

/// 指数退避：interval × 2^n，封顶 6 小时。
fn backoff_secs(interval: i64, failures: i64) -> i64 {
    (interval << failures.min(6)).min(MAX_BACKOFF_SECS)
}

// ---- 一轮同步 ----

/// 会话创建门闩：librime 的 sync 会 `CleanupAllSessions` 摧毁全部会话，
/// `heng_start_session` 与 librime 导出合并互斥，不会出现「会话被摧毁但外壳
/// 仍持有旧句柄」。
///
/// 只在本地导出合并（`sync_user_data_blocking`）期间持有；网络请求（注册、拉取、
/// 上传，每个请求最长 `HTTP_TIMEOUT`）一律放在门闩之外 —— 否则服务器慢或断网时，
/// 宿主切换输入框新建会话会被卡住十几秒到几十秒。
/// 轮次之间的串行由 `Shared::running` 保证，与本门闩无关。
pub static SESSION_GATE: Mutex<()> = Mutex::new(());

fn run_sync(shared: &Shared, _force: bool) -> SyncOutcome {
    if shared.running.swap(true, Ordering::SeqCst) {
        return SyncOutcome::Skipped; // 已有轮次在跑
    }
    struct Guard<'a>(&'a Shared);
    impl Drop for Guard<'_> {
        fn drop(&mut self) {
            self.0.running.store(false, Ordering::SeqCst);
        }
    }
    let _guard = Guard(shared);

    let cfg = shared.config.lock_unpoisoned().clone();
    if !cfg.is_ready() {
        // 登录态本来就是空的：不覆盖状态文案。「被服务端断开」的说明（state =
        // revoked）就是这样留在界面上的 —— 退出登录那边已经把状态写成
        // not_configured 了，不需要这里再写一遍。
        return SyncOutcome::Skipped;
    }
    let id = shared.status.lock_unpoisoned().installation_id.clone();
    if id.is_empty() {
        return SyncOutcome::Failed("installation_id 未生成".into());
    }

    // 活动会话检查（快速路径：有会话就不必白跑网络；持门闩后还会复核）
    if SESSIONS.count() > 0 {
        return defer_sync(shared, "输入会话进行中，推迟合并");
    }

    shared.set_state("running", None);
    let base = cfg.server_url.trim_end_matches('/').to_string();
    let agent = http_agent();
    let auth = format!("Bearer {}", cfg.token);

    // 1. 注册/更新本机设备
    if let Err(e) = register_device(&agent, &base, &auth, &id) {
        return shared.note_failure(e);
    }

    // 2. 拉取其他设备快照（必须早于导出：librime 只合并已存在的文件）。
    //    不持门闩：只写 sync/<其他设备>/，librime 只在第 3 步读它们。
    let downloaded = match pull_snapshots(&agent, &base, &auth, &id, shared) {
        Ok(n) => n,
        Err(e) => return shared.note_failure(e),
    };

    // 3. 导出 + 合并 + 重导本机快照 —— 整轮唯一持门闩的一段
    let merged_chars;
    {
        let _gate = SESSION_GATE.lock_unpoisoned();
        // 复核：拉取期间可能有新会话建立，此时合并会摧毁它。已下载的快照留在
        // 磁盘上无害，下一轮会重新拉取覆盖。
        if SESSIONS.count() > 0 {
            return defer_sync(shared, "输入会话进行中，推迟合并");
        }
        if let Err(outcome) = merge_locked(shared) {
            return outcome;
        }
        // 合并已完成：此时删 pending-merge 标记（趁门闩还在、尚无新会话，
        // 避免第 4 步上传期间 session_pull 新写的标记被第 5 步误删）
        let _ = std::fs::remove_file(shared.pending_path());
        // 导出那一刻为止的上屏字数都已进快照；之后（上传期间）新上屏的不算
        merged_chars = shared.pending_chars.load(Ordering::Relaxed);
    }

    // 4. 上传本机快照（不持门闩：只读第 3 步导出的 sync/<本机>/，轮次由
    //    `running` 串行，没有别的写者）
    let uploaded = match push_snapshots(&agent, &base, &auth, &id, shared) {
        Ok(n) => n,
        Err(e) => return shared.note_failure(e),
    };

    // 5. 收尾
    // 字数触发器只扣掉已进快照的部分：上传期间会话可能已恢复、继续上屏，
    // 那部分要留给下一轮累计，不能直接清零
    shared.debit_pending_chars(merged_chars);
    shared.set_state("ok", None);
    SyncOutcome::Ok { downloaded, uploaded }
}

/// 第 3 步：librime 导出 + 合并。调用方必须持有 `SESSION_GATE`。
/// 失败时已写好状态，返回 `Err(outcome)` 供调用方直接返回。
fn merge_locked(shared: &Shared) -> Result<(), SyncOutcome> {
    if let Some(engine) = crate::global::engine_opt() {
        let _op = crate::global::OP_LOCK.lock_unpoisoned();
        match engine.sync_user_data_blocking() {
            Ok(true) => Ok(()),
            Ok(false) => {
                let e = "librime 导出快照失败".to_string();
                shared.set_state("error", Some(e.clone()));
                Err(SyncOutcome::Failed(e))
            }
            Err(e) => {
                let msg = format!("librime 同步调用失败: {e}");
                shared.set_state("error", Some(msg.clone()));
                Err(SyncOutcome::Failed(msg))
            }
        }
    } else {
        let e = "引擎未初始化".to_string();
        shared.set_state("error", Some(e.clone()));
        Err(SyncOutcome::Failed(e))
    }
}

/// 有活动会话：写下待合并标记，整轮推迟（librime sync 会 CleanupAllSessions，
/// 输入中执行会打断会话）。标记由 init()/heng_end_session 检查后补跑。
fn defer_sync(shared: &Shared, reason: &str) -> SyncOutcome {
    if let Some(parent) = shared.pending_path().parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(
        shared.pending_path(),
        format!("deferred at {}: {reason}\n", now_unix()),
    );
    shared.set_state("deferred", Some(reason.into()));
    SyncOutcome::Deferred
}

fn register_device(
    agent: &ureq::Agent,
    base: &str,
    auth: &str,
    id: &str,
) -> Result<(), SyncError> {
    let body = serde_json::json!({
        "installation_id": id,
        "display_name": hostname(),
        "platform": platform_tag(),
    });
    agent
        .post(&format!("{base}/api/devices"))
        .set("Authorization", auth)
        .send_json(&body)
        .map_err(|e| classify_http(e, "设备注册失败"))?;
    Ok(())
}

fn pull_snapshots(
    agent: &ureq::Agent,
    base: &str,
    auth: &str,
    self_id: &str,
    shared: &Shared,
) -> Result<usize, SyncError> {
    let manifest: Manifest = agent
        .get(&format!("{base}/api/sync/manifest"))
        .set("Authorization", auth)
        .call()
        .map_err(|e| classify_http(e, "manifest 拉取失败"))?
        .into_json()
        .map_err(|e| SyncError::Other(format!("manifest 解析失败: {e}")))?;

    let sync_root = shared.sync_root();
    let mut count = 0usize;
    for dev in manifest.devices.iter().filter(|d| d.installation_id != self_id) {
        for f in &dev.files {
            if !is_sync_file(&f.name) {
                continue;
            }
            let dest = sync_root.join(&dev.installation_id).join(&f.name);
            // 本地已有且 sha 一致 → 不传输（§7 开销约束）
            if let Ok(local) = std::fs::read(&dest) {
                if !f.sha256.is_empty() && sha256_hex(&local) == f.sha256 {
                    continue;
                }
            }
            let mut reader = agent
                .get(&format!(
                    "{base}/api/sync/file/{}/{}",
                    dev.installation_id, f.name
                ))
                .set("Authorization", auth)
                .call()
                .map_err(|e| classify_http(e, &format!("快照 {} 下载失败", f.name)))?
                .into_reader();
            let mut bytes = Vec::new();
            use std::io::Read;
            reader
                .read_to_end(&mut bytes)
                .map_err(|e| SyncError::Other(format!("快照 {} 读取失败: {e}", f.name)))?;
            // 完整性校验：不一致则丢弃（下轮重试）
            if !f.sha256.is_empty() && sha256_hex(&bytes) != f.sha256 {
                continue;
            }
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| SyncError::Other(format!("同步目录创建失败: {e}")))?;
            }
            static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp = dest.with_file_name(format!("{}.{seq}.downloading", f.name));
            if let Err(e) = std::fs::write(&tmp, &bytes).and_then(|_| std::fs::rename(&tmp, &dest))
            {
                let _ = std::fs::remove_file(&tmp);
                return Err(SyncError::Other(format!("快照 {} 落盘失败: {e}", f.name)));
            }
            count += 1;
        }
    }
    Ok(count)
}

fn push_snapshots(
    agent: &ureq::Agent,
    base: &str,
    auth: &str,
    self_id: &str,
    shared: &Shared,
) -> Result<usize, SyncError> {
    let dir = shared.sync_root().join(self_id);
    let mut count = 0usize;
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Ok(0); // 首次同步前目录不存在属正常
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_sync_file(&name) {
            continue;
        }
        let bytes = std::fs::read(entry.path())
            .map_err(|e| SyncError::Other(format!("读取本机快照 {name} 失败: {e}")))?;
        if bytes.is_empty() {
            continue;
        }
        agent
            .put(&format!("{base}/api/sync/file/{self_id}/{name}"))
            .set("Authorization", auth)
            .send_bytes(&bytes)
            .map_err(|e| classify_http(e, &format!("快照 {name} 上传失败")))?;
        count += 1;
    }
    Ok(count)
}

// ---- 纯函数 ----

/// 同步单元只含 `*.userdb.txt`：rimesync 的快照目录另含配置目录根目录的
/// `*.custom.yaml` 与 `installation.yaml`（BackupConfigFiles 的产物），
/// 两者不参与同步（SYNC-PLAN §1）。
pub fn is_sync_file(name: &str) -> bool {
    name.ends_with(".userdb.txt") && name.len() > ".userdb.txt".len()
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn normalize_base(url: &str) -> Result<String, String> {
    let u = url.trim();
    if !u.starts_with("http://") && !u.starts_with("https://") {
        return Err("服务器地址必须以 http:// 或 https:// 开头".into());
    }
    if u.len() < 9 {
        return Err("服务器地址过短".into());
    }
    Ok(u.trim_end_matches('/').to_string())
}

fn http_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(HTTP_TIMEOUT)
        .timeout_read(HTTP_TIMEOUT)
        .timeout_write(HTTP_TIMEOUT)
        .build()
}

// ---- 请求失败的分类 ----

/// 一轮同步可预期的两类失败，区别只在**本地怎么收场**。
enum SyncError {
    /// 登录态已经没了：401（口令被改过、令牌被清）或 403 `device_revoked`
    /// （管理端把这台设备断开了）。清本地令牌、停自动同步、状态写 `revoked`，
    /// 让用户重新登录 —— 令牌不会自己变回来，退避重试只是白耗。
    AuthLost(String),
    /// 网络、5xx、落盘、librime：按指数退避重试。
    Other(String),
}

impl SyncError {
    fn message(self) -> String {
        match self {
            SyncError::AuthLost(m) | SyncError::Other(m) => m,
        }
    }
}

/// 把 ureq 的失败分类。判定**靠响应体里的 `code`**，不靠文案：服务端只在
/// 需要客户端分支处理时才填这个字段（目前只有 `device_revoked`）。
///
/// 401 一律算登录态丢失：服务端在「令牌不在库里」和「口令被改过」两种情况下
/// 都回 401，两者对客户端的处置相同。
fn classify_http(e: ureq::Error, what: &str) -> SyncError {
    match e {
        ureq::Error::Status(code, resp) => {
            let body: serde_json::Value = resp.into_json().unwrap_or(serde_json::Value::Null);
            let tag = body.get("code").and_then(|c| c.as_str()).unwrap_or("");
            let text = body
                .get("error")
                .and_then(|c| c.as_str())
                .unwrap_or(what)
                .to_string();
            classify_status(code, tag, &text, what)
        }
        ureq::Error::Transport(t) => SyncError::Other(format!("{what}: {t}")),
    }
}

/// 状态码 + `code` 标签 → 处置方式（纯函数，便于单测覆盖三种分支）。
fn classify_status(code: u16, tag: &str, text: &str, what: &str) -> SyncError {
    if code == 401 {
        SyncError::AuthLost(format!("登录已失效（{text}），请重新登录"))
    } else if code == 403 && tag == "device_revoked" {
        SyncError::AuthLost(text.to_string())
    } else {
        SyncError::Other(format!("{what}: HTTP {code} {text}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 服务端撤登录态的两种码都要落到「清令牌」这一路；其余按普通失败退避。
    /// 判定靠 `code` 不靠文案 —— 改文案不该影响客户端行为。
    #[test]
    fn classify_status_splits_auth_lost_from_retryable() {
        assert!(matches!(
            classify_status(401, "", "令牌无效或已过期", "设备注册失败"),
            SyncError::AuthLost(_)
        ));
        assert!(matches!(
            classify_status(403, "device_revoked", "这台设备已被服务端断开", "设备注册失败"),
            SyncError::AuthLost(_)
        ));
        // 非管理员的 403 不该清掉输入法的登录态：那说明账号没权限，不是设备被踢
        assert!(matches!(
            classify_status(403, "not_admin", "该账号不是管理员", "设备注册失败"),
            SyncError::Other(_)
        ));
        // 5xx / 404 一律重试
        assert!(matches!(classify_status(500, "", "内部错误", "上传"), SyncError::Other(_)));
        assert!(matches!(classify_status(404, "", "设备未注册", "上传"), SyncError::Other(_)));
    }

    #[test]
    fn installation_id_format() {
        let id = generate_installation_id();
        assert!(id.starts_with(&format!("{}-", platform_tag())));
        assert!(id.contains(&format!("-{}-", hostname())));
        let tail = id.rsplit('-').next().unwrap();
        assert_eq!(tail.len(), 6);
        assert!(tail.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(is_heng_installation_id(&id));
    }

    #[test]
    fn uuid_is_replaced_by_readable_id() {
        // librime 自生成的 UUID 不是我们的格式 → 应被改写
        assert!(!is_heng_installation_id("73074379-e61e-40cf-a492-b955193a5191"));
        assert!(!is_heng_installation_id(""));
        assert!(!is_heng_installation_id("win-a-1A2B3")); // 末段 5 位
        assert!(is_heng_installation_id("windows-dmz-pc-1A2B3C"));
    }

    #[test]
    fn ensure_id_writes_installation_yaml_and_keeps_other_keys() {
        let dir = std::env::temp_dir().join(format!("heng-sync-inst-{}", now_unix()));
        std::fs::create_dir_all(&dir).unwrap();
        // 模拟 librime 刚部署完的 installation.yaml（UUID + 其余键）
        std::fs::write(
            dir.join("installation.yaml"),
            "distribution_code_name: heng\ninstallation_id: \"73074379-e61e-40cf-a492-b955193a5191\"\nrime_version: 1.17.0\n",
        )
        .unwrap();
        let id = ensure_installation_id(&dir);
        assert!(is_heng_installation_id(&id));
        // 再次调用不重复生成
        assert_eq!(ensure_installation_id(&dir), id);
        let text = std::fs::read_to_string(dir.join("installation.yaml")).unwrap();
        assert!(text.contains("distribution_code_name: heng"));
        assert!(text.contains("rime_version"));
        assert!(text.contains(&id));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_file_filter() {
        assert!(is_sync_file("rime_ice.userdb.txt"));
        assert!(is_sync_file("luna_pinyin.userdb.txt"));
        assert!(!is_sync_file("weasel.custom.yaml"));
        assert!(!is_sync_file("installation.yaml"));
        assert!(!is_sync_file(".userdb.txt"));
        assert!(!is_sync_file("userdb.txt"));
    }

    #[test]
    fn sha256_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(sha256_hex(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    }

    #[test]
    fn backoff_doubles_and_caps() {
        // interval 1800s（30 分钟）：30m → 1h → 2h → 4h → 触顶 6h
        assert_eq!(backoff_secs(1800, 1), 3600);
        assert_eq!(backoff_secs(1800, 2), 7200);
        assert_eq!(backoff_secs(1800, 3), 14400);
        assert_eq!(backoff_secs(1800, 4), MAX_BACKOFF_SECS); // 28800 被截到 6h
        assert_eq!(backoff_secs(1800, 6), MAX_BACKOFF_SECS);
        assert_eq!(backoff_secs(1800, 10), MAX_BACKOFF_SECS);
        assert_eq!(MAX_BACKOFF_SECS, 6 * 3600);
    }

    fn trigger_shared() -> Shared {
        let dir = std::env::temp_dir().join(format!("heng-sync-trig-{}-{}", now_unix(), std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Shared::new(dir)
    }

    /// 字数触发闸：累计不过阈值不触发；过阈值且间隔闸已开 → 触发；
    /// 间隔闸未过 → 计数保留（不触发也不清零）。
    #[test]
    fn commit_gate_threshold_and_throttle() {
        let shared = trigger_shared();
        // 阈值以下：不触发，计数累计
        assert!(!shared.commit_gate(100));
        assert!(!shared.commit_gate(99));
        assert_eq!(shared.pending_chars.load(Ordering::Relaxed), 199);
        // last_round_at = 0（从未往返）→ 间隔闸必开 → 过阈值即触发
        assert!(shared.commit_gate(1));
        // 调用方语义：触发后清零
        shared.pending_chars.store(0, Ordering::Relaxed);
        *shared.last_round_at.lock_unpoisoned() = now_unix();
        assert_eq!(shared.pending_chars.load(Ordering::Relaxed), 0);

        // 间隔闸未过：过阈值也不触发，计数保留
        assert!(!shared.commit_gate(COMMIT_TRIGGER_CHARS as usize));
        assert_eq!(
            shared.pending_chars.load(Ordering::Relaxed),
            COMMIT_TRIGGER_CHARS
        );
        // 间隔闸一过（模拟 2 分钟前完成过往返），下次上屏立即触发
        *shared.last_round_at.lock_unpoisoned() = now_unix() - MIN_TRIGGER_INTERVAL_SECS - 1;
        assert!(shared.commit_gate(1));
    }

    /// 会话启动拉取闸：从未往返必过；间隔内不过；间隔已过再过。
    #[test]
    fn pull_gate_min_interval() {
        let shared = trigger_shared();
        assert!(shared.pull_gate(), "首次（last_round_at=0）必过闸");
        *shared.last_round_at.lock_unpoisoned() = now_unix();
        assert!(!shared.pull_gate(), "间隔内不过闸");
        *shared.last_round_at.lock_unpoisoned() =
            now_unix() - SESSION_PULL_INTERVAL_SECS - 1;
        assert!(shared.pull_gate(), "间隔已过再过闸");
    }

    /// 会话结束 flush 语义：有未上云字数或待合并标记即应补跑（判定条件与
    /// notify_sessions_idle 一致，这里验证两个条件的组合逻辑）。
    #[test]
    fn idle_flush_conditions() {
        let shared = trigger_shared();
        // 无标记无字数：不补跑
        assert!(!shared.pending_path().exists());
        assert_eq!(shared.pending_chars.load(Ordering::Relaxed), 0);
        // 有字数无标记：补跑（flush）
        shared.pending_chars.store(5, Ordering::Relaxed);
        assert!(shared.pending_path().exists() || shared.pending_chars.load(Ordering::Relaxed) > 0);
        // 有标记无字数：补跑（待合并）。生产路径写标记前都会 create_dir_all
        //（defer_sync / session_pull），测试同样先建目录
        shared.pending_chars.store(0, Ordering::Relaxed);
        std::fs::create_dir_all(shared.pending_path().parent().unwrap()).unwrap();
        std::fs::write(shared.pending_path(), "x").unwrap();
        assert!(shared.pending_path().exists() || shared.pending_chars.load(Ordering::Relaxed) > 0);
        let _ = std::fs::remove_file(shared.pending_path());
    }

    #[test]
    fn normalize_base_url() {
        assert_eq!(normalize_base("http://127.0.0.1:8080/").unwrap(), "http://127.0.0.1:8080");
        assert_eq!(normalize_base(" https://a.b ").unwrap(), "https://a.b");
        assert!(normalize_base("127.0.0.1:8080").is_err());
        assert!(normalize_base("ftp://x").is_err());
    }

    #[test]
    fn config_save_load_roundtrip() {
        let dir = std::env::temp_dir().join(format!("heng-sync-cfg-{}", now_unix()));
        std::fs::create_dir_all(&dir).unwrap();
        let shared = Shared::new(dir.clone());
        {
            let mut cfg = shared.config.lock_unpoisoned();
            cfg.server_url = "http://127.0.0.1:8080".into();
            cfg.username = "alice".into();
            cfg.token = "deadbeef:0123".into();
            cfg.enabled = false;
            cfg.interval_secs = 600;
        }
        shared.save_config().unwrap();
        let shared2 = Shared::new(dir.clone());
        shared2.load_config();
        let cfg = shared2.config.lock_unpoisoned();
        assert_eq!(cfg.server_url, "http://127.0.0.1:8080");
        assert_eq!(cfg.username, "alice");
        assert_eq!(cfg.token, "deadbeef:0123");
        assert!(!cfg.enabled);
        assert_eq!(cfg.interval_secs, 600);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pending_merge_marker_lifecycle() {
        let dir = std::env::temp_dir().join(format!("heng-sync-pend-{}", now_unix()));
        std::fs::create_dir_all(&dir).unwrap();
        let shared = Shared::new(dir.clone());
        assert!(!shared.pending_path().exists());
        let _ = std::fs::create_dir_all(shared.pending_path().parent().unwrap());
        std::fs::write(shared.pending_path(), "deferred\n").unwrap();
        assert!(shared.pending_path().exists());
        assert!(shared.status_snapshot().pending_merge);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_interval_is_thirty_minutes() {
        // derive(Default) 会给 interval_secs 零值；Shared::new 必须显式兜底
        let dir = std::env::temp_dir().join(format!("heng-sync-itv-{}", now_unix()));
        std::fs::create_dir_all(&dir).unwrap();
        let shared = Shared::new(dir.clone());
        assert_eq!(
            shared.config.lock_unpoisoned().interval_secs,
            DEFAULT_INTERVAL_SECS
        );
        // 落盘再读回：save_config 的 max(60) 不得把 1800 压成 60
        shared.save_config().unwrap();
        let shared2 = Shared::new(dir.clone());
        shared2.load_config();
        assert_eq!(
            shared2.config.lock_unpoisoned().interval_secs,
            DEFAULT_INTERVAL_SECS
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hostname_sanitize() {
        assert_eq!(sanitize_host("DMZ-PC"), "dmz-pc");
        assert_eq!(sanitize_host("my host!"), "my-host");
        assert_eq!(sanitize_host("--"), "unknown");
        // 截断到 24 字符（platform + '-' + host + '-' + 6 位随机 ≤ 64）
        assert_eq!(
            sanitize_host("averylonghostnamethatiswaytoolong"),
            "averylonghostnamethatisw"
        );
    }

    /// 上传在门闩外进行：导出后、上传完成前新上屏的字数不能被清零，
    /// 若期间已触发新一轮（计数被清零）也不能下溢。
    #[test]
    fn debit_pending_chars_preserves_mid_upload_commits() {
        let shared = trigger_shared();
        shared.pending_chars.store(50, Ordering::Relaxed);
        let merged = shared.pending_chars.load(Ordering::Relaxed);
        // 上传期间用户又打了 12 个字
        shared.pending_chars.fetch_add(12, Ordering::Relaxed);
        shared.debit_pending_chars(merged);
        assert_eq!(shared.pending_chars.load(Ordering::Relaxed), 12);
        // 若上传期间计数已被 record_commit 清零，扣减饱和到 0 不下溢
        shared.pending_chars.store(0, Ordering::Relaxed);
        shared.debit_pending_chars(merged);
        assert_eq!(shared.pending_chars.load(Ordering::Relaxed), 0);
    }
}
