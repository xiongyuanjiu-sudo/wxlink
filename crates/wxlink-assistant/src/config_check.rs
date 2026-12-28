//! 配置校验：在启动前提示位置错误、不会生效的配置项。
//!
//! # 为什么需要这个模块
//!
//! serde + toml 能抓住**语法错误**（括号不配对、裸中文键），
//! 但抓不住下面这两类**语义错误**，它们会静默失效：
//!
//! ## 1. 键写在了错误的段落下
//!
//! TOML 里一旦出现 `[段名]`，后面所有裸键都属于那个段：
//!
//! ```toml
//! [keywords]
//! "在吗" = "在的"
//! [contains]
//! "怎么" = "..."
//! fallback = "兜底"        # <- 以为是顶层，其实成了 contains 的一个键！
//! ```
//!
//! 结果：真正的顶层 `fallback` 是 None，**bot 永远不兜底**，
//! 而"消息里出现 fallback 这个词"时会回复"兜底"。
//! bot 不报任何错 —— 这是实测踩过的坑（见 docs/BOT.md）。
//!
//! ## 2. 字段名拼错
//!
//! `reply_in_grup = true`（少个 o）会被 serde 静默忽略，
//! 群聊设置无声失效。这一类由 `#[serde(deny_unknown_fields)]` 兜住。
//!
//! # 设计原则
//!
//! **宁可启动失败，也不要静默失效。** 自动回复的配置错误，
//! 后果是"对人说了不该说的话"或者"该回的时候装死"——
//! 两种都比启动报错严重得多。

use std::collections::BTreeSet;

/// 顶层（不属于任何 `[段]`）的键。
///
/// 如果这些名字出现在段落后面的裸键位置，说明写错位置了。
const TOP_LEVEL_KEYS: &[&str] = &[
    "targets",
    "allow",
    "draft_mode",
    "reply_in_group",
    "reply_in_group_only_at",
    "reply_in_group_on_name",
    "group_cooldown_secs",
    "human_takeover_secs",
    "ignore_senders",
    "group_target",
    "fallback",
    "fallbacks",
    "resident",
    "sessions",
    "admins",
    "command_prefix",
    "wake_prefixes",
    "ignore_at_all",
    "follow_up_mode",
    "inject_mode",
    "persona",
    "recall_guard",
    "agent",
];

/// 已知的段名。
///
/// # 加新段时要同步这里
///
/// 这个列表是**白名单**：不在里面的段名一律报错（用来抓 `[keyword]` 这类拼写）。
/// 所以新增配置段时必须同时加到这里，否则合法配置会被误拒。
///
/// `sessions` 下面的表是动态的会话键（`[sessions."wxid_x"]`、
/// `[sessions."wxid_x".keywords]` 等），见 [`is_known_section`]。
const KNOWN_SECTIONS: &[&str] = &[
    "keywords",
    "contains",
    "regex",
    "llm",
    "llm.quota",
    "llm.fallback_models",
    "active_reply",
    "segmented_reply",
    "safety",
    "personas",
    "multimodal",
    "mcp",
    "recall_guard",
    "agent",
];

/// 是否是会话级覆盖相关的段（`sessions` 或其任意子表）。
///
/// 只做前缀判断：`sessions."x".keyword` 这种拼错的子表留给 serde 的
/// `deny_unknown_fields` 报错（错误信息会指出字段名），这里不能
/// 因为枚举不全会把合法的 `sessions."x".keywords` 误杀。
fn is_session_section(name: &str) -> bool {
    name == "sessions" || name.starts_with("sessions.")
}

/// 是否是命名人设预设子表（`[personas]` 或 `[personas."名字"]`）。
fn is_personas_section(name: &str) -> bool {
    name == "personas" || name.starts_with("personas.")
}

fn is_known_section(name: &str) -> bool {
    KNOWN_SECTIONS.contains(&name) || is_session_section(name) || is_personas_section(name)
}

