//! SQLite 数据层（docs/SYNC-PLAN.md §4）。
//!
//! 表结构三张：`account` / `device` / `snapshot`，另加 `token` 存放长期登录
//! 令牌。快照本体不落库，只存元数据；文件本体在磁盘
//! `<data_dir>/<account_id>/<installation_id>/<file_name>`。
//!
//! `account` 同时服务**客户端登录**与**管理后台**：每个账号都用同一个令牌进
//! `/admin`，管理自己的设备与口令；`is_root = 1` 的账号额外能管理其他账号与
//! 全系统设备。管理端没有独立凭据文件。
//!
//! `Connection` 非 `Sync`，整个服务用一把 `Mutex` 串行化写路径。同步是低频
//! 操作（默认 30 分钟一轮），锁不构成瓶颈。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{named_params, Connection, OptionalExtension};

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

// ---- 行模型 ----

#[derive(Debug, Clone)]
pub struct Account {
    pub id: i64,
    pub username: String,
    pub password_hash: String,
    pub created_at: i64,
    /// 系统管理员（root）：只有它能管别的账号与全系统设备。普通账号能管自己
    /// 的设备、口令与令牌，但看不到别人的。库为空时创建的第一个账号自动是 root。
    pub is_root: bool,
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

#[derive(Debug, Clone)]
pub struct ClipboardItem {
    pub id: i64,
    pub account_id: i64,
    pub installation_id: String,
    pub device_name: String,
    pub platform: String,
    pub kind: String,
    pub content: String,
    pub content_hash: String,
    pub pinned: bool,
    pub created_at: i64,
    pub expires_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountPhrase {
    pub code: String,
    pub text: String,
    pub weight: i64,
    pub updated_at: i64,
    pub deleted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountPersonal {
    pub payload: String,
    pub encrypted: bool,
    pub updated_at: i64,
}

/// 账号级全端共享词库（每账号每词库名一份，多端上传时自动词条级 LWW 合并）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountUserdb {
    pub account_id: i64,
    pub file_name: String,
    pub display_name: String,
    pub display_name_custom: bool,
    /// `"user"`（个人学习词库，如 `rime_ice.userdb.txt`）或 `"imported"`（服务端独立导入的只读叠加词库）。
    pub kind: String,
    pub size: i64,
    pub sha256: String,
    pub tick: Option<i64>,
    pub entry_count: i64,
    pub updated_at: i64,
}

/// 常见词库文件名的内置中文默认名兜底（老客户端未上报中文名时使用）。
pub fn default_userdb_display_name(file_name: &str) -> String {
    let stem = file_name.strip_suffix(".userdb.txt").unwrap_or(file_name);
    match stem {
        "rime_ice" => "雾凇拼音（个人词库）".to_string(),
        "double_pinyin_flypy" => "小鹤双拼".to_string(),
        "double_pinyin" => "自然码双拼".to_string(),
        "double_pinyin_mspy" => "微软双拼".to_string(),
        "double_pinyin_abc" => "智能 ABC 双拼".to_string(),
        "double_pinyin_sogou" => "搜狗双拼".to_string(),
        "double_pinyin_ziguang" => "紫光双拼".to_string(),
        "double_pinyin_jiajia" => "拼音加加双拼".to_string(),
        "t9" => "中文九键".to_string(),
        "luna_pinyin" => "朙月拼音".to_string(),
        other => other.to_string(),
    }
}

/// 单账号自定义短语有效条目上限。
pub const MAX_PHRASES_PER_ACCOUNT: usize = 5000;

/// 剪贴板非置顶记录默认保留时长：24 小时（置顶项不过期）。
pub const CLIPBOARD_DEFAULT_TTL_SECS: i64 = 86_400;
/// 每账号最多保留的非置顶剪贴板条数（超限自动淘汰最旧的非置顶项）。
pub const CLIPBOARD_MAX_NON_PINNED: i64 = 50;
/// 后台 Web 会话令牌默认有效期：7 天（客户端设备同步令牌仍长期有效，由设备断开/改密作废）。
pub const SESSION_TOKEN_TTL_SECS: i64 = 7 * 86_400;
/// 单账号最多同时保留的后台会话令牌数（超限自动淘汰最旧的会话令牌）。
pub const MAX_SESSION_TOKENS_PER_ACCOUNT: i64 = 16;

// ---- 建库 ----

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS account (
  id            INTEGER PRIMARY KEY,
  username      TEXT    NOT NULL UNIQUE,
  password_hash TEXT    NOT NULL,
  created_at    INTEGER NOT NULL,
  -- 系统管理员（root）：唯一能管理其他账号与全系统设备的角色
  is_root       INTEGER NOT NULL DEFAULT 0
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
  -- 签发时对应的设备（客户端登录会带 installation_id）；NULL = 后台会话令牌，
  -- 不随「断开设备」被删（见 delete_tokens_for_device）
  installation_id TEXT,
  created_at INTEGER NOT NULL,
  -- 过期时间（Unix 秒；NULL = 长期有效的客户端同步令牌，非 NULL = 后台会话 TTL）
  expires_at INTEGER
);
CREATE TABLE IF NOT EXISTS clipboard_item (
  id              INTEGER PRIMARY KEY AUTOINCREMENT,
  account_id      INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
  installation_id TEXT    NOT NULL,
  device_name     TEXT    NOT NULL DEFAULT '',
  platform        TEXT    NOT NULL DEFAULT '',
  kind            TEXT    NOT NULL DEFAULT 'text',
  content         TEXT    NOT NULL,
  content_hash    TEXT    NOT NULL,
  pinned          INTEGER NOT NULL DEFAULT 0,
  created_at      INTEGER NOT NULL,
  expires_at      INTEGER
);
CREATE INDEX IF NOT EXISTS idx_clipboard_account_id
  ON clipboard_item (account_id, id DESC);
-- 每台设备一份个性化配置备份（外观/方案/快捷键/选项等，JSON 文本，服务端不解析）。
-- 每设备一份而不是账号一份：两台机器的显示设置可以各存各的；重装后换新的
-- installation_id，在设置页从列表里挑一台恢复即可。
CREATE TABLE IF NOT EXISTS profile (
  account_id      INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
  installation_id TEXT    NOT NULL,
  payload         TEXT    NOT NULL,
  updated_at      INTEGER NOT NULL,
  PRIMARY KEY (account_id, installation_id)
);
-- 跨设备同步自定义短语（按 (account_id, code, text) 唯一，LWW 时间戳 + 墓碑同步）。
CREATE TABLE IF NOT EXISTS account_phrase (
  account_id  INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
  code        TEXT    NOT NULL,
  text        TEXT    NOT NULL,
  weight      INTEGER NOT NULL DEFAULT 100,
  updated_at  INTEGER NOT NULL,
  deleted     INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (account_id, code, text)
);
-- 跨设备同步个人信息补全配置（每账号一份，客户端设口令时存 E2EE v1 密文，否则存明文 JSON）。
CREATE TABLE IF NOT EXISTS account_personal (
  account_id  INTEGER PRIMARY KEY REFERENCES account(id) ON DELETE CASCADE,
  payload     TEXT    NOT NULL,
  encrypted   INTEGER NOT NULL DEFAULT 0,
  updated_at  INTEGER NOT NULL
);
-- 账号级全端共享词库（每账号每词库文件一份；多端上传时自动词条级 LWW 合并，删除或重装设备不丢词库）。
CREATE TABLE IF NOT EXISTS account_userdb (
  account_id          INTEGER NOT NULL REFERENCES account(id) ON DELETE CASCADE,
  file_name           TEXT    NOT NULL,
  display_name        TEXT    NOT NULL DEFAULT '',
  display_name_custom INTEGER NOT NULL DEFAULT 0,
  kind                TEXT    NOT NULL DEFAULT 'user',
  size                INTEGER NOT NULL,
  sha256              TEXT    NOT NULL,
  tick                INTEGER,
  entry_count         INTEGER NOT NULL DEFAULT 0,
  updated_at          INTEGER NOT NULL,
  PRIMARY KEY (account_id, file_name)
);
"#;

pub fn open(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;")?;
    conn.execute_batch(SCHEMA)?;
    migrate(&conn)?;
    Ok(conn)
}

/// 老库补列：`CREATE TABLE IF NOT EXISTS` 不会给已存在的表补列，重复执行会
/// 返回「duplicate column」，忽略即可。
///
/// - `is_admin` → `is_root`：角色重构，原来的管理员就是系统 owner。补列、
///   回填、再把旧列删掉（SQLite ≥3.35 支持 DROP COLUMN；不支持时留着也无害，
///   代码已不再读写它）。
/// - 补完后确保**至少有一个** root —— 否则管理后台无人可进。
fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    let _ = conn.execute(
        "ALTER TABLE account ADD COLUMN is_root INTEGER NOT NULL DEFAULT 0",
        [],
    );
    if conn
        .prepare("SELECT 1 FROM pragma_table_info('account') WHERE name = 'is_admin'")
        .and_then(|mut s| s.exists([]))
        .unwrap_or(false)
    {
        let _ = conn.execute("UPDATE account SET is_root = 1 WHERE is_admin = 1", []);
        let _ = conn.execute("ALTER TABLE account DROP COLUMN is_admin", []);
    }
    // 断开标记：既能踢掉长时间不用的设备，又不会让它在下一轮同步里自动绑回来
    let _ = conn.execute("ALTER TABLE device ADD COLUMN revoked_at INTEGER", []);
    // 令牌归属设备：断开设备时按它删令牌。老库补列后历史令牌是 NULL，不绑定设备
    // （升级前签发的令牌无法追溯归属；下次登录会换成带设备的新令牌）
    let _ = conn.execute("ALTER TABLE token ADD COLUMN installation_id TEXT", []);
    // 共享词库中文名与类型列（兼容已创建的旧表）
    let _ = conn.execute(
        "ALTER TABLE account_userdb ADD COLUMN display_name TEXT NOT NULL DEFAULT ''",
        [],
    );
    let _ = conn.execute(
        "ALTER TABLE account_userdb ADD COLUMN display_name_custom INTEGER NOT NULL DEFAULT 0",
        [],
    );
    let _ = conn.execute(
        "ALTER TABLE account_userdb ADD COLUMN kind TEXT NOT NULL DEFAULT 'user'",
        [],
    );
    conn.execute(
        "UPDATE account SET is_root = 1
         WHERE id = (SELECT MIN(id) FROM account)
           AND NOT EXISTS (SELECT 1 FROM account WHERE is_root = 1)",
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
    is_root: bool,
) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO account (username, password_hash, created_at, is_root)
         VALUES (:username, :hash, :now, :root)",
        named_params! {
            ":username": username,
            ":hash": password_hash,
            ":now": now_unix(),
            ":root": if is_root { 1 } else { 0 },
        },
    )?;
    Ok(conn.last_insert_rowid())
}

