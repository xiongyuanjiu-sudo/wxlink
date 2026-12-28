//! 本地回复规则匹配。
//!
//! # 三层匹配，优先级从高到低
//!
//! 1. **精确**：文本完全等于关键词
//! 2. **包含**：文本里出现关键词
//! 3. **兜底**：前面都不中时的固定回复
//!
//! 任何一层没命中就往下走，全都没中返回 `None`（不回）。
//!
//! # 为什么精确要单独一层
//!
//! 关键词 `"在"` 做包含匹配会命中"我在外面"、"现在几点了"等大量无关消息。
//! 精确匹配优先能避免这种误触发 —— 想宽泛匹配就写进 `contains`。

use std::collections::{BTreeMap, HashMap};

use crate::BotConfig;

const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
const EMPTY_NEXT: u32 = u32::MAX;

type Span = (u32, u32);

struct ExactEntry {
    key: Span,
    val: Span,
    next: u32,
}

/// 固定种子的 FNV-1a 64 位哈希，避免标准哈希表随机种子与每桶 String 分配开销。
#[inline]
fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = FNV_OFFSET_BASIS;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

#[inline]
fn push_pool(pool: &mut String, text: &str) -> Span {
    let offset = pool.len() as u32;
    pool.push_str(text);
    (offset, text.len() as u32)
}

/// 池由合法 UTF-8 的 `&str` 切片连续拼接而成，记录的区间必落在字符边界上；
/// 这里仍走 `str::get` 防御性返回切片，杜绝任何越界 panic。
#[inline]
fn pool_str(pool: &str, (offset, len): Span) -> &str {
    let start = offset as usize;
    let Some(end) = start.checked_add(len as usize) else {
        return "";
    };
    pool.get(start..end).unwrap_or("")
}

/// 编译好的规则集。
pub struct RuleSet {
    /// 精确与包含规则共用的字符串池，键值以 (偏移, 长度) 索引，整块一次分配。
    pool: Box<str>,
    /// FNV-1a 哈希 -> `exact_entries` 链表头下标；碰撞桶内沿 `next` 逐字节比对键。
    exact_index: HashMap<u64, u32>,
    #[cfg(test)]
    hash_fn: fn(&[u8]) -> u64,
    exact_entries: Vec<ExactEntry>,
    /// 包含匹配按合并后 BTreeMap 原始键升序排列。
    contains_entries: Vec<(Span, Span)>,
    /// 兜底（保留 `None` 与 `Some("")` 的区别）。
    fallback: Option<String>,
}

impl RuleSet {
    /// 规则条数（诊断用）。
    pub fn stats(&self) -> (usize, usize, bool) {
        (
            self.exact_entries.len(),
            self.contains_entries.len(),
            self.fallback.is_some(),
        )
    }

    pub fn new(cfg: &BotConfig) -> Self {
        Self::from_maps(&cfg.keywords, &cfg.contains, cfg.fallback.clone())
    }

    /// 按发送目标编译规则：会话级 `keywords` / `contains` 叠加在全局上（同键会话胜出），
    /// `fallback` 写了就覆盖全局。
    ///
    /// # 为什么用 BTreeMap 借用合并
    ///
    /// 覆盖按未 trim 的原始键合并；合并后的原始键升序同时决定包含规则优先级，
    /// 以及精确键 trim 后重名时「第一个赢」的顺序。借用切片合并省去键值 String 深拷贝。
    pub fn for_target(cfg: &BotConfig, target: &str) -> Self {
        let Some(s) = cfg.session(target) else {
            return Self::new(cfg);
        };
        let fallback = s.fallback.clone().or_else(|| cfg.fallback.clone());
        if s.keywords.is_empty() && s.contains.is_empty() {
            return Self::from_maps(&cfg.keywords, &cfg.contains, fallback);
        }
        let mut keywords: BTreeMap<&str, &str> = cfg
            .keywords
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        for (k, v) in &s.keywords {
            keywords.insert(k.as_str(), v.as_str());
        }
        let mut contains: BTreeMap<&str, &str> = cfg
            .contains
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        for (k, v) in &s.contains {
            contains.insert(k.as_str(), v.as_str());
        }
        Self::from_borrowed(
            keywords.iter().map(|(k, v)| (*k, *v)),
            contains.iter().map(|(k, v)| (*k, *v)),
            fallback,
        )
    }

