//! 设置命令分发：窗口 IPC 与本地 HTTP 共用同一份。
//!
//! 这里只有纯逻辑（读写配置补丁、词库包、运行时命令文件），不依赖 GUI，
//! 所以输入法进程（core）也能直接调用。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{json, Value};

use heng_dict::dict_pack;

use crate::config;
use crate::config::Config;

/// 纯逻辑版：HTTP 接口与窗口 IPC 共用。proxy 为 None 表示没有 UI 事件循环
/// （浏览器模式），需要往页面推消息的命令会返回错误。
pub fn ipc_reply(
    body: &str,
    user: &Path,
    shared: Option<&Path>,
) -> (u64, Value) {
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return (0, json!({ "ok": false, "error": "bad json" }));
    };
    let id = v.get("id").and_then(|x| x.as_u64()).unwrap_or(0);
    let cmd = v.get("cmd").and_then(|x| x.as_str()).unwrap_or("");
    let args = v.get("args").cloned().unwrap_or(Value::Null);
    let payload = match dispatch(cmd, &args, user, shared) {
        Ok(data) => json!({ "ok": true, "data": data }),
        Err(e) => json!({ "ok": false, "error": e }),
    };
    (id, payload)
}

/// 登录态巡检最短间隔：前端每秒轮询都会来问一次，节流到 15 秒一次。
/// 被管理端断开的设备因此最迟十几秒就能在界面上变成未登录。
const LOGIN_CHECK_MS: u64 = 15_000;

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 设置改动后把本机配置备份到账号（异步；没登录时什么也不做）。
/// 连续改动由 profile 内部的序号合并，只让最后一次真正上传。
fn backup(user: &Path) {
    crate::profile::spawn_save(user);
}

