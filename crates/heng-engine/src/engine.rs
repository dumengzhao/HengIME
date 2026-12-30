//! 高层 `NativeEngine`：统一管理 `.hdict` 自动编译/mmap 加载、`UserDb` 持久化同步与 `AuxAssets`。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::SystemTime;

use crate::aux_assets::AuxAssets;
use crate::compiler::{
    compile_rime_ice_with_user, resolve_dict_tables, CompileOptions, CompileStats,
};
use crate::decoder::DecodeOptions;
use crate::dict::Dict;
use crate::session::{AsciiComposerConfig, KeyBinding, Session, SessionOptions};
use crate::shuangpin::InputScheme;
use crate::syllable::{FuzzyConfig, SyllabifyOptions};
use crate::userdb::UserDb;

pub const ENGINE_VERSION: &str = "heng-engine 0.1.0 (pure-rust)";

/// `NativeEngine` 配置。
#[derive(Debug, Clone)]
pub struct NativeEngineConfig {
    pub shared_data_dir: Option<PathBuf>,
    pub user_data_dir: PathBuf,
    pub compile_opts: CompileOptions,
    pub fuzzy: FuzzyConfig,
    pub enable_typo: bool,
    pub scheme: InputScheme,
    pub page_size: usize,
    pub key_bindings: Vec<KeyBinding>,
    pub ascii_composer: AsciiComposerConfig,
}

impl NativeEngineConfig {
    pub fn new(shared_data_dir: Option<PathBuf>, user_data_dir: PathBuf) -> Self {
        Self {
            shared_data_dir,
            user_data_dir,
            compile_opts: CompileOptions::default(),
            fuzzy: FuzzyConfig::heng_default(),
            enable_typo: false,
            scheme: InputScheme::Quanpin,
            page_size: 5,
            key_bindings: Vec::new(),
            ascii_composer: AsciiComposerConfig::default(),
        }
    }
}

/// 纯 Rust 引擎核心（进程内单例共享，零 C++ 依赖，`Send + Sync`）。
pub struct NativeEngine {
    shared_data_dir: Option<PathBuf>,
    user_data_dir: PathBuf,
    hdict_path: PathBuf,
    dict: RwLock<Arc<Dict>>,
    userdb: Arc<RwLock<UserDb>>,
    aux: RwLock<Arc<AuxAssets>>,
    compile_opts: CompileOptions,
    syllabify_opts: RwLock<SyllabifyOptions>,
    scheme: RwLock<InputScheme>,
    page_size: RwLock<usize>,
    key_bindings: RwLock<Arc<Vec<KeyBinding>>>,
    ascii_composer: RwLock<Arc<AsciiComposerConfig>>,
}

