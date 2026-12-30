//! 口令哈希与登录退避（docs/SYNC-PLAN.md §3）。
//!
//! 口令一律 Argon2id，存储为 PHC 标准串
//! `$argon2id$v=19$m=19456,t=2,p=1$<salt>$<hash>`：算法与参数记录在串里，
//! 以后调参数，历史哈希仍按串内声明验过。客户端账号与管理账号是同一张表、
//! 同一套哈希（见 `db::account`），明文口令只在登录/建号请求里出现一次。
//!
//! 令牌是 256 位随机值 hex，存 `token` 表（db 层），长期有效；改口令或删账号
//! 由 db 层连带清掉该账号的令牌。

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use axum::http::HeaderMap;
use rand::rngs::OsRng;

/// 生成随机盐 / 令牌的熵源（系统 CSPRNG）。
fn random_bytes(n: usize) -> Vec<u8> {
    use rand::RngCore;
    let mut buf = vec![0u8; n];
    rand::rngs::OsRng.fill_bytes(&mut buf);
    buf
}

/// 登录令牌：256 位随机值 hex，存 `token` 表。
pub fn random_token() -> String {
    random_bytes(32).iter().map(|b| format!("{b:02x}")).collect()
}

// ---- 口令哈希（PHC 标准串） ----

/// Argon2id 参数：OWASP 最低档（m=19MiB、t=2、p=1）。
const ARGON_M_KIB: u32 = 19 * 1024;
const ARGON_T: u32 = 2;
const ARGON_P: u32 = 1;

/// 口令哈希：Argon2id，输出 PHC 标准串。
///
/// 参数取 OWASP 当前推荐的最低档（再往上要看部署机内存）。盐由
/// `SaltString::generate` 随机生成并编码进串里，不用另记。
pub fn hash_pass(pass: &str) -> String {
    let salt = SaltString::generate(&mut OsRng);
    let params = Params::new(ARGON_M_KIB, ARGON_T, ARGON_P, None).unwrap_or_default();
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password(pass.as_bytes(), &salt)
        .expect("argon2 hash")
        .to_string()
}

/// 校验口令：算法与参数都**从 PHC 串里取**，这样以后换算法/调参数，
/// 老哈希照样能验（硬编码实例会让历史哈希全部验不过）。
pub fn verify_pass(hash: &str, pass: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(hash) else {
        return false;
    };
    let algo = match parsed.algorithm.as_str() {
        "argon2d" => Algorithm::Argon2d,
        "argon2i" => Algorithm::Argon2i,
        _ => Algorithm::Argon2id,
    };
    Argon2::new(algo, Version::V0x13, Params::default())
        .verify_password(pass.as_bytes(), &parsed)
        .is_ok()
}

/// 新口令的最短长度（字符数，初始化与改密码共用同一套规则）。
pub const MIN_PASSWORD_LEN: usize = 8;
/// 口令最大字节长度（防止超长输入拖慢 Argon2）。
pub const MAX_PASSWORD_LEN: usize = 1024;
/// 一律拒绝的默认口令。
pub const DEFAULT_PASSWORD: &str = "heng";

/// 新口令的强度校验（**不做 trim**，与登录校验保持一致，避免带首尾空格的口令
/// 被静默截断后无法登录）。
pub fn validate_new_password(pass: &str) -> Result<(), String> {
    if pass.len() > MAX_PASSWORD_LEN {
        return Err(format!("密码过长（上限 {MAX_PASSWORD_LEN} 字节）"));
    }
    if pass.trim().is_empty() {
        return Err("密码不能全为空白".into());
    }
    if pass.chars().count() < MIN_PASSWORD_LEN {
        return Err(format!("密码至少 {MIN_PASSWORD_LEN} 位"));
    }
    if pass == DEFAULT_PASSWORD {
        return Err(format!("密码不能是默认口令 {DEFAULT_PASSWORD}"));
    }
    Ok(())
}

// ---- 登录退避 ----

/// 登录失败的退避策略参数。
///
/// 没有失败计数就能无限次尝试口令——配合**每请求一次 Argon2 校验**，既是
/// 爆破入口也是 CPU 消耗入口。这里做按 IP 退避：连续失败到阈值即锁定，锁定
/// 时长逐次翻倍（有上限），登录成功立刻清零。
const LOGIN_MAX_FAILS: u32 = 5;
const LOGIN_BASE_LOCK: Duration = Duration::from_secs(30);
const LOGIN_MAX_LOCK: Duration = Duration::from_secs(900);

struct LoginThrottle {
    fails: u32,
    locked_until: Option<Instant>,
    lock_len: Duration,
}

