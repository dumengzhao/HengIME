//! `heng-engine-cli` — 离线编译雾凇 `.hdict`、交互查询与性能/准确率基准测试工具。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use heng_engine::{
    compile_rime_ice_dir, decode, CompileOptions, DecodeOptions, Dict, FuzzyConfig, Session,
    SyllabifyOptions, SyllableGraph,
};

fn usage() {
    eprintln!(
        "Usage:
  heng-engine-cli compile <rime-shared-dir> <out.hdict> [--mobile] [--no-rare]
  heng-engine-cli query <dict.hdict> <pinyin> [--fuzzy] [--typo] [--top N]
  heng-engine-cli bench <dict.hdict> [--fuzzy] [--typo] [--iters N]
  heng-engine-cli bench-seq <dict.hdict> <seq> [n] [--fuzzy]"
    );
}

struct BenchCase {
    input: &'static str,
    expected: &'static str,
    category: &'static str,
}

const BENCH_CASES: &[BenchCase] = &[
    // 常用词组
    BenchCase { input: "nihao", expected: "你好", category: "common" },
    BenchCase { input: "zhongguo", expected: "中国", category: "common" },
    BenchCase { input: "zhongguoren", expected: "中国人", category: "common" },
    BenchCase { input: "shurufa", expected: "输入法", category: "common" },
    BenchCase { input: "rengongzhineng", expected: "人工智能", category: "common" },
    BenchCase { input: "chengxuyuan", expected: "程序员", category: "common" },
    BenchCase { input: "kaifazhe", expected: "开发者", category: "common" },
    BenchCase { input: "beijing", expected: "北京", category: "common" },
    BenchCase { input: "shanghai", expected: "上海", category: "common" },
    BenchCase { input: "buhaoyisi", expected: "不好意思", category: "common" },
    // 长句整句拼装
    BenchCase { input: "jintiantianqizhenhao", expected: "今天天气真好", category: "sentence" },
    BenchCase { input: "woshizhongguoren", expected: "我是中国人", category: "sentence" },
    BenchCase { input: "womenyiqiquchifanba", expected: "我们一起去吃饭吧", category: "sentence" },
    BenchCase { input: "zhegeshurufazhenhaoyong", expected: "这个输入法真好用", category: "sentence" },
    BenchCase { input: "xianzaiyijinghenwanle", expected: "现在已经很晚了", category: "sentence" },
    BenchCase { input: "mingtianshangwukaihui", expected: "明天上午开会", category: "sentence" },
    BenchCase { input: "qingwenzenmezou", expected: "请问怎么走", category: "sentence" },
    BenchCase { input: "wodepengyou", expected: "我的朋友", category: "sentence" },
    BenchCase { input: "ganxienindebangzhu", expected: "感谢您的帮助", category: "sentence" },
    BenchCase { input: "yigexindekaishi", expected: "一个新的开始", category: "sentence" },
    // 切分歧义
    BenchCase { input: "xian", expected: "先", category: "ambig" },
    BenchCase { input: "xi'an", expected: "西安", category: "ambig" },
    BenchCase { input: "fangan", expected: "方案", category: "ambig" },
    BenchCase { input: "fang'an", expected: "方案", category: "ambig" },
    BenchCase { input: "fan'gan", expected: "反感", category: "ambig" },
    BenchCase { input: "jine", expected: "金额", category: "ambig" },
    BenchCase { input: "pingan", expected: "平安", category: "ambig" },
    BenchCase { input: "haiou", expected: "海鸥", category: "ambig" },
    // 简拼
    BenchCase { input: "zgr", expected: "中国人", category: "abbrev" },
    BenchCase { input: "wsm", expected: "为什么", category: "abbrev" },
    BenchCase { input: "nh", expected: "你好", category: "abbrev" },
    BenchCase { input: "wm", expected: "我们", category: "abbrev" },
    BenchCase { input: "rmb", expected: "人民币", category: "abbrev" },
    BenchCase { input: "bhys", expected: "不好意思", category: "abbrev" },
    BenchCase { input: "srf", expected: "输入法", category: "abbrev" },
    BenchCase { input: "sh", expected: "上海", category: "abbrev" },
    // 半拼（打字中途）
    BenchCase { input: "nih", expected: "你好", category: "prefix" },
    BenchCase { input: "zhongg", expected: "中国", category: "prefix" },
    BenchCase { input: "renm", expected: "人民", category: "prefix" },
    BenchCase { input: "jint", expected: "今天", category: "prefix" },
];

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        usage();
        std::process::exit(1);
    }

    match args[0].as_str() {
        "compile" => cmd_compile(&args[1..]),
        "query" => cmd_query(&args[1..]),
        "bench" => cmd_bench(&args[1..]),
        "bench-seq" => cmd_bench_seq(&args[1..]),
        _ => {
            usage();
            std::process::exit(1);
        }
    }
}

