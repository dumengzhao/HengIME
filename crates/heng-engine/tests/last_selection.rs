use heng_engine::session::{MOD_CONTROL, XK_DELETE, XK_SPACE};
use heng_engine::{
    lookup_syllable, AuxAssets, DecodeOptions, Dict, DictBuilder, FuzzyConfig, InputScheme,
    Session, ShuangpinScheme, SyllableId, UserDb,
};
use std::sync::{Arc, RwLock};

fn ids(py: &str) -> Vec<SyllableId> {
    py.split_whitespace()
        .map(|s| lookup_syllable(s).unwrap())
        .collect()
}

// 让词频差足够大，避免只靠一次动态加权也能通过首选断言。
fn dict() -> Arc<Dict> {
    let mut b = DictBuilder::new();
    for (py, text, weight) in [
        ("de", "的", 900_000_000),
        ("yi shi", "一是", 50_000_000),
        ("yi shi", "意识", 300_000),
        ("yi shi", "医师", 8000),
        ("ni", "你", 50_000_000),
        ("ni", "拟", 40),
        ("ni", "泥", 20),
        ("li", "里", 100_000),
        ("hao", "好", 5_000_000),
        ("ni hao", "你好", 40_000_000),
        ("ni hao", "拟好", 10),
        ("ni hao", "泥壕", 5),
        ("xian", "先", 20_000_000),
        ("xi an", "西安", 800_000),
        ("zhong guo", "中国", 50_000_000),
        ("zhong guo", "钟国", 100),
    ] {
        b.add_entry(&ids(py), text, weight, 0);
    }
    Arc::new(Dict::from_bytes(b.build_bytes().0).unwrap())
}

fn session(db: Arc<RwLock<UserDb>>) -> Session {
    Session::full(
        dict(),
        Some(db),
        Arc::new(AuxAssets::empty()),
        Default::default(),
        Default::default(),
        Default::default(),
    )
}

fn index(s: &Session, text: &str) -> usize {
    s.all_candidates()
        .iter()
        .position(|c| c.text == text)
        .unwrap_or_else(|| panic!("{text} missing: {:?}", s.all_candidates()))
}

fn choose(s: &mut Session, code: &str, text: &str) {
    s.clear();
    s.push_str(code);
    assert_eq!(s.select_candidate(index(s, text)).as_deref(), Some(text));
}

fn head(s: &mut Session, code: &str, text: &str) {
    s.clear();
    s.push_str(code);
    assert_eq!(s.all_candidates()[0].text, text, "{code}");
    assert_eq!(s.all_candidates()[0].consumed_bytes, code.len());
    assert_eq!(
        s.all_candidates().iter().filter(|c| c.text == text).count(),
        1
    );
}

#[test]
fn last_choice_overrides_frequency_even_with_one_slot() {
    let db = Arc::new(RwLock::new(UserDb::new_memory()));
    let mut s = session(db.clone());
    head(&mut s, "yishi", "一是");
    assert!(s.process_key('3' as i32, 0));
    assert_eq!(s.take_commit().as_deref(), Some("医师"));
    head(&mut s, "yishi", "医师");
    assert!(s.process_key(XK_SPACE, 0));
    assert_eq!(s.take_commit().as_deref(), Some("医师"));
    choose(&mut s, "yishi", "意识");
    head(&mut s, "yishi", "意识");
    let mut limited = Session::full(
        dict(),
        Some(db),
        Arc::new(AuxAssets::empty()),
        Default::default(),
        DecodeOptions {
            max_candidates: 1,
            ..Default::default()
        },
        Default::default(),
    );
    head(&mut limited, "yishi", "意识");
    assert_eq!(limited.all_candidates().len(), 1);
}

#[test]
fn independent_codes_schemes_and_t9() {
    let mut s = Session::new(dict());
    choose(&mut s, "nh", "拟好");
    head(&mut s, "nihao", "你好");
    choose(&mut s, "nih", "泥壕");
    head(&mut s, "nh", "拟好");
    head(&mut s, "nih", "泥壕");
    head(&mut s, "nihao", "你好");
    choose(&mut s, "ni", "泥");
    s.set_scheme(InputScheme::Shuangpin(ShuangpinScheme::Flypy));
    head(&mut s, "ni", "你");
    choose(&mut s, "ni", "拟");
    s.set_scheme(InputScheme::Shuangpin(ShuangpinScheme::Natural));
    head(&mut s, "ni", "你");
    s.set_scheme(InputScheme::Shuangpin(ShuangpinScheme::Flypy));
    head(&mut s, "ni", "拟");
    s.set_scheme(InputScheme::T9);
    choose(&mut s, "64426", "泥壕");
    head(&mut s, "64426", "泥壕");
    s.set_scheme(InputScheme::Quanpin);
    head(&mut s, "ni", "泥");
    head(&mut s, "nihao", "你好");
}

