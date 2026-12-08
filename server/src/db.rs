//! SQLite 数据层（docs/SYNC-PLAN.md §4）。
//!
//! 表结构三张：`account` / `device` / `snapshot`，另加 `token` 存放长期登录
//! 令牌。快照本体不落库，只存元数据；文件本体在磁盘
//! `<data_dir>/<account_id>/<installation_id>/<file_name>`。
//!
//! `account` 同时服务**客户端登录**与**管理后台**：`is_admin = 1` 的账号既能
//! 同步词库，也能用同一个令牌进 `/admin`。管理端没有独立凭据文件。
//!
//! `Connection` 非 `Sync`，整个服务用一把 `Mutex` 串行化写路径。同步是低频
//! 操作（默认 30 分钟一轮），锁不构成瓶颈。

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{named_params, Connection, OptionalExtension};

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ---- 行模型 ----

#[derive(Debug, Clone)]
pub struct Account {
    pub id: i64,
    pub username: String,
    pub password_hash: String,
    pub created_at: i64,
    /// 能进 `/admin`。库为空时创建的第一个账号自动为管理员。
    pub is_admin: bool,
}

#[derive(Debug, Clone)]
pub struct Device {
    pub id: i64,
    pub account_id: i64,
    pub installation_id: String,
    pub display_name: String,
    pub platform: String,
    pub last_seen_at: Option<i64>,
    pub last_sync_at: Option<i64>,
    /// 被管理员断开的时间（Unix 秒，NULL = 正常）。断开只踢下线、不删槽位：
    /// 该设备的同步请求一律 403 `device_revoked`，客户端据此清掉本地令牌；
    /// 在设备上重新登录同一账号会清空这一列，绑定随即恢复。
    pub revoked_at: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub file_name: String,
    pub size: i64,
    pub sha256: String,
    pub tick: Option<i64>,
    pub updated_at: i64,
}

// ---- 建库 ----

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS account (
  id            INTEGER PRIMARY KEY,
  username      TEXT    NOT NULL UNIQUE,
  password_hash TEXT    NOT NULL,
  created_at    INTEGER NOT NULL,
  is_admin      INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS device (
  id              INTEGER PRIMARY KEY,
  account_id      INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
  installation_id TEXT    NOT NULL,
  display_name    TEXT    NOT NULL,
  platform        TEXT    NOT NULL,
  last_seen_at    INTEGER,
  last_sync_at    INTEGER,
  revoked_at      INTEGER,
  UNIQUE (account_id, installation_id)
);
CREATE TABLE IF NOT EXISTS snapshot (
  id              INTEGER PRIMARY KEY,
  account_id      INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
  installation_id TEXT    NOT NULL,
  file_name       TEXT    NOT NULL,
  size            INTEGER NOT NULL,
  sha256          TEXT    NOT NULL,
  tick            INTEGER,
  updated_at      INTEGER NOT NULL,
  UNIQUE (account_id, installation_id, file_name)
);
CREATE TABLE IF NOT EXISTS token (
  token      TEXT    PRIMARY KEY,
  account_id INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
  created_at INTEGER NOT NULL
);
"#;

pub fn open(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;")?;
    conn.execute_batch(SCHEMA)?;
    migrate(&conn)?;
    Ok(conn)
}

/// 老库补列：`is_admin` 是后加的，`CREATE TABLE IF NOT EXISTS` 不会给已存在的
/// 表补。重复执行会返回「duplicate column」，忽略即可。补完后确保**至少有一个**
/// 管理员 —— 升级前唯一的那个账号本来就等于管理员（那时后台只认 admin.json，
/// 库里每个账号都是自己），不提升它会让升级后的管理后台无人可进。
fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    let _ = conn.execute(
        "ALTER TABLE account ADD COLUMN is_admin INTEGER NOT NULL DEFAULT 0",
        [],
    );
    // 断开标记：既能踢掉长时间不用的设备，又不会让它在下一轮同步里自动绑回来
    let _ = conn.execute("ALTER TABLE device ADD COLUMN revoked_at INTEGER", []);
    conn.execute(
        "UPDATE account SET is_admin = 1
         WHERE id = (SELECT MIN(id) FROM account)
           AND NOT EXISTS (SELECT 1 FROM account WHERE is_admin = 1)",
        [],
    )?;
    Ok(())
}

/// 账上有没有任何账号（管理端据此判断要不要显示「创建管理员」卡片）。
pub fn has_any_account(conn: &Connection) -> rusqlite::Result<bool> {
    let n: i64 = conn.query_row("SELECT COUNT(*) FROM account", [], |r| r.get(0))?;
    Ok(n > 0)
}

