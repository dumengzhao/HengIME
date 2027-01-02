//! HTTP 接口（docs/SYNC-PLAN.md §5）。
//!
//! 客户端接口 7 个 + 账号接口（me / 口令 / 后台会话）+ 管理接口（数据面，root）。
//! 鉴权都是 `Authorization: Bearer <token>`（token 为库内随机值）；账号接口
//! 任何账号都能用，管理接口额外要求 `is_root = 1`（见 `admin.rs`）。
//!
//! 服务端**不解析、不合并快照**：PUT 只做整份覆盖（重算 sha256 后落盘），
//! GET 原样返回字节。合并由各端 librime 在 `sync_user_data()` 时完成。

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Extension, Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::broadcast;

use crate::admin;
use crate::auth;
use crate::db;

/// 账号级共享词库在 `/api/sync/manifest` 与 `/api/sync/file/{id}/{name}` 中的虚拟槽位名。
/// 老版客户端把 `_shared` 当成「另一台设备」拉取并合并，天然兼容无需改协议。
pub const SHARED_USERDB_SLOT: &str = "_shared";

/// 单次词库快照上传体积上限：用户词库快照通常是几十 KB～几 MB，64MB 留足余量。
const MAX_BODY: usize = 64 * 1024 * 1024;
/// 普通 JSON / 配置备份 / 剪贴板接口的请求体上限（防公开登录口被 64MB 大包占内存）。
const MAX_JSON_BODY: usize = 1024 * 1024;
/// 单条剪贴板密文上限：384 KB（可容纳约 256 KB UTF-8 明文 + AES-GCM 标签 + Base64 膨胀）。
const MAX_CLIPBOARD_CONTENT_BYTES: usize = 384 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountEventKind {
    ClipboardPush,
    ClipboardMutate,
    UserdbChanged,
    AuxChanged,
}

#[derive(Debug, Clone, Copy)]
pub struct AccountEvent {
    pub account_id: i64,
    pub kind: AccountEventKind,
}

/// 每账号内存变更版本号：用于长轮询零 SQLite 查询快速判定与空超时零查库返回。
#[derive(Debug, Clone, Copy, Default)]
pub struct AccountRevs {
    pub clip_latest_id: i64,
    pub userdb_rev: u64,
    pub aux_rev: u64,
}

/// 单份设备配置备份的上限：都是几百字节到几 KB 的 YAML/选项，512KB 足够。
const PROFILE_MAX_BYTES: usize = 512 * 1024;
/// 单份个人信息补全云同步上限（含密文 Base64 膨胀）。
const PERSONAL_MAX_BYTES: usize = 512 * 1024;
/// 单账号最多保留的设备配置备份份数（防任意构造 installation_id 无限写爆库）。
const MAX_PROFILES_PER_ACCOUNT: i64 = 32;
/// 单账号最多保留的共享词库文件数（含主词库与独立导入词库，保护移动端内存）。
const MAX_USERDBS_PER_ACCOUNT: i64 = 32;

#[derive(Clone)]
pub struct AppState {
    pub db: Arc<Mutex<Connection>>,
    pub data_dir: Arc<PathBuf>,
    /// 受信反向代理出口 IP（`HENG_SERVER_TRUSTED_PROXIES`，逗号分隔）：
    /// 登录退避的源 IP 判定用，见 `auth::client_throttle_key`。
    pub trusted_proxies: Vec<IpAddr>,
    /// 账号统一事件广播通道（剪贴板 + 共享词库 + 短语/个人信息）：
    /// 复用单条长轮询连接，毫秒级唤醒，空超时零查库。
    pub event_tx: broadcast::Sender<AccountEvent>,
    /// 每账号内存变更版本号（懒初始化，更新时原子递增）。
    pub revs: Arc<Mutex<HashMap<i64, AccountRevs>>>,
    /// 登录退避表：客户端 `/api/auth/login` 与后台 `/api/account/login` 共用。
    /// 每次请求会 clone `AppState`，所以必须放 `Arc` 里。
    pub throttles: Arc<auth::LoginThrottles>,
}

impl AppState {
    pub fn new(
        db: Arc<Mutex<Connection>>,
        data_dir: Arc<PathBuf>,
        trusted_proxies: Vec<IpAddr>,
    ) -> Self {
        {
            let conn = db.lock().unwrap_or_else(|e| e.into_inner());
            let _ = db::migrate_legacy_snapshots_to_shared(&conn, &data_dir);
        }
        let (event_tx, _) = broadcast::channel(512);
        Self {
            db,
            data_dir,
            trusted_proxies,
            event_tx,
            revs: Arc::new(Mutex::new(HashMap::new())),
            throttles: Arc::new(auth::LoginThrottles::default()),
        }
    }

    /// 读取账号的内存变更版本号（首次访问按需从 SQLite 种子初始化，之后全程纯内存零查库）。
    pub fn account_revs(&self, account_id: i64) -> AccountRevs {
        if let Some(&r) = self.revs.lock().unwrap_or_else(|e| e.into_inner()).get(&account_id) {
            return r;
        }
        let seeded = {
            let conn = self.db.lock().unwrap_or_else(|e| e.into_inner());
            let clip_latest_id = db::latest_clipboard_id(&conn, account_id).unwrap_or(0);
            let userdb_max: i64 = db::list_account_userdbs(&conn, account_id)
                .map(|v| v.iter().map(|u| u.updated_at).max().unwrap_or(0))
                .unwrap_or(0);
            AccountRevs {
                clip_latest_id,
                userdb_rev: userdb_max.max(0) as u64,
                aux_rev: 1,
            }
        };
        let mut map = self.revs.lock().unwrap_or_else(|e| e.into_inner());
        *map.entry(account_id).or_insert(seeded)
    }

    pub fn notify_clipboard(&self, account_id: i64, latest_id: Option<i64>, is_push: bool) {
        let mut r = self.account_revs(account_id);
        if let Some(id) = latest_id {
            if id > r.clip_latest_id {
                r.clip_latest_id = id;
            }
        }
        self.revs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(account_id, r);
        let _ = self.event_tx.send(AccountEvent {
            account_id,
            kind: if is_push {
                AccountEventKind::ClipboardPush
            } else {
                AccountEventKind::ClipboardMutate
            },
        });
    }

    pub fn notify_userdb_changed(&self, account_id: i64) -> u64 {
        let mut r = self.account_revs(account_id);
        let now = db::now_unix().max(1) as u64;
        r.userdb_rev = r.userdb_rev.saturating_add(1).max(now);
        self.revs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(account_id, r);
        let _ = self.event_tx.send(AccountEvent {
            account_id,
            kind: AccountEventKind::UserdbChanged,
        });
        r.userdb_rev
    }

    pub fn notify_aux_changed(&self, account_id: i64) -> u64 {
        let mut r = self.account_revs(account_id);
        let now = db::now_unix().max(1) as u64;
        r.aux_rev = r.aux_rev.saturating_add(1).max(now);
        self.revs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(account_id, r);
        let _ = self.event_tx.send(AccountEvent {
            account_id,
            kind: AccountEventKind::AuxChanged,
        });
        r.aux_rev
    }
}

pub fn router(state: AppState) -> Router {
    // 账号数据面：任何有效令牌都能进 —— 普通账号管理自己的设备/口令/会话/统计。
    let account_data = Router::new()
        .route("/api/account/me", get(account_me))
        .route("/api/account/stats", get(admin::account_stats))
        .route("/api/account/password", post(admin::account_password))
        .route("/api/account/session", post(admin::new_session))
        .route("/api/account/logout", post(admin::account_logout))
        .route("/api/account/userdb", get(list_account_userdb))
        .route("/api/account/userdb/{name}/rename", post(rename_account_userdb))
        .route("/api/account/profiles", get(list_profiles))
        .route(
            "/api/account/profiles/{installation_id}",
            get(get_profile).put(put_profile).delete(delete_profile),
        )
        .route(
            "/api/account/phrases",
            get(list_account_phrases)
                .post(upsert_account_phrase)
                .delete(delete_account_phrase),
        )
        .route("/api/account/phrases/sync", post(sync_account_phrases))
        .route(
            "/api/account/personal",
            get(get_account_personal).put(put_account_personal),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            admin::account_auth,
        ));
    // 管理数据面：root only（未初始化 409、令牌不对 401、非 root 403）。
    let admin_data = Router::new()
        .route("/api/admin/users", get(admin_list_users).post(admin_create_user))
        .route("/api/admin/users/{name}/passwd", post(admin_change_password))
        .route("/api/admin/users/{name}", delete(admin_delete_user))
        .route("/api/admin/userdb", get(admin_list_userdb))
        .route("/api/admin/devices", get(admin_list_devices))
        .route("/api/admin/devices/merge/preview", post(admin_preview_merge_devices))
        .route("/api/admin/devices/merge", post(admin_merge_devices))
        .route(
            "/api/admin/devices/{installation_id}/revoke",
            post(admin_revoke_device),
        )
        .route("/api/admin/devices/{installation_id}", delete(admin_unbind_device))
        .route("/api/admin/stats", get(admin::admin_stats))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            admin::admin_auth,
        ));
    // 词库上传与导入单独允许 64MB；其余接口（含公开登录/初始化）统一收紧到 1MB
    let file_routes = Router::new()
        .route(
            "/api/sync/file/{installation_id}/{name}",
            get(download_file).put(upload_file),
        )
        .route("/api/account/userdb/import", post(import_account_userdb))
        .route(
            "/api/account/userdb/{name}",
            get(download_account_userdb)
                .put(upload_account_userdb)
                .delete(delete_account_userdb),
        )
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY));
    let api_routes = Router::new()
        // ---- 客户端 ----
        .route("/api/auth/login", post(login))
        .route("/api/devices", get(list_devices).post(register_device))
        .route("/api/devices/merge/preview", post(preview_merge_own_devices))
        .route("/api/devices/merge", post(merge_own_devices))
        .route("/api/devices/{installation_id}", delete(unbind_device))
        .route("/api/devices/{installation_id}/revoke", post(revoke_own_device))
        .route("/api/sync/manifest", get(manifest))
        // ---- 统一账号事件长轮询（剪贴板 + 共享词库 + 短语/个人信息） ----
        .route("/api/events/poll", get(clipboard_poll))
        // ---- 跨设备剪贴板（客户端 + Web 控制台共用同一套 Bearer 鉴权） ----
        .route(
            "/api/clipboard",
            get(clipboard_list).post(clipboard_push).delete(clipboard_clear),
        )
        .route("/api/clipboard/poll", get(clipboard_poll))
        .route("/api/clipboard/{id}/pin", post(clipboard_pin))
        .route("/api/clipboard/{id}", delete(clipboard_delete))
        // ---- 管理：页面与认证面（公开） ----
        .route("/", get(|| async { Redirect::temporary("/admin") }))
        .route("/admin", get(admin_page))
        .route("/api/admin/init-status", get(admin::admin_init_status))
        .route("/api/admin/init", post(admin::admin_init))
        .route("/api/account/login", post(admin::account_login))
        // ---- 账号 / 管理数据面 ----
        .merge(account_data)
        .merge(admin_data)
        .layer(axum::extract::DefaultBodyLimit::max(MAX_JSON_BODY));
    Router::new()
        .merge(file_routes)
        .merge(api_routes)
        .with_state(state)
}

// ---- 错误与鉴权 ----

pub struct ApiError {
    pub status: StatusCode,
    pub msg: String,
    /// 机器可读的错误标签（响应里多一个 `"code"` 字段）。只有客户端需要按原因
    /// 分支处理时才填 —— 客户端同步会把 `device_revoked` 当成「登录态没了」，
    /// 凭文案判断不可靠。
    pub tag: Option<&'static str>,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut body = json!({ "error": self.msg });
        if let Some(tag) = self.tag {
            body["code"] = json!(tag);
        }
        (self.status, Json(body)).into_response()
    }
}

