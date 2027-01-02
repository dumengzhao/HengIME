//! 服务端集成测试（docs/SYNC-PLAN.md §5 全接口）。
//!
//! 每测试独立临时数据目录 + 库文件，起真实 axum 服务（ephemeral 端口），
//! 用 ureq 走完整 HTTP 协议栈（与客户端同路径）。
//!
//! 测试必须用 `flavor = "multi_thread"`：ureq 是阻塞式客户端，同步调用会占住
//! 当前线程；current-thread 运行时下被 spawn 的 axum::serve 任务永远得不到
//! 轮询，请求无人处理，测试死锁。

use std::io::Read;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use heng_server::api::{self, AppState};
use heng_server::{auth, db};

// ---- 测试夹具 ----

struct Server {
    base: String,
    data_dir: PathBuf,
}

async fn spawn_server() -> Server {
    // 秒级时间戳 + 进程内自增：并行测试之间不得共享同一个数据目录
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "heng-server-it-{}-{n}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let conn = db::open(&dir.join("test.db")).unwrap();
    let state = AppState::new(
        Arc::new(Mutex::new(conn)),
        Arc::new(dir.clone()),
        vec![],
    );
    let app = api::router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Server {
        base: format!("http://{addr}"),
        data_dir: dir,
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.data_dir);
    }
}

/// 请求的状态码；传输层错误直接 panic（测试里不应出现）。
fn code(res: Result<ureq::Response, ureq::Error>) -> u16 {
    match res {
        Ok(r) => r.status(),
        Err(ureq::Error::Status(c, _)) => c,
        Err(e) => panic!("传输层错误（非 HTTP 状态码）: {e}"),
    }
}

/// 直接往服务端的库灌一个**普通**客户端账号（管理接口才能建号，客户端接口
/// 不行）。管理员只能在空库时由 `/api/admin/init` 建出来。
fn seed_account(srv: &Server, username: &str, password: &str) {
    let conn = db::open(&srv.data_dir.join("test.db")).unwrap();
    let hash = auth::hash_pass(password);
    db::create_account(&conn, username, &hash, false).unwrap();
}

fn login(srv: &Server, user: &str, pass: &str) -> Result<String, u16> {
    let res = ureq::post(&format!("{}/api/auth/login", srv.base)).send_json(
        serde_json::json!({ "username": user, "password": pass }),
    );
    match res {
        Ok(r) => {
            let body: serde_json::Value = r.into_json().unwrap();
            Ok(body["token"].as_str().unwrap().to_string())
        }
        Err(ureq::Error::Status(c, _)) => Err(c),
        Err(e) => panic!("传输层错误: {e}"),
    }
}

/// 管理员登录：成功返回令牌（与客户端登录同一张表、同一个 `token` 表），
/// 失败返回服务端的错误说明。
/// 失败时 HTTP 是 **401**（退避锁定期是 429）——前端按状态码判断成败，
/// 200 + body.error 会被当成功放行，`admin_flow` 里有断言锁住这一点。
fn account_login(srv: &Server, user: &str, pass: &str) -> Result<String, String> {
    let res = ureq::post(&format!("{}/api/account/login", srv.base)).send_json(
        serde_json::json!({ "user": user, "pass": pass }),
    );
    match res {
        Ok(r) => {
            let body: serde_json::Value = r.into_json().unwrap();
            match body["token"].as_str() {
                Some(t) => Ok(t.to_string()),
                None => Err(body["error"].as_str().unwrap_or("登录失败").to_string()),
            }
        }
        Err(ureq::Error::Status(c, r)) => {
            let body: serde_json::Value = r.into_json().unwrap_or_default();
            Err(body["error"].as_str().unwrap_or(&format!("HTTP {c}")).to_string())
        }
        Err(e) => panic!("传输层错误: {e}"),
    }
}

/// 初始化管理员账号（空库时公开端点）。返回 init 的状态码。
fn admin_init(srv: &Server, user: &str, pass: &str) -> u16 {
    code(ureq::post(&format!("{}/api/admin/init", srv.base)).send_json(
        serde_json::json!({ "user": user, "pass": pass }),
    ))
}

fn api_json(srv: &Server, token: &str, path: &str) -> serde_json::Value {
    ureq::get(&format!("{}{path}", srv.base))
        .set("Authorization", &format!("Bearer {token}"))
        .call()
        .unwrap()
        .into_json()
        .unwrap()
}

/// 造一份最小合法快照（头部 + 一条词条）。
fn fake_snapshot(user_id: &str, tick: i64) -> Vec<u8> {
    format!(
        "# Rime user dictionary\n#@/db_name rime_ice\n#@/db_type userdb\n#@/rime_version 1.17.0\n#@/tick {tick}\n#@/user_id {user_id}\n你好 ni3hao3 c=1 d=1.0 t=1640000000\n"
    )
    .into_bytes()
}

// ---- 账号与鉴权 ----

