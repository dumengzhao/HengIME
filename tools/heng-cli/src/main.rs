//! heng-cli —— HengIME 命令行校验器（M0）。
//!
//! 结构对照 librime 自带的 `tools/rime_api_console.cc` 与社区 rsime 的做法：
//! 用 `simulate_key_sequence` 驱动引擎，验证部署、候选、上屏与热路径延迟。
//!
//! 用法（在仓库根目录运行）：
//!   heng-cli version              打印 librime 版本与已装方案
//!   heng-cli cand <seq>           模拟按键，打印候选（不上屏）
//!   heng-cli commit <seq>         模拟按键 + 空格，打印上屏文本
//!   heng-cli bench <seq> [n]      热路径延迟基线（默认 1000 次）
//!   heng-cli serve [port]         启动本机 HTTP 服务（默认 127.0.0.1:9371）
//!   heng-cli abitest              直接调 C ABI（heng_* 导出）做冒烟测试
//!
//! 运行时目录：`HENG_RUNTIME` 环境变量可覆盖，默认 `./runtime`。

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use heng_core::{Engine, EngineConfig};

const USAGE: &str = "用法: heng-cli [--native|--rime] <version|cand|commit|bench|compare|serve|sync|settings|tools|dict-import|dict-list|abitest> [参数]\n       heng-cli compare       同词库对比 librime 与纯 Rust 引擎 120 句选词质量与耗时\n       heng-cli sync <status|login|now|on|off>  用户词库同步\n       heng-cli tools [tab]  工具窗口真机调试（0=最近 1=表情 2=符号，保持 120 秒）\n       heng-cli dict-import <文件.scel|.qcel> [-o 输出] [--format phrase|dict] [--name 词库名]\n                             [--min-weight N] [--max N] [--keep-single]";
const DEFAULT_PORT: u16 = 9371;

fn runtime_dir() -> PathBuf {
    std::env::var_os("HENG_RUNTIME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("runtime"))
}

fn make_engine() -> Result<Engine, Box<dyn std::error::Error>> {
    let base = runtime_dir();
    let config = EngineConfig {
        shared_data_dir: Some(base.join("rime-shared")),
        user_data_dir: base.join("rime-user"),
        // 0=INFO 1=WARNING 2=ERROR 3=FATAL，M0 只关心错误
        min_log_level: 2,
    };
    Ok(Engine::new(config)?)
}

fn print_context(ctx: &heng_core::ContextSnapshot) {
    println!("preedit : {}", ctx.preedit);
    println!(
        "page    : 第 {} 页 / 高亮 {} / 末页 {}",
        ctx.page_no + 1,
        ctx.highlighted,
        ctx.is_last_page
    );
    let keys: Vec<char> = ctx.select_keys.chars().collect();
    for (i, c) in ctx.candidates.iter().enumerate() {
        let key = keys.get(i).map_or(' ', |&k| k);
        match &c.comment {
            Some(comment) if !comment.is_empty() => {
                println!("  [{key}] {}   ({comment})", c.text)
            }
            _ => println!("  [{key}] {}", c.text),
        }
    }
    if let Some(preview) = &ctx.commit_text_preview {
        println!("preview : {preview}");
    }
}

fn cmd_version(engine: &Engine) {
    println!("librime : {}", engine.version().unwrap_or_else(|| "?".into()));
    println!("已装方案:");
    for (id, name) in engine.schema_list() {
        println!("  {id:<28} {name}");
    }
}

fn cmd_cand(engine: &Engine, seq: &str) -> Result<(), Box<dyn std::error::Error>> {
    let session = engine.create_session()?;
    if !session.simulate(seq) {
        return Err(format!("按键序列 {seq:?} 存在未被处理的按键").into());
    }
    match session.context() {
        Some(ctx) => print_context(&ctx),
        None => println!("（无组合串状态）"),
    }
    Ok(())
}

/// 列出用户目录里的行业词库包
fn cmd_dict_list(engine: &Engine, dir: Option<&String>) -> Result<(), Box<dyn std::error::Error>> {
    let user = match dir {
        Some(d) => PathBuf::from(d),
        None => engine.user_data_dir().to_path_buf(),
    };
    let shared = engine.shared_data_dir();
    let packs = heng_core::dict_pack::list(&user, shared);
    let phrase = heng_core::dict_pack::phrase_stats(&user);
    println!("目录: {}", user.display());
    if packs.is_empty() {
        println!("  （无行业词库）");
    }
    for p in &packs {
        println!(
            "  {:<20} {:>7} 条 {:>8.0} KB  {}",
            p.name,
            p.entries,
            p.bytes as f64 / 1024.0,
            if p.enabled { "已启用" } else { "已停用" }
        );
    }
    if let Some((n, b)) = phrase {
        println!("  {:<20} {:>7} 条 {:>8.0} KB  自定义短语", "custom_phrase.txt", n, b as f64 / 1024.0);
    }
    Ok(())
}

/// 细胞词库导入：解析 .scel / .qcel，输出 custom_phrase 片段或 dict.yaml
fn cmd_dict_import(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut files: Vec<PathBuf> = Vec::new();
    let mut out_path: Option<PathBuf> = None;
    let mut format = "phrase".to_string();
    let mut name = String::from("pack");
    let mut min_weight: u32 = 1;
    let mut max: usize = 20_000;
    let mut keep_single = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-o" | "--out" => {
                i += 1;
                out_path = args.get(i).map(PathBuf::from);
            }
            "--format" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    format = v.clone();
                }
            }
            "--name" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    name = v.clone();
                }
            }
            "--min-weight" => {
                i += 1;
                min_weight = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(1);
            }
            "--max" => {
                i += 1;
                max = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(20_000);
            }
            "--keep-single" => keep_single = true,
            other => files.push(PathBuf::from(other)),
        }
        i += 1;
    }

    if files.is_empty() {
        return Err("dict-import 需要至少一个 .scel / .qcel 文件".into());
    }

    let fmt = if format == "dict" {
        heng_core::dict_import::OutFormat::Dict { name }
    } else {
        heng_core::dict_import::OutFormat::Phrase
    };

    let mut parsed = Vec::new();
    for f in &files {
        let entries = heng_core::dict_import::parse_file(f)?;
        eprintln!("# {}: {} 条", f.display(), entries.len());
        parsed.push((f.display().to_string(), entries));
    }

    let text = heng_core::dict_import::render(&parsed, &fmt, min_weight, max, keep_single);
    match out_path {
        Some(p) => {
            let n = text.lines().filter(|l| l.contains('\t')).count();
            std::fs::write(&p, &text)?;
            eprintln!("写出 {} 条 → {}", n, p.display());
        }
        None => print!("{text}"),
    }
    Ok(())
}

fn cmd_commit(engine: &Engine, seq: &str) -> Result<(), Box<dyn std::error::Error>> {
    let session = engine.create_session()?;
    let full = format!("{seq}{{space}}");
    if !session.simulate(&full) {
        return Err(format!("按键序列 {full:?} 存在未被处理的按键").into());
    }
    match session.commit_text() {
        Some(text) => println!("上屏: {text}"),
        None => return Err("没有产生上屏文本".into()),
    }
    Ok(())
}