fn err(code: StatusCode, msg: impl Into<String>) -> ApiError {
    ApiError {
        status: code,
        msg: msg.into(),
        tag: None,
    }
}

fn err_tag(code: StatusCode, msg: impl Into<String>, tag: &'static str) -> ApiError {
    ApiError {
        status: code,
        msg: msg.into(),
        tag: Some(tag),
    }
}

/// 这台设备被断开了：`403 device_revoked`。客户端见码即清本地令牌。
fn err_device_revoked() -> ApiError {
    err_tag(
        StatusCode::FORBIDDEN,
        "这台设备已被服务端断开，请在这台设备上重新登录",
        "device_revoked",
    )
}

fn bearer(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn lock_db(state: &AppState) -> std::sync::MutexGuard<'_, Connection> {
    state.db.lock().unwrap_or_else(|e| e.into_inner())
}

/// 从请求头解析令牌并取账号。失败即 401。
fn authed(state: &AppState, headers: &HeaderMap) -> Result<db::Account, ApiError> {
    let token = bearer(headers).ok_or_else(|| err(StatusCode::UNAUTHORIZED, "缺少 Bearer 令牌"))?;
    let conn = lock_db(state);
    db::account_for_token(&conn, &token)
        .map_err(|_| err(StatusCode::SERVICE_UNAVAILABLE, "暂时无法验证登录状态"))?
        .ok_or_else(|| err_tag(StatusCode::UNAUTHORIZED, "令牌无效或已过期", "invalid_token"))
}

// ---- 输入校验 ----

/// installation_id 由 core 生成（`<platform>-<hostname>-<6位随机>`），
/// 同时充当磁盘目录名，字符集必须收紧。
fn valid_installation_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// 只同步 `*.userdb.txt`：rimesync 的快照目录另含 `*.custom.yaml` 与
/// `installation.yaml`（BackupConfigFiles 的产物），两者不参与同步
/// （docs/SYNC-PLAN.md §1）。该函数同时挡掉目录穿越。
fn valid_snapshot_name(name: &str) -> bool {
    name.ends_with(".userdb.txt")
        && name.len() <= 128
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && name != ".userdb.txt"
}

fn valid_username(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_'
        })
}

// ---- 客户端接口 ----

#[derive(Deserialize)]
struct LoginReq {
    username: String,
    password: String,
    /// 本机 installation_id（可选）：带上它登录即「重新绑定」—— 管理端断开过的
    /// 设备靠这一步恢复。老客户端不带也能登录，只是恢复不了断开标记。
    #[serde(default)]
    installation_id: Option<String>,
}

async fn login(
    State(state): State<AppState>,
    admin::PeerAddr(peer): admin::PeerAddr,
    headers: HeaderMap,
    Json(req): Json<LoginReq>,
) -> Result<Json<Value>, ApiError> {
    if req.username.is_empty() || req.password.is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "用户名或密码为空"));
    }
    if req.password.len() > auth::MAX_PASSWORD_LEN {
        return Err(err(
            StatusCode::BAD_REQUEST,
            format!("密码过长（上限 {} 字节）", auth::MAX_PASSWORD_LEN),
        ));
    }
    // 与管理端登录同一套按源 IP 退避：锁定期内直接拒绝，不做 Argon2。
    // 客户端账号允许 4 位口令，没有这一层就是可爆破入口，也是 CPU 消耗入口。
    let key = auth::client_throttle_key(peer, &headers, &state.trusted_proxies);
    if let Some(left) = state.throttles.locked_secs(key) {
        return Err(err(
            StatusCode::TOO_MANY_REQUESTS,
            format!("登录尝试过于频繁，请 {left} 秒后再试"),
        ));
    }
    // 只在读账号时持锁：Argon2 校验必须放在锁外，否则所有请求都排在这把
    // 全局 DB 锁后面，一次登录洪峰就能把整个服务打停。
    let account = {
        let conn = lock_db(&state);
        db::find_account_by_name(&conn, &req.username)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    };
    let Some(account) = account else {
        state.throttles.record_fail(key);
        return Err(err(StatusCode::UNAUTHORIZED, "用户名或密码错误"));
    };
    if !auth::verify_pass(&account.password_hash, &req.password) {
        state.throttles.record_fail(key);
        return Err(err(StatusCode::UNAUTHORIZED, "用户名或密码错误"));
    }
    state.throttles.record_success(key);
    let token = auth::random_token();
    // 令牌跟着设备走：后台「断开」时按 installation_id 删令牌，才能真的把那台
    // 设备踢下线。不带 installation_id 的登录（老客户端 / 后台登录）签出的令牌
    // 就不绑定设备。
    let bound = req
        .installation_id
        .as_deref()
        .filter(|id| valid_installation_id(id));
    // 校验通过后重新取锁：中间可能有账号被删，issue_token 会因外键失败报 500，
    // 这是极小概率事件，不做额外补偿。
    let conn = lock_db(&state);
    db::issue_token(&conn, account.id, &token, bound)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    // 带上 installation_id 的登录同时「重新绑定」：管理端把这台设备断开过的话，
    // 标记在这里清掉。设备的自动同步不经过这条路径，所以断开的设备不会自己回来，
    // 必须有人在这台机器上重新输一次口令。
    let rebound = match bound {
        Some(id) => db::clear_revocation(&conn, account.id, id)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?,
        None => false,
    };
    Ok(Json(json!({
        "token": token,
        "username": account.username,
        "rebound": rebound,
    })))
}


// ---- 设备配置备份（每设备一份，服务端只存 JSON 文本） ----

/// GET /api/account/profiles —— 本账号下各设备的配置备份清单（重装后从这里挑一份恢复）。
async fn list_profiles(
    State(state): State<AppState>,
    Extension(acc): Extension<db::Account>,
) -> Result<Json<Value>, ApiError> {
    let conn = lock_db(&state);
    let devices = db::list_devices(&conn, acc.id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let rows = db::list_profiles(&conn, acc.id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let out: Vec<Value> = rows
        .iter()
        .map(|p| {
            let d = devices.iter().find(|d| d.installation_id == p.installation_id);
            json!({
                "installation_id": p.installation_id,
                "display_name": d.map(|d| d.display_name.clone()).unwrap_or_default(),
                "platform": d.map(|d| d.platform.clone()).unwrap_or_default(),
                "updated_at": p.updated_at,
                "size": p.size,
            })
        })
        .collect();
    Ok(Json(json!({ "profiles": out })))
}

/// GET /api/account/profiles/{installation_id} —— 取一份完整备份（JSON 正文原样返回）。
async fn get_profile(
    State(state): State<AppState>,
    Extension(acc): Extension<db::Account>,
    Path(installation_id): Path<String>,
) -> Result<Response, ApiError> {
    if !valid_installation_id(&installation_id) {
        return Err(err(StatusCode::BAD_REQUEST, "installation_id 非法"));
    }
    let conn = lock_db(&state);
    let Some((payload, _)) = db::get_profile(&conn, acc.id, &installation_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    else {
        return Err(err(StatusCode::NOT_FOUND, "还没有这台设备的配置备份"));
    };
    Ok((
        [(header::CONTENT_TYPE, "application/json")],
        payload,
    )
        .into_response())
}

#[derive(Deserialize)]
struct PutProfileQuery {
    /// `if_absent=1` / `if_absent=true`：仅在该设备尚无云端备份时写入；
    /// 已有备份时直接跳过不覆盖（用于固定硬件 ID 设备重装后首次登录的基线备份，
    /// 防止空白本地配置把云端已有备份盖掉）。
    #[serde(default)]
    if_absent: Option<String>,
}

impl PutProfileQuery {
    fn if_absent(&self) -> bool {
        matches!(self.if_absent.as_deref(), Some("1") | Some("true"))
    }
}

/// PUT /api/account/profiles/{installation_id} —— 整份覆盖（或 `if_absent=1` 仅首次写入）本设备的配置备份。
async fn put_profile(
    State(state): State<AppState>,
    Extension(acc): Extension<db::Account>,
    Path(installation_id): Path<String>,
    Query(q): Query<PutProfileQuery>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    if !valid_installation_id(&installation_id) {
        return Err(err(StatusCode::BAD_REQUEST, "installation_id 非法"));
    }
    if body.is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "备份内容为空"));
    }
    if body.len() > PROFILE_MAX_BYTES {
        return Err(err(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("备份太大（上限 {} KB）", PROFILE_MAX_BYTES / 1024),
        ));
    }
    // 只要求是合法 JSON：内容归客户端定义，服务端不解包也不信任其中的路径
    let payload = String::from_utf8(body.to_vec())
        .map_err(|_| err(StatusCode::BAD_REQUEST, "备份必须是 UTF-8 文本"))?;
    if serde_json::from_str::<Value>(&payload).is_err() {
        return Err(err(StatusCode::BAD_REQUEST, "备份不是合法 JSON"));
    }
    let conn = lock_db(&state);
    if db::is_device_revoked(&conn, acc.id, &installation_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    {
        return Err(err_device_revoked());
    }
    if q.if_absent() {
        if let Some((existing, updated_at)) = db::get_profile(&conn, acc.id, &installation_id)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        {
            return Ok(Json(json!({
                "ok": true,
                "skipped": true,
                "updated_at": updated_at,
                "size": existing.len(),
            })));
        }
    }
    let already_exists = db::has_profile(&conn, acc.id, &installation_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if !already_exists {
        let count = db::count_profiles(&conn, acc.id)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        if count >= MAX_PROFILES_PER_ACCOUNT {
            return Err(err(
                StatusCode::BAD_REQUEST,
                format!("该账号的配置备份数量已达上限（最多 {MAX_PROFILES_PER_ACCOUNT} 份），请先删除旧备份"),
            ));
        }
    }
    let updated_at = db::upsert_profile(&conn, acc.id, &installation_id, &payload)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({
        "ok": true,
        "skipped": false,
        "updated_at": updated_at,
        "size": payload.len(),
    })))
}

/// DELETE /api/account/profiles/{installation_id} —— 删掉一份配置备份。
async fn delete_profile(
    State(state): State<AppState>,
    Extension(acc): Extension<db::Account>,
    Path(installation_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    if !valid_installation_id(&installation_id) {
        return Err(err(StatusCode::BAD_REQUEST, "installation_id 非法"));
    }
    let conn = lock_db(&state);
    let n = db::delete_profile(&conn, acc.id, &installation_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({ "ok": true, "deleted": n > 0 })))
}

// ---- 跨设备自定义短语（账号级 LWW 同步 + Web 控制台查看/配置） ----

fn normalize_phrase_fields(
    raw_code: &str,
    raw_text: &str,
    raw_weight: i64,
) -> Result<(String, String, i64), ApiError> {
    let code = raw_code.trim().to_ascii_lowercase();
    let text = raw_text.trim().to_string();
    if code.is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "短语编码不能为空"));
    }
    if code.chars().count() > 64 {
        return Err(err(StatusCode::BAD_REQUEST, "短语编码过长（上限 64 字符）"));
    }
    if code.chars().any(|c| c.is_control() || c == '\t') {
        return Err(err(StatusCode::BAD_REQUEST, "短语编码不能包含制表符或控制字符"));
    }
    if text.is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "短语内容不能为空"));
    }
    if text.chars().count() > 2000 {
        return Err(err(StatusCode::BAD_REQUEST, "短语内容过长（上限 2000 字符）"));
    }
    if text.chars().any(|c| c.is_control() || c == '\t') {
        return Err(err(StatusCode::BAD_REQUEST, "短语内容不能包含制表符或控制字符"));
    }
    let weight = raw_weight.clamp(1, 999_999);
    Ok((code, text, weight))
}