    fn from_maps(
        keywords: &BTreeMap<String, String>,
        contains_cfg: &BTreeMap<String, String>,
        fallback: Option<String>,
    ) -> Self {
        Self::from_borrowed(
            keywords.iter().map(|(k, v)| (k.as_str(), v.as_str())),
            contains_cfg.iter().map(|(k, v)| (k.as_str(), v.as_str())),
            fallback,
        )
    }

    fn from_borrowed<'a, KI, CI>(keywords: KI, contains: CI, fallback: Option<String>) -> Self
    where
        KI: Iterator<Item = (&'a str, &'a str)> + Clone,
        CI: Iterator<Item = (&'a str, &'a str)> + Clone,
    {
        Self::from_borrowed_with_hasher(keywords, contains, fallback, fnv1a64)
    }

    // 哈希函数只在测试里注入恒 0 构造长碰撞链；生产路径固定传 fnv1a64。
    fn from_borrowed_with_hasher<'a, KI, CI>(
        keywords: KI,
        contains: CI,
        fallback: Option<String>,
        hash_fn: fn(&[u8]) -> u64,
    ) -> Self
    where
        KI: Iterator<Item = (&'a str, &'a str)> + Clone,
        CI: Iterator<Item = (&'a str, &'a str)> + Clone,
    {
        // 输入键值总字节数是池长的上界（去重只少不多），保证 push_str 期间不扩容。
        let pool_bytes = keywords
            .clone()
            .map(|(k, v)| k.len() + v.len())
            .sum::<usize>()
            + contains
                .clone()
                .map(|(k, v)| k.len() + v.len())
                .sum::<usize>();
        let keyword_bound = keywords.size_hint().0;
        let contains_len = contains.size_hint().0;

        let mut pool = String::with_capacity(pool_bytes);
        let mut exact_index: HashMap<u64, u32> = HashMap::with_capacity(keyword_bound);
        let mut exact_entries: Vec<ExactEntry> = Vec::with_capacity(keyword_bound);
        let mut contains_entries: Vec<(Span, Span)> = Vec::with_capacity(contains_len);

        for (raw_key, val) in keywords {
            let key = raw_key.trim();
            let hash = hash_fn(key.as_bytes());
            let mut exists = false;
            if let Some(mut idx) = exact_index.get(&hash).copied() {
                while idx != EMPTY_NEXT {
                    let Some(entry) = exact_entries.get(idx as usize) else {
                        break;
                    };
                    if pool_str(&pool, entry.key) == key {
                        exists = true;
                        break;
                    }
                    idx = entry.next;
                }
            }
            if exists {
                // BTreeMap 原始键升序下首个 trim 后键已写入，保留首个（or_insert_with 语义）。
                continue;
            }

            let key_span = push_pool(&mut pool, key);
            let val_span = push_pool(&mut pool, val);
            let new_idx = exact_entries.len() as u32;
            let mut next = EMPTY_NEXT;
            if let Some(head) = exact_index.get_mut(&hash) {
                next = *head;
                *head = new_idx;
            } else {
                exact_index.insert(hash, new_idx);
            }
            exact_entries.push(ExactEntry {
                key: key_span,
                val: val_span,
                next,
            });
        }

        for (key, val) in contains {
            let key_span = push_pool(&mut pool, key);
            let val_span = push_pool(&mut pool, val);
            contains_entries.push((key_span, val_span));
        }

        Self {
            pool: pool.into_boxed_str(),
            exact_index,
            #[cfg(test)]
            hash_fn,
            exact_entries,
            contains_entries,
            fallback,
        }
    }

    /// 匹配一条消息，返回要回复的文本（含兜底）。
    ///
    /// # 为什么留着（运行时代码已不用它）
    ///
    /// 运行时回复走 `Responder`（规则 -> LLM -> 兜底），这里的分层在这里
    /// 用不上。但这个方法**完整表达了"三层规则"的语义**，是测试的依据 ——
    /// 下面所有规则相关测试都基于它。删掉等于把"什么算命中"的规范定义也删了。
    #[cfg(test)]
    pub fn match_reply(&self, text: &str) -> Option<String> {
        self.match_exact(text)
            .or_else(|| self.match_contains(text))
            .map(|s| s.to_string())
            .or_else(|| self.fallback.clone())
    }

    /// 只做精确匹配（不落到兜底）。
    ///
    /// # 为什么要单独暴露
    ///
    /// 接 LLM 之后，"命中规则"和"没命中、该问模型"需要区分开。
    /// `match_reply` 会把兜底也返回，没法区分这两者。
    pub fn match_exact(&self, text: &str) -> Option<&str> {
        let query = text.trim();
        let h = self.hash_for_lookup(query.as_bytes());
        let mut idx = self.exact_index.get(&h).copied()?;
        while idx != EMPTY_NEXT {
            let entry = self.exact_entries.get(idx as usize)?;
            if pool_str(&self.pool, entry.key) == query {
                return Some(pool_str(&self.pool, entry.val));
            }
            idx = entry.next;
        }
        None
    }

    #[inline]
    fn hash_for_lookup(&self, bytes: &[u8]) -> u64 {
        #[cfg(not(test))]
        {
            fnv1a64(bytes)
        }
        #[cfg(test)]
        {
            (self.hash_fn)(bytes)
        }
    }

    /// 只做包含匹配（不落到兜底）。
    pub fn match_contains(&self, text: &str) -> Option<&str> {
        self.contains_entries
            .iter()
            .find(|entry| {
                let key = pool_str(&self.pool, entry.0);
                !key.is_empty() && text.contains(key)
            })
            .map(|entry| pool_str(&self.pool, entry.1))
    }
}