#[test]
fn only_committed_segments_are_remembered() {
    let mut s = Session::new(dict());
    s.push_str("nihao");
    assert_eq!(s.select_candidate(index(&s, "拟")), None);
    assert!(s.backspace());
    head(&mut s, "ni", "你");
    head(&mut s, "nihao", "你好");
    assert_eq!(s.select_candidate(index(&s, "拟")), None);
    assert_eq!(s.select_candidate(index(&s, "好")).as_deref(), Some("拟好"));
    head(&mut s, "ni", "拟");
    head(&mut s, "nihao", "拟好");
    assert!(s.process_key(XK_DELETE, MOD_CONTROL));
    assert!(!s.all_candidates().iter().any(|c| c.text == "拟好"));
    head(&mut s, "nihao", "你好");
}

#[test]
fn respects_current_reading_and_preedit() {
    let mut s = Session::new(dict());
    choose(&mut s, "xian", "西安");
    head(&mut s, "xian", "西安");
    assert_eq!(s.full_preedit(), "xi an");
    s.set_fuzzy(FuzzyConfig {
        l_n: true,
        ..Default::default()
    });
    choose(&mut s, "ni", "里");
    head(&mut s, "ni", "里");
    s.set_fuzzy(FuzzyConfig::default());
    assert!(!s.all_candidates().iter().any(|c| c.text == "里"));
    s.set_fuzzy(FuzzyConfig {
        l_n: true,
        ..Default::default()
    });
    head(&mut s, "ni", "里");
}

#[test]
fn preferred_chinese_survives_filters_and_traditional_display() {
    let mut aux = AuxAssets::empty();
    aux.english.push_test_entry("zhongguo", "CN", 5000, true);
    aux.pinned_cands
        .insert("zhongguo".into(), vec!["钟国".into()]);
    let mut s = Session::full(
        dict(),
        None,
        Arc::new(aux),
        Default::default(),
        Default::default(),
        Default::default(),
    );
    head(&mut s, "zhongguo", "CN");
    s.set_option("traditionalization", true);
    choose(&mut s, "zhongguo", "中國");
    head(&mut s, "zhongguo", "中國");
    s.set_option("traditionalization", false);
    head(&mut s, "zhongguo", "中国");
}