fn phrase_json(p: &db::AccountPhrase) -> Value {
    json!({
        "code": p.code,
        "text": p.text,
        "weight": p.weight,
        "updated_at": p.updated_at,
        "deleted": p.deleted,
    })
}

#[derive(Deserialize)]
struct ListPhrasesQuery {
    #[serde(default)]
    include_deleted: Option<String>,
}

/// GET /api/account/phrases —— 查看本账号的自定义短语。
async fn list_account_phrases(
    State(state): State<AppState>,
    Extension(acc): Extension<db::Account>,
    Query(q): Query<ListPhrasesQuery>,
) -> Result<Json<Value>, ApiError> {
    let include_deleted = matches!(q.include_deleted.as_deref(), Some("1") | Some("true"));
    let conn = lock_db(&state);
    let items = db::list_account_phrases(&conn, acc.id, include_deleted)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({
        "items": items.iter().map(phrase_json).collect::<Vec<_>>(),
        "server_time": db::now_unix_ms(),
    })))
}

#[derive(Deserialize)]
struct UpsertPhraseReq {
    code: String,
    text: String,
    #[serde(default = "default_phrase_weight")]
    weight: i64,
    #[serde(default)]
    old_code: Option<String>,
    #[serde(default)]
    old_text: Option<String>,
}

fn default_phrase_weight() -> i64 {
    100
}

/// POST /api/account/phrases —— 控制台新增或编辑一条自定义短语。
async fn upsert_account_phrase(
    State(state): State<AppState>,
    Extension(acc): Extension<db::Account>,
    Json(req): Json<UpsertPhraseReq>,
) -> Result<Json<Value>, ApiError> {
    let (code, text, weight) = normalize_phrase_fields(&req.code, &req.text, req.weight)?;
    let old_owned = match (req.old_code, req.old_text) {
        (Some(oc), Some(ot)) if !oc.trim().is_empty() && !ot.trim().is_empty() => {
            Some((oc.trim().to_ascii_lowercase(), ot.trim().to_string()))
        }
        _ => None,
    };
    let conn = lock_db(&state);
    if old_owned.is_none() {
        let active_count = db::count_account_phrases(&conn, acc.id)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        if active_count as usize >= db::MAX_PHRASES_PER_ACCOUNT {
            return Err(err(
                StatusCode::BAD_REQUEST,
                format!("自定义短语数量已达上限（最多 {} 条）", db::MAX_PHRASES_PER_ACCOUNT),
            ));
        }
    }
    let old_ref = old_owned.as_ref().map(|(c, t)| (c.as_str(), t.as_str()));
    let item = db::upsert_account_phrase(&conn, acc.id, &code, &text, weight, old_ref)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    drop(conn);
    state.notify_aux_changed(acc.id);
    Ok(Json(json!({
        "ok": true,
        "item": phrase_json(&item),
        "server_time": db::now_unix_ms(),
    })))
}

#[derive(Deserialize)]
struct DeletePhraseReq {
    code: String,
    text: String,
}

/// DELETE /api/account/phrases —— 控制台软删除一条自定义短语（写墓碑）。
async fn delete_account_phrase(
    State(state): State<AppState>,
    Extension(acc): Extension<db::Account>,
    Json(req): Json<DeletePhraseReq>,
) -> Result<Json<Value>, ApiError> {
    let code = req.code.trim().to_ascii_lowercase();
    let text = req.text.trim().to_string();
    if code.is_empty() || text.is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "编码和内容不能为空"));
    }
    let deleted = {
        let conn = lock_db(&state);
        db::delete_account_phrase(&conn, acc.id, &code, &text)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    };
    if deleted {
        state.notify_aux_changed(acc.id);
    }
    Ok(Json(json!({
        "ok": true,
        "deleted": deleted,
        "server_time": db::now_unix_ms(),
    })))
}

#[derive(Deserialize)]
struct SyncPhraseItemReq {
    code: String,
    text: String,
    #[serde(default = "default_phrase_weight")]
    weight: i64,
    #[serde(default)]
    updated_at: i64,
    #[serde(default)]
    deleted: bool,
}

#[derive(Deserialize)]
struct SyncPhrasesReq {
    #[serde(default)]
    items: Vec<SyncPhraseItemReq>,
}

/// POST /api/account/phrases/sync —— 客户端批量 LWW 双向同步自定义短语。
async fn sync_account_phrases(
    State(state): State<AppState>,
    Extension(acc): Extension<db::Account>,
    Json(req): Json<SyncPhrasesReq>,
) -> Result<Json<Value>, ApiError> {
    if req.items.len() > db::MAX_PHRASES_PER_ACCOUNT * 2 {
        return Err(err(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("单次同步短语条数超出上限（最多 {} 条）", db::MAX_PHRASES_PER_ACCOUNT * 2),
        ));
    }
    let now = db::now_unix_ms();
    let mut incoming = Vec::with_capacity(req.items.len());
    for raw in req.items {
        let (code, text, weight) = normalize_phrase_fields(&raw.code, &raw.text, raw.weight)?;
        let updated_at = if raw.updated_at > 0 { raw.updated_at } else { now };
        incoming.push(db::AccountPhrase {
            code,
            text,
            weight,
            updated_at,
            deleted: raw.deleted,
        });
    }
    let merged = {
        let conn = lock_db(&state);
        db::sync_account_phrases(&conn, acc.id, &incoming)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    };
    let revs = state.account_revs(acc.id);
    Ok(Json(json!({
        "items": merged.iter().map(phrase_json).collect::<Vec<_>>(),
        "server_time": db::now_unix_ms(),
        "aux_rev": revs.aux_rev,
    })))
}

// ---- 跨设备个人信息补全（每账号一份，支持 E2EE v1 密文与明文 JSON） ----

/// GET /api/account/personal —— 获取云端个人信息配置。
async fn get_account_personal(
    State(state): State<AppState>,
    Extension(acc): Extension<db::Account>,
) -> Result<Json<Value>, ApiError> {
    let conn = lock_db(&state);
    match db::get_account_personal(&conn, acc.id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    {
        Some(doc) => Ok(Json(json!({
            "exists": true,
            "payload": doc.payload,
            "encrypted": doc.encrypted,
            "updated_at": doc.updated_at,
        }))),
        None => Ok(Json(json!({
            "exists": false,
            "payload": "",
            "encrypted": false,
            "updated_at": 0,
        }))),
    }
}

#[derive(Deserialize)]
struct PutPersonalReq {
    payload: String,
    #[serde(default)]
    encrypted: bool,
    #[serde(default)]
    updated_at: i64,
}

/// PUT /api/account/personal —— 保存云端个人信息配置（客户端合并后上传或 Web 控制台保存）。
async fn put_account_personal(
    State(state): State<AppState>,
    Extension(acc): Extension<db::Account>,
    Json(req): Json<PutPersonalReq>,
) -> Result<Json<Value>, ApiError> {
    if req.payload.is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "个人信息内容为空"));
    }
    if req.payload.len() > PERSONAL_MAX_BYTES {
        return Err(err(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("个人信息数据超出上限（最大 {} KB）", PERSONAL_MAX_BYTES / 1024),
        ));
    }
    if req.encrypted {
        if !req.payload.starts_with("e2ee:v1:") {
            return Err(err(StatusCode::BAD_REQUEST, "加密内容必须使用 e2ee:v1: 格式"));
        }
    } else if serde_json::from_str::<Value>(&req.payload).is_err() {
        return Err(err(StatusCode::BAD_REQUEST, "明文个人信息内容不是合法 JSON"));
    }
    let updated_at = {
        let conn = lock_db(&state);
        db::put_account_personal(&conn, acc.id, &req.payload, req.encrypted, req.updated_at)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    };
    let rev = state.notify_aux_changed(acc.id);
    Ok(Json(json!({
        "ok": true,
        "encrypted": req.encrypted,
        "updated_at": updated_at,
        "aux_rev": rev,
    })))
}

/// GET /api/account/me —— 当前登录账号与角色。后台页面据此决定展示哪些功能：
/// 普通账号只有「我的设备 / 改密码」，root 额外有「用户 / 同步记录 / 全站统计」。
async fn account_me(Extension(acc): Extension<db::Account>) -> Json<Value> {
    Json(json!({
        "username": acc.username,
        "is_root": acc.is_root,
    }))
}

#[derive(Deserialize)]
struct DeviceReq {
    installation_id: String,
    display_name: String,
    platform: String,
}

async fn list_devices(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let acc = authed(&state, &headers)?;
    let conn = lock_db(&state);
    let devices = db::list_devices(&conn, acc.id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let stats = db::snapshot_stats(&conn, acc.id).unwrap_or_default();
    let profs = db::profile_stats_map(&conn, Some(acc.id)).unwrap_or_default();
    let clips = db::clipboard_counts_by_device(&conn, Some(acc.id)).unwrap_or_default();
    Ok(Json(json!({
        "devices": devices.iter().map(|d| {
            let s = stats.iter().find(|s| s.installation_id == d.installation_id);
            let prof = profs.get(&(d.account_id, d.installation_id.clone()));
            let clip_cnt = clips.get(&(d.account_id, d.installation_id.clone())).copied().unwrap_or(0);
            json!({
                "installation_id": d.installation_id,
                "display_name": d.display_name,
                "platform": d.platform,
                "last_seen_at": d.last_seen_at,
                "last_sync_at": d.last_sync_at,
                // 自己名下已被断开的设备：界面据此提示「需要重新登录」
                "revoked_at": d.revoked_at,
                "file_count": s.map(|s| s.file_count).unwrap_or(0),
                "total_size": s.map(|s| s.total_size).unwrap_or(0),
                "has_profile": prof.is_some(),
                "profile_item_count": prof.map(|p| p.item_count).unwrap_or(0),
                "profile_size": prof.map(|p| p.size).unwrap_or(0),
                "profile_updated_at": prof.map(|p| p.updated_at),
                "clipboard_count": clip_cnt,
            })
        }).collect::<Vec<_>>(),
    })))
}

async fn register_device(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<DeviceReq>,
) -> Result<Json<Value>, ApiError> {
    let acc = authed(&state, &headers)?;
    if !valid_installation_id(&req.installation_id) {
        return Err(err(StatusCode::BAD_REQUEST, "installation_id 含非法字符或超长"));
    }
    if req.installation_id == SHARED_USERDB_SLOT {
        return Err(err(StatusCode::BAD_REQUEST, "_shared 为账号共享词库保留标识"));
    }
    let display = if req.display_name.is_empty() {
        req.installation_id.clone()
    } else {
        req.display_name.chars().take(64).collect()
    };
    let platform = req.platform.chars().take(16).collect::<String>();
    let conn = lock_db(&state);
    // 被断开的设备不能靠「自动注册」把自己绑回来：这里只读标记、不清它。
    // 解除只能通过 `/api/auth/login`（有人在这台机器上重新输口令）。
    if db::is_device_revoked(&conn, acc.id, &req.installation_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    {
        return Err(err_device_revoked());
    }
    db::upsert_device(&conn, acc.id, &req.installation_id, &display, &platform)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({ "ok": true })))
}