#[cfg(test)]
mod tests {
    // BotConfig 的字段类型（BTreeMap）已由 `use super::*` 带到作用域，不用再单独引入。
    use super::*;

    fn cfg(
        keywords: &[(&str, &str)],
        contains: &[(&str, &str)],
        fallback: Option<&str>,
    ) -> BotConfig {
        BotConfig {
            targets: vec!["x".into()],
            allow: vec!["*".into()],
            keywords: keywords
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect(),
            contains: contains
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect(),
            fallback: fallback.map(String::from),
            ..Default::default()
        }
    }

    #[test]
    fn exact_match_wins() {
        let rs = RuleSet::new(&cfg(&[("在吗", "在的")], &[("吗", "包含命中")], None));
        assert_eq!(rs.match_reply("在吗").as_deref(), Some("在的"));
    }

    #[test]
    fn exact_requires_full_match() {
        let rs = RuleSet::new(&cfg(&[("在", "精确")], &[], None));
        // "我在外面" 不该命中精确规则
        assert_eq!(rs.match_reply("我在外面"), None);
    }

    #[test]
    fn exact_ignores_surrounding_space() {
        let rs = RuleSet::new(&cfg(&[("在吗", "在的")], &[], None));
        assert_eq!(rs.match_reply("  在吗  ").as_deref(), Some("在的"));
    }

    #[test]
    fn contains_matches_substring() {
        let rs = RuleSet::new(&cfg(&[], &[("收到请回复", "已收到")], None));
        assert_eq!(
            rs.match_reply("请收到请回复我一下").as_deref(),
            Some("已收到")
        );
    }

    #[test]
    fn fallback_used_when_nothing_matches() {
        let rs = RuleSet::new(&cfg(&[], &[], Some("我不太明白")));
        assert_eq!(
            rs.match_reply("随便说点什么").as_deref(),
            Some("我不太明白")
        );
    }

    #[test]
    fn no_fallback_means_no_reply() {
        let rs = RuleSet::new(&cfg(&[], &[], None));
        assert_eq!(rs.match_reply("随便说点什么"), None);
    }

    #[test]
    fn stats_reports_actual_compiled_rules() {
        // ★ 这个测试防的是"配置里写了 fallback 但没生效"那类 bug。
        // 启动横幅现在打印 stats() 而不是配置字段，所以 stats 必须准确。
        let c = cfg(&[("a", "1")], &[("b", "2")], Some("兜底"));
        let rs = RuleSet::new(&c);
        let (e, ct, fb) = rs.stats();
        assert_eq!(e, 1);
        assert_eq!(ct, 1);
        assert!(fb, "配了 fallback 就必须报告有");
    }