// ---- 账号 ----

pub fn create_account(
    conn: &Connection,
    username: &str,
    password_hash: &str,
    is_admin: bool,
) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO account (username, password_hash, created_at, is_admin)
         VALUES (:username, :hash, :now, :admin)",
        named_params! {
            ":username": username,
            ":hash": password_hash,
            ":now": now_unix(),
            ":admin": if is_admin { 1 } else { 0 },
        },
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn set_admin(conn: &Connection, id: i64, on: bool) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE account SET is_admin = :a WHERE id = :i",
        named_params! { ":a": if on { 1 } else { 0 }, ":i": id },
    )?;
    Ok(())
}

fn row_to_account(r: &rusqlite::Row<'_>) -> rusqlite::Result<Account> {
    Ok(Account {
        id: r.get(0)?,
        username: r.get(1)?,
        password_hash: r.get(2)?,
        created_at: r.get(3)?,
        is_admin: r.get::<_, i64>(4)? != 0,
    })
}

pub fn find_account_by_name(conn: &Connection, username: &str) -> rusqlite::Result<Option<Account>> {
    conn.query_row(
        "SELECT id, username, password_hash, created_at, is_admin
         FROM account WHERE username = :u",
        named_params! { ":u": username },
        row_to_account,
    )
    .optional()
}

pub fn find_account_by_id(conn: &Connection, id: i64) -> rusqlite::Result<Option<Account>> {
    conn.query_row(
        "SELECT id, username, password_hash, created_at, is_admin
         FROM account WHERE id = :i",
        named_params! { ":i": id },
        row_to_account,
    )
    .optional()
}

pub fn list_accounts(conn: &Connection) -> rusqlite::Result<Vec<Account>> {
    let mut stmt = conn.prepare(
        "SELECT id, username, password_hash, created_at, is_admin FROM account ORDER BY id",
    )?;
    let rows = stmt.query_map([], row_to_account)?;
    rows.collect()
}

pub fn update_password(
    conn: &Connection,
    account_id: i64,
    password_hash: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE account SET password_hash = :h WHERE id = :i",
        named_params! { ":h": password_hash, ":i": account_id },
    )?;
    Ok(())
}

/// 删除账号及其全部从属数据（token/device/snapshot 行）。文件由调用方删。
pub fn delete_account(conn: &Connection, account_id: i64) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM token WHERE account_id = :i", named_params! { ":i": account_id })?;
    conn.execute("DELETE FROM snapshot WHERE account_id = :i", named_params! { ":i": account_id })?;
    conn.execute("DELETE FROM device WHERE account_id = :i", named_params! { ":i": account_id })?;
    conn.execute("DELETE FROM account WHERE id = :i", named_params! { ":i": account_id })?;
    Ok(())
}

// ---- 令牌 ----

pub fn issue_token(conn: &Connection, account_id: i64, token: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO token (token, account_id, created_at) VALUES (:t, :a, :now)",
        named_params! { ":t": token, ":a": account_id, ":now": now_unix() },
    )?;
    Ok(())
}

pub fn account_for_token(conn: &Connection, token: &str) -> rusqlite::Result<Option<Account>> {
    conn.query_row(
        "SELECT a.id, a.username, a.password_hash, a.created_at, a.is_admin
         FROM token t JOIN account a ON a.id = t.account_id WHERE t.token = :t",
        named_params! { ":t": token },
        row_to_account,
    )
    .optional()
}

pub fn delete_tokens_of(conn: &Connection, account_id: i64) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM token WHERE account_id = :i", named_params! { ":i": account_id })?;
    Ok(())
}

// ---- 设备 ----

/// 注册或更新本机设备（upsert），返回设备 id。同时刷新 last_seen_at。
pub fn upsert_device(
    conn: &Connection,
    account_id: i64,
    installation_id: &str,
    display_name: &str,
    platform: &str,
) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO device (account_id, installation_id, display_name, platform, last_seen_at)
         VALUES (:a, :i, :d, :p, :now)
         ON CONFLICT (account_id, installation_id) DO UPDATE SET
           display_name = excluded.display_name,
           platform = excluded.platform,
           last_seen_at = excluded.last_seen_at",
        named_params! {
            ":a": account_id,
            ":i": installation_id,
            ":d": display_name,
            ":p": platform,
            ":now": now_unix(),
        },
    )?;
    let id: i64 = conn.query_row(
        "SELECT id FROM device WHERE account_id = :a AND installation_id = :i",
        named_params! { ":a": account_id, ":i": installation_id },
        |r| r.get(0),
    )?;
    Ok(id)
}