/// DELETE /api/devices/{installation_id} —— 本账号设备自行下线。
///
/// 与后台「解绑」同一语义：删快照与该设备令牌、写 `revoked_at` 留墓碑；
/// `?purge=1` 连设备行一起删（下次同步作为新设备注册）。不删行的原因同
/// `admin_unbind_device` —— 删了行，这台设备下一轮 `POST /api/devices` 会当场
/// 注册回来，「解绑」等于没做。
async fn unbind_device(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(installation_id): Path<String>,
    Query(q): Query<UnbindQuery>,
) -> Result<Json<Value>, ApiError> {
    let acc = authed(&state, &headers)?;
    if !valid_installation_id(&installation_id) {
        return Err(err(StatusCode::BAD_REQUEST, "installation_id 非法"));
    }
    let conn = lock_db(&state);
    let Some(device) = db::find_device(&conn, acc.id, &installation_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    else {
        return Err(err(StatusCode::NOT_FOUND, "设备不存在"));
    };
    db::delete_snapshots_of(&conn, acc.id, &installation_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let dir = db::device_dir(&state.data_dir, acc.id, &installation_id);
    let _ = std::fs::remove_dir_all(dir);
    // 令牌跟着设备作废（后台会话令牌不绑定设备，不受影响）
    db::delete_tokens_for_device(&conn, acc.id, &installation_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let purged = q.purge();
    if purged {
        // 连设备行一起删：下次同步会作为新设备重新注册。配置备份也一并删掉 ——
        // 这是「彻底移除记录」，不是「断开」（断开/解绑都保留备份，重装还能找回）
        db::delete_device(&conn, device.id)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        db::delete_profile(&conn, acc.id, &installation_id)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    } else {
        db::revoke_device(&conn, acc.id, &installation_id)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    }
    Ok(Json(json!({ "ok": true, "purged": purged })))
}

/// POST /api/devices/{installation_id}/revoke —— 自己把某台设备踢下线（保留槽位）。
///
/// 后台 root 的 revoke 能作用于任意账号；这一个限定在本账号，是普通账号管理
/// 自己设备用的。效果同断开：删该设备的同步令牌，它下一次请求就 401。
async fn revoke_own_device(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(installation_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let acc = authed(&state, &headers)?;
    if !valid_installation_id(&installation_id) {
        return Err(err(StatusCode::BAD_REQUEST, "installation_id 非法"));
    }
    let conn = lock_db(&state);
    if db::find_device(&conn, acc.id, &installation_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .is_none()
    {
        return Err(err(StatusCode::NOT_FOUND, "设备不存在"));
    }
    let changed = db::revoke_device(&conn, acc.id, &installation_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    db::delete_tokens_for_device(&conn, acc.id, &installation_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({ "ok": true, "already_revoked": !changed })))
}

// ---- 账号级全端共享词库（统一 LWW 合并 + 中文名 + 多格式导入 + 兼容旧客户端 `/api/sync/*` 协议） ----

struct SharedUserdbSave {
    sha256: String,
    size: i64,
    tick: Option<i64>,
    entry_count: i64,
    updated_at: i64,
    display_name: String,
    kind: String,
    changed: bool,
}

fn sanitize_userdb_display_name(raw: Option<&str>) -> Result<Option<String>, ApiError> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if s.chars().count() > 64 {
        return Err(err(StatusCode::BAD_REQUEST, "词库中文名过长（上限 64 字符）"));
    }
    if s.chars().any(char::is_control) {
        return Err(err(StatusCode::BAD_REQUEST, "词库中文名不能包含控制字符"));
    }
    Ok(Some(s.to_string()))
}

fn percent_decode_utf8(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn extract_display_name_hint(
    headers: &HeaderMap,
    query_name: Option<&str>,
) -> Option<String> {
    let from_query = query_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let candidate = from_query.or_else(|| {
        headers
            .get("x-heng-display-name")
            .and_then(|v| v.to_str().ok())
            .map(percent_decode_utf8)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    })?;
    if candidate.chars().any(char::is_control) {
        return None;
    }
    Some(candidate.chars().take(64).collect())
}

#[allow(clippy::too_many_arguments)]
fn merge_and_save_shared_userdb(
    conn: &Connection,
    data_dir: &std::path::Path,
    account_id: i64,
    file_name: &str,
    incoming_bytes: &[u8],
    display_name_hint: Option<&str>,
    force_custom_name: bool,
    kind: Option<&str>,
    replace_existing: bool,
) -> Result<SharedUserdbSave, ApiError> {
    let path = db::shared_userdb_path(data_dir, account_id, file_name);
    let existing_bytes = if replace_existing {
        None
    } else {
        std::fs::read(&path).ok()
    };
    let merged = crate::merge::merge_userdb_bytes(existing_bytes.as_deref(), incoming_bytes, file_name);
    let sha256 = auth_sha256(&merged.bytes);
    let size = merged.bytes.len() as i64;
    let entry_count = merged.entry_count as i64;

    if !replace_existing && existing_bytes.is_some() {
        if let Ok(Some(row)) = db::get_account_userdb(conn, account_id, file_name) {
            if row.sha256 == sha256 {
                // 内容未变，但若客户端首次上报了中文名且尚未自定义，顺手补齐中文名
                let should_update_name = display_name_hint
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .is_some_and(|h| !row.display_name_custom && row.display_name != h);
                if should_update_name || force_custom_name {
                    let _ = db::upsert_account_userdb(
                        conn,
                        account_id,
                        file_name,
                        row.size,
                        &row.sha256,
                        row.tick,
                        row.entry_count,
                        display_name_hint,
                        force_custom_name,
                        kind,
                    );
                }
                let fresh = db::get_account_userdb(conn, account_id, file_name)
                    .ok()
                    .flatten()
                    .unwrap_or(row);
                return Ok(SharedUserdbSave {
                    sha256,
                    size: fresh.size,
                    tick: fresh.tick,
                    entry_count: fresh.entry_count,
                    updated_at: fresh.updated_at,
                    display_name: fresh.display_name,
                    kind: fresh.kind,
                    changed: false,
                });
            }
        }
    }

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, format!("创建共享词库目录失败: {e}")))?;
    }
    let tmp = path.with_file_name(format!("{file_name}.uploading"));
    std::fs::write(&tmp, &merged.bytes)
        .and_then(|_| std::fs::rename(&tmp, &path))
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, format!("写入共享词库失败: {e}")))?;
    let updated_at = db::upsert_account_userdb(
        conn,
        account_id,
        file_name,
        size,
        &sha256,
        merged.tick,
        entry_count,
        display_name_hint,
        force_custom_name,
        kind,
    )
    .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let fresh = db::get_account_userdb(conn, account_id, file_name)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok(SharedUserdbSave {
        sha256,
        size,
        tick: merged.tick,
        entry_count,
        updated_at,
        display_name: fresh
            .as_ref()
            .map(|u| u.display_name.clone())
            .unwrap_or_else(|| db::default_userdb_display_name(file_name)),
        kind: fresh
            .as_ref()
            .map(|u| u.kind.clone())
            .unwrap_or_else(|| kind.unwrap_or("user").to_string()),
        changed: true,
    })
}

fn account_userdb_json(u: &db::AccountUserdb) -> Value {
    json!({
        "name": u.file_name,
        "display_name": u.display_name,
        "display_name_custom": u.display_name_custom,
        "kind": u.kind,
        "size": u.size,
        "sha256": u.sha256,
        "tick": u.tick,
        "entry_count": u.entry_count,
        "updated_at": u.updated_at,
    })
}

/// GET /api/account/userdb —— 查看当前账号的全端共享词库列表与统计。
async fn list_account_userdb(
    State(state): State<AppState>,
    Extension(acc): Extension<db::Account>,
) -> Result<Json<Value>, ApiError> {
    let files = {
        let conn = lock_db(&state);
        db::list_account_userdbs(&conn, acc.id)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    };
    let revs = state.account_revs(acc.id);
    let total_size: i64 = files.iter().map(|f| f.size).sum();
    let total_entries: i64 = files.iter().map(|f| f.entry_count).sum();
    let last_updated_at = files.iter().map(|f| f.updated_at).max();
    Ok(Json(json!({
        "files": files.iter().map(account_userdb_json).collect::<Vec<_>>(),
        "total_files": files.len(),
        "total_size": total_size,
        "total_entries": total_entries,
        "last_updated_at": last_updated_at,
        "userdb_rev": revs.userdb_rev,
    })))
}

#[derive(Deserialize)]
struct DownloadUserdbQuery {
    #[serde(default)]
    download: Option<String>,
}

/// GET /api/account/userdb/{name} —— 下载当前账号的共享词库文件。
async fn download_account_userdb(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<DownloadUserdbQuery>,
) -> Result<Response, ApiError> {
    let acc = authed(&state, &headers)?;
    if !valid_snapshot_name(&name) {
        return Err(err(StatusCode::BAD_REQUEST, "词库文件名非法"));
    }
    let path = db::shared_userdb_path(&state.data_dir, acc.id, &name);
    let bytes = std::fs::read(&path).map_err(|_| err(StatusCode::NOT_FOUND, "共享词库不存在"))?;
    let as_attachment = matches!(q.download.as_deref(), Some("1") | Some("true"));
    if as_attachment {
        Ok((
            [
                (header::CONTENT_TYPE, "text/plain; charset=utf-8".to_string()),
                (
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"{name}\""),
                ),
            ],
            bytes,
        )
            .into_response())
    } else {
        Ok(([(header::CONTENT_TYPE, "application/octet-stream")], bytes).into_response())
    }
}

#[derive(Deserialize)]
struct UploadUserdbQuery {
    #[serde(default)]
    installation_id: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
}

/// PUT /api/account/userdb/{name} —— 将客户端本地词库 LWW 合并进账号全端共享词库。
async fn upload_account_userdb(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<UploadUserdbQuery>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let acc = authed(&state, &headers)?;
    if !valid_snapshot_name(&name) {
        return Err(err(StatusCode::BAD_REQUEST, "词库文件名非法"));
    }
    if body.is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "词库内容为空"));
    }
    let name_hint = extract_display_name_hint(&headers, q.display_name.as_deref());
    let saved = {
        let conn = lock_db(&state);
        if let Some(inst) = q.installation_id.as_deref().filter(|s| !s.is_empty()) {
            if !valid_installation_id(inst) || inst == SHARED_USERDB_SLOT {
                return Err(err(StatusCode::BAD_REQUEST, "installation_id 非法"));
            }
            if db::find_device(&conn, acc.id, inst)
                .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
                .is_none()
            {
                return Err(err(StatusCode::NOT_FOUND, "设备未注册，请先 POST /api/devices"));
            }
            if db::is_device_revoked(&conn, acc.id, inst)
                .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            {
                return Err(err_device_revoked());
            }
        }
        let saved = merge_and_save_shared_userdb(
            &conn,
            &state.data_dir,
            acc.id,
            &name,
            &body,
            name_hint.as_deref(),
            false,
            None,
            false,
        )?;
        if let Some(inst) = q.installation_id.as_deref().filter(|s| !s.is_empty()) {
            let _ = db::touch_device_synced(&conn, acc.id, inst);
        }
        saved
    };
    let rev = if saved.changed {
        state.notify_userdb_changed(acc.id)
    } else {
        state.account_revs(acc.id).userdb_rev
    };
    Ok(Json(json!({
        "sha256": saved.sha256,
        "size": saved.size,
        "tick": saved.tick,
        "entry_count": saved.entry_count,
        "updated_at": saved.updated_at,
        "display_name": saved.display_name,
        "kind": saved.kind,
        "changed": saved.changed,
        "userdb_rev": rev,
        "shared": true,
    })))
}

#[derive(Deserialize)]
struct RenameUserdbReq {
    display_name: String,
}

/// POST /api/account/userdb/{name}/rename —— 服务端修改共享词库的中文显示名（置自定义锁定，不再被设备覆盖）。
async fn rename_account_userdb(
    State(state): State<AppState>,
    Extension(acc): Extension<db::Account>,
    Path(name): Path<String>,
    Json(req): Json<RenameUserdbReq>,
) -> Result<Json<Value>, ApiError> {
    if !valid_snapshot_name(&name) {
        return Err(err(StatusCode::BAD_REQUEST, "词库文件名非法"));
    }
    let clean = sanitize_userdb_display_name(Some(&req.display_name))?.unwrap_or_default();
    let updated = {
        let conn = lock_db(&state);
        db::rename_account_userdb(&conn, acc.id, &name, &clean)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .ok_or_else(|| err(StatusCode::NOT_FOUND, "词库不存在"))?
    };
    Ok(Json(json!({
        "ok": true,
        "file": account_userdb_json(&updated),
    })))
}

