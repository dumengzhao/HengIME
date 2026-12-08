//! heng-sync-server —— 用户词库同步服务端（docs/SYNC-PLAN.md）。
//!
//! 单二进制：axum + SQLite(bundled) + argon2。账号只有一套（`account` 表）：
//! 输入法登录用它，管理后台也用它 —— `is_admin = 1` 的账号既能同步词库，也能
//! 拿同一个令牌进 `/admin`。没有自助注册接口，账号由管理页创建。
//!
//! 库为空时管理页显示「创建管理员账号」卡片，由第一个人填用户名与口令完成
//! 初始化（口令明文只在这一次请求里出现，落库的是 Argon2id 哈希）。
//!
//! 用法：
//!   heng-sync-server [--bind 0.0.0.0:8080] [--data ./heng-sync-data]
//! 环境变量：HENG_SYNC_BIND / HENG_SYNC_DATA / HENG_SYNC_TRUSTED_PROXIES
//! 与参数等价，参数优先。

// Windows 无控制台子系统：服务端是常驻进程，被计划任务或资源管理器拉起时
// 不弹控制台窗口。从终端启动时继承父进程控制台，日志照常输出到该终端。
#![windows_subsystem = "windows"]

use heng_sync_server::{api, db};

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

fn parse_args() -> (String, PathBuf) {
    let mut bind = std::env::var("HENG_SYNC_BIND").unwrap_or_else(|_| "0.0.0.0:8080".into());
    let mut data = std::env::var("HENG_SYNC_DATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("heng-sync-data"));
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--bind" => {
                if let Some(v) = args.next() {
                    bind = v;
                }
            }
            "--data" => {
                if let Some(v) = args.next() {
                    data = PathBuf::from(v);
                }
            }
            "--help" | "-h" => {
                println!("用法: heng-sync-server [--bind 0.0.0.0:8080] [--data ./heng-sync-data]");
                std::process::exit(0);
            }
            other => {
                eprintln!("未知参数 {other}（--help 看用法）");
                std::process::exit(2);
            }
        }
    }
    (bind, data)
}

/// 受信反向代理出口 IP（`HENG_SYNC_TRUSTED_PROXIES`，逗号分隔）。
/// 登录退避的源 IP 判定用：直连地址是环回或受信代理时才采信转发头，
/// 否则公网可伪造的 X-Real-IP / X-Forwarded-For 一律忽略（见
/// `auth::client_throttle_key`）。
fn parse_trusted_proxies() -> Vec<std::net::IpAddr> {
    std::env::var("HENG_SYNC_TRUSTED_PROXIES")
        .unwrap_or_default()
        .split(',')
        .filter_map(|s| s.trim().parse::<std::net::IpAddr>().ok())
        .collect()
}

#[tokio::main]
async fn main() {
    let (bind, data_dir) = parse_args();
    if let Err(e) = std::fs::create_dir_all(&data_dir) {
        eprintln!("数据目录创建失败 {}: {e}", data_dir.display());
        std::process::exit(1);
    }
    let db_path = data_dir.join("heng-sync.db");
    let conn = match db::open(&db_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("数据库打开失败 {}: {e}", db_path.display());
            std::process::exit(1);
        }
    };
    // 库为空 = 还没有任何账号：服务照常起，管理页显示初始化卡片，管理 API 一律
    // 409 `not_initialized`（见 `admin::admin_auth`）。
    let initialized = db::has_any_account(&conn).unwrap_or(false);

    let state = api::AppState {
        db: Arc::new(Mutex::new(conn)),
        data_dir: Arc::new(data_dir.clone()),
        trusted_proxies: parse_trusted_proxies(),
    };
    let app = api::router(state);

    let listener = match tokio::net::TcpListener::bind(&bind).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("监听 {bind} 失败: {e}");
            std::process::exit(1);
        }
    };
    eprintln!(
        "heng-sync-server 监听 http://{bind}（数据目录 {}）",
        data_dir.display()
    );
    eprintln!("管理页: http://{bind}/admin");
    if !initialized {
        eprintln!("还没有任何账号：打开管理页创建管理员账号（第一个账号自动是管理员）");
    }
    // 带 ConnectInfo serve：登录退避要按源 IP 计数（见 auth::client_throttle_key）
    if let Err(e) = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await
    {
        eprintln!("服务退出: {e}");
        std::process::exit(1);
    }
}