    #[test]
    fn stats_reports_no_fallback_when_absent() {
        let c = cfg(&[("a", "1")], &[], None);
        let (_e, _c, fb) = RuleSet::new(&c).stats();
        assert!(!fb);
    }

    #[test]
    fn fallback_does_not_fire_on_own_reply_text() {
        // 这条只是记录意图：真正的自身消息过滤在 main.rs 的 handle_message 里。
        // 如果过滤失效，兜底会让 bot 回复自己的回复 —— 无限自问自答。
        let c = cfg(&[], &[], Some("唔…这个我不太确定诶"));
        let rs = RuleSet::new(&c);
        // 兜底对任何输入都返回，包括它自己的输出 —— 所以**必须靠 is_self 拦**
        assert!(rs.match_reply("唔…这个我不太确定诶").is_some());
    }

    #[test]
    fn empty_contains_key_is_ignored() {
        // 空字符串做 contains 会匹配一切，必须跳过
        let rs = RuleSet::new(&cfg(&[], &[("", "不该命中")], None));
        assert_eq!(rs.match_reply("任何内容"), None);
    }

    /// 会话级规则叠加：同键会话胜出，全局其余规则仍可用；未配置会话用全局。
    #[test]
    fn session_rules_merge_over_globals() {
        let mut c = cfg(
            &[("在吗", "全局在的"), ("你好", "全局你好")],
            &[("帮我", "全局好的")],
            Some("全局兜底"),
        );
        c.sessions.insert(
            "wxid_a".into(),
            crate::config::SessionConfig {
                keywords: [("在吗".to_string(), "会话在的".to_string())]
                    .into_iter()
                    .collect(),
                contains: [("帮我".to_string(), "会话好的".to_string())]
                    .into_iter()
                    .collect(),
                fallback: Some("会话兜底".into()),
                ..Default::default()
            },
        );

        let a = RuleSet::for_target(&c, "wxid_a");
        assert_eq!(a.match_exact("在吗"), Some("会话在的"), "同键会话胜出");
        assert_eq!(a.match_exact("你好"), Some("全局你好"), "全局其余规则保留");
        assert_eq!(
            a.match_contains("你能帮我吗"),
            Some("会话好的"),
            "包含规则同键会话胜出"
        );
        assert_eq!(
            a.match_reply("随便"),
            Some("会话兜底".to_string()),
            "会话兜底覆盖全局"
        );

        let b = RuleSet::for_target(&c, "wxid_b");
        assert_eq!(b.match_exact("在吗"), Some("全局在的"), "未配置会话用全局");
        assert_eq!(b.match_reply("随便"), Some("全局兜底".to_string()));
    }

    // 旧 HashMap<String, String> 实现的逐行参考副本，用于随机差分对拍。
    struct RefRuleSet {
        exact: std::collections::HashMap<String, String>,
        contains: Vec<(String, String)>,
        fallback: Option<String>,
    }

    impl RefRuleSet {
        fn new(cfg: &BotConfig) -> Self {
            Self::from_maps(&cfg.keywords, &cfg.contains, cfg.fallback.clone())
        }

        fn for_target(cfg: &BotConfig, target: &str) -> Self {
            let Some(s) = cfg.session(target) else {
                return Self::new(cfg);
            };
            let mut keywords = cfg.keywords.clone();
            for (k, v) in &s.keywords {
                keywords.insert(k.clone(), v.clone());
            }
            let mut contains = cfg.contains.clone();
            for (k, v) in &s.contains {
                contains.insert(k.clone(), v.clone());
            }
            let fallback = s.fallback.clone().or_else(|| cfg.fallback.clone());
            Self::from_maps(&keywords, &contains, fallback)
        }

        fn from_maps(
            keywords: &BTreeMap<String, String>,
            contains_cfg: &BTreeMap<String, String>,
            fallback: Option<String>,
        ) -> Self {
            let mut exact = std::collections::HashMap::with_capacity(keywords.len());
            for (k, v) in keywords {
                exact
                    .entry(k.trim().to_string())
                    .or_insert_with(|| v.clone());
            }
            let contains = contains_cfg
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect();
            Self {
                exact,
                contains,
                fallback,
            }
        }

