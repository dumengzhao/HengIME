//! heng-dict —— 细胞词库、词库包管理，以及 core/设置助手共用的快捷键 bindings 组装。
//!
//! 从 heng-core 抽出：core 静态链接 librime，而设置助手只需要文件层操作，
//! 不能把 librime 带进第二个进程（用户词库单写者，会抢锁、重复部署）。
//! 除 serde_yaml 外不引入其它依赖（不碰 librime、不碰网络）。

pub mod dict_import;
pub mod dict_pack;
pub mod key_bindings;
