//! 账号/管理端接口（docs/SYNC-PLAN.md §5.2）。
//!
//! **账号只有一套**，分两档角色：
//! - 普通账号：能进 `/admin` 管理**自己的**设备、口令、令牌（断开/解绑自己的设备）
//! - root（`is_root = 1`）：额外管理所有账号、全系统设备与统计
//!
//! 两档用的是**同一个**令牌（`token` 表里的不透明随机串）：输入法里登录过的账号，
//! 把令牌拼进 `/admin#t=<token>` 就能直接进后台，不必再输口令。
//!
//! - 库为空 → 管理页显示「创建 root 账号」卡片 → `POST /api/admin/init`
//!   （公开，但**仅当库里没有任何账号时**可用），建出来的账号自动是 root
//! - `POST /api/account/login` 与客户端登录同一套校验；谁都能登录，角色由服务端返回
//! - `POST /api/account/password` 改密（须验旧口令），改完删掉该账号全部令牌
//!
//! 登录退避按源 IP 计数（5 次锁 30s、倍增封顶 900s），锁定期内不做口令校验
//! （不耗 Argon2）。

use axum::extract::{ConnectInfo, FromRequestParts, Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use std::net::SocketAddr;

use crate::api::AppState;
use crate::auth;
use crate::db::Account;

/// 对端地址（**可选**提取）：读 `ConnectInfo` 扩展，拿不到就是 `None`。
///
/// axum 0.8 里 `Option<ConnectInfo<_>>` 不能直接当提取器用（它的 rejection 是
/// 500 而不是 `Infallible`，`Option<T>` 只兜 `OptionalFromRequestParts` 实现的
/// 类型）。单测的 oneshot 请求没有对端地址，此时退避退化为全局键；正常 serve
/// （`into_make_service_with_connect_info`）下扩展里一定有值。
pub struct PeerAddr(pub Option<SocketAddr>);

impl<S: Send + Sync> FromRequestParts<S> for PeerAddr {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        Ok(PeerAddr(
            parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|c| c.0),
        ))
    }
}

/// 语料库为空（还没建过任何账号）的统一响应：409 + `code`，前端据此切到
/// 「创建 root 账号」卡片。与「令牌不对」的 401 明确区分 —— 否则前端只会看到
/// 未授权然后反复弹登录框。
fn not_initialized() -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({"error": "还没有任何账号，请先创建 root 账号", "code": "not_initialized"})),
    )
        .into_response()
}

fn unauthorized(msg: &str) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"error": msg, "code": "unauthorized"})),
    )
        .into_response()
}

/// 当前请求携带的 Bearer 令牌原文（供 `account_logout` 精确注销当前会话用）。
#[derive(Clone)]
pub struct SessionToken(pub String);