/// 从行首提取段名，同时支持普通表 `[llm]` 与数组表 `[[llm.fallback_models]]`。
///
/// 旧实现只做一次 `strip_prefix('[')`，遇到 `[[llm.fallback_models]]` 会截出
/// `"[llm.fallback_models"`（多一个左括号），导致合法备选模型表被误报成未知段。
fn section_header_name(line: &str) -> Option<&str> {
    let inner = line.strip_prefix('[')?.strip_suffix(']')?;
    let inner = inner
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(inner);
    Some(inner.trim())
}

/// 一处"键写在错误段落里"的问题。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MisplacedKey {
    /// 键名
    pub key: String,
    /// 它实际落在哪个段里
    pub section: String,
    /// 行号（1 开始）
    pub line: usize,
}

/// 找出写错位置的顶层键。
///
/// 只做文本级扫描（不解析 TOML），因为要的正是"解析前"的判断 ——
/// 一旦交给 serde，这个键就已经归属到某个段里了，信息已经丢了。
pub fn find_misplaced_keys(text: &str) -> Vec<MisplacedKey> {
    let mut out = Vec::new();
    let mut current_section: Option<String> = None;

    for (idx, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        // 段落头 [name] 或数组表头 [[name]]
        if let Some(name) = section_header_name(line) {
            current_section = Some(name.to_string());
            continue;
        }

        // 裸键 key = value（只取第一个 = 之前的）
        let Some((key, _)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().trim_matches('"');

        // 只看"本该是顶层"的键
        if !TOP_LEVEL_KEYS.contains(&key) {
            continue;
        }

        // 出现在段里 -> 错了。
        //
        // 会话覆盖段例外：`[sessions."x"]` 里的 `draft_mode` / `fallback` /
        // `reply_in_group` 等本来就是会话级配置项，名字和顶层键重合不是写错位置。
        // 注意 `session` 之外的 `persona` 若出现在 `[personas."x"]` 里是用户自定义人设字段，同理豁免。
        if let Some(sec) = &current_section {
            if is_session_section(sec) || is_personas_section(sec) {
                continue;
            }
            out.push(MisplacedKey {
                key: key.to_string(),
                section: sec.clone(),
                line: idx + 1,
            });
        }
    }

    out
}

/// 找出拼错/未知的段名。
///
/// 比如 `[keyword]`（少了 s）、`[contain]`。
/// 这类错误会让整个段被当成未知字段（在 deny_unknown_fields 下会报错），
/// 但错误信息不够直观，这里补一条更明确的。
pub fn find_unknown_sections(text: &str) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    for (idx, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(name) = section_header_name(line) {
            if !is_known_section(name) {
                out.push((name.to_string(), idx + 1));
            }
        }
    }
    out
}

/// 把一处位置错误说成人话。
pub fn explain(m: &MisplacedKey) -> String {
    format!(
        "第 {} 行：`{}` 写在了 [{}] 段里，它应该是**顶层键**\n\
         \x20        TOML 里一旦出现 [段名]，后面所有裸键都属于那个段。\n\
         \x20        把它移到第一个 [keywords] / [contains] 之前即可。",
        m.line, m.key, m.section
    )
}