/// device 表的统一读法：四处查询用同一份列序，加列时只改这里。
fn row_to_device(r: &rusqlite::Row) -> rusqlite::Result<Device> {
    Ok(Device {
        id: r.get(0)?,
        account_id: r.get(1)?,
        installation_id: r.get(2)?,
        display_name: r.get(3)?,
        platform: r.get(4)?,
        last_seen_at: r.get(5)?,
        last_sync_at: r.get(6)?,
        revoked_at: r.get(7)?,
    })
}

const DEVICE_COLS: &str =
    "id, account_id, installation_id, display_name, platform, last_seen_at, last_sync_at, revoked_at";

pub fn list_devices(conn: &Connection, account_id: i64) -> rusqlite::Result<Vec<Device>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {DEVICE_COLS} FROM device WHERE account_id = :a ORDER BY id"
    ))?;
    let rows = stmt.query_map(named_params! { ":a": account_id }, row_to_device)?;
    rows.collect()
}

pub fn list_all_devices(conn: &Connection) -> rusqlite::Result<Vec<Device>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {DEVICE_COLS} FROM device ORDER BY account_id, id"
    ))?;
    let rows = stmt.query_map([], row_to_device)?;
    rows.collect()
}

pub fn find_device(
    conn: &Connection,
    account_id: i64,
    installation_id: &str,
) -> rusqlite::Result<Option<Device>> {
    conn.query_row(
        &format!("SELECT {DEVICE_COLS} FROM device WHERE account_id = :a AND installation_id = :i"),
        named_params! { ":a": account_id, ":i": installation_id },
        row_to_device,
    )
    .optional()
}

pub fn find_any_device(conn: &Connection, installation_id: &str) -> rusqlite::Result<Option<Device>> {
    conn.query_row(
        &format!("SELECT {DEVICE_COLS} FROM device WHERE installation_id = :i"),
        named_params! { ":i": installation_id },
        row_to_device,
    )
    .optional()
}

pub fn touch_device_seen(conn: &Connection, device_id: i64) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE device SET last_seen_at = :now WHERE id = :i",
        named_params! { ":now": now_unix(), ":i": device_id },
    )?;
    Ok(())
}

/// 解绑设备：删行。调用方负责删磁盘文件与快照行。
pub fn delete_device(conn: &Connection, device_id: i64) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM device WHERE id = :i", named_params! { ":i": device_id })?;
    Ok(())
}

/// 断开一台设备：只打标记，不动槽位与快照。返回是否真的改了
/// （`false` = 这台设备已经是断开态）。
///
/// 不删行的原因：删了之后客户端下一轮 `POST /api/devices` 会当场重新注册，
/// 「断开」瞬间失效。标记留下来，注册/上传一律拒绝，客户端才能被踢下线；
/// 只有在设备上重新登录（`clear_revocation`）才会恢复绑定。
pub fn revoke_device(
    conn: &Connection,
    account_id: i64,
    installation_id: &str,
) -> rusqlite::Result<bool> {
    let n = conn.execute(
        "UPDATE device SET revoked_at = :now
         WHERE account_id = :a AND installation_id = :i AND revoked_at IS NULL",
        named_params! { ":a": account_id, ":i": installation_id, ":now": now_unix() },
    )?;
    Ok(n > 0)
}

/// 解除断开标记：该设备重新登录同一账号时调用。
pub fn clear_revocation(
    conn: &Connection,
    account_id: i64,
    installation_id: &str,
) -> rusqlite::Result<bool> {
    let n = conn.execute(
        "UPDATE device SET revoked_at = NULL
         WHERE account_id = :a AND installation_id = :i AND revoked_at IS NOT NULL",
        named_params! { ":a": account_id, ":i": installation_id },
    )?;
    Ok(n > 0)
}

/// 该设备是否处于断开态。设备不存在按「未断开」处理（会走正常注册流程）。
pub fn is_device_revoked(
    conn: &Connection,
    account_id: i64,
    installation_id: &str,
) -> rusqlite::Result<bool> {
    let v: i64 = conn.query_row(
        "SELECT EXISTS(
           SELECT 1 FROM device
           WHERE account_id = :a AND installation_id = :i AND revoked_at IS NOT NULL)",
        named_params! { ":a": account_id, ":i": installation_id },
        |r| r.get(0),
    )?;
    Ok(v != 0)
}