/// DELETE /api/account/userdb/{name} —— 删除一份账号共享词库（并即时通知在线设备移除只读叠加层）。
async fn delete_account_userdb(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let acc = authed(&state, &headers)?;
    if !valid_snapshot_name(&name) {
        return Err(err(StatusCode::BAD_REQUEST, "词库文件名非法"));
    }
    let existed = {
        let conn = lock_db(&state);
        let existed = db::delete_account_userdb(&conn, acc.id, &name)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let path = db::shared_userdb_path(&state.data_dir, acc.id, &name);
        let _ = std::fs::remove_file(path);
        existed
    };
    if !existed {
        return Err(err(StatusCode::NOT_FOUND, "词库不存在"));
    }
    let rev = state.notify_userdb_changed(acc.id);
    Ok(Json(json!({
        "ok": true,
        "deleted": name,
        "userdb_rev": rev,
    })))
}

#[derive(Deserialize)]
struct ImportUserdbQuery {
    /// 原始文件名（用于识别 .scel / .qcel / .dict.yaml / .userdb.txt 格式与生成默认名）
    #[serde(default)]
    filename: Option<String>,
    /// 用户指定的中文显示名（留空则自动读取细胞词库内置中文名或文件名）
    #[serde(default)]
    display_name: Option<String>,
    /// `"new"`（路线 A 默认：导入为独立只读词库包）或 `"merge"`（并入指定已有词库）
    #[serde(default)]
    mode: Option<String>,
    /// `mode = "merge"` 时的目标词库文件名（如 `rime_ice.userdb.txt`）
    #[serde(default)]
    target: Option<String>,
}

/// POST /api/account/userdb/import —— 服务端导入词库（支持 `.scel`/`.qcel`/`.dict.yaml`/`.userdb.txt`），
/// 落盘后立刻通过长轮询广播 `UserdbChanged` 通知所有在线设备即时拉取生效。
async fn import_account_userdb(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ImportUserdbQuery>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let acc = authed(&state, &headers)?;
    if body.is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "上传的词库文件为空"));
    }
    let mode = q.mode.as_deref().unwrap_or("new").trim();
    if mode != "new" && mode != "merge" {
        return Err(err(StatusCode::BAD_REQUEST, "mode 必须为 new 或 merge"));
    }
    let custom_display = sanitize_userdb_display_name(q.display_name.as_deref())?;
    let orig_name = q
        .filename
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("imported.dict.yaml");

    let now_tick = db::now_unix().max(1) as u64;
    let imported = crate::merge::import_dictionary_bytes(
        &body,
        orig_name,
        now_tick,
        crate::merge::MAX_IMPORT_ENTRIES,
    )
    .map_err(|e| err(StatusCode::BAD_REQUEST, e))?;

    let (target_file, final_display, force_custom, kind, replace_existing) = if mode == "merge" {
        let target = q
            .target
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("rime_ice.userdb.txt")
            .to_string();
        if !valid_snapshot_name(&target) {
            return Err(err(StatusCode::BAD_REQUEST, "目标词库文件名非法"));
        }
        (
            target,
            custom_display.clone(),
            custom_display.is_some(),
            None,
            false,
        )
    } else {
        let display = custom_display
            .clone()
            .unwrap_or_else(|| imported.suggested_display_name.clone());
        let file = imported.suggested_file_name.clone();
        if !valid_snapshot_name(&file) {
            return Err(err(StatusCode::BAD_REQUEST, "生成的词库文件名非法"));
        }
        (file, Some(display), true, Some("imported"), true)
    };

    let saved = {
        let conn = lock_db(&state);
        let exists = db::get_account_userdb(&conn, acc.id, &target_file)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .is_some();
        if !exists {
            let cnt = db::count_account_userdbs(&conn, acc.id)
                .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            if cnt >= MAX_USERDBS_PER_ACCOUNT {
                return Err(err(
                    StatusCode::BAD_REQUEST,
                    format!("单账号共享词库数量已达上限（最多 {MAX_USERDBS_PER_ACCOUNT} 份），请先删除不用的导入词库"),
                ));
            }
        }
        merge_and_save_shared_userdb(
            &conn,
            &state.data_dir,
            acc.id,
            &target_file,
            &imported.userdb_bytes,
            final_display.as_deref(),
            force_custom,
            kind,
            replace_existing,
        )?
    };

    let rev = state.notify_userdb_changed(acc.id);
    Ok(Json(json!({
        "ok": true,
        "mode": mode,
        "format": imported.format,
        "imported_entries": imported.entry_count,
        "file": {
            "name": target_file,
            "display_name": saved.display_name,
            "kind": saved.kind,
            "size": saved.size,
            "sha256": saved.sha256,
            "tick": saved.tick,
            "entry_count": saved.entry_count,
            "updated_at": saved.updated_at,
        },
        "userdb_rev": rev,
    })))
}

/// GET /api/admin/userdb —— root 查看全站各账号共享词库汇总。
async fn admin_list_userdb(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let conn = lock_db(&state);
    let accounts = db::list_accounts(&conn)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let all = db::list_all_account_userdbs(&conn)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let mut by_acc: HashMap<i64, Vec<&db::AccountUserdb>> = HashMap::new();
    for item in &all {
        by_acc.entry(item.account_id).or_default().push(item);
    }
    let out: Vec<Value> = accounts
        .iter()
        .map(|a| {
            let list = by_acc.get(&a.id).cloned().unwrap_or_default();
            let total_size: i64 = list.iter().map(|f| f.size).sum();
            let total_entries: i64 = list.iter().map(|f| f.entry_count).sum();
            let last_updated_at = list.iter().map(|f| f.updated_at).max();
            json!({
                "account": a.username,
                "is_root": a.is_root,
                "file_count": list.len(),
                "total_size": total_size,
                "total_entries": total_entries,
                "last_updated_at": last_updated_at,
                "files": list.iter().map(|f| account_userdb_json(f)).collect::<Vec<_>>(),
            })
        })
        .collect();
    Ok(Json(json!({ "accounts": out })))
}

/// 词库清单（账号级全端共享模型）：
/// - 统一返回虚拟 `_shared` 槽位承载本账号的共享词库（老客户端天然把 `_shared` 当远端拉取合并）；
/// - 同时附带 `shared_files` 数组与已注册设备元数据。
async fn manifest(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let acc = authed(&state, &headers)?;
    let (shared, out) = {
        let conn = lock_db(&state);
        let shared = db::list_account_userdbs(&conn, acc.id)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let devices = db::list_devices(&conn, acc.id)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

        let mut out = Vec::with_capacity(devices.len() + 1);
        if !shared.is_empty() {
            let last_updated = shared.iter().map(|s| s.updated_at).max();
            out.push(json!({
                "installation_id": SHARED_USERDB_SLOT,
                "display_name": "账号共享词库",
                "platform": "shared",
                "last_sync_at": last_updated,
                "files": shared.iter().map(account_userdb_json).collect::<Vec<_>>(),
            }));
        }
        for d in &devices {
            let snaps = db::list_snapshots(&conn, acc.id, &d.installation_id)
                .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            out.push(json!({
                "installation_id": d.installation_id,
                "display_name": d.display_name,
                "platform": d.platform,
                "last_sync_at": d.last_sync_at,
                "files": snaps.iter().map(|s| json!({
                    "name": s.file_name,
                    "size": s.size,
                    "sha256": s.sha256,
                    "tick": s.tick,
                })).collect::<Vec<_>>(),
            }));
        }
        (shared, out)
    };
    let revs = state.account_revs(acc.id);
    Ok(Json(json!({
        "shared_files": shared.iter().map(account_userdb_json).collect::<Vec<_>>(),
        "devices": out,
        "userdb_rev": revs.userdb_rev,
        "aux_rev": revs.aux_rev,
    })))
}

async fn download_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((installation_id, name)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let acc = authed(&state, &headers)?;
    if !valid_installation_id(&installation_id) || !valid_snapshot_name(&name) {
        return Err(err(StatusCode::BAD_REQUEST, "路径参数非法"));
    }
    if installation_id == SHARED_USERDB_SLOT {
        let path = db::shared_userdb_path(&state.data_dir, acc.id, &name);
        let bytes = std::fs::read(&path).map_err(|_| err(StatusCode::NOT_FOUND, "共享词库不存在"))?;
        return Ok(([(header::CONTENT_TYPE, "application/octet-stream")], bytes).into_response());
    }
    // 只允许下载本账号设备的快照（未迁移则读旧路径，否则回退读取账号共享词库）
    let conn = lock_db(&state);
    let exists = db::find_device(&conn, acc.id, &installation_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .is_some();
    if !exists {
        return Err(err(StatusCode::NOT_FOUND, "设备不存在"));
    }
    let legacy_path = db::snapshot_path(&state.data_dir, acc.id, &installation_id, &name);
    let bytes = if let Ok(b) = std::fs::read(&legacy_path) {
        b
    } else {
        let shared_path = db::shared_userdb_path(&state.data_dir, acc.id, &name);
        std::fs::read(&shared_path).map_err(|_| err(StatusCode::NOT_FOUND, "快照不存在"))?
    };
    Ok(([(header::CONTENT_TYPE, "application/octet-stream")], bytes).into_response())
}

#[derive(Deserialize)]
struct UploadSyncFileQuery {
    #[serde(default)]
    display_name: Option<String>,
}

/// 兼容旧客户端的上传路径：校验设备归属与断开状态后，直接词条级 LWW 合并进账号全端共享词库
/// （不再按设备重复存 N 份），并刷新上传设备的 `last_sync_at`。
async fn upload_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((installation_id, name)): Path<(String, String)>,
    Query(q): Query<UploadSyncFileQuery>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let acc = authed(&state, &headers)?;
    if !valid_installation_id(&installation_id)
        || installation_id == SHARED_USERDB_SLOT
        || !valid_snapshot_name(&name)
    {
        return Err(err(StatusCode::BAD_REQUEST, "路径参数非法"));
    }
    if body.is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "快照内容为空"));
    }
    let name_hint = extract_display_name_hint(&headers, q.display_name.as_deref());
    let saved = {
        let conn = lock_db(&state);
        if db::find_device(&conn, acc.id, &installation_id)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .is_none()
        {
            return Err(err(StatusCode::NOT_FOUND, "设备未注册，请先 POST /api/devices"));
        }
        if db::is_device_revoked(&conn, acc.id, &installation_id)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        {
            return Err(err_device_revoked());
        }
        let saved = merge_and_save_shared_userdb(
            &conn,
            &state.data_dir,
            acc.id,
            &name,
            &body,
            name_hint.as_deref(),
            false,
            None,
            false,
        )?;
        db::touch_device_synced(&conn, acc.id, &installation_id)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        saved
    };
    let rev = if saved.changed {
        state.notify_userdb_changed(acc.id)
    } else {
        state.account_revs(acc.id).userdb_rev
    };
    Ok(Json(json!({
        "sha256": saved.sha256,
        "size": saved.size,
        "tick": saved.tick,
        "entry_count": saved.entry_count,
        "display_name": saved.display_name,
        "kind": saved.kind,
        "userdb_rev": rev,
        "shared": true,
        "changed": saved.changed,
    })))
}

fn auth_sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

// ---- 跨设备剪贴板接口（E2EE 密文透明中转） ----