pub fn dispatch(
    cmd: &str,
    args: &Value,
    user: &Path,
    shared: Option<&Path>,
) -> Result<Value, String> {
    let cfg = Config::new(user, shared);
    let pay = match cmd {
        "state.load" => Ok(state_json(user, shared, &cfg)),
        // 轻量轮询：只读 state.json + 登录结果，不扫词库、不解析 yaml
        "state.poll" => Ok(poll_json(user)),
        "shell.setOpenMode" => {
            let mode = args.get("mode").and_then(|x| x.as_str()).unwrap_or("window");
            write_open_mode(user, mode)?;
            backup(user);
            Ok(json!({ "mode": mode }))
        }
        "dict.toggle" => {
            let name = args.get("name").and_then(|x| x.as_str()).unwrap_or("");
            let on = args.get("on").and_then(|x| x.as_bool()).unwrap_or(false);
            match dict_pack::set_enabled(user, shared, name, on) {
                Ok(changed) => {
                    if changed {
                        touch_reload(user);
                    }
                    Ok(json!({ "changed": changed }))
                }
                Err(e) => Err(e),
            }
        }
        // 改名：词库文件名就是包名，改完要同步 rime_ice 的 import_tables
        "dict.rename" => {
            let from = args.get("from").and_then(|x| x.as_str()).unwrap_or("").trim();
            let to = args.get("to").and_then(|x| x.as_str()).unwrap_or("").trim();
            if from.is_empty() || to.is_empty() {
                return Err("名字不能为空".into());
            }
            if to.contains('/') || to.contains('\\') || to.contains(':') {
                return Err("名字里不能有路径分隔符".into());
            }
            let src = dict_pack::packs_dir(user).join(format!("{from}.dict.yaml"));
            let dst = dict_pack::packs_dir(user).join(format!("{to}.dict.yaml"));
            if !src.exists() {
                return Err(format!("找不到词库：{from}"));
            }
            if dst.exists() {
                return Err(format!("已存在同名词库：{to}"));
            }
            let was_on = dict_pack::list(user, shared)
                .into_iter()
                .find(|p| p.name == from)
                .map(|p| p.enabled)
                .unwrap_or(false);
            if was_on {
                let _ = dict_pack::set_enabled(user, shared, from, false);
            }
            std::fs::rename(&src, &dst).map_err(|e| format!("改名失败: {e}"))?;
            if was_on {
                dict_pack::set_enabled(user, shared, to, true)?;
            }
            rename_in_manifest(user, from, to);
            touch_reload(user);
            Ok(json!({ "name": to }))
        }
        "dict.remove" => {
            let name = args.get("name").and_then(|x| x.as_str()).unwrap_or("");
            match dict_pack::remove_pack(user, shared, name) {
                Ok(_) => {
                    touch_reload(user);
                    Ok(json!({}))
                }
                Err(e) => Err(e),
            }
        }
        // 导入词库：页面用 <input type=file> 选文件，base64 上传到这里。
        // 窗口和浏览器两种模式走同一条路，不再依赖系统文件对话框。
        "dict.upload" => {
            let name = args.get("name").and_then(|x| x.as_str()).unwrap_or("import.scel");
            let data = args.get("data").and_then(|x| x.as_str()).unwrap_or("");
            if data.is_empty() {
                return Err("没有收到文件内容".into());
            }
            let ext = std::path::Path::new(name)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if ext != "scel" && ext != "qcel" {
                return Err("只支持 .scel / .qcel 词库".into());
            }
            use base64::Engine as _;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(data)
                .map_err(|e| format!("文件解码失败: {e}"))?;
            if bytes.len() > 64 * 1024 * 1024 {
                return Err("文件太大（上限 64MB）".into());
            }
            // 临时文件必须用原始文件名：包名取自 file_stem，之前用
            // upload-<pid>.scel 导致词库列表里全是这种名字
            let safe = sanitize_upload_name(name, &ext);
            let dir = user.join(".heng/upload");
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let tmp = dir.join(format!("{}-{}", std::process::id(), safe));
            std::fs::write(&tmp, &bytes).map_err(|e| format!("写临时文件失败: {e}"))?;
            let payload = do_import(user, shared, &[tmp.clone()]);
            let _ = std::fs::remove_file(&tmp);
            if payload.get("ok").and_then(|x| x.as_bool()) == Some(true) {
                Ok(payload.get("data").cloned().unwrap_or(Value::Null))
            } else {
                Err(payload
                    .get("error")
                    .and_then(|x| x.as_str())
                    .unwrap_or("导入失败")
                    .to_string())
            }
        }
        "schema.default" => {
            let id = args.get("id").and_then(|x| x.as_str()).unwrap_or("");
            let mut ids: Vec<String> = cfg.schemas().into_iter().map(|s| s.id).collect();
            ids.retain(|x| x != id);
            if !id.is_empty() {
                ids.insert(0, id.to_string());
            }
            cfg.set_schema_order(&ids)?;
            touch_reload(user);
            backup(user);
            Ok(json!({}))
        }
        "appearance.inline" => {
            let on = args.get("on").and_then(|x| x.as_bool()).unwrap_or(true);
            cfg.set_inline(on)?;
            cfg.push_cmd("theme")?;
            backup(user);
            Ok(json!({}))
        }
        "appearance.horizontal" => {
            let on = args.get("on").and_then(|x| x.as_bool()).unwrap_or(true);
            cfg.set_horizontal(on)?;
            cfg.push_cmd("theme")?;
            backup(user);
            Ok(json!({}))
        }
        "appearance.pageSize" => {
            let raw = args.get("n").and_then(|x| x.as_i64()).unwrap_or(0);
            let n = if raw <= 0 { 0 } else { raw.clamp(3, 9) };
            cfg.set_page_size(n)?;
            cfg.push_cmd(&format!("page_size {n}"))?;
            backup(user);
            Ok(json!({}))
        }
        "appearance.followSystem" => {
            let on = args.get("on").and_then(|x| x.as_bool()).unwrap_or(false);
            cfg.set_follow_system(on)?;
            cfg.push_cmd("theme")?;
            backup(user);
            Ok(json!({}))
        }
        "appearance.preset" => {
            let id = args.get("id").and_then(|x| x.as_str()).unwrap_or("");
            cfg.apply_preset(id)?;
            cfg.push_cmd("theme")?;
            backup(user);
            Ok(json!({ "appearance": cfg.appearance() }))
        }
        // ---- 自定义短语（custom_phrase.txt） ----
        "phrase.list" => Ok(json!({ "phrases": cfg.list_phrases() })),
        "phrase.save" => {
            let id = args.get("id").and_then(|x| x.as_u64()).map(|n| n as usize);
            let text = args.get("text").and_then(|x| x.as_str()).unwrap_or("");
            let code = args.get("code").and_then(|x| x.as_str()).unwrap_or("");
            let weight = args.get("weight").and_then(|x| x.as_u64()).unwrap_or(100) as u32;
            let phrases = cfg.save_phrase(id, text, code, weight)?;
            let _ = cfg.push_cmd("phrases");
            backup(user);
            Ok(json!({ "phrases": phrases }))
        }
        "phrase.delete" => {
            let id = args
                .get("id")
                .and_then(|x| x.as_u64())
                .ok_or_else(|| "缺少短语 id".to_string())? as usize;
            let phrases = cfg.delete_phrase(id)?;
            let _ = cfg.push_cmd("phrases");
            backup(user);
            Ok(json!({ "phrases": phrases }))
        }
        // ---- 模糊音（8 组即时生效） ----
        "fuzzy.set" => {
            if let Some(all) = args.get("all").and_then(|x| x.as_object()) {
                for &(short, full, _) in config::FUZZY_KEYS {
                    if let Some(on) = all.get(short).and_then(|x| x.as_bool()) {
                        cfg.push_cmd(&format!("option {full} {}", if on { 1 } else { 0 }))?;
                    }
                }
            } else {
                let key = args.get("key").and_then(|x| x.as_str()).unwrap_or("");
                let (_, full, _) = config::FUZZY_KEYS
                    .iter()
                    .find(|(short, _, _)| *short == key)
                    .ok_or_else(|| format!("未知模糊音项：{key}"))?;
                let on = args.get("on").and_then(|x| x.as_bool()).unwrap_or(false);
                cfg.push_cmd(&format!("option {full} {}", if on { 1 } else { 0 }))?;
            }
            Ok(json!({}))
        }
        "appearance.font" => {
            let n = args.get("n").and_then(|x| x.as_i64()).unwrap_or(16).clamp(14, 20);
            cfg.set_font(n)?;
            cfg.push_cmd("theme")?;
            backup(user);
            Ok(json!({}))
        }
        "appearance.weight" => {
            let which = args.get("which").and_then(|x| x.as_str()).unwrap_or("text");
            let value = args.get("value").and_then(|x| x.as_i64()).unwrap_or(400);
            cfg.set_weight(which, value)?;
            cfg.push_cmd("theme")?;
            backup(user);
            Ok(json!({}))
        }
        "appearance.color" => {
            let key = args.get("key").and_then(|x| x.as_str()).unwrap_or("");
            let hex = args.get("hex").and_then(|x| x.as_str()).unwrap_or("");
            // 四项都允许「不填充」（与 core 的 COLOR_ALLOW_TRANSPARENT 一致）
            let transparent_ok = hex == "transparent";
            if !config::COLOR_KEYS.contains(&key) || !(hex.starts_with('#') || transparent_ok) {
                return Err(format!("非法颜色项：{key} {hex}"));
            }
            cfg.set_color(key, hex)?;
            cfg.push_cmd("theme")?;
            backup(user);
            Ok(json!({}))
        }
        "keys.set" => {
            let g = |k: &str| args.get(k).and_then(|x| x.as_u64()).unwrap_or(0) as usize;
            cfg.set_keys(g("simp"), g("punct"), g("full"))?;
            touch_reload(user);
            backup(user);
            Ok(json!({}))
        }
        "punct.set" => {
            let on = args.get("on").and_then(|x| x.as_bool()).unwrap_or(false);
            cfg.push_cmd(&format!("option ascii_punct {}", if on { 1 } else { 0 }))?;
            Ok(json!({}))
        }
        // 斗图搜索 API Key：不入配置文件（避免被同步/提交），单独存
        // <user>/.heng/memecub.key，core 的 meme::api_key 直接读它。
        "meme.key.get" => {
            let p = user.join(".heng/memecub.key");
            let key = std::fs::read_to_string(p).unwrap_or_default();
            Ok(json!({ "key": key.trim() }))
        }
        "meme.key.set" => {
            let key = args
                .get("key")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let dir = user.join(".heng");
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let p = dir.join("memecub.key");
            if key.is_empty() {
                let _ = std::fs::remove_file(&p);
            } else {
                std::fs::write(&p, &key).map_err(|e| e.to_string())?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
                }
            }
            Ok(json!({}))
        }
        // 候选行为开关：core 的功能位（heng/ 前缀），走同一条 option 命令，
        // core 只记录不灌 librime，下一键起生效
        "feature.set" => {
            let key = match args.get("key").and_then(|x| x.as_str()).unwrap_or("") {
                "english_priority" => "heng/english_priority",
                "emoji_candidates" => "heng/emoji_candidates",
                "typo_correction" => "heng/typo_correction",
                _ => return Err("未知开关".into()),
            };
            let on = args.get("on").and_then(|x| x.as_bool()).unwrap_or(false);
            cfg.push_cmd(&format!("option {key} {}", if on { 1 } else { 0 }))?;
            Ok(json!({}))
        }
        "service" => {
            let action = args.get("action").and_then(|x| x.as_str()).unwrap_or("");
            match action {
                "open-user" => open_dir(user),
                "backup" => {
                    let _ = cfg.push_cmd("service backup");
                }
                "" => {}
                other => cfg.push_cmd(&format!("service {other}"))?,
            }
            Ok(json!({}))
        }
        "sync" => {
            let action = args.get("action").and_then(|x| x.as_str()).unwrap_or("");
            if !action.is_empty() {
                cfg.push_cmd(&format!("sync {action}"))?;
            }
            Ok(json!({}))
        }
        // 登录态巡检：让输入法进程发一次设备注册（不碰 librime），令牌被作废
        // 或设备被管理端断开时它会清令牌、把状态写成 revoked，下一秒轮询即变。
        "sync.check" => {
            static LAST: AtomicU64 = AtomicU64::new(0);
            let now = unix_ms();
            let last = LAST.load(Ordering::Relaxed);
            if now.saturating_sub(last) >= LOGIN_CHECK_MS
                && LAST
                    .compare_exchange(last, now, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            {
                cfg.push_cmd("sync check")?;
            }
            Ok(json!({}))
        }
        // 带令牌打开管理后台：先用同步令牌换一枚不绑设备的后台令牌（断开本机时
        // 不会把当前会话一起踢掉），拼进 `/admin#t=<token>` 免口令进主界面
        // （管理页读到后立刻落 localStorage 并从地址栏抹掉）。未登录直接拒绝。
        "sync.openAdmin" => {
            let (server, token) = sync_login(user)
                .ok_or("还没登录同步账号：先点上面的「登录」，登录过的账号本身就能进后台")?;
            // 先换一枚后台专用令牌：后台「断开本机」会删掉同步令牌，直接拿同步
            // 令牌进后台会把当前会话一起踢掉。旧服务端不支持就退回同步令牌。
            let console = new_admin_token(&server, &token).unwrap_or(token);
            open_url(&admin_url(&server, &console))?;
            Ok(json!({}))
        }
        // 登录由输入法进程发请求（它有 sync 的状态与定时器），这里只投递请求：
        // 写 .heng/sync_login → core 执行 → 结果落 .heng/sync_login_result → 前端轮询
        "sync.login" => {
            let s = |k: &str| args.get(k).and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            let (server, username) = (s("server"), s("username"));
            let password = args.get("password").and_then(|x| x.as_str()).unwrap_or("").to_string();
            if server.is_empty() || username.is_empty() || password.is_empty() {
                return Err("服务器、账号、密码都要填".into());
            }
            let dir = user.join(".heng");
            std::fs::create_dir_all(&dir).map_err(|e| format!("建目录失败：{e}"))?;
            let _ = std::fs::remove_file(dir.join("sync_login_result"));
            let req = json!({ "server": server, "username": username, "password": password });
            write_private(dir.join("sync_login"), req.to_string().as_bytes())
                .map_err(|e| format!("写登录请求失败：{e}"))?;
            Ok(json!({}))
        }
        "sync.loginAck" => {
            let _ = std::fs::remove_file(user.join(".heng/sync_login_result"));
            Ok(json!({}))
        }
        // 跨设备剪贴板同步配置（含端到端加密口令）：0600 落盘临时请求文件，
        // core 读完即删并更新内存与 `.heng/sync.yaml`（口令绝不传服务端）。
        "sync.clipboard" => {
            let enabled = args.get("enabled").and_then(|x| x.as_bool()).unwrap_or(false);
            let passphrase = args.get("passphrase").and_then(|x| x.as_str());
            let dir = user.join(".heng");
            std::fs::create_dir_all(&dir).map_err(|e| format!("建目录失败：{e}"))?;
            let req = match passphrase {
                Some(p) => json!({ "enabled": enabled, "passphrase": p }),
                None => json!({ "enabled": enabled }),
            };
            write_private(dir.join("clip_config"), req.to_string().as_bytes())
                .map_err(|e| format!("写剪贴板配置失败：{e}"))?;
            Ok(json!({}))
        }
        // ---- 设备配置备份（每设备一份） ----
        "profile.save" => {
            let updated_at = crate::profile::save(user)?;
            Ok(json!({ "updated_at": updated_at }))
        }
        "profile.list" => {
            let list = crate::profile::list(user)?;
            Ok(json!({ "profiles": list }))
        }
        "profile.restore" => {
            let id = args.get("id").and_then(|x| x.as_str()).unwrap_or("").trim();
            if id.is_empty() {
                return Err("没选要恢复的配置".into());
            }
            let doc = crate::profile::fetch(user, id)?;
            let files = crate::profile::apply(user, &doc)?;
            // 选项不能只写文件：输入法进程内存里还有一份持久化表，必须逐条走
            // option 命令再灌一遍，否则下一次选项变化会把恢复的值覆盖回去
            if let Ok(text) = std::fs::read_to_string(user.join("heng_options.yaml")) {
                if let Ok(v) = serde_yaml::from_str::<serde_yaml::Value>(&text) {
                    if let Some(opts) = v.get("options").and_then(|x| x.as_mapping()) {
                        for (k, val) in opts {
                            if let (Some(k), Some(on)) = (k.as_str(), val.as_bool()) {
                                let _ = cfg.push_cmd(&format!(
                                    "option {k} {}",
                                    if on { 1 } else { 0 }
                                ));
                            }
                        }
                    }
                }
            }
            // 外观立即重读；方案/快捷键/标点靠 watcher 重新部署
            let _ = cfg.push_cmd("theme");
            touch_reload(user);
            Ok(json!({ "files": files }))
        }
        "profile.delete" => {
            let id = args.get("id").and_then(|x| x.as_str()).unwrap_or("").trim();
            if id.is_empty() {
                return Err("没选要删除的备份".into());
            }
            crate::profile::delete(user, id)?;
            Ok(json!({}))
        }
        "reload" => {
            touch_reload(user);
            Ok(json!({}))
        }
        "openDir" => {
            open_dir(user);
            Ok(json!({}))
        }
        other => Err(format!("未知命令 {other}")),
    };
    pay
}