// ---- 快照 ----

/// 写入/覆盖一个快照的元数据（整份覆盖语义），并刷新设备 last_sync_at。
pub fn upsert_snapshot(
    conn: &Connection,
    account_id: i64,
    installation_id: &str,
    file_name: &str,
    size: i64,
    sha256: &str,
    tick: Option<i64>,
) -> rusqlite::Result<()> {
    let now = now_unix();
    conn.execute(
        "INSERT INTO snapshot (account_id, installation_id, file_name, size, sha256, tick, updated_at)
         VALUES (:a, :i, :f, :s, :h, :t, :now)
         ON CONFLICT (account_id, installation_id, file_name) DO UPDATE SET
           size = excluded.size, sha256 = excluded.sha256, tick = excluded.tick,
           updated_at = excluded.updated_at",
        named_params! {
            ":a": account_id,
            ":i": installation_id,
            ":f": file_name,
            ":s": size,
            ":h": sha256,
            ":t": tick,
            ":now": now,
        },
    )?;
    conn.execute(
        "UPDATE device SET last_sync_at = :now, last_seen_at = :now
         WHERE account_id = :a AND installation_id = :i",
        named_params! { ":now": now, ":a": account_id, ":i": installation_id },
    )?;
    Ok(())
}

pub fn list_snapshots(
    conn: &Connection,
    account_id: i64,
    installation_id: &str,
) -> rusqlite::Result<Vec<Snapshot>> {
    let mut stmt = conn.prepare(
        "SELECT file_name, size, sha256, tick, updated_at FROM snapshot
         WHERE account_id = :a AND installation_id = :i ORDER BY file_name",
    )?;
    let rows = stmt.query_map(
        named_params! { ":a": account_id, ":i": installation_id },
        |r| {
            Ok(Snapshot {
                file_name: r.get(0)?,
                size: r.get(1)?,
                sha256: r.get(2)?,
                tick: r.get(3)?,
                updated_at: r.get(4)?,
            })
        },
    )?;
    rows.collect()
}

pub fn delete_snapshots_of(
    conn: &Connection,
    account_id: i64,
    installation_id: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM snapshot WHERE account_id = :a AND installation_id = :i",
        named_params! { ":a": account_id, ":i": installation_id },
    )?;
    Ok(())
}

/// 某账号全部设备的快照聚合（管理页「同步记录」标签）。
pub struct DeviceStats {
    pub installation_id: String,
    pub file_count: i64,
    pub total_size: i64,
    pub last_sync_at: Option<i64>,
}

pub fn snapshot_stats(conn: &Connection, account_id: i64) -> rusqlite::Result<Vec<DeviceStats>> {
    let mut stmt = conn.prepare(
        "SELECT installation_id, COUNT(*), COALESCE(SUM(size), 0), MAX(updated_at)
         FROM snapshot WHERE account_id = :a GROUP BY installation_id ORDER BY installation_id",
    )?;
    let rows = stmt.query_map(named_params! { ":a": account_id }, |r| {
        Ok(DeviceStats {
            installation_id: r.get(0)?,
            file_count: r.get(1)?,
            total_size: r.get(2)?,
            last_sync_at: r.get(3)?,
        })
    })?;
    rows.collect()
}

/// 管理页顶栏实时状态（`GET /api/admin/stats`）。
///
/// 4 个数全在 device + snapshot 表上单 SQL 聚合：
/// - total_devices   总注册数
/// - online_devices  last_seen_at >= now - 5 min
/// - active_24h      last_sync_at >= now - 24 h
/// - total_size_bytes 所有设备快照本体的累计字节（disk usage，**不是** 24h delta）
///
/// "在线"阈值 5 分钟硬编码于前端：与 `last_seen_at` 语义对齐（device 注册
/// 或上传快照时刷新），由前端把"5 分钟内有联系"映射成"在线"。SYNC-PLAN
/// §5 明确不存同步历史流水，故不能给真"24h 流量"——用"24h 活跃设备数" +
/// "累计占用"两数代替，labels 诚实。
pub struct AdminStats {
    pub total_devices: i64,
    pub online_devices: i64,
    pub active_24h: i64,
    pub total_size_bytes: i64,
}

