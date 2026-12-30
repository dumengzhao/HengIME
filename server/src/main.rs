//! heng-server —— HengIME 服务端（账号、词库同步、设备配置备份、管理后台）。
//!
//! 单二进制：axum + SQLite(bundled) + argon2。账号只有一套（`account` 表）：
//! 输入法登录用它，管理后台也用它 —— 每个账号都能拿同一个令牌进 `/admin`
//! 管理自己；`is_root = 1` 的系统管理员额外管理其他账号与全站设备。
//! 没有自助注册接口，账号由管理页创建。
//!
//! 库为空时管理页显示「创建 root 账号」卡片，由第一个人填用户名与口令完成
//! 初始化（口令明文只在这一次请求里出现，落库的是 Argon2id 哈希）。
//!
//! 用法：
//!   heng-server [--bind 0.0.0.0:8080] [--data ./heng-server-data]
//!   heng-server reset-password [--data ./heng-server-data] [--user <用户名>] [--password <新密码>]
//! 环境变量：HENG_SERVER_BIND / HENG_SERVER_DATA / HENG_SERVER_TRUSTED_PROXIES
//! 与参数等价，参数优先。旧名 HENG_SYNC_* 仍能读（兼容已部署配置）。

// Windows 无控制台子系统：服务端是常驻进程，被计划任务或资源管理器拉起时
// 不弹控制台窗口。从终端启动时继承父进程控制台，日志照常输出到该终端。
#![windows_subsystem = "windows"]

use heng_server::{admin, api, db};

use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// 依次读取新/旧环境变量名（新名优先；旧名只为兼容已部署配置）。
fn env_first(keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()))
}

/// 默认数据目录：新目录不存在但有旧目录时，继续用旧目录（避免误以为数据丢了）。
fn default_data_dir() -> PathBuf {
    let new = PathBuf::from("heng-server-data");
    let old = PathBuf::from("heng-sync-data");
    if !new.exists() && old.exists() {
        eprintln!("提示：使用旧数据目录 heng-sync-data（可改名成 heng-server-data）");
        old
    } else {
        new
    }
}

/// 数据库文件名迁移：老部署的 heng-sync.db（含 -wal/-shm）改名为 heng-server.db。
fn resolve_db_path(data_dir: &std::path::Path) -> PathBuf {
    let new = data_dir.join("heng-server.db");
    let old = data_dir.join("heng-sync.db");
    if !new.exists() && old.exists() {
        for suffix in ["", "-wal", "-shm"] {
            let from = data_dir.join(format!("heng-sync.db{suffix}"));
            if from.exists() {
                let _ = std::fs::rename(&from, data_dir.join(format!("heng-server.db{suffix}")));
            }
        }
        eprintln!("提示：数据库已从 heng-sync.db 迁移为 heng-server.db");
    }
    new
}

enum CliCommand {
    Serve {
        bind: String,
        data: PathBuf,
    },
    ResetPassword {
        data: PathBuf,
        user: Option<String>,
        password: Option<String>,
    },
}

fn print_usage() {
    println!(
        "用法:\n  \
         heng-server [--bind 0.0.0.0:8080] [--data ./heng-server-data]\n  \
         heng-server reset-password [--data ./heng-server-data] [--user <用户名>] [--password <新密码>]\n\n\
         说明:\n  \
         reset-password 仅重置指定账号（省略 --user 时默认重置 root 管理员）的密码并作废其旧令牌，\n  \
         不会删除或影响任何其他账号、设备、配置备份或词库快照；支持在服务运行中直接执行。"
    );
}

fn parse_args() -> CliCommand {
    let mut bind = env_first(&["HENG_SERVER_BIND", "HENG_SYNC_BIND"])
        .unwrap_or_else(|| "0.0.0.0:8080".into());
    let mut data = env_first(&["HENG_SERVER_DATA", "HENG_SYNC_DATA"])
        .map(PathBuf::from)
        .unwrap_or_else(default_data_dir);
    let mut is_reset = false;
    let mut user: Option<String> = None;
    let mut password: Option<String> = None;

    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "reset-password" => {
                is_reset = true;
            }
            "--bind" => {
                let Some(v) = args.next() else {
                    eprintln!("错误：--bind 缺少参数");
                    std::process::exit(2);
                };
                bind = v;
            }
            "--data" => {
                let Some(v) = args.next() else {
                    eprintln!("错误：--data 缺少参数");
                    std::process::exit(2);
                };
                data = PathBuf::from(v);
            }
            "--user" | "-u" => {
                let Some(v) = args.next() else {
                    eprintln!("错误：--user 缺少参数");
                    std::process::exit(2);
                };
                user = Some(v);
            }
            "--password" | "--pass" | "-p" => {
                let Some(v) = args.next() else {
                    eprintln!("错误：--password 缺少参数");
                    std::process::exit(2);
                };
                password = Some(v);
            }
            "--help" | "-h" => {
                print_usage();
                std::process::exit(0);
            }
            other => {
                eprintln!("未知参数 {other}（--help 看用法）");
                std::process::exit(2);
            }
        }
    }
    if is_reset {
        CliCommand::ResetPassword {
            data,
            user,
            password,
        }
    } else {
        CliCommand::Serve { bind, data }
    }
}