impl NativeEngine {
    /// 打开或自动编译 `.hdict`，同时加载 `UserDb` 与全套 `AuxAssets`。
    /// - 移动端预编译模式：若 `<shared_data_dir>/build/rime_ice.hdict` 已存在且无 `cn_dicts` 源表，
    ///   直接零拷贝 `mmap` 共享只读 `.hdict`（零编译、零磁盘拷贝、< 0.1 ms 启动，iOS 扩展零脏页）；
    /// - 桌面端首次启动：若 `<user_data_dir>/build/rime_ice.hdict` 不存在或源词典有更新，约 1.0 秒完成编译；
    /// - 后续启动：直接 `mmap` 加载，< 0.1 ms 完成词典就绪！
    pub fn open(config: NativeEngineConfig) -> io::Result<Self> {
        fs::create_dir_all(&config.user_data_dir)?;
        let build_dir = config.user_data_dir.join("build");
        fs::create_dir_all(&build_dir)?;
        let user_hdict = build_dir.join("rime_ice.hdict");
        let shared_hdict = config
            .shared_data_dir
            .as_deref()
            .map(|s| s.join("build").join("rime_ice.hdict"));
        let has_cn_sources = config
            .shared_data_dir
            .as_deref()
            .map(|s| s.join("cn_dicts").is_dir())
            .unwrap_or(false);

        let (hdict_path, prebuilt_readonly) = if !user_hdict.exists()
            && shared_hdict.as_ref().is_some_and(|p| p.is_file())
            && !has_cn_sources
        {
            (shared_hdict.unwrap(), true)
        } else {
            (user_hdict, false)
        };

        let need_compile = if prebuilt_readonly {
            false
        } else if !has_cn_sources && hdict_path.is_file() {
            false
        } else {
            should_recompile(
                &hdict_path,
                config.shared_data_dir.as_deref(),
                &config.user_data_dir,
                &config.compile_opts,
            )
        };
        if need_compile {
            let shared = config.shared_data_dir.as_deref().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "shared_data_dir is required to compile rime_ice.hdict",
                )
            })?;
            compile_rime_ice_with_user(
                shared,
                Some(&config.user_data_dir),
                &hdict_path,
                &config.compile_opts,
            )?;
            write_hdict_manifest(&hdict_path, shared, &config.user_data_dir, &config.compile_opts);
        }

        let dict = match Dict::open(&hdict_path) {
            Ok(d) => Arc::new(d),
            Err(open_err) => {
                if !has_cn_sources {
                    return Err(open_err);
                }
                // 若磁盘缓存版本不兼容（如从 v1 升到 v2），自动重新编译一次
                let shared = config.shared_data_dir.as_deref().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "corrupt hdict and no shared_data_dir to rebuild",
                    )
                })?;
                let target = build_dir.join("rime_ice.hdict");
                compile_rime_ice_with_user(
                    shared,
                    Some(&config.user_data_dir),
                    &target,
                    &config.compile_opts,
                )?;
                write_hdict_manifest(&target, shared, &config.user_data_dir, &config.compile_opts);
                Arc::new(Dict::open(&target)?)
            }
        };

        let userdb = Arc::new(RwLock::new(UserDb::open(&config.user_data_dir, "rime_ice")?));
        let aux = Arc::new(AuxAssets::load(
            config.shared_data_dir.as_deref(),
            Some(&config.user_data_dir),
        ));

        let syllabify_opts = SyllabifyOptions {
            fuzzy: config.fuzzy,
            enable_abbrev: true,
            enable_typo: config.enable_typo,
        };

        Ok(Self {
            shared_data_dir: config.shared_data_dir,
            user_data_dir: config.user_data_dir,
            hdict_path,
            dict: RwLock::new(dict),
            userdb,
            aux: RwLock::new(aux),
            compile_opts: config.compile_opts,
            syllabify_opts: RwLock::new(syllabify_opts),
            scheme: RwLock::new(config.scheme),
            page_size: RwLock::new(config.page_size.max(1)),
            key_bindings: RwLock::new(Arc::new(config.key_bindings)),
            ascii_composer: RwLock::new(Arc::new(config.ascii_composer)),
        })
    }

    pub fn version(&self) -> &'static str {
        ENGINE_VERSION
    }

    pub fn hdict_path(&self) -> &Path {
        &self.hdict_path
    }

    pub fn dict(&self) -> Arc<Dict> {
        self.dict.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn userdb(&self) -> Arc<RwLock<UserDb>> {
        self.userdb.clone()
    }

    pub fn aux(&self) -> Arc<AuxAssets> {
        self.aux.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn scheme(&self) -> InputScheme {
        *self.scheme.read().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_scheme(&self, scheme: InputScheme) {
        *self.scheme.write().unwrap_or_else(|e| e.into_inner()) = scheme;
    }

    pub fn fuzzy(&self) -> FuzzyConfig {
        self.syllabify_opts
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .fuzzy
    }

    pub fn set_fuzzy(&self, fuzzy: FuzzyConfig) {
        self.syllabify_opts
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .fuzzy = fuzzy;
    }

    pub fn set_page_size(&self, page_size: usize) {
        *self.page_size.write().unwrap_or_else(|e| e.into_inner()) = page_size.clamp(1, 10);
    }

    /// 轻量热重载辅助资产（`custom_phrase.txt`、英文词典、符号表等），免重编 `.hdict`。
    pub fn reload_aux(&self) -> Arc<AuxAssets> {
        let new_aux = Arc::new(AuxAssets::load(
            self.shared_data_dir.as_deref(),
            Some(&self.user_data_dir),
        ));
        *self.aux.write().unwrap_or_else(|e| e.into_inner()) = new_aux.clone();
        new_aux
    }

    /// 热更新运行时参数（方案 / 页大小 / 快捷键 / 中英切换 / 纠错开关），供设置页重部署时调用。
    pub fn update_runtime_config(
        &self,
        scheme: InputScheme,
        page_size: usize,
        key_bindings: Vec<KeyBinding>,
        ascii_composer: AsciiComposerConfig,
        enable_typo: Option<bool>,
    ) {
        *self.scheme.write().unwrap_or_else(|e| e.into_inner()) = scheme;
        *self.page_size.write().unwrap_or_else(|e| e.into_inner()) = page_size.max(1);
        *self.key_bindings.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(key_bindings);
        *self.ascii_composer.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(ascii_composer);
        if let Some(typo) = enable_typo {
            self.syllabify_opts.write().unwrap_or_else(|e| e.into_inner()).enable_typo = typo;
        }
    }

    pub fn key_bindings_arc(&self) -> Arc<Vec<KeyBinding>> {
        self.key_bindings
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn ascii_composer_arc(&self) -> Arc<AsciiComposerConfig> {
        self.ascii_composer
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 创建新输入会话（零磁盘 I/O，共享只读词典与用户词库）。
    pub fn create_session(&self) -> Session {
        let opts = SessionOptions {
            page_size: *self.page_size.read().unwrap_or_else(|e| e.into_inner()),
            scheme: self.scheme(),
            ..Default::default()
        };
        let syl_opts = *self.syllabify_opts.read().unwrap_or_else(|e| e.into_inner());
        let bindings = self.key_bindings_arc();
        let ascii_composer = self.ascii_composer_arc();
        Session::full_with_config(
            self.dict(),
            Some(self.userdb.clone()),
            self.aux(),
            syl_opts,
            DecodeOptions::default(),
            opts,
            bindings,
            ascii_composer,
        )
    }

    /// 重新编译 `.hdict` 并热替换内存中的词典与辅助资产（不中断现有进程）。
    /// 若共享目录无 `cn_dicts` 源表（移动端预编译 `.hdict` 分发模式），仅刷新辅助资产与配置。
    pub fn redeploy(&self) -> io::Result<Option<CompileStats>> {
        let stats = if let Some(ref shared) = self.shared_data_dir {
            if shared.join("cn_dicts").is_dir() {
                let target = self.user_data_dir.join("build").join("rime_ice.hdict");
                let s = compile_rime_ice_with_user(
                    shared,
                    Some(&self.user_data_dir),
                    &target,
                    &self.compile_opts,
                )?;
                write_hdict_manifest(&target, shared, &self.user_data_dir, &self.compile_opts);
                let new_dict = Arc::new(Dict::open(&target)?);
                *self.dict.write().unwrap_or_else(|e| e.into_inner()) = new_dict;
                Some(s)
            } else {
                None
            }
        } else {
            None
        };
        let new_aux = Arc::new(AuxAssets::load(
            self.shared_data_dir.as_deref(),
            Some(&self.user_data_dir),
        ));
        *self.aux.write().unwrap_or_else(|e| e.into_inner()) = new_aux;
        Ok(stats)
    }

    /// 合并 `sync/*/*.userdb.txt` 并导出本机快照（对齐 `heng-core::sync` 契约）。
    pub fn sync_user_data(&self) -> io::Result<usize> {
        let sync_root = self.user_data_dir.join("sync");
        let self_id = read_installation_id(&self.user_data_dir)
            .unwrap_or_else(|| "heng-native".to_string());
        let mut udb = self.userdb.write().unwrap_or_else(|e| e.into_inner());
        udb.sync_with_dir(&sync_root, &self_id)
    }

    /// 刷盘用户词库（退出前调用）。
    pub fn flush(&self) -> io::Result<()> {
        let mut udb = self.userdb.write().unwrap_or_else(|e| e.into_inner());
        udb.flush()
    }
}

fn build_manifest_text(shared: &Path, user_dir: &Path, opts: &CompileOptions) -> String {
    let specs = resolve_dict_tables(shared, Some(user_dir), opts);
    let mut out = String::new();
    for s in specs {
        if s.path.exists() {
            let len = fs::metadata(&s.path).map(|m| m.len()).unwrap_or(0);
            out.push_str(&format!("{}\t{len}\n", s.path.display()));
        }
    }
    out
}

fn write_hdict_manifest(hdict_path: &Path, shared: &Path, user_dir: &Path, opts: &CompileOptions) {
    let manifest_path = hdict_path.with_extension("hdict.manifest");
    let _ = fs::write(manifest_path, build_manifest_text(shared, user_dir, opts));
}

fn should_recompile(
    hdict_path: &Path,
    shared_dir: Option<&Path>,
    user_dir: &Path,
    opts: &CompileOptions,
) -> bool {
    let Ok(meta) = fs::metadata(hdict_path) else {
        return true;
    };
    let Ok(hdict_mtime) = meta.modified() else {
        return true;
    };
    let Some(shared) = shared_dir else {
        return false;
    };
    // 检查用户/共享主词典表清单是否发生增删（例如启用/停用行业词库包）
    let manifest_path = hdict_path.with_extension("hdict.manifest");
    if let Ok(prev) = fs::read_to_string(&manifest_path) {
        if prev != build_manifest_text(shared, user_dir, opts) {
            return true;
        }
    }
    for master in [user_dir.join("rime_ice.dict.yaml"), shared.join("rime_ice.dict.yaml")] {
        if let Ok(m) = fs::metadata(&master) {
            if let Ok(t) = m.modified() {
                if t > hdict_mtime {
                    return true;
                }
            }
        }
    }
    for spec in resolve_dict_tables(shared, Some(user_dir), opts) {
        if let Ok(m) = fs::metadata(&spec.path) {
            if let Ok(t) = m.modified() {
                if t > hdict_mtime {
                    return true;
                }
            }
        }
    }
    let _ = SystemTime::UNIX_EPOCH;
    false
}

fn read_installation_id(user_dir: &Path) -> Option<String> {
    let text = fs::read_to_string(user_dir.join("installation.yaml")).ok()?;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("installation_id:") {
            let id = rest.trim().trim_matches(|c| c == '"' || c == '\'');
            if !id.is_empty() {
                return Some(id.to_string());
            }
        }
    }
    None
}