/// 账号 API 鉴权：`Bearer <token>` 必须是 `token` 表里的有效令牌；任何账号都放行。
/// 通过后把账号与令牌原文放进 request extensions，处理器用 `Extension<Account>` 取。
///
/// 普通账号靠它管理自己的设备、口令与后台会话令牌（`/api/account/*`、自己的
/// `/api/devices/*`）。
pub async fn account_auth(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    let token = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let Some(token) = token else {
        return unauthorized("缺少令牌");
    };
    let acc = {
        let conn = state.db.lock().unwrap_or_else(|e| e.into_inner());
        match crate::db::account_for_token(&conn, &token) {
            Ok(account) => account,
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    };
    match acc {
        Some(a) => {
            req.extensions_mut().insert(a);
            req.extensions_mut().insert(SessionToken(token));
            next.run(req).await
        }
        None => unauthorized("令牌无效或已失效，请重新登录"),
    }
}

/// 管理 API 鉴权：在有效令牌之上还要求账号是 root（`is_root = 1`）。
/// 通过后把账号放进 request extensions，处理器用 `Extension<Account>` 取。
pub async fn admin_auth(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    let has_any = {
        let conn = state.db.lock().unwrap_or_else(|e| e.into_inner());
        match crate::db::has_any_account(&conn) {
            Ok(any) => any,
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    };
    if !has_any {
        return not_initialized();
    }
    let token = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_string);
    let Some(token) = token else {
        return unauthorized("缺少令牌");
    };
    let acc = {
        let conn = state.db.lock().unwrap_or_else(|e| e.into_inner());
        match crate::db::account_for_token(&conn, &token) {
            Ok(account) => account,
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    };
    match acc {
        Some(a) if a.is_root => {
            req.extensions_mut().insert(a);
            next.run(req).await
        }
        // 令牌有效但不是 root：管理数据面只属于系统管理员。
        // 普通账号的入口是 /api/account/*，这里明确告诉他权限不够。
        Some(_) => (
            StatusCode::FORBIDDEN,
            Json(json!({"error": "该账号不是系统管理员（root）", "code": "not_root"})),
        )
            .into_response(),
        None => unauthorized("令牌无效或已失效，请重新登录"),
    }
}

#[derive(Deserialize)]
pub struct LoginBody {
    pub user: String,
    pub pass: String,
}

/// 账号登录（后台页面用）：与客户端登录同一张 `account` 表、同一套 Argon2id。
/// 任何账号都能登录，返回角色（`is_root`）由页面决定展示哪些管理功能。
///
/// 状态码约定：成功 200 + `{token, username, is_root}`；口令或用户名不对 **401**；
/// 退避锁定期 **429**。失败一律带非 2xx —— 前端按 `res.ok` 判断成败。
pub async fn account_login(
    State(state): State<AppState>,
    // 对端地址可选：单测的 oneshot 请求没有，此时退避退化为全局键
    PeerAddr(peer): PeerAddr,
    headers: axum::http::HeaderMap,
    Json(body): Json<LoginBody>,
) -> Response {
    if body.pass.len() > auth::MAX_PASSWORD_LEN {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("密码过长（上限 {} 字节）", auth::MAX_PASSWORD_LEN) })),
        )
            .into_response();
    }
    let throttle_key = auth::client_throttle_key(peer, &headers, &state.trusted_proxies);
    // 1) 退避检查（按源 IP）：锁定期内直接拒绝，且**不做口令校验**（不耗 Argon2）
    if let Some(left) = state.throttles.locked_secs(throttle_key) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({
                "error": format!("登录尝试过于频繁，请 {left} 秒后再试")
            })),
        )
            .into_response();
    }
    let acc = {
        let conn = state.db.lock().unwrap_or_else(|e| e.into_inner());
        crate::db::find_account_by_name(&conn, &body.user)
            .ok()
            .flatten()
    };
    let pass_ok = acc
        .as_ref()
        .map(|a| auth::verify_pass(&a.password_hash, &body.pass))
        .unwrap_or(false);
    if !pass_ok {
        // 2) 失败计数与递增锁定
        state.throttles.record_fail(throttle_key);
        return unauthorized("用户名或密码错误");
    }
    let acc = acc.expect("pass_ok 蕴含账号存在");
    // 3) 成功：清零退避状态
    state.throttles.record_success(throttle_key);
    let token = auth::random_token();
    {
        let conn = state.db.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(e) = crate::db::issue_session_token(
            &conn,
            acc.id,
            &token,
            crate::db::SESSION_TOKEN_TTL_SECS,
            crate::db::MAX_SESSION_TOKENS_PER_ACCOUNT,
        ) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!("签发令牌失败：{e}")})),
            )
                .into_response();
        }
    }
    Json(json!({
        "token": token,
        "username": acc.username,
        "is_root": acc.is_root,
    }))
    .into_response()
}

#[derive(Deserialize)]
pub struct InitBody {
    /// root 用户名
    pub user: String,
    /// 口令**明文**：与建普通账号走同一条路，服务端自己算 Argon2id 哈希
    pub pass: String,
}

/// 用户名长度上限。
///
/// 初始化端点是**公开**的（库为空时谁都能调），所以每个入参都要有上限 ——
/// 否则可以在窗口期塞一个几 MB 的用户名进库，之后每次查询都难受。
const ADMIN_USER_MAX_LEN: usize = 64;

