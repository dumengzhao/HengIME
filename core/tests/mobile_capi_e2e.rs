//! 移动端预编译 `.hdict` 零拷贝启动 + v18 C ABI 端到端集成测试。
//! 完整模拟 Android (`heng_jni.c`) 与 iOS (`HengBridge.swift`) 的真实调用链路。

use std::ffi::{CStr, CString};
use std::path::Path;
use std::ptr;

use heng_core::capi::{
    heng_create, heng_end_session, heng_flush_user_data, heng_free_string, heng_get_candidates,
    heng_get_feature, heng_get_schemas, heng_pin_t9_syllable, heng_process_key_ex, heng_redeploy,
    heng_select_candidate_global, heng_select_schema, heng_set_feature, heng_start_session,
    HENG_TRUE,
};

#[test]
fn mobile_prebuilt_hdict_and_v18_capi_end_to_end() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mobile_shared = manifest.join("../build/mobile-assets/rime-shared");
    if !mobile_shared.join("build/rime_ice.hdict").is_file() {
        // CI 未先运行 tools/build-mobile-assets.sh 时跳过
        return;
    }

    let user_dir = std::env::temp_dir().join(format!(
        "heng_mobile_e2e_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&user_dir).unwrap();

    // 强制走纯 Rust 原生后端（与移动端 --no-default-features 一致）
    std::env::set_var("HENG_ENGINE", "native");

    let shared_c = CString::new(mobile_shared.to_string_lossy().as_ref()).unwrap();
    let user_c = CString::new(user_dir.to_string_lossy().as_ref()).unwrap();

    let t0 = std::time::Instant::now();
    let rc = heng_create(shared_c.as_ptr(), user_c.as_ptr());
    let elapsed_ms = t0.elapsed().as_millis();
    if rc != 0 {
        let err = heng_core::capi::heng_last_error();
        let msg = if err.is_null() {
            "<null>".to_string()
        } else {
            unsafe { CStr::from_ptr(err).to_string_lossy().into_owned() }
        };
        panic!("heng_create failed (rc={rc}): {msg}");
    }
    assert!(
        !user_dir.join("build/rime_ice.hdict").exists(),
        "prebuilt mobile .hdict must be mmap'd zero-copy from shared_dir without copying into user_dir"
    );
    assert!(
        elapsed_ms < 2000,
        "mobile startup should be fast (was {elapsed_ms}ms)"
    );

    // 1. 方案列表 JSON（全拼 + 7 种双拼）
    let mut schemas_ptr = ptr::null_mut();
    assert_eq!(heng_get_schemas(&mut schemas_ptr), HENG_TRUE);
    assert!(!schemas_ptr.is_null());
    let schemas_json = unsafe { CStr::from_ptr(schemas_ptr).to_string_lossy().into_owned() };
    heng_free_string(schemas_ptr);
    let schemas: serde_json::Value = serde_json::from_str(&schemas_json).unwrap();
    assert!(schemas.as_array().unwrap().len() >= 8);

    // 2. 启动会话并输入全拼 "nihao"
    let app_c = CString::new("im.heng.ime.test").unwrap();
    let sid = heng_start_session(app_c.as_ptr());
    assert_ne!(sid, 0);

    for ch in "nihao".bytes() {
        let mut commit = ptr::null_mut();
        assert_eq!(heng_process_key_ex(sid, ch as i32, 0, &mut commit, ptr::null_mut()), HENG_TRUE);
        if !commit.is_null() {
            heng_free_string(commit);
        }
    }

    let mut cands_ptr = ptr::null_mut();
    assert_eq!(heng_get_candidates(sid, 40, &mut cands_ptr), HENG_TRUE);
    let cands_json = unsafe { CStr::from_ptr(cands_ptr).to_string_lossy().into_owned() };
    heng_free_string(cands_ptr);
    let cands_val: serde_json::Value = serde_json::from_str(&cands_json).unwrap();
    assert_eq!(cands_val["candidates"][0].as_str(), Some("你好"));
    assert!(cands_val["candidates"].as_array().unwrap().len() >= 5);

    // 3. 全局下标选词并上屏
    let mut commit_ptr = ptr::null_mut();
    assert_eq!(heng_select_candidate_global(sid, 0, &mut commit_ptr), HENG_TRUE);
    assert!(!commit_ptr.is_null());
    let committed = unsafe { CStr::from_ptr(commit_ptr).to_string_lossy().into_owned() };
    heng_free_string(commit_ptr);
    assert_eq!(committed, "你好");

    // 4. 切换小鹤双拼（double_pinyin_flypy）并输入 "nihc" -> "你好"
    let flypy_c = CString::new("double_pinyin_flypy").unwrap();
    assert_eq!(heng_select_schema(sid, flypy_c.as_ptr()), HENG_TRUE);
    for ch in "nihc".bytes() {
        let mut commit = ptr::null_mut();
        assert_eq!(heng_process_key_ex(sid, ch as i32, 0, &mut commit, ptr::null_mut()), HENG_TRUE);
        if !commit.is_null() {
            heng_free_string(commit);
        }
    }
    let mut sp_ptr = ptr::null_mut();
    assert_eq!(heng_get_candidates(sid, 20, &mut sp_ptr), HENG_TRUE);
    let sp_json = unsafe { CStr::from_ptr(sp_ptr).to_string_lossy().into_owned() };
    heng_free_string(sp_ptr);
    let sp_val: serde_json::Value = serde_json::from_str(&sp_json).unwrap();
    assert_eq!(sp_val["candidates"][0].as_str(), Some("你好"));

    // 5. 功能开关 + 切回全拼 + 快打拼写纠错 ("wozneme" -> "我怎么")
    let rime_ice_c = CString::new("rime_ice").unwrap();
    assert_eq!(heng_select_schema(sid, rime_ice_c.as_ptr()), HENG_TRUE);
    let typo_key = CString::new("heng/typo_correction").unwrap();
    assert_eq!(heng_set_feature(typo_key.as_ptr(), 1), HENG_TRUE);
    assert_eq!(heng_get_feature(typo_key.as_ptr()), 1);

    // 清空上一轮双拼残留并测试快打手误
    heng_core::capi::heng_clear(sid);
    for ch in "wozneme".bytes() {
        let mut commit = ptr::null_mut();
        assert_eq!(heng_process_key_ex(sid, ch as i32, 0, &mut commit, ptr::null_mut()), HENG_TRUE);
        if !commit.is_null() {
            heng_free_string(commit);
        }
    }
    let mut typo_ptr = ptr::null_mut();
    assert_eq!(heng_get_candidates(sid, 10, &mut typo_ptr), HENG_TRUE);
    let typo_json = unsafe { CStr::from_ptr(typo_ptr).to_string_lossy().into_owned() };
    heng_free_string(typo_ptr);
    let typo_val: serde_json::Value = serde_json::from_str(&typo_json).unwrap();
    assert_eq!(typo_val["candidates"][0].as_str(), Some("我怎么"));

    // 6. 中文九键 T9 测试（整句 + 简拼 + 左侧栏拼音锁定 + 退格解锁）
    let t9_c = CString::new("t9").unwrap();
    assert_eq!(heng_select_schema(sid, t9_c.as_ptr()), HENG_TRUE);
    heng_core::capi::heng_clear(sid);

    // 6a. 64426 -> 你好，preedit 显示 "ni hao"，左侧栏包含 ni / mi
    for ch in "64426".bytes() {
        let mut commit = ptr::null_mut();
        assert_eq!(heng_process_key_ex(sid, ch as i32, 0, &mut commit, ptr::null_mut()), HENG_TRUE);
        if !commit.is_null() {
            heng_free_string(commit);
        }
    }
    let mut t9_ptr = ptr::null_mut();
    assert_eq!(heng_get_candidates(sid, 20, &mut t9_ptr), HENG_TRUE);
    let t9_json = unsafe { CStr::from_ptr(t9_ptr).to_string_lossy().into_owned() };
    heng_free_string(t9_ptr);
    let t9_val: serde_json::Value = serde_json::from_str(&t9_json).unwrap();
    assert_eq!(t9_val["candidates"][0].as_str(), Some("你好"));
    assert_eq!(t9_val["preedit"].as_str(), Some("ni hao"));
    let syls: Vec<&str> = t9_val["t9_syllables"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(syls.contains(&"ni"), "t9_syllables should contain ni: {syls:?}");
    assert!(syls.contains(&"mi"), "t9_syllables should contain mi: {syls:?}");

    // 6b. 锁定左侧栏 "mi" -> 首位切换为米/米糕等 mi 开头候选，不再是 "你好"
    let mi_c = CString::new("mi").unwrap();
    assert_eq!(heng_pin_t9_syllable(sid, mi_c.as_ptr()), HENG_TRUE);
    let mut mi_ptr = ptr::null_mut();
    assert_eq!(heng_get_candidates(sid, 20, &mut mi_ptr), HENG_TRUE);
    let mi_json = unsafe { CStr::from_ptr(mi_ptr).to_string_lossy().into_owned() };
    heng_free_string(mi_ptr);
    let mi_val: serde_json::Value = serde_json::from_str(&mi_json).unwrap();
    assert_ne!(mi_val["candidates"][0].as_str(), Some("你好"));
    assert!(
        mi_val["preedit"].as_str().unwrap_or("").starts_with("mi"),
        "pinned preedit should start with mi: {}",
        mi_val["preedit"]
    );

    // 6c. 长句 9674494664486736 -> "我是中国人"
    heng_core::capi::heng_clear(sid);
    let t_sent = std::time::Instant::now();
    for ch in "9674494664486736".bytes() {
        let mut commit = ptr::null_mut();
        assert_eq!(heng_process_key_ex(sid, ch as i32, 0, &mut commit, ptr::null_mut()), HENG_TRUE);
        if !commit.is_null() {
            heng_free_string(commit);
        }
    }
    let sent_ms = t_sent.elapsed().as_millis();
    let mut sent_ptr = ptr::null_mut();
    assert_eq!(heng_get_candidates(sid, 10, &mut sent_ptr), HENG_TRUE);
    let sent_json = unsafe { CStr::from_ptr(sent_ptr).to_string_lossy().into_owned() };
    heng_free_string(sent_ptr);
    let sent_val: serde_json::Value = serde_json::from_str(&sent_json).unwrap();
    println!("T9 long sentence (16 digits, {sent_ms}ms): preedit={}, top1={}", sent_val["preedit"], sent_val["candidates"][0]);
    assert_eq!(sent_val["candidates"][0].as_str(), Some("我是中国人"));

    // 6d. 简拼 976 (wsm) -> 候选包含 "为什么"
    heng_core::capi::heng_clear(sid);
    for ch in "976".bytes() {
        let mut commit = ptr::null_mut();
        assert_eq!(heng_process_key_ex(sid, ch as i32, 0, &mut commit, ptr::null_mut()), HENG_TRUE);
        if !commit.is_null() {
            heng_free_string(commit);
        }
    }
    let mut abbr_ptr = ptr::null_mut();
    assert_eq!(heng_get_candidates(sid, 15, &mut abbr_ptr), HENG_TRUE);
    let abbr_json = unsafe { CStr::from_ptr(abbr_ptr).to_string_lossy().into_owned() };
    heng_free_string(abbr_ptr);
    let abbr_val: serde_json::Value = serde_json::from_str(&abbr_json).unwrap();
    let abbr_cands: Vec<&str> = abbr_val["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    println!("T9 abbrev 976 -> {abbr_cands:?}");
    assert!(abbr_cands.contains(&"为什么"), "976 should match 为什么: {abbr_cands:?}");

    // 7. 刷盘与热重载（模拟移动端后台挂起与跨进程设置更新）
    assert_eq!(heng_flush_user_data(), HENG_TRUE);
    assert_eq!(heng_redeploy(), HENG_TRUE);

    // 8. 从中文九键 (t9) 切回 26键全拼 (rime_ice)，再热重载并输入 "nihao" 必须正常出词
    heng_core::capi::heng_clear(sid);
    assert_eq!(heng_select_schema(0, rime_ice_c.as_ptr()), HENG_TRUE);
    assert_eq!(heng_select_schema(sid, rime_ice_c.as_ptr()), HENG_TRUE);
    assert_eq!(heng_redeploy(), HENG_TRUE);
    for ch in "nihao".bytes() {
        let mut commit = ptr::null_mut();
        assert_eq!(
            heng_process_key_ex(sid, ch as i32, 0, &mut commit, ptr::null_mut()),
            HENG_TRUE
        );
        if !commit.is_null() {
            heng_free_string(commit);
        }
    }
    let mut back_ptr = ptr::null_mut();
    assert_eq!(heng_get_candidates(sid, 20, &mut back_ptr), HENG_TRUE);
    let back_json = unsafe { CStr::from_ptr(back_ptr).to_string_lossy().into_owned() };
    heng_free_string(back_ptr);
    let back_val: serde_json::Value = serde_json::from_str(&back_json).unwrap();
    assert_eq!(back_val["candidates"][0].as_str(), Some("你好"));

    // 9. 两次连续选词后，空闲横条可以点选联想，拼音串与预编辑仍为空。
    let choose_first = |code: &str| {
        for ch in code.bytes() {
            assert_eq!(
                heng_process_key_ex(sid, ch as i32, 0, ptr::null_mut(), ptr::null_mut()),
                HENG_TRUE
            );
        }
        let mut text = ptr::null_mut();
        assert_eq!(heng_select_candidate_global(sid, 0, &mut text), HENG_TRUE);
        assert!(!text.is_null());
        let committed = unsafe { CStr::from_ptr(text).to_string_lossy().into_owned() };
        heng_free_string(text);
        committed
    };
    let followers = || {
        let mut ptr = ptr::null_mut();
        assert_eq!(heng_get_candidates(sid, 60, &mut ptr), HENG_TRUE);
        let state: serde_json::Value =
            unsafe { serde_json::from_slice(CStr::from_ptr(ptr).to_bytes()).unwrap() };
        heng_free_string(ptr);
        assert_eq!(state["input"], "");
        assert_eq!(state["preedit"], "");
        state["candidates"].as_array().unwrap().clone()
    };
    // 全新词库无需学习即可联想。连续点选用两个前词，不能把“天气预报”排给“今天天气”。
    heng_core::capi::heng_clear(sid);
    assert_eq!(choose_first("tianqi"), "天气");
    assert_eq!(followers()[0], "预报");
    heng_core::capi::heng_clear(sid);
    assert_eq!(choose_first("jintian"), "今天");
    let first = followers();
    assert_eq!(first.len(), 10);
    assert_eq!(first[0], "天气");
    assert_eq!(choose_first(""), "天气");
    assert_eq!(followers()[0], "不错");
    assert_eq!(choose_first(""), "不错");
    heng_core::capi::heng_clear(sid);
    assert!(followers().is_empty());
    for _ in 0..2 {
        heng_core::capi::heng_clear(sid);
        assert_eq!(choose_first("nihao"), "你好");
        assert_eq!(choose_first("zhongguo"), "中国");
    }
    heng_core::capi::heng_clear(sid);
    assert_eq!(choose_first("nihao"), "你好");
    let mut prediction = ptr::null_mut();
    assert_eq!(heng_get_candidates(sid, 10, &mut prediction), HENG_TRUE);
    let state: serde_json::Value =
        unsafe { serde_json::from_slice(CStr::from_ptr(prediction).to_bytes()).unwrap() };
    heng_free_string(prediction);
    assert_eq!(state["input"], "");
    assert_eq!(state["preedit"], "");
    assert_eq!(state["candidates"][0], "中国");
    assert_eq!(choose_first(""), "中国");

    heng_end_session(sid);
    let _ = std::fs::remove_dir_all(&user_dir);
}