/// 轻量轮询用的数据（每秒一次，不能走 state.load 那套扫目录/解析 yaml）
fn poll_json(user: &Path) -> Value {
    let runtime = std::fs::read_to_string(user.join(".heng/state.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .unwrap_or(Value::Null);
    let login = std::fs::read_to_string(user.join(".heng/sync_login_result"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok());
    json!({ "runtime": runtime, "login": login })
}

/// 登录请求里有明文密码，落盘就设 0600（core 读完会立刻删）
fn write_private(path: PathBuf, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut opt = std::fs::OpenOptions::new();
    opt.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opt.mode(0o600);
    }
    let mut f = opt.open(path)?;
    // 文件已存在时 mode 不生效，显式再收紧一次
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    f.write_all(bytes)
}

fn state_json(user: &Path, shared: Option<&Path>, cfg: &Config) -> Value {
    let packs: Vec<Value> = dict_pack::list(user, shared)
        .into_iter()
        .map(|p| {
            json!({ "name": p.name, "entries": p.entries, "bytes": p.bytes, "enabled": p.enabled })
        })
        .collect();
    let phrase = dict_pack::phrase_stats(user).map(|(n, b)| json!({ "entries": n, "bytes": b }));
    // 输入法进程写回的运行时状态（选项 / 同步）；没有就是 null
    let runtime = std::fs::read_to_string(user.join(".heng/state.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .unwrap_or(Value::Null);
    json!({
        "openMode": read_open_mode(user),
        "runtime": runtime,
        "deviceId": crate::profile::installation_id(user).unwrap_or_default(),
        "version": env!("CARGO_PKG_VERSION"),
        "user": user.display().to_string(),
        "packs": packs,
        "phrase": phrase,
        "schemas": cfg.schemas(),
        "appearance": cfg.appearance(),
        "fuzzy": cfg.fuzzy(),
        "keys": cfg.keys(),
        "asciiPunct": cfg.ascii_punct(),
    })
}

#[cfg(test)]
mod name_tests {
    use super::sanitize_upload_name;

    #[test]
    fn keeps_original_stem() {
        assert_eq!(sanitize_upload_name("我的词库.scel", "scel"), "我的词库.scel");
        assert_eq!(sanitize_upload_name("搜狗网络流行新词【官方推荐】.scel", "scel"),
                   "搜狗网络流行新词【官方推荐】.scel");
    }

    #[test]
    fn strips_paths_and_bad_chars() {
        assert_eq!(sanitize_upload_name("../../etc/passwd.scel", "scel"), "passwd.scel");
        assert_eq!(sanitize_upload_name("a/b\\c.scel", "scel"), "c.scel");
        assert_eq!(sanitize_upload_name("..", "scel"), "import.scel");
        assert_eq!(sanitize_upload_name("", "scel"), "import.scel");
    }
}

/// 上传文件名只留主名 + 扩展名：去掉路径分隔符/控制字符，限长 80
fn sanitize_upload_name(name: &str, ext: &str) -> String {
    // Windows 路径的 \ 在 unix 上不算分隔符，先统一成 /
    let normalized = name.replace('\\', "/");
    let base = std::path::Path::new(&normalized)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("import");
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control() && *c != '/' && *c != '\\' && *c != ':')
        .take(80)
        .collect();
    let cleaned = cleaned.trim().trim_matches('.');
    let stem = if cleaned.is_empty() { "import" } else { cleaned };
    format!("{stem}.{ext}")
}

/// 判重清单里也把旧名字换掉，否则「已导入过」提示还会显示旧名
fn rename_in_manifest(user: &Path, from: &str, to: &str) {
    let p = user.join("imported/.imported-hashes");
    let Ok(text) = std::fs::read_to_string(&p) else { return };
    let out: Vec<String> = text
        .lines()
        .map(|line| {
            if let Some((hash, name)) = line.split_once(' ') {
                if name.trim() == from {
                    return format!("{hash} {to}");
                }
            }
            line.to_string()
        })
        .collect();
    let _ = std::fs::write(&p, out.join("\n") + "\n");
}

fn do_import(user: &Path, shared: Option<&Path>, paths: &[PathBuf]) -> Value {
    match dict_pack::import_files(user, shared, paths) {
        Ok(v) if !v.is_empty() => {
            if v.iter().any(|r| !r.skipped) {
                touch_reload(user);
            }
            let names: Vec<String> = v
                .iter()
                .map(|r| {
                    if r.skipped {
                        format!("{}（之前导入过，已跳过）", r.name)
                    } else {
                        format!("{}（{} 条）", r.name, r.entries)
                    }
                })
                .collect();
            json!({ "ok": true, "data": names.join("、") })
        }
        Ok(_) => json!({ "ok": false, "error": "没有可导入的词条" }),
        Err(e) => json!({ "ok": false, "error": e }),
    }
}

/// 设置打开方式：window（自有窗口，默认）/ browser（浏览器）
fn open_mode_path(user: &Path) -> PathBuf {
    user.join(".heng/open_mode")
}

fn read_open_mode(user: &Path) -> String {
    std::fs::read_to_string(open_mode_path(user))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| s == "window" || s == "browser")
        .unwrap_or_else(|| "window".into())
}

pub(crate) fn write_open_mode(user: &Path, mode: &str) -> Result<(), String> {
    if mode != "window" && mode != "browser" {
        return Err("未知打开方式".into());
    }
    let dir = user.join(".heng");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    std::fs::write(open_mode_path(user), mode).map_err(|e| e.to_string())
}

/// 把端口/token/窗口状态写给外壳（原子写：先写 .tmp 再 rename）
fn touch_reload(user: &Path) {
    let dir = user.join(".heng");
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(dir.join("reload"), b"1");
}

fn open_dir(dir: &Path) {
    #[cfg(target_os = "macos")]
    let _ = Command::new("open").arg(dir).spawn();
    #[cfg(target_os = "windows")]
    let _ = Command::new("explorer").arg(dir).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = Command::new("xdg-open").arg(dir).spawn();
}

/// 用系统默认浏览器打开一个 URL。
///
/// Windows 走 `rundll32 url.dll,FileProtocolHandler` 而不是 `cmd /c start`：
/// 参数由 `Command` 逐个转义，不经过 cmd 的词法分析，URL 里的 `#` `&` `%`
/// 不会被当成命令分隔符或变量展开。`explorer <url>` 也能开，但它对带 `#`
/// 的地址会截断成目录路径。
fn open_url(url: &str) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    let spawned = Command::new("rundll32")
        .arg("url.dll,FileProtocolHandler")
        .arg(url)
        .spawn();
    #[cfg(target_os = "macos")]
    let spawned = Command::new("open").arg(url).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let spawned = Command::new("xdg-open").arg(url).spawn();
    spawned.map(|_| ()).map_err(|e| format!("拉起浏览器失败：{e}"))
}

/// 拼管理后台地址：`<server>/admin#t=<token>`。
///
/// 服务地址末尾的 `/` 要剥掉，否则拼出 `//admin`（多数服务器容忍，但没有理由
/// 留这种地址）；令牌是 64 位 hex，不需要再编码，直接进 fragment。
fn admin_url(server: &str, token: &str) -> String {
    format!("{}/admin#t={}", server.trim_end_matches('/'), token)
}

/// 用同步令牌换一枚**不绑定设备**的后台会话令牌（服务端 `/api/account/session`）。
///
/// 后台「断开 / 解绑本机」会删掉同步令牌；直接拿同步令牌打开后台，这个动作会
/// 把当前后台会话一起踢掉。换一枚独立令牌后只影响被操作的设备。
/// 旧服务端没有这个接口、或网络不通时返回 None，调用方退回原令牌。
fn new_admin_token(server: &str, token: &str) -> Option<String> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(3))
        .timeout_read(Duration::from_secs(5))
        .build();
    let resp: Value = agent
        .post(&format!("{}/api/account/session", server.trim_end_matches('/')))
        .set("Authorization", &format!("Bearer {token}"))
        .call()
        .ok()?
        .into_json()
        .ok()?;
    resp.get("token")
        .and_then(|t| t.as_str())
        .filter(|t| !t.is_empty())
        .map(str::to_string)
}