/// 用户名合法性：非空、去首尾空格、限长、不含控制字符。
///
/// 控制字符一律拒绝：这个值会进库、进日志、进页面，带换行就能伪造日志行、
/// 把管理页的显示搅乱。
fn valid_username(raw: &str) -> Result<String, String> {
    let u = raw.trim();
    if u.is_empty() {
        return Err("用户名不能为空".into());
    }
    if u.chars().count() > ADMIN_USER_MAX_LEN {
        return Err(format!("用户名过长（上限 {ADMIN_USER_MAX_LEN} 字符）"));
    }
    if u.chars().any(char::is_control) {
        return Err("用户名不能包含换行等控制字符".into());
    }
    Ok(u.to_string())
}

/// GET /api/admin/init-status —— 库里有没有账号（**公开**端点）。
///
/// 公开是因为它只回答一个比特，而这件事对任何访问者都是显然的（届时所有
/// 管理接口都返回同一个 409）。前端据此决定显示登录卡片还是初始化卡片。
pub async fn admin_init_status(State(state): State<AppState>) -> Result<Json<Value>, StatusCode> {
    let has_any = {
        let conn = state.db.lock().unwrap_or_else(|e| e.into_inner());
        crate::db::has_any_account(&conn).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    };
    Ok(Json(json!({ "initialized": has_any })))
}

/// POST /api/admin/init —— **仅在库为空时**可用：创建第一个账号（自动为 root）。
///
/// 为什么不是「谁都能建号」：账号仍由管理页创建，但空库时没有 root 可登录，
/// 所以这一个口子必须开。窗口期只有「部署完还没建号」这一小段，而且判据是库里
/// 有没有账号 —— 建完之后任何再调用都是 409。
pub async fn admin_init(State(state): State<AppState>, Json(body): Json<InitBody>) -> Response {
    let user = match valid_username(&body.user) {
        Ok(u) => u,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response(),
    };
    // 不做 trim：保留用户输入原文，与登录 verify_pass 保持一致
    if let Err(e) = auth::validate_new_password(&body.pass) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response();
    }
    // 先短锁判重：已初始化时立刻 409，避免公开端点被用来空耗 Argon2 CPU
    {
        let conn = state.db.lock().unwrap_or_else(|e| e.into_inner());
        match crate::db::has_any_account(&conn) {
            Ok(true) => {
                return (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "error": "已有账号，不能再初始化（请用 root 账号登录）"
                    })),
                )
                    .into_response()
            }
            Ok(false) => {}
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": format!("读库失败：{e}")})),
                )
                    .into_response()
            }
        }
    }
    // Argon2id 哈希放在全局 DB 锁外执行，避免阻塞其他并发请求
    let hash = auth::hash_pass(&body.pass);
    let conn = state.db.lock().unwrap_or_else(|e| e.into_inner());
    // 再次判重：防两个并发初始化请求同时通过前置检查
    match crate::db::has_any_account(&conn) {
        Ok(true) => {
            return (
                StatusCode::CONFLICT,
                Json(json!({
                    "error": "已有账号，不能再初始化（请用 root 账号登录）"
                })),
            )
                .into_response()
        }
        Ok(false) => {}
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!("读库失败：{e}")})),
            )
                .into_response()
        }
    }
    match crate::db::create_account(&conn, &user, &hash, true) {
        Ok(id) => Json(json!({"ok": true, "user": user, "id": id})).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("建号失败：{e}")})),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
pub struct ChangePassBody {
    /// 当前密码（必须提供：防止拿到会话就能改密码）
    pub old_pass: String,
    pub new_pass: String,
}