/// 登录退避表：**按源 IP** 各自计数。任意远程主机发 5 次错误口令只能锁死自己，
/// 不会波及其他来源。
///
/// 放在 `AppState` 里而不是进程级静态：每个服务实例各有一份，单测里每个独立
/// 服务互不影响（静态表会让并行测试互相把对方锁掉）。生产只有一个实例，行为
/// 与全局表一致。
pub struct LoginThrottles {
    map: Mutex<HashMap<IpAddr, LoginThrottle>>,
}

impl Default for LoginThrottles {
    fn default() -> Self {
        Self {
            map: Mutex::new(HashMap::new()),
        }
    }
}

/// 单 IP 失败表上限：超过即做一轮过期清理（攻击者伪造海量源时防内存膨胀）
const LOGIN_THROTTLE_MAX_IPS: usize = 1024;

/// 解析 IP，容忍带端口的写法（`1.2.3.4:5678`）与两侧引号。
fn parse_ip_lax(raw: &str) -> Option<IpAddr> {
    let s = raw.trim().trim_matches('"');
    if let Ok(ip) = s.parse::<IpAddr>() {
        return Some(ip);
    }
    // 仅有单个冒号时才按 host:port 拆（裸 IPv6 已在上面直接解析成功）
    let (host, _) = s.rsplit_once(':')?;
    host.trim().parse::<IpAddr>().ok()
}

/// 取「登录退避计数用的客户端 IP」。
///
/// 直连地址是**环回**或**受信代理**（`HENG_SERVER_TRUSTED_PROXIES` 环境变量，
/// 逗号分隔 IP）时，说明请求来自已知反向代理，此时所有请求的直连地址都相同
/// ——按它计数会让退避退化成单桶。此时改看代理写入的转发头：
/// - 优先 `X-Real-IP`：代理 `proxy_set_header X-Real-IP $remote_addr` 会
///   **覆盖**客户端传入值，不可伪造；
/// - 退而取 `X-Forwarded-For` 的**最后一段**：`$proxy_add_x_forwarded_for`
///   把真实来源追加在末尾，取第一段会被客户端预置的假值欺骗。
///
/// 直连地址既非环回也不在受信列表（客户端直连，或**未经声明**的代理）时
/// **一律忽略转发头**：那些头在公网可任意伪造，采信等于把退避键交给攻击者。
pub fn client_throttle_key(
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
    trusted: &[IpAddr],
) -> IpAddr {
    let direct = peer.map(|p| p.ip());
    if direct.is_some_and(|ip| ip.is_loopback() || trusted.contains(&ip)) {
        if let Some(ip) = headers
            .get("x-real-ip")
            .and_then(|v| v.to_str().ok())
            .and_then(parse_ip_lax)
        {
            return ip;
        }
        if let Some(ip) = headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.rsplit(',').next())
            .and_then(parse_ip_lax)
        {
            return ip;
        }
    }
    direct.unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
}

impl LoginThrottles {
    /// 该 IP 是否处于锁定期；返回剩余秒数（向上取整）。
    pub fn locked_secs(&self, key: IpAddr) -> Option<u64> {
        let t = self.map.lock().unwrap_or_else(|e| e.into_inner());
        let th = t.get(&key)?;
        let until = th.locked_until?;
        let now = Instant::now();
        if now < until {
            Some((until - now).as_secs() + 1)
        } else {
            None
        }
    }

    /// 记一次登录失败；到阈值即上锁（时长翻倍，封顶 `LOGIN_MAX_LOCK`）。
    pub fn record_fail(&self, key: IpAddr) {
        let mut t = self.map.lock().unwrap_or_else(|e| e.into_inner());
        if t.len() >= LOGIN_THROTTLE_MAX_IPS {
            // 防伪造源撑爆内存：清掉已过期的锁定项
            let now = Instant::now();
            t.retain(|_, th| th.locked_until.map(|u| now < u).unwrap_or(true));
        }
        let th = t.entry(key).or_insert_with(|| LoginThrottle {
            fails: 0,
            locked_until: None,
            lock_len: LOGIN_BASE_LOCK,
        });
        th.fails = th.fails.saturating_add(1);
        if th.fails >= LOGIN_MAX_FAILS {
            let now = Instant::now();
            th.locked_until = Some(now + th.lock_len);
            th.lock_len = (th.lock_len * 2).min(LOGIN_MAX_LOCK);
            th.fails = 0;
        }
    }

