//! HTTP 接口（docs/SYNC-PLAN.md §5）。
//!
//! 客户端接口 7 个 + 管理接口（数据面 6 个 + 认证面 3 个）+ 管理页面。
//! 客户端鉴权 `Authorization: Bearer <token>`（token 为库内随机值）；
//! 管理接口用**同一套**令牌，只是额外要求账号 `is_admin = 1`（见 `admin.rs`）。
//!
//! 服务端**不解析、不合并快照**：PUT 只做整份覆盖（重算 sha256 后落盘），
//! GET 原样返回字节。合并由各端 librime 在 `sync_user_data()` 时完成。

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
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

/// 单次上传体积上限：用户词库快照通常是几十 KB～几 MB，64MB 留足余量。
const MAX_BODY: usize = 64 * 1024 * 1024;
/// 单条剪贴板密文上限：384 KB（可容纳约 256 KB UTF-8 明文 + AES-GCM 标签 + Base64 膨胀）。
const MAX_CLIPBOARD_CONTENT_BYTES: usize = 384 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipEventKind {
    Push,
    Mutate,
}

#[derive(Debug, Clone, Copy)]
pub struct ClipEvent {
    pub account_id: i64,
    pub kind: ClipEventKind,
}

#[derive(Clone)]
pub struct AppState {
    pub db: Arc<Mutex<Connection>>,
    pub data_dir: Arc<PathBuf>,
    /// 受信反向代理出口 IP（`HENG_SYNC_TRUSTED_PROXIES`，逗号分隔）：
    /// 登录退避的源 IP 判定用，见 `auth::client_throttle_key`。
    pub trusted_proxies: Vec<IpAddr>,
    /// 剪贴板变更广播通道：支持各端实时长轮询（`GET /api/clipboard/poll`）。
    pub clip_tx: broadcast::Sender<ClipEvent>,
}

impl AppState {
    pub fn new(
        db: Arc<Mutex<Connection>>,
        data_dir: Arc<PathBuf>,
        trusted_proxies: Vec<IpAddr>,
    ) -> Self {
        let (clip_tx, _) = broadcast::channel(256);
        Self {
            db,
            data_dir,
            trusted_proxies,
            clip_tx,
        }
    }
}

pub fn router(state: AppState) -> Router {
    // 管理数据面：中间件统一鉴权（未初始化 409、令牌不对 401、非管理员 403）。
    // 挂在子 Router 上，只影响这一组路由；认证面四个端点保持公开。
    let admin_data = Router::new()
        .route("/api/admin/users", get(admin_list_users).post(admin_create_user))
        .route("/api/admin/users/{name}/passwd", post(admin_change_password))
        .route("/api/admin/users/{name}", delete(admin_delete_user))
        .route("/api/admin/devices", get(admin_list_devices))
        .route(
            "/api/admin/devices/{installation_id}/revoke",
            post(admin_revoke_device),
        )
        .route("/api/admin/devices/{installation_id}", delete(admin_unbind_device))
        .route("/api/admin/password", post(admin::change_password))
        .route("/api/admin/stats", get(admin::admin_stats))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            admin::admin_auth,
        ));
    Router::new()
        // ---- 客户端 ----
        .route("/api/auth/login", post(login))
        .route("/api/devices", get(list_devices).post(register_device))
        .route("/api/devices/{installation_id}", delete(unbind_device))
        .route("/api/sync/manifest", get(manifest))
        .route(
            "/api/sync/file/{installation_id}/{name}",
            get(download_file).put(upload_file),
        )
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
        .route("/api/admin/login", post(admin::admin_login))
        // ---- 管理：数据面（令牌守卫） ----
        .merge(admin_data)
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY))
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

/// 这台设备被管理员断开了：`403 device_revoked`。客户端见码即清本地令牌。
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