/// POST /api/account/password —— 修改自己的密码（任何账号都能用）。
///
/// 要点：① 必须验旧口令且受按源 IP 退避保护；② 长度校验沿用初始化规则且不做 trim；
/// ③ Argon2id 校验与哈希均在全局 DB 锁外执行；④ 改完**删掉该账号全部令牌**
/// （含当前这个）→ 所有设备与应用都得重新登录，前端收到 401 会自动回到登录页。
pub async fn account_password(
    State(state): State<AppState>,
    PeerAddr(peer): PeerAddr,
    headers: axum::http::HeaderMap,
    axum::Extension(acc): axum::Extension<Account>,
    Json(body): Json<ChangePassBody>,
) -> Response {
    if body.old_pass.len() > auth::MAX_PASSWORD_LEN {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": format!("当前密码过长（上限 {} 字节）", auth::MAX_PASSWORD_LEN)})),
        )
            .into_response();
    }
    if let Err(e) = auth::validate_new_password(&body.new_pass) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response();
    }
    let throttle_key = auth::client_throttle_key(peer, &headers, &state.trusted_proxies);
    if let Some(left) = state.throttles.locked_secs(throttle_key) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({
                "error": format!("密码校验失败次数过多，请 {left} 秒后再试")
            })),
        )
            .into_response();
    }
    if !auth::verify_pass(&acc.password_hash, &body.old_pass) {
        state.throttles.record_fail(throttle_key);
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "当前密码不正确"})),
        )
            .into_response();
    }
    state.throttles.record_success(throttle_key);
    let new_hash = auth::hash_pass(&body.new_pass);
    let conn = state.db.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(e) = crate::db::update_password(&conn, acc.id, &new_hash) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("写库失败：{e}")})),
        )
            .into_response();
    }
    let _ = crate::db::delete_tokens_of(&conn, acc.id);
    Json(json!({"ok": true})).into_response()
}

/// POST /api/account/session —— 用当前令牌换一枚**不绑定设备**的后台会话令牌（带 TTL 与上限）。
///
/// 客户端打开后台时先走这一步：后台里「断开 / 删除」本机会把本机同步令牌删掉，
/// 如果后台直接拿同步令牌开会话，这个动作会把当前页面一起踢下线。换一枚独立
/// 令牌后，后台只踢被操作的设备。
pub async fn new_session(
    State(state): State<AppState>,
    axum::Extension(acc): axum::Extension<Account>,
) -> Response {
    let token = auth::random_token();
    let conn = state.db.lock().unwrap_or_else(|e| e.into_inner());
    match crate::db::issue_session_token(
        &conn,
        acc.id,
        &token,
        crate::db::SESSION_TOKEN_TTL_SECS,
        crate::db::MAX_SESSION_TOKENS_PER_ACCOUNT,
    ) {
        Ok(()) => Json(json!({ "token": token })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("签发后台会话令牌失败：{e}") })),
        )
            .into_response(),
    }
}

/// POST /api/account/logout —— 注销当前请求使用的这枚令牌（不影响该账号其他设备/会话）。
pub async fn account_logout(
    State(state): State<AppState>,
    axum::Extension(SessionToken(token)): axum::Extension<SessionToken>,
) -> Response {
    let conn = state.db.lock().unwrap_or_else(|e| e.into_inner());
    match crate::db::delete_token(&conn, &token) {
        Ok(_) => Json(json!({ "ok": true })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("注销令牌失败：{e}") })),
        )
            .into_response(),
    }
}

/// GET /api/account/stats —— 当前登录账号自身的统计聚合（普通账号控制台轮询用）。
pub async fn account_stats(
    State(state): State<AppState>,
    axum::Extension(acc): axum::Extension<Account>,
) -> Response {
    let now = crate::db::now_unix();
    let (stats, clipboard_count, phrase_count, personal_exists) = {
        let conn = state.db.lock().unwrap_or_else(|e| e.into_inner());
        let s = match crate::db::account_stats(&conn, acc.id, now) {
            Ok(s) => s,
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": format!("stats 失败：{e}")})),
                )
                    .into_response();
            }
        };
        let c = crate::db::count_clipboard_items(&conn, acc.id).unwrap_or(0);
        let p = crate::db::count_account_phrases(&conn, acc.id).unwrap_or(0);
        let pe = crate::db::has_account_personal(&conn, acc.id).unwrap_or(false);
        (s, c, p, pe)
    };
    (
        StatusCode::OK,
        Json(json!({
            "user": acc.username,
            "total_devices": stats.total_devices,
            "online_devices": stats.online_devices,
            "active_24h": stats.active_24h,
            "total_size_bytes": stats.total_size_bytes,
            "clipboard_count": clipboard_count,
            "phrase_count": phrase_count,
            "personal_exists": personal_exists,
        })),
    )
        .into_response()
}

