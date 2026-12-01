//! 设置中心数据层（S0-S3，docs/SETTINGS-PLAN.md）。
//!
//! 原则：只写 `*.custom.yaml` patch（自用约定：`key_binder/bindings` 等
//! 整键拥有，patch 语义 = 覆盖），写入后由调用方触发 `engine.redeploy()`。
//! 读走 librime staging（config API，已合并 patch 的生效值）。

use crate::engine::Engine;
use serde_yaml::{Mapping, Value};
use std::path::{Path, PathBuf};

pub const PATCH_DEFAULT: &str = "default.custom.yaml";
pub const PATCH_WEASEL: &str = "weasel.custom.yaml";

pub struct Settings {
    user_dir: PathBuf,
}

impl Settings {
    pub fn new(engine: &Engine) -> Self {
        Self {
            user_dir: engine.user_data_dir().to_path_buf(),
        }
    }

    /// 诊断/测试用：直接指定目录
    pub fn with_dir(dir: PathBuf) -> Self {
        Self { user_dir: dir }
    }

    pub fn user_dir(&self) -> &Path {
        &self.user_dir
    }

    fn patch_path(&self, file: &str) -> PathBuf {
        self.user_dir.join(file)
    }

    /// 读 patch 文件为 Mapping；不存在/解析失败 → 空（失败静默 = 回退默认）
    ///
    /// librime 只认根节点带 `patch:` 的 *.custom.yaml，缺了它整份文件被静默忽略
    /// （症状：改了翻页键、逗号照样上屏）。对内仍是补丁正文的扁平路径。
    fn load_patch(&self, file: &str) -> Mapping {
        match std::fs::read_to_string(self.patch_path(file)) {
            Ok(text) => serde_yaml::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v.as_mapping().cloned())
                .map(patch_body)
                .unwrap_or_default(),
            Err(_) => Mapping::new(),
        }
    }

    fn save_patch(&self, file: &str, map: &Mapping) -> std::io::Result<()> {
        let text = serde_yaml::to_string(&patch_root(map)).map_err(std::io::Error::other)?;
        std::fs::write(self.patch_path(file), text)
    }

    /// 写单键路径（"a/b/c"），保留 patch 内其余键
    pub fn set_path(&self, file: &str, path: &str, value: Value) -> std::io::Result<()> {
        let mut map = self.load_patch(file);
        merge_at(&mut map, &path.split('/').collect::<Vec<_>>(), value);
        self.save_patch(file, &map)
    }

    /// 删除键路径（回退上游默认）
    pub fn remove_path(&self, file: &str, path: &str) -> std::io::Result<()> {
        let mut map = self.load_patch(file);
        remove_at(&mut map, &path.split('/').collect::<Vec<_>>());
        self.save_patch(file, &map)
    }

    pub fn get_path(&self, file: &str, path: &str) -> Option<Value> {
        let mut node = Value::Mapping(self.load_patch(file));
        for seg in path.split('/') {
            node = node.get(seg)?.clone();
        }
        Some(node)
    }

    // ---------- 语义化 setter（S1 样式 / S2 方案快捷键） ----------

    /// 自定义配色（weasel.custom.yaml style/heng_<key>）
    ///
    /// 值格式 `"#rrggbb"` 或字面量 `"transparent"`（选中区域不要背景色）。
    /// 不用 librime 的 `0xBBGGRR` int：那个格式没有 alpha 通道，
    /// `0x000000` 与透明撞车，无法表达「不填充」。
    /// 带 `heng_` 前缀：weasel 不认识这些键会直接忽略，不会与上游样式语义打架。
    pub fn set_custom_color(&self, key: &str, value: &str) -> std::io::Result<()> {
        self.set_path(
            PATCH_WEASEL,
            &format!("style/heng_{key}"),
            Value::from(value),
        )
    }

    /// 内嵌编码（inline preedit）
    pub fn set_inline_preedit(&self, on: bool) -> std::io::Result<()> {
        self.set_path(PATCH_WEASEL, "style/inline_preedit", Value::from(on))
    }

    /// 候选字号
    pub fn set_font_point_size(&self, n: i64) -> std::io::Result<()> {
        self.set_path(PATCH_WEASEL, "style/font_point_size", Value::from(n))
    }

    /// 启用方案列表（default.custom.yaml schema_list；第一个 = 默认方案）
    pub fn set_schema_list(&self, ids: &[String]) -> std::io::Result<()> {
        let list: Vec<Value> = ids
            .iter()
            .map(|id| {
                let mut m = Mapping::new();
                m.insert(Value::from("schema"), Value::from(id.clone()));
                Value::Mapping(m)
            })
            .collect();
        self.set_path(PATCH_DEFAULT, "schema_list", Value::from(list))
    }

    /// key_binder/bindings（自用约定：整键拥有，见 SETTINGS-PLAN.md §2）
    pub fn set_bindings(&self, bindings: Value) -> std::io::Result<()> {
        self.set_path(PATCH_DEFAULT, "key_binder/bindings", bindings)
    }

    /// 读整键 bindings（当前生效值经 config API；patch 内容经此文件）
    pub fn get_bindings(&self) -> Option<Value> {
        self.get_path(PATCH_DEFAULT, "key_binder/bindings")
    }

    /// 用户目录下文件名列表（词库页展示）
    pub fn list_user_files(&self) -> Vec<(String, u64)> {
        let mut out = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&self.user_dir) {
            for e in rd.flatten() {
                if let Ok(md) = e.metadata() {
                    if md.is_file() {
                        let name = e.file_name().to_string_lossy().into_owned();
                        // 词库页只展示方案/词库/配置类文件
                        if !(name.ends_with(".yaml") || name.ends_with(".txt")) {
                            continue;
                        }
                        out.push((name, md.len()));
                    }
                }
            }
        }
        out.sort();
        out
    }
}