fn row_to_account(r: &rusqlite::Row<'_>) -> rusqlite::Result<Account> {
    Ok(Account {
        id: r.get(0)?,
        username: r.get(1)?,
        password_hash: r.get(2)?,
        created_at: r.get(3)?,
        is_root: r.get::<_, i64>(4)? != 0,
    })
}

pub fn find_account_by_name(conn: &Connection, username: &str) -> rusqlite::Result<Option<Account>> {
    conn.query_row(
        "SELECT id, username, password_hash, created_at, is_root
         FROM account WHERE username = :u",
        named_params! { ":u": username },
        row_to_account,
    )
    .optional()
}

pub fn find_account_by_id(conn: &Connection, id: i64) -> rusqlite::Result<Option<Account>> {
    conn.query_row(
        "SELECT id, username, password_hash, created_at, is_root
         FROM account WHERE id = :i",
        named_params! { ":i": id },
        row_to_account,
    )
    .optional()
}

pub fn find_root_account(conn: &Connection) -> rusqlite::Result<Option<Account>> {
    conn.query_row(
        "SELECT id, username, password_hash, created_at, is_root
         FROM account WHERE is_root = 1 ORDER BY id LIMIT 1",
        [],
        row_to_account,
    )
    .optional()
}

pub fn list_accounts(conn: &Connection) -> rusqlite::Result<Vec<Account>> {
    let mut stmt = conn.prepare(
        "SELECT id, username, password_hash, created_at, is_root FROM account ORDER BY id",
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

/// 删除账号及其全部从属数据（userdb/clipboard/profile/phrase/personal/token/snapshot/device 行）。文件由调用方删。
pub fn delete_account(conn: &Connection, account_id: i64) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute("DELETE FROM account_userdb WHERE account_id = :i", named_params! { ":i": account_id })?;
    tx.execute("DELETE FROM account_phrase WHERE account_id = :i", named_params! { ":i": account_id })?;
    tx.execute("DELETE FROM account_personal WHERE account_id = :i", named_params! { ":i": account_id })?;
    tx.execute("DELETE FROM clipboard_item WHERE account_id = :i", named_params! { ":i": account_id })?;
    tx.execute("DELETE FROM profile WHERE account_id = :i", named_params! { ":i": account_id })?;
    tx.execute("DELETE FROM token WHERE account_id = :i", named_params! { ":i": account_id })?;
    tx.execute("DELETE FROM snapshot WHERE account_id = :i", named_params! { ":i": account_id })?;
    tx.execute("DELETE FROM device WHERE account_id = :i", named_params! { ":i": account_id })?;
    tx.execute("DELETE FROM account WHERE id = :i", named_params! { ":i": account_id })?;
    tx.commit()
}

// ---- 令牌 ----

/// 签发长期同步令牌（或无过期时间的测试令牌）。`installation_id` 为 `Some`
/// 表示这是某台设备的同步令牌，断开/解绑该设备时会被一并删掉。
pub fn issue_token(
    conn: &Connection,
    account_id: i64,
    token: &str,
    installation_id: Option<&str>,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO token (token, account_id, installation_id, created_at, expires_at)
         VALUES (:t, :a, :i, :now, NULL)",
        named_params! {
            ":t": token,
            ":a": account_id,
            ":i": installation_id,
            ":now": now_unix(),
        },
    )?;
    Ok(())
}

/// 签发后台会话令牌（不绑定设备、带 TTL、受每账号上限约束）。
/// 同时清理该账号已过期的令牌与超出上限的最旧后台会话令牌。
pub fn issue_session_token(
    conn: &Connection,
    account_id: i64,
    token: &str,
    ttl_secs: i64,
    max_sessions: i64,
) -> rusqlite::Result<()> {
    let now = now_unix();
    let expires_at = now + ttl_secs.max(1);
    conn.execute(
        "DELETE FROM token WHERE account_id = :a AND expires_at IS NOT NULL AND expires_at <= :now",
        named_params! { ":a": account_id, ":now": now },
    )?;
    conn.execute(
        "INSERT INTO token (token, account_id, installation_id, created_at, expires_at)
         VALUES (:t, :a, NULL, :now, :exp)",
        named_params! {
            ":t": token,
            ":a": account_id,
            ":now": now,
            ":exp": expires_at,
        },
    )?;
    conn.execute(
        "DELETE FROM token
         WHERE rowid IN (
           SELECT rowid FROM token
           WHERE account_id = :a AND installation_id IS NULL
           ORDER BY rowid DESC
           LIMIT -1 OFFSET :keep
         )",
        named_params! { ":a": account_id, ":keep": max_sessions.max(1) },
    )?;
    Ok(())
}

/// 删掉单枚令牌（后台退出登录时调用）。返回是否命中删除。
pub fn delete_token(conn: &Connection, token: &str) -> rusqlite::Result<bool> {
    let n = conn.execute("DELETE FROM token WHERE token = :t", named_params! { ":t": token })?;
    Ok(n > 0)
}