/// 终端交互式读取一行密码（Unix 终端下临时关闭回显，Drop 自动恢复；非 TTY 则从 stdin 读一行）。
fn read_password_line(prompt: &str, tty: bool) -> Result<String, String> {
    if tty {
        eprint!("{prompt}");
        let _ = std::io::stderr().flush();
    }
    #[cfg(unix)]
    struct EchoGuard(bool);
    #[cfg(unix)]
    impl Drop for EchoGuard {
        fn drop(&mut self) {
            if self.0 {
                let _ = std::process::Command::new("stty").arg("echo").status();
            }
        }
    }
    #[cfg(unix)]
    let _guard = if tty {
        let ok = std::process::Command::new("stty")
            .arg("-echo")
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        EchoGuard(ok)
    } else {
        EchoGuard(false)
    };

    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|e| format!("读取输入失败：{e}"))?;
    if tty {
        eprintln!();
    }
    while line.ends_with('\n') || line.ends_with('\r') {
        line.pop();
    }
    Ok(line)
}

fn run_reset_password(data_dir: PathBuf, user: Option<String>, password: Option<String>) -> ! {
    let db_path = resolve_db_path(&data_dir);
    if !db_path.exists() {
        eprintln!(
            "错误：找不到数据库文件 {}（请通过 --data 指定正确的数据目录）",
            db_path.display()
        );
        std::process::exit(1);
    }
    let conn = match db::open(&db_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("数据库打开失败 {}: {e}", db_path.display());
            std::process::exit(1);
        }
    };
    let target = match user.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(name) => match db::find_account_by_name(&conn, name) {
            Ok(Some(a)) => a,
            Ok(None) => {
                eprintln!("错误：账号「{name}」不存在");
                std::process::exit(1);
            }
            Err(e) => {
                eprintln!("查询账号失败：{e}");
                std::process::exit(1);
            }
        },
        None => match db::find_root_account(&conn) {
            Ok(Some(a)) => a,
            Ok(None) => {
                eprintln!("错误：数据库里还没有管理员账号，请先启动服务并打开 /admin 初始化");
                std::process::exit(1);
            }
            Err(e) => {
                eprintln!("查询管理员账号失败：{e}");
                std::process::exit(1);
            }
        },
    };

    let new_pass = match password {
        Some(p) => p,
        None => {
            let tty = std::io::stdin().is_terminal();
            let role = if target.is_root { "管理员" } else { "普通账号" };
            let min_hint = if target.is_root { 8 } else { 4 };
            if tty {
                eprintln!("准备重置{role}「{}」的密码（数据目录：{}）", target.username, data_dir.display());
            }
            let p1 = match read_password_line(&format!("请输入新密码（至少 {min_hint} 位）: "), tty) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("错误：{e}");
                    std::process::exit(1);
                }
            };
            if tty {
                let p2 = match read_password_line("请再次输入新密码: ", tty) {
                    Ok(p) => p,
                    Err(e) => {
                        eprintln!("错误：{e}");
                        std::process::exit(1);
                    }
                };
                if p1 != p2 {
                    eprintln!("错误：两次输入的密码不一致，未做任何修改");
                    std::process::exit(1);
                }
            }
            p1
        }
    };

    match admin::reset_account_password(&conn, Some(&target.username), &new_pass) {
        Ok(acc) => {
            let role = if acc.is_root { "管理员" } else { "账号" };
            println!(
                "已重置{role}「{}」的密码，并作废该账号既有登录令牌；其他账号与全部同步数据均未受影响。",
                acc.username
            );
            std::process::exit(0);
        }
        Err(e) => {
            eprintln!("重置密码失败：{e}");
            std::process::exit(1);
        }
    }
}

/// 受信反向代理出口 IP（`HENG_SERVER_TRUSTED_PROXIES`，逗号分隔）。
/// 登录退避的源 IP 判定用：直连地址是环回或受信代理时才采信转发头，
/// 否则公网可伪造的 X-Real-IP / X-Forwarded-For 一律忽略（见
/// `auth::client_throttle_key`）。
fn parse_trusted_proxies() -> Vec<std::net::IpAddr> {
    env_first(&["HENG_SERVER_TRUSTED_PROXIES", "HENG_SYNC_TRUSTED_PROXIES"])
        .unwrap_or_default()
        .split(',')
        .filter_map(|s| s.trim().parse::<std::net::IpAddr>().ok())
        .collect()
}

#[tokio::main]
async fn main() {
    let (bind, data_dir) = match parse_args() {
        CliCommand::Serve { bind, data } => (bind, data),
        CliCommand::ResetPassword {
            data,
            user,
            password,
        } => run_reset_password(data, user, password),
    };
    if let Err(e) = std::fs::create_dir_all(&data_dir) {
        eprintln!("数据目录创建失败 {}: {e}", data_dir.display());
        std::process::exit(1);
    }
    let db_path = resolve_db_path(&data_dir);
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

    let state = api::AppState::new(
        Arc::new(Mutex::new(conn)),
        Arc::new(data_dir.clone()),
        parse_trusted_proxies(),
    );
    let app = api::router(state);

    let listener = match tokio::net::TcpListener::bind(&bind).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("监听 {bind} 失败: {e}");
            std::process::exit(1);
        }
    };
    eprintln!(
        "heng-server 监听 http://{bind}（数据目录 {}）",
        data_dir.display()
    );
    eprintln!("管理页: http://{bind}/admin");
    if !initialized {
        eprintln!("还没有任何账号：打开管理页创建 root 账号（第一个账号自动是 root）");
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