/// 取补丁正文：根有 `patch:` 就用它，否则整份当正文（兼容早期没有 patch 根的旧文件）
fn patch_body(root: Mapping) -> Mapping {
    match root.get(Value::from("patch")) {
        Some(Value::Mapping(m)) => m.clone(),
        _ => root,
    }
}

/// 包成 librime 能识别的补丁文件：`patch:` 为根
fn patch_root(body: &Mapping) -> Value {
    let mut root = Mapping::new();
    root.insert(Value::from("patch"), Value::Mapping(body.clone()));
    Value::Mapping(root)
}

/// 沿路径创建/合并 Mapping 节点，末段赋值（切片递归，避免迭代器链类型爆炸）
fn merge_at(map: &mut Mapping, segs: &[&str], value: Value) {
    let Some(first) = segs.first() else { return };
    let key = Value::from(*first);
    if segs.len() == 1 {
        map.insert(key, value);
        return;
    }
    let child = map
        .entry(key)
        .or_insert_with(|| Value::Mapping(Mapping::new()));
    if !child.is_mapping() {
        *child = Value::Mapping(Mapping::new());
    }
    if let Value::Mapping(m) = child {
        merge_at(m, &segs[1..], value);
    }
}

/// 沿路径删除节点（父节点变空即连锁删除，保持 patch 干净）
fn remove_at(map: &mut Mapping, segs: &[&str]) {
    let Some(first) = segs.first() else { return };
    let key = Value::from(*first);
    if segs.len() == 1 {
        map.remove(&key);
        return;
    }
    if let Some(Value::Mapping(m)) = map.get_mut(&key) {
        remove_at(m, &segs[1..]);
        if m.is_empty() {
            map.remove(&key);
        }
    }
}

// ---------- 快捷键预设 ----------
//
// 预设表与 build/parse 都搬到了 heng-dict（core 与设置助手共用，避免两边各写一份）。
pub use heng_dict::key_bindings::{
    build_bindings, parse_bindings, FULL_PRESETS, PUNCT_PRESETS, SIMP_PRESETS,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_roundtrip() {
        let dir = std::env::temp_dir().join("heng-set-test");
        std::fs::create_dir_all(&dir).unwrap();
        let s = Settings {
            user_dir: dir.clone(),
        };
        s.set_path(PATCH_DEFAULT, "menu/page_size", Value::from(9))
            .unwrap();
        s.set_path(PATCH_DEFAULT, "style/font_point_size", Value::from(16))
            .unwrap();
        assert_eq!(
            s.get_path(PATCH_DEFAULT, "menu/page_size").unwrap().as_i64(),
            Some(9)
        );
        assert_eq!(
            s.get_path(PATCH_DEFAULT, "style/font_point_size")
                .unwrap()
                .as_i64(),
            Some(16)
        );
        // 写入的必须是带 patch 根的补丁文件，否则 librime 整份忽略
        let raw = std::fs::read_to_string(dir.join(PATCH_DEFAULT)).unwrap();
        assert!(raw.starts_with("patch:"), "缺 patch 根：\n{raw}");
        assert!(raw.contains("page_size: 9"));

        s.remove_path(PATCH_DEFAULT, "menu/page_size").unwrap();
        assert!(s.get_path(PATCH_DEFAULT, "menu/page_size").is_none());
        assert!(s.get_path(PATCH_DEFAULT, "style/font_point_size").is_some());
        std::fs::remove_file(dir.join(PATCH_DEFAULT)).unwrap();
    }
}
