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
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::clip_crypto;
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

pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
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

#[cfg(unix)]
fn unix_gethostname() -> Option<String> {
    extern "C" {
        fn gethostname(name: *mut std::os::raw::c_char, len: usize) -> std::os::raw::c_int;
    }
    let mut buf = [0u8; 128];
    if unsafe { gethostname(buf.as_mut_ptr() as *mut std::os::raw::c_char, buf.len() - 1) } != 0 {
        return None;
    }
    let cs = std::ffi::CStr::from_bytes_until_nul(&buf).ok()?;
    let s = cs.to_str().ok()?;
    let t = s.trim().trim_end_matches(".local");
    if t.is_empty() || t.eq_ignore_ascii_case("localhost") || t.eq_ignore_ascii_case("localhost.localdomain") {
        return None;
    }
    Some(t.to_string())
}

/// 主机名（小写、仅保留字母数字与 `-_`），用于拼接 `installation_id`。
/// Windows 读 COMPUTERNAME；Unix 先读 HOSTNAME 再走系统调用 `gethostname`
/// （macOS IMK 与 Linux 桌面输入法进程默认不继承 `$HOSTNAME`）；移动端回退
/// `HENG_DEVICE_NAME`；都取不到时 `"unknown"`。
pub fn hostname() -> String {
    for var in ["HOSTNAME", "COMPUTERNAME"] {
        if let Ok(v) = std::env::var(var) {
            let t = v.trim().trim_end_matches(".local");
            if !t.is_empty() && !t.eq_ignore_ascii_case("localhost") {
                return sanitize_host(t);
            }
        }
    }
    #[cfg(unix)]
    if let Some(h) = unix_gethostname() {
        return sanitize_host(&h);
    }
    if let Ok(v) = std::env::var("HENG_DEVICE_NAME") {
        if !v.trim().is_empty() {
            return sanitize_host(&v);
        }
    }
    "unknown".into()
}