pub fn admin_stats(conn: &Connection, now: i64) -> rusqlite::Result<AdminStats> {
    // last_seen_at 与 last_sync_at 都是 unix 秒（0 = 从未联系 / 从未同步）。
    // 累计字节是 snapshot.size 的总合（device 表无 total_size 列）。
    // 用标量子查询拿累计字节，避免与 device JOIN 时按 device 数倍增。
    let (total, online, active, bytes): (i64, i64, i64, i64) = conn.query_row(
        "SELECT COUNT(*),
                COALESCE(SUM(CASE WHEN last_seen_at >= ?1 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN last_sync_at >= ?2 THEN 1 ELSE 0 END), 0),
                COALESCE((SELECT SUM(size) FROM snapshot), 0)
         FROM device",
        [now - 300, now - 86_400],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    Ok(AdminStats { total_devices: total, online_devices: online, active_24h: active, total_size_bytes: bytes })
}

// ---- 磁盘文件路径 ----

/// 快照本体落点：`<data_dir>/<account_id>/<installation_id>/<file_name>`。
/// 调用方必须已校验 installation_id 与 file_name 的字符集（防目录穿越）。
pub fn snapshot_path(data_dir: &Path, account_id: i64, installation_id: &str, file_name: &str) -> PathBuf {
    data_dir
        .join(account_id.to_string())
        .join(installation_id)
        .join(file_name)
}

pub fn device_dir(data_dir: &Path, account_id: i64, installation_id: &str) -> PathBuf {
    data_dir.join(account_id.to_string()).join(installation_id)
}

pub fn account_dir(data_dir: &Path, account_id: i64) -> PathBuf {
    data_dir.join(account_id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_conn() -> Connection {
        // 秒级时间戳 + 进程内自增：并行测试之间不得共享同一个库文件
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        open(&std::env::temp_dir().join(format!(
            "heng-sync-db-{}-{}-{n}.db",
            std::process::id(),
            now_unix()
        )))
        .unwrap()
    }

    #[test]
    fn schema_and_account_crud() {
        let conn = tmp_conn();
        let id = create_account(&conn, "alice", "hash", true).unwrap();
        assert!(find_account_by_name(&conn, "alice").unwrap().is_some());
        assert!(find_account_by_name(&conn, "bob").unwrap().is_none());
        update_password(&conn, id, "hash2").unwrap();
        assert_eq!(
            find_account_by_id(&conn, id).unwrap().unwrap().password_hash,
            "hash2"
        );
        // 同名唯一约束
        assert!(create_account(&conn, "alice", "x", false).is_err());
        delete_account(&conn, id).unwrap();
        assert!(find_account_by_name(&conn, "alice").unwrap().is_none());
    }

    #[test]
    fn device_upsert_and_cascade() {
        let conn = tmp_conn();
        let acc = create_account(&conn, "alice", "h", false).unwrap();
        upsert_device(&conn, acc, "win-a-1A2B3C", "台式机", "windows").unwrap();
        upsert_device(&conn, acc, "win-a-1A2B3C", "台式机2", "windows").unwrap();
        let devs = list_devices(&conn, acc).unwrap();
        assert_eq!(devs.len(), 1);
        assert_eq!(devs[0].display_name, "台式机2");
        // 快照 upsert（覆盖）
        upsert_snapshot(&conn, acc, "win-a-1A2B3C", "rime_ice.userdb.txt", 100, "aa", Some(5)).unwrap();
        upsert_snapshot(&conn, acc, "win-a-1A2B3C", "rime_ice.userdb.txt", 200, "bb", Some(6)).unwrap();
        let snaps = list_snapshots(&conn, acc, "win-a-1A2B3C").unwrap();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].size, 200);
        assert_eq!(snaps[0].sha256, "bb");
        // last_sync_at 已被刷新
        assert!(list_devices(&conn, acc).unwrap()[0].last_sync_at.is_some());
        // 删账号级联设备与快照
        delete_account(&conn, acc).unwrap();
        assert!(list_devices(&conn, acc).unwrap().is_empty());
        assert!(list_snapshots(&conn, acc, "win-a-1A2B3C").unwrap().is_empty());
    }

    #[test]
    fn token_roundtrip() {
        let conn = tmp_conn();
        let acc = create_account(&conn, "alice", "h", false).unwrap();
        issue_token(&conn, acc, "tok123").unwrap();
        let a = account_for_token(&conn, "tok123").unwrap().unwrap();
        assert_eq!(a.username, "alice");
        assert!(account_for_token(&conn, "nope").unwrap().is_none());
        delete_tokens_of(&conn, acc).unwrap();
        assert!(account_for_token(&conn, "tok123").unwrap().is_none());
    }
}