/// 删掉某台设备的全部令牌（断开 / 解绑时调用）。返回删除条数。
///
/// 只删绑定了这台设备的令牌：后台会话令牌（`installation_id IS NULL`）不动，
/// 所以在后台「断开本机」不会把当前后台会话一起踢掉。
pub fn delete_tokens_for_device(
    conn: &Connection,
    account_id: i64,
    installation_id: &str,
) -> rusqlite::Result<usize> {
    conn.execute(
        "DELETE FROM token WHERE account_id = :a AND installation_id = :i",
        named_params! { ":a": account_id, ":i": installation_id },
    )
}

pub fn account_for_token(conn: &Connection, token: &str) -> rusqlite::Result<Option<Account>> {
    conn.query_row(
        "SELECT a.id, a.username, a.password_hash, a.created_at, a.is_root
         FROM token t JOIN account a ON a.id = t.account_id
         WHERE t.token = :t AND (t.expires_at IS NULL OR t.expires_at > :now)",
        named_params! { ":t": token, ":now": now_unix() },
        row_to_account,
    )
    .optional()
}

pub fn delete_tokens_of(conn: &Connection, account_id: i64) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM token WHERE account_id = :i", named_params! { ":i": account_id })?;
    Ok(())
}

// ---- 设备配置备份 ----

/// 列表项：每台设备一份，payload 是 JSON 文本。
#[derive(Debug, Clone)]
pub struct ProfileRow {
    pub installation_id: String,
    pub updated_at: i64,
    pub size: i64,
}

/// 写入/覆盖一台设备的配置备份，返回更新时间。服务端不解析内容。
pub fn upsert_profile(
    conn: &Connection,
    account_id: i64,
    installation_id: &str,
    payload: &str,
) -> rusqlite::Result<i64> {
    let now = now_unix();
    conn.execute(
        "INSERT INTO profile (account_id, installation_id, payload, updated_at)
         VALUES (:a, :i, :p, :now)
         ON CONFLICT(account_id, installation_id) DO UPDATE SET
           payload = excluded.payload, updated_at = excluded.updated_at",
        named_params! {
            ":a": account_id,
            ":i": installation_id,
            ":p": payload,
            ":now": now,
        },
    )?;
    Ok(now)
}

pub fn get_profile(
    conn: &Connection,
    account_id: i64,
    installation_id: &str,
) -> rusqlite::Result<Option<(String, i64)>> {
    conn.query_row(
        "SELECT payload, updated_at FROM profile
         WHERE account_id = :a AND installation_id = :i",
        named_params! { ":a": account_id, ":i": installation_id },
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
}

pub fn list_profiles(conn: &Connection, account_id: i64) -> rusqlite::Result<Vec<ProfileRow>> {
    // SQLite 的 LENGTH(TEXT) 返回字符数，CAST AS BLOB 才是精确 UTF-8 字节数（与 PUT 返回的 payload.len() 一致）
    let mut stmt = conn.prepare(
        "SELECT installation_id, updated_at, LENGTH(CAST(payload AS BLOB)) FROM profile
         WHERE account_id = :a ORDER BY updated_at DESC",
    )?;
    let rows = stmt.query_map(named_params! { ":a": account_id }, |r| {
        Ok(ProfileRow {
            installation_id: r.get(0)?,
            updated_at: r.get(1)?,
            size: r.get(2)?,
        })
    })?;
    rows.collect()
}

pub fn count_profiles(conn: &Connection, account_id: i64) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COUNT(*) FROM profile WHERE account_id = :a",
        named_params! { ":a": account_id },
        |r| r.get(0),
    )
}

pub fn has_profile(
    conn: &Connection,
    account_id: i64,
    installation_id: &str,
) -> rusqlite::Result<bool> {
    let v: i64 = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM profile WHERE account_id = :a AND installation_id = :i)",
        named_params! { ":a": account_id, ":i": installation_id },
        |r| r.get(0),
    )?;
    Ok(v != 0)
}

pub fn delete_profile(
    conn: &Connection,
    account_id: i64,
    installation_id: &str,
) -> rusqlite::Result<usize> {
    conn.execute(
        "DELETE FROM profile WHERE account_id = :a AND installation_id = :i",
        named_params! { ":a": account_id, ":i": installation_id },
    )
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

pub fn find_devices_by_installation_id(
    conn: &Connection,
    installation_id: &str,
) -> rusqlite::Result<Vec<Device>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {DEVICE_COLS} FROM device WHERE installation_id = :i ORDER BY account_id, id"
    ))?;
    let rows = stmt.query_map(named_params! { ":i": installation_id }, row_to_device)?;
    rows.collect()
}

pub fn device_counts_by_account(conn: &Connection) -> rusqlite::Result<HashMap<i64, usize>> {
    let mut stmt = conn.prepare("SELECT account_id, COUNT(*) FROM device GROUP BY account_id")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)? as usize)))?;
    let mut map = HashMap::new();
    for row in rows {
        let (acc_id, cnt) = row?;
        map.insert(acc_id, cnt);
    }
    Ok(map)
}

pub fn touch_device_seen(conn: &Connection, device_id: i64) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE device SET last_seen_at = :now WHERE id = :i",
        named_params! { ":now": now_unix(), ":i": device_id },
    )?;
    Ok(())
}

/// 刷新设备最近同步与在线时间（账号级共享词库上传时调用）。
pub fn touch_device_synced(
    conn: &Connection,
    account_id: i64,
    installation_id: &str,
) -> rusqlite::Result<()> {
    let now = now_unix();
    conn.execute(
        "UPDATE device SET last_sync_at = :now, last_seen_at = :now
         WHERE account_id = :a AND installation_id = :i",
        named_params! { ":now": now, ":a": account_id, ":i": installation_id },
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

/// 全站快照聚合（供 `admin_list_devices` 一次查询替代 N+1）。
/// 返回 `(account_id, installation_id) -> (file_count, total_size)`。
pub fn all_snapshot_stats(conn: &Connection) -> rusqlite::Result<HashMap<(i64, String), (i64, i64)>> {
    let mut stmt = conn.prepare(
        "SELECT account_id, installation_id, COUNT(*), COALESCE(SUM(size), 0)
         FROM snapshot GROUP BY account_id, installation_id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            (r.get::<_, i64>(0)?, r.get::<_, String>(1)?),
            (r.get::<_, i64>(2)?, r.get::<_, i64>(3)?),
        ))
    })?;
    let mut map = HashMap::new();
    for row in rows {
        let (k, v) = row?;
        map.insert(k, v);
    }
    Ok(map)
}

/// 管理页顶栏实时状态（`GET /api/admin/stats`）。
///
/// 4 个数全在 device + snapshot 表上单 SQL 聚合：
/// - total_devices   总注册数
/// - online_devices  未断开且 last_seen_at >= now - 5 min
/// - active_24h      last_sync_at >= now - 24 h
/// - total_size_bytes 所有设备快照本体的累计字节（disk usage，**不是** 24h delta）
pub struct AdminStats {
    pub total_devices: i64,
    pub online_devices: i64,
    pub active_24h: i64,
    pub total_size_bytes: i64,
}

