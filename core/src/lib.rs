//! heng-core —— HengIME 统一能力模块。
//!
//! 分层：
//! - `engine`：librime 安全封装（热路径）
//! - `global`：进程级共享状态（引擎单例、会话注册表、操作锁）
//! - `sync`：用户词库同步（六端常驻，无 feature 门控）
//! - `capi`：C ABI 导出层，对应 `include/heng.h`
//! - `ui`：Slint 自绘候选窗与设置窗（桌面三端）
//! - `server`：本机 HTTP 服务（JSON over HTTP，与 C ABI 同源）
//!
//! `ui` 与 `server` 由 feature 门控。移动三端改用宿主原生框架绘制键盘与
//! 候选窗，不需要 Slint 软件渲染器；也不需要本机 HTTP 诊断服务。
//! 关掉这两项可避免把 Slint 场景、`ui.rs` 的平台后端与 axum/tokio
//! 一起带进 aarch64 产物：
//!
//! ```sh
//! cargo build --release --no-default-features -p heng-core
//! ```
//!
//! feature 关闭时 `ui` 模块保留同名 stub 函数（C ABI 符号不变，返回失败），
//! 各端外壳无需区分是否启用。
//!
//! `sync` 不设 feature：六端都要同步，且其依赖（ureq/sha2/getrandom）
//! 不涉及平台框架，进移动端产物无负担。

pub mod capi;
pub mod clip_crypto;
pub mod clip_win;
pub mod device_id;
/// 细胞词库与词库包（实现见 heng-dict；这里转出以保持 core::dict_* 的调用路径）
pub use heng_dict::dict_import;
pub use heng_dict::dict_pack;
pub mod engine;
pub mod global;
pub mod settings;
pub mod settings_http;
pub mod sync;
pub mod tools_data;

#[cfg(feature = "ui")]
pub mod meme;
#[cfg(feature = "ui")]
pub mod ui;
#[cfg(not(feature = "ui"))]
#[path = "ui_stub.rs"]
pub mod ui;

#[cfg(feature = "http")]
pub mod server;

pub use engine::{
    Candidate, ContextSnapshot, Engine, EngineBackend, EngineConfig, EngineError, Session,
    StatusSnapshot,
};

/// 容忍中毒的加锁。
///
/// core 跑在宿主输入法进程里，C ABI 入口由 `ffi_guard!` 拦截 panic —— 进程不死，
/// 但 panic 时持有的 `Mutex` 会被标记为中毒。若此后一律 `lock().unwrap()`，
/// 每次调用都会在同一把锁上再 panic、再被拦截，输入法表现为「永久打不了字」，
/// 只能重启宿主进程。
///
/// 这里统一取回中毒锁里的数据继续用：core 的锁要么是 `Mutex<()>` 操作锁
/// （无数据可坏），要么保护的是会话表、缓存、配置快照这类「中间态也比停摆好」
/// 的数据。core 内一律用 `lock_unpoisoned()`，不要再写 `lock().unwrap()`。
pub(crate) trait LockExt<T: ?Sized> {
    fn lock_unpoisoned(&self) -> std::sync::MutexGuard<'_, T>;
}

impl<T: ?Sized> LockExt<T> for std::sync::Mutex<T> {
    #[inline]
    fn lock_unpoisoned(&self) -> std::sync::MutexGuard<'_, T> {
        self.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[cfg(test)]
mod lock_tests {
    use super::LockExt;
    use std::sync::Mutex;

    #[test]
    fn poisoned_mutex_stays_usable() {
        let m = Mutex::new(1);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _g = m.lock().unwrap();
            panic!("poison it");
        }));
        assert!(m.is_poisoned());
        *m.lock_unpoisoned() += 1;
        assert_eq!(*m.lock_unpoisoned(), 2);
    }
}