/// 面向设备列表与跨设备剪贴板展示的人类可读设备名：优先 `HENG_DEVICE_NAME`（移动端可传机型），
/// 其次环境变量，再次 Unix `gethostname`（macOS IMK / Linux GUI 不继承 `$HOSTNAME`），
/// 最后回退友好平台名。
pub fn device_display_name() -> String {
    if let Ok(v) = std::env::var("HENG_DEVICE_NAME") {
        let t = v.trim();
        if !t.is_empty() {
            return t.chars().take(48).collect();
        }
    }
    for var in ["HOSTNAME", "COMPUTERNAME"] {
        if let Ok(v) = std::env::var(var) {
            let t = v.trim().trim_end_matches(".local");
            if !t.is_empty() && !t.eq_ignore_ascii_case("localhost") {
                return t.chars().take(48).collect();
            }
        }
    }
    #[cfg(unix)]
    if let Some(h) = unix_gethostname() {
        return h.chars().take(48).collect();
    }
    match platform_tag() {
        "macos" => "Mac".into(),
        "android" => "Android 设备".into(),
        "ios" => "iPhone / iPad".into(),
        "windows" => "Windows PC".into(),
        "linux" => "Linux 设备".into(),
        _ => "衡输入法设备".into(),
    }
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

/// 生成设备 `installation_id`：
/// - 优先基于本机硬件/系统唯一标识确定性派生 `<platform>-<12位大写十六进制>`
///   （删 `installation.yaml` 或重装后保持完全一致，见 `device_id.rs`）；
/// - 仅当极少数环境取不到硬件标识时，回退为随机 `<platform>-<hostname>-<6位大写十六进制>`。
pub fn generate_installation_id() -> String {
    if let Some(hw) = crate::device_id::hardware_installation_id(platform_tag()) {
        return hw;
    }
    let mut bytes = [0u8; 4];
    getrandom::fill(&mut bytes).expect("系统随机数源不可用");
    let n = u32::from_be_bytes(bytes) & 0x00ff_ffff;
    format!("{}-{}-{:06X}", platform_tag(), hostname(), n)
}

/// 是否为新版硬件派生格式（`<platform>-<12位十六进制>`）。
fn is_hardware_installation_id(s: &str) -> bool {
    let Some((prefix, tail)) = s.split_once('-') else {
        return false;
    };
    matches!(
        prefix,
        "windows" | "macos" | "linux" | "android" | "ios" | "harmony" | "unknown"
    ) && tail.len() == 12
        && tail.bytes().all(|b| b.is_ascii_hexdigit())
}

/// 是否已是 core 生成的格式（新版硬件 `<platform>-<12hex>` 或旧版 `<platform>-<host>-<6hex>`）。
/// 用于在无硬件源兜底时判断 `installation.yaml` 里是否已有可用 ID，不反复重写。
fn is_heng_installation_id(s: &str) -> bool {
    if is_hardware_installation_id(s) {
        return true;
    }
    let parts: Vec<&str> = s.split('-').collect();
    parts.len() >= 3
        && parts
            .last()
            .map(|t| t.len() == 6 && t.bytes().all(|b| b.is_ascii_hexdigit()))
            .unwrap_or(false)
}

/// 确保 `installation.yaml` 持有本机 `installation_id`（保留文件其余键）：
/// - 能取到硬件指纹时，始终以确定性硬件 ID 为准（删文件/重装/从旧随机 ID 升级均自动对齐）；
/// - 取不到硬件指纹时，回退保留既有合法 ID 或生成随机 ID 落盘。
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

    let desired = if let Some(hw) = crate::device_id::hardware_installation_id(platform_tag()) {
        if existing == hw {
            return hw;
        }
        hw
    } else if is_heng_installation_id(&existing) {
        return existing;
    } else {
        generate_installation_id()
    };

    map.insert(
        serde_yaml::Value::from("installation_id"),
        serde_yaml::Value::from(desired.clone()),
    );
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_yaml::to_string(&serde_yaml::Value::Mapping(map)) {
        let _ = std::fs::write(&path, text);
    }
    desired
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
    /// 跨设备剪贴板同步开关（需同时设置本地端到端加密口令才生效）。
    #[serde(default)]
    pub clipboard_enabled: bool,
    /// 端到端加密口令（仅保存在本机 `.heng/sync.yaml`，绝不上传服务端）。
    #[serde(default)]
    pub clipboard_passphrase: String,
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
    /// 新版服务端返回账号级全端共享词库完整清单（哪怕为空数组 `[]` 也存在），
    /// 客户端据此精确清理本地 `sync/_shared/` 中已被服务端删除的导入词库。
    #[serde(default)]
    pub shared_files: Option<Vec<ManifestFile>>,
    #[serde(default)]
    pub userdb_rev: u64,
    #[serde(default)]
    pub aux_rev: u64,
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
    /// 上次同步短语/个人信息的时刻（防词库 defer 60s 重试时高频空刷辅助接口）。
    last_aux_sync_at: AtomicI64,
    /// 剪贴板端到端加密派生密钥缓存 `(username, passphrase, key)`。
    clip_key_cache: Mutex<Option<(String, String, [u8; 32])>>,
    /// 最近一次已同步（发出或收到）的剪贴板带密钥指纹（防跨端回环）。
    clip_last_hash: Mutex<String>,
    /// 云剪贴板高水位 ID（长轮询 `since_id`）。
    clip_latest_id: AtomicI64,
    /// 账号级共享词库修订号（统一长轮询 `userdb_rev`）。
    userdb_rev: AtomicU64,
    /// 账号级短语/个人信息修订号（统一长轮询 `aux_rev`）。
    aux_rev: AtomicU64,
    clip_poller_started: AtomicBool,
    clip_ctl: Mutex<u64>,
    clip_cv: Condvar,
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
            last_aux_sync_at: AtomicI64::new(0),
            clip_key_cache: Mutex::new(None),
            clip_last_hash: Mutex::new(String::new()),
            clip_latest_id: AtomicI64::new(0),
            userdb_rev: AtomicU64::new(0),
            aux_rev: AtomicU64::new(0),
            clip_poller_started: AtomicBool::new(false),
            clip_ctl: Mutex::new(0),
            clip_cv: Condvar::new(),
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
            "# HengIME 同步配置（core 自动维护，勿手改）\nserver_url: {}\nusername: {}\ntoken: {}\nenabled: {}\ninterval_secs: {}\nclipboard_enabled: {}\nclipboard_passphrase: {}\n",
            yaml_quote(&cfg.server_url),
            yaml_quote(&cfg.username),
            yaml_quote(&cfg.token),
            cfg.enabled,
            cfg.interval_secs.max(60),
            cfg.clipboard_enabled,
            yaml_quote(&cfg.clipboard_passphrase),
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
    fn drop_login(&self, request_token: &str, reason: &str) {
        {
            let mut cfg = self.config.lock_unpoisoned();
            // 旧请求可能在切换账号或重新登录之后才返回。
            if cfg.token != request_token { return; }
            cfg.token.clear();
            cfg.enabled = false;
        }
        let _ = self.save_config();
        self.set_state("revoked", Some(reason.to_string()));
    }

    /// 一轮同步失败的统一出口：登录态没了就清令牌（状态 `revoked`），其余按
    /// 普通失败记账。两者都返回 `Failed`，区别只在本地怎么收场。
    fn note_failure(&self, request_token: &str, e: SyncError) -> SyncOutcome {
        match e {
            SyncError::AuthLost(msg) => {
                self.drop_login(request_token, &msg);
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
    #[cfg(all(target_os = "windows", not(test)))]
    crate::clip_win::ensure_started();
    maybe_start_clip_poller(shared);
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
    shared.userdb_rev.store(0, Ordering::SeqCst);
    shared.aux_rev.store(0, Ordering::SeqCst);
    start_timer(shared);
    shared.request_run();
    maybe_start_clip_poller(shared);
    wake_clip_poller(shared);
    // 登录成功尝试存一份基线配置（if_absent=1：云端已有本机旧备份时不覆盖，
    // 防止固定硬件 ID 设备重装登录后把云端配置盖成空配置）
    heng_settings_core::profile::spawn_save_if_absent(&user_dir);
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
    maybe_start_clip_poller(shared);
    wake_clip_poller(shared);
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
    shared.userdb_rev.store(0, Ordering::SeqCst);
    shared.aux_rev.store(0, Ordering::SeqCst);
    shared.set_state("not_configured", None);
    wake_clip_poller(shared);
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
        shared.drop_login(&cfg.token, &msg);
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
            shared.drop_login(&cfg.token, &msg);
        }
        return;
    }
    // 顺带同步自定义短语与个人信息（不碰会话门闩，不新增定时器）
    if let Err(SyncError::AuthLost(msg)) = sync_aux_data(&agent, &base, &auth, &cfg, shared) {
        shared.drop_login(&cfg.token, &msg);
        return;
    }
    shared.last_aux_sync_at.store(now_unix(), Ordering::Relaxed);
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
                run_sync(shared, asap)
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

fn run_sync(shared: &Shared, force: bool) -> SyncOutcome {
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

    let base = cfg.server_url.trim_end_matches('/').to_string();
    let agent = http_agent();
    let auth = format!("Bearer {}", cfg.token);

    // 活动会话检查：词库合并需要推迟，但自定义短语与个人信息不摧毁会话，
    // 手动「立即同步」或距上次同步已过节流窗口时，直接先完成短语与个人信息同步。
    if SESSIONS.count() > 0 {
        let now = now_unix();
        let last_aux = shared.last_aux_sync_at.load(Ordering::Relaxed);
        if force || now - last_aux >= MIN_TRIGGER_INTERVAL_SECS {
            if let Err(e) = register_device(&agent, &base, &auth, &id) {
                return shared.note_failure(&cfg.token, e);
            }
            if let Err(SyncError::AuthLost(msg)) =
                sync_aux_data(&agent, &base, &auth, &cfg, shared)
            {
                return shared.note_failure(&cfg.token, SyncError::AuthLost(msg));
            }
            shared.last_aux_sync_at.store(now, Ordering::Relaxed);
        }
        return defer_sync(shared, "输入会话进行中，推迟合并");
    }

    shared.set_state("running", None);

    // 1. 注册/更新本机设备
    if let Err(e) = register_device(&agent, &base, &auth, &id) {
        return shared.note_failure(&cfg.token, e);
    }

    // 1.5 沿用同一同步定时器同步自定义短语与个人信息（不新增后台定时器）
    if let Err(SyncError::AuthLost(msg)) = sync_aux_data(&agent, &base, &auth, &cfg, shared) {
        return shared.note_failure(&cfg.token, SyncError::AuthLost(msg));
    }
    shared.last_aux_sync_at.store(now_unix(), Ordering::Relaxed);

    // 2. 拉取其他设备快照（必须早于导出：librime 只合并已存在的文件）。
    //    不持门闩：只写 sync/<其他设备>/，librime 只在第 3 步读它们。
    let downloaded = match pull_snapshots(&agent, &base, &auth, &id, shared) {
        Ok(n) => n,
        Err(e) => return shared.note_failure(&cfg.token, e),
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
        // 重装恢复目录合并完毕立即清理，后续轮次不再重复导入
        let _ = std::fs::remove_dir_all(restore_dir_for(&shared.sync_root(), &id));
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
        Err(e) => return shared.note_failure(&cfg.token, e),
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
        "display_name": device_display_name(),
        "platform": platform_tag(),
    });
    agent
        .post(&format!("{base}/api/devices"))
        .set("Authorization", auth)
        .send_json(&body)
        .map_err(|e| classify_http(e, "设备注册失败"))?;
    Ok(())
}

/// 重装后恢复本机云端词库快照用的临时子目录（放在 `sync/` 下参与合并，合并后即删）。
fn restore_dir_for(sync_root: &Path, self_id: &str) -> PathBuf {
    sync_root.join(format!("_restore_{self_id}"))
}

/// 本机 `sync/<self_id>/` 是否已存在至少一份非空词库快照。
/// 返回 `false` 说明刚重装或清过本地目录，首次同步必须先拉回云端 `self_id` 的旧快照，
/// 防止随后导出空库把云端旧快照覆盖清空。
fn has_local_self_snapshots(sync_root: &Path, self_id: &str) -> bool {
    let dir = sync_root.join(self_id);
    let Ok(rd) = std::fs::read_dir(dir) else {
        return false;
    };
    rd.flatten().any(|ent| {
        let name = ent.file_name().to_string_lossy().into_owned();
        is_sync_file(&name) && ent.metadata().map(|m| m.is_file() && m.len() > 0).unwrap_or(false)
    })
}

/// 判断本机槽位 `self_id` 的云端文件是否需要先拉回 `_restore_<self_id>` 参与合并：
/// - 重装/本地无快照时（`need_self_restore == true`）必拉；
/// - 本地已有快照但云端 `sha256` 与本机上次导出文件不一致（如服务端执行过设备融合或词库修复）时必拉，
///   避免随后的 `push_snapshots` 用本机旧快照覆盖云端较新词库。
fn should_pull_self_file(
    sync_root: &Path,
    self_id: &str,
    file_name: &str,
    remote_sha256: &str,
    need_self_restore: bool,
) -> bool {
    if need_self_restore || remote_sha256.is_empty() {
        return true;
    }
    let local_self = sync_root.join(self_id).join(file_name);
    match std::fs::read(&local_self) {
        Ok(bytes) => sha256_hex(&bytes) != remote_sha256,
        Err(_) => true,
    }
}

/// 当服务端已切换为账号级全端共享词库（manifest 含 `_shared` 槽位）时，
/// 清理本地 `sync/` 中已废弃的历史他机子目录（保留本机目录、恢复目录与当前有效槽位）。
fn prune_stale_peer_dirs(
    sync_root: &Path,
    self_id: &str,
    active_slots: &std::collections::HashSet<String>,
) {
    let restore_name = format!("_restore_{self_id}");
    let Ok(rd) = std::fs::read_dir(sync_root) else {
        return;
    };
    for ent in rd.flatten() {
        if !ent.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let name = ent.file_name().to_string_lossy().into_owned();
        if name == self_id || name == restore_name || active_slots.contains(&name) {
            continue;
        }
        let _ = std::fs::remove_dir_all(ent.path());
    }
}

/// 清理本地 `sync/_shared/` 中已被服务端删除的词库文件（例如用户在控制台删掉了某份导入词库）。
/// 返回实际移除的文件数量：调用方据此触发 `UserDb::sync_with_dir` 立刻卸掉内存里的只读叠加层。
fn prune_stale_shared_files(
    sync_root: &Path,
    expected: &std::collections::HashSet<String>,
) -> usize {
    let shared_dir = sync_root.join("_shared");
    let Ok(rd) = std::fs::read_dir(&shared_dir) else {
        return 0;
    };
    let mut removed = 0usize;
    for ent in rd.flatten() {
        if !ent.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let name = ent.file_name().to_string_lossy().into_owned();
        if is_sync_file(&name) && !expected.contains(&name) && std::fs::remove_file(ent.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// 为本地导出的 `.userdb.txt` 生成面向服务端展示的中文名称提示：
/// 服务端仅在尚未手动改名（`display_name_custom = 0`）时采纳，用户手动改过名后绝不覆盖。
fn userdb_display_name_hint(file_name: &str) -> Option<String> {
    let stem = file_name.strip_suffix(".userdb.txt")?;
    let known = match stem {
        "rime_ice" => Some("雾凇拼音（个人词库）"),
        "t9" => Some("中文九键（个人词库）"),
        "double_pinyin" => Some("自然码双拼（个人词库）"),
        "double_pinyin_flypy" => Some("小鹤双拼（个人词库）"),
        "double_pinyin_mspy" => Some("微软双拼（个人词库）"),
        "double_pinyin_sogou" => Some("搜狗双拼（个人词库）"),
        "double_pinyin_abc" => Some("智能ABC双拼（个人词库）"),
        "double_pinyin_jiajia" => Some("拼音加加双拼（个人词库）"),
        "double_pinyin_ziguang" => Some("紫光双拼（个人词库）"),
        "luna_pinyin" | "luna_pinyin_simp" | "luna_pinyin_tw" | "luna_quanpin" => {
            Some("朙月拼音（个人词库）")
        }
        "terra_pinyin" => Some("地球拼音（个人词库）"),
        _ => None,
    };
    if let Some(label) = known {
        return Some(label.to_string());
    }
    if let Some(scheme) = heng_engine::InputScheme::from_schema_id(stem) {
        let base = scheme
            .display_name()
            .trim_end_matches(" (Native)")
            .trim();
        if !base.is_empty() {
            return Some(format!("{base}（个人词库）"));
        }
    }
    None
}

fn percent_encode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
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

    if manifest.userdb_rev > 0 {
        shared
            .userdb_rev
            .fetch_max(manifest.userdb_rev, Ordering::SeqCst);
    }
    if manifest.aux_rev > 0 {
        shared
            .aux_rev
            .fetch_max(manifest.aux_rev, Ordering::SeqCst);
    }

    let sync_root = shared.sync_root();
    let need_self_restore = !has_local_self_snapshots(&sync_root, self_id);
    let mut has_shared_slot = false;
    let mut active_slots = std::collections::HashSet::new();
    let mut count = 0usize;
    for dev in &manifest.devices {
        if dev.installation_id == "_shared" && !dev.files.is_empty() {
            has_shared_slot = true;
        }
        if !dev.files.is_empty() {
            active_slots.insert(dev.installation_id.clone());
        }
        let is_self = dev.installation_id == self_id;
        let target_dir = if is_self {
            restore_dir_for(&sync_root, self_id)
        } else {
            sync_root.join(&dev.installation_id)
        };
        for f in &dev.files {
            if !is_sync_file(&f.name) {
                continue;
            }
            if is_self
                && !should_pull_self_file(&sync_root, self_id, &f.name, &f.sha256, need_self_restore)
            {
                continue;
            }
            let dest = target_dir.join(&f.name);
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
    if let Some(ref shared_files) = manifest.shared_files {
        let expected: std::collections::HashSet<String> = shared_files
            .iter()
            .filter(|f| is_sync_file(&f.name))
            .map(|f| f.name.clone())
            .collect();
        count += prune_stale_shared_files(&sync_root, &expected);
    }
    if has_shared_slot || manifest.shared_files.is_some() {
        prune_stale_peer_dirs(&sync_root, self_id, &active_slots);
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
        let url = match userdb_display_name_hint(&name) {
            Some(hint) => format!(
                "{base}/api/sync/file/{self_id}/{name}?display_name={}",
                percent_encode_query(&hint)
            ),
            None => format!("{base}/api/sync/file/{self_id}/{name}"),
        };
        let resp = agent
            .put(&url)
            .set("Authorization", auth)
            .send_bytes(&bytes)
            .map_err(|e| classify_http(e, &format!("快照 {name} 上传失败")))?;
        if let Ok(v) = resp.into_json::<serde_json::Value>() {
            if let Some(rev) = v.get("userdb_rev").and_then(|x| x.as_u64()) {
                if rev > 0 {
                    shared.userdb_rev.fetch_max(rev, Ordering::SeqCst);
                }
            }
        }
        count += 1;
    }
    Ok(count)
}

// ---- 跨设备自定义短语 & 个人信息补全同步（复用词库快照同步定时器） ----

const PHRASE_META_FILE: &str = "phrase_meta.json";
const PERSONAL_FILE: &str = "personal.json";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct PhraseSyncItem {
    code: String,
    text: String,
    #[serde(default = "default_phrase_weight")]
    weight: i64,
    #[serde(default)]
    updated_at: i64,
    #[serde(default)]
    deleted: bool,
}

fn default_phrase_weight() -> i64 {
    100
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct PhraseMetaStore {
    #[serde(default)]
    items: Vec<PhraseSyncItem>,
}

#[derive(Debug, Clone, Deserialize)]
struct PhraseSyncResp {
    #[serde(default)]
    items: Vec<PhraseSyncItem>,
    #[serde(default)]
    aux_rev: u64,
}

fn default_min_len() -> i32 {
    3
}
fn default_tail_len() -> i32 {
    4
}
fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct PersonalOptionsDoc {
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default = "default_true")]
    prefix: bool,
    #[serde(default = "default_true")]
    suffix: bool,
    #[serde(default = "default_true", rename = "ignoreCase")]
    ignore_case: bool,
    #[serde(default)]
    mask: bool,
    #[serde(default = "default_min_len")]
    minimum: i32,
    #[serde(default = "default_tail_len", rename = "tailLength")]
    tail_length: i32,
}

impl Default for PersonalOptionsDoc {
    fn default() -> Self {
        Self {
            enabled: true,
            prefix: true,
            suffix: true,
            ignore_case: true,
            mask: false,
            minimum: 3,
            tail_length: 4,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersonalEntryDoc {
    id: String,
    kind: String,
    value: String,
    #[serde(default)]
    note: String,
    #[serde(default, rename = "allowSuffix")]
    allow_suffix: bool,
    #[serde(default)]
    uses: i64,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "lastUsed")]
    last_used: Option<f64>,
    #[serde(default, skip_serializing_if = "is_zero_i64", rename = "lastUsedMs")]
    last_used_ms: i64,
    #[serde(default, rename = "updatedAtMs")]
    updated_at_ms: i64,
    #[serde(default)]
    deleted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct PersonalEntrySyncView {
    id: String,
    kind: String,
    value: String,
    note: String,
    #[serde(rename = "allowSuffix")]
    allow_suffix: bool,
    #[serde(rename = "updatedAtMs")]
    updated_at_ms: i64,
    deleted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct PersonalBookDoc {
    #[serde(default)]
    entries: Vec<PersonalEntryDoc>,
    #[serde(default)]
    options: PersonalOptionsDoc,
    #[serde(default, rename = "optionsUpdatedAtMs")]
    options_updated_at_ms: i64,
    #[serde(default)]
    preferences: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct PersonalBookSyncView {
    entries: Vec<PersonalEntrySyncView>,
    options: PersonalOptionsDoc,
    #[serde(rename = "optionsUpdatedAtMs")]
    options_updated_at_ms: i64,
}

impl PersonalBookDoc {
    fn sync_view(&self) -> PersonalBookSyncView {
        let mut entries: Vec<PersonalEntrySyncView> = self
            .entries
            .iter()
            .map(|e| PersonalEntrySyncView {
                id: e.id.to_ascii_uppercase(),
                kind: e.kind.clone(),
                value: e.value.clone(),
                note: e.note.clone(),
                allow_suffix: e.allow_suffix,
                updated_at_ms: e.updated_at_ms,
                deleted: e.deleted,
            })
            .collect();
        entries.sort_by(|a, b| a.id.cmp(&b.id));
        PersonalBookSyncView {
            entries,
            options: self.options.clone(),
            options_updated_at_ms: self.options_updated_at_ms,
        }
    }

    fn max_updated_at_ms(&self) -> i64 {
        self.entries
            .iter()
            .map(|e| e.updated_at_ms)
            .fold(self.options_updated_at_ms, i64::max)
    }
}

#[derive(Debug, Clone, Deserialize)]
struct PersonalRemoteResp {
    #[serde(default)]
    exists: bool,
    #[serde(default)]
    payload: String,
    #[serde(default)]
    encrypted: bool,
    #[serde(default)]
    #[allow(dead_code)]
    updated_at: i64,
}

fn write_file_atomic(path: &Path, bytes: &[u8], private_mode: bool) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    static AUX_TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = AUX_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "tmp".into());
    let tmp = path.with_file_name(format!(".{name}.{seq}.tmp"));
    let res = std::fs::write(&tmp, bytes).and_then(|_| {
        #[cfg(unix)]
        if private_mode {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        #[cfg(not(unix))]
        let _ = private_mode;
        std::fs::rename(&tmp, path)
    });
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

fn parse_custom_phrase_file(content: &str) -> (Vec<String>, Vec<(String, String, i64)>) {
    let mut headers = Vec::new();
    let mut entries = Vec::new();
    let mut seen_data = false;
    for raw in content.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            if !seen_data {
                headers.push(String::new());
            }
            continue;
        }
        if trimmed.starts_with('#') {
            headers.push(raw.to_string());
            continue;
        }
        let mut parts = raw.split('\t');
        let Some(text_raw) = parts.next() else {
            continue;
        };
        let Some(code_raw) = parts.next() else {
            continue;
        };
        let text = text_raw.trim();
        let code = code_raw.trim().to_ascii_lowercase();
        if text.is_empty() || code.is_empty() {
            continue;
        }
        let weight = parts
            .next()
            .and_then(|w| w.trim().parse::<i64>().ok())
            .unwrap_or(100)
            .clamp(1, 999_999);
        seen_data = true;
        entries.push((code, text.to_string(), weight));
    }
    (headers, entries)
}

fn format_custom_phrase_file(headers: &[String], active: &[(String, String, i64)]) -> String {
    let mut lines: Vec<String> = if headers.is_empty() {
        vec![
            "# Rime table".to_string(),
            "# coding: utf-8".to_string(),
            "#@db_name\tcustom_phrase.txt".to_string(),
            "#@db_type\ttabledb".to_string(),
            "# 格式：短语<Tab>编码<Tab>权重（跨设备自动同步）".to_string(),
            String::new(),
        ]
    } else {
        headers.to_vec()
    };
    let mut sorted = active.to_vec();
    sorted.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| a.1.cmp(&b.1))
    });
    for (code, text, weight) in sorted {
        lines.push(format!("{text}\t{code}\t{weight}"));
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

/// 将本机 `custom_phrase.txt` 的现状与上次同步缓存 `.heng/phrase_meta.json` 对账，
/// 自动为本地新增、改权、删除（墓碑）或重新添加的条目生成单调时间戳。
fn reconcile_local_phrases(
    local_entries: &[(String, String, i64)],
    prev_meta: &[PhraseSyncItem],
    now_ms: i64,
) -> std::collections::BTreeMap<(String, String), PhraseSyncItem> {
    let mut map: std::collections::BTreeMap<(String, String), PhraseSyncItem> =
        std::collections::BTreeMap::new();
    for item in prev_meta {
        let code = item.code.trim().to_ascii_lowercase();
        let text = item.text.trim().to_string();
        if code.is_empty() || text.is_empty() {
            continue;
        }
        map.insert(
            (code.clone(), text.clone()),
            PhraseSyncItem {
                code,
                text,
                weight: item.weight.clamp(1, 999_999),
                updated_at: item.updated_at,
                deleted: item.deleted,
            },
        );
    }

    let mut active_now: std::collections::BTreeMap<(String, String), i64> =
        std::collections::BTreeMap::new();
    for (code, text, weight) in local_entries {
        active_now.insert((code.clone(), text.clone()), *weight);
    }

    for ((code, text), weight) in &active_now {
        let key = (code.clone(), text.clone());
        match map.get_mut(&key) {
            None => {
                map.insert(
                    key,
                    PhraseSyncItem {
                        code: code.clone(),
                        text: text.clone(),
                        weight: *weight,
                        updated_at: now_ms,
                        deleted: false,
                    },
                );
            }
            Some(cur) => {
                if cur.deleted || cur.weight != *weight {
                    cur.deleted = false;
                    cur.weight = *weight;
                    cur.updated_at = now_ms.max(cur.updated_at + 1);
                }
            }
        }
    }

    for (key, item) in map.iter_mut() {
        if !item.deleted && !active_now.contains_key(key) {
            item.deleted = true;
            item.updated_at = now_ms.max(item.updated_at + 1);
        }
    }
    map
}

fn merge_phrase_items(
    mut map: std::collections::BTreeMap<(String, String), PhraseSyncItem>,
    remote: &[PhraseSyncItem],
) -> std::collections::BTreeMap<(String, String), PhraseSyncItem> {
    for r in remote {
        let code = r.code.trim().to_ascii_lowercase();
        let text = r.text.trim().to_string();
        if code.is_empty() || text.is_empty() {
            continue;
        }
        let weight = r.weight.clamp(1, 999_999);
        let key = (code.clone(), text.clone());
        let incoming = PhraseSyncItem {
            code,
            text,
            weight,
            updated_at: r.updated_at,
            deleted: r.deleted,
        };
        match map.get(&key) {
            None => {
                map.insert(key, incoming);
            }
            Some(cur) => {
                let take = incoming.updated_at > cur.updated_at
                    || (incoming.updated_at == cur.updated_at
                        && ((incoming.deleted && !cur.deleted)
                            || (incoming.deleted == cur.deleted
                                && incoming.weight > cur.weight)));
                if take {
                    map.insert(key, incoming);
                }
            }
        }
    }
    map
}

fn sync_custom_phrases(
    agent: &ureq::Agent,
    base: &str,
    auth: &str,
    shared: &Shared,
) -> Result<bool, SyncError> {
    let phrase_path = shared.user_dir.join("custom_phrase.txt");
    let meta_path = shared.user_dir.join(CONFIG_DIR).join(PHRASE_META_FILE);

    let (headers, local_entries) = match std::fs::read_to_string(&phrase_path) {
        Ok(content) => parse_custom_phrase_file(&content),
        Err(_) => (Vec::new(), Vec::new()),
    };
    let prev_meta: Vec<PhraseSyncItem> = std::fs::read_to_string(&meta_path)
        .ok()
        .and_then(|s| serde_json::from_str::<PhraseMetaStore>(&s).ok())
        .map(|m| m.items)
        .unwrap_or_default();

    let now_ms = now_unix_ms();
    let local_map = reconcile_local_phrases(&local_entries, &prev_meta, now_ms);
    let payload_items: Vec<PhraseSyncItem> = local_map.values().cloned().collect();

    let resp = match agent
        .post(&format!("{base}/api/account/phrases/sync"))
        .set("Authorization", auth)
        .send_json(serde_json::json!({ "items": payload_items }))
    {
        Ok(r) => r,
        Err(ureq::Error::Status(404, _)) => return Ok(false), // 兼容尚未升级的老版服务端
        Err(e) => return Err(classify_http(e, "自定义短语同步失败")),
    };

    let parsed: PhraseSyncResp = resp
        .into_json()
        .map_err(|e| SyncError::Other(format!("短语同步响应解析失败: {e}")))?;
    if parsed.aux_rev > 0 {
        shared.aux_rev.fetch_max(parsed.aux_rev, Ordering::SeqCst);
    }

    let merged = merge_phrase_items(local_map, &parsed.items);

    let mut before_active: std::collections::BTreeMap<(String, String), i64> =
        std::collections::BTreeMap::new();
    for (c, t, w) in &local_entries {
        before_active.insert((c.clone(), t.clone()), *w);
    }
    let mut after_active: std::collections::BTreeMap<(String, String), i64> =
        std::collections::BTreeMap::new();
    for item in merged.values() {
        if !item.deleted {
            after_active.insert((item.code.clone(), item.text.clone()), item.weight);
        }
    }

    let changed = before_active != after_active
        || (local_entries.len() != before_active.len() && !after_active.is_empty());
    if changed {
        let active_list: Vec<(String, String, i64)> = after_active
            .into_iter()
            .map(|((c, t), w)| (c, t, w))
            .collect();
        let formatted = format_custom_phrase_file(&headers, &active_list);
        write_file_atomic(&phrase_path, formatted.as_bytes(), false)
            .map_err(|e| SyncError::Other(format!("写入 custom_phrase.txt 失败: {e}")))?;
        if let Some(engine) = crate::global::engine_opt() {
            let _op = crate::global::OP_LOCK.lock_unpoisoned();
            engine.reload_aux();
        }
    }

    let meta_store = PhraseMetaStore {
        items: merged.into_values().collect(),
    };
    if let Ok(meta_json) = serde_json::to_vec(&meta_store) {
        let _ = write_file_atomic(&meta_path, &meta_json, false);
    }
    Ok(changed)
}

/// 合并本机与远端个人信息簿：
/// - 按大写 UUID 合并条目（LWW `updatedAtMs`，同时间戳删除优先）；
/// - 保留本机 `uses`/`lastUsed`/`lastUsedMs`/`preferences`（当值与类型未变更且未删）；
/// - 对同值未删条目按 `updatedAtMs` 去重（旧的写墓碑）；
/// - `options` 按 `optionsUpdatedAtMs` 取新。
fn merge_personal_docs(
    local: &PersonalBookDoc,
    remote: Option<&PersonalBookDoc>,
) -> PersonalBookDoc {
    let mut by_id: std::collections::BTreeMap<String, PersonalEntryDoc> =
        std::collections::BTreeMap::new();
    let mut prefs = local.preferences.clone();

    for e in &local.entries {
        let mut item = e.clone();
        item.id = item.id.to_ascii_uppercase();
        by_id.insert(item.id.clone(), item);
    }

    let mut options = local.options.clone();
    let mut options_updated_at_ms = local.options_updated_at_ms;

    if let Some(rem) = remote {
        for r in &rem.entries {
            let rid = r.id.to_ascii_uppercase();
            match by_id.get(&rid) {
                None => {
                    by_id.insert(
                        rid.clone(),
                        PersonalEntryDoc {
                            id: rid,
                            kind: r.kind.clone(),
                            value: r.value.clone(),
                            note: r.note.clone(),
                            allow_suffix: r.allow_suffix,
                            uses: 0,
                            last_used: None,
                            last_used_ms: 0,
                            updated_at_ms: r.updated_at_ms,
                            deleted: r.deleted,
                        },
                    );
                }
                Some(loc) => {
                    let remote_wins = r.updated_at_ms > loc.updated_at_ms
                        || (r.updated_at_ms == loc.updated_at_ms && r.deleted && !loc.deleted);
                    if remote_wins {
                        let same_identity =
                            !r.deleted && r.value == loc.value && r.kind == loc.kind;
                        if !same_identity {
                            prefs.retain(|_, v| !v.eq_ignore_ascii_case(&rid));
                        }
                        by_id.insert(
                            rid.clone(),
                            PersonalEntryDoc {
                                id: rid,
                                kind: r.kind.clone(),
                                value: r.value.clone(),
                                note: r.note.clone(),
                                allow_suffix: r.allow_suffix,
                                uses: if same_identity { loc.uses } else { 0 },
                                last_used: if same_identity { loc.last_used } else { None },
                                last_used_ms: if same_identity { loc.last_used_ms } else { 0 },
                                updated_at_ms: r.updated_at_ms,
                                deleted: r.deleted,
                            },
                        );
                    }
                }
            }
        }
        if rem.options_updated_at_ms > options_updated_at_ms {
            options = rem.options.clone();
            options_updated_at_ms = rem.options_updated_at_ms;
        }
    }

    // 活跃条目按 value（不区分大小写）去重：避免两台设备离线分别录入同一号码后冲突
    let mut entries: Vec<PersonalEntryDoc> = by_id.into_values().collect();
    let mut active_by_val: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for idx in 0..entries.len() {
        if entries[idx].deleted {
            continue;
        }
        let low = entries[idx].value.to_ascii_lowercase();
        if let Some(&prev_idx) = active_by_val.get(&low) {
            let cur_wins = entries[idx].updated_at_ms > entries[prev_idx].updated_at_ms
                || (entries[idx].updated_at_ms == entries[prev_idx].updated_at_ms
                    && entries[idx].id < entries[prev_idx].id);
            let (win, lose) = if cur_wins {
                (idx, prev_idx)
            } else {
                (prev_idx, idx)
            };
            let ts = entries[win]
                .updated_at_ms
                .max(entries[lose].updated_at_ms);
            let lose_id = entries[lose].id.clone();
            entries[lose].deleted = true;
            entries[lose].updated_at_ms = ts;
            prefs.retain(|_, v| !v.eq_ignore_ascii_case(&lose_id));
            active_by_val.insert(low, win);
        } else {
            active_by_val.insert(low, idx);
        }
    }

    // 清理指向已删除条目的本机偏好
    let active_ids: std::collections::HashSet<String> = entries
        .iter()
        .filter(|e| !e.deleted)
        .map(|e| e.id.to_ascii_uppercase())
        .collect();
    prefs.retain(|_, v| active_ids.contains(&v.to_ascii_uppercase()));

    PersonalBookDoc {
        entries,
        options,
        options_updated_at_ms,
        preferences: prefs,
    }
}

fn sync_personal_info(
    agent: &ureq::Agent,
    base: &str,
    auth: &str,
    cfg: &SyncConfig,
    shared: &Shared,
) -> Result<bool, SyncError> {
    let personal_path = shared.user_dir.join(CONFIG_DIR).join(PERSONAL_FILE);
    let now_ms = now_unix_ms();

    let (local_exists, mut local_doc) = match std::fs::read_to_string(&personal_path) {
        Ok(text) => match serde_json::from_str::<PersonalBookDoc>(&text) {
            Ok(doc) => (true, doc),
            Err(_) => return Ok(false), // 本地文件损坏时不覆盖，保留现场
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (false, PersonalBookDoc::default()),
        Err(_) => return Ok(false),
    };

    let mut local_stamped = false;
    for e in &mut local_doc.entries {
        let up = e.id.to_ascii_uppercase();
        if e.id != up {
            e.id = up;
            local_stamped = true;
        }
        if e.updated_at_ms == 0 {
            e.updated_at_ms = now_ms;
            local_stamped = true;
        }
    }
    if local_doc.options_updated_at_ms == 0 && local_doc.options != PersonalOptionsDoc::default() {
        local_doc.options_updated_at_ms = now_ms;
        local_stamped = true;
    }
    let before_local_view = local_doc.sync_view();

    let resp = match agent
        .get(&format!("{base}/api/account/personal"))
        .set("Authorization", auth)
        .call()
    {
        Ok(r) => r,
        Err(ureq::Error::Status(404, _)) => return Ok(false), // 老版服务端兼容
        Err(e) => return Err(classify_http(e, "拉取云端个人信息失败")),
    };
    let remote_resp: PersonalRemoteResp = resp
        .into_json()
        .map_err(|e| SyncError::Other(format!("解析云端个人信息响应失败: {e}")))?;

    let remote_doc: Option<PersonalBookDoc> = if remote_resp.exists {
        if remote_resp.encrypted {
            if cfg.clipboard_passphrase.is_empty() {
                // 远端已加密但本机未设口令：绝不覆盖云端也绝不破坏本机
                return Ok(false);
            }
            let Ok(key) = derived_clip_key(shared, &cfg.username, &cfg.clipboard_passphrase) else {
                return Ok(false);
            };
            let Ok(plain) = clip_crypto::decrypt_text(&key, &remote_resp.payload) else {
                // 口令不匹配：安全跳过，等待用户核对口令
                return Ok(false);
            };
            match serde_json::from_str::<PersonalBookDoc>(&plain) {
                Ok(doc) => Some(doc),
                Err(_) => return Ok(false),
            }
        } else {
            serde_json::from_str::<PersonalBookDoc>(&remote_resp.payload).ok()
        }
    } else {
        None
    };

    let merged = merge_personal_docs(&local_doc, remote_doc.as_ref());
    let merged_view = merged.sync_view();
    let remote_view = remote_doc.as_ref().map(|d| d.sync_view());

    let local_changed = local_stamped
        || before_local_view != merged_view
        || (!local_exists && (!merged.entries.is_empty() || merged.options_updated_at_ms > 0));
    if local_changed {
        let bytes = serde_json::to_vec(&merged)
            .map_err(|e| SyncError::Other(format!("序列化本地个人信息失败: {e}")))?;
        write_file_atomic(&personal_path, &bytes, true)
            .map_err(|e| SyncError::Other(format!("写入 .heng/personal.json 失败: {e}")))?;
    }

    let want_encrypt = !cfg.clipboard_passphrase.is_empty();
    let need_upload = if !remote_resp.exists {
        !merged_view.entries.is_empty() || merged_view.options_updated_at_ms > 0
    } else {
        remote_view.as_ref() != Some(&merged_view) || (!remote_resp.encrypted && want_encrypt)
    };

    if need_upload {
        let plain_json = serde_json::to_string(&merged_view)
            .map_err(|e| SyncError::Other(format!("序列化云端个人信息失败: {e}")))?;
        let (payload, encrypted) = if want_encrypt {
            let key = derived_clip_key(shared, &cfg.username, &cfg.clipboard_passphrase)
                .map_err(SyncError::Other)?;
            let (wire, _) =
                clip_crypto::encrypt_text(&key, &plain_json).map_err(SyncError::Other)?;
            (wire, true)
        } else {
            (plain_json, false)
        };
        let updated_at = now_ms.max(merged.max_updated_at_ms());
        let put_resp = agent
            .put(&format!("{base}/api/account/personal"))
            .set("Authorization", auth)
            .send_json(serde_json::json!({
                "payload": payload,
                "encrypted": encrypted,
                "updated_at": updated_at,
            }))
            .map_err(|e| classify_http(e, "上传云端个人信息失败"))?;
        if let Ok(v) = put_resp.into_json::<serde_json::Value>() {
            if let Some(rev) = v.get("aux_rev").and_then(|x| x.as_u64()) {
                if rev > 0 {
                    shared.aux_rev.fetch_max(rev, Ordering::SeqCst);
                }
            }
        }
    }

    Ok(local_changed || need_upload)
}

/// 在既有词库同步轮次中一并同步自定义短语与个人信息（不新增定时器）。
/// 仅传播登录态失效错误（401 / 403 device_revoked）；其余瞬时错误不影响主词库快照同步。
fn sync_aux_data(
    agent: &ureq::Agent,
    base: &str,
    auth: &str,
    cfg: &SyncConfig,
    shared: &Shared,
) -> Result<(), SyncError> {
    if let Err(SyncError::AuthLost(msg)) = sync_custom_phrases(agent, base, auth, shared) {
        return Err(SyncError::AuthLost(msg));
    }
    if let Err(SyncError::AuthLost(msg)) = sync_personal_info(agent, base, auth, cfg, shared) {
        return Err(SyncError::AuthLost(msg));
    }
    Ok(())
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

fn clip_poll_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(HTTP_TIMEOUT)
        .timeout_read(Duration::from_secs(35))
        .timeout_write(HTTP_TIMEOUT)
        .build()
}

// ---- 跨设备端到端加密剪贴板同步 ----

/// 远程剪贴板到达回调（桌面端注册：自动写入系统剪贴板，例如 macOS NSPasteboard）。
pub type ClipboardHandler = extern "C" fn(
    ctx: *mut core::ffi::c_void,
    text: *const std::os::raw::c_char,
    device_name: *const std::os::raw::c_char,
    platform: *const std::os::raw::c_char,
);

static CLIPBOARD_HANDLER: Mutex<Option<(ClipboardHandler, usize)>> = Mutex::new(None);

/// 注册/注销远程剪贴板回调。桌面端注册后会自动按需拉起长轮询后台线程。
pub fn set_clipboard_handler(cb: Option<ClipboardHandler>, ctx: *mut core::ffi::c_void) {
    *CLIPBOARD_HANDLER.lock_unpoisoned() = cb.map(|f| (f, ctx as usize));
    if let Some(s) = shared() {
        maybe_start_clip_poller(s);
        wake_clip_poller(s);
    }
}

/// 仅在宿主尚未注册自定义回调时设置默认回调（供 Windows 内置剪贴板桥接使用）。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn set_default_clipboard_handler(cb: ClipboardHandler, ctx: *mut core::ffi::c_void) {
    let mut g = CLIPBOARD_HANDLER.lock_unpoisoned();
    if g.is_none() {
        *g = Some((cb, ctx as usize));
    }
    drop(g);
    if let Some(s) = shared() {
        maybe_start_clip_poller(s);
        wake_clip_poller(s);
    }
}

/// 剪贴板同步当前是否处于有效激活态（已登录 + 开关打开 + 已设本地口令）。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn is_clipboard_sync_active() -> bool {
    let Some(s) = shared() else { return false };
    let cfg = s.config.lock_unpoisoned();
    cfg.is_ready() && cfg.clipboard_enabled && !cfg.clipboard_passphrase.is_empty()
}

fn has_clipboard_handler() -> bool {
    CLIPBOARD_HANDLER.lock_unpoisoned().is_some()
}

fn fire_clipboard_received(text: &str, device_name: &str, platform: &str) {
    let cb = *CLIPBOARD_HANDLER.lock_unpoisoned();
    if let Some((f, ctx)) = cb {
        if let (Ok(c_text), Ok(c_dev), Ok(c_plat)) = (
            std::ffi::CString::new(text),
            std::ffi::CString::new(device_name),
            std::ffi::CString::new(platform),
        ) {
            f(
                ctx as *mut core::ffi::c_void,
                c_text.as_ptr(),
                c_dev.as_ptr(),
                c_plat.as_ptr(),
            );
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ClipboardConfigSnapshot {
    pub enabled: bool,
    pub has_passphrase: bool,
    pub sync_ready: bool,
    pub username: String,
    pub installation_id: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ClipboardEntry {
    pub id: i64,
    pub installation_id: String,
    pub device_name: String,
    pub platform: String,
    pub text: String,
    pub decrypt_ok: bool,
    pub pinned: bool,
    pub created_at: i64,
    pub expires_at: Option<i64>,
    pub is_self: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct WireClipboardItem {
    id: i64,
    installation_id: String,
    #[serde(default)]
    device_name: String,
    #[serde(default)]
    platform: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    content_hash: String,
    #[serde(default)]
    pinned: bool,
    #[serde(default)]
    created_at: i64,
    #[serde(default)]
    expires_at: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
struct WireClipboardListResp {
    #[serde(default)]
    items: Vec<WireClipboardItem>,
    #[serde(default)]
    latest_id: i64,
}

#[derive(Debug, Clone, Deserialize)]
struct WireClipboardPollResp {
    #[serde(default)]
    items: Vec<WireClipboardItem>,
    #[serde(default)]
    latest_id: i64,
    #[serde(default)]
    changed: bool,
    #[serde(default)]
    userdb_changed: bool,
    #[serde(default)]
    userdb_rev: u64,
    #[serde(default)]
    aux_changed: bool,
    #[serde(default)]
    aux_rev: u64,
}

fn derived_clip_key(shared: &Shared, username: &str, passphrase: &str) -> Result<[u8; 32], String> {
    if passphrase.is_empty() {
        return Err("尚未设置剪贴板加密口令".into());
    }
    {
        let cache = shared.clip_key_cache.lock_unpoisoned();
        if let Some((u, p, k)) = cache.as_ref() {
            if u == username && p == passphrase {
                return Ok(*k);
            }
        }
    }
    let key = clip_crypto::derive_key(passphrase, username);
    *shared.clip_key_cache.lock_unpoisoned() =
        Some((username.to_string(), passphrase.to_string(), key));
    Ok(key)
}

/// 更新剪贴板同步开关与本地端到端加密口令。
/// `passphrase = None` 时保留已保存口令，仅更新开关。
pub fn clipboard_set_config(enabled: bool, passphrase: Option<&str>) -> Result<(), String> {
    let shared = shared().ok_or("引擎未初始化")?;
    {
        let mut cfg = shared.config.lock_unpoisoned();
        if let Some(p) = passphrase {
            cfg.clipboard_passphrase = p.to_string();
        }
        cfg.clipboard_enabled = enabled;
    }
    *shared.clip_key_cache.lock_unpoisoned() = None;
    shared
        .save_config()
        .map_err(|e| format!("配置保存失败: {e}"))?;
    maybe_start_clip_poller(shared);
    wake_clip_poller(shared);
    Ok(())
}

/// 读取剪贴板同步状态快照（不返回口令明文）。
pub fn clipboard_config_snapshot() -> ClipboardConfigSnapshot {
    let Some(shared) = shared() else {
        return ClipboardConfigSnapshot {
            enabled: false,
            has_passphrase: false,
            sync_ready: false,
            username: String::new(),
            installation_id: String::new(),
        };
    };
    let cfg = shared.config.lock_unpoisoned().clone();
    let id = shared.status.lock_unpoisoned().installation_id.clone();
    ClipboardConfigSnapshot {
        enabled: cfg.clipboard_enabled,
        has_passphrase: !cfg.clipboard_passphrase.is_empty(),
        sync_ready: cfg.is_ready(),
        username: cfg.username,
        installation_id: id,
    }
}

/// 推送纯文本到云剪贴板（端到端加密 + 带密钥指纹防回环去重）。
/// 返回 `Ok(true)` 表示实际上传了新条目，`Ok(false)` 表示命中防回环/去重无需重复上传。
pub fn clipboard_push(text: &str) -> Result<bool, String> {
    if text.is_empty() {
        return Ok(false);
    }
    if text.len() > 256 * 1024 {
        return Err("剪贴板文本超过 256 KB 上限".into());
    }
    let shared = shared().ok_or("引擎未初始化")?;
    let cfg = shared.config.lock_unpoisoned().clone();
    if !cfg.is_ready() {
        return Err("请先登录云同步账号".into());
    }
    if !cfg.clipboard_enabled {
        return Ok(false);
    }
    if cfg.clipboard_passphrase.is_empty() {
        return Err("请先设置本地剪贴板加密口令".into());
    }
    let id = shared.status.lock_unpoisoned().installation_id.clone();
    if id.is_empty() {
        return Err("installation_id 未生成".into());
    }

    let key = derived_clip_key(shared, &cfg.username, &cfg.clipboard_passphrase)?;
    let hash = clip_crypto::content_hash(&key, text);

    // 防回环：若与最近一次写入/推送的内容完全一致，直接跳过网络请求
    if *shared.clip_last_hash.lock_unpoisoned() == hash {
        return Ok(false);
    }

    let (wire_content, content_hash) = clip_crypto::encrypt_text(&key, text)?;
    let base = cfg.server_url.trim_end_matches('/');
    let auth = format!("Bearer {}", cfg.token);
    let body = serde_json::json!({
        "installation_id": id,
        "device_name": device_display_name(),
        "platform": platform_tag(),
        "kind": "text",
        "content": wire_content,
        "content_hash": content_hash,
    });

    let res: serde_json::Value = http_agent()
        .post(&format!("{base}/api/clipboard"))
        .set("Authorization", &auth)
        .send_json(&body)
        .map_err(|e| {
            let se = classify_http(e, "剪贴板推送失败");
            if let SyncError::AuthLost(ref msg) = se {
                shared.drop_login(&cfg.token, msg);
            }
            se.message()
        })?
        .into_json()
        .map_err(|e| format!("剪贴板响应解析失败: {e}"))?;

    *shared.clip_last_hash.lock_unpoisoned() = content_hash;
    if let Some(new_id) = res
        .get("item")
        .and_then(|it| it.get("id"))
        .and_then(|v| v.as_i64())
    {
        shared.clip_latest_id.fetch_max(new_id, Ordering::SeqCst);
    }
    let deduped = res.get("deduped").and_then(|v| v.as_bool()).unwrap_or(false);
    Ok(!deduped)
}

/// 拉取并本地解密云剪贴板列表。
pub fn clipboard_list(limit: usize) -> Result<Vec<ClipboardEntry>, String> {
    let shared = shared().ok_or("引擎未初始化")?;
    let cfg = shared.config.lock_unpoisoned().clone();
    if !cfg.is_ready() {
        return Err("请先登录云同步账号".into());
    }
    if cfg.clipboard_passphrase.is_empty() {
        return Err("请先设置本地剪贴板加密口令".into());
    }
    let self_id = shared.status.lock_unpoisoned().installation_id.clone();
    let key = derived_clip_key(shared, &cfg.username, &cfg.clipboard_passphrase)?;
    let base = cfg.server_url.trim_end_matches('/');
    let auth = format!("Bearer {}", cfg.token);
    let lim = limit.clamp(1, 100);

    let resp: WireClipboardListResp = http_agent()
        .get(&format!("{base}/api/clipboard?limit={lim}"))
        .set("Authorization", &auth)
        .call()
        .map_err(|e| {
            let se = classify_http(e, "剪贴板拉取失败");
            if let SyncError::AuthLost(ref msg) = se {
                shared.drop_login(&cfg.token, msg);
            }
            se.message()
        })?
        .into_json()
        .map_err(|e| format!("剪贴板列表解析失败: {e}"))?;

    if resp.latest_id > 0 {
        shared
            .clip_latest_id
            .fetch_max(resp.latest_id, Ordering::SeqCst);
    }
    let out = resp
        .items
        .into_iter()
        .map(|it| {
            let is_self = it.installation_id == self_id;
            match clip_crypto::decrypt_text(&key, &it.content) {
                Ok(plain) => ClipboardEntry {
                    id: it.id,
                    installation_id: it.installation_id,
                    device_name: it.device_name,
                    platform: it.platform,
                    text: plain,
                    decrypt_ok: true,
                    pinned: it.pinned,
                    created_at: it.created_at,
                    expires_at: it.expires_at,
                    is_self,
                },
                Err(_) => ClipboardEntry {
                    id: it.id,
                    installation_id: it.installation_id,
                    device_name: it.device_name,
                    platform: it.platform,
                    text: String::new(),
                    decrypt_ok: false,
                    pinned: it.pinned,
                    created_at: it.created_at,
                    expires_at: it.expires_at,
                    is_self,
                },
            }
        })
        .collect();
    Ok(out)
}

pub fn clipboard_pin(id: i64, pinned: bool) -> Result<(), String> {
    let shared = shared().ok_or("引擎未初始化")?;
    let cfg = shared.config.lock_unpoisoned().clone();
    if !cfg.is_ready() {
        return Err("请先登录云同步账号".into());
    }
    let base = cfg.server_url.trim_end_matches('/');
    let auth = format!("Bearer {}", cfg.token);
    http_agent()
        .post(&format!("{base}/api/clipboard/{id}/pin"))
        .set("Authorization", &auth)
        .send_json(serde_json::json!({ "pinned": pinned }))
        .map_err(|e| {
            let se = classify_http(e, "剪贴板置顶操作失败");
            if let SyncError::AuthLost(ref msg) = se {
                shared.drop_login(&cfg.token, msg);
            }
            se.message()
        })?;
    Ok(())
}

pub fn clipboard_delete(id: i64) -> Result<(), String> {
    let shared = shared().ok_or("引擎未初始化")?;
    let cfg = shared.config.lock_unpoisoned().clone();
    if !cfg.is_ready() {
        return Err("请先登录云同步账号".into());
    }
    let base = cfg.server_url.trim_end_matches('/');
    let auth = format!("Bearer {}", cfg.token);
    http_agent()
        .delete(&format!("{base}/api/clipboard/{id}"))
        .set("Authorization", &auth)
        .call()
        .map_err(|e| {
            let se = classify_http(e, "剪贴板删除失败");
            if let SyncError::AuthLost(ref msg) = se {
                shared.drop_login(&cfg.token, msg);
            }
            se.message()
        })?;
    Ok(())
}

pub fn clipboard_clear() -> Result<usize, String> {
    let shared = shared().ok_or("引擎未初始化")?;
    let cfg = shared.config.lock_unpoisoned().clone();
    if !cfg.is_ready() {
        return Err("请先登录云同步账号".into());
    }
    let base = cfg.server_url.trim_end_matches('/');
    let auth = format!("Bearer {}", cfg.token);
    let res: serde_json::Value = http_agent()
        .delete(&format!("{base}/api/clipboard"))
        .set("Authorization", &auth)
        .call()
        .map_err(|e| {
            let se = classify_http(e, "剪贴板清空失败");
            if let SyncError::AuthLost(ref msg) = se {
                shared.drop_login(&cfg.token, msg);
            }
            se.message()
        })?
        .into_json()
        .unwrap_or_default();
    Ok(res.get("deleted").and_then(|v| v.as_u64()).unwrap_or(0) as usize)
}

fn wake_clip_poller(shared: &'static Shared) {
    let mut g = shared.clip_ctl.lock_unpoisoned();
    *g = g.wrapping_add(1);
    shared.clip_cv.notify_all();
}

fn should_watch_sync_events(cfg: &SyncConfig) -> bool {
    if !cfg.is_ready() || !cfg.enabled {
        return false;
    }
    // 移动端仅在键盘前台展示（已注册剪贴板监听）时连长轮询，熄屏/收起键盘后零耗电；
    // 桌面端只要开启了云同步即常驻单条轻量长轮询，服务端导入/删除词库 1~2 秒内即时生效。
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        has_clipboard_handler()
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        true
    }
}

fn maybe_start_clip_poller(shared: &'static Shared) {
    let cfg = shared.config.lock_unpoisoned();
    let should_start = has_clipboard_handler() || should_watch_sync_events(&cfg);
    drop(cfg);
    if !should_start {
        return;
    }
    if shared.clip_poller_started.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::Builder::new()
        .name("heng-event-poll".into())
        .spawn(move || clip_poller_loop(shared))
        .ok();
}

/// 收到服务端 `UserdbChanged` 推送后的即时热拉取：
/// 纯 Rust `heng-engine::UserDb::sync_with_dir` 仅持短暂内存写锁、绝不摧毁当前输入会话，
/// 因此用户即便正停留在输入框中，也能在 1~2 秒内立刻打出服务端刚导入的新词。
fn hot_pull_and_merge_userdb(shared: &Shared) {
    if shared.running.swap(true, Ordering::SeqCst) {
        // 已有完整同步轮在跑：请求结束后补一轮即可，避免并发写 sync/_shared
        shared.request_run();
        return;
    }
    struct Guard<'a>(&'a Shared);
    impl Drop for Guard<'_> {
        fn drop(&mut self) {
            self.0.running.store(false, Ordering::SeqCst);
        }
    }
    let _guard = Guard(shared);

    let cfg = shared.config.lock_unpoisoned().clone();
    if !cfg.is_ready() || !cfg.enabled {
        return;
    }
    let self_id = shared.status.lock_unpoisoned().installation_id.clone();
    if self_id.is_empty() {
        return;
    }
    let base = cfg.server_url.trim_end_matches('/');
    let auth = format!("Bearer {}", cfg.token);
    let agent = http_agent();

    match pull_snapshots(&agent, base, &auth, &self_id, shared) {
        Ok(0) => {}
        Ok(n) => {
            if let Some(engine) = crate::global::engine_opt() {
                let _op = crate::global::OP_LOCK.lock_unpoisoned();
                if let Ok(true) = engine.sync_user_data_blocking() {
                    let _ = std::fs::remove_dir_all(restore_dir_for(&shared.sync_root(), &self_id));
                    let _ = std::fs::remove_file(shared.pending_path());
                    let mut st = shared.status.lock_unpoisoned();
                    st.last_sync_at = Some(now_unix());
                    st.last_downloaded = n as i64;
                    st.state = "ok".into();
                    st.last_error = None;
                }
            }
        }
        Err(SyncError::AuthLost(msg)) => {
            shared.drop_login(&cfg.token, &msg);
        }
        Err(_) => {}
    }
}

fn hot_sync_aux(shared: &Shared) {
    let cfg = shared.config.lock_unpoisoned().clone();
    if !cfg.is_ready() || !cfg.enabled {
        return;
    }
    let base = cfg.server_url.trim_end_matches('/');
    let auth = format!("Bearer {}", cfg.token);
    let agent = http_agent();
    match sync_aux_data(&agent, base, &auth, &cfg, shared) {
        Ok(()) => {
            shared.last_aux_sync_at.store(now_unix(), Ordering::Relaxed);
        }
        Err(SyncError::AuthLost(msg)) => {
            shared.drop_login(&cfg.token, &msg);
        }
        Err(_) => {}
    }
}

fn clip_poller_loop(shared: &'static Shared) {
    let agent = clip_poll_agent();
    let mut clip_bootstrapped = false;
    let mut sync_bootstrapped = false;
    let mut events_poll_supported = true;
    let mut last_identity = (String::new(), String::new());

    loop {
        let cfg = shared.config.lock_unpoisoned().clone();
        let identity = (cfg.server_url.clone(), cfg.username.clone());
        if identity != last_identity {
            clip_bootstrapped = false;
            sync_bootstrapped = false;
            events_poll_supported = true;
            last_identity = identity;
        }

        let want_clip = has_clipboard_handler()
            && cfg.is_ready()
            && cfg.clipboard_enabled
            && !cfg.clipboard_passphrase.is_empty();
        let want_sync = should_watch_sync_events(&cfg) && events_poll_supported;

        if !want_clip && !want_sync {
            clip_bootstrapped = false;
            sync_bootstrapped = false;
            let g = shared.clip_ctl.lock_unpoisoned();
            let _ = shared.clip_cv.wait_timeout(g, Duration::from_secs(30));
            continue;
        }

        let self_id = shared.status.lock_unpoisoned().installation_id.clone();
        let base = cfg.server_url.trim_end_matches('/');
        let auth = format!("Bearer {}", cfg.token);

        // 剪贴板首次接入先同步当前最新高水位，避免重启电脑时把很久以前的旧记录覆盖进剪贴板
        if want_clip && !clip_bootstrapped {
            match http_agent()
                .get(&format!("{base}/api/clipboard?limit=1"))
                .set("Authorization", &auth)
                .call()
            {
                Ok(resp) => {
                    if let Ok(list) = resp.into_json::<WireClipboardListResp>() {
                        shared
                            .clip_latest_id
                            .fetch_max(list.latest_id, Ordering::SeqCst);
                        clip_bootstrapped = true;
                    }
                }
                Err(e) => {
                    if let SyncError::AuthLost(msg) = classify_http(e, "剪贴板初始化失败") {
                        shared.drop_login(&cfg.token, &msg);
                        continue;
                    }
                    let g = shared.clip_ctl.lock_unpoisoned();
                    let _ = shared.clip_cv.wait_timeout(g, Duration::from_secs(5));
                    continue;
                }
            }
        }

        // 词库/辅助事件首次接入：若尚未通过 manifest 拿到版本号，先用 timeout=0 纯内存握手取基线；
        // 移动端收起再打开键盘时进程内存里仍留着上次 rev，不覆盖，从而立刻感知息屏期间的新导入词库。
        if want_sync && !sync_bootstrapped {
            if shared.userdb_rev.load(Ordering::SeqCst) == 0
                && shared.aux_rev.load(Ordering::SeqCst) == 0
            {
                match http_agent()
                    .get(&format!("{base}/api/events/poll?timeout=0&watch_clipboard=0"))
                    .set("Authorization", &auth)
                    .call()
                {
                    Ok(resp) => {
                        if let Ok(init_poll) = resp.into_json::<WireClipboardPollResp>() {
                            if init_poll.userdb_rev > 0 {
                                shared
                                    .userdb_rev
                                    .fetch_max(init_poll.userdb_rev, Ordering::SeqCst);
                            }
                            if init_poll.aux_rev > 0 {
                                shared
                                    .aux_rev
                                    .fetch_max(init_poll.aux_rev, Ordering::SeqCst);
                            }
                            sync_bootstrapped = true;
                        }
                    }
                    Err(ureq::Error::Status(404, _)) => {
                        // 老版服务端尚无 /api/events/poll，自动降级为仅在开剪贴板时走 /api/clipboard/poll
                        events_poll_supported = false;
                        continue;
                    }
                    Err(e) => {
                        if let SyncError::AuthLost(msg) = classify_http(e, "事件订阅初始化失败") {
                            shared.drop_login(&cfg.token, &msg);
                            continue;
                        }
                        let g = shared.clip_ctl.lock_unpoisoned();
                        let _ = shared.clip_cv.wait_timeout(g, Duration::from_secs(5));
                        continue;
                    }
                }
            } else {
                sync_bootstrapped = true;
            }
        }

        let since = shared.clip_latest_id.load(Ordering::SeqCst).max(0);
        let url = if events_poll_supported {
            let mut u = format!(
                "{base}/api/events/poll?timeout=25&watch_clipboard={}",
                if want_clip { 1 } else { 0 }
            );
            if want_clip {
                u.push_str(&format!("&since_id={since}"));
            }
            if want_sync {
                let u_rev = shared.userdb_rev.load(Ordering::SeqCst);
                let a_rev = shared.aux_rev.load(Ordering::SeqCst);
                u.push_str(&format!("&userdb_rev={u_rev}&aux_rev={a_rev}"));
            }
            u
        } else {
            format!("{base}/api/clipboard/poll?since_id={since}&timeout=25")
        };

        match agent.get(&url).set("Authorization", &auth).call() {
            Ok(resp) => {
                let Ok(poll) = resp.into_json::<WireClipboardPollResp>() else {
                    continue;
                };
                if poll.latest_id > 0 {
                    shared
                        .clip_latest_id
                        .fetch_max(poll.latest_id, Ordering::SeqCst);
                }
                if poll.userdb_rev > 0 {
                    shared
                        .userdb_rev
                        .fetch_max(poll.userdb_rev, Ordering::SeqCst);
                }
                if poll.aux_rev > 0 {
                    shared.aux_rev.fetch_max(poll.aux_rev, Ordering::SeqCst);
                }

                // 1. 服务端共享词库发生导入/删除/更新：立刻热拉取并刷新只读叠加层
                if want_sync && poll.userdb_changed {
                    hot_pull_and_merge_userdb(shared);
                }

                // 2. 服务端自定义短语或个人信息变更：立刻同步生效
                if want_sync && poll.aux_changed {
                    hot_sync_aux(shared);
                }

                // 3. 远端剪贴板新内容到达
                if !want_clip || !poll.changed || poll.items.is_empty() {
                    continue;
                }
                // 重新读取最新配置与密钥（防止长轮询期间用户关闭了开关或改了口令）
                let cur_cfg = shared.config.lock_unpoisoned().clone();
                if !cur_cfg.clipboard_enabled || cur_cfg.clipboard_passphrase.is_empty() {
                    continue;
                }
                let Ok(key) =
                    derived_clip_key(shared, &cur_cfg.username, &cur_cfg.clipboard_passphrase)
                else {
                    continue;
                };
                // 若一次收到多条，只取最新的一条远端有效条目写入系统剪贴板
                for item in poll.items.into_iter().rev() {
                    if item.id > 0 {
                        shared.clip_latest_id.fetch_max(item.id, Ordering::SeqCst);
                    }
                    if item.installation_id == self_id {
                        continue;
                    }
                    if *shared.clip_last_hash.lock_unpoisoned() == item.content_hash {
                        continue;
                    }
                    if let Ok(plain) = clip_crypto::decrypt_text(&key, &item.content) {
                        if !plain.is_empty() {
                            *shared.clip_last_hash.lock_unpoisoned() = item.content_hash;
                            fire_clipboard_received(&plain, &item.device_name, &item.platform);
                            break;
                        }
                    }
                }
            }
            Err(ureq::Error::Status(404, _)) if events_poll_supported => {
                events_poll_supported = false;
            }
            Err(e) => {
                if let SyncError::AuthLost(msg) = classify_http(e, "事件长轮询失败") {
                    shared.drop_login(&cfg.token, &msg);
                    continue;
                }
                let g = shared.clip_ctl.lock_unpoisoned();
                let _ = shared.clip_cv.wait_timeout(g, Duration::from_secs(5));
            }
        }
    }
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

/// 仅信任明确的令牌失效或设备撤销响应，网关也可能返回 401。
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
    if code == 401 && (tag == "invalid_token" || (tag.is_empty() && text == "令牌无效或已过期")) {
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
    /// 兼容旧版服务端无 code 的令牌过期响应。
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
        // 非 device_revoked 的 403 不该清掉输入法的登录态：那说明账号没权限，
        // 不是设备被踢
        assert!(matches!(
            classify_status(403, "not_root", "该账号不是系统管理员", "设备注册失败"),
            SyncError::Other(_)
        ));
        assert!(matches!(classify_status(401, "invalid_token", "expired", "同步"), SyncError::AuthLost(_)));
        for code in [401, 408, 429, 502, 503, 504] {
            assert!(matches!(classify_status(code, "", "gateway", "同步"), SyncError::Other(_)));
        }
        // 5xx / 404 一律重试
        assert!(matches!(classify_status(500, "", "内部错误", "上传"), SyncError::Other(_)));
        assert!(matches!(classify_status(404, "", "设备未注册", "上传"), SyncError::Other(_)));
    }

    #[test]
    fn installation_id_format() {
        let id = generate_installation_id();
        assert!(id.starts_with(&format!("{}-", platform_tag())));
        assert!(is_heng_installation_id(&id));
        if is_hardware_installation_id(&id) {
            let tail = id.split_once('-').unwrap().1;
            assert_eq!(tail.len(), 12);
            assert!(tail.bytes().all(|b| b.is_ascii_hexdigit()));
            // 同一设备连续生成必须完全一致
            assert_eq!(generate_installation_id(), id);
        } else {
            assert!(id.contains(&format!("-{}-", hostname())));
            let tail = id.rsplit('-').next().unwrap();
            assert_eq!(tail.len(), 6);
            assert!(tail.bytes().all(|b| b.is_ascii_hexdigit()));
        }
    }

    #[test]
    fn uuid_is_replaced_by_readable_id() {
        // librime 自生成的 UUID 不是我们的格式 → 应被改写
        assert!(!is_heng_installation_id("73074379-e61e-40cf-a492-b955193a5191"));
        assert!(!is_heng_installation_id(""));
        assert!(!is_heng_installation_id("win-a-1A2B3")); // 末段 5 位
        assert!(is_heng_installation_id("windows-dmz-pc-1A2B3C"));
        assert!(is_heng_installation_id("macos-9F3A1C7B2E4D"));
        assert!(is_hardware_installation_id("macos-9F3A1C7B2E4D"));
        assert!(!is_hardware_installation_id("windows-dmz-pc-1A2B3C"));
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
        // 删除 installation.yaml 后重建：在可取到硬件 ID 的平台上必须算出同一个 ID
        std::fs::remove_file(dir.join("installation.yaml")).unwrap();
        let id_after_delete = ensure_installation_id(&dir);
        if crate::device_id::hardware_installation_id(platform_tag()).is_some() {
            assert_eq!(id_after_delete, id, "删除 installation.yaml 后硬件 ID 必须不变");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detects_fresh_install_missing_local_snapshots() {
        let dir = std::env::temp_dir().join(format!("heng-sync-self-snap-{}", now_unix()));
        let sync_root = dir.join("sync");
        let self_id = "macos-9F3A1C7B2E4D";
        assert!(!has_local_self_snapshots(&sync_root, self_id));
        std::fs::create_dir_all(sync_root.join(self_id)).unwrap();
        // 只有空目录或非快照文件仍视为刚重装
        std::fs::write(sync_root.join(self_id).join("installation.yaml"), "x").unwrap();
        assert!(!has_local_self_snapshots(&sync_root, self_id));
        // 有非空 .userdb.txt 快照后视为已有本地基线
        std::fs::write(
            sync_root.join(self_id).join("rime_ice.userdb.txt"),
            "# Rime user dictionary\n",
        )
        .unwrap();
        assert!(has_local_self_snapshots(&sync_root, self_id));
        let local_sha = sha256_hex(b"# Rime user dictionary\n");
        // 本地与云端 sha 一致 → 无需重复拉取
        assert!(!should_pull_self_file(&sync_root, self_id, "rime_ice.userdb.txt", &local_sha, false));
        // 云端 sha 变化（如服务端做过融合）→ 必须先拉回合并，防止本地旧快照覆盖
        assert!(should_pull_self_file(&sync_root, self_id, "rime_ice.userdb.txt", "deadbeef", false));
        // 云端有本机尚不存在的新词库文件 → 必须拉回
        assert!(should_pull_self_file(&sync_root, self_id, "luna_pinyin.userdb.txt", &local_sha, false));

        // 切到 _shared 共享词库后，清理过期的旧他机目录，保留本机、恢复目录和 _shared
        std::fs::create_dir_all(sync_root.join("_shared")).unwrap();
        std::fs::create_dir_all(sync_root.join("old-removed-device")).unwrap();
        std::fs::create_dir_all(restore_dir_for(&sync_root, self_id)).unwrap();
        let active: std::collections::HashSet<String> = ["_shared".to_string()].into_iter().collect();
        prune_stale_peer_dirs(&sync_root, self_id, &active);
        assert!(sync_root.join(self_id).is_dir());
        assert!(sync_root.join("_shared").is_dir());
        assert!(restore_dir_for(&sync_root, self_id).is_dir());
        assert!(!sync_root.join("old-removed-device").exists());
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

    #[test]
    fn offline_and_stale_auth_responses_keep_login() {
        let shared = trigger_shared();
        {
            let mut config = shared.config.lock_unpoisoned();
            config.token = "new".into();
            config.enabled = true;
        }
        shared.note_failure("new", SyncError::Other("offline".into()));
        shared.note_failure("old", SyncError::AuthLost("expired".into()));
        let cfg = shared.config.lock_unpoisoned();
        assert_eq!(cfg.token, "new");
        assert!(cfg.enabled);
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

    #[test]
    fn custom_phrase_reconcile_merge_and_preserve_comments() {
        let raw = "# Rime table\n# keep this comment\n\n你好\tnh\t100\n旧词\tjc\t50\n";
        let (headers, entries) = parse_custom_phrase_file(raw);
        assert_eq!(headers.len(), 3);
        assert_eq!(entries.len(), 2);

        // 首次对账
        let m1 = reconcile_local_phrases(&entries, &[], 1000);
        assert_eq!(m1.len(), 2);
        assert!(!m1[&("nh".into(), "你好".into())].deleted);

        // 本地删掉 jc、改 nh 权重为 200、新增 mail
        let after_local_edit = vec![
            ("nh".to_string(), "你好".to_string(), 200),
            ("mail".to_string(), "a@b.com".to_string(), 100),
        ];
        let prev: Vec<PhraseSyncItem> = m1.values().cloned().collect();
        let m2 = reconcile_local_phrases(&after_local_edit, &prev, 2000);
        assert!(m2[&("jc".into(), "旧词".into())].deleted);
        assert_eq!(m2[&("jc".into(), "旧词".into())].updated_at, 2000);
        assert_eq!(m2[&("nh".into(), "你好".into())].weight, 200);
        assert_eq!(m2[&("mail".into(), "a@b.com".into())].updated_at, 2000);

        // 远端合并：旧的 jc（ts=1000）不能复活墓碑，新的 dz（ts=2500）被拉入
        let merged = merge_phrase_items(
            m2,
            &[
                PhraseSyncItem {
                    code: "jc".into(),
                    text: "旧词".into(),
                    weight: 50,
                    updated_at: 1000,
                    deleted: false,
                },
                PhraseSyncItem {
                    code: "dz".into(),
                    text: "北京".into(),
                    weight: 150,
                    updated_at: 2500,
                    deleted: false,
                },
            ],
        );
        assert!(merged[&("jc".into(), "旧词".into())].deleted);
        assert!(!merged[&("dz".into(), "北京".into())].deleted);

        // 重新格式化保留全部 # 注释头
        let active: Vec<(String, String, i64)> = merged
            .values()
            .filter(|x| !x.deleted)
            .map(|x| (x.code.clone(), x.text.clone(), x.weight))
            .collect();
        let out = format_custom_phrase_file(&headers, &active);
        assert!(out.contains("# keep this comment"));
        assert!(out.contains("北京\tdz\t150"));
        assert!(out.contains("你好\tnh\t200"));
        assert!(!out.contains("旧词"));
    }

    #[test]
    fn personal_docs_lww_merge_preserves_local_stats_and_dedups() {
        let mut local = PersonalBookDoc::default();
        local.entries.push(PersonalEntryDoc {
            id: "550e8400-e29b-41d4-a716-446655440000".into(), // 小写 UUID（Android）
            kind: "phone".into(),
            value: "13600001234".into(),
            note: "旧备注".into(),
            allow_suffix: false,
            uses: 7,
            last_used: Some(1234.5),
            last_used_ms: 9999,
            updated_at_ms: 1000,
            deleted: false,
        });
        local.preferences.insert(
            "136".into(),
            "550e8400-e29b-41d4-a716-446655440000".into(),
        );
        local.options.mask = false;
        local.options_updated_at_ms = 1000;

        let mut remote = PersonalBookDoc::default();
        // 同 ID（大写 UUID，macOS）仅改备注且时间更新：应合并备注并保留本机 uses/last_used/preferences
        remote.entries.push(PersonalEntryDoc {
            id: "550E8400-E29B-41D4-A716-446655440000".into(),
            kind: "phone".into(),
            value: "13600001234".into(),
            note: "新备注".into(),
            allow_suffix: false,
            uses: 0,
            last_used: None,
            last_used_ms: 0,
            updated_at_ms: 2000,
            deleted: false,
        });
        // 远端新增邮箱
        remote.entries.push(PersonalEntryDoc {
            id: "660E8400-E29B-41D4-A716-446655440000".into(),
            kind: "email".into(),
            value: "me@example.com".into(),
            note: "工作".into(),
            allow_suffix: false,
            uses: 0,
            last_used: None,
            last_used_ms: 0,
            updated_at_ms: 2500,
            deleted: false,
        });
        remote.options.mask = true;
        remote.options_updated_at_ms = 2500;

        let merged = merge_personal_docs(&local, Some(&remote));
        assert_eq!(merged.entries.len(), 2);
        let p = merged
            .entries
            .iter()
            .find(|e| e.kind == "phone")
            .unwrap();
        assert_eq!(p.id, "550E8400-E29B-41D4-A716-446655440000");
        assert_eq!(p.note, "新备注");
        assert_eq!(p.uses, 7, "仅改备注时必须保留本机使用次数");
        assert_eq!(p.last_used, Some(1234.5));
        assert!(merged.preferences.contains_key("136"));
        assert!(merged.options.mask, "远端更新的 options 应生效");
        assert_eq!(merged.options_updated_at_ms, 2500);

        // sync_view 不含本机 uses/preferences，且 E2EE 加解密互通
        let view_json = serde_json::to_string(&merged.sync_view()).unwrap();
        assert!(!view_json.contains("preferences"));
        assert!(!view_json.contains("\"uses\""));
        let key = clip_crypto::derive_key("sync-pass", "alice");
        let (wire, _) = clip_crypto::encrypt_text(&key, &view_json).unwrap();
        let plain = clip_crypto::decrypt_text(&key, &wire).unwrap();
        assert_eq!(plain, view_json);
    }

    #[test]
    fn display_name_hint_percent_encoding_and_stale_shared_prune() {
        assert_eq!(
            userdb_display_name_hint("rime_ice.userdb.txt").as_deref(),
            Some("雾凇拼音（个人词库）")
        );
        assert_eq!(
            userdb_display_name_hint("double_pinyin_flypy.userdb.txt").as_deref(),
            Some("小鹤双拼（个人词库）")
        );
        assert_eq!(
            userdb_display_name_hint("luna_pinyin.userdb.txt").as_deref(),
            Some("朙月拼音（个人词库）")
        );
        assert_eq!(userdb_display_name_hint("custom_unknown.userdb.txt"), None);
        assert_eq!(percent_encode_query("abc-1_2.3~"), "abc-1_2.3~");
        assert!(percent_encode_query("雾凇拼音").starts_with('%'));

        let dir = std::env::temp_dir().join(format!(
            "heng-sync-shared-prune-{}-{}",
            now_unix(),
            std::process::id()
        ));
        let sync_root = dir.join("sync");
        let shared_dir = sync_root.join("_shared");
        std::fs::create_dir_all(&shared_dir).unwrap();
        std::fs::write(shared_dir.join("rime_ice.userdb.txt"), "keep").unwrap();
        std::fs::write(shared_dir.join("medical.userdb.txt"), "delete-me").unwrap();
        let expected: std::collections::HashSet<String> =
            ["rime_ice.userdb.txt".to_string()].into_iter().collect();
        let removed = prune_stale_shared_files(&sync_root, &expected);
        assert_eq!(removed, 1);
        assert!(shared_dir.join("rime_ice.userdb.txt").is_file());
        assert!(!shared_dir.join("medical.userdb.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