/// 从请求头解析令牌并取账号。失败即 401。
fn authed(state: &AppState, headers: &HeaderMap) -> Result<db::Account, ApiError> {
    let token = bearer(headers).ok_or_else(|| err(StatusCode::UNAUTHORIZED, "缺少 Bearer 令牌"))?;
    let conn = state.db.lock().unwrap();
    db::account_for_token(&conn, &token)
        .ok()
        .flatten()
        .ok_or_else(|| err(StatusCode::UNAUTHORIZED, "令牌无效或已过期"))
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

async fn login(State(state): State<AppState>, Json(req): Json<LoginReq>) -> Result<Json<Value>, ApiError> {
    if req.username.is_empty() || req.password.is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "用户名或密码为空"));
    }
    let conn = state.db.lock().unwrap();
    let Some(account) = db::find_account_by_name(&conn, &req.username).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    else {
        return Err(err(StatusCode::UNAUTHORIZED, "用户名或密码错误"));
    };
    if !auth::verify_pass(&account.password_hash, &req.password) {
        return Err(err(StatusCode::UNAUTHORIZED, "用户名或密码错误"));
    }
    let token = auth::random_token();
    db::issue_token(&conn, account.id, &token)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    // 带上 installation_id 的登录同时「重新绑定」：管理端把这台设备断开过的话，
    // 标记在这里清掉。设备的自动同步不经过这条路径，所以断开的设备不会自己回来，
    // 必须有人在这台机器上重新输一次口令。
    let rebound = match req.installation_id.as_deref() {
        Some(id) if valid_installation_id(id) => db::clear_revocation(&conn, account.id, id)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?,
        _ => false,
    };
    Ok(Json(json!({
        "token": token,
        "username": account.username,
        "rebound": rebound,
    })))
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
    let conn = state.db.lock().unwrap();
    let devices = db::list_devices(&conn, acc.id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({
        "devices": devices.iter().map(|d| json!({
            "installation_id": d.installation_id,
            "display_name": d.display_name,
            "platform": d.platform,
            "last_seen_at": d.last_seen_at,
            "last_sync_at": d.last_sync_at,
            // 自己名下已被断开的设备：界面据此提示「需要重新登录」
            "revoked_at": d.revoked_at,
        })).collect::<Vec<_>>(),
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
    let display = if req.display_name.is_empty() {
        req.installation_id.clone()
    } else {
        req.display_name.chars().take(64).collect()
    };
    let platform = req.platform.chars().take(16).collect::<String>();
    let conn = state.db.lock().unwrap();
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
/// 与管理员「断开」同一语义：删快照、写 `revoked_at` 留墓碑。不删行的原因
/// 同 `admin_unbind_device` —— 删了行，这台设备下一轮 `POST /api/devices`
/// 会当场注册回来，「解绑」等于没做。
async fn unbind_device(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(installation_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let acc = authed(&state, &headers)?;
    if !valid_installation_id(&installation_id) {
        return Err(err(StatusCode::BAD_REQUEST, "installation_id 非法"));
    }
    let conn = state.db.lock().unwrap();
    if db::find_device(&conn, acc.id, &installation_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .is_none()
    {
        return Err(err(StatusCode::NOT_FOUND, "设备不存在"));
    }
    db::delete_snapshots_of(&conn, acc.id, &installation_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let dir = db::device_dir(&state.data_dir, acc.id, &installation_id);
    let _ = std::fs::remove_dir_all(dir);
    let changed = db::revoke_device(&conn, acc.id, &installation_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({ "ok": true, "already_revoked": !changed })))
}

/// 全部设备的文件清单。客户端自行剔除本机槽位后按 sha256 决定下载。
async fn manifest(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let acc = authed(&state, &headers)?;
    let conn = state.db.lock().unwrap();
    let devices = db::list_devices(&conn, acc.id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let mut out = Vec::with_capacity(devices.len());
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
    Ok(Json(json!({ "devices": out })))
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
    // 只允许下载本账号设备的快照
    let conn = state.db.lock().unwrap();
    let exists = db::find_device(&conn, acc.id, &installation_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .is_some();
    if !exists {
        return Err(err(StatusCode::NOT_FOUND, "设备不存在"));
    }
    let path = db::snapshot_path(&state.data_dir, acc.id, &installation_id, &name);
    let bytes = std::fs::read(&path).map_err(|_| err(StatusCode::NOT_FOUND, "快照不存在"))?;
    Ok((
        [(header::CONTENT_TYPE, "application/octet-stream")],
        bytes,
    )
        .into_response())
}

/// 上传 = 整份覆盖本机槽位。sha256 由服务端重算（不信客户端自述值），
/// tick 从快照头部 `#@/tick` 解析，仅用于管理页面显示。
async fn upload_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((installation_id, name)): Path<(String, String)>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let acc = authed(&state, &headers)?;
    if !valid_installation_id(&installation_id) || !valid_snapshot_name(&name) {
        return Err(err(StatusCode::BAD_REQUEST, "路径参数非法"));
    }
    if body.is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "快照内容为空"));
    }
    let conn = state.db.lock().unwrap();
    // 只允许写本账号已注册设备的槽位
    if db::find_device(&conn, acc.id, &installation_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .is_none()
    {
        return Err(err(StatusCode::NOT_FOUND, "设备未注册，请先 POST /api/devices"));
    }
    // 被断开的设备连上传也拒：注册那一步虽然已经拦住，但断开可能发生在
    // 「已注册、正在上传」之间，这一层保证它不会把数据写进槽位
    if db::is_device_revoked(&conn, acc.id, &installation_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    {
        return Err(err_device_revoked());
    }
    let sha256 = auth_sha256(&body);
    let tick = parse_tick(&body);
    let size = body.len() as i64;

    let path = db::snapshot_path(&state.data_dir, acc.id, &installation_id, &name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, format!("创建目录失败: {e}")))?;
    }
    // 先写临时文件再 rename：避免半份文件被并发下载看到
    let tmp = path.with_file_name(format!("{name}.uploading"));
    std::fs::write(&tmp, &body)
        .and_then(|_| std::fs::rename(&tmp, &path))
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, format!("写入快照失败: {e}")))?;

    db::upsert_snapshot(&conn, acc.id, &installation_id, &name, size, &sha256, tick)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({ "sha256": sha256, "size": size, "tick": tick })))
}