#[test]
fn survives_wal_snapshot_and_deletion_without_exporting_raw_input() {
    let path = std::env::temp_dir().join(format!(
        "heng-selection-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let open = || Arc::new(RwLock::new(UserDb::open(&path, "rime_ice").unwrap()));
    {
        let mut s = session(open());
        choose(&mut s, "nh", "拟好");
        choose(&mut s, "nih", "拟好");
        choose(&mut s, "yishi", "医师");
        choose(&mut s, "yishi", "意识");
    }
    {
        let db = open();
        let mut s = session(db.clone());
        head(&mut s, "nh", "拟好");
        head(&mut s, "yishi", "意识");
        let export = path.join("rime_ice.userdb.txt");
        let mut db = db.write().unwrap();
        db.flush().unwrap();
        db.export_rime_userdb_txt(&export).unwrap();
        assert!(!std::fs::read_to_string(export)
            .unwrap()
            .contains("#@heng_last"));
    }
    {
        let mut s = session(open());
        head(&mut s, "nh", "拟好");
        head(&mut s, "yishi", "意识");
        head(&mut s, "nih", "拟好");
        assert!(s.delete_candidate_global(0));
    }
    {
        let db = open();
        // 另一编码重新学回同一词，也不应复活已删除的置顶偏好。
        db.write().unwrap().record_commit(&ids("ni hao"), "拟好");
        let mut s = session(db);
        head(&mut s, "nh", "你好");
        head(&mut s, "nih", "你好");
        head(&mut s, "yishi", "意识");
    }
    std::fs::remove_dir_all(path).unwrap();
}

fn commit_word(s: &mut Session, code: &str, text: &str) {
    s.push_str(code);
    assert_eq!(s.select_candidate(index(s, text)).as_deref(), Some(text));
}

#[test]
fn next_word_is_local_persistent_and_never_claims_an_idle_key() {
    let path = std::env::temp_dir().join(format!(
        "heng-next-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let open = || Arc::new(RwLock::new(UserDb::open(&path, "rime_ice").unwrap()));
    {
        let db = open();
        let mut s = session(db.clone());
        for round in 0..2 {
            commit_word(&mut s, "zhongguo", "中国");
            if round == 0 {
                assert!(s.next_words().is_empty());
            } else {
                assert_eq!(s.next_words(), ["医师"]);
            }
            commit_word(&mut s, "yishi", "医师");
            s.clear();
        }
        // 同码改选不影响中国→医师的联想，点选联想也不改写首选。
        commit_word(&mut s, "yishi", "意识");
        let db = db.read().unwrap();
        assert_eq!(db.tick(), 5);
        assert_eq!(db.get_entry(&ids("yi shi"), "医师").unwrap().commits, 2);
        assert!(db.get_entry(&ids("zhong guo yi shi"), "中国医师").is_none());
        assert!(db.bigram_bonus("中国", "医师") > 1.0);
        assert_eq!(db.bigram_bonus("医师", "中国"), 0.0);
    }
    for _ in 0..2 {
        // 第一轮重放 WAL，第二轮读快照。
        let db = open();
        let mut s = session(db.clone());
        assert!(s.next_words().is_empty());
        commit_word(&mut s, "zhongguo", "中国");
        assert_eq!(s.next_words(), ["医师"]);
        assert!(s.all_candidates().is_empty());
        assert!(!s.is_composing());
        assert!(!s.commit_composition());
        assert!(!s.process_key(XK_SPACE, 0));
        assert!(s.take_commit().is_none());
        assert!(!s.select_next_word(0));
        commit_word(&mut s, "zhongguo", "中国");
        assert_eq!(s.next_words(), ["医师"]);
        assert!(!s.select_next_word(1));
        assert!(s.select_next_word(0));
        assert_eq!(s.take_commit().as_deref(), Some("医师"));
        assert!(!s.select_next_word(0));
        head(&mut s, "yishi", "意识");
        let export = path.join("cloud.userdb.txt");
        let mut db = db.write().unwrap();
        db.flush().unwrap();
        db.export_rime_userdb_txt(&export).unwrap();
        let txt = std::fs::read_to_string(export).unwrap();
        assert!(!txt.contains("#@heng_next"));
        assert!(!txt.contains("#@heng_bg"));
    }
    {
        let db = open();
        let mut s = session(db.clone());
        commit_word(&mut s, "zhongguo", "中国");
        assert_eq!(s.next_words(), ["医师"]);
        db.write().unwrap().delete_entry(&ids("yi shi"), "医师");
        assert!(!s.select_next_word(0));
        assert!(s.next_words().is_empty());
    }
    assert_eq!(open().read().unwrap().bigram_bonus("中国", "医师"), 0.0);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn context_does_not_cross_sessions_cancellation_or_scheme_changes() {
    let db = Arc::new(RwLock::new(UserDb::new_memory()));
    let mut s = session(db.clone());
    let mut other = session(db.clone());
    commit_word(&mut s, "zhongguo", "中国");
    commit_word(&mut other, "nihao", "你好");
    s.push_str("ni");
    s.clear();
    commit_word(&mut s, "nihao", "你好");
    s.set_scheme(InputScheme::T9);
    s.set_scheme(InputScheme::Quanpin);
    commit_word(&mut s, "zhongguo", "中国");
    s.set_option("ascii_mode", true);
    s.set_option("ascii_mode", false);
    commit_word(&mut s, "nihao", "你好");
    let db = db.read().unwrap();
    assert_eq!(db.bigram_bonus("中国", "你好"), 0.0);
    assert_eq!(db.bigram_bonus("你好", "中国"), 0.0);
}

#[test]
fn exact_custom_phrases_precede_recent_pinyin_and_never_train_it() {
    let mut s = Session::new(dict());
    choose(&mut s, "yishi", "医师");
    let mut aux = AuxAssets::empty();
    aux.custom_phrases.insert(
        "yishi".to_owned(),
        vec![("demo@example.org".into(), 200), ("123456".into(), 100)],
    );
    s.set_aux(Arc::new(aux));
    s.push_str("yishi");
    let items = s.all_candidates();
    assert_eq!(items[0].text, "demo@example.org");
    assert_eq!(items[1].text, "123456");
    assert_eq!(items[2].text, "医师");
    assert_eq!(s.select_candidate(0).as_deref(), Some("demo@example.org"));
    assert!(s.next_words().is_empty());
    s.set_aux(Arc::new(AuxAssets::empty()));
    head(&mut s, "yishi", "医师");
}

#[test]
fn repeated_pairs_outrank_newer_single_use_pairs() {
    let mut s = session(Arc::new(RwLock::new(UserDb::new_memory())));
    for (code, word) in [("nihao", "你好"), ("nihao", "你好"), ("yishi", "医师"), ("hao", "好")] {
        s.clear();
        commit_word(&mut s, "zhongguo", "中国");
        commit_word(&mut s, code, word);
    }
    s.clear();
    commit_word(&mut s, "zhongguo", "中国");
    assert_eq!(s.next_words(), ["你好", "好", "医师"]);
}