fn cmd_compile(args: &[String]) {
    if args.len() < 2 {
        usage();
        std::process::exit(1);
    }
    let rime_shared = PathBuf::from(&args[0]);
    let out_path = PathBuf::from(&args[1]);
    let mut opts = CompileOptions::default();
    for a in &args[2..] {
        match a.as_str() {
            "--mobile" => opts.include_tencent = false,
            "--no-rare" => opts.include_rare = false,
            other => {
                eprintln!("Unknown flag: {other}");
                std::process::exit(1);
            }
        }
    }

    let stats = compile_rime_ice_dir(&rime_shared, &out_path, &opts).unwrap_or_else(|e| {
        eprintln!("compile failed: {e}");
        std::process::exit(1);
    });

    let t_open = Instant::now();
    let dict = Dict::open(&out_path).unwrap_or_else(|e| {
        eprintln!("verify open failed: {e}");
        std::process::exit(1);
    });
    let open_us = t_open.elapsed().as_micros();

    println!(
        "Compiled {} -> {}",
        rime_shared.display(),
        out_path.display()
    );
    println!("  files_loaded       : {}", stats.files_loaded);
    println!("  raw_lines          : {}", stats.raw_lines);
    println!("  inserted_entries   : {}", stats.inserted_entries);
    println!("  skipped_duplicates : {}", stats.skipped_duplicates);
    println!("  skipped_invalid    : {}", stats.skipped_invalid);
    println!("  unique_strings     : {}", stats.unique_strings);
    println!("  trie_nodes         : {}", stats.node_count);
    println!("  compressed_tails   : {}", stats.compressed_tail_syls);
    println!("  total_weight       : {}", stats.total_weight);
    println!(
        "  file_size          : {:.2} MB ({} bytes)",
        stats.output_bytes as f64 / (1024.0 * 1024.0),
        stats.output_bytes
    );
    println!("  compile_time       : {} ms", stats.elapsed_ms);
    println!(
        "  mmap_open_time     : {} us (verified {} entries)",
        open_us,
        dict.header().entry_count
    );
}

fn cmd_query(args: &[String]) {
    if args.len() < 2 {
        usage();
        std::process::exit(1);
    }
    let dict_path = PathBuf::from(&args[0]);
    let pinyin = &args[1];
    let mut fuzzy = FuzzyConfig::default();
    let mut enable_typo = false;
    let mut top = 10usize;

    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--fuzzy" => fuzzy = FuzzyConfig::heng_default(),
            "--typo" => enable_typo = true,
            "--top" => {
                i += 1;
                if let Some(v) = args.get(i).and_then(|s| s.parse().ok()) {
                    top = v;
                }
            }
            other => {
                eprintln!("Unknown flag: {other}");
                std::process::exit(1);
            }
        }
        i += 1;
    }

    let t_open = Instant::now();
    let dict = Dict::open(&dict_path).unwrap_or_else(|e| {
        eprintln!("open failed: {e}");
        std::process::exit(1);
    });
    let open_us = t_open.elapsed().as_micros();

    let syl_opts = SyllabifyOptions {
        fuzzy,
        enable_abbrev: true,
        enable_typo,
    };
    let dec_opts = DecodeOptions {
        max_candidates: top,
        ..Default::default()
    };

    let t0 = Instant::now();
    let graph = SyllableGraph::build(pinyin, syl_opts);
    let res = decode(&dict, &graph, dec_opts);
    let dt_us = t0.elapsed().as_micros();

    println!(
        "input={:?} preedit={:?} open={}us query={}us",
        pinyin, res.preedit, open_us, dt_us
    );
    for (idx, c) in res.candidates.iter().take(top).enumerate() {
        println!(
            "  {:2}. {:<16} (score={:7.2}, len={}, kind={:?})",
            idx + 1,
            c.text,
            c.score,
            c.consumed_bytes,
            c.kind
        );
    }
}

