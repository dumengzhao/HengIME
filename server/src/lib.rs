//! heng-server 的库形态：集成测试与将来的嵌入方（如 core 的诊断接口）
//! 复用同一套路由与数据层。二进制只是薄壳（参数解析 + 启动加载 + serve）。
//!
//! 账号只有一套：`db::account` 同时服务客户端登录与管理后台。任何账号都能用
//! 同一个令牌进 `/admin` 管理自己；`is_root = 1` 额外管理全系统
//! （见 `admin::account_auth` / `admin::admin_auth`）。

pub mod admin;
pub mod api;
pub mod auth;
pub mod db;
pub mod merge;