/// 同步登录信息：`.heng/sync.yaml` 里的 `server_url` 与 `token`（core 维护）。
///
/// 令牌只在 core 的 SyncConfig 里，不写进 `.heng/state.json`（那是给界面看的
/// 运行时状态，没必要把凭据也放进去）。没登录过就没有这个文件。
pub(crate) fn sync_login(user: &Path) -> Option<(String, String)> {
    let text = std::fs::read_to_string(user.join(".heng/sync.yaml")).ok()?;
    let v: serde_yaml::Value = serde_yaml::from_str(&text).ok()?;
    let get = |k: &str| {
        v.get(k)
            .and_then(|x| x.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    Some((get("server_url")?, get("token")?))
}

#[cfg(test)]
mod dispatch_tests {
    use super::*;

    #[test]
    fn admin_url_trims_trailing_slash() {
        // 服务地址末尾带 `/` 时不能拼出 `//admin`
        assert_eq!(
            admin_url("http://127.0.0.1:8080/", "abc"),
            "http://127.0.0.1:8080/admin#t=abc"
        );
        assert_eq!(
            admin_url("https://example.com/heng/", "abc"),
            "https://example.com/heng/admin#t=abc"
        );
    }

    #[test]
    fn sync_login_reads_core_yaml() {
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("heng-set-ut-{}-{n}", std::process::id()));
        std::fs::create_dir_all(dir.join(".heng")).unwrap();
        // core 写的格式（yaml_quote 会给标量加单引号）
        std::fs::write(
            dir.join(".heng/sync.yaml"),
            "# HengIME 同步配置（core 自动维护，勿手改）\nserver_url: 'http://h:1'\nusername: 'u'\n\
             token: 't0k'\nenabled: true\ninterval_secs: 1800\n",
        )
        .unwrap();
        assert_eq!(
            sync_login(&dir),
            Some(("http://h:1".to_string(), "t0k".to_string()))
        );
        // 没登录过（没有 .heng/sync.yaml）→ None，前端据此报「还没登录」
        assert!(sync_login(&dir.join("nothing-here")).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn new_admin_token_exchanges_sync_token() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let h = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 1024];
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = s.read(&mut tmp).unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            let req = String::from_utf8_lossy(&buf).to_string();
            assert!(req.starts_with("POST /api/account/session"), "{req}");
            assert!(
                req.to_ascii_lowercase().contains("authorization: bearer t0k"),
                "{req}"
            );
            let body = r#"{"token":"console-1"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            s.write_all(resp.as_bytes()).unwrap();
        });
        assert_eq!(
            new_admin_token(&format!("http://{addr}/"), "t0k").as_deref(),
            Some("console-1")
        );
        h.join().unwrap();
    }

    #[test]
    fn new_admin_token_returns_none_on_unreachable_server() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        drop(l);
        assert!(new_admin_token(&format!("http://{addr}"), "t0k").is_none());
    }

    fn upload_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "heng-dispatch-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn dict_upload_rejects_unknown_extension() {
        let user = upload_dir("ext");
        // hello（base64）配一个 .txt 名字：扩展名不是细胞词库，必须在解码前拒绝
        let err = dispatch(
            "dict.upload",
            &json!({ "name": "evil.txt", "data": "aGVsbG8=" }),
            &user,
            None,
        )
        .unwrap_err();
        assert!(err.contains(".scel"), "err={err}");
        let _ = std::fs::remove_dir_all(&user);
    }

    #[test]
    fn dict_upload_rejects_garbage_scel() {
        let user = upload_dir("garbage");
        // 扩展名对、内容不是 DCS 细胞词库：后端解析要报错，不能生成空词库
        let err = dispatch(
            "dict.upload",
            &json!({ "name": "evil.scel", "data": "aGVsbG8gd29ybGQ=" }),
            &user,
            None,
        )
        .unwrap_err();
        assert!(err.contains("细胞词库"), "err={err}");
        let _ = std::fs::remove_dir_all(&user);
    }
}