/// 收集所有结构性问题（位置错误 + 未知段），供启动时一次性报告。
pub fn structural_problems(text: &str) -> Vec<String> {
    let mut problems: Vec<String> = Vec::new();

    for m in find_misplaced_keys(text) {
        problems.push(explain(&m));
    }

    let mut seen = BTreeSet::new();
    for (name, line) in find_unknown_sections(text) {
        if seen.insert(name.clone()) {
            problems.push(format!(
                "第 {line} 行：未知的段 [{}]（支持 [keywords] / [contains] / [regex] / [llm]（含 [llm.quota]、[[llm.fallback_models]]）/ [active_reply] / [segmented_reply] / [safety] / [personas.\"<名字>\"] / [multimodal] / [agent] / [sessions.\"<发送目标>\"]，是不是拼错了？）",
                name
            ));
        }
    }

    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_fallback_placed_after_section() {
        let text = r#"
targets = ["x"]
allow = ["x"]
[keywords]
"在吗" = "在的"
[contains]
"怎么" = "..."
fallback = "兜底"
"#;
        let found = find_misplaced_keys(text);
        assert_eq!(found.len(), 1, "应该发现一处位置错误");
        assert_eq!(found[0].key, "fallback");
        assert_eq!(found[0].section, "contains");
    }

    #[test]
    fn accepts_correctly_placed_fallback() {
        let text = r#"
targets = ["x"]
allow = ["x"]
fallback = "兜底"
[keywords]
"在吗" = "在的"
"#;
        assert!(find_misplaced_keys(text).is_empty(), "位置正确不该报错");
    }

    #[test]
    fn detects_multiple_misplaced_keys() {
        let text = r#"
[keywords]
"a" = "1"
fallback = "兜底"
targets = ["x"]
"#;
        let found = find_misplaced_keys(text);
        assert_eq!(found.len(), 2, "fallback 和 targets 都写错位置了");
        assert_eq!(found[0].key, "fallback");
        assert_eq!(found[1].key, "targets");
    }

    #[test]
    fn ignores_comments_and_blank_lines() {
        let text = r#"
# fallback = "这是注释，不算"
[keywords]
# targets = ["也是注释"]

"a" = "1"
"#;
        assert!(find_misplaced_keys(text).is_empty());
    }

    #[test]
    fn ignores_indented_or_quoted_key_values() {
        // [keywords] 段的键是带引号的中文，不该被误判成顶层键
        let text = r#"
targets = ["x"]
[keywords]
"targets" = "这是关键词，不是配置项"
"#;
        // 注意：这里 "targets" 确实在 keywords 段里，且名字恰是 targets。
        // 这是一个真实的歧义 —— 但把它当错误报出来是**正确**的，
        // 因为用户几乎不可能真的想把 "targets" 当关键词用。
        let found = find_misplaced_keys(text);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].key, "targets");
    }

    #[test]
    fn detects_unknown_section() {
        let text = r#"
targets = ["x"]
[keyword]
"a" = "1"
"#;
        let unknown = find_unknown_sections(text);
        assert_eq!(unknown.len(), 1);
        assert_eq!(unknown[0].0, "keyword");
    }

    #[test]
    fn accepts_known_sections() {
        let text = r#"
targets = ["x"]
[keywords]
"a" = "1"
[contains]
"b" = "2"
"#;
        assert!(find_unknown_sections(text).is_empty());
    }

    #[test]
    fn structural_problems_combines_both() {
        let text = r#"
[keyword]
"a" = "1"
fallback = "兜底"
"#;
        let p = structural_problems(text);
        assert!(p.len() >= 2, "既该报未知段，也该报位置错误: {p:?}");
    }
    #[test]
    fn accepts_llm_quota_subsection() {
        // [llm.quota] 是合法的子段。
        //
        // 这条测试守着「新增配置段必须同步白名单」这个约定：
        // 我加了 quota 功能但忘了改 KNOWN_SECTIONS，
        // 结果**合法的配置被拒**，bot 起不来。
        let text = "targets = [\"x\"]\nallow = [\"x\"]\nfallback = \"y\"\n\
            [llm]\nmodel = \"m\"\n[llm.quota]\nenabled = true\n";
        let problems = structural_problems(text);
        assert!(
            problems.is_empty(),
            "[llm.quota] 应当被接受，实际报了: {problems:?}"
        );
    }

    #[test]
    fn still_rejects_truly_unknown_sections() {
        // 白名单放宽之后，真正拼错的段仍然要被抓住
        let text = "targets = [\"x\"]\n[llm.quot]\nenabled = true\n";
        let problems = structural_problems(text);
        assert!(
            !problems.is_empty(),
            "[llm.quot]（少个 a）必须被拒绝，否则拼写错误会被静默忽略"
        );
    }

    #[test]
    fn accepts_resident_top_level_key() {
        let text = "targets = [\"x\"]\nallow = [\"x\"]\nresident = true\nfallback = \"y\"\n";
        let problems = structural_problems(text);
        assert!(
            problems.is_empty(),
            "合法顶层键 resident 应通过结构校验: {problems:?}"
        );
    }

    #[test]
    fn accepts_draft_mode_and_detects_it_when_misplaced() {
        let ok = "targets = [\"x\"]\nallow = [\"x\"]\ndraft_mode = true\nfallback = \"y\"\n";
        assert!(
            structural_problems(ok).is_empty(),
            "合法顶层键 draft_mode 应通过结构校验"
        );
        let bad =
            "targets = [\"x\"]\nallow = [\"x\"]\n[keywords]\n\"a\" = \"1\"\ndraft_mode = true\n";
        let found = find_misplaced_keys(bad);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].key, "draft_mode");
    }

    /// 会话覆盖段里的同名键是合法配置，不能当「写错位置」拒绝。
    #[test]
    fn accepts_session_sections_and_exempts_their_keys() {
        let text = r#"
targets = ["wxid_a", "123@chatroom"]
allow = ["*"]

[sessions."wxid_a"]
draft_mode = true
reply_in_group = false
fallback = "私聊兜底"

[sessions."wxid_a".keywords]
"在吗" = "在的"

[sessions."123@chatroom"]
reply_in_group = true
reply_in_group_only_at = true
group_cooldown_secs = 5

[sessions."123@chatroom".contains]
"帮我" = "好的"
"#;
        assert!(
            find_unknown_sections(text).is_empty(),
            "sessions 及其子表都是合法段: {:?}",
            find_unknown_sections(text)
        );
        assert!(
            find_misplaced_keys(text).is_empty(),
            "会话段里的 fallback / draft_mode 不是写错位置: {:?}",
            find_misplaced_keys(text)
        );
        assert!(
            structural_problems(text).is_empty(),
            "{:?}",
            structural_problems(text)
        );

        // 会话段之外照常抓位置错误，不能因为放宽会话段就连顶层错误一起放过。
        let bad = format!("{text}\n[keywords]\nfallback = \"写错地方\"\n");
        let found = find_misplaced_keys(&bad);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].key, "fallback");

        // `sessions` 本身也是顶层结构，写进别的段里要报位置错误。
        let bad_sessions = "targets = [\"x\"]\n[llm]\n[sessions]\nx = 1\n";
        assert!(
            find_misplaced_keys(bad_sessions).is_empty(),
            "sessions 自己成段是合法的"
        );
        let bad_sessions2 = "targets = [\"x\"]\n[keywords]\nsessions = {}\n";
        let found = find_misplaced_keys(bad_sessions2);
        assert!(
            found.iter().any(|m| m.key == "sessions"),
            "sessions 写进 [keywords] 必须报位置错误: {found:?}"
        );
    }

    #[test]
    fn still_rejects_misspelled_sessions_section() {
        let text = "targets = [\"x\"]\n[session.\"x\"]\ndraft_mode = true\n";
        let problems = structural_problems(text);
        assert!(!problems.is_empty(), "拼错的 [session] 必须报未知段");
        assert!(problems[0].contains("session"), "{problems:?}");
    }
    #[test]
    fn recall_guard_section_known_and_typos_still_rejected() {
        let ok =
            "targets = [\"x\"]\n[recall_guard]\nenabled = false\nfilter_session = \"wxid_a\"\n";
        assert!(
            structural_problems(ok).is_empty(),
            "{:?}",
            structural_problems(ok)
        );

        let bad_inline = "targets = [\"x\"]\n[llm]\nrecall_guard = {}\n";
        let found = find_misplaced_keys(bad_inline);
        assert!(found.iter().any(|m| m.key == "recall_guard"), "{found:?}");

        let bad_sec = "targets = [\"x\"]\n[recall_gurad]\nenabled = true\n";
        assert!(
            !structural_problems(bad_sec).is_empty(),
            "拼错的 [recall_gurad] 必须报未知段"
        );
    }
}