fn cmd_bench(engine: &Engine, seq: &str, n: usize) -> Result<(), Box<dyn std::error::Error>> {
    let session = engine.create_session()?;

    // 预热一次：首次按键会触发词典加载等惰性初始化
    session.simulate(seq);
    session.clear();

    let mut samples = Vec::with_capacity(n);
    for _ in 0..n {
        session.clear();
        let t0 = Instant::now();
        session.simulate(seq);
        let _ = session.context();
        samples.push(t0.elapsed());
    }
    samples.sort_unstable();

    let avg: std::time::Duration = samples.iter().sum::<std::time::Duration>() / n as u32;
    let min = samples[0];
    let max = samples[n - 1];
    let p95 = samples[(n as f64 * 0.95) as usize % n];

    println!("序列    : {seq:?}");
    println!("次数    : {n}");
    println!("平均    : {:.2?} µs", avg.as_nanos() as f64 / 1000.0);
    println!("最小    : {:.2?} µs", min.as_nanos() as f64 / 1000.0);
    println!("p95     : {:.2?} µs", p95.as_nanos() as f64 / 1000.0);
    println!("最大    : {:.2?} µs", max.as_nanos() as f64 / 1000.0);
    Ok(())
}

fn cmd_serve(port: u16) -> Result<(), Box<dyn std::error::Error>> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(heng_core::server::serve(port))?;
    Ok(())
}

/// C ABI 冒烟测试：直接以 `extern "C"` 声明调用 heng_* 导出符号，
/// 验证 cdylib/rlib 导出面与 include/heng.h 的一致性。
mod abi {
    use std::os::raw::{c_char, c_int};

    pub type HengSession = u64;

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct HengContext {
        pub data_size: c_int,
        pub preedit: *mut c_char,
        pub cursor_pos: c_int,
        pub candidates: *mut *mut c_char,
        pub comments: *mut *mut c_char,
        pub candidate_count: c_int,
        pub highlighted: c_int,
        pub page_no: c_int,
        pub is_last_page: c_int,
        pub commit_text_preview: *mut c_char,
        pub labels: *mut *mut c_char,
        pub sel_start: c_int,
        pub sel_end: c_int,
        pub select_keys: *mut c_char,
    }

    impl HengContext {
        pub const fn zeroed() -> Self {
            Self {
                data_size: 0,
                preedit: std::ptr::null_mut(),
                cursor_pos: 0,
                candidates: std::ptr::null_mut(),
                comments: std::ptr::null_mut(),
                candidate_count: 0,
                highlighted: 0,
                page_no: 0,
                is_last_page: 0,
                commit_text_preview: std::ptr::null_mut(),
                labels: std::ptr::null_mut(),
                sel_start: 0,
                sel_end: 0,
                select_keys: std::ptr::null_mut(),
            }
        }
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct HengStatus {
        pub data_size: c_int,
        pub schema_id: *mut c_char,
        pub schema_name: *mut c_char,
        pub is_ascii_mode: c_int,
        pub is_composing: c_int,
        pub is_disabled: c_int,
        pub is_full_shape: c_int,
    }

