use std::sync::Arc;

use heng_engine::{
    decode, lookup_syllable, DecodeOptions, Dict, DictBuilder, FuzzyConfig, Session, SyllableGraph,
};

fn dict(entries: &[(&str, &str, u32)]) -> Arc<Dict> {
    let mut builder = DictBuilder::new();
    for &(py, word, weight) in entries {
        let syls: Vec<_> = py
            .split_whitespace()
            .map(|s| lookup_syllable(s).unwrap())
            .collect();
        builder.add_entry(&syls, word, weight, 0);
    }
    Arc::new(Dict::from_bytes(builder.build_bytes().0).unwrap())
}

#[test]
fn exact_syllable_beats_fuzzy_but_explicit_choice_wins() {
    let mut s = Session::new(dict(&[("li", "里", 20_000_000), ("ni", "你", 1_000_000)]));
    s.set_fuzzy(FuzzyConfig::heng_default());
    s.push_str("ni");
    assert_eq!(s.all_candidates()[0].text, "你");
    assert_eq!(s.select_candidate(1).as_deref(), Some("里"));
    s.push_str("ni");
    assert_eq!(s.all_candidates()[0].text, "里");
}

#[test]
fn retroflex_prefix_leaves_space_for_two_initials_before_cutoff() {
    let d = dict(&[
        ("shi", "是", 30_000_000),
        ("shuo", "说", 12_000_000),
        ("shang", "上", 10_000_000),
        ("sheng", "生", 9_000_000),
        ("shi", "时", 8_000_000),
        ("shi hou", "时候", 503_000),
        ("shang hai", "上海", 502_000),
    ]);
    let graph = SyllableGraph::build("sh", Default::default());
    let result = decode(
        &d,
        &graph,
        DecodeOptions {
            max_candidates: 4,
            ..Default::default()
        },
    );
    let words: Vec<_> = result.candidates.iter().map(|c| c.text.as_str()).collect();
    assert_eq!(words, ["是", "说", "时候", "上海"]);
}

#[test]
fn confirmed_context_disambiguates_until_the_user_chooses_otherwise() {
    let mut s = Session::new(dict(&[
        ("de", "的", 900_000_000),
        ("you dian", "有点", 500_000),
        ("man", "满", 1_200_000),
        ("man", "慢", 800_000),
        ("you dian man", "有点慢", 6500),
    ]));
    s.push_str("man");
    assert_eq!(s.all_candidates()[0].text, "满");
    s.clear();
    for expected in ["慢", "满"] {
        s.push_str("youdianman");
        let prefix = s
            .all_candidates()
            .iter()
            .position(|c| c.text == "有点")
            .unwrap();
        assert_eq!(s.select_candidate(prefix), None);
        assert_eq!(s.all_candidates()[0].text, expected);
        let full = s
            .all_candidates()
            .iter()
            .position(|c| c.text == "满")
            .unwrap();
        assert_eq!(s.select_candidate(full).as_deref(), Some("有点满"));
    }
}

#[test]
fn long_sentence_keeps_fifth_homophone_until_the_following_word() {
    let d = dict(&[
        ("jin tian", "今天", 2_000_000),
        ("yi shi", "一是", 800_000),
        ("yi shi", "意识", 750_000),
        ("yi shi", "仪式", 700_000),
        ("yi shi", "一时", 650_000),
        ("yi shi", "医师", 600_000),
        ("shang ban", "上班", 900_000),
        ("yi shi shang ban", "医师上班", 5_000),
    ]);
    // 只允许两音节的词，四字短语仅提供搭配分，不能直接命中。
    let opts = DecodeOptions {
        max_word_syllables: 2,
        ..Default::default()
    };
    let graph = SyllableGraph::build("jintianyishishangban", Default::default());
    let result = decode(&d, &graph, opts);
    assert_eq!(result.candidates[0].text, "今天医师上班");
    assert_eq!(
        result.candidates[0].kind,
        heng_engine::CandidateKind::Sentence
    );
    assert_eq!(result.candidates[0].syls.len(), 6);
    assert_eq!(
        result
            .candidates
            .iter()
            .filter(|c| c.kind == heng_engine::CandidateKind::Sentence)
            .count(),
        4
    );
    assert!(result.candidates.iter().any(|c| c.text == "今天"));
}

#[test]
fn context_crosses_commits_but_not_boundaries_or_an_explicit_preference() {
    use heng_engine::session::{MOD_RELEASE, XK_BACKSPACE, XK_LEFT, XK_RETURN, XK_SPACE};
    let d = dict(&[
        ("de", "的", 900_000_000),
        ("you dian", "有点", 500_000),
        ("man", "满", 1_200_000),
        ("man", "慢", 800_000),
        ("you dian man", "有点慢", 6500),
    ]);
    let mut s = Session::new(d.clone());
    let commit_prefix = |s: &mut Session| {
        s.push_str("youdian");
        assert!(s.process_key(XK_SPACE, 0));
        assert_eq!(s.take_commit().as_deref(), Some("有点"));
        s.process_key(XK_SPACE, MOD_RELEASE);
    };
    for key in [
        XK_SPACE,
        XK_LEFT,
        XK_RETURN,
        XK_BACKSPACE,
        '1' as i32,
        ',' as i32,
    ] {
        commit_prefix(&mut s);
        s.process_key(key, 0);
        s.take_commit();
        s.push_str("man");
        assert_eq!(s.all_candidates()[0].text, "满");
        s.clear();
    }
    s.push_str("youdian");
    assert!(s.process_key(',' as i32, 0));
    assert_eq!(s.take_commit().as_deref(), Some("有点，"));
    s.push_str("man");
    assert_eq!(s.all_candidates()[0].text, "满");
    s.clear();

    commit_prefix(&mut s);
    s.push_str("man");
    assert_eq!(s.all_candidates()[0].text, "慢");
    let idx = s
        .all_candidates()
        .iter()
        .position(|c| c.text == "满")
        .unwrap();
    assert_eq!(s.select_candidate(idx).as_deref(), Some("满"));
    commit_prefix(&mut s);
    s.push_str("man");
    assert_eq!(s.all_candidates()[0].text, "满");
}

#[test]
fn learned_pair_also_helps_when_the_next_code_is_new() {
    let mut s = Session::new(dict(&[
        ("de", "的", 900_000_000),
        ("men zhen", "门诊", 900_000),
        ("yi shi", "一是", 2_000_000),
        ("yi shi", "医师", 10_000),
    ]));
    for _ in 0..2 {
        s.push_str("menzhen");
        assert_eq!(s.select_candidate(0).as_deref(), Some("门诊"));
        s.push_str("yishi");
        let i = s
            .all_candidates()
            .iter()
            .position(|c| c.text == "医师")
            .unwrap();
        assert_eq!(s.select_candidate(i).as_deref(), Some("医师"));
        s.clear();
    }
    // 从未选过半拼 yish，排除同码置顶和单独调频的影响。
    s.push_str("yish");
    assert_eq!(s.all_candidates()[0].text, "一是");
    s.clear();
    s.push_str("menzhen");
    assert_eq!(s.select_candidate(0).as_deref(), Some("门诊"));
    s.push_str("yish");
    assert_eq!(s.all_candidates()[0].text, "医师");
}