#[tokio::test(flavor = "multi_thread")]
async fn login_rejects_bad_credentials_and_missing_token() {
    let srv = spawn_server().await;
    // 无账号时任何登录都失败（401，且不泄漏"用户不存在"）
    assert_eq!(login(&srv, "nobody", "whatever").unwrap_err(), 401);
    seed_account(&srv, "alice", "pass-alice");
    assert_eq!(login(&srv, "alice", "wrong").unwrap_err(), 401);
    assert!(login(&srv, "alice", "pass-alice").is_ok());
    // 无令牌
    assert_eq!(
        code(ureq::get(&format!("{}/api/devices", srv.base)).call()),
        401
    );
    // 错令牌
    assert_eq!(
        code(ureq::get(&format!("{}/api/devices", srv.base))
            .set("Authorization", "Bearer deadbeef")
            .call()),
        401
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn full_client_flow() {
    let srv = spawn_server().await;
    seed_account(&srv, "alice", "pass-alice");
    seed_account(&srv, "bob", "pass-bob");
    let ta = login(&srv, "alice", "pass-alice").unwrap();
    let tb = login(&srv, "bob", "pass-bob").unwrap();

    // 设备注册（upsert：重复注册不新增，display_name 更新）
    for _ in 0..2 {
        ureq::post(&format!("{}/api/devices", srv.base))
            .set("Authorization", &format!("Bearer {ta}"))
            .send_json(serde_json::json!({
                "installation_id": "windows-dmz-1A2B3C",
                "display_name": "台式机",
                "platform": "windows",
            }))
            .unwrap();
    }
    let devs = api_json(&srv, &ta, "/api/devices");
    assert_eq!(devs["devices"].as_array().unwrap().len(), 1);
    assert_eq!(devs["devices"][0]["installation_id"], "windows-dmz-1A2B3C");

    // 上传词库 → 自动归一化并合并入账号全端共享词库（_shared）
    let bytes = fake_snapshot("windows-dmz-1A2B3C", 42);
    let up = ureq::put(&format!(
        "{}/api/sync/file/windows-dmz-1A2B3C/rime_ice.userdb.txt",
        srv.base
    ))
    .set("Authorization", &format!("Bearer {ta}"))
    .send_bytes(&bytes)
    .unwrap();
    let up_body: serde_json::Value = up.into_json().unwrap();
    assert!(up_body["size"].as_u64().unwrap() > 0);
    assert_eq!(up_body["tick"], 42);
    assert_eq!(up_body["shared"], true);
    assert_eq!(up_body["sha256"].as_str().unwrap().len(), 64);

    // 再次上传：tick 更新为 43，合并进同一份账号共享词库
    let bytes2 = fake_snapshot("windows-dmz-1A2B3C", 43);
    let up2: serde_json::Value = ureq::put(&format!(
        "{}/api/sync/file/windows-dmz-1A2B3C/rime_ice.userdb.txt",
        srv.base
    ))
    .set("Authorization", &format!("Bearer {ta}"))
    .send_bytes(&bytes2)
    .unwrap()
    .into_json()
    .unwrap();
    assert_eq!(up2["tick"], 43);

    // manifest：包含虚拟 _shared 共享词库槽位 + 已注册设备
    let mf = api_json(&srv, &ta, "/api/sync/manifest");
    let shared_files = mf["shared_files"].as_array().unwrap();
    assert_eq!(shared_files.len(), 1);
    assert_eq!(shared_files[0]["tick"], 43);
    let devices = mf["devices"].as_array().unwrap();
    assert_eq!(devices[0]["installation_id"], "_shared");
    assert_eq!(devices[0]["files"][0]["tick"], 43);

    // 下载（通过 _shared 或本账号设备路径）：内容一致且保留词条与新 tick
    let mut got_shared = Vec::new();
    ureq::get(&format!(
        "{}/api/sync/file/_shared/rime_ice.userdb.txt",
        srv.base
    ))
    .set("Authorization", &format!("Bearer {ta}"))
    .call()
    .unwrap()
    .into_reader()
    .read_to_end(&mut got_shared)
    .unwrap();
    let got_text = String::from_utf8(got_shared.clone()).unwrap();
    assert!(got_text.contains("#@/tick\t43"));
    assert!(got_text.contains("你好 ni3hao3"));

    let mut got_dev = Vec::new();
    ureq::get(&format!(
        "{}/api/sync/file/windows-dmz-1A2B3C/rime_ice.userdb.txt",
        srv.base
    ))
    .set("Authorization", &format!("Bearer {ta}"))
    .call()
    .unwrap()
    .into_reader()
    .read_to_end(&mut got_dev)
    .unwrap();
    assert_eq!(got_dev, got_shared);

    // 下载不存在的快照 → 404
    assert_eq!(
        code(ureq::get(&format!(
            "{}/api/sync/file/windows-dmz-1A2B3C/nope.userdb.txt",
            srv.base
        ))
        .set("Authorization", &format!("Bearer {ta}"))
        .call()),
        404
    );

    // 非 userdb 文件名 → 400（*.custom.yaml 等不同步，SYNC-PLAN §1）
    assert_eq!(
        code(ureq::put(&format!(
            "{}/api/sync/file/windows-dmz-1A2B3C/weasel.custom.yaml",
            srv.base
        ))
        .set("Authorization", &format!("Bearer {ta}"))
        .send_bytes(b"foo: bar")),
        400
    );
    // 空文件名段 → 400
    assert_eq!(
        code(ureq::put(&format!(
            "{}/api/sync/file/windows-dmz-1A2B3C/.userdb.txt",
            srv.base
        ))
        .set("Authorization", &format!("Bearer {ta}"))
        .send_bytes(b"x")),
        400
    );
    // 空 body → 400
    assert_eq!(
        code(ureq::put(&format!(
            "{}/api/sync/file/windows-dmz-1A2B3C/x.userdb.txt",
            srv.base
        ))
        .set("Authorization", &format!("Bearer {ta}"))
        .send_bytes(b"")),
        400
    );

    // 跨账号隔离：bob 看不到 alice 的设备与快照
    assert_eq!(
        code(ureq::get(&format!(
            "{}/api/sync/file/windows-dmz-1A2B3C/rime_ice.userdb.txt",
            srv.base
        ))
        .set("Authorization", &format!("Bearer {tb}"))
        .call()),
        404
    );
    let bob_devs = api_json(&srv, &tb, "/api/devices");
    assert_eq!(bob_devs["devices"].as_array().unwrap().len(), 0);

    // 未注册设备上传 → 404
    assert_eq!(
        code(ureq::put(&format!(
            "{}/api/sync/file/macbook-x-998877/rime_ice.userdb.txt",
            srv.base
        ))
        .set("Authorization", &format!("Bearer {ta}"))
        .send_bytes(b"x")),
        404
    );

    // 解绑：快照消失、设备行留墓碑（删行的话下一轮注册就绑回来了）
    let un = ureq::delete(&format!(
        "{}/api/devices/windows-dmz-1A2B3C",
        srv.base
    ))
    .set("Authorization", &format!("Bearer {ta}"))
    .call()
    .unwrap();
    let un: serde_json::Value = un.into_json().unwrap();
    assert_eq!(un["purged"], false);
    let devs = api_json(&srv, &ta, "/api/devices");
    assert_eq!(devs["devices"].as_array().unwrap().len(), 1);
    assert!(devs["devices"][0]["revoked_at"].as_i64().is_some());
    assert!(!srv
        .data_dir
        .join("1/windows-dmz-1A2B3C/rime_ice.userdb.txt")
        .exists());
    // 解绑后这台设备再注册应被挡住
    assert_eq!(
        code(ureq::post(&format!("{}/api/devices", srv.base))
            .set("Authorization", &format!("Bearer {ta}"))
            .send_json(serde_json::json!({
                "installation_id": "windows-dmz-1A2B3C",
                "display_name": "desktop",
                "platform": "windows"
            }))),
        403
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn admin_flow() {
    let srv = spawn_server().await;

    // 未初始化：数据面 409（带 not_initialized），init-status 公开可查
    assert_eq!(
        code(ureq::get(&format!("{}/api/admin/users", srv.base)).call()),
        409
    );
    let st: serde_json::Value = ureq::get(&format!("{}/api/admin/init-status", srv.base))
        .call()
        .unwrap()
        .into_json()
        .unwrap();
    assert_eq!(st["initialized"], false);

    // 初始化：口令过短 → 400；正常 → 200；库里有账号后再 init 一律 409
    assert_eq!(admin_init(&srv, "admin", "short"), 400);
    assert_eq!(admin_init(&srv, "admin", "admin-root-pass"), 200);
    assert_eq!(admin_init(&srv, "admin", "another-pass"), 409);
    let st: serde_json::Value = ureq::get(&format!("{}/api/admin/init-status", srv.base))
        .call()
        .unwrap()
        .into_json()
        .unwrap();
    assert_eq!(st["initialized"], true);

    // 客户端账号照常建、照常登录——但非管理员令牌进不了管理数据面（403）
    seed_account(&srv, "carol", "user-pass");
    let tu = login(&srv, "carol", "user-pass").unwrap();
    // 普通账号的令牌（就是同步用的那个）访问管理数据面 → 403 not_root
    assert_eq!(
        code(ureq::get(&format!("{}/api/admin/users", srv.base))
            .set("Authorization", &format!("Bearer {tu}"))
            .call()),
        403
    );

    // 管理员登录：错口令必须 401（不能 200 + body.error，否则前端放行）
    assert_eq!(
        code(ureq::post(&format!("{}/api/account/login", srv.base)).send_json(
            serde_json::json!({ "user": "admin", "pass": "wrong-pass" })
        )),
        401
    );
    assert!(account_login(&srv, "admin", "wrong-pass").is_err());
    // 空 user/空口令同样 401
    assert_eq!(
        code(ureq::post(&format!("{}/api/account/login", srv.base)).send_json(
            serde_json::json!({ "user": "", "pass": "" })
        )),
        401
    );
    assert!(account_login(&srv, "admin", "admin-root-pass").is_ok());
    let ta = account_login(&srv, "admin", "admin-root-pass").unwrap();
    assert!(!ta.is_empty());

    // 用户列表：root 与普通账号同在这张表里，靠 is_root 区分
    let users = api_json(&srv, &ta, "/api/admin/users");
    let arr = users["users"].as_array().unwrap();
    assert_eq!(arr.len(), 2);
    let admin_row = arr.iter().find(|u| u["username"] == "admin").unwrap();
    assert_eq!(admin_row["is_root"], true);
    let carol_row = arr.iter().find(|u| u["username"] == "carol").unwrap();
    assert_eq!(carol_row["is_root"], false);

    // 新增用户 + 登录 + 同名冲突 + 过短密码
    ureq::post(&format!("{}/api/admin/users", srv.base))
        .set("Authorization", &format!("Bearer {ta}"))
        .send_json(serde_json::json!({ "username": "dave", "password": "pw-dave" }))
        .unwrap();
    assert!(login(&srv, "dave", "pw-dave").is_ok());
    assert_eq!(
        code(ureq::post(&format!("{}/api/admin/users", srv.base))
            .set("Authorization", &format!("Bearer {ta}"))
            .send_json(serde_json::json!({ "username": "dave", "password": "pw-dave" }))),
        409
    );
    assert_eq!(
        code(ureq::post(&format!("{}/api/admin/users", srv.base))
            .set("Authorization", &format!("Bearer {ta}"))
            .send_json(serde_json::json!({ "username": "eve", "password": "ab" }))),
        400
    );

    // 改客户端用户密码：旧令牌失效、新密码可登录
    let old_dave = login(&srv, "dave", "pw-dave").unwrap();
    ureq::post(&format!("{}/api/admin/users/dave/passwd", srv.base))
        .set("Authorization", &format!("Bearer {ta}"))
        .send_json(serde_json::json!({ "password": "pw-dave2" }))
        .unwrap();
    assert_eq!(
        code(ureq::get(&format!("{}/api/devices", srv.base))
            .set("Authorization", &format!("Bearer {old_dave}"))
            .call()),
        401
    );
    assert!(login(&srv, "dave", "pw-dave2").is_ok());

    // 设备列表（按账号）+ 强制解绑
    {
        let conn = db::open(&srv.data_dir.join("test.db")).unwrap();
        let carol = db::find_account_by_name(&conn, "carol").unwrap().unwrap();
        db::upsert_device(&conn, carol.id, "linux-hp-ABCDEF", "HP 主机", "linux").unwrap();
    }
    let devs = api_json(&srv, &ta, "/api/admin/devices");
    let arr = devs["devices"].as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["account"], "carol");
    ureq::delete(&format!(
        "{}/api/admin/devices/linux-hp-ABCDEF",
        srv.base
    ))
    .set("Authorization", &format!("Bearer {ta}"))
    .call()
    .unwrap();
    let devs = api_json(&srv, &ta, "/api/admin/devices");
    // 删数据不是删记录：行留着当墓碑，否则那台设备下一轮同步就把自己绑回来了
    let row = devs["devices"].as_array().unwrap().iter()
        .find(|d| d["installation_id"] == "linux-hp-ABCDEF").unwrap();
    assert!(row["revoked_at"].as_i64().is_some(), "删数据要同时断开");
    assert_eq!(row["file_count"], 0);

    // 改 root 自己的密码：验旧口令、新口令强度、旧 JWT 立即失效
    assert_eq!(
        code(ureq::post(&format!("{}/api/account/password", srv.base))
            .set("Authorization", &format!("Bearer {ta}"))
            .send_json(serde_json::json!({ "old_pass": "wrong", "new_pass": "new-root-pass" }))),
        400
    );
    assert_eq!(
        code(ureq::post(&format!("{}/api/account/password", srv.base))
            .set("Authorization", &format!("Bearer {ta}"))
            .send_json(serde_json::json!({ "old_pass": "admin-root-pass", "new_pass": "short" }))),
        400
    );
    ureq::post(&format!("{}/api/account/password", srv.base))
        .set("Authorization", &format!("Bearer {ta}"))
        .send_json(serde_json::json!({ "old_pass": "admin-root-pass", "new_pass": "new-root-pass" }))
        .unwrap();
    // 旧 JWT 失效；新口令可登录
    assert_eq!(
        code(ureq::get(&format!("{}/api/admin/users", srv.base))
            .set("Authorization", &format!("Bearer {ta}"))
            .call()),
        401
    );
    let ta2 = account_login(&srv, "admin", "new-root-pass").unwrap();
    assert!(!ta2.is_empty());

    // 管理员账号不能被这两个入口改口令/删除（否则后台会永久锁死或绕过旧口令）
    assert_eq!(
        code(ureq::post(&format!("{}/api/admin/users/admin/passwd", srv.base))
            .set("Authorization", &format!("Bearer {ta2}"))
            .send_json(serde_json::json!({ "password": "whatever-pw" }))),
        400
    );
    assert_eq!(
        code(ureq::delete(&format!("{}/api/admin/users/admin", srv.base))
            .set("Authorization", &format!("Bearer {ta2}"))
            .call()),
        400
    );

    // 删除用户（级联：令牌、设备、快照、文件）
    ureq::delete(&format!("{}/api/admin/users/dave", srv.base))
        .set("Authorization", &format!("Bearer {ta2}"))
        .call()
        .unwrap();
    assert_eq!(login(&srv, "dave", "pw-dave2").unwrap_err(), 401);
}

/// 客户端登录与管理端同一套按源 IP 退避：4 次失败后成功登录会清零；
/// 连续 5 次失败上锁，锁定期内正确口令也回 429（不再做 Argon2）。
/// 退避表在 AppState 里，每个测试独立一份，不会互相锁死。
#[tokio::test(flavor = "multi_thread")]
async fn client_login_throttles_repeated_failures() {
    let srv = spawn_server().await;
    seed_account(&srv, "alice", "pass-alice");
    for _ in 0..4 {
        assert_eq!(login(&srv, "alice", "wrong").unwrap_err(), 401);
    }
    assert!(
        login(&srv, "alice", "pass-alice").is_ok(),
        "成功登录要把失败计数清零"
    );
    for _ in 0..5 {
        assert_eq!(login(&srv, "alice", "wrong").unwrap_err(), 401);
    }
    assert_eq!(
        login(&srv, "alice", "pass-alice").unwrap_err(),
        429,
        "满 5 次失败后进入锁定期"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn admin_page_served_without_auth() {
    let srv = spawn_server().await;
    let res = ureq::get(&format!("{}/admin", srv.base)).call().unwrap();
    assert_eq!(res.status(), 200);
    assert!(res.header("content-type").unwrap().starts_with("text/html"));
    let html = res.into_string().unwrap();
    // 三态页面：初始化卡片 + 登录卡片 + 数据面
    assert!(html.contains("/api/admin/init-status"));
    assert!(html.contains("/api/admin/init"));
    assert!(html.contains("/api/account/login"));
    assert!(html.contains("账号登录"));
}

/// 登录时带上 installation_id（core `configure()` 就是这么发的）。
fn login_with_device(srv: &Server, user: &str, pass: &str, id: &str) -> u16 {
    code(ureq::post(&format!("{}/api/auth/login", srv.base)).send_json(
        serde_json::json!({ "username": user, "password": pass, "installation_id": id }),
    ))
}

fn register_device(srv: &Server, token: &str, id: &str) -> u16 {
    code(ureq::post(&format!("{}/api/devices", srv.base))
        .set("Authorization", &format!("Bearer {token}"))
        .send_json(serde_json::json!({
            "installation_id": id, "display_name": "测试机", "platform": "windows"
        })))
}

/// 带 installation_id 登录并拿回令牌（令牌会绑定到这台设备）。
fn login_token_with_device(srv: &Server, user: &str, pass: &str, id: &str) -> Result<String, u16> {
    let res = ureq::post(&format!("{}/api/auth/login", srv.base)).send_json(
        serde_json::json!({ "username": user, "password": pass, "installation_id": id }),
    );
    match res {
        Ok(r) => {
            let body: serde_json::Value = r.into_json().unwrap();
            Ok(body["token"].as_str().unwrap().to_string())
        }
        Err(ureq::Error::Status(c, _)) => Err(c),
        Err(e) => panic!("传输层错误: {e}"),
    }
}

/// 模拟输入法打开后台：用同步令牌换一枚不绑定设备的后台会话令牌。
fn admin_session_token(srv: &Server, token: &str) -> Result<String, u16> {
    let res = ureq::post(&format!("{}/api/account/session", srv.base))
        .set("Authorization", &format!("Bearer {token}"))
        .call();
    match res {
        Ok(r) => {
            let body: serde_json::Value = r.into_json().unwrap();
            Ok(body["token"].as_str().unwrap().to_string())
        }
        Err(ureq::Error::Status(c, _)) => Err(c),
        Err(e) => panic!("传输层错误: {e}"),
    }
}

/// 断开设备：它自己回不来（注册 / 上传都 403 `device_revoked`），只有在这台
/// 设备上重新登录（带 installation_id）才恢复绑定；槽位与快照在断开期间保留。
#[tokio::test(flavor = "multi_thread")]
async fn revoke_kicks_device_and_only_relogin_rebinds() {
    let srv = spawn_server().await;
    admin_init(&srv, "admin", "admin-root-pass");
    let ta = account_login(&srv, "admin", "admin-root-pass").unwrap();

    ureq::post(&format!("{}/api/admin/users", srv.base))
        .set("Authorization", &format!("Bearer {ta}"))
        .send_json(serde_json::json!({ "username": "dora", "password": "pw-dora" }))
        .unwrap();
    let did = "win-dora-AB12CD";
    // 真实客户端登录都带 installation_id —— 令牌会绑到这台设备，断开时一并作废
    let tok = login_token_with_device(&srv, "dora", "pw-dora", did).unwrap();
    assert_eq!(register_device(&srv, &tok, did), 200);

    // 写一份快照进槽位（材料够验证「断开不影响已有快照」）
    let put = |tok: &str| {
        code(ureq::put(&format!("{}/api/sync/file/{did}/rime_ice.userdb.txt", srv.base))
            .set("Authorization", &format!("Bearer {tok}"))
            .send_bytes(&fake_snapshot("x", 3)))
    };
    assert_eq!(put(&tok), 200);

    // 管理端断开
    ureq::post(&format!("{}/api/admin/devices/{did}/revoke", srv.base))
        .set("Authorization", &format!("Bearer {ta}"))
        .call()
        .unwrap();
    let devs = api_json(&srv, &ta, "/api/admin/devices");
    let row = devs["devices"].as_array().unwrap().iter()
        .find(|d| d["installation_id"] == did).unwrap();
    assert!(row["revoked_at"].as_i64().is_some(), "断开后列表要带 revoked_at");

    // 断开 = 这台设备的同步令牌一并作废：旧令牌直接 401（客户端据此清本地令牌）
    assert_eq!(put(&tok), 401, "断开后旧令牌不能再写槽位");
    assert_eq!(
        code(ureq::get(&format!("{}/api/devices", srv.base))
            .set("Authorization", &format!("Bearer {tok}"))
            .call()),
        401,
        "同步令牌随设备一起作废"
    );

    // 断开期间账号共享词库仍在（只踢下线，不删共享词库）——用一枚新的账号令牌看清单
    let reader = login(&srv, "dora", "pw-dora").unwrap();
    let manifest = api_json(&srv, &reader, "/api/sync/manifest");
    assert_eq!(manifest["shared_files"].as_array().unwrap().len(), 1);
    assert!(manifest["devices"]
        .as_array()
        .unwrap()
        .iter()
        .any(|d| d["installation_id"] == "_shared"));

    // 只登录（不带 installation_id）不解绑；注册仍收到 403 device_revoked
    let tok2 = login(&srv, "dora", "pw-dora").unwrap();
    match ureq::post(&format!("{}/api/devices", srv.base))
        .set("Authorization", &format!("Bearer {tok2}"))
        .send_json(serde_json::json!({
            "installation_id": did, "display_name": "测试机", "platform": "windows"
        }))
    {
        Err(ureq::Error::Status(c, r)) => {
            assert_eq!(c, 403);
            let body: serde_json::Value = r.into_json().unwrap();
            assert_eq!(body["code"], "device_revoked", "客户端靠这个码清令牌");
        }
        other => panic!("注册应当被拒，实际 {other:?}"),
    }

    // 带 installation_id 登录 → 恢复绑定
    assert_eq!(login_with_device(&srv, "dora", "pw-dora", did), 200);
    let tok3 = login(&srv, "dora", "pw-dora").unwrap();
    assert_eq!(register_device(&srv, &tok3, did), 200, "重新登录后可以再绑");
    assert_eq!(put(&tok3), 200);

    // 删除数据：快照清空 + 断开，但**设备记录留着** —— 删了行那台设备下一轮
    // 同步就会作为新设备重新注册，「断开」等于没做
    ureq::delete(&format!("{}/api/admin/devices/{did}", srv.base))
        .set("Authorization", &format!("Bearer {ta}"))
        .call()
        .unwrap();
    let devs = api_json(&srv, &ta, "/api/admin/devices");
    let row = devs["devices"].as_array().unwrap().iter()
        .find(|d| d["installation_id"] == did).expect("记录必须还在");
    assert!(row["revoked_at"].as_i64().is_some(), "删数据也要断开");
    assert_eq!(row["file_count"], 0, "快照要删掉");
    assert_eq!(put(&tok3), 403, "删数据后不能继续上传");
    assert_eq!(register_device(&srv, &tok3, did), 403, "也不能自己绑回来");

    // 移除记录（purge）：行没了 → 那台设备下次同步作为新设备重新注册
    ureq::delete(&format!("{}/api/admin/devices/{did}?purge=1", srv.base))
        .set("Authorization", &format!("Bearer {ta}"))
        .call()
        .unwrap();
    let devs = api_json(&srv, &ta, "/api/admin/devices");
    assert!(devs["devices"].as_array().unwrap().is_empty());
    assert_eq!(register_device(&srv, &tok3, did), 200, "移除记录后可以重新绑");
}
/// 后台会话令牌与同步令牌分离：用后台令牌断开本机时，同步令牌被删（401），
/// 后台会话仍能继续管理 —— 设置页「管理后台」先换令牌正是为了这个。
#[tokio::test(flavor = "multi_thread")]
async fn admin_session_token_survives_revoking_its_own_device() {
    let srv = spawn_server().await;
    admin_init(&srv, "admin", "admin-root-pass");
    let did = "linux-me-0A1B2C";
    let sync = login_token_with_device(&srv, "admin", "admin-root-pass", did).unwrap();
    assert_eq!(register_device(&srv, &sync, did), 200);
    // 后台用另一枚令牌（不绑定设备）
    let console = admin_session_token(&srv, &sync).unwrap();
    assert_eq!(
        code(ureq::get(&format!("{}/api/admin/users", srv.base))
            .set("Authorization", &format!("Bearer {console}"))
            .call()),
        200
    );
    // 用后台令牌断开本机
    assert_eq!(
        code(ureq::post(&format!("{}/api/admin/devices/{did}/revoke", srv.base))
            .set("Authorization", &format!("Bearer {console}"))
            .call()),
        200
    );
    // 同步令牌立刻失效，后台会话不受影响
    assert_eq!(
        code(ureq::get(&format!("{}/api/devices", srv.base))
            .set("Authorization", &format!("Bearer {sync}"))
            .call()),
        401,
        "同步令牌要随设备一起作废"
    );
    assert_eq!(
        code(ureq::get(&format!("{}/api/admin/users", srv.base))
            .set("Authorization", &format!("Bearer {console}"))
            .call()),
        200,
        "后台会话不能被自己踢掉"
    );
    let devs = api_json(&srv, &console, "/api/admin/devices");
    let row = devs["devices"].as_array().unwrap().iter()
        .find(|d| d["installation_id"] == did).unwrap();
    assert!(row["revoked_at"].as_i64().is_some());
}

/// 普通账号的后台：只看自己的设备、能踢自己的设备/改自己的口令；
/// root 专属接口一律 403。
#[tokio::test(flavor = "multi_thread")]
async fn user_console_is_limited_to_own_account() {
    let srv = spawn_server().await;
    admin_init(&srv, "admin", "admin-root-pass");
    seed_account(&srv, "alice", "pw-alice");
    seed_account(&srv, "bob", "pw-bob");

    // 普通账号登录后台，角色由服务端返回
    let ta = account_login(&srv, "alice", "pw-alice").unwrap();
    let me = api_json(&srv, &ta, "/api/account/me");
    assert_eq!(me["username"], "alice");
    assert_eq!(me["is_root"], false);

    // root 专属数据面：令牌有效但没权限 → 403 not_root
    for path in ["/api/admin/users", "/api/admin/devices", "/api/admin/stats"] {
        assert_eq!(
            code(ureq::get(&format!("{}{}", srv.base, path))
                .set("Authorization", &format!("Bearer {ta}"))
                .call()),
            403,
            "{path}"
        );
    }

    // 设备列表只包含自己的（bob 那台看不到）
    let alice_sync = login_token_with_device(&srv, "alice", "pw-alice", "linux-a-AA11").unwrap();
    let bob_sync = login_token_with_device(&srv, "bob", "pw-bob", "linux-b-BB22").unwrap();
    assert_eq!(register_device(&srv, &alice_sync, "linux-a-AA11"), 200);
    assert_eq!(register_device(&srv, &bob_sync, "linux-b-BB22"), 200);
    let devs = api_json(&srv, &ta, "/api/devices");
    let ids: Vec<&str> = devs["devices"].as_array().unwrap().iter()
        .map(|d| d["installation_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["linux-a-AA11"]);

    // 自己的 console 令牌踢自己的设备：同步令牌作废，console 还活着
    let console = admin_session_token(&srv, &ta).unwrap();
    assert_eq!(
        code(ureq::post(&format!("{}/api/devices/linux-a-AA11/revoke", srv.base))
            .set("Authorization", &format!("Bearer {console}"))
            .call()),
        200
    );
    assert_eq!(
        code(ureq::get(&format!("{}/api/devices", srv.base))
            .set("Authorization", &format!("Bearer {alice_sync}"))
            .call()),
        401
    );
    assert_eq!(
        code(ureq::get(&format!("{}/api/account/me", srv.base))
            .set("Authorization", &format!("Bearer {console}"))
            .call()),
        200
    );

    // 动别人的设备：找不到（按本账号作用域查）
    assert_eq!(
        code(ureq::post(&format!("{}/api/devices/linux-b-BB22/revoke", srv.base))
            .set("Authorization", &format!("Bearer {console}"))
            .call()),
        404
    );

    // 改自己的口令：全部令牌失效，新口令可登录
    ureq::post(&format!("{}/api/account/password", srv.base))
        .set("Authorization", &format!("Bearer {console}"))
        .send_json(serde_json::json!({ "old_pass": "pw-alice", "new_pass": "pw-alice-2" }))
        .unwrap();
    assert_eq!(
        code(ureq::get(&format!("{}/api/account/me", srv.base))
            .set("Authorization", &format!("Bearer {console}"))
            .call()),
        401
    );
    assert!(account_login(&srv, "alice", "pw-alice-2").is_ok());

    // root 能看到全站
    let tr = account_login(&srv, "admin", "admin-root-pass").unwrap();
    let me = api_json(&srv, &tr, "/api/account/me");
    assert_eq!(me["is_root"], true);
    assert_eq!(
        code(ureq::get(&format!("{}/api/admin/users", srv.base))
            .set("Authorization", &format!("Bearer {tr}"))
            .call()),
        200
    );
}


/// 设备配置备份：每设备一份、账号内隔离、可覆盖/删除；彻底移除设备记录时一并删。
#[tokio::test(flavor = "multi_thread")]
async fn device_profiles_are_per_device_and_scoped_to_account() {
    let srv = spawn_server().await;
    admin_init(&srv, "admin", "admin-root-pass");
    seed_account(&srv, "alice", "pw-alice");
    seed_account(&srv, "bob", "pw-bob");
    let ta = account_login(&srv, "alice", "pw-alice").unwrap();
    let tb = account_login(&srv, "bob", "pw-bob").unwrap();
    let id = "linux-a-AA11";
    let sync = login_token_with_device(&srv, "alice", "pw-alice", id).unwrap();
    assert_eq!(register_device(&srv, &sync, id), 200);

    let body = serde_json::json!({
        "version": 1,
        "files": { "weasel.custom.yaml": "patch:\n  style:\n    font_point_size: 18\n" },
        "open_mode": "window"
    })
    .to_string();
    assert_eq!(
        code(ureq::put(&format!("{}/api/account/profiles/{id}", srv.base))
            .set("Authorization", &format!("Bearer {ta}"))
            .send_string(&body)),
        200
    );

    // 取回内容原样（服务端只存 JSON 文本）
    let got = api_json(&srv, &ta, &format!("/api/account/profiles/{id}"));
    assert_eq!(got["version"], 1);
    assert!(got["files"]["weasel.custom.yaml"].as_str().unwrap().contains("font_point_size: 18"));

    // if_absent=1：已有备份时不覆盖（防固定硬件 ID 设备重装登录后被空白本地配置盖掉）
    let skip_res: serde_json::Value = ureq::put(&format!(
        "{}/api/account/profiles/{id}?if_absent=1",
        srv.base
    ))
    .set("Authorization", &format!("Bearer {ta}"))
    .send_string(r#"{"version":1,"files":{}}"#)
    .unwrap()
    .into_json()
    .unwrap();
    assert_eq!(skip_res["skipped"], true);
    let still = api_json(&srv, &ta, &format!("/api/account/profiles/{id}"));
    assert!(
        still["files"]["weasel.custom.yaml"]
            .as_str()
            .unwrap()
            .contains("font_point_size: 18"),
        "if_absent=1 不得覆盖已有备份"
    );

    // 列表带设备名与大小
    let list = api_json(&srv, &ta, "/api/account/profiles");
    let arr = list["profiles"].as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["installation_id"], id);
    assert_eq!(arr[0]["display_name"], "测试机");
    assert!(arr[0]["size"].as_i64().unwrap() > 0);

    // 账号隔离：bob 看不到 alice 的备份
    assert_eq!(
        code(ureq::get(&format!("{}/api/account/profiles/{id}", srv.base))
            .set("Authorization", &format!("Bearer {tb}"))
            .call()),
        404
    );

    // 非法 JSON 拒收
    assert_eq!(
        code(ureq::put(&format!("{}/api/account/profiles/{id}", srv.base))
            .set("Authorization", &format!("Bearer {ta}"))
            .send_string("not json")),
        400
    );

    // 删除备份
    assert_eq!(
        code(ureq::delete(&format!("{}/api/account/profiles/{id}", srv.base))
            .set("Authorization", &format!("Bearer {ta}"))
            .call()),
        200
    );
    assert_eq!(
        code(ureq::get(&format!("{}/api/account/profiles/{id}", srv.base))
            .set("Authorization", &format!("Bearer {ta}"))
            .call()),
        404
    );

    // 彻底移除设备记录（purge）时连备份一起删
    assert_eq!(
        code(ureq::put(&format!("{}/api/account/profiles/{id}", srv.base))
            .set("Authorization", &format!("Bearer {ta}"))
            .send_string(&body)),
        200
    );
    let tr = account_login(&srv, "admin", "admin-root-pass").unwrap();
    ureq::delete(&format!("{}/api/admin/devices/{id}?purge=1", srv.base))
        .set("Authorization", &format!("Bearer {tr}"))
        .call()
        .unwrap();
    assert_eq!(
        code(ureq::get(&format!("{}/api/account/profiles/{id}", srv.base))
            .set("Authorization", &format!("Bearer {ta}"))
            .call()),
        404
    );
}

/// `GET /api/admin/stats` —— 顶栏实时状态聚合。
///
/// 验证点：
/// - 未初始化时 409（被 admin_auth 中间件拦下，与其他数据面同行为）
/// - 普通账号 token 访问 → 403（系统面要求 is_root）
/// - 管理员 token 访问 → 4 个数 schema 正确；online / active_24h 阈值生效
/// - 空库 → 4 个数全为 0
#[tokio::test(flavor = "multi_thread")]
async fn admin_stats_endpoint() {
    let srv = spawn_server().await;
    let st: serde_json::Value = ureq::get(&format!("{}/api/admin/init-status", srv.base))
        .call()
        .unwrap()
        .into_json()
        .unwrap();
    assert_eq!(st["initialized"], false);
    // 未初始化：所有管理数据面一律 409
    assert_eq!(
        code(ureq::get(&format!("{}/api/admin/stats", srv.base)).call()),
        409
    );

    admin_init(&srv, "admin", "admin-root-pass");
    let ta = account_login(&srv, "admin", "admin-root-pass").unwrap();

    // 客户端账号：建、登
    seed_account(&srv, "carol", "user-pass");
    let tu = login(&srv, "carol", "user-pass").unwrap();
    // 客户端 token 访问管理数据面 → 403（令牌有效但不是管理员）
    assert_eq!(
        code(ureq::get(&format!("{}/api/admin/stats", srv.base))
            .set("Authorization", &format!("Bearer {tu}"))
            .call()),
        403
    );

    // 空库：4 个数全 0
    let stats = api_json(&srv, &ta, "/api/admin/stats");
    for k in ["total_devices", "online_devices", "active_24h", "total_size_bytes"] {
        assert_eq!(stats[k].as_i64().unwrap(), 0, "field {k} 应为 0");
    }

    // 造两台设备：carol 的 win 设备（recent，online+active 24h），
    // dave 的旧设备（很老，offline 且不在 24h 内）
    {
        let conn = db::open(&srv.data_dir.join("test.db")).unwrap();
        let carol = db::find_account_by_name(&conn, "carol").unwrap().unwrap();
        let carol_dev = db::upsert_device(
            &conn, carol.id, "win-dmz-1A2B3C", "DMZ Win 主机", "windows",
        )
        .unwrap();
        let now = db::now_unix();
        // last_sync_at 设到 1h 前（应计入 24h 活跃）
        conn.execute(
            "UPDATE device SET last_sync_at = ?1 WHERE id = ?2",
            rusqlite::params![now - 3_600, carol_dev],
        )
        .unwrap();

        // 第二台账号：dave
        db::create_account(&conn, "dave", &auth::hash_pass("pw-dave"), false).unwrap();
        let dave = db::find_account_by_name(&conn, "dave").unwrap().unwrap();
        let dave_dev = db::upsert_device(
            &conn, dave.id, "old-mac-OLDOLD", "旧 Mac", "macos",
        )
        .unwrap();
        // 改 last_seen_at 与 last_sync_at 到 2 天前（都不应计入）
        conn.execute(
            "UPDATE device SET last_seen_at = ?1, last_sync_at = ?1 WHERE id = ?2",
            rusqlite::params![now - 172_800, dave_dev],
        )
        .unwrap();
    }

    let stats = api_json(&srv, &ta, "/api/admin/stats");
    assert_eq!(stats["total_devices"], 2, "两台设备");
    assert_eq!(stats["online_devices"], 1, "只有 carol 5min 内活跃");
    assert_eq!(stats["active_24h"], 1, "只有 carol 24h 内同步过");
    assert_eq!(stats["total_size_bytes"], 0, "没造快照文件");

    // 普通账号自己的轻量统计：只看自己设备与自己的剪贴板条数
    let carol_stats = api_json(&srv, &tu, "/api/account/stats");
    assert_eq!(carol_stats["user"], "carol");
    assert_eq!(carol_stats["total_devices"], 1);
    assert_eq!(carol_stats["online_devices"], 1);
    assert_eq!(carol_stats["clipboard_count"], 0);

    // 断开 carol 的在线设备后，online_devices 立即降为 0（不再误算为在线）
    ureq::post(&format!(
        "{}/api/admin/devices/win-dmz-1A2B3C/revoke?account=carol",
        srv.base
    ))
    .set("Authorization", &format!("Bearer {ta}"))
    .call()
    .unwrap();
    let stats_after = api_json(&srv, &ta, "/api/admin/stats");
    assert_eq!(stats_after["online_devices"], 0, "已断开设备不得计入在线数");
}

/// 跨设备剪贴板全流程：推送、去重、增量拉取、长轮询即时唤醒、置顶、清空非置顶、
/// 跨账号隔离、被断开设备拒绝。
#[tokio::test(flavor = "multi_thread")]
async fn clipboard_sync_flow() {
    let srv = spawn_server().await;
    admin_init(&srv, "admin", "admin-root-pass");
    let ta = account_login(&srv, "admin", "admin-root-pass").unwrap();
    seed_account(&srv, "alice", "pw-alice");
    seed_account(&srv, "bob", "pw-bob");
    let tok_a = login(&srv, "alice", "pw-alice").unwrap();
    let tok_b = login(&srv, "bob", "pw-bob").unwrap();

    // 未授权拒绝
    assert_eq!(
        code(ureq::get(&format!("{}/api/clipboard", srv.base)).call()),
        401
    );

    // 推送密文条目
    let p1: serde_json::Value = ureq::post(&format!("{}/api/clipboard", srv.base))
        .set("Authorization", &format!("Bearer {tok_a}"))
        .send_json(serde_json::json!({
            "installation_id": "macos-mbp-112233",
            "device_name": "MacBook Pro",
            "platform": "macos",
            "kind": "text",
            "content": "e2ee:v1:cipher-one",
            "content_hash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        }))
        .unwrap()
        .into_json()
        .unwrap();
    assert_eq!(p1["deduped"], false);
    let id1 = p1["item"]["id"].as_i64().unwrap();
    assert!(p1["item"]["expires_at"].as_i64().is_some());

    // 重复内容 hash 命中去重，不递增 id
    let p1_dup: serde_json::Value = ureq::post(&format!("{}/api/clipboard", srv.base))
        .set("Authorization", &format!("Bearer {tok_a}"))
        .send_json(serde_json::json!({
            "installation_id": "android-px-445566",
            "device_name": "Pixel",
            "platform": "android",
            "kind": "text",
            "content": "e2ee:v1:cipher-one-reencrypted",
            "content_hash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        }))
        .unwrap()
        .into_json()
        .unwrap();
    assert_eq!(p1_dup["deduped"], true);
    assert_eq!(p1_dup["item"]["id"].as_i64().unwrap(), id1);

    // 跨账号隔离：bob 看不到 alice 的记录
    let bob_list = api_json(&srv, &tok_b, "/api/clipboard");
    assert_eq!(bob_list["items"].as_array().unwrap().len(), 0);
    assert_eq!(
        code(ureq::delete(&format!("{}/api/clipboard/{id1}", srv.base))
            .set("Authorization", &format!("Bearer {tok_b}"))
            .call()),
        404
    );

    // 长轮询实时唤醒：子线程等待 since_id=id1，主线程 120ms 后推送 id2，应瞬间唤醒
    let poll_base = srv.base.clone();
    let poll_tok = tok_a.clone();
    let t0 = std::time::Instant::now();
    let poller = std::thread::spawn(move || {
        ureq::get(&format!(
            "{poll_base}/api/clipboard/poll?since_id={id1}&timeout=10"
        ))
        .set("Authorization", &format!("Bearer {poll_tok}"))
        .call()
        .unwrap()
        .into_json::<serde_json::Value>()
        .unwrap()
    });
    std::thread::sleep(std::time::Duration::from_millis(120));
    let p2: serde_json::Value = ureq::post(&format!("{}/api/clipboard", srv.base))
        .set("Authorization", &format!("Bearer {tok_a}"))
        .send_json(serde_json::json!({
            "installation_id": "android-px-445566",
            "device_name": "Pixel",
            "platform": "android",
            "kind": "text",
            "content": "e2ee:v1:cipher-two",
            "content_hash": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
        }))
        .unwrap()
        .into_json()
        .unwrap();
    let id2 = p2["item"]["id"].as_i64().unwrap();
    assert!(id2 > id1);

    let poll_res = poller.join().unwrap();
    assert!(
        t0.elapsed() < std::time::Duration::from_secs(3),
        "长轮询应由广播立即唤醒，而非等满 timeout"
    );
    assert_eq!(poll_res["changed"], true);
    assert_eq!(poll_res["items"].as_array().unwrap().len(), 1);
    assert_eq!(poll_res["items"][0]["id"].as_i64().unwrap(), id2);

    // 置顶 id1 → 清空非置顶 → 仅剩 id1
    ureq::post(&format!("{}/api/clipboard/{id1}/pin", srv.base))
        .set("Authorization", &format!("Bearer {tok_a}"))
        .send_json(serde_json::json!({ "pinned": true }))
        .unwrap();
    let cleared: serde_json::Value = ureq::delete(&format!("{}/api/clipboard", srv.base))
        .set("Authorization", &format!("Bearer {tok_a}"))
        .call()
        .unwrap()
        .into_json()
        .unwrap();
    assert_eq!(cleared["deleted"], 1);
    let list_after = api_json(&srv, &tok_a, "/api/clipboard");
    assert_eq!(list_after["items"].as_array().unwrap().len(), 1);
    assert_eq!(list_after["items"][0]["id"].as_i64().unwrap(), id1);
    assert_eq!(list_after["items"][0]["pinned"], true);
    assert!(list_after["items"][0]["expires_at"].is_null());

    // 断开设备后禁止继续推送剪贴板（403 device_revoked）
    assert_eq!(register_device(&srv, &tok_a, "macos-mbp-112233"), 200);
    ureq::post(&format!("{}/api/admin/devices/macos-mbp-112233/revoke", srv.base))
        .set("Authorization", &format!("Bearer {ta}"))
        .call()
        .unwrap();
    assert_eq!(
        code(ureq::post(&format!("{}/api/clipboard", srv.base))
            .set("Authorization", &format!("Bearer {tok_a}"))
            .send_json(serde_json::json!({
                "installation_id": "macos-mbp-112233",
                "device_name": "MacBook Pro",
                "platform": "macos",
                "kind": "text",
                "content": "e2ee:v1:blocked",
                "content_hash": "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
            }))),
        403
    );

    // 超限拒绝（413）
    let huge = "A".repeat(400 * 1024);
    assert_eq!(
        code(ureq::post(&format!("{}/api/clipboard", srv.base))
            .set("Authorization", &format!("Bearer {tok_a}"))
            .send_json(serde_json::json!({
                "installation_id": "web-admin",
                "device_name": "Web",
                "platform": "web",
                "kind": "text",
                "content": huge,
                "content_hash": "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd"
            }))),
        413
    );
}

/// 审查修复回归覆盖：
/// - 带首尾空格的密码在初始化、登录、改密间保持原样（不静默 trim 导致锁死）
/// - `POST /api/account/logout` 精确注销当前会话令牌且不影响其他令牌
/// - 多账号共享同一 `installation_id` 时，root 必须按 `?account=` 定位（未指定报 409）
/// - `PUT /api/account/profiles/{id}` 拦截已断开设备、限制单账号上限、列表按 UTF-8 字节数计大小
/// - `POST /api/account/password` 对连续错旧密码实施退避锁定
#[tokio::test(flavor = "multi_thread")]
async fn security_and_session_hardening() {
    let srv = spawn_server().await;

    // 1. 含首尾空格的密码：初始化后原样登录成功
    let spaced_pw = " root-pass-1 ";
    admin_init(&srv, "admin", spaced_pw);
    let tr1 = account_login(&srv, "admin", spaced_pw).expect("原样密码必须能登录");
    let tr2 = account_login(&srv, "admin", spaced_pw).expect("第二枚会话令牌");

    // 2. logout 只注销 tr1，不影响 tr2
    assert_eq!(
        code(ureq::post(&format!("{}/api/account/logout", srv.base))
            .set("Authorization", &format!("Bearer {tr1}"))
            .call()),
        200
    );
    assert_eq!(
        code(ureq::get(&format!("{}/api/account/me", srv.base))
            .set("Authorization", &format!("Bearer {tr1}"))
            .call()),
        401,
        "logout 后该令牌必须立即失效"
    );
    assert_eq!(
        code(ureq::get(&format!("{}/api/account/me", srv.base))
            .set("Authorization", &format!("Bearer {tr2}"))
            .call()),
        200,
        "另一枚会话令牌应保持有效"
    );

    // 3. 多账号共享同一 installation_id：不指定 account 返回 409，指定后精准作用于目标账号
    seed_account(&srv, "alice", "pw-alice");
    seed_account(&srv, "bob", "pw-bob");
    let shared_id = "shared-host-AABBCC";
    let ta_sync = login_token_with_device(&srv, "alice", "pw-alice", shared_id).unwrap();
    let tb_sync = login_token_with_device(&srv, "bob", "pw-bob", shared_id).unwrap();
    assert_eq!(register_device(&srv, &ta_sync, shared_id), 200);
    assert_eq!(register_device(&srv, &tb_sync, shared_id), 200);

    assert_eq!(
        code(ureq::post(&format!("{}/api/admin/devices/{shared_id}/revoke", srv.base))
            .set("Authorization", &format!("Bearer {tr2}"))
            .call()),
        409,
        "同名设备归属多账号时不得盲目断开第一条"
    );
    assert_eq!(
        code(ureq::post(&format!(
            "{}/api/admin/devices/{shared_id}/revoke?account=bob",
            srv.base
        ))
        .set("Authorization", &format!("Bearer {tr2}"))
        .call()),
        200
    );
    // bob 的设备被踢，alice 的设备不受影响
    assert_eq!(
        code(ureq::get(&format!("{}/api/devices", srv.base))
            .set("Authorization", &format!("Bearer {tb_sync}"))
            .call()),
        401
    );
    assert_eq!(
        code(ureq::get(&format!("{}/api/devices", srv.base))
            .set("Authorization", &format!("Bearer {ta_sync}"))
            .call()),
        200
    );

    // 4. 配置备份：已断开设备写备份报 403；中文配置按字节数汇报；单账号上限 32 份
    let tb_web = account_login(&srv, "bob", "pw-bob").unwrap();
    let zh_body = serde_json::json!({
        "version": 1,
        "files": { "custom_phrase.txt": "衡输入法配置备份测试" }
    })
    .to_string();
    assert_eq!(
        code(ureq::put(&format!("{}/api/account/profiles/{shared_id}", srv.base))
            .set("Authorization", &format!("Bearer {tb_web}"))
            .send_string(&zh_body)),
        403,
        "已断开设备不得继续覆盖配置备份"
    );
    let ta_web = account_login(&srv, "alice", "pw-alice").unwrap();
    assert_eq!(
        code(ureq::put(&format!("{}/api/account/profiles/{shared_id}", srv.base))
            .set("Authorization", &format!("Bearer {ta_web}"))
            .send_string(&zh_body)),
        200
    );
    let plist = api_json(&srv, &ta_web, "/api/account/profiles");
    let reported_size = plist["profiles"][0]["size"].as_i64().unwrap();
    assert_eq!(
        reported_size,
        zh_body.len() as i64,
        "list_profiles 必须返回 UTF-8 字节数"
    );
    for i in 1..32 {
        assert_eq!(
            code(ureq::put(&format!("{}/api/account/profiles/dev-{i}", srv.base))
                .set("Authorization", &format!("Bearer {ta_web}"))
                .send_string("{}")),
            200
        );
    }
    assert_eq!(
        code(ureq::put(&format!("{}/api/account/profiles/dev-overflow", srv.base))
            .set("Authorization", &format!("Bearer {ta_web}"))
            .send_string("{}")),
        400,
        "超出单账号 32 份上限应拒绝"
    );
    // 覆盖已有设备备份仍然允许
    assert_eq!(
        code(ureq::put(&format!("{}/api/account/profiles/{shared_id}", srv.base))
            .set("Authorization", &format!("Bearer {ta_web}"))
            .send_string("{}")),
        200
    );

    // 5. 改密：带首尾空格的新密码保持原样，且连续输错旧密码触发 429 退避
    let new_spaced_pw = " new-root-pw-2 ";
    assert_eq!(
        code(ureq::post(&format!("{}/api/account/password", srv.base))
            .set("Authorization", &format!("Bearer {tr2}"))
            .send_json(serde_json::json!({
                "old_pass": spaced_pw,
                "new_pass": new_spaced_pw
            }))),
        200
    );
    let tr3 = account_login(&srv, "admin", new_spaced_pw).expect("改密后带空格新密码必须能登录");
    for _ in 0..5 {
        assert_eq!(
            code(ureq::post(&format!("{}/api/account/password", srv.base))
                .set("Authorization", &format!("Bearer {tr3}"))
                .send_json(serde_json::json!({
                    "old_pass": "wrong-old-pass",
                    "new_pass": "valid-new-pw-1"
                }))),
            400
        );
    }
    assert_eq!(
        code(ureq::post(&format!("{}/api/account/password", srv.base))
            .set("Authorization", &format!("Bearer {tr3}"))
            .send_json(serde_json::json!({
                "old_pass": new_spaced_pw,
                "new_pass": "valid-new-pw-1"
            }))),
        429,
        "连续输错 5 次旧密码后必须触发 429 退避"
    );
}

/// 跨设备自定义短语 & 个人信息补全接口全流程：
/// - 控制台增删改 + 改编码写旧键墓碑 + 客户端批量 LWW 同步
/// - 个人信息明文 JSON & E2EE v1 密文存储 + 校验 + 账号隔离
#[tokio::test(flavor = "multi_thread")]
async fn account_phrases_and_personal_sync_flow() {
    let srv = spawn_server().await;
    admin_init(&srv, "admin", "admin-root-pass");
    seed_account(&srv, "alice", "pw-alice");
    seed_account(&srv, "bob", "pw-bob");
    let ta = login(&srv, "alice", "pw-alice").unwrap();
    let tb = login(&srv, "bob", "pw-bob").unwrap();

    // 1. 控制台新增自定义短语
    let created: serde_json::Value = ureq::post(&format!("{}/api/account/phrases", srv.base))
        .set("Authorization", &format!("Bearer {ta}"))
        .send_json(serde_json::json!({
            "code": "YX",
            "text": "alice@example.com",
            "weight": 120
        }))
        .unwrap()
        .into_json()
        .unwrap();
    assert_eq!(created["item"]["code"], "yx");
    let ts1 = created["item"]["updated_at"].as_i64().unwrap();

    // 账号隔离：bob 看不到 alice 的短语
    let bob_list = api_json(&srv, &tb, "/api/account/phrases");
    assert_eq!(bob_list["items"].as_array().unwrap().len(), 0);

    // 2. 控制台编辑编码 yx -> mail（应自动给 yx 留墓碑）
    let renamed: serde_json::Value = ureq::post(&format!("{}/api/account/phrases", srv.base))
        .set("Authorization", &format!("Bearer {ta}"))
        .send_json(serde_json::json!({
            "code": "mail",
            "text": "alice@example.com",
            "weight": 200,
            "old_code": "yx",
            "old_text": "alice@example.com"
        }))
        .unwrap()
        .into_json()
        .unwrap();
    let ts2 = renamed["item"]["updated_at"].as_i64().unwrap();
    assert!(ts2 > ts1);

    // 3. 客户端批量 LWW 同步：携带较旧的 yx（不应复活）+ 新增 dz
    let synced: serde_json::Value = ureq::post(&format!("{}/api/account/phrases/sync", srv.base))
        .set("Authorization", &format!("Bearer {ta}"))
        .send_json(serde_json::json!({
            "items": [
                { "code": "yx", "text": "alice@example.com", "weight": 100, "updated_at": ts1, "deleted": false },
                { "code": "dz", "text": "上海市浦东新区", "weight": 100, "updated_at": ts2 + 5, "deleted": false }
            ]
        }))
        .unwrap()
        .into_json()
        .unwrap();
    let arr = synced["items"].as_array().unwrap();
    assert!(arr.iter().any(|x| x["code"] == "yx" && x["deleted"] == true));
    assert!(arr.iter().any(|x| x["code"] == "mail" && x["deleted"] == false && x["weight"] == 200));
    assert!(arr.iter().any(|x| x["code"] == "dz" && x["deleted"] == false));

    // 4. 控制台删除 dz → 写墓碑，普通 GET 列表仅剩 mail
    assert_eq!(
        code(ureq::delete(&format!("{}/api/account/phrases", srv.base))
            .set("Authorization", &format!("Bearer {ta}"))
            .send_json(serde_json::json!({ "code": "dz", "text": "上海市浦东新区" }))),
        200
    );
    let active_list = api_json(&srv, &ta, "/api/account/phrases");
    assert_eq!(active_list["items"].as_array().unwrap().len(), 1);
    assert_eq!(active_list["items"][0]["code"], "mail");

    // 5. 个人信息：初始 exists=false
    let p0 = api_json(&srv, &ta, "/api/account/personal");
    assert_eq!(p0["exists"], false);

    // 非法明文 JSON / 非法密文格式均拒收 400
    assert_eq!(
        code(ureq::put(&format!("{}/api/account/personal", srv.base))
            .set("Authorization", &format!("Bearer {ta}"))
            .send_json(serde_json::json!({ "payload": "not-json", "encrypted": false, "updated_at": 100 }))),
        400
    );
    assert_eq!(
        code(ureq::put(&format!("{}/api/account/personal", srv.base))
            .set("Authorization", &format!("Bearer {ta}"))
            .send_json(serde_json::json!({ "payload": "plain", "encrypted": true, "updated_at": 100 }))),
        400
    );

    // 写入明文 JSON 并读回
    let plain_payload = serde_json::json!({
        "entries": [{ "id": "550E8400-E29B-41D4-A716-446655440000", "kind": "phone", "value": "13600001234", "updatedAtMs": 1000, "deleted": false }],
        "options": { "enabled": true },
        "optionsUpdatedAtMs": 1000
    })
    .to_string();
    assert_eq!(
        code(ureq::put(&format!("{}/api/account/personal", srv.base))
            .set("Authorization", &format!("Bearer {ta}"))
            .send_json(serde_json::json!({ "payload": plain_payload, "encrypted": false, "updated_at": 1000 }))),
        200
    );
    let p1 = api_json(&srv, &ta, "/api/account/personal");
    assert_eq!(p1["exists"], true);
    assert_eq!(p1["encrypted"], false);
    assert_eq!(p1["updated_at"], 1000);
    assert_eq!(p1["payload"], plain_payload);

    // 升级写入 E2EE 密文
    assert_eq!(
        code(ureq::put(&format!("{}/api/account/personal", srv.base))
            .set("Authorization", &format!("Bearer {ta}"))
            .send_json(serde_json::json!({ "payload": "e2ee:v1:ZmFrZS1jaXBoZXI=", "encrypted": true, "updated_at": 2000 }))),
        200
    );
    let p2 = api_json(&srv, &ta, "/api/account/personal");
    assert_eq!(p2["encrypted"], true);
    assert_eq!(p2["payload"], "e2ee:v1:ZmFrZS1jaXBoZXI=");

    // bob 隔离看不到 alice 的个人信息
    let pb = api_json(&srv, &tb, "/api/account/personal");
    assert_eq!(pb["exists"], false);

    // account/stats 返回 phrase_count 与 personal_exists
    let st = api_json(&srv, &ta, "/api/account/stats");
    assert_eq!(st["phrase_count"], 1);
    assert_eq!(st["personal_exists"], true);
}

#[tokio::test(flavor = "multi_thread")]
async fn account_shared_userdb_merges_multi_device_survives_device_delete_and_migrates_legacy() {
    // 1. 构造老版本按设备存放的遗留 snapshot，验证 AppState 启动自动无损合并进 _shared
    let dir = std::env::temp_dir().join(format!(
        "heng-server-it-legacy-userdb-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    {
        let conn = db::open(&dir.join("test.db")).unwrap();
        let alice = db::create_account(&conn, "alice", &auth::hash_pass("pass-alice"), true).unwrap();
        db::upsert_device(&conn, alice, "mac-old-111111", "MacBook", "macos").unwrap();
        db::upsert_device(&conn, alice, "android-old-222222", "Pixel", "android").unwrap();

        let d1 = concat!(
            "# Rime user dictionary\n",
            "#@/db_name\trime_ice\n",
            "#@/db_type\tuserdb\n",
            "#@/tick\t50\n",
            "ni hao \t你好\tc=3 d=2.000000 t=50\n",
            "mac ci \t苹果词\tc=2 d=1.500000 t=40\n",
        );
        let d2 = concat!(
            "# Rime user dictionary\n",
            "#@/db_name\trime_ice\n",
            "#@/db_type\tuserdb\n",
            "#@/tick\t80\n",
            "ni hao \t你好\tc=6 d=5.000000 t=80\n",
            "an zhuo \t安卓词\tc=4 d=3.000000 t=75\n",
        );
        let p1 = db::snapshot_path(&dir, alice, "mac-old-111111", "rime_ice.userdb.txt");
        let p2 = db::snapshot_path(&dir, alice, "android-old-222222", "rime_ice.userdb.txt");
        std::fs::create_dir_all(p1.parent().unwrap()).unwrap();
        std::fs::create_dir_all(p2.parent().unwrap()).unwrap();
        std::fs::write(&p1, d1).unwrap();
        std::fs::write(&p2, d2).unwrap();
        db::upsert_snapshot(&conn, alice, "mac-old-111111", "rime_ice.userdb.txt", d1.len() as i64, "aa", Some(50)).unwrap();
        db::upsert_snapshot(&conn, alice, "android-old-222222", "rime_ice.userdb.txt", d2.len() as i64, "bb", Some(80)).unwrap();
    }

    // 启动服务：AppState::new 自动执行无损迁移
    let conn = db::open(&dir.join("test.db")).unwrap();
    let state = AppState::new(Arc::new(Mutex::new(conn)), Arc::new(dir.clone()), vec![]);
    let app = api::router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let srv = Server {
        base: format!("http://{addr}"),
        data_dir: dir,
    };
    seed_account(&srv, "bob", "pass-bob");
    let ta = login(&srv, "alice", "pass-alice").unwrap();
    let tb = login(&srv, "bob", "pass-bob").unwrap();

    // 遗留按设备文件已清理，账号共享词库包含两台设备全部词条
    assert!(!srv.data_dir.join("1/mac-old-111111/rime_ice.userdb.txt").exists());
    assert!(srv.data_dir.join("1/_shared/rime_ice.userdb.txt").exists());
    let udb = api_json(&srv, &ta, "/api/account/userdb");
    assert_eq!(udb["total_files"], 1);
    assert_eq!(udb["total_entries"], 3);

    // 2. 重装后的新设备（全新 installation_id）直接从 _shared 拉到完整合并词库
    let new_dev = "android-new-333333";
    assert_eq!(register_device(&srv, &ta, new_dev), 200);
    let mut shared_bytes = Vec::new();
    ureq::get(&format!("{}/api/sync/file/_shared/rime_ice.userdb.txt", srv.base))
        .set("Authorization", &format!("Bearer {ta}"))
        .call()
        .unwrap()
        .into_reader()
        .read_to_end(&mut shared_bytes)
        .unwrap();
    let text = String::from_utf8(shared_bytes.clone()).unwrap();
    assert!(text.contains("苹果词"));
    assert!(text.contains("安卓词"));
    assert!(text.contains("ni hao \t你好\tc=6 d=5.000000 t=80"));

    // 3. 幂等上传：上传完全相同的词条 → changed = false，sha256 不变
    let r_same: serde_json::Value = ureq::put(&format!(
        "{}/api/account/userdb/rime_ice.userdb.txt?installation_id={new_dev}",
        srv.base
    ))
    .set("Authorization", &format!("Bearer {ta}"))
    .send_bytes(&shared_bytes)
    .unwrap()
    .into_json()
    .unwrap();
    assert_eq!(r_same["changed"], false);

    // 4. 新设备上传新增词条 + 删除墓碑 → 自动合并进共享词库
    let delta = concat!(
        "# Rime user dictionary\n",
        "#@/db_name\trime_ice\n",
        "#@/tick\t120\n",
        "xin ci \t新机词\tc=2 d=2.000000 t=120\n",
        "mac ci \t苹果词\tc=-1 d=0.000000 t=120\n",
    );
    let r_new: serde_json::Value = ureq::put(&format!(
        "{}/api/sync/file/{new_dev}/rime_ice.userdb.txt",
        srv.base
    ))
    .set("Authorization", &format!("Bearer {ta}"))
    .send_bytes(delta.as_bytes())
    .unwrap()
    .into_json()
    .unwrap();
    assert_eq!(r_new["changed"], true);
    assert_eq!(r_new["entry_count"], 4);

    // 5. 彻底移除所有旧设备记录，共享词库仍然完好无损
    assert_eq!(
        code(ureq::delete(&format!("{}/api/devices/mac-old-111111?purge=1", srv.base))
            .set("Authorization", &format!("Bearer {ta}"))
            .call()),
        200
    );
    let udb_after = api_json(&srv, &ta, "/api/account/userdb");
    assert_eq!(udb_after["total_files"], 1);
    assert_eq!(udb_after["total_entries"], 4);

    // 6. 跨账号隔离：bob 看不到 alice 的共享词库
    let bob_udb = api_json(&srv, &tb, "/api/account/userdb");
    assert_eq!(bob_udb["total_files"], 0);
    assert_eq!(
        code(ureq::get(&format!("{}/api/sync/file/_shared/rime_ice.userdb.txt", srv.base))
            .set("Authorization", &format!("Bearer {tb}"))
            .call()),
        404
    );

    // 7. 禁止注册 _shared 作为普通设备 ID
    assert_eq!(register_device(&srv, &ta, "_shared"), 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn same_account_device_merge_preview_selective_execute_and_isolation() {
    let srv = spawn_server().await;
    assert_eq!(admin_init(&srv, "root", "root-password-1"), 200);
    let t_root = account_login(&srv, "root", "root-password-1").unwrap();

    // 建两个普通账号 alice 与 bob
    for (u, p) in [("alice", "pw-alice"), ("bob", "pw-bob")] {
        assert_eq!(
            code(ureq::post(&format!("{}/api/admin/users", srv.base))
                .set("Authorization", &format!("Bearer {t_root}"))
                .send_json(serde_json::json!({ "username": u, "password": p }))),
            200
        );
    }

    let old_dev = "android-pixel-old111";
    let new_dev = "android-pixel-new222";
    let bob_dev = "android-bob-333333";

    let ta_old = login_token_with_device(&srv, "alice", "pw-alice", old_dev).unwrap();
    let ta_console = account_login(&srv, "alice", "pw-alice").unwrap();
    let tb = login_token_with_device(&srv, "bob", "pw-bob", bob_dev).unwrap();

    // 注册设备（不同名称，用于验证融合绝不覆盖目标设备名）
    for (tok, id, name, plat) in [
        (&ta_old, old_dev, "旧Pixel手机", "android"),
        (&ta_console, new_dev, "新Pixel手机", "android"),
        (&tb, bob_dev, "Bob手机", "android"),
    ] {
        assert_eq!(
            code(ureq::post(&format!("{}/api/devices", srv.base))
                .set("Authorization", &format!("Bearer {tok}"))
                .send_json(serde_json::json!({
                    "installation_id": id,
                    "display_name": name,
                    "platform": plat,
                }))),
            200
        );
    }

    // 给源设备与目标设备写入各自的 profile 配置备份
    let src_prof = serde_json::json!({
        "version": 1,
        "files": {
            "heng_options.yaml": "options:\n  traditionalization: true\n",
            "default.custom.yaml": "patch:\n  schema_list: [rime_ice]\n",
            "skip.custom.yaml": "patch:\n  ignored: true\n"
        },
        "open_mode": "window"
    });
    let dst_prof = serde_json::json!({
        "version": 1,
        "files": {
            "heng_options.yaml": "options:\n  traditionalization: false\n",
            "keep_only_dst.custom.yaml": "patch:\n  keep: true\n"
        },
        "open_mode": "browser"
    });
    assert_eq!(
        code(ureq::put(&format!("{}/api/account/profiles/{old_dev}", srv.base))
            .set("Authorization", &format!("Bearer {ta_console}"))
            .send_string(&src_prof.to_string())),
        200
    );
    assert_eq!(
        code(ureq::put(&format!("{}/api/account/profiles/{new_dev}", srv.base))
            .set("Authorization", &format!("Bearer {ta_console}"))
            .send_string(&dst_prof.to_string())),
        200
    );

    // 源设备推 2 条剪贴板记录 + 1 份共享词库
    for (i, hash) in ["aaaa1111", "bbbb2222"].iter().enumerate() {
        assert_eq!(
            code(ureq::post(&format!("{}/api/clipboard", srv.base))
                .set("Authorization", &format!("Bearer {ta_old}"))
                .send_json(serde_json::json!({
                    "installation_id": old_dev,
                    "device_name": "旧Pixel手机",
                    "platform": "android",
                    "content": format!("e2ee:v1:item{i}"),
                    "content_hash": hash,
                }))),
            200
        );
    }
    assert_eq!(
        code(ureq::put(&format!("{}/api/sync/file/{old_dev}/rime_ice.userdb.txt", srv.base))
            .set("Authorization", &format!("Bearer {ta_old}"))
            .send_bytes(b"# Rime user dictionary\n#@/db_name\trime_ice\n#@/tick\t10\nni hao \t\xe4\xbd\xa0\xe5\xa5\xbd\tc=1 d=1.0 t=10\n")),
        200
    );

    // 1. 禁止同设备自融合 & 禁止 root 跨账号融合
    assert_eq!(
        code(ureq::post(&format!("{}/api/devices/merge/preview", srv.base))
            .set("Authorization", &format!("Bearer {ta_console}"))
            .send_json(serde_json::json!({ "source_id": old_dev, "target_id": old_dev }))),
        400
    );
    assert_eq!(
        code(ureq::post(&format!("{}/api/admin/devices/merge/preview", srv.base))
            .set("Authorization", &format!("Bearer {t_root}"))
            .send_json(serde_json::json!({
                "account": "alice",
                "source_id": old_dev,
                "target_id": bob_dev
            }))),
        400
    );

    // 2. 同账号预览返回准确的配置明细、剪贴板计数与共享词库摘要
    let preview: serde_json::Value = ureq::post(&format!("{}/api/devices/merge/preview", srv.base))
        .set("Authorization", &format!("Bearer {ta_console}"))
        .send_json(serde_json::json!({ "source_id": old_dev, "target_id": new_dev }))
        .unwrap()
        .into_json()
        .unwrap();
    assert_eq!(preview["account"], "alice");
    assert_eq!(preview["profile"]["files"].as_array().unwrap().len(), 3);
    assert_eq!(preview["profile"]["source_open_mode"], "window");
    assert_eq!(preview["clipboard"]["source_count"], 2);
    assert_eq!(preview["shared_userdb"]["file_count"], 1);

    // 3. 选择性融合：仅勾选 default.custom.yaml（不选 heng_options.yaml / skip.custom.yaml / open_mode）+ 迁移剪贴板 + 默认 purge 移除源设备
    let res: serde_json::Value = ureq::post(&format!("{}/api/devices/merge", srv.base))
        .set("Authorization", &format!("Bearer {ta_console}"))
        .send_json(serde_json::json!({
            "source_id": old_dev,
            "target_id": new_dev,
            "profile_files": ["default.custom.yaml"],
            "merge_open_mode": false,
            "migrate_clipboard": true,
            "source_action": "purge"
        }))
        .unwrap()
        .into_json()
        .unwrap();
    assert_eq!(res["ok"], true);
    assert_eq!(res["merged_profile_files"], 1);
    assert_eq!(res["merged_open_mode"], false);
    assert_eq!(res["migrated_clipboard"], 2);
    assert_eq!(res["source_action"], "purge");

    // 4. 校验融合结果：
    // - 源设备已被彻底移除，其设备令牌也已失效
    let devs = api_json(&srv, &ta_console, "/api/devices");
    let dev_arr = devs["devices"].as_array().unwrap();
    assert_eq!(dev_arr.len(), 1);
    assert_eq!(dev_arr[0]["installation_id"], new_dev);
    assert_eq!(dev_arr[0]["display_name"], "新Pixel手机", "目标设备名绝不被覆盖");
    assert_eq!(
        code(ureq::get(&format!("{}/api/devices", srv.base))
            .set("Authorization", &format!("Bearer {ta_old}"))
            .call()),
        401,
        "源设备旧令牌应已作废"
    );

    // - 目标设备配置：仅合入了 default.custom.yaml，原有 heng_options.yaml / keep_only_dst / open_mode 均保持原样
    let merged_prof: serde_json::Value =
        api_json(&srv, &ta_console, &format!("/api/account/profiles/{new_dev}"));
    assert_eq!(merged_prof["files"]["default.custom.yaml"], "patch:\n  schema_list: [rime_ice]\n");
    assert_eq!(merged_prof["files"]["heng_options.yaml"], "options:\n  traditionalization: false\n");
    assert_eq!(merged_prof["files"]["keep_only_dst.custom.yaml"], "patch:\n  keep: true\n");
    assert!(merged_prof["files"].get("skip.custom.yaml").is_none());
    assert_eq!(merged_prof["open_mode"], "browser");
    assert_eq!(
        code(ureq::get(&format!("{}/api/account/profiles/{old_dev}", srv.base))
            .set("Authorization", &format!("Bearer {ta_console}"))
            .call()),
        404,
        "源设备配置备份应随 purge 清理"
    );

    // - 剪贴板来源归属已全部改绑到目标设备
    let clips = api_json(&srv, &ta_console, "/api/clipboard");
    let items = clips["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert!(items.iter().all(|c| c["installation_id"] == new_dev && c["device_name"] == "新Pixel手机"));

    // - 账号共享词库完好保留
    let udb = api_json(&srv, &ta_console, "/api/account/userdb");
    assert_eq!(udb["total_files"], 1);
    assert_eq!(udb["total_entries"], 1);
}

/// 词库中文名同步与服务端改名锁定 + 服务端导入（独立词库/合并）+ 删除 + 统一长轮询毫秒级实时推送。
#[tokio::test(flavor = "multi_thread")]
async fn userdb_chinese_names_server_import_and_realtime_event_poll() {
    let srv = spawn_server().await;
    admin_init(&srv, "admin", "admin-root-pass");
    seed_account(&srv, "alice", "pw-alice");
    let dev = "macos-mbp-998877";
    let tok_dev = login_token_with_device(&srv, "alice", "pw-alice", dev).unwrap();
    let tok_web = account_login(&srv, "alice", "pw-alice").unwrap();
    assert_eq!(register_device(&srv, &tok_dev, dev), 200);

    // 1. 设备首次上传词库携带中文名 hint（URL 编码）
    let body_v1 = b"# Rime user dictionary\n#@/db_name\trime_ice\n#@/tick\t10\nni hao \t\xe4\xbd\xa0\xe5\xa5\xbd\tc=2 d=2.0 t=10\n";
    let up1: serde_json::Value = ureq::put(&format!(
        "{}/api/sync/file/{dev}/rime_ice.userdb.txt?display_name=%E9%9B%BE%E5%87%87%E6%8B%BC%E9%9F%B3%EF%BC%88%E8%AE%BE%E5%A4%87%E4%B8%8A%E4%BC%A0%EF%BC%89",
        srv.base
    ))
    .set("Authorization", &format!("Bearer {tok_dev}"))
    .send_bytes(body_v1)
    .unwrap()
    .into_json()
    .unwrap();
    assert_eq!(up1["display_name"], "雾凇拼音（设备上传）");
    let rev_after_up1 = up1["userdb_rev"].as_u64().unwrap();
    assert!(rev_after_up1 > 0);

    // 2. 服务端修改中文名（开启自定义锁定），此后设备再上传带不同 hint 绝不覆盖
    let ren: serde_json::Value = ureq::post(&format!(
        "{}/api/account/userdb/rime_ice.userdb.txt/rename",
        srv.base
    ))
    .set("Authorization", &format!("Bearer {tok_web}"))
    .send_json(serde_json::json!({ "display_name": "我的日常个人词库" }))
    .unwrap()
    .into_json()
    .unwrap();
    assert_eq!(ren["file"]["display_name"], "我的日常个人词库");
    assert_eq!(ren["file"]["display_name_custom"], true);

    let body_v2 = b"# Rime user dictionary\n#@/db_name\trime_ice\n#@/tick\t20\nni hao \t\xe4\xbd\xa0\xe5\xa5\xbd\tc=3 d=3.0 t=20\n";
    let up2: serde_json::Value = ureq::put(&format!(
        "{}/api/sync/file/{dev}/rime_ice.userdb.txt?display_name=%E8%A6%86%E7%9B%96%E5%B0%9D%E8%AF%95",
        srv.base
    ))
    .set("Authorization", &format!("Bearer {tok_dev}"))
    .send_bytes(body_v2)
    .unwrap()
    .into_json()
    .unwrap();
    assert_eq!(
        up2["display_name"], "我的日常个人词库",
        "服务端手动改名后，设备端后续上传不得覆盖"
    );

    // 3. 统一长轮询 timeout=0 瞬时握手返回当前版本号，且未开启剪贴板（watch_clipboard=0）也可订阅词库变更
    let snap: serde_json::Value = ureq::get(&format!(
        "{}/api/events/poll?timeout=0&watch_clipboard=0",
        srv.base
    ))
    .set("Authorization", &format!("Bearer {tok_dev}"))
    .call()
    .unwrap()
    .into_json()
    .unwrap();
    let cur_udb_rev = snap["userdb_rev"].as_u64().unwrap();
    let cur_aux_rev = snap["aux_rev"].as_u64().unwrap();
    assert_eq!(snap["userdb_changed"], false);
    assert!(cur_udb_rev >= rev_after_up1);

    // 4. 长轮询挂起等待，服务端导入一份独立 .dict.yaml 词库 → 在线设备 1 秒内收到 userdb_changed=true
    let poll_base = srv.base.clone();
    let poll_tok = tok_dev.clone();
    let t0 = std::time::Instant::now();
    let poller = std::thread::spawn(move || {
        ureq::get(&format!(
            "{poll_base}/api/events/poll?timeout=10&watch_clipboard=0&userdb_rev={cur_udb_rev}&aux_rev={cur_aux_rev}"
        ))
        .set("Authorization", &format!("Bearer {poll_tok}"))
        .call()
        .unwrap()
        .into_json::<serde_json::Value>()
        .unwrap()
    });
    std::thread::sleep(std::time::Duration::from_millis(120));

    let dict_yaml = "---\nname: med_pack\n...\n阿莫西林\ta mo xi lin\t50\n头孢\ttou bao\t30\n";
    let imp: serde_json::Value = ureq::post(&format!(
        "{}/api/account/userdb/import?filename=med_pack.dict.yaml&display_name=%E5%8C%BB%E5%AD%A6%E8%AF%8D%E5%BA%93&mode=new",
        srv.base
    ))
    .set("Authorization", &format!("Bearer {tok_web}"))
    .send_bytes(dict_yaml.as_bytes())
    .unwrap()
    .into_json()
    .unwrap();
    assert_eq!(imp["ok"], true);
    assert_eq!(imp["format"], "dict_yaml");
    assert_eq!(imp["imported_entries"], 2);
    assert_eq!(imp["file"]["name"], "med_pack.userdb.txt");
    assert_eq!(imp["file"]["display_name"], "医学词库");
    assert_eq!(imp["file"]["kind"], "imported");
    let rev_after_imp = imp["userdb_rev"].as_u64().unwrap();
    assert!(rev_after_imp > cur_udb_rev);

    let poll_res = poller.join().unwrap();
    assert!(
        t0.elapsed() < std::time::Duration::from_secs(3),
        "服务端导入词库应立即唤醒设备长轮询"
    );
    assert_eq!(poll_res["userdb_changed"], true);
    assert_eq!(poll_res["userdb_rev"].as_u64().unwrap(), rev_after_imp);
    assert_eq!(poll_res["changed"], false);

    // manifest 包含主词库 + 新导入词库，且均携带中文 display_name 与 kind
    let manifest = api_json(&srv, &tok_dev, "/api/sync/manifest");
    let shared_files = manifest["shared_files"].as_array().unwrap();
    assert_eq!(shared_files.len(), 2);
    assert_eq!(shared_files[0]["name"], "rime_ice.userdb.txt");
    assert_eq!(shared_files[0]["display_name"], "我的日常个人词库");
    assert_eq!(shared_files[1]["name"], "med_pack.userdb.txt");
    assert_eq!(shared_files[1]["display_name"], "医学词库");
    assert_eq!(shared_files[1]["kind"], "imported");

    // 5. mode=merge 合并导入词条进主词库
    let merge_yaml = "---\nname: extra\n...\n衡输入法\theng shu ru fa\t10\n";
    let imp_merge: serde_json::Value = ureq::post(&format!(
        "{}/api/account/userdb/import?filename=extra.dict.yaml&mode=merge&target=rime_ice.userdb.txt",
        srv.base
    ))
    .set("Authorization", &format!("Bearer {tok_web}"))
    .send_bytes(merge_yaml.as_bytes())
    .unwrap()
    .into_json()
    .unwrap();
    assert_eq!(imp_merge["file"]["name"], "rime_ice.userdb.txt");
    assert_eq!(imp_merge["file"]["entry_count"], 2);
    let rev_after_merge = imp_merge["userdb_rev"].as_u64().unwrap();

    // 6. 删除导入词库同样立即唤醒长轮询，并从 manifest 中移除
    let poll_base2 = srv.base.clone();
    let poll_tok2 = tok_dev.clone();
    let t1 = std::time::Instant::now();
    let poller2 = std::thread::spawn(move || {
        ureq::get(&format!(
            "{poll_base2}/api/events/poll?timeout=10&watch_clipboard=0&userdb_rev={rev_after_merge}&aux_rev={cur_aux_rev}"
        ))
        .set("Authorization", &format!("Bearer {poll_tok2}"))
        .call()
        .unwrap()
        .into_json::<serde_json::Value>()
        .unwrap()
    });
    std::thread::sleep(std::time::Duration::from_millis(120));
    let del: serde_json::Value = ureq::delete(&format!(
        "{}/api/account/userdb/med_pack.userdb.txt",
        srv.base
    ))
    .set("Authorization", &format!("Bearer {tok_web}"))
    .call()
    .unwrap()
    .into_json()
    .unwrap();
    assert_eq!(del["ok"], true);
    let poll_res2 = poller2.join().unwrap();
    assert!(t1.elapsed() < std::time::Duration::from_secs(3));
    assert_eq!(poll_res2["userdb_changed"], true);

    let manifest2 = api_json(&srv, &tok_dev, "/api/sync/manifest");
    assert_eq!(manifest2["shared_files"].as_array().unwrap().len(), 1);

    // 7. 服务端修改短语也通过同一长轮询立刻推送 aux_changed=true
    let rev_udb_now = manifest2["userdb_rev"].as_u64().unwrap();
    let rev_aux_now = manifest2["aux_rev"].as_u64().unwrap();
    let poll_base3 = srv.base.clone();
    let poll_tok3 = tok_dev.clone();
    let t2 = std::time::Instant::now();
    let poller3 = std::thread::spawn(move || {
        ureq::get(&format!(
            "{poll_base3}/api/events/poll?timeout=10&watch_clipboard=0&userdb_rev={rev_udb_now}&aux_rev={rev_aux_now}"
        ))
        .set("Authorization", &format!("Bearer {poll_tok3}"))
        .call()
        .unwrap()
        .into_json::<serde_json::Value>()
        .unwrap()
    });
    std::thread::sleep(std::time::Duration::from_millis(120));
    assert_eq!(
        code(ureq::post(&format!("{}/api/account/phrases", srv.base))
            .set("Authorization", &format!("Bearer {tok_web}"))
            .send_json(serde_json::json!({ "code": "heng", "text": "衡输入法", "weight": 100 }))),
        200
    );
    let poll_res3 = poller3.join().unwrap();
    assert!(t2.elapsed() < std::time::Duration::from_secs(3));
    assert_eq!(poll_res3["aux_changed"], true);
    assert_eq!(poll_res3["userdb_changed"], false);

    // 8. 改名为空串恢复默认中文名
    let reset: serde_json::Value = ureq::post(&format!(
        "{}/api/account/userdb/rime_ice.userdb.txt/rename",
        srv.base
    ))
    .set("Authorization", &format!("Bearer {tok_web}"))
    .send_json(serde_json::json!({ "display_name": "" }))
    .unwrap()
    .into_json()
    .unwrap();
    assert_eq!(reset["file"]["display_name"], "雾凇拼音（个人词库）");
    assert_eq!(reset["file"]["display_name_custom"], false);
}