pub fn admin_stats(conn: &Connection, now: i64) -> rusqlite::Result<AdminStats> {
    let (total, online, active, bytes): (i64, i64, i64, i64) = conn.query_row(
        "SELECT COUNT(*),
                COALESCE(SUM(CASE WHEN revoked_at IS NULL AND last_seen_at >= ?1 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN last_sync_at >= ?2 THEN 1 ELSE 0 END), 0),
                COALESCE((SELECT SUM(size) FROM account_userdb), 0)
                  + COALESCE((SELECT SUM(size) FROM snapshot), 0)
         FROM device",
        [now - 300, now - 86_400],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    Ok(AdminStats { total_devices: total, online_devices: online, active_24h: active, total_size_bytes: bytes })
}

/// 单账号实时状态聚合（`GET /api/account/stats`，普通账号控制台轮询用）。
pub fn account_stats(conn: &Connection, account_id: i64, now: i64) -> rusqlite::Result<AdminStats> {
    let (total, online, active, bytes): (i64, i64, i64, i64) = conn.query_row(
        "SELECT COUNT(*),
                COALESCE(SUM(CASE WHEN revoked_at IS NULL AND last_seen_at >= ?2 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN last_sync_at >= ?3 THEN 1 ELSE 0 END), 0),
                COALESCE((SELECT SUM(size) FROM account_userdb WHERE account_id = ?1), 0)
                  + COALESCE((SELECT SUM(size) FROM snapshot WHERE account_id = ?1), 0)
         FROM device
         WHERE account_id = ?1",
        [account_id, now - 300, now - 86_400],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    Ok(AdminStats { total_devices: total, online_devices: online, active_24h: active, total_size_bytes: bytes })
}

/// 单台设备的配置备份摘要（供设备列表批量聚合，避免 N+1）。
#[derive(Debug, Clone, Copy)]
pub struct DeviceProfileStat {
    pub item_count: usize,
    pub size: i64,
    pub updated_at: i64,
}

/// 按 `(account_id, installation_id)` 批量汇总各设备的配置备份信息。
pub fn profile_stats_map(
    conn: &Connection,
    account_id: Option<i64>,
) -> rusqlite::Result<HashMap<(i64, String), DeviceProfileStat>> {
    let mut map = HashMap::new();
    let mut push = |aid: i64, inst: String, payload: String, updated_at: i64| {
        let summary = crate::merge::inspect_profile_json(&payload);
        let item_count = summary.files.len() + usize::from(summary.open_mode.is_some());
        map.insert(
            (aid, inst),
            DeviceProfileStat {
                item_count,
                size: payload.len() as i64,
                updated_at,
            },
        );
    };
    if let Some(aid) = account_id {
        let mut stmt = conn.prepare(
            "SELECT account_id, installation_id, payload, updated_at FROM profile WHERE account_id = :a",
        )?;
        let rows = stmt.query_map(named_params! { ":a": aid }, |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?))
        })?;
        for row in rows {
            let (a, i, p, u) = row?;
            push(a, i, p, u);
        }
    } else {
        let mut stmt = conn.prepare(
            "SELECT account_id, installation_id, payload, updated_at FROM profile",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?))
        })?;
        for row in rows {
            let (a, i, p, u) = row?;
            push(a, i, p, u);
        }
    }
    Ok(map)
}

/// 按 `(account_id, installation_id)` 批量汇总各设备未过期的云剪贴板记录条数。
pub fn clipboard_counts_by_device(
    conn: &Connection,
    account_id: Option<i64>,
) -> rusqlite::Result<HashMap<(i64, String), i64>> {
    let now = now_unix();
    let mut map = HashMap::new();
    if let Some(aid) = account_id {
        prune_expired_clipboard(conn, aid, now)?;
        let mut stmt = conn.prepare(
            "SELECT account_id, installation_id, COUNT(*) FROM clipboard_item
             WHERE account_id = :a GROUP BY account_id, installation_id",
        )?;
        let rows = stmt.query_map(named_params! { ":a": aid }, |r| {
            Ok(((r.get::<_, i64>(0)?, r.get::<_, String>(1)?), r.get::<_, i64>(2)?))
        })?;
        for row in rows {
            let (k, v) = row?;
            map.insert(k, v);
        }
    } else {
        conn.execute(
            "DELETE FROM clipboard_item WHERE pinned = 0 AND expires_at IS NOT NULL AND expires_at <= :now",
            named_params! { ":now": now },
        )?;
        let mut stmt = conn.prepare(
            "SELECT account_id, installation_id, COUNT(*) FROM clipboard_item
             GROUP BY account_id, installation_id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(((r.get::<_, i64>(0)?, r.get::<_, String>(1)?), r.get::<_, i64>(2)?))
        })?;
        for row in rows {
            let (k, v) = row?;
            map.insert(k, v);
        }
    }
    Ok(map)
}

// ---- 跨设备剪贴板（零知识密文存储） ----

const CLIPBOARD_COLS: &str =
    "id, account_id, installation_id, device_name, platform, kind, content, content_hash, pinned, created_at, expires_at";

fn row_to_clipboard(r: &rusqlite::Row<'_>) -> rusqlite::Result<ClipboardItem> {
    Ok(ClipboardItem {
        id: r.get(0)?,
        account_id: r.get(1)?,
        installation_id: r.get(2)?,
        device_name: r.get(3)?,
        platform: r.get(4)?,
        kind: r.get(5)?,
        content: r.get(6)?,
        content_hash: r.get(7)?,
        pinned: r.get::<_, i64>(8)? != 0,
        created_at: r.get(9)?,
        expires_at: r.get(10)?,
    })
}

/// 清理该账号已过期的非置顶剪贴板记录。
pub fn prune_expired_clipboard(
    conn: &Connection,
    account_id: i64,
    now: i64,
) -> rusqlite::Result<usize> {
    conn.execute(
        "DELETE FROM clipboard_item
         WHERE account_id = :a AND pinned = 0 AND expires_at IS NOT NULL AND expires_at <= :now",
        named_params! { ":a": account_id, ":now": now },
    )
}

/// 清理超出上限的最旧非置顶剪贴板记录（置顶记录不计入上限也不受影响）。
pub fn prune_overflow_clipboard(
    conn: &Connection,
    account_id: i64,
    max_non_pinned: i64,
) -> rusqlite::Result<usize> {
    conn.execute(
        "DELETE FROM clipboard_item
         WHERE id IN (
           SELECT id FROM clipboard_item
           WHERE account_id = :a AND pinned = 0
           ORDER BY id DESC
           LIMIT -1 OFFSET :keep
         )",
        named_params! { ":a": account_id, ":keep": max_non_pinned.max(0) },
    )
}

/// 写入一条剪贴板记录：
/// - 先清理本账号已过期的非置顶记录
/// - 若与最新一条非过期记录的 `content_hash` 相同，视为重复推送：
///   不新增行、不递增 id（避免触发下游设备重复回环），仅顺延非置顶项过期时间，返回 `(latest, false)`
/// - 否则插入新记录并按 `CLIPBOARD_MAX_NON_PINNED` 淘汰旧非置顶记录，返回 `(item, true)`
#[allow(clippy::too_many_arguments)]
pub fn insert_clipboard_item(
    conn: &Connection,
    account_id: i64,
    installation_id: &str,
    device_name: &str,
    platform: &str,
    kind: &str,
    content: &str,
    content_hash: &str,
    ttl_secs: i64,
) -> rusqlite::Result<(ClipboardItem, bool)> {
    let now = now_unix();
    prune_expired_clipboard(conn, account_id, now)?;

    let latest = conn
        .query_row(
            &format!(
                "SELECT {CLIPBOARD_COLS} FROM clipboard_item
                 WHERE account_id = :a ORDER BY id DESC LIMIT 1"
            ),
            named_params! { ":a": account_id },
            row_to_clipboard,
        )
        .optional()?;

    let next_exp = if ttl_secs > 0 { Some(now + ttl_secs) } else { None };
    if let Some(mut item) = latest {
        if item.content_hash == content_hash && item.kind == kind {
            if !item.pinned && next_exp.is_some() {
                conn.execute(
                    "UPDATE clipboard_item SET expires_at = :exp WHERE id = :id",
                    named_params! { ":exp": next_exp, ":id": item.id },
                )?;
                item.expires_at = next_exp;
            }
            return Ok((item, false));
        }
    }

    conn.execute(
        "INSERT INTO clipboard_item
           (account_id, installation_id, device_name, platform, kind, content, content_hash, pinned, created_at, expires_at)
         VALUES
           (:a, :inst, :dev, :plat, :kind, :content, :hash, 0, :now, :exp)",
        named_params! {
            ":a": account_id,
            ":inst": installation_id,
            ":dev": device_name,
            ":plat": platform,
            ":kind": kind,
            ":content": content,
            ":hash": content_hash,
            ":now": now,
            ":exp": next_exp,
        },
    )?;
    let id = conn.last_insert_rowid();
    prune_overflow_clipboard(conn, account_id, CLIPBOARD_MAX_NON_PINNED)?;

    Ok((
        ClipboardItem {
            id,
            account_id,
            installation_id: installation_id.to_string(),
            device_name: device_name.to_string(),
            platform: platform.to_string(),
            kind: kind.to_string(),
            content: content.to_string(),
            content_hash: content_hash.to_string(),
            pinned: false,
            created_at: now,
            expires_at: next_exp,
        },
        true,
    ))
}