        fn stats(&self) -> (usize, usize, bool) {
            (
                self.exact.len(),
                self.contains.len(),
                self.fallback.is_some(),
            )
        }

        fn match_exact(&self, text: &str) -> Option<&str> {
            self.exact.get(text.trim()).map(String::as_str)
        }

        fn match_contains(&self, text: &str) -> Option<&str> {
            self.contains
                .iter()
                .find(|(k, _)| !k.is_empty() && text.contains(k.as_str()))
                .map(|(_, v)| v.as_str())
        }

        fn match_reply(&self, text: &str) -> Option<String> {
            self.match_exact(text)
                .or_else(|| self.match_contains(text))
                .map(|s| s.to_string())
                .or_else(|| self.fallback.clone())
        }
    }

    fn assert_all_queries_equal(actual: &RuleSet, expected: &RefRuleSet, probes: &[String]) {
        assert_eq!(actual.stats(), expected.stats(), "stats 不一致");
        for p in probes {
            assert_eq!(
                actual.match_exact(p),
                expected.match_exact(p),
                "match_exact 不一致: probe={p:?}"
            );
            assert_eq!(
                actual.match_contains(p),
                expected.match_contains(p),
                "match_contains 不一致: probe={p:?}"
            );
            assert_eq!(
                actual.match_reply(p),
                expected.match_reply(p),
                "match_reply 不一致: probe={p:?}"
            );
        }
    }

    struct Rng(u64);

    impl Rng {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }

        fn below(&mut self, bound: usize) -> usize {
            (self.next_u64() % bound as u64) as usize
        }
    }

    fn random_map(
        rng: &mut Rng,
        keys: &[String],
        vals: &[&str],
        max_len: usize,
    ) -> BTreeMap<String, String> {
        let n = rng.below(max_len + 1);
        let mut pairs: Vec<(String, String)> = Vec::with_capacity(n);
        for _ in 0..n {
            let k_idx = rng.below(keys.len());
            let v_idx = rng.below(vals.len());
            pairs.push((keys[k_idx].clone(), vals[v_idx].to_string()));
        }
        // Fisher-Yates 打乱写入顺序，避免测试数据天然有序掩盖排序依赖。
        for i in (1..pairs.len()).rev() {
            let j = rng.below(i + 1);
            pairs.swap(i, j);
        }
        pairs.into_iter().collect()
    }

    fn make_probes(rng: &mut Rng, keys: &[String]) -> Vec<String> {
        const PADS: [&str; 6] = ["", " ", "  ", "\t", "\u{3000}", " \n "];
        let fixed = [
            "",
            " ",
            "   ",
            "\t\n",
            "\u{3000}",
            "a",
            " a ",
            "在吗",
            "  在吗  ",
            "我在吗",
            "收到请回复",
            "abc",
            "bc",
            "a b c",
            "😀",
            " 😀 ",
            "完全无关的日常消息",
            "关键词250",
            "这句里有包含词180 所以走包含匹配",
        ];
        let mut probes: Vec<String> = fixed.iter().map(|s| (*s).to_string()).collect();
        while probes.len() < 200 {
            let mode = rng.below(4);
            let k = keys[rng.below(keys.len())].as_str();
            let s = match mode {
                0 => k.to_string(),
                1 => {
                    let p1 = PADS[rng.below(PADS.len())];
                    let p2 = PADS[rng.below(PADS.len())];
                    format!("{p1}{k}{p2}")
                }
                _ => {
                    let k2 = keys[rng.below(keys.len())].as_str();
                    format!("{k}{k2}")
                }
            };
            probes.push(s);
        }
        probes
    }

    #[test]
    fn arena_matches_legacy_on_2000_random_configs() {
        // 冲突簇重复出现，提高 trim 后重名、空键、纯空格键、多字节边界的命中率。
        let key_pool: Vec<String> = [
            "a",
            " a",
            "a ",
            " a ",
            "a",
            " a",
            "a ",
            "",
            " ",
            "  ",
            "",
            " ",
            "\t",
            " \t ",
            "\u{3000}a\u{3000}",
            "\u{a0}a\u{a0}",
            "吗",
            " 吗",
            "吗 ",
            "在吗",
            " 在吗 ",
            "收到",
            " 收到",
            "b",
            " b ",
            "c",
            "x",
            " x ",
            "1",
            " 1 ",
            "😀",
            " 😀 ",
            "🔥🔥",
            "中文关键词",
            " 中文关键词",
            "词",
            "词组",
            "词组甲",
            "foo",
            " foo",
            "foo\n",
            "foo bar",
            "长一点的键用来测试多字节偏移",
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
        let val_pool: [&str; 11] = [
            "",
            "1",
            "全局值",
            "会话值",
            " 带空格值 ",
            "在的",
            "回复😀",
            "包含回复",
            "A",
            "值2",
            "覆盖",
        ];
        let global_fbs: [Option<&str>; 5] =
            [None, Some(""), Some("全局兜底"), Some(" "), Some("兜底😀")];
        let session_fbs: [Option<&str>; 4] = [None, Some(""), Some("会话兜底"), Some(" ")];
        let session_ids = ["wxid_a", "wxid_b", "", " wxid_a "];
        let query_targets = ["wxid_a", "wxid_b", "wxid_c", "", " wxid_a ", "missing"];

        let mut rng = Rng(0x5eed_cafe_f00d_beef);
        for case_idx in 0..2_000usize {
            let keywords = random_map(&mut rng, &key_pool, &val_pool, 20);
            let contains = random_map(&mut rng, &key_pool, &val_pool, 16);
            let fallback = global_fbs[rng.below(global_fbs.len())].map(str::to_string);
            let mut c = BotConfig {
                targets: vec!["x".into()],
                allow: vec!["*".into()],
                keywords,
                contains,
                fallback,
                ..Default::default()
            };

            let session_count = rng.below(5);
            for _ in 0..session_count {
                let sid = session_ids[rng.below(session_ids.len())];
                let s_kw = random_map(&mut rng, &key_pool, &val_pool, 10);
                let s_ct = random_map(&mut rng, &key_pool, &val_pool, 10);
                let s_fb = session_fbs[rng.below(session_fbs.len())].map(str::to_string);
                c.sessions.insert(
                    sid.to_string(),
                    crate::config::SessionConfig {
                        keywords: s_kw,
                        contains: s_ct,
                        fallback: s_fb,
                        ..Default::default()
                    },
                );
            }

            let probes = make_probes(&mut rng, &key_pool);
            let target = query_targets[case_idx % query_targets.len()];

            let new_rs = RuleSet::new(&c);
            let ref_rs = RefRuleSet::new(&c);
            assert_all_queries_equal(&new_rs, &ref_rs, &probes);

            let target_rs = RuleSet::for_target(&c, target);
            let target_ref = RefRuleSet::for_target(&c, target);
            assert_all_queries_equal(&target_rs, &target_ref, &probes);
        }
    }

    #[test]
    fn arena_preserves_trim_collision_order_empty_keys_and_fallback() {
        let mut c = cfg(
            &[
                ("a", "global_plain_a"),
                ("a ", "global_trail_a"),
                ("", "global_empty"),
                (" ", "global_space"),
            ],
            &[
                ("", "global_empty_c"),
                ("a", "global_a_c"),
                ("b", "global_b_c"),
                (" ", "global_space_c"),
            ],
            Some("全局兜底"),
        );
        c.sessions.insert(
            "wxid_red".into(),
            crate::config::SessionConfig {
                keywords: [
                    ("a".into(), "session_plain_a".into()),
                    (" a".into(), "session_lead_a".into()),
                ]
                .into_iter()
                .collect(),
                contains: [
                    ("b".into(), "session_b_c".into()),
                    ("c".into(), "session_c_c".into()),
                ]
                .into_iter()
                .collect(),
                fallback: Some("".into()),
                ..Default::default()
            },
        );

        let rs = RuleSet::for_target(&c, "wxid_red");
        let ref_rs = RefRuleSet::for_target(&c, "wxid_red");
        let probes: Vec<String> = ["", " ", "\t\n ", "a", " a ", "bc", "abc", "a b", "xyz", "c"]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        assert_all_queries_equal(&rs, &ref_rs, &probes);

        // 空键与纯空格键 trim 后都是 ""，按原始键升序 "" 最先，故值为 global_empty。
        assert_eq!(rs.match_exact(""), Some("global_empty"));
        assert_eq!(rs.match_exact(" \t "), Some("global_empty"));
        // 原始键 " a" 排在 "a" 与 "a " 之前，即使会话覆盖了原始键 "a"，trim 后仍由 " a" 赢。
        assert_eq!(rs.match_exact("a"), Some("session_lead_a"));
        assert_eq!(
            rs.stats().0,
            2,
            "精确规则按 trim 后去重，空 trimmed 键也占 1 条"
        );

        // 空 contains 键跳过，纯空格键不跳过且排在最前；覆盖键 "b" 不挪到尾部。
        assert_eq!(rs.match_contains("a b"), Some("global_space_c"));
        assert_eq!(rs.match_contains("abc"), Some("global_a_c"));
        assert_eq!(rs.match_contains("bc"), Some("session_b_c"));
        assert_eq!(rs.match_contains("xyz"), None);
        assert_eq!(rs.stats().1, 5, "contains 不过滤空键，条数与配置一致");

        // 会话 fallback 为 Some("") 时覆盖全局且返回 Some("")，不落到 None。
        assert_eq!(rs.match_reply("xyz"), Some("".to_string()));

        let mut c2 = c.clone();
        if let Some(s) = c2.sessions.get_mut("wxid_red") {
            s.fallback = None;
        }
        let rs2 = RuleSet::for_target(&c2, "wxid_red");
        assert_eq!(rs2.match_reply("xyz"), Some("全局兜底".to_string()));
        let c3 = BotConfig {
            keywords: BTreeMap::new(),
            contains: BTreeMap::new(),
            fallback: None,
            ..Default::default()
        };
        let rs3 = RuleSet::for_target(&c3, "nobody");
        assert_eq!(rs3.match_reply("xyz"), None);
        assert_eq!(rs3.stats(), (0, 0, false));
    }

    #[test]
    fn exact_hash_collision_chain_compares_full_key_bytes() {
        let mut keywords = BTreeMap::new();
        for i in 0..100usize {
            keywords.insert(format!("k_{i:03}_中文😀"), format!("v_{i:03}_回复🔥"));
        }
        // 这 20 个键是已有键加尾部空格的变体：原始键升序中短前缀在前，因此它们 trim 后
        // 与已有键重名且排在其后，即使全部挤进同一条哈希碰撞链也必须被去重跳过。
        for i in 0..20usize {
            keywords.insert(format!("k_{i:03}_中文😀 "), format!("wrong_{i}"));
        }
        let contains_cfg: BTreeMap<String, String> = [("碰撞".to_string(), "包含命中".to_string())]
            .into_iter()
            .collect();

        let rs = RuleSet::from_borrowed_with_hasher(
            keywords.iter().map(|(k, v)| (k.as_str(), v.as_str())),
            contains_cfg.iter().map(|(k, v)| (k.as_str(), v.as_str())),
            None,
            |_: &[u8]| 0u64,
        );

        assert_eq!(
            rs.exact_index.len(),
            1,
            "恒 0 哈希下所有键都落在同一个哈希桶"
        );
        assert_eq!(
            rs.exact_entries.len(),
            100,
            "碰撞链去重后恰有 100 个不同节点"
        );
        assert_eq!(rs.stats(), (100, 1, false));

        for i in 0..100usize {
            let key = format!("k_{i:03}_中文😀");
            let val = format!("v_{i:03}_回复🔥");
            assert_eq!(
                rs.match_exact(&key),
                Some(val.as_str()),
                "第 {i} 个碰撞键取值错误"
            );
            assert_eq!(
                rs.match_exact(&format!("  {key}  ")),
                Some(val.as_str()),
                "第 {i} 个碰撞键带空格查询取值错误"
            );
        }

        // 前缀、超集（含内部空格避免被 trim 掉）及不存在的键都不能沿碰撞链误命中。
        assert_eq!(rs.match_exact("k_100_中文😀"), None);
        assert_eq!(rs.match_exact("k_000_中文"), None);
        assert_eq!(rs.match_exact("k_000_中文😀 extra"), None);
        assert_eq!(rs.match_exact("k_000"), None);
        assert_eq!(rs.match_exact(""), None);
        assert_eq!(rs.match_contains("这里有碰撞词"), Some("包含命中"));
        assert_eq!(rs.match_reply("完全无关"), None);
    }

    #[test]
    #[ignore = "手动性能基准：按需 --ignored --nocapture 运行"]
    fn rule_build_bench_500x500_arena_vs_legacy() {
        fn avg_ns<T, F: FnMut() -> T>(iters: usize, f: &mut F) -> f64 {
            let t0 = std::time::Instant::now();
            for _ in 0..iters {
                let _ = std::hint::black_box(f());
            }
            t0.elapsed().as_secs_f64() * 1e9 / iters as f64
        }

        fn run_case<N, O, NF, OF>(label: &str, mut new_build: NF, mut old_build: OF)
        where
            NF: FnMut() -> N,
            OF: FnMut() -> O,
        {
            const ITERS: usize = 2_000;
            for _ in 0..200 {
                let _ = std::hint::black_box(old_build());
                let _ = std::hint::black_box(new_build());
            }
            let mut new_sum = 0.0;
            let mut old_sum = 0.0;
            for round in 0..3 {
                // 奇偶轮交换先后顺序，抵消缓存与分配器热身偏差。
                let (old_ns, new_ns) = if round % 2 == 0 {
                    let o = avg_ns(ITERS, &mut old_build);
                    let n = avg_ns(ITERS, &mut new_build);
                    (o, n)
                } else {
                    let n = avg_ns(ITERS, &mut new_build);
                    let o = avg_ns(ITERS, &mut old_build);
                    (o, n)
                };
                new_sum += new_ns;
                old_sum += old_ns;
                println!(
                    "[rules-arena-bench] {label} round {}: legacy {:.0} ns, arena {:.0} ns, speedup {:.2}x",
                    round + 1,
                    old_ns,
                    new_ns,
                    old_ns / new_ns
                );
            }
            let old_avg = old_sum / 3.0;
            let new_avg = new_sum / 3.0;
            println!(
                "[rules-arena-bench] {label} 平均: legacy {:.0} ns, arena {:.0} ns, 加速比 {:.2}x",
                old_avg,
                new_avg,
                old_avg / new_avg
            );
        }

        let mut c = cfg(&[], &[], Some("全局兜底"));
        for i in 0..500 {
            c.keywords.insert(format!("关键词{i}"), format!("回复{i}"));
            c.contains
                .insert(format!("包含词{i}"), format!("包含回复{i}"));
        }
        c.sessions.insert(
            "wxid_bench".into(),
            crate::config::SessionConfig {
                keywords: (0..100)
                    .map(|i| (format!("关键词{i}"), format!("会话回复{i}")))
                    .collect(),
                contains: (0..100)
                    .map(|i| (format!("包含词{i}"), format!("会话包含回复{i}")))
                    .collect(),
                fallback: Some("会话兜底".into()),
                ..Default::default()
            },
        );

        // 计时前先确认基准配置下新旧查询结果一致，避免「比错了东西」。
        let sample_probes: Vec<String> = [
            "关键词250",
            "这句里有包含词180 所以走包含匹配",
            "完全普通的日常闲聊消息不会命中任何关键词",
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
        for target in ["wxid_not_in_sessions", "wxid_bench"] {
            let new_rs = RuleSet::for_target(&c, target);
            let old_rs = RefRuleSet::for_target(&c, target);
            assert_all_queries_equal(&new_rs, &old_rs, &sample_probes);
        }

        run_case(
            "for_target 无会话覆盖 (500+500)",
            || RuleSet::for_target(&c, "wxid_not_in_sessions"),
            || RefRuleSet::for_target(&c, "wxid_not_in_sessions"),
        );
        run_case(
            "for_target 有会话覆盖 (500+500 + 会话覆盖100+100)",
            || RuleSet::for_target(&c, "wxid_bench"),
            || RefRuleSet::for_target(&c, "wxid_bench"),
        );
        run_case(
            "from_maps (500+500)",
            || RuleSet::from_maps(&c.keywords, &c.contains, c.fallback.clone()),
            || RefRuleSet::from_maps(&c.keywords, &c.contains, c.fallback.clone()),
        );
    }
}