    /// 登录成功：清零该 IP 的退避状态。
    pub fn record_success(&self, key: IpAddr) {
        self.map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_is_hashed_with_argon2id_and_salted() {
        let h = hash_pass("correct horse battery staple");
        assert!(
            h.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"),
            "必须是 Argon2id 且参数固定，实际: {}",
            &h[..h.find('$').unwrap_or(0).max(9)]
        );
        assert!(verify_pass(&h, "correct horse battery staple"));
        assert!(!verify_pass(&h, "wrong password"));
        // 同一个口令两次哈希必须不同（随机盐）
        assert_ne!(h, hash_pass("correct horse battery staple"));
        // 哈希串里绝不能出现口令原文
        assert!(!h.contains("correct horse"));
    }

    #[test]
    fn verify_reads_algorithm_from_phc_string() {
        // 校验必须跟着哈希串里记录的算法走：这样以后换算法/调参数，老哈希照样能验。
        let legacy = Argon2::new(Algorithm::Argon2d, Version::V0x13, Params::default())
            .hash_password(b"legacy-pw", &SaltString::generate(&mut OsRng))
            .unwrap()
            .to_string();
        assert_eq!(legacy.split('$').nth(1), Some("argon2d"));
        assert!(
            verify_pass(&legacy, "legacy-pw"),
            "非 Argon2id 的历史哈希也要能验过"
        );
        assert!(!verify_pass(&legacy, "nope"));
    }

    #[test]
    fn garbage_hash_never_verifies() {
        assert!(!verify_pass("", "x"));
        assert!(!verify_pass("not-a-hash", "x"));
        assert!(!verify_pass("$argon2id$v=19$m=1$", "x"));
        // 旧版自定义格式（hex salt/hash）不是 PHC，一律拒
        assert!(!verify_pass("argon2id$0011223344556677$aabb", "x"));
    }

    #[test]
    fn new_password_rules() {
        assert!(validate_new_password("1234567").is_err()); // 7 位
        assert!(validate_new_password("12345678").is_ok());
        assert!(validate_new_password("heng").is_err());
        assert!(validate_new_password("heng1234").is_ok());
        assert!(validate_new_password("你好啊").is_err()); // 3 个汉字（9 字节）也不足 8 字符
        assert!(validate_new_password("        ").is_err()); // 全空白拒绝
        assert!(validate_new_password(" pass123 ").is_ok()); // 带首尾空格允许并原样保留
        assert!(validate_new_password(&"a".repeat(MAX_PASSWORD_LEN + 1)).is_err());
    }

    #[test]
    fn throttle_key_resolution() {
        // 直连（非环回）时忽略转发头：公网可伪造，采信等于把退避键交给攻击者
        let mut h = HeaderMap::new();
        h.insert("x-real-ip", "198.51.100.7".parse().unwrap());
        let key = client_throttle_key(Some("203.0.113.9:5001".parse().unwrap()), &h, &[]);
        assert_eq!(key.to_string(), "203.0.113.9");
        // 环回 + X-Real-IP：取转发头
        let key = client_throttle_key(Some("127.0.0.1:5002".parse().unwrap()), &h, &[]);
        assert_eq!(key.to_string(), "198.51.100.7");
        // 环回 + XFF：取最后一段（首段可被客户端预置伪造）
        let mut h2 = HeaderMap::new();
        h2.insert("x-forwarded-for", "1.2.3.4, 203.0.113.9".parse().unwrap());
        let key = client_throttle_key(Some("[::1]:5003".parse().unwrap()), &h2, &[]);
        assert_eq!(key.to_string(), "203.0.113.9");
        // 环回但没有任何转发头 → 环回本身
        let key = client_throttle_key(Some("127.0.0.1:5004".parse().unwrap()), &HeaderMap::new(), &[]);
        assert!(key.is_loopback());
        // 无对端地址（单测 oneshot）→ 全局键
        let key = client_throttle_key(None, &HeaderMap::new(), &[]);
        assert_eq!(key.to_string(), "0.0.0.0");
        // 受信代理：采信转发头
        let trusted: Vec<IpAddr> = vec!["198.51.100.1".parse().unwrap()];
        let key = client_throttle_key(Some("198.51.100.1:5005".parse().unwrap()), &h, &trusted);
        assert_eq!(key.to_string(), "198.51.100.7");
        // 未声明的非环回来源：带转发头也忽略
        let key = client_throttle_key(Some("203.0.113.9:5006".parse().unwrap()), &h, &trusted);
        assert_eq!(key.to_string(), "203.0.113.9");
    }

    #[test]
    fn throttle_locks_after_max_fails_and_clears_on_success() {
        let key: IpAddr = "10.99.99.99".parse().unwrap();
        let t = LoginThrottles::default();
        for _ in 0..super::LOGIN_MAX_FAILS {
            assert!(t.locked_secs(key).is_none(), "未到阈值不上锁");
            t.record_fail(key);
        }
        let left = t.locked_secs(key).expect("到阈值必须上锁");
        assert!(left > 0 && left <= 30, "首锁 30s，实际 {left}");
        // 成功后清零
        t.record_success(key);
        assert!(t.locked_secs(key).is_none());
    }
}
