use heng_engine::{
    decode, decode_with_user, lookup_syllable, AuxAssets, DecodeOptions, Dict, DictBuilder,
    EdgeKind, Session, SyllabifyOptions, SyllableGraph, SyllableId, UserDb,
};
use std::sync::{Arc, RwLock};

fn ids(py: &str) -> Vec<SyllableId> {
    py.split_ascii_whitespace()
        .map(|s| lookup_syllable(s).unwrap())
        .collect()
}

fn dict() -> Dict {
    let mut builder = DictBuilder::new();
    // 补全词的分数刻意高于精确词，以检查首选保护。
    for (py, word, weight) in [
        ("bei ji", "北极", 100),
        ("bei jing", "北京", 1_200_000),
        ("bei jing", "背景", 300_000),
        ("bei jiao", "北郊", 60_000),
        ("jing", "京", 200_000),
        ("ji", "集", 20_000),
        ("wo", "我", 100_000),
        ("ren gong zhi neng", "人工智能", 500_000),
        ("ren gong zhi ne", "人工智呢", 100),
    ] {
        builder.add_entry(&ids(py), word, weight, 0);
    }
    Dict::from_bytes(builder.build_bytes().0).unwrap()
}

#[test]
fn exact_head_survives_and_tail_completion_uses_real_reading() {
    let d = dict();
    for input in ["beiji", "bei'ji"] {
        let g = SyllableGraph::build(input, Default::default());
        let out = decode(&d, &g, Default::default());
        assert_eq!(out.preedit, "bei ji");
        assert_eq!(out.candidates[0].text, "北极");
        let bj = &out.candidates[1];
        assert_eq!(bj.text, "北京");
        assert_eq!(bj.syls, ids("bei jing"));
        assert_eq!(bj.consumed_bytes, input.len());
        assert_eq!(out.candidates[2].text, "背景");
        assert!(!out.candidates.iter().any(|c| c.text == "北郊"));
        for cap in 0..=3 {
            let limited = decode(
                &d,
                &g,
                DecodeOptions {
                    max_candidates: cap,
                    ..Default::default()
                },
            );
            assert_eq!(limited.candidates.len(), cap);
            assert_eq!(limited.preedit, "bei ji");
        }
    }
}

#[test]
fn no_new_single_syllable_or_sentence_expansions() {
    let d = dict();
    for input in ["ji", "beiji'"] {
        let g = SyllableGraph::build(input, Default::default());
        assert!(!g
            .edges
            .iter()
            .flatten()
            .any(|e| e.kind == EdgeKind::Completion));
    }
    let opts = SyllabifyOptions {
        enable_abbrev: false,
        ..Default::default()
    };
    let out = decode(&d, &SyllableGraph::build("beiji", opts), Default::default());
    assert!(!out.candidates.iter().any(|c| c.text == "北京"));
    let out = decode(
        &d,
        &SyllableGraph::build("wobeiji", Default::default()),
        Default::default(),
    );
    assert_eq!(out.candidates[0].text, "我北极");
    assert!(!out.candidates.iter().any(|c| c.text == "我北京"));
}

#[test]
fn selecting_then_deleting_completion_respects_user_reading() {
    let db = Arc::new(RwLock::new(UserDb::new_memory()));
    let mut s = Session::full(
        Arc::new(dict()),
        Some(db.clone()),
        Arc::new(AuxAssets::empty()),
        Default::default(),
        Default::default(),
        Default::default(),
    );
    s.push_str("beiji");
    let k = s
        .all_candidates()
        .iter()
        .position(|c| c.text == "北京")
        .unwrap();
    assert_eq!(s.select_candidate(k).as_deref(), Some("北京"));
    {
        let user = db.read().unwrap();
        assert!(user.get_entry(&ids("bei jing"), "北京").is_some());
        assert!(user.get_entry(&ids("bei ji"), "北京").is_none());
    }
    s.push_str("beiji");
    assert_eq!(s.all_candidates()[0].text, "北京");
    assert_eq!(
        s.all_candidates()
            .iter()
            .filter(|c| c.text == "北京")
            .count(),
        1
    );
    let k = s
        .all_candidates()
        .iter()
        .position(|c| c.text == "北京")
        .unwrap();
    assert!(s.delete_candidate_global(k));
    assert!(!s.all_candidates().iter().any(|c| c.text == "北京"));
}

#[test]
fn compressed_tail_and_user_only_completions() {
    let mut b = DictBuilder::new();
    b.add_entry(&ids("ren gong zhi neng"), "人工智能", 500_000, 0);
    let (data, stats) = b.build_bytes();
    assert!(stats.compressed_tail_syls > 0);
    let d = Dict::from_bytes(data).unwrap();
    let g = SyllableGraph::build("rengongzhine", Default::default());
    assert_eq!(
        decode(&d, &g, Default::default()).candidates[0].text,
        "人工智能"
    );
    let mut u = UserDb::new_memory();
    u.record_commit(&ids("bei jin"), "北津");
    let g = SyllableGraph::build("beiji", Default::default());
    let res = decode_with_user(&d, Some(&u), &g, Default::default());
    assert_eq!(res.candidates[0].text, "北津");
    assert_eq!(res.candidates[0].syls, ids("bei jin"));
}