fn auth_sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// 从快照头部取 `#@/tick <n>`。快照级计数器，仅同设备去重用，
/// **不是**跨设备合并依据（合并按每条词条的 t=）。
fn parse_tick(bytes: &[u8]) -> Option<i64> {
    let text = String::from_utf8_lossy(bytes);
    for line in text.lines().take(16) {
        if let Some(rest) = line.strip_prefix("#@/tick") {
            if let Ok(n) = rest.trim().parse::<i64>() {
                return Some(n);
            }
        }
    }
    None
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
        let conn = state.db.lock().unwrap();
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
        let _ = state.clip_tx.send(ClipEvent {
            account_id: acc.id,
            kind: ClipEventKind::Push,
        });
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
        let conn = state.db.lock().unwrap();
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
    since_id: i64,
    #[serde(default)]
    timeout: Option<u64>,
    #[serde(default)]
    watch_mutations: Option<String>,
}

impl ClipboardPollQuery {
    fn watch_mutations(&self) -> bool {
        matches!(self.watch_mutations.as_deref(), Some("1") | Some("true"))
    }
}

/// 长轮询新剪贴板条目：先订阅广播再查库（杜绝竞态漏唤醒）。
async fn clipboard_poll(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ClipboardPollQuery>,
) -> Result<Json<Value>, ApiError> {
    let acc = authed(&state, &headers)?;
    let timeout_secs = q.timeout.unwrap_or(25).clamp(1, 30);
    let watch_mutations = q.watch_mutations();
    let since_id = q.since_id.max(0);

    // 关键顺序：先订阅 broadcast，再查 DB，避免「刚查完就有新推送」导致丢事件
    let mut rx = state.clip_tx.subscribe();

    let read_delta = |state: &AppState| -> Result<(Vec<db::ClipboardItem>, i64), ApiError> {
        let conn = state.db.lock().unwrap();
        let items = db::list_clipboard_items(&conn, acc.id, Some(since_id), 50)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let latest = db::latest_clipboard_id(&conn, acc.id)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok((items, latest))
    };

    let (initial, latest_id) = read_delta(&state)?;
    if !initial.is_empty() {
        return Ok(Json(json!({
            "items": initial.iter().map(clipboard_item_json).collect::<Vec<_>>(),
            "latest_id": latest_id,
            "changed": true,
            "mutated": false,
        })));
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => {
                let (_, latest) = read_delta(&state)?;
                return Ok(Json(json!({
                    "items": [],
                    "latest_id": latest,
                    "changed": false,
                    "mutated": false,
                })));
            }
            ev = rx.recv() => {
                match ev {
                    Ok(e) if e.account_id == acc.id => {
                        let (items, latest) = read_delta(&state)?;
                        if !items.is_empty() {
                            return Ok(Json(json!({
                                "items": items.iter().map(clipboard_item_json).collect::<Vec<_>>(),
                                "latest_id": latest,
                                "changed": true,
                                "mutated": e.kind == ClipEventKind::Mutate,
                            })));
                        }
                        if watch_mutations && e.kind == ClipEventKind::Mutate {
                            return Ok(Json(json!({
                                "items": [],
                                "latest_id": latest,
                                "changed": true,
                                "mutated": true,
                            })));
                        }
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let (items, latest) = read_delta(&state)?;
                        if !items.is_empty() || watch_mutations {
                            return Ok(Json(json!({
                                "items": items.iter().map(clipboard_item_json).collect::<Vec<_>>(),
                                "latest_id": latest,
                                "changed": !items.is_empty() || watch_mutations,
                                "mutated": watch_mutations,
                            })));
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        return Ok(Json(json!({
                            "items": [],
                            "latest_id": latest_id,
                            "changed": false,
                            "mutated": false,
                        })));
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
        let conn = state.db.lock().unwrap();
        db::set_clipboard_pinned(&conn, acc.id, id, req.pinned, db::CLIPBOARD_DEFAULT_TTL_SECS)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    };
    if !updated {
        return Err(err(StatusCode::NOT_FOUND, "剪贴板记录不存在"));
    }
    let _ = state.clip_tx.send(ClipEvent {
        account_id: acc.id,
        kind: ClipEventKind::Mutate,
    });
    Ok(Json(json!({ "ok": true, "id": id, "pinned": req.pinned })))
}

async fn clipboard_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let acc = authed(&state, &headers)?;
    let removed = {
        let conn = state.db.lock().unwrap();
        db::delete_clipboard_item(&conn, acc.id, id)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    };
    if !removed {
        return Err(err(StatusCode::NOT_FOUND, "剪贴板记录不存在"));
    }
    let _ = state.clip_tx.send(ClipEvent {
        account_id: acc.id,
        kind: ClipEventKind::Mutate,
    });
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
        let conn = state.db.lock().unwrap();
        db::clear_clipboard_items(&conn, acc.id, include_pinned)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    };
    if deleted > 0 {
        let _ = state.clip_tx.send(ClipEvent {
            account_id: acc.id,
            kind: ClipEventKind::Mutate,
        });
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
    let conn = state.db.lock().unwrap();
    let accounts = db::list_accounts(&conn)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let mut out = Vec::with_capacity(accounts.len());
    for a in &accounts {
        let device_count = db::list_devices(&conn, a.id)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .len();
        out.push(json!({
            "id": a.id,
            "username": a.username,
            "created_at": a.created_at,
            "device_count": device_count,
            // 管理员也在这张表里（单套账号），页面据此打标记并禁掉改名/删除按钮
            "is_admin": a.is_admin,
        }));
    }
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
    if req.password.chars().count() < 4 {
        return Err(err(StatusCode::BAD_REQUEST, "密码至少 4 位"));
    }
    let hash = auth::hash_pass(&req.password);
    let conn = state.db.lock().unwrap();
    if db::find_account_by_name(&conn, &req.username)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .is_some()
    {
        return Err(err(StatusCode::CONFLICT, "用户名已存在"));
    }
    // 管理页新建的账号都是普通用户；提权用 `db::set_admin`（暂无接口暴露）。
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
    if req.password.chars().count() < 4 {
        return Err(err(StatusCode::BAD_REQUEST, "密码至少 4 位"));
    }
    let hash = auth::hash_pass(&req.password);
    let conn = state.db.lock().unwrap();
    let Some(acc) = db::find_account_by_name(&conn, &name)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    else {
        return Err(err(StatusCode::NOT_FOUND, "用户不存在"));
    };
    // 管理员口令只能走 /api/admin/password（必须验旧口令）；这里放开就是一条
    // 绕过旧口令的旁路
    if acc.is_admin {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "管理员口令请用「修改我的口令」（须验旧口令）",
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
    let conn = state.db.lock().unwrap();
    let Some(acc) = db::find_account_by_name(&conn, &name)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    else {
        return Err(err(StatusCode::NOT_FOUND, "用户不存在"));
    };
    // 删掉最后一个管理员 = 后台永久锁死（没有降级/重建入口），直接拒
    if acc.is_admin {
        return Err(err(StatusCode::BAD_REQUEST, "管理员账号不能删除"));
    }
    // 先收磁盘文件，再删行
    let _ = std::fs::remove_dir_all(db::account_dir(&state.data_dir, acc.id));
    db::delete_account(&conn, acc.id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({ "ok": true })))
}

async fn admin_list_devices(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let conn = state.db.lock().unwrap();
    let accounts = db::list_accounts(&conn)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let name_of: HashMap<i64, String> =
        accounts.iter().map(|a| (a.id, a.username.clone())).collect();
    let devices = db::list_all_devices(&conn)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let mut out = Vec::with_capacity(devices.len());
    for d in &devices {
        let stats = db::snapshot_stats(&conn, d.account_id)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let mine = stats.iter().find(|s| s.installation_id == d.installation_id);
        out.push(json!({
            "account": name_of.get(&d.account_id).cloned().unwrap_or_default(),
            "installation_id": d.installation_id,
            "display_name": d.display_name,
            "platform": d.platform,
            "last_seen_at": d.last_seen_at,
            "last_sync_at": d.last_sync_at,
            // 非 null = 已断开（踢下线但槽位保留），客户端下次同步会收到 403
            "revoked_at": d.revoked_at,
            "file_count": mine.map(|s| s.file_count).unwrap_or(0),
            "total_size": mine.map(|s| s.total_size).unwrap_or(0),
        }));
    }
    Ok(Json(json!({ "devices": out })))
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
) -> Result<Json<Value>, ApiError> {
    if !valid_installation_id(&installation_id) {
        return Err(err(StatusCode::BAD_REQUEST, "installation_id 非法"));
    }
    let conn = state.db.lock().unwrap();
    let Some(device) = db::find_any_device(&conn, &installation_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    else {
        return Err(err(StatusCode::NOT_FOUND, "设备不存在"));
    };
    let changed = db::revoke_device(&conn, device.account_id, &installation_id)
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
    let conn = state.db.lock().unwrap();
    let Some(device) = db::find_any_device(&conn, &installation_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    else {
        return Err(err(StatusCode::NOT_FOUND, "设备不存在"));
    };
    db::delete_snapshots_of(&conn, device.account_id, &installation_id)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let dir = db::device_dir(&state.data_dir, device.account_id, &installation_id);
    let _ = std::fs::remove_dir_all(dir);
    if q.purge() {
        db::delete_device(&conn, device.id)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    } else {
        db::revoke_device(&conn, device.account_id, &installation_id)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    }
    Ok(Json(json!({ "ok": true, "purged": q.purge() })))
}