/// GET /api/admin/stats —— 管理页顶栏实时状态聚合。
///
/// 在 admin_auth 中间件之后：库为空会被前置中间件以 409 拦下。
/// 单 SQL 聚合（`db::admin_stats`），4 个数零写入、零迁移。
pub async fn admin_stats(
    State(state): State<AppState>,
    axum::Extension(acc): axum::Extension<Account>,
) -> Response {
    let now = crate::db::now_unix();
    let (stats, clipboard_count, phrase_count, personal_exists) = {
        let conn = state.db.lock().unwrap_or_else(|e| e.into_inner());
        let s = match crate::db::admin_stats(&conn, now) {
            Ok(s) => s,
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": format!("stats 失败：{e}")})),
                )
                    .into_response();
            }
        };
        let c = crate::db::count_clipboard_items(&conn, acc.id).unwrap_or(0);
        let p = crate::db::count_account_phrases(&conn, acc.id).unwrap_or(0);
        let pe = crate::db::has_account_personal(&conn, acc.id).unwrap_or(false);
        (s, c, p, pe)
    };
    (
        StatusCode::OK,
        Json(json!({
            // 页面顶栏据此显示「当前登录人」：令牌是无状态随机串，前端拿不到
            // 用户名，只能由服务端从令牌反查出来一起返回
            "user": acc.username,
            "total_devices": stats.total_devices,
            "online_devices": stats.online_devices,
            "active_24h": stats.active_24h,
            "total_size_bytes": stats.total_size_bytes,
            "clipboard_count": clipboard_count,
            "phrase_count": phrase_count,
            "personal_exists": personal_exists,
        })),
    )
        .into_response()
}