fn default_clip_kind() -> String {
    "text".to_string()
}

#[derive(Deserialize)]
struct ClipboardPushReq {
    installation_id: String,
    #[serde(default)]
    device_name: String,
    #[serde(default)]
    platform: String,
    #[serde(default = "default_clip_kind")]
    kind: String,
    content: String,
    content_hash: String,
}

fn clipboard_item_json(item: &db::ClipboardItem) -> Value {
    json!({
        "id": item.id,
        "installation_id": item.installation_id,
        "device_name": item.device_name,
        "platform": item.platform,
        "kind": item.kind,
        "content": item.content,
        "content_hash": item.content_hash,
        "pinned": item.pinned,
        "created_at": item.created_at,
        "expires_at": item.expires_at,
    })
}

async fn clipboard_push(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<ClipboardPushReq>,
) -> Result<Json<Value>, ApiError> {
    let acc = authed(&state, &headers)?;
    if !valid_installation_id(&req.installation_id) {
        return Err(err(StatusCode::BAD_REQUEST, "installation_id 含非法字符或超长"));
    }
    if req.kind != "text" {
        return Err(err(StatusCode::BAD_REQUEST, "目前仅支持纯文本剪贴板同步"));
    }
    if req.content.is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "剪贴板内容为空"));
    }
    if req.content.len() > MAX_CLIPBOARD_CONTENT_BYTES {
        return Err(err(StatusCode::PAYLOAD_TOO_LARGE, "剪贴板内容超出上限（最大 256 KB）"));
    }
    if req.content_hash.is_empty()
        || req.content_hash.len() > 128
        || !req.content_hash.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(err(StatusCode::BAD_REQUEST, "content_hash 格式非法"));
    }

    let device_name: String = if req.device_name.trim().is_empty() {
        req.installation_id.clone()
    } else {
        req.device_name.trim().chars().take(64).collect()
    };
    let platform: String = req.platform.trim().chars().take(16).collect();

    let (item, created_new) = {
        let conn = lock_db(&state);
        if req.installation_id != "web-admin" {
            if db::is_device_revoked(&conn, acc.id, &req.installation_id)
                .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            {
                return Err(err_device_revoked());
            }
            if let Ok(Some(dev)) = db::find_device(&conn, acc.id, &req.installation_id) {
                let _ = db::touch_device_seen(&conn, dev.id);
            }
        }
        db::insert_clipboard_item(
            &conn,
            acc.id,
            &req.installation_id,
            &device_name,
            &platform,
            &req.kind,
            &req.content,
            &req.content_hash,
            db::CLIPBOARD_DEFAULT_TTL_SECS,
        )
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    };

    if created_new {
        state.notify_clipboard(acc.id, Some(item.id), true);
    }
    Ok(Json(json!({
        "item": clipboard_item_json(&item),
        "deduped": !created_new,
    })))
}

#[derive(Deserialize)]
struct ClipboardListQuery {
    #[serde(default)]
    since_id: Option<i64>,
    #[serde(default)]
    limit: Option<usize>,
}

async fn clipboard_list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ClipboardListQuery>,
) -> Result<Json<Value>, ApiError> {
    let acc = authed(&state, &headers)?;
    let limit = q.limit.unwrap_or(50).clamp(1, 100);
    let (items, latest_id) = {
        let conn = lock_db(&state);
        let items = db::list_clipboard_items(&conn, acc.id, q.since_id, limit)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let latest = db::latest_clipboard_id(&conn, acc.id)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        (items, latest)
    };
    Ok(Json(json!({
        "items": items.iter().map(clipboard_item_json).collect::<Vec<_>>(),
        "latest_id": latest_id,
    })))
}

#[derive(Deserialize)]
struct ClipboardPollQuery {
    #[serde(default)]
    since_id: Option<i64>,
    #[serde(default)]
    timeout: Option<u64>,
    #[serde(default)]
    watch_mutations: Option<String>,
    /// 设为 `"0"` / `"false"` 时仅订阅词库/辅助数据变更（未开启剪贴板同步的设备复用同一长轮询）
    #[serde(default)]
    watch_clipboard: Option<String>,
    /// 传入客户端已知的共享词库版本号时，订阅服务端词库变更事件（毫秒级推送）
    #[serde(default)]
    userdb_rev: Option<u64>,
    /// 传入客户端已知的短语/个人信息版本号时，订阅服务端辅助数据变更事件
    #[serde(default)]
    aux_rev: Option<u64>,
}

impl ClipboardPollQuery {
    fn watch_mutations(&self) -> bool {
        matches!(self.watch_mutations.as_deref(), Some("1") | Some("true"))
    }
    fn watch_clipboard(&self) -> bool {
        match self.watch_clipboard.as_deref() {
            Some("0") | Some("false") => false,
            Some("1") | Some("true") => true,
            _ => self.since_id.map(|s| s >= 0).unwrap_or(self.userdb_rev.is_none() && self.aux_rev.is_none()),
        }
    }
}

/// 统一账号事件长轮询（`/api/clipboard/poll` 与 `/api/events/poll` 共用）：
/// - 先订阅 broadcast 再核对内存版本号（杜绝竞态漏唤醒）
/// - 空闲超时返回直接读内存版本号，**零 SQLite 锁、零数据库查询**
async fn clipboard_poll(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ClipboardPollQuery>,
) -> Result<Json<Value>, ApiError> {
    let acc = authed(&state, &headers)?;
    let instant = q.timeout == Some(0);
    let timeout_secs = q.timeout.unwrap_or(25).clamp(1, 30);
    let watch_clip = q.watch_clipboard();
    let watch_mutations = watch_clip && q.watch_mutations();
    let since_id = q.since_id.unwrap_or(0).max(0);
    let req_userdb_rev = q.userdb_rev;
    let req_aux_rev = q.aux_rev;

    // 关键顺序：先订阅 broadcast，再核对内存版本号，避免「刚查完就有新事件」导致漏唤醒
    let mut rx = state.event_tx.subscribe();

    let read_clip_delta = |state: &AppState| -> Result<(Vec<db::ClipboardItem>, i64), ApiError> {
        let conn = lock_db(state);
        let items = db::list_clipboard_items(&conn, acc.id, Some(since_id), 50)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let latest = db::latest_clipboard_id(&conn, acc.id)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok((items, latest))
    };

    let build_resp = |items: Vec<db::ClipboardItem>,
                      latest_id: i64,
                      mutated: bool,
                      revs: AccountRevs| {
        let userdb_changed = req_userdb_rev.is_some_and(|r| revs.userdb_rev > r);
        let aux_changed = req_aux_rev.is_some_and(|r| revs.aux_rev > r);
        let clip_changed = !items.is_empty() || mutated;
        Json(json!({
            "items": items.iter().map(clipboard_item_json).collect::<Vec<_>>(),
            "latest_id": latest_id,
            "changed": clip_changed,
            "mutated": mutated,
            "userdb_changed": userdb_changed,
            "userdb_rev": revs.userdb_rev,
            "aux_changed": aux_changed,
            "aux_rev": revs.aux_rev,
        }))
    };

    let check_now = |state: &AppState, mutated: bool| -> Result<Option<Json<Value>>, ApiError> {
        let revs = state.account_revs(acc.id);
        let userdb_hit = req_userdb_rev.is_some_and(|r| revs.userdb_rev > r);
        let aux_hit = req_aux_rev.is_some_and(|r| revs.aux_rev > r);
        let clip_maybe = watch_clip && revs.clip_latest_id > since_id;
        if clip_maybe {
            let (items, latest) = read_clip_delta(state)?;
            if !items.is_empty() || mutated || userdb_hit || aux_hit {
                return Ok(Some(build_resp(items, latest, mutated, revs)));
            }
        } else if mutated || userdb_hit || aux_hit {
            return Ok(Some(build_resp(Vec::new(), revs.clip_latest_id, mutated, revs)));
        }
        Ok(None)
    };

    if let Some(resp) = check_now(&state, false)? {
        return Ok(resp);
    }
    if instant {
        let revs = state.account_revs(acc.id);
        return Ok(build_resp(Vec::new(), revs.clip_latest_id, false, revs));
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => {
                // 空超时：纯内存返回，零 SQLite 锁与查询
                let revs = state.account_revs(acc.id);
                return Ok(build_resp(Vec::new(), revs.clip_latest_id, false, revs));
            }
            ev = rx.recv() => {
                match ev {
                    Ok(e) if e.account_id == acc.id => {
                        let is_mut = watch_mutations && e.kind == AccountEventKind::ClipboardMutate;
                        let relevant = match e.kind {
                            AccountEventKind::ClipboardPush => watch_clip,
                            AccountEventKind::ClipboardMutate => watch_mutations,
                            AccountEventKind::UserdbChanged => req_userdb_rev.is_some(),
                            AccountEventKind::AuxChanged => req_aux_rev.is_some(),
                        };
                        if relevant {
                            if let Some(resp) = check_now(&state, is_mut)? {
                                return Ok(resp);
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        if let Some(resp) = check_now(&state, watch_mutations)? {
                            return Ok(resp);
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        let revs = state.account_revs(acc.id);
                        return Ok(build_resp(Vec::new(), revs.clip_latest_id, false, revs));
                    }
                }
            }
        }
    }
}

#[derive(Deserialize)]
struct ClipboardPinReq {
    pinned: bool,
}

async fn clipboard_pin(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Json(req): Json<ClipboardPinReq>,
) -> Result<Json<Value>, ApiError> {
    let acc = authed(&state, &headers)?;
    let updated = {
        let conn = lock_db(&state);
        db::set_clipboard_pinned(&conn, acc.id, id, req.pinned, db::CLIPBOARD_DEFAULT_TTL_SECS)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    };
    if !updated {
        return Err(err(StatusCode::NOT_FOUND, "剪贴板记录不存在"));
    }
    state.notify_clipboard(acc.id, None, false);
    Ok(Json(json!({ "ok": true, "id": id, "pinned": req.pinned })))
}

async fn clipboard_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let acc = authed(&state, &headers)?;
    let removed = {
        let conn = lock_db(&state);
        db::delete_clipboard_item(&conn, acc.id, id)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    };
    if !removed {
        return Err(err(StatusCode::NOT_FOUND, "剪贴板记录不存在"));
    }
    state.notify_clipboard(acc.id, None, false);
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct ClipboardClearQuery {
    #[serde(default)]
    all: Option<String>,
}

async fn clipboard_clear(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ClipboardClearQuery>,
) -> Result<Json<Value>, ApiError> {
    let acc = authed(&state, &headers)?;
    let include_pinned = matches!(q.all.as_deref(), Some("1") | Some("true"));
    let deleted = {
        let conn = lock_db(&state);
        db::clear_clipboard_items(&conn, acc.id, include_pinned)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    };
    if deleted > 0 {
        state.notify_clipboard(acc.id, None, false);
    }
    Ok(Json(json!({ "ok": true, "deleted": deleted })))
}

// ---- 管理接口（数据面，令牌鉴权由 admin::admin_auth 中间件统一完成） ----

async fn admin_page() -> Response {
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        include_str!("admin.html"),
    )
        .into_response()
}

async fn admin_list_users(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let conn = lock_db(&state);
    let accounts = db::list_accounts(&conn)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let dev_counts = db::device_counts_by_account(&conn)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let out: Vec<Value> = accounts
        .iter()
        .map(|a| {
            json!({
                "id": a.id,
                "username": a.username,
                "created_at": a.created_at,
                "device_count": dev_counts.get(&a.id).copied().unwrap_or(0),
                // root 也在这张表里（单套账号），页面据此打标记并禁掉改名/删除按钮
                "is_root": a.is_root,
            })
        })
        .collect();
    Ok(Json(json!({ "users": out })))
}

#[derive(Deserialize)]
struct CreateUserReq {
    username: String,
    password: String,
}

async fn admin_create_user(
    State(state): State<AppState>,
    Json(req): Json<CreateUserReq>,
) -> Result<Json<Value>, ApiError> {
    if !valid_username(&req.username) {
        return Err(err(StatusCode::BAD_REQUEST, "用户名含非法字符或超长（≤32）"));
    }
    if req.password.len() > auth::MAX_PASSWORD_LEN {
        return Err(err(
            StatusCode::BAD_REQUEST,
            format!("密码过长（上限 {} 字节）", auth::MAX_PASSWORD_LEN),
        ));
    }
    if req.password.chars().count() < 4 {
        return Err(err(StatusCode::BAD_REQUEST, "密码至少 4 位"));
    }
    let hash = auth::hash_pass(&req.password);
    let conn = lock_db(&state);
    if db::find_account_by_name(&conn, &req.username)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .is_some()
    {
        return Err(err(StatusCode::CONFLICT, "用户名已存在"));
    }
    // 管理页新建的账号都是普通账号；root 只有初始化时创建，没有提权接口。
    let id = db::create_account(&conn, &req.username, &hash, false)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({ "id": id })))
}