/// 查询某账号的剪贴板记录（自动跳过并清理已过期项）。
/// - `since_id = Some(sid)`: 增量拉取 `id > sid`，按 `id ASC` 返回
/// - `since_id = None`: 列表拉取，置顶优先、其余按 `id DESC` 返回
pub fn list_clipboard_items(
    conn: &Connection,
    account_id: i64,
    since_id: Option<i64>,
    limit: usize,
) -> rusqlite::Result<Vec<ClipboardItem>> {
    prune_expired_clipboard(conn, account_id, now_unix())?;
    let lim = limit.clamp(1, 200) as i64;
    if let Some(sid) = since_id {
        let mut stmt = conn.prepare(&format!(
            "SELECT {CLIPBOARD_COLS} FROM clipboard_item
             WHERE account_id = :a AND id > :sid
             ORDER BY id ASC LIMIT :lim"
        ))?;
        let rows = stmt.query_map(
            named_params! { ":a": account_id, ":sid": sid, ":lim": lim },
            row_to_clipboard,
        )?;
        rows.collect()
    } else {
        let mut stmt = conn.prepare(&format!(
            "SELECT {CLIPBOARD_COLS} FROM clipboard_item
             WHERE account_id = :a
             ORDER BY pinned DESC, id DESC LIMIT :lim"
        ))?;
        let rows = stmt.query_map(
            named_params! { ":a": account_id, ":lim": lim },
            row_to_clipboard,
        )?;
        rows.collect()
    }
}

pub fn latest_clipboard_id(conn: &Connection, account_id: i64) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COALESCE(MAX(id), 0) FROM clipboard_item WHERE account_id = :a",
        named_params! { ":a": account_id },
        |r| r.get(0),
    )
}

pub fn count_clipboard_items(conn: &Connection, account_id: i64) -> rusqlite::Result<i64> {
    prune_expired_clipboard(conn, account_id, now_unix())?;
    conn.query_row(
        "SELECT COUNT(*) FROM clipboard_item WHERE account_id = :a",
        named_params! { ":a": account_id },
        |r| r.get(0),
    )
}

/// 统计指定设备名下当前未过期的剪贴板记录条数（设备融合预览用）。
pub fn count_clipboard_items_for_device(
    conn: &Connection,
    account_id: i64,
    installation_id: &str,
) -> rusqlite::Result<i64> {
    prune_expired_clipboard(conn, account_id, now_unix())?;
    conn.query_row(
        "SELECT COUNT(*) FROM clipboard_item WHERE account_id = :a AND installation_id = :i",
        named_params! { ":a": account_id, ":i": installation_id },
        |r| r.get(0),
    )
}

/// 将源设备名下的剪贴板来源归属迁移到目标设备（仅限同账号）。
pub fn migrate_clipboard_device(
    conn: &Connection,
    account_id: i64,
    source_installation_id: &str,
    target_installation_id: &str,
    target_display_name: &str,
    target_platform: &str,
) -> rusqlite::Result<usize> {
    prune_expired_clipboard(conn, account_id, now_unix())?;
    conn.execute(
        "UPDATE clipboard_item
         SET installation_id = :tid, device_name = :tname, platform = :tplat
         WHERE account_id = :a AND installation_id = :sid",
        named_params! {
            ":tid": target_installation_id,
            ":tname": target_display_name,
            ":tplat": target_platform,
            ":a": account_id,
            ":sid": source_installation_id,
        },
    )
}

pub fn set_clipboard_pinned(
    conn: &Connection,
    account_id: i64,
    item_id: i64,
    pinned: bool,
    ttl_secs: i64,
) -> rusqlite::Result<bool> {
    let n = if pinned {
        conn.execute(
            "UPDATE clipboard_item SET pinned = 1, expires_at = NULL
             WHERE id = :id AND account_id = :a",
            named_params! { ":id": item_id, ":a": account_id },
        )?
    } else {
        let exp = if ttl_secs > 0 { Some(now_unix() + ttl_secs) } else { None };
        let updated = conn.execute(
            "UPDATE clipboard_item SET pinned = 0, expires_at = :exp
             WHERE id = :id AND account_id = :a",
            named_params! { ":id": item_id, ":a": account_id, ":exp": exp },
        )?;
        if updated > 0 {
            let _ = prune_overflow_clipboard(conn, account_id, CLIPBOARD_MAX_NON_PINNED);
        }
        updated
    };
    Ok(n > 0)
}

pub fn delete_clipboard_item(
    conn: &Connection,
    account_id: i64,
    item_id: i64,
) -> rusqlite::Result<bool> {
    let n = conn.execute(
        "DELETE FROM clipboard_item WHERE id = :id AND account_id = :a",
        named_params! { ":id": item_id, ":a": account_id },
    )?;
    Ok(n > 0)
}

pub fn clear_clipboard_items(
    conn: &Connection,
    account_id: i64,
    include_pinned: bool,
) -> rusqlite::Result<usize> {
    if include_pinned {
        conn.execute(
            "DELETE FROM clipboard_item WHERE account_id = :a",
            named_params! { ":a": account_id },
        )
    } else {
        conn.execute(
            "DELETE FROM clipboard_item WHERE account_id = :a AND pinned = 0",
            named_params! { ":a": account_id },
        )
    }
}

// ---- 跨设备自定义短语 ----

fn row_to_phrase(r: &rusqlite::Row<'_>) -> rusqlite::Result<AccountPhrase> {
    Ok(AccountPhrase {
        code: r.get(0)?,
        text: r.get(1)?,
        weight: r.get(2)?,
        updated_at: r.get(3)?,
        deleted: r.get::<_, i64>(4)? != 0,
    })
}

pub fn list_account_phrases(
    conn: &Connection,
    account_id: i64,
    include_deleted: bool,
) -> rusqlite::Result<Vec<AccountPhrase>> {
    let sql = if include_deleted {
        "SELECT code, text, weight, updated_at, deleted FROM account_phrase
         WHERE account_id = :a ORDER BY code ASC, weight DESC, text ASC"
    } else {
        "SELECT code, text, weight, updated_at, deleted FROM account_phrase
         WHERE account_id = :a AND deleted = 0 ORDER BY code ASC, weight DESC, text ASC"
    };
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(named_params! { ":a": account_id }, row_to_phrase)?;
    rows.collect()
}

pub fn count_account_phrases(conn: &Connection, account_id: i64) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COUNT(*) FROM account_phrase WHERE account_id = :a AND deleted = 0",
        named_params! { ":a": account_id },
        |r| r.get(0),
    )
}

/// 控制台新增或编辑单条短语：确保时间戳严格单调递增，编辑改键时为旧键写入墓碑。
pub fn upsert_account_phrase(
    conn: &Connection,
    account_id: i64,
    code: &str,
    text: &str,
    weight: i64,
    old_key: Option<(&str, &str)>,
) -> rusqlite::Result<AccountPhrase> {
    let now = now_unix_ms();
    let tx = conn.unchecked_transaction()?;
    if let Some((old_code, old_text)) = old_key {
        if old_code != code || old_text != text {
            let old_ts: Option<i64> = tx
                .query_row(
                    "SELECT updated_at FROM account_phrase
                     WHERE account_id = :a AND code = :c AND text = :t",
                    named_params! { ":a": account_id, ":c": old_code, ":t": old_text },
                    |r| r.get(0),
                )
                .optional()?;
            let del_ts = old_ts.map(|t| now.max(t + 1)).unwrap_or(now);
            tx.execute(
                "INSERT INTO account_phrase (account_id, code, text, weight, updated_at, deleted)
                 VALUES (:a, :c, :t, :w, :u, 1)
                 ON CONFLICT(account_id, code, text) DO UPDATE SET
                   updated_at = excluded.updated_at, deleted = 1",
                named_params! {
                    ":a": account_id, ":c": old_code, ":t": old_text, ":w": weight, ":u": del_ts,
                },
            )?;
        }
    }
    let prev_ts: Option<i64> = tx
        .query_row(
            "SELECT updated_at FROM account_phrase
             WHERE account_id = :a AND code = :c AND text = :t",
            named_params! { ":a": account_id, ":c": code, ":t": text },
            |r| r.get(0),
        )
        .optional()?;
    let ts = prev_ts.map(|t| now.max(t + 1)).unwrap_or(now);
    tx.execute(
        "INSERT INTO account_phrase (account_id, code, text, weight, updated_at, deleted)
         VALUES (:a, :c, :t, :w, :u, 0)
         ON CONFLICT(account_id, code, text) DO UPDATE SET
           weight = excluded.weight, updated_at = excluded.updated_at, deleted = 0",
        named_params! {
            ":a": account_id, ":c": code, ":t": text, ":w": weight, ":u": ts,
        },
    )?;
    tx.commit()?;
    Ok(AccountPhrase {
        code: code.to_string(),
        text: text.to_string(),
        weight,
        updated_at: ts,
        deleted: false,
    })
}

