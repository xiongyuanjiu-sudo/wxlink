//! 手动性能基准（不进默认 CI，防机器负载抖动误判）。
//!
//! 运行：`cmd /c "build.bat test -p wxlink-assistant --test perf_bench -- --ignored --nocapture"`
//! 用途：每次改 context_builder / estimate_tokens / 规则匹配 / think 剥离后对比吞吐变化。

use std::time::Instant;

use wxlink_assistant::context::estimate_tokens;
use wxlink_assistant::context_builder::{
    build as build_context, BuilderConfig, ContextItem, ContextRequest, MessageKey, Speaker,
    StateBlockInput,
};
use wxlink_assistant::reply_style::strip_think_blocks;
use wxlink_assistant::{rules::RuleSet, BotConfig};

fn make_items(n: usize, batch_start: usize) -> Vec<ContextItem> {
    (0..n)
        .map(|i| {
            let is_self = i % 3 == 1;
            let sp = if is_self {
                Speaker::new(None, "我")
            } else {
                // 故意放两个同名不同 wxid 触发编号消歧路径
                let wx = if i % 7 == 0 { "wxid_dup_a" } else { "wxid_main" };
                Speaker::new(Some(wx.to_string()), if i % 7 == 0 { "重名群友" } else { "阿哲" })
            };
            let text = format!(
                "第 {i} 条聊天内容 今天工作挺忙的先回去吃口饭再说，代码那边的 bug 我晚点看一下 ({})",
                i % 17
            );
            let mut it = ContextItem::new(
                MessageKey::new("message_0.db", "Msg_bench", i.to_string()),
                sp,
                is_self,
                text,
                1_800_000_000 - (n - i) as i64 * 12,
            )
            .with_quote(format!("前文引用片段 {}", i.wrapping_sub(1)))
            .with_mentioned_me(i >= batch_start && i % 2 == 0);
            it.key.local_id = i.to_string();
            it
        })
        .collect()
}

#[test]
#[ignore = "性能基准：手动 --ignored 运行"]
fn bench_context_builder_budget_loops() {
    let all = make_items(360, 352);
    let history = &all[..352];
    let batch = &all[352..];
    let st = StateBlockInput {
        nickname: "小哲".into(),
        mood: "现在心情还行，略有点懒".into(),
        intimacy: "熟人".into(),
        memories: (0..25)
            .map(|i| format!("对方喜欢的东西编号 {i}：登山、摄影、喝咖啡不加糖"))
            .collect(),
    };

    for (label, max_tokens, loops) in [
        ("紧预算 12000（强制大量丢背景）", 12_000usize, 200usize),
        ("极紧预算 3000（深度收口循环）", 3_000usize, 200usize),
        ("宽松预算 150000（无丢弃）", 150_000usize, 200usize),
    ] {
        let cfg = BuilderConfig {
            max_tokens,
            recent_full: 12,
            max_message_chars: 500,
            now_unix: Some(1_800_000_010),
            ..Default::default()
        };
        // 预热并计算输出黄金指纹（role + content 全序列化哈希，验证优化后输出 100% 不变）
        let warm = build_context(&ContextRequest {
            persona: "你是测试助手，说话简短自然。",
            is_group: true,
            group_title: "性能基准群",
            peer_title: "",
            history,
            batch,
            state: Some(&st),
            cfg: &cfg,
        });
        let mut fp: u64 = 0xcbf2_9ce4_8422_2325;
        let fp_text = format!(
            "{:?}|{:?}|{:?}|{:?}",
            warm.messages, warm.stats, warm.included_keys, warm.system_prompt
        );
        for b in fp_text.bytes() {
            fp ^= b as u64;
            fp = fp.wrapping_mul(0x0000_0100_0000_01b3);
        }

        let t0 = Instant::now();
        let mut checksum = 0usize;
        for _ in 0..loops {
            let plan = build_context(&ContextRequest {
                persona: "你是测试助手，说话简短自然。",
                is_group: true,
                group_title: "性能基准群",
                peer_title: "",
                history,
                batch,
                state: Some(&st),
                cfg: &cfg,
            });
            checksum = checksum.wrapping_add(plan.stats.tokens);
        }
        let elapsed = t0.elapsed();
        println!(
            "[context_builder] {label}: {} 轮总耗时 {:?}，平均 {:?}/轮，avg_tokens={} fp={:016x}",
            loops,
            elapsed,
            elapsed / loops as u32,
            checksum / loops,
            fp
        );
    }
}