#[derive(Deserialize)]
struct PasswdReq {
    password: String,
}

async fn admin_change_password(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Json(req): Json<PasswdReq>,
) -> Result<Json<Value>, ApiError> {
    if req.password.len() > auth::MAX_PASSWORD_LEN {
        return Err(err(
            StatusCode::BAD_REQUEST,
            format!("密码过长（上限 {} 字节）", auth::MAX_PASSWORD_LEN),
        ));
    }
    if req.password.chars().count() < 4 {
        return Err(err(StatusCode::BAD_REQUEST, "密码至少 4 位"));
    }
    let hash = auth::hash_pass(&req.password);
    let conn = lock_db(&state);
    let Some(acc) = db::find_account_by_name(&conn, &name)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    else {
        return Err(err(StatusCode::NOT_FOUND, "用户不存在"));
    };
    // root 口令只能走 /api/account/password（必须验旧口令）；这里放开就是一条
    // 绕过旧口令的旁路
    if acc.is_root {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "root 口令请用「修改我的密码」（须验旧口令）",
        ));
    }
    db::update_password(&conn, acc.id, &hash)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    // 改密即失效该用户全部既有令牌
    db::delete_tokens_of(&conn, acc.id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({ "ok": true })))
}

async fn admin_delete_user(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let conn = lock_db(&state);
    let Some(acc) = db::find_account_by_name(&conn, &name)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    else {
        return Err(err(StatusCode::NOT_FOUND, "用户不存在"));
    };
    // root 删掉 = 后台永久锁死（没有重建入口），直接拒
    if acc.is_root {
        return Err(err(StatusCode::BAD_REQUEST, "root 账号不能删除"));
    }
    // 先收磁盘文件，再删行
    let _ = std::fs::remove_dir_all(db::account_dir(&state.data_dir, acc.id));
    db::delete_account(&conn, acc.id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({ "ok": true })))
}

async fn admin_list_devices(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let conn = lock_db(&state);
    let accounts = db::list_accounts(&conn)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let name_of: HashMap<i64, String> =
        accounts.iter().map(|a| (a.id, a.username.clone())).collect();
    let devices = db::list_all_devices(&conn)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let snap_stats = db::all_snapshot_stats(&conn)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let profs = db::profile_stats_map(&conn, None).unwrap_or_default();
    let clips = db::clipboard_counts_by_device(&conn, None).unwrap_or_default();
    let out: Vec<Value> = devices
        .iter()
        .map(|d| {
            let (file_count, total_size) = snap_stats
                .get(&(d.account_id, d.installation_id.clone()))
                .copied()
                .unwrap_or((0, 0));
            let prof = profs.get(&(d.account_id, d.installation_id.clone()));
            let clip_cnt = clips.get(&(d.account_id, d.installation_id.clone())).copied().unwrap_or(0);
            json!({
                "account": name_of.get(&d.account_id).cloned().unwrap_or_default(),
                "installation_id": d.installation_id,
                "display_name": d.display_name,
                "platform": d.platform,
                "last_seen_at": d.last_seen_at,
                "last_sync_at": d.last_sync_at,
                // 非 null = 已断开（踢下线但槽位保留），客户端下次同步会收到 403
                "revoked_at": d.revoked_at,
                "file_count": file_count,
                "total_size": total_size,
                "has_profile": prof.is_some(),
                "profile_item_count": prof.map(|p| p.item_count).unwrap_or(0),
                "profile_size": prof.map(|p| p.size).unwrap_or(0),
                "profile_updated_at": prof.map(|p| p.updated_at),
                "clipboard_count": clip_cnt,
            })
        })
        .collect();
    Ok(Json(json!({ "devices": out })))
}