/// 控制台软删除单条短语（写墓碑以同步到所有已连接设备）。
pub fn delete_account_phrase(
    conn: &Connection,
    account_id: i64,
    code: &str,
    text: &str,
) -> rusqlite::Result<bool> {
    let existing: Option<(i64, i64)> = conn
        .query_row(
            "SELECT updated_at, deleted FROM account_phrase
             WHERE account_id = :a AND code = :c AND text = :t",
            named_params! { ":a": account_id, ":c": code, ":t": text },
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((prev_ts, prev_del)) = existing else {
        return Ok(false);
    };
    let ts = now_unix_ms().max(prev_ts + 1);
    conn.execute(
        "UPDATE account_phrase SET deleted = 1, updated_at = :u
         WHERE account_id = :a AND code = :c AND text = :t",
        named_params! { ":u": ts, ":a": account_id, ":c": code, ":t": text },
    )?;
    Ok(prev_del == 0)
}

/// 客户端批量 LWW 合并短语（按 updated_at 取新；同时间戳时删除优先、其次权重高者优先）。
/// 返回该账号合并后的全量记录（含墓碑），供客户端回写本地。
pub fn sync_account_phrases(
    conn: &Connection,
    account_id: i64,
    incoming: &[AccountPhrase],
) -> rusqlite::Result<Vec<AccountPhrase>> {
    let tx = conn.unchecked_transaction()?;
    for item in incoming {
        let existing: Option<(i64, i64, i64)> = tx
            .query_row(
                "SELECT weight, updated_at, deleted FROM account_phrase
                 WHERE account_id = :a AND code = :c AND text = :t",
                named_params! { ":a": account_id, ":c": &item.code, ":t": &item.text },
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let should_apply = match existing {
            None => true,
            Some((old_w, old_ts, old_del)) => {
                let old_deleted = old_del != 0;
                if item.updated_at > old_ts {
                    true
                } else if item.updated_at == old_ts {
                    (item.deleted && !old_deleted)
                        || (item.deleted == old_deleted && item.weight > old_w)
                } else {
                    false
                }
            }
        };
        if should_apply {
            tx.execute(
                "INSERT INTO account_phrase (account_id, code, text, weight, updated_at, deleted)
                 VALUES (:a, :c, :t, :w, :u, :d)
                 ON CONFLICT(account_id, code, text) DO UPDATE SET
                   weight = excluded.weight,
                   updated_at = excluded.updated_at,
                   deleted = excluded.deleted",
                named_params! {
                    ":a": account_id,
                    ":c": &item.code,
                    ":t": &item.text,
                    ":w": item.weight,
                    ":u": item.updated_at,
                    ":d": if item.deleted { 1 } else { 0 },
                },
            )?;
        }
    }
    tx.commit()?;
    list_account_phrases(conn, account_id, true)
}

// ---- 跨设备个人信息补全 ----

pub fn get_account_personal(
    conn: &Connection,
    account_id: i64,
) -> rusqlite::Result<Option<AccountPersonal>> {
    conn.query_row(
        "SELECT payload, encrypted, updated_at FROM account_personal WHERE account_id = :a",
        named_params! { ":a": account_id },
        |r| {
            Ok(AccountPersonal {
                payload: r.get(0)?,
                encrypted: r.get::<_, i64>(1)? != 0,
                updated_at: r.get(2)?,
            })
        },
    )
    .optional()
}

pub fn put_account_personal(
    conn: &Connection,
    account_id: i64,
    payload: &str,
    encrypted: bool,
    updated_at: i64,
) -> rusqlite::Result<i64> {
    let ts = if updated_at > 0 { updated_at } else { now_unix_ms() };
    conn.execute(
        "INSERT INTO account_personal (account_id, payload, encrypted, updated_at)
         VALUES (:a, :p, :e, :u)
         ON CONFLICT(account_id) DO UPDATE SET
           payload = excluded.payload,
           encrypted = excluded.encrypted,
           updated_at = excluded.updated_at",
        named_params! {
            ":a": account_id,
            ":p": payload,
            ":e": if encrypted { 1 } else { 0 },
            ":u": ts,
        },
    )?;
    Ok(ts)
}

pub fn has_account_personal(conn: &Connection, account_id: i64) -> rusqlite::Result<bool> {
    let v: i64 = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM account_personal WHERE account_id = :a)",
        named_params! { ":a": account_id },
        |r| r.get(0),
    )?;
    Ok(v != 0)
}

// ---- 账号级全端共享词库（每账号每词库文件一份） ----

const USERDB_COLS: &str =
    "account_id, file_name, display_name, display_name_custom, kind, size, sha256, tick, entry_count, updated_at";

fn row_to_account_userdb(r: &rusqlite::Row<'_>) -> rusqlite::Result<AccountUserdb> {
    let file_name: String = r.get(1)?;
    let raw_display: String = r.get(2)?;
    let display_name = if raw_display.trim().is_empty() {
        default_userdb_display_name(&file_name)
    } else {
        raw_display
    };
    let raw_kind: String = r.get(4)?;
    let kind = if raw_kind.trim().is_empty() {
        "user".to_string()
    } else {
        raw_kind
    };
    Ok(AccountUserdb {
        account_id: r.get(0)?,
        file_name,
        display_name,
        display_name_custom: r.get::<_, i64>(3)? != 0,
        kind,
        size: r.get(5)?,
        sha256: r.get(6)?,
        tick: r.get(7)?,
        entry_count: r.get(8)?,
        updated_at: r.get(9)?,
    })
}

/// 写入或更新一份账号级共享词库元数据。
/// - `display_name_hint`：设备端上报或导入时建议的中文名；若该词库已被用户在服务端手动改名
///   （`display_name_custom = 1`），则**绝不覆盖**用户自定义的中文名（除非 `force_custom_name = true`）。
#[allow(clippy::too_many_arguments)]
pub fn upsert_account_userdb(
    conn: &Connection,
    account_id: i64,
    file_name: &str,
    size: i64,
    sha256: &str,
    tick: Option<i64>,
    entry_count: i64,
    display_name_hint: Option<&str>,
    force_custom_name: bool,
    kind: Option<&str>,
) -> rusqlite::Result<i64> {
    let now = now_unix();
    let existing = get_account_userdb(conn, account_id, file_name)?;
    let clean_hint = display_name_hint
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let (final_name, final_custom) = match (&existing, force_custom_name, clean_hint) {
        (_, true, Some(h)) => (h.to_string(), true),
        (Some(ex), false, _) if ex.display_name_custom => (ex.display_name.clone(), true),
        (_, false, Some(h)) => (h.to_string(), false),
        (Some(ex), _, None) => (ex.display_name.clone(), ex.display_name_custom),
        (None, _, None) => (default_userdb_display_name(file_name), false),
    };
    let final_kind = match (kind, &existing) {
        (Some(k), _) if !k.trim().is_empty() => k.to_string(),
        (None, Some(ex)) => ex.kind.clone(),
        _ => "user".to_string(),
    };

    conn.execute(
        "INSERT INTO account_userdb
           (account_id, file_name, display_name, display_name_custom, kind, size, sha256, tick, entry_count, updated_at)
         VALUES (:a, :f, :dn, :dc, :k, :s, :h, :t, :e, :now)
         ON CONFLICT (account_id, file_name) DO UPDATE SET
           display_name = excluded.display_name,
           display_name_custom = excluded.display_name_custom,
           kind = excluded.kind,
           size = excluded.size,
           sha256 = excluded.sha256,
           tick = excluded.tick,
           entry_count = excluded.entry_count,
           updated_at = excluded.updated_at",
        named_params! {
            ":a": account_id,
            ":f": file_name,
            ":dn": final_name,
            ":dc": if final_custom { 1 } else { 0 },
            ":k": final_kind,
            ":s": size,
            ":h": sha256,
            ":t": tick,
            ":e": entry_count,
            ":now": now,
        },
    )?;
    Ok(now)
}