fn cmd_bench(args: &[String]) {
    if args.is_empty() {
        usage();
        std::process::exit(1);
    }
    let dict_path = PathBuf::from(&args[0]);
    let mut fuzzy = FuzzyConfig::default();
    let mut enable_typo = false;
    let mut iters = 20usize;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--fuzzy" => fuzzy = FuzzyConfig::heng_default(),
            "--typo" => enable_typo = true,
            "--iters" => {
                i += 1;
                if let Some(v) = args.get(i).and_then(|s| s.parse().ok()) {
                    iters = v;
                }
            }
            other => {
                eprintln!("Unknown flag: {other}");
                std::process::exit(1);
            }
        }
        i += 1;
    }

    let t_open = Instant::now();
    let dict = Dict::open(&dict_path).unwrap_or_else(|e| {
        eprintln!("open failed: {e}");
        std::process::exit(1);
    });
    let open_us = t_open.elapsed().as_micros();

    let syl_opts = SyllabifyOptions {
        fuzzy,
        enable_abbrev: true,
        enable_typo,
    };
    let dec_opts = DecodeOptions {
        max_candidates: 20,
        ..Default::default()
    };

    // 预热一次以排除首次缺页中断影响（同时测量首次冷查耗时）
    let mut cold_us_list = Vec::with_capacity(BENCH_CASES.len());
    let mut top1_hits = 0usize;
    let mut top5_hits = 0usize;

    println!(
        "{:<26} {:<8} {:<16} {:<16} {:>6} {:>8}",
        "INPUT", "CAT", "EXPECTED", "TOP1", "RANK", "COLD_US"
    );
    println!("{}", "-".repeat(86));

    for tc in BENCH_CASES {
        let t0 = Instant::now();
        let g = SyllableGraph::build(tc.input, syl_opts);
        let res = decode(&dict, &g, dec_opts);
        let cold_us = t0.elapsed().as_micros();
        cold_us_list.push(cold_us);

        let top1 = res
            .candidates
            .first()
            .map(|c| c.text.as_str())
            .unwrap_or("<none>");
        let rank = res
            .candidates
            .iter()
            .position(|c| c.text == tc.expected)
            .map(|i| i + 1);
        if rank == Some(1) {
            top1_hits += 1;
        }
        if rank.is_some_and(|r| r <= 5) {
            top5_hits += 1;
        }
        let rank_str = match rank {
            Some(r) => format!("#{r}"),
            None => "MISS".to_string(),
        };
        println!(
            "{:<26} {:<8} {:<16} {:<16} {:>6} {:>6}us",
            tc.input, tc.category, tc.expected, top1, rank_str, cold_us
        );
    }

    // 热查延迟分布（每用例跑 iters 轮，模拟真实打字热缓存状态）
    let mut warm_ns: Vec<u128> = Vec::with_capacity(BENCH_CASES.len() * iters);
    for _ in 0..iters {
        for tc in BENCH_CASES {
            let t0 = Instant::now();
            let g = SyllableGraph::build(tc.input, syl_opts);
            let res = decode(&dict, &g, dec_opts);
            std::hint::black_box(res);
            warm_ns.push(t0.elapsed().as_nanos());
        }
    }
    warm_ns.sort_unstable();

    // 逐键输入延迟（模拟 `heng-cli bench`：每个按键重算一次）
    let typing_corpus = [
        "jintiantianqizhenhao",
        "woshizhongguoren",
        "zhegeshurufazhenhaoyong",
        "rengongzhineng",
        "womenyiqiquchifanba",
    ];
    let mut key_ns: Vec<u128> = Vec::new();
    for _ in 0..iters {
        for s in typing_corpus {
            for len in 1..=s.len() {
                let prefix = &s[..len];
                let t0 = Instant::now();
                let g = SyllableGraph::build(prefix, syl_opts);
                let res = decode(&dict, &g, dec_opts);
                std::hint::black_box(res);
                key_ns.push(t0.elapsed().as_nanos());
            }
        }
    }
    key_ns.sort_unstable();

    let mean_warm_us = (warm_ns.iter().sum::<u128>() as f64) / (warm_ns.len() as f64) / 1000.0;
    let p50_warm_us = warm_ns[warm_ns.len() / 2] as f64 / 1000.0;
    let p95_warm_us = warm_ns[(warm_ns.len() * 95) / 100] as f64 / 1000.0;
    let p99_warm_us = warm_ns[(warm_ns.len() * 99) / 100] as f64 / 1000.0;

    let mean_key_us = (key_ns.iter().sum::<u128>() as f64) / (key_ns.len() as f64) / 1000.0;
    let p50_key_us = key_ns[key_ns.len() / 2] as f64 / 1000.0;
    let p95_key_us = key_ns[(key_ns.len() * 95) / 100] as f64 / 1000.0;

    println!("{}", "-".repeat(86));
    println!(
        "Dict: {:.2} MB | {} entries | {} nodes | mmap_open={} us",
        dict.byte_len() as f64 / (1024.0 * 1024.0),
        dict.header().entry_count,
        dict.header().node_count,
        open_us
    );
    println!(
        "Accuracy ({} cases): Top-1 = {}/{} ({:.1}%) | Top-5 = {}/{} ({:.1}%)",
        BENCH_CASES.len(),
        top1_hits,
        BENCH_CASES.len(),
        top1_hits as f64 * 100.0 / BENCH_CASES.len() as f64,
        top5_hits,
        BENCH_CASES.len(),
        top5_hits as f64 * 100.0 / BENCH_CASES.len() as f64
    );
    println!(
        "Full-query latency (warm, {} runs): mean={:.1} us | p50={:.1} us | p95={:.1} us | p99={:.1} us",
        warm_ns.len(),
        mean_warm_us,
        p50_warm_us,
        p95_warm_us,
        p99_warm_us
    );
    println!(
        "Per-keystroke latency (warm, {} keys): mean={:.1} us | p50={:.1} us | p95={:.1} us",
        key_ns.len(),
        mean_key_us,
        p50_key_us,
        p95_key_us
    );
}