    impl HengStatus {
        pub const fn zeroed() -> Self {
            Self {
                data_size: 0,
                schema_id: std::ptr::null_mut(),
                schema_name: std::ptr::null_mut(),
                is_ascii_mode: 0,
                is_composing: 0,
                is_disabled: 0,
                is_full_shape: 0,
            }
        }
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct HengConfigIterator {
        pub list: *mut std::os::raw::c_void,
        pub map: *mut std::os::raw::c_void,
        pub index: c_int,
        pub key: *const c_char,
        pub path: *const c_char,
        pub reserved: [u64; 4],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct HengHello {
        pub data_size: c_int,
        pub abi_version: c_int,
        pub min_abi_version: c_int,
        pub reserved: [u64; 2],
    }

    extern "C" {
        pub fn heng_create(shared: *const c_char, user: *const c_char) -> c_int;
        pub fn heng_destroy();
        pub fn heng_version() -> *const c_char;
        pub fn heng_describe() -> *const c_char;
        pub fn heng_start_session(app_id: *const c_char) -> HengSession;
        pub fn heng_end_session(session: HengSession);
        pub fn heng_process_key(session: HengSession, keysym: c_int, mask: c_int) -> c_int;
        pub fn heng_simulate_key_sequence(session: HengSession, seq: *const c_char) -> c_int;
        pub fn heng_get_context(session: HengSession, out: *mut HengContext) -> c_int;
        pub fn heng_commit_text(session: HengSession, out: *mut *mut c_char) -> c_int;
        pub fn heng_select_candidate_on_current_page(session: HengSession, index: c_int) -> c_int;
        pub fn heng_highlight_candidate_on_current_page(
            session: HengSession,
            index: c_int,
        ) -> c_int;
        pub fn heng_change_page(session: HengSession, backward: c_int) -> c_int;
        pub fn heng_set_session_owner(session: HengSession, app_id: *const c_char) -> c_int;
        pub fn heng_clear(session: HengSession);
        pub fn heng_commit_composition(session: HengSession) -> c_int;
        pub fn heng_set_option(session: HengSession, option: *const c_char, value: c_int) -> c_int;
        pub fn heng_get_option(session: HengSession, option: *const c_char) -> c_int;
        pub fn heng_get_status(session: HengSession, out: *mut HengStatus) -> c_int;
        pub fn heng_free_status(out: *mut HengStatus);
        pub fn heng_config_open(config_id: *const c_char) -> *mut std::os::raw::c_void;
        pub fn heng_config_close(config: *mut std::os::raw::c_void);
        pub fn heng_config_get_string(
            config: *mut std::os::raw::c_void,
            key: *const c_char,
            buf: *mut c_char,
            buf_len: c_int,
        ) -> c_int;
        pub fn heng_config_get_int(
            config: *mut std::os::raw::c_void,
            key: *const c_char,
            out: *mut c_int,
        ) -> c_int;
        pub fn heng_config_get_bool(
            config: *mut std::os::raw::c_void,
            key: *const c_char,
            out: *mut c_int,
        ) -> c_int;
        pub fn heng_config_begin_map(
            config: *mut std::os::raw::c_void,
            key: *const c_char,
            iter: *mut HengConfigIterator,
        ) -> c_int;
        pub fn heng_config_next(iter: *mut HengConfigIterator) -> c_int;
        pub fn heng_config_end(iter: *mut HengConfigIterator);
        pub fn heng_hello(client_abi_version: c_int, out: *mut HengHello) -> c_int;
        pub fn heng_set_propagation_policy(policy: c_int) -> c_int;
        pub fn heng_get_propagation_policy() -> c_int;
        pub fn heng_process_key_ex(
            session: HengSession,
            keysym: c_int,
            mask: c_int,
            out_commit: *mut *mut c_char,
            out_ctx: *mut HengContext,
        ) -> c_int;
        pub fn heng_free_string(s: *mut c_char);
        pub fn heng_free_context(out: *mut HengContext);
        pub fn heng_last_error() -> *const c_char;
    }
}

/// 自绘候选窗调试：模拟 nihao 后调用 ui_sync，窗口保持数秒供抓屏分析
fn cmd_uitest(seq: Option<&String>) -> Result<(), Box<dyn std::error::Error>> {
    use std::time::Duration;
    let keys: String = seq.map(|s| s.as_str()).unwrap_or("nihao").to_string();
    let engine = heng_core::global::engine()?;
    let session = engine.create_session()?;
    let rime_id = session.into_raw();
    let _ = engine.simulate_key_sequence(rime_id, &keys);
    let snapshot = engine.get_context(rime_id)?;
    println!(
        "候选数={} preedit={:?}",
        snapshot.candidates.len(),
        snapshot.preedit
    );
    // bug1 证据：跨页真实候选总数（展开面板的内容来源）
    match engine.get_all_candidates(rime_id) {
        Ok((all, ps)) => println!("跨页真实候选 total={} page_size={}", all.len(), ps),
        Err(e) => println!("get_all_candidates 失败: {e}"),
    }
    heng_core::ui::ensure_started();
    // 帧捕获：HENG_UI_DUMP=1 时每次 paint 写 %TEMP%\heng-bar.ppm，
    // 每阶段 sleep 后拷贝留档，供像素级断言
    let tmp = std::env::temp_dir();
    let dump = tmp.join("heng-bar.ppm");
    let snap = |stage: &str| {
        std::thread::sleep(Duration::from_millis(1200));
        let dst = tmp.join(format!("heng-{stage}.ppm"));
        match std::fs::copy(&dump, &dst) {
            Ok(n) => println!("  帧 {stage}: {n} 字节 → {}", dst.display()),
            Err(e) => println!("  帧 {stage}: 拷贝失败 {e}"),
        }
    };
    heng_core::ui::ui_sync_ex(rime_id, 200, 500, 460); // 模拟外壳 v8：底 500 / 行顶 460
    snap("1-bar"); // 收起横条：圆角/垂直居中/两个按钮
    heng_core::ui::ui_toggle();
    snap("2-expanded"); // 展开面板：候选行数
    heng_core::ui::ui_sync_ex(rime_id, 200, 500, 460); // 模拟外壳每个按键后的 _UpdateUI
    snap("3-after-sync"); // 修复点：必须与 2 相同（不被打回页 1）
    heng_core::ui::ui_move_hl(1);
    snap("4-hl-right1"); // ←→ 高亮 +1（格移）
    heng_core::ui::ui_row_move(1);
    snap("5-rowdown"); // ↓ 行移（行感知，非固定 ±6）
    heng_core::ui::ui_row_move(-1);
    snap("6-rowup"); // ↑ 行移回来
    // —— 收起态：菜单（占位）——
    heng_core::ui::ui_set_expanded(false); // ↑ 首行收起的同款路径
    snap("7-collapsed"); // 横条恢复（网格布局重建成流式）
    // 注：原8-icon / 10-back 两个快照依赖 ui_bar_icon（☰ 键盘选中态），
    //该中间态已在93ecb73 删除（→ 到最后一个预选词直接展开，☰ 只响应鼠标点击）
    heng_core::ui::ui_menu_open();
    snap("9-menu"); // 菜单占位面板 460x126
    heng_core::ui::ui_menu_close();
    // —— 展开态滚动跟随：↓ 超出 5 行可视区，面板应滚动 + 滚动条下移 ——
    heng_core::ui::ui_toggle(); // 重新展开
    snap("11-expand0"); // 展开初始（滚动位置应归零）
    for _ in 0..8 {
        heng_core::ui::ui_row_move(1);
    }
    snap("12-scrolldown"); // 高亮超出可视区：Flickable 应跟随，药丸仍在视区内
    heng_core::ui::ui_select_hl();
    std::thread::sleep(Duration::from_secs(2));
    // —— 中英切换瞬态气泡（独立形态：124x48 逻辑 px 深色胶囊，光标行顶上方）——
    // 到期自动恢复/藏窗后依次演示中/英两个气泡帧
    heng_core::ui::ui_mode_hint(false);
    std::thread::sleep(Duration::from_millis(300));
    let dst = tmp.join("heng-13-hint-zh.ppm");
    match std::fs::copy(&dump, &dst) {
        Ok(n) => println!("  帧 13-hint-zh: {n} 字节（气泡态）"),
        Err(e) => println!("  帧 13-hint-zh: 拷贝失败 {e}"),
    }
    std::thread::sleep(Duration::from_millis(1200)); // 等到期恢复
    heng_core::ui::ui_mode_hint(true);
    std::thread::sleep(Duration::from_millis(300));
    let dst = tmp.join("heng-14-hint-en.ppm");
    match std::fs::copy(&dump, &dst) {
        Ok(n) => println!("  帧 14-hint-en: {n} 字节（气泡态）"),
        Err(e) => println!("  帧 14-hint-en: 拷贝失败 {e}"),
    }
    std::thread::sleep(Duration::from_millis(1200));
    println!("退出");
    Ok(())
}

/// 设置窗口调试：打开设置窗口保持数秒供人工检查 / HENG_UI_DUMP 抓帧
/// 工具窗口真机调试：打开长驻窗口并保持进程，供 XTest 点击验证。
/// 注册一个打印型 commit handler，点击格子产生的上屏文本会打到 stdout。
extern "C" fn debug_tools_commit(
    _ctx: *mut core::ffi::c_void,
    _session: u64,
    text: *const u8,
) {
    if text.is_null() {
        return;
    }
    let s = unsafe { std::ffi::CStr::from_ptr(text as *const std::os::raw::c_char) };
    println!("[TOOLS-COMMIT] {}", s.to_string_lossy());
}

fn cmd_tools(pane: Option<&String>) -> Result<(), Box<dyn std::error::Error>> {
    use std::time::Duration;
    // 0 = 表情窗口（默认），1 = 符号窗口；两个窗口可同时开
    let pane: usize = pane.and_then(|s| s.parse().ok()).unwrap_or(0).min(1);
    // dev 外壳的 user dir 与 shared dir 是分开的，命令行调试时允许显式
    // 指定共享数据目录（HENG_SHARED_DATA_DIR），否则沿用默认配置
    let mut cfg = heng_core::global::default_config();
    if let Some(dir) = std::env::var_os("HENG_SHARED_DATA_DIR") {
        cfg.shared_data_dir = Some(std::path::PathBuf::from(dir));
    }
    let engine = heng_core::global::engine_with(cfg)?;
    // 走 C API 建会话：工具窗点击上屏要用 SESSIONS 里登记的句柄
    let handle: u64 = unsafe {
        heng_core::capi::heng_start_session(std::ptr::null()) as u64
    };
    let rime_id = heng_core::global::SESSIONS.rime_id(handle).unwrap_or(0);
    let _ = engine.simulate_key_sequence(rime_id, "ni");
    heng_core::capi::heng_set_commit_handler(Some(debug_tools_commit), std::ptr::null_mut());
    heng_core::ui::ensure_started();
    heng_core::ui::ui_pane_show(pane);
    println!("工具窗口已打开（pane={pane}），保持 120 秒…");
    if std::env::var_os("HENG_TOOLS_CYCLE").is_some() {
        // 回归验证：关掉再打开，确认窗口不空白、仍能点击上屏
        std::thread::sleep(Duration::from_secs(2));
        heng_core::ui::ui_pane_hide(pane);
        std::thread::sleep(Duration::from_secs(1));
        heng_core::ui::ui_pane_show(pane);
        println!("[CYCLE] 已关闭并重新打开");
    }
    std::thread::sleep(Duration::from_secs(if std::env::var_os("HENG_TOOLS_CYCLE").is_some() { 30 } else { 120 }));
    Ok(())
}

fn cmd_settings(page: Option<&String>) -> Result<(), Box<dyn std::error::Error>> {
    use std::time::Duration;
    let stay = page.is_some();
    let page: i32 = page.and_then(|s| s.parse().ok()).unwrap_or(1); // 默认页 = 样式
    let engine = heng_core::global::engine()?;
    let session = engine.create_session()?;
    let rime_id = session.into_raw();
    let _ = engine.simulate_key_sequence(rime_id, "ni");
    heng_core::ui::ensure_started();
    heng_core::ui::ui_settings_show(page);
    if stay {
        // 指定页码：保持打开 60 秒供真机交互测试（点击导航/拨杆/配色切换）
        println!("设置窗口已打开（页{page}），保持 60 秒…");
        std::thread::sleep(Duration::from_secs(60));
    } else {
        // 无参数：翻页遍历演示，每 2 秒切下一页（供抓帧断言）
        for p in 0..6 {
            heng_core::ui::ui_settings_show(p);
            std::thread::sleep(Duration::from_secs(2));
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    println!("退出");
    Ok(())
}

/// 验证 librime 翻页（PageDown/PageUp）是否保持选中位置不变
/// 单行锚定验证：连按 → 跨页移动高亮，横条列表不应滚动
fn cmd_bartest() -> Result<(), Box<dyn std::error::Error>> {
    use std::time::Duration;
    let engine = heng_core::global::engine()?;
    let session = engine.create_session()?;
    let rime_id = session.into_raw();
    let _ = engine.simulate_key_sequence(rime_id, "shi");
    heng_core::ui::ensure_started();
    let tmp = std::env::temp_dir();
    let dump = tmp.join("heng-bar.ppm");
    let snap = |stage: &str| {
        std::thread::sleep(Duration::from_millis(1200));
        let _ = std::fs::copy(&dump, tmp.join(format!("heng-{stage}.ppm")));
        println!("帧 {stage} 已捕获");
    };
    heng_core::ui::ui_sync(rime_id, 200, 500);
    snap("b1");
    for _ in 0..6 {
        let _ = engine.process_key(rime_id, 0xff54, 0); // Down（→ 经 binder 的等效键）
    }
    heng_core::ui::ui_sync(rime_id, 200, 500);
    snap("b2");
    Ok(())
}

fn cmd_pagetest() -> Result<(), Box<dyn std::error::Error>> {
    let engine = heng_core::global::engine()?;
    let session = engine.create_session()?;
    let rime_id = session.into_raw();
    let _ = engine.simulate_key_sequence(rime_id, "shi");
    for _ in 0..2 {
        let _ = engine.process_key(rime_id, 0xff54, 0); // Down 移高亮
    }
    let a = engine.get_context(rime_id)?;
    println!("初始:      page_no={} highlighted={}", a.page_no, a.highlighted);
    let _ = engine.process_key(rime_id, 0xff56, 0); // PageDown
    let b = engine.get_context(rime_id)?;
    println!("PageDown 后: page_no={} highlighted={}", b.page_no, b.highlighted);
    let _ = engine.process_key(rime_id, 0xff55, 0); // PageUp
    let c = engine.get_context(rime_id)?;
    println!("PageUp 后:  page_no={} highlighted={}", c.page_no, c.highlighted);
    if c.page_no == a.page_no && c.highlighted == a.highlighted {
        println!("结论: 翻页保序 ✓");
    } else {
        println!("结论: 翻页改变高亮 ✗");
    }
    Ok(())
}

/// 用户词库同步（docs/SYNC-PLAN.md）。账号录入走 CLI：设置窗是纯鼠标
/// 交互，没有键盘输入通路。
///
///   heng-cli sync                      同 sync status
///   heng-cli sync status               打印配置与状态
///   heng-cli sync login <url> <user> [password]
///   heng-cli sync now                  立即同步（唤醒定时器并等待结果）
///   heng-cli sync on | off             总开关
fn cmd_sync(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    use std::io::Write;
    use std::time::{Duration, Instant};

    use heng_core::sync::{self, SyncStatus};

    // 同步模块的共享状态由 engine_with 初始化（ensure_installation_id 等）
    heng_core::global::engine()?;

    fn print_status(st: &SyncStatus) {
        println!("installation_id : {}", st.installation_id);
        println!("服务器          : {}", if st.server_url.is_empty() { "（未配置）" } else { &st.server_url });
        println!("账号            : {}", if st.username.is_empty() { "（未配置）" } else { &st.username });
        println!("开关            : {}", if st.enabled { "开" } else { "关" });
        println!("状态            : {}", st.state);
        if let Some(t) = st.last_sync_at {
            // 不打本地时间：CLI 不引 chrono，直接给 Unix 秒
            println!("上次同步        : {}（下载 {} / 上传 {}）", t, st.last_downloaded, st.last_uploaded);
        }
        if let Some(e) = &st.last_error {
            println!("上次错误        : {e}");
        }
        if st.pending_merge {
            println!("待合并          : 有（存在活动会话时被推迟的快照，会话结束后自动补跑）");
        }
        if st.consecutive_failures > 0 {
            let wait = (st.next_attempt_at - sync::now_unix()).max(0);
            println!("连续失败        : {} 次，{} 秒后重试", st.consecutive_failures, wait);
        }
    }

    match args.first().map(String::as_str) {
        None | Some("status") => {
            print_status(&sync::status_snapshot());
            Ok(())
        }
        Some("login") => {
            let (Some(url), Some(user)) = (args.get(1), args.get(2)) else {
                return Err("用法: heng-cli sync login <服务器地址> <用户名> [密码]".into());
            };
            let password = match args.get(3) {
                Some(p) => p.clone(),
                None => {
                    print!("密码: ");
                    std::io::stdout().flush().ok();
                    let mut line = String::new();
                    if std::io::stdin().read_line(&mut line)? == 0 {
                        return Err("未读到密码".into());
                    }
                    line.trim().to_string()
                }
            };
            sync::configure(url, user, &password)?;
            println!("已登录并启用同步（{user} @ {url}）");
            Ok(())
        }
        Some("now") => {
            if !sync::request_sync_now() {
                return Err("同步未配置或已停用（先 heng-cli sync login …）".into());
            }
            println!("已触发，等待结果…");
            // 同步跑在定时器线程：轮询状态直到离开 running（上限 60 秒）
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                let st = sync::status_snapshot();
                if st.state != "running" && st.state != "idle" {
                    print_status(&st);
                    if st.state == "ok" {
                        return Ok(());
                    }
                    return Err(st.last_error.unwrap_or_else(|| format!("同步状态 {}", st.state)).into());
                }
                if Instant::now() >= deadline {
                    return Err("等待超时（同步仍在后台进行，用 heng-cli sync status 查看）".into());
                }
                std::thread::sleep(Duration::from_millis(250));
            }
        }
        Some("on") | Some("off") => {
            let on = args[0] == "on";
            sync::set_enabled(on)?;
            println!("同步已{}", if on { "启用" } else { "停用" });
            Ok(())
        }
        Some(other) => Err(format!(
            "未知 sync 子命令 {other:?}（status | login | now | on | off）"
        )
        .into()),
    }
}

fn cmd_abitest() -> Result<(), Box<dyn std::error::Error>> {
    use std::ffi::{CStr, CString};
    use std::os::raw::{c_char, c_int};

    use abi::*;

    unsafe fn cstr(p: *const c_char) -> String {
        CStr::from_ptr(p).to_string_lossy().into_owned()
    }

    let mut failures = 0usize;
    macro_rules! check {
        ($name:expr, $cond:expr) => {
            if $cond {
                println!("  PASS  {}", $name);
            } else {
                println!("  FAIL  {}", $name);
                failures += 1;
            }
        };
    }

    unsafe {
        // 0. v5：版本握手（任何会话操作之前）
        let mut hello = abi::HengHello {
            data_size: 0,
            abi_version: 0,
            min_abi_version: 0,
            reserved: [0; 2],
        };
        let rc = heng_hello(5, &mut hello);
        check!("heng_hello 填充成功", rc == 1);
        // 与 core/src/capi.rs 的 HENG_ABI_VERSION 对齐（当前 11）
        check!("hello.abi_version == 11", hello.abi_version == 11);
        check!("hello.data_size > 0", hello.data_size > 0);
        check!("min_abi_version <= abi_version", hello.min_abi_version <= hello.abi_version);

        // 1. 创建引擎
        let rc = heng_create(std::ptr::null(), std::ptr::null());
        check!("heng_create(NULL,NULL) == 0", rc == 0);

        // 1.5 v6：bootstrap 自愈——把持久化开关重置到确定状态，
        // 保证后续用例不依赖上一次运行留下的 heng_options.yaml
        {
            let boot = heng_start_session(std::ptr::null());
            check!("bootstrap 会话创建", boot != 0);
            let ascii = CString::new("ascii_mode").unwrap();
            let shape = CString::new("full_shape").unwrap();
            heng_set_option(boot, ascii.as_ptr(), 0);
            heng_set_option(boot, shape.as_ptr(), 0);
            heng_end_session(boot);
        }

        // 2. 版本与自省
        let ver = cstr(heng_version());
        println!("        version   = {ver}");
        check!("heng_version 非空", !ver.is_empty());
        let desc = cstr(heng_describe());
        check!("heng_describe 含 heng-core", desc.contains("heng-core"));

        // 3. 会话 + 模拟按键 + 取候选
        let session = heng_start_session(std::ptr::null());
        check!("heng_start_session != 0", session != 0);

        let seq = CString::new("nihao").unwrap();
        let handled = heng_simulate_key_sequence(session, seq.as_ptr());
        check!("simulate(\"nihao\") 已处理", handled == 1);

        let mut ctx = abi::HengContext::zeroed();
        let rc = heng_get_context(session, &mut ctx);
        check!("heng_get_context 成功", rc == 1);
        if rc == 1 {
            let preedit = if ctx.preedit.is_null() {
                String::new()
            } else {
                cstr(ctx.preedit)
            };
            println!("        preedit   = {preedit}");
            println!("        candidates= {}", ctx.candidate_count);
            check!("preedit == \"ni hao\"", preedit == "ni hao");
            check!("候选数 >= 1", ctx.candidate_count >= 1);
            if ctx.candidate_count >= 1 {
                let first = cstr(*ctx.candidates);
                println!("        首候选    = {first}");
                if !ctx.labels.is_null() {
                    let l = *ctx.labels;
                    if !l.is_null() {
                        println!("        首标签    = {}", cstr(l));
                    }
                }
            }
            heng_free_context(&mut ctx);
        }

        // 4. 选候选 + 取上屏（主流程，先于新 API 冒烟，避免状态污染）
        let selected = heng_select_candidate_on_current_page(session, 0);
        check!("select_candidate(0) 已选中", selected == 1);
        let mut out: *mut c_char = std::ptr::null_mut();
        let rc = heng_commit_text(session, &mut out);
        check!("heng_commit_text 成功", rc == 1);
        if !out.is_null() {
            let text = cstr(out);
            println!("        上屏      = {text}");
            check!("上屏文本非空", !text.is_empty());
            heng_free_string(out);
        } else {
            check!("上屏文本非空", false);
        }

        // 4.5 新 API 冒烟：重新输入后高亮 + 翻页 + 归属绑定 + 状态/选项，clear 收尾不留状态
        let seq = CString::new("nihao").unwrap();
        heng_simulate_key_sequence(session, seq.as_ptr());
        let hl = heng_highlight_candidate_on_current_page(session, 1);
        check!("highlight_candidate(1) 返回值合法", hl == 0 || hl == 1);
        let moved = heng_change_page(session, 0);
        check!("change_page(向后) 返回值合法", moved == 0 || moved == 1);
        let app = CString::new("abitest.exe").unwrap();
        let ascii_name = CString::new("ascii_mode").unwrap();
        let bound = heng_set_session_owner(session, app.as_ptr());
        check!("set_session_owner 绑定成功", bound == 0);

        // v3：状态快照
        let mut st = abi::HengStatus::zeroed();
        let rc = heng_get_status(session, &mut st);
        check!("heng_get_status 成功", rc == 1);
        if rc == 1 {
            let schema_id = if st.schema_id.is_null() {
                String::new()
            } else {
                cstr(st.schema_id)
            };
            println!("        schema_id = {schema_id}");
            check!("schema_id 非空", !schema_id.is_empty());
            heng_free_status(&mut st);
        }

        // v3：选项读写（用 ascii_mode 做往返，随后恢复）
        let set1 = heng_set_option(session, ascii_name.as_ptr(), 1);
        check!("set_option(ascii_mode,1) 成功", set1 == 1);
        let got = heng_get_option(session, ascii_name.as_ptr());
        check!("get_option(ascii_mode) == 1", got == 1);
        heng_set_option(session, ascii_name.as_ptr(), 0);
        let got2 = heng_get_option(session, ascii_name.as_ptr());
        check!("get_option 恢复为 0", got2 == 0);

        // v3：组合串高亮区间（nihao 全转换时 sel_start=0, sel_end>0）
        let mut ctx3 = abi::HengContext::zeroed();
        if heng_get_context(session, &mut ctx3) == 1 {
            println!(
                "        sel range = [{}, {})",
                ctx3.sel_start, ctx3.sel_end
            );
            check!("sel_end >= sel_start", ctx3.sel_end >= ctx3.sel_start);
            heng_free_context(&mut ctx3);
        }

        // v3：commit_composition（有组合串时应产生提交）
        let committed = heng_commit_composition(session);
        check!("commit_composition 已提交", committed == 1);
        let mut out2: *mut c_char = std::ptr::null_mut();
        if heng_commit_text(session, &mut out2) == 1 && !out2.is_null() {
            heng_free_string(out2);
        }
        heng_clear(session);

        // 5. 单键路径（XK_space=0x0020）：空串状态下按空格应上屏空格
        let space = heng_process_key(session, 0x0020, 0);
        check!("process_key(space) 返回值合法", space == 0 || space == 1);

        // 6. 清组合串
        let seq = CString::new("abc").unwrap();
        heng_simulate_key_sequence(session, seq.as_ptr());
        heng_clear(session);
        let mut ctx2 = abi::HengContext::zeroed();
        if heng_get_context(session, &mut ctx2) == 1 {
            let preedit = if ctx2.preedit.is_null() {
                String::new()
            } else {
                cstr(ctx2.preedit)
            };
            check!("clear 后 preedit 为空", preedit.is_empty());
            heng_free_context(&mut ctx2);
        }

        // 6.5 v5：热路径合并调用（逐键 nihao + 空格，单调用取回 commit + context）
        heng_clear(session);
        let mut all_handled = true;
        for k in [0x6e, 0x69, 0x68, 0x61, 0x6f] {
            // n i h a o
            let mut ctxk = abi::HengContext::zeroed();
            let mut cm: *mut c_char = std::ptr::null_mut();
            if heng_process_key_ex(session, k, 0, &mut cm, &mut ctxk) != 1 {
                all_handled = false;
                let ep = heng_last_error();
                eprintln!(
                    "        [debug] keysym {k:#x} 未处理：last_error = {}",
                    if ep.is_null() { "(null)".into() } else { cstr(ep) }
                );
            }
            if !cm.is_null() {
                heng_free_string(cm);
            }
            heng_free_context(&mut ctxk);
        }
        let mut cm: *mut c_char = std::ptr::null_mut();
        let mut ctxk = abi::HengContext::zeroed();
        let h = heng_process_key_ex(session, 0x0020, 0, &mut cm, &mut ctxk);
        check!("process_key_ex 逐键处理", all_handled && h == 1);
        if !cm.is_null() {
            let t = cstr(cm);
            println!("        ex 上屏    = {t}");
            check!("process_key_ex 单调用取回 commit", t == "你好");
            heng_free_string(cm);
        } else {
            check!("process_key_ex 单调用取回 commit", false);
        }
        heng_free_context(&mut ctxk);
        heng_clear(session);

        // 6.6 v6：行为统一层——传播策略、跨重启持久化、app_options
        {
            let ascii = CString::new("ascii_mode").unwrap();
            let shape = CString::new("full_shape").unwrap();

            // 传播策略：global 下 set_option 广播到其它会话
            check!("set_propagation_policy(global)", heng_set_propagation_policy(2) == 0);
            check!("get_propagation_policy 回读", heng_get_propagation_policy() == 2);
            let s2 = heng_start_session(std::ptr::null());
            check!("传播用例会话 s2 创建", s2 != 0);
            heng_set_option(session, ascii.as_ptr(), 1);
            check!("global 传播：s2 跟随 ascii=1", heng_get_option(s2, ascii.as_ptr()) == 1);

            // 跨重启持久化：新建会话继承最近一次 set_option 的值
            let s3 = heng_start_session(std::ptr::null());
            check!("持久化用例会话 s3 创建", s3 != 0);
            check!("持久化：s3 继承 ascii=1", heng_get_option(s3, ascii.as_ptr()) == 1);

            // app_options：绑定归属应用时应用初始选项，且不跨会话传播
            let app = CString::new("abitest.exe").unwrap();
            heng_set_session_owner(s3, app.as_ptr());
            check!("app_options：s3 full_shape=1", heng_get_option(s3, shape.as_ptr()) == 1);
            check!("app_options 不传播：s2 full_shape=0", heng_get_option(s2, shape.as_ptr()) == 0);

            // 收尾：策略复位 + 状态还原，不留脏持久化
            check!("set_propagation_policy(per_session)", heng_set_propagation_policy(0) == 0);
            heng_set_option(session, ascii.as_ptr(), 0);
            heng_set_option(session, shape.as_ptr(), 0);
            heng_end_session(s2);
            heng_end_session(s3);
        }

        // 7. 关会话 + 错误路径
        heng_end_session(session);
        let ghost = heng_simulate_key_sequence(session, seq.as_ptr());
        check!("已关会话操作返回 FALSE", ghost == 0);
        let err = heng_last_error();
        check!("heng_last_error 非空", !err.is_null());

        // 7.5 v4：config API（weasel.yaml 样式通道，shared_data_dir 须含 weasel.yaml）
        let weasel_id = CString::new("weasel").unwrap();
        let key_scheme = CString::new("style/color_scheme").unwrap();
        let cfg = heng_config_open(weasel_id.as_ptr());
        check!("config_open(weasel) 非空", !cfg.is_null());
        if !cfg.is_null() {
            let mut buf = [0u8; 256];
            let n = heng_config_get_string(cfg, key_scheme.as_ptr(),
                                           buf.as_mut_ptr() as *mut c_char, 256);
            let scheme = if n > 0 && (n as usize) < 256 {
                String::from_utf8_lossy(&buf[..n as usize]).into_owned()
            } else {
                String::new()
            };
            println!("        color_scheme = {scheme}");
            check!("style/color_scheme 命中", !scheme.is_empty());

            // 缓冲不足语义：len+1 > buf_len 时返回所需长度且不写入
            let mut tiny = [0u8; 4];
            let need = heng_config_get_string(cfg, key_scheme.as_ptr(),
                                              tiny.as_mut_ptr() as *mut c_char, 4);
            check!("缓冲不足返回所需长度", need as usize == scheme.len() + 1);

            let key_font = CString::new("style/font_point").unwrap();
            let mut font_point: c_int = 0;
            let hit = heng_config_get_int(cfg, key_font.as_ptr(), &mut font_point);
            check!("style/font_point 命中", hit == 1 && font_point > 0);
            println!("        font_point = {font_point}");

            let key_inline = CString::new("style/inline_preedit").unwrap();
            let mut inline_val: c_int = -1;
            let hit = heng_config_get_bool(cfg, key_inline.as_ptr(), &mut inline_val);
            check!("style/inline_preedit 命中", hit == 1 && (inline_val == 0 || inline_val == 1));

            // 遍历 preset_color_schemes（雾凇 weasel.yaml 38+ 方案）
            let key_schemes = CString::new("preset_color_schemes").unwrap();
            let mut iter = abi::HengConfigIterator {
                list: std::ptr::null_mut(),
                map: std::ptr::null_mut(),
                index: 0,
                key: std::ptr::null(),
                path: std::ptr::null(),
                reserved: [0; 4],
            };
            let mut scheme_count = 0usize;
            if heng_config_begin_map(cfg, key_schemes.as_ptr(), &mut iter) == 1 {
                loop {
                    if heng_config_next(&mut iter) != 1 {
                        break;
                    }
                    scheme_count += 1;
                }
                heng_config_end(&mut iter);
            }
            println!("        配色方案数 = {scheme_count}");
            check!("preset_color_schemes >= 30", scheme_count >= 30);
            heng_config_close(cfg);
        }

        // 不存在的配置：librime ConfigLoader 返回空 config（非 NULL），读任何键都未命中
        let nope = CString::new("no_such_config_xyz").unwrap();
        let cfg2 = heng_config_open(nope.as_ptr());
        if !cfg2.is_null() {
            let mut buf = [0u8; 64];
            let n = heng_config_get_string(cfg2, key_scheme.as_ptr(),
                                           buf.as_mut_ptr() as *mut c_char, 64);
            check!("不存在 config 读键未命中", n == 0);
            heng_config_close(cfg2);
        } else {
            check!("不存在 config 读键未命中", true);
        }

        // 8. 销毁
        heng_destroy();
        println!("        heng_destroy 完成");
    }

    if failures == 0 {
        println!("abitest 全部通过");
        Ok(())
    } else {
        Err(format!("{failures} 项失败").into())
    }
}

#[cfg(not(feature = "librime"))]
fn cmd_compare() -> Result<(), Box<dyn std::error::Error>> {
    Err("compare 需要同时启用 librime feature（请不要加 --no-default-features）".into())
}

#[cfg(feature = "librime")]
fn cmd_compare() -> Result<(), Box<dyn std::error::Error>> {
    use heng_core::EngineBackend;

    let base = runtime_dir();
    let shared = base.join("rime-shared");
    let root = std::env::temp_dir().join(format!("heng_compare_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let rime_user = root.join("rime-user");
    let native_user = root.join("native-user");
    std::fs::create_dir_all(&rime_user)?;
    std::fs::create_dir_all(native_user.join("build"))?;
    // 复用现成 .hdict（若存在）跳过 1s 编译
    let cached_hdict = base.join("rime-user/build/rime_ice.hdict");
    if cached_hdict.is_file() {
        let _ = std::fs::copy(&cached_hdict, native_user.join("build/rime_ice.hdict"));
    }

    let rime = Engine::new_with_backend(
        EngineConfig {
            shared_data_dir: Some(shared.clone()),
            user_data_dir: rime_user,
            min_log_level: 2,
        },
        EngineBackend::Rime,
    )?;
    let native = Engine::new_with_backend(
        EngineConfig {
            shared_data_dir: Some(shared),
            user_data_dir: native_user,
            min_log_level: 2,
        },
        EngineBackend::Native,
    )?;

    // (分类, 方案, 键盘序列)
    let cases: &[(&str, &str, &str)] = &[
        // 1. 常用词与成语 (30)
        ("常用词", "rime_ice", "nihao"),
        ("常用词", "rime_ice", "zhongguo"),
        ("常用词", "rime_ice", "shurufa"),
        ("常用词", "rime_ice", "chengxuyuan"),
        ("常用词", "rime_ice", "rengongzhineng"),
        ("常用词", "rime_ice", "kexuejishu"),
        ("常用词", "rime_ice", "hulianwang"),
        ("常用词", "rime_ice", "shujuku"),
        ("常用词", "rime_ice", "caozuoxitong"),
        ("常用词", "rime_ice", "shejimoshi"),
        ("常用词", "rime_ice", "yifanchuangye"),
        ("常用词", "rime_ice", "xinxingxiangrong"),
        ("常用词", "rime_ice", "bujiqishu"),
        ("常用词", "rime_ice", "shishiquishi"),
        ("常用词", "rime_ice", "yixinyiyi"),
        ("常用词", "rime_ice", "shiquanshimei"),
        ("常用词", "rime_ice", "momingqimiao"),
        ("常用词", "rime_ice", "buchiyuxia"),
        ("常用词", "rime_ice", "fengheqili"),
        ("常用词", "rime_ice", "yishunshunli"),
        ("常用词", "rime_ice", "beijing"),
        ("常用词", "rime_ice", "shanghai"),
        ("常用词", "rime_ice", "shenzhen"),
        ("常用词", "rime_ice", "hangzhou"),
        ("常用词", "rime_ice", "gongzuo"),
        ("常用词", "rime_ice", "xuexi"),
        ("常用词", "rime_ice", "pengyou"),
        ("常用词", "rime_ice", "shenghuo"),
        ("常用词", "rime_ice", "jiating"),
        ("常用词", "rime_ice", "jiejue"),
        // 2. 日常与技术整句 (35)
        ("整句", "rime_ice", "jintiantianqizhenhao"),
        ("整句", "rime_ice", "woshizhongguoren"),
        ("整句", "rime_ice", "zhegeshurufazhenhaoyong"),
        ("整句", "rime_ice", "woxianzaizaiyongshurufa"),
        ("整句", "rime_ice", "nimenzaijiaganshenme"),
        ("整句", "rime_ice", "mingtianwanshangyiqichifan"),
        ("整句", "rime_ice", "qingbangwojianchayixiazhegewenti"),
        ("整句", "rime_ice", "zhegedaimaweishimebaocuole"),
        ("整句", "rime_ice", "womenxuyaoyouhuayixiaxingneng"),
        ("整句", "rime_ice", "ruguoyoushenmewentisuishilianxiwo"),
        ("整句", "rime_ice", "dajiahaowoshixinxiaobai"),
        ("整句", "rime_ice", "xianzaiyijingwanshangjiudianle"),
        ("整句", "rime_ice", "zhoumoxiangqugongyuanzouzou"),
        ("整句", "rime_ice", "zhegedianyingfeichanghaokan"),
        ("整句", "rime_ice", "woxihuanyongrustxiedaima"),
        ("整句", "rime_ice", "zhegegongnengyijingkaifawanchengle"),
        ("整句", "rime_ice", "qingshaodengyixiamashangjiuhao"),
        ("整句", "rime_ice", "zuijinyoumeiyoushenmexindejishu"),
        ("整句", "rime_ice", "nishishenmeshihouhuilaide"),
        ("整句", "rime_ice", "womeiyoukandaonifandexiaoxi"),
        ("整句", "rime_ice", "xiexienidebangzhu"),
        ("整句", "rime_ice", "duibuqiwolaiwanle"),
        ("整句", "rime_ice", "meiguanxixiaciyaozhuyi"),
        ("整句", "rime_ice", "tashuomingtianbuyongshangban"),
        ("整句", "rime_ice", "womendouhenxihuanzhegechanpin"),
        ("整句", "rime_ice", "xianzaidesudukuaiyiduole"),
        ("整句", "rime_ice", "neicunzhanyongjiangdilebushao"),
        ("整句", "rime_ice", "bushushijiancongshijimiaosuoduan"),
        ("整句", "rime_ice", "danyuangceshiquanbutongguole"),
        ("整句", "rime_ice", "qingzaibendihuanjingchongxinyanzheng"),
        ("整句", "rime_ice", "zhichiquanpinheshuangpinfangan"),
        ("整句", "rime_ice", "keyizidongtongbuyonghuciku"),
        ("整句", "rime_ice", "buyongchongqijiukeyiqiehuan"),
        ("整句", "rime_ice", "woshishuozenmeganjueyoudianman"),
        ("整句", "rime_ice", "kanyixiahouxuyaozuoshenme"),
        // 3. 切分歧义词 (15)
        ("歧义切分", "rime_ice", "xian"),
        ("歧义切分", "rime_ice", "fangan"),
        ("歧义切分", "rime_ice", "jianan"),
        ("歧义切分", "rime_ice", "changan"),
        ("歧义切分", "rime_ice", "nver"),
        ("歧义切分", "rime_ice", "qie"),
        ("歧义切分", "rime_ice", "bingan"),
        ("歧义切分", "rime_ice", "tiane"),
        ("歧义切分", "rime_ice", "jiang"),
        ("歧义切分", "rime_ice", "shian"),
        ("歧义切分", "rime_ice", "fanganguanli"),
        ("歧义切分", "rime_ice", "xianshi"),
        ("歧义切分", "rime_ice", "xinan"),
        ("歧义切分", "rime_ice", "pingan"),
        ("歧义切分", "rime_ice", "yinan"),
        // 4. 简拼与半拼 (10)
        ("简拼半拼", "rime_ice", "zgr"),
        ("简拼半拼", "rime_ice", "nh"),
        ("简拼半拼", "rime_ice", "srf"),
        ("简拼半拼", "rime_ice", "woshizgr"),
        ("简拼半拼", "rime_ice", "jintiantianqizhenh"),
        ("简拼半拼", "rime_ice", "woshizhongg"),
        ("简拼半拼", "rime_ice", "bjd"),
        ("简拼半拼", "rime_ice", "gjj"),
        ("简拼半拼", "rime_ice", "rmb"),
        ("简拼半拼", "rime_ice", "cxy"),
        // 5. 模糊音 (8)
        ("模糊音", "rime_ice", "zongguo"),
        ("模糊音", "rime_ice", "sijian"),
        ("模糊音", "rime_ice", "cenggong"),
        ("模糊音", "rime_ice", "shenghu"),
        ("模糊音", "rime_ice", "lanhai"),
        ("模糊音", "rime_ice", "niunai"),
        ("模糊音", "rime_ice", "fanzhan"),
        ("模糊音", "rime_ice", "jintian"),
        // 6. 中英混输、农历、拆字与特殊 (17)
        ("中英特殊", "rime_ice", "hello"),
        ("中英特殊", "rime_ice", "python"),
        ("中英特殊", "rime_ice", "github"),
        ("中英特殊", "rime_ice", "ok"),
        ("中英特殊", "rime_ice", "man"),
        ("中英特殊", "rime_ice", "bus"),
        ("中英特殊", "rime_ice", "what"),
        ("中英特殊", "rime_ice", "txu"),
        ("中英特殊", "rime_ice", "bzhan"),
        ("中英特殊", "rime_ice", "upzhu"),
        ("中英特殊", "rime_ice", "R123.45"),
        ("中英特殊", "rime_ice", "U4e2d"),
        ("中英特殊", "rime_ice", "N20240210"),
        ("中英特殊", "rime_ice", "N20250725"),
        ("中英特殊", "rime_ice", "N20260217"),
        ("中英特殊", "rime_ice", "uUmumumu"),
        ("中英特殊", "rime_ice", "uUkoukoukou"),
        // 7. 小鹤双拼 (10)
        ("小鹤双拼", "double_pinyin_flypy", "nihc"),
        ("小鹤双拼", "double_pinyin_flypy", "vsgo"),
        ("小鹤双拼", "double_pinyin_flypy", "woui"),
        ("小鹤双拼", "double_pinyin_flypy", "jbtm"),
        ("小鹤双拼", "double_pinyin_flypy", "uuru"),
        ("小鹤双拼", "double_pinyin_flypy", "jbtmtqvfhc"),
        ("小鹤双拼", "double_pinyin_flypy", "wouivsgorf"),
        ("小鹤双拼", "double_pinyin_flypy", "ifxuyr"),
        ("小鹤双拼", "double_pinyin_flypy", "rfgsibng"),
        ("小鹤双拼", "double_pinyin_flypy", "uuju"),
    ];

    let r_sess = rime.create_session()?;
    let n_sess = native.create_session()?;

    // 预热
    r_sess.simulate("nihao");
    r_sess.clear();
    n_sess.simulate("nihao");
    n_sess.clear();

    let mut cur_schema = "rime_ice";
    let mut total = 0usize;
    let mut top1_same = 0usize;
    let mut top5_hit = 0usize;
    let mut rime_us = 0.0f64;
    let mut native_us = 0.0f64;
    let mut cat_stats: std::collections::BTreeMap<&str, (usize, usize, usize)> =
        std::collections::BTreeMap::new();
    let mut diffs: Vec<(&str, &str, String, String, Vec<String>)> = Vec::new();

    for &(cat, schema, seq) in cases {
        if schema != cur_schema {
            let _ = rime.select_schema(r_sess.rime_id(), schema);
            let _ = native.select_schema(n_sess.rime_id(), schema);
            cur_schema = schema;
        }
        r_sess.clear();
        let t0 = Instant::now();
        r_sess.simulate(seq);
        let r_ctx = r_sess.context().unwrap_or_default();
        rime_us += t0.elapsed().as_nanos() as f64 / 1000.0;

        n_sess.clear();
        let t1 = Instant::now();
        n_sess.simulate(seq);
        let n_ctx = n_sess.context().unwrap_or_default();
        native_us += t1.elapsed().as_nanos() as f64 / 1000.0;

        let r1 = r_ctx
            .candidates
            .first()
            .map(|c| c.text.clone())
            .unwrap_or_default();
        let n1 = n_ctx
            .candidates
            .first()
            .map(|c| c.text.clone())
            .unwrap_or_default();
        let n_top5: Vec<String> = n_ctx
            .candidates
            .iter()
            .take(5)
            .map(|c| c.text.clone())
            .collect();
        let r_top5: Vec<String> = r_ctx
            .candidates
            .iter()
            .take(5)
            .map(|c| c.text.clone())
            .collect();

        total += 1;
        let same1 = r1 == n1;
        let hit5 = same1 || n_top5.contains(&r1) || r_top5.contains(&n1);
        if same1 {
            top1_same += 1;
        }
        if hit5 {
            top5_hit += 1;
        }
        let e = cat_stats.entry(cat).or_insert((0, 0, 0));
        e.0 += 1;
        if same1 {
            e.1 += 1;
        }
        if hit5 {
            e.2 += 1;
        }
        if !same1 {
            diffs.push((cat, seq, r1, n1, n_top5));
        }
    }

    println!("=== librime vs heng-engine (Native) 选词与延迟对比（共 {total} 例） ===");
    println!(
        "总计 Top-1 一致: {top1_same}/{total} ({:.1}%), Top-5 覆盖: {top5_hit}/{total} ({:.1}%)",
        top1_same as f64 * 100.0 / total as f64,
        top5_hit as f64 * 100.0 / total as f64
    );
    println!(
        "平均耗时: librime = {:.1} µs/例, Native = {:.1} µs/例 (加速 {:.2}×)",
        rime_us / total as f64,
        native_us / total as f64,
        rime_us / native_us.max(1.0)
    );
    println!("\n按分类统计:");
    for (cat, (n, s1, h5)) in &cat_stats {
        println!(
            "  {cat:<10} Top-1={s1:>2}/{n:<2} ({:5.1}%)   Top-5={h5:>2}/{n:<2} ({:5.1}%)",
            *s1 as f64 * 100.0 / *n as f64,
            *h5 as f64 * 100.0 / *n as f64
        );
    }
    if !diffs.is_empty() {
        println!("\nTop-1 差异明细 ({} 条):", diffs.len());
        for (cat, seq, r1, n1, n5) in diffs {
            println!("  [{cat}] {seq:<28} rime={r1:<14} native={n1:<14} native5={n5:?}");
        }
    }

    drop(r_sess);
    drop(n_sess);
    rime.finalize();
    native.finalize();
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    // 支持全局前缀选项 `--native` / `--rime` 动态切换引擎后端
    while let Some(first) = args.first() {
        match first.as_str() {
            "--native" => {
                std::env::set_var("HENG_ENGINE", "native");
                args.remove(0);
            }
            "--rime" => {
                std::env::set_var("HENG_ENGINE", "rime");
                args.remove(0);
            }
            _ => break,
        }
    }
    if args.is_empty() {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    }

    // serve / abitest / uitest / settings / sync / compare 走独立生命周期，不能用 make_engine 重复初始化 librime
    if args[0] == "serve"
        || args[0] == "abitest"
        || args[0] == "uitest"
        || args[0] == "pagetest"
        || args[0] == "bartest"
        || args[0] == "settings"
        || args[0] == "tools"
        || args[0] == "dict-import"
        || args[0] == "sync"
        || args[0] == "compare"
    {
        let result: Result<(), Box<dyn std::error::Error>> = match args[0].as_str() {
            "serve" => {
                let port: u16 = args
                    .get(1)
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(DEFAULT_PORT);
                cmd_serve(port)
            }
            "uitest" => cmd_uitest(args.get(1)),
            "pagetest" => cmd_pagetest(),
            "bartest" => cmd_bartest(),
            "settings" => cmd_settings(args.get(1)),
            "tools" => cmd_tools(args.get(1)),
            "dict-import" => cmd_dict_import(&args[1..]),
            "sync" => cmd_sync(&args[1..]),
            "compare" => cmd_compare(),
            _ => cmd_abitest(),
        };
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("错误: {e}");
                ExitCode::FAILURE
            }
        };
    }

    let engine = match make_engine() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("引擎初始化失败: {e}");
            return ExitCode::FAILURE;
        }
    };

    let result: Result<(), Box<dyn std::error::Error>> = match args[0].as_str() {
        "version" => {
            cmd_version(&engine);
            Ok(())
        }
        "cand" => match args.get(1) {
            Some(seq) => cmd_cand(&engine, seq),
            None => Err("cand 需要按键序列参数，如 heng-cli cand nihao".into()),
        },
        "commit" => match args.get(1) {
            Some(seq) => cmd_commit(&engine, seq),
            None => Err("commit 需要按键序列参数，如 heng-cli commit nihao".into()),
        },
        "dict-list" => cmd_dict_list(&engine, args.get(1)),
        "bench" => {
            let seq = args.get(1).map(String::as_str).unwrap_or("nihao");
            let n: usize = args
                .get(2)
                .and_then(|s| s.parse().ok())
                .unwrap_or(1000);
            cmd_bench(&engine, seq, n)
        }
        other => Err(format!("未知命令 {other:?}\n{USAGE}").into()),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("错误: {e}");
            ExitCode::FAILURE
        }
    }
}