/// 服务端手动修改共享词库的中文显示名；传空串时恢复默认名并解除自定义锁定。
pub fn rename_account_userdb(
    conn: &Connection,
    account_id: i64,
    file_name: &str,
    new_display_name: &str,
) -> rusqlite::Result<Option<AccountUserdb>> {
    if get_account_userdb(conn, account_id, file_name)?.is_none() {
        return Ok(None);
    }
    let trimmed = new_display_name.trim();
    let (name, custom) = if trimmed.is_empty() {
        (default_userdb_display_name(file_name), 0i64)
    } else {
        (trimmed.to_string(), 1i64)
    };
    let now = now_unix();
    conn.execute(
        "UPDATE account_userdb
         SET display_name = :dn, display_name_custom = :dc, updated_at = :now
         WHERE account_id = :a AND file_name = :f",
        named_params! {
            ":dn": name,
            ":dc": custom,
            ":now": now,
            ":a": account_id,
            ":f": file_name,
        },
    )?;
    get_account_userdb(conn, account_id, file_name)
}

/// 删除一份账号共享词库元数据（磁盘文件由调用方删）。
pub fn delete_account_userdb(
    conn: &Connection,
    account_id: i64,
    file_name: &str,
) -> rusqlite::Result<bool> {
    let n = conn.execute(
        "DELETE FROM account_userdb WHERE account_id = :a AND file_name = :f",
        named_params! { ":a": account_id, ":f": file_name },
    )?;
    Ok(n > 0)
}

pub fn count_account_userdbs(conn: &Connection, account_id: i64) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COUNT(*) FROM account_userdb WHERE account_id = :a",
        named_params! { ":a": account_id },
        |r| r.get(0),
    )
}

pub fn list_account_userdbs(
    conn: &Connection,
    account_id: i64,
) -> rusqlite::Result<Vec<AccountUserdb>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {USERDB_COLS} FROM account_userdb
         WHERE account_id = :a
         ORDER BY CASE WHEN kind = 'user' THEN 0 ELSE 1 END, file_name ASC"
    ))?;
    let rows = stmt.query_map(named_params! { ":a": account_id }, row_to_account_userdb)?;
    rows.collect()
}

pub fn list_all_account_userdbs(conn: &Connection) -> rusqlite::Result<Vec<AccountUserdb>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {USERDB_COLS} FROM account_userdb
         ORDER BY account_id ASC, CASE WHEN kind = 'user' THEN 0 ELSE 1 END, file_name ASC"
    ))?;
    let rows = stmt.query_map([], row_to_account_userdb)?;
    rows.collect()
}

pub fn get_account_userdb(
    conn: &Connection,
    account_id: i64,
    file_name: &str,
) -> rusqlite::Result<Option<AccountUserdb>> {
    conn.query_row(
        &format!(
            "SELECT {USERDB_COLS} FROM account_userdb WHERE account_id = :a AND file_name = :f"
        ),
        named_params! { ":a": account_id, ":f": file_name },
        row_to_account_userdb,
    )
    .optional()
}