#[test]
#[ignore = "性能基准：手动 --ignored 运行"]
fn bench_estimate_tokens_mixed_large_text() {
    let mut s = String::with_capacity(400_000);
    while s.len() < 400_000 {
        s.push_str(
            "hello world 12345 今天天气不错，我们去公园散步吧！UTF-8 中文与 ASCII 混排测试。 ",
        );
    }
    let t0 = Instant::now();
    let loops = 500usize;
    let mut acc = 0usize;
    for _ in 0..loops {
        acc = acc.wrapping_add(estimate_tokens(&s));
    }
    let el = t0.elapsed();
    println!(
        "[estimate_tokens] {}KB 混排文本 x {} 次: 总 {:?}，单次 {:?}，吞吐 {:.1} MB/s (acc={})",
        s.len() / 1024,
        loops,
        el,
        el / loops as u32,
        (s.len() * loops) as f64 / el.as_secs_f64() / 1_048_576.0,
        acc
    );
}

#[test]
#[ignore = "性能基准：手动 --ignored 运行"]
fn bench_strip_think_blocks() {
    // 多思考块 + 正文长文本（模拟代理把多个 think 段混进 content）
    let think_seg = format!(
        "<think>{}",
        "让我仔细想想这个问题的各种可能性，用户可能想要什么结果。".repeat(80)
    );
    let body_seg = "正常回复内容：我觉得可以先从最简单的方案试起，不用把事情搞复杂。".repeat(100);
    let raw = format!("{think_seg}</think>{body_seg}{think_seg}</think>{body_seg}");
    let plain = body_seg.clone();

    for (label, input) in [("含多段 think", &raw), ("无 think 长文本", &plain)] {
        let loops = 2_000usize;
        let t0 = Instant::now();
        let mut total_len = 0usize;
        for _ in 0..loops {
            total_len += strip_think_blocks(input).len();
        }
        let el = t0.elapsed();
        println!(
            "[strip_think_blocks] {label}（{}KB）x {}: 总 {:?}，单次 {:?} (len_sum={})",
            input.len() / 1024,
            loops,
            el,
            el / loops as u32,
            total_len
        );
    }
}

#[test]
#[ignore = "性能基准：手动 --ignored 运行"]
fn bench_rule_matching_per_message() {
    let mut cfg = BotConfig::default();
    for i in 0..500 {
        cfg.keywords
            .insert(format!("关键词{i}"), format!("回复{i}"));
        cfg.contains
            .insert(format!("包含词{i}"), format!("包含回复{i}"));
    }
    let msgs = [
        "完全普通的日常闲聊消息不会命中任何关键词",
        "关键词250",
        "这句里有包含词180 所以走包含匹配",
    ];

    // 测 RuleSet::for_target 构建成本（当前每次消息/批次都在付这笔构建费）
    let t0 = Instant::now();
    let builds = 2_000usize;
    for _ in 0..builds {
        let r = RuleSet::for_target(&cfg, "wxid_not_in_sessions");
        std::hint::black_box(&r);
    }
    let el_build = t0.elapsed();

    // 测「预编译一次后复用」的纯匹配成本（作为缓存方案的下限对照）
    let r = RuleSet::for_target(&cfg, "wxid_not_in_sessions");
    let t1 = Instant::now();
    let matches = 100_000usize;
    let mut hits = 0usize;
    for i in 0..matches {
        let m = msgs[i % msgs.len()];
        if r.match_exact(m).is_some() || r.match_contains(m).is_some() {
            hits += 1;
        }
    }
    let el_match = t1.elapsed();
    println!(
        "[rules] RuleSet::for_target 构建单次 {:?}；缓存复用后纯匹配单次 {:?} (hits={})",
        el_build / builds as u32,
        el_match / matches as u32,
        hits
    );
}