/// 供 CLI `heng-server reset-password` 调用：离线或在线直接重置密码，
/// 仅更新 `account.password_hash` 并作废该账号的既有令牌，不触碰任何其他账号、
/// 设备、词库快照、配置备份或剪贴板数据。
///
/// `username` 为 `None` 时默认重置 root（系统管理员）账号；指定用户名时可重置任意账号。
pub fn reset_account_password(
    conn: &rusqlite::Connection,
    username: Option<&str>,
    new_pass: &str,
) -> Result<Account, String> {
    let acc = match username.map(str::trim).filter(|s| !s.is_empty()) {
        Some(name) => crate::db::find_account_by_name(conn, name)
            .map_err(|e| format!("查询账号失败：{e}"))?
            .ok_or_else(|| format!("账号「{name}」不存在"))?,
        None => crate::db::find_root_account(conn)
            .map_err(|e| format!("查询管理员账号失败：{e}"))?
            .ok_or_else(|| "数据库里还没有管理员账号，请直接打开 /admin 初始化".to_string())?,
    };
    if acc.is_root {
        auth::validate_new_password(new_pass)?;
    } else {
        if new_pass.len() > auth::MAX_PASSWORD_LEN {
            return Err(format!("密码过长（上限 {} 字节）", auth::MAX_PASSWORD_LEN));
        }
        if new_pass.trim().is_empty() {
            return Err("密码不能全为空白".into());
        }
        if new_pass.chars().count() < 4 {
            return Err("普通账号密码至少 4 位".into());
        }
    }
    let hash = auth::hash_pass(new_pass);
    crate::db::update_password(conn, acc.id, &hash).map_err(|e| format!("更新密码失败：{e}"))?;
    crate::db::delete_tokens_of(conn, acc.id).map_err(|e| format!("清理旧令牌失败：{e}"))?;
    Ok(acc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn tmp_state() -> (AppState, std::path::PathBuf) {
        // 进程内自增 + 时间戳：光靠时间戳不够 —— Windows 的系统时钟粒度比
        // `as_nanos()` 粗，并行测试连着调两次会拿到同一个值，于是共享同一个
        // 库文件，第二个测试撞上 UNIQUE 约束。
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let uniq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "heng-admin-ut-{}-{uniq}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let conn = crate::db::open(&dir.join("test.db")).unwrap();
        let state = AppState::new(
            Arc::new(Mutex::new(conn)),
            Arc::new(dir.clone()),
            vec![],
        );
        (state, dir)
    }

    fn has_any(state: &AppState) -> bool {
        let conn = state.db.lock().unwrap();
        crate::db::has_any_account(&conn).unwrap()
    }

    /// 空库 → 第一次建号成功且是 root，第二次一律 409。
    #[tokio::test]
    async fn creates_first_admin_once() {
        let (state, _dir) = tmp_state();
        assert!(!has_any(&state));

        let resp = admin_init(
            State(state.clone()),
            Json(InitBody {
                user: "admin".into(),
                pass: "my-real-password".into(),
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(has_any(&state));

        let acc = {
            let conn = state.db.lock().unwrap();
            crate::db::find_account_by_name(&conn, "admin").unwrap().unwrap()
        };
        assert!(acc.is_root, "第一个账号必须是 root");
        assert!(
            auth::verify_pass(&acc.password_hash, "my-real-password"),
            "口令应已按 Argon2id 落库"
        );

        let resp2 = admin_init(
            State(state.clone()),
            Json(InitBody {
                user: "hacker".into(),
                pass: "evil-password".into(),
            }),
        )
        .await;
        assert_eq!(resp2.status(), StatusCode::CONFLICT);
        assert!(!has_any(&state) || crate::db::find_account_by_name(
            &state.db.lock().unwrap(),
            "hacker"
        )
        .unwrap()
        .is_none());
    }

    /// 公开端点：空用户名、控制字符、过短口令一律拒绝，且不留下任何账号。
    #[tokio::test]
    async fn rejects_garbage_init_input() {
        let (state, _dir) = tmp_state();
        for (user, pass) in [
            ("  ", "long-enough-pw"),
            ("adm\nin", "long-enough-pw"),
            ("admin", "short"),
        ] {
            let resp = admin_init(
                State(state.clone()),
                Json(InitBody {
                    user: user.into(),
                    pass: pass.into(),
                }),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{user:?} / {pass:?}");
        }
        assert!(!has_any(&state), "全部失败后库里不能有账号");
    }

    /// 任何账号都能登录后台页面：角色由服务端返回，页面据此收窄功能。
    #[tokio::test]
    async fn any_account_can_login_for_console() {
        let (state, _dir) = tmp_state();
        {
            let conn = state.db.lock().unwrap();
            crate::db::create_account(&conn, "admin", &auth::hash_pass("admin-pw-123"), true).unwrap();
            crate::db::create_account(&conn, "dmz", &auth::hash_pass("dmz-pw-1234"), false).unwrap();
        }
        let body = |u: &str, p: &str| {
            Json(LoginBody {
                user: u.into(),
                pass: p.into(),
            })
        };
        // 口令错 → 401
        let r = account_login(State(state.clone()), PeerAddr(None), Default::default(), body("admin", "wrong-pw-9")).await;
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        // 普通账号也能登录（后台展示「我的设备 / 改密码」）
        let r = account_login(State(state.clone()), PeerAddr(None), Default::default(), body("dmz", "dmz-pw-1234")).await;
        assert_eq!(r.status(), StatusCode::OK);
        // root → 200 + token
        let r = account_login(State(state.clone()), PeerAddr(None), Default::default(), body("admin", "admin-pw-123")).await;
        assert_eq!(r.status(), StatusCode::OK);
    }

    /// 令牌带着账号的角色：root 走管理数据面，普通账号只能走账号数据面。
    #[tokio::test]
    async fn token_carries_root_role() {
        let (state, _dir) = tmp_state();
        let (admin_token, user_token) = {
            let conn = state.db.lock().unwrap();
            let a = crate::db::create_account(&conn, "admin", &auth::hash_pass("admin-pw-123"), true).unwrap();
            let u = crate::db::create_account(&conn, "dmz", &auth::hash_pass("dmz-pw-1234"), false).unwrap();
            crate::db::issue_token(&conn, a, "tok-admin", None).unwrap();
            crate::db::issue_token(&conn, u, "tok-user", None).unwrap();
            ("tok-admin".to_string(), "tok-user".to_string())
        };
        let check = |tok: &str| {
            let conn = state.db.lock().unwrap();
            crate::db::account_for_token(&conn, tok)
                .unwrap()
                .map(|a| a.is_root)
        };
        assert_eq!(check(&admin_token), Some(true));
        assert_eq!(check(&user_token), Some(false));
    }

    /// CLI 重置密码：仅更新目标账号密码并失效其旧令牌，保留全部其他账号/设备/备份/剪贴板数据。
    #[test]
    fn cli_reset_password_preserves_all_other_data() {
        let (state, _dir) = tmp_state();
        let (root_id, user_id) = {
            let conn = state.db.lock().unwrap();
            let r = crate::db::create_account(&conn, "root", &auth::hash_pass("old-root-pw"), true).unwrap();
            let u = crate::db::create_account(&conn, "alice", &auth::hash_pass("alice-pw"), false).unwrap();
            crate::db::issue_token(&conn, r, "tok-root-old", None).unwrap();
            crate::db::issue_token(&conn, u, "tok-alice", Some("dev-1")).unwrap();
            crate::db::upsert_device(&conn, u, "dev-1", "Mac", "macos").unwrap();
            crate::db::upsert_profile(&conn, u, "dev-1", r#"{"version":1}"#).unwrap();
            crate::db::insert_clipboard_item(
                &conn, u, "dev-1", "Mac", "macos", "text", "e2ee:v1:abc", "aabb", 86400,
            ).unwrap();
            (r, u)
        };

        // root 密码不足 8 位被拒，原密码与旧令牌不变
        {
            let conn = state.db.lock().unwrap();
            assert!(reset_account_password(&conn, None, "short").is_err());
            assert!(crate::db::account_for_token(&conn, "tok-root-old").unwrap().is_some());
        }

        // 默认不传 username → 重置 root 密码
        {
            let conn = state.db.lock().unwrap();
            let acc = reset_account_password(&conn, None, "new-root-pass-99").unwrap();
            assert_eq!(acc.id, root_id);
            let refreshed = crate::db::find_account_by_id(&conn, root_id).unwrap().unwrap();
            assert!(auth::verify_pass(&refreshed.password_hash, "new-root-pass-99"));
            assert!(!auth::verify_pass(&refreshed.password_hash, "old-root-pw"));
            // root 旧令牌已失效
            assert!(crate::db::account_for_token(&conn, "tok-root-old").unwrap().is_none());
            // 其他账号的令牌、设备、配置备份、剪贴板原封不动
            assert!(crate::db::account_for_token(&conn, "tok-alice").unwrap().is_some());
            assert_eq!(crate::db::list_devices(&conn, user_id).unwrap().len(), 1);
            assert!(crate::db::get_profile(&conn, user_id, "dev-1").unwrap().is_some());
            assert_eq!(crate::db::count_clipboard_items(&conn, user_id).unwrap(), 1);
        }

        // 指定 --user alice 也能单独重置普通账号
        {
            let conn = state.db.lock().unwrap();
            let acc = reset_account_password(&conn, Some("alice"), "new-alice").unwrap();
            assert_eq!(acc.id, user_id);
            let refreshed = crate::db::find_account_by_id(&conn, user_id).unwrap().unwrap();
            assert!(auth::verify_pass(&refreshed.password_hash, "new-alice"));
            assert!(crate::db::account_for_token(&conn, "tok-alice").unwrap().is_none());
        }
    }
}