/// 启动无损迁移：把老版本按设备存放的 `snapshot` 行与磁盘 `*.userdb.txt` 全部词条级合并进
/// 账号级共享词库（`account_userdb` + `<data_dir>/<account_id>/_shared/<file_name>`），
/// 合并落盘完成后清理旧的按设备重复快照。
pub fn migrate_legacy_snapshots_to_shared(
    conn: &Connection,
    data_dir: &Path,
) -> rusqlite::Result<usize> {
    let mut stmt = conn.prepare(
        "SELECT account_id, installation_id, file_name FROM snapshot
         ORDER BY account_id ASC, file_name ASC, updated_at ASC",
    )?;
    let legacy_rows: Vec<(i64, String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if legacy_rows.is_empty() {
        return Ok(0);
    }

    let mut groups: std::collections::BTreeMap<(i64, String), Vec<String>> =
        std::collections::BTreeMap::new();
    for (aid, inst, fname) in &legacy_rows {
        groups
            .entry((*aid, fname.clone()))
            .or_default()
            .push(inst.clone());
    }

    let mut migrated = 0usize;
    for ((aid, fname), insts) in groups {
        let dest = shared_userdb_path(data_dir, aid, &fname);
        let mut acc_bytes: Option<Vec<u8>> = std::fs::read(&dest).ok();
        let mut merged_meta = None;
        let mut merged_any = false;
        for inst in &insts {
            let legacy_path = snapshot_path(data_dir, aid, inst, &fname);
            let Ok(src_bytes) = std::fs::read(&legacy_path) else {
                continue;
            };
            if src_bytes.is_empty() {
                continue;
            }
            let m = crate::merge::merge_userdb_bytes(acc_bytes.as_deref(), &src_bytes, &fname);
            acc_bytes = Some(m.bytes.clone());
            merged_meta = Some(m);
            merged_any = true;
        }
        if merged_any {
            if let (Some(bytes), Some(meta)) = (acc_bytes, merged_meta) {
                if let Some(parent) = dest.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let tmp = dest.with_file_name(format!("{fname}.migrating"));
                if std::fs::write(&tmp, &bytes)
                    .and_then(|_| std::fs::rename(&tmp, &dest))
                    .is_ok()
                {
                    use sha2::{Digest, Sha256};
                    let mut h = Sha256::new();
                    h.update(&bytes);
                    let sha: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
                    upsert_account_userdb(
                        conn,
                        aid,
                        &fname,
                        bytes.len() as i64,
                        &sha,
                        meta.tick,
                        meta.entry_count as i64,
                        None,
                        false,
                        Some("user"),
                    )?;
                    migrated += 1;
                } else {
                    let _ = std::fs::remove_file(&tmp);
                    continue;
                }
            }
        }
        // 清理已并入共享词库的旧按设备快照行与磁盘文件
        for inst in &insts {
            let _ = conn.execute(
                "DELETE FROM snapshot WHERE account_id = :a AND installation_id = :i AND file_name = :f",
                named_params! { ":a": aid, ":i": inst, ":f": &fname },
            );
            let legacy_path = snapshot_path(data_dir, aid, inst, &fname);
            let _ = std::fs::remove_file(&legacy_path);
            let legacy_dir = device_dir(data_dir, aid, inst);
            let _ = std::fs::remove_dir(&legacy_dir);
        }
    }
    Ok(migrated)
}

// ---- 磁盘文件路径 ----

/// 账号级共享词库目录：`<data_dir>/<account_id>/_shared`。
pub fn shared_userdb_dir(data_dir: &Path, account_id: i64) -> PathBuf {
    data_dir.join(account_id.to_string()).join("_shared")
}

/// 账号级共享词库文件落点：`<data_dir>/<account_id>/_shared/<file_name>`。
pub fn shared_userdb_path(data_dir: &Path, account_id: i64, file_name: &str) -> PathBuf {
    shared_userdb_dir(data_dir, account_id).join(file_name)
}

/// 遗留按设备快照落点：`<data_dir>/<account_id>/<installation_id>/<file_name>`。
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
            "heng-server-db-{}-{}-{n}.db",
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

    /// 老库（只有 is_admin）升级：补 is_root、回填、删旧列，root 仍在。
    #[test]
    fn migration_promotes_old_admin_to_root() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE account (
               id            INTEGER PRIMARY KEY,
               username      TEXT    NOT NULL UNIQUE,
               password_hash TEXT    NOT NULL,
               created_at    INTEGER NOT NULL,
               is_admin      INTEGER NOT NULL DEFAULT 0
             );
             INSERT INTO account (username, password_hash, created_at, is_admin)
             VALUES ('a', 'h', 1, 1);"
        )
        .unwrap();
        migrate(&conn).unwrap();
        let acc = find_account_by_name(&conn, "a").unwrap().unwrap();
        assert!(acc.is_root, "老管理员必须升级成 root");
        let old_col = conn
            .prepare("SELECT 1 FROM pragma_table_info('account') WHERE name = 'is_admin'")
            .unwrap()
            .exists([])
            .unwrap();
        assert!(!old_col, "旧列应已删除（不支持时留列也不影响读写）");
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
        issue_token(&conn, acc, "tok123", None).unwrap();
        let a = account_for_token(&conn, "tok123").unwrap().unwrap();
        assert_eq!(a.username, "alice");
        assert!(account_for_token(&conn, "nope").unwrap().is_none());
        assert!(delete_token(&conn, "tok123").unwrap());
        assert!(account_for_token(&conn, "tok123").unwrap().is_none());

        // 后台会话令牌：支持 TTL 过期与单账号上限裁剪
        issue_session_token(&conn, acc, "sess-1", 60, 2).unwrap();
        issue_session_token(&conn, acc, "sess-2", 60, 2).unwrap();
        issue_session_token(&conn, acc, "sess-3", 60, 2).unwrap();
        assert!(account_for_token(&conn, "sess-1").unwrap().is_none(), "最旧会话应被裁剪");
        assert!(account_for_token(&conn, "sess-2").unwrap().is_some());
        assert!(account_for_token(&conn, "sess-3").unwrap().is_some());

        // 已过期会话应被 account_for_token 拒绝
        conn.execute(
            "UPDATE token SET expires_at = ?1 WHERE token = 'sess-2'",
            rusqlite::params![now_unix() - 1],
        )
        .unwrap();
        assert!(account_for_token(&conn, "sess-2").unwrap().is_none());

        delete_tokens_of(&conn, acc).unwrap();
        assert!(account_for_token(&conn, "sess-3").unwrap().is_none());
    }

    #[test]
    fn profile_size_reports_utf8_bytes_not_chars() {
        let conn = tmp_conn();
        let acc = create_account(&conn, "alice", "h", false).unwrap();
        let payload = r#"{"files":{"custom_phrase.txt":"你好世界"}}"#;
        upsert_profile(&conn, acc, "mac-1", payload).unwrap();
        let list = list_profiles(&conn, acc).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].size, payload.len() as i64);
        assert!(list[0].size > payload.chars().count() as i64);
    }

    #[test]
    fn clipboard_dedup_pin_ttl_and_cap() {
        let conn = tmp_conn();
        let acc = create_account(&conn, "alice", "h", false).unwrap();

        // 插入 + 去重
        let (a1, created1) = insert_clipboard_item(
            &conn, acc, "mac-1", "MacBook", "macos", "text", "e2ee:v1:AAA", "11aa", 86400,
        ).unwrap();
        assert!(created1);
        let (a2, created2) = insert_clipboard_item(
            &conn, acc, "android-1", "Pixel", "android", "text", "e2ee:v1:BBB", "11aa", 86400,
        ).unwrap();
        assert!(!created2);
        assert_eq!(a1.id, a2.id);

        // 置顶后永不过期且不计入 50 条上限
        assert!(set_clipboard_pinned(&conn, acc, a1.id, true, 86400).unwrap());
        for i in 0..55 {
            let (_, created) = insert_clipboard_item(
                &conn,
                acc,
                "mac-1",
                "MacBook",
                "macos",
                "text",
                &format!("e2ee:v1:ITEM{i}"),
                &format!("{i:064x}"),
                86400,
            ).unwrap();
            assert!(created);
        }
        let all = list_clipboard_items(&conn, acc, None, 100).unwrap();
        assert_eq!(all.len(), 51, "1 条置顶 + 50 条非置顶上限");
        assert!(all[0].pinned);
        assert_eq!(all[0].id, a1.id);

        // 清空非置顶保留置顶
        let removed = clear_clipboard_items(&conn, acc, false).unwrap();
        assert_eq!(removed, 50);
        let left = list_clipboard_items(&conn, acc, None, 100).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id, a1.id);

        // 过期淘汰
        let (exp_item, _) = insert_clipboard_item(
            &conn, acc, "mac-1", "MacBook", "macos", "text", "e2ee:v1:OLD", "deadbeef", 10,
        ).unwrap();
        conn.execute(
            "UPDATE clipboard_item SET expires_at = ?1 WHERE id = ?2",
            rusqlite::params![now_unix() - 5, exp_item.id],
        ).unwrap();
        let after_exp = list_clipboard_items(&conn, acc, None, 100).unwrap();
        assert_eq!(after_exp.len(), 1);
        assert_eq!(after_exp[0].id, a1.id);
    }

    #[test]
    fn phrases_lww_merge_and_personal_crud() {
        let conn = tmp_conn();
        let acc = create_account(&conn, "alice", "h", false).unwrap();

        // 1. 短语：新建、重命名写旧键墓碑、LWW 合并
        let p1 = upsert_account_phrase(&conn, acc, "yx", "a@b.com", 100, None).unwrap();
        assert_eq!(count_account_phrases(&conn, acc).unwrap(), 1);

        let p2 = upsert_account_phrase(&conn, acc, "mail", "a@b.com", 200, Some(("yx", "a@b.com"))).unwrap();
        assert_eq!(count_account_phrases(&conn, acc).unwrap(), 1);
        let all = list_account_phrases(&conn, acc, true).unwrap();
        assert_eq!(all.len(), 2);
        assert!(all.iter().any(|x| x.code == "yx" && x.deleted));
        assert!(all.iter().any(|x| x.code == "mail" && !x.deleted && x.weight == 200));

        // 较旧的客户端同步旧的 yx 不应复活墓碑；较新的新增应合并进来
        let merged = sync_account_phrases(
            &conn,
            acc,
            &[
                AccountPhrase {
                    code: "yx".into(),
                    text: "a@b.com".into(),
                    weight: 100,
                    updated_at: p1.updated_at,
                    deleted: false,
                },
                AccountPhrase {
                    code: "dz".into(),
                    text: "北京市朝阳区".into(),
                    weight: 150,
                    updated_at: p2.updated_at + 10,
                    deleted: false,
                },
            ],
        )
        .unwrap();
        assert!(merged.iter().any(|x| x.code == "yx" && x.deleted), "旧时间戳不得复活墓碑");
        assert!(merged.iter().any(|x| x.code == "dz" && !x.deleted && x.weight == 150));

        // 软删除
        assert!(delete_account_phrase(&conn, acc, "dz", "北京市朝阳区").unwrap());
        assert_eq!(count_account_phrases(&conn, acc).unwrap(), 1);

        // 2. 个人信息：读写与账号级联删除
        assert!(!has_account_personal(&conn, acc).unwrap());
        assert!(get_account_personal(&conn, acc).unwrap().is_none());
        let ts = put_account_personal(&conn, acc, r#"{"entries":[]}"#, false, 123456).unwrap();
        assert_eq!(ts, 123456);
        let got = get_account_personal(&conn, acc).unwrap().unwrap();
        assert_eq!(got.payload, r#"{"entries":[]}"#);
        assert!(!got.encrypted);
        assert!(has_account_personal(&conn, acc).unwrap());

        delete_account(&conn, acc).unwrap();
        assert!(list_account_phrases(&conn, acc, true).unwrap().is_empty());
        assert!(get_account_personal(&conn, acc).unwrap().is_none());
    }
}