/// 按 `(account?, installation_id)` 精确定位目标设备。
/// 多账号共享同一台机器（相同 `installation_id`）且未指定 `account` 时返回 409，
/// 防止 root 误踢/误删另一个账号名下的设备。
fn resolve_admin_device(
    conn: &Connection,
    installation_id: &str,
    account: Option<&str>,
) -> Result<db::Device, ApiError> {
    if let Some(username) = account.map(str::trim).filter(|s| !s.is_empty()) {
        let Some(acc) = db::find_account_by_name(conn, username)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        else {
            return Err(err(StatusCode::NOT_FOUND, "账号不存在"));
        };
        return db::find_device(conn, acc.id, installation_id)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .ok_or_else(|| err(StatusCode::NOT_FOUND, "设备不存在"));
    }
    let mut matches = db::find_devices_by_installation_id(conn, installation_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    match matches.len() {
        0 => Err(err(StatusCode::NOT_FOUND, "设备不存在")),
        1 => Ok(matches.pop().unwrap()),
        _ => Err(err_tag(
            StatusCode::CONFLICT,
            "多个账号绑定了同一设备 ID，请指定 account 参数",
            "ambiguous_device",
        )),
    }
}

#[derive(Deserialize)]
struct AdminDeviceQuery {
    #[serde(default)]
    account: Option<String>,
}

/// POST /api/admin/devices/{installation_id}/revoke —— 断开一台设备。
///
/// 只打标记，不删槽位与快照：那台设备下一次同步（第一步就是注册设备）会拿到
/// `403 device_revoked`，客户端据此清掉本地令牌、退出登录；它在设置页里重新
/// 登录同一账号即恢复绑定（`/api/auth/login` 带 installation_id 会清标记）。
/// 想彻底清掉槽位与文件用 `DELETE /api/admin/devices/{id}`。
async fn admin_revoke_device(
    State(state): State<AppState>,
    Path(installation_id): Path<String>,
    Query(q): Query<AdminDeviceQuery>,
) -> Result<Json<Value>, ApiError> {
    if !valid_installation_id(&installation_id) {
        return Err(err(StatusCode::BAD_REQUEST, "installation_id 非法"));
    }
    let conn = lock_db(&state);
    let device = resolve_admin_device(&conn, &installation_id, q.account.as_deref())?;
    let changed = db::revoke_device(&conn, device.account_id, &installation_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    // 同步令牌跟着设备一起废掉：只打标记的话，那台机器仍能拿旧令牌读 manifest、
    // 下载其他设备的快照。后台会话令牌是另一枚（不绑定设备），不会被连坐。
    db::delete_tokens_for_device(&conn, device.account_id, &installation_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({ "ok": true, "already_revoked": !changed })))
}

#[derive(Deserialize)]
struct UnbindQuery {
    /// 连设备记录一起删掉（墓碑行不留）。不留行 = 那台设备下次同步会作为
    /// 新设备重新注册，只用于清理长期不用、确认不会再上线的记录。
    ///
    /// 收字符串而不是 `bool`：`?purge=1` 是常见写法，serde 的 bool 只认
    /// `true`/`false`，用 `1` 会整个查询串解析失败并回 400。
    #[serde(default)]
    purge: Option<String>,
    /// root 跨账号操作时用于精确定位设备归属账号（防多账号同机 `installation_id` 歧义）。
    #[serde(default)]
    account: Option<String>,
}

impl UnbindQuery {
    fn purge(&self) -> bool {
        matches!(self.purge.as_deref(), Some("1") | Some("true"))
    }
}

/// DELETE /api/admin/devices/{installation_id} —— 删掉这台设备的快照。
///
/// **默认不删设备行，只把它标成已断开**：删了行，那台设备下一轮同步就会
/// 作为新设备重新注册（`POST /api/devices` 建行成功），「断开」等于没做。
/// 保留行做墓碑，它的注册/上传继续 403，客户端才会真正退出登录。
/// `?purge=1` 才是连行一起删 —— 用于清理确认不会再上线的旧记录。
async fn admin_unbind_device(
    State(state): State<AppState>,
    Path(installation_id): Path<String>,
    Query(q): Query<UnbindQuery>,
) -> Result<Json<Value>, ApiError> {
    if !valid_installation_id(&installation_id) {
        return Err(err(StatusCode::BAD_REQUEST, "installation_id 非法"));
    }
    let conn = lock_db(&state);
    let device = resolve_admin_device(&conn, &installation_id, q.account.as_deref())?;
    db::delete_snapshots_of(&conn, device.account_id, &installation_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let dir = db::device_dir(&state.data_dir, device.account_id, &installation_id);
    let _ = std::fs::remove_dir_all(dir);
    // 解绑同样要把这台设备的令牌删掉，否则它仍能读其他设备的快照
    db::delete_tokens_for_device(&conn, device.account_id, &installation_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if q.purge() {
        db::delete_device(&conn, device.id)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        // 彻底移除记录时连配置备份一起删；普通解绑保留，方便重装后找回
        db::delete_profile(&conn, device.account_id, &installation_id)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    } else {
        db::revoke_device(&conn, device.account_id, &installation_id)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    }
    Ok(Json(json!({ "ok": true, "purged": q.purge() })))
}

// ---- 同账号设备数据融合（预览 + 执行） ----

#[derive(Deserialize)]
struct MergePreviewReq {
    #[serde(default)]
    account: Option<String>,
    source_id: String,
    target_id: String,
}

#[derive(Deserialize)]
struct MergeExecuteReq {
    #[serde(default)]
    account: Option<String>,
    source_id: String,
    target_id: String,
    #[serde(default)]
    profile_files: Vec<String>,
    #[serde(default)]
    merge_open_mode: bool,
    #[serde(default)]
    migrate_clipboard: bool,
    #[serde(default)]
    legacy_snapshot_files: Vec<String>,
    #[serde(default = "default_merge_source_action")]
    source_action: String,
}

fn default_merge_source_action() -> String {
    "purge".to_string()
}

fn resolve_same_account_merge_pair(
    conn: &Connection,
    fixed_account: Option<&db::Account>,
    account_param: Option<&str>,
    source_id: &str,
    target_id: &str,
) -> Result<(db::Account, db::Device, db::Device), ApiError> {
    if !valid_installation_id(source_id) || !valid_installation_id(target_id) {
        return Err(err(StatusCode::BAD_REQUEST, "设备 ID 格式非法"));
    }
    if source_id == SHARED_USERDB_SLOT || target_id == SHARED_USERDB_SLOT {
        return Err(err(StatusCode::BAD_REQUEST, "_shared 为账号共享词库保留标识，不能参与设备融合"));
    }
    if source_id == target_id {
        return Err(err(StatusCode::BAD_REQUEST, "源设备与目标设备不能相同"));
    }

    if let Some(acc) = fixed_account {
        let src = db::find_device(conn, acc.id, source_id)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .ok_or_else(|| err(StatusCode::NOT_FOUND, "源设备不存在"))?;
        let dst = db::find_device(conn, acc.id, target_id)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .ok_or_else(|| err(StatusCode::NOT_FOUND, "目标设备不存在"))?;
        return Ok((acc.clone(), src, dst));
    }

    // root 管理端路径：严格限定同一账号内的两台设备
    let src = resolve_admin_device(conn, source_id, account_param)?;
    let acc = db::find_account_by_id(conn, src.account_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "账号不存在"))?;
    if let Some(dst) = db::find_device(conn, acc.id, target_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    {
        return Ok((acc, src, dst));
    }
    // 目标在当前账号找不到时，检查是否属于其他账号以返回明确提示
    let other_matches = db::find_devices_by_installation_id(conn, target_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if !other_matches.is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "仅支持同一账号内的设备数据融合"));
    }
    Err(err(StatusCode::NOT_FOUND, "目标设备不存在"))
}

fn device_brief_json(d: &db::Device) -> Value {
    json!({
        "installation_id": d.installation_id,
        "display_name": d.display_name,
        "platform": d.platform,
        "last_seen_at": d.last_seen_at,
        "last_sync_at": d.last_sync_at,
        "revoked_at": d.revoked_at,
    })
}

fn build_merge_preview(
    conn: &Connection,
    data_dir: &std::path::Path,
    acc: &db::Account,
    src: &db::Device,
    dst: &db::Device,
) -> Result<Value, ApiError> {
    // 1. 设备配置备份（profile）逐文件明细
    let src_prof = db::get_profile(conn, acc.id, &src.installation_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let dst_prof = db::get_profile(conn, acc.id, &dst.installation_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let src_summary = src_prof
        .as_ref()
        .map(|(p, _)| crate::merge::inspect_profile_json(p))
        .unwrap_or_default();
    let dst_summary = dst_prof
        .as_ref()
        .map(|(p, _)| crate::merge::inspect_profile_json(p))
        .unwrap_or_default();

    let profile_files: Vec<Value> = src_summary
        .files
        .iter()
        .map(|(name, size)| {
            let dst_size = dst_summary.files.get(name).copied();
            json!({
                "name": name,
                "source_size": size,
                "target_exists": dst_size.is_some(),
                "target_size": dst_size.unwrap_or(0),
            })
        })
        .collect();

    // 2. 剪贴板来源记录归属
    let clip_count = db::count_clipboard_items_for_device(conn, acc.id, &src.installation_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    // 3. 遗留按设备快照（正常已自动升级为账号共享词库；若仍有未迁移文件，一并展示可勾选并入）
    let legacy_snaps = db::list_snapshots(conn, acc.id, &src.installation_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let legacy_json: Vec<Value> = legacy_snaps
        .iter()
        .filter_map(|s| {
            let p = db::snapshot_path(data_dir, acc.id, &src.installation_id, &s.file_name);
            let bytes = std::fs::read(&p).ok()?;
            let info = crate::merge::inspect_userdb_bytes(&bytes);
            Some(json!({
                "file_name": s.file_name,
                "source_size": s.size,
                "source_entries": info.entry_count,
                "source_bigrams": info.bigram_count,
                "source_updated_at": s.updated_at,
            }))
        })
        .collect();

    // 4. 账号共享词库摘要（只读展示，明确提示无需按设备融合、删设备不丢）
    let shared_list = db::list_account_userdbs(conn, acc.id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let shared_entries: i64 = shared_list.iter().map(|f| f.entry_count).sum();
    let shared_size: i64 = shared_list.iter().map(|f| f.size).sum();

    Ok(json!({
        "account": acc.username,
        "source": device_brief_json(src),
        "target": device_brief_json(dst),
        "profile": {
            "source_exists": src_prof.is_some(),
            "source_updated_at": src_prof.as_ref().map(|(_, u)| *u),
            "target_exists": dst_prof.is_some(),
            "target_updated_at": dst_prof.as_ref().map(|(_, u)| *u),
            "files": profile_files,
            "source_open_mode": src_summary.open_mode,
            "target_open_mode": dst_summary.open_mode,
        },
        "clipboard": {
            "source_count": clip_count,
        },
        "legacy_snapshots": legacy_json,
        "shared_userdb": {
            "file_count": shared_list.len(),
            "total_entries": shared_entries,
            "total_size": shared_size,
        },
    }))
}

fn execute_device_merge(
    state: &AppState,
    conn: &Connection,
    acc: &db::Account,
    src: &db::Device,
    dst: &db::Device,
    req: &MergeExecuteReq,
) -> Result<(Value, bool), ApiError> {
    let source_action = req.source_action.trim();
    if !matches!(source_action, "purge" | "revoke_wipe" | "keep") {
        return Err(err(StatusCode::BAD_REQUEST, "source_action 必须为 purge / revoke_wipe / keep"));
    }

    let wants_profile = !req.profile_files.is_empty() || req.merge_open_mode;
    let wants_any =
        wants_profile || req.migrate_clipboard || !req.legacy_snapshot_files.is_empty();
    if !wants_any && source_action == "keep" {
        return Err(err(StatusCode::BAD_REQUEST, "请至少勾选一项要融合的数据"));
    }

    // 预校验所有勾选的遗留快照名与磁盘文件存在性，避免中途失败留半成品
    let mut legacy_payloads: Vec<(String, Vec<u8>)> = Vec::new();
    let mut seen_snap = std::collections::BTreeSet::new();
    for fname in &req.legacy_snapshot_files {
        if !seen_snap.insert(fname.as_str()) {
            continue;
        }
        if !valid_snapshot_name(fname) {
            return Err(err(StatusCode::BAD_REQUEST, format!("快照文件名非法：{fname}")));
        }
        let p = db::snapshot_path(&state.data_dir, acc.id, &src.installation_id, fname);
        let bytes = std::fs::read(&p)
            .map_err(|_| err(StatusCode::NOT_FOUND, format!("源设备快照不存在：{fname}")))?;
        if !bytes.is_empty() {
            legacy_payloads.push((fname.clone(), bytes));
        }
    }

    // 1. 融合设备配置备份（仅写入勾选的文件 / open_mode，绝不同步设备名称）
    let mut merged_profile_files = 0usize;
    let mut merged_open_mode = false;
    if wants_profile {
        let Some((src_payload, _)) = db::get_profile(conn, acc.id, &src.installation_id)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        else {
            return Err(err(StatusCode::NOT_FOUND, "源设备没有可融合的配置备份"));
        };
        let dst_payload = db::get_profile(conn, acc.id, &dst.installation_id)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .map(|(p, _)| p);
        let (merged_json, n_files, did_mode) = crate::merge::merge_profile_json(
            dst_payload.as_deref(),
            &src_payload,
            &req.profile_files,
            req.merge_open_mode,
            PROFILE_MAX_BYTES,
        )
        .map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
        if n_files > 0 || did_mode {
            db::upsert_profile(conn, acc.id, &dst.installation_id, &merged_json)
                .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            merged_profile_files = n_files;
            merged_open_mode = did_mode;
        }
    }

    // 2. 迁移源设备剪贴板来源归属到目标设备
    let mut migrated_clipboard = 0usize;
    if req.migrate_clipboard {
        migrated_clipboard = db::migrate_clipboard_device(
            conn,
            acc.id,
            &src.installation_id,
            &dst.installation_id,
            &dst.display_name,
            &dst.platform,
        )
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    }

    // 3. 若有遗留设备槽位快照被勾选，并入账号级共享词库
    let mut merged_legacy_snapshots = 0usize;
    for (fname, bytes) in &legacy_payloads {
        merge_and_save_shared_userdb(conn, &state.data_dir, acc.id, fname, bytes, None, false, None, false)?;
        merged_legacy_snapshots += 1;
    }

    // 4. 融合后处理源设备（默认 purge：彻底移除旧设备记录与残留文件，不动账号共享词库）
    match source_action {
        "purge" => {
            db::delete_snapshots_of(conn, acc.id, &src.installation_id)
                .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            let _ = std::fs::remove_dir_all(db::device_dir(&state.data_dir, acc.id, &src.installation_id));
            db::delete_tokens_for_device(conn, acc.id, &src.installation_id)
                .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            db::delete_profile(conn, acc.id, &src.installation_id)
                .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            db::delete_device(conn, src.id)
                .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        }
        "revoke_wipe" => {
            db::delete_snapshots_of(conn, acc.id, &src.installation_id)
                .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            let _ = std::fs::remove_dir_all(db::device_dir(&state.data_dir, acc.id, &src.installation_id));
            db::delete_tokens_for_device(conn, acc.id, &src.installation_id)
                .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            db::revoke_device(conn, acc.id, &src.installation_id)
                .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        }
        _ => {}
    }

    let body = json!({
        "ok": true,
        "account": acc.username,
        "source_id": src.installation_id,
        "target_id": dst.installation_id,
        "merged_profile_files": merged_profile_files,
        "merged_open_mode": merged_open_mode,
        "migrated_clipboard": migrated_clipboard,
        "merged_legacy_snapshots": merged_legacy_snapshots,
        "source_action": source_action,
    });
    Ok((body, migrated_clipboard > 0))
}

async fn preview_merge_own_devices(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<MergePreviewReq>,
) -> Result<Json<Value>, ApiError> {
    let acc = authed(&state, &headers)?;
    let conn = lock_db(&state);
    let (acc, src, dst) =
        resolve_same_account_merge_pair(&conn, Some(&acc), None, &req.source_id, &req.target_id)?;
    let preview = build_merge_preview(&conn, &state.data_dir, &acc, &src, &dst)?;
    Ok(Json(preview))
}

async fn merge_own_devices(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<MergeExecuteReq>,
) -> Result<Json<Value>, ApiError> {
    let acc = authed(&state, &headers)?;
    let (body, clip_mutated, acc_id) = {
        let conn = lock_db(&state);
        let (acc, src, dst) = resolve_same_account_merge_pair(
            &conn,
            Some(&acc),
            None,
            &req.source_id,
            &req.target_id,
        )?;
        let (body, clip_mutated) = execute_device_merge(&state, &conn, &acc, &src, &dst, &req)?;
        (body, clip_mutated, acc.id)
    };
    if clip_mutated {
        state.notify_clipboard(acc_id, None, false);
    }
    if body["merged_legacy_snapshots"].as_u64().unwrap_or(0) > 0 {
        state.notify_userdb_changed(acc_id);
    }
    Ok(Json(body))
}

async fn admin_preview_merge_devices(
    State(state): State<AppState>,
    Json(req): Json<MergePreviewReq>,
) -> Result<Json<Value>, ApiError> {
    let conn = lock_db(&state);
    let (acc, src, dst) = resolve_same_account_merge_pair(
        &conn,
        None,
        req.account.as_deref(),
        &req.source_id,
        &req.target_id,
    )?;
    let preview = build_merge_preview(&conn, &state.data_dir, &acc, &src, &dst)?;
    Ok(Json(preview))
}

async fn admin_merge_devices(
    State(state): State<AppState>,
    Json(req): Json<MergeExecuteReq>,
) -> Result<Json<Value>, ApiError> {
    let (body, clip_mutated, acc_id) = {
        let conn = lock_db(&state);
        let (acc, src, dst) = resolve_same_account_merge_pair(
            &conn,
            None,
            req.account.as_deref(),
            &req.source_id,
            &req.target_id,
        )?;
        let (body, clip_mutated) = execute_device_merge(&state, &conn, &acc, &src, &dst, &req)?;
        (body, clip_mutated, acc.id)
    };
    if clip_mutated {
        state.notify_clipboard(acc_id, None, false);
    }
    if body["merged_legacy_snapshots"].as_u64().unwrap_or(0) > 0 {
        state.notify_userdb_changed(acc_id);
    }
    Ok(Json(body))
}