/// 与 `heng-cli bench <seq> [n]` 完全同口径：每次清空会话后逐键输入整个序列并拉取上下文。
fn cmd_bench_seq(args: &[String]) {
    if args.len() < 2 {
        usage();
        std::process::exit(1);
    }
    let dict_path = PathBuf::from(&args[0]);
    let seq = &args[1];
    let mut n = 200usize;
    let mut fuzzy = FuzzyConfig::default();

    for a in &args[2..] {
        if a == "--fuzzy" {
            fuzzy = FuzzyConfig::heng_default();
        } else if let Ok(v) = a.parse::<usize>() {
            n = v;
        }
    }

    let dict = Arc::new(Dict::open(&dict_path).unwrap_or_else(|e| {
        eprintln!("open failed: {e}");
        std::process::exit(1);
    }));
    let mut sess = Session::with_options(
        dict,
        SyllabifyOptions {
            fuzzy,
            enable_abbrev: true,
            enable_typo: false,
        },
        DecodeOptions {
            max_candidates: 10,
            ..Default::default()
        },
    );

    // 预热
    for ch in seq.chars() {
        sess.push_char(ch);
    }
    let _ = sess.context();
    sess.clear();

    let mut samples = Vec::with_capacity(n);
    for _ in 0..n {
        sess.clear();
        let t0 = Instant::now();
        for ch in seq.chars() {
            sess.push_char(ch);
        }
        let ctx = sess.context();
        std::hint::black_box(ctx);
        samples.push(t0.elapsed().as_nanos());
    }
    samples.sort_unstable();
    let avg = (samples.iter().sum::<u128>() as f64) / (n as f64) / 1000.0;
    let min = samples[0] as f64 / 1000.0;
    let p95 = samples[(n * 95) / 100] as f64 / 1000.0;
    let max = samples[n - 1] as f64 / 1000.0;

    println!("seq={seq:?} n={n} avg={avg:.2} us min={min:.2} us p95={p95:.2} us max={max:.2} us");
}
